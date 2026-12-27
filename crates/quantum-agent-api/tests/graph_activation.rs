//! Runtime activation of known optional graphs on the real HTTP API, in memory and on PostgreSQL.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::Extension;
use axum::http::{Request, StatusCode};
use axum::response::IntoResponse;
use axum::routing::post;
use http_body_util::BodyExt;
use quantum_agent::channels::Channel;
use quantum_agent::errors::fail;
use quantum_agent::graph::{NodeOpts, SubCheckpointer};
use quantum_agent::prelude::*;
use quantum_agent_api::launch::Setup;
use quantum_agent_api::meta::{DefaultAssistantChange, MetaStore};
use quantum_agent_api::state::new_assistant;
use quantum_agent_api::{App, ServerConfig};
use serde_json::{Map, Value, json};
use tower::ServiceExt;

async fn assert_default_batch_atomic(meta: &dyn MetaStore) {
    let id = format!("batch-{}", uuid::Uuid::new_v4());
    let seed = new_assistant(id.clone(), "core".into(), json!({}), json!({}), Map::new(), "seed".into(), Some("before".into()));
    meta.assistant_create(seed.clone(), vec![seed.current_version()]).await.unwrap();
    let before = meta.assistant_versions(&id, &|_| true).await.unwrap().unwrap();
    let changes = vec![
        DefaultAssistantChange::SetDescription {
            id: id.clone(), expected_version: seed.version,
            expected_created_at: seed.created_at.clone(), description: Some("after".into()),
        },
        DefaultAssistantChange::Create(Box::new(seed.clone())),
    ];
    assert!(meta.assistant_apply_batch(changes).await.is_err());
    let unchanged = meta.assistant_get(&id).await.unwrap().unwrap();
    assert_eq!((unchanged.version, unchanged.description), (seed.version, seed.description.clone()));
    assert_eq!(meta.assistant_versions(&id, &|_| true).await.unwrap().unwrap().len(), before.len());
}

#[tokio::test]
async fn memory_default_assistant_batch_rolls_back_all_versions() {
    assert_default_batch_atomic(&quantum_agent_api::meta::InMemoryMeta::default()).await;
}

#[tokio::test]
async fn postgres_default_assistant_batch_rolls_back_all_versions() {
    let Some((h, _uri)) = postgres(false).await else {
        return;
    };
    assert_default_batch_atomic(h.app.meta.as_ref()).await;
}

#[tokio::test]
async fn served_postgres_api_activates_and_hides_a_graph() {
    let Some((h, _uri)) = postgres(false).await else {
        return;
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, h.router).await.unwrap();
    });
    let client = reqwest::Client::new();
    let base = format!("http://{address}");
    let id = quantum_agent_api::state::default_assistant_id("optional");
    let enabled = client
        .post(format!("{base}/graph-active"))
        .json(&json!({"graph_id":"optional", "active":true}))
        .send().await.unwrap();
    assert_eq!(enabled.status(), StatusCode::OK);
    assert_eq!(enabled.json::<Value>().await.unwrap()["changed"], true);
    let default = client.get(format!("{base}/assistants/{id}")).send().await.unwrap();
    assert_eq!(default.status(), StatusCode::OK);
    let disabled = client
        .post(format!("{base}/graph-active"))
        .json(&json!({"graph_id":"optional", "active":false}))
        .send().await.unwrap();
    assert_eq!(disabled.status(), StatusCode::OK);
    let hidden = client.get(format!("{base}/assistants/{id}")).send().await.unwrap();
    assert_eq!(hidden.status(), StatusCode::NOT_FOUND);
    server.abort();
}

fn counter(
    name: &'static str,
    sleep_ms: u64,
    compiles: Option<Arc<AtomicUsize>>,
) -> impl Fn() -> Result<Graph, Fail> + Send + Sync + 'static {
    move || {
        if let Some(c) = &compiles {
            c.fetch_add(1, Ordering::SeqCst);
        }
        let mut g = StateGraph::new([("count", Channel::LastValue)]);
        g.add_node(
            name,
            node_fn(move |s, _ctx| async move {
                if sleep_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
                }
                let n = s.get("count").and_then(|v| v.value().as_i64()).unwrap_or(0);
                Ok(vec![("count".to_string(), CVal::json(json!(n + 1)))])
            }),
        )?;
        g.add_edge(START, name)?;
        g.add_edge(name, END)?;
        g.compile(CompileOpts::default())
    }
}

fn nested() -> Result<Graph, Fail> {
    let mut inner = StateGraph::new([("count", Channel::LastValue)]);
    inner.add_node(
        "inner",
        node_fn(|s, _ctx| async move {
            let n = s.get("count").and_then(|v| v.value().as_i64()).unwrap_or(0);
            Ok(vec![("count".to_string(), CVal::json(json!(n + 1)))])
        }),
    )?;
    inner.add_edge(START, "inner")?;
    inner.add_edge("inner", END)?;
    let inner = Arc::new(inner.compile(CompileOpts::default())?);
    let mut outer = StateGraph::new([("count", Channel::LastValue)]);
    outer.add_subgraph(
        "child",
        inner,
        SubCheckpointer::Inherit,
        NodeOpts::default(),
    )?;
    outer.add_edge(START, "child")?;
    outer.add_edge("child", END)?;
    outer.compile(CompileOpts::default())
}

fn broken() -> Result<Graph, Fail> {
    Err(fail("ValueError", "optional graph failed to compile"))
}

async fn toggle(Extension(app): Extension<App>, body: Body) -> axum::response::Response {
    let bytes = body.collect().await.unwrap().to_bytes();
    let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    let graph_id = v
        .get("graph_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let active = v.get("active").and_then(Value::as_bool).unwrap_or(false);
    match app.set_graph_active(graph_id, active).await {
        Ok(changed) => axum::Json(json!({"changed": changed})).into_response(),
        Err(e) => (e.status, axum::Json(json!({"detail": e.detail}))).into_response(),
    }
}

async fn call(r: &Router, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(
            body.map(|b| Body::from(b.to_string()))
                .unwrap_or_else(Body::empty),
        )
        .unwrap();
    let res = r.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, value)
}

fn ids_of(rows: &Value) -> Vec<String> {
    rows.as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["assistant_id"].as_str().map(str::to_string))
        .collect()
}

struct Harness {
    router: Router,
    app: App,
    optional_compiles: Arc<AtomicUsize>,
}

async fn harness(cfg: ServerConfig, optional_compiles: Arc<AtomicUsize>) -> Harness {
    let (app, routes) = quantum_agent_api::AppState::build(cfg).await;
    quantum_agent_api::start_background(&app).await;
    let router = quantum_agent_api::api::router(app.clone(), routes);
    Harness {
        router,
        app,
        optional_compiles,
    }
}

fn setup(optional_compiles: Arc<AtomicUsize>, initially: bool) -> Setup {
    let mut setup = Setup::default();
    setup.graph("core", counter("core", 0, None)).unwrap();
    setup
        .dormant_graph(
            "optional",
            counter("opt", 0, Some(optional_compiles.clone())),
        )
        .unwrap();
    setup.dormant_graph("nested", nested).unwrap();
    setup
        .dormant_graph("slow", counter("slow", 800, None))
        .unwrap();
    setup.dormant_graph("broken", broken).unwrap();
    setup.routes(Router::new().route("/graph-active", post(toggle)));
    if initially {
        setup.initially_enable("optional").unwrap();
    }
    setup
}

async fn in_memory(initially: bool) -> Harness {
    let compiles = Arc::new(AtomicUsize::new(0));
    let setup = setup(compiles.clone(), initially);
    let mut cfg = ServerConfig::in_memory(setup.graphs);
    cfg.http.app = setup.routes;
    harness(cfg, compiles).await
}

async fn postgres(initially: bool) -> Option<(Harness, String)> {
    let Ok(admin) = std::env::var("LG_PG_URI") else {
        eprintln!("LG_PG_URI not set: skipped");
        return None;
    };
    let name = format!("lgs_gact_{}", uuid::Uuid::new_v4().simple());
    let (c, conn) = tokio_postgres::connect(&admin, tokio_postgres::NoTls)
        .await
        .expect("LG_PG_URI");
    tokio::spawn(conn);
    c.batch_execute(&format!("CREATE DATABASE {name}"))
        .await
        .unwrap();
    unsafe { std::env::set_var("QUANTUM_AGENT_ALLOW_PG_CHANNEL", "true") };
    let uri = format!("{}/{name}", admin.rsplit_once('/').unwrap().0);
    let compiles = Arc::new(AtomicUsize::new(0));
    let setup = setup(compiles.clone(), initially);
    let mut cfg = ServerConfig::postgres(setup.graphs, &uri, 8).await.unwrap();
    cfg.http.app = setup.routes;
    Some((harness(cfg, compiles).await, uri))
}

async fn enable(r: &Router, graph_id: &str, active: bool) -> (StatusCode, Value) {
    call(
        r,
        "POST",
        "/graph-active",
        Some(json!({"graph_id": graph_id, "active": active})),
    )
    .await
}

async fn exercise(h: &Harness) {
    let r = &h.router;
    let optional = quantum_agent_api::state::default_assistant_id("optional");
    let nested = quantum_agent_api::state::default_assistant_id("nested");
    let slow = quantum_agent_api::state::default_assistant_id("slow");

    assert_eq!(
        h.optional_compiles.load(Ordering::SeqCst),
        0,
        "dormant factory compiled at default startup"
    );
    assert!(h.app.graphs.known_ids().contains(&"optional".into()));
    assert!(!h.app.graphs.is_active("optional"));
    assert!(h.app.graphs.get("optional").is_none());

    let (s, search) = call(r, "POST", "/assistants/search", Some(json!({"limit": 100}))).await;
    assert_eq!(s, StatusCode::OK);
    assert!(!ids_of(&search).contains(&optional));
    let (s, _) = call(r, "GET", &format!("/assistants/{optional}"), None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    let (s, body) = enable(r, "optional", true).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(body["changed"], true);
    assert_eq!(h.optional_compiles.load(Ordering::SeqCst), 1);

    let (s, again) = enable(r, "optional", true).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(again["changed"], false);

    let (s, search) = call(
        r,
        "POST",
        "/assistants/search",
        Some(json!({"graph_id": "optional"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(ids_of(&search), vec![optional.clone()]);
    let (s, count) = call(
        r,
        "POST",
        "/assistants/count",
        Some(json!({"graph_id": "optional"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(count, json!(1));
    let (s, got) = call(r, "GET", &format!("/assistants/{optional}"), None).await;
    assert_eq!(s, StatusCode::OK, "{got}");

    let (s, custom) = call(
        r,
        "POST",
        "/assistants",
        Some(json!({"graph_id": "optional", "name": "custom-optional"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{custom}");
    let custom_id = custom["assistant_id"].as_str().unwrap().to_string();

    let (s, _) = enable(r, "nested", true).await;
    assert_eq!(s, StatusCode::OK);
    let (s, subgraphs) = call(r, "GET", &format!("/assistants/{nested}/subgraphs"), None).await;
    assert_eq!(s, StatusCode::OK, "{subgraphs}");
    assert!(subgraphs.get("child").is_some(), "{subgraphs}");

    let (s, _) = enable(r, "slow", true).await;
    assert_eq!(s, StatusCode::OK);
    let (_, thread) = call(r, "POST", "/threads", Some(json!({}))).await;
    let tid = thread["thread_id"].as_str().unwrap().to_string();
    let (s, run) = call(
        r,
        "POST",
        &format!("/threads/{tid}/runs"),
        Some(json!({"assistant_id": slow, "input": {"count": 0}})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{run}");
    let rid = run["run_id"].as_str().unwrap().to_string();
    let started = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (_, current) = call(r, "GET", &format!("/threads/{tid}/runs/{rid}"), None).await;
            if current["status"] == "running" || current["status"] == "success" {
                return current;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("slow run started");
    assert_eq!(
        started["status"], "running",
        "slow run finished before disable: {started}"
    );
    let (s, _) = enable(r, "slow", false).await;
    assert_eq!(s, StatusCode::OK);
    let (s, finished) = call(r, "GET", &format!("/threads/{tid}/runs/{rid}/join"), None).await;
    assert_eq!(s, StatusCode::OK, "{finished}");
    assert_eq!(finished["count"], json!(1), "join body: {finished}");

    let (s, _) = enable(r, "optional", false).await;
    assert_eq!(s, StatusCode::OK);
    let (s, disabled_again) = enable(r, "optional", false).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(disabled_again["changed"], false);

    let (s, search) = call(
        r,
        "POST",
        "/assistants/search",
        Some(json!({"limit": 1, "offset": 0})),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        !ids_of(&search).contains(&optional),
        "hidden default leaked into the first page: {search}"
    );
    let (s, all) = call(r, "POST", "/assistants/search", Some(json!({"limit": 100}))).await;
    assert_eq!(s, StatusCode::OK);
    let listed = ids_of(&all);
    assert!(!listed.contains(&optional));
    assert!(
        listed.contains(&custom_id),
        "custom assistant of a disabled graph should stay listed: {all}"
    );
    let (s, count) = call(r, "POST", "/assistants/count", Some(json!({}))).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(count.as_u64().unwrap() as usize, listed.len());

    for (method, uri, body) in [
        ("GET", format!("/assistants/{optional}"), None),
        ("DELETE", format!("/assistants/{optional}"), None),
        ("GET", format!("/assistants/{optional}/graph"), None),
        ("GET", format!("/assistants/{optional}/schemas"), None),
        (
            "PATCH",
            format!("/assistants/{optional}"),
            Some(json!({"name": "mutated"})),
        ),
        (
            "POST",
            format!("/assistants/{optional}/versions"),
            Some(json!({})),
        ),
        (
            "POST",
            format!("/assistants/{optional}/latest"),
            Some(json!({"version": 1})),
        ),
    ] {
        let (s, body) = call(r, method, &uri, body).await;
        assert_eq!(s, StatusCode::NOT_FOUND, "{method} {uri}: {s} {body}");
    }
    let (s, _) = enable(r, "nested", false).await;
    assert_eq!(s, StatusCode::OK);
    let (s, body) = call(r, "GET", &format!("/assistants/{nested}/subgraphs"), None).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{body}");
    let (s, body) = call(
        r,
        "GET",
        &format!("/assistants/{nested}/subgraphs/child"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{body}");

    let stored = h.app.meta.assistant_get(&optional).await.unwrap();
    assert!(
        stored.is_some(),
        "disable must keep the default assistant row"
    );

    let (s, body) = call(
        r,
        "POST",
        "/assistants",
        Some(json!({"graph_id": "core", "assistant_id": optional})),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{body}");

    let (_, thread) = call(r, "POST", "/threads", Some(json!({}))).await;
    let tid = thread["thread_id"].as_str().unwrap().to_string();
    let (s, body) = call(
        r,
        "POST",
        &format!("/threads/{tid}/runs/wait"),
        Some(json!({"assistant_id": "optional", "input": {"count": 0}})),
    )
    .await;
    assert_ne!(
        s,
        StatusCode::OK,
        "new run by graph id succeeded while disabled: {body}"
    );
    let (s, body) = call(
        r,
        "POST",
        &format!("/threads/{tid}/runs/wait"),
        Some(json!({"assistant_id": custom_id, "input": {"count": 0}})),
    )
    .await;
    assert_ne!(
        s,
        StatusCode::OK,
        "custom assistant run succeeded while graph disabled: {body}"
    );

    let (s, cron) = call(
        r,
        "POST",
        "/runs/crons",
        Some(json!({"assistant_id": optional, "schedule": "0 0 1 1 *", "input": {}})),
    )
    .await;
    assert_eq!(
        s,
        StatusCode::NOT_FOUND,
        "cron create of hidden default succeeded: {cron}"
    );

    let (s, mcp) = call(
        r,
        "POST",
        "/mcp",
        Some(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{mcp}");
    let tools = mcp["result"]["tools"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        !tools.iter().any(|t| t["name"] == "optional"),
        "MCP listed hidden default: {mcp}"
    );
    assert!(
        tools.iter().any(|t| t["name"] == "custom-optional"),
        "MCP omitted custom assistant of a disabled graph: {mcp}"
    );
    let (s, mcp_call) = call(
        r,
        "POST",
        "/mcp",
        Some(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "custom-optional", "arguments": {"count": 0}}})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{mcp_call}");
    assert!(
        mcp_call.get("error").is_some() || mcp_call["result"]["isError"] == true,
        "MCP custom assistant call succeeded while graph disabled: {mcp_call}"
    );

    let (s, unknown) = enable(r, "missing", true).await;
    assert_ne!(s, StatusCode::OK, "{unknown}");
    let (s, broken) = enable(r, "broken", true).await;
    assert_ne!(s, StatusCode::OK, "{broken}");
    assert!(!h.app.graphs.is_active("broken"));
}

#[tokio::test]
async fn in_memory_runtime_activation_hides_disabled_defaults() {
    let h = in_memory(false).await;
    exercise(&h).await;

    let occupied = quantum_agent_api::state::default_assistant_id("optional");
    let mut md = Map::new();
    md.insert("owner".into(), json!("user"));
    let taken = quantum_agent_api::state::new_assistant(
        occupied,
        "core".into(),
        json!({}),
        json!({}),
        md,
        "taken".into(),
        None,
    );
    let version = taken.current_version();
    // optional is disabled, so enable must refuse an occupied non-system UUID
    let _ = h
        .app
        .meta
        .assistant_delete(&quantum_agent_api::state::default_assistant_id("optional"))
        .await;
    h.app
        .meta
        .assistant_create(taken, vec![version])
        .await
        .unwrap();
    let err = h.app.set_graph_active("optional", true).await;
    assert!(err.is_err(), "occupied UUID returned success");
    assert!(!h.app.graphs.is_active("optional"));
}

#[tokio::test]
async fn initially_enable_registers_the_default_assistant_before_serve() {
    let h = in_memory(true).await;
    assert_eq!(h.optional_compiles.load(Ordering::SeqCst), 1);
    let optional = quantum_agent_api::state::default_assistant_id("optional");
    let (s, search) = call(
        &h.router,
        "POST",
        "/assistants/search",
        Some(json!({"graph_id": "optional"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(ids_of(&search), vec![optional]);
}

#[tokio::test]
async fn postgres_runtime_activation_hides_disabled_defaults() {
    let Some((h, uri)) = postgres(false).await else {
        return;
    };
    exercise(&h).await;

    let optional = quantum_agent_api::state::default_assistant_id("optional");
    let compiles = Arc::new(AtomicUsize::new(0));
    let setup = setup(compiles.clone(), false);
    let mut cfg = ServerConfig::postgres(setup.graphs, &uri, 8).await.unwrap();
    cfg.http.app = setup.routes;
    let restarted = harness(cfg, compiles).await;
    let (s, search) = call(
        &restarted.router,
        "POST",
        "/assistants/search",
        Some(json!({"limit": 100})),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        !ids_of(&search).contains(&optional),
        "restart exposed leftover default: {search}"
    );
    let (s, _) = call(
        &restarted.router,
        "GET",
        &format!("/assistants/{optional}"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert!(
        restarted
            .app
            .meta
            .assistant_get(&optional)
            .await
            .unwrap()
            .is_some()
    );
    let (s, search) = call(
        &restarted.router,
        "POST",
        "/assistants/search",
        Some(json!({"limit": 100})),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let custom = search
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "custom-optional")
        .unwrap_or_else(|| panic!("restart omitted custom-optional from search: {search}"));
    let custom_id = custom["assistant_id"].as_str().unwrap().to_string();
    let (s, got) = call(
        &restarted.router,
        "GET",
        &format!("/assistants/{custom_id}"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{got}");
    let (s, mcp) = call(
        &restarted.router,
        "POST",
        "/mcp",
        Some(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{mcp}");
    let tools = mcp["result"]["tools"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        tools.iter().any(|t| t["name"] == "custom-optional"),
        "restart omitted custom-optional from MCP tools/list: {mcp}"
    );
    assert!(
        !tools.iter().any(|t| t["name"] == "optional"),
        "restart listed hidden default on MCP tools/list: {mcp}"
    );
    assert_eq!(
        restarted.optional_compiles.load(Ordering::SeqCst),
        0,
        "listing compiled the dormant optional graph"
    );
    let (s, mcp_call) = call(
        &restarted.router,
        "POST",
        "/mcp",
        Some(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "custom-optional", "arguments": {"count": 0}}})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{mcp_call}");
    assert!(
        mcp_call.get("error").is_some() || mcp_call["result"]["isError"] == true,
        "restart MCP custom assistant call succeeded while graph inactive: {mcp_call}"
    );
}

#[tokio::test]
async fn batch_activation_failure_does_not_partly_enable_graphs() {
    let h = in_memory(false).await;
    let app = &h.app;

    assert!(
        app.set_graphs_active(&["optional", "broken"], true)
            .await
            .is_err()
    );
    assert!(!app.graphs.is_active("optional"));
    assert!(!app.graphs.is_active("broken"));
    assert!(app.assistant("optional").await.unwrap().is_none());
    assert!(
        app.meta
            .assistant_get(&quantum_agent_api::state::default_assistant_id("optional"))
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        app.set_graphs_active(&["optional", "nested"], true).await.unwrap(),
        vec![true, true]
    );
    assert!(app.graphs.is_active("optional"));
    assert!(app.graphs.is_active("nested"));
    assert_eq!(
        app.set_graphs_active(&["optional"], true).await.unwrap(),
        vec![false]
    );

    assert!(
        app.set_graphs_active(&["optional", "missing"], false)
            .await
            .is_err()
    );
    assert!(app.graphs.is_active("optional"));
    assert!(
        app.set_graphs_active(&["optional", "optional"], false)
            .await
            .is_err()
    );
    assert!(app.graphs.is_active("optional"));
}

#[tokio::test]
async fn active_system_default_rejects_destructive_mutations() {
    let h = in_memory(true).await;
    let id = quantum_agent_api::state::default_assistant_id("optional");
    let path = format!("/assistants/{id}");
    let (status, _) = call(&h.router, "DELETE", &path, None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    for body in [
        json!({"name":"renamed"}),
        json!({"graph_id":"core"}),
        json!({"metadata":{"created_by":"user"}}),
        json!({}),
    ] {
        let (status, _) = call(&h.router, "PATCH", &path, Some(body)).await;
        assert_eq!(status, StatusCode::CONFLICT);
    }
    let (status, _) = call(&h.router, "POST", &format!("{path}/latest"), Some(json!({"version":1}))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = call(&h.router, "PATCH", &path, Some(json!({"description":"operator note"}))).await;
    assert_eq!(status, StatusCode::OK);
    let stored = h.app.meta.assistant_get(&id).await.unwrap().unwrap();
    assert_eq!(stored.graph_id, "optional");
    assert_eq!(stored.metadata.get("created_by"), Some(&json!("system")));
}

#[tokio::test]
async fn concurrent_activation_and_default_mutations_preserve_system_default() {
    let h = in_memory(false).await;
    let id = quantum_agent_api::state::default_assistant_id("optional");
    let path = format!("/assistants/{id}");
    let (enable_result, delete_result) = tokio::join!(
        enable(&h.router, "optional", true),
        call(&h.router, "DELETE", &path, None),
    );
    assert_eq!(enable_result.0, StatusCode::OK);
    assert!(matches!(delete_result.0, StatusCode::NOT_FOUND | StatusCode::CONFLICT));
    let stored = h.app.meta.assistant_get(&id).await.unwrap().unwrap();
    assert_eq!(stored.metadata.get("created_by"), Some(&json!("system")));
}

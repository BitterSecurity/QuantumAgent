use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use axum::{
    Extension, Json, Router,
    body::Body,
    extract::Path,
    http::{Request, StatusCode},
    routing::post,
};
use http_body_util::BodyExt;
use quantum_agent::errors::{Fail, fail};
use quantum_agent::graph::Graph;
use quantum_agent_api::{
    App, AppState, CompileOverrides, GraphFactory, ServerConfig, api, launch::Setup,
    meta::{DefaultAssistantChange, MetaStore},
    state::{default_assistant_id, new_assistant},
};
use serde_json::{Map, Value, json};
use tower::ServiceExt;

#[path = "../src/testing.rs"]
mod testing;

async fn assert_default_batch_atomic(meta: &dyn MetaStore) {
    let id = format!("batch-{}", uuid::Uuid::new_v4());
    let seed = new_assistant(id.clone(), "graph".into(), json!({}), json!({}), Map::new(), "seed".into(), Some("before".into()));
    meta.assistant_create(seed.clone(), vec![seed.current_version()]).await.unwrap();
    let before_versions = meta.assistant_versions(&id, &|_| true).await.unwrap().unwrap();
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
    assert_eq!(meta.assistant_versions(&id, &|_| true).await.unwrap().unwrap().len(), before_versions.len());

    meta.assistant_apply_batch(vec![DefaultAssistantChange::SetDescription {
        id: id.clone(), expected_version: seed.version,
        expected_created_at: seed.created_at.clone(), description: Some("after".into()),
    }]).await.unwrap();
    let updated = meta.assistant_get(&id).await.unwrap().unwrap();
    assert_eq!(updated.description.as_deref(), Some("after"));
    assert_eq!(meta.assistant_versions(&id, &|_| true).await.unwrap().unwrap().len(), before_versions.len() + 1);
    meta.assistant_apply_batch(vec![DefaultAssistantChange::SetDescription {
        id: id.clone(), expected_version: updated.version,
        expected_created_at: updated.created_at, description: Some("after".into()),
    }]).await.unwrap();
    assert_eq!(meta.assistant_versions(&id, &|_| true).await.unwrap().unwrap().len(), before_versions.len() + 1);
}

#[tokio::test]
async fn memory_default_assistant_batch_rolls_back_all_versions() {
    assert_default_batch_atomic(&quantum_agent_api::meta::InMemoryMeta::default()).await;
}

async fn request(
    router: &Router,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .body(
            body.map(|value| Body::from(value.to_string()))
                .unwrap_or_else(Body::empty),
        )
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes)))
    };
    (status, value)
}

async fn assert_active_default_is_protected(router: &Router, app: &App, id: &str) {
    let path = format!("/assistants/{id}");
    let (status, _) = request(router, "DELETE", &path, None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    for body in [json!({"name":"renamed"}), json!({"graph_id":"plugin"}), json!({"metadata":{"created_by":"user"}}), json!({})] {
        let (status, _) = request(router, "PATCH", &path, Some(body)).await;
        assert_eq!(status, StatusCode::CONFLICT);
    }
    let (status, _) = request(router, "POST", &format!("{path}/latest"), Some(json!({"version":1}))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, patched) = request(router, "PATCH", &path, Some(json!({"description":"operator note"}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(patched["description"], "operator note");
    let stored = app.meta.assistant_get(id).await.unwrap().unwrap();
    assert_eq!(stored.assistant_id, id);
    assert_eq!(stored.graph_id, "plugin");
    assert_eq!(stored.metadata.get("created_by"), Some(&json!("system")));
}

async fn toggle(
    Extension(app): Extension<App>,
    Path((graph, state)): Path<(String, String)>,
) -> Result<Json<Value>, StatusCode> {
    let active = match state.as_str() {
        "enable" => true,
        "disable" => false,
        _ => return Err(StatusCode::BAD_REQUEST),
    };
    let changed = app
        .set_graph_active(&graph, active)
        .await
        .map_err(|error| error.status)?;
    Ok(Json(
        json!({"graph": graph, "active": active, "changed": changed}),
    ))
}

#[tokio::test]
async fn dormant_graph_toggle_controls_search_and_runs_without_erasing_assistant() {
    let builds = Arc::new(AtomicUsize::new(0));
    let mut setup = Setup::default();
    let core = testing::counter(&["core"], 0);
    setup
        .graph("core", move || core(&CompileOverrides::default()))
        .unwrap();
    let plugin = testing::counter(&["plugin"], 0);
    let plugin_builds = builds.clone();
    setup
        .dormant_graph("plugin", move || {
            plugin_builds.fetch_add(1, Ordering::SeqCst);
            plugin(&CompileOverrides::default())
        })
        .unwrap();
    let app = AppState::new(ServerConfig::in_memory(setup.graphs)).await;
    let routes = Router::new().route("/control/{graph}/{state}", post(toggle));
    let router = api::router(app.clone(), Some(routes));

    assert_eq!(builds.load(Ordering::SeqCst), 0);
    assert_eq!(app.graphs.ids(), vec!["core".to_string()]);
    let (status, found) = request(
        &router,
        "POST",
        "/assistants/search",
        Some(json!({"graph_id":"plugin"})),
    )
    .await;
    assert_eq!((status, found), (StatusCode::OK, json!([])));
    let (status, _) = request(
        &router,
        "POST",
        "/runs/wait",
        Some(json!({"assistant_id":"plugin", "input":{"count":0}})),
    )
    .await;
    assert_ne!(status, StatusCode::OK);

    let (status, result) = request(&router, "POST", "/control/plugin/enable", None).await;
    assert_eq!(
        (status, result["changed"].as_bool()),
        (StatusCode::OK, Some(true))
    );
    assert_eq!(builds.load(Ordering::SeqCst), 1);
    let (_, found) = request(
        &router,
        "POST",
        "/assistants/search",
        Some(json!({"graph_id":"plugin"})),
    )
    .await;
    assert_eq!(found.as_array().unwrap().len(), 1);
    let id = default_assistant_id("plugin");
    assert_eq!(found[0]["assistant_id"].as_str(), Some(id.as_str()));
    let version = found[0]["version"].clone();
    let (status, custom) = request(
        &router,
        "POST",
        "/assistants",
        Some(json!({"graph_id":"plugin", "name":"custom"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let custom_id = custom["assistant_id"].as_str().unwrap().to_string();
    let (status, output) = request(
        &router,
        "POST",
        "/runs/wait",
        Some(json!({"assistant_id":"plugin", "input":{"count":0}})),
    )
    .await;
    assert_eq!(
        (status, output["count"].as_i64()),
        (StatusCode::OK, Some(1))
    );

    let (_, result) = request(&router, "POST", "/control/plugin/enable", None).await;
    assert_eq!(result["changed"], false);
    assert_eq!(builds.load(Ordering::SeqCst), 1);
    let (_, result) = request(&router, "POST", "/control/plugin/disable", None).await;
    assert_eq!(result["changed"], true);
    let (_, found) = request(
        &router,
        "POST",
        "/assistants/search",
        Some(json!({"graph_id":"plugin"})),
    )
    .await;
    assert_eq!(found.as_array().unwrap().len(), 1);
    assert_eq!(found[0]["assistant_id"].as_str(), Some(custom_id.as_str()));
    let (status, count) = request(
        &router,
        "POST",
        "/assistants/count",
        Some(json!({"graph_id":"plugin"})),
    )
    .await;
    assert_eq!((status, count), (StatusCode::OK, json!(1)));
    let (status, found) = request(
        &router,
        "POST",
        "/assistants/search",
        Some(json!({"graph_id":"plugin", "limit":1, "offset":0})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(found.as_array().unwrap().len(), 1);
    assert_eq!(found[0]["assistant_id"].as_str(), Some(custom_id.as_str()));
    assert!(app.meta.assistant_get(&id).await.unwrap().is_some());
    let (status, _) = request(&router, "GET", &format!("/assistants/{id}"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    for (method, suffix, body) in [
        ("PATCH", "", json!({"name":"changed"})),
        ("POST", "/versions", json!({})),
        ("POST", "/latest", json!({"version":1})),
    ] {
        let (status, _) = request(
            &router,
            method,
            &format!("/assistants/{id}{suffix}"),
            Some(body),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "{method} /assistants/{{id}}{suffix}"
        );
    }
    let (status, _) = request(
        &router,
        "POST",
        "/assistants",
        Some(json!({"assistant_id":id, "graph_id":"core", "if_exists":"do_nothing"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = request(&router, "GET", &format!("/assistants/{custom_id}"), None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = request(
        &router,
        "POST",
        "/runs/wait",
        Some(json!({"assistant_id":"plugin", "input":{"count":0}})),
    )
    .await;
    assert_ne!(status, StatusCode::OK);
    let (status, _) = request(
        &router,
        "POST",
        "/runs/wait",
        Some(json!({"assistant_id":custom_id, "input":{"count":0}})),
    )
    .await;
    assert_ne!(status, StatusCode::OK);
    let (_, result) = request(&router, "POST", "/control/plugin/disable", None).await;
    assert_eq!(result["changed"], false);

    let (_, result) = request(&router, "POST", "/control/plugin/enable", None).await;
    assert_eq!(result["changed"], true);
    assert_eq!(builds.load(Ordering::SeqCst), 1);
    let (_, found) = request(
        &router,
        "POST",
        "/assistants/search",
        Some(json!({"graph_id":"plugin"})),
    )
    .await;
    let default = found
        .as_array()
        .unwrap()
        .iter()
        .find(|assistant| assistant["assistant_id"].as_str() == Some(id.as_str()))
        .unwrap();
    assert_eq!(&default["version"], &version);
    assert_active_default_is_protected(&router, &app, &id).await;
}

#[tokio::test]
async fn postgres_search_paginates_after_hiding_disabled_default() {
    let Ok(admin) = std::env::var("LG_PG_URI") else {
        eprintln!("LG_PG_URI not set: skipped");
        return;
    };
    let name = format!("lgs_graph_activation_{}", uuid::Uuid::new_v4().simple());
    let (client, connection) = tokio_postgres::connect(&admin, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    client
        .batch_execute(&format!("CREATE DATABASE {name}"))
        .await
        .unwrap();
    unsafe { std::env::set_var("QUANTUM_AGENT_ALLOW_PG_CHANNEL", "true") };

    let mut setup = Setup::default();
    let plugin = testing::counter(&["plugin"], 0);
    setup
        .dormant_graph("plugin", move || plugin(&CompileOverrides::default()))
        .unwrap();
    let uri = format!("{}/{name}", admin.rsplit_once('/').unwrap().0);
    let app = AppState::new(ServerConfig::postgres(setup.graphs, &uri, 8).await.unwrap()).await;
    assert_default_batch_atomic(app.meta.as_ref()).await;
    let controls = Router::new().route("/control/{graph}/{state}", post(toggle));
    let router = api::router(app.clone(), Some(controls));

    let (status, enabled) = request(&router, "POST", "/control/plugin/enable", None).await;
    assert_eq!(
        (status, enabled["changed"].as_bool()),
        (StatusCode::OK, Some(true))
    );
    let default_id = default_assistant_id("plugin");
    let (status, original) =
        request(&router, "GET", &format!("/assistants/{default_id}"), None).await;
    assert_eq!(status, StatusCode::OK);
    let original_version = original["version"].clone();
    let (status, custom) = request(
        &router,
        "POST",
        "/assistants",
        Some(json!({"graph_id":"plugin", "name":"custom"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let custom_id = custom["assistant_id"].as_str().unwrap();
    let (status, thread) = request(&router, "POST", "/threads", Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK);
    let thread_id = thread["thread_id"].as_str().unwrap();
    let (status, _) = request(
        &router,
        "POST",
        &format!("/threads/{thread_id}/runs/wait"),
        Some(json!({"assistant_id":"plugin", "input":{"count":0}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, disabled) = request(&router, "POST", "/control/plugin/disable", None).await;
    assert_eq!(
        (status, disabled["changed"].as_bool()),
        (StatusCode::OK, Some(true))
    );
    let filter = json!({"graph_id":"plugin", "limit":1, "offset":0});
    let (status, page) = request(&router, "POST", "/assistants/search", Some(filter)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page.as_array().unwrap().len(), 1);
    assert_eq!(page[0]["assistant_id"], custom_id);
    let (status, count) = request(
        &router,
        "POST",
        "/assistants/count",
        Some(json!({"graph_id":"plugin"})),
    )
    .await;
    assert_eq!((status, count), (StatusCode::OK, json!(1)));
    let (status, _) = request(
        &router,
        "POST",
        "/runs/wait",
        Some(json!({"assistant_id":custom_id, "input":{"count":0}})),
    )
    .await;
    assert_ne!(status, StatusCode::OK);

    let (status, enabled) = request(&router, "POST", "/control/plugin/enable", None).await;
    assert_eq!(
        (status, enabled["changed"].as_bool()),
        (StatusCode::OK, Some(true))
    );
    let (status, restored) =
        request(&router, "GET", &format!("/assistants/{default_id}"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(restored["version"], original_version);
    let (status, history) = request(
        &router,
        "POST",
        &format!("/threads/{thread_id}/history"),
        Some(json!({"limit":10})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        history
            .as_array()
            .unwrap()
            .iter()
            .any(|state| state["values"]["count"] == 1)
    );
    assert_active_default_is_protected(&router, &app, &default_id).await;
}

#[tokio::test]
async fn concurrent_activation_delete_and_patch_preserve_default() {
    let mut setup = Setup::default();
    let plugin = testing::counter(&["plugin"], 0);
    setup.dormant_graph("plugin", move || plugin(&CompileOverrides::default())).unwrap();
    let app = AppState::new(ServerConfig::in_memory(setup.graphs)).await;
    let controls = Router::new().route("/control/{graph}/{state}", post(toggle));
    let router = api::router(app.clone(), Some(controls));
    let id = default_assistant_id("plugin");
    let path = format!("/assistants/{id}");
    let (enable, delete) = tokio::join!(
        request(&router, "POST", "/control/plugin/enable", None),
        request(&router, "DELETE", &path, None),
    );
    assert_eq!(enable.0, StatusCode::OK);
    assert!(matches!(delete.0, StatusCode::NOT_FOUND | StatusCode::CONFLICT));
    assert!(app.assistant("plugin").await.unwrap().is_some());

    request(&router, "POST", "/control/plugin/disable", None).await;
    let (patch, enable) = tokio::join!(
        request(&router, "PATCH", &path, Some(json!({"description":"raced"}))),
        request(&router, "POST", "/control/plugin/enable", None),
    );
    assert_eq!(enable.0, StatusCode::OK);
    assert!(matches!(patch.0, StatusCode::NOT_FOUND | StatusCode::OK));
    let stored = app.assistant("plugin").await.unwrap().unwrap();
    assert_eq!(stored.assistant_id, id);
    assert_eq!(stored.metadata.get("created_by"), Some(&json!("system")));
}

#[tokio::test]
async fn failed_first_activation_keeps_graph_hidden_and_leaves_no_default_assistant() {
    let mut setup = Setup::default();
    setup
        .dormant_graph("broken", || -> Result<Graph, Fail> {
            Err(fail("ValueError", "graph setup failed"))
        })
        .unwrap();
    let app = AppState::new(ServerConfig::in_memory(setup.graphs)).await;
    assert!(app.set_graph_active("broken", true).await.is_err());
    assert!(!app.graphs.is_active("broken"));
    assert!(
        app.meta
            .assistant_get(&default_assistant_id("broken"))
            .await
            .unwrap()
            .is_none()
    );
    assert!(!app.set_graph_active("broken", false).await.unwrap());
}

#[tokio::test]
async fn batch_activation_failure_does_not_partly_enable_graphs() {
    let mut setup = Setup::default();
    let ready = testing::counter(&["ready"], 0);
    setup
        .dormant_graph("ready", move || ready(&CompileOverrides::default()))
        .unwrap();
    let other = testing::counter(&["other"], 0);
    setup
        .dormant_graph("other", move || other(&CompileOverrides::default()))
        .unwrap();
    setup
        .dormant_graph("broken", || -> Result<Graph, Fail> {
            Err(fail("ValueError", "graph setup failed"))
        })
        .unwrap();
    let app = AppState::new(ServerConfig::in_memory(setup.graphs)).await;

    assert!(
        app.set_graphs_active(&["ready", "broken"], true)
            .await
            .is_err()
    );
    assert!(!app.graphs.is_active("ready"));
    assert!(!app.graphs.is_active("broken"));
    assert!(app.assistant("ready").await.unwrap().is_none());
    assert!(
        app.meta
            .assistant_get(&default_assistant_id("ready"))
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        app.set_graphs_active(&["ready", "other"], true).await.unwrap(),
        vec![true, true]
    );
    assert!(app.graphs.is_active("ready"));
    assert!(app.graphs.is_active("other"));
    assert_eq!(
        app.set_graphs_active(&["ready"], true).await.unwrap(),
        vec![false]
    );

    assert!(
        app.set_graphs_active(&["ready", "missing"], false)
            .await
            .is_err()
    );
    assert!(app.graphs.is_active("ready"));
    assert!(
        app.set_graphs_active(&["ready", "ready"], false)
            .await
            .is_err()
    );
    assert!(app.graphs.is_active("ready"));
}

#[tokio::test]
async fn initially_enabled_graph_is_registered_with_its_default_assistant() {
    let mut setup = Setup::default();
    let graph = testing::counter(&["ready"], 0);
    setup
        .dormant_graph("ready", move || graph(&CompileOverrides::default()))
        .unwrap();
    setup.initially_enable("ready").unwrap();
    let app = AppState::new(ServerConfig::in_memory(setup.graphs)).await;
    assert!(app.graphs.is_active("ready"));
    assert!(app.assistant("ready").await.unwrap().is_some());
}

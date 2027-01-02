//! The Thread API keeps a saved conversation visible to its authenticated owner
//! across a metadata edit, a page boundary, and a new server instance.

use std::collections::HashSet;
use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
    response::Response,
};
use http_body_util::BodyExt;
use quantum_agent_api::{
    App, AppState, Auth, AuthError, AuthUser, GraphRegistry, Handled, InMemoryMeta, MetaStore,
    ServerConfig, model::Thread,
};
use serde_json::{Value, json};
use tower::ServiceExt;

fn owner_auth() -> Auth {
    Auth::new()
        .authenticate(|request| async move {
            match request.header("x-test-principal") {
                Some("alice") => Ok(AuthUser::new("alice")),
                Some("bob") => Ok(AuthUser::new("bob")),
                _ => Err(AuthError::new(StatusCode::UNAUTHORIZED, None)),
            }
        })
        .on("threads", "delete", |_, value| async move {
            Ok(Handled::deny(value))
        })
        .on("threads", "*", |context, value| async move {
            Ok(Handled::filter(
                value,
                json!({"owner": context.user.identity}),
            ))
        })
}

async fn call(
    router: &Router,
    method: &str,
    uri: &str,
    principal: Option<&str>,
    body: Option<Value>,
    if_match: Option<&str>,
) -> Response {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json");
    if let Some(principal) = principal {
        request = request.header("x-test-principal", principal);
    }
    if let Some(tag) = if_match {
        request = request.header("if-match", tag);
    }
    router
        .clone()
        .oneshot(
            request
                .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn json_body(response: Response) -> Value {
    serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap()
}

async fn read_page(router: &Router, principal: &str, offset: usize) -> (Vec<String>, bool) {
    let response = call(
        router,
        "POST",
        "/threads/search",
        Some(principal),
        Some(json!({"limit": 100, "offset": offset, "sort_by": "updated_at"})),
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let more = response.headers().contains_key("x-pagination-next");
    let rows = json_body(response).await;
    let ids = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["thread_id"].as_str().unwrap().to_owned())
        .collect();
    (ids, more)
}

struct Seeded {
    ids: Vec<String>,
    target: String,
    tag: String,
}

async fn exercise(app: &App, router: &Router) -> Seeded {
    let mut alice_ids = HashSet::new();
    let mut ids = Vec::new();
    let mut bob_id = String::new();
    for index in 0..103 {
        let id = uuid::Uuid::new_v4().to_string();
        let owner = if index == 101 { "bob" } else { "alice" };
        let mut thread = Thread::new(
            id.clone(),
            serde_json::from_value(json!({"owner": owner, "title": "same title"})).unwrap(),
        );
        thread.created_at = "2027-01-02T00:00:00Z".into();
        thread.updated_at = "2027-01-02T00:00:00Z".into();
        app.meta.thread_put(thread).await.unwrap();
        if owner == "alice" {
            alice_ids.insert(id.clone());
        } else {
            bob_id = id.clone();
        }
        ids.push(id);
    }
    let target = ids[0].clone();
    let uri = format!("/threads/{target}");
    assert_eq!(
        call(router, "GET", &uri, None, None, None).await.status(),
        StatusCode::UNAUTHORIZED
    );
    let hidden = call(router, "GET", &uri, Some("bob"), None, None).await;
    assert_eq!(hidden.status(), StatusCode::NOT_FOUND);
    assert!(!hidden.headers().contains_key("etag"));
    let missing = call(
        router,
        "GET",
        &format!("/threads/{}", uuid::Uuid::new_v4()),
        Some("alice"),
        None,
        None,
    )
    .await;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    assert!(!missing.headers().contains_key("etag"));
    let initial = call(router, "GET", &uri, Some("alice"), None, None).await;
    assert_eq!(initial.status(), StatusCode::OK);
    let old_tag = initial.headers()["etag"].to_str().unwrap().to_owned();
    let original = json_body(initial).await;
    assert_eq!(original["thread_id"], target);
    assert_eq!(original["metadata"]["title"], "same title");
    let state_uri = format!("{uri}/state");
    let state = call(router, "GET", &state_uri, Some("alice"), None, None).await;
    assert_eq!(state.status(), StatusCode::OK);
    let state = json_body(state).await;
    assert_eq!(state.get("checkpoint"), Some(&Value::Null));
    assert_eq!(state.get("checkpoint_id"), Some(&Value::Null));
    assert!(state.get("values").is_some_and(Value::is_object));
    assert_eq!(
        call(router, "GET", &state_uri, Some("bob"), None, None)
            .await
            .status(),
        StatusCode::NOT_FOUND
    );

    assert_eq!(
        call(
            router,
            "PATCH",
            &uri,
            Some("bob"),
            Some(json!({"metadata": {"title": "foreign"}})),
            Some(&old_tag),
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call(
            router,
            "PATCH",
            &uri,
            Some("alice"),
            Some(json!({"metadata": {"title": "updated"}})),
            Some(&old_tag),
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(
        call(
            router,
            "PATCH",
            &uri,
            Some("alice"),
            Some(json!({"metadata": {"title": "stale"}})),
            Some(&old_tag),
        )
        .await
        .status(),
        StatusCode::PRECONDITION_FAILED
    );
    assert_eq!(
        call(router, "DELETE", &uri, Some("alice"), None, None)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    let latest = call(router, "GET", &uri, Some("alice"), None, None).await;
    assert_eq!(latest.status(), StatusCode::OK);
    let tag = latest.headers()["etag"].to_str().unwrap().to_owned();
    assert_ne!(tag, old_tag);
    assert_eq!(json_body(latest).await["metadata"]["title"], "updated");

    let (first, first_more) = read_page(router, "alice", 0).await;
    let (second, second_more) = read_page(router, "alice", 100).await;
    let (after, after_more) = read_page(router, "alice", 102).await;
    assert_eq!((first.len(), second.len(), after.len()), (100, 2, 0));
    assert!(first_more);
    assert!(!second_more && !after_more);
    let found: HashSet<_> = first.into_iter().chain(second).collect();
    assert_eq!(found, alice_ids);
    let (bob, bob_more) = read_page(router, "bob", 0).await;
    assert_eq!(bob, [bob_id]);
    assert!(!bob_more);
    assert_eq!(
        call(
            router,
            "POST",
            "/threads/search",
            None,
            Some(json!({"limit": 100})),
            None,
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );
    Seeded { ids, target, tag }
}

#[tokio::test]
async fn memory_owner_readback() {
    let store: Arc<dyn MetaStore> = Arc::new(InMemoryMeta::default());
    let mut config = ServerConfig::in_memory(GraphRegistry::new()).with_auth(owner_auth());
    config.meta = store;
    let (app, routes) = AppState::build(config).await;
    let router = quantum_agent_api::api::router(app.clone(), routes);
    let seeded = exercise(&app, &router).await;
    for id in seeded.ids {
        app.meta.thread_delete(&id).await.unwrap();
    }
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_owner_readback_survives_new_server() {
    let (Ok(admin), Ok(redis)) = (
        std::env::var("LG_PG_URI"),
        std::env::var("LG_REDIS_URI"),
    ) else {
        eprintln!("LG_PG_URI / LG_REDIS_URI missing, skipping production owner readback");
        return;
    };
    // Each integration-test binary owns its deployment. A fresh database avoids
    // unrelated Threads entering the owner-scoped pagination result, and a
    // distinct Redis prefix avoids claiming another test's deployment channel.
    let name = format!("qa_owner_{}", uuid::Uuid::new_v4().simple());
    let (client, connection) = tokio_postgres::connect(&admin, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    client
        .batch_execute(&format!("CREATE DATABASE {name}"))
        .await
        .unwrap();
    let uri = format!("{}/{name}", admin.rsplit_once('/').unwrap().0);
    // The other test in this binary is in memory and does not read Redis env.
    // The deployment prefix stays the same for the two server instances below.
    unsafe {
        std::env::set_var("REDIS_URI", redis);
        std::env::set_var("REDIS_KEY_PREFIX", format!("{name}:"));
    }
    let first = ServerConfig::postgres(GraphRegistry::new(), &uri, 8)
        .await
        .unwrap()
        .with_auth(owner_auth());
    let (app, routes) = AppState::build(first).await;
    let router = quantum_agent_api::api::router(app.clone(), routes);
    let seeded = exercise(&app, &router).await;
    drop(router);
    drop(app);

    let second = ServerConfig::postgres(GraphRegistry::new(), &uri, 8)
        .await
        .unwrap()
        .with_auth(owner_auth());
    let (app, routes) = AppState::build(second).await;
    let router = quantum_agent_api::api::router(app.clone(), routes);
    let uri = format!("/threads/{}", seeded.target);
    let read = call(&router, "GET", &uri, Some("alice"), None, None).await;
    assert_eq!(read.status(), StatusCode::OK);
    assert_eq!(read.headers()["etag"].to_str().unwrap(), seeded.tag);
    let thread = json_body(read).await;
    assert_eq!(thread["thread_id"], seeded.target);
    assert_eq!(thread["metadata"]["title"], "updated");
    assert_eq!(
        call(&router, "GET", &uri, Some("bob"), None, None)
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    let state = call(
        &router,
        "GET",
        &format!("{uri}/state"),
        Some("alice"),
        None,
        None,
    )
    .await;
    assert_eq!(state.status(), StatusCode::OK);
    let state = json_body(state).await;
    assert_eq!(state.get("checkpoint"), Some(&Value::Null));
    assert_eq!(state.get("checkpoint_id"), Some(&Value::Null));
    for id in seeded.ids {
        app.meta.thread_delete(&id).await.unwrap();
    }
}

//! Lost-update protection on the individual thread resource.
mod common;

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use quantum_agent_api::{
    AppState, Encryption, InMemoryMeta, MetaStore, ServerConfig,
    meta::ThreadUpdate,
    model::{Thread, ThreadTtl},
};
use serde_json::json;
use std::sync::Arc;
use tower::ServiceExt;

async fn patch(r: &Router, uri: &str, conditions: &[&str], title: &str) -> StatusCode {
    let mut req = Request::patch(uri).header("content-type", "application/json");
    for tag in conditions {
        req = req.header("if-match", *tag);
    }
    let body = json!({"metadata":{"title":title}}).to_string();
    r.clone()
        .oneshot(req.body(Body::from(body)).unwrap())
        .await
        .unwrap()
        .status()
}

async fn tag(r: &Router, uri: &str) -> String {
    let res = common::send(r, "GET", uri, None).await;
    assert_eq!(res.status(), StatusCode::OK);
    res.headers()["etag"].to_str().unwrap().to_owned()
}

async fn exercise(store: Arc<dyn MetaStore>, encrypted: bool) {
    let mut config = ServerConfig::in_memory(common::graphs());
    config.meta = store.clone();
    if encrypted {
        // Reversible test codec. The wrapped backend must never see rejected edits.
        config.encryption = Some(Arc::new(
            Encryption::new()
                .encrypt_json(|_, m| {
                    Ok(m.into_iter()
                        .map(|(k, v)| (k, json!(v.to_string())))
                        .collect())
                })
                .decrypt_json(|_, m| {
                    Ok(m.into_iter()
                        .map(|(k, v)| (k, serde_json::from_str(v.as_str().unwrap()).unwrap()))
                        .collect())
                }),
        ));
    }
    let (app, routes) = AppState::build(config).await;
    let router = quantum_agent_api::api::router(app.clone(), routes);
    let id = uuid::Uuid::new_v4().to_string();
    let uri = format!("/threads/{id}");
    let mut thread = Thread::new(id.clone(), Default::default());
    thread.metadata.insert("title".into(), json!("original"));
    thread.values = Some(json!({"saved":"history 📚"}));
    thread.ttl = ThreadTtl::parse(&json!({"ttl":60})).unwrap();
    app.meta.thread_put(thread).await.unwrap();
    let old = tag(&router, &uri).await;
    let get_raw =
        || async { serde_json::to_value(store.thread_get(&id).await.unwrap().unwrap()).unwrap() };
    let before = get_raw().await;
    if encrypted {
        assert_ne!(before["metadata"]["title"], "original");
    }
    let refused = app
        .meta
        .thread_modify_if(&id, &mut |t| {
            assert_eq!(t.metadata["title"], "original");
            t.values = None;
            t.metadata.clear();
            t.ttl = None;
            false
        })
        .await
        .unwrap();
    assert!(matches!(refused, ThreadUpdate::Rejected));
    assert_eq!(get_raw().await, before);
    assert_eq!(
        patch(&router, &uri, &[&format!("W/{old}")], "weak").await,
        StatusCode::PRECONDITION_FAILED
    );
    assert_eq!(
        patch(&router, &uri, &["bad"], "invalid").await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(get_raw().await, before);
    let conditions = [old.as_str()];
    let (left, right) = tokio::join!(
        patch(&router, &uri, &conditions, "one"),
        patch(&router, &uri, &conditions, "two")
    );
    assert!(
        matches!((left.as_u16(), right.as_u16()), (200, 412) | (412, 200)),
        "{left} {right}"
    );
    let current = tag(&router, &uri).await;
    assert_ne!(old, current);
    let won = get_raw().await;
    assert_eq!(
        patch(&router, &uri, &conditions, "stale").await,
        StatusCode::PRECONDITION_FAILED
    );
    assert_eq!(get_raw().await, won);
    let saved = app.meta.thread_get(&id).await.unwrap().unwrap();
    assert_eq!(
        saved.metadata["title"],
        if left.is_success() { "one" } else { "two" }
    );
    assert_eq!(saved.values.unwrap()["saved"], "history 📚");
    assert_eq!(
        patch(&router, &uri, &["\"a,b\", W/\"x\"", &current], "list").await,
        StatusCode::OK
    );
    assert_eq!(
        patch(&router, &uri, &["*"], "present").await,
        StatusCode::OK
    );
    assert_eq!(patch(&router, &uri, &[], "legacy").await, StatusCode::OK);
    app.meta.thread_delete(&id).await.unwrap();
    assert_eq!(
        patch(&router, &uri, &["*"], "missing").await,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn memory() {
    exercise(Arc::new(InMemoryMeta::default()), false).await;
    exercise(Arc::new(InMemoryMeta::default()), true).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres() {
    let Ok(uri) = std::env::var("LG_PG_URI") else {
        eprintln!("LG_PG_URI missing, skipping postgres");
        return;
    };
    let store = Arc::new(
        quantum_agent_api::pg::PgMeta::connect(&uri, 3)
            .await
            .unwrap(),
    );
    exercise(store.clone(), false).await;
    exercise(store.clone(), true).await;
    let (conn, driver) = tokio_postgres::connect(&uri, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(driver);
    let id = uuid::Uuid::new_v4().to_string();
    store
        .thread_put(Thread::new(id.clone(), Default::default()))
        .await
        .unwrap();
    let version = || async {
        conn.query_one(
            "SELECT xmin::text FROM lgs_thread WHERE thread_id = $1",
            &[&id],
        )
        .await
        .unwrap()
        .get::<_, String>(0)
    };
    let before = version().await;
    assert!(matches!(
        store.thread_modify_if(&id, &mut |_| false).await.unwrap(),
        ThreadUpdate::Rejected
    ));
    assert_eq!(before, version().await);
    store.thread_delete(&id).await.unwrap();
}

#[tokio::test]
async fn changed_metadata_with_the_same_timestamp_and_lost_access() {
    use quantum_agent_api::{Auth, AuthUser, Handled};
    let auth = Auth::new()
        .authenticate(|_| async { Ok(AuthUser::new("reader")) })
        .on("threads", "*", |_, value| async move {
            Ok(Handled::filter(value, json!({"owner":"reader"})))
        });
    let cfg = ServerConfig::in_memory(common::graphs()).with_auth(auth);
    let (app, routes) = AppState::build(cfg).await;
    let r = quantum_agent_api::api::router(app.clone(), routes);
    let id = uuid::Uuid::new_v4().to_string();
    let uri = format!("/threads/{id}");
    let mut thread = Thread::new(id.clone(), Default::default());
    thread.metadata.insert("owner".into(), json!("reader"));
    app.meta.thread_put(thread.clone()).await.unwrap();
    let original = tag(&r, &uri).await;
    thread.metadata.insert("title".into(), json!("new"));
    app.meta.thread_put(thread.clone()).await.unwrap();
    assert_eq!(
        patch(&r, &uri, &[&original], "discard").await,
        StatusCode::PRECONDITION_FAILED
    );
    let latest = tag(&r, &uri).await;
    thread.metadata.insert("owner".into(), json!("other"));
    app.meta.thread_put(thread.clone()).await.unwrap();
    assert_eq!(
        patch(&r, &uri, &[&latest], "discard").await,
        StatusCode::NOT_FOUND
    );
    let denied = common::send(&r, "GET", &uri, None).await;
    assert_eq!(denied.status(), StatusCode::NOT_FOUND);
    assert!(!denied.headers().contains_key("etag"));
    assert_eq!(
        app.meta.thread_get(&id).await.unwrap().unwrap().metadata,
        thread.metadata
    );
}

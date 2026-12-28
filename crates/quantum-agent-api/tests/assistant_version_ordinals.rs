//! Existing PostgreSQL rows survive the version-key upgrade, while imported
//! duplicate visible versions retain their source ordinal and first match.

use quantum_agent_api::meta::{MetaStore, SetLatest};
use quantum_agent_api::model::AssistantVersion;
use quantum_agent_api::pg::PgMeta;
use quantum_agent_api::state::new_assistant;
use quantum_agent_api::{GraphRegistry, ServerConfig};
use serde_json::{Map, json};
use tower::ServiceExt;

async fn connect(uri: &str) -> tokio_postgres::Client {
    let (client, connection) = tokio_postgres::connect(uri, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    client
}

async fn disposable_database() -> Option<String> {
    let Ok(admin) = std::env::var("LG_PG_URI") else {
        eprintln!("LG_PG_URI not set: PostgreSQL version upgrade test skipped");
        return None;
    };
    let name = format!("lgs_av_{}", uuid::Uuid::new_v4().simple());
    connect(&admin)
        .await
        .batch_execute(&format!("CREATE DATABASE {name}"))
        .await
        .unwrap();
    let mut uri = url::Url::parse(&admin).unwrap();
    uri.set_path(&name);
    Some(uri.to_string())
}

fn names(rows: Vec<AssistantVersion>) -> Vec<String> {
    rows.into_iter().map(|row| row.name).collect()
}

#[tokio::test]
async fn postgres_upgrade_keeps_existing_row_and_imports_duplicate_ordinals() {
    let Some(uri) = disposable_database().await else {
        return;
    };
    let id = uuid::Uuid::new_v4().to_string();
    let assistant = new_assistant(
        id.clone(),
        "graph".into(),
        json!({}),
        json!({}),
        Map::new(),
        "current".into(),
        None,
    );
    let mut first = assistant.current_version();
    first.name = "first-v1".into();
    let meta = PgMeta::connect(&uri, 2).await.unwrap();
    meta.assistant_create(assistant.clone(), vec![first.clone()])
        .await
        .unwrap();
    drop(meta);

    // Emulate the exact old version key and migration ledger in a disposable
    // database containing a real assistant/version row, then reopen it.
    let db = connect(&uri).await;
    db.batch_execute(
        "BEGIN;
         ALTER TABLE lgs_assistant_version DROP CONSTRAINT lgs_assistant_version_pkey;
         ALTER TABLE lgs_assistant_version DROP COLUMN ordinal;
         ALTER TABLE lgs_assistant_version ADD CONSTRAINT lgs_assistant_version_pkey PRIMARY KEY (assistant_id, version);
         DELETE FROM lgs_migrations WHERE v = (SELECT MAX(v) FROM lgs_migrations);
         COMMIT;",
    ).await.unwrap();
    let old_payload: serde_json::Value = db
        .query_one(
            "SELECT data FROM lgs_assistant_version WHERE assistant_id=$1 AND version=1",
            &[&id],
        )
        .await
        .unwrap()
        .get(0);
    let old_digest: String = db
        .query_one(
            "SELECT md5(data::text) FROM lgs_assistant_version WHERE assistant_id=$1 AND version=1",
            &[&id],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(old_payload["name"], "first-v1");

    let meta = PgMeta::connect(&uri, 2).await.unwrap();
    let upgraded = db
        .query_one(
            "SELECT ordinal, data FROM lgs_assistant_version WHERE assistant_id=$1 AND version=1",
            &[&id],
        )
        .await
        .unwrap();
    assert_eq!(upgraded.get::<_, i64>(0), 0);
    assert_eq!(upgraded.get::<_, serde_json::Value>(1), old_payload);
    let new_digest: String = db.query_one(
        "SELECT md5(data::text) FROM lgs_assistant_version WHERE assistant_id=$1 AND version=1 AND ordinal=0",
        &[&id],
    ).await.unwrap().get(0);
    assert_eq!(new_digest, old_digest);
    eprintln!(
        "PostgreSQL old unique row JSON md5 before/after migration: {old_digest} / {new_digest}"
    );
    db.execute(
        "DELETE FROM lgs_migrations WHERE v = (SELECT MAX(v) FROM lgs_migrations)",
        &[],
    )
    .await
    .unwrap();
    let replayed = PgMeta::connect(&uri, 2).await.unwrap();
    drop(replayed);
    assert_eq!(db.query_one(
        "SELECT md5(data::text) FROM lgs_assistant_version WHERE assistant_id=$1 AND version=1 AND ordinal=0",
        &[&id],
    ).await.unwrap().get::<_, String>(0), old_digest, "migration replay changed old data");
    meta.assistant_create(assistant.clone(), vec![first.clone()])
        .await
        .unwrap();
    let count: i64 = db
        .query_one(
            "SELECT count(*) FROM lgs_assistant_version WHERE assistant_id=$1",
            &[&id],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(count, 1, "retry of native create duplicated the old row");

    let mut native_v2 = first.clone();
    native_v2.version = 2;
    native_v2.name = "native-v2".into();
    meta.assistant_create(assistant.clone(), vec![native_v2.clone(), first.clone()])
        .await
        .unwrap();
    meta.assistant_create(assistant.clone(), vec![first.clone(), native_v2.clone()])
        .await
        .unwrap();
    let native_count: i64 = db
        .query_one(
            "SELECT count(*) FROM lgs_assistant_version WHERE assistant_id=$1",
            &[&id],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(
        native_count, 2,
        "reordered unique-version retry duplicated rows"
    );

    let mut later = first.clone();
    later.name = "later-v1".into();
    let mut v2 = first.clone();
    v2.version = 3;
    v2.name = "v3".into();
    for (ordinal, version) in [(7_i64, &later), (3_i64, &v2)] {
        db.execute(
            "INSERT INTO lgs_assistant_version (assistant_id, version, ordinal, data) VALUES ($1,$2,$3,$4::text::jsonb)",
            &[&id, &(version.version as i32), &ordinal, &serde_json::to_string(version).unwrap()],
        ).await.unwrap();
    }
    meta.assistant_create(assistant.clone(), vec![first.clone(), later.clone()])
        .await
        .unwrap();
    assert_eq!(
        db.query_one(
            "SELECT count(*) FROM lgs_assistant_version WHERE assistant_id=$1",
            &[&id],
        )
        .await
        .unwrap()
        .get::<_, i64>(0),
        4,
        "create retry appended a source row at a new ordinal"
    );
    assert_eq!(
        names(
            meta.assistant_versions(&id, &|_| true)
                .await
                .unwrap()
                .unwrap()
        ),
        vec!["v3", "native-v2", "first-v1", "later-v1"]
    );
    let SetLatest::Set(selected) = meta.assistant_set_latest(&id, 1, &|_| true).await.unwrap()
    else {
        panic!("first historical version was not selectable");
    };
    assert_eq!(selected.name, "first-v1");
    drop(meta);

    let reopened = PgMeta::connect(&uri, 2).await.unwrap();
    assert_eq!(
        names(
            reopened
                .assistant_versions(&id, &|_| true)
                .await
                .unwrap()
                .unwrap()
        ),
        vec!["v3", "native-v2", "first-v1", "later-v1"]
    );
    let mut config = ServerConfig::in_memory(GraphRegistry::new());
    config.meta = std::sync::Arc::new(PgMeta::connect(&uri, 2).await.unwrap());
    let router = quantum_agent_api::app(config).await;
    let request = axum::http::Request::builder()
        .method("POST")
        .uri(format!("/assistants/{id}/versions"))
        .header("content-type", "application/json")
        .body(axum::body::Body::from("{}"))
        .unwrap();
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let body = http_body_util::BodyExt::collect(response.into_body())
        .await
        .unwrap()
        .to_bytes();
    let versions: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let api_names: Vec<_> = versions
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["name"].as_str().unwrap())
        .collect();
    assert_eq!(api_names, ["v3", "native-v2", "first-v1", "later-v1"]);
    assert_eq!(
        db.query_one(
            "SELECT count(*) FROM lgs_assistant_version WHERE assistant_id=$1",
            &[&id]
        )
        .await
        .unwrap()
        .get::<_, i64>(0),
        4
    );

    let second_id = uuid::Uuid::new_v4().to_string();
    let second = new_assistant(
        second_id.clone(),
        "graph".into(),
        json!({}),
        json!({}),
        Map::new(),
        "current".into(),
        None,
    );
    let mut duplicate = second.current_version();
    duplicate.name = "first".into();
    let mut later_duplicate = duplicate.clone();
    later_duplicate.name = "later".into();
    for _ in 0..2 {
        reopened
            .assistant_create(
                second.clone(),
                vec![duplicate.clone(), later_duplicate.clone()],
            )
            .await
            .unwrap();
    }
    assert_eq!(
        names(
            reopened
                .assistant_versions(&second_id, &|_| true)
                .await
                .unwrap()
                .unwrap()
        ),
        vec!["first", "later"]
    );
    assert_eq!(
        db.query_one(
            "SELECT count(*) FROM lgs_assistant_version WHERE assistant_id=$1",
            &[&second_id]
        )
        .await
        .unwrap()
        .get::<_, i64>(0),
        2
    );

    // A@0 and B@1 cannot become A,A,B without changing stored source order.
    // Reject this request and roll back the assistant UPSERT with it.
    let mut changed_current = second.clone();
    changed_current.name = "changed-current".into();
    assert!(
        reopened
            .assistant_create(
                changed_current,
                vec![
                    duplicate.clone(),
                    duplicate.clone(),
                    later_duplicate.clone()
                ],
            )
            .await
            .is_err()
    );
    assert_eq!(
        names(
            reopened
                .assistant_versions(&second_id, &|_| true)
                .await
                .unwrap()
                .unwrap()
        ),
        vec!["first", "later"]
    );
    assert_eq!(
        serde_json::to_value(reopened.assistant_get(&second_id).await.unwrap().unwrap()).unwrap(),
        serde_json::to_value(&second).unwrap(),
        "failed history check committed the assistant UPSERT"
    );

    // A,B,A is a compatible append, and retrying it changes no rows.
    for _ in 0..2 {
        reopened
            .assistant_create(
                second.clone(),
                vec![
                    duplicate.clone(),
                    later_duplicate.clone(),
                    duplicate.clone(),
                ],
            )
            .await
            .unwrap();
    }
    assert_eq!(
        names(
            reopened
                .assistant_versions(&second_id, &|_| true)
                .await
                .unwrap()
                .unwrap()
        ),
        vec!["first", "later", "first"]
    );
    let ordinals: Vec<i64> = db.query(
        "SELECT ordinal FROM lgs_assistant_version WHERE assistant_id=$1 AND version=1 ORDER BY ordinal",
        &[&second_id],
    ).await.unwrap().into_iter().map(|row| row.get(0)).collect();
    assert_eq!(ordinals, [0, 1, 2]);
    assert_eq!(
        serde_json::to_value(reopened.assistant_get(&second_id).await.unwrap().unwrap()).unwrap(),
        serde_json::to_value(&second).unwrap(),
        "assistant upsert committed without the requested duplicate version"
    );
    let mut partial_v2 = duplicate.clone();
    partial_v2.version = 2;
    partial_v2.name = "partial-v2".into();
    reopened
        .assistant_create(second.clone(), vec![partial_v2])
        .await
        .unwrap();
    assert_eq!(
        names(
            reopened
                .assistant_versions(&second_id, &|_| true)
                .await
                .unwrap()
                .unwrap()
        ),
        vec!["partial-v2", "first", "later", "first"]
    );

    let third_id = uuid::Uuid::new_v4().to_string();
    let third = new_assistant(
        third_id.clone(),
        "graph".into(),
        json!({}),
        json!({}),
        Map::new(),
        "current".into(),
        None,
    );
    let mut a = third.current_version();
    a.name = "A".into();
    let mut b = a.clone();
    b.name = "B".into();
    let mut c = a.clone();
    c.name = "C".into();
    reopened
        .assistant_create(third.clone(), vec![a.clone()])
        .await
        .unwrap();
    db.execute(
        "INSERT INTO lgs_assistant_version (assistant_id, version, ordinal, data) VALUES ($1,1,7,$2::text::jsonb)",
        &[&third_id, &serde_json::to_string(&b).unwrap()],
    ).await.unwrap();
    for _ in 0..2 {
        reopened
            .assistant_create(third.clone(), vec![a.clone(), b.clone(), c.clone()])
            .await
            .unwrap();
    }
    let ordinals: Vec<i64> = db.query(
        "SELECT ordinal FROM lgs_assistant_version WHERE assistant_id=$1 AND version=1 ORDER BY ordinal",
        &[&third_id],
    ).await.unwrap().into_iter().map(|row| row.get(0)).collect();
    assert_eq!(
        ordinals,
        [0, 7, 8],
        "new C was dropped or occupied a source ordinal"
    );
    drop(reopened);

    let after_restart = PgMeta::connect(&uri, 2).await.unwrap();
    assert_eq!(
        names(
            after_restart
                .assistant_versions(&third_id, &|_| true)
                .await
                .unwrap()
                .unwrap()
        ),
        vec!["A", "B", "C"]
    );
    let mut config = ServerConfig::in_memory(GraphRegistry::new());
    config.meta = std::sync::Arc::new(after_restart);
    let router = quantum_agent_api::app(config).await;
    let request = axum::http::Request::builder()
        .method("POST")
        .uri(format!("/assistants/{third_id}/versions"))
        .header("content-type", "application/json")
        .body(axum::body::Body::from("{}"))
        .unwrap();
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let body = http_body_util::BodyExt::collect(response.into_body())
        .await
        .unwrap()
        .to_bytes();
    let versions: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let api_names: Vec<_> = versions
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["name"].as_str().unwrap())
        .collect();
    assert_eq!(api_names, ["A", "B", "C"]);
}

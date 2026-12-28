//! Dev-state JSON is a development restart format, not a PostgreSQL backup.

use quantum_agent_api::devstate;
use quantum_agent_api::meta::MetaStore;
use quantum_agent_api::pg::PgMeta;
use quantum_agent_api::state::new_assistant;
use serde_json::{Map, json};

async fn connect(uri: &str) -> tokio_postgres::Client {
    let (client, connection) = tokio_postgres::connect(uri, tokio_postgres::NoTls).await.unwrap();
    tokio::spawn(connection);
    client
}

#[tokio::test]
async fn postgres_assistant_import_refusal_preserves_existing_versions_and_current_record() {
    let Ok(admin_uri) = std::env::var("LG_PG_URI") else {
        eprintln!("LG_PG_URI not set: PostgreSQL dev-state restore test skipped");
        return;
    };
    let name = format!("lgs_devstate_{}", uuid::Uuid::new_v4().simple());
    let admin = connect(&admin_uri).await;
    admin.batch_execute(&format!("CREATE DATABASE {name}")).await.unwrap();
    let mut url = url::Url::parse(&admin_uri).unwrap();
    url.set_path(&name);
    let uri = url.to_string();
    let target = PgMeta::connect(&uri, 2).await.unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    let assistant = new_assistant(id.clone(), "graph".into(), json!({}), json!({}), Map::new(), "current".into(), None);
    let mut first = assistant.current_version();
    first.name = "A".into();
    let mut second = first.clone();
    second.name = "B".into();
    target.assistant_create(assistant.clone(), vec![first.clone(), second.clone()]).await.unwrap();

    let db = connect(&uri).await;
    let before: Vec<(i64, serde_json::Value)> = db.query(
        "SELECT ordinal, data FROM lgs_assistant_version WHERE assistant_id=$1 ORDER BY ordinal",
        &[&id],
    ).await.unwrap().into_iter().map(|row| (row.get(0), row.get(1))).collect();
    let current = serde_json::to_value(target.assistant_get(&id).await.unwrap().unwrap()).unwrap();

    // This order conflicts with the target's A,B history. Import must never
    // return success or mutate the target, even if a caller ignores the detail.
    let mut record = serde_json::to_value(&assistant).unwrap();
    record.as_object_mut().unwrap().insert("versions".into(), json!([first, first, second]));
    let state = json!({
        "assistants": [record], "threads": [], "runs": [], "crons": [],
        "checkpoints": [], "store": []
    });
    let error = devstate::import(&state, &target, None, None).await.unwrap_err();
    assert!(error.to_string().contains("PostgreSQL restore is unsupported"), "{error}");
    let after: Vec<(i64, serde_json::Value)> = db.query(
        "SELECT ordinal, data FROM lgs_assistant_version WHERE assistant_id=$1 ORDER BY ordinal",
        &[&id],
    ).await.unwrap().into_iter().map(|row| (row.get(0), row.get(1))).collect();
    assert_eq!(after, before, "rejected import changed version rows");
    assert_eq!(serde_json::to_value(target.assistant_get(&id).await.unwrap().unwrap()).unwrap(), current);

    drop(db);
    drop(target);
    admin.batch_execute(&format!("DROP DATABASE {name} WITH (FORCE)")).await.unwrap();
}

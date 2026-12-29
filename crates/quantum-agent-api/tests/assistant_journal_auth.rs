//! Run with LG_PG_URI and a per-test QUANTUM_ASSISTANT_JOURNAL_KEY_HEX.

use quantum_agent_api::meta::{DefaultAssistantChange, MetaStore};
use quantum_agent_api::pg::PgMeta;
use quantum_agent_api::state::new_assistant;
use serde_json::json;

#[tokio::test]
async fn authenticated_journal_rejects_spoofed_sql_cause() {
    let (Ok(admin), Ok(_key)) = (
        std::env::var("LG_PG_URI"),
        std::env::var("QUANTUM_ASSISTANT_JOURNAL_KEY_HEX"),
    ) else {
        return eprintln!("LG_PG_URI or journal test key absent: skipped");
    };
    let schema = format!("lgs_assistant_auth_{}", uuid::Uuid::new_v4().simple());
    let (admin_client, connection) = tokio_postgres::connect(&admin, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    admin_client
        .batch_execute(&format!("CREATE SCHEMA {schema}"))
        .await
        .unwrap();
    let uri = format!("{admin}?options=-c%20search_path%3D{schema}");
    let meta = PgMeta::connect(&uri, 4).await.unwrap();
    meta.enable_assistant_mutation_journal().await.unwrap();
    let imported = new_assistant(
        uuid::Uuid::new_v4().to_string(),
        "graph".into(),
        json!({}),
        json!({}),
        Default::default(),
        "imported".into(),
        None,
    );
    let (mut direct, connection) = tokio_postgres::connect(&uri, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    let tx = direct.transaction().await.unwrap();
    tx.query_one(
        "SELECT set_config('quantum.assistant_mutation_cause', 'migration_import', true)",
        &[],
    )
    .await
    .unwrap();
    tx.execute(
        "INSERT INTO lgs_assistant (assistant_id, data) VALUES ($1, $2)",
        &[
            &imported.assistant_id,
            &serde_json::to_value(&imported).unwrap(),
        ],
    )
    .await
    .unwrap();
    tx.execute(
        "INSERT INTO lgs_assistant_version (assistant_id, version, ordinal, data) VALUES ($1, 1, 0, $2)",
        &[&imported.assistant_id, &serde_json::to_value(imported.current_version()).unwrap()],
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let source = "a".repeat(64);
    meta.seal_assistant_import(&source).await.unwrap();
    meta.verify_assistant_import_anchor_authenticated(&source)
        .await
        .unwrap();

    let created = new_assistant(
        uuid::Uuid::new_v4().to_string(),
        "graph".into(),
        json!({}),
        json!({}),
        Default::default(),
        "created".into(),
        None,
    );
    // A different runtime key has the same effect as a mismatched key
    // binding. Refuse the API write and leave both rows and journal intact.
    let original_proof: Vec<u8> = direct
        .query_one(
            "SELECT auth_key_mac FROM lgs_assistant_mutation_state WHERE id=1",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    direct.execute("UPDATE lgs_assistant_mutation_state SET auth_key_mac=decode(repeat('00', 32), 'hex') WHERE id=1", &[]).await.unwrap();
    assert!(
        meta.assistant_create(created.clone(), vec![created.current_version()])
            .await
            .is_err()
    );
    let absent: i64 = direct
        .query_one(
            "SELECT count(*) FROM lgs_assistant WHERE assistant_id=$1",
            &[&created.assistant_id],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(absent, 0);
    assert!(
        meta.verify_assistant_import_anchor_authenticated(&source)
            .await
            .is_err()
    );
    direct
        .execute(
            "UPDATE lgs_assistant_mutation_state SET auth_key_mac=$1 WHERE id=1",
            &[&original_proof],
        )
        .await
        .unwrap();
    meta.assistant_create(created.clone(), vec![created.current_version()])
        .await
        .unwrap();
    meta.assistant_update(&imported.assistant_id, &mut |assistant| {
        assistant.name = "updated".into();
        true
    })
    .await
    .unwrap();
    meta.assistant_set_latest(&imported.assistant_id, 1, &|_| true)
        .await
        .unwrap();
    let default = new_assistant(
        uuid::Uuid::new_v4().to_string(),
        "graph".into(),
        json!({}),
        json!({}),
        Default::default(),
        "default".into(),
        None,
    );
    meta.assistant_apply_batch(vec![DefaultAssistantChange::Create(Box::new(default))])
        .await
        .unwrap();
    meta.assistant_delete(&created.assistant_id).await.unwrap();
    meta.verify_assistant_import_anchor_authenticated(&source)
        .await
        .unwrap();

    // The direct SQL writer knows the database credential and valid GUC
    // label, but cannot produce the app's HMAC before committing the delete.
    let tx = direct.transaction().await.unwrap();
    tx.query_one(
        "SELECT set_config('quantum.assistant_mutation_cause', 'api_delete', true)",
        &[],
    )
    .await
    .unwrap();
    tx.execute(
        "DELETE FROM lgs_assistant WHERE assistant_id=$1",
        &[&imported.assistant_id],
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    meta.verify_assistant_mutation_journal().await.unwrap();
    assert!(
        meta.verify_assistant_import_anchor_authenticated(&source)
            .await
            .is_err()
    );
    admin_client
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

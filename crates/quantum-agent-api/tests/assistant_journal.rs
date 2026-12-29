//! PostgreSQL assistant history is optional, but an enabled history must be complete.

use quantum_agent_api::meta::{DefaultAssistantChange, MetaStore};
use quantum_agent_api::pg::PgMeta;
use quantum_agent_api::state::new_assistant;
use serde_json::json;

#[tokio::test]
async fn assistant_journal_tracks_api_edits_and_refuses_unclassified_sql() {
    let Ok(admin) = std::env::var("LG_PG_URI") else {
        return eprintln!("LG_PG_URI not set: skipped");
    };
    let schema = format!("lgs_assistant_journal_{}", uuid::Uuid::new_v4().simple());
    let (client, connection) = tokio_postgres::connect(&admin, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    client
        .batch_execute(&format!("CREATE SCHEMA {schema}"))
        .await
        .unwrap();
    let uri = format!("{admin}?options=-c%20search_path%3D{schema}");
    let meta = PgMeta::connect(&uri, 4).await.unwrap();

    let hashes = client
        .query_one(
            "SELECT sha256(convert_to('{\"b\":2,\"a\":1}'::jsonb::text, 'UTF8')),
                sha256(convert_to('{\"a\":1,\"b\":2}'::jsonb::text, 'UTF8')),
                sha256(convert_to('{\"a\":1,\"b\":3}'::jsonb::text, 'UTF8'))",
            &[],
        )
        .await
        .unwrap();
    let reordered: Vec<u8> = hashes.get(0);
    let canonical: Vec<u8> = hashes.get(1);
    let changed: Vec<u8> = hashes.get(2);
    assert_eq!(reordered.len(), 32);
    assert_eq!(reordered, canonical);
    assert_ne!(canonical, changed);

    meta.enable_assistant_mutation_journal().await.unwrap();
    meta.enable_assistant_mutation_journal().await.unwrap();
    meta.verify_assistant_mutation_journal().await.unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    let a = new_assistant(
        id.clone(),
        "graph".into(),
        json!({}),
        json!({}),
        Default::default(),
        "before".into(),
        None,
    );
    let (mut direct, connection) = tokio_postgres::connect(&uri, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    // A session-controlled search_path must not divert the trigger into lookalike tables.
    direct.batch_execute(&format!(
        "CREATE TEMP TABLE lgs_assistant_mutation_journal
             (LIKE {schema}.lgs_assistant_mutation_journal INCLUDING ALL);
         CREATE TEMP TABLE lgs_assistant_mutation_state
             (LIKE {schema}.lgs_assistant_mutation_state INCLUDING ALL);
         INSERT INTO lgs_assistant_mutation_state (id, format_version, event_count) VALUES (1, 1, 0);
         SET search_path = pg_temp, {schema}"
    )).await.unwrap();
    let tx = direct.transaction().await.unwrap();
    tx.query_one(
        "SELECT set_config('quantum.assistant_mutation_cause', 'migration_import', true)",
        &[],
    )
    .await
    .unwrap();
    tx.execute(
        "INSERT INTO lgs_assistant (assistant_id, data) VALUES ($1, $2)",
        &[&id, &serde_json::to_value(&a).unwrap()],
    )
    .await
    .unwrap();
    for (ordinal, name) in [(0_i64, "before"), (5, "alternate"), (21, "later")] {
        let mut version = a.current_version();
        version.name = name.into();
        tx.execute("INSERT INTO lgs_assistant_version (assistant_id, version, ordinal, data) VALUES ($1, 1, $2, $3)",
            &[&id, &ordinal, &serde_json::to_value(version).unwrap()]).await.unwrap();
    }
    tx.commit().await.unwrap();
    let diverted: i64 = direct
        .query_one("SELECT count(*) FROM lgs_assistant_mutation_journal", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(diverted, 0);
    let source = "a".repeat(64);
    meta.seal_assistant_import(&source).await.unwrap();
    meta.verify_assistant_import_anchor(&source).await.unwrap();
    assert!(
        meta.verify_assistant_import_anchor(&"b".repeat(64))
            .await
            .is_err()
    );
    let other_id = uuid::Uuid::new_v4().to_string();
    let other = new_assistant(
        other_id.clone(),
        "graph".into(),
        json!({}),
        json!({}),
        Default::default(),
        "other".into(),
        None,
    );
    meta.assistant_create(other.clone(), vec![other.current_version()])
        .await
        .unwrap();
    let tx = direct.transaction().await.unwrap();
    tx.query_one(
        "SELECT set_config('quantum.assistant_mutation_cause', 'api_update', true)",
        &[],
    )
    .await
    .unwrap();
    tx.execute("UPDATE lgs_assistant SET data = jsonb_set(data, '{name}', '\"rolled-back\"') WHERE assistant_id = $1",
        &[&other_id]).await.unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(
        meta.assistant_get(&other_id).await.unwrap().unwrap().name,
        "other"
    );
    meta.verify_assistant_import_anchor(&source).await.unwrap();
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
    meta.assistant_update(&id, &mut |a| {
        a.name = "after".into();
        true
    })
    .await
    .unwrap();
    meta.assistant_set_latest(&id, 1, &|_| true).await.unwrap();
    assert_eq!(
        meta.assistant_get(&id).await.unwrap().unwrap().name,
        "before"
    );
    assert_eq!(
        meta.assistant_versions(&id, &|_| true)
            .await
            .unwrap()
            .unwrap()
            .len(),
        4
    );
    meta.verify_assistant_mutation_journal().await.unwrap();
    meta.verify_assistant_import_anchor(&source).await.unwrap();

    assert!(
        direct
            .execute("DELETE FROM lgs_assistant WHERE assistant_id = $1", &[&id])
            .await
            .is_err()
    );
    assert!(meta.assistant_get(&id).await.unwrap().is_some());
    meta.assistant_delete(&id).await.unwrap();
    meta.verify_assistant_mutation_journal().await.unwrap();
    meta.verify_assistant_import_anchor(&source).await.unwrap();

    drop(direct);
    drop(meta);
    drop(client);
    // Opt-in local restart and logical restore check. Only a disposable PostgreSQL container is
    // accepted, and the test is run alone when this environment variable is set.
    if let Ok(container) = std::env::var("LG_PG_JOURNAL_DURABILITY_CONTAINER") {
        assert!(container.starts_with("qa-assistant-journal-"));
        let status = std::process::Command::new("docker")
            .args(["restart", &container])
            .status()
            .expect("restart disposable PostgreSQL container");
        assert!(status.success());
        let ready = async {
            loop {
                if tokio_postgres::connect(&admin, tokio_postgres::NoTls)
                    .await
                    .is_ok()
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(30), ready)
            .await
            .expect("PostgreSQL did not become ready after restart");
        let dump = format!("/tmp/{schema}.dump");
        let drop_schema = format!("DROP SCHEMA {schema} CASCADE");
        for args in [
            vec!["exec", &container, "pg_dump", "-U", "postgres", "-d", "lgtest", "-Fc", "-n", &schema, "-f", &dump],
            vec!["exec", &container, "psql", "-U", "postgres", "-d", "lgtest", "-v", "ON_ERROR_STOP=1", "-c", &drop_schema],
            vec!["exec", &container, "pg_restore", "-U", "postgres", "-d", "lgtest", "--exit-on-error", &dump],
            vec!["exec", &container, "rm", "-f", &dump],
        ] {
            let status = std::process::Command::new("docker")
                .args(args)
                .status()
                .expect("run disposable PostgreSQL backup or restore command");
            assert!(status.success());
        }
    }
    let reopened = PgMeta::connect(&uri, 4).await.unwrap();
    reopened.verify_assistant_mutation_journal().await.unwrap();
    reopened
        .verify_assistant_import_anchor(&source)
        .await
        .unwrap();
    let (direct, connection) = tokio_postgres::connect(&uri, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    direct
        .batch_execute(
            "ALTER TABLE lgs_assistant DISABLE TRIGGER lgs_assistant_mutation_row;
        ALTER TABLE lgs_assistant_version DISABLE TRIGGER lgs_assistant_version_mutation_row",
        )
        .await
        .unwrap();
    direct
        .execute(
            "DELETE FROM lgs_assistant WHERE assistant_id = $1",
            &[&other_id],
        )
        .await
        .unwrap();
    direct
        .batch_execute(
            "ALTER TABLE lgs_assistant ENABLE TRIGGER lgs_assistant_mutation_row;
        ALTER TABLE lgs_assistant_version ENABLE TRIGGER lgs_assistant_version_mutation_row",
        )
        .await
        .unwrap();
    assert!(reopened.verify_assistant_mutation_journal().await.is_err());
    drop(reopened);
    let (client, connection) = tokio_postgres::connect(&admin, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    client
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[tokio::test]
async fn assistant_journal_refuses_existing_untracked_rows() {
    let Ok(admin) = std::env::var("LG_PG_URI") else {
        return eprintln!("LG_PG_URI not set: skipped");
    };
    let schema = format!("lgs_assistant_legacy_{}", uuid::Uuid::new_v4().simple());
    let (client, connection) = tokio_postgres::connect(&admin, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    client
        .batch_execute(&format!("CREATE SCHEMA {schema}"))
        .await
        .unwrap();
    let uri = format!("{admin}?options=-c%20search_path%3D{schema}");
    let meta = PgMeta::connect(&uri, 2).await.unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    let a = new_assistant(
        id.clone(),
        "graph".into(),
        json!({}),
        json!({}),
        Default::default(),
        "legacy".into(),
        None,
    );
    meta.assistant_create(a.clone(), vec![a.current_version()])
        .await
        .unwrap();
    assert!(meta.enable_assistant_mutation_journal().await.is_err());
    assert!(meta.verify_assistant_mutation_journal().await.is_err());
    let (direct, connection) = tokio_postgres::connect(&uri, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    let journal: Option<String> = direct
        .query_one(
            "SELECT to_regclass('lgs_assistant_mutation_journal')::text",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert!(journal.is_none());
    assert_eq!(
        meta.assistant_get(&id).await.unwrap().unwrap().name,
        "legacy"
    );
    drop(direct);
    drop(meta);
    client
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

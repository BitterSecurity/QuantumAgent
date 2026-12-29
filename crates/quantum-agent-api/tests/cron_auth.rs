//! The cron seal must detect edits made by a database user with ordinary write access.

use quantum_agent_api::meta::MetaStore;
use quantum_agent_api::model::Cron;
use quantum_agent_api::pg::PgMeta;
use quantum_agent_api::state::new_assistant;
use serde_json::{Map, json};

#[tokio::test]
async fn cron_import_and_api_writes_are_authenticated() {
    let (Ok(admin), Ok(_)) = (
        std::env::var("LG_PG_URI"),
        std::env::var("QUANTUM_CRON_AUTH_KEY_HEX"),
    ) else {
        return eprintln!("LG_PG_URI or QUANTUM_CRON_AUTH_KEY_HEX not set: skipped");
    };
    let schema = format!("qa_cron_auth_{}", uuid::Uuid::new_v4().simple());
    let (admin_client, admin_connection) = tokio_postgres::connect(&admin, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(admin_connection);
    admin_client
        .batch_execute(&format!("CREATE SCHEMA {schema}"))
        .await
        .unwrap();
    let uri = format!("{admin}?options=-c%20search_path%3D{schema}");
    let meta = PgMeta::connect(&uri, 4).await.unwrap();
    meta.enable_cron_auth().await.unwrap();
    let assistant_id = uuid::Uuid::new_v4().to_string();
    let assistant = new_assistant(
        assistant_id.clone(),
        "graph".into(),
        json!({}),
        json!({}),
        Default::default(),
        "cron test".into(),
        None,
    );
    meta.assistant_create(assistant.clone(), vec![assistant.current_version()])
        .await
        .unwrap();

    let cron = Cron {
        cron_id: uuid::Uuid::new_v4().to_string(),
        assistant_id: assistant_id.clone(),
        thread_id: None,
        user_id: "test".into(),
        end_time: None,
        schedule: "0 0 1 1 *".into(),
        timezone: None,
        payload: Map::new(),
        next_run_date: "2030-01-01T00:00:00Z".into(),
        metadata: Map::new(),
        on_run_completed: None,
        enabled: false,
        created_at: "2026-12-29T00:00:00Z".into(),
        updated_at: "2026-12-29T00:00:00Z".into(),
    };
    let (direct, direct_connection) = tokio_postgres::connect(&uri, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(direct_connection);
    direct
        .execute(
            "INSERT INTO lgs_cron (cron_id, data, assistant_id) VALUES ($1, $2, $3)",
            &[&cron.cron_id, &cron.to_json(), &assistant_id],
        )
        .await
        .unwrap();
    let source = "a".repeat(64);
    meta.seal_cron_import(&source, std::slice::from_ref(&cron))
        .await
        .unwrap();
    meta.verify_cron_auth(&source).await.unwrap();
    assert!(meta.verify_cron_auth(&"b".repeat(64)).await.is_err());

    // Authorized API writes update the authenticated head, including a no-op claim.
    assert!(
        !meta
            .cron_claim(&cron.cron_id, "wrong", "later")
            .await
            .unwrap()
    );
    meta.verify_cron_auth(&source).await.unwrap();
    assert!(
        meta.cron_claim(&cron.cron_id, &cron.next_run_date, "later")
            .await
            .unwrap()
    );
    meta.verify_cron_auth(&source).await.unwrap();

    let cascading_id = uuid::Uuid::new_v4().to_string();
    let cascading_assistant = new_assistant(
        cascading_id.clone(),
        "graph".into(),
        json!({}),
        json!({}),
        Default::default(),
        "cascade test".into(),
        None,
    );
    meta.assistant_create(
        cascading_assistant.clone(),
        vec![cascading_assistant.current_version()],
    )
    .await
    .unwrap();
    let mut cascading_cron = cron.clone();
    cascading_cron.cron_id = uuid::Uuid::new_v4().to_string();
    cascading_cron.assistant_id = cascading_id.clone();
    meta.cron_put(cascading_cron.clone()).await.unwrap();
    meta.verify_cron_auth(&source).await.unwrap();
    assert!(meta.assistant_delete(&cascading_id).await.unwrap());
    assert!(
        meta.cron_get(&cascading_cron.cron_id)
            .await
            .unwrap()
            .is_none()
    );
    meta.verify_cron_auth(&source).await.unwrap();

    // A new API client can load and check the persisted seal.
    drop(direct);
    drop(meta);
    let meta = PgMeta::connect(&uri, 4).await.unwrap();
    meta.verify_cron_auth(&source).await.unwrap();
    let (direct, connection) = tokio_postgres::connect(&uri, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);

    // Same-credential SQL bypasses the API but must not pass verification or be
    // laundered into a new signed state by a later API call.
    direct.execute(
        "UPDATE lgs_cron SET data = jsonb_set(data, '{metadata,unauthorized}', 'true') WHERE cron_id=$1",
        &[&cron.cron_id],
    ).await.unwrap();
    assert!(meta.verify_cron_auth(&source).await.is_err());
    assert!(meta.cron_delete(&cron.cron_id).await.is_err());

    drop(direct);
    drop(meta);
    let (cleanup, connection) = tokio_postgres::connect(&admin, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    cleanup
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[tokio::test]
async fn disabling_the_counter_cannot_hide_a_cron_change() {
    let (Ok(admin), Ok(_)) = (
        std::env::var("LG_PG_URI"),
        std::env::var("QUANTUM_CRON_AUTH_KEY_HEX"),
    ) else {
        return eprintln!("LG_PG_URI or QUANTUM_CRON_AUTH_KEY_HEX not set: skipped");
    };
    let schema = format!("qa_cron_auth_{}", uuid::Uuid::new_v4().simple());
    let (admin_client, admin_connection) = tokio_postgres::connect(&admin, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(admin_connection);
    admin_client
        .batch_execute(&format!("CREATE SCHEMA {schema}"))
        .await
        .unwrap();
    let uri = format!("{admin}?options=-c%20search_path%3D{schema}");
    let meta = PgMeta::connect(&uri, 4).await.unwrap();
    meta.enable_cron_auth().await.unwrap();
    let source = "d".repeat(64);
    meta.seal_cron_import(&source, &[]).await.unwrap();
    meta.verify_cron_auth(&source).await.unwrap();
    let assistant_id = uuid::Uuid::new_v4().to_string();
    let assistant = new_assistant(
        assistant_id.clone(),
        "graph".into(),
        json!({}),
        json!({}),
        Default::default(),
        "cron test".into(),
        None,
    );
    meta.assistant_create(assistant.clone(), vec![assistant.current_version()])
        .await
        .unwrap();
    let cron = Cron {
        cron_id: uuid::Uuid::new_v4().to_string(),
        assistant_id: assistant_id.clone(),
        thread_id: None,
        user_id: "test".into(),
        end_time: None,
        schedule: "0 0 1 1 *".into(),
        timezone: None,
        payload: Map::new(),
        next_run_date: "later".into(),
        metadata: Map::new(),
        on_run_completed: None,
        enabled: false,
        created_at: "2026-12-29T00:00:00Z".into(),
        updated_at: "2026-12-29T00:00:00Z".into(),
    };
    meta.cron_put(cron.clone()).await.unwrap();
    meta.verify_cron_auth(&source).await.unwrap();
    let (direct, connection) = tokio_postgres::connect(&uri, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    direct
        .batch_execute("ALTER TABLE lgs_cron DISABLE TRIGGER lgs_cron_auth_row")
        .await
        .unwrap();
    direct
        .execute(
            "UPDATE lgs_cron SET data = jsonb_set(data, '{enabled}', 'true') WHERE cron_id=$1",
            &[&cron.cron_id],
        )
        .await
        .unwrap();
    assert!(meta.verify_cron_auth(&source).await.is_err());
    assert!(meta.cron_delete(&cron.cron_id).await.is_err());
    direct
        .batch_execute("ALTER TABLE lgs_cron ENABLE TRIGGER lgs_cron_auth_row")
        .await
        .unwrap();
    assert!(meta.verify_cron_auth(&source).await.is_err());
    assert!(meta.cron_delete(&cron.cron_id).await.is_err());
    drop(direct);
    drop(meta);
    admin_client
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

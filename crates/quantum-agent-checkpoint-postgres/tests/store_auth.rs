use quantum_agent_checkpoint::store::base::{IndexSpec, Op};
use quantum_agent_checkpoint_postgres::PostgresStore;
use quantum_agent_checkpoint_postgres::store::VectorOptions;
use tokio_postgres::NoTls;

const KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const OTHER_KEY: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SOURCE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn put(key: &str, value: &str) -> Op {
    Op::Put {
        namespace: vec!["audit".into()],
        key: key.into(),
        value: Some(
            serde_json::json!({"value": value})
                .as_object()
                .unwrap()
                .clone(),
        ),
        index: IndexSpec::Default,
        ttl: None,
    }
}

#[tokio::test]
async fn authenticated_store_rejects_same_credential_spoof() {
    let Ok(uri) = std::env::var("LG_STORE_AUTH_PG_URI") else {
        eprintln!("LG_STORE_AUTH_PG_URI not set: skipped");
        return;
    };
    // This dedicated integration-test process uses one signing key at a time.
    unsafe { std::env::set_var("QUANTUM_STORE_JOURNAL_KEY_HEX", KEY) };
    let store = PostgresStore::connect(&uri, 1, None, VectorOptions::default(), None)
        .await
        .unwrap();
    store.setup(None).await.unwrap();
    store.enable_mutation_journal().await.unwrap();
    let (sql, driver) = tokio_postgres::connect(&uri, NoTls).await.unwrap();
    tokio::spawn(async move {
        let _ = driver.await;
    });
    sql.batch_execute("SET TIME ZONE 'Asia/Seoul'")
        .await
        .unwrap();
    sql.batch_execute("BEGIN; SET LOCAL quantum.store_mutation_cause = 'migration_import';
        INSERT INTO store (prefix, key, value) VALUES ('audit', 'imported', '{\"value\":\"old\"}');
        INSERT INTO store (prefix, key, value, expires_at) VALUES ('audit', 'expired', '{}', NOW() - INTERVAL '1 minute');
        COMMIT")
        .await.unwrap();
    store
        .seal_mutation_journal_authenticated(SOURCE)
        .await
        .unwrap();
    store
        .verify_mutation_journal_authenticated(SOURCE)
        .await
        .unwrap();
    assert!(
        store
            .verify_mutation_journal_authenticated(OTHER_KEY)
            .await
            .is_err()
    );
    store.batch(vec![put("api", "one")]).await.unwrap();
    store
        .verify_mutation_journal_authenticated(SOURCE)
        .await
        .unwrap();
    let seoul_uri = format!("{uri}?options=-c%20TimeZone%3DAsia%2FSeoul");
    let seoul = PostgresStore::connect(&seoul_uri, 1, None, VectorOptions::default(), None)
        .await
        .unwrap();
    seoul.setup(None).await.unwrap();
    seoul
        .verify_mutation_journal_authenticated(SOURCE)
        .await
        .unwrap();
    drop(seoul);
    drop(store);
    let store = PostgresStore::connect(&uri, 4, None, VectorOptions::default(), None)
        .await
        .unwrap();
    store.setup(None).await.unwrap();
    store
        .verify_mutation_journal_authenticated(SOURCE)
        .await
        .unwrap();
    let (left, right) = tokio::join!(
        store.batch(vec![put("concurrent-left", "x")]),
        store.batch(vec![put("concurrent-right", "y")]),
    );
    left.unwrap();
    right.unwrap();
    store
        .verify_mutation_journal_authenticated(SOURCE)
        .await
        .unwrap();
    assert_eq!(store.sweep_ttl().await.unwrap(), 1);
    store
        .verify_mutation_journal_authenticated(SOURCE)
        .await
        .unwrap();
    store
        .batch(vec![
            put("api", "two"),
            Op::Get {
                namespace: vec!["audit".into()],
                key: "api".into(),
                refresh_ttl: false,
            },
        ])
        .await
        .unwrap();
    store
        .verify_mutation_journal_authenticated(SOURCE)
        .await
        .unwrap();

    unsafe { std::env::set_var("QUANTUM_STORE_JOURNAL_KEY_HEX", OTHER_KEY) };
    assert!(store.batch(vec![put("wrong-key", "x")]).await.is_err());
    assert!(
        store
            .verify_mutation_journal_authenticated(SOURCE)
            .await
            .is_err()
    );
    unsafe { std::env::set_var("QUANTUM_STORE_JOURNAL_KEY_HEX", KEY) };
    store
        .verify_mutation_journal_authenticated(SOURCE)
        .await
        .unwrap();

    sql.batch_execute(
        "BEGIN; SET LOCAL quantum.store_mutation_cause = 'api_batch';
        DELETE FROM store WHERE prefix = 'audit' AND key = 'imported'; COMMIT",
    )
    .await
    .unwrap();
    // The legacy consistency check accepts a forged cause. The signed check does not.
    store.verify_mutation_journal().await.unwrap();
    assert!(
        store
            .verify_mutation_journal_authenticated(SOURCE)
            .await
            .is_err()
    );
    assert!(store.batch(vec![put("after-spoof", "x")]).await.is_err());
    let still_absent: i64 = sql
        .query_one("SELECT count(*) FROM store WHERE key = 'after-spoof'", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(still_absent, 0);
    sql.execute(
        "UPDATE store_mutation_state SET auth_event_count = event_count WHERE id = 1",
        &[],
    )
    .await
    .unwrap();
    assert!(
        store
            .verify_mutation_journal_authenticated(SOURCE)
            .await
            .is_err()
    );
}

//! Metadata inspection must work without schema privileges or write access.
#![cfg(feature = "postgres")]

use quantum_agent_api::pg::PgMeta;
use tokio_postgres::NoTls;

#[tokio::test]
async fn existing_metadata_requires_exact_history_without_running_ddl() {
    let Ok(uri) = std::env::var("LG_PG_URI") else {
        eprintln!("LG_PG_URI not set, skipping PostgreSQL metadata inspection");
        return;
    };
    let (admin, conn) = tokio_postgres::connect(&uri, NoTls).await.unwrap();
    tokio::spawn(conn);
    let name = format!("qa_existing_{}", uuid::Uuid::new_v4().simple());
    admin
        .batch_execute(&format!("CREATE DATABASE {name}"))
        .await
        .unwrap();
    let mut db = url::Url::parse(&uri).unwrap();
    db.set_path(&name);
    let (client, conn) = tokio_postgres::connect(db.as_str(), NoTls).await.unwrap();
    tokio::spawn(conn);
    let mut ro = db.clone();
    ro.query_pairs_mut()
        .append_pair("options", "-cdefault_transaction_read_only=on");
    assert!(PgMeta::connect_existing(db.as_str(), 1).await.is_err());
    assert!(
        client
            .query_one("SELECT to_regclass('lgs_migrations') IS NULL", &[])
            .await
            .unwrap()
            .get::<_, bool>(0)
    );

    drop(PgMeta::connect(db.as_str(), 1).await.unwrap());
    drop(PgMeta::connect_existing(ro.as_str(), 1).await.unwrap());
    for (change, restore) in [
        (
            "DELETE FROM lgs_migrations WHERE v=1",
            "INSERT INTO lgs_migrations VALUES (1)",
        ),
        (
            "INSERT INTO lgs_migrations VALUES (2147483647)",
            "DELETE FROM lgs_migrations WHERE v=2147483647",
        ),
        (
            "ALTER TABLE lgs_migrations DROP CONSTRAINT lgs_migrations_pkey; UPDATE lgs_migrations SET v=0 WHERE v=1",
            "DELETE FROM lgs_migrations WHERE v=0; INSERT INTO lgs_migrations VALUES (0),(1)",
        ),
    ] {
        client.batch_execute(change).await.unwrap();
        assert!(PgMeta::connect_existing(ro.as_str(), 1).await.is_err());
        client.batch_execute(restore).await.unwrap();
    }
    drop(client);
    admin
        .batch_execute(&format!("DROP DATABASE {name} WITH (FORCE)"))
        .await
        .unwrap();
}

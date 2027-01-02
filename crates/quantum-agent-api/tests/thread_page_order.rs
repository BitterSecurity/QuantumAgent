//! Equal timestamps must not change which saved conversations a page contains.
use quantum_agent_api::meta::{InMemoryMeta, MetaStore, ThreadQuery};
use quantum_agent_api::model::Thread;
use serde_json::{Map, json};

async fn check_pages(store: &dyn MetaStore) {
    let mut ids = Vec::new();
    let prefix = uuid::Uuid::new_v4().as_u128() & !0xffff;
    for i in 0..103 {
        let id = uuid::Uuid::from_u128(prefix + i).to_string();
        let mut metadata = Map::new();
        metadata.insert(
            "owner".into(),
            json!(if i == 101 { "other" } else { "reader" }),
        );
        metadata.insert("title".into(), json!("Saved 📚"));
        let mut thread = Thread::new(id.clone(), metadata);
        thread.updated_at = if i == 102 {
            "2026-02-01T00:00:00Z"
        } else {
            "2026-01-01T00:00:00Z"
        }
        .into();
        store.thread_put(thread).await.unwrap();
        ids.push(id);
    }
    for desc in [true, false] {
        let mut auth = Map::new();
        auth.insert("owner".into(), json!("reader"));
        let mut q = ThreadQuery {
            ids: Some(ids.clone()),
            sort_by: "updated_at".into(),
            desc,
            limit: 100,
            auth: Some(auth),
            ..Default::default()
        };
        let (mut first, more) = store.thread_search(&q).await.unwrap();
        assert_eq!(first.len(), 100);
        assert!(more);
        q.offset = first.len();
        let (second, more) = store.thread_search(&q).await.unwrap();
        assert!(!more);
        // Exactly 100 visible rows remain after skipping two. An extra
        // inaccessible record must not imply another page.
        q.offset = 2;
        let (last, more) = store.thread_search(&q).await.unwrap();
        assert_eq!(last.len(), 100);
        assert!(!more, "full final page advertised a nonexistent row");
        first.extend(second);
        assert!(
            last.iter()
                .zip(&first[2..])
                .all(|(a, b)| a.thread_id == b.thread_id)
        );
        let mut expected: Vec<_> = ids[..101].iter().rev().collect();
        expected.insert(if desc { 0 } else { 101 }, &ids[102]);
        assert_eq!(first.len(), expected.len());
        for (index, (actual, id)) in first.iter().zip(expected).enumerate() {
            assert_eq!(actual.metadata["title"], "Saved 📚");
            assert_eq!(&actual.thread_id, id, "unexpected row at position {index}");
        }
    }
    for id in ids {
        store.thread_delete(&id).await.unwrap();
    }
}

#[tokio::test]
async fn memory_pages() {
    check_pages(&InMemoryMeta::default()).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_pages() {
    let Ok(uri) = std::env::var("LG_PG_URI") else {
        eprintln!("LG_PG_URI not set, skipping PostgreSQL page order");
        return;
    };
    let store = quantum_agent_api::pg::PgMeta::connect(&uri, 2)
        .await
        .unwrap();
    check_pages(&store).await;
}

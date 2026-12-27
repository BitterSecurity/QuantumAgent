use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use quantum_agent::channels::Channel;
use quantum_agent::checkpoint::base::{CheckpointConfig, empty_checkpoint};
use quantum_agent::checkpoint::serde::Typed;
use quantum_agent::checkpoint::value::CVal;
use quantum_agent::prelude::*;
use quantum_agent_api::model::Thread;
use quantum_agent_api::{AppState, GraphRegistry, ServerConfig};
use serde_json::{Value, json};
use tower::ServiceExt;

const ID: &str = "286e519a-a464-4772-9b22-f92716123e91";

async fn get(router: &axum::Router, query: &str) -> (StatusCode, Vec<u8>) {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/threads/{ID}/transcript?{query}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = response
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    (status, body)
}

#[tokio::test]
async fn transcript_projects_messages_and_bounds_pages() {
    let mut graph = StateGraph::new([
        ("messages", Channel::LastValue),
        ("files", Channel::LastValue),
    ]);
    graph
        .add_node("noop", node_fn(|_, _| async { Ok(Vec::new()) }))
        .unwrap();
    graph.add_edge(START, "noop").unwrap();
    graph.add_edge("noop", END).unwrap();
    let mut registry = GraphRegistry::new();
    registry.register(
        "fixture",
        Arc::new(graph.compile(CompileOpts::default()).unwrap()),
    );
    let app = AppState::new(ServerConfig::in_memory(registry)).await;
    let metadata =
        json!({"graph_id":"fixture", "engagement_name":"fixture", "workspace_path":"/synthetic"});
    app.meta
        .thread_put(Thread::new(
            ID.into(),
            metadata.as_object().unwrap().clone(),
        ))
        .await
        .unwrap();
    let mut checkpoint = empty_checkpoint();
    let messages = json!([
        {"id":"a", "type":"human", "content":"a".repeat(600_000)},
        {"id":"b", "type":"ai", "content":"b".repeat(600_000)}
    ]);
    checkpoint.channel_values.insert(
        "messages".into(),
        Typed::channel("messages", &CVal::json(messages)),
    );
    checkpoint.channel_values.insert(
        "files".into(),
        Typed::channel(
            "files",
            &CVal::json(json!({"secret":"SENTINEL".repeat(200_000)})),
        ),
    );
    checkpoint
        .channel_versions
        .insert("messages".into(), json!(1));
    checkpoint.channel_versions.insert("files".into(), json!(1));
    let versions = checkpoint.channel_versions.clone();
    app.saver
        .put_checkpoint(
            &CheckpointConfig::new(ID, "", None),
            checkpoint,
            &json!({}),
            &versions,
        )
        .await
        .unwrap();
    let router = quantum_agent_api::api::router(app, None);
    let (status, body) = get(
        &router,
        "engagement=fixture&workspace=/synthetic&after_index=0&limit=100",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.len() <= 1_048_576);
    assert!(!String::from_utf8_lossy(&body).contains("SENTINEL"));
    let page: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(page["events"].as_array().unwrap().len(), 1);
    assert_eq!(page["next_index"], 1);
    let (status, body) = get(
        &router,
        "engagement=fixture&workspace=/synthetic&after_index=1&limit=100",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let page: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(page["events"].as_array().unwrap().len(), 1);
    assert_eq!(page["next_index"], 2);
    assert_eq!(
        get(&router, "engagement=wrong&workspace=/synthetic")
            .await
            .0,
        StatusCode::NOT_FOUND
    );
}

struct RebindOnRead {
    inner: quantum_agent::checkpoint::base::Saver,
    meta: Arc<dyn quantum_agent_api::MetaStore>,
    replacement: Thread,
}

impl quantum_agent::checkpoint::base::BaseCheckpointSaver for RebindOnRead {
    fn messages_tuple(
        &self,
        config: CheckpointConfig,
        channels: Vec<String>,
    ) -> quantum_agent::checkpoint::value::BoxFut<
        Result<
            Option<quantum_agent::checkpoint::base::CheckpointTuple>,
            quantum_agent::checkpoint::value::Error,
        >,
    > {
        let inner = self.inner.clone();
        let meta = self.meta.clone();
        let replacement = self.replacement.clone();
        Box::pin(async move {
            meta.thread_put(replacement).await.unwrap();
            inner.messages_view(channels).get_tuple(&config).await
        })
    }

    fn get_tuple(
        &self,
        config: CheckpointConfig,
    ) -> quantum_agent::checkpoint::value::BoxFut<
        Result<
            Option<quantum_agent::checkpoint::base::CheckpointTuple>,
            quantum_agent::checkpoint::value::Error,
        >,
    > {
        let inner = self.inner.clone();
        Box::pin(async move { inner.get_tuple(&config).await })
    }

    fn list(
        &self,
        config: Option<CheckpointConfig>,
        filter: Option<serde_json::Map<String, Value>>,
        before: Option<CheckpointConfig>,
        limit: Option<usize>,
    ) -> quantum_agent::checkpoint::value::BoxFut<
        Result<
            Vec<quantum_agent::checkpoint::base::CheckpointTuple>,
            quantum_agent::checkpoint::value::Error,
        >,
    > {
        let inner = self.inner.clone();
        Box::pin(async move {
            inner
                .list_tuples(config.as_ref(), filter.as_ref(), before.as_ref(), limit)
                .await
        })
    }

    fn put(
        &self,
        _config: CheckpointConfig,
        _checkpoint: quantum_agent::checkpoint::base::Checkpoint,
        _metadata: Value,
        _new_versions: indexmap::IndexMap<String, Value>,
    ) -> quantum_agent::checkpoint::value::BoxFut<
        Result<CheckpointConfig, quantum_agent::checkpoint::value::Error>,
    > {
        Box::pin(async {
            Err(quantum_agent::checkpoint::value::fail(
                "NotImplementedError",
                "read-only fixture",
            ))
        })
    }

    fn put_writes(
        &self,
        _config: CheckpointConfig,
        _writes: Vec<(String, Typed)>,
        _task_id: String,
        _task_path: String,
    ) -> quantum_agent::checkpoint::value::BoxFut<Result<(), quantum_agent::checkpoint::value::Error>>
    {
        Box::pin(async {
            Err(quantum_agent::checkpoint::value::fail(
                "NotImplementedError",
                "read-only fixture",
            ))
        })
    }
}

#[tokio::test]
async fn transcript_rejects_rebinding_during_checkpoint_read() {
    let mut graph = StateGraph::new([("messages", Channel::LastValue)]);
    graph
        .add_node("noop", node_fn(|_, _| async { Ok(Vec::new()) }))
        .unwrap();
    graph.add_edge(START, "noop").unwrap();
    graph.add_edge("noop", END).unwrap();
    let mut registry = GraphRegistry::new();
    registry.register(
        "fixture",
        Arc::new(graph.compile(CompileOpts::default()).unwrap()),
    );
    let mut app = AppState::new(ServerConfig::in_memory(registry)).await;
    let original = Thread::new(
        ID.into(),
        json!({"graph_id":"fixture", "engagement_name":"fixture", "workspace_path":"/synthetic"})
            .as_object()
            .unwrap()
            .clone(),
    );
    app.meta.thread_put(original.clone()).await.unwrap();
    let mut checkpoint = empty_checkpoint();
    checkpoint.channel_values.insert(
        "messages".into(),
        Typed::channel(
            "messages",
            &CVal::json(json!([{"type":"human", "content":"SENTINEL"}])),
        ),
    );
    checkpoint
        .channel_versions
        .insert("messages".into(), json!(1));
    let versions = checkpoint.channel_versions.clone();
    app.saver
        .put_checkpoint(
            &CheckpointConfig::new(ID, "", None),
            checkpoint,
            &json!({}),
            &versions,
        )
        .await
        .unwrap();
    let mut replacement = Thread::new(
        ID.into(),
        json!({"graph_id":"fixture", "engagement_name":"other", "workspace_path":"/other"})
            .as_object()
            .unwrap()
            .clone(),
    );
    replacement.created_at = original.created_at;
    let fixture = RebindOnRead {
        inner: app.saver.clone(),
        meta: app.meta.clone(),
        replacement,
    };
    Arc::get_mut(&mut app).unwrap().saver =
        quantum_agent::checkpoint::base::Saver::from_base(Arc::new(fixture));
    let router = quantum_agent_api::api::router(app, None);
    let (status, body) = get(&router, "engagement=fixture&workspace=/synthetic").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(!String::from_utf8_lossy(&body).contains("SENTINEL"));
}

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt;
use quantum_agent::channels::Channel;
use quantum_agent::checkpoint::value::CVal;
use quantum_agent::constants::START;
use quantum_agent::graph::{CompileOpts, StateGraph, node_fn};
use quantum_agent_api::GraphRegistry;
use serde_json::{Value, json};
use tower::ServiceExt;

pub fn graphs() -> GraphRegistry {
    let mut graph = StateGraph::new([("count", Channel::LastValue)]);
    graph
        .add_node(
            "step",
            node_fn(|state, _| async move {
                let count = state
                    .get("count")
                    .and_then(|value| value.value().as_i64())
                    .unwrap_or(0);
                Ok(vec![("count".to_string(), CVal::json(json!(count + 1)))])
            }),
        )
        .unwrap();
    graph.add_edge(START, "step").unwrap();
    let mut registry = GraphRegistry::new();
    registry.register(
        "chain",
        Arc::new(graph.compile(CompileOpts::default()).unwrap()),
    );
    registry
}

pub async fn json_call(router: &Router, method: &str, uri: &str, body: Option<Value>) -> Value {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(
            body.map(|value| Body::from(value.to_string()))
                .unwrap_or_else(Body::empty),
        )
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    assert!(
        response.status().is_success(),
        "{method} {uri}: {}",
        response.status()
    );
    serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap()
}

//! Scoped message-only observation, using the engine's existing snapshot/delta reconstruction.
//! The messages channel may be materialized internally; unrelated state is never loaded.
use crate::error::{ApiError, ApiResult};
use crate::state::{App, ReqAuth};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use quantum_agent::checkpoint::value::CVal;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const MAX_PAGE_BYTES: usize = 1_048_576;

#[derive(Deserialize)]
pub struct TranscriptQuery {
    engagement: String,
    workspace: String,
    after_index: Option<u64>,
    limit: Option<usize>,
}

#[derive(Serialize)]
struct Event<'a> {
    index: u64,
    #[serde(rename = "type")]
    kind: &'a str,
    content: &'a Value,
    tool_calls: &'a Value,
}

struct Counter {
    bytes: usize,
    remaining: usize,
}
impl std::io::Write for Counter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > self.remaining {
            return Err(std::io::ErrorKind::FileTooLarge.into());
        }
        self.bytes += bytes.len();
        self.remaining -= bytes.len();
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn events_page<'a>(
    session: &str,
    messages: impl Iterator<Item = &'a Value>,
    after: u64,
    limit: usize,
) -> ApiResult<Vec<Value>> {
    static EMPTY_TOOLS: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| json!([]));
    // Reserve the exact envelope using the largest possible next-index encoding.
    let envelope =
        json!({"session": session, "after_index": after, "next_index": u64::MAX, "events": []});
    let mut remaining = MAX_PAGE_BYTES
        - serde_json::to_vec(&envelope)
            .map_err(|_| ApiError::internal("invalid transcript envelope"))?
            .len();
    let mut events = Vec::new();
    let start = usize::try_from(after).unwrap_or(usize::MAX);
    for (offset, message) in messages.skip(start).take(limit).enumerate() {
        let event = Event {
            index: after
                .checked_add(offset as u64)
                .ok_or_else(|| ApiError::internal("invalid transcript cursor"))?,
            kind: message.get("type").and_then(Value::as_str).unwrap_or("ai"),
            content: message.get("content").unwrap_or(&Value::Null),
            tool_calls: message.get("tool_calls").unwrap_or(&EMPTY_TOOLS),
        };
        let separator = usize::from(!events.is_empty());
        let mut counter = Counter {
            bytes: 0,
            remaining: remaining.saturating_sub(separator),
        };
        if serde_json::to_writer(&mut counter, &event).is_err() {
            if events.is_empty() {
                return Err(ApiError::new(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "one transcript event exceeds the page byte limit",
                ));
            }
            break;
        }
        remaining -= counter.bytes + separator;
        events.push(
            serde_json::to_value(event)
                .map_err(|_| ApiError::internal("invalid transcript event"))?,
        );
    }
    Ok(events)
}

pub async fn get(
    State(app): State<App>,
    who: ReqAuth,
    Path(id): Path<String>,
    Query(query): Query<TranscriptQuery>,
) -> ApiResult<Response> {
    super::validate_uuid(&id, "thread")?;
    let engagement = query.engagement.trim();
    let workspace = query.workspace.trim();
    if engagement.is_empty() || workspace.is_empty() {
        return Err(ApiError::bad_request("missing session binding"));
    }
    let thread = super::threads::authorized_thread(&app, &who, &id, "read", json!({})).await?;
    let bound_engagement = thread
        .metadata
        .get("engagement_name")
        .and_then(Value::as_str);
    let bound_workspace = thread
        .metadata
        .get("workspace_path")
        .and_then(Value::as_str);
    if bound_engagement.is_none() || bound_workspace.is_none() {
        return Err(ApiError::conflict(
            "unbound session requires explicit adoption",
        ));
    }
    if bound_engagement != Some(engagement) || bound_workspace != Some(workspace) {
        return Err(app.thread_missing(&id));
    }
    let after = query.after_index.unwrap_or(0);
    let limit = query.limit.unwrap_or(40).clamp(1, 100);
    let graph = super::threads::graph_for_thread(&app, &thread).await?;
    let events = if let Some(graph) = graph {
        // Live get_state must still prepare the original graph's tasks before
        // applying completed pending writes. Preserve its internal control
        // channels, not unrelated application state (files, artifacts, etc.).
        let mut controls: Vec<String> = graph
            .channels()
            .keys()
            .filter(|channel| !graph.state.contains_key(*channel))
            .cloned()
            .collect();
        controls.extend(
            [
                quantum_agent::constants::ERROR,
                quantum_agent::constants::INTERRUPT,
                quantum_agent::constants::RESUME,
                quantum_agent::constants::SCHEDULED,
            ]
            .into_iter()
            .map(str::to_owned),
        );
        let projection = app.saver.messages_view(controls);
        let snapshot = quantum_agent::pregel::get_state(&graph, &projection, &id, None, false)
            .await
            .map_err(|error| {
                if error.kind() == "NotImplementedError" {
                    ApiError::new(StatusCode::NOT_IMPLEMENTED, error.str_py())
                } else {
                    ApiError::from(error)
                }
            })?;
        match snapshot
            .values
            .iter()
            .find(|(channel, _)| channel == "messages")
            .map(|(_, value)| value)
        {
            Some(CVal::Seq(messages)) => {
                events_page(&id, messages.iter().map(AsRef::as_ref), after, limit)?
            }
            Some(CVal::One(messages)) if messages.is_array() => {
                events_page(&id, messages.as_array().unwrap().iter(), after, limit)?
            }
            Some(CVal::One(messages)) if !messages.is_null() => {
                return Err(ApiError::new(
                    StatusCode::BAD_GATEWAY,
                    "invalid authoritative messages state",
                ));
            }
            _ => Vec::new(),
        }
    } else {
        let config = quantum_agent::checkpoint::base::CheckpointConfig::new(&id, "", None);
        let persisted = app.saver.has_checkpoint(&config).await.map_err(|error| {
            if error.kind() == "NotImplementedError" {
                ApiError::new(StatusCode::NOT_IMPLEMENTED, error.str_py())
            } else {
                ApiError::from(error)
            }
        })?;
        if persisted {
            return Err(ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "session graph is unavailable for persisted transcript",
            ));
        }
        Vec::new()
    };
    let next = after
        .checked_add(events.len() as u64)
        .ok_or_else(|| ApiError::internal("invalid transcript cursor"))?;
    let page = json!({"session": id, "after_index": after, "next_index": next, "events": events});
    let body =
        serde_json::to_vec(&page).map_err(|_| ApiError::internal("invalid transcript page"))?;
    if body.len() > MAX_PAGE_BYTES {
        return Err(ApiError::internal("transcript page exceeds byte limit"));
    }
    let current = app.meta.thread_get(&id).await?;
    if !current.is_some_and(|current| {
        current.thread_id == thread.thread_id
            && current.created_at == thread.created_at
            && current.metadata == thread.metadata
    }) {
        return Err(app.thread_missing(&id));
    }
    Ok((
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        body,
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use quantum_agent::channels::Channel;
    use quantum_agent::prelude::*;
    use serde_json::json;

    use crate::model::Thread;
    use crate::{AppState, GraphRegistry, ServerConfig};

    fn graph() -> Arc<Graph> {
        let mut state = StateGraph::new([("messages", Channel::LastValue)]);
        state
            .add_node("noop", node_fn(|_, _| async { Ok(Vec::new()) }))
            .unwrap();
        state.add_edge(START, "noop").unwrap();
        state.add_edge("noop", END).unwrap();
        Arc::new(state.compile(CompileOpts::default()).unwrap())
    }

    #[tokio::test]
    async fn graph_selection_keeps_the_authorized_thread_snapshot() {
        let first = graph();
        let second = graph();
        let mut registry = GraphRegistry::new();
        registry.register("first", first.clone());
        registry.register("second", second);
        let app = AppState::new(ServerConfig::in_memory(registry)).await;
        let id = "286e519a-a464-4772-9b22-f92716123e91";
        let metadata =
            json!({"graph_id":"first", "engagement_name":"fixture", "workspace_path":"/synthetic"});
        let authorized = Thread::new(id.into(), metadata.as_object().unwrap().clone());
        app.meta.thread_put(authorized.clone()).await.unwrap();
        let changed =
            json!({"graph_id":"second", "engagement_name":"other", "workspace_path":"/other"});
        app.meta
            .thread_put(Thread::new(id.into(), changed.as_object().unwrap().clone()))
            .await
            .unwrap();
        let selected = super::super::threads::graph_for_thread(&app, &authorized)
            .await
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&selected, &first));
    }
}

//! Compiled as an external SDK consumer under every supported feature combination.
use futures_core::Stream;
use quantum_agent_sdk::thread_stream::{
    EventStream, FallibleEventStream, SubscribeParams, SubscriptionError, ThreadStream,
    ThreadStreamOptions, Transport,
};
use quantum_agent_sdk::{ApiKey, Client, Error, Headers, Timeout, get_client};
use serde_json::{Value, json};

fn stream_of<S: Stream<Item = T>, T>(_: S) {}

#[test]
fn public_configuration_is_local_and_typed() {
    use quantum_agent_sdk::get_headers;

    assert_eq!(ApiKey::None.resolve(), None);
    assert_eq!(
        ApiKey::Key("test-key".into()).resolve().as_deref(),
        Some("test-key")
    );
    let headers = get_headers(&ApiKey::Key("test-key".into()), None).unwrap();
    assert!(
        headers
            .iter()
            .any(|(name, value)| name == "x-api-key" && value == "test-key")
    );
    let reserved = vec![("x-api-key".into(), "override".into())];
    assert!(matches!(
        get_headers(&ApiKey::None, Some(&reserved)),
        Err(Error::Value(_))
    ));
    assert!(matches!(
        get_client(None, ApiKey::None, Some(reserved), None),
        Err(Error::Value(_))
    ));
    assert_eq!(
        Timeout::all(2.0),
        Timeout {
            connect: Some(2.0),
            read: Some(2.0),
            write: Some(2.0),
            pool: Some(2.0)
        }
    );
    assert_eq!(
        Timeout::none(),
        Timeout {
            connect: None,
            read: None,
            write: None,
            pool: None
        }
    );
}

type ClientFactory<C> =
    fn(Option<&str>, ApiKey, Option<Headers>, Option<Timeout>) -> Result<C, Error>;

#[allow(dead_code)]
fn public_contract(thread: &ThreadStream) {
    let _: ClientFactory<Client> = get_client;
    let _: fn(&ThreadStream, SubscribeParams) -> EventStream = ThreadStream::subscribe;
    let _: fn(&ThreadStream, SubscribeParams) -> FallibleEventStream = ThreadStream::try_subscribe;
    stream_of::<_, Value>(thread.subscribe(SubscribeParams::default()));
    stream_of::<_, Result<Value, SubscriptionError>>(
        thread.try_subscribe(SubscribeParams::default()),
    );
    let _ = ThreadStreamOptions {
        run_start_timeout: None,
        transport: Transport::WebSocket,
        ..Default::default()
    };
    fn error<E: std::error::Error + Send + Sync>() {}
    error::<SubscriptionError>();
    let _ = SubscriptionError::Overflow { capacity: 1 };
    let _: fn(Error) -> SubscriptionError = SubscriptionError::RunStart;
    let _: fn(Error) -> SubscriptionError = SubscriptionError::Transport;
}

// These examples are deliberately external consumers: they use only public SDK APIs
// and fixed payloads, without a server, environment credentials, or a runtime.
#[test]
fn legacy_response_views_preserve_wire_payloads() {
    use quantum_agent_sdk::schema::{
        Assistant, AssistantVersion, Run, RunStatus, SearchItem, Thread, ThreadStatus,
    };

    let old_assistant = json!({"assistant_id": "a1", "graph_id": "graph", "name": "helper"});
    let assistant: AssistantVersion = serde_json::from_value(old_assistant.clone()).unwrap();
    assert_eq!(assistant.assistant_id, "a1");
    assert_eq!(assistant.graph_id, "graph");
    assert_eq!(assistant.updated_at, None);
    assert_eq!(assistant.description, None);
    let _: &Assistant = &assistant; // Historical alias remains usable as the original type.
    assert_eq!(serde_json::to_value(&assistant).unwrap(), old_assistant);

    let future_thread = json!({
        "thread_id": "t1", "status": "idle", "values": {"answer": 42},
        "extracted": null, "future_field": {"nested": [1, null]}
    });
    let thread: Thread = serde_json::from_value(future_thread.clone()).unwrap();
    assert_eq!(thread.thread_id, "t1");
    assert_eq!(thread.status, Some(ThreadStatus::Idle));
    assert_eq!(thread.extracted, None);
    assert!(thread.interrupts.is_empty());
    assert_eq!(serde_json::to_value(&thread).unwrap(), future_thread);

    // A new enum value or a malformed field does not prevent a response view
    // being used, and serializing the view keeps the original unrecognized data.
    let future_run = json!({"run_id": "r1", "status": "future-status", "thread_id": 99});
    let run: Run = serde_json::from_value(future_run.clone()).unwrap();
    assert_eq!(run.run_id, "r1");
    assert_eq!(run.status, None);
    assert_eq!(run.thread_id, "");
    assert_eq!(serde_json::to_value(&run).unwrap(), future_run);
    assert_eq!(RunStatus::parse("success"), Some(RunStatus::Success));
    assert_eq!(RunStatus::parse("future-status"), None);
    assert!(serde_json::from_value::<RunStatus>(json!("future-status")).is_err());

    let item_json = json!({"namespace": ["notes"], "key": "k", "value": {"text": "hello"}});
    let item: SearchItem = serde_json::from_value(item_json.clone()).unwrap();
    assert_eq!(item.score, None);
    assert_eq!(item.key, "k");
    assert_eq!(serde_json::to_value(item).unwrap(), item_json);
}

#[test]
fn legacy_request_shapes_remain_stable() {
    use quantum_agent_sdk::schema::{
        Command, Interrupts, LangSmithTracing, StreamMode, StreamModes,
    };

    let modes: StreamModes = StreamMode::Updates.into();
    assert_eq!(serde_json::to_value(modes).unwrap(), json!("updates"));
    let modes: StreamModes = [StreamMode::Values, StreamMode::MessagesTuple].into();
    assert_eq!(
        serde_json::to_value(modes).unwrap(),
        json!(["values", "messages-tuple"])
    );
    assert_eq!(serde_json::to_value(Interrupts::All).unwrap(), json!("*"));
    assert_eq!(
        serde_json::to_value(Interrupts::nodes(["first", "second"])).unwrap(),
        json!(["first", "second"])
    );

    let old_command: Command =
        serde_json::from_value(json!({"resume": {"answer": "yes"}, "future": true})).unwrap();
    assert_eq!(old_command.to_value(), json!({"resume": {"answer": "yes"}}));
    assert_eq!(
        serde_json::to_value(Command::update(json!({"count": 1}))).unwrap(),
        json!({"update": {"count": 1}})
    );
    assert_eq!(serde_json::to_value(Command::default()).unwrap(), json!({}));
    let tracing: LangSmithTracing = serde_json::from_value(json!({})).unwrap();
    assert_eq!(serde_json::to_value(tracing).unwrap(), json!({}));
}

#[test]
fn api_errors_keep_typed_status_and_message() {
    use quantum_agent_sdk::errors::{ApiError, ApiErrorKind, TransportKind};

    for (status, kind) in [
        (400, ApiErrorKind::BadRequest),
        (401, ApiErrorKind::Authentication),
        (403, ApiErrorKind::PermissionDenied),
        (404, ApiErrorKind::NotFound),
        (409, ApiErrorKind::Conflict),
        (422, ApiErrorKind::UnprocessableEntity),
        (429, ApiErrorKind::RateLimit),
        (418, ApiErrorKind::Status),
        (500, ApiErrorKind::InternalServer),
        (503, ApiErrorKind::InternalServer),
    ] {
        assert_eq!(ApiErrorKind::from_status(status), kind);
    }
    let body = json!({"error": {"message": "not found"}, "code": "missing", "future": true});
    let error = Error::Api(Box::new(ApiError::new(
        ApiErrorKind::NotFound,
        404,
        "Not Found",
        Some(body.clone()),
    )));
    assert_eq!(error.status(), Some(404));
    assert_eq!(error.python_name(), "NotFoundError");
    let api = error.api().unwrap();
    assert_eq!(api.message, "not found");
    assert_eq!(api.code.as_deref(), Some("missing"));
    assert_eq!(api.body.as_ref(), Some(&body));
    let fallback = ApiError::new(
        ApiErrorKind::Status,
        418,
        "Teapot",
        Some(json!({"detail": ""})),
    );
    assert_eq!(fallback.message, "418 Teapot");
    let timeout = Error::Transport {
        kind: TransportKind::Timeout,
        message: "timed out".into(),
    };
    assert_eq!(timeout.status(), None);
    assert!(timeout.api().is_none());
    assert_eq!(timeout.python_name(), "TimeoutException");
    let ws = Error::WebSocket {
        status: None,
        close_code: Some(4403),
        message: "closed".into(),
    };
    assert_eq!(ws.status(), None);
    assert_eq!(ws.stream_status(), Some(403));
}

#[test]
fn legacy_sse_consumer_handles_chunking_and_decode_errors() {
    use quantum_agent_sdk::sse::{BytesLineDecoder, SseDecoder};

    let mut lines = BytesLineDecoder::new();
    let mut decoder = SseDecoder::default();
    let mut events = Vec::new();
    for chunk in [
        &b"id: 7\r\nevent: updates\r\ndata: {\"value\":"[..],
        &b"1}\r\n\r\n"[..],
    ] {
        for line in lines.decode(chunk) {
            if let Some(event) = decoder.decode(&line).unwrap() {
                events.push(event);
            }
        }
    }
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].id.as_deref(), Some("7"));
    assert_eq!(events[0].event, "updates");
    assert_eq!(events[0].data, json!({"value": 1}));
    assert_eq!(decoder.last_event_id(), Some("7"));

    let mut invalid = SseDecoder::default();
    assert!(invalid.decode(b"data: not-json").unwrap().is_none());
    assert!(matches!(invalid.decode(b""), Err(Error::Decode(_))));
}

// Old application-shaped call sites must continue to compile without executing
// network operations as part of this offline contract.
#[allow(dead_code)]
async fn legacy_async_consumer(client: &Client) -> Result<String, Error> {
    use quantum_agent_sdk::threads::ThreadGet;

    let thread = client.threads.get("thread-1", ThreadGet::default()).await?;
    Ok(thread.thread_id)
}

#[cfg(feature = "blocking")]
#[allow(dead_code)]
fn blocking_contract() {
    use quantum_agent_sdk::blocking::{SyncClient, SyncIter, SyncThreadStream, get_sync_client};
    let _: ClientFactory<SyncClient> = get_sync_client;
    let _: fn(&SyncThreadStream, SubscribeParams) -> SyncIter<Value> = SyncThreadStream::subscribe;
    let _: fn(&SyncClient, &str) -> Result<String, Error> = |client, id| {
        let thread = client.threads.get(id, Default::default())?;
        Ok(thread.thread_id)
    };
}

#[cfg(feature = "blocking")]
#[test]
fn blocking_configuration_reports_the_same_local_error() {
    use quantum_agent_sdk::blocking::get_sync_client;

    let headers = vec![("x-api-key".into(), "not-a-real-key".into())];
    assert!(matches!(
        get_sync_client(None, ApiKey::None, Some(headers), None),
        Err(Error::Value(_))
    ));
}

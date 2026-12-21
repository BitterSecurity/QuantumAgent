//! Async client for Quantum Agent assistants, threads, runs, crons, and stores.
//!
//! # Configure and close a client
//!
//! Constructing a client does not send a request. Explicitly use [`ApiKey::None`]
//! when no credentials should be read from the environment. [`ApiKey::FromEnv`]
//! instead checks `QUANTUM_AGENT_API_KEY`, `LANGSMITH_API_KEY`, then
//! `LANGCHAIN_API_KEY`; use [`ApiKey::Key`] for an explicit key. This example
//! uses Tokio's runtime and macros; applications should add `tokio` with the
//! `rt-multi-thread` and `macros` features.
//!
//! ```
//! use quantum_agent_sdk::{get_client, ApiKey, Headers, Timeout};
//!
//! # #[tokio::main]
//! # async fn main() -> Result<(), quantum_agent_sdk::Error> {
//! let headers: Headers = vec![("x-client-name".into(), "example".into())];
//! let timeout = Timeout { connect: Some(3.0), read: Some(30.0), ..Default::default() };
//! let client = get_client(Some("http://127.0.0.1:2024"), ApiKey::None, Some(headers), Some(timeout))?;
//! // Use client.threads, client.runs, etc. here.
//! client.aclose().await;
//! # Ok(())
//! # }
//! ```
//!
//! [`Client::aclose`] closes the shared HTTP client, including its clones and
//! sub-clients; close active thread streams first. `url = None` selects the
//! in-process transport and requires an installed [`configure_loopback_transport`]
//! handler for requests; it does not select a local network server. `Timeout::write`
//! is accepted but not applied; `pool` bounds the wait for a request slot.
//!
//! # Typed failures
//!
//! Match error variants rather than parsing their messages. This example is
//! entirely local and demonstrates the reserved API-key header check:
//!
//! ```
//! use quantum_agent_sdk::{get_client, ApiKey, Error};
//! let headers = vec![("x-api-key".into(), "not-a-real-key".into())];
//! let result = get_client(Some("http://127.0.0.1:2024"), ApiKey::None, Some(headers), None);
//! assert!(matches!(result, Err(Error::Value(_))));
//! ```
//!
//! Server responses can produce [`Error::Api`] with an [`ApiErrorKind`] and
//! status; connection and timeout failures use [`Error::Transport`] and a
//! [`TransportKind`]. Decoding, failed runs, and WebSocket failures have
//! separate variants. Some operations return status errors as
//! [`ApiErrorKind::Http`] rather than mapping the status to a specific kind.
//!
//! # Fallible subscriptions
//!
//! This example is compile-checked, but requires a running server and is not
//! executed by doctests. Add `futures-util` and `serde_json` to your application
//! for `StreamExt` and JSON values.
//! A stream is registered when first polled; starting a run before polling, as
//! below, does not guarantee delivery of earlier events. Consume promptly: each
//! shared subscription buffers at most [`thread_stream::SUBSCRIPTION_CAPACITY`] events.
//! On overflow, buffered events are delivered first, then an error signals
//! that at least one event was lost. Other subscribers continue independently.
//!
//! ```no_run
//! use std::time::Duration;
//! use futures_util::StreamExt;
//! use quantum_agent_sdk::{get_client, ApiKey};
//! use quantum_agent_sdk::thread_stream::{SubscribeParams, SubscriptionError, ThreadStreamOptions};
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let client = get_client(Some("http://127.0.0.1:2024"), ApiKey::None, None, None)?;
//! let thread = client.threads.stream(None, "agent", ThreadStreamOptions {
//!     run_start_timeout: Some(Duration::from_secs(10)),
//!     ..Default::default()
//! });
//! // Always close the stream and client, including on an error.
//! let result: Result<(), Box<dyn std::error::Error>> = async {
//!     thread.run_start(Some(serde_json::json!({"messages": []})), None, None, None).await?;
//!     let mut events = thread.try_subscribe(SubscribeParams::channels(&["updates"]));
//!     while let Some(item) = events.next().await {
//!         match item {
//!             Ok(event) => println!("{event}"),
//!             Err(error @ SubscriptionError::Overflow { .. }) => {
//!                 // Events were lost; reconcile state before continuing.
//!                 return Err(error.into());
//!             }
//!             Err(SubscriptionError::RunStart(error) | SubscriptionError::Transport(error)) => {
//!                 return Err(error.into());
//!             }
//!         }
//!     }
//!     Ok(())
//! }.await;
//! thread.close().await;
//! client.aclose().await;
//! result
//! # }
//! ```
//!
//! `run_start_timeout` bounds a subscription's wait for an *in-flight*
//! `run.start`, not the overall stream or the start request itself. A normal
//! end can mean completion or interruption. The legacy `subscribe` and derived
//! event streams end on error without exposing it; use `try_subscribe` when
//! distinguishing failure matters. Dropping a subscription unregisters it.
//!
//! # Features
//!
//! The default features are `rustls` (HTTPS and secure WebSockets) and
//! `blocking` (the synchronous client). Plain HTTP and asynchronous APIs work
//! without default features. For example, use
//! `quantum-agent-sdk = { version = "...", default-features = false, features = ["rustls"] }`
//! for TLS without the blocking client. The `blocking` module is only available
//! when that feature is enabled.

#![forbid(unsafe_code)]

pub mod assistants;
pub mod chat_stream;
pub mod crons;
pub mod errors;
pub mod handlers;
pub mod http;
pub mod runs;
pub mod schema;
pub mod sse;
pub mod projections;
pub mod store;
pub mod thread_stream;
pub mod threads;
#[cfg(feature = "blocking")]
pub mod blocking;
mod util;
pub mod ws;

use std::sync::Arc;
use std::time::Duration;

pub use indexmap;

pub use errors::{ApiError, ApiErrorKind, Error, Result, TransportKind};
pub use http::{Headers, HttpClient, LoopbackService, OnResponse, Params, ResponseInfo, SseStream, configure_loopback_transport};
pub use schema::*;
pub use sse::StreamPart;
pub use util::{RequestOptions, truthy};

/// The compatibility version in the SDK's User-Agent header.
pub const VERSION: &str = "0.4.14";

/// Headers the caller may not set (`RESERVED_HEADERS`).
pub const RESERVED_HEADERS: [&str; 1] = ["x-api-key"];

/// `api_key=` of [`get_client`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ApiKey {
    /// Not provided: read `QUANTUM_AGENT_API_KEY`, `LANGSMITH_API_KEY`, then `LANGCHAIN_API_KEY`.
    #[default]
    FromEnv,
    /// Explicit `None`: send no key.
    None,
    Key(String),
}

impl ApiKey {
    /// `_get_api_key`.
    pub fn resolve(&self) -> Option<String> {
        match self {
            ApiKey::Key(k) => Some(k.clone()),
            ApiKey::None => None,
            ApiKey::FromEnv => ["QUANTUM_AGENT", "LANGSMITH", "LANGCHAIN"].iter().find_map(|p| {
                std::env::var(format!("{p}_API_KEY"))
                    .ok()
                    .filter(|v| !v.is_empty())
                    .map(|v| v.trim().trim_matches('"').trim_matches('\'').to_string())
            }),
        }
    }
}

/// `timeout=`: seconds per phase (httpx `Timeout`). Defaults: connect 5, read 300, write 300,
/// pool 5. `connect` and `read` are `reqwest`'s; `pool` bounds the wait for one of the
/// client's [`http::MAX_CONNECTIONS`] request slots (httpx's default pool limit). `write` is
/// accepted but not applied: `reqwest` exposes no per-write hook (request bodies are in-memory
/// buffers handed to the socket in one go).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Timeout {
    pub connect: Option<f64>,
    pub read: Option<f64>,
    pub write: Option<f64>,
    pub pool: Option<f64>,
}

impl Default for Timeout {
    fn default() -> Self {
        Timeout { connect: Some(5.0), read: Some(300.0), write: Some(300.0), pool: Some(5.0) }
    }
}

impl Timeout {
    /// `Timeout(seconds)`: the same limit for every phase.
    pub fn all(secs: f64) -> Self {
        Timeout { connect: Some(secs), read: Some(secs), write: Some(secs), pool: Some(secs) }
    }
    /// `Timeout(None)`: no limits.
    pub fn none() -> Self {
        Timeout { connect: None, read: None, write: None, pool: None }
    }
}

/// `_get_headers`: user agent, custom headers, then `x-api-key`.
pub fn get_headers(api_key: &ApiKey, custom: Option<&Headers>) -> Result<Headers> {
    let custom = custom.cloned().unwrap_or_default();
    for (k, _) in &custom {
        if RESERVED_HEADERS.contains(&k.as_str()) {
            return Err(Error::Value(format!("Cannot set reserved header '{k}'")));
        }
    }
    let mut h: Headers = vec![("User-Agent".into(), format!("quantum-agent-sdk/{VERSION}"))];
    http::merge_headers(&mut h, &custom);
    if let Some(k) = api_key.resolve() {
        http::merge_headers(&mut h, &vec![("x-api-key".into(), k)]);
    }
    Ok(h)
}

/// Create a client (`get_client`). With `url=None` the client talks to the in-process handler
/// installed with [`configure_loopback_transport`] (upstream: the ASGI app of the server the
/// client runs in), at base URL `http://api`.
pub fn get_client(url: Option<&str>, api_key: ApiKey, headers: Option<Headers>, timeout: Option<Timeout>) -> Result<Client> {
    let http = build_http(url, api_key, headers, timeout)?;
    Ok(Client::new(http))
}

pub(crate) fn build_http(url: Option<&str>, api_key: ApiKey, headers: Option<Headers>, timeout: Option<Timeout>) -> Result<HttpClient> {
    let loopback = url.is_none();
    let url = url.unwrap_or("http://api");
    let headers = get_headers(&api_key, headers.as_ref())?;
    let mut map = reqwest::header::HeaderMap::new();
    for (k, v) in &headers {
        let name = reqwest::header::HeaderName::from_bytes(k.as_bytes()).map_err(|e| Error::Value(e.to_string()))?;
        let value = reqwest::header::HeaderValue::from_str(v).map_err(|e| Error::Value(e.to_string()))?;
        map.insert(name, value);
    }
    let t = timeout.unwrap_or_default();
    // httpx keeps a cookie jar per client and its default pool: 20 idle connections, idle
    // for at most 5 s.
    let jar = Arc::new(reqwest::cookie::Jar::default());
    let mut b = reqwest::Client::builder()
        .default_headers(map)
        .redirect(reqwest::redirect::Policy::none())
        .cookie_provider(jar.clone())
        .pool_max_idle_per_host(20)
        .pool_idle_timeout(Duration::from_secs(5));
    if let Some(c) = t.connect {
        b = b.connect_timeout(Duration::from_secs_f64(c));
    }
    if let Some(r) = t.read {
        b = b.read_timeout(Duration::from_secs_f64(r));
    }
    let client = b.build().map_err(Error::from)?;
    let http = HttpClient::new(client, url)
        .with_default_headers(headers)
        .with_cookie_jar(jar)
        .with_pool_limit(http::MAX_CONNECTIONS, t.pool.map(Duration::from_secs_f64));
    Ok(if loopback { http.in_process() } else { http })
}

/// Top-level client (upstream `LangGraphClient`).
#[derive(Clone)]
pub struct Client {
    pub http: HttpClient,
    pub assistants: assistants::AssistantsClient,
    pub threads: threads::ThreadsClient,
    pub runs: runs::RunsClient,
    pub crons: crons::CronClient,
    pub store: store::StoreClient,
}

impl Client {
    /// `await client.aclose()`: close the HTTP client; later requests through it (or any
    /// sub-client) fail (`RuntimeError: Cannot send a request, as the client has been closed.`).
    pub async fn aclose(&self) {
        self.http.close();
    }

    /// Build the sub-clients over one HTTP client.
    pub fn new(http: HttpClient) -> Self {
        Client {
            assistants: assistants::AssistantsClient::new(http.clone()),
            threads: threads::ThreadsClient::new(http.clone()),
            runs: runs::RunsClient::new(http.clone()),
            crons: crons::CronClient::new(http.clone()),
            store: store::StoreClient::new(http.clone()),
            http,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headers() {
        let h = get_headers(&ApiKey::Key("k".into()), Some(&vec![("X-A".into(), "1".into())])).unwrap();
        assert_eq!(h[0].1, format!("quantum-agent-sdk/{VERSION}"));
        assert!(h.iter().any(|(k, v)| k == "x-api-key" && v == "k"));
        assert!(get_headers(&ApiKey::None, Some(&vec![("x-api-key".into(), "1".into())])).is_err());
        let h = get_headers(&ApiKey::None, Some(&vec![("User-Agent".into(), "me".into())])).unwrap();
        assert_eq!(h, vec![("User-Agent".to_string(), "me".to_string())]);
    }
}

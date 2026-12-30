//! HTTP client for [A2A Protocol](https://a2a-protocol.org/) v1.0 agents:
//! discover an agent card, send messages, stream and subscribe to task
//! events, cancel and list tasks, and manage push notification configs.
//!
//! Use it to call any A2A agent, whether it is built with
//! [`turul-a2a`](https://docs.rs/turul-a2a) or not. The crate depends only
//! on [`turul-a2a-types`](https://docs.rs/turul-a2a-types) and
//! [`turul-a2a-proto`](https://docs.rs/turul-a2a-proto), not on the server.
//!
//! # Example
//!
//! ```toml
//! [dependencies]
//! turul-a2a-client = "0.3"
//! turul-http = { version = "0.0.1", features = ["hyper"] }
//! turul-rt = "0.0.1"
//! ```
//!
//! ```rust,no_run
//! use std::sync::Arc;
//! use turul_a2a_client::prelude::*;
//! use turul_http::{TcpConnector, hyper::Client};
//! use turul_rt::net::Net;
//!
//! #[turul_rt::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let http = Client::builder().connector(TcpConnector::new(Net::current()?)).build()?;
//!     let client = A2aClient::discover("http://localhost:3000", Arc::new(http)).await?;
//!
//!     let reply = client.send_message(MessageBuilder::new().text("hello")).await?;
//!     if let Some(task) = reply.task() {
//!         println!("{}", artifact_text(task));
//!     }
//!     Ok(())
//! }
//! ```
//!
//! # Transport and runtime
//!
//! The application gives the client its [`HttpClient`]. `turul_http::hyper::Client` is the one for native targets; for
//! `https` build it with a `turul_http::tls::TlsConnector`. Clients that share one `Arc` share its connections.
//!
//! Calls run inside a `turul-rt` runtime, on its native or its Tokio backend. Outside one, a call with a timeout fails
//! with [`HttpError::InvalidRequest`].
//!
//! `turul_http::hyper::Client` follows no redirects and reads no proxy variables. An application that needs either
//! implements [`HttpClient`] over a client that has it.
//!
//! # Features
//!
//! | Feature | Enables |
//! |---|---|
//! | `grpc` | `A2aGrpcClient` over the gRPC transport (native targets only) |
//!
//! # WebAssembly
//!
//! The HTTP+JSON client builds for `wasm32-unknown-unknown` and runs on a JavaScript host (a browser or Node) over
//! `turul_http::fetch::FetchClient`. Make a `turul_rt::Runtime`, keep it, and give its handle to
//! `RuntimeHandle::set_default`, so that timeouts work in code the host calls. On wasm, [`SseStream`] and
//! [`TypedSseStream`] are not `Send`, and the `grpc` feature does not build. In a browser, a server on another origin
//! must send CORS headers, and `fetch` follows redirects itself.
//!
//! # Where next
//!
//! - [`A2aClient::send_streaming_message`] and [`A2aClient::subscribe_to_task`]
//!   for typed [`StreamEvent`] streams
//! - [`ClientAuth`] for bearer and API key credentials
//! - [`turul-a2a`](https://docs.rs/turul-a2a) to build the agent being called

#![cfg_attr(docsrs, feature(doc_cfg))]

pub mod builders;
mod error;
#[cfg(feature = "grpc")]
pub mod grpc;
pub mod prelude;
pub mod response;
pub mod sse;

use std::fmt;
use std::sync::Arc;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use turul_a2a_proto as pb;
use turul_a2a_types::wire;
use turul_http::http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use turul_http::http::{HeaderValue, request};
use turul_http::{Body, Bytes, Method, Request, Response, SendOptions};
use turul_rt_core::{Duration, Instant, RuntimeHandle};
use url::Url;

pub use builders::MessageBuilder;
pub use error::A2aClientError;
pub use sse::{SseEvent, SseStream, StreamEvent, TypedSseEvent, TypedSseStream};
pub use turul_http::{HttpClient, HttpError};

/// Auth configuration for the client.
#[derive(Debug, Clone, Default)]
pub enum ClientAuth {
    /// Sends no credentials.
    #[default]
    None,
    /// Sends the token in an `Authorization: Bearer` header.
    Bearer(String),
    /// Sends an API key in a custom request header.
    ApiKey {
        /// Name of the request header that carries the key.
        header: String,
        /// API key value sent as the header value.
        key: String,
    },
}

/// The timeout of a client that sets none. It is longer than a server's default blocking send.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

/// The response limit of a client that sets none.
const DEFAULT_MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

/// `url` without the user name and password it may carry, for printing.
fn without_userinfo(url: &str) -> String {
    let Ok(mut parsed) = Url::parse(url) else {
        return "<not a URL>".to_string();
    };
    if parsed.username().is_empty() && parsed.password().is_none() {
        return url.to_string();
    }
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    parsed.to_string()
}

/// A2A client for communicating with A2A agents.
#[derive(Clone)]
pub struct A2aClient {
    base_url: String,
    tenant: Option<String>,
    auth: ClientAuth,
    extensions: Vec<String>,
    http: Arc<dyn HttpClient>,
    /// The runtime the client was made on, which times calls made from a task that has none.
    runtime: Option<RuntimeHandle>,
    timeout: Option<Duration>,
    max_response_bytes: usize,
    agent_card: Option<pb::AgentCard>,
}

impl fmt::Debug for A2aClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("A2aClient")
            .field("base_url", &without_userinfo(&self.base_url))
            .field("tenant", &self.tenant)
            .field("extensions", &self.extensions)
            .field("timeout", &self.timeout)
            .field("max_response_bytes", &self.max_response_bytes)
            .finish_non_exhaustive()
    }
}

impl A2aClient {
    /// Create a client pointing at a base URL, which sends its requests with `http`.
    pub fn new(base_url: impl Into<String>, http: Arc<dyn HttpClient>) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            tenant: None,
            auth: ClientAuth::None,
            extensions: Vec::new(),
            http,
            runtime: RuntimeHandle::try_current(),
            timeout: Some(DEFAULT_TIMEOUT),
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            agent_card: None,
        }
    }

    /// Bounds each call: a unary one to the end of its response, a streaming one to its response head. A stream may
    /// stay open for as long as it likes. The default is 60 seconds; `None` sets no bound.
    pub fn with_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.timeout = timeout;
        self
    }

    /// The largest response body, or single stream event, that is accepted. The default is 64 MiB.
    pub fn with_max_response_bytes(mut self, limit: usize) -> Self {
        self.max_response_bytes = limit;
        self
    }

    /// Sets the credentials sent with every request.
    pub fn with_auth(mut self, auth: ClientAuth) -> Self {
        self.auth = auth;
        self
    }

    /// Routes requests under `tenant` by prefixing the path with it.
    pub fn with_tenant(mut self, tenant: impl Into<String>) -> Self {
        self.tenant = Some(tenant.into());
        self
    }

    /// Activate one or more A2A protocol extensions on outbound requests
    /// by sending an `A2A-Extensions` header (comma-separated URIs). The
    /// server may echo the negotiated set on the response. Calling this
    /// replaces any previously set extension URIs.
    pub fn with_extensions<I, S>(mut self, uris: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.extensions = uris.into_iter().map(Into::into).collect();
        self
    }

    /// Discover the agent by fetching `/.well-known/agent-card.json`.
    ///
    /// # Errors
    ///
    /// Returns an error if the agent card cannot be fetched; see [`A2aClient::fetch_agent_card`].
    pub async fn discover(
        base_url: impl Into<String>,
        http: Arc<dyn HttpClient>,
    ) -> Result<Self, A2aClientError> {
        let mut client = Self::new(base_url, http);
        let card = client.fetch_agent_card().await?;
        client.agent_card = Some(card);
        Ok(client)
    }

    /// Fetch the agent card from the well-known endpoint.
    ///
    /// # Errors
    ///
    /// Returns `Http` if the endpoint answers with a non-success status, `Request` if the request
    /// fails, and `Decode` if the body is not a valid agent card.
    pub async fn fetch_agent_card(&self) -> Result<pb::AgentCard, A2aClientError> {
        let url = format!("{}{}", self.base_url, wire::http::WELL_KNOWN_AGENT_CARD);
        let reply = self.exchange(self.call(Method::GET, url)).await?;
        if !reply.response.status().is_success() {
            let (status, message) = reply.failure().await;
            return Err(A2aClientError::Http { status, message });
        }
        reply.json().await
    }

    /// Get the cached agent card (from `discover()` or `fetch_agent_card()`).
    pub fn agent_card(&self) -> Option<&pb::AgentCard> {
        self.agent_card.as_ref()
    }

    /// Build the URL with optional tenant prefix. `path` must already be
    /// encoded; build caller-supplied segments with [`path_segment`].
    fn url(&self, path: &str) -> String {
        match &self.tenant {
            Some(tenant) => format!("{}/{}{}", self.base_url, path_segment(tenant), path),
            None => format!("{}{}", self.base_url, path),
        }
    }

    /// URL of a task resource: `/tasks/{task_id}` followed by `suffix`
    /// (e.g. `:cancel`, `/pushNotificationConfigs`).
    fn task_url(&self, task_id: &str, suffix: &str) -> String {
        self.url(&format!("/tasks/{}{suffix}", path_segment(task_id)))
    }

    fn push_config_url(&self, task_id: &str, config_id: &str) -> String {
        let config_id = path_segment(config_id);
        self.task_url(task_id, &format!("/pushNotificationConfigs/{config_id}"))
    }

    fn call(&self, method: Method, url: String) -> Call {
        Call {
            method,
            url,
            query: Vec::new(),
            stream: false,
            body: None,
        }
    }

    /// The headers every request carries.
    fn headers(&self, mut request: request::Builder) -> Result<request::Builder, HttpError> {
        request = request.header(wire::protocol::VERSION_PARAM, wire::protocol::VERSION);
        let secret = |value: &str| {
            let mut value = HeaderValue::from_str(value)
                .map_err(|_| HttpError::InvalidRequest("a credential that no header can carry"))?;
            value.set_sensitive(true);
            Ok::<_, HttpError>(value)
        };
        match &self.auth {
            ClientAuth::None => {}
            ClientAuth::Bearer(token) => {
                request = request.header(AUTHORIZATION, secret(&format!("Bearer {token}"))?);
            }
            ClientAuth::ApiKey { header, key } => {
                request = request.header(header.as_str(), secret(key)?);
            }
        }
        if !self.extensions.is_empty() {
            request = request.header(wire::protocol::EXTENSIONS_PARAM, self.extensions.join(", "));
        }
        Ok(request)
    }

    /// Sends `call` and returns its response, whatever its status.
    async fn exchange(&self, call: Call) -> Result<Reply, HttpError> {
        let mut url = Url::parse(&call.url)
            .map_err(|_| HttpError::InvalidRequest("the base URL is not a URL"))?;
        if !url.username().is_empty() || url.password().is_some() {
            return Err(HttpError::InvalidRequest(
                "the base URL carries credentials; set them with `with_auth`",
            ));
        }
        if !call.query.is_empty() {
            url.query_pairs_mut().extend_pairs(&call.query);
        }
        let mut request = self.headers(Request::builder().method(call.method).uri(url.as_str()))?;
        if call.stream {
            request = request.header(ACCEPT, "text/event-stream");
        }
        if call.body.is_some() {
            request = request.header(CONTENT_TYPE, "application/json");
        }
        let request = request
            .body(call.body.map_or_else(Body::empty, Body::full))
            .map_err(|_| HttpError::InvalidRequest("a header or address that HTTP cannot carry"))?;

        // A timeout too long for the clock bounds nothing.
        let deadline = match self.timeout {
            None => None,
            Some(timeout) => {
                let runtime = RuntimeHandle::try_current()
                    .or_else(|| self.runtime.clone())
                    .ok_or(HttpError::InvalidRequest(
                        "a timeout needs a turul-rt runtime: none is current, and the client was not made on one",
                    ))?;
                runtime
                    .now()
                    .checked_add(timeout)
                    .map(|at| Deadline { runtime, at })
            }
        };
        let options = SendOptions {
            deadline: deadline.as_ref().map(|deadline| deadline.at),
            cancel: None,
        };
        let response = self.http.send(request, options).await?;
        Ok(Reply {
            response,
            deadline,
            limit: self.max_response_bytes,
        })
    }

    /// Sends `call` and turns an unsuccessful answer into an error.
    async fn send(&self, call: Call) -> Result<Reply, A2aClientError> {
        let reply = self.exchange(call).await?;
        if reply.response.status().is_success() {
            Ok(reply)
        } else {
            Err(parse_error(reply).await)
        }
    }

    // =========================================================
    // Primary API — wrapper-first
    // =========================================================

    /// Send a message to the agent. Returns a wrapper `SendResponse`.
    ///
    /// Accepts `MessageBuilder` directly (no `.build()` needed) or a raw proto request.
    ///
    /// # Errors
    ///
    /// Returns an error if the request cannot be sent, the server answers with a non-success
    /// status (`A2aError` when the body carries an A2A error, otherwise `Http`), or the response
    /// body cannot be decoded. A wrapper that cannot be built from the response yields
    /// `Conversion`.
    pub async fn send_message(
        &self,
        request: impl Into<pb::SendMessageRequest>,
    ) -> Result<crate::response::SendResponse, A2aClientError> {
        let proto_resp = self.send_message_proto(request.into()).await?;
        crate::response::SendResponse::try_from(proto_resp)
    }

    /// Get a task by ID. Returns a wrapper `Task`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request cannot be sent, the server answers with a non-success
    /// status (`A2aError` when the body carries an A2A error, otherwise `Http`), or the response
    /// body cannot be decoded. A wrapper that cannot be built from the response yields
    /// `Conversion`.
    pub async fn get_task(
        &self,
        task_id: &str,
        history_length: Option<i32>,
    ) -> Result<turul_a2a_types::Task, A2aClientError> {
        let proto_task = self.get_task_proto(task_id, history_length).await?;
        turul_a2a_types::Task::try_from(proto_task)
            .map_err(|e| A2aClientError::Conversion(e.to_string()))
    }

    /// Cancel a task. Returns a wrapper `Task`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request cannot be sent, the server answers with a non-success
    /// status (`A2aError` when the body carries an A2A error, otherwise `Http`), or the response
    /// body cannot be decoded. A wrapper that cannot be built from the response yields
    /// `Conversion`.
    pub async fn cancel_task(
        &self,
        task_id: &str,
    ) -> Result<turul_a2a_types::Task, A2aClientError> {
        let proto_task = self.cancel_task_proto(task_id).await?;
        turul_a2a_types::Task::try_from(proto_task)
            .map_err(|e| A2aClientError::Conversion(e.to_string()))
    }

    /// List tasks. Returns a wrapper `ListResponse` with wrapper `Task`s.
    ///
    /// # Errors
    ///
    /// Returns an error if the request cannot be sent, the server answers with a non-success
    /// status (`A2aError` when the body carries an A2A error, otherwise `Http`), or the response
    /// body cannot be decoded. A wrapper that cannot be built from the response yields
    /// `Conversion`.
    pub async fn list_tasks(
        &self,
        params: &ListTasksParams,
    ) -> Result<crate::response::ListResponse, A2aClientError> {
        let proto_resp = self.list_tasks_proto(params).await?;
        crate::response::ListResponse::try_from(proto_resp)
    }

    // =========================================================
    // Proto-level escape hatches
    // =========================================================

    /// Send a message, returning the raw proto response.
    ///
    /// # Errors
    ///
    /// Returns an error if the request cannot be sent, the server answers with a non-success
    /// status (`A2aError` when the body carries an A2A error, otherwise `Http`), or the response
    /// body cannot be decoded.
    pub async fn send_message_proto(
        &self,
        request: pb::SendMessageRequest,
    ) -> Result<pb::SendMessageResponse, A2aClientError> {
        let call = self.call(Method::POST, self.url("/message:send"));
        self.send(call.json(&request)?).await?.json().await
    }

    /// Get a task by ID, returning the raw proto Task.
    ///
    /// # Errors
    ///
    /// Returns an error if the request cannot be sent, the server answers with a non-success
    /// status (`A2aError` when the body carries an A2A error, otherwise `Http`), or the response
    /// body cannot be decoded.
    pub async fn get_task_proto(
        &self,
        task_id: &str,
        history_length: Option<i32>,
    ) -> Result<pb::Task, A2aClientError> {
        let call = self
            .call(Method::GET, self.task_url(task_id, ""))
            .query("historyLength", history_length);
        self.send(call).await?.json().await
    }

    /// Cancel a task, returning the raw proto Task.
    ///
    /// # Errors
    ///
    /// Returns an error if the request cannot be sent, the server answers with a non-success
    /// status (`A2aError` when the body carries an A2A error, otherwise `Http`), or the response
    /// body cannot be decoded.
    pub async fn cancel_task_proto(&self, task_id: &str) -> Result<pb::Task, A2aClientError> {
        let call = self.call(Method::POST, self.task_url(task_id, ":cancel"));
        self.send(call).await?.json().await
    }

    /// List tasks, returning the raw proto response.
    ///
    /// # Errors
    ///
    /// Returns an error if the request cannot be sent, the server answers with a non-success
    /// status (`A2aError` when the body carries an A2A error, otherwise `Http`), or the response
    /// body cannot be decoded.
    pub async fn list_tasks_proto(
        &self,
        params: &ListTasksParams,
    ) -> Result<pb::ListTasksResponse, A2aClientError> {
        let call = self
            .call(Method::GET, self.url("/tasks"))
            .query("contextId", params.context_id.as_deref())
            .query("status", params.status.as_deref())
            .query("pageSize", params.page_size)
            .query("pageToken", params.page_token.as_deref())
            .query("historyLength", params.history_length)
            .query("includeArtifacts", params.include_artifacts);
        self.send(call).await?.json().await
    }

    // =========================================================
    // Streaming methods
    // =========================================================

    /// Send a streaming message. Returns a typed event stream.
    ///
    /// Events are `StreamEvent` variants: `Task`, `Message`, `StatusUpdate`, `ArtifactUpdate`.
    /// A turul-a2a server opens the stream with a `Task` snapshot (spec §3.1.2) and
    /// closes it on a terminal state or INPUT_REQUIRED; continue an INPUT_REQUIRED
    /// task by streaming a new message that carries its `task_id`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request cannot be sent or the server answers with a non-success
    /// status (`A2aError` when the body carries an A2A error, otherwise `Http`).
    pub async fn send_streaming_message(
        &self,
        request: impl Into<pb::SendMessageRequest>,
    ) -> Result<TypedSseStream, A2aClientError> {
        let raw = self.send_streaming_message_raw(request).await?;
        Ok(TypedSseStream::from_raw(raw))
    }

    /// Subscribe to task events. Returns a typed event stream.
    ///
    /// The first event is a `StreamEvent::Task` snapshot (spec §3.1.6).
    /// Subsequent events are `StatusUpdate` / `ArtifactUpdate` committed after it.
    /// To recover from a dropped stream, subscribe again: the new stream opens
    /// with a fresh snapshot of the full task state.
    ///
    /// # Errors
    ///
    /// Returns an error if the request cannot be sent or the server answers with a non-success
    /// status (`A2aError` when the body carries an A2A error, otherwise `Http`).
    pub async fn subscribe_to_task(&self, task_id: &str) -> Result<TypedSseStream, A2aClientError> {
        let raw = self.subscribe_to_task_raw(task_id).await?;
        Ok(TypedSseStream::from_raw(raw))
    }

    /// Send a streaming message, returning raw SSE events (untyped JSON).
    ///
    /// # Errors
    ///
    /// Returns an error if the request cannot be sent or the server answers with a non-success
    /// status (`A2aError` when the body carries an A2A error, otherwise `Http`).
    pub async fn send_streaming_message_raw(
        &self,
        request: impl Into<pb::SendMessageRequest>,
    ) -> Result<SseStream, A2aClientError> {
        let call = self
            .call(Method::POST, self.url("/message:stream"))
            .json(&request.into())?
            .stream();
        Ok(self.send(call).await?.events())
    }

    /// Subscribe to task events, returning raw SSE events (untyped JSON).
    ///
    /// # Errors
    ///
    /// Returns an error if the request cannot be sent or the server answers with a non-success
    /// status (`A2aError` when the body carries an A2A error, otherwise `Http`).
    pub async fn subscribe_to_task_raw(&self, task_id: &str) -> Result<SseStream, A2aClientError> {
        let call = self
            .call(Method::GET, self.task_url(task_id, ":subscribe"))
            .stream();
        Ok(self.send(call).await?.events())
    }

    // =========================================================
    // Push notification config CRUD
    // =========================================================

    /// Create a push notification config for a task using `url` + `token`
    /// (the 80% case). For `authentication` or other advanced fields, build
    /// a [`turul_a2a_types::PushConfig`] via
    /// [`turul_a2a_types::PushConfigBuilder`] and call
    /// [`Self::create_push_config_with`].
    ///
    /// # Errors
    ///
    /// Returns an error if the request cannot be sent, the server answers with a non-success
    /// status (`A2aError` when the body carries an A2A error, otherwise `Http`), or the response
    /// body cannot be decoded.
    pub async fn create_push_config(
        &self,
        task_id: &str,
        url: impl Into<String>,
        token: impl Into<String>,
    ) -> Result<turul_a2a_types::PushConfig, A2aClientError> {
        let cfg = turul_a2a_types::PushConfigBuilder::new(url, token)
            .task_id(task_id)
            .build();
        self.create_push_config_with(task_id, cfg).await
    }

    /// Create a push notification config from a fully-constructed
    /// [`turul_a2a_types::PushConfig`] — use this when you need
    /// `authentication`, a custom `tenant`, or any other field beyond
    /// `url` + `token`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request cannot be sent, the server answers with a non-success
    /// status (`A2aError` when the body carries an A2A error, otherwise `Http`), or the response
    /// body cannot be decoded.
    pub async fn create_push_config_with(
        &self,
        task_id: &str,
        config: turul_a2a_types::PushConfig,
    ) -> Result<turul_a2a_types::PushConfig, A2aClientError> {
        let call = self
            .call(
                Method::POST,
                self.task_url(task_id, "/pushNotificationConfigs"),
            )
            .json(config.as_proto())?;
        let proto: pb::TaskPushNotificationConfig = self.send(call).await?.json().await?;
        Ok(proto.into())
    }

    /// Get a push notification config by ID.
    ///
    /// # Errors
    ///
    /// Returns an error if the request cannot be sent, the server answers with a non-success
    /// status (`A2aError` when the body carries an A2A error, otherwise `Http`), or the response
    /// body cannot be decoded.
    pub async fn get_push_config(
        &self,
        task_id: &str,
        config_id: &str,
    ) -> Result<turul_a2a_types::PushConfig, A2aClientError> {
        let call = self.call(Method::GET, self.push_config_url(task_id, config_id));
        let proto: pb::TaskPushNotificationConfig = self.send(call).await?.json().await?;
        Ok(proto.into())
    }

    /// List push notification configs for a task.
    ///
    /// # Errors
    ///
    /// Returns an error if the request cannot be sent, the server answers with a non-success
    /// status (`A2aError` when the body carries an A2A error, otherwise `Http`), or the response
    /// body cannot be decoded.
    pub async fn list_push_configs(
        &self,
        task_id: &str,
        page_size: Option<i32>,
        page_token: Option<&str>,
    ) -> Result<turul_a2a_types::PushConfigPage, A2aClientError> {
        let call = self
            .call(
                Method::GET,
                self.task_url(task_id, "/pushNotificationConfigs"),
            )
            .query("pageSize", page_size)
            .query("pageToken", page_token);
        let proto: pb::ListTaskPushNotificationConfigsResponse =
            self.send(call).await?.json().await?;
        Ok(turul_a2a_types::PushConfigPage::new(
            proto.configs.into_iter().map(Into::into).collect(),
            (!proto.next_page_token.is_empty()).then_some(proto.next_page_token),
        ))
    }

    /// Delete a push notification config.
    ///
    /// # Errors
    ///
    /// Returns an error if the request cannot be sent or the server answers with a non-success
    /// status (`A2aError` when the body carries an A2A error, otherwise `Http`).
    pub async fn delete_push_config(
        &self,
        task_id: &str,
        config_id: &str,
    ) -> Result<(), A2aClientError> {
        let call = self.call(Method::DELETE, self.push_config_url(task_id, config_id));
        // Reading the body to its end is what lets the connection be used again.
        self.send(call).await?.bytes().await?;
        Ok(())
    }

    // =========================================================
    // Extended agent card
    // =========================================================

    /// Fetch the extended agent card (requires authentication).
    ///
    /// # Errors
    ///
    /// Returns an error if the request cannot be sent, the server answers with a non-success
    /// status (`A2aError` when the body carries an A2A error, otherwise `Http`), or the response
    /// body cannot be decoded.
    pub async fn fetch_extended_agent_card(&self) -> Result<pb::AgentCard, A2aClientError> {
        let call = self.call(Method::GET, self.url("/extendedAgentCard"));
        self.send(call).await?.json().await
    }
}

/// A request before the headers every request carries.
struct Call {
    method: Method,
    url: String,
    query: Vec<(&'static str, String)>,
    /// Whether the answer is asked for as an event stream.
    stream: bool,
    body: Option<Bytes>,
}

impl Call {
    /// Adds a query parameter, unless it has no value.
    fn query(mut self, name: &'static str, value: Option<impl ToString>) -> Self {
        self.query
            .extend(value.map(|value| (name, value.to_string())));
        self
    }

    fn json(mut self, body: &impl Serialize) -> Result<Self, serde_json::Error> {
        self.body = Some(serde_json::to_vec(body)?.into());
        Ok(self)
    }

    fn stream(mut self) -> Self {
        self.stream = true;
        self
    }
}

/// When a call has to be over, on the clock of the runtime it began on.
struct Deadline {
    runtime: RuntimeHandle,
    at: Instant,
}

/// A response whose body has not been read.
struct Reply {
    response: Response<Body>,
    deadline: Option<Deadline>,
    limit: usize,
}

impl Reply {
    /// The whole body, read in what is left of the call's time.
    async fn bytes(self) -> Result<Bytes, HttpError> {
        let body = self.response.into_body().collect(self.limit);
        let read = match self.deadline {
            None => body.await,
            Some(Deadline { runtime, at }) => {
                let left = at.saturating_duration_since(runtime.now());
                runtime
                    .timeout(left, body)
                    .await
                    .map_err(|_| HttpError::Timeout)?
            }
        };
        Ok(read?)
    }

    async fn json<T: DeserializeOwned>(self) -> Result<T, A2aClientError> {
        Ok(serde_json::from_slice(&self.bytes().await?)?)
    }

    /// The status and body text of an unsuccessful answer. A body that cannot be read is empty: the status is the
    /// failure to report.
    async fn failure(self) -> (u16, String) {
        let status = self.response.status().as_u16();
        let body = self.bytes().await.unwrap_or_default();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    fn events(self) -> SseStream {
        SseStream::new(self.response.into_body(), self.limit)
    }
}

/// The A2A error an unsuccessful answer carries, or its plain status and body.
async fn parse_error(reply: Reply) -> A2aClientError {
    let (status, body) = reply.failure().await;
    let Some(error) = serde_json::from_str::<serde_json::Value>(&body)
        .ok()
        .and_then(|mut json| json.get_mut("error").map(serde_json::Value::take))
    else {
        return A2aClientError::Http {
            status,
            message: body,
        };
    };
    let message = error
        .get("message")
        .and_then(|m| m.as_str())
        .unwrap_or("Unknown error")
        .to_string();
    let reason = error
        .get("details")
        .and_then(|d| d.as_array())
        .and_then(|details| {
            details
                .iter()
                .find_map(|detail| turul_a2a_types::ErrorInfo::deserialize(detail).ok())
        })
        .map(|info| info.reason);
    A2aClientError::A2aError {
        status,
        message,
        reason,
    }
}

/// Percent-encode one URL path segment, so caller-supplied ids containing
/// `/`, `?`, `#`, `%` or spaces stay inside their segment.
fn path_segment(segment: &str) -> String {
    let mut url = Url::parse("http://segment/").expect("static URL parses");
    url.path_segments_mut()
        .expect("http URL has path segments")
        .push(segment);
    url.path()[1..].to_string()
}

/// Parameters for listing tasks (proto `ListTasksRequest`), sent as
/// camelCase query parameters.
#[derive(Debug, Clone, Default)]
pub struct ListTasksParams {
    /// Restricts the listing to tasks in this context.
    pub context_id: Option<String>,
    /// Task state wire name, e.g. `TASK_STATE_WORKING`.
    pub status: Option<String>,
    /// Maximum number of tasks per page.
    pub page_size: Option<i32>,
    /// Opaque cursor from a previous response's `next_page_token`.
    pub page_token: Option<String>,
    /// Maximum number of history messages per returned task.
    pub history_length: Option<i32>,
    /// Whether returned tasks carry their artifacts.
    pub include_artifacts: Option<bool>,
}

//! The server's HTTP surface: one [`turul_http::Handler`] for every binding.

use std::sync::Arc;
use std::time::Duration;

use ::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use turul_http::{Body, BodyError, Handler, Request, RequestContext, Response};
use turul_rt_core::{BoxFuture, TaskClass, TaskScope};

use crate::error::A2aError;
use crate::middleware::AuthIdentity;
use crate::middleware::transport::Compliance;
use crate::operation::Operation;
use crate::router::{AppState, error_response};

pub(crate) mod routes;

use routes::{Route, Target};

/// The largest request body accepted unless the builder says otherwise.
pub(crate) const DEFAULT_MAX_REQUEST_BYTES: usize = 2 * 1024 * 1024;

/// Kept between a blocking send's deadline and the host's, for the answer to be written.
const DEADLINE_MARGIN: Duration = Duration::from_secs(1);

/// The A2A server as a [`Handler`]: custom routes, transport checks, authentication and every
/// A2A operation. Cheap to clone.
#[derive(Clone)]
pub struct A2aHandler {
    inner: Arc<Inner>,
}

struct Inner {
    state: AppState,
    custom: Vec<(String, Arc<dyn Handler>)>,
    max_request_bytes: usize,
    /// The server's background work runs as long as anything serves it.
    _scope: Option<Arc<TaskScope>>,
}

impl A2aHandler {
    /// A handler over state assembled by hand, whose background work the caller keeps
    /// running. [`crate::server::A2aServer::handler`] does that itself.
    pub fn new(state: AppState) -> Self {
        Self::assemble(state, Vec::new(), DEFAULT_MAX_REQUEST_BYTES, None)
    }

    pub(crate) fn assemble(
        state: AppState,
        custom: Vec<(String, Arc<dyn Handler>)>,
        max_request_bytes: usize,
        scope: Option<Arc<TaskScope>>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                state,
                custom,
                max_request_bytes,
                _scope: scope,
            }),
        }
    }
}

impl Handler for A2aHandler {
    fn handle(
        &self,
        request: Request<Body>,
        cx: RequestContext,
    ) -> BoxFuture<'static, Response<Body>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move { inner.answer(request, cx).await })
    }
}

/// What one operation is asked, apart from the state it runs on.
struct Call {
    target: Target,
    identity: AuthIdentity,
    headers: HeaderMap,
    query: Option<String>,
    body: Option<String>,
    cx: RequestContext,
}

impl Call {
    async fn run(self, state: AppState) -> Response<Body> {
        crate::router::dispatch(
            state,
            self.target,
            &self.identity,
            &self.headers,
            self.query.as_deref(),
            self.body,
            &self.cx,
        )
        .await
        .unwrap_or_else(|e| error_response(&e))
    }
}

impl Inner {
    async fn answer(&self, request: Request<Body>, cx: RequestContext) -> Response<Body> {
        let path = request.uri().path();
        if let Some((_, handler)) = self.custom.iter().find(|(route, _)| route == path) {
            return handler.handle(request, cx).await;
        }
        let compliance = Compliance::of(&request);
        if let Some(refusal) = compliance.refusal(&request) {
            return compliance.label(refusal);
        }
        compliance.label(self.route(request, cx).await)
    }

    async fn route(&self, request: Request<Body>, cx: RequestContext) -> Response<Body> {
        let (parts, body) = request.into_parts();
        let path = parts.uri.path();
        let caller = match crate::middleware::layer::authenticate(
            &self.state.middleware_stack,
            path,
            parts.headers.clone(),
        )
        .await
        {
            Ok(caller) => caller,
            Err(refusal) => return *refusal,
        };

        let route = routes::find(&parts.method, path);
        // A required extension the client did not activate is refused on every A2A operation
        // (A2A v1.0.1 §3.3.4). The card stays reachable so clients can learn what to
        // activate, and JSON-RPC negotiates for itself to answer in its own error shape.
        if matches!(route, Route::Matched(_) | Route::InvalidTaskPath)
            && let Err(e) = crate::router::negotiate_profile_extensions(&self.state, &parts.headers)
        {
            return error_response(&e);
        }

        let takes_body = matches!(
            route,
            Route::Matched(_) | Route::InvalidTaskPath | Route::JsonRpc
        ) && parts.method == Method::POST;
        let body = if takes_body {
            match read_body(body, self.max_request_bytes).await {
                Ok(body) => Some(body),
                Err(refusal) => return *refusal,
            }
        } else {
            None
        };

        let state = self.state_within(cx.deadline);
        match route {
            Route::Matched(target) => {
                let send = target.operation == Operation::SendMessage;
                let class = target.operation.task_class();
                let call = Call {
                    target,
                    identity: caller.identity,
                    headers: parts.headers,
                    query: parts.uri.query().map(str::to_string),
                    body,
                    cx,
                };
                // A send that has begun to write, and a cancel, finish even if the client
                // goes away. A stream detaches its own send.
                if class == TaskClass::Control || send {
                    let service = state.service.clone();
                    return service
                        .run_detached(class, call.run(state))
                        .await
                        .unwrap_or_else(send_failed);
                }
                call.run(state).await
            }
            Route::AgentCard => {
                let service = state.service.clone();
                let class = Operation::GetAgentCard.task_class();
                service
                    .run_detached(class, async move {
                        crate::router::agent_card(&state, &parts.headers)
                    })
                    .await
                    .unwrap_or_else(send_failed)
            }
            Route::JsonRpc => {
                let service = state.service.clone();
                let (identity, headers) = (caller.identity, parts.headers);
                let body = body.unwrap_or_default();
                // Whatever does not name an operation is answered as a send is.
                let class = crate::jsonrpc::operation_of(&body, &headers)
                    .map_or(TaskClass::User, Operation::task_class);
                let request = body.clone();
                service
                    .run_detached(class, async move {
                        crate::jsonrpc::dispatch_request(state, &identity, &headers, body, &cx)
                            .await
                    })
                    .await
                    .unwrap_or_else(|error| crate::jsonrpc::send_failed(&request, error))
            }
            Route::InvalidTaskPath => error_response(&A2aError::InvalidRequest {
                message: "Invalid task path".into(),
            }),
            Route::MethodNotAllowed { allow } => {
                let mut response = crate::router::empty_response(StatusCode::METHOD_NOT_ALLOWED);
                response
                    .headers_mut()
                    .insert(header::ALLOW, HeaderValue::from_static(allow));
                response
            }
            Route::BadEncoding { parameter } => plain(
                StatusCode::BAD_REQUEST,
                format!("Invalid URL: Invalid UTF-8 in `{parameter}`"),
            ),
            Route::NotFound => crate::router::empty_response(StatusCode::NOT_FOUND),
        }
    }

    /// The state for one request, its blocking-send timeouts fitted inside the host's
    /// deadline.
    fn state_within(&self, deadline: Option<turul_rt_core::Instant>) -> AppState {
        let mut state = self.state.clone();
        if let Some(deadline) = deadline {
            let budget = deadline
                .saturating_duration_since(state.service.now())
                .saturating_sub(DEADLINE_MARGIN);
            let config = &mut state.runtime_config;
            config.timeout_abort_grace = config.timeout_abort_grace.min(budget / 4);
            config.blocking_task_timeout = config
                .blocking_task_timeout
                .min(budget - config.timeout_abort_grace);
        }
        state
    }
}

fn send_failed(error: turul_rt_core::JoinError) -> Response<Body> {
    error_response(&crate::router::send_task_failed(error))
}

fn plain(status: StatusCode, message: String) -> Response<Body> {
    let mut response = Response::new(Body::from(message));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

async fn read_body(body: Body, limit: usize) -> Result<String, Box<Response<Body>>> {
    let bytes = body.collect(limit).await.map_err(|e| {
        let (status, detail) = match e {
            BodyError::TooLarge { .. } => (
                StatusCode::PAYLOAD_TOO_LARGE,
                "length limit exceeded".to_string(),
            ),
            other => (StatusCode::BAD_REQUEST, other.to_string()),
        };
        Box::new(plain(
            status,
            format!("Failed to buffer the request body: {detail}"),
        ))
    })?;
    String::from_utf8(bytes.into()).map_err(|e| {
        Box::new(plain(
            StatusCode::BAD_REQUEST,
            format!(
                "Request body didn't contain valid UTF-8: {}",
                e.utf8_error()
            ),
        ))
    })
}

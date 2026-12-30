//! Transport-level authentication.
//!
//! Runs before routing, on the request's headers.
//! Auth failures produce HTTP 401/403 directly — never JSON-RPC errors.

use ::http::{HeaderMap, StatusCode};
use turul_http::{Body, Response};

use super::context::RequestContext;
use super::error::MiddlewareError;
use super::stack::MiddlewareStack;

/// The context of the request, authenticated by `stack`, or the response that refuses it.
pub(crate) async fn authenticate(
    stack: &MiddlewareStack,
    path: &str,
    headers: HeaderMap,
) -> Result<RequestContext, Box<Response<Body>>> {
    let mut ctx = RequestContext::from_headers(headers);
    // Public paths and a server without middleware leave the caller anonymous.
    if super::is_bypass_path(path) || stack.is_empty() {
        return Ok(ctx);
    }
    match stack.before_request(&mut ctx).await {
        Ok(()) => Ok(ctx),
        Err(err) => Err(Box::new(middleware_error_to_response(&err, path))),
    }
}

/// Convert a MiddlewareError to an HTTP response.
///
/// Wire surface:
/// - Body: on the JSON-RPC endpoint a JSON-RPC error envelope
///   ([`MiddlewareError::jsonrpc_body`]); elsewhere the HTTP+JSON error
///   body ([`MiddlewareError::http_body`]). Both carry a code, a message
///   and the stable kind as an `ErrorInfo` reason.
/// - `WWW-Authenticate`: emitted only on `HttpChallenge` variants whose kind
///   is a Bearer failure ([`super::AuthFailureKind::bearer_challenge`]): a
///   bare `Bearer realm="a2a"` when the credential is missing (RFC 6750
///   Section 3.1), otherwise with the fixed `error=` code.
///   `error_description` is intentionally omitted to prevent leaking
///   validator internals.
/// - `Internal` is not auth-failure and uses the fixed `INTERNAL_ERROR`
///   kind.
fn middleware_error_to_response(err: &MiddlewareError, path: &str) -> Response<Body> {
    let status =
        StatusCode::from_u16(err.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);

    let body = if crate::jsonrpc::is_jsonrpc_path(path) {
        err.jsonrpc_body()
    } else {
        err.http_body()
    };

    // Plain JSON: the transport layer relabels it `application/a2a+json`
    // on the HTTP+JSON binding when the client accepts that type.
    let mut builder = Response::builder().status(status).header(
        http::header::CONTENT_TYPE,
        turul_a2a_types::wire::protocol::MEDIA_TYPE_JSON,
    );

    if let MiddlewareError::HttpChallenge(kind) = err
        && let Some(challenge) = kind.bearer_challenge()
    {
        builder = builder.header(http::header::WWW_AUTHENTICATE, challenge);
    }

    builder
        .body(Body::from(serde_json::to_string(&body).unwrap_or_default()))
        .unwrap_or_else(|_| Response::builder().status(500).body(Body::empty()).unwrap())
}

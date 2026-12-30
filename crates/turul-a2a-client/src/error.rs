//! Client error types.

/// Errors returned by the A2A client.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum A2aClientError {
    /// HTTP-level error with status and body.
    #[error("HTTP {status}: {message}")]
    Http {
        /// HTTP status code of the response.
        status: u16,
        /// Raw response body, kept when it is not a structured A2A error.
        message: String,
    },

    /// A2A-specific error with ErrorInfo reason.
    #[error("A2A error {status}: {message}")]
    A2aError {
        /// HTTP status code of the response.
        status: u16,
        /// `error.message` from the A2A error body, or `Unknown error` when absent.
        message: String,
        /// `google.rpc.ErrorInfo.reason` discriminator, when the error body carries one.
        reason: Option<String>,
    },

    /// The request could not be sent, or its response not be read: no connection, the timeout, a body over the limit.
    #[error("Request error: {0}")]
    Request(#[from] turul_http::HttpError),

    /// A response or a stream event is not the JSON that was expected.
    #[error("Decode error: {0}")]
    Decode(#[from] serde_json::Error),

    /// Proto-to-wrapper type conversion error.
    #[error("Type conversion error: {0}")]
    Conversion(String),

    /// An event stream could not be read on. It is the stream's last item.
    #[error("Stream error: {0}")]
    Stream(#[from] turul_sse::ReadError),

    /// gRPC transport error surfaced as a `tonic::Status`. The error
    /// carries the full status — call `reason()` to retrieve the
    /// `ErrorInfo.reason` set by the server (or
    /// `None` if this is a non-A2A error).
    #[cfg(feature = "grpc")]
    #[error("gRPC error {0:?}: {1}")]
    Grpc(tonic::Code, String, Option<String>),

    /// gRPC transport failure before a response arrived (connection
    /// refused, TLS failure, etc.).
    #[cfg(feature = "grpc")]
    #[error("gRPC transport error: {0}")]
    GrpcTransport(String),
}

impl A2aClientError {
    /// Get the ErrorInfo reason if this is an A2A error.
    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::A2aError { reason, .. } => reason.as_deref(),
            #[cfg(feature = "grpc")]
            Self::Grpc(_, _, reason) => reason.as_deref(),
            _ => None,
        }
    }

    /// Get the HTTP status code if available.
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Http { status, .. } | Self::A2aError { status, .. } => Some(*status),
            _ => None,
        }
    }

    /// Return the gRPC status code when this is a `Grpc` variant.
    #[cfg(feature = "grpc")]
    pub fn grpc_code(&self) -> Option<tonic::Code> {
        match self {
            Self::Grpc(code, _, _) => Some(*code),
            _ => None,
        }
    }
}

#[cfg(feature = "grpc")]
impl From<tonic::Status> for A2aClientError {
    fn from(status: tonic::Status) -> Self {
        // Pull the ErrorInfo reason the server attached
        // Uses tonic_types::StatusExt which is re-exported through tonic.
        let reason = {
            use tonic_types::StatusExt;
            status.get_details_error_info().map(|info| info.reason)
        };
        A2aClientError::Grpc(status.code(), status.message().to_string(), reason)
    }
}

#[cfg(feature = "grpc")]
impl From<tonic::transport::Error> for A2aClientError {
    fn from(err: tonic::transport::Error) -> Self {
        A2aClientError::GrpcTransport(err.to_string())
    }
}

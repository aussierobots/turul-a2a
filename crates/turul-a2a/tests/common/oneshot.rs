//! Calls a handler in process, as a host would.

/// Calls a handler as a host would, for one request.
#[allow(dead_code, async_fn_in_trait)]
pub trait Oneshot {
    async fn oneshot(
        self,
        request: turul_http::Request<turul_http::Body>,
    ) -> Result<turul_http::Response<turul_http::Body>, std::convert::Infallible>;
}

impl<H: turul_http::Handler> Oneshot for H {
    async fn oneshot(
        self,
        request: turul_http::Request<turul_http::Body>,
    ) -> Result<turul_http::Response<turul_http::Body>, std::convert::Infallible> {
        // The request's tasks feed a streaming body after the handler returns, so the scope
        // stays open with the test process.
        let scope = turul_rt_core::RuntimeHandle::current().scope();
        let cx = turul_http::RequestContext::new(
            turul_http::RequestId(1),
            scope.handle(),
            turul_rt_core::CancellationToken::new(),
            None,
            None,
        );
        std::mem::forget(scope);
        Ok(self.handle(request, cx).await)
    }
}

//! Bearer authentication fetches keys over Tokio, so a native server refuses it at build.

use std::sync::Arc;

use async_trait::async_trait;
use turul_a2a::error::A2aError;
use turul_a2a::executor::{AgentExecutor, ExecutionContext};
use turul_a2a::middleware::{A2aMiddleware, AnyOfMiddleware};
use turul_a2a::server::A2aServer;
use turul_a2a::storage::InMemoryA2aStorage;
use turul_a2a_auth::BearerMiddleware;
use turul_jwt_validator::JwtValidator;

struct Idle;

#[async_trait]
impl AgentExecutor for Idle {
    async fn execute(
        &self,
        _task: &mut turul_a2a_types::Task,
        _message: &turul_a2a_types::Message,
        _ctx: &ExecutionContext,
    ) -> Result<(), A2aError> {
        Ok(())
    }

    fn agent_card(&self) -> turul_a2a_proto::AgentCard {
        turul_a2a_proto::AgentCard::default()
    }
}

#[turul_rt::test(runtime = turul_rt_native::Runtime)]
async fn bearer_authentication_on_the_native_backend_is_refused_by_build() {
    let bearer = || -> Arc<dyn A2aMiddleware> {
        let validator = JwtValidator::new("https://issuer.invalid/jwks", "audience");
        Arc::new(BearerMiddleware::new(Arc::new(validator)))
    };
    // Alone, and as one alternative among several.
    for middleware in [bearer(), Arc::new(AnyOfMiddleware::new(vec![bearer()]))] {
        let built = A2aServer::builder()
            .executor(Idle)
            .storage(InMemoryA2aStorage::new())
            .middleware(middleware)
            .build();
        let error = built.err().expect("refused").to_string();
        assert!(error.contains("Tokio backend"), "{error}");
    }
}

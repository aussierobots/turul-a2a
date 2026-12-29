//! The parts that need Tokio say so on the native backend, before they are used.

#![cfg(any(
    feature = "sqlite",
    feature = "postgres",
    feature = "dynamodb",
    feature = "grpc"
))]

#[cfg(any(feature = "sqlite", feature = "postgres", feature = "dynamodb"))]
fn refused<T>(built: Result<T, turul_a2a::storage::A2aStorageError>) {
    let error = built.err().expect("refused").to_string();
    assert!(error.contains("Tokio backend"), "{error}");
}

#[cfg(feature = "sqlite")]
#[turul_rt::test(runtime = turul_rt_native::Runtime)]
async fn the_sqlite_store_on_the_native_backend_is_refused() {
    refused(turul_a2a::storage::sqlite::SqliteA2aStorage::new(Default::default()).await);
}

#[cfg(feature = "postgres")]
#[turul_rt::test(runtime = turul_rt_native::Runtime)]
async fn the_postgres_store_on_the_native_backend_is_refused() {
    refused(turul_a2a::storage::postgres::PostgresA2aStorage::new(Default::default()).await);
}

#[cfg(feature = "dynamodb")]
#[turul_rt::test(runtime = turul_rt_native::Runtime)]
async fn the_dynamodb_store_on_the_native_backend_is_refused() {
    use turul_a2a::storage::dynamodb::DynamoDbA2aStorage;
    refused(DynamoDbA2aStorage::new(Default::default()).await);
    let sdk = aws_sdk_dynamodb::Config::builder()
        .behavior_version(aws_sdk_dynamodb::config::BehaviorVersion::latest())
        .build();
    let client = aws_sdk_dynamodb::Client::from_conf(sdk);
    refused(DynamoDbA2aStorage::from_client(client, Default::default()));
}

#[cfg(feature = "grpc")]
#[turul_rt::test(runtime = turul_rt_native::Runtime)]
async fn the_grpc_router_on_the_native_backend_is_refused() {
    struct Idle;

    #[async_trait::async_trait]
    impl turul_a2a::executor::AgentExecutor for Idle {
        async fn execute(
            &self,
            _task: &mut turul_a2a_types::Task,
            _message: &turul_a2a_types::Message,
            _ctx: &turul_a2a::executor::ExecutionContext,
        ) -> Result<(), turul_a2a::error::A2aError> {
            Ok(())
        }

        fn agent_card(&self) -> turul_a2a_proto::AgentCard {
            turul_a2a_proto::AgentCard::default()
        }
    }

    let server = turul_a2a::server::A2aServer::builder()
        .executor(Idle)
        .storage(turul_a2a::storage::InMemoryA2aStorage::new())
        .build()
        .expect("the HTTP server itself runs on the native backend");
    assert!(server.grpc_router().is_err());
}

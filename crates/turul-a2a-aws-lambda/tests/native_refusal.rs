//! The Lambda adapter needs Tokio and says so on the native backend.

#[turul_rt::test(runtime = turul_rt_native::Runtime)]
async fn the_lambda_handler_on_the_native_backend_is_refused() {
    let built = turul_a2a_aws_lambda::LambdaA2aHandler::builder().build();
    let error = built.err().expect("refused").to_string();
    assert!(error.contains("Tokio backend"), "{error}");
}

#[cfg(feature = "sqs")]
#[turul_rt::test(runtime = turul_rt_native::Runtime)]
async fn the_sqs_queue_on_the_native_backend_is_refused() {
    use turul_a2a::durable_executor::{DurableExecutorQueue, QueuedExecutorJob};

    let config = aws_sdk_sqs::Config::builder()
        .behavior_version(aws_sdk_sqs::config::BehaviorVersion::latest())
        .build();
    let queue = turul_a2a_aws_lambda::SqsDurableExecutorQueue::new(
        "https://sqs.invalid/queue",
        std::sync::Arc::new(aws_sdk_sqs::Client::from_conf(config)),
    );
    let job: QueuedExecutorJob = serde_json::from_value(serde_json::json!({
        "version": QueuedExecutorJob::VERSION,
        "tenant": "", "owner": "o", "task_id": "t", "context_id": "c",
        "message": {"messageId": "m", "role": "ROLE_USER"},
        "enqueued_at_micros": 0,
    }))
    .expect("job");
    let error = queue.enqueue(job).await.expect_err("refused").to_string();
    assert!(error.contains("Tokio backend"), "{error}");
}

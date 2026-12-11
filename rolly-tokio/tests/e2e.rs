mod common;

use std::time::Duration;
use tokio::net::TcpListener;

#[tokio::test(flavor = "multi_thread")]
async fn init_creates_spans_that_arrive_as_otlp_protobuf() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let endpoint = format!("http://{addr}");
    let mut requests = common::spawn_request_server(listener, []);

    // Initialize telemetry pointing at our test server
    let mut config = rolly_tokio::TelemetryConfig::default();
    config.service_name = "e2e-test-service".into();
    config.service_version = "0.0.1".into();
    config.environment = "test".into();
    config.otlp_traces_endpoint = Some(rolly_tokio::OtlpEndpoint::base(endpoint.clone()));
    config.otlp_logs_endpoint = Some(rolly_tokio::OtlpEndpoint::base(endpoint));
    config.log_to_stderr = false;
    let guard = rolly_tokio::init(config).await.unwrap();

    // Create a span with a known trace_id
    let trace_id_hex = "aabbccddaabbccddaabbccddaabbccdd";
    {
        let span = tracing::info_span!("e2e-test-span", trace_id = trace_id_hex);
        let _enter = span.enter();
    }

    guard.shutdown().await;

    // Collect received bodies with timeout
    let mut bodies = Vec::new();
    while let Ok(Some((_, _, body))) =
        tokio::time::timeout(Duration::from_secs(5), requests.recv()).await
    {
        bodies.push(body);
        // Stop once we've seen the trace span (init log + span trace expected)
        if bodies
            .iter()
            .any(|b| b.windows(13).any(|w| w == b"e2e-test-span"))
        {
            break;
        }
    }

    let trace_id_bytes: [u8; 16] = [
        0xaa, 0xbb, 0xcc, 0xdd, 0xaa, 0xbb, 0xcc, 0xdd, 0xaa, 0xbb, 0xcc, 0xdd, 0xaa, 0xbb, 0xcc,
        0xdd,
    ];

    assert!(
        bodies
            .iter()
            .any(|b| b.windows(16).any(|w| w == trace_id_bytes)),
        "trace_id bytes not found in received bodies"
    );

    assert!(
        bodies
            .iter()
            .any(|b| b.windows(13).any(|w| w == b"e2e-test-span")),
        "span name 'e2e-test-span' not found in received bodies"
    );

    assert!(
        bodies
            .iter()
            .any(|b| b.windows(16).any(|w| w == b"e2e-test-service")),
        "service.name 'e2e-test-service' not found in received bodies"
    );
}

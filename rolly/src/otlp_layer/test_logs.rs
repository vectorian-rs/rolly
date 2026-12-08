use tracing_subscriber::layer::SubscriberExt;

use super::test_support::{mock_sink, MockMessage};
use super::*;

#[test]
fn layer_captures_event_and_sends_log() {
    let (sink, rx) = mock_sink();
    let layer = OtlpLayer::new(OtlpLayerConfig {
        sink,
        service_name: "test-svc",
        service_version: "0.0.1",
        environment: "test",
        resource_attributes: &[],
        export_traces: true,
        export_logs: true,
        sampling_rate: 1.0,
        scope_name: "rolly",
        scope_version: "test",
    });
    let subscriber = tracing_subscriber::registry().with(layer);
    let _guard = tracing::subscriber::set_default(subscriber);

    tracing::info!("hello integration");

    let msg = rx.recv().expect("should receive log message");
    match msg {
        MockMessage::Logs(data) => {
            assert!(
                data.windows(17).any(|w| w == b"hello integration"),
                "log body not found in protobuf"
            );
        }
        other => panic!("expected Logs, got {:?}", other),
    }
}

#[test]
fn layer_event_inside_span_carries_trace_context() {
    let (sink, rx) = mock_sink();
    let layer = OtlpLayer::new(OtlpLayerConfig {
        sink,
        service_name: "test-svc",
        service_version: "0.0.1",
        environment: "test",
        resource_attributes: &[],
        export_traces: true,
        export_logs: true,
        sampling_rate: 1.0,
        scope_name: "rolly",
        scope_version: "test",
    });
    let subscriber = tracing_subscriber::registry().with(layer);
    let _guard = tracing::subscriber::set_default(subscriber);

    let trace_id_hex = "aabbccdd11223344aabbccdd11223344";
    let trace_id_bytes: [u8; 16] = [
        0xaa, 0xbb, 0xcc, 0xdd, 0x11, 0x22, 0x33, 0x44, 0xaa, 0xbb, 0xcc, 0xdd, 0x11, 0x22, 0x33,
        0x44,
    ];

    {
        let span = tracing::info_span!("outer", trace_id = trace_id_hex);
        let _enter = span.enter();
        tracing::info!("inner event");
    }

    // First message: the log event
    let msg = rx.recv().expect("should receive log");
    match msg {
        MockMessage::Logs(data) => {
            assert!(
                data.windows(16).any(|w| w == trace_id_bytes),
                "trace_id not propagated to log"
            );
        }
        other => panic!("expected Logs, got {:?}", other),
    }

    // Second message: the span trace
    let msg = rx.recv().expect("should receive trace");
    assert!(matches!(msg, MockMessage::Traces(_)));
}

#[test]
fn layer_skips_log_export_when_disabled() {
    let (sink, rx) = mock_sink();
    let layer = OtlpLayer::new(OtlpLayerConfig {
        sink,
        service_name: "test-svc",
        service_version: "0.0.1",
        environment: "test",
        resource_attributes: &[],
        export_traces: true,
        export_logs: false,
        sampling_rate: 1.0,
        scope_name: "rolly",
        scope_version: "test",
    });
    let subscriber = tracing_subscriber::registry().with(layer);
    let _guard = tracing::subscriber::set_default(subscriber);

    tracing::info!("should not export");

    {
        let span = tracing::info_span!("traced-span");
        let _enter = span.enter();
    }

    let msg = rx.recv().expect("should receive trace");
    assert!(
        matches!(msg, MockMessage::Traces(_)),
        "expected Traces, got {:?}",
        msg
    );

    assert!(rx.try_recv().is_err(), "expected no more messages");
}

#[test]
fn events_outside_spans_are_exported_regardless_of_sampling() {
    let (sink, rx) = mock_sink();
    let layer = OtlpLayer::new(OtlpLayerConfig {
        sink,
        service_name: "test-svc",
        service_version: "0.0.1",
        environment: "test",
        resource_attributes: &[],
        export_traces: true,
        export_logs: true,
        sampling_rate: 0.0,
        scope_name: "rolly",
        scope_version: "test",
    });
    let subscriber = tracing_subscriber::registry().with(layer);
    let _guard = tracing::subscriber::set_default(subscriber);

    tracing::info!("standalone-log");

    let msg = rx.recv().expect("standalone event should be exported");
    assert!(matches!(msg, MockMessage::Logs(_)));
}

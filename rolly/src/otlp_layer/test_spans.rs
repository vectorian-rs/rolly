use tracing_subscriber::layer::SubscriberExt;

use super::test_support::{mock_sink, MockMessage};
use super::*;

#[test]
fn otlp_layer_constructs_without_panic() {
    let (sink, _rx) = mock_sink();
    let _layer = OtlpLayer::new(OtlpLayerConfig {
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
}

#[test]
fn custom_resource_attributes_appear_in_trace() {
    let (sink, rx) = mock_sink();
    let custom_attrs = vec![
        ("team".to_string(), "platform".to_string()),
        ("region".to_string(), "us-east-1".to_string()),
    ];
    let layer = OtlpLayer::new(OtlpLayerConfig {
        sink,
        service_name: "test-svc",
        service_version: "0.0.1",
        environment: "test",
        resource_attributes: &custom_attrs,
        export_traces: true,
        export_logs: true,
        sampling_rate: 1.0,
        scope_name: "rolly",
        scope_version: "test",
    });
    let subscriber = tracing_subscriber::registry().with(layer);
    let _guard = tracing::subscriber::set_default(subscriber);

    {
        let span = tracing::info_span!("attr-span");
        let _enter = span.enter();
    }

    let msg = rx.recv().expect("should receive trace");
    match msg {
        MockMessage::Traces(data) => {
            assert!(
                data.windows(4).any(|w| w == b"team"),
                "custom attribute key 'team' not found in protobuf"
            );
            assert!(
                data.windows(8).any(|w| w == b"platform"),
                "custom attribute value 'platform' not found in protobuf"
            );
            assert!(
                data.windows(6).any(|w| w == b"region"),
                "custom attribute key 'region' not found in protobuf"
            );
            assert!(
                data.windows(9).any(|w| w == b"us-east-1"),
                "custom attribute value 'us-east-1' not found in protobuf"
            );
        }
        other => panic!("expected Traces, got {:?}", other),
    }
}

#[test]
fn layer_captures_span_and_sends_trace_on_close() {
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

    let trace_id_hex = "0102030405060708090a0b0c0d0e0f10";
    let trace_id_bytes: [u8; 16] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];

    {
        let span = tracing::info_span!("test-span", trace_id = trace_id_hex);
        let _enter = span.enter();
    }

    let msg = rx.recv().expect("should receive trace message");
    match msg {
        MockMessage::Traces(data) => {
            assert!(
                data.windows(16).any(|w| w == trace_id_bytes),
                "trace_id not found in protobuf"
            );
            assert!(
                data.windows(9).any(|w| w == b"test-span"),
                "span name not found in protobuf"
            );
        }
        other => panic!("expected Traces, got {:?}", other),
    }
}

#[test]
fn layer_skips_trace_export_when_disabled() {
    let (sink, rx) = mock_sink();
    let layer = OtlpLayer::new(OtlpLayerConfig {
        sink,
        service_name: "test-svc",
        service_version: "0.0.1",
        environment: "test",
        resource_attributes: &[],
        export_traces: false,
        export_logs: true,
        sampling_rate: 1.0,
        scope_name: "rolly",
        scope_version: "test",
    });
    let subscriber = tracing_subscriber::registry().with(layer);
    let _guard = tracing::subscriber::set_default(subscriber);

    {
        let span = tracing::info_span!("suppressed-span");
        let _enter = span.enter();
        tracing::info!("logged event");
    }

    let msg = rx.recv().expect("should receive log");
    assert!(
        matches!(msg, MockMessage::Logs(_)),
        "expected Logs, got {:?}",
        msg
    );

    let extra = rx.recv_timeout(std::time::Duration::from_millis(100));
    assert!(extra.is_err(), "expected no trace message");
}

// --- Sampling tests ---

#[test]
fn span_kind_from_otel_kind_attr() {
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

    {
        let span = tracing::info_span!("server-span", otel.kind = "server");
        let _enter = span.enter();
    }

    let msg = rx.recv().expect("should receive trace");
    match msg {
        MockMessage::Traces(data) => {
            // SpanKind::Server = 2, encoded as varint field 6: tag=0x30, value=0x02
            assert!(
                data.windows(2).any(|w| w == [0x30, 0x02]),
                "SpanKind::Server not found in protobuf"
            );
            // otel.kind must NOT appear in attributes
            assert!(
                !data.windows(9).any(|w| w == b"otel.kind"),
                "otel.kind should not leak into span attributes"
            );
        }
        other => panic!("expected Traces, got {:?}", other),
    }
}

#[test]
fn span_status_from_otel_status_attrs() {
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

    {
        let span = tracing::info_span!(
            "error-span",
            otel.status_code = "error",
            otel.status_message = "something broke"
        );
        let _enter = span.enter();
    }

    let msg = rx.recv().expect("should receive trace");
    match msg {
        MockMessage::Traces(data) => {
            // StatusCode::Error = 2, in Status message field 3: tag=0x18, value=0x02
            assert!(
                data.windows(2).any(|w| w == [0x18, 0x02]),
                "StatusCode::Error not found in protobuf"
            );
            assert!(
                data.windows(15).any(|w| w == b"something broke"),
                "status message not found in protobuf"
            );
            // otel.* must NOT appear in attributes
            assert!(
                !data.windows(16).any(|w| w == b"otel.status_code"),
                "otel.status_code should not leak into attributes"
            );
            assert!(
                !data.windows(19).any(|w| w == b"otel.status_message"),
                "otel.status_message should not leak into attributes"
            );
        }
        other => panic!("expected Traces, got {:?}", other),
    }
}

#[test]
fn deferred_status_recording() {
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

    {
        let span = tracing::info_span!(
            "deferred-span",
            otel.status_code = tracing::field::Empty,
            otel.status_message = tracing::field::Empty,
        );
        let _enter = span.enter();
        // Simulate setting status after work completes
        span.record("otel.status_code", "ok");
        span.record("otel.status_message", "all good");
    }

    let msg = rx.recv().expect("should receive trace");
    match msg {
        MockMessage::Traces(data) => {
            // StatusCode::Ok = 1, in Status message field 3: tag=0x18, value=0x01
            assert!(
                data.windows(2).any(|w| w == [0x18, 0x01]),
                "StatusCode::Ok not found in protobuf"
            );
            assert!(
                data.windows(8).any(|w| w == b"all good"),
                "status message 'all good' not found in protobuf"
            );
        }
        other => panic!("expected Traces, got {:?}", other),
    }
}

#[test]
fn default_span_kind_is_internal_and_no_status() {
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

    {
        let span = tracing::info_span!("plain-span");
        let _enter = span.enter();
    }

    let msg = rx.recv().expect("should receive trace");
    match msg {
        MockMessage::Traces(data) => {
            // SpanKind::Internal = 1, field 6: tag=0x30, value=0x01
            assert!(
                data.windows(2).any(|w| w == [0x30, 0x01]),
                "SpanKind::Internal should be the default"
            );
            // Status message text should not appear when status_code is Unset.
            // We can't reliably detect field-tag absence in raw protobuf
            // (0x7A appears in random data), but verifying no status-related
            // strings leak is sufficient since encode_span skips None status.
            assert!(
                !data.windows(16).any(|w| w == b"otel.status_code"),
                "otel.status_code should not appear in attributes"
            );
        }
        other => panic!("expected Traces, got {:?}", other),
    }
}

#[test]
fn all_span_kind_variants_parse() {
    for (input, expected_tag) in [
        ("server", 0x02u8),
        ("client", 0x03),
        ("producer", 0x04),
        ("consumer", 0x05),
        ("internal", 0x01),
        ("SERVER", 0x02),
        ("CLIENT", 0x03),
    ] {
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

        {
            let span = tracing::info_span!("kind-test", otel.kind = input);
            let _enter = span.enter();
        }

        let msg = rx.recv().expect("should receive trace");
        match msg {
            MockMessage::Traces(data) => {
                assert!(
                    data.windows(2).any(|w| w == [0x30, expected_tag]),
                    "SpanKind for '{}' (expected tag byte 0x{:02x}) not found",
                    input,
                    expected_tag
                );
            }
            other => panic!("expected Traces for '{}', got {:?}", input, other),
        }
    }
}

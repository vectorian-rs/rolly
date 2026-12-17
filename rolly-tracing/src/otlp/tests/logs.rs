use tracing_subscriber::layer::SubscriberExt;

use super::support::{mock_sink, test_config, MockMessage};
use crate::otlp::*;

#[test]
fn layer_captures_event_and_sends_log() {
    let (sink, rx) = mock_sink();
    let layer = OtlpLayer::new(test_config(sink));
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
fn stderr_layer_does_not_limit_otlp_logs() {
    let (sink, rx) = mock_sink();
    let config = crate::LayerConfig {
        log_to_stderr: true,
        otlp_log_level: crate::LogLevel::Debug,
        ..crate::LayerConfig::default()
    };
    let subscriber = tracing_subscriber::registry().with(crate::build_layer(&config, sink));
    tracing::subscriber::with_default(subscriber, || tracing::debug!("export debug event"));
    assert!(matches!(rx.try_recv(), Ok(MockMessage::Logs(_))));
}

#[test]
fn layer_event_inside_span_carries_trace_context() {
    let (sink, rx) = mock_sink();
    let layer = OtlpLayer::new(test_config(sink));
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
        export_logs: false,
        ..test_config(sink)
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
        sampling_rate: 0.0,
        ..test_config(sink)
    });
    let subscriber = tracing_subscriber::registry().with(layer);
    let _guard = tracing::subscriber::set_default(subscriber);

    tracing::info!("standalone-log");

    let msg = rx.recv().expect("standalone event should be exported");
    assert!(matches!(msg, MockMessage::Logs(_)));
}

#[test]
fn an_event_that_is_both_a_log_and_a_span_event_carries_its_fields_in_both() {
    use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
    use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
    use opentelemetry_proto::tonic::common::v1::any_value::Value;
    use opentelemetry_proto::tonic::common::v1::KeyValue as ProtoKeyValue;
    use prost::Message;

    fn fields(attributes: &[ProtoKeyValue]) -> Vec<(String, Option<Value>)> {
        attributes
            .iter()
            .map(|kv| (kv.key.clone(), kv.value.clone().and_then(|v| v.value)))
            .collect()
    }

    let (sink, rx) = mock_sink();
    let layer = OtlpLayer::new(test_config(sink));
    let subscriber = tracing_subscriber::registry().with(layer);
    let _guard = tracing::subscriber::set_default(subscriber);

    tracing::info_span!("request").in_scope(|| {
        tracing::info!(items = 25_u64, user = "ada", "request handled");
    });

    let MockMessage::Logs(logs) = rx.recv().unwrap() else {
        panic!("expected the log first");
    };
    let MockMessage::Traces(traces) = rx.recv().unwrap() else {
        panic!("expected the span");
    };
    let logs = ExportLogsServiceRequest::decode(logs.as_slice()).unwrap();
    let log = &logs.resource_logs[0].scope_logs[0].log_records[0];
    let traces = ExportTraceServiceRequest::decode(traces.as_slice()).unwrap();
    let event = &traces.resource_spans[0].scope_spans[0].spans[0].events[0];

    let body = log.body.clone().and_then(|v| v.value);
    assert_eq!(body, Some(Value::StringValue("request handled".into())));
    assert_eq!(event.name, "request handled");
    let expected = vec![
        ("items".to_string(), Some(Value::IntValue(25))),
        ("user".to_string(), Some(Value::StringValue("ada".into()))),
    ];
    assert_eq!(fields(&log.attributes), expected);
    assert_eq!(fields(&event.attributes), expected);
}

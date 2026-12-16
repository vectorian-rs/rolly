use super::*;
use crate::otlp::common::AnyValue;

fn test_span() -> SpanData<'static> {
    SpanData {
        trace_id: [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
        span_id: [1, 2, 3, 4, 5, 6, 7, 8],
        parent_span_id: [0; 8],
        trace_state: None,
        flags: 0,
        name: "test-span".into(),
        kind: SpanKind::Server,
        start_time_unix_nano: 1_000_000_000,
        end_time_unix_nano: 2_000_000_000,
        attributes: vec![KeyValue {
            key: "http.method".into(),
            value: AnyValue::String("GET".to_string()),
        }],
        events: vec![],
        dropped_events_count: 0,
        status: Some(SpanStatus {
            message: String::new(),
            code: StatusCode::Ok,
        }),
    }
}

#[test]
fn encode_span_contains_trace_id() {
    let span = test_span();
    let mut buf = Vec::new();
    encode_span(&mut buf, &span);

    assert_eq!(buf[0], 0x0A); // field 1, wire type 2
    assert_eq!(buf[1], 16);
    assert_eq!(&buf[2..18], &span.trace_id);
}

#[test]
fn encode_span_contains_span_id() {
    let span = test_span();
    let mut buf = Vec::new();
    encode_span(&mut buf, &span);

    assert_eq!(buf[18], 0x12); // field 2, wire type 2
    assert_eq!(buf[19], 8);
    assert_eq!(&buf[20..28], &span.span_id);
}

#[test]
fn encode_span_contains_name() {
    let span = test_span();
    let mut buf = Vec::new();
    encode_span(&mut buf, &span);

    let name_bytes = b"test-span";
    let found = buf.windows(name_bytes.len()).any(|w| w == name_bytes);
    assert!(found, "span name not found in encoded bytes");
}

#[test]
fn encode_export_trace_request_is_nonempty() {
    let attrs = vec![KeyValue {
        key: "service.name".into(),
        value: AnyValue::String("test-svc".to_string()),
    }];
    let spans = vec![test_span()];

    let bytes = encode_export_trace_request(&attrs, "pz-o11y", "0.1.0", &spans);
    assert!(!bytes.is_empty());
    assert_eq!(bytes[0], 0x0A);
}

#[test]
fn encode_status_ok() {
    let status = SpanStatus {
        message: String::new(),
        code: StatusCode::Ok,
    };
    let mut buf = Vec::new();
    encode_status(&mut buf, &status);
    assert_eq!(buf, vec![0x18, 0x01]);
}

#[test]
fn encode_span_with_multiple_attributes() {
    let span = SpanData {
        trace_id: [1; 16],
        span_id: [2; 8],
        parent_span_id: [0; 8],
        trace_state: None,
        flags: 0,
        name: "multi-attr".into(),
        kind: SpanKind::Internal,
        start_time_unix_nano: 100,
        end_time_unix_nano: 200,
        attributes: vec![
            KeyValue {
                key: "key1".into(),
                value: AnyValue::String("val1".to_string()),
            },
            KeyValue {
                key: "key2".into(),
                value: AnyValue::Int(42),
            },
            KeyValue {
                key: "key3".into(),
                value: AnyValue::Bool(true),
            },
        ],
        events: vec![],
        dropped_events_count: 0,
        status: None,
    };
    let mut buf = Vec::new();
    encode_span(&mut buf, &span);
    assert!(buf.windows(4).any(|w| w == b"key1"));
    assert!(buf.windows(4).any(|w| w == b"key2"));
    assert!(buf.windows(4).any(|w| w == b"key3"));
    assert!(buf.windows(4).any(|w| w == b"val1"));
}

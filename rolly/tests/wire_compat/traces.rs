use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use prost::Message;
use rolly::bench::{
    encode_export_trace_request, AnyValue, KeyValue, SpanData, SpanKind, SpanStatus, StatusCode,
};

use super::resource_attrs;

#[test]
fn trace_request_decodes_via_prost() {
    let span = SpanData {
        trace_id: [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
        span_id: [0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7, 0xA8],
        parent_span_id: [0xB1, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8],
        trace_state: Some("vendor=first,other=second"),
        flags: 0x301,
        name: "my-span".into(),
        kind: SpanKind::Server,
        start_time_unix_nano: 1_000_000_000,
        end_time_unix_nano: 2_000_000_000,
        attributes: vec![
            KeyValue {
                key: "http.method".into(),
                value: AnyValue::String("GET".into()),
            },
            KeyValue {
                key: "http.status_code".into(),
                value: AnyValue::Int(200),
            },
            KeyValue {
                key: "http.success".into(),
                value: AnyValue::Bool(true),
            },
            KeyValue {
                key: "http.latency".into(),
                value: AnyValue::Double(1.5),
            },
            KeyValue {
                key: "http.body".into(),
                value: AnyValue::Bytes(vec![0xDE, 0xAD]),
            },
        ],
        events: vec![],
        dropped_events_count: 0,
        status: Some(SpanStatus {
            message: "all good".into(),
            code: StatusCode::Ok,
        }),
    };

    let bytes = encode_export_trace_request(&resource_attrs(), "rolly", "1.0.0", &[span]);
    let req = ExportTraceServiceRequest::decode(bytes.as_slice()).expect("decode failed");

    assert_eq!(req.resource_spans.len(), 1);
    let rs = &req.resource_spans[0];

    // Resource attributes
    let res = rs.resource.as_ref().expect("resource missing");
    let svc_name = res
        .attributes
        .iter()
        .find(|a| a.key == "service.name")
        .expect("service.name missing");
    assert_eq!(
        svc_name.value.as_ref().unwrap().value,
        Some(
            opentelemetry_proto::tonic::common::v1::any_value::Value::StringValue(
                "test-svc".into()
            )
        )
    );

    // Scope
    assert_eq!(rs.scope_spans.len(), 1);
    let ss = &rs.scope_spans[0];
    let scope = ss.scope.as_ref().expect("scope missing");
    assert_eq!(scope.name, "rolly");
    assert_eq!(scope.version, "1.0.0");

    // Span
    assert_eq!(ss.spans.len(), 1);
    let s = &ss.spans[0];
    assert_eq!(
        s.trace_id,
        vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]
    );
    assert_eq!(
        s.span_id,
        vec![0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7, 0xA8]
    );
    assert_eq!(
        s.parent_span_id,
        vec![0xB1, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8]
    );
    assert_eq!(s.trace_state, "vendor=first,other=second");
    assert_eq!(s.flags, 0x301);
    assert_eq!(s.name, "my-span");
    assert_eq!(s.kind, 2); // SPAN_KIND_SERVER
    assert_eq!(s.start_time_unix_nano, 1_000_000_000);
    assert_eq!(s.end_time_unix_nano, 2_000_000_000);

    // Attributes
    assert_eq!(s.attributes.len(), 5);
    let find_attr = |key: &str| s.attributes.iter().find(|a| a.key == key).unwrap();

    let method = find_attr("http.method");
    assert_eq!(
        method.value.as_ref().unwrap().value,
        Some(opentelemetry_proto::tonic::common::v1::any_value::Value::StringValue("GET".into()))
    );

    let status_code = find_attr("http.status_code");
    assert_eq!(
        status_code.value.as_ref().unwrap().value,
        Some(opentelemetry_proto::tonic::common::v1::any_value::Value::IntValue(200))
    );

    let success = find_attr("http.success");
    assert_eq!(
        success.value.as_ref().unwrap().value,
        Some(opentelemetry_proto::tonic::common::v1::any_value::Value::BoolValue(true))
    );

    let latency = find_attr("http.latency");
    assert_eq!(
        latency.value.as_ref().unwrap().value,
        Some(opentelemetry_proto::tonic::common::v1::any_value::Value::DoubleValue(1.5))
    );

    let body = find_attr("http.body");
    assert_eq!(
        body.value.as_ref().unwrap().value,
        Some(
            opentelemetry_proto::tonic::common::v1::any_value::Value::BytesValue(vec![0xDE, 0xAD])
        )
    );

    // Status
    let status = s.status.as_ref().expect("status missing");
    assert_eq!(status.message, "all good");
    assert_eq!(status.code, 1); // STATUS_CODE_OK
}

#[test]
fn trace_empty_attributes_decode() {
    let span = SpanData {
        trace_id: [0xAA; 16],
        span_id: [0xBB; 8],
        parent_span_id: [0; 8],
        trace_state: None,
        flags: 0,
        name: "no-attrs".into(),
        kind: SpanKind::Internal,
        start_time_unix_nano: 100,
        end_time_unix_nano: 200,
        attributes: vec![],
        events: vec![],
        dropped_events_count: 0,
        status: None,
    };

    let bytes = encode_export_trace_request(&[], "rolly", "1.0.0", &[span]);
    let req = ExportTraceServiceRequest::decode(bytes.as_slice()).expect("decode failed");

    let s = &req.resource_spans[0].scope_spans[0].spans[0];
    assert!(s.trace_state.is_empty());
    assert_eq!(s.flags, 0);
    assert_eq!(s.name, "no-attrs");
    assert!(s.attributes.is_empty());
}

#[test]
fn trace_multiple_spans_decode() {
    let spans: Vec<SpanData> = (0..3)
        .map(|i| SpanData {
            trace_id: [i as u8; 16],
            span_id: [i as u8 + 10; 8],
            parent_span_id: [0; 8],
            trace_state: None,
            flags: 0,
            name: format!("span-{}", i).into(),
            kind: SpanKind::Client,
            start_time_unix_nano: 1000 * (i as u64 + 1),
            end_time_unix_nano: 2000 * (i as u64 + 1),
            attributes: vec![],
            events: vec![],
            dropped_events_count: 0,
            status: None,
        })
        .collect();

    let bytes = encode_export_trace_request(&resource_attrs(), "rolly", "1.0.0", &spans);
    let req = ExportTraceServiceRequest::decode(bytes.as_slice()).expect("decode failed");

    let decoded_spans = &req.resource_spans[0].scope_spans[0].spans;
    assert_eq!(decoded_spans.len(), 3);
    for (i, s) in decoded_spans.iter().enumerate() {
        assert_eq!(s.name, format!("span-{}", i));
    }
}

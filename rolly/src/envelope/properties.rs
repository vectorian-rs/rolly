use crate::otlp::common::{AnyValue, KeyValue};
use crate::otlp::log::{encode_export_logs_request, LogData, SeverityNumber};
use crate::otlp::trace::{encode_export_trace_request, SpanData, SpanKind, SpanStatus, StatusCode};
use proptest::prelude::*;

fn arb_any_value() -> impl Strategy<Value = AnyValue> {
    prop_oneof![
        "[a-zA-Z0-9 ]{0,64}".prop_map(AnyValue::String),
        any::<i64>().prop_map(AnyValue::Int),
        any::<bool>().prop_map(AnyValue::Bool),
        any::<f64>().prop_map(AnyValue::Double),
        proptest::collection::vec(any::<u8>(), 0..32).prop_map(AnyValue::Bytes),
    ]
}

fn arb_key_value() -> impl Strategy<Value = KeyValue> {
    ("[a-zA-Z][a-zA-Z0-9_.]{0,31}", arb_any_value()).prop_map(|(key, value)| KeyValue {
        key: key.into(),
        value,
    })
}

fn arb_span_kind() -> impl Strategy<Value = SpanKind> {
    prop_oneof![
        Just(SpanKind::Unspecified),
        Just(SpanKind::Internal),
        Just(SpanKind::Server),
        Just(SpanKind::Client),
        Just(SpanKind::Producer),
        Just(SpanKind::Consumer),
    ]
}

fn arb_status_code() -> impl Strategy<Value = StatusCode> {
    prop_oneof![
        Just(StatusCode::Unset),
        Just(StatusCode::Ok),
        Just(StatusCode::Error),
    ]
}

fn arb_span_data() -> impl Strategy<Value = SpanData<'static>> {
    (
        any::<[u8; 16]>(),              // trace_id
        any::<[u8; 8]>(),               // span_id
        any::<[u8; 8]>(),               // parent_span_id
        "[a-zA-Z][a-zA-Z0-9_. ]{0,63}", // name
        arb_span_kind(),
        any::<u64>(),                                     // start_time
        any::<u64>(),                                     // end_time
        proptest::collection::vec(arb_key_value(), 0..8), // attributes
        proptest::option::of(
            ("[a-zA-Z0-9 ]{0,32}", arb_status_code())
                .prop_map(|(msg, code)| SpanStatus { message: msg, code }),
        ),
    )
        .prop_map(
            |(trace_id, span_id, parent_span_id, name, kind, start, end, attributes, status)| {
                SpanData {
                    trace_id,
                    span_id,
                    parent_span_id,
                    trace_state: None,
                    flags: 0,
                    name: name.into(),
                    kind,
                    start_time_unix_nano: start,
                    end_time_unix_nano: end,
                    attributes,
                    events: vec![],
                    dropped_events_count: 0,
                    status,
                }
            },
        )
}

fn arb_severity_number() -> impl Strategy<Value = SeverityNumber> {
    prop_oneof![
        Just(SeverityNumber::Trace),
        Just(SeverityNumber::Debug),
        Just(SeverityNumber::Info),
        Just(SeverityNumber::Warn),
        Just(SeverityNumber::Error),
        Just(SeverityNumber::Fatal),
    ]
}

fn arb_log_data() -> impl Strategy<Value = LogData> {
    (
        any::<u64>(), // time_unix_nano
        arb_severity_number(),
        prop::sample::select(&["TRACE", "DEBUG", "INFO", "WARN", "ERROR"][..]), // severity_text
        arb_any_value(),                                                        // body
        proptest::collection::vec(arb_key_value(), 0..8),                       // attributes
        any::<[u8; 16]>(),                                                      // trace_id
        any::<[u8; 8]>(),                                                       // span_id
    )
        .prop_map(
            |(
                time_unix_nano,
                severity_number,
                severity_text,
                body,
                attributes,
                trace_id,
                span_id,
            )| {
                LogData {
                    time_unix_nano,
                    severity_number,
                    severity_text,
                    body,
                    attributes,
                    trace_id,
                    span_id,
                }
            },
        )
}

proptest! {
    #[test]
    fn encode_trace_request_no_panic(
        spans in proptest::collection::vec(arb_span_data(), 1..=4),
        resource_attrs in proptest::collection::vec(arb_key_value(), 0..4),
    ) {
        let buf = encode_export_trace_request(&resource_attrs, "rolly", "0.1.0", &spans);
        prop_assert!(!buf.is_empty());
    }

    #[test]
    fn encode_logs_request_no_panic(
        logs in proptest::collection::vec(arb_log_data(), 1..=4),
        resource_attrs in proptest::collection::vec(arb_key_value(), 0..4),
    ) {
        let buf = encode_export_logs_request(&resource_attrs, "rolly", "0.1.0", &logs);
        prop_assert!(!buf.is_empty());
    }

}

// ── Merging requests ────────────────────────────────────────────────────

mod merging {
    use crate::envelope::{merge_requests, Envelope};
    use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
    use opentelemetry_proto::tonic::trace::v1::Span;
    use proptest::prelude::*;
    use prost::Message;

    use super::{arb_key_value, arb_span_data};

    /// Envelopes that differ in resource, in scope, or in both, including
    /// an empty one.
    fn envelopes() -> Vec<Envelope> {
        let service = |name: &str| {
            vec![crate::otlp::common::KeyValue {
                key: "service.name".into(),
                value: crate::otlp::common::AnyValue::String(name.into()),
            }]
        };
        vec![
            Envelope::new(&service("a"), "rolly", "1"),
            Envelope::new(&service("a"), "other", "1"),
            Envelope::new(&service("b"), "rolly", "1"),
            Envelope::new(&[], "", ""),
        ]
    }

    /// A trace request from one of `envelopes()`.
    fn arb_request() -> impl Strategy<Value = Vec<u8>> {
        (
            0..envelopes().len(),
            proptest::collection::vec(arb_span_data(), 0..3),
        )
            .prop_map(|(envelope, spans)| envelopes()[envelope].traces(&spans))
    }

    /// A request, a request cut short, or arbitrary bytes.
    fn arb_payload() -> impl Strategy<Value = Vec<u8>> {
        prop_oneof![
            arb_request(),
            (arb_request(), any::<prop::sample::Index>()).prop_map(|(request, cut)| {
                let len = cut.index(request.len().max(1));
                request[..len].to_vec()
            }),
            proptest::collection::vec(any::<u8>(), 0..32),
        ]
    }

    /// Flatten in wire order without sorting or regrouping by envelope.
    fn ordered_spans(body: &[u8]) -> Vec<(Vec<u8>, Vec<u8>, Span)> {
        let request = ExportTraceServiceRequest::decode(body).unwrap();
        let mut spans = Vec::new();
        for resource in request.resource_spans {
            let resource_key = resource
                .resource
                .map(|r| r.encode_to_vec())
                .unwrap_or_default();
            for scope in resource.scope_spans {
                let scope_key = scope.scope.map(|s| s.encode_to_vec()).unwrap_or_default();
                for span in scope.spans {
                    spans.push((resource_key.clone(), scope_key.clone(), span));
                }
            }
        }
        spans
    }

    proptest! {
        #[test]
        fn merged_requests_carry_the_same_spans_as_concatenated_ones(
            payloads in proptest::collection::vec(arb_request(), 0..8),
        ) {
            let merged = merge_requests(&payloads);
            let concatenated = payloads.concat();

            prop_assert!(merged.len() <= concatenated.len());
            prop_assert_eq!(ordered_spans(&merged), ordered_spans(&concatenated));
        }

        #[test]
        fn merging_any_payloads_never_grows_the_body(
            payloads in proptest::collection::vec(arb_payload(), 0..6),
        ) {
            let merged = merge_requests(&payloads);
            prop_assert!(merged.len() <= payloads.concat().len());
        }

        #[test]
        fn merging_keeps_resource_attributes(
            attrs in proptest::collection::vec(arb_key_value(), 0..4),
            spans in proptest::collection::vec(arb_span_data(), 1..4),
        ) {
            let envelope = Envelope::new(&attrs, "rolly", "1");
            let payloads: Vec<_> = spans
                .iter()
                .map(|span| envelope.traces(std::slice::from_ref(span)))
                .collect();
            prop_assert_eq!(merge_requests(&payloads), envelope.traces(&spans));
        }
    }
}

use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use prost::Message;

use super::*;
use crate::otlp_log::SeverityNumber;
use crate::otlp_trace::{AnyValue, SpanKind};

fn attrs(service: &str) -> Vec<KeyValue> {
    vec![KeyValue {
        key: "service.name".into(),
        value: AnyValue::String(service.into()),
    }]
}

fn span(n: u8) -> SpanData {
    SpanData {
        trace_id: [n; 16],
        span_id: [n; 8],
        parent_span_id: [0; 8],
        name: format!("span-{n}").into(),
        kind: SpanKind::Internal,
        start_time_unix_nano: 1,
        end_time_unix_nano: 2,
        attributes: Vec::new(),
        events: Vec::new(),
        dropped_events_count: 0,
        status: None,
    }
}

fn log(n: u8) -> LogData {
    LogData {
        time_unix_nano: 1,
        severity_number: SeverityNumber::Info,
        severity_text: "INFO",
        body: AnyValue::String(format!("log-{n}")),
        attributes: Vec::new(),
        trace_id: [n; 16],
        span_id: [n; 8],
    }
}

fn span_names(body: &[u8]) -> Vec<Vec<Vec<String>>> {
    let request = ExportTraceServiceRequest::decode(body).unwrap();
    request
        .resource_spans
        .iter()
        .map(|resource| {
            resource
                .scope_spans
                .iter()
                .map(|scope| scope.spans.iter().map(|s| s.name.clone()).collect())
                .collect()
        })
        .collect()
}

#[test]
fn requests_with_one_envelope_merge_into_the_request_holding_all_items() {
    let envelope = Envelope::new(&attrs("a"), "rolly", "1");
    let spans: Vec<_> = (1..=3).map(span).collect();
    let payloads: Vec<_> = spans
        .iter()
        .map(|s| envelope.traces(std::slice::from_ref(s)))
        .collect();

    let merged = merge_requests(&payloads);

    assert_eq!(merged, envelope.traces(&spans));
    assert!(merged.len() < payloads.concat().len());
}

#[test]
fn single_run_borrows_multiple_items_across_payloads() {
    let envelope = Envelope::new(&attrs("a"), "scope", "1");
    let a = envelope.traces(&[span(1), span(2)]);
    let b = envelope.traces(&[span(3), span(4)]);
    assert!(single_run(&a).is_some());
    assert_eq!(
        merge_requests(&[a, b]),
        envelope.traces(&[span(1), span(2), span(3), span(4)])
    );
}

#[test]
fn single_run_and_general_payloads_coalesce_together() {
    let a = Envelope::new(&attrs("a"), "rolly", "1");
    let b = Envelope::new(&attrs("b"), "rolly", "1");
    // Two resource entries in one payload take the general parser.
    let two_resources = [a.traces(&[span(2)]), b.traces(&[span(3)])].concat();
    assert!(single_run(&two_resources).is_none());
    let payloads = [
        a.traces(&[span(1)]),
        two_resources,
        b.traces(&[span(4)]),
        a.traces(&[span(5)]),
    ];

    assert_eq!(
        span_names(&merge_requests(&payloads)),
        [
            vec![vec!["span-1", "span-2"]],
            vec![vec!["span-3", "span-4"]],
            vec![vec!["span-5"]],
        ]
    );
}

#[test]
fn logs_merge_the_same_way() {
    let envelope = Envelope::new(&attrs("a"), "rolly", "1");
    let logs: Vec<_> = (1..=3).map(log).collect();
    let payloads: Vec<_> = logs
        .iter()
        .map(|l| envelope.logs(std::slice::from_ref(l)))
        .collect();

    let merged = merge_requests(&payloads);

    assert_eq!(merged, envelope.logs(&logs));
    let request = ExportLogsServiceRequest::decode(merged.as_slice()).unwrap();
    assert_eq!(request.resource_logs.len(), 1);
    assert_eq!(request.resource_logs[0].scope_logs[0].log_records.len(), 3);
}

#[test]
fn different_resources_and_scopes_stay_apart_and_keep_item_order() {
    let a = Envelope::new(&attrs("a"), "rolly", "1");
    let a_other_scope = Envelope::new(&attrs("a"), "other", "1");
    let b = Envelope::new(&attrs("b"), "rolly", "1");
    let payloads = [
        a.traces(&[span(1)]),
        b.traces(&[span(2)]),
        a.traces(&[span(3)]),
        a_other_scope.traces(&[span(4)]),
        a.traces(&[span(5)]),
    ];

    let merged = merge_requests(&payloads);

    assert_eq!(
        span_names(&merged),
        [
            vec![vec!["span-1"]],
            vec![vec!["span-2"]],
            vec![vec!["span-3"], vec!["span-4"], vec!["span-5"]],
        ]
    );
}

#[test]
fn distinct_resources_and_scopes_stay_distinct() {
    let resources = (0..256)
        .map(|i| Envelope::new(&attrs(&i.to_string()), "scope", "1").traces(&[span(i as u8)]))
        .collect::<Vec<_>>();
    assert_eq!(merge_requests(&resources), resources.concat());

    let scopes = (0..256)
        .map(|i| Envelope::new(&attrs("a"), &i.to_string(), "1").traces(&[span(i as u8)]))
        .collect::<Vec<_>>();
    let groups = span_names(&merge_requests(&scopes));
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].len(), scopes.len());
    for (i, names) in groups[0].iter().enumerate() {
        assert_eq!(names, &[format!("span-{i}")]);
    }
}

#[test]
fn an_empty_resource_and_scope_merge_too() {
    let envelope = Envelope::new(&[], "", "");
    let payloads = [envelope.traces(&[span(1)]), envelope.traces(&[span(2)])];

    let merged = merge_requests(&payloads);

    assert_eq!(merged, envelope.traces(&[span(1), span(2)]));
    assert_eq!(span_names(&merged), [vec![vec!["span-1", "span-2"]]]);
}

#[test]
fn requests_without_items_merge_into_the_empty_request() {
    // An empty resource and scope, and no items: each request is a resource
    // entry with an empty body, which carries nothing.
    let empty = vec![0x0a, 0x00];
    let merged = merge_requests(&[empty.clone(), empty.clone(), empty]);

    assert!(merged.is_empty());
    let request = ExportTraceServiceRequest::decode(merged.as_slice()).unwrap();
    assert!(request.resource_spans.is_empty());
}

#[test]
fn payloads_of_another_shape_are_copied_as_is() {
    let envelope = Envelope::new(&attrs("a"), "rolly", "1");
    // A resource entry with a schema URL (field 3), which merging would lose.
    let mut with_schema_url = Vec::new();
    encode_message_field_in_place(&mut with_schema_url, 1, |buf| {
        encode_bytes_field(buf, 3, b"https://example.com/schema");
    });
    let payloads = [
        envelope.traces(&[span(1)]),
        with_schema_url,
        envelope.traces(&[span(2)]),
    ];

    let merged = merge_requests(&payloads);

    assert_eq!(merged, payloads.concat(), "verbatim payload breaks the run");
}

#[test]
fn truncated_payloads_are_copied_as_is() {
    let envelope = Envelope::new(&attrs("a"), "rolly", "1");
    let whole = envelope.traces(&[span(1)]);
    for len in 1..whole.len() {
        let cut = &whole[..len];
        assert_eq!(merge_requests(&[cut]), cut, "cut at {len}");
    }
}

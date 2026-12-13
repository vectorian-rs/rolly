use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use prost::Message;
use rolly::bench::{encode_export_logs_request, AnyValue, KeyValue, LogData, SeverityNumber};

use super::resource_attrs;

#[test]
fn empty_bodies_preserve_the_selected_oneof() {
    use opentelemetry_proto::tonic::common::v1::any_value::Value;
    for (body, expected) in [
        (
            AnyValue::String(String::new()),
            Value::StringValue(String::new()),
        ),
        (AnyValue::Bytes(vec![]), Value::BytesValue(vec![])),
    ] {
        let log = LogData {
            time_unix_nano: 1,
            severity_number: SeverityNumber::Info,
            severity_text: "INFO",
            body,
            attributes: vec![],
            trace_id: [0; 16],
            span_id: [0; 8],
        };
        let bytes = encode_export_logs_request(&[], "test", "", &[log]);
        let req = ExportLogsServiceRequest::decode(bytes.as_slice()).unwrap();
        assert_eq!(
            req.resource_logs[0].scope_logs[0].log_records[0]
                .body
                .as_ref()
                .unwrap()
                .value,
            Some(expected)
        );
    }
}

#[test]
fn log_request_decodes_via_prost() {
    let log = LogData {
        time_unix_nano: 5_000_000_000,
        severity_number: SeverityNumber::Warn,
        severity_text: "WARN",
        body: AnyValue::String("something happened".into()),
        attributes: vec![KeyValue {
            key: "module".into(),
            value: AnyValue::String("auth".into()),
        }],
        trace_id: [0x11; 16],
        span_id: [0x22; 8],
    };

    let bytes = encode_export_logs_request(&resource_attrs(), "rolly", "1.0.0", &[log]);
    let req = ExportLogsServiceRequest::decode(bytes.as_slice()).expect("decode failed");

    assert_eq!(req.resource_logs.len(), 1);
    let rl = &req.resource_logs[0];
    let sl = &rl.scope_logs[0];
    let scope = sl.scope.as_ref().unwrap();
    assert_eq!(scope.name, "rolly");

    assert_eq!(sl.log_records.len(), 1);
    let lr = &sl.log_records[0];
    assert_eq!(lr.time_unix_nano, 5_000_000_000);
    assert_eq!(lr.severity_number, 13); // WARN = 13
    assert_eq!(lr.severity_text, "WARN");

    // Body
    let body_val = lr.body.as_ref().unwrap().value.as_ref().unwrap();
    assert_eq!(
        *body_val,
        opentelemetry_proto::tonic::common::v1::any_value::Value::StringValue(
            "something happened".into()
        )
    );

    // Attributes
    assert_eq!(lr.attributes.len(), 1);
    assert_eq!(lr.attributes[0].key, "module");

    // Trace context
    assert_eq!(lr.trace_id, vec![0x11; 16]);
    assert_eq!(lr.span_id, vec![0x22; 8]);
}

#[test]
fn log_all_severity_levels() {
    let levels = [
        (SeverityNumber::Trace, 1),
        (SeverityNumber::Debug, 5),
        (SeverityNumber::Info, 9),
        (SeverityNumber::Warn, 13),
        (SeverityNumber::Error, 17),
        (SeverityNumber::Fatal, 21),
    ];

    for (sev, expected_num) in levels {
        let log = LogData {
            time_unix_nano: 1_000_000,
            severity_number: sev,
            severity_text: match sev {
                SeverityNumber::Trace => "TRACE",
                SeverityNumber::Debug => "DEBUG",
                SeverityNumber::Info => "INFO",
                SeverityNumber::Warn => "WARN",
                SeverityNumber::Error => "ERROR",
                SeverityNumber::Fatal => "FATAL",
            },
            body: AnyValue::String("msg".into()),
            attributes: vec![],
            trace_id: [0; 16],
            span_id: [0; 8],
        };

        let bytes = encode_export_logs_request(&[], "rolly", "1.0.0", &[log]);
        let req = ExportLogsServiceRequest::decode(bytes.as_slice()).expect("decode failed");

        let lr = &req.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            lr.severity_number, expected_num,
            "severity {:?} should be {}",
            sev, expected_num
        );
    }
}

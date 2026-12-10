use crate::otlp_trace::{encode_any_value, encode_key_value, AnyValue, KeyValue};
use crate::proto::*;

// --- Data types ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
#[allow(dead_code)]
pub enum SeverityNumber {
    Trace = 1,
    Debug = 5,
    Info = 9,
    Warn = 13,
    Error = 17,
    Fatal = 21,
}

#[derive(Debug, Clone)]
pub struct LogData<B = AnyValue, A = Vec<KeyValue>> {
    pub time_unix_nano: u64,
    pub severity_number: SeverityNumber,
    pub severity_text: &'static str,
    pub body: B,
    pub attributes: A,
    pub trace_id: [u8; 16],
    pub span_id: [u8; 8],
}

// --- Encoding ---

/// Encode a LogRecord per OTLP proto field numbers:
/// time_unix_nano(1 fixed64), severity_number(2), severity_text(3),
/// body(5 AnyValue message), attributes(6 repeated), trace_id(9), span_id(10)
pub(crate) fn encode_log_record(buf: &mut Vec<u8>, log: &LogData) {
    encode_record(buf, log, encode_any_value);
}

pub(crate) fn encode_text_record(buf: &mut Vec<u8>, log: &LogData<&str, &[KeyValue]>) {
    encode_record(buf, log, |buf, body| encode_string_field(buf, 1, body));
}

fn encode_record<B, A: AsRef<[KeyValue]>>(
    buf: &mut Vec<u8>,
    log: &LogData<B, A>,
    encode_body: impl FnOnce(&mut Vec<u8>, &B),
) {
    encode_fixed64_field(buf, 1, log.time_unix_nano);
    encode_varint_field(buf, 2, log.severity_number as u64);
    encode_string_field(buf, 3, log.severity_text);

    encode_message_field_in_place(buf, 5, |buf| {
        encode_body(buf, &log.body);
    });

    for kv in log.attributes.as_ref() {
        encode_message_field_in_place(buf, 6, |buf| {
            encode_key_value(buf, kv);
        });
    }

    if log.trace_id != [0u8; 16] {
        encode_bytes_field(buf, 9, &log.trace_id);
    }
    if log.span_id != [0u8; 8] {
        encode_bytes_field(buf, 10, &log.span_id);
    }
}

/// Encode a full ExportLogsServiceRequest.
///
/// Structure:
///   ExportLogsServiceRequest { resource_logs: \[ResourceLogs\] }
///     ResourceLogs { resource(1), scope_logs(2) }
///       ScopeLogs { scope(1), log_records(2) }
#[cfg(any(test, feature = "_bench"))]
pub fn encode_export_logs_request(
    resource_attrs: &[KeyValue],
    scope_name: &str,
    scope_version: &str,
    logs: &[LogData],
) -> Vec<u8> {
    crate::envelope::Envelope::new(resource_attrs, scope_name, scope_version).logs(logs)
}

#[cfg(test)]
mod tests;

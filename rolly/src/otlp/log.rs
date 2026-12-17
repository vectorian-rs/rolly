//! Encode OTLP log records and their associated trace context.

use crate::otlp::common::{encode_any_value, encode_key_value, AnyValue, KeyValue};
use crate::proto::*;

// --- Data types ---

/// Lowest numeric severity in each OTLP severity band.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
pub enum SeverityNumber {
    /// Fine-grained diagnostic record.
    Trace = 1,
    /// Debugging record.
    Debug = 5,
    /// Informational record.
    Info = 9,
    /// Warning record.
    Warn = 13,
    /// Error record.
    Error = 17,
    /// Fatal error record.
    Fatal = 21,
}

/// One log record and its optional trace correlation.
#[derive(Debug, Clone)]
pub struct LogData {
    /// Event time in nanoseconds since the Unix epoch.
    pub time_unix_nano: u64,
    /// Numeric OTLP severity.
    pub severity_number: SeverityNumber,
    /// Original severity label.
    pub severity_text: &'static str,
    /// Structured or textual event body.
    pub body: AnyValue,
    /// Fields recorded alongside the body.
    pub attributes: Vec<KeyValue>,
    /// Associated trace ID, or zero when absent.
    pub trace_id: [u8; 16],
    /// Associated span ID, or zero when absent.
    pub span_id: [u8; 8],
}

// --- Encoding ---

/// Encode a LogRecord per OTLP proto field numbers:
/// time_unix_nano(1 fixed64), severity_number(2), severity_text(3),
/// body(5 AnyValue message), attributes(6 repeated), trace_id(9), span_id(10)
pub(crate) fn encode_log_record(buf: &mut Vec<u8>, log: &LogData) {
    encode_fixed64_field(buf, 1, log.time_unix_nano);
    encode_varint_field(buf, 2, log.severity_number as u64);
    encode_string_field(buf, 3, log.severity_text);

    encode_message_field_in_place(buf, 5, |buf| {
        encode_any_value(buf, &log.body);
    });

    for kv in &log.attributes {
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

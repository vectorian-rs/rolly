//! Encode OTLP spans, events and the common attribute value types.

use std::borrow::Cow;

use crate::proto::*;

// --- Data types ---

/// Scalar OTLP attribute or log body.
#[derive(Debug, Clone)]
pub enum AnyValue {
    /// UTF-8 text.
    String(String),
    /// Signed 64-bit integer.
    Int(i64),
    /// Boolean flag.
    Bool(bool),
    /// Double-precision floating-point number.
    Double(f64),
    /// Opaque byte sequence.
    Bytes(Vec<u8>),
}

/// Named OTLP attribute.
#[derive(Debug, Clone)]
pub struct KeyValue {
    /// Usually a `tracing` field name, which is static.
    pub key: Cow<'static, str>,
    /// Attribute value.
    pub value: AnyValue,
}

/// Role of a span in the traced operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
pub enum SpanKind {
    /// No role specified.
    Unspecified = 0,
    /// In-process operation.
    Internal = 1,
    /// Handling an inbound request.
    Server = 2,
    /// Making an outbound request.
    Client = 3,
    /// Producing a message for asynchronous processing.
    Producer = 4,
    /// Consuming an asynchronous message.
    Consumer = 5,
}

/// Outcome of a traced operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
pub enum StatusCode {
    /// No explicit status.
    Unset = 0,
    /// Successful operation.
    Ok = 1,
    /// Failed operation.
    Error = 2,
}

/// Explicit outcome recorded for a span.
#[derive(Debug, Clone)]
pub struct SpanStatus {
    /// Description of the outcome.
    pub message: String,
    /// Machine-readable outcome.
    pub code: StatusCode,
}

/// An event (annotation) attached to a span.
///
/// OTLP Span.Event proto fields: time_unix_nano(1), name(2), attributes(3).
#[derive(Debug, Clone)]
pub struct SpanEvent {
    /// Time of the event in nanoseconds since the Unix epoch.
    pub time_unix_nano: u64,
    /// Event name or message.
    pub name: Cow<'static, str>,
    /// Fields recorded with the event.
    pub attributes: Vec<KeyValue>,
}

/// Completed span ready for encoding.
#[derive(Debug, Clone)]
pub struct SpanData {
    /// Trace containing this span.
    pub trace_id: [u8; 16],
    /// Identifier of this span within the trace.
    pub span_id: [u8; 8],
    /// Parent span identifier, or zero for a root.
    pub parent_span_id: [u8; 8],
    /// Operation being traced.
    pub name: Cow<'static, str>,
    /// Role of the operation.
    pub kind: SpanKind,
    /// Start time in nanoseconds since the Unix epoch.
    pub start_time_unix_nano: u64,
    /// End time in nanoseconds since the Unix epoch.
    pub end_time_unix_nano: u64,
    /// Fields recorded on the span.
    pub attributes: Vec<KeyValue>,
    /// Retained events in recording order.
    pub events: Vec<SpanEvent>,
    /// Events omitted after reaching the per-span limit.
    pub dropped_events_count: u32,
    /// Explicit outcome, if one was recorded.
    pub status: Option<SpanStatus>,
}

// --- Encoding ---

/// Encode an AnyValue into a protobuf AnyValue message.
/// AnyValue proto: oneof value { string_value=1, bool_value=2, int_value=3, double_value=4, bytes_value=7 }
///
/// Uses `_always` variants because zero/false/0.0 are valid attribute values
/// that must be encoded (they're inside a oneof, not default scalars).
pub(crate) fn encode_any_value(buf: &mut Vec<u8>, val: &AnyValue) {
    match val {
        AnyValue::String(s) => encode_string_field(buf, 1, s),
        AnyValue::Bool(b) => encode_varint_field_always(buf, 2, *b as u64),
        AnyValue::Int(i) => encode_varint_field_always(buf, 3, i.cast_unsigned()),
        AnyValue::Double(d) => encode_fixed64_field_always(buf, 4, d.to_bits()),
        AnyValue::Bytes(b) => encode_bytes_field(buf, 7, b),
    }
}

/// Encode a KeyValue: field 1 = key (string), field 2 = AnyValue (message).
pub fn encode_key_value(buf: &mut Vec<u8>, kv: &KeyValue) {
    encode_string_field(buf, 1, &kv.key);
    encode_message_field_in_place(buf, 2, |buf| {
        encode_any_value(buf, &kv.value);
    });
}

/// Encode a Resource: field 1 = repeated KeyValue (attributes).
pub fn encode_resource(buf: &mut Vec<u8>, attrs: &[KeyValue]) {
    for kv in attrs {
        encode_message_field_in_place(buf, 1, |buf| {
            encode_key_value(buf, kv);
        });
    }
}

/// Encode an InstrumentationScope: field 1 = name, field 2 = version.
pub(crate) fn encode_scope(buf: &mut Vec<u8>, name: &str, version: &str) {
    encode_string_field(buf, 1, name);
    encode_string_field(buf, 2, version);
}

/// Encode a Status message: field 2 = message, field 3 = code.
fn encode_status(buf: &mut Vec<u8>, status: &SpanStatus) {
    encode_string_field(buf, 2, &status.message);
    encode_varint_field(buf, 3, status.code as u64);
}

/// Encode a Span.Event: time_unix_nano(1 fixed64), name(2), attributes(3 repeated).
fn encode_span_event(buf: &mut Vec<u8>, event: &SpanEvent) {
    encode_fixed64_field(buf, 1, event.time_unix_nano);
    encode_string_field(buf, 2, &event.name);
    for kv in &event.attributes {
        encode_message_field_in_place(buf, 3, |buf| {
            encode_key_value(buf, kv);
        });
    }
}

/// Encode a Span message per OTLP proto field numbers:
/// trace_id(1), span_id(2), parent_span_id(4), name(5), kind(6),
/// start_time_unix_nano(7 fixed64), end_time_unix_nano(8 fixed64),
/// attributes(9 repeated), events(11 repeated), status(15)
pub(crate) fn encode_span(buf: &mut Vec<u8>, span: &SpanData) {
    encode_bytes_field(buf, 1, &span.trace_id);
    encode_bytes_field(buf, 2, &span.span_id);
    // field 3 = trace_state (skipped)
    if span.parent_span_id != [0u8; 8] {
        encode_bytes_field(buf, 4, &span.parent_span_id);
    }
    encode_string_field(buf, 5, &span.name);
    encode_varint_field(buf, 6, span.kind as u64);
    encode_fixed64_field(buf, 7, span.start_time_unix_nano);
    encode_fixed64_field(buf, 8, span.end_time_unix_nano);

    for kv in &span.attributes {
        encode_message_field_in_place(buf, 9, |buf| {
            encode_key_value(buf, kv);
        });
    }

    for event in &span.events {
        encode_message_field_in_place(buf, 11, |buf| {
            encode_span_event(buf, event);
        });
    }

    if span.dropped_events_count > 0 {
        encode_varint_field(buf, 12, span.dropped_events_count as u64);
    }

    if let Some(ref status) = span.status {
        encode_message_field_in_place(buf, 15, |buf| {
            encode_status(buf, status);
        });
    }
}

/// Encode a full ExportTraceServiceRequest.
///
/// Structure:
///   ExportTraceServiceRequest { resource_spans: \[ResourceSpans\] }
///     ResourceSpans { resource(1), scope_spans(2) }
///       ScopeSpans { scope(1), spans(2) }
#[cfg(any(test, feature = "_bench"))]
pub fn encode_export_trace_request(
    resource_attrs: &[KeyValue],
    scope_name: &str,
    scope_version: &str,
    spans: &[SpanData],
) -> Vec<u8> {
    crate::envelope::Envelope::new(resource_attrs, scope_name, scope_version).traces(spans)
}

#[cfg(test)]
mod tests;

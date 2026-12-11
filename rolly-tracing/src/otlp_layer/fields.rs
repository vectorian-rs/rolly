//! Visit tracing fields, extracting trace context and OTLP control values
//! while bounding the strings retained as attributes and messages.

use rolly::__private::{hex_to_bytes_16, AnyValue, KeyValue, SpanKind, StatusCode};
use rolly::constants::fields;
use std::{borrow::Cow, fmt};
use tracing::field::{Field, Visit};

/// Visitor that collects tracing fields into KeyValue pairs.
/// Used for both span attributes and event fields.
pub(super) struct FieldCollector {
    /// Longest string value kept, in bytes.
    max_value: usize,
    /// Fields the callsite declares: room reserved for attributes once the
    /// first one arrives, so collecting them does not grow the list.
    fields: usize,
    pub(super) attrs: Vec<KeyValue>,
    pub(super) message: Option<String>,
    pub(super) span_kind: Option<SpanKind>,
    pub(super) status_code: Option<StatusCode>,
    pub(super) status_message: Option<String>,
}

impl FieldCollector {
    /// A collector for a callsite that declares `fields` fields.
    pub(super) fn new(max_value: usize, fields: usize) -> Self {
        Self {
            max_value,
            fields,
            // Allocated on the first attribute: a callsite whose fields are
            // all a message or control values allocates nothing.
            attrs: Vec::new(),
            message: None,
            span_kind: None,
            status_code: None,
            status_message: None,
        }
    }

    fn push(&mut self, field: &Field, value: AnyValue) {
        if self.attrs.capacity() == 0 {
            self.attrs.reserve_exact(self.fields);
        }
        self.attrs.push(KeyValue {
            key: Cow::Borrowed(field.name()),
            value,
        });
    }

    /// `value` as an owned string of at most `max_value` bytes, cut at a
    /// character boundary. Owned values are reused, not copied.
    fn bounded(&self, value: Cow<'_, str>) -> String {
        let end = value.floor_char_boundary(self.max_value);
        match value {
            Cow::Borrowed(value) => value[..end].to_string(),
            Cow::Owned(mut value) => {
                value.truncate(end);
                value
            }
        }
    }

    /// Shared field-matching logic used by both record_str and record_debug.
    fn record_field(&mut self, field: &Field, value: Cow<'_, str>) {
        match field.name() {
            "message" => {
                self.message = Some(self.bounded(value));
            }
            // A wire-level OTLP field, read by `on_new_span` through
            // `TraceIdField`; not an attribute.
            fields::TRACE_ID => {}
            // otel.* fields are semantic control signals consumed by OtlpLayer;
            // they map to OTLP Span fields, not attributes.
            fields::OTEL_KIND => {
                self.span_kind = parse_span_kind(&value);
            }
            fields::OTEL_STATUS_CODE => {
                self.status_code = parse_status_code(&value);
            }
            fields::OTEL_STATUS_MESSAGE => {
                self.status_message = Some(self.bounded(value));
            }
            _ => {
                let value = AnyValue::String(self.bounded(value));
                self.push(field, value);
            }
        }
    }
}

impl Visit for FieldCollector {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        // Control values are parsed, not exported: never cut them short.
        let max = match field.name() {
            fields::OTEL_KIND | fields::OTEL_STATUS_CODE => CONTROL_VALUE_BYTES,
            _ => self.max_value,
        };
        let value = debug_string(value, max);
        self.record_field(field, Cow::Owned(value));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.record_field(field, Cow::Borrowed(value));
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.push(field, AnyValue::Int(value));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.push(
            field,
            AnyValue::Int(i64::try_from(value).unwrap_or(i64::MAX)),
        );
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.push(field, AnyValue::Bool(value));
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.push(field, AnyValue::Double(value));
    }
}

/// Longest `otel.kind` or `otel.status_code` value read; every valid one
/// is shorter.
const CONTROL_VALUE_BYTES: usize = 16;

/// Reads only an explicit `trace_id` field, so a span whose trace will not
/// be exported costs no attribute copies.
#[derive(Default)]
pub(super) struct TraceIdField(pub(super) Option<[u8; 16]>);

impl Visit for TraceIdField {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == fields::TRACE_ID {
            // A valid trace ID is 32 hex digits; anything longer is invalid.
            self.record_str(field, &debug_string(value, 33));
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == fields::TRACE_ID {
            self.0 = hex_to_bytes_16(value).filter(|bytes| *bytes != [0; 16]);
        }
    }
}

/// `value`'s Debug output, without the quotes Debug puts around a complete
/// string (so `otel.*` fields work with `%value` and Display wrappers), at
/// most `max` bytes. Formatting stops once the limit is reached.
fn debug_string(value: &dyn fmt::Debug, max: usize) -> String {
    struct Bounded {
        out: String,
        max: usize,
    }
    impl fmt::Write for Bounded {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            let room = self.max - self.out.len();
            if s.len() <= room {
                self.out.push_str(s);
                Ok(())
            } else {
                self.out.push_str(&s[..s.floor_char_boundary(room)]);
                Err(fmt::Error)
            }
        }
    }
    // Room for the two quotes, which are removed below.
    let mut bounded = Bounded {
        out: String::new(),
        max: max.saturating_add(2),
    };
    let complete = fmt::write(&mut bounded, format_args!("{value:?}")).is_ok();
    let mut out = bounded.out;
    // Only complete output shows whether the value was a quoted string; a
    // cut value keeps its first character.
    if complete && out.len() >= 2 && out.starts_with('"') && out.ends_with('"') {
        out.pop();
        out.remove(0);
    }
    out.truncate(out.floor_char_boundary(max));
    out
}

// --- Helpers ---

fn parse_span_kind(s: &str) -> Option<SpanKind> {
    match s {
        "server" | "SERVER" => Some(SpanKind::Server),
        "client" | "CLIENT" => Some(SpanKind::Client),
        "producer" | "PRODUCER" => Some(SpanKind::Producer),
        "consumer" | "CONSUMER" => Some(SpanKind::Consumer),
        "internal" | "INTERNAL" => Some(SpanKind::Internal),
        _ => None,
    }
}

fn parse_status_code(s: &str) -> Option<StatusCode> {
    match s {
        "ok" | "OK" => Some(StatusCode::Ok),
        "error" | "ERROR" => Some(StatusCode::Error),
        "unset" | "UNSET" => Some(StatusCode::Unset),
        _ => None,
    }
}

#[cfg(test)]
mod tests;

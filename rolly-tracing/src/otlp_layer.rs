use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;

use tracing::field::{Field, Visit};
use tracing::level_filters::LevelFilter;
use tracing::span::{Attributes, Id, Record};
use tracing::Subscriber;
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::{LookupSpan, SpanRef};
use tracing_subscriber::Layer;

use std::sync::Arc;

use rolly::__private::{
    hex_to_bytes_16, now_nanos, random_bytes, random_span_id, random_trace_id, resource_attributes,
    should_sample, AnyValue, Envelope, KeyValue, LogData, SeverityNumber, SpanData, SpanEvent,
    SpanKind, SpanStatus, StatusCode,
};
use rolly::constants::fields;

/// Maximum events stored per span to prevent unbounded memory growth.
const MAX_SPAN_EVENTS: usize = 128;

// --- Span extensions ---

/// Trace context of a span, read by its children, its logs and metric
/// exemplars. Every span with trace context has it. Public so
/// PropagationLayer can read it.
pub struct SpanFields {
    pub trace_id: [u8; 16],
    pub span_id: [u8; 8],
    pub(crate) parent_span_id: [u8; 8],
    /// Whether this span (and its descendants) should be exported.
    pub(crate) sampled: bool,
}

/// What an exported span collects until it closes. Only spans whose trace is
/// exported have it, so its presence is the one test for "exported".
struct ExportedSpan {
    start_nanos: u64,
    attrs: Vec<KeyValue>,
    // Built only when a wide span receives an update, never for events.
    #[expect(
        clippy::box_collection,
        reason = "keep unused index overhead to one pointer per exported span"
    )]
    positions: Option<Box<HashMap<Cow<'static, str>, usize>>>,
    kind: SpanKind,
    status_code: StatusCode,
    status_message: Option<String>,
    events: Vec<SpanEvent>,
    dropped_events: u32,
}

// --- Shared visitor ---

/// Visitor that collects tracing fields into KeyValue pairs.
/// Used for both span attributes and event fields.
struct FieldCollector {
    /// Longest string value kept, in bytes.
    max_value: usize,
    /// Fields the callsite declares: room reserved for attributes once the
    /// first one arrives, so collecting them does not grow the list.
    fields: usize,
    attrs: Vec<KeyValue>,
    message: Option<String>,
    span_kind: Option<SpanKind>,
    status_code: Option<StatusCode>,
    status_message: Option<String>,
}

impl FieldCollector {
    /// A collector for a callsite that declares `fields` fields.
    fn new(max_value: usize, fields: usize) -> Self {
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
        self.push(field, AnyValue::Int(value.min(i64::MAX as u64) as i64));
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
struct TraceIdField(Option<[u8; 16]>);

impl Visit for TraceIdField {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == fields::TRACE_ID {
            // A valid trace ID is 32 hex digits; anything longer is invalid.
            self.record_str(field, &debug_string(value, 33));
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == fields::TRACE_ID {
            self.0 = hex_to_bytes_16(value)
                .ok()
                .filter(|bytes| *bytes != [0; 16]);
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

fn level_to_severity(level: &tracing::Level) -> SeverityNumber {
    match *level {
        tracing::Level::TRACE => SeverityNumber::Trace,
        tracing::Level::DEBUG => SeverityNumber::Debug,
        tracing::Level::INFO => SeverityNumber::Info,
        tracing::Level::WARN => SeverityNumber::Warn,
        tracing::Level::ERROR => SeverityNumber::Error,
    }
}

// --- Layer ---

/// Configuration for constructing an `OtlpLayer`.
pub struct OtlpLayerConfig<'a> {
    pub sink: Arc<dyn rolly::TelemetrySink>,
    pub service_name: &'a str,
    pub service_version: &'a str,
    pub environment: &'a str,
    pub resource_attributes: &'a [(String, String)],
    pub export_traces: bool,
    pub export_logs: bool,
    pub sampling_rate: f64,
    /// Instrumentation scope name in exported OTLP data. Defaults to `"rolly"`.
    pub scope_name: &'a str,
    /// Instrumentation scope version. Defaults to the rolly crate version.
    pub scope_version: &'a str,
}

pub(crate) struct MissingTraceContext;

/// Custom tracing Layer that encodes spans/events as OTLP protobuf and sends via TelemetrySink.
pub struct OtlpLayer {
    sink: Arc<dyn rolly::TelemetrySink>,
    /// The resource and scope around every payload, encoded once.
    envelope: Envelope,
    export_traces: bool,
    export_logs: bool,
    log_level: LevelFilter,
    /// Longest string value exported from application fields.
    max_value: usize,
    /// Sampling rate: 1.0 = all, 0.0 = none. Deterministic based on trace_id.
    sampling_rate: f64,
    fill_id: fn(&mut [u8]) -> Option<()>,
}

impl OtlpLayer {
    pub fn new(config: OtlpLayerConfig<'_>) -> Self {
        // Metric exemplars read the spans this layer records. The first layer
        // built in a process registers the source; later ones share it.
        rolly::metrics::set_trace_context_source(crate::exemplars::current_trace_context);
        let resource_attrs = resource_attributes(
            config.service_name,
            config.service_version,
            config.environment,
            config.resource_attributes,
        );
        Self {
            sink: config.sink,
            envelope: Envelope::new(&resource_attrs, config.scope_name, config.scope_version),
            export_traces: config.export_traces,
            export_logs: config.export_logs,
            log_level: LevelFilter::INFO,
            max_value: rolly::__private::DEFAULT_MAX_ATTRIBUTE_VALUE_BYTES,
            sampling_rate: config.sampling_rate,
            fill_id: random_bytes,
        }
    }

    pub(crate) fn with_log_level(mut self, log_level: rolly::LogLevel) -> Self {
        use rolly::LogLevel;

        self.log_level = match log_level {
            LogLevel::Off => LevelFilter::OFF,
            LogLevel::Error => LevelFilter::ERROR,
            LogLevel::Warn => LevelFilter::WARN,
            LogLevel::Info => LevelFilter::INFO,
            LogLevel::Debug => LevelFilter::DEBUG,
            LogLevel::Trace => LevelFilter::TRACE,
            _ => LevelFilter::OFF,
        };
        self
    }

    pub(crate) fn with_max_value_bytes(mut self, max_value: usize) -> Self {
        self.max_value = max_value;
        self
    }

    /// Mark a span that has no trace context, so it and its children are
    /// not exported, and count it as dropped.
    fn untraced<S>(&self, span: &SpanRef<'_, S>)
    where
        S: for<'a> LookupSpan<'a>,
    {
        span.extensions_mut().insert(MissingTraceContext);
        if self.export_traces {
            rolly::__private::add_dropped_total(1);
        }
    }
}

impl<S> Layer<S> for OtlpLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let span = ctx.span(id).expect("span not found");

        let parent_fields = match span.parent() {
            Some(parent) => {
                let extensions = parent.extensions();
                if extensions.get::<MissingTraceContext>().is_some() {
                    return self.untraced(&span);
                }
                extensions
                    .get::<SpanFields>()
                    .map(|f| (f.trace_id, f.span_id, f.sampled))
            }
            None => None,
        };

        // Trace ID resolution order:
        // 1. Inherit from parent span (child spans always share the parent's trace)
        // 2. Use explicit trace_id attribute from span fields
        // 3. Generate a new random trace ID for root spans
        let trace_id = match parent_fields {
            Some((trace_id, _, _)) => Some(trace_id),
            None => {
                let mut explicit = TraceIdField::default();
                attrs.record(&mut explicit);
                explicit.0.or_else(|| random_trace_id(self.fill_id))
            }
        };
        let (Some(trace_id), Some(span_id)) = (trace_id, random_span_id(self.fill_id)) else {
            self.untraced(&span);
            static WARNED: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                eprintln!(
                    "rolly: could not generate trace context; affected spans will not be exported"
                );
            }
            return;
        };

        let parent_span_id = parent_fields.map(|(_, id, _)| id).unwrap_or([0u8; 8]);

        // Inherit sampling decision from parent, or make a new one for root spans.
        let sampled = match parent_fields {
            Some((_, _, parent_sampled)) => parent_sampled,
            None => should_sample(trace_id, self.sampling_rate),
        };

        let fields = SpanFields {
            trace_id,
            span_id,
            parent_span_id,
            sampled,
        };
        // A span whose trace is not exported keeps only its trace context.
        let exported = (self.export_traces && sampled).then(|| {
            let mut visitor = FieldCollector::new(self.max_value, attrs.fields().len());
            attrs.record(&mut visitor);
            ExportedSpan {
                start_nanos: now_nanos(),
                attrs: visitor.attrs,
                positions: None,
                kind: visitor.span_kind.unwrap_or(SpanKind::Internal),
                status_code: visitor.status_code.unwrap_or(StatusCode::Unset),
                status_message: visitor.status_message,
                events: Vec::new(),
                dropped_events: 0,
            }
        });
        let mut ext = span.extensions_mut();
        ext.insert(fields);
        if let Some(exported) = exported {
            ext.insert(exported);
        }
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        if !self.export_traces {
            return;
        }
        let span = ctx.span(id).expect("span not found");
        let mut ext = span.extensions_mut();
        if let Some(fields) = ext.get_mut::<ExportedSpan>() {
            let mut visitor = FieldCollector::new(self.max_value, values.len());
            values.record(&mut visitor);
            // Replace existing attributes by key, append new ones.
            for new_kv in visitor.attrs {
                let idx = if fields.attrs.len() < 16 {
                    fields.attrs.iter().position(|kv| kv.key == new_kv.key)
                } else {
                    let positions = fields.positions.get_or_insert_with(|| {
                        let mut map = HashMap::with_capacity(fields.attrs.len());
                        for (i, attr) in fields.attrs.iter().enumerate() {
                            map.entry(attr.key.clone()).or_insert(i);
                        }
                        Box::new(map)
                    });
                    Some(
                        *positions
                            .entry(new_kv.key.clone())
                            .or_insert(fields.attrs.len()),
                    )
                };
                if let Some(existing) = idx.and_then(|i| fields.attrs.get_mut(i)) {
                    existing.value = new_kv.value;
                } else {
                    fields.attrs.push(new_kv);
                }
            }
            if let Some(kind) = visitor.span_kind {
                fields.kind = kind;
            }
            if let Some(code) = visitor.status_code {
                fields.status_code = code;
            }
            if let Some(msg) = visitor.status_message {
                fields.status_message = Some(msg);
            }
        }
    }

    fn on_event(&self, event: &tracing::Event<'_>, ctx: Context<'_, S>) {
        let need_log = self.export_logs && *event.metadata().level() <= self.log_level;
        if !need_log && !self.export_traces {
            return;
        }

        // Resolve parent span for trace context:
        // - Explicit parent (event!(parent: &span, ...)) → use that span
        // - Root event (event!(parent: None, ...)) → no parent, detached
        // - Contextual event (no parent specified) → current span on this thread
        let parent_span = if event.is_root() {
            None
        } else if let Some(id) = event.parent() {
            ctx.span(id)
        } else {
            ctx.lookup_current()
        };

        let (trace_id, span_id, sampled) = parent_span
            .as_ref()
            .and_then(|s| {
                s.extensions()
                    .get::<SpanFields>()
                    .map(|f| (f.trace_id, f.span_id, f.sampled))
            })
            .unwrap_or(([0u8; 16], [0u8; 8], true));

        let need_span_event = self.export_traces && sampled && parent_span.is_some();
        if !need_log && !need_span_event {
            return;
        }

        let mut visitor = FieldCollector::new(self.max_value, event.metadata().fields().len());
        event.record(&mut visitor);
        let time = now_nanos();
        let name: Cow<'static, str> = match visitor.message.take() {
            Some(message) => Cow::Owned(message),
            None => Cow::Borrowed(event.metadata().name()),
        };
        let attrs = visitor.attrs;

        let (name, attrs) = if need_log {
            let log = LogData {
                time_unix_nano: time,
                severity_number: level_to_severity(event.metadata().level()),
                severity_text: event.metadata().level().as_str(),
                body: AnyValue::String(name.into_owned()),
                attributes: attrs,
                trace_id,
                span_id,
            };
            self.sink
                .send_logs(self.envelope.logs(std::slice::from_ref(&log)));
            // Hand the record's body and attributes on to the span event
            // instead of copying them.
            let LogData {
                body, attributes, ..
            } = log;
            let name = match body {
                AnyValue::String(body) => Cow::Owned(body),
                _ => Cow::Borrowed(event.metadata().name()),
            };
            (name, attributes)
        } else {
            (name, attrs)
        };

        if need_span_event {
            if let Some(span_ref) = parent_span {
                let mut ext = span_ref.extensions_mut();
                if let Some(span) = ext.get_mut::<ExportedSpan>() {
                    if span.events.len() < MAX_SPAN_EVENTS {
                        span.events.push(SpanEvent {
                            time_unix_nano: time,
                            name,
                            attributes: attrs,
                        });
                    } else {
                        span.dropped_events += 1;
                    }
                }
            }
        }
    }

    fn on_close(&self, id: Id, ctx: Context<'_, S>) {
        if !self.export_traces {
            return;
        }

        let span = ctx.span(&id).expect("span not found");
        // The span is closing: move its data out instead of copying it.
        let (exported, context) = {
            let mut ext = span.extensions_mut();
            let Some(exported) = ext.remove::<ExportedSpan>() else {
                return;
            };
            let Some(fields) = ext.get_mut::<SpanFields>() else {
                return;
            };
            (
                exported,
                (fields.trace_id, fields.span_id, fields.parent_span_id),
            )
        };
        let (trace_id, span_id, parent_span_id) = context;
        let status = match exported.status_code {
            StatusCode::Unset => None,
            code => Some(SpanStatus {
                message: exported.status_message.unwrap_or_default(),
                code,
            }),
        };

        let span_data = SpanData {
            trace_id,
            span_id,
            parent_span_id,
            name: Cow::Borrowed(span.name()),
            kind: exported.kind,
            start_time_unix_nano: exported.start_nanos,
            end_time_unix_nano: now_nanos(),
            attributes: exported.attrs,
            events: exported.events,
            dropped_events_count: exported.dropped_events,
            status,
        };

        self.sink.send_traces(self.envelope.traces(&[span_data]));
    }
}

#[cfg(test)]
mod test_exemplars;
#[cfg(test)]
mod test_fields;
#[cfg(test)]
mod test_logs;
#[cfg(test)]
mod test_sampling;
#[cfg(test)]
mod test_spans;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod test_trace_context;

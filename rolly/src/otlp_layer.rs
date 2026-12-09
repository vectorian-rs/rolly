use std::time::SystemTime;

use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::Subscriber;
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::{LookupSpan, SpanRef};
use tracing_subscriber::Layer;

use std::sync::Arc;

use crate::constants::fields;
use crate::otlp_log::{encode_export_logs_request, LogData, SeverityNumber};
use crate::otlp_trace::{
    encode_export_trace_request, AnyValue, KeyValue, SpanData, SpanEvent, SpanKind, SpanStatus,
    StatusCode,
};
use crate::resource::resource_attributes;
use crate::trace_id::{random_bytes, random_span_id, random_trace_id};
use crate::LayerConfig;

/// Maximum events stored per span to prevent unbounded memory growth.
const MAX_SPAN_EVENTS: usize = 128;

// --- Span extensions ---

struct SpanTiming {
    start_nanos: u64,
}

/// Events collected during a span's lifetime, exported in the OTLP events array.
struct SpanEvents {
    events: Vec<SpanEvent>,
    dropped: u32,
}

/// Span context stored in tracing extensions. Public so PropagationLayer can read it.
pub struct SpanFields {
    pub(crate) attrs: Vec<KeyValue>,
    pub trace_id: [u8; 16],
    pub span_id: [u8; 8],
    pub(crate) parent_span_id: [u8; 8],
    /// Whether this span (and its descendants) should be exported.
    pub(crate) sampled: bool,
    pub(crate) span_kind: SpanKind,
    pub(crate) status_code: StatusCode,
    pub(crate) status_message: Option<String>,
}

// --- Shared visitor ---

/// Visitor that collects tracing fields into KeyValue pairs.
/// Used for both span attributes and event fields.
struct FieldCollector {
    /// Longest string value kept, in bytes.
    max_value: usize,
    attrs: Vec<KeyValue>,
    trace_id: Option<[u8; 16]>,
    message: Option<String>,
    span_kind: Option<SpanKind>,
    status_code: Option<StatusCode>,
    status_message: Option<String>,
}

impl FieldCollector {
    fn new(max_value: usize) -> Self {
        Self {
            max_value,
            attrs: Vec::new(),
            trace_id: None,
            message: None,
            span_kind: None,
            status_code: None,
            status_message: None,
        }
    }

    fn push(&mut self, field: &Field, value: AnyValue) {
        self.attrs.push(KeyValue {
            key: field.name().to_string(),
            value,
        });
    }

    /// `value`, cut at a character boundary to at most `max_value` bytes.
    fn owned(&self, value: &str) -> String {
        value[..value.floor_char_boundary(self.max_value)].to_string()
    }

    /// Shared field-matching logic used by both record_str and record_debug.
    fn record_field(&mut self, field: &Field, value: &str) {
        match field.name() {
            "message" => {
                self.message = Some(self.owned(value));
            }
            // Kept as a span attribute so trace_id is visible in backends
            // that display raw attributes (e.g. Jaeger, Grafana Tempo).
            // trace_id is a wire-level OTLP field, not a span attribute.
            // Backends (Jaeger, Tempo, Honeycomb) surface it from the wire
            // proto directly — no need to duplicate in the attributes array.
            fields::TRACE_ID => {
                if let Ok(bytes) = hex_to_bytes_16(value) {
                    self.trace_id = (bytes != [0; 16]).then_some(bytes);
                }
            }
            // otel.* fields are semantic control signals consumed by OtlpLayer;
            // they map to OTLP Span fields, not attributes.
            fields::OTEL_KIND => {
                self.span_kind = parse_span_kind(value);
            }
            fields::OTEL_STATUS_CODE => {
                self.status_code = parse_status_code(value);
            }
            fields::OTEL_STATUS_MESSAGE => {
                self.status_message = Some(self.owned(value));
            }
            _ => {
                let value = AnyValue::String(self.owned(value));
                self.push(field, value);
            }
        }
    }
}

impl Visit for FieldCollector {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        let s = format!("{:?}", value);
        // Strip surrounding quotes from Debug output (e.g. "\"server\"" → "server")
        // so that otel.* semantic fields work with %value and Display wrappers.
        let stripped = s
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(&s);
        self.record_field(field, stripped);
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.record_field(field, value);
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

/// Reads only an explicit `trace_id` field, so a span whose trace will not
/// be exported costs no attribute copies.
#[derive(Default)]
struct TraceIdField(Option<[u8; 16]>);

impl Visit for TraceIdField {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == fields::TRACE_ID {
            let value = format!("{value:?}");
            self.record_str(field, value.trim_matches('"'));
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

// --- Helpers ---

pub(crate) fn hex_to_bytes_16(s: &str) -> Result<[u8; 16], ()> {
    if s.len() != 32 {
        return Err(());
    }
    let mut out = [0u8; 16];
    for (i, chunk) in s.as_bytes().chunks(2).enumerate() {
        let hi = hex_nibble(chunk[0]).ok_or(())?;
        let lo = hex_nibble(chunk[1]).ok_or(())?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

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

pub(crate) fn now_nanos() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64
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

/// Deterministic sampling decision based on trace_id.
/// Uses the first 8 bytes of trace_id as a u64, maps to [0.0, 1.0) and compares
/// against the sampling rate. The same trace_id always produces the same decision.
pub fn should_sample(trace_id: [u8; 16], sampling_rate: f64) -> bool {
    if sampling_rate >= 1.0 {
        return true;
    }
    if sampling_rate <= 0.0 {
        return false;
    }
    let hash = u64::from_le_bytes(trace_id[..8].try_into().unwrap());
    let normalized = (hash as f64) / (u64::MAX as f64);
    normalized < sampling_rate
}

// --- Layer ---

/// Configuration for constructing an `OtlpLayer`.
pub struct OtlpLayerConfig<'a> {
    pub sink: Arc<dyn crate::TelemetrySink>,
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
    sink: Arc<dyn crate::TelemetrySink>,
    resource_attrs: Vec<KeyValue>,
    scope_name: String,
    scope_version: String,
    export_traces: bool,
    export_logs: bool,
    log_level: crate::LogLevel,
    /// Longest string value exported from application fields.
    max_value: usize,
    /// Sampling rate: 1.0 = all, 0.0 = none. Deterministic based on trace_id.
    sampling_rate: f64,
    fill_id: fn(&mut [u8]) -> Option<()>,
}

impl OtlpLayer {
    pub fn new(config: OtlpLayerConfig<'_>) -> Self {
        let resource_attrs = resource_attributes(
            config.service_name,
            config.service_version,
            config.environment,
            config.resource_attributes,
        );
        Self {
            sink: config.sink,
            resource_attrs,
            scope_name: config.scope_name.to_string(),
            scope_version: config.scope_version.to_string(),
            export_traces: config.export_traces,
            export_logs: config.export_logs,
            log_level: crate::LogLevel::INFO,
            max_value: LayerConfig::default().max_attribute_value_bytes,
            sampling_rate: config.sampling_rate,
            fill_id: random_bytes,
        }
    }

    pub(crate) fn with_log_level(mut self, log_level: crate::LogLevel) -> Self {
        self.log_level = log_level;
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
            crate::add_dropped_total(1);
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

        let mut fields = SpanFields {
            attrs: Vec::new(),
            trace_id,
            span_id,
            parent_span_id,
            sampled,
            span_kind: SpanKind::Internal,
            status_code: StatusCode::Unset,
            status_message: None,
        };
        // A span whose trace is not exported keeps only its trace context,
        // which its children, logs and metric exemplars read.
        if !(self.export_traces && sampled) {
            span.extensions_mut().insert(fields);
            return;
        }
        let mut visitor = FieldCollector::new(self.max_value);
        attrs.record(&mut visitor);
        fields.attrs = visitor.attrs;
        fields.span_kind = visitor.span_kind.unwrap_or(SpanKind::Internal);
        fields.status_code = visitor.status_code.unwrap_or(StatusCode::Unset);
        fields.status_message = visitor.status_message;

        let mut ext = span.extensions_mut();
        ext.insert(SpanTiming {
            start_nanos: now_nanos(),
        });
        ext.insert(fields);
        ext.insert(SpanEvents {
            events: Vec::new(),
            dropped: 0,
        });
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        if !self.export_traces {
            return;
        }
        let span = ctx.span(id).expect("span not found");
        let mut ext = span.extensions_mut();
        if let Some(fields) = ext.get_mut::<SpanFields>().filter(|fields| fields.sampled) {
            let mut visitor = FieldCollector::new(self.max_value);
            values.record(&mut visitor);
            // Replace existing attributes by key, append new ones.
            for new_kv in visitor.attrs {
                if let Some(existing) = fields.attrs.iter_mut().find(|kv| kv.key == new_kv.key) {
                    existing.value = new_kv.value;
                } else {
                    fields.attrs.push(new_kv);
                }
            }
            if let Some(kind) = visitor.span_kind {
                fields.span_kind = kind;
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

        let mut visitor = FieldCollector::new(self.max_value);
        event.record(&mut visitor);
        let time = now_nanos();
        let event_name = visitor
            .message
            .take()
            .unwrap_or_else(|| event.metadata().name().to_string());

        // When both exports are enabled, clone attrs for span event; move into log.
        // When only one is enabled, no cloning needed.
        let span_event_attrs = if need_span_event && need_log {
            Some(visitor.attrs.clone())
        } else if need_span_event {
            Some(std::mem::take(&mut visitor.attrs))
        } else {
            None
        };

        if let Some(attrs) = span_event_attrs {
            if let Some(ref span_ref) = parent_span {
                let mut ext = span_ref.extensions_mut();
                if let Some(span_events) = ext.get_mut::<SpanEvents>() {
                    if span_events.events.len() < MAX_SPAN_EVENTS {
                        span_events.events.push(SpanEvent {
                            time_unix_nano: time,
                            name: event_name.clone(),
                            attributes: attrs,
                        });
                    } else {
                        span_events.dropped += 1;
                    }
                }
            }
        }

        if need_log {
            let severity = level_to_severity(event.metadata().level());
            let log = LogData {
                time_unix_nano: time,
                severity_number: severity,
                severity_text: event.metadata().level().to_string(),
                body: AnyValue::String(event_name),
                attributes: visitor.attrs,
                trace_id,
                span_id,
            };

            let data = encode_export_logs_request(
                &self.resource_attrs,
                &self.scope_name,
                &self.scope_version,
                &[log],
            );
            self.sink.send_logs(data);
        }
    }

    fn on_close(&self, id: Id, ctx: Context<'_, S>) {
        if !self.export_traces {
            return;
        }

        let span = ctx.span(&id).expect("span not found");
        // The span is closing: move its data out instead of copying it.
        let mut ext = span.extensions_mut();

        let (
            start_nanos,
            attrs,
            trace_id,
            span_id,
            parent_span_id,
            span_kind,
            status,
            events,
            dropped_events_count,
        ) = {
            // Only spans whose trace is exported have timing.
            let Some(start_nanos) = ext.get_mut::<SpanTiming>().map(|t| t.start_nanos) else {
                return;
            };
            let (events, dropped_events_count) = ext
                .get_mut::<SpanEvents>()
                .map(|e| (std::mem::take(&mut e.events), e.dropped))
                .unwrap_or_default();
            let Some(fields) = ext.get_mut::<SpanFields>() else {
                return;
            };

            let status = match fields.status_code {
                StatusCode::Unset => None,
                code => Some(SpanStatus {
                    message: fields.status_message.take().unwrap_or_default(),
                    code,
                }),
            };

            (
                start_nanos,
                std::mem::take(&mut fields.attrs),
                fields.trace_id,
                fields.span_id,
                fields.parent_span_id,
                fields.span_kind,
                status,
                events,
                dropped_events_count,
            )
        };

        drop(ext);
        let end_nanos = now_nanos();

        let span_data = SpanData {
            trace_id,
            span_id,
            parent_span_id,
            name: span.name().to_string(),
            kind: span_kind,
            start_time_unix_nano: start_nanos,
            end_time_unix_nano: end_nanos,
            attributes: attrs,
            events,
            dropped_events_count,
            status,
        };

        let data = encode_export_trace_request(
            &self.resource_attrs,
            &self.scope_name,
            &self.scope_version,
            &[span_data],
        );
        self.sink.send_traces(data);
    }
}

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

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn should_sample_boundary() {
        let trace_id: [u8; 16] = kani::any();
        // rate >= 1.0 → always true
        assert!(should_sample(trace_id, 1.0));
        // rate <= 0.0 → always false
        assert!(!should_sample(trace_id, 0.0));
        // rate 0.5 → exercises the hash path; no panics
        let _ = should_sample(trace_id, 0.5);
    }

    #[kani::proof]
    fn hex_nibble_all_bytes() {
        let b: u8 = kani::any();
        let result = hex_nibble(b);
        if (b >= b'0' && b <= b'9') || (b >= b'a' && b <= b'f') || (b >= b'A' && b <= b'F') {
            assert!(result.is_some());
            assert!(result.unwrap() < 16);
        } else {
            assert!(result.is_none());
        }
    }

    #[kani::proof]
    #[kani::unwind(2)]
    fn hex_to_bytes_16_length_check() {
        let len: usize = kani::any();
        kani::assume(len <= 34);
        kani::assume(len != 32);
        let buf: [u8; 34] = [b'0'; 34];
        // SAFETY: all bytes are 0x30 ('0'), valid UTF-8
        let s = unsafe { core::str::from_utf8_unchecked(&buf[..len]) };
        assert!(hex_to_bytes_16(s).is_err());
    }
}

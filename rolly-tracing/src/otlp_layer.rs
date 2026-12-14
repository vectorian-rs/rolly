//! Track trace context and translate the tracing span and event lifecycle into OTLP requests.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
mod fields;
mod trace_context;
use self::fields::FieldCollector;
pub(crate) use trace_context::{context, MissingTraceContext, SpanContext};
use trace_context::{SpanFields, Stateful};

use tracing::level_filters::LevelFilter;
use tracing::span::{Attributes, Id, Record};
use tracing::Subscriber;
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::Layer;

use rolly::__private::{
    now_nanos, random_bytes, resource_attributes, AnyValue, Envelope, KeyValue, LogData,
    SeverityNumber, SpanData, SpanEvent, SpanKind, SpanStatus, StatusCode,
};

/// Maximum events stored per span to prevent unbounded memory growth.
const MAX_SPAN_EVENTS: usize = 128;

// --- Span extensions ---

/// What an exported span collects until it closes. Only spans whose trace is
/// exported have it, so its presence is the one test for "exported".
struct ExportedSpan {
    fields: SpanFields,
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
    /// Destination for encoded log and trace requests.
    pub sink: Arc<dyn rolly::TelemetrySink>,
    /// Service name exported as `service.name`.
    pub service_name: &'a str,
    /// Service version exported as `service.version`.
    pub service_version: &'a str,
    /// Deployment reported as `deployment.environment.name`.
    pub environment: &'a str,
    /// Additional resource attributes; later values override earlier ones.
    pub resource_attributes: &'a [(String, String)],
    /// Whether to export sampled spans.
    pub export_traces: bool,
    /// Whether to export log records.
    pub export_logs: bool,
    /// Fraction of root traces selected for export.
    pub sampling_rate: f64,
    /// Instrumentation scope name in exported OTLP data. Defaults to `"rolly"`.
    pub scope_name: &'a str,
    /// Instrumentation scope version. Defaults to the rolly crate version.
    pub scope_version: &'a str,
}

/// Custom tracing Layer that encodes spans/events as OTLP protobuf and sends via TelemetrySink.
pub struct OtlpLayer {
    sink: Arc<dyn rolly::TelemetrySink>,
    /// The resource and scope around every payload, encoded once.
    envelope: Envelope,
    export_traces: bool,
    export_logs: bool,
    log_level: LevelFilter,
    event_level: LevelFilter,
    /// Longest string value exported from application fields.
    max_value: usize,
    /// Sampling rate: 1.0 = all, 0.0 = none. Deterministic based on trace_id.
    sampling_rate: f64,
    fill_id: fn(&mut [u8]) -> Option<()>,
}

impl OtlpLayer {
    /// Build the capture layer and register its metric exemplar context source.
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
            event_level: LevelFilter::TRACE,
            max_value: rolly::__private::DEFAULT_MAX_ATTRIBUTE_VALUE_BYTES,
            sampling_rate: config.sampling_rate,
            fill_id: random_bytes,
        }
    }

    pub(crate) fn with_log_level(mut self, log_level: LevelFilter) -> Self {
        self.log_level = log_level;
        self
    }

    pub(crate) fn with_event_level(mut self, event_level: LevelFilter) -> Self {
        self.event_level = event_level;
        self
    }

    pub(crate) fn with_max_value_bytes(mut self, max_value: usize) -> Self {
        self.max_value = max_value;
        self
    }

    // Keep attribute collection and the export payload off the unsampled path.
    #[inline(never)]
    fn capture_span<S: for<'a> LookupSpan<'a>>(
        &self,
        attrs: &Attributes<'_>,
        span: &tracing_subscriber::registry::SpanRef<'_, S>,
        fields: SpanFields,
    ) {
        let exported = {
            let mut visitor = FieldCollector::new(self.max_value, attrs.fields().len());
            attrs.record(&mut visitor);
            ExportedSpan {
                fields,
                start_nanos: now_nanos(),
                attrs: visitor.attrs,
                positions: None,
                kind: visitor.span_kind.unwrap_or(SpanKind::Internal),
                status_code: visitor.status_code.unwrap_or(StatusCode::Unset),
                status_message: visitor.status_message,
                events: Vec::new(),
                dropped_events: 0,
            }
        };
        span.extensions_mut().insert(exported);
    }
}

impl<S> Layer<S> for OtlpLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let span = ctx.span(id).expect("span not found");

        let Some(fields) = self.resolve_context(&span, attrs) else {
            return;
        };
        // A span whose trace is not exported keeps only its trace context.
        // Install one extension, not separate allocations for context and payload.
        if !self.export_traces || !fields.context.sampled {
            let mut ext = span.extensions_mut();
            match fields.state {
                None => ext.insert(fields.context),
                Some(state) => ext.insert(Stateful(fields.context, state)),
            }
            return;
        }
        self.capture_span(attrs, &span, fields);
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        if !self.export_traces {
            return;
        }
        let span = ctx.span(id).expect("span not found");
        if span.extensions().get::<ExportedSpan>().is_none() {
            return;
        }
        // Formatting a field runs application code. It may read this span
        // again (e.g. to attach an exemplar); hold no extensions lock here.
        let mut visitor = FieldCollector::new(self.max_value, values.len());
        values.record(&mut visitor);
        let mut ext = span.extensions_mut();
        if let Some(fields) = ext.get_mut::<ExportedSpan>() {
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
        let span_event = self.export_traces && *event.metadata().level() <= self.event_level;
        if !need_log && !span_event {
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

        // Copy just the IDs and decision. Do not hold an extensions read lock
        // across application formatting, sink calls or the later write lock.
        let (trace_id, span_id, sampled) = parent_span
            .as_ref()
            .and_then(|s| {
                context(&s.extensions()).map(|(cx, _)| (cx.trace_id, cx.span_id, cx.sampled))
            })
            .unwrap_or(([0u8; 16], [0u8; 8], true));

        let need_span_event = span_event && sampled && parent_span.is_some();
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
        let Some(exported) = span.extensions_mut().remove::<ExportedSpan>() else {
            return;
        };
        let fields = exported.fields;
        let status = match exported.status_code {
            StatusCode::Unset => None,
            code => Some(SpanStatus {
                message: exported.status_message.unwrap_or_default(),
                code,
            }),
        };

        // OTLP SpanFlags bits 8/9: parent locality known / remote.
        let locality = if fields.remote_parent {
            0x300
        } else if fields.parent_span_id != [0; 8] {
            0x100
        } else {
            0
        };
        let span_data = SpanData {
            trace_state: fields.state.as_deref(),
            flags: locality | u32::from(fields.context.sampled),
            trace_id: fields.context.trace_id,
            span_id: fields.context.span_id,
            parent_span_id: fields.parent_span_id,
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
mod test_field_export;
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

//! Resolve inherited, explicit or generated trace context before collecting span fields.

use rolly::__private::{random_span_id, random_trace_id, should_sample};
use tracing::span::Attributes;
use tracing_subscriber::registry::{LookupSpan, SpanRef};

use super::{fields::TraceIdField, OtlpLayer};

/// Trace context of a span, read by its children, its logs and metric
/// exemplars. Every span with trace context has it.
pub(crate) struct SpanFields {
    pub(crate) trace_id: [u8; 16],
    pub(crate) span_id: [u8; 8],
    pub(crate) parent_span_id: [u8; 8],
    /// Whether this span (and its descendants) should be exported.
    pub(crate) sampled: bool,
}

pub(crate) struct MissingTraceContext;

impl OtlpLayer {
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

    pub(super) fn resolve_context<S>(
        &self,
        span: &SpanRef<'_, S>,
        attrs: &Attributes<'_>,
    ) -> Option<SpanFields>
    where
        S: for<'a> LookupSpan<'a>,
    {
        let parent_fields = match span.parent() {
            Some(parent) => {
                let extensions = parent.extensions();
                if extensions.get::<MissingTraceContext>().is_some() {
                    self.untraced(span);
                    return None;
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
            self.untraced(span);
            static WARNED: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                eprintln!(
                    "rolly: could not generate trace context; affected spans will not be exported"
                );
            }
            return None;
        };

        let parent_span_id = parent_fields.map(|(_, id, _)| id).unwrap_or([0u8; 8]);

        // Inherit sampling decision from parent, or make a new one for root spans.
        let sampled = match parent_fields {
            Some((_, _, parent_sampled)) => parent_sampled,
            None => should_sample(trace_id, self.sampling_rate),
        };

        Some(SpanFields {
            trace_id,
            span_id,
            parent_span_id,
            sampled,
        })
    }
}

//! Resolve inherited, explicit or generated trace context before collecting span fields.

use rolly::__private::{local_context, random_span_id, random_trace_id, should_sample};
use tracing::span::Attributes;
use tracing_subscriber::registry::{LookupSpan, SpanRef};

use super::{fields::TraceIdField, OtlpLayer};

/// Trace context of a span, read by its children, its logs and metric
/// exemplars. Every span with trace context has it.
pub(crate) struct SpanFields {
    pub(crate) context: rolly::TraceContext,
    pub(crate) parent_span_id: [u8; 8],
    pub(crate) remote_parent: bool,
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
        let (parent_fields, remote_parent) = match span.parent() {
            Some(parent) => {
                let extensions = parent.extensions();
                if extensions.get::<MissingTraceContext>().is_some() {
                    self.untraced(span);
                    return None;
                }
                (
                    extensions.get::<SpanFields>().map(|f| f.context.clone()),
                    false,
                )
            }
            // Contextual syntax is also a root when there is no local parent.
            // Never replace an explicitly targeted local parent with a remote one.
            None if attrs.is_root() || attrs.is_contextual() => {
                let remote = crate::propagation::take_parent();
                let inherited = remote.is_some();
                (remote, inherited)
            }
            None => (None, false),
        };

        // Trace ID resolution order:
        // 1. Inherit from parent span (child spans always share the parent's trace)
        // 2. Use explicit trace_id attribute from span fields
        // 3. Generate a new random trace ID for root spans
        let trace_id = match &parent_fields {
            Some(parent) => Some(parent.trace_id()),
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

        let parent = parent_fields.as_ref();
        let sampled = match parent {
            Some(p) => p.is_sampled(),
            None => should_sample(trace_id, self.sampling_rate),
        };
        Some(SpanFields {
            context: local_context(trace_id, span_id, sampled, parent),
            parent_span_id: parent.map_or([0; 8], |p| p.span_id()),
            remote_parent,
        })
    }
}

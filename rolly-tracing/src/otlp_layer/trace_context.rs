//! Resolve inherited, explicit or generated trace context before collecting span fields.

use rolly::__private::{into_tracestate, random_span_id, random_trace_id, should_sample};
use std::sync::Arc;
use tracing::span::Attributes;
use tracing_subscriber::registry::{Extensions, LookupSpan, SpanRef};

use super::{fields::TraceIdField, OtlpLayer};

/// The only data needed by logs, exemplars and ordinary unsampled spans.
#[derive(Clone, Copy)]
pub(crate) struct SpanContext {
    pub(crate) trace_id: [u8; 16],
    pub(crate) span_id: [u8; 8],
    pub(crate) sampled: bool,
}

pub(super) struct SpanFields {
    pub(super) context: SpanContext,
    pub(super) state: Option<Arc<str>>,
    pub(super) parent_span_id: [u8; 8],
    pub(super) remote_parent: bool,
}

/// Unexported spans with vendor state must still propagate it downstream.
pub(super) struct Stateful(pub(super) SpanContext, pub(super) Arc<str>);

#[inline]
pub(crate) fn context<'a>(
    ext: &'a Extensions<'_>,
) -> Option<(&'a SpanContext, Option<&'a Arc<str>>)> {
    if let Some(cx) = ext.get::<SpanContext>() {
        return Some((cx, None));
    }
    if let Some(s) = ext.get::<super::ExportedSpan>() {
        return Some((&s.fields.context, s.fields.state.as_ref()));
    }
    ext.get::<Stateful>().map(|s| (&s.0, Some(&s.1)))
}

pub(crate) struct MissingTraceContext;

impl OtlpLayer {
    /// Mark a span that has no trace context, so it and its children are
    /// not exported, and count it as dropped.
    #[cold]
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
        let mut state = None;
        let mut remote_parent = false;
        let parent_fields = match span.parent() {
            Some(parent) => {
                let extensions = parent.extensions();
                match context(&extensions) {
                    Some((cx, vendor)) => {
                        state = vendor.cloned();
                        Some(*cx)
                    }
                    None if extensions.get::<MissingTraceContext>().is_some() => {
                        drop(extensions);
                        self.untraced(span);
                        return None;
                    }
                    None => None,
                }
            }
            // Contextual syntax is also a root when there is no local parent.
            None if attrs.is_root() || attrs.is_contextual() => crate::propagation::take_parent()
                .map(|cx| {
                    remote_parent = true;
                    let parent = SpanContext {
                        trace_id: cx.trace_id(),
                        span_id: cx.span_id(),
                        sampled: cx.is_sampled(),
                    };
                    state = into_tracestate(cx);
                    parent
                }),
            None => None,
        };

        // Trace ID resolution order:
        // 1. Inherit from parent span (child spans always share the parent's trace)
        // 2. Use explicit trace_id attribute from span fields
        // 3. Generate a new random trace ID for root spans
        let trace_id = match &parent_fields {
            Some(parent) => Some(parent.trace_id),
            None => {
                let mut explicit = TraceIdField::default();
                if attrs
                    .metadata()
                    .fields()
                    .field(rolly::constants::fields::TRACE_ID)
                    .is_some()
                {
                    attrs.record(&mut explicit);
                }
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

        let (parent_span_id, sampled) = match &parent_fields {
            Some(p) => (p.span_id, p.sampled),
            None => ([0; 8], should_sample(trace_id, self.sampling_rate)),
        };
        Some(SpanFields {
            context: SpanContext {
                trace_id,
                span_id,
                sampled,
            },
            state,
            parent_span_id,
            remote_parent,
        })
    }
}

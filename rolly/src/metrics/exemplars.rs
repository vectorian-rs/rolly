//! Trace context capture for metric exemplars.

use super::snapshot::{Exemplar, ExemplarValue};

/// Read the trace context of the nearest span (current span first, then its
/// ancestors) that carries rolly `SpanFields`.
///
/// Returns `None` when there is no such span, or when that span was not
/// sampled: its trace is never exported, so an exemplar would link nowhere.
/// An unsampled span does not fall back to a further ancestor; sampling is
/// inherited, so the ancestors share its decision anyway.
fn current_trace_context() -> Option<([u8; 16], [u8; 8])> {
    let mut result = None;
    tracing::Span::current().with_subscriber(|(id, dispatch)| {
        use tracing_subscriber::registry::LookupSpan;
        let Some(registry) = dispatch.downcast_ref::<tracing_subscriber::Registry>() else {
            return;
        };
        let Some(span_ref) = registry.span(id) else {
            return;
        };
        for span in span_ref.scope() {
            let extensions = span.extensions();
            if extensions
                .get::<crate::otlp_layer::MissingTraceContext>()
                .is_some()
            {
                return;
            }
            if let Some(fields) = extensions.get::<crate::otlp_layer::SpanFields>() {
                result = fields.sampled.then_some((fields.trace_id, fields.span_id));
                return;
            }
        }
    });
    result
}

/// Capture an exemplar from the current trace context if enabled and available.
/// Skips unsampled spans and all-zero trace_ids (no active trace).
pub(super) fn capture_exemplar(enabled: bool, value: ExemplarValue) -> Option<Exemplar> {
    // Fast bail: single Relaxed atomic load (~1ns) when no tracing subscriber is installed.
    if !enabled || !tracing::dispatcher::has_been_set() {
        return None;
    }
    let (trace_id, span_id) = current_trace_context()?;
    if trace_id == [0u8; 16] {
        return None;
    }
    let time_unix_nano = crate::otlp_layer::now_nanos();
    Some(Exemplar {
        trace_id,
        span_id,
        time_unix_nano,
        value,
    })
}

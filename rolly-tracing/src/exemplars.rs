//! Trace context for metric exemplars, read from the span the rolly layer
//! recorded. Registered with `rolly::metrics::set_trace_context_source` when
//! the layer is built.

/// Read the trace context of the nearest span (current span first, then its
/// ancestors) that carries rolly `SpanFields`.
///
/// Returns `None` when there is no such span, or when that span was not
/// sampled: its trace is never exported, so an exemplar would link nowhere.
/// An unsampled span does not fall back to a further ancestor; sampling is
/// inherited, so the ancestors share its decision anyway.
pub(crate) fn current_trace_context() -> Option<([u8; 16], [u8; 8])> {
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

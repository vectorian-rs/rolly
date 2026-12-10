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
///
/// Reads the current span ID from the registry directly instead of through
/// `Span::current()`, which would clone the dispatcher and take and release
/// a reference to the span on every metric call.
pub(crate) fn current_trace_context() -> Option<([u8; 16], [u8; 8])> {
    use tracing::Subscriber;
    use tracing_subscriber::registry::LookupSpan;

    tracing::dispatcher::get_default(|dispatch| {
        let registry = dispatch.downcast_ref::<tracing_subscriber::Registry>()?;
        let current = registry.current_span();
        let span_ref = registry.span(current.id()?)?;
        for span in span_ref.scope() {
            let extensions = span.extensions();
            if extensions
                .get::<crate::otlp_layer::MissingTraceContext>()
                .is_some()
            {
                return None;
            }
            if let Some(fields) = extensions.get::<crate::otlp_layer::SpanFields>() {
                return fields.sampled.then_some((fields.trace_id, fields.span_id));
            }
        }
        None
    })
}

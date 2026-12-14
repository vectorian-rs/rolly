//! Trace context for metric exemplars, read from the span the rolly layer
//! recorded. Registered with `rolly::metrics::set_trace_context_source` when
//! the layer is built.

/// Exemplars only use sampled context. An unsampled span ends the lookup:
/// never attribute its measurement to a sampled ancestor. Outbound propagation
/// still needs the unsampled context.
pub(crate) fn current_trace_context() -> Option<([u8; 16], [u8; 8])> {
    with_current(|cx| cx.is_sampled().then(|| (cx.trace_id(), cx.span_id()))).flatten()
}

/// Reads the current span ID from the registry directly instead of through
/// `Span::current()`, which would clone the dispatcher and take and release
/// a reference to the span on every metric call.
pub(crate) fn with_current<T>(f: impl Fn(&rolly::TraceContext) -> T) -> Option<T> {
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
                return Some(f(&fields.context));
            }
        }
        None
    })
}

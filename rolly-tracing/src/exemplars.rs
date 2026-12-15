//! Trace context for metric exemplars, read from the span the rolly layer
//! recorded. Registered with `rolly::metrics::set_trace_context_source` when
//! the layer is built.

/// Exemplars only use sampled context. An unsampled span ends the lookup:
/// never attribute its measurement to a sampled ancestor. Outbound propagation
/// still needs the unsampled context.
pub(crate) fn current_trace_context() -> Option<([u8; 16], [u8; 8])> {
    with_current(|cx, _| cx.sampled.then_some((cx.trace_id, cx.span_id))).flatten()
}

/// Reads the current span ID from the registry directly instead of through
/// `Span::current()`, which would clone the dispatcher and take and release
/// a reference to the span on every metric call.
pub(crate) fn with_current<T>(
    f: impl Fn(crate::otlp_layer::SpanContext, Option<&std::sync::Arc<str>>) -> T,
) -> Option<T> {
    use tracing::Subscriber;
    use tracing_subscriber::registry::LookupSpan;

    tracing::dispatcher::get_default(|dispatch| {
        let registry = dispatch.downcast_ref::<tracing_subscriber::Registry>()?;
        let current = registry.current_span();
        let mut span = registry.span(current.id()?)?;
        loop {
            let extensions = span.extensions();
            if let Some((cx, state)) = crate::otlp_layer::context(&extensions) {
                return Some(f(*cx, state));
            }
            if extensions
                .get::<crate::otlp_layer::MissingTraceContext>()
                .is_some()
            {
                return None;
            }
            // Only fetch a parent for a span filtered out of this layer.
            drop(extensions);
            span = span.parent()?;
        }
    })
}

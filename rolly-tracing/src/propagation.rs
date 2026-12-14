//! Synchronous hand-off at span construction, never across an await.

use rolly::TraceContext;
use std::cell::Cell;
use tracing::Span;

thread_local! {
    static PENDING: Cell<Option<TraceContext>> = const { Cell::new(None) };
}

/// Create one request root under a trusted remote parent, before sampling.
/// The first root seen by the layer in `make_span` consumes the context; keep
/// the closure to a single span constructor. With no active span, ordinary
/// contextual syntax works. Use `parent: None` to start a request even when
/// middleware has entered a span; otherwise that local parent wins.
///
/// This does not enter the span. For async handlers use `Instrument::instrument`
/// on the future rather than holding an entered guard across an await.
///
/// ```
/// # let headers = std::collections::HashMap::<String,String>::new();
/// use rolly_tracing::{TraceContext, with_remote_parent};
/// let parent = headers.get("traceparent").and_then(|p|
///     TraceContext::extract(p, headers.get("tracestate").map(String::as_str)));
/// let server = with_remote_parent(parent, || tracing::info_span!(parent: None, "request"));
/// ```
pub fn with_remote_parent(parent: Option<TraceContext>, make_span: impl FnOnce() -> Span) -> Span {
    struct Restore(Option<TraceContext>);
    impl Drop for Restore {
        fn drop(&mut self) {
            PENDING.set(self.0.take());
        }
    }
    // Restore even if a nested constructor panics or its callsite is disabled.
    let _reset = Restore(PENDING.replace(parent));
    make_span()
}

pub(crate) fn take_parent() -> Option<TraceContext> {
    PENDING.take()
}

/// Active Rolly context for outbound propagation, including unsampled spans.
/// Returns `None` outside an instrumented span. Uses the tracing-subscriber
/// registry and falls back through spans filtered out of the Rolly layer.
pub fn current_trace_context() -> Option<TraceContext> {
    crate::exemplars::with_current(Clone::clone)
}

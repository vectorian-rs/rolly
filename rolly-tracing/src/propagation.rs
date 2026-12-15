//! Synchronous hand-off at span construction, never across an await.

use rolly::TraceContext;
use std::cell::Cell;
use tracing::Span;

thread_local! {
    static PENDING: Cell<Option<TraceContext>> = const { Cell::new(None) };
}

/// Create one request root under a trusted remote parent, before sampling.
/// The first root seen by the Rolly layer in `make_span` consumes the context.
/// Keep the closure to a single span constructor: a disabled or Rolly-filtered
/// span does not consume it, but another root in the same closure can.
/// A contextual span is a root if it has no local ancestor visible to Rolly.
/// Use `parent: None` to start a request regardless of ambient middleware;
/// an explicitly parented child never consumes the remote parent.
/// Nested calls use their own parent (including `None`) and restore the outer
/// handoff when they return or unwind.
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

#[inline]
pub(crate) fn take_parent() -> Option<TraceContext> {
    PENDING.take()
}

/// Active Rolly context for outbound propagation, including unsampled spans.
/// Returns `None` outside an instrumented span. Uses the tracing-subscriber
/// registry and falls back through spans filtered out of the Rolly layer.
pub fn current_trace_context() -> Option<TraceContext> {
    crate::exemplars::with_current(|cx, state| {
        rolly::__private::local_context(cx.trace_id, cx.span_id, cx.sampled, state.cloned())
    })
}

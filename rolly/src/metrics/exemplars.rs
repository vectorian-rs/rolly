//! Trace context capture for metric exemplars.
//!
//! The metrics code does not know where trace context lives. An
//! instrumentation crate, such as `rolly-tracing`, registers a
//! [`TraceContextSource`] that reads it from the code running now.

use std::sync::OnceLock;

use super::snapshot::{Exemplar, ExemplarValue};

/// Returns the trace ID and span ID of the code running now, or `None` when
/// there is no trace context or its trace is not sampled, so an exemplar
/// would link to a trace that is never exported.
pub type TraceContextSource = fn() -> Option<([u8; 16], [u8; 8])>;

static SOURCE: OnceLock<TraceContextSource> = OnceLock::new();

/// Tell metric exemplars how to find the current trace context.
///
/// The first source set is kept for the life of the process; returns whether
/// `source` was set. `rolly-tracing` sets one when it builds its layer, so
/// applications using it do not call this. Until a source is set, registries
/// created with exemplars capture none.
pub fn set_trace_context_source(source: TraceContextSource) -> bool {
    SOURCE.set(source).is_ok()
}

/// Capture an exemplar from the current trace context if enabled and available.
/// Skips all-zero trace IDs (no active trace).
pub(super) fn capture_exemplar(enabled: bool, value: ExemplarValue) -> Option<Exemplar> {
    // Fast bail: one atomic load when no source is registered.
    if !enabled {
        return None;
    }
    let (trace_id, span_id) = SOURCE.get()?()?;
    if trace_id == [0u8; 16] {
        return None;
    }
    let time_unix_nano = crate::trace::id::now_nanos();
    Some(Exemplar {
        trace_id,
        span_id,
        time_unix_nano,
        value,
    })
}

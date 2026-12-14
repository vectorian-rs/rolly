//! Run in isolation: callsite interest is cached across live dispatchers.
use rolly_tracing::{build_layer, with_remote_parent, LayerConfig, TraceContext};
use std::{cell::Cell, sync::Arc};
use tracing_subscriber::layer::SubscriberExt;

#[test]
fn zero_rate_skips_verbose_fields_unless_span_events_are_requested() {
    for verbose in [false, true] {
        let calls = Cell::new(0);
        let emit = || {
            tracing::trace!(
                detail = {
                    calls.set(calls.get() + 1);
                    42
                },
                "detail"
            )
        };
        let mut config = LayerConfig::default();
        config.sampling_rate = 0.0;
        config.span_event_level = verbose.then_some(rolly::LogLevel::Trace);
        let layer = build_layer(&config, Arc::new(rolly::NullSink));
        tracing::subscriber::with_default(tracing_subscriber::registry().with(layer), || {
            emit();
            tracing::info_span!("local").in_scope(emit);
            let remote = TraceContext::extract(
                "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
                None,
            );
            with_remote_parent(remote, || tracing::info_span!("remote")).in_scope(emit);
            assert_eq!(calls.get(), if verbose { 3 } else { 0 });
            assert!(tracing::enabled!(tracing::Level::INFO));
        });
    }
}

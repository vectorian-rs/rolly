//! Spans whose trace is not exported carry only their trace context: the
//! layer must not copy their attributes. Its own test binary because it
//! counts allocations with a global allocator.

use std::sync::Arc;

use rolly::NullSink;
use rolly_tracing::{build_layer, LayerConfig};
use stats_alloc::{Region, StatsAlloc, INSTRUMENTED_SYSTEM};
use std::alloc::System;
use tracing_subscriber::layer::SubscriberExt;

#[global_allocator]
static ALLOCATOR: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;

/// Allocations for one child span with no fields and one with eight, under
/// an entered root span, after a warm-up.
fn child_span_allocations(config: &LayerConfig) -> (usize, usize) {
    let subscriber = tracing_subscriber::registry().with(build_layer(config, Arc::new(NullSink)));
    tracing::subscriber::with_default(subscriber, || {
        let root = tracing::info_span!("root");
        let _root = root.enter();
        let bare = || drop(tracing::info_span!("child"));
        let wide = || {
            drop(tracing::info_span!(
                "child",
                a = "value-a",
                b = "value-b",
                c = "value-c",
                d = 4_u64,
                e = 5_i64,
                f = true,
                g = 7.0,
                h = ?"debug"
            ))
        };
        let measure = |f: &dyn Fn()| {
            for _ in 0..8 {
                f();
            }
            let region = Region::new(ALLOCATOR);
            for _ in 0..100 {
                f();
            }
            region.change().allocations
        };
        (measure(&bare), measure(&wide))
    })
}

/// One test: the allocator counts every thread, including the test
/// harness reporting other tests.
#[test]
fn only_exported_spans_copy_their_attributes() {
    let mut sampled_out = LayerConfig::default();
    sampled_out.sampling_rate = 0.0;
    let (bare, wide) = child_span_allocations(&sampled_out);
    assert_eq!(wide, bare, "attributes of a sampled-out span were copied");

    let mut no_traces = LayerConfig::default();
    no_traces.export_traces = false;
    let (bare, wide) = child_span_allocations(&no_traces);
    assert_eq!(wide, bare, "attributes were copied without trace export");

    // The control: with export on, the eight fields are captured.
    let (bare, wide) = child_span_allocations(&LayerConfig::default());
    assert!(wide > bare, "bare {bare}, wide {wide}");
}

//! Spans whose trace is not exported carry only their trace context: the
//! layer must not copy their attributes. Its own test binary because it
//! counts allocations with a global allocator.

use std::{hint::black_box, sync::Arc};

use rolly::{NullSink, TraceContext};
use rolly_tracing::{build_layer, LayerConfig};
use stats_alloc::{Region, Stats, StatsAlloc, INSTRUMENTED_SYSTEM};
use std::alloc::System;
use tracing_subscriber::layer::SubscriberExt;

#[global_allocator]
static ALLOCATOR: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;

const CHILD_SPANS: usize = 100;

/// Allocation deltas for batches of bare and eight-field children, under an
/// entered root span, after a warm-up.
fn child_span_allocations(config: &LayerConfig) -> (Stats, Stats) {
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
            for _ in 0..CHILD_SPANS {
                f();
            }
            region.change()
        };
        (measure(&bare), measure(&wide))
    })
}

fn assert_context_only_budget(bare: Stats, wide: Stats) {
    for (fields, delta) in [("bare", bare), ("wide", wide)] {
        // SpanContext carries two IDs and a sampling decision (25 bytes on
        // current targets). Allow padding but catch larger layouts, e.g. a
        // stored parent ID or an empty Arc<str> on these stateless children.
        assert!(
            delta.allocations <= CHILD_SPANS && delta.bytes_allocated <= 32 * CHILD_SPANS,
            "{fields}: {delta:?}"
        );
        assert_eq!(delta.reallocations, 0, "{fields}: {delta:?}");
    }
}

fn header_allocations() {
    const PARENT: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
    for (state, expected) in [
        (None, None),
        (Some("a=x,a=y"), None),
        (Some("a=x,b=y"), Some("a=x,b=y")),
        (Some(" a=x, , b=y "), Some("a=x,b=y")),
    ] {
        let region = Region::new(ALLOCATOR);
        let cx = TraceContext::extract(black_box(PARENT), black_box(state)).unwrap();
        let delta = region.change();
        assert_eq!(cx.tracestate(), expected);
        assert_eq!(delta.allocations, usize::from(expected.is_some()));
        assert_eq!(delta.reallocations, 0);
        let region = Region::new(ALLOCATOR);
        black_box(&cx).inject(|k, v| {
            black_box((k, v));
        });
        let delta = region.change();
        assert_eq!((delta.allocations, delta.reallocations), (0, 0));
    }
}

// Run without libtest: even with a single test, its reporting thread can
// allocate while the measured thread is inside a Region.
fn main() {
    header_allocations();
    let mut sampled_out = LayerConfig::default();
    sampled_out.sampling_rate = 0.0;
    let (bare, wide) = child_span_allocations(&sampled_out);
    assert_context_only_budget(bare, wide);
    assert_eq!(
        wide.allocations, bare.allocations,
        "attributes of a sampled-out span were copied"
    );

    let mut no_traces = LayerConfig::default();
    no_traces.export_traces = false;
    let (bare, wide) = child_span_allocations(&no_traces);
    assert_context_only_budget(bare, wide);
    assert_eq!(
        wide.allocations, bare.allocations,
        "attributes were copied without trace export"
    );

    // The control: with export on, the eight fields are captured.
    let (bare, wide) = child_span_allocations(&LayerConfig::default());
    assert!(
        wide.allocations > bare.allocations,
        "bare {bare:?}, wide {wide:?}"
    );
}

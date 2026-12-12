//! Net live heap of real counters, measured separately from timing.
use rolly::{Counter, MetricsRegistry};
use stats_alloc::{Region, StatsAlloc, INSTRUMENTED_SYSTEM};
use std::alloc::System;

#[global_allocator]
static ALLOC: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;

fn populated(striped: bool, routes: &[String]) -> (MetricsRegistry, Counter) {
    let r = MetricsRegistry::new();
    let c = if striped {
        r.bindable_counter(
            "requests_total",
            "",
            Default::default(),
            rolly::metrics::RowStorage::Striped,
        )
    } else {
        r.counter("requests_total", "")
    };
    for route in routes {
        c.add(1, &[("route", route), ("status", "200")]);
    }
    (r, c)
}

fn main() {
    // Initialize thread-local ArcSwap reader state before measuring any one
    // counter. This measures per-instrument heap, not process RSS or TLS.
    drop(populated(true, &["init".to_string()]));
    println!("series,mode,retained_heap_bytes");
    for n in [1, 256] {
        let routes: Vec<_> = (0..n).map(|i| format!("/route/{i:03}")).collect();
        for striped in [false, true] {
            let region = Region::new(ALLOC);
            let held = populated(striped, &routes);
            let stats = region.change();
            let bytes = stats.bytes_allocated - stats.bytes_deallocated;
            std::hint::black_box(held);
            println!("{n},{},{bytes}", if striped { "stripes" } else { "mutex" });
        }
    }
}

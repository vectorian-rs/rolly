//! Separate executable so allocation instrumentation cannot affect timings.
#[path = "counter_distribution/storage.rs"]
mod storage;

use stats_alloc::{Region, StatsAlloc, INSTRUMENTED_SYSTEM};
use std::alloc::System;
use storage::{build, labels, routes, values, KINDS};

#[global_allocator]
static ALLOCATOR: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;

fn main() {
    println!("series,storage,retained_heap_bytes");
    for n in [1, 256] {
        let routes = routes(n);
        for kind in KINDS {
            let region = Region::new(ALLOCATOR);
            let store = build(kind, &routes);
            let stats = region.change();
            let live = stats.bytes_allocated - stats.bytes_deallocated;
            // Smoke-test saturation across distinct AND aliased writer stripes.
            let attrs = labels(&routes[0]);
            store.add(0, i64::MAX as u64 - 2, &attrs);
            store.add(8, 1, &attrs);
            store.add(1, 10, &attrs);
            assert_eq!(values(&store.snapshot(), &routes)[0], i64::MAX);
            store.add(8, u64::MAX, &attrs);
            assert_eq!(values(&store.snapshot(), &routes)[0], i64::MAX);
            println!("{n},{kind},{live}");
        }
    }
}

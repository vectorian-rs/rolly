//! Retained heap, including handles actually kept; not a timing harness.
#[path = "binding/fixture.rs"]
mod fixture;
use stats_alloc::{Region, StatsAlloc, INSTRUMENTED_SYSTEM};
use std::alloc::System;
#[global_allocator]
static ALLOC: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;
fn main() {
    drop(fixture::build("bs", &fixture::routes(1), false));
    println!("series,mode,handles,retained_bytes");
    for n in [1, 256] {
        let routes = fixture::routes(n);
        for mode in [
            "ordinary",
            "lookup",
            "bm",
            "ba",
            "bs",
            "select-all",
            "select-hot",
            "stripe-hot",
        ] {
            let region = Region::new(ALLOC);
            let f = fixture::build(mode, &routes, false);
            let stats = region.change();
            let bytes = stats.bytes_allocated - stats.bytes_deallocated;
            println!("{n},{mode},{},{bytes}", f.handles.len());
            std::hint::black_box((f.registry, f.counter, f.handles));
        }
    }
}

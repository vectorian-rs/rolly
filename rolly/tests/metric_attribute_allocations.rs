use rolly::MetricsRegistry;
use stats_alloc::{Region, StatsAlloc, INSTRUMENTED_SYSTEM};
use std::alloc::System;

#[global_allocator]
static ALLOCATOR: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;

#[test]
fn warmed_attribute_paths_avoid_allocations() {
    let registry = MetricsRegistry::new();
    let counter = registry.counter("count", "");
    // Keep this in the same test: the allocator counts the entire process.
    let gauge = registry.gauge("level", "");
    let histogram = registry.histogram("duration", "", &[1.0]);
    for size in [5, 16, 32] {
        let keys: Vec<_> = (0..size).map(|index| format!("k{index:02}")).collect();
        let sorted: Vec<_> = keys.iter().map(|k| (k.as_str(), "value")).collect();
        let record = || {
            counter.add(1, &sorted);
            gauge.set(1.0, &sorted);
            histogram.observe(1.0, &sorted);
        };
        record();
        let region = Region::new(ALLOCATOR);
        for _ in 0..100 {
            record();
        }
        let stats = region.change();
        assert_eq!(stats.allocations, 0, "{size} sorted attributes");
        assert_eq!(stats.reallocations, 0, "{size} sorted attributes");
    }

    for size in [4, 8, 16] {
        let keys: Vec<_> = (0..size).map(|index| format!("k{index:02}")).collect();
        let unsorted: Vec<_> = keys.iter().rev().map(|key| (key.as_str(), "new")).collect();
        let mut duplicate = unsorted.clone();
        duplicate[0] = (duplicate[size - 1].0, "old");
        counter.add(1, &unsorted);
        counter.add(1, &duplicate);

        let region = Region::new(ALLOCATOR);
        for _ in 0..100 {
            counter.add(1, &unsorted);
            counter.add(1, &duplicate);
        }
        let stats = region.change();
        assert_eq!(stats.allocations, 0, "{size} attributes");
        assert_eq!(stats.reallocations, 0, "{size} attributes");
    }
}

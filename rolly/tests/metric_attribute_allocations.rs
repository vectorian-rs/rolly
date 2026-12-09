use rolly::MetricsRegistry;
use stats_alloc::{Region, StatsAlloc, INSTRUMENTED_SYSTEM};
use std::alloc::System;

#[global_allocator]
static ALLOCATOR: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;

#[test]
fn existing_small_series_need_no_heap_for_unsorted_or_duplicate_keys() {
    let registry = MetricsRegistry::new();
    let counter = registry.counter("count", "");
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

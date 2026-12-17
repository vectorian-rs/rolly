use crate::metrics::snapshot::MetricSnapshot;
use crate::metrics::MetricsRegistry;

#[test]
fn cardinality_limit_drops_excess() {
    let registry = MetricsRegistry::new();
    let c = registry.counter_with_max_cardinality("limited", "test", 3);
    c.add(1, &[("k", "a")]);
    c.add(1, &[("k", "b")]);
    c.add(1, &[("k", "c")]);
    c.add(1, &[("k", "d")]); // should be dropped

    let snapshots = registry.collect();
    match &snapshots[0] {
        MetricSnapshot::Counter { data_points, .. } => {
            assert_eq!(data_points.len(), 3);
        }
        _ => panic!("expected Counter"),
    }
}

#[test]
fn concurrent_overflow_preserves_existing_series() {
    let registry = MetricsRegistry::new();
    let counter = registry.counter_with_max_cardinality("limited", "test", 1);
    counter.add(1, &[]);
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                counter.add(100, &[("k", "excess")]);
                counter.add(1, &[]);
            });
        }
    });
    let snapshots = registry.collect();
    let MetricSnapshot::Counter { data_points, .. } = &snapshots[0] else {
        panic!("expected Counter");
    };
    assert_eq!(data_points.len(), 1);
    assert_eq!(data_points[0].1, 9);
}

#[test]
fn cardinality_limit_allows_existing_keys() {
    let registry = MetricsRegistry::new();
    let c = registry.counter_with_max_cardinality("limited2", "test", 2);
    c.add(1, &[("k", "a")]);
    c.add(1, &[("k", "b")]);
    // At limit now — new keys dropped, but existing keys still accumulate
    c.add(1, &[("k", "c")]); // dropped
    c.add(5, &[("k", "a")]); // existing key — should work
    c.add(3, &[("k", "b")]); // existing key — should work

    let snapshots = registry.collect();
    match &snapshots[0] {
        MetricSnapshot::Counter { data_points, .. } => {
            assert_eq!(data_points.len(), 2);
            let total: i64 = data_points.iter().map(|(_, v, _)| v).sum();
            assert_eq!(total, 10); // 1+5 + 1+3
        }
        _ => panic!("expected Counter"),
    }
}

#[test]
fn per_metric_overrides_global() {
    let registry = MetricsRegistry::with_max_cardinality(100);
    let c = registry.counter_with_max_cardinality("override", "test", 2);
    c.add(1, &[("k", "a")]);
    c.add(1, &[("k", "b")]);
    c.add(1, &[("k", "c")]); // dropped — per-metric limit is 2

    let snapshots = registry.collect();
    match &snapshots[0] {
        MetricSnapshot::Counter { data_points, .. } => {
            assert_eq!(data_points.len(), 2);
        }
        _ => panic!("expected Counter"),
    }
}

#[test]
fn default_cardinality_is_2000() {
    let registry = MetricsRegistry::new();
    let c = registry.counter("big", "test");
    for i in 0..2000 {
        c.add(1, &[("k", &i.to_string())]);
    }

    let snapshots = registry.collect();
    match &snapshots[0] {
        MetricSnapshot::Counter { data_points, .. } => {
            assert_eq!(data_points.len(), 2000);
        }
        _ => panic!("expected Counter"),
    }
}

#[test]
fn gauge_cardinality_limit() {
    let registry = MetricsRegistry::new();
    let g = registry.gauge_with_max_cardinality("g_limited", "test", 2);
    g.set(1.0, &[("k", "a")]);
    g.set(2.0, &[("k", "b")]);
    g.set(3.0, &[("k", "c")]); // dropped

    let snapshots = registry.collect();
    match &snapshots[0] {
        MetricSnapshot::Gauge { data_points, .. } => {
            assert_eq!(data_points.len(), 2);
        }
        _ => panic!("expected Gauge"),
    }
}

#[test]
fn histogram_cardinality_limit() {
    let registry = MetricsRegistry::new();
    let h = registry.histogram_with_max_cardinality("h_limited", "test", &[10.0], 2);
    h.observe(1.0, &[("k", "a")]);
    h.observe(2.0, &[("k", "b")]);
    h.observe(3.0, &[("k", "c")]); // dropped

    let snapshots = registry.collect();
    match &snapshots[0] {
        MetricSnapshot::Histogram { data_points, .. } => {
            assert_eq!(data_points.len(), 2);
        }
        _ => panic!("expected Histogram"),
    }
}

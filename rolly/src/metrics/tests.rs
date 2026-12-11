use super::snapshot::{Attrs, Exemplar, ExemplarValue, MetricSnapshot};
use super::*;

#[test]
fn options_set_units_and_cardinality_for_all_instruments() {
    let registry = MetricsRegistry::with_max_cardinality(2);
    let options = InstrumentOptions::default()
        .with_unit("s")
        .with_max_cardinality(1);
    let counter = registry.counter_with_options("counter", "", options);
    let gauge = registry.gauge_with_options("gauge", "", options);
    let histogram = registry.histogram_with_options("histogram", "", &[1.0], options);
    let existing = [("route", "/existing")];
    counter.add(1, &existing);
    gauge.set(1.0, &existing);
    histogram.observe(0.5, &existing);

    // Re-registration must not replace either option or reset the series.
    let changed = options.with_unit("ms").with_max_cardinality(3);
    let counter = registry.counter_with_options("counter", "", changed);
    let gauge = registry.gauge_with_options("gauge", "", changed);
    let histogram = registry.histogram_with_options("histogram", "", &[1.0], changed);
    let excess = [("route", "/new")];
    counter.add(100, &excess);
    gauge.set(100.0, &excess);
    histogram.observe(100.0, &excess);
    counter.add(2, &existing);
    gauge.set(3.0, &existing);
    histogram.observe(0.5, &existing);

    // Supplying only a unit must keep the registry's cardinality limit.
    let inherited = registry.counter_with_options(
        "inherited_limit",
        "",
        InstrumentOptions::default().with_unit("{request}"),
    );
    for route in ["/first", "/second", "/excess"] {
        inherited.add(1, &[("route", route)]);
    }

    let snapshots = registry.collect();
    assert_eq!(snapshots.len(), 4);
    for snapshot in snapshots {
        match snapshot {
            MetricSnapshot::Counter {
                name,
                unit,
                data_points,
                ..
            } if name == "inherited_limit" => {
                assert_eq!(unit, "{request}");
                assert_eq!(data_points.len(), 2);
            }
            MetricSnapshot::Counter {
                unit, data_points, ..
            } => {
                assert_eq!(unit, "s");
                assert_eq!(data_points.len(), 1);
                assert_eq!(data_points[0].1, 3);
            }
            MetricSnapshot::Gauge {
                unit, data_points, ..
            } => {
                assert_eq!(unit, "s");
                assert_eq!(data_points.len(), 1);
                assert_eq!(data_points[0].1, 3.0);
            }
            MetricSnapshot::Histogram {
                unit, data_points, ..
            } => {
                assert_eq!(unit, "s");
                assert_eq!(data_points.len(), 1);
                assert_eq!(data_points[0].count, 2);
                assert_eq!(data_points[0].bucket_counts, [2, 0]);
            }
        }
    }
}

#[test]
fn counter_add_accumulates() {
    let registry = MetricsRegistry::new();
    let c = registry.counter("req_total", "Total requests");
    c.add(1, &[("method", "GET")]);
    c.add(3, &[("method", "GET")]);
    c.add(1, &[("method", "POST")]);

    let snapshots = registry.collect();
    assert_eq!(snapshots.len(), 1);
    match &snapshots[0] {
        MetricSnapshot::Counter {
            name, data_points, ..
        } => {
            assert_eq!(name, "req_total");
            assert_eq!(data_points.len(), 2);
            let get_val = data_points
                .iter()
                .find(|(a, _, _)| a[0].1 == "GET")
                .unwrap()
                .1;
            assert_eq!(get_val, 4);
            let post_val = data_points
                .iter()
                .find(|(a, _, _)| a[0].1 == "POST")
                .unwrap()
                .1;
            assert_eq!(post_val, 1);
        }
        _ => panic!("expected Counter snapshot"),
    }
}

#[test]
fn gauge_set_overwrites() {
    let registry = MetricsRegistry::new();
    let g = registry.gauge("cpu_usage", "CPU usage");
    g.set(50.0, &[("core", "0")]);
    g.set(75.5, &[("core", "0")]);

    let snapshots = registry.collect();
    assert_eq!(snapshots.len(), 1);
    match &snapshots[0] {
        MetricSnapshot::Gauge {
            name, data_points, ..
        } => {
            assert_eq!(name, "cpu_usage");
            assert_eq!(data_points.len(), 1);
            assert!((data_points[0].1 - 75.5).abs() < f64::EPSILON);
        }
        _ => panic!("expected Gauge snapshot"),
    }
}

#[test]
fn counter_no_attrs() {
    let registry = MetricsRegistry::new();
    let c = registry.counter("simple", "simple counter");
    c.add(10, &[]);

    let snapshots = registry.collect();
    assert_eq!(snapshots.len(), 1);
    match &snapshots[0] {
        MetricSnapshot::Counter { data_points, .. } => {
            assert_eq!(data_points.len(), 1);
            assert_eq!(data_points[0].1, 10);
            assert!(data_points[0].0.is_empty());
        }
        _ => panic!("expected Counter"),
    }
}

#[test]
fn empty_registry_collects_nothing() {
    let registry = MetricsRegistry::new();
    let _ = registry.counter("unused", "never incremented");
    assert!(registry.collect().is_empty());
}

#[test]
fn counter_clone_shares_state() {
    let registry = MetricsRegistry::new();
    let c1 = registry.counter("shared", "shared counter");
    let c2 = c1.clone();
    c1.add(5, &[]);
    c2.add(3, &[]);

    let snapshots = registry.collect();
    match &snapshots[0] {
        MetricSnapshot::Counter { data_points, .. } => {
            assert_eq!(data_points[0].1, 8);
        }
        _ => panic!("expected Counter"),
    }
}

#[test]
fn attrs_order_does_not_matter() {
    let registry = MetricsRegistry::new();
    let c = registry.counter("order_test", "test");
    c.add(1, &[("a", "1"), ("b", "2")]);
    c.add(1, &[("b", "2"), ("a", "1")]);

    let snapshots = registry.collect();
    match &snapshots[0] {
        MetricSnapshot::Counter { data_points, .. } => {
            assert_eq!(data_points.len(), 1);
            assert_eq!(data_points[0].1, 2);
        }
        _ => panic!("expected Counter"),
    }
}

#[test]
fn histogram_observe_accumulates() {
    let registry = MetricsRegistry::new();
    let h = registry.histogram("latency", "request latency", &[10.0, 50.0, 100.0]);
    h.observe(5.0, &[("method", "GET")]);
    h.observe(25.0, &[("method", "GET")]);
    h.observe(75.0, &[("method", "GET")]);
    h.observe(200.0, &[("method", "GET")]);

    let snapshots = registry.collect();
    assert_eq!(snapshots.len(), 1);
    match &snapshots[0] {
        MetricSnapshot::Histogram {
            name,
            boundaries,
            data_points,
            ..
        } => {
            assert_eq!(name, "latency");
            assert_eq!(boundaries, &[10.0, 50.0, 100.0]);
            assert_eq!(data_points.len(), 1);
            let dp = &data_points[0];
            // 4 buckets: [0,10), [10,50), [50,100), [100,+inf)
            assert_eq!(dp.bucket_counts, vec![1, 1, 1, 1]);
            assert_eq!(dp.count, 4);
            assert!((dp.sum - 305.0).abs() < f64::EPSILON);
            assert!((dp.min - 5.0).abs() < f64::EPSILON);
            assert!((dp.max - 200.0).abs() < f64::EPSILON);
        }
        _ => panic!("expected Histogram snapshot"),
    }
}

#[test]
fn histogram_boundary_placement() {
    let registry = MetricsRegistry::new();
    let h = registry.histogram("bp", "test", &[10.0, 20.0]);
    // OTel inclusive upper bound: value exactly on boundary stays in lower bucket
    h.observe(10.0, &[]); // bucket (-inf,10] = 1
    h.observe(20.0, &[]); // bucket (10,20] = 1
    h.observe(0.0, &[]); // bucket (-inf,10] = 2

    let snapshots = registry.collect();
    match &snapshots[0] {
        MetricSnapshot::Histogram { data_points, .. } => {
            let dp = &data_points[0];
            // (-inf,10] = 2 (0.0, 10.0), (10,20] = 1 (20.0), (20,+inf) = 0
            assert_eq!(dp.bucket_counts, vec![2, 1, 0]);
        }
        _ => panic!("expected Histogram"),
    }
}

#[test]
fn histogram_multiple_attr_sets() {
    let registry = MetricsRegistry::new();
    let h = registry.histogram("multi", "test", &[50.0]);
    h.observe(10.0, &[("method", "GET")]);
    h.observe(60.0, &[("method", "POST")]);

    let snapshots = registry.collect();
    match &snapshots[0] {
        MetricSnapshot::Histogram { data_points, .. } => {
            assert_eq!(data_points.len(), 2);
        }
        _ => panic!("expected Histogram"),
    }
}

#[test]
fn histogram_clone_shares_state() {
    let registry = MetricsRegistry::new();
    let h1 = registry.histogram("shared_h", "test", &[10.0]);
    let h2 = h1.clone();
    h1.observe(5.0, &[]);
    h2.observe(15.0, &[]);

    let snapshots = registry.collect();
    match &snapshots[0] {
        MetricSnapshot::Histogram { data_points, .. } => {
            let dp = &data_points[0];
            assert_eq!(dp.count, 2);
        }
        _ => panic!("expected Histogram"),
    }
}

#[test]
fn histogram_empty_not_collected() {
    let registry = MetricsRegistry::new();
    let _ = registry.histogram("unused_h", "test", &[10.0]);
    assert!(registry.collect().is_empty());
}

#[test]
fn histogram_no_attrs() {
    let registry = MetricsRegistry::new();
    let h = registry.histogram("no_attrs_h", "test", &[5.0]);
    h.observe(1.0, &[]);

    let snapshots = registry.collect();
    match &snapshots[0] {
        MetricSnapshot::Histogram { data_points, .. } => {
            assert_eq!(data_points.len(), 1);
            assert!(data_points[0].attrs.is_empty());
        }
        _ => panic!("expected Histogram"),
    }
}

#[test]
fn counter_no_exemplar_without_span() {
    // Without exemplars enabled, no exemplar is captured.
    let registry = MetricsRegistry::new();
    let c = registry.counter("no_span", "test");
    c.add(1, &[]);

    let snapshots = registry.collect();
    match &snapshots[0] {
        MetricSnapshot::Counter { data_points, .. } => {
            assert!(data_points[0].2.is_none());
        }
        _ => panic!("expected Counter"),
    }
}

#[test]
fn exemplar_resets_on_collect() {
    // Manually insert an exemplar and verify it's consumed on collect.
    let registry = MetricsRegistry::new();
    let c = registry.counter("reset_test", "test");
    c.add(1, &[]);

    // Inject a fake exemplar directly.
    c.seed_test_exemplar(Exemplar {
        trace_id: [0xAA; 16],
        span_id: [0xBB; 8],
        time_unix_nano: 123_456,
        value: ExemplarValue::Int(1),
    });

    // First collect should yield the exemplar.
    let snap1 = registry.collect();
    match &snap1[0] {
        MetricSnapshot::Counter { data_points, .. } => {
            assert!(data_points[0].2.is_some());
        }
        _ => panic!("expected Counter"),
    }

    // Second collect should have None (reset by .take()).
    let snap2 = registry.collect();
    match &snap2[0] {
        MetricSnapshot::Counter { data_points, .. } => {
            assert!(data_points[0].2.is_none());
        }
        _ => panic!("expected Counter"),
    }
}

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

// --- Histogram bucket selection ---

#[test]
fn bucket_index_uses_inclusive_upper_bounds() {
    use super::instruments::bucket_index;

    assert_eq!(bucket_index(&[1.0, 5.0], 5.0), 1, "exact upper bound");
    assert_eq!(bucket_index(&[1.0, 5.0], 1.0), 0, "exact first bound");
    assert_eq!(bucket_index(&[1.0, 5.0], 0.5), 0, "below the first bound");
    assert_eq!(bucket_index(&[1.0, 5.0], 3.0), 1, "between bounds");
    assert_eq!(bucket_index(&[1.0, 5.0], 5.5), 2, "above the last bound");
    assert_eq!(bucket_index(&[], 42.0), 0, "no bounds");
}

// --- Attribute sets with colliding hashes stay distinct ---

const COLLIDING_A: &[(&str, &str)] = &[("a", "d"), ("e", "e")];
const COLLIDING_B: &[(&str, &str)] = &[("a", "e"), ("e", "d")];
/// `COLLIDING_A` reordered; must coalesce with it.
const COLLIDING_A_REORDERED: &[(&str, &str)] = &[("e", "e"), ("a", "d")];

#[test]
fn colliding_attribute_sets_share_a_hash() {
    use super::attributes::attrs_hash_unordered;
    assert_eq!(
        attrs_hash_unordered(COLLIDING_A),
        attrs_hash_unordered(COLLIDING_B)
    );
}

/// Sorted attrs → value, so assertions don't depend on snapshot order.
fn points_by_attrs<V: Copy>(
    points: &[(Attrs, V, Option<Exemplar>)],
) -> Vec<(Vec<(String, String)>, V)> {
    let mut out: Vec<_> = points.iter().map(|(a, v, _)| ((**a).clone(), *v)).collect();
    out.sort_by(|x, y| x.0.cmp(&y.0));
    out
}

fn owned(attrs: &[(&str, &str)]) -> Vec<(String, String)> {
    let mut v: Vec<_> = attrs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    v.sort();
    v
}

#[test]
fn counter_keeps_colliding_series_separate() {
    let registry = MetricsRegistry::new();
    let c = registry.counter("collide_counter", "test");
    c.add(1, COLLIDING_A);
    c.add(10, COLLIDING_B);
    c.add(2, COLLIDING_A_REORDERED);
    c.add(20, COLLIDING_B);

    match &registry.collect()[0] {
        MetricSnapshot::Counter { data_points, .. } => assert_eq!(
            points_by_attrs(data_points),
            vec![(owned(COLLIDING_A), 3), (owned(COLLIDING_B), 30)]
        ),
        _ => panic!("expected Counter"),
    }
}

#[test]
fn gauge_keeps_colliding_series_separate() {
    let registry = MetricsRegistry::new();
    let g = registry.gauge("collide_gauge", "test");
    g.set(1.0, COLLIDING_A);
    g.set(10.0, COLLIDING_B);
    g.set(2.0, COLLIDING_A_REORDERED);
    g.set(20.0, COLLIDING_B);

    match &registry.collect()[0] {
        MetricSnapshot::Gauge { data_points, .. } => assert_eq!(
            points_by_attrs(data_points),
            vec![(owned(COLLIDING_A), 2.0), (owned(COLLIDING_B), 20.0)]
        ),
        _ => panic!("expected Gauge"),
    }
}

#[test]
fn histogram_keeps_colliding_series_separate() {
    let registry = MetricsRegistry::new();
    let h = registry.histogram("collide_histogram", "test", &[5.0]);
    h.observe(1.0, COLLIDING_A);
    h.observe(10.0, COLLIDING_B);
    h.observe(2.0, COLLIDING_A_REORDERED);

    match &registry.collect()[0] {
        MetricSnapshot::Histogram { data_points, .. } => {
            let mut points: Vec<_> = data_points
                .iter()
                .map(|dp| {
                    (
                        (*dp.attrs).clone(),
                        dp.count,
                        dp.sum,
                        dp.bucket_counts.clone(),
                    )
                })
                .collect();
            points.sort_by(|x, y| x.0.cmp(&y.0));
            assert_eq!(
                points,
                vec![
                    (owned(COLLIDING_A), 2, 3.0, vec![2, 0]),
                    (owned(COLLIDING_B), 1, 10.0, vec![0, 1]),
                ]
            );
        }
        _ => panic!("expected Histogram"),
    }
}

#[test]
fn colliding_series_count_against_cardinality_limit() {
    let registry = MetricsRegistry::new();
    let c = registry.counter_with_max_cardinality("collide_limited", "test", 1);
    c.add(1, COLLIDING_A);
    c.add(1, COLLIDING_B); // distinct series over the limit: dropped
    c.add(4, COLLIDING_A); // existing series still updates at the limit

    match &registry.collect()[0] {
        MetricSnapshot::Counter { data_points, .. } => {
            assert_eq!(points_by_attrs(data_points), vec![(owned(COLLIDING_A), 5)])
        }
        _ => panic!("expected Counter"),
    }
}

#[test]
fn colliding_series_updates_at_cardinality_limit() {
    let registry = MetricsRegistry::new();
    let c = registry.counter_with_max_cardinality("collide_at_limit", "test", 2);
    c.add(1, COLLIDING_A);
    c.add(1, COLLIDING_B); // fills the limit via the collision list
    c.add(1, &[("k", "new")]); // new series over the limit: dropped
    c.add(5, COLLIDING_B); // collided series still updates at the limit

    match &registry.collect()[0] {
        MetricSnapshot::Counter { data_points, .. } => assert_eq!(
            points_by_attrs(data_points),
            vec![(owned(COLLIDING_A), 1), (owned(COLLIDING_B), 6)]
        ),
        _ => panic!("expected Counter"),
    }
}

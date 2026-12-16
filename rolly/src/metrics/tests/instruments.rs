use crate::metrics::snapshot::MetricSnapshot;
use crate::metrics::MetricsRegistry;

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
fn bucket_index_uses_inclusive_upper_bounds() {
    use crate::metrics::instruments::bucket_index;

    assert_eq!(bucket_index(&[1.0, 5.0], 5.0), 1, "exact upper bound");
    assert_eq!(bucket_index(&[1.0, 5.0], 1.0), 0, "exact first bound");
    assert_eq!(bucket_index(&[1.0, 5.0], 0.5), 0, "below the first bound");
    assert_eq!(bucket_index(&[1.0, 5.0], 3.0), 1, "between bounds");
    assert_eq!(bucket_index(&[1.0, 5.0], 5.5), 2, "above the last bound");
    assert_eq!(bucket_index(&[], 42.0), 0, "no bounds");
}

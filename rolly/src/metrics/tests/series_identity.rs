use crate::metrics::snapshot::{Attrs, Exemplar, MetricSnapshot};
use crate::metrics::MetricsRegistry;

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

const COLLIDING_A: &[(&str, &str)] = &[("a", "d"), ("e", "e")];
const COLLIDING_B: &[(&str, &str)] = &[("a", "e"), ("e", "d")];
/// `COLLIDING_A` reordered; must coalesce with it.
const COLLIDING_A_REORDERED: &[(&str, &str)] = &[("e", "e"), ("a", "d")];

#[test]
fn colliding_attribute_sets_share_a_hash() {
    use crate::metrics::attributes::attrs_hash_unordered;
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

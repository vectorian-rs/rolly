use crate::metrics::snapshot::MetricSnapshot;
use crate::metrics::{InstrumentOptions, MetricsRegistry};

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
fn registration_warnings_are_scoped_to_the_instrument() {
    let registry = MetricsRegistry::new();
    let a = registry.counter("a", "original");
    let b = registry.counter("b", "original");
    registry.counter("a", "conflict");
    registry.counter("b", "original"); // matching metadata must not consume the warning
    assert!(!a.meta().first_mismatch(), "a already reported a mismatch");
    assert!(
        b.meta().first_mismatch(),
        "b's first mismatch must still be reportable"
    );
}

#[test]
fn empty_registry_collects_nothing() {
    let registry = MetricsRegistry::new();
    let _ = registry.counter("unused", "never incremented");
    assert!(registry.collect().is_empty());
}

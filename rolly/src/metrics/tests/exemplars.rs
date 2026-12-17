use crate::metrics::snapshot::{Exemplar, ExemplarValue, MetricSnapshot};
use crate::metrics::MetricsRegistry;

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

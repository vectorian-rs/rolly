#![cfg(feature = "experimental-striped-counter")]

use opentelemetry_proto::tonic::{
    collector::metrics::v1::ExportMetricsServiceRequest,
    metrics::v1::{
        metric::Data, number_data_point::Value, AggregationTemporality, NumberDataPoint,
    },
};
use prost::Message;
use rolly::{collect_and_encode_registry, InstrumentOptions, MetricsExportConfig, MetricsRegistry};
use std::sync::Barrier;
use std::thread;

#[path = "striped_counter/binding.rs"]
mod binding;

fn points(registry: &MetricsRegistry) -> Vec<NumberDataPoint> {
    let Some(bytes) = collect_and_encode_registry(registry, &MetricsExportConfig::new("test"))
    else {
        return vec![];
    };
    let msg = ExportMetricsServiceRequest::decode(bytes.as_slice()).unwrap();
    let mut metrics = msg
        .resource_metrics
        .into_iter()
        .next()
        .unwrap()
        .scope_metrics
        .remove(0)
        .metrics;
    assert_eq!(metrics.len(), 1);
    let metric = metrics.pop().unwrap();
    assert_eq!(metric.name, "requests_total");
    let Some(Data::Sum(sum)) = metric.data else {
        panic!("expected Sum")
    };
    assert!(sum.is_monotonic);
    assert_eq!(
        sum.aggregation_temporality,
        AggregationTemporality::Cumulative as i32
    );
    sum.data_points
}
fn count(p: &NumberDataPoint) -> i64 {
    match p.value {
        Some(Value::AsInt(v)) => v,
        _ => panic!("missing int value"),
    }
}

const A: &[(&str, &str)] = &[("a", "d"), ("e", "e")];
const B: &[(&str, &str)] = &[("a", "e"), ("e", "d")]; // same full attribute hash

#[test]
fn first_registration_collision_limit_and_saturation() {
    let registry = MetricsRegistry::new();
    let opt = InstrumentOptions::default().with_max_cardinality(2);
    let c = registry.bindable_counter(
        "requests_total",
        "",
        opt,
        rolly::metrics::RowStorage::Striped,
    );
    assert!(points(&registry).is_empty());
    c.add(1, A);
    registry.counter("requests_total", "").add(10, B);
    c.add(2, &[("e", "e"), ("a", "ignored"), ("a", "d")]);
    c.add(u64::MAX, &[("new", "route")]); // over shared limit
    let mut counts: Vec<_> = points(&registry).iter().map(count).collect();
    counts.sort();
    assert_eq!(counts, [3, 10]);
    c.add(i64::MAX as u64 - 4, A);
    thread::scope(|s| {
        s.spawn(|| c.add(40, A));
    });
    c.add(u64::MAX, B);
    assert!(points(&registry).iter().all(|p| count(p) == i64::MAX));
}

#[test]
fn racing_admission_respects_one_instrument_limit() {
    let registry = MetricsRegistry::new();
    let c = registry.bindable_counter(
        "requests_total",
        "",
        InstrumentOptions::default().with_max_cardinality(4),
        rolly::metrics::RowStorage::Striped,
    );
    let start = Barrier::new(16);
    thread::scope(|s| {
        for id in 0..16 {
            let (c, b) = (&c, &start);
            s.spawn(move || {
                let v = id.to_string();
                b.wait();
                for _ in 0..200 {
                    c.add(1, &[("id", &v)]);
                }
            });
        }
    });
    let p = points(&registry);
    assert_eq!(p.len(), 4);
    assert!(p.iter().all(|p| count(p) == 200));
}

#[test]
fn concurrent_snapshots_and_writer_exit_preserve_one_series() {
    let registry = MetricsRegistry::new();
    let c = registry.bindable_counter(
        "requests_total",
        "",
        Default::default(),
        rolly::metrics::RowStorage::Striped,
    );
    // More writers than cells; repeat with fresh OS threads/stripe hints.
    const N: usize = 17;
    let mut last = 0;
    for wave in 1..=2 {
        let start = Barrier::new(N + 1);
        thread::scope(|s| {
            let writers: Vec<_> = (0..N)
                .map(|_| {
                    s.spawn(|| {
                        start.wait();
                        for _ in 0..8000 {
                            c.add(1, A);
                        }
                    })
                })
                .collect();
            start.wait();
            while writers.iter().any(|w| !w.is_finished()) {
                let p = points(&registry);
                if let [point] = p.as_slice() {
                    let n = count(point);
                    assert!(n >= last);
                    last = n;
                } else {
                    assert!(p.is_empty() && last == 0);
                }
            }
        });
        let p = points(&registry);
        assert_eq!(p.len(), 1);
        last = count(&p[0]);
        assert_eq!(last, wave * N as i64 * 8000);
    }
}

#[test]
fn sampled_update_is_reported_once_and_total_is_not_reset() {
    use std::cell::Cell;
    thread_local! { static ACTIVE: Cell<bool> = const { Cell::new(false) }; }
    assert!(rolly::metrics::set_trace_context_source(
        || ACTIVE.with(|a| a.get().then_some(([7; 16], [8; 8])))
    ));
    ACTIVE.with(|a| a.set(true));
    let registry = MetricsRegistry::with_exemplars();
    let c = registry.bindable_counter(
        "requests_total",
        "",
        Default::default(),
        rolly::metrics::RowStorage::Striped,
    );
    for delta in [3, 5] {
        c.add(delta, A);
    }
    let p = points(&registry);
    assert_eq!(count(&p[0]), 8);
    let [e] = &p[0].exemplars[..] else {
        panic!("expected latest exemplar only")
    };
    assert_eq!(e.trace_id, [7; 16]);
    assert_eq!(e.span_id, [8; 8]);
    assert_eq!(
        e.value,
        Some(opentelemetry_proto::tonic::metrics::v1::exemplar::Value::AsInt(5))
    );
    let next = points(&registry);
    assert!(next[0].exemplars.is_empty());
    assert_eq!(count(&next[0]), 8);
    for storage in binding::MODES {
        let r = MetricsRegistry::with_exemplars();
        let c = r.bindable_counter("requests_total", "", Default::default(), storage);
        // Bind in sampled context, then move the handle to an unsampled worker.
        let h = c.bind(A).unwrap();
        thread::scope(|s| {
            s.spawn(|| h.add(2));
        });
        let p = points(&r);
        assert!(p[0].exemplars.is_empty());
        h.add(3);
        let p = points(&r);
        assert_eq!(count(&p[0]), 5);
        assert_eq!(p[0].exemplars.len(), 1);
        assert_eq!(
            p[0].exemplars[0].value,
            Some(opentelemetry_proto::tonic::metrics::v1::exemplar::Value::AsInt(3))
        );
        assert!(points(&r)[0].exemplars.is_empty());
    }
}

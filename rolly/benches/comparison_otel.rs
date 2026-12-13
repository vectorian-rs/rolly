//! One writer recording fixed attributes, Rolly vs OpenTelemetry SDK 0.31.
//! No collection or export. Only *_cold includes setup and teardown.
//!
//! Run: `cargo bench --locked -p rolly --features _bench --bench comparison_otel`

use std::hint::black_box;

use criterion::{criterion_group, criterion_main, Criterion};
use opentelemetry::{metrics::Meter, metrics::MeterProvider as _, KeyValue};
use opentelemetry_sdk::metrics::{ManualReader, SdkMeterProvider};
use rolly::MetricsRegistry;

type Label = (&'static str, &'static str);

// Each width extends the previous workload. Keep the historical prefixes;
// the final key crosses Rolly's 16-entry stack normalization threshold.
const LABELS: [Label; 17] = [
    ("method", "GET"),
    ("status", "200"),
    ("region", "us-east-1"),
    ("host", "api.example.com"),
    ("path", "/api/v1/users"),
    ("service", "user-service"),
    ("version", "1.4.2"),
    ("environment", "production"),
    ("cluster", "main-cluster"),
    ("availability_zone", "us-east-1a"),
    ("namespace", "default"),
    ("deployment", "user-service-v1"),
    ("pod_name", "user-service-v1-7b9f4"),
    ("container_id", "a1b2c3d4e5f6"),
    ("replica", "2"),
    ("instance_type", "m5.xlarge"),
    ("node", "worker-1"),
];
const BOUNDS: [f64; 8] = [5.0, 10.0, 25.0, 50.0, 100.0, 250.0, 500.0, 1000.0];

fn otel_provider() -> SdkMeterProvider {
    SdkMeterProvider::builder()
        .with_reader(ManualReader::builder().build())
        .build()
}

fn sdk_labels(labels: &[Label]) -> Vec<KeyValue> {
    labels.iter().map(|&(k, v)| KeyValue::new(k, v)).collect()
}

// Each order gets fresh instruments. Neither sorting nor building SDK
// KeyValues belongs in the recording loop. Warm both series before timing.
fn bench_warm<R, O>(
    c: &mut Criterion,
    kind: &str,
    attrs: &[Label],
    register: impl Fn(&MetricsRegistry, &Meter) -> (R, O),
) where
    R: Fn(&[Label]),
    O: Fn(&[KeyValue]),
{
    let mut group = c.benchmark_group(format!("comparison_{kind}_{}_attrs", attrs.len()));
    let mut sorted = attrs.to_vec();
    sorted.sort_by_key(|pair| pair.0);
    assert!(sorted.windows(2).all(|pair| pair[0].0 < pair[1].0));
    assert_ne!(attrs, sorted);

    for (suffix, labels) in [("", attrs), ("_sorted", sorted.as_slice())] {
        let values = sdk_labels(labels);
        let registry = MetricsRegistry::new();
        let provider = otel_provider();
        let (rolly, sdk) = register(&registry, &provider.meter("bench"));
        rolly(labels);
        sdk(&values);
        group.bench_function(format!("rolly{suffix}"), |b| {
            b.iter(|| rolly(black_box(labels)));
        });
        group.bench_function(format!("otel_sdk{suffix}"), |b| {
            b.iter(|| sdk(black_box(values.as_slice())));
        });
    }
    group.finish();
}

fn recording(c: &mut Criterion) {
    for width in [3, 5, 8, 10, 16, 17] {
        let attrs = &LABELS[..width];
        bench_warm(c, "counter", attrs, |registry, meter| {
            let counter = registry.counter("requests", "total requests");
            let sdk = meter
                .u64_counter("requests")
                .with_description("total requests")
                .build();
            (
                move |labels| counter.add(black_box(1), labels),
                move |values| sdk.add(black_box(1), values),
            )
        });
        bench_warm(c, "gauge", attrs, |registry, meter| {
            let gauge = registry.gauge("connections", "active connections");
            let sdk = meter
                .f64_gauge("connections")
                .with_description("active connections")
                .build();
            (
                move |labels| gauge.set(black_box(42.0), labels),
                move |values| sdk.record(black_box(42.0), values),
            )
        });
        bench_warm(c, "histogram", attrs, |registry, meter| {
            let histogram =
                registry.histogram("request_duration", "HTTP request duration", &BOUNDS);
            let sdk = meter
                .f64_histogram("request_duration")
                .with_description("HTTP request duration")
                .with_boundaries(BOUNDS.to_vec())
                .build();
            (
                move |labels| histogram.observe(black_box(42.5), labels),
                move |values| sdk.record(black_box(42.5), values),
            )
        });
    }
}

// Historical cold cases time the entire lifecycle, not just series admission.
fn cold_counters(c: &mut Criterion) {
    for width in [3, 5] {
        let mut group = c.benchmark_group(format!("comparison_counter_{width}_attrs_cold"));
        let labels = &LABELS[..width];
        let values = sdk_labels(labels);
        group.bench_function("rolly", |b| {
            b.iter(|| {
                let registry = MetricsRegistry::new();
                let counter = registry.counter("requests", "total requests");
                counter.add(black_box(1), black_box(labels));
            });
        });
        group.bench_function("otel_sdk", |b| {
            b.iter(|| {
                let provider = otel_provider();
                let meter = provider.meter("bench");
                let sdk = meter
                    .u64_counter("requests")
                    .with_description("total requests")
                    .build();
                sdk.add(black_box(1), black_box(values.as_slice()));
            });
        });
        group.finish();
    }
}

criterion_group!(benches, recording, cold_counters);
criterion_main!(benches);

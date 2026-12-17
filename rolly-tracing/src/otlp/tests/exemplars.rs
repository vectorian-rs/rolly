//! Exemplars take their trace context from the span the layer recorded.

use rolly::bench::{Exemplar, MetricSnapshot};
use rolly::MetricsRegistry;

use crate::otlp::{OtlpLayer, OtlpLayerConfig};

// --- Exemplars follow the span's sampling decision ---

const EXEMPLAR_TRACE_HEX: &str = "aabbccdd11223344aabbccdd11223344";
const EXEMPLAR_TRACE_ID: [u8; 16] = [
    0xaa, 0xbb, 0xcc, 0xdd, 0x11, 0x22, 0x33, 0x44, 0xaa, 0xbb, 0xcc, 0xdd, 0x11, 0x22, 0x33, 0x44,
];

/// Record one counter increment inside `info_span!("outer") > info_span!("inner")`
/// under a rolly layer, and return the exemplar it captured.
///
/// With `skip_inner`, the rolly layer is filtered off the inner span, so it has
/// no Rolly context extension and exemplar capture falls back to the outer span.
fn exemplar_in_nested_span(
    sampling_rate: f64,
    export_traces: bool,
    skip_inner: bool,
) -> Option<Exemplar> {
    use tracing_subscriber::layer::{Layer, SubscriberExt};

    let registry = MetricsRegistry::with_exemplars();
    let counter = registry.counter("exemplar_sampling", "test");
    let layer = OtlpLayer::new(OtlpLayerConfig {
        sink: std::sync::Arc::new(rolly::NullSink),
        service_name: "test",
        service_version: "0.0.1",
        environment: "test",
        resource_attributes: &[],
        export_traces,
        export_logs: false,
        sampling_rate,
        scope_name: "rolly",
        scope_version: "test",
    })
    .with_filter(tracing_subscriber::filter::filter_fn(move |meta| {
        !(skip_inner && meta.name() == "inner")
    }));
    tracing::subscriber::with_default(tracing_subscriber::registry().with(layer), || {
        let outer = tracing::info_span!("outer", trace_id = EXEMPLAR_TRACE_HEX);
        let _outer = outer.enter();
        let inner = tracing::info_span!("inner");
        let _inner = inner.enter();
        counter.add(1, &[]);
    });

    match rolly::bench::collect_metrics(&registry).pop() {
        Some(MetricSnapshot::Counter {
            mut data_points, ..
        }) => {
            assert_eq!(data_points.len(), 1, "the metric is recorded either way");
            data_points.pop().unwrap().2
        }
        _ => panic!("expected Counter"),
    }
}

#[test]
fn unsampled_span_does_not_attach_exemplar() {
    assert!(exemplar_in_nested_span(0.0, true, false).is_none());
}

#[test]
fn sampled_span_attaches_exemplar() {
    let exemplar = exemplar_in_nested_span(1.0, true, false).expect("sampled span");
    assert_eq!(exemplar.trace_id, EXEMPLAR_TRACE_ID);
    assert_ne!(exemplar.span_id, [0u8; 8]);
}

#[test]
fn exemplar_falls_back_to_sampled_ancestor() {
    let exemplar = exemplar_in_nested_span(1.0, true, true).expect("sampled ancestor");
    assert_eq!(exemplar.trace_id, EXEMPLAR_TRACE_ID);
    assert_ne!(exemplar.span_id, [0u8; 8]);
}

#[test]
fn exemplar_ancestor_fallback_respects_sampling() {
    assert!(exemplar_in_nested_span(0.0, true, true).is_none());
}

#[test]
fn metrics_only_layer_still_attaches_exemplar() {
    // Traces are not exported, but the layer still records sampled span context.
    let exemplar = exemplar_in_nested_span(1.0, false, false).expect("metrics-only");
    assert_eq!(exemplar.trace_id, EXEMPLAR_TRACE_ID);
}

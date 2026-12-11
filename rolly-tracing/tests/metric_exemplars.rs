//! Metric exemplars take trace context from spans the rolly layer records.

use std::sync::Arc;

use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use prost::Message;

#[test]
fn app_registry_encodes_instrument_units_and_only_captures_opt_in_exemplars() {
    use opentelemetry_proto::tonic::metrics::v1::metric::Data;
    use rolly::{collect_and_encode_registry, MetricsExportConfig, MetricsRegistry, NullSink};
    use rolly_tracing::LayerConfig;
    use tracing_subscriber::layer::SubscriberExt;

    let no_exemplars = MetricsRegistry::new();
    let with_exemplars = MetricsRegistry::with_exemplars();
    let no_exemplar_counter = no_exemplars.counter_with_unit("requests", "requests", "{request}");
    let exemplar_counter = with_exemplars.counter_with_unit("requests", "requests", "{request}");
    let gauge = no_exemplars.gauge_with_unit("buffer.size", "Buffer size", "By");
    let histogram = no_exemplars.histogram_with_unit("request.time", "Request time", "s", &[0.5]);
    let layer = rolly_tracing::build_layer(&LayerConfig::default(), Arc::new(NullSink));
    tracing::subscriber::with_default(tracing_subscriber::registry().with(layer), || {
        let span = tracing::info_span!("request");
        let _entered = span.enter();
        no_exemplar_counter.add(1, &[]);
        exemplar_counter.add(2, &[]);
        gauge.set(3.0, &[]);
        histogram.observe(0.25, &[]);
    });
    let mut config = MetricsExportConfig::new("app");
    config.service_version = "test".into();
    config.environment = "test".into();
    config.scope_name = "test".into();
    config.scope_version = "test".into();
    for (registry, expected_exemplars, expected_metrics) in
        [(&no_exemplars, 0, 3), (&with_exemplars, 1, 1)]
    {
        let payload = collect_and_encode_registry(registry, &config).unwrap();
        let request = ExportMetricsServiceRequest::decode(payload.as_slice()).unwrap();
        let metrics = &request.resource_metrics[0].scope_metrics[0].metrics;
        assert_eq!(metrics.len(), expected_metrics);
        for metric in metrics {
            match metric.data.as_ref().unwrap() {
                Data::Sum(sum) => {
                    assert_eq!(metric.unit, "{request}");
                    assert_eq!(sum.data_points[0].exemplars.len(), expected_exemplars);
                }
                Data::Gauge(gauge) => {
                    assert_eq!(metric.unit, "By");
                    assert!(gauge.data_points[0].exemplars.is_empty());
                }
                Data::Histogram(histogram) => {
                    assert_eq!(metric.unit, "s");
                    assert!(histogram.data_points[0].exemplars.is_empty());
                }
                _ => panic!("unexpected metric data"),
            }
        }
    }
}

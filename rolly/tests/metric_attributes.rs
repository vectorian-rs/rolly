//! Public metric series identity and OTLP attribute values.
use opentelemetry_proto::tonic::{
    collector::metrics::v1::ExportMetricsServiceRequest,
    common::v1::any_value::Value,
    metrics::v1::{metric::Data, number_data_point},
};
use prost::Message;
use rolly::{collect_and_encode_registry, MetricsExportConfig, MetricsRegistry};

#[test]
fn empty_metric_label_is_a_present_string() {
    let registry = MetricsRegistry::new();
    registry.gauge("load", "").set(1.0, &[("zone", "")]);
    let bytes = collect_and_encode_registry(&registry, &MetricsExportConfig::new("app")).unwrap();
    let req = ExportMetricsServiceRequest::decode(bytes.as_slice()).unwrap();
    let Some(Data::Gauge(gauge)) = &req.resource_metrics[0].scope_metrics[0].metrics[0].data else {
        panic!("expected gauge")
    };
    let attr = &gauge.data_points[0].attributes[0];
    assert_eq!(attr.key, "zone");
    assert_eq!(
        attr.value.as_ref().unwrap().value,
        Some(Value::StringValue(String::new()))
    );
}

#[test]
fn duplicate_metric_keys_are_resolved_before_series_lookup_and_export() {
    let registry = MetricsRegistry::with_max_cardinality(1);
    let counter = registry.counter("requests", "");
    let gauge = registry.gauge("memory", "");
    let histogram = registry.histogram("duration", "", &[1.0]);
    let duplicate = [
        ("route", "/old"),
        ("method", "GET"),
        ("route", "/older"),
        ("route", "/new"),
    ];
    let canonical = [("method", "GET"), ("route", "/new")];
    counter.add(1, &duplicate);
    counter.add(2, &canonical);
    gauge.set(1.0, &duplicate);
    gauge.set(2.0, &canonical);
    histogram.observe(0.5, &duplicate);
    histogram.observe(0.5, &canonical);

    let bytes =
        collect_and_encode_registry(&registry, &MetricsExportConfig::new("example")).unwrap();
    let request = ExportMetricsServiceRequest::decode(bytes.as_slice()).unwrap();
    let metrics = &request.resource_metrics[0].scope_metrics[0].metrics;
    assert_eq!(metrics.len(), 3);
    for metric in metrics {
        let attrs = match metric.data.as_ref().unwrap() {
            Data::Sum(sum) => {
                assert_eq!(sum.data_points.len(), 1);
                assert_eq!(
                    sum.data_points[0].value,
                    Some(number_data_point::Value::AsInt(3))
                );
                &sum.data_points[0].attributes
            }
            Data::Gauge(gauge) => {
                assert_eq!(gauge.data_points.len(), 1);
                assert_eq!(
                    gauge.data_points[0].value,
                    Some(number_data_point::Value::AsDouble(2.0))
                );
                &gauge.data_points[0].attributes
            }
            Data::Histogram(histogram) => {
                assert_eq!(histogram.data_points.len(), 1);
                assert_eq!(histogram.data_points[0].count, 2);
                &histogram.data_points[0].attributes
            }
            other => panic!("unexpected metric data: {other:?}"),
        };
        assert_eq!(attrs.len(), 2);
        let attrs: std::collections::BTreeMap<_, _> = attrs
            .iter()
            .map(|attr| {
                (
                    attr.key.as_str(),
                    attr.value.as_ref().unwrap().value.as_ref().unwrap(),
                )
            })
            .collect();
        assert_eq!(attrs.len(), 2);
        assert_eq!(attrs["route"], &Value::StringValue("/new".into()));
        assert_eq!(attrs["method"], &Value::StringValue("GET".into()));
    }
}

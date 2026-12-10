use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::any_value::Value;
use opentelemetry_proto::tonic::common::v1::KeyValue;
use opentelemetry_proto::tonic::metrics::v1::{metric::Data, number_data_point};
use prost::Message;
use rolly::{collect_and_encode_registry, MetricsExportConfig};
use rolly::{MetricsRegistry, TelemetrySink};
use rolly_tracing::{build_layer, LayerConfig};
use tracing_subscriber::layer::SubscriberExt;

#[derive(Default)]
struct Captured {
    traces: Mutex<Vec<u8>>,
    logs: Mutex<Vec<u8>>,
}

impl TelemetrySink for Captured {
    fn send_traces(&self, data: Vec<u8>) {
        *self.traces.lock().unwrap() = data;
    }

    fn send_logs(&self, data: Vec<u8>) {
        *self.logs.lock().unwrap() = data;
    }

    fn send_metrics(&self, _: Vec<u8>) {}
}

#[test]
fn resource_identity_and_duplicate_keys_are_consistent_on_all_signals() {
    type Pairs<'a> = &'a [(&'a str, &'a str)];
    let cases: &[(Pairs<'_>, Pairs<'_>)] = &[
        (
            &[],
            &[
                ("service.name", "app"),
                ("service.version", "1"),
                ("deployment.environment.name", "configured"),
            ],
        ),
        (
            &[("deployment.environment", "legacy")],
            &[
                ("service.name", "app"),
                ("service.version", "1"),
                ("deployment.environment.name", "configured"),
                ("deployment.environment", "legacy"),
            ],
        ),
        (
            &[
                ("deployment.environment.name", "first"),
                ("deployment.environment", "legacy"),
                ("deployment.environment.name", "override"),
                ("service.name", "custom"),
                ("service.version", "2"),
                ("region", "first"),
                ("region", "second"),
            ],
            &[
                ("service.name", "custom"),
                ("service.version", "2"),
                ("deployment.environment.name", "override"),
                ("deployment.environment", "legacy"),
                ("region", "second"),
            ],
        ),
    ];
    for &(custom, expected) in cases {
        let custom: Vec<(String, String)> = custom
            .iter()
            .map(|&(key, value)| (key.into(), value.into()))
            .collect();
        let expected = expected.iter().copied().collect::<BTreeMap<_, _>>();
        let sink = Arc::new(Captured::default());
        let mut layer = LayerConfig::default();
        layer.service_name = "app".into();
        layer.service_version = "1".into();
        layer.environment = "configured".into();
        layer.resource_attributes = custom.clone();
        let subscriber = tracing_subscriber::registry().with(build_layer(&layer, sink.clone()));
        tracing::subscriber::with_default(subscriber, || {
            tracing::info_span!("request").in_scope(|| tracing::info!("finished"));
        });
        let traces =
            ExportTraceServiceRequest::decode(sink.traces.lock().unwrap().as_slice()).unwrap();
        let logs = ExportLogsServiceRequest::decode(sink.logs.lock().unwrap().as_slice()).unwrap();

        let registry = MetricsRegistry::new();
        registry.counter("requests", "").add(1, &[]);
        let mut config = MetricsExportConfig::new("app");
        config.service_version = "1".into();
        config.environment = "configured".into();
        config.resource_attributes = custom;
        let bytes = collect_and_encode_registry(&registry, &config).unwrap();
        let metrics = ExportMetricsServiceRequest::decode(bytes.as_slice()).unwrap();

        assert_eq!(
            layer.resource_identity(),
            (
                expected["service.name"],
                expected["service.version"],
                expected["deployment.environment.name"]
            )
        );
        for resource in [
            &traces.resource_spans[0].resource,
            &logs.resource_logs[0].resource,
            &metrics.resource_metrics[0].resource,
        ] {
            let resource = resource.as_ref().unwrap();
            let attrs = unique_attributes(&resource.attributes);
            assert_eq!(attrs.len(), expected.len());
            for (&key, &value) in &expected {
                assert_eq!(
                    attrs[key],
                    &Value::StringValue(value.into()),
                    "wrong value for {key}"
                );
            }
        }
    }
}

fn unique_attributes(attrs: &[KeyValue]) -> BTreeMap<&str, &Value> {
    let mut unique = BTreeMap::new();
    for attr in attrs {
        let previous = unique.insert(
            attr.key.as_str(),
            attr.value.as_ref().unwrap().value.as_ref().unwrap(),
        );
        assert!(previous.is_none(), "duplicate attribute {}", attr.key);
    }
    unique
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
        let attrs = unique_attributes(attrs);
        assert_eq!(attrs.len(), 2);
        assert_eq!(attrs["route"], &Value::StringValue("/new".into()));
        assert_eq!(attrs["method"], &Value::StringValue("GET".into()));
    }
}

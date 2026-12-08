use std::sync::{Arc, Mutex};

use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::any_value::Value;
use opentelemetry_proto::tonic::resource::v1::Resource;
use prost::Message;
use rolly::{build_layer, collect_and_encode_registry, LayerConfig, MetricsExportConfig};
use rolly::{MetricsRegistry, TelemetrySink};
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

fn assert_environment(resource: &Resource, expected: &str) {
    let mut environment = resource
        .attributes
        .iter()
        .filter(|attr| attr.key == "deployment.environment.name");
    let value = environment.next().unwrap().value.as_ref().unwrap();
    assert_eq!(value.value, Some(Value::StringValue(expected.into())));
    assert!(environment.next().is_none(), "duplicate environment key");
    assert!(!resource
        .attributes
        .iter()
        .any(|attr| attr.key == "deployment.environment"));
}

#[test]
fn deployment_environment_uses_the_same_wire_key_for_all_signals() {
    for (custom, expected) in [
        (vec![], "configured"),
        (
            vec![("deployment.environment.name".into(), "override".into())],
            "override",
        ),
    ] {
        let sink = Arc::new(Captured::default());
        let mut layer = LayerConfig::default();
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
        let mut config = MetricsExportConfig::new("example");
        config.environment = "configured".into();
        config.resource_attributes = custom;
        let bytes = collect_and_encode_registry(&registry, &config).unwrap();
        let metrics = ExportMetricsServiceRequest::decode(bytes.as_slice()).unwrap();

        for resource in [
            &traces.resource_spans[0].resource,
            &logs.resource_logs[0].resource,
            &metrics.resource_metrics[0].resource,
        ] {
            assert_environment(resource.as_ref().unwrap(), expected);
        }
    }
}

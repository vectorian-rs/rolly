//! Exemplars use the registered trace context source and nothing else.
//! Its own test binary: the source is set once per process.

use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::metrics::v1::metric::Data;
use prost::Message;
use rolly::metrics::set_trace_context_source;
use rolly::{collect_and_encode_registry, MetricsExportConfig, MetricsRegistry};

const TRACE_ID: [u8; 16] = [7; 16];
const SPAN_ID: [u8; 8] = [9; 8];

fn exemplar_trace(registry: &MetricsRegistry) -> Option<([u8; 16], [u8; 8])> {
    registry.counter("requests", "test").add(1, &[]);
    let payload = collect_and_encode_registry(registry, &MetricsExportConfig::new("app")).unwrap();
    let request = ExportMetricsServiceRequest::decode(payload.as_slice()).unwrap();
    let metric = &request.resource_metrics[0].scope_metrics[0].metrics[0];
    let Some(Data::Sum(sum)) = &metric.data else {
        panic!("expected a sum");
    };
    let exemplar = sum.data_points[0].exemplars.first()?;
    Some((
        exemplar.trace_id.clone().try_into().unwrap(),
        exemplar.span_id.clone().try_into().unwrap(),
    ))
}

#[test]
fn exemplars_come_from_the_registered_source_only_when_enabled() {
    // No source yet: nothing to capture.
    assert_eq!(exemplar_trace(&MetricsRegistry::with_exemplars()), None);

    assert!(set_trace_context_source(|| Some((TRACE_ID, SPAN_ID))));
    assert!(
        !set_trace_context_source(|| None),
        "the first source is kept"
    );

    assert_eq!(
        exemplar_trace(&MetricsRegistry::with_exemplars()),
        Some((TRACE_ID, SPAN_ID))
    );
    assert_eq!(exemplar_trace(&MetricsRegistry::new()), None, "not enabled");
}

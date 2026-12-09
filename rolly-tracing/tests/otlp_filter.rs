//! `LayerConfig::otlp_filter` decides what is exported, and the exporter's
//! own HTTP crates are never exported.

use std::sync::{Arc, Mutex};

use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::any_value::Value;
use prost::Message;
use rolly::TelemetrySink;
use rolly_tracing::{build_layer, LayerConfig};
use tracing_subscriber::layer::SubscriberExt;

#[derive(Default)]
struct Captured {
    traces: Mutex<Vec<Vec<u8>>>,
    logs: Mutex<Vec<Vec<u8>>>,
}

impl TelemetrySink for Captured {
    fn send_traces(&self, data: Vec<u8>) {
        self.traces.lock().unwrap().push(data);
    }

    fn send_logs(&self, data: Vec<u8>) {
        self.logs.lock().unwrap().push(data);
    }

    fn send_metrics(&self, _: Vec<u8>) {}
}

/// The parts of an exported span these tests check.
#[derive(Debug)]
struct Span {
    name: String,
    trace_id: Vec<u8>,
    parent_span_id: Vec<u8>,
    span_id: Vec<u8>,
}

impl Captured {
    /// Bodies of exported log records.
    fn log_bodies(&self) -> Vec<String> {
        let mut bodies = Vec::new();
        for request in self.logs.lock().unwrap().iter() {
            let request = ExportLogsServiceRequest::decode(request.as_slice()).unwrap();
            for record in request
                .resource_logs
                .iter()
                .flat_map(|r| &r.scope_logs)
                .flat_map(|s| &s.log_records)
            {
                if let Some(Value::StringValue(body)) =
                    record.body.as_ref().and_then(|b| b.value.as_ref())
                {
                    bodies.push(body.clone());
                }
            }
        }
        bodies
    }

    fn spans(&self) -> Vec<Span> {
        let mut spans = Vec::new();
        for request in self.traces.lock().unwrap().iter() {
            let request = ExportTraceServiceRequest::decode(request.as_slice()).unwrap();
            for span in request
                .resource_spans
                .iter()
                .flat_map(|r| &r.scope_spans)
                .flat_map(|s| &s.spans)
            {
                spans.push(Span {
                    name: span.name.clone(),
                    trace_id: span.trace_id.clone(),
                    parent_span_id: span.parent_span_id.clone(),
                    span_id: span.span_id.clone(),
                });
            }
        }
        spans
    }
}

fn capture(filter: Option<&str>, emit: impl FnOnce()) -> Arc<Captured> {
    let sink = Arc::new(Captured::default());
    let mut config = LayerConfig::default();
    if let Some(filter) = filter {
        config.otlp_filter = filter.into();
    }
    let subscriber = tracing_subscriber::registry().with(build_layer(&config, sink.clone()));
    tracing::subscriber::with_default(subscriber, emit);
    sink
}

#[test]
fn info_and_above_are_exported_by_default() {
    let sink = capture(None, || {
        tracing::info!("visible info");
        tracing::warn!("visible warn");
        tracing::debug!("hidden debug");
        tracing::trace!("hidden trace");
    });
    assert_eq!(sink.log_bodies(), ["visible info", "visible warn"]);
}

#[test]
fn directives_select_levels_per_target() {
    let sink = capture(Some("warn,my_app=debug"), || {
        tracing::info!("hidden info");
        tracing::warn!("visible warn");
        tracing::debug!(target: "my_app::db", "visible app debug");
        tracing::trace!(target: "my_app::db", "hidden app trace");
    });
    assert_eq!(sink.log_bodies(), ["visible warn", "visible app debug"]);
}

#[test]
fn exporter_crates_are_never_exported() {
    let sink = capture(Some("trace"), || {
        tracing::error!(target: "hyper_util::client::legacy", "hidden hyper_util");
        tracing::error!(target: "reqwest::connect", "hidden reqwest");
        tracing::error!(target: "rustls", "hidden rustls");
        tracing::trace_span!(target: "hyper", "hidden hyper span").in_scope(|| {});
        // Only whole crate names match.
        tracing::trace!(target: "hyperion::client", "visible hyperion");
        tracing::trace!(target: "reqwest_middleware", "visible reqwest_middleware");
    });
    assert_eq!(
        sink.log_bodies(),
        ["visible hyperion", "visible reqwest_middleware"]
    );
    assert!(sink.spans().is_empty(), "{:?}", sink.spans());
}

#[test]
fn spans_under_a_filtered_span_stay_in_its_trace() {
    let sink = capture(None, || {
        tracing::info_span!("outer").in_scope(|| {
            tracing::debug_span!("hidden middle").in_scope(|| {
                tracing::info_span!("inner").in_scope(|| {});
            });
        });
    });
    let spans = sink.spans();
    let names: Vec<_> = spans.iter().map(|span| span.name.as_str()).collect();
    assert_eq!(names, ["inner", "outer"]);
    let (inner, outer) = (&spans[0], &spans[1]);
    assert_eq!(inner.trace_id, outer.trace_id, "same trace");
    assert_eq!(
        inner.parent_span_id, outer.span_id,
        "inner's parent is outer"
    );
}

#[test]
fn invalid_directives_are_reported() {
    assert!(rolly_tracing::validate_otlp_filter("info,my_app=debug").is_ok());
    assert!(rolly_tracing::validate_otlp_filter("my_app=loud").is_err());
}

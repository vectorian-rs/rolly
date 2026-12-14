//! `LayerConfig::otlp_log_level` controls log records, and the exporter's
//! own HTTP crates are never exported.

use std::sync::{Arc, Mutex};

use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::any_value::Value;
use prost::Message;
use rolly::TelemetrySink;
use rolly_tracing::{build_layer, LayerConfig, LogLevel};
use tracing_log::NormalizeEvent;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::Layer;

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
    events: Vec<String>,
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
                    events: span.events.iter().map(|event| event.name.clone()).collect(),
                });
            }
        }
        spans
    }
}

fn capture(filter: Option<LogLevel>, emit: impl FnOnce()) -> Arc<Captured> {
    let sink = Arc::new(Captured::default());
    let mut config = LayerConfig::default();
    if let Some(filter) = filter {
        config.otlp_log_level = filter;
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
fn log_threshold_does_not_change_traces_or_span_events() {
    for level in [LogLevel::Off, LogLevel::Info, LogLevel::Trace] {
        let sink = capture(Some(level), || {
            tracing::debug_span!("app span").in_scope(|| {
                tracing::trace!("app event");
                tracing::error!(target: "reqwest::connect", "hidden transport event");
                tracing::error!(target: "rolly_tokio::diagnostics", "hidden exporter diagnostic");
            });
        });
        let spans = sink.spans();
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].name, "app span");
        assert_eq!(spans[0].events, ["app event"]);
        if level == LogLevel::Trace {
            assert_eq!(sink.log_bodies(), ["app event"]);
        } else {
            assert!(sink.log_bodies().is_empty());
        }
    }
}

#[test]
fn remote_span_events_respect_the_threshold_even_with_another_layer() {
    for (level, expected) in [
        (None, vec!["info"]),
        (Some(LogLevel::Off), vec![]),
        (Some(LogLevel::Debug), vec!["debug", "info"]),
    ] {
        let sink = Arc::new(Captured::default());
        let mut config = LayerConfig::default();
        config.sampling_rate = 0.0;
        config.span_event_level = level;
        let local = LocalTargets::default();
        let subscriber = tracing_subscriber::registry()
            .with(local.clone())
            .with(build_layer(&config, sink.clone()));
        tracing::subscriber::with_default(subscriber, || {
            let remote = rolly::TraceContext::extract(
                "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
                None,
            );
            let target =
                rolly_tracing::with_remote_parent(remote, || tracing::info_span!("request"));
            let _guard = tracing::info_span!(parent: None, "unsampled").entered();
            tracing::debug!(parent: &target, "debug");
            tracing::info!(parent: &target, "info");
        });
        assert_eq!(local.0.lock().unwrap().len(), 2);
        assert_eq!(sink.log_bodies(), ["info"]);
        assert_eq!(sink.spans()[0].events, expected);
    }
}

#[test]
fn exporter_crates_are_never_exported() {
    let sink = capture(Some(LogLevel::Trace), || {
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
            tracing::debug_span!(target: "hyper", "hidden middle").in_scope(|| {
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

/// A local layer with no filter, like an application's own log output. It
/// records the original target of every event it sees.
#[derive(Clone, Default)]
struct LocalTargets(Arc<Mutex<Vec<String>>>);

impl<S: tracing::Subscriber> Layer<S> for LocalTargets {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        let normalized = event.normalized_metadata();
        let metadata = normalized.as_ref().unwrap_or(event.metadata());
        self.0.lock().unwrap().push(metadata.target().to_string());
    }
}

#[test]
fn bridged_exporter_records_reach_local_layers_but_not_otlp() {
    // Forward `log` records into tracing, as `rolly_tokio::init` does.
    let _ = tracing_log::LogTracer::init();
    // A local layer without a filter, and one with its own per-layer filter
    // like rolly's stderr output.
    for filtered in [false, true] {
        let sink = Arc::new(Captured::default());
        let mut config = LayerConfig::default();
        config.log_to_stderr = false;
        config.otlp_log_level = LogLevel::Trace;
        let local = LocalTargets::default();
        let local_layer: Box<dyn Layer<_> + Send + Sync> = if filtered {
            Box::new(local.clone().with_filter(LevelFilter::TRACE))
        } else {
            Box::new(local.clone())
        };
        let subscriber = tracing_subscriber::registry()
            .with(build_layer(&config, sink.clone()))
            .with(local_layer);
        tracing::subscriber::with_default(subscriber, || {
            tracing::info_span!("app span").in_scope(|| {
                log::warn!(target: "reqwest::connect", "bridged reqwest warning");
                log::warn!(target: "my_app", "bridged app warning");
            });
        });

        // The local layer gets both records, with their original targets.
        let seen = local.0.lock().unwrap().clone();
        assert!(seen.iter().any(|t| t == "reqwest::connect"), "{seen:?}");
        assert!(seen.iter().any(|t| t == "my_app"), "{seen:?}");
        // OTLP gets only the application's record, as a log and a span event.
        assert_eq!(sink.log_bodies(), ["bridged app warning"]);
        let spans = sink.spans();
        assert_eq!(spans.len(), 1, "{spans:?}");
        assert_eq!(spans[0].events, ["bridged app warning"]);
    }
}

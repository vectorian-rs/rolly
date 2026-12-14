//! Two isolated subscribers. Only HTTP headers cross the service boundary.
use opentelemetry_proto::tonic::{
    collector::{
        logs::v1::ExportLogsServiceRequest, metrics::v1::ExportMetricsServiceRequest,
        trace::v1::ExportTraceServiceRequest,
    },
    logs::v1::LogRecord,
    metrics::v1::metric::Data,
    trace::v1::Span,
};
use prost::Message;
use rolly::{collect_and_encode_registry, MetricsExportConfig, MetricsRegistry, TelemetrySink};
use rolly_tracing::{
    build_layer, current_trace_context, with_remote_parent, LayerConfig, TraceContext,
};
use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    sync::{Arc, Mutex},
    time::Duration,
};
use tracing::info_span;
use tracing_subscriber::layer::SubscriberExt;

#[derive(Default)]
struct Captured {
    spans: Mutex<Vec<Span>>,
    logs: Mutex<Vec<LogRecord>>,
}
impl TelemetrySink for Captured {
    fn send_traces(&self, bytes: Vec<u8>) {
        let mut data = ExportTraceServiceRequest::decode(bytes.as_slice()).unwrap();
        let span = data.resource_spans[0].scope_spans[0].spans.pop().unwrap();
        self.spans.lock().unwrap().push(span);
    }
    fn send_logs(&self, bytes: Vec<u8>) {
        let mut data = ExportLogsServiceRequest::decode(bytes.as_slice()).unwrap();
        let log = data.resource_logs[0].scope_logs[0]
            .log_records
            .pop()
            .unwrap();
        self.logs.lock().unwrap().push(log);
    }
    fn send_metrics(&self, _: Vec<u8>) {
        unreachable!()
    }
}

fn service(name: &str, sink: Arc<Captured>, rate: f64) -> impl tracing::Subscriber + Send + Sync {
    let mut config = LayerConfig::default();
    config.service_name = name.to_owned();
    config.log_to_stderr = false;
    config.sampling_rate = rate;
    config.span_event_level = Some(rolly::LogLevel::Trace);
    tracing_subscriber::registry().with(build_layer(&config, sink))
}

fn receive(stream: &TcpStream) -> TraceContext {
    let mut headers = HashMap::new();
    for line in BufReader::new(stream).lines().skip(1) {
        let line = line.unwrap();
        if line.is_empty() {
            break;
        }
        let (key, value) = line.split_once(": ").unwrap();
        assert!(headers
            .insert(key.to_ascii_lowercase(), value.to_owned())
            .is_none());
    }
    TraceContext::extract(
        &headers["traceparent"],
        headers.get("tracestate").map(String::as_str),
    )
    .unwrap()
}

fn payment(stream: &mut TcpStream, attempt: usize) -> TraceContext {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let parent = receive(stream);
    // No ambient parent in this handler. Exercise both ways to create a root:
    // checkout uses explicit parent: None; payments uses contextual syntax.
    let request = with_remote_parent(Some(parent), || info_span!("payment", otel.kind = "server"));
    // An explicit event parent need not be entered. A current-span-only
    // interest check would silently drop this event at local rate zero.
    tracing::debug!(parent: &request, "accepted request");
    let next = request.in_scope(|| {
        info_span!("database").in_scope(|| {
            tracing::info!("query");
            let context = current_trace_context().unwrap();
            let registry = MetricsRegistry::with_exemplars();
            registry.counter("queries", "queries").add(1, &[]);
            let bytes =
                collect_and_encode_registry(&registry, &MetricsExportConfig::new("payments"))
                    .unwrap();
            let data = ExportMetricsServiceRequest::decode(bytes.as_slice()).unwrap();
            let Some(Data::Sum(sum)) = &data.resource_metrics[0].scope_metrics[0].metrics[0].data
            else {
                panic!()
            };
            let exemplars = &sum.data_points[0].exemplars;
            assert_eq!(exemplars.len(), usize::from(context.is_sampled()));
            if let Some(exemplar) = exemplars.first() {
                assert_eq!(exemplar.span_id, context.span_id());
            }
            context
        })
    });
    assert!(current_trace_context().is_none());
    let status = if attempt == 0 {
        "503 Unavailable"
    } else {
        "200 OK"
    };
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    next
}

fn exchange(sampled: bool) {
    let header = format!(
        "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-0{}",
        u8::from(sampled)
    );
    let state = "vendor=first,other=second";
    let ingress = TraceContext::extract(&header, Some(state)).unwrap();
    // Each service would have made the opposite decision for a local root.
    let rate = if sampled { 0.0 } else { 1.0 };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let payments = Arc::new(Captured::default());
    let server = service("payments", payments.clone(), rate);
    let peer = std::thread::spawn(move || {
        tracing::subscriber::with_default(server, || {
            (0..2)
                .map(|i| payment(&mut listener.accept().unwrap().0, i))
                .collect::<Vec<_>>()
        })
    });
    let checkout = Arc::new(Captured::default());
    let callers =
        tracing::subscriber::with_default(service("checkout", checkout.clone(), rate), || {
            let root = with_remote_parent(
                Some(ingress.clone()),
                || info_span!(parent: None,"checkout",otel.kind="server"),
            );
            root.in_scope(|| {
                [503, 200].map(|status| {
                    info_span!("attempt", otel.kind = "client").in_scope(|| {
                        let caller = current_trace_context().unwrap();
                        let mut socket = TcpStream::connect(addr).unwrap();
                        socket
                            .set_read_timeout(Some(Duration::from_secs(5)))
                            .unwrap();
                        write!(socket, "GET / HTTP/1.1\r\nHost: {addr}\r\n").unwrap();
                        caller.inject(|key, value| write!(socket, "{key}: {value}\r\n").unwrap());
                        socket.write_all(b"\r\n").unwrap();
                        let mut response = String::new();
                        socket.read_to_string(&mut response).unwrap();
                        assert!(response.starts_with(&format!("HTTP/1.1 {status} ")));
                        caller
                    })
                })
            })
        });
    let downstream = peer.join().unwrap();
    assert_ne!(callers[0].span_id(), callers[1].span_id());
    let logs = payments.logs.lock().unwrap();
    assert_eq!(logs.len(), 2);
    for (db, log) in downstream.iter().zip(logs.iter()) {
        assert_eq!(db.trace_id(), ingress.trace_id());
        assert_eq!(db.is_sampled(), sampled);
        assert_eq!(db.tracestate(), Some(state));
        assert_eq!(log.trace_id, db.trace_id());
        assert_eq!(log.span_id, db.span_id());
    }
    let left = checkout.spans.lock().unwrap();
    let right = payments.spans.lock().unwrap();
    if !sampled {
        assert!(left.is_empty() && right.is_empty());
        return;
    }
    assert_eq!((left.len(), right.len()), (3, 4));
    let mut ids = std::collections::HashSet::new();
    ids.insert(ingress.span_id().to_vec());
    for span in left.iter().chain(right.iter()) {
        assert_eq!(span.trace_id, ingress.trace_id());
        assert_eq!(span.trace_state, state);
        assert!(ids.insert(span.span_id.clone()));
        assert_eq!(span.flags, if span.kind == 2 { 0x301 } else { 0x101 });
    }
    let root = &left[2];
    assert_eq!(root.parent_span_id, ingress.span_id());
    for i in 0..2 {
        let client = &left[i];
        let server = &right[2 * i + 1];
        let database = &right[2 * i];
        assert_eq!(client.span_id, callers[i].span_id());
        assert_eq!(client.parent_span_id, root.span_id);
        assert_eq!(server.parent_span_id, client.span_id);
        assert_eq!(server.events.len(), 1);
        assert_eq!(server.events[0].name, "accepted request");
        assert_eq!(database.parent_span_id, server.span_id);
        assert_eq!(database.span_id, downstream[i].span_id());
    }
}

#[test]
fn http_retry_has_two_distinct_causal_paths() {
    exchange(true);
}
#[test]
fn unsampled_http_keeps_context_and_logs_but_no_spans_or_exemplars() {
    exchange(false);
}

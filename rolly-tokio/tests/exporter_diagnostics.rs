//! Exercise the real transport at TRACE, including an outage and spool replay.
//! Its own test binary because worker diagnostics use the global subscriber.

mod common;

use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rolly_tokio::{
    build_layer, spool::SpoolConfig, ExporterConfig, ExporterLimits, LayerConfig, LogLevel,
    TokioExporter,
};
use tokio::net::TcpListener;
use tokio::time::timeout;
use tracing_subscriber::{filter::filter_fn, layer::SubscriberExt, util::SubscriberInitExt, Layer};

const DIAGNOSTICS: &str = "rolly_tokio::diagnostics";
const DOWN: &str = "HTTP/1.1 503 Service Unavailable\r\nRetry-After: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

struct Output(Arc<Mutex<Vec<u8>>>);

impl Write for Output {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().write(data)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn assert_contains(body: &[u8], text: &str) {
    assert!(
        body.windows(text.len())
            .any(|bytes| bytes == text.as_bytes()),
        "missing {text:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diagnostics_are_local_and_trace_export_goes_idle_after_replay() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut requests = common::spawn_request_server(listener, [DOWN]);
    let dir = std::env::temp_dir().canonicalize().unwrap().join(format!(
        "rolly-diagnostic-test-{}-{}",
        std::process::id(),
        rand::random::<u64>()
    ));
    let mut config = ExporterConfig::default();
    config.logs_url = Some(format!("http://{addr}/v1/logs?tenant=private-marker"));
    config.traces_url = Some(format!("http://{addr}/v1/traces?tenant=private-marker"));
    let tick = Duration::from_millis(50);
    config.flush_interval = tick;
    let mut limits = ExporterLimits::default();
    limits.export_timeout = Duration::from_millis(500);
    limits.disk = Some(SpoolConfig::new(dir.clone()));
    let exporter = TokioExporter::start_with_limits(config, limits)
        .await
        .unwrap();

    let output = Arc::new(Mutex::new(Vec::new()));
    let local = tracing_subscriber::fmt::layer()
        .with_ansi(false)
        .with_writer({
            let output = output.clone();
            move || Output(output.clone())
        })
        .with_filter(filter_fn(|metadata| metadata.target() == DIAGNOSTICS));
    let mut layer = LayerConfig::default();
    layer.otlp_log_level = LogLevel::TRACE;
    tracing_subscriber::registry()
        .with(build_layer(&layer, Arc::new(exporter.clone())))
        .with(local)
        .try_init()
        .unwrap();

    tracing::info!("spooled application record");
    let (path, _, failed) = timeout(Duration::from_secs(5), requests.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(path.starts_with("/v1/logs"));
    assert_contains(&failed, "spooled application record");
    let (path, _, replayed) = timeout(Duration::from_secs(5), requests.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(path.starts_with("/v1/logs"));
    assert_eq!(replayed, failed, "replayed the same payload from disk");

    tracing::debug_span!("application span").in_scope(|| {
        tracing::trace!("application trace-level log");
        log::error!(target: "reqwest::connect", "bridged transport sentinel");
        tracing::warn!(target: DIAGNOSTICS, "local diagnostic in an application span");
    });
    exporter.flush().await;
    let mut logs = None;
    let mut traces = None;
    for _ in 0..2 {
        let (path, _, body) = timeout(Duration::from_secs(5), requests.recv())
            .await
            .unwrap()
            .unwrap();
        if path.starts_with("/v1/logs") {
            assert!(logs.replace(body).is_none());
        } else {
            assert!(path.starts_with("/v1/traces"));
            assert!(traces.replace(body).is_none());
        }
    }
    let logs = logs.unwrap();
    let traces = traces.unwrap();
    assert_contains(&logs, "application trace-level log");
    assert_contains(&traces, "application span");
    assert_contains(&traces, "application trace-level log");
    assert!(
        timeout(tick * 8, requests.recv()).await.is_err(),
        "exports continued while idle"
    );
    exporter.shutdown().await;
    assert!(
        requests.try_recv().is_err(),
        "shutdown exported another batch"
    );
    std::fs::remove_dir_all(dir).unwrap();

    let output = output.lock().unwrap();
    for visible in [
        "Collector endpoint is down",
        "Collector endpoint is back",
        "local diagnostic in an application span",
    ] {
        assert_contains(&output, visible);
    }
    for private in ["private-marker", &addr.to_string()] {
        assert!(!output
            .windows(private.len())
            .any(|bytes| bytes == private.as_bytes()));
    }
    for hidden in [
        "Collector endpoint is down",
        "Collector endpoint is back",
        "local diagnostic in an application span",
        "bridged transport sentinel",
        "private-marker",
        &addr.to_string(),
    ] {
        for payload in [&failed, &replayed, &logs, &traces] {
            assert!(
                !payload
                    .windows(hidden.len())
                    .any(|bytes| bytes == hidden.as_bytes()),
                "exported {hidden:?}"
            );
        }
    }
}

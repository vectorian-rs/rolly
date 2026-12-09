//! The exporter's own HTTP client must not feed the export it serves.
//! Its own test binary: it installs the global subscriber.

mod common;

use std::sync::Arc;
use std::time::Duration;

use rolly_tokio::TelemetryConfig;
use tokio::net::TcpListener;

fn contains(body: &[u8], text: &str) -> bool {
    body.windows(text.len())
        .any(|window| window == text.as_bytes())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_idle_app_stops_exporting_and_never_exports_the_http_client() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let bodies = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    common::spawn_http_server(listener, "200 OK", bodies.clone());

    let mut config = TelemetryConfig::default();
    config.service_name = "no-self-export".into();
    config.otlp_logs_endpoint = Some(format!("http://{addr}").into());
    config.otlp_traces_endpoint = Some(format!("http://{addr}").into());
    config.log_to_stderr = false;
    let guard = rolly_tokio::init(config).await.unwrap();

    tracing::info!("app event");
    tracing::debug!("app debug event");
    // `log` records are bridged into tracing; the exporter's crates use both.
    log::warn!(target: "reqwest::connect", "bridged reqwest record");
    log::warn!(target: "my_app", "bridged app record");

    // The batches above go out within a flush interval (1 second). With the
    // app idle afterwards, nothing more may be sent.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let settled = bodies.lock().await.len();
    tokio::time::sleep(Duration::from_millis(3000)).await;
    let exports = bodies.lock().await.clone();
    guard.shutdown().await;

    assert_eq!(exports.len(), settled, "exports continued while idle");
    let all: Vec<u8> = exports.concat();
    assert!(contains(&all, "app event"));
    assert!(contains(&all, "bridged app record"));
    for hidden in [
        "app debug event",
        "bridged reqwest record",
        "connecting to",
        "starting new connection",
        &addr.to_string(),
    ] {
        assert!(!contains(&all, hidden), "exported {hidden:?}");
    }
}

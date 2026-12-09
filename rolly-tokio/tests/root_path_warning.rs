//! `init` warns about an endpoint whose path is `/` once its own subscriber
//! is installed, so the warning reaches stderr. Its own test binary: it
//! installs the global subscriber, in a child process whose stderr the test
//! reads.

mod common;

use std::sync::Arc;

use rolly_tokio::{OtlpEndpoint, TelemetryConfig};
use tokio::net::TcpListener;

const CHILD: &str = "ROLLY_TOKIO_TEST_CHILD";
const WARNING: &str = "Collector endpoint has no non-root path";

#[test]
fn init_prints_the_root_path_warning_once() {
    if std::env::var_os(CHILD).is_some() {
        tokio::runtime::Runtime::new().unwrap().block_on(start());
        return;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "init_prints_the_root_path_warning_once",
            "--exact",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .env_remove("RUST_LOG")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stdout}{stderr}");
    assert!(stdout.contains("1 passed"), "the child ran no test");
    let warnings: Vec<_> = stderr.lines().filter(|l| l.contains(WARNING)).collect();
    assert_eq!(warnings.len(), 1, "{stderr}");
    assert!(warnings[0].contains("traces"), "{stderr}");
}

/// In the child: `init` with a traces endpoint at `/`, printing to stderr.
async fn start() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    common::spawn_http_server(listener, "200 OK", Arc::default());
    let mut config = TelemetryConfig::default();
    config.otlp_traces_endpoint = Some(OtlpEndpoint::full(format!("http://{addr}")));
    config.log_to_stderr = true;
    let guard = rolly_tokio::init(config).await.unwrap();
    guard.shutdown().await;
}

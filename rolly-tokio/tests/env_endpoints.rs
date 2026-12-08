//! Exercise `from_env()` through the real HTTP exporter without mutating
//! the test runner's process-wide environment.

mod common;

use std::collections::BTreeSet;
use std::time::Duration;

use rolly_tokio::{try_init_global, TelemetryConfig};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::time::timeout;

const CHILD: &str = "ROLLY_TEST_ENV_ENDPOINTS_CHILD";

#[tokio::test]
async fn otel_env_uses_exact_signal_urls_and_appends_only_to_the_generic_url() {
    if std::env::var_os(CHILD).is_some() {
        let mut config = TelemetryConfig::from_env();
        config.log_to_stderr = false;
        let guard = try_init_global(config).unwrap();
        tracing::info_span!("request").in_scope(|| tracing::info!("received"));
        rolly_tokio::counter("requests", "requests").add(1, &[]);
        timeout(Duration::from_secs(5), guard.shutdown())
            .await
            .expect("exporter did not shut down");
        return;
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let exe = std::env::current_exe().unwrap();
    // Serve every request until the child exits: how many batches each
    // signal sends depends on timing, so count distinct paths instead.
    let (path_tx, mut path_rx) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        loop {
            // A connection that fails before a full request is not an export;
            // skip it rather than stop serving the child's other requests.
            let Ok((mut stream, _)) = listener.accept().await else {
                continue;
            };
            let Some((path, headers, body)) = common::read_http_request(&mut stream).await else {
                continue;
            };
            assert_eq!(
                common::header(&headers, "content-type"),
                Some("application/x-protobuf")
            );
            assert!(!body.is_empty());
            path_tx.send(path).unwrap();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
        }
    });
    let child = tokio::task::spawn_blocking(move || {
        let mut command = std::process::Command::new(exe);
        command.args([
            "--exact",
            "otel_env_uses_exact_signal_urls_and_appends_only_to_the_generic_url",
            "--nocapture",
        ]);
        // Remove only inherited OTEL_* variables; the rest (PATH, coverage
        // and platform variables) must reach the child.
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("OTEL_") {
                command.env_remove(name);
            }
        }
        command
            .env(CHILD, "1")
            .env(
                "OTEL_EXPORTER_OTLP_ENDPOINT",
                format!("http://{addr}/base/?tenant=a%2Fb"),
            )
            .env(
                "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
                format!("http://{addr}/custom/traces/?key=abc%2Fdef"),
            )
            .env("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT", format!("http://{addr}"))
            .output()
            .unwrap()
    });

    let output = timeout(Duration::from_secs(10), child)
        .await
        .expect("child did not exit")
        .unwrap();
    if server.is_finished() {
        // Surface a failed assertion in the server task.
        server.await.unwrap();
    } else {
        server.abort();
    }
    assert!(
        output.status.success(),
        "child failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let mut paths = BTreeSet::new();
    while let Ok(path) = path_rx.try_recv() {
        paths.insert(path);
    }
    assert_eq!(
        paths,
        BTreeSet::from([
            "/".to_owned(),
            "/custom/traces/?key=abc%2Fdef".to_owned(),
            "/base/v1/metrics?tenant=a%2Fb".to_owned(),
        ])
    );
}

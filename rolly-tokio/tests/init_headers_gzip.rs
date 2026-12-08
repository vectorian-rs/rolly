//! `try_init_global` passes OTLP headers and compression to the exporter.
//! Its own test binary: it installs the global subscriber.

mod common;

use std::time::Duration;

use common::{gunzip, header, read_http_request};
use rolly_tokio::{try_init_global, Compression, TelemetryConfig};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;

#[tokio::test(flavor = "multi_thread")]
async fn init_sends_headers_and_gzip_to_a_base_endpoint_with_trailing_slash() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let request = read_http_request(&mut stream).await.unwrap();
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        request
    });

    let mut config = TelemetryConfig::default();
    config.service_name = "init-headers".into();
    config.otlp_traces_endpoint = Some(format!("http://{addr}/").into());
    config.log_to_stderr = false;
    config.otlp_headers = [("x-api-key", "secret-token")].into();
    config.otlp_compression = Compression::Gzip;
    let guard = try_init_global(config).unwrap();
    tracing::info_span!("gzipped-span").in_scope(|| {});
    guard.shutdown().await;

    let (path, headers, body) = tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("no OTLP request")
        .unwrap();
    assert_eq!(path, "/v1/traces");
    assert_eq!(header(&headers, "x-api-key"), Some("secret-token"));
    assert_eq!(header(&headers, "content-encoding"), Some("gzip"));
    assert!(gunzip(&body).windows(12).any(|w| w == b"gzipped-span"));
}

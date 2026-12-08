//! `try_init_global` passes OTLP headers and compression to the exporter.
//! Its own test binary: it installs the global subscriber.

use std::time::Duration;

use rolly_tokio::{try_init_global, Compression, TelemetryConfig};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

#[tokio::test(flavor = "multi_thread")]
async fn init_sends_headers_and_gzip_to_a_base_endpoint_with_trailing_slash() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let path = line.split_whitespace().nth(1).unwrap().to_string();
        let (mut headers, mut len) = (Vec::new(), 0);
        loop {
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            if line == "\r\n" {
                break;
            }
            let (name, value) = line.split_once(':').unwrap();
            let (name, value) = (name.to_ascii_lowercase(), value.trim().to_string());
            if name == "content-length" {
                len = value.parse().unwrap();
            }
            headers.push((name, value));
        }
        let mut body = vec![0; len];
        reader.read_exact(&mut body).await.unwrap();
        reader
            .get_mut()
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        (path, headers, body)
    });

    let guard = try_init_global(TelemetryConfig {
        service_name: "init-headers".into(),
        otlp_traces_endpoint: Some(format!("http://{addr}/")),
        log_to_stderr: false,
        otlp_headers: vec![("x-api-key".into(), "secret-token".into())],
        otlp_compression: Compression::Gzip,
        ..TelemetryConfig::default()
    })
    .unwrap();
    tracing::info_span!("gzipped-span").in_scope(|| {});
    guard.shutdown().await;

    let (path, headers, body) = tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("no OTLP request")
        .unwrap();
    assert_eq!(path, "/v1/traces");
    let header = |name: &str| {
        headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    };
    assert_eq!(header("x-api-key"), Some("secret-token"));
    assert_eq!(header("content-encoding"), Some("gzip"));
    let mut decoded = Vec::new();
    std::io::Read::read_to_end(
        &mut flate2::read::GzDecoder::new(body.as_slice()),
        &mut decoded,
    )
    .unwrap();
    assert!(decoded.windows(12).any(|w| w == b"gzipped-span"));
}

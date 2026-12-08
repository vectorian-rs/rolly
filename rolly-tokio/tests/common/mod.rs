//! Shared test helpers for rolly-tokio integration tests.

use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Spawn a TCP server that accepts HTTP requests, stores bodies, and responds
/// with the given status line. The exporter's startup check, an empty
/// export, always gets 200 and is not stored.
#[allow(dead_code)]
pub fn spawn_http_server(
    listener: TcpListener,
    status: &'static str,
    bodies: Arc<tokio::sync::Mutex<Vec<Vec<u8>>>>,
) {
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let bodies = bodies.clone();
            tokio::spawn(async move {
                let status = match read_http_request(&mut stream).await {
                    Some((_, headers, body)) if is_startup_check(&headers, &body) => "200 OK",
                    Some((_, _, body)) => {
                        bodies.lock().await.push(body);
                        status
                    }
                    None => status,
                };
                let resp = format!("HTTP/1.1 {}\r\nContent-Length: 0\r\n\r\n", status);
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });
}

/// Whether a request is the exporter's startup check: an empty export,
/// possibly gzipped.
#[allow(dead_code)]
pub fn is_startup_check(headers: &[(String, String)], body: &[u8]) -> bool {
    match header(headers, "content-encoding") {
        Some("gzip") => gunzip(body).is_empty(),
        _ => body.is_empty(),
    }
}

/// Accept connections, answering the exporter's startup checks with 200,
/// and return the first other request: its stream, path, headers and body.
#[allow(dead_code)]
pub async fn accept_export(
    listener: &TcpListener,
) -> (
    tokio::net::TcpStream,
    (String, Vec<(String, String)>, Vec<u8>),
) {
    loop {
        let (mut stream, _) = listener.accept().await.unwrap();
        let Some(request) = read_http_request(&mut stream).await else {
            continue;
        };
        if is_startup_check(&request.1, &request.2) {
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
            continue;
        }
        return (stream, request);
    }
}

/// Read a full HTTP request from a stream and return the body bytes.
#[allow(dead_code)]
pub async fn read_http_body(stream: &mut tokio::net::TcpStream) -> Option<Vec<u8>> {
    read_http_request(stream).await.map(|(_, _, body)| body)
}

/// Read a full HTTP request: its path, its headers with lowercase names, and
/// its body.
pub async fn read_http_request(
    stream: &mut tokio::net::TcpStream,
) -> Option<(String, Vec<(String, String)>, Vec<u8>)> {
    let mut buf = Vec::with_capacity(8192);
    let mut tmp = [0u8; 4096];

    // Read until headers are complete
    let header_end = loop {
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break end + 4;
        }
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
    };

    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.lines();
    let path = lines.next()?.split_whitespace().nth(1)?.to_string();
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.to_ascii_lowercase(), value.trim().to_string()))
        .collect();
    let content_length: usize = header(&headers, "content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);

    let mut body = buf[header_end..].to_vec();
    while body.len() < content_length {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
    }

    Some((path, headers, body))
}

/// The value of header `name` (lowercase), if the request has exactly one.
pub fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    let mut values = headers.iter().filter(|(n, _)| n == name);
    let (_, value) = values.next()?;
    values.next().is_none().then_some(value.as_str())
}

/// Decompress a gzip request body.
#[allow(dead_code)]
pub fn gunzip(body: &[u8]) -> Vec<u8> {
    use std::io::Read;
    let mut decoded = Vec::new();
    flate2::read::GzDecoder::new(body)
        .read_to_end(&mut decoded)
        .expect("valid gzip body");
    decoded
}

/// Create a layer + exporter pointed at the given address.
#[allow(dead_code)]
pub async fn make_layer_and_exporter(
    addr: std::net::SocketAddr,
) -> (
    impl tracing_subscriber::Layer<tracing_subscriber::Registry>,
    rolly_tokio::TokioExporter,
) {
    use rolly_tokio::{ExporterConfig, LayerConfig, TelemetrySink};

    let mut config = ExporterConfig::default();
    config.traces_url = Some(format!("http://{}/v1/traces", addr));
    config.flush_interval = std::time::Duration::from_millis(10);
    let exporter = rolly_tokio::TokioExporter::start(config).await.unwrap();

    let sink: Arc<dyn TelemetrySink> = Arc::new(exporter.clone());
    let mut layer_config = LayerConfig::default();
    layer_config.export_logs = false;
    layer_config.service_name = "test-svc".into();
    layer_config.service_version = "0.0.1".into();
    layer_config.environment = "test".into();
    layer_config.scope_version = "test".to_string();
    let layer = rolly::build_layer(&layer_config, sink);
    (layer, exporter)
}

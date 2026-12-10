//! Shared test helpers for rolly-tokio integration tests.

use std::{future::Future, sync::Arc};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

pub type Request = (String, Vec<(String, String)>, Vec<u8>);
pub const OK: &str = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

/// Whether `text` occurs in `body`.
#[allow(dead_code)]
pub fn contains(body: &[u8], text: &str) -> bool {
    body.windows(text.len())
        .any(|window| window == text.as_bytes())
}

/// Capture requests and send each scripted raw response, then return HTTP 200.
#[allow(dead_code)]
pub fn spawn_request_server(
    listener: TcpListener,
    responses: impl IntoIterator<Item = &'static str>,
) -> tokio::sync::mpsc::UnboundedReceiver<Request> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    spawn_server(listener, responses, OK.into(), move |request| {
        let tx = tx.clone();
        async move {
            let _ = tx.send(request);
        }
    });
    rx
}

/// Record only bodies and respond with the same status on every connection.
#[allow(dead_code)]
pub fn spawn_http_server(
    listener: TcpListener,
    status: &'static str,
    bodies: Arc<tokio::sync::Mutex<Vec<Vec<u8>>>>,
) {
    let response = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    spawn_server(listener, [], response.into(), move |(_, _, body)| {
        let bodies = bodies.clone();
        async move {
            bodies.lock().await.push(body);
        }
    });
}

fn spawn_server<F>(
    listener: TcpListener,
    responses: impl IntoIterator<Item = &'static str>,
    fallback: Arc<str>,
    record: impl Fn(Request) -> F + Send + Sync + 'static,
) where
    F: Future<Output = ()> + Send + 'static,
{
    let responses = Arc::new(std::sync::Mutex::new(
        responses
            .into_iter()
            .map(Arc::<str>::from)
            .collect::<std::collections::VecDeque<_>>(),
    ));
    let record = Arc::new(record);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let responses = responses.clone();
            let fallback = fallback.clone();
            let record = record.clone();
            tokio::spawn(async move {
                if let Some(request) = read_http_request(&mut stream).await {
                    if is_startup_check(&request.1, &request.2) {
                        let _ = stream.write_all(OK.as_bytes()).await;
                    } else {
                        let response = responses.lock().unwrap().pop_front().unwrap_or(fallback);
                        record(request).await;
                        let _ = stream.write_all(response.as_bytes()).await;
                    }
                }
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
pub async fn accept_export(listener: &TcpListener) -> (tokio::net::TcpStream, Request) {
    loop {
        let (mut stream, _) = listener.accept().await.unwrap();
        let Some(request) = read_http_request(&mut stream).await else {
            continue;
        };
        if is_startup_check(&request.1, &request.2) {
            let _ = stream.write_all(OK.as_bytes()).await;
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
pub async fn read_http_request(stream: &mut tokio::net::TcpStream) -> Option<Request> {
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
    let layer = rolly_tokio::build_layer(&layer_config, sink);
    (layer, exporter)
}

use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{timeout, Duration};

pub(crate) const OK: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

/// An HTTP response with extra `headers` (each ending in CRLF) and `body`.
pub(crate) fn reply(status: &str, headers: &str, body: &[u8]) -> Vec<u8> {
    let mut response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/x-protobuf\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n",
        body.len(),
    ).into_bytes();
    response.extend_from_slice(body);
    response
}

pub(crate) async fn read_request(stream: &mut TcpStream) -> (String, Vec<u8>) {
    let (path, _, body) = read_request_with_headers(stream).await;
    (path, body)
}

/// Read one request: its path, its headers with lowercase names, and its body.
pub(crate) async fn read_request_with_headers(
    stream: &mut TcpStream,
) -> (String, Vec<(String, String)>, Vec<u8>) {
    timeout(Duration::from_secs(2), async {
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let path = line.split_whitespace().nth(1).unwrap().to_string();
        let mut len = 0;
        let mut headers = Vec::new();
        loop {
            line.clear();
            assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                let (name, value) = (name.to_ascii_lowercase(), value.trim().to_string());
                if name == "content-length" {
                    len = value.parse().unwrap();
                }
                headers.push((name, value));
            }
        }
        let mut body = vec![0; len];
        reader.read_exact(&mut body).await.unwrap();
        (path, headers, body)
    })
    .await
    .expect("timed out reading OTLP request")
}

/// The value of header `name` (lowercase), if the request has exactly one.
pub(crate) fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    let mut values = headers.iter().filter(|(n, _)| n == name);
    let (_, value) = values.next()?;
    values.next().is_none().then_some(value.as_str())
}

/// Decompress a gzip request body.
pub(crate) fn gunzip(body: &[u8]) -> Vec<u8> {
    use std::io::Read;
    let mut decoded = Vec::new();
    flate2::read::GzDecoder::new(body)
        .read_to_end(&mut decoded)
        .expect("valid gzip body");
    decoded
}

/// Accept the next connection and read one request from it.
pub(crate) async fn accept_request(listener: &TcpListener) -> (TcpStream, (String, Vec<u8>)) {
    let (mut stream, _) = timeout(Duration::from_secs(2), listener.accept())
        .await
        .expect("timed out waiting for OTLP connection")
        .unwrap();
    let request = read_request(&mut stream).await;
    (stream, request)
}

/// A collector that answers with `status_when_down` until `up` is set, then
/// accepts each request and records it in `delivered`. The path and headers
/// of every request, accepted or not, go to `headers`.
pub(crate) struct Collector {
    pub(crate) base: String,
    pub(crate) up: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub(crate) attempts: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    pub(crate) delivered: tokio::sync::mpsc::UnboundedReceiver<(String, Vec<u8>)>,
    pub(crate) headers: tokio::sync::mpsc::UnboundedReceiver<(String, Vec<(String, String)>)>,
}

pub(crate) async fn collector(status_when_down: &'static str) -> Collector {
    collector_asking_to_wait(status_when_down, 0).await
}

/// Like [`collector`], but while down it asks clients to wait `retry_after`
/// seconds.
pub(crate) async fn collector_asking_to_wait(
    status_when_down: &'static str,
    retry_after: u64,
) -> Collector {
    use std::sync::atomic::Ordering;
    use tokio::io::AsyncWriteExt;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let up = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (tx, delivered) = tokio::sync::mpsc::unbounded_channel();
    let (headers_tx, headers) = tokio::sync::mpsc::unbounded_channel();
    let (server_up, server_attempts) = (up.clone(), attempts.clone());
    let down = reply(
        status_when_down,
        &format!("Retry-After: {retry_after}\r\n"),
        b"",
    );
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (path, request_headers, body) = read_request_with_headers(&mut stream).await;
            let _ = headers_tx.send((path.clone(), request_headers));
            server_attempts.fetch_add(1, Ordering::SeqCst);
            if server_up.load(Ordering::SeqCst) {
                let _ = tx.send((path, body));
                let _ = stream.write_all(OK).await;
            } else {
                let _ = stream.write_all(&down).await;
            }
        }
    });
    Collector {
        base,
        up,
        attempts,
        delivered,
        headers,
    }
}

/// A fresh, unique directory under the system temp dir, removed on drop.
pub(crate) struct TempDir(pub(crate) std::path::PathBuf);

impl TempDir {
    pub(crate) fn new(name: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let name = format!("rolly-tokio-{name}-{}-{nanos}", std::process::id());
        Self(std::env::temp_dir().canonicalize().unwrap().join(name))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

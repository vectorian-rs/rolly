use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{timeout, Duration};

pub(crate) const OK: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

pub(crate) async fn read_request(stream: &mut TcpStream) -> (String, Vec<u8>) {
    timeout(Duration::from_secs(2), async {
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let path = line.split_whitespace().nth(1).unwrap().to_string();
        let mut len = 0;
        loop {
            line.clear();
            assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("content-length") {
                    len = value.trim().parse().unwrap();
                }
            }
        }
        let mut body = vec![0; len];
        reader.read_exact(&mut body).await.unwrap();
        (path, body)
    })
    .await
    .expect("timed out reading OTLP request")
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
/// accepts each request and records it in `delivered`.
pub(crate) struct Collector {
    pub(crate) base: String,
    pub(crate) up: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub(crate) attempts: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    pub(crate) delivered: tokio::sync::mpsc::UnboundedReceiver<(String, Vec<u8>)>,
}

pub(crate) async fn collector(status_when_down: &'static str) -> Collector {
    use std::sync::atomic::Ordering;
    use tokio::io::AsyncWriteExt;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let up = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (tx, delivered) = tokio::sync::mpsc::unbounded_channel();
    let (server_up, server_attempts) = (up.clone(), attempts.clone());
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = read_request(&mut stream).await;
            server_attempts.fetch_add(1, Ordering::SeqCst);
            if server_up.load(Ordering::SeqCst) {
                let _ = tx.send(request);
                let _ = stream.write_all(OK).await;
            } else {
                let reply = format!(
                    "HTTP/1.1 {status_when_down}\r\nContent-Length: 0\r\nConnection: close\r\nRetry-After: 0\r\n\r\n"
                );
                let _ = stream.write_all(reply.as_bytes()).await;
            }
        }
    });
    Collector {
        base,
        up,
        attempts,
        delivered,
    }
}

/// A fresh, unique directory path under the system temp dir.
pub(crate) fn temp_dir(name: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    std::env::temp_dir().join(format!("rolly-tokio-{name}-{}-{nanos}", std::process::id()))
}

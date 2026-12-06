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

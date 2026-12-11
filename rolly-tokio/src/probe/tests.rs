use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use rolly::{Compression, OtlpHeaders};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::time::Instant;

use super::{check_all, EndpointCheck};
use crate::delivery;
use crate::test_http::{gunzip, header, read_request_with_headers, reply};

fn client(headers: OtlpHeaders) -> reqwest::Client {
    delivery::client(delivery::headers(&headers).unwrap()).unwrap()
}

/// Answer each request with the next status, repeating the last one.
/// Returns the base URL and a counter of requests.
async fn server(statuses: &'static [&'static str]) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let count = Arc::new(AtomicUsize::new(0));
    let seen = count.clone();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let n = seen.fetch_add(1, Ordering::SeqCst);
            let _ = read_request_with_headers(&mut stream).await;
            let status = statuses[n.min(statuses.len() - 1)];
            let _ = stream.write_all(&reply(status, "", b"")).await;
        }
    });
    (base, count)
}

fn only_traces(url: String) -> [Option<String>; 3] {
    [Some(url), None, None]
}

#[tokio::test]
async fn an_endpoint_that_answers_2xx_passes() {
    let (base, count) = server(&["200 OK"]).await;
    let urls = [
        Some(format!("{base}/v1/traces")),
        Some(format!("{base}/v1/logs")),
        Some(format!("{base}/v1/metrics")),
    ];
    check_all(
        &client(OtlpHeaders::new()),
        &urls,
        Compression::None,
        Duration::from_secs(2),
    )
    .await
    .unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn the_check_is_an_empty_export_with_the_configured_headers_and_gzip() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/logs", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let request = read_request_with_headers(&mut stream).await;
        stream.write_all(&reply("200 OK", "", b"")).await.unwrap();
        request
    });
    check_all(
        &client([("x-api-key", "secret")].into()),
        &[None, Some(url), None],
        Compression::Gzip,
        Duration::from_secs(2),
    )
    .await
    .unwrap();
    let (path, headers, body) = server.await.unwrap();
    assert_eq!(path, "/v1/logs");
    assert_eq!(header(&headers, "x-api-key"), Some("secret"));
    assert_eq!(
        header(&headers, "content-type"),
        Some("application/x-protobuf")
    );
    assert_eq!(header(&headers, "content-encoding"), Some("gzip"));
    assert!(gunzip(&body).is_empty());
}

#[tokio::test]
async fn a_rejecting_status_fails_at_once_naming_signal_and_status() {
    let (base, count) = server(&["401 Unauthorized"]).await;
    let started = Instant::now();
    let error = check_all(
        &client(OtlpHeaders::new()),
        &[None, None, Some(format!("{base}/v1/metrics"))],
        Compression::None,
        Duration::from_secs(5),
    )
    .await
    .unwrap_err();
    assert_eq!(error.signal(), "metrics");
    assert_eq!(error.check(), EndpointCheck::Status(401));
    assert_eq!(count.load(Ordering::SeqCst), 1, "401 is not retried");
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(
        error.to_string(),
        "metrics endpoint: answered an empty OTLP export with HTTP 401"
    );
}

#[tokio::test]
async fn a_2xx_other_than_200_fails_because_exports_would_fail() {
    // Exports count only 200 as delivered, so a 204 must not pass the check.
    let (base, count) = server(&["204 No Content"]).await;
    let error = check_all(
        &client(OtlpHeaders::new()),
        &only_traces(format!("{base}/v1/traces")),
        Compression::None,
        Duration::from_secs(5),
    )
    .await
    .unwrap_err();
    assert_eq!(error.check(), EndpointCheck::Status(204));
    assert_eq!(count.load(Ordering::SeqCst), 1, "204 is not retried");
}

#[tokio::test]
async fn a_host_only_a_proxy_can_resolve_passes() {
    // The proxy answers 200 for any request; `.invalid` never resolves
    // here (RFC 2606), so only the proxy can reach the collector.
    let (proxy, count) = server(&["200 OK"]).await;
    let client = reqwest::Client::builder()
        .proxy(reqwest::Proxy::http(&proxy).unwrap())
        .build()
        .unwrap();
    check_all(
        &client,
        &only_traces("http://collector.invalid:4318/v1/traces".into()),
        Compression::None,
        Duration::from_secs(2),
    )
    .await
    .unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn unavailable_statuses_are_retried_until_one_passes() {
    let (base, count) =
        server(&["503 Service Unavailable", "429 Too Many Requests", "200 OK"]).await;
    check_all(
        &client(OtlpHeaders::new()),
        &only_traces(format!("{base}/v1/traces")),
        Compression::None,
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn a_refused_connection_fails_the_connect_check_after_the_deadline() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/traces", listener.local_addr().unwrap());
    drop(listener);
    let started = Instant::now();
    let error = check_all(
        &client(OtlpHeaders::new()),
        &only_traces(url),
        Compression::None,
        Duration::from_millis(500),
    )
    .await
    .unwrap_err();
    assert_eq!(error.check(), EndpointCheck::Connect);
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(200),
        "retried: {elapsed:?}"
    );
    assert!(elapsed < Duration::from_secs(2), "bounded: {elapsed:?}");
}

#[tokio::test]
async fn an_unresolvable_host_fails_the_connect_check() {
    // `.invalid` never resolves (RFC 2606).
    let error = check_all(
        &client(OtlpHeaders::new()),
        &only_traces("http://collector.invalid:4318/v1/traces".into()),
        Compression::None,
        Duration::from_millis(300),
    )
    .await
    .unwrap_err();
    assert_eq!(error.check(), EndpointCheck::Connect);
}

#[tokio::test]
async fn https_to_a_plain_http_server_fails_the_tls_check_at_once() {
    // A plain HTTP server answers the TLS hello with an HTTP error.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("https://{}/v1/traces", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut hello = [0; 512];
            let _ = tokio::io::AsyncReadExt::read(&mut stream, &mut hello).await;
            let _ = stream
                .write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n")
                .await;
        }
    });
    let started = Instant::now();
    let error = check_all(
        &client(OtlpHeaders::new()),
        &only_traces(url),
        Compression::None,
        Duration::from_secs(5),
    )
    .await
    .unwrap_err();
    assert_eq!(error.check(), EndpointCheck::Tls);
    // A TLS failure does not change on retry; fail without waiting.
    assert!(started.elapsed() < Duration::from_secs(1), "not retried");
}

#[tokio::test]
async fn failures_never_echo_the_url() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let url = format!("http://user:secret@127.0.0.1:{port}/v1/traces?token=secret");
    let error = check_all(
        &client(OtlpHeaders::new()),
        &only_traces(url),
        Compression::None,
        Duration::from_millis(200),
    )
    .await
    .unwrap_err();
    let mut text = error.to_string();
    let mut cause = std::error::Error::source(&error);
    while let Some(error) = cause {
        text.push_str(&error.to_string());
        cause = error.source();
    }
    assert!(!text.contains("secret"), "{text}");
}

#[tokio::test]
async fn a_huge_startup_timeout_does_not_overflow() {
    let (base, _) = server(&["200 OK"]).await;
    check_all(
        &client(OtlpHeaders::new()),
        &only_traces(format!("{base}/v1/traces")),
        Compression::None,
        Duration::MAX,
    )
    .await
    .unwrap();
}

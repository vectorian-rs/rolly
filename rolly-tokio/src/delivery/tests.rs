use super::*;
use crate::test_http::{read_request, reply, OK};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::{io::AsyncWriteExt, net::TcpListener};

/// Serve one scripted response per connection and record each request.
async fn scripted(
    responses: Vec<Vec<u8>>,
    deadline: Duration,
) -> ((Outcome, Option<Instant>), Vec<(String, Vec<u8>, Instant)>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/metrics", listener.local_addr().unwrap());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        for response in responses {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (path, body) = read_request(&mut stream).await;
            tx.send((path, body, Instant::now())).unwrap();
            // An empty response closes the connection without replying.
            let _ = stream.write_all(&response).await;
        }
    });
    let result = upload(
        &client(HeaderMap::new()).unwrap(),
        &url,
        Bytes::from_static(b"payload"),
        Compression::None,
        deadline,
    )
    .await;
    server.abort();
    let mut requests = Vec::new();
    while let Ok(request) = rx.try_recv() {
        requests.push(request);
    }
    (result, requests)
}

#[tokio::test]
async fn retries_otlp_statuses_and_honors_retry_after() {
    let ((outcome, _), requests) = scripted(
        vec![
            reply("429 Too Many Requests", "Retry-After: 1\r\n", b""),
            reply("502 Bad Gateway", "Retry-After: 0\r\n", b""),
            reply("503 Service Unavailable", "Retry-After: 0\r\n", b""),
            OK.to_vec(),
        ],
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(outcome, Outcome::Delivered);
    assert_eq!(requests.len(), 4);
    assert!(requests[1].2 - requests[0].2 >= Duration::from_secs(1));
    assert!(requests
        .iter()
        .all(|(path, body, _)| path == "/v1/metrics" && body == b"payload"));
}

#[tokio::test]
async fn stops_after_bounded_retries() {
    let unavailable = reply("504 Gateway Timeout", "Retry-After: 0\r\n", b"");
    let ((outcome, _), requests) = scripted(vec![unavailable; 5], Duration::from_secs(5)).await;
    assert_eq!(outcome, Outcome::Http(StatusCode::GATEWAY_TIMEOUT));
    assert_eq!(requests.len(), 1 + BACKOFF.len());
}

#[test]
fn retry_after_supports_http_date() {
    let date = httpdate::fmt_http_date(SystemTime::now() + Duration::from_secs(60));
    let delay = parse_retry_after(&date).unwrap();
    assert!(delay > Duration::from_secs(58) && delay <= Duration::from_secs(60));
    assert_eq!(parse_retry_after("invalid"), None);
}

#[tokio::test]
async fn never_follows_redirects_or_retries_permanent_errors() {
    for (status, headers, expected) in [
        (
            "307 Temporary Redirect",
            "Location: /wrong\r\n",
            StatusCode::TEMPORARY_REDIRECT,
        ),
        ("401 Unauthorized", "", StatusCode::UNAUTHORIZED),
        (
            "500 Internal Server Error",
            "Retry-After: 0\r\n",
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
        ("204 No Content", "", StatusCode::NO_CONTENT),
    ] {
        let ((outcome, _), requests) = scripted(
            vec![reply(status, headers, b""), OK.to_vec()],
            Duration::from_secs(2),
        )
        .await;
        assert_eq!(outcome, Outcome::Http(expected));
        assert_eq!(requests.len(), 1, "{status}");
    }
}

#[tokio::test]
async fn sends_once_whatever_the_acknowledgment_says() {
    let response = |rejected, message: &str| {
        [
            &[
                0x0a,
                2 + 2 + message.len() as u8,
                0x08,
                rejected,
                0x12,
                message.len() as u8,
            ][..],
            message.as_bytes(),
        ]
        .concat()
    };
    let oversized = vec![0; MAX_RESPONSE_BYTES + 1];
    let truncated = b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nabc";
    for (name, first, expected) in [
        (
            "partial",
            reply("200 OK", "", &response(3, "details")),
            Outcome::PartialRejection(3),
        ),
        (
            "warning",
            reply("200 OK", "", &response(0, "details")),
            Outcome::Warning,
        ),
        (
            "malformed",
            reply("200 OK", "", &[0xff]),
            Outcome::Unconfirmed,
        ),
        (
            "oversized",
            reply("200 OK", "", &oversized),
            Outcome::Unconfirmed,
        ),
        ("truncated", truncated.to_vec(), Outcome::Unconfirmed),
    ] {
        let ((outcome, _), requests) =
            scripted(vec![first, OK.to_vec()], Duration::from_secs(2)).await;
        assert_eq!(outcome, expected, "{name}");
        assert_eq!(requests.len(), 1, "{name}");
    }
}

#[tokio::test]
async fn retries_a_disconnect_but_not_a_malformed_response() {
    let ((outcome, _), requests) =
        scripted(vec![Vec::new(), OK.to_vec()], Duration::from_secs(2)).await;
    assert_eq!(outcome, Outcome::Delivered);
    assert_eq!(requests.len(), 2);

    let ((outcome, _), requests) = scripted(
        vec![b"NOT HTTP\r\n\r\n".to_vec(), OK.to_vec()],
        Duration::from_secs(2),
    )
    .await;
    assert_eq!(outcome, Outcome::Transport);
    assert_eq!(requests.len(), 1);
}

#[tokio::test]
async fn will_not_retry_before_retry_after_even_to_fit_deadline() {
    let ((outcome, retry_at), requests) = scripted(
        vec![
            reply("504 Gateway Timeout", "Retry-After: 10\r\n", b""),
            OK.to_vec(),
        ],
        Duration::from_secs(2),
    )
    .await;
    assert_eq!(outcome, Outcome::Http(StatusCode::GATEWAY_TIMEOUT));
    // Counted from the response, not from when the caller looks at it.
    let wait = retry_at.unwrap() - Instant::now();
    assert!(wait > Duration::from_secs(9) && wait <= Duration::from_secs(10));
    assert_eq!(requests.len(), 1);
}

#[tokio::test]
async fn huge_retry_after_values_are_capped_not_overflowed() {
    for value in ["18446744073709551615", "Fri, 31 Dec 9999 23:59:59 GMT"] {
        let ((outcome, retry_at), requests) = scripted(
            vec![reply(
                "503 Service Unavailable",
                &format!("Retry-After: {value}\r\n"),
                b"",
            )],
            Duration::from_secs(2),
        )
        .await;
        assert_eq!(
            outcome,
            Outcome::Http(StatusCode::SERVICE_UNAVAILABLE),
            "{value}"
        );
        let wait = retry_at.unwrap() - Instant::now();
        assert!(wait > RETRY_AFTER_MAX - Duration::from_secs(60), "{value}");
        assert!(wait <= RETRY_AFTER_MAX, "{value}");
        assert_eq!(requests.len(), 1, "{value}");
    }
}

#[test]
fn verdicts_separate_answers_outages_and_other_failures() {
    use Verdict::*;
    let http = |code| Outcome::Http(StatusCode::from_u16(code).unwrap());
    for (outcome, verdict) in [
        (Outcome::Delivered, Taken),
        (Outcome::PartialRejection(1), Taken),
        (Outcome::Unconfirmed, Taken),
        (http(400), Refused),
        (http(413), Refused),
        (Outcome::Deadline, Unanswered),
        (Outcome::Disconnected, Unanswered),
        (http(429), Down),
        (http(503), Down),
        (Outcome::Unreachable, Down),
        (Outcome::ConnectFailed, Down),
        (http(401), Failed),
        (http(500), Failed),
        (Outcome::Tls, Failed),
        (Outcome::InvalidRequest, Failed),
        (Outcome::Transport, Failed),
    ] {
        assert_eq!(outcome.verdict(), verdict, "{outcome}");
    }
}

#[tokio::test]
async fn invalid_urls_and_tls_failures_are_not_retried() {
    let client = client(HeaderMap::new()).unwrap();
    let outcome = upload(
        &client,
        "localhost:4318/v1/metrics",
        Bytes::new(),
        Compression::None,
        Duration::from_secs(2),
    )
    .await
    .0;
    assert_eq!(outcome, Outcome::InvalidRequest);

    // A plain HTTP server cannot complete a TLS handshake.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let connections = Arc::new(AtomicUsize::new(0));
    let accepted = connections.clone();
    let server = tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            accepted.fetch_add(1, Ordering::SeqCst);
            let _ = stream.write_all(OK).await;
        }
    });
    let outcome = upload(
        &client,
        &format!("https://{addr}/v1/metrics"),
        Bytes::new(),
        Compression::None,
        Duration::from_secs(2),
    )
    .await
    .0;
    server.abort();
    assert_eq!(outcome, Outcome::Tls);
    assert_eq!(connections.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn refused_connections_are_retried_within_the_deadline() {
    let addr = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let start = Instant::now();
    let outcome = upload(
        &client(HeaderMap::new()).unwrap(),
        &format!("http://{addr}/v1/metrics"),
        Bytes::new(),
        Compression::None,
        Duration::from_millis(400),
    )
    .await
    .0;
    assert_eq!(outcome, Outcome::Unreachable);
    // One retry after 100-150 ms fits; the next 400-600 ms delay does not.
    assert!(start.elapsed() >= BACKOFF[0]);
    assert!(start.elapsed() < Duration::from_millis(400));
}

#[tokio::test]
async fn silent_collector_hits_the_deadline() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/metrics", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        read_request(&mut stream).await;
        std::future::pending::<()>().await;
    });
    let outcome = upload(
        &client(HeaderMap::new()).unwrap(),
        &url,
        Bytes::new(),
        Compression::None,
        Duration::from_millis(300),
    )
    .await
    .0;
    server.abort();
    assert_eq!(outcome, Outcome::Deadline);
}

#[tokio::test]
async fn stalled_acknowledgment_after_a_retry_is_unconfirmed() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/metrics", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut first, _) = listener.accept().await.unwrap();
        read_request(&mut first).await;
        first
            .write_all(&reply("503 Service Unavailable", "Retry-After: 0\r\n", b""))
            .await
            .unwrap();
        let (mut stalled, _) = listener.accept().await.unwrap();
        read_request(&mut stalled).await;
        stalled
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n")
            .await
            .unwrap();
        std::future::pending::<()>().await;
    });
    let outcome = timeout(
        Duration::from_secs(3),
        upload(
            &client(HeaderMap::new()).unwrap(),
            &url,
            Bytes::new(),
            Compression::None,
            Duration::from_millis(300),
        ),
    )
    .await
    .unwrap()
    .0;
    server.abort();
    assert_eq!(outcome, Outcome::Unconfirmed);
}

#[test]
fn headers_accept_tokens_and_mark_values_sensitive() {
    let map = headers(&[
        ("X-Api-Key".into(), "secret-token".into()),
        ("authorization".into(), "Bearer abc".into()),
        ("x-multi".into(), "1".into()),
        ("x-multi".into(), "2".into()),
    ])
    .unwrap();
    assert_eq!(map["x-api-key"], "secret-token");
    assert!(map["x-api-key"].is_sensitive());
    assert_eq!(map.get_all("x-multi").iter().count(), 2);
    assert!(!format!("{map:?}").contains("secret-token"));
}

#[test]
fn headers_reject_bad_names_reserved_names_and_control_characters() {
    for (name, value) in [
        ("bad name", "secret-token"),
        ("", "secret-token"),
        ("Content-Type", "text/plain"),
        ("content-encoding", "br"),
        ("Host", "example"),
        ("x-api-key", "secret\r\ntoken"),
    ] {
        let error = headers(&[(name.into(), value.into())]).unwrap_err();
        assert!(!error.contains("secret"), "{error}");
    }
}

/// Answer `responses` in turn and return each request's headers and body.
async fn record_upload(
    responses: Vec<Vec<u8>>,
    configured: &[(String, String)],
    compression: Compression,
) -> (Outcome, Vec<(Vec<(String, String)>, Vec<u8>)>) {
    use crate::test_http::read_request_with_headers;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/traces", listener.local_addr().unwrap());
    let count = responses.len();
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for response in responses {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (_, headers, body) = read_request_with_headers(&mut stream).await;
            requests.push((headers, body));
            stream.write_all(&response).await.unwrap();
        }
        requests
    });
    let client = client(headers(configured).unwrap()).unwrap();
    let payload = Bytes::from(b"payload ".repeat(1000));
    let (outcome, _) = upload(&client, &url, payload, compression, Duration::from_secs(5)).await;
    let requests = server.await.unwrap();
    assert_eq!(requests.len(), count);
    (outcome, requests)
}

#[tokio::test]
async fn gzip_upload_compresses_once_and_sends_configured_headers_on_every_attempt() {
    use crate::test_http::{gunzip, header};

    let configured = [("x-api-key".to_string(), "secret-token".to_string())];
    let (outcome, requests) = record_upload(
        vec![
            reply("503 Service Unavailable", "Retry-After: 0\r\n", b""),
            OK.to_vec(),
        ],
        &configured,
        Compression::Gzip,
    )
    .await;
    assert_eq!(outcome, Outcome::Delivered);
    for (headers, body) in &requests {
        assert_eq!(header(headers, "x-api-key"), Some("secret-token"));
        assert_eq!(header(headers, "content-encoding"), Some("gzip"));
        assert_eq!(
            header(headers, "content-type"),
            Some("application/x-protobuf")
        );
        assert!(body.len() < 1000, "compressed to {} bytes", body.len());
        assert_eq!(gunzip(body), b"payload ".repeat(1000));
    }
    // A retry resends the same compressed bytes.
    assert_eq!(requests[0].1, requests[1].1);
}

#[tokio::test]
async fn uncompressed_upload_sends_no_content_encoding() {
    use crate::test_http::header;

    let (outcome, requests) = record_upload(vec![OK.to_vec()], &[], Compression::None).await;
    assert_eq!(outcome, Outcome::Delivered);
    let (headers, body) = &requests[0];
    assert_eq!(header(headers, "content-encoding"), None);
    assert_eq!(body, &b"payload ".repeat(1000));
}

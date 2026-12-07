use std::error::Error;
use std::io;
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use reqwest::{header::RETRY_AFTER, StatusCode};
use tokio::time::{sleep, timeout, Instant};

use crate::ack::{self, Ack};

const BACKOFF: [Duration; 3] = [
    Duration::from_millis(100),
    Duration::from_millis(400),
    Duration::from_millis(1600),
];
const MAX_RESPONSE_BYTES: usize = 64 * 1024;

/// Result of one export, after any retries. Every variant has a stable
/// description that never includes the URL or collector-provided text.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// HTTP 200 with an empty or clean acknowledgment.
    Delivered,
    /// HTTP 200: everything accepted, with a collector warning.
    Warning,
    /// HTTP 200: the collector rejected this many items and kept the rest.
    PartialRejection(i64),
    /// HTTP 200 whose acknowledgment was malformed, truncated, oversized or
    /// not received in time. The collector may have accepted the batch.
    Unconfirmed,
    /// Any other HTTP status. Redirects are not followed.
    Http(StatusCode),
    /// The request could not be built, e.g. an invalid endpoint URL.
    InvalidRequest,
    /// TLS handshake or certificate validation failed.
    Tls,
    /// The connection was refused, reset or timed out while connecting.
    Unreachable,
    /// The connection closed after the request was sent, before a response.
    Disconnected,
    /// Could not connect for another reason, e.g. DNS resolution.
    ConnectFailed,
    /// Any other failure without an HTTP response, e.g. a malformed response.
    Transport,
    /// No response arrived within the export deadline.
    Deadline,
}

impl Outcome {
    /// Only explicitly transient failures are retried. A retry after
    /// `Disconnected` can duplicate data the collector already received.
    fn retryable(&self) -> bool {
        match self {
            Self::Http(status) => matches!(status.as_u16(), 429 | 502 | 503 | 504),
            Self::Unreachable | Self::Disconnected => true,
            _ => false,
        }
    }
}

impl Outcome {
    /// Worth keeping on disk to try again later: the collector looked
    /// unavailable rather than rejecting the data.
    pub(crate) fn spillable(&self) -> bool {
        self.retryable() || *self == Self::Deadline
    }

    /// The collector took the data or refused it as data it can never
    /// accept, so sending it again cannot help. Other failures, such as
    /// authentication or TLS errors, say nothing about the data.
    pub(crate) fn settled(&self) -> bool {
        matches!(
            self,
            Self::Delivered | Self::Warning | Self::PartialRejection(_) | Self::Unconfirmed
        ) || self.rejected_request()
    }

    /// The HTTP request was rejected as invalid or too large. For a merged
    /// replay this says nothing about whether each original batch would fit.
    pub(crate) fn rejected_request(&self) -> bool {
        matches!(self, Self::Http(status) if matches!(status.as_u16(), 400 | 413))
    }
}

impl From<Ack> for Outcome {
    fn from(ack: Ack) -> Self {
        match ack {
            Ack::Accepted => Self::Delivered,
            Ack::Warning => Self::Warning,
            Ack::PartialRejection(count) => Self::PartialRejection(count),
            Ack::Invalid => Self::Unconfirmed,
        }
    }
}

pub(crate) fn client() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()
        .map_err(reqwest::Error::without_url)
}

/// Send one export, retrying transient failures within `deadline`. Also
/// returns the delay the server asked for on the last failure, if any.
pub(crate) async fn upload(
    client: &reqwest::Client,
    url: &str,
    data: Bytes,
    deadline: Duration,
) -> (Outcome, Duration) {
    let start = Instant::now();
    // After a 200, running out of time leaves delivery unconfirmed.
    let mut answered = false;
    let mut last_retry_after = None;
    let result = timeout(deadline, async {
        let mut backoffs = BACKOFF.into_iter();
        loop {
            let (failure, retry_after) = match client
                .post(url)
                .header("Content-Type", "application/x-protobuf")
                .body(data.clone())
                .send()
                .await
            {
                Ok(response) if response.status() == StatusCode::OK => {
                    // Never resend after a 200, whatever the acknowledgment says.
                    answered = true;
                    return read_acknowledgment(response).await.into();
                }
                Ok(response) => (Outcome::Http(response.status()), retry_after(&response)),
                Err(error) => (transport_failure(&error), None),
            };
            last_retry_after = retry_after;
            let Some(backoff) = backoffs.next().filter(|_| failure.retryable()) else {
                return failure;
            };
            let delay = retry_after.unwrap_or_else(|| {
                // Add jitter only to our fallback, not to a server-supplied delay.
                backoff
                    + Duration::from_millis(rand::random_range(0..=backoff.as_millis() as u64 / 2))
            });
            // Never retry before the server asked; stop if that won't fit.
            if delay >= deadline.saturating_sub(start.elapsed()) {
                return failure;
            }
            sleep(delay).await;
        }
    })
    .await;
    let outcome = result.unwrap_or(if answered {
        Outcome::Unconfirmed
    } else {
        Outcome::Deadline
    });
    (outcome, last_retry_after.unwrap_or_default())
}

fn retry_after(response: &reqwest::Response) -> Option<Duration> {
    parse_retry_after(response.headers().get(RETRY_AFTER)?.to_str().ok()?)
}

fn parse_retry_after(value: &str) -> Option<Duration> {
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let date = httpdate::parse_http_date(value).ok()?;
    Some(date.duration_since(SystemTime::now()).unwrap_or_default())
}

/// Read a 200 body of at most 64 KiB. A truncated or oversized body is an
/// invalid acknowledgment.
async fn read_acknowledgment(mut response: reqwest::Response) -> Ack {
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) if chunk.len() <= MAX_RESPONSE_BYTES - body.len() => {
                body.extend_from_slice(&chunk);
            }
            Ok(None) => return ack::parse(&body),
            _ => return Ack::Invalid,
        }
    }
}

/// Classify a request that got no HTTP response. Failures not known to be
/// transient map to outcomes that are not retried.
fn transport_failure(error: &reqwest::Error) -> Outcome {
    use io::ErrorKind::*;

    if error.is_builder() {
        return Outcome::InvalidRequest;
    }
    let has_io_error = |kinds: &[io::ErrorKind]| {
        causes(error).any(|cause| {
            cause
                .downcast_ref::<io::Error>()
                .is_some_and(|io| kinds.contains(&io.kind()))
        })
    };
    if error.is_connect() {
        // The TLS stream reports handshake and certificate errors as InvalidData.
        if has_io_error(&[InvalidData]) {
            Outcome::Tls
        } else if has_io_error(&[
            ConnectionRefused,
            ConnectionReset,
            ConnectionAborted,
            TimedOut,
        ]) {
            Outcome::Unreachable
        } else {
            Outcome::ConnectFailed
        }
    } else if has_io_error(&[
        ConnectionReset,
        ConnectionAborted,
        BrokenPipe,
        UnexpectedEof,
    ]) || causes(error).any(|cause| {
        // The peer closed the connection cleanly before responding.
        cause
            .downcast_ref::<hyper::Error>()
            .is_some_and(hyper::Error::is_incomplete_message)
    }) {
        Outcome::Disconnected
    } else {
        Outcome::Transport
    }
}

fn causes(error: &reqwest::Error) -> impl Iterator<Item = &(dyn Error + 'static)> {
    std::iter::successors(error.source(), |&cause| {
        match cause.downcast_ref::<io::Error>() {
            // io::Error::source() skips the error it wraps; step into it.
            Some(io) => io.get_ref().map(|inner| inner as &(dyn Error + 'static)),
            None => cause.source(),
        }
    })
}

impl std::fmt::Display for Outcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Delivered => f.write_str("delivered"),
            Self::Warning => f.write_str("collector accepted the batch with a warning"),
            Self::PartialRejection(count) => write!(
                f,
                "collector partially rejected the batch ({count} rejected)"
            ),
            Self::Unconfirmed => {
                f.write_str("delivery unconfirmed: invalid or incomplete OTLP acknowledgment")
            }
            Self::Http(status) => write!(f, "HTTP {}", status.as_u16()),
            Self::InvalidRequest => f.write_str("invalid request, check the endpoint URL"),
            Self::Tls => f.write_str("TLS handshake or certificate validation failed"),
            Self::Unreachable => f.write_str("connection refused, reset or timed out"),
            Self::Disconnected => f.write_str("connection closed before a response"),
            Self::ConnectFailed => f.write_str("could not connect"),
            Self::Transport => f.write_str("HTTP transport error"),
            Self::Deadline => f.write_str("export deadline exceeded"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_http::{read_request, reply, OK};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::{io::AsyncWriteExt, net::TcpListener};

    /// Serve one scripted response per connection and record each request.
    async fn scripted(
        responses: Vec<Vec<u8>>,
        deadline: Duration,
    ) -> ((Outcome, Duration), Vec<(String, Vec<u8>, Instant)>) {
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
            &client().unwrap(),
            &url,
            Bytes::from_static(b"payload"),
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
        let ((outcome, retry_after), requests) = scripted(
            vec![
                reply("504 Gateway Timeout", "Retry-After: 10\r\n", b""),
                OK.to_vec(),
            ],
            Duration::from_secs(2),
        )
        .await;
        assert_eq!(outcome, Outcome::Http(StatusCode::GATEWAY_TIMEOUT));
        assert_eq!(retry_after, Duration::from_secs(10));
        assert_eq!(requests.len(), 1);
    }

    #[tokio::test]
    async fn invalid_urls_and_tls_failures_are_not_retried() {
        let client = client().unwrap();
        let outcome = upload(
            &client,
            "localhost:4318/v1/metrics",
            Bytes::new(),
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
            &client().unwrap(),
            &format!("http://{addr}/v1/metrics"),
            Bytes::new(),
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
            &client().unwrap(),
            &url,
            Bytes::new(),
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
                &client().unwrap(),
                &url,
                Bytes::new(),
                Duration::from_millis(300),
            ),
        )
        .await
        .unwrap()
        .0;
        server.abort();
        assert_eq!(outcome, Outcome::Unconfirmed);
    }
}

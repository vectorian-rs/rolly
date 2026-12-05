use std::time::{Duration, SystemTime};

use bytes::{Bytes, BytesMut};
use prost::Message;
use reqwest::{header::RETRY_AFTER, StatusCode};
use tokio::time::{sleep, timeout, Instant};

const BACKOFF: [Duration; 3] = [
    Duration::from_millis(100),
    Duration::from_millis(400),
    Duration::from_millis(1600),
];
const MAX_RESPONSE_BYTES: usize = 64 * 1024;

// The response schema is identical for traces, logs, and metrics.
#[derive(Clone, PartialEq, Message)]
struct ExportResponse {
    #[prost(message, optional, tag = "1")]
    partial_success: Option<PartialSuccess>,
}

#[derive(Clone, PartialEq, Message)]
struct PartialSuccess {
    #[prost(int64, tag = "1")]
    rejected: i64,
    #[prost(string, tag = "2")]
    message: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Delivered,
    CollectorWarning,
    PartialRejection(i64),
    InvalidResponse,
    Http(StatusCode),
    Transport,
    Deadline,
}

pub(crate) fn client() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()
        .map_err(reqwest::Error::without_url)
}

pub(crate) async fn upload(
    client: &reqwest::Client,
    url: &str,
    data: Bytes,
    deadline: Duration,
) -> Outcome {
    timeout(deadline, async {
        let start = Instant::now();
        for backoff in BACKOFF.into_iter().map(Some).chain([None]) {
            let (failure, retryable, retry_after) = match client
                .post(url)
                .header("Content-Type", "application/x-protobuf")
                .body(data.clone())
                .send()
                .await
            {
                Ok(response) if response.status() == StatusCode::OK => {
                    return decode_response(response).await;
                }
                Ok(response) => {
                    let status = response.status();
                    let retryable = matches!(status.as_u16(), 429 | 502 | 503 | 504);
                    let retry_after = response
                        .headers()
                        .get(RETRY_AFTER)
                        .and_then(|value| value.to_str().ok())
                        .and_then(parse_retry_after);
                    (Outcome::Http(status), retryable, retry_after)
                }
                // No HTTP response: retry connection failures and disconnects.
                Err(error) => (
                    Outcome::Transport,
                    error.is_connect() || error.is_request(),
                    None,
                ),
            };
            let Some(backoff) = backoff.filter(|_| retryable) else {
                return failure;
            };
            let delay = retry_after.unwrap_or_else(|| {
                // Add jitter only to our fallback, not to a server-supplied delay.
                backoff
                    + Duration::from_millis(rand::random_range(0..=backoff.as_millis() as u64 / 2))
            });
            if delay >= deadline.saturating_sub(start.elapsed()) {
                return Outcome::Deadline;
            }
            sleep(delay).await;
        }
        unreachable!("last attempt has no retry delay")
    })
    .await
    .unwrap_or(Outcome::Deadline)
}

fn parse_retry_after(value: &str) -> Option<Duration> {
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let date = httpdate::parse_http_date(value).ok()?;
    Some(date.duration_since(SystemTime::now()).unwrap_or_default())
}

async fn decode_response(mut response: reqwest::Response) -> Outcome {
    let mut body = BytesMut::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) if chunk.len() <= MAX_RESPONSE_BYTES - body.len() => {
                body.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            _ => return Outcome::InvalidResponse,
        }
    }
    match ExportResponse::decode(body.freeze()) {
        Ok(response) => match response.partial_success {
            Some(partial) if partial.rejected > 0 => Outcome::PartialRejection(partial.rejected),
            Some(partial) if partial.rejected < 0 => Outcome::InvalidResponse,
            Some(partial) if !partial.message.is_empty() => Outcome::CollectorWarning,
            _ => Outcome::Delivered,
        },
        Err(_) => Outcome::InvalidResponse,
    }
}

impl std::fmt::Display for Outcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Delivered => f.write_str("delivered"),
            Self::CollectorWarning => f.write_str("collector accepted the batch with a warning"),
            Self::PartialRejection(count) => write!(
                f,
                "collector partially rejected the batch ({count} rejected)"
            ),
            Self::InvalidResponse => f.write_str("invalid or incomplete OTLP response"),
            Self::Http(status) => write!(f, "HTTP {}", status.as_u16()),
            Self::Transport => f.write_str("HTTP transport error"),
            Self::Deadline => f.write_str("export deadline exceeded"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_http::{read_request, OK};
    use tokio::{io::AsyncWriteExt, net::TcpListener};

    async fn scripted(
        responses: Vec<Vec<u8>>,
        deadline: Duration,
    ) -> (Outcome, Vec<(String, Vec<u8>, Instant)>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1/metrics", listener.local_addr().unwrap());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let server = tokio::spawn(async move {
            for response in responses {
                let (mut stream, _) = listener.accept().await.unwrap();
                let (path, body) = read_request(&mut stream).await;
                tx.send((path, body, Instant::now())).unwrap();
                stream.write_all(&response).await.unwrap();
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

    fn reply(status: &str, headers: &str, body: &[u8]) -> Vec<u8> {
        let mut response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/x-protobuf\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n",
            body.len(),
        ).into_bytes();
        response.extend_from_slice(body);
        response
    }

    #[tokio::test]
    async fn retries_otlp_statuses_and_honors_retry_after() {
        let (outcome, requests) = scripted(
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
                "",
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
            ("204 No Content", "", StatusCode::NO_CONTENT),
        ] {
            let (outcome, requests) = scripted(
                vec![reply(status, headers, b""), OK.to_vec()],
                Duration::from_secs(2),
            )
            .await;
            assert_eq!(outcome, Outcome::Http(expected));
            assert_eq!(requests.len(), 1);
        }
    }

    #[tokio::test]
    async fn distinguishes_partial_success_warnings_and_malformed_replies_without_retrying() {
        let response = |rejected| {
            ExportResponse {
                partial_success: Some(PartialSuccess {
                    rejected,
                    message: "details".into(),
                }),
            }
            .encode_to_vec()
        };
        for (body, expected) in [
            (response(3), Outcome::PartialRejection(3)),
            (response(0), Outcome::CollectorWarning),
            (vec![0xff], Outcome::InvalidResponse),
        ] {
            let (outcome, requests) = scripted(
                vec![reply("200 OK", "", &body), OK.to_vec()],
                Duration::from_secs(2),
            )
            .await;
            assert_eq!(outcome, expected);
            assert_eq!(requests.len(), 1);
        }
    }

    #[tokio::test]
    async fn will_not_retry_before_retry_after_even_to_fit_deadline() {
        let (outcome, requests) = scripted(
            vec![
                reply("504 Gateway Timeout", "Retry-After: 10\r\n", b""),
                OK.to_vec(),
            ],
            Duration::from_secs(2),
        )
        .await;
        assert_eq!(outcome, Outcome::Deadline);
        assert_eq!(requests.len(), 1);
    }

    #[tokio::test]
    async fn deadline_includes_retry_and_reading_the_success_body() {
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
        .unwrap();
        server.abort();
        assert_eq!(outcome, Outcome::Deadline);
    }
}

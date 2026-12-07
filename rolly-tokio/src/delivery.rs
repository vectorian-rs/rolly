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
mod tests;

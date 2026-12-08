use std::error::Error;
use std::io::{self, Write};
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, CONTENT_ENCODING, RETRY_AFTER};
use reqwest::StatusCode;
use rolly::Compression;
use tokio::time::{sleep, timeout, Instant};

use crate::ack::{self, Ack};

const BACKOFF: [Duration; 3] = [
    Duration::from_millis(100),
    Duration::from_millis(400),
    Duration::from_millis(1600),
];
const MAX_RESPONSE_BYTES: usize = 64 * 1024;
/// Longest server-requested wait honored before trying again.
const RETRY_AFTER_MAX: Duration = Duration::from_secs(60 * 60);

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

    /// What this outcome says about the collector and the data.
    pub(crate) fn verdict(&self) -> Verdict {
        match self {
            Self::Delivered | Self::Warning | Self::PartialRejection(_) | Self::Unconfirmed => {
                Verdict::Taken
            }
            Self::Http(status) if matches!(status.as_u16(), 400 | 413) => Verdict::Refused,
            Self::Deadline | Self::Disconnected => Verdict::Unanswered,
            Self::ConnectFailed => Verdict::Down,
            outcome if outcome.retryable() => Verdict::Down,
            _ => Verdict::Failed,
        }
    }
}

/// What an [`Outcome`] says about the collector and the data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// The collector took the data, or refused part of it for good.
    Taken,
    /// The request was rejected as invalid or too large (HTTP 400 or 413).
    /// For a merged replay this says nothing about each original batch.
    Refused,
    /// No answer came: the deadline passed, or the connection closed after
    /// the request was sent. The collector may have the data, and a smaller
    /// request may get through.
    Unanswered,
    /// The collector looked unavailable: HTTP 429, 502, 503 or 504, or no
    /// connection, including a failed DNS lookup.
    Down,
    /// Any other failure, such as an authentication, TLS or server error.
    /// It says nothing about the data, and the collector is not down.
    Failed,
}

impl Verdict {
    /// Worth keeping on disk to try again later.
    pub(crate) fn spillable(self) -> bool {
        matches!(self, Self::Unanswered | Self::Down)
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

/// Headers the exporter sets itself; a configured value would corrupt the request.
const RESERVED_HEADERS: [&str; 6] = [
    "connection",
    "content-encoding",
    "content-length",
    "content-type",
    "host",
    "transfer-encoding",
];

/// Validate configured headers. Values are marked sensitive so the HTTP
/// stack never indexes or prints them. Errors never include a value.
pub(crate) fn headers(headers: &[(String, String)]) -> Result<HeaderMap, &'static str> {
    let mut map = HeaderMap::with_capacity(headers.len());
    for (name, value) in headers {
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| "OTLP header names must be HTTP tokens")?;
        if RESERVED_HEADERS.contains(&name.as_str()) {
            return Err("OTLP headers cannot set connection, content or host headers");
        }
        let mut value = HeaderValue::from_bytes(value.as_bytes())
            .map_err(|_| "OTLP header values must not contain control characters")?;
        value.set_sensitive(true);
        map.append(name, value);
    }
    Ok(map)
}

/// An HTTP client that sends `headers` with every request.
pub(crate) fn client(headers: HeaderMap) -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .default_headers(headers)
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()
        .map_err(reqwest::Error::without_url)
}

/// Gzip `data` on the blocking pool, since a large batch would stall a
/// runtime worker. Falls back to the current thread if the pool is gone.
pub(crate) async fn gzip(data: Bytes) -> Bytes {
    let input = data.clone();
    match tokio::task::spawn_blocking(move || gzip_now(&input)).await {
        Ok(compressed) => compressed,
        Err(_) => gzip_now(&data),
    }
}

fn gzip_now(data: &[u8]) -> Bytes {
    let mut encoder = flate2::write::GzEncoder::new(
        Vec::with_capacity(data.len() / 4 + 32),
        flate2::Compression::default(),
    );
    // Writing to a Vec cannot fail.
    encoder.write_all(data).expect("gzip into memory");
    Bytes::from(encoder.finish().expect("gzip into memory"))
}

/// Send one export, retrying transient failures within `deadline`. Also
/// returns the time before which the server asked not to try again, from
/// its last failed response, if it asked, at most an hour after it.
///
/// The body is compressed once, within the deadline, and every attempt
/// sends the same compressed bytes. If compression uses up the deadline, no
/// request is sent and the outcome is [`Outcome::Deadline`].
pub(crate) async fn upload(
    client: &reqwest::Client,
    url: &str,
    data: Bytes,
    compression: Compression,
    deadline: Duration,
) -> (Outcome, Option<Instant>) {
    let gzip = compression == Compression::Gzip;
    let start = Instant::now();
    let data = if gzip { self::gzip(data).await } else { data };
    // After a 200, running out of time leaves delivery unconfirmed.
    let mut answered = false;
    let mut retry_at = None;
    let result = timeout(deadline.saturating_sub(start.elapsed()), async {
        let mut backoffs = BACKOFF.into_iter();
        loop {
            let mut request = client
                .post(url)
                .header("Content-Type", "application/x-protobuf");
            if gzip {
                request = request.header(CONTENT_ENCODING, "gzip");
            }
            let (failure, retry_after) = match request.body(data.clone()).send().await {
                Ok(response) if response.status() == StatusCode::OK => {
                    // Never resend after a 200, whatever the acknowledgment says.
                    answered = true;
                    return read_acknowledgment(response).await.into();
                }
                Ok(response) => (Outcome::Http(response.status()), retry_after(&response)),
                Err(error) => (transport_failure(&error), None),
            };
            // Bounded first: a huge Retry-After would overflow the Instant.
            retry_at = retry_after.map(|delay| Instant::now() + delay.min(RETRY_AFTER_MAX));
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
    (outcome, retry_at)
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

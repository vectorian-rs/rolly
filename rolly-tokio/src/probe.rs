//! Startup checks: each configured endpoint must resolve, accept a TCP
//! connection, complete TLS for `https`, and answer an empty OTLP export
//! with 2xx before the exporter starts. The export request itself opens the
//! connection, so a check adds one request per signal and no extra
//! connections.

use std::error::Error;
use std::fmt;
use std::io;
use std::time::Duration;

use bytes::Bytes;
use reqwest::header::CONTENT_ENCODING;
use reqwest::Url;
use rolly::Compression;
use tokio::net::lookup_host;
use tokio::time::{sleep, timeout_at, Instant};

use crate::delivery::{self, Outcome};

/// The check an endpoint failed when the exporter started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum EndpointCheck {
    /// The URL is not an `http://` or `https://` URL with a host and no
    /// fragment.
    Url,
    /// The host name did not resolve.
    Dns,
    /// No TCP connection could be opened: refused, reset, unreachable.
    Tcp,
    /// The TLS handshake failed (`https` only).
    Tls,
    /// No HTTP response arrived before the startup deadline, or the
    /// request failed for another reason.
    Http,
    /// The endpoint answered an empty OTLP export with this non-2xx status.
    Status(u16),
}

impl fmt::Display for EndpointCheck {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Url => {
                f.write_str("invalid URL: expected http:// or https:// with a host and no fragment")
            }
            Self::Dns => f.write_str("DNS lookup failed"),
            Self::Tcp => f.write_str("TCP connection failed"),
            Self::Tls => f.write_str("TLS handshake failed"),
            Self::Http => f.write_str("HTTP request failed"),
            Self::Status(status) => write!(f, "answered an empty OTLP export with HTTP {status}"),
        }
    }
}

/// A configured endpoint failed its startup checks. The message names the
/// signal and the failed check, never the URL, which may hold credentials.
#[derive(Debug)]
pub struct EndpointError {
    signal: &'static str,
    check: EndpointCheck,
    source: Option<Box<dyn Error + Send + Sync>>,
}

impl EndpointError {
    /// `"traces"`, `"logs"` or `"metrics"`.
    pub fn signal(&self) -> &'static str {
        self.signal
    }

    /// The check that failed.
    pub fn check(&self) -> EndpointCheck {
        self.check
    }
}

impl fmt::Display for EndpointError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} endpoint: {}", self.signal, self.check)
    }
}

impl Error for EndpointError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.source
            .as_deref()
            .map(|error| error as &(dyn Error + 'static))
    }
}

const SIGNALS: [&str; 3] = ["traces", "logs", "metrics"];
const FIRST_BACKOFF: Duration = Duration::from_millis(100);
const MAX_BACKOFF: Duration = Duration::from_secs(1);

/// Check every configured URL (traces, logs, metrics order) concurrently,
/// retrying transient failures until `timeout` has passed. Returns the
/// first failure in signal order.
pub(crate) async fn check_all(
    client: &reqwest::Client,
    urls: &[Option<String>; 3],
    compression: Compression,
    timeout: Duration,
) -> Result<(), EndpointError> {
    // An empty body is a valid, empty OTLP export request for every signal.
    let body = match compression {
        Compression::Gzip => delivery::gzip_now(&[]),
        _ => Bytes::new(),
    };
    let gzipped = matches!(compression, Compression::Gzip);
    let deadline = Instant::now()
        .checked_add(timeout)
        .unwrap_or_else(far_future);
    let check = |signal: usize| {
        let body = body.clone();
        async move {
            match &urls[signal] {
                Some(url) => check(client, SIGNALS[signal], url, body, gzipped, deadline).await,
                None => Ok(()),
            }
        }
    };
    let (traces, logs, metrics) = tokio::join!(check(0), check(1), check(2));
    traces.and(logs).and(metrics)
}

async fn check(
    client: &reqwest::Client,
    signal: &'static str,
    url: &str,
    body: Bytes,
    gzipped: bool,
    deadline: Instant,
) -> Result<(), EndpointError> {
    let error = |check, source: Option<Box<dyn Error + Send + Sync>>| EndpointError {
        signal,
        check,
        source,
    };
    let Some(url) = parse(url) else {
        return Err(error(EndpointCheck::Url, None));
    };
    let mut backoff = FIRST_BACKOFF;
    loop {
        let (check, source) = match attempt(client, &url, body.clone(), gzipped, deadline).await {
            Ok(()) => return Ok(()),
            Err(failure) => failure,
        };
        let retry = match check {
            EndpointCheck::Status(status) => matches!(status, 429 | 502 | 503 | 504),
            EndpointCheck::Url => false,
            _ => true,
        };
        let now = Instant::now();
        if !retry || deadline.saturating_duration_since(now) <= backoff {
            return Err(error(check, source));
        }
        sleep(backoff).await;
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

type Failure = (EndpointCheck, Option<Box<dyn Error + Send + Sync>>);

/// One pass: resolve the host, then send an empty export, which opens the
/// TCP connection and, for `https`, the TLS session. Bounded by `deadline`.
async fn attempt(
    client: &reqwest::Client,
    url: &Url,
    body: Bytes,
    gzipped: bool,
    deadline: Instant,
) -> Result<(), Failure> {
    let host = url.host_str().unwrap_or_default();
    // IPv6 literals keep their brackets in the URL but not in a lookup.
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let port = url.port_or_known_default().unwrap_or(80);
    let resolved = step(EndpointCheck::Dns, deadline, lookup_host((host, port))).await?;
    if resolved.count() == 0 {
        return Err((EndpointCheck::Dns, None));
    }

    let mut request = client
        .post(url.clone())
        .header("Content-Type", "application/x-protobuf")
        .body(body);
    if gzipped {
        request = request.header(CONTENT_ENCODING, "gzip");
    }
    let response = match timeout_at(deadline, request.send()).await {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => {
            let check = match delivery::transport_failure(&error) {
                Outcome::Tls => EndpointCheck::Tls,
                Outcome::Unreachable | Outcome::ConnectFailed => EndpointCheck::Tcp,
                _ => EndpointCheck::Http,
            };
            return Err((check, Some(Box::new(error.without_url()))));
        }
        Err(_) => return Err((EndpointCheck::Http, Some(Box::new(timed_out())))),
    };
    let status = response.status();
    if status.is_success() {
        Ok(())
    } else {
        Err((EndpointCheck::Status(status.as_u16()), None))
    }
}

/// Run one network step before `deadline`, labelling its failure.
async fn step<T>(
    check: EndpointCheck,
    deadline: Instant,
    future: impl std::future::Future<Output = io::Result<T>>,
) -> Result<T, Failure> {
    match timeout_at(deadline, future).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err((check, Some(Box::new(error)))),
        Err(_) => Err((check, Some(Box::new(timed_out())))),
    }
}

/// An `http` or `https` URL with a host and no fragment.
fn parse(url: &str) -> Option<Url> {
    let url = Url::parse(url).ok()?;
    let usable = matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some_and(|host| !host.is_empty())
        && url.fragment().is_none();
    usable.then_some(url)
}

fn timed_out() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "startup timeout elapsed")
}

/// A deadline that never arrives in practice, for timeouts too large to add
/// to the current instant.
fn far_future() -> Instant {
    Instant::now() + Duration::from_secs(60 * 60 * 24 * 365)
}

#[cfg(test)]
mod tests;

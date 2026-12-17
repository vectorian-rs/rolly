//! Classify collector responses and transport failures without exposing URLs or response text.
//!
//! A verdict is not a storage operation. The live worker and replay worker apply it
//! differently; cumulative snapshots never go to disk.
//!
//! | Verdict | Ordinary live batch | Spooled records |
//! | --- | --- | --- |
//! | Taken | No spill | Consume |
//! | Refused | No spill | Consume a single record; split a merged request |
//! | Unanswered | May spill | Retain; split a merged request |
//! | Down | May spill | Retain and back off |
//! | Failed | No spill | Retain and back off |

use std::error::Error;
use std::io;

use reqwest::StatusCode;
use rolly::__private::Ack;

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
    /// Compressing the body used up the export deadline; nothing was sent.
    /// Says nothing about the collector.
    CompressionDeadline,
}

/// HTTP statuses that say the collector is temporarily unavailable.
pub(crate) fn transient_status(status: u16) -> bool {
    matches!(status, 429 | 502 | 503 | 504)
}

impl Outcome {
    /// Only explicitly transient failures are retried. A retry after
    /// `Disconnected` can duplicate data the collector already received.
    pub(super) fn retryable(&self) -> bool {
        match self {
            Self::Http(status) => transient_status(status.as_u16()),
            Self::Unreachable | Self::Disconnected => true,
            _ => false,
        }
    }

    /// A valid success acknowledgment (possibly with a warning or rejected items).
    /// An unconfirmed HTTP 200 must not be replayed, but is not accepted for stats.
    pub(crate) fn accepted(&self) -> bool {
        matches!(
            self,
            Self::Delivered | Self::Warning | Self::PartialRejection(_)
        )
    }

    /// Unlike stats, diagnostics also report valid acknowledgments carrying
    /// a collector warning or partial rejection.
    pub(crate) fn needs_diagnostic(&self) -> bool {
        !matches!(self, Self::Delivered)
    }

    /// What this outcome says about the collector and the data.
    pub(crate) fn verdict(&self) -> Verdict {
        match self {
            outcome if outcome.accepted() => Verdict::Taken,
            Self::Unconfirmed => Verdict::Taken,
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

/// Classify a request that got no HTTP response. Failures not known to be
/// transient map to outcomes that are not retried.
pub(crate) fn transport_failure(error: &reqwest::Error) -> Outcome {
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
            Self::CompressionDeadline => {
                f.write_str("export deadline exceeded while compressing; nothing was sent")
            }
        }
    }
}

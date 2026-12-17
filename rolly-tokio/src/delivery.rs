//! Orchestrate OTLP/HTTP attempts within a single export deadline.

mod http;
mod outcome;
mod retry;

use std::time::Duration;

use bytes::Bytes;
use reqwest::StatusCode;
use rolly::Compression;
use tokio::time::{sleep, timeout_at, Instant};

pub(crate) use http::{client, export_request, gzip_now, headers, without_transport_telemetry};
use http::{gzip, read_acknowledgment};
pub(crate) use outcome::{transient_status, transport_failure, Outcome, Verdict};
use retry::{retry_after, BACKOFF};

/// Send one export, retrying transient failures within `deadline`. Also
/// returns the last failure’s optional `Retry-After` deadline for replay,
/// even when the requested delay exceeds the upload budget.
///
/// The deadline covers compression too. The body is compressed once and
/// every attempt sends the same bytes. If compression uses up the deadline,
/// nothing is sent and the outcome is [`Outcome::CompressionDeadline`].
pub(crate) async fn upload(
    client: &reqwest::Client,
    url: &str,
    data: Bytes,
    compression: Compression,
    deadline: Duration,
) -> (Outcome, Option<Instant>) {
    let Some(deadline_at) = Instant::now().checked_add(deadline) else {
        return (Outcome::InvalidRequest, None);
    };
    let gzipped = compression == Compression::Gzip;
    let data = if gzipped {
        match timeout_at(deadline_at, gzip(data)).await {
            Ok(data) => data,
            Err(_) => return (Outcome::CompressionDeadline, None),
        }
    } else {
        data
    };
    // `timeout_at` polls its future once even when the time is already up,
    // which could start a send.
    if Instant::now() >= deadline_at {
        return (Outcome::CompressionDeadline, None);
    }
    // After a 200, running out of time leaves delivery unconfirmed.
    let mut answered = false;
    let mut retry_at = None;
    let result = timeout_at(deadline_at, async {
        let mut backoffs = BACKOFF.into_iter();
        loop {
            let request = export_request(client, url, data.clone(), gzipped);
            let (failure, retry_after) = match request.send().await {
                Ok(response) if response.status() == StatusCode::OK => {
                    // Never resend after a 200, whatever the acknowledgment says.
                    answered = true;
                    return read_acknowledgment(response).await.into();
                }
                Ok(response) => (Outcome::Http(response.status()), retry_after(&response)),
                Err(error) => (transport_failure(&error), None),
            };
            retry_at = retry_after.map(retry::replay_deadline);
            let Some(backoff) = backoffs.next().filter(|_| failure.retryable()) else {
                return failure;
            };
            let delay = retry::delay(backoff, retry_after);
            // Never retry before the server asked; stop if that won't fit.
            // Compare durations: a huge Retry-After would overflow an Instant.
            if delay >= deadline_at.saturating_duration_since(Instant::now()) {
                return failure;
            }
            sleep(delay).await;
        }
    });
    let result = without_transport_telemetry(result).await;
    let outcome = result.unwrap_or(if answered {
        Outcome::Unconfirmed
    } else {
        Outcome::Deadline
    });
    (outcome, retry_at)
}

#[cfg(test)]
mod tests;

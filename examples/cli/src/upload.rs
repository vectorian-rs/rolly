//! Example-owned blocking transport. Nothing in rolly performs this HTTP work.
//!
//! The delivery rules follow rolly-tokio's: HTTP 200 ends retries, a request refused as invalid or too large (400 or 413)
//! is split until a single refused record can be dropped, and every other
//! failure keeps the data on disk for the next replay.

use std::{
    io::{Read, Write},
    result::Result as StdResult,
};

use flate2::{write::GzEncoder, Compression as GzipLevel};
use rolly::{
    // Workspace-only decoder shared with rolly-tokio; not a stable application API.
    __private::{parse_ack, Ack, MAX_RESPONSE_BYTES},
    spool::{Chunk, Signal, Spool},
    Compression,
    TelemetryConfig,
};
use rolly_example_support::Result;

/// Preferred request size, so one blocking request finishes within the
/// timeout on a slow link. A single larger record is still sent whole, up to
/// `max_request_bytes`.
const CHUNK_BYTES: usize = 256 * 1024;

pub struct Uploader<'a> {
    agent: ureq::Agent,
    config: &'a TelemetryConfig,
}

/// Why a signal stopped before its spool was empty.
struct Stopped {
    message: String,
    /// The collector did not answer, so later signals are not tried either.
    unreachable: bool,
}

/// What the collector said about one request.
enum Answer {
    Ok(Ack),
    Status(u16),
}

impl<'a> Uploader<'a> {
    /// Call `install_tls_provider` first.
    pub fn new(config: &'a TelemetryConfig) -> Self {
        let agent = ureq::config::Config::builder()
            .timeout_global(Some(config.limits.export_timeout))
            .max_redirects(0) // never forward the configured ingest key to a redirect
            .http_status_as_error(false)
            .build()
            .new_agent();
        Self { agent, config }
    }

    /// Sends every configured signal. An HTTP error stops only its own signal.
    /// No answer at all stops the later signals too, rather than waiting out
    /// the timeout once per signal. Unsent data stays on disk either way.
    pub fn replay(&self, spool: &mut Spool) -> Result {
        let mut failures = Vec::new();
        for &signal in Signal::ALL {
            if let Err(stopped) = self.replay_signal(spool, signal) {
                failures.push(stopped.message);
                if stopped.unreachable {
                    break;
                }
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(failures.join("; ").into())
        }
    }

    fn replay_signal(&self, spool: &mut Spool, signal: Signal) -> StdResult<(), Stopped> {
        let config = self.config;
        let failed = |why: String| Stopped {
            message: format!("{signal:?}: {why}; data kept on disk"),
            unreachable: false,
        };
        let (endpoint, path) = match signal {
            Signal::Traces => (&config.otlp_traces_endpoint, "/v1/traces"),
            Signal::Logs => (&config.otlp_logs_endpoint, "/v1/logs"),
            Signal::Metrics => (&config.otlp_metrics_endpoint, "/v1/metrics"),
            // A signal added to rolly later: say so rather than leave it unnoticed.
            _ if spool.has_data(signal) => {
                return Err(failed("this example cannot upload it".into()))
            }
            _ => return Ok(()),
        };
        let Some(endpoint) = endpoint else {
            return Ok(());
        };
        let url = endpoint.resolve(path);
        let limit = config.limits.max_request_bytes;
        let mut max_bytes = CHUNK_BYTES.min(limit);
        loop {
            let (chunk, discards) = spool
                .read(signal, max_bytes)
                .map_err(|error| failed(format!("spool read failed: {error}")))?;
            if discards != Default::default() {
                eprintln!("{signal:?} spool read discards: {discards:?}");
            }
            let Some(chunk) = chunk else { return Ok(()) };
            if chunk.records == 1 && chunk.body.len() > limit {
                drop_chunk(spool, &chunk, "larger than max_request_bytes")?;
                continue;
            }

            let gzip = config.otlp_compression == Compression::Gzip;
            let compressed;
            let body = if gzip {
                let mut encoder = GzEncoder::new(Vec::new(), GzipLevel::default());
                compressed = encoder
                    .write_all(&chunk.body)
                    .and_then(|()| encoder.finish())
                    .map_err(|error| failed(format!("gzip failed: {error}")))?;
                &compressed
            } else {
                &chunk.body
            };
            let answer = self.post(&url, body, gzip).map_err(|why| Stopped {
                message: format!(
                    "{signal:?}: {why}; data kept on disk, later signals wait for the next replay"
                ),
                unreachable: true,
            })?;
            match answer {
                Answer::Ok(ack) => {
                    // A 200 ends retries even when delivery can't be confirmed.
                    consume(spool, &chunk)?;
                    let outcome = match ack {
                        Ack::Accepted => "accepted".to_owned(),
                        Ack::Warning => "accepted with warning".to_owned(),
                        Ack::PartialRejection(n) => format!("rejected items: {n}"),
                        Ack::Invalid => "delivery unconfirmed".to_owned(),
                    };
                    println!(
                        "Sent {} {signal:?} payloads (HTTP 200: {outcome})",
                        chunk.records
                    );
                }
                // A merged request says nothing about each record: retry smaller.
                Answer::Status(400 | 413) if chunk.records > 1 => {
                    max_bytes = (chunk.body.len() / 2).max(1);
                }
                Answer::Status(status @ (400 | 413)) => {
                    drop_chunk(spool, &chunk, &format!("refused with HTTP {status}"))?;
                }
                Answer::Status(status) => return Err(failed(format!("HTTP {status}"))),
            }
        }
    }

    /// `Err` means no usable answer, so the outcome is unknown.
    fn post(&self, url: &str, body: &[u8], gzip: bool) -> StdResult<Answer, &'static str> {
        let mut request = self
            .agent
            .post(url)
            .header("content-type", "application/x-protobuf");
        if gzip {
            request = request.header("content-encoding", "gzip");
        }
        for (name, value) in self.config.otlp_headers.iter() {
            request = request.header(name, value);
        }
        // Client errors may contain the configured URL or headers. Don't display them.
        let mut response = request.send(body).map_err(|_| "HTTP exchange failed")?;
        if response.status() != 200 {
            return Ok(Answer::Status(response.status().as_u16()));
        }
        // Bound the read and distinguish an oversized body from a complete
        // response. A body read failure after 200 is not a transport retry.
        let mut ack = Vec::new();
        let read = response
            .body_mut()
            .as_reader()
            .take(MAX_RESPONSE_BYTES as u64 + 1)
            .read_to_end(&mut ack);
        Ok(Answer::Ok(match read {
            Ok(n) if n <= MAX_RESPONSE_BYTES => parse_ack(&ack),
            _ => Ack::Invalid,
        }))
    }
}

/// Marks a chunk as handled. If this fails after an HTTP 200, the next
/// replay sends the chunk again.
fn consume(spool: &mut Spool, chunk: &Chunk) -> StdResult<(), Stopped> {
    spool.consume(chunk).map_err(|error| Stopped {
        message: format!(
            "{:?}: handled, but could not remove it from the spool ({error}); it will be sent again",
            chunk.signal
        ),
        unreachable: false,
    })
}

fn drop_chunk(spool: &mut Spool, chunk: &Chunk, why: &str) -> StdResult<(), Stopped> {
    consume(spool, chunk)?;
    eprintln!(
        "{:?}: dropped {} payloads ({why})",
        chunk.signal, chunk.records
    );
    Ok(())
}

/// Uses ring, like the Tokio exporter, to avoid a second TLS crypto backend.
/// A provider the application already installed is kept.
pub fn install_tls_provider() {
    #[allow(
        deprecated,
        reason = "this example uses ring, which does not provide post-quantum algorithms"
    )]
    let _ = rustls::crypto::ring::default_provider().install_default();
}

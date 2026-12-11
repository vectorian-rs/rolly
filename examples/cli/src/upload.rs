//! Example-owned blocking transport. Nothing in rolly performs this HTTP work.

use std::{
    io::{Read, Write},
    time::Duration,
};

use flate2::{write::GzEncoder, Compression as GzipLevel};
use rolly::{
    spool::{Signal, Spool},
    Compression, TelemetryConfig,
};
use rolly_example_support::Result;

pub struct Uploader<'a> {
    agent: ureq::Agent,
    config: &'a TelemetryConfig,
}

impl<'a> Uploader<'a> {
    pub fn new(config: &'a TelemetryConfig) -> Result<Self> {
        // Match reqwest's provider and avoid adding a second TLS crypto backend.
        #[allow(
            deprecated,
            reason = "this example uses ring, which does not provide post-quantum algorithms"
        )]
        rustls::crypto::ring::default_provider()
            .install_default()
            .map_err(|_| "a TLS crypto provider was already installed")?;
        let agent = ureq::config::Config::builder()
            .timeout_global(Some(Duration::from_secs(5)))
            .max_redirects(0) // never forward the configured ingest key to a redirect
            .http_status_as_error(false)
            .build()
            .new_agent();
        Ok(Self { agent, config })
    }

    pub fn replay(&self, spool: &mut Spool) -> Result {
        let config = self.config;
        for (signal, endpoint) in [
            (Signal::Traces, &config.otlp_traces_endpoint),
            (Signal::Logs, &config.otlp_logs_endpoint),
            (Signal::Metrics, &config.otlp_metrics_endpoint),
        ] {
            let Some(endpoint) = endpoint else { continue };
            let url = endpoint.resolve(&format!("/v1/{}", signal.directory_name()));
            loop {
                let (chunk, discards) = spool.read(signal, 256 * 1024)?;
                if discards != Default::default() {
                    eprintln!("Spool read discards: {discards:?}");
                }
                let Some(chunk) = chunk else { break };
                let mut request = self
                    .agent
                    .post(&url)
                    .header("content-type", "application/x-protobuf");
                for (name, value) in config.otlp_headers.iter() {
                    request = request.header(name, value);
                }
                let compressed;
                let body = if config.otlp_compression == Compression::Gzip {
                    request = request.header("content-encoding", "gzip");
                    let mut encoder = GzEncoder::new(Vec::new(), GzipLevel::default());
                    encoder.write_all(&chunk.body)?;
                    compressed = encoder.finish()?;
                    &compressed
                } else {
                    &chunk.body
                };

                // Client errors may contain the configured URL or headers. Don't display them.
                let mut response = request
                    .send(&body[..])
                    .map_err(|_| format!("{signal:?}: HTTP exchange failed; chunk kept on disk"))?;
                if response.status() != 200 {
                    return Err(format!(
                        "{signal:?}: HTTP {}; chunk kept on disk",
                        response.status()
                    )
                    .into());
                }

                // Recognize an empty response and an empty partial_success message
                // (0a 00, emitted by the Collector). Leave anything else for the
                // operator instead of trying to implement the Tokio exporter's parser.
                let mut ack = Vec::with_capacity(3);
                response
                    .body_mut()
                    .as_reader()
                    .take(3)
                    .read_to_end(&mut ack)
                    .map_err(|_| {
                        format!("{signal:?}: unreadable acknowledgment; chunk kept on disk")
                    })?;
                if !matches!(ack.as_slice(), [] | [0x0a, 0x00]) {
                    return Err(format!(
                        "{signal:?}: unrecognized acknowledgment; chunk kept on disk"
                    )
                    .into());
                }
                spool.consume(&chunk)?;
                println!("Sent {} {signal:?} payloads (HTTP 200)", chunk.records);
            }
        }
        Ok(())
    }
}

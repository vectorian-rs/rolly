//! Validate exporter settings, check endpoints and start the HTTP worker.

use std::sync::Arc;
use std::time::Duration;

use rolly::spool::Signal;
use rolly::{ExporterLimits, OtlpEndpoint};
use tokio::sync::{mpsc, watch};

use crate::buffer::PAYLOAD_OVERHEAD;
use crate::delivery;

use super::shared::Shared;
use super::worker::Worker;
use super::{
    Exporter, ExporterConfig, HttpClientError, StartError, Transport, CONTROL_CAPACITY, SIGNALS,
};

// Keep configured deadlines representable on every supported platform.
const MAX_EXPORT_TIMEOUT: Duration = Duration::from_secs(60 * 60);

impl Exporter {
    /// Start the exporter with the default limits. See
    /// [`Self::start_with_limits`].
    pub async fn start(config: ExporterConfig) -> Result<Self, StartError> {
        Self::start_with_limits(config, ExporterLimits::default()).await
    }

    /// Check every configured endpoint, then start the exporter.
    ///
    /// Each endpoint must accept a connection, complete TLS for `https`, and
    /// answer an empty OTLP export with HTTP 200, like every export, sent
    /// with the configured headers and compression. Connection failures,
    /// timeouts and HTTP 429, 502, 503 and 504 are retried until
    /// [`ExporterLimits::startup_timeout`]; TLS failures and other statuses
    /// fail at once.
    ///
    /// # Errors
    ///
    /// [`StartError::Unreachable`] names the signal and the failed check.
    /// Also fails outside a Tokio runtime, for invalid limits, or if the
    /// HTTP client cannot be built.
    pub async fn start_with_limits(
        config: ExporterConfig,
        limits: ExporterLimits,
    ) -> Result<Self, StartError> {
        let (exporter, root_paths) = Self::start_checked(config, limits).await?;
        root_paths.warn();
        Ok(exporter)
    }

    /// [`Self::start_with_limits`], returning the root-path warnings for the
    /// caller to emit.
    pub(crate) async fn start_checked(
        config: ExporterConfig,
        limits: ExporterLimits,
    ) -> Result<(Self, RootPaths), StartError> {
        let mut prepared = Prepared::new(config, limits)?;
        crate::probe::check_all(
            &prepared.client,
            &prepared.urls,
            prepared.config.compression,
            prepared.limits.startup_timeout,
        )
        .await
        .map_err(StartError::Unreachable)?;
        let root_paths = std::mem::replace(&mut prepared.root_paths, RootPaths(Vec::new()));
        Ok((prepared.spawn(), root_paths))
    }

    /// Start without the endpoint checks, for tests whose collector is
    /// deliberately down.
    #[cfg(test)]
    pub(crate) fn start_unchecked(
        config: ExporterConfig,
        limits: ExporterLimits,
    ) -> Result<Self, StartError> {
        Ok(Prepared::new(config, limits)?.spawn())
    }
}

/// A validated exporter with its HTTP client, before the endpoint checks.
struct Prepared {
    config: ExporterConfig,
    limits: ExporterLimits,
    client: reqwest::Client,
    urls: [Option<String>; SIGNALS.len()],
    root_paths: RootPaths,
}

/// Signals whose endpoint URL has the root path `/`, so data goes to `/`
/// instead of `/v1/<signal>`. Warned about once a subscriber can see it:
/// `init` starts the exporter before it installs the subscriber.
#[must_use]
pub(crate) struct RootPaths(Vec<Signal>);

impl RootPaths {
    pub(crate) fn warn(self) {
        for signal in self.0 {
            tracing::warn!(target: crate::DIAGNOSTICS, signal = signal.directory_name(),
                "Collector endpoint has no non-root path; sending to /");
        }
    }
}

impl Prepared {
    fn new(config: ExporterConfig, limits: ExporterLimits) -> Result<Self, StartError> {
        tokio::runtime::Handle::try_current().map_err(|_| StartError::NoRuntime)?;
        if config.flush_interval.is_zero() {
            return Err(StartError::InvalidConfig("flush_interval must be > 0"));
        }
        if limits.max_buffered_bytes < 2 * PAYLOAD_OVERHEAD {
            return Err(StartError::InvalidConfig(
                "max_buffered_bytes must be at least 128",
            ));
        }
        if limits.max_request_bytes == 0 {
            return Err(StartError::InvalidConfig("max_request_bytes must be > 0"));
        }
        if limits.max_metrics_snapshot_bytes == 0 || limits.export_timeout.is_zero() {
            return Err(StartError::InvalidConfig(
                "snapshot budget and export timeout must be > 0",
            ));
        }
        if limits.startup_timeout.is_zero() {
            return Err(StartError::InvalidConfig("startup_timeout must be > 0"));
        }
        if limits.export_timeout > MAX_EXPORT_TIMEOUT {
            return Err(StartError::InvalidConfig(
                "export_timeout must be at most one hour",
            ));
        }
        let endpoints = [
            (
                &config.traces_url,
                "invalid traces endpoint: expected an absolute HTTP(S) URL",
            ),
            (
                &config.logs_url,
                "invalid logs endpoint: expected an absolute HTTP(S) URL",
            ),
            (
                &config.metrics_url,
                "invalid metrics endpoint: expected an absolute HTTP(S) URL",
            ),
        ];
        let mut root_paths = Vec::new();
        for (signal, (url, message)) in SIGNALS.into_iter().zip(endpoints) {
            let Some(url) = url else { continue };
            OtlpEndpoint::validate_url(url).map_err(|_| StartError::InvalidConfig(message))?;
            if reqwest::Url::parse(url).is_ok_and(|url| url.path() == "/") {
                root_paths.push(signal);
            }
        }

        if limits.shutdown_timeout.is_zero() || limits.shutdown_timeout > MAX_EXPORT_TIMEOUT {
            return Err(StartError::InvalidConfig(
                "shutdown_timeout must be nonzero and at most one hour",
            ));
        }
        let headers = delivery::headers(&config.headers).map_err(StartError::InvalidConfig)?;
        let client = delivery::client(headers)
            .map_err(|error| StartError::HttpClient(HttpClientError(error)))?;
        Ok(Self {
            urls: [
                config.traces_url.clone(),
                config.logs_url.clone(),
                config.metrics_url.clone(),
            ],
            config,
            limits,
            client,
            root_paths: RootPaths(root_paths),
        })
    }

    fn spawn(self) -> Exporter {
        let Self {
            config,
            limits,
            client,
            urls,
            root_paths: _,
        } = self;
        let (shutdown, shutdown_rx) = watch::channel(None);
        let (running, stopped) = watch::channel(());
        let shared = Arc::new(Shared::new(
            std::array::from_fn(|i| urls[i].is_some()),
            &config,
            &limits,
            shutdown,
            stopped,
        ));
        let (tx, rx) = mpsc::channel(CONTROL_CAPACITY);
        let worker = Worker::new(
            client,
            urls,
            config.compression,
            shared.clone(),
            config.max_concurrent_exports.max(1),
            limits.export_timeout,
        );
        worker.spawn(
            rx,
            shutdown_rx,
            running,
            config.flush_interval,
            limits.disk,
            limits.max_request_bytes,
        );
        Exporter {
            transport: Transport::Http(tx, shared),
        }
    }
}

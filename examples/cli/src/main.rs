//! A synchronous CLI that captures telemetry to disk and optionally uploads it.

use std::{
    env,
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc::{sync_channel, SyncSender},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

use rolly::{
    collect_and_encode_metrics, collect_use_metrics,
    metrics::global_registry,
    spool::{Discards, Signal, Spool, SpoolConfig},
    TelemetryConfig, TelemetrySink, UseMetricsState,
};
use rolly_example_support::{config, metrics_config, Jobs, Result};
use rolly_tracing::{build_layer, LayerConfig};
use tracing_subscriber::layer::SubscriberExt;

mod upload;

// No disk I/O or HTTP on span close or inside tracing callbacks.
struct Queue {
    tx: SyncSender<(Signal, Vec<u8>)>,
    dropped: AtomicUsize,
}

impl Queue {
    fn push(&self, signal: Signal, bytes: Vec<u8>) {
        if self.tx.try_send((signal, bytes)).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl TelemetrySink for Queue {
    fn send_traces(&self, bytes: Vec<u8>) {
        self.push(Signal::Traces, bytes);
    }

    fn send_logs(&self, bytes: Vec<u8>) {
        self.push(Signal::Logs, bytes);
    }

    fn send_metrics(&self, bytes: Vec<u8>) {
        self.push(Signal::Metrics, bytes);
    }
}

fn capture(spool: &mut Spool, config: &TelemetryConfig) -> Result {
    let (tx, rx) = sync_channel(64); // sufficient for this fixed-size demo workload
    let sink = Arc::new(Queue {
        tx,
        dropped: AtomicUsize::new(0),
    });
    let mut layer = LayerConfig::default();
    layer.log_to_stderr = true;
    layer.export_traces = true;
    layer.export_logs = true;
    layer.service_name = config.service_name.clone();
    layer.service_version = config.service_version.clone();
    layer.environment = config.environment.clone();
    layer.resource_attributes = config.resource_attributes.clone();
    layer.sampling_rate = config.sampling_rate.unwrap_or(1.0);
    layer.otlp_log_level = config.otlp_log_level;
    layer.max_attribute_value_bytes = config.max_attribute_value_bytes;
    let subscriber = tracing_subscriber::registry().with(build_layer(&layer, sink.clone()));

    let jobs = Jobs::new(global_registry());
    let mut use_metrics = UseMetricsState::default();
    // Rolly has no scheduler here: the CLI owns polling and taking a snapshot.
    collect_use_metrics(&mut use_metrics);
    tracing::subscriber::with_default(subscriber, || {
        for id in 0..3 {
            Jobs::span(id).in_scope(|| {
                let started = Instant::now();
                thread::sleep(Duration::from_millis(30));
                jobs.finish(id, started.elapsed(), 2 - id);
            });
        }
    });
    collect_use_metrics(&mut use_metrics);
    if let Some(bytes) = collect_and_encode_metrics(&metrics_config(config)) {
        sink.send_metrics(bytes);
    }

    let dropped = sink.dropped.load(Ordering::Relaxed);
    drop(sink); // no more producers
    let mut discards = Discards::default();
    let mut records = 0;
    for (signal, bytes) in rx {
        // Count encoded requests here, not the number of metrics in a snapshot.
        discards += spool.append(signal, &bytes, 1)?;
        records += 1;
    }
    println!(
        "Captured {records} OTLP requests (queue dropped {dropped}, spool discards {discards:?})"
    );
    Ok(())
}

fn main() -> Result {
    let usage = "usage: rolly-example-cli [--replay] SPOOL_DIR";
    let mut args = env::args_os().skip(1);
    let first = args.next().ok_or(usage)?;
    if first == "--help" {
        println!("{usage}");
        return Ok(());
    }
    let replay_only = first == "--replay";
    let dir = if replay_only {
        args.next().ok_or(usage)?
    } else {
        first
    };
    if args.next().is_some() {
        return Err(usage.into());
    }

    let config = config("rolly-demo-cli", env!("CARGO_PKG_VERSION"))?;
    let has_endpoint = config.otlp_traces_endpoint.is_some()
        || config.otlp_logs_endpoint.is_some()
        || config.otlp_metrics_endpoint.is_some();
    if replay_only && !has_endpoint {
        return Err("set an OTEL_EXPORTER_OTLP_*ENDPOINT before replaying".into());
    }

    let mut spool = Spool::open(SpoolConfig::new(PathBuf::from(dir)))?;
    if spool.skipped_segments() != 0 {
        eprintln!("Spool skipped {} segments", spool.skipped_segments());
    }
    if !replay_only {
        capture(&mut spool, &config)?;
    }
    if has_endpoint {
        upload::replay(&mut spool, &config)?;
    } else {
        println!("Offline capture; set an OTLP endpoint and run with --replay to send");
    }
    Ok(())
}

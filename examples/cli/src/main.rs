//! A synchronous CLI that captures telemetry to disk and optionally uploads it.

use std::{
    env,
    ops::Range,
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
use rolly_example_support::{
    config, has_endpoint, loop_work, metrics_config, parse_loops, report_run, report_sample, Jobs,
    Result, LOOP_JOBS, LOOP_PERIOD,
};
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

fn capture(
    spool: &mut Spool,
    config: &TelemetryConfig,
    ids: Range<u32>,
    window: Option<Instant>,
) -> Result<Vec<Duration>> {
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
    let mut latencies = Vec::with_capacity(ids.len());
    let last = ids.end - 1;
    tracing::subscriber::with_default(subscriber, || {
        for (offset, id) in ids.enumerate() {
            if let Some(window) = window {
                thread::sleep(
                    (window + Duration::from_secs(offset as u64))
                        .saturating_duration_since(Instant::now()),
                );
            }
            latencies.push(Jobs::span(id).in_scope(|| {
                let started = Instant::now();
                thread::sleep(loop_work(id));
                let elapsed = started.elapsed();
                jobs.finish(id, elapsed, last - id);
                elapsed
            }));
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
        "Captured {records} OTLP payloads (queue dropped {dropped}, spool discards {discards:?})"
    );
    Ok(latencies)
}

fn main() -> Result {
    let usage = "usage: rolly-example-cli [--replay | --loop N] SPOOL_DIR";
    let mut args = env::args_os().skip(1);
    let first = args.next().ok_or(usage)?;
    if first == "--help" {
        println!("{usage}");
        return Ok(());
    }
    let replay_only = first == "--replay";
    let (dir, loops) = if replay_only {
        (args.next().ok_or(usage)?, None)
    } else if first == "--loop" {
        let loops = parse_loops(args.next().as_deref())?;
        (args.next().ok_or(usage)?, Some(loops))
    } else {
        (first, None)
    };
    if args.next().is_some() {
        return Err(usage.into());
    }

    let config = config("rolly-demo-cli", env!("CARGO_PKG_VERSION"))?;
    let has_endpoint = has_endpoint(&config);
    if replay_only && !has_endpoint {
        return Err("set an OTEL_EXPORTER_OTLP_*ENDPOINT before replaying".into());
    }

    let mut spool = Spool::open(SpoolConfig::new(PathBuf::from(dir)))?;
    if spool.skipped_segments() != 0 {
        eprintln!("Spool skipped {} segments", spool.skipped_segments());
    }
    let uploader = has_endpoint
        .then(|| upload::Uploader::new(&config))
        .transpose()?;
    if let Some(loops) = loops {
        let started = Instant::now();
        let mut upload_error = None;
        for window in 0..loops {
            let at = Instant::now();
            let first = window * LOOP_JOBS;
            let mut latencies = capture(&mut spool, &config, first..first + LOOP_JOBS, Some(at))?;
            if let Some(uploader) = &uploader {
                // Unsent chunks stay in the spool, so the next window's replay retries them.
                upload_error = uploader.replay(&mut spool).err();
                if let Some(error) = &upload_error {
                    eprintln!("Upload after sample {} failed: {error}", window + 1);
                }
            }
            thread::sleep((at + LOOP_PERIOD).saturating_duration_since(Instant::now()));
            report_sample(window + 1, at.elapsed(), &mut latencies);
        }
        report_run(loops * LOOP_JOBS, started.elapsed());
        // Only the final replay decides the exit status: earlier failures were retried.
        if let Some(error) = upload_error {
            return Err(error);
        }
    } else {
        if !replay_only {
            capture(&mut spool, &config, 0..3, None)?;
        }
        if let Some(uploader) = &uploader {
            uploader.replay(&mut spool)?;
        }
    }
    if !has_endpoint {
        println!("Offline capture; set an OTLP endpoint and run with --replay to send");
    }
    Ok(())
}

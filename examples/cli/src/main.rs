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
    Result, LOOP_JOBS, LOOP_PERIOD, LOOP_SPACING,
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
    // Each job sends two spans and one log, plus one metrics snapshot per
    // window. Double that, so an added event is not silently dropped.
    let (tx, rx) = sync_channel(2 * (3 * ids.len() + 1));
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
    layer.span_event_level = config.span_event_level;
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
                    (window + LOOP_SPACING * offset as u32)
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

    let mut config = config("rolly-demo-cli", env!("CARGO_PKG_VERSION"))?;
    // Keep the demo's five-second budget per attempt, including setup and TLS.
    // Allow longer on slow links: a lost answer can cause duplicate delivery.
    config.limits.export_timeout = Duration::from_secs(5);
    let uploader = has_endpoint(&config).then(|| {
        upload::install_tls_provider();
        upload::Uploader::new(&config)
    });
    if replay_only && uploader.is_none() {
        return Err("set an OTEL_EXPORTER_OTLP_*ENDPOINT before replaying".into());
    }

    let mut spool = Spool::open(SpoolConfig::new(PathBuf::from(dir)))?;
    if spool.skipped_segments() != 0 {
        eprintln!("Spool skipped {} segments", spool.skipped_segments());
    }
    if let Some(loops) = loops {
        let started = Instant::now();
        let mut last_upload = Ok(());
        for window in 0..loops {
            let at = Instant::now();
            let first = window * LOOP_JOBS;
            let mut latencies = capture(&mut spool, &config, first..first + LOOP_JOBS, Some(at))?;
            if let Some(uploader) = &uploader {
                // Unsent chunks stay in the spool, so the next window's replay retries them.
                last_upload = uploader.replay(&mut spool);
                if let Err(error) = &last_upload {
                    eprintln!("Upload after sample {} failed: {error}", window + 1);
                }
            }
            thread::sleep((at + LOOP_PERIOD).saturating_duration_since(Instant::now()));
            report_sample(window + 1, at.elapsed(), &mut latencies);
        }
        report_run(loops * LOOP_JOBS, started.elapsed());
        last_upload?; // only the final replay decides the exit status
    } else {
        if !replay_only {
            capture(&mut spool, &config, 0..3, None)?;
        }
        if let Some(uploader) = &uploader {
            uploader.replay(&mut spool)?;
        }
    }
    if uploader.is_none() {
        println!("Offline capture; set an OTLP endpoint and run with --replay to send");
    }
    Ok(())
}

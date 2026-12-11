//! Run: cargo bench -p rolly-tracing --bench scaling
use std::{
    alloc::System,
    fs,
    hint::black_box,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use rolly::{
    collect_and_encode_registry,
    spool::{Signal, Spool, SpoolConfig},
    MetricsExportConfig, MetricsRegistry, NullSink,
};
use rolly_tracing::{build_layer, LayerConfig};
use stats_alloc::{Region, StatsAlloc, INSTRUMENTED_SYSTEM};
use tracing::{field::Value, Callsite, Metadata, Span};
use tracing_subscriber::prelude::*;

#[global_allocator]
static ALLOC: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;

// Fresh state per sample; setup, destruction of state, and filesystem fixture
// creation are outside both the timer and the allocation region.
fn measure<S>(case: &str, n: usize, mut setup: impl FnMut() -> S, mut run: impl FnMut(&mut S)) {
    run(&mut setup());
    let mut state = setup();
    let region = Region::new(ALLOC);
    run(&mut state);
    let stats = region.change();
    drop(state);
    let mut times = [Duration::ZERO; 9];
    for time in &mut times {
        let mut state = setup();
        let start = Instant::now();
        run(&mut state);
        *time = start.elapsed();
    }
    times.sort_unstable();
    println!(
        "{case},{n},{},{},{}",
        times[4].as_nanos(),
        stats.allocations,
        stats.reallocations
    );
}

// Seed N valid small closed segments as might be present after an outage.
// File copies and validating/recovering the index are not part of replay.
fn backlog(n: usize) -> (Spool, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().canonicalize().unwrap();
    let cfg = SpoolConfig::new(&path);
    let mut spool = Spool::open(cfg.clone()).unwrap();
    spool.append(Signal::Logs, b"x", 1).unwrap();
    spool.read(Signal::Logs, 1).unwrap();
    drop(spool);
    let logs = path.join("logs");
    let seed = fs::read_dir(&logs).unwrap().next().unwrap().unwrap().path();
    for seq in 1..n {
        fs::copy(&seed, logs.join(format!("{seq:020}.seg"))).unwrap();
    }
    let spool = Spool::open(cfg).unwrap();
    assert_eq!(spool.skipped_segments(), 0);
    (spool, dir)
}

fn spools(n: usize) {
    measure(
        "append_to_backlog",
        n,
        || backlog(n),
        |(spool, _)| {
            for _ in 0..n {
                assert_eq!(
                    spool.append(Signal::Logs, b"x", 1).unwrap(),
                    Default::default()
                );
            }
        },
    );
    let (spool, _dir) = backlog(n);
    measure(
        "absent_signal_checks",
        n,
        || (),
        |_| {
            for _ in 0..n {
                assert!(!black_box(&spool).has_data(black_box(Signal::Metrics)));
            }
        },
    );
    measure(
        "drain_log_segments",
        n,
        || backlog(n),
        |(spool, _)| {
            let mut consumed = 0;
            while let (Some(chunk), _) = spool.read(Signal::Logs, 64 * 1024).unwrap() {
                spool.consume(&chunk).unwrap();
                consumed += chunk.records;
            }
            assert_eq!(consumed, n);
        },
    );
}

fn resources(n: usize) {
    let registry = MetricsRegistry::new();
    registry.counter("fixed", "count").add(1, &[]);
    let mut cfg = MetricsExportConfig::new("bench");
    cfg.resource_attributes = (0..n)
        .map(|i| (format!("key{i:05}"), "x".to_owned()))
        .collect();
    measure(
        "metrics_flush_unique_keys",
        n,
        || (),
        |_| {
            drop(black_box(
                collect_and_encode_registry(&registry, black_box(&cfg)).unwrap(),
            ));
        },
    );
}

// One real tracing callsite per width. The metadata and its field names, like
// those of macro-generated callsites, must live for the process lifetime.
struct Site(OnceLock<Metadata<'static>>);
impl Callsite for Site {
    fn set_interest(&self, _: tracing::subscriber::Interest) {}
    fn metadata(&self) -> &Metadata<'_> {
        self.0.get().unwrap()
    }
}

fn spans(n: usize) {
    let site: &'static Site = Box::leak(Box::new(Site(OnceLock::new())));
    let names = (0..n)
        .map(|i| &*Box::leak(format!("key{i:05}").into_boxed_str()))
        .collect::<Vec<_>>();
    let meta = site.0.get_or_init(|| tracing::metadata! {
        name: "wide", target: "bench", level: tracing::Level::INFO,
        fields: Box::leak(names.into_boxed_slice()), callsite: site, kind: tracing::metadata::Kind::SPAN,
    });
    tracing::callsite::register(site);
    let subscriber = tracing_subscriber::registry()
        .with(build_layer(&LayerConfig::default(), Arc::new(NullSink)));
    tracing::subscriber::with_default(subscriber, || {
        let vals = vec![Some(&1u64 as &dyn Value); n];
        let values = meta.fields().value_set_all(&vals);
        let empty = vec![None; n];
        let missing = meta.fields().value_set_all(&empty);
        // Initial fill and steady-state overwrite are different operations.
        measure(
            "span_fill",
            n,
            || Span::new(meta, &missing),
            |span| {
                span.record_all(black_box(&values));
            },
        );
        measure(
            "span_overwrite",
            n,
            || {
                let span = Span::new(meta, &values);
                span.record_all(&values);
                span
            },
            |span| {
                span.record_all(black_box(&values));
            },
        );
    });
}

fn main() {
    println!("case,n,median_ns,allocs,reallocs");
    for n in [8, 512, 2048] {
        resources(n);
        spans(n);
    }
    for n in [128, 512, 2048] {
        spools(n);
    }
}

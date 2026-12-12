//! One observation per fresh process; use docs/benchmarks/run_counter_factors.py
//! to interleave builds, collection modes and worker counts across blocks.
use rolly::bench::{collect_metrics, warm_counter_probe, MetricSnapshot, COUNTER_CELLS};
use rolly::{collect_and_encode_registry, MetricsExportConfig, MetricsRegistry};
use std::hint::black_box;
use std::sync::{mpsc, Barrier, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

const ATTRS: &[(&str, &str)] = &[("route", "/checkout"), ("status", "200")];
const BATCH: u64 = 256;

// Process user + system CPU time; optional diagnostic, not part of throughput.
#[cfg(unix)]
fn cpu_seconds() -> f64 {
    let mut usage = std::mem::MaybeUninit::uninit();
    // SAFETY: successful getrusage initializes the supplied rusage storage.
    let r = unsafe {
        assert_eq!(libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()), 0);
        usage.assume_init()
    };
    [r.ru_utime, r.ru_stime]
        .into_iter()
        .map(|v| v.tv_sec as f64 + (v.tv_usec as f64) / 1e6)
        .sum()
}
#[cfg(not(unix))]
fn cpu_seconds() -> f64 {
    f64::NAN
}

fn total(registry: &MetricsRegistry) -> u64 {
    let snapshot = collect_metrics(registry);
    let [MetricSnapshot::Counter { data_points, .. }] = snapshot.as_slice() else {
        panic!("missing counter")
    };
    assert_eq!(data_points.len(), 1);
    data_points[0].1.try_into().unwrap()
}

fn run(registry: &MetricsRegistry, writers: usize, collect: bool, ms: u64, add: impl Fn() + Sync) {
    let warmup = Barrier::new(writers);
    let ready = Barrier::new(writers + 1);
    let go = Barrier::new(writers + 1 + usize::from(collect));
    let deadline = OnceLock::new();
    thread::scope(|s| {
        let (tx, rx) = mpsc::channel::<()>();
        let reader = collect.then(|| {
            let go = &go;
            s.spawn(move || {
                let cfg = MetricsExportConfig::new("bench");
                let mut n = 0;
                go.wait();
                while let Err(mpsc::RecvTimeoutError::Timeout) =
                    rx.recv_timeout(Duration::from_millis(10))
                {
                    black_box(collect_and_encode_registry(registry, &cfg).unwrap());
                    n += 1;
                }
                n
            })
        });
        let handles: Vec<_> = (0..writers)
            .map(|_| {
                s.spawn(|| {
                    warmup.wait();
                    let warm_until = Instant::now() + Duration::from_millis(80);
                    while Instant::now() < warm_until {
                        for _ in 0..BATCH {
                            add();
                        }
                    }
                    ready.wait();
                    go.wait();
                    let end = *deadline.get().unwrap();
                    let mut n = 0;
                    loop {
                        for _ in 0..BATCH {
                            add();
                        }
                        n += BATCH;
                        let now = Instant::now();
                        if now >= end {
                            return (n, now);
                        }
                    }
                })
            })
            .collect();
        ready.wait();
        let initial = total(registry);
        let cpu = cpu_seconds();
        let start = Instant::now();
        deadline.set(start + Duration::from_millis(ms)).unwrap();
        go.wait();
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let cpu = cpu_seconds() - cpu;
        if collect {
            tx.send(()).unwrap();
        }
        let reads = reader.map_or(0, |h| h.join().unwrap());
        let n: u64 = results.iter().map(|r| r.0).sum();
        assert_eq!(total(registry), initial + n);
        let elapsed = (results.iter().map(|r| r.1).max().unwrap() - start).as_secs_f64();
        let min = results.iter().map(|r| r.0).min().unwrap();
        let max = results.iter().map(|r| r.0).max().unwrap();
        println!(
            "{COUNTER_CELLS},{n},{elapsed:.6},{:.5},{:.3},{min},{max},{reads}",
            n as f64 / elapsed / 1e6,
            cpu / elapsed
        );
    });
}

fn main() {
    let args: Vec<_> = std::env::args()
        .skip(1)
        .filter(|a| !a.starts_with("--"))
        .collect();
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    let (path, writers, collect, ms) = match args.as_slice() {
        [] => ("full", 1, true, 250),
        &[path, n, collect, ms] => (
            path,
            n.parse().unwrap(),
            collect.parse().unwrap(),
            ms.parse().unwrap(),
        ),
        _ => panic!("expected PATH WRITERS COLLECT_BOOL WINDOW_MS"),
    };
    assert!(writers > 0 && ms > 0);
    let registry = MetricsRegistry::new();
    let c = if path == "mutex" {
        registry.counter("requests_total", "")
    } else {
        registry.bindable_counter(
            "requests_total",
            "",
            Default::default(),
            rolly::metrics::RowStorage::Striped,
        )
    };
    c.add(0, ATTRS);
    if matches!(path, "mutex" | "full") {
        run(&registry, writers, collect, ms, || {
            c.add(black_box(1), black_box(ATTRS))
        });
    } else {
        let row = warm_counter_probe(&c, ATTRS);
        match path {
            "live" => run(&registry, writers, collect, ms, || {
                row.lookup::<false>(black_box(ATTRS), black_box(1))
            }),
            "pinned" => run(&registry, writers, collect, ms, || {
                row.lookup::<true>(black_box(ATTRS), black_box(1))
            }),
            "bound" => run(&registry, writers, collect, ms, || row.bound(black_box(1))),
            _ => panic!("unknown path"),
        }
    }
}

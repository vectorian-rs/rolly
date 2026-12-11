//! Counter::add contention in one instrument, with and without concurrent collection.
//! cargo bench -p rolly --bench mutex_contention
use rolly::{collect_and_encode_registry, MetricsExportConfig, MetricsRegistry};
use std::sync::{mpsc, Barrier};
use std::time::{Duration, Instant};

const OPS: usize = 2_000_000;

fn measure(writers: usize, labels: &str, collect: bool) {
    let registry = MetricsRegistry::new();
    let counter = registry.counter("bench_counter", "contention test");
    let barrier = Barrier::new(writers + usize::from(collect));
    let (stop, done) = mpsc::channel::<()>();
    let (duration, snapshots) = std::thread::scope(|s| {
        let collector = collect.then(|| {
            let (registry, barrier) = (&registry, &barrier);
            s.spawn(move || {
                let config = MetricsExportConfig::new("bench");
                barrier.wait();
                let mut n = 0;
                loop {
                    std::hint::black_box(collect_and_encode_registry(registry, &config));
                    n += 1;
                    if done.recv_timeout(Duration::from_millis(10)).is_ok() {
                        break;
                    }
                }
                n
            })
        });
        let jobs: Vec<_> = (0..writers)
            .map(|id| {
                let (counter, barrier) = (&counter, &barrier);
                s.spawn(move || {
                    let value = if labels == "distinct" {
                        id.to_string()
                    } else {
                        "shared".into()
                    };
                    let pair = [("method", "GET"), ("writer", value.as_str())];
                    let attrs: &[(&str, &str)] = if labels == "none" { &[] } else { &pair };
                    for _ in 0..100_000 {
                        counter.add(1, attrs);
                    }
                    barrier.wait();
                    let start = Instant::now();
                    for _ in 0..OPS {
                        counter.add(1, attrs);
                    }
                    (start, Instant::now())
                })
            })
            .collect();
        let times: Vec<_> = jobs.into_iter().map(|j| j.join().unwrap()).collect();
        let duration = times
            .iter()
            .map(|t| t.1)
            .max()
            .unwrap()
            .duration_since(times.iter().map(|t| t.0).min().unwrap());
        let snapshots = collector.map_or(0, |j| {
            stop.send(()).unwrap();
            j.join().unwrap()
        });
        (duration, snapshots)
    });
    println!("writers={writers} labels={labels} collection={collect} updates/s={:.0} snapshots={snapshots}", (writers*OPS) as f64/duration.as_secs_f64());
}

fn main() {
    for writers in [1, 2, 4, 8] {
        measure(writers, "none", false);
        for labels in ["shared", "distinct"] {
            for collect in [false, true] {
                measure(writers, labels, collect);
            }
        }
    }
}

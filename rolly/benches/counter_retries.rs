//! Diagnostic separate from throughput timing. Returns per-thread local
//! retry counts and the actual number of writers assigned to each cell.
use rolly::bench::{collect_metrics, warm_counter_probe, MetricSnapshot, COUNTER_CELLS};
use rolly::MetricsRegistry;
use std::hint::black_box;
use std::sync::Barrier;
use std::thread;
use std::time::{Duration, Instant};

fn main() {
    let n: usize = std::env::args()
        .nth(1)
        .and_then(|v| v.parse().ok())
        .unwrap_or(8);
    assert!(n > 0);
    let r = MetricsRegistry::new();
    let c = r.bindable_counter(
        "requests_total",
        "",
        Default::default(),
        rolly::metrics::RowStorage::Striped,
    );
    c.add(0, &[]);
    let row = warm_counter_probe(&c, &[]);
    let go = Barrier::new(n);
    let workers = thread::scope(|s| {
        let handles: Vec<_> = (0..n)
            .map(|_| {
                s.spawn(|| {
                    let (stripe, _) = row.counted_bound(0);
                    go.wait();
                    let start = Instant::now();
                    let (mut adds, mut retries) = (0_u64, 0_u64);
                    loop {
                        for _ in 0..256 {
                            retries += row.counted_bound(black_box(1)).1;
                        }
                        adds += 256;
                        if start.elapsed() >= Duration::from_millis(450) {
                            break;
                        }
                    }
                    (stripe, adds, retries)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect::<Vec<_>>()
    });
    let mut occupancy = [0; COUNTER_CELLS];
    let (mut total, mut retries) = (0, 0);
    for (stripe, adds, r) in workers {
        occupancy[stripe] += 1;
        total += adds;
        retries += r;
    }
    let snapshot = collect_metrics(&r);
    let [MetricSnapshot::Counter { data_points, .. }] = snapshot.as_slice() else {
        panic!("missing counter")
    };
    assert_eq!(data_points[0].1 as u64, total);
    let active = occupancy.iter().filter(|&&w| w > 0).count();
    let peak = occupancy.iter().max().unwrap();
    println!("{COUNTER_CELLS},{n},{active},{peak},{total},{retries}");
}

//! One instrument, 1 or 256 warmed series; equivalent collection and traffic
//! schedules for the public counter and benchmark-only alternatives.
#[path = "counter_distribution/storage.rs"]
mod storage;

use rand::seq::SliceRandom;
use rand::{rngs::StdRng, Rng, SeedableRng};
use rolly::bench::encode_export_metrics_request;
use std::hint::black_box;
use std::sync::Barrier;
use std::thread;
use std::time::{Duration, Instant};
use storage::{build, labels, routes, values, Store, KINDS};

const WINDOW: Duration = Duration::from_millis(650);
const INTERVAL: Duration = Duration::from_millis(10);
const BATCH: usize = 256;

// Exact proportions per complete cycle. Shuffle independently per writer to
// avoid manufacturing simultaneous hits to the same route in uniform traffic.
fn trace(traffic: &str, rng: &mut StdRng) -> Vec<usize> {
    let mut ids = match traffic {
        "hot" => vec![0],
        "skew80" => {
            let mut ids = vec![0; 1020];
            ids.extend(1..256);
            ids
        }
        "uniform" => (0..256).collect(),
        _ => unreachable!(),
    };
    ids.shuffle(rng);
    ids
}

struct Writer {
    begin: Instant,
    end: Instant,
    records: usize,
    samples: Vec<u128>,
    trace: Vec<usize>,
}
fn write(
    store: &dyn Store,
    routes: &[String],
    writer: usize,
    round: usize,
    traffic: &str,
    start: &Barrier,
) -> Writer {
    let mut rng = StdRng::seed_from_u64((writer + 256 * round) as u64);
    let ids = trace(traffic, &mut rng);
    let attrs: Vec<_> = routes.iter().map(|r| labels(r)).collect();
    for &id in &ids {
        store.add(writer, 0, &attrs[id]);
    }
    let mut cycle = ids.iter().cycle();
    let mut samples = Vec::new();
    let mut records = 0;
    start.wait();
    let begin = Instant::now();
    loop {
        // Time one randomly positioned add per batch, not the trace generator.
        let sample_at = rng.random_range(0..BATCH);
        for i in 0..BATCH {
            let attr = &attrs[*cycle.next().unwrap()];
            if i == sample_at {
                let t = Instant::now();
                store.add(writer, 1, attr);
                samples.push(t.elapsed().as_nanos());
            } else {
                store.add(writer, 1, attr);
            }
        }
        records += BATCH;
        let end = Instant::now();
        if end - begin >= WINDOW {
            return Writer {
                begin,
                end,
                records,
                samples,
                trace: ids,
            };
        }
    }
}

fn percentile(samples: &mut [u128], p: usize) -> u128 {
    samples.sort_unstable();
    samples[(samples.len() * p).div_ceil(100) - 1]
}

fn run(traffic: &str, writers: usize, round: usize, kind: &str) {
    let routes = routes(if traffic == "hot" { 1 } else { 256 });
    let store = build(kind, &routes);
    let barrier = Barrier::new(writers + 1);
    let (results, mut collects) = thread::scope(|scope| {
        let handles: Vec<_> = (0..writers)
            .map(|id| {
                let (store, routes, barrier) = (&*store, &routes, &barrier);
                scope.spawn(move || write(store, routes, id, round, traffic, barrier))
            })
            .collect();

        let mut previous = vec![0; routes.len()];
        let mut collects = Vec::new();
        barrier.wait();
        while handles.iter().any(|h| !h.is_finished()) {
            let t = Instant::now();
            let snapshot = store.snapshot();
            let payload = encode_export_metrics_request(&[], "bench", "1", &snapshot, 1, 2);
            black_box(&payload);
            collects.push(t.elapsed().as_nanos());
            let next = values(&snapshot, &routes);
            assert!(next.iter().zip(&previous).all(|(n, p)| n >= p));
            previous = next;
            thread::sleep(INTERVAL);
        }
        (
            handles
                .into_iter()
                .map(|h| h.join().unwrap())
                .collect::<Vec<_>>(),
            collects,
        )
    });

    let begin = results.iter().map(|r| r.begin).min().unwrap();
    let end = results.iter().map(|r| r.end).max().unwrap();
    let total: usize = results.iter().map(|r| r.records).sum();
    let mut expected = vec![0_i64; routes.len()];
    let mut samples = Vec::new();
    for r in results {
        let full = r.records / r.trace.len();
        let tail = r.records % r.trace.len();
        for (i, &id) in r.trace.iter().enumerate() {
            expected[id] += (full + usize::from(i < tail)) as i64;
        }
        samples.extend(r.samples);
    }
    assert_eq!(values(&store.snapshot(), &routes), expected);
    let rate = total as f64 / (end - begin).as_secs_f64() / 1e6;
    let p99 = percentile(&mut samples, 99);
    let collect_us = percentile(&mut collects, 50) as f64 / 1000.;
    println!(
        "{traffic},{writers},{round},{kind},{total},{},{rate:.3},{},{p99},{},{collect_us:.3}",
        expected[0],
        samples.len(),
        collects.len()
    );
}

fn main() {
    println!("traffic,writers,round,storage,records,route0_records,million_updates_s,record_samples,record_p99_ns,collections,collect_encode_p50_us");
    for traffic in ["hot", "skew80", "uniform"] {
        for writers in [1, 4, 8] {
            for round in 0..KINDS.len() {
                for i in 0..KINDS.len() {
                    run(traffic, writers, round, KINDS[(round + i) % KINDS.len()]);
                }
            }
        }
    }
}

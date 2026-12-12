//! Fresh-process binding experiment. Use docs/benchmarks/run_binding_paths.py.
#[path = "binding/fixture.rs"]
mod fixture;
use fixture::{labels, Fixture};
use rand::{rngs::StdRng, seq::SliceRandom, Rng, SeedableRng};
use rolly::bench::{collect_metrics, MetricSnapshot};
use rolly::{collect_and_encode_registry, MetricsExportConfig};
use std::cell::Cell;
use std::hint::black_box;
use std::sync::{mpsc, Barrier, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

fn trace(kind: &str, rng: &mut StdRng) -> Vec<usize> {
    let mut v = match kind {
        "hot" => vec![0],
        "uniform" => (0..256).collect(),
        "skew" => {
            let mut v = vec![0; 1020];
            v.extend(1..256);
            v
        }
        _ => panic!("unknown traffic"),
    };
    v.shuffle(rng);
    v
}

fn sampling(rate: usize) {
    type Ids = ([u8; 16], [u8; 8]);
    fn every() -> Option<Ids> {
        Some(([3; 16], [5; 8]))
    }
    fn hundredth() -> Option<Ids> {
        thread_local! {static STEP:Cell<u8>=const{Cell::new(0)};}
        STEP.with(|s| {
            let v = (s.get() + 1) % 100;
            s.set(v);
            (v == 0).then(every).flatten()
        })
    }
    if rate != 0 {
        assert!(rolly::metrics::set_trace_context_source(match rate {
            1 => hundredth,
            100 => every,
            _ => panic!("unknown sample rate"),
        }));
    }
}
const BATCH: usize = 256;
fn percentile(mut samples: Vec<u64>, p: usize) -> u64 {
    let i = (samples.len() * p).div_ceil(100) - 1;
    *samples.select_nth_unstable(i).1
}

fn measure(
    f: &Fixture,
    traffic: &str,
    writers: usize,
    seed: u64,
    update: impl Fn(usize, u64) + Sync,
) {
    match std::env::var("ROLLY_BINDING_TIMER").as_deref() {
        Err(_) | Ok("sparse") => observed::<1>(f, traffic, writers, seed, update),
        Ok("off") => observed::<0>(f, traffic, writers, seed, update),
        Ok("every") => observed::<2>(f, traffic, writers, seed, update),
        _ => panic!("unknown observer"),
    }
}

fn observed<const TIMER: u8>(
    f: &Fixture,
    traffic: &str,
    writers: usize,
    seed: u64,
    update: impl Fn(usize, u64) + Sync,
) {
    let ready = Barrier::new(writers + 2);
    let go = Barrier::new(writers + 2);
    let deadline = OnceLock::new();
    let series = if traffic == "hot" { 1 } else { 256 };
    let (results, collections, start) = thread::scope(|s| {
        let (tx, rx) = mpsc::channel::<()>();
        let (r, g) = (&ready, &go);
        let reader = s.spawn(move || {
            let cfg = MetricsExportConfig::new("bench");
            let mut times = vec![];
            r.wait();
            g.wait();
            while let Err(mpsc::RecvTimeoutError::Timeout) =
                rx.recv_timeout(Duration::from_millis(10))
            {
                let t = Instant::now();
                black_box(collect_and_encode_registry(&f.registry, &cfg).unwrap());
                times.push(t.elapsed().as_nanos() as u64);
            }
            times
        });
        let handles: Vec<_> = (0..writers)
            .map(|id| {
                s.spawn({
                    let (r, g, d, u) = (&ready, &go, &deadline, &update);
                    move || {
                        let mut rng = StdRng::seed_from_u64(seed * 256 + id as u64);
                        let ids = trace(traffic, &mut rng);
                        for &i in &ids {
                            u(i, 0);
                        }
                        let mut it = ids.iter().copied().cycle();
                        let mut samples = Vec::new();
                        let mut n = 0;
                        r.wait();
                        g.wait();
                        let end = *d.get().unwrap();
                        loop {
                            let pick = rng.random_range(0..BATCH);
                            for i in 0..BATCH {
                                let key = it.next().unwrap();
                                if TIMER == 2 || (TIMER == 1 && i == pick) {
                                    let t = Instant::now();
                                    u(key, black_box(1));
                                    let elapsed = black_box(t.elapsed().as_nanos() as u64);
                                    if i == pick {
                                        samples.push(elapsed);
                                    }
                                } else {
                                    u(key, black_box(1));
                                }
                            }
                            n += BATCH;
                            let now = Instant::now();
                            if now >= end {
                                return (n, now, ids, samples);
                            }
                        }
                    }
                })
            })
            .collect();
        ready.wait();
        let start = Instant::now();
        deadline.set(start + Duration::from_millis(500)).unwrap();
        go.wait();
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        tx.send(()).unwrap();
        (results, reader.join().unwrap(), start)
    });
    let count: usize = results.iter().map(|r| r.0).sum();
    let duration = (results.iter().map(|r| r.1).max().unwrap() - start).as_secs_f64();
    let mut expected = vec![0_i64; series];
    let mut samples = vec![];
    for (n, _, ids, times) in results {
        let (cycles, rem) = (n / ids.len(), n % ids.len());
        for (i, &id) in ids.iter().enumerate() {
            expected[id] += (cycles + usize::from(i < rem)) as i64;
        }
        samples.extend(times);
    }
    let snap = collect_metrics(&f.registry);
    let [MetricSnapshot::Counter { data_points, .. }] = snap.as_slice() else {
        panic!("expected one instrument")
    };
    let mut actual = vec![-1; series];
    for (attrs, n, _) in data_points {
        assert_eq!(attrs[0].0, "route");
        let id = attrs[0]
            .1
            .strip_prefix("/r")
            .unwrap()
            .parse::<usize>()
            .unwrap();
        assert_eq!(attrs[1], ("status".to_owned(), "200".to_owned()));
        assert_eq!(actual[id], -1);
        actual[id] = *n;
    }
    assert_eq!(actual, expected);
    println!(
        "{count},{duration:.6},{:.4},{},{},{},{}",
        count as f64 / duration / 1e6,
        samples.len(),
        if samples.is_empty() {
            String::new()
        } else {
            percentile(samples, 99).to_string()
        },
        collections.len(),
        percentile(collections, 50)
    );
}

fn main() {
    let args: Vec<_> = std::env::args()
        .skip(1)
        .filter(|a| !a.starts_with("--"))
        .collect();
    let (mode, mix, writers, rate, seed) = match args.as_slice() {
        [] => ("bs", "hot", 1, 0, 0),
        [m, x, w, r, s] => (
            m.as_str(),
            x.as_str(),
            w.parse().unwrap(),
            r.parse().unwrap(),
            s.parse().unwrap(),
        ),
        _ => panic!("expected MODE MIX WRITERS SAMPLE_PERCENT SEED"),
    };
    sampling(rate);
    let routes = fixture::routes(if mix == "hot" { 1 } else { 256 });
    let attrs: Vec<_> = routes.iter().map(|r| labels(r)).collect();
    let f = fixture::build(mode, &routes, rate != 0);
    match mode {
        "ordinary" | "lookup" => {
            measure(&f, mix, writers, seed, |id, n| f.counter.add(n, &attrs[id]))
        }
        "bm" | "ba" | "bs" | "select-all" => {
            measure(&f, mix, writers, seed, |id, n| f.handles[id].add(n))
        }
        "select-hot" | "stripe-hot" => measure(&f, mix, writers, seed, |id, n| {
            if id == 0 {
                f.handles[0].add(n)
            } else {
                f.counter.add(n, &attrs[id])
            }
        }),
        "rebind" => measure(&f, mix, writers, seed, |id, n| {
            f.counter.bind(&attrs[id]).unwrap().add(n)
        }),
        _ => unreachable!(),
    }
}

//! One requests_total.add per request, three matched modes, loopback TCP/HTTP
//! round trips and an in-process control. No external load generator required.
use rolly::{collect_and_encode_registry, Counter, MetricsExportConfig, MetricsRegistry};
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Barrier;
use std::thread;
use std::time::{Duration, Instant};

const REQUEST: &[u8] = b"GET /checkout HTTP/1.1\r\nHost: localhost\r\n\r\n";
const RESPONSE: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
const ATTRS: &[(&str, &str)] = &[("route", "/checkout"), ("status", "200")];
const WARM: usize = 512;
const WINDOW: Duration = Duration::from_secs(1);

fn record(counter: Option<&Counter>) {
    if let Some(c) = counter {
        c.add(1, ATTRS);
    }
}

fn serve(mut stream: TcpStream, c: Option<&Counter>) {
    stream.set_nodelay(true).unwrap();
    let mut request = [0; REQUEST.len()];
    loop {
        if let Err(e) = stream.read_exact(&mut request) {
            assert_eq!(e.kind(), ErrorKind::UnexpectedEof);
            break;
        }
        assert_eq!(request, REQUEST);
        record(c);
        stream.write_all(RESPONSE).unwrap();
    }
}

struct Sample {
    start: Instant,
    stop: Instant,
    n: usize,
    latency: Vec<u64>,
}

fn client(start: &Barrier, http: bool, mut request: impl FnMut()) -> Sample {
    for _ in 0..WARM {
        request();
    }
    let mut latency = Vec::new();
    start.wait();
    let begin = Instant::now();
    let mut n = 0;
    loop {
        // HTTP: measure every round trip. In-process: sample once per batch
        // to keep most increments free of clock reads.
        let t = Instant::now();
        request();
        latency.push(t.elapsed().as_nanos() as u64);
        n += 1;
        if !http {
            for _ in 1..256 {
                request();
            }
            n += 255;
        }
        let stop = Instant::now();
        if stop - begin >= WINDOW {
            return Sample {
                start: begin,
                stop,
                n,
                latency,
            };
        }
    }
}

fn run(http: bool, workers: usize, round: usize, mode: &str) {
    let registry = MetricsRegistry::new();
    let counter = match mode {
        "mutex" => Some(registry.counter("requests_total", "")),
        "stripes" => Some(registry.bindable_counter(
            "requests_total",
            "",
            Default::default(),
            rolly::metrics::RowStorage::Striped,
        )),
        "none" => None,
        _ => unreachable!(),
    };
    let start = Barrier::new(workers + 1);
    let done = AtomicBool::new(false);
    let (results, reads) = thread::scope(|s| {
        let reader = s.spawn(|| {
            let config = MetricsExportConfig::new("loopback");
            let mut reads = 0;
            start.wait();
            while !done.load(Relaxed) {
                let payload = collect_and_encode_registry(&registry, &config);
                assert_eq!(payload.is_some(), counter.is_some());
                reads += 1;
                thread::sleep(Duration::from_millis(10));
            }
            reads
        });
        let mut clients = Vec::new();
        for _ in 0..workers {
            let (start, c) = (&start, counter.as_ref());
            if http {
                // Establish a persistent connection and dedicate a service
                // thread to it. Setup and the 512 warm requests are untimed.
                let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
                let mut stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
                stream.set_nodelay(true).unwrap();
                let service = listener.accept().unwrap().0;
                s.spawn(move || serve(service, c));
                clients.push(s.spawn(move || {
                    let mut response = [0; RESPONSE.len()];
                    client(start, true, || {
                        stream.write_all(REQUEST).unwrap();
                        stream.read_exact(&mut response).unwrap();
                        assert_eq!(response, RESPONSE);
                    })
                }));
            } else {
                clients.push(s.spawn(move || client(start, false, || record(c))));
            }
        }
        let out: Vec<_> = clients.into_iter().map(|c| c.join().unwrap()).collect();
        done.store(true, Relaxed);
        (out, reader.join().unwrap())
    });
    let count: usize = results.iter().map(|r| r.n).sum();
    let begin = results.iter().map(|r| r.start).min().unwrap();
    let end = results.iter().map(|r| r.stop).max().unwrap();
    let mut latency: Vec<_> = results.into_iter().flat_map(|r| r.latency).collect();
    latency.sort_unstable();
    let p99 = latency[(latency.len() * 99).div_ceil(100) - 1];
    if counter.is_some() {
        let snap = rolly::bench::collect_metrics(&registry);
        let [rolly::bench::MetricSnapshot::Counter { data_points, .. }] = snap.as_slice() else {
            panic!("missing counter")
        };
        assert_eq!(data_points.len(), 1);
        assert_eq!(data_points[0].1 as usize, count + WARM * workers);
    }
    let path = if http { "http" } else { "direct" };
    println!(
        "{path},{workers},{round},{mode},{count},{},{p99},{:.0},{reads}",
        latency.len(),
        count as f64 / (end - begin).as_secs_f64()
    );
}

fn main() {
    println!("path,workers,round,mode,completed,samples,p99_ns,ops_per_s,collections");
    for http in [false, true] {
        for workers in [1, 8, 16] {
            let modes: &[&str] = if http {
                &["none", "mutex", "stripes"]
            } else {
                &["mutex", "stripes"]
            };
            for round in 0..(2 * modes.len()) {
                for i in 0..modes.len() {
                    run(http, workers, round, modes[(round + i) % modes.len()]);
                }
            }
        }
    }
}

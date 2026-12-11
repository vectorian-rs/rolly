//! Production queue admission with the worker parked, not network throughput.
//! cargo bench -p rolly-tokio --bench producer_admission
use rolly_tokio::{ExporterConfig, ExporterLimits, TokioExporter};
use std::sync::Barrier;
use std::time::Instant;
use tokio::io::AsyncWriteExt;

#[path = "../tests/common/http.rs"]
mod http;

fn run(writers: usize, full: bool) {
    const SENDS: usize = 32_768;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let exporter = rt.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = ExporterConfig::default();
        config.traces_url = Some(format!(
            "http://{}/v1/traces",
            listener.local_addr().unwrap()
        ));
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                if http::read_http_request(&mut stream).await.is_some() {
                    stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await
                        .unwrap();
                }
            }
        });
        let mut limits = ExporterLimits::default();
        limits.max_buffered_bytes = if full { 1024 } else { writers * SENDS * 128 };
        TokioExporter::start_with_limits(config, limits)
            .await
            .unwrap()
    });
    // Outside block_on, the worker cannot drain the pre-sized byte budget.
    let before = rolly::telemetry_dropped_total();
    let barrier = Barrier::new(writers);
    let results = std::thread::scope(|s| {
        let jobs: Vec<_> = (0..writers)
            .map(|_| {
                s.spawn(|| {
                    let mut samples = Vec::with_capacity(SENDS / 64);
                    barrier.wait();
                    let start = Instant::now();
                    for i in 0..SENDS {
                        let sample = (i % 64 == 0).then(Instant::now);
                        exporter.send_traces(vec![1; 16]);
                        if let Some(t) = sample {
                            samples.push(t.elapsed().as_nanos());
                        }
                    }
                    (start.elapsed(), samples)
                })
            })
            .collect();
        jobs.into_iter()
            .map(|j| j.join().unwrap())
            .collect::<Vec<_>>()
    });
    let fastest = results.iter().map(|(d, _)| *d).min().unwrap().as_secs_f64();
    let slowest = results.iter().map(|(d, _)| *d).max().unwrap().as_secs_f64();
    let mut samples: Vec<_> = results.into_iter().flat_map(|(_, s)| s).collect();
    samples.sort_unstable();
    let drops = rolly::telemetry_dropped_total() - before;
    assert_eq!(drops > 0, full);
    println!(
        "writers={writers} full={full} sends/s={:.0} p99={}ns slow/fast={:.2} drops={drops}",
        (writers * SENDS) as f64 / slowest,
        samples[samples.len() * 99 / 100],
        slowest / fastest
    );
}

fn main() {
    for writers in [1, 4, 8] {
        for full in [false, true] {
            run(writers, full);
        }
    }
}

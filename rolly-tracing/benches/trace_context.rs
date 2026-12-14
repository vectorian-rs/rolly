//! Application-thread span lifecycle, W3C codec and a single forwarding hop.
use rolly::bench::{generate_trace_id, hex_encode};
use rolly_tracing::{
    build_layer, current_trace_context, with_remote_parent, LayerConfig, TraceContext,
};
use std::{hint::black_box, sync::Arc, time::Instant};
use tracing::info_span;
use tracing_subscriber::layer::SubscriberExt;

fn measure(name: &str, state: &str, mut work: impl FnMut(usize)) {
    const N: usize = 100_000;
    for i in 0..8_000 {
        work(i);
    }
    let mut samples = [0.0; 7];
    for ns in &mut samples {
        let start = Instant::now();
        for i in 0..N {
            work(i);
        }
        *ns = start.elapsed().as_nanos() as f64 / N as f64;
    }
    samples.sort_by(f64::total_cmp);
    println!("{name},{state},{:.2}", samples[3]);
}

fn inject(cx: &TraceContext) {
    cx.inject(|k, v| {
        black_box((k, v));
    });
}

fn main() {
    // Vary both identifiers: a repeated hex pattern can hide branch costs.
    let headers: Vec<_> = (0..10_000)
        .map(|i| {
            let id = generate_trace_id(Some(&i.to_string())).unwrap();
            let parent = generate_trace_id(Some(&format!("parent-{i}"))).unwrap();
            format!(
                "00-{}-{}-0{}",
                hex_encode(&id),
                hex_encode(&parent[..8]),
                i % 2
            )
        })
        .collect();
    let big = format!("a={},b={}", "w".repeat(250), "s".repeat(245));
    let states = [
        ("none", None),
        ("short", Some("vendor=first,other=second")),
        ("long", Some(big.as_str())),
    ];
    println!("operation,state,median_ns");
    for (name, state) in states.into_iter().chain([
        ("normalize", Some(" vendor=first , ,other=second ")),
        ("duplicate", Some("vendor=first,vendor=second")),
    ]) {
        measure("extract", name, |i| {
            black_box(
                TraceContext::extract(black_box(&headers[i % headers.len()]), black_box(state))
                    .unwrap(),
            );
        });
    }
    for (name, state) in states {
        let cx = TraceContext::extract(&headers[1], state).unwrap();
        measure("inject", name, |_| inject(black_box(&cx)));
    }
    for (label, rate) in [("unsampled", 0.0), ("sampled", 1.0)] {
        let mut cfg = LayerConfig::default();
        cfg.sampling_rate = rate;
        cfg.export_logs = false;
        let sub = tracing_subscriber::registry().with(build_layer(&cfg, Arc::new(rolly::NullSink)));
        tracing::subscriber::with_default(sub, || {
            let span = |_| {
                let _guard = info_span!("tiny").entered();
            };
            measure("root", label, span);
            info_span!("parent").in_scope(|| measure("child", label, span));
            // Incoming decisions deliberately alternate, overriding the local rate.
            if rate == 0.0 {
                for (name, state) in states {
                    measure("forward", name, |i| {
                        let parent =
                            TraceContext::extract(&headers[i % headers.len()], state).unwrap();
                        let _root =
                            with_remote_parent(Some(parent), || info_span!(parent: None, "server"))
                                .entered();
                        let _child = info_span!("client").entered();
                        inject(&current_trace_context().unwrap());
                    });
                }
            }
        });
    }
}

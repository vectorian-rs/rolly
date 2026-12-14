//! Wall-clock and allocation cost of merging pre-encoded OTLP batches.
//! Run `cargo bench --locked -p rolly --bench merge_requests`.

use std::alloc::System;
use std::hint::black_box;
use std::time::{Duration, Instant};

use rolly::__private::{merge_requests, AnyValue, Envelope, KeyValue, SpanData, SpanKind};
use stats_alloc::{Region, StatsAlloc, INSTRUMENTED_SYSTEM};

#[global_allocator]
static ALLOC: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;

fn tenant(i: usize) -> KeyValue {
    KeyValue {
        key: "tenant".into(),
        value: AnyValue::Int(i as i64),
    }
}

fn measure(label: &str, count: usize, payloads: &[Vec<u8>], expect_savings: bool) {
    let input_bytes: usize = payloads.iter().map(Vec::len).sum();
    let run = || merge_requests(black_box(payloads));
    drop(black_box(run())); // warm up before either measurement

    // Single-threaded process; no logging, fixture construction or timer storage
    // inside the allocator region. Counts include the returned output buffer.
    let region = Region::new(ALLOC);
    let output = black_box(run());
    let stats = region.change();
    let output_bytes = output.len();
    assert!(output_bytes <= input_bytes);
    if expect_savings {
        assert!(output_bytes < input_bytes);
    }
    drop(output);

    // Elapsed time includes allocations and destruction by the instrumented
    // system allocator. Report a median rather than a machine-specific cutoff.
    let mut samples = [Duration::ZERO; 21];
    for elapsed in &mut samples {
        let start = Instant::now();
        drop(black_box(run()));
        *elapsed = start.elapsed();
    }
    samples.sort_unstable();
    println!(
        "{label},{count},{input_bytes},{output_bytes},{},{},{},{}",
        samples[samples.len() / 2].as_nanos(),
        stats.allocations,
        stats.reallocations,
        stats.bytes_allocated
    );
}

fn main() {
    println!("case,entries,input_bytes,output_bytes,median_ns,allocs,reallocs,allocated_bytes");
    let span = SpanData {
        trace_id: [1; 16],
        span_id: [2; 8],
        parent_span_id: [0; 8],
        trace_state: None,
        flags: 0,
        name: "request".into(),
        kind: SpanKind::Server,
        start_time_unix_nano: 1,
        end_time_unix_nano: 2,
        attributes: Vec::new(),
        events: Vec::new(),
        dropped_events_count: 0,
        status: None,
    };
    let payload = |i| Envelope::new(&[tenant(i)], "app", "1").traces(std::slice::from_ref(&span));
    let a = payload(0);
    let b = payload(1);
    let repeated = vec![a.clone(); 512];
    measure("one_resource_scope", repeated.len(), &repeated, true);
    let mixed: Vec<_> = (0..512)
        .map(|i| if i % 2 == 0 { a.clone() } else { b.clone() })
        .collect();
    measure("alternating_resources", mixed.len(), &mixed, false);
    for n in [2_000, 4_000, 8_000, 16_000] {
        // Pre-batched metadata-only requests, like a caller of send_traces
        // can supply. These exercise large inner entry counts even with only
        // two payloads, and keep the resource case comparable to the review probe.
        for (case, scopes) in [("distinct_resources", false), ("distinct_scopes", true)] {
            let mut chunks = [Vec::new(), Vec::new()];
            for i in 0..n {
                let env = if scopes {
                    Envelope::new(&[tenant(0)], &i.to_string(), "1")
                } else {
                    Envelope::new(&[tenant(i)], "", "")
                };
                chunks[i / (n / 2)].extend(env.traces(&[]));
            }
            measure(case, n, &chunks, scopes);
        }
    }
}

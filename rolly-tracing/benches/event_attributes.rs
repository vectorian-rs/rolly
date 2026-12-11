//! Isolate collection and consumption of one event's attributes, not whole-request latency.
use std::{alloc::System, hint::black_box, time::Instant};

use rolly::bench::{encode_key_value, encode_message_field_in_place, AnyValue, KeyValue};
use smallvec::SmallVec;
use stats_alloc::{Region, StatsAlloc, INSTRUMENTED_SYSTEM};

#[global_allocator]
static ALLOC: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;

const KEYS: [&str; 16] = [
    "method", "status", "route", "bytes", "port", "cpu", "retry", "latency", "count", "kind",
    "size", "attempt", "queued", "wait", "active", "version",
];
type Inline = SmallVec<[KeyValue; 4]>;

#[derive(Clone, Copy)]
enum Mode {
    Vec,
    InlineSlice,
    InlineIntoVec,
}

fn encode(attrs: &[KeyValue], out: &mut Vec<u8>) {
    out.clear();
    for attr in attrs {
        encode_message_field_in_place(out, 6, |buf| encode_key_value(buf, attr));
    }
    black_box(out.as_slice());
}

fn event(mode: Mode, n: usize, text: bool, out: &mut Vec<u8>) {
    // Field names are static; field values are either numeric or one owned string.
    let fields = KEYS[..n].iter().enumerate().map(|(i, &key)| KeyValue {
        key: key.into(),
        value: if text && i == 0 {
            AnyValue::String(black_box("GET").to_owned())
        } else {
            AnyValue::Int(black_box(i as i64))
        },
    });
    match mode {
        Mode::Vec => {
            let mut attrs = Vec::new();
            for field in fields {
                // Match FieldCollector: reserve only on the first attribute.
                // The declared field count also includes the message.
                if attrs.capacity() == 0 {
                    attrs.reserve_exact(n + 1);
                }
                attrs.push(field);
            }
            encode(&attrs, out);
        }
        Mode::InlineSlice | Mode::InlineIntoVec => {
            let mut attrs = Inline::new();
            for field in fields {
                if attrs.len() == 4 {
                    attrs.reserve_exact(n + 1 - attrs.len());
                }
                attrs.push(field);
            }
            match mode {
                Mode::InlineSlice => encode(&attrs, out),
                // LogData/SpanEvent currently retain a Vec. Measure the cost
                // of that boundary rather than silently counting it as free.
                _ => encode(&attrs.into_vec(), out),
            }
        }
    }
}

fn main() {
    const MODES: [Mode; 3] = [Mode::Vec, Mode::InlineSlice, Mode::InlineIntoVec];
    const SAMPLES: usize = 21;
    const EVENTS: usize = 4096;
    println!(
        "list_bytes: Vec={}, SmallVec4={}",
        size_of::<Vec<KeyValue>>(),
        size_of::<Inline>()
    );
    println!("values,fields,mode,median_ns_per_event,allocs,reallocs,allocated_bytes");
    for text in [false, true] {
        for n in [0, 1, 4, 5, 8, 16] {
            if text && n == 0 {
                continue;
            }
            let mut out = Vec::with_capacity(1024);
            event(Mode::Vec, n, text, &mut out);
            let expected = out.clone();
            let mut timings: [Vec<f64>; 3] = std::array::from_fn(|_| Vec::with_capacity(SAMPLES));
            for round in 0..SAMPLES {
                for offset in 0..3 {
                    let i = (round + offset) % 3;
                    let start = Instant::now();
                    for _ in 0..EVENTS {
                        event(MODES[i], black_box(n), text, &mut out);
                    }
                    timings[i].push(start.elapsed().as_nanos() as f64 / EVENTS as f64);
                }
            }
            for (i, label) in ["vec", "inline_slice", "inline_into_vec"]
                .into_iter()
                .enumerate()
            {
                let region = Region::new(ALLOC);
                event(MODES[i], n, text, &mut out);
                let stats = region.change();
                assert_eq!(out, expected);
                timings[i].sort_unstable_by(f64::total_cmp);
                println!(
                    "{},{n},{label},{:.1},{},{},{}",
                    if text { "one_string" } else { "numeric" },
                    timings[i][SAMPLES / 2],
                    stats.allocations,
                    stats.reallocations,
                    stats.bytes_allocated
                );
            }
        }
    }
}

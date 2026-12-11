//! Storage-only experiment: one already-bound cumulative counter series.
//! No registry lookup, attributes, exemplars, encoding or export. Compare with
//! the public-API `mutex_contention` benchmark before drawing conclusions.

use std::hint::black_box;
use std::sync::atomic::{AtomicI64, Ordering::Relaxed};
use std::sync::{Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_millis(250);
const READ_INTERVAL: Duration = Duration::from_millis(10);
const BATCH: i64 = 1024;

// Separate writers' frequently modified words on the benchmark machine.
// This layout is an experimental parameter, not a portable cache-line size.
#[repr(align(128))]
#[derive(Default)]
struct Slot(AtomicI64);

enum Storage {
    Locked(Mutex<i64>),
    Shared(AtomicI64),
    PerWriter(Vec<Slot>),
}

impl Storage {
    fn record_for(&self, writer: usize) -> (Instant, Instant, i64) {
        match self {
            Self::Locked(count) => timed_updates(|delta| {
                let mut n = count.lock().unwrap();
                *n = n.saturating_add(delta);
            }),
            Self::Shared(count) => timed_updates(|delta| {
                // A wrapping fetch_add would not preserve Rolly's saturation.
                count.update(Relaxed, Relaxed, |n| n.saturating_add(delta));
            }),
            Self::PerWriter(slots) => {
                let slot = &slots[writer].0;
                // Exactly one writer per slot. The collector reads but never
                // resets it; no read-modify-write or writer lock is needed.
                let mut local = slot.load(Relaxed);
                timed_updates(|delta| {
                    local = local.saturating_add(delta);
                    slot.store(local, Relaxed);
                })
            }
        }
    }

    fn snapshot(&self) -> i64 {
        match self {
            Self::Locked(count) => *count.lock().unwrap(),
            Self::Shared(count) => count.load(Relaxed),
            Self::PerWriter(slots) => slots
                .iter()
                .fold(0_i64, |sum, s| sum.saturating_add(s.0.load(Relaxed))),
        }
    }
}

fn timed_updates(mut add: impl FnMut(i64)) -> (Instant, Instant, i64) {
    let start = Instant::now();
    let mut updates = 0;
    loop {
        for _ in 0..BATCH {
            add(black_box(1));
        }
        updates += BATCH;
        let end = Instant::now();
        if end - start >= WINDOW {
            return (start, end, updates);
        }
    }
}

/// One reader and N concurrent writers. Use the actual first-start to
/// last-finish interval, not the sum of per-thread rates.
fn measure(storage: &Storage, writers: usize) -> (f64, usize) {
    let start = Barrier::new(writers + 1);
    thread::scope(|scope| {
        let handles: Vec<_> = (0..writers)
            .map(|writer| {
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    storage.record_for(writer)
                })
            })
            .collect();

        start.wait();
        let mut previous = 0;
        let mut reads = 0;
        while handles.iter().any(|h| !h.is_finished()) {
            let value = storage.snapshot();
            assert!(value >= previous, "cumulative snapshot went backwards");
            previous = value;
            reads += 1;
            thread::sleep(READ_INTERVAL);
        }

        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let begin = results.iter().map(|r| r.0).min().unwrap();
        let end = results.iter().map(|r| r.1).max().unwrap();
        let updates: i64 = results.iter().map(|r| r.2).sum();
        assert_eq!(storage.snapshot(), updates, "lost or duplicated updates");
        (updates as f64 / (end - begin).as_secs_f64(), reads)
    })
}

fn main() {
    println!("writers,round,storage,million_updates_per_second,snapshots");
    for writers in [1, 4, 8] {
        // Rotate the order so each option runs first, second and third.
        for round in 0..3 {
            for i in 0..3 {
                let (name, storage) = match (round + i) % 3 {
                    0 => ("mutex", Storage::Locked(Mutex::new(0))),
                    1 => ("atomic", Storage::Shared(AtomicI64::new(0))),
                    _ => (
                        "slots",
                        Storage::PerWriter((0..writers).map(|_| Slot::default()).collect()),
                    ),
                };
                let (rate, reads) = measure(&storage, writers);
                println!("{writers},{},{name},{:.2},{reads}", round + 1, rate / 1e6);
            }
        }
    }
}

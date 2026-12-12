//! Append-only directory. A warmed reader borrows one published bucket (no
//! map lock or Row Arc clone); only a first insertion copies a bucket. The
//! admission mutex protects publication AND the instrument-wide series limit.
use super::attributes::{
    attrs_hash_unordered, attrs_match, owned_attrs, unique_attrs, IdentityBuildHasher, STACK_ATTRS,
};
use super::lock;
use super::snapshot::{Attrs, CounterDataPoint, Exemplar};
use arc_swap::ArcSwap;
use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

// Only the diagnostic builds vary this constant. Keep the actual add path,
// memory layout and stripe assignment code identical apart from cell count.
#[cfg(not(feature = "_bench"))]
const STRIPES: usize = 8;
#[cfg(feature = "_bench")]
pub(crate) const STRIPES: usize = match option_env!("ROLLY_BENCH_COUNTER_CELLS") {
    None => 8,
    Some(s) => match s.as_bytes() {
        b"1" => 1,
        b"8" => 8,
        b"16" => 16,
        _ => panic!("expected 1, 8 or 16 benchmark cells"),
    },
};
const BUCKETS: usize = 32;
static NEXT_WRITER: AtomicUsize = AtomicUsize::new(0);
thread_local! { static STRIPE: usize = NEXT_WRITER.fetch_add(1, Relaxed) % STRIPES; }

#[derive(Default)]
#[repr(align(128))]
struct Cell(AtomicI64);
struct Row {
    attrs: Attrs,
    cells: [Cell; STRIPES],
    exemplar: Mutex<Option<Exemplar>>,
}
impl Row {
    fn add(&self, n: i64, exemplar: Option<Exemplar>) {
        // A sampled delta and its exemplar must be published together w.r.t.
        // collection. Unsampled updates never take the exemplar mutex.
        let pending = exemplar.as_ref().map(|_| lock(&self.exemplar));
        STRIPE.with(|&i| {
            self.cells[i]
                .0
                .update(Relaxed, Relaxed, |v| v.saturating_add(n))
        });
        if let Some(mut guard) = pending {
            *guard = exemplar;
        }
    }

    fn point(&self) -> CounterDataPoint {
        let mut exemplar = lock(&self.exemplar);
        let sum = self
            .cells
            .iter()
            .fold(0_i64, |sum, c| sum.saturating_add(c.0.load(Relaxed)));
        (self.attrs.clone(), sum, exemplar.take())
    }
}

type Bucket = HashMap<u64, Vec<Arc<Row>>, IdentityBuildHasher>;

#[cfg(feature = "_bench")]
mod probe;
#[cfg(feature = "_bench")]
pub(crate) use probe::WarmRow;

fn find<'a>(bucket: &'a Bucket, key: u64, attrs: &[(&str, &str)]) -> Option<&'a Row> {
    bucket
        .get(&key)?
        .iter()
        .find(|row| attrs_match(&row.attrs, attrs))
        .map(Arc::as_ref)
}

#[derive(Default)]
struct Admission {
    count: usize,
    warned: bool,
}

#[derive(Default)]
pub(super) struct Striped {
    buckets: [ArcSwap<Bucket>; BUCKETS],
    admission: Mutex<Admission>,
}
impl Striped {
    pub(super) fn add(
        &self,
        attrs: &[(&str, &str)],
        n: i64,
        exemplar: Option<Exemplar>,
        limit: usize,
        name: &str,
    ) {
        let mut stack = [("", ""); STACK_ATTRS];
        let attrs = unique_attrs(attrs, &mut stack);
        let key = attrs_hash_unordered(&attrs);
        let slot = &self.buckets[key as usize % BUCKETS];
        {
            let view = slot.load();
            if let Some(row) = find(&view, key, &attrs) {
                row.add(n, exemplar);
                return;
            }
        }
        let mut admission = lock(&self.admission);
        let view = slot.load();
        if let Some(row) = find(&view, key, &attrs) {
            row.add(n, exemplar);
            return;
        }
        if admission.count >= limit {
            if !admission.warned {
                admission.warned = true;
                eprintln!("rolly: metric {name:?}: cardinality limit {limit} reached; dropping new attribute sets");
            }
            return;
        }
        let row = Arc::new(Row {
            attrs: owned_attrs(&attrs),
            cells: Default::default(),
            exemplar: Mutex::default(),
        });
        row.add(n, exemplar);
        let mut next = Bucket::clone(&view);
        next.entry(key).or_default().push(row);
        slot.store(Arc::new(next));
        admission.count += 1;
    }

    pub(super) fn snapshot(&self) -> Option<Vec<CounterDataPoint>> {
        let mut points = Vec::new();
        for slot in &self.buckets {
            let view = slot.load();
            for row in view.values().flatten() {
                points.push(row.point());
            }
        }
        (!points.is_empty()).then_some(points)
    }
}

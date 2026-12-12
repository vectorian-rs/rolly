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

mod row;
use row::Row;
pub use row::{BindError, BoundCounter, RowStorage};

type Bucket = HashMap<u64, Vec<Arc<Row>>, IdentityBuildHasher>;

#[cfg(feature = "_bench")]
mod probe;
#[cfg(feature = "_bench")]
pub(crate) use probe::WarmRow;

fn find<'a>(bucket: &'a Bucket, key: u64, attrs: &[(&str, &str)]) -> Option<&'a Arc<Row>> {
    bucket
        .get(&key)?
        .iter()
        .find(|row| attrs_match(&row.attrs, attrs))
}

#[derive(Default)]
struct Admission {
    count: usize,
    warned: bool,
}

pub(super) struct Striped {
    storage: RowStorage,
    buckets: [ArcSwap<Bucket>; BUCKETS],
    admission: Mutex<Admission>,
}
impl Striped {
    pub(super) fn new(storage: RowStorage) -> Self {
        Self {
            storage,
            buckets: Default::default(),
            admission: Default::default(),
        }
    }
    pub(super) fn default_storage(&self) -> RowStorage {
        self.storage
    }

    pub(super) fn bind(
        &self,
        attrs: &[(&str, &str)],
        storage: RowStorage,
        limit: usize,
        name: &str,
        capture: bool,
    ) -> Result<BoundCounter, BindError> {
        let mut stack = [("", ""); STACK_ATTRS];
        let attrs = unique_attrs(attrs, &mut stack);
        let key = attrs_hash_unordered(&attrs);
        let slot = &self.buckets[key as usize % BUCKETS];
        let row = {
            let view = slot.load();
            find(&view, key, &attrs).cloned()
        }
        .or_else(|| self.admit(key, &attrs, storage, (limit, name), None))
        .ok_or(BindError::CardinalityLimit)?;
        Ok(BoundCounter::new(row, capture))
    }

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
        self.admit(
            key,
            &attrs,
            self.storage,
            (limit, name),
            Some((n, exemplar)),
        );
    }

    fn admit(
        &self,
        key: u64,
        attrs: &[(&str, &str)],
        storage: RowStorage,
        (limit, name): (usize, &str),
        first: Option<(i64, Option<Exemplar>)>,
    ) -> Option<Arc<Row>> {
        let slot = &self.buckets[key as usize % BUCKETS];
        let mut admission = lock(&self.admission);
        let view = slot.load();
        if let Some(row) = find(&view, key, attrs) {
            if let Some((n, exemplar)) = first {
                row.add(n, exemplar);
            }
            return Some(row.clone());
        }
        if admission.count >= limit {
            if !admission.warned {
                admission.warned = true;
                eprintln!("rolly: metric {name:?}: cardinality limit {limit} reached; dropping new attribute sets");
            }
            return None;
        }
        let row = Arc::new(Row::new(owned_attrs(attrs), storage));
        if let Some((n, exemplar)) = first {
            row.add(n, exemplar);
        }
        let mut next = Bucket::clone(&view);
        next.entry(key).or_default().push(row.clone());
        slot.store(Arc::new(next));
        admission.count += 1;
        Some(row)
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

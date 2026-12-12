//! Append-only directory. A warmed reader borrows one published bucket (no
//! map lock or Row Arc clone); only a first insertion copies a bucket. The
//! bucket count scales with the series limit up to a cap. Well-distributed
//! labels then keep copies small; skew or collisions can still be costly.
//! The admission mutex
//! protects publication AND the instrument-wide series limit.
use super::attributes::{
    attrs_hash_unordered, attrs_match, owned_attrs, unique_attrs, IdentityBuildHasher, STACK_ATTRS,
};
use super::lock;
use super::snapshot::{Attrs, CounterDataPoint, Exemplar};
use arc_swap::ArcSwapOption;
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
/// At least this many buckets; at most about this many series per bucket.
const MIN_BUCKETS: usize = 32;
const SERIES_PER_BUCKET: usize = 32;
const MAX_BUCKETS: usize = 1 << 16;
// Best-effort hint: round-robin over every thread that ever touches a striped
// row, so two long-lived hot threads can still share a cell.
static NEXT_WRITER: AtomicUsize = AtomicUsize::new(0);
thread_local! { static STRIPE: usize = NEXT_WRITER.fetch_add(1, Relaxed) % STRIPES; }

mod row;
use row::Row;
pub use row::{BindError, BoundCounter, RowStorage};

/// One row per hash; a different label set with a hash already taken goes to
/// `collided`. A copy clones one `Arc` per row and allocates no per-key list.
#[derive(Clone, Default)]
struct Bucket {
    rows: HashMap<u64, Arc<Row>, IdentityBuildHasher>,
    collided: Vec<(u64, Arc<Row>)>,
}

#[cfg(feature = "_bench")]
mod probe;
#[cfg(feature = "_bench")]
pub(crate) use probe::WarmRow;

fn find<'a>(bucket: &'a Bucket, key: u64, attrs: &[(&str, &str)]) -> Option<&'a Arc<Row>> {
    let row = bucket.rows.get(&key)?;
    if attrs_match(&row.attrs, attrs) {
        return Some(row);
    }
    bucket
        .collided
        .iter()
        .find(|(k, row)| *k == key && attrs_match(&row.attrs, attrs))
        .map(|(_, row)| row)
}

#[derive(Default)]
struct Admission {
    count: usize,
    warned: bool,
}

pub(super) struct Striped {
    storage: RowStorage,
    /// Power-of-two length; an empty bucket is `None` and allocates nothing.
    buckets: Box<[ArcSwapOption<Bucket>]>,
    /// `64 - log2(buckets.len())`.
    shift: u32,
    admission: Mutex<Admission>,
}
impl Striped {
    pub(super) fn new(storage: RowStorage, limit: usize) -> Self {
        let buckets = (limit / SERIES_PER_BUCKET)
            .next_power_of_two()
            .clamp(MIN_BUCKETS, MAX_BUCKETS);
        Self {
            storage,
            buckets: (0..buckets).map(|_| ArcSwapOption::empty()).collect(),
            shift: 64 - buckets.trailing_zeros(),
            admission: Default::default(),
        }
    }
    pub(super) fn default_storage(&self) -> RowStorage {
        self.storage
    }

    /// Fibonacci hashing: the top bits of the product depend on every key bit.
    /// FNV-1a's low bits ignore case differences and drive the map's probe
    /// start; its middle bits barely change with a label's last bytes.
    fn slot(&self, key: u64) -> &ArcSwapOption<Bucket> {
        &self.buckets[(key.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> self.shift) as usize]
    }

    fn find_row(&self, key: u64, attrs: &[(&str, &str)]) -> Option<Arc<Row>> {
        find(self.slot(key).load().as_deref()?, key, attrs).cloned()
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
        let row = self
            .find_row(key, &attrs)
            .or_else(|| self.admit(key, &attrs, storage, (limit, name), Arc::clone))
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
        {
            let view = self.slot(key).load();
            if let Some(row) = view.as_deref().and_then(|b| find(b, key, &attrs)) {
                row.add(n, exemplar);
                return;
            }
        }
        self.admit(key, &attrs, self.storage, (limit, name), |row| {
            row.add(n, exemplar)
        });
    }

    /// Admit a new series, or use the one another thread published first.
    /// `on_row` runs under the admission mutex, before a new row is visible.
    fn admit<R>(
        &self,
        key: u64,
        attrs: &[(&str, &str)],
        storage: RowStorage,
        (limit, name): (usize, &str),
        on_row: impl FnOnce(&Arc<Row>) -> R,
    ) -> Option<R> {
        let slot = self.slot(key);
        let mut admission = lock(&self.admission);
        let view = slot.load_full();
        if let Some(row) = view.as_deref().and_then(|b| find(b, key, attrs)) {
            return Some(on_row(row));
        }
        if admission.count >= limit {
            if !admission.warned {
                admission.warned = true;
                eprintln!("rolly: metric {name:?}: cardinality limit {limit} reached; dropping new attribute sets");
            }
            return None;
        }
        let row = Arc::new(Row::new(owned_attrs(attrs), storage));
        let result = on_row(&row);
        let mut next = view.as_deref().cloned().unwrap_or_default();
        match next.rows.entry(key) {
            std::collections::hash_map::Entry::Vacant(e) => {
                e.insert(row);
            }
            std::collections::hash_map::Entry::Occupied(_) => next.collided.push((key, row)),
        }
        slot.store(Some(Arc::new(next)));
        admission.count += 1;
        Some(result)
    }

    pub(super) fn snapshot(&self) -> Option<Vec<CounterDataPoint>> {
        let mut points = Vec::new();
        for slot in self.buckets.iter() {
            let view = slot.load();
            let Some(bucket) = view.as_deref() else {
                continue;
            };
            let rows = bucket
                .rows
                .values()
                .chain(bucket.collided.iter().map(|(_, r)| r));
            points.extend(rows.map(|row| row.point()));
        }
        (!points.is_empty()).then_some(points)
    }
}

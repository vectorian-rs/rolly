//! One identity in the directory regardless of how many handles or cells
//! refer to it. Only a striped series allocates the padded array.
use super::*;
use crate::metrics::exemplars::capture_exemplar;
use crate::metrics::snapshot::ExemplarValue;

/// Experimental recording strategy for a single admitted series.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RowStorage {
    /// One saturating integer behind a per-series mutex.
    Mutex,
    /// One compact saturating atomic.
    Atomic,
    /// Padded atomics selected by a thread hint and summed during collection.
    Striped,
}

/// Why stable labels could not be bound.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BindError {
    /// The name was first registered as an ordinary counter.
    OrdinaryCounter,
    /// No new series can be admitted under the instrument's limit.
    CardinalityLimit,
}
impl std::fmt::Display for BindError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::OrdinaryCounter => "counter was registered without bindable storage",
            Self::CardinalityLimit => "counter cardinality limit reached",
        })
    }
}
impl std::error::Error for BindError {}

/// Cloneable handle to exactly one label set. An add captures the *calling*
/// context, not the context in which this handle was bound.
#[derive(Clone)]
pub struct BoundCounter {
    row: Arc<Row>,
    capture: bool,
}
impl std::fmt::Debug for BoundCounter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BoundCounter")
            .field("storage", &self.storage())
            .finish_non_exhaustive()
    }
}
impl BoundCounter {
    pub(super) fn new(row: Arc<Row>, capture: bool) -> Self {
        Self { row, capture }
    }
    /// Add to the cumulative point without a directory lookup.
    pub fn add(&self, value: u64) {
        let n = i64::try_from(value).unwrap_or(i64::MAX);
        self.row
            .add(n, capture_exemplar(self.capture, ExemplarValue::Int(n)));
    }
    /// The first admission determines the storage; binding never migrates or resets it.
    pub fn storage(&self) -> RowStorage {
        self.row.storage()
    }
}

#[repr(align(128))]
#[derive(Default)]
pub(super) struct Cell(pub(super) AtomicI64);

enum Value {
    Mutex(Mutex<i64>),
    Atomic(AtomicI64),
    Striped(Box<[Cell; STRIPES]>),
}

pub(super) struct Row {
    pub(super) attrs: Attrs,
    value: Value,
    exemplar: Mutex<Option<Exemplar>>,
}
impl Row {
    pub(super) fn new(attrs: Attrs, mode: RowStorage) -> Self {
        let value = match mode {
            RowStorage::Mutex => Value::Mutex(Mutex::new(0)),
            RowStorage::Atomic => Value::Atomic(AtomicI64::new(0)),
            RowStorage::Striped => Value::Striped(Box::default()),
        };
        Self {
            attrs,
            value,
            exemplar: Mutex::default(),
        }
    }
    fn storage(&self) -> RowStorage {
        match self.value {
            Value::Mutex(_) => RowStorage::Mutex,
            Value::Atomic(_) => RowStorage::Atomic,
            Value::Striped(_) => RowStorage::Striped,
        }
    }
    #[cfg(feature = "_bench")]
    pub(super) fn cells(&self) -> &[Cell; STRIPES] {
        let Value::Striped(cells) = &self.value else {
            panic!("diagnostic requires a striped row")
        };
        cells
    }
    pub(super) fn add(&self, n: i64, exemplar: Option<Exemplar>) {
        // Sampled updates publish the delta and exemplar together. Both paths
        // take locks in exemplar -> value order; unsampled adds skip the former.
        let pending = exemplar.as_ref().map(|_| lock(&self.exemplar));
        let update = |a: &AtomicI64| {
            a.update(Relaxed, Relaxed, |v| v.saturating_add(n));
        };
        match &self.value {
            Value::Mutex(m) => {
                let mut v = lock(m);
                *v = v.saturating_add(n);
            }
            Value::Atomic(a) => update(a),
            Value::Striped(cells) => STRIPE.with(|&i| update(&cells[i].0)),
        }
        if let Some(mut pending) = pending {
            *pending = exemplar;
        }
    }
    pub(super) fn point(&self) -> CounterDataPoint {
        let mut exemplar = lock(&self.exemplar);
        let n = match &self.value {
            Value::Mutex(m) => *lock(m),
            Value::Atomic(a) => a.load(Relaxed),
            Value::Striped(cells) => cells
                .iter()
                .fold(0_i64, |sum, c| sum.saturating_add(c.0.load(Relaxed))),
        };
        (self.attrs.clone(), n, exemplar.take())
    }
}

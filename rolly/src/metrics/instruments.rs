//! Instrument storage, updates, and per-instrument snapshots.

use std::collections::{hash_map, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use super::attributes::{
    attrs_hash_unordered, attrs_match, owned_attrs, unique_attrs, IdentityBuildHasher, STACK_ATTRS,
};
use super::exemplars::capture_exemplar;
use super::lock;
use super::snapshot::{Attrs, Exemplar, ExemplarValue, HistogramDataPoint, MetricSnapshot};

// --- Shared metadata and storage ---

/// Identity and limits fixed when an instrument is first registered.
pub(super) struct InstrumentMeta {
    name: String,
    description: String,
    unit: String,
    max_cardinality: usize,
    capture_exemplars: bool,
    mismatch_warned: AtomicBool,
}

impl InstrumentMeta {
    pub(super) fn new(
        name: &str,
        description: &str,
        unit: &str,
        max_cardinality: usize,
        capture_exemplars: bool,
    ) -> Self {
        Self {
            name: name.to_string(),
            description: description.to_string(),
            unit: unit.to_string(),
            max_cardinality,
            capture_exemplars,
            mismatch_warned: AtomicBool::new(false),
        }
    }

    /// Deduplicate registration diagnostics for this instrument, not for the process.
    pub(super) fn first_mismatch(&self) -> bool {
        !self.mismatch_warned.swap(true, Ordering::Relaxed)
    }

    /// `Some("metadata")` when a re-registration requests different metadata
    /// than this instrument already has.
    pub(super) fn mismatch(
        &self,
        description: &str,
        unit: &str,
        max_cardinality: usize,
    ) -> Option<&'static str> {
        let same = self.description == description
            && self.unit == unit
            && self.max_cardinality == max_cardinality;
        (!same).then_some("metadata")
    }
}

/// One data point per attribute set: the attributes, the value `P`, and the
/// latest exemplar not yet collected.
type Entry<P> = (Attrs, P, Option<Exemplar>);

/// Data points keyed by the order-independent attribute hash.
///
/// The hash is not collision-free. A distinct attribute set whose hash slot is
/// already taken goes to `collided`, so both series are kept. Collisions are
/// rare, so that list is scanned linearly and stays empty in practice.
struct SeriesData<P> {
    by_hash: HashMap<u64, Entry<P>, IdentityBuildHasher>,
    collided: Vec<(u64, Entry<P>)>,
}

impl<P> SeriesData<P> {
    fn new() -> Self {
        Self {
            by_hash: HashMap::with_hasher(IdentityBuildHasher::default()),
            collided: Vec::new(),
        }
    }

    /// Number of distinct attribute sets (counted against the cardinality limit).
    fn len(&self) -> usize {
        self.by_hash.len() + self.collided.len()
    }

    /// The data point for exactly `attrs` (order-independent), if recorded.
    fn get_mut(&mut self, key: u64, attrs: &[(&str, &str)]) -> Option<&mut Entry<P>> {
        match self.by_hash.get_mut(&key) {
            Some(entry) if attrs_match(&entry.0, attrs) => Some(entry),
            // Slot taken by a different set: look among the collisions.
            Some(_) => self
                .collided
                .iter_mut()
                .find(|(k, entry)| *k == key && attrs_match(&entry.0, attrs))
                .map(|(_, entry)| entry),
            // Collisions are only stored behind an occupied slot.
            None => None,
        }
    }

    /// Insert a data point for a set that `get_mut` did not find.
    fn insert(&mut self, key: u64, entry: Entry<P>) {
        match self.by_hash.entry(key) {
            hash_map::Entry::Vacant(slot) => {
                slot.insert(entry);
            }
            hash_map::Entry::Occupied(_) => self.collided.push((key, entry)),
        }
    }

    fn values_mut(&mut self) -> impl Iterator<Item = &mut Entry<P>> {
        self.by_hash
            .values_mut()
            .chain(self.collided.iter_mut().map(|(_, entry)| entry))
    }
}

/// Attribute-keyed data points behind a single instrument.
struct Series<P> {
    meta: InstrumentMeta,
    overflow_warned: AtomicBool,
    data: Mutex<SeriesData<P>>,
}

impl<P> Series<P> {
    fn new(meta: InstrumentMeta) -> Self {
        Self {
            meta,
            overflow_warned: AtomicBool::new(false),
            data: Mutex::new(SeriesData::new()),
        }
    }

    /// Apply `update` to the data point for `attrs`, or insert `init()` for a
    /// new attribute set. New sets beyond the cardinality limit are dropped
    /// (with a one-time warning); existing sets keep updating at the limit.
    fn record(
        &self,
        attrs: &[(&str, &str)],
        exemplar: Option<Exemplar>,
        update: impl FnOnce(&mut P),
        init: impl FnOnce() -> P,
    ) {
        let mut stack = [("", ""); STACK_ATTRS];
        let attrs = unique_attrs(attrs, &mut stack);
        let attrs = attrs.as_ref();
        let key = attrs_hash_unordered(attrs); // 0 for no attributes
        let mut data = lock(&self.data);
        if let Some(existing) = data.get_mut(key, attrs) {
            update(&mut existing.1);
            if exemplar.is_some() {
                existing.2 = exemplar;
            }
            return;
        }
        if data.len() >= self.meta.max_cardinality {
            drop(data); // Never hold the series lock across stderr I/O.
            if !self.overflow_warned.swap(true, Ordering::Relaxed) {
                eprintln!(
                    "rolly: metric {:?}: cardinality limit {} reached; dropping new attribute sets",
                    self.meta.name, self.meta.max_cardinality
                );
            }
            return;
        }
        data.insert(key, (owned_attrs(attrs), init(), exemplar));
    }

    /// Build one point per attribute set, consuming each pending exemplar.
    /// Returns `None` when nothing has been recorded.
    fn snapshot_points<T>(
        &self,
        mut point: impl FnMut(&Attrs, &P, Option<Exemplar>) -> T,
    ) -> Option<Vec<T>> {
        let mut data = lock(&self.data);
        if data.len() == 0 {
            return None;
        }
        Some(
            data.values_mut()
                .map(|(attrs, value, exemplar)| point(attrs, value, exemplar.take()))
                .collect(),
        )
    }
}

// --- Counter ---

/// A monotonic u64 counter. Clone is cheap (Arc).
#[derive(Clone)]
pub struct Counter {
    store: CounterStore,
}

#[derive(Clone)]
enum CounterStore {
    Ordinary(Arc<Series<i64>>),
    #[cfg(feature = "experimental-striped-counter")]
    Bindable(Arc<BindableSeries>),
}

#[cfg(feature = "experimental-striped-counter")]
struct BindableSeries {
    meta: InstrumentMeta,
    directory: super::striped::Striped,
}

impl std::fmt::Debug for Counter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Counter")
            .field("name", &self.meta().name)
            .field("unit", &self.meta().unit)
            .finish_non_exhaustive()
    }
}

impl Counter {
    pub(super) fn new(meta: InstrumentMeta, mode: super::CounterMode) -> Self {
        let store = match mode {
            super::CounterMode::Ordinary => CounterStore::Ordinary(Arc::new(Series::new(meta))),
            #[cfg(feature = "experimental-striped-counter")]
            super::CounterMode::Rows(storage) => {
                let directory = super::striped::Striped::new(storage, meta.max_cardinality);
                CounterStore::Bindable(Arc::new(BindableSeries { meta, directory }))
            }
        };
        Self { store }
    }

    #[cfg(feature = "experimental-striped-counter")]
    fn bindable(&self) -> Result<&BindableSeries, super::BindError> {
        match &self.store {
            CounterStore::Ordinary(_) => Err(super::BindError::OrdinaryCounter),
            CounterStore::Bindable(s) => Ok(s),
        }
    }

    pub(super) fn mode(&self) -> super::CounterMode {
        match &self.store {
            CounterStore::Ordinary(_) => super::CounterMode::Ordinary,
            #[cfg(feature = "experimental-striped-counter")]
            CounterStore::Bindable(s) => super::CounterMode::Rows(s.directory.default_storage()),
        }
    }

    /// Resolve labels once using the instrument's default row storage. A new
    /// binding admits a cumulative point at zero and consumes one series slot.
    #[cfg(feature = "experimental-striped-counter")]
    pub fn bind(&self, attrs: &[(&str, &str)]) -> Result<super::BoundCounter, super::BindError> {
        let s = self.bindable()?;
        s.bind(attrs, s.directory.default_storage())
    }

    /// Choose storage for a specific new series. Existing series keep their
    /// storage and total; inspect the returned handle's storage if it matters.
    #[cfg(feature = "experimental-striped-counter")]
    pub fn bind_with_storage(
        &self,
        attrs: &[(&str, &str)],
        storage: super::RowStorage,
    ) -> Result<super::BoundCounter, super::BindError> {
        self.bindable()?.bind(attrs, storage)
    }

    pub(super) fn meta(&self) -> &InstrumentMeta {
        match &self.store {
            CounterStore::Ordinary(s) => &s.meta,
            #[cfg(feature = "experimental-striped-counter")]
            CounterStore::Bindable(s) => &s.meta,
        }
    }

    pub(super) fn snapshot(&self) -> Option<MetricSnapshot> {
        let data_points = match &self.store {
            CounterStore::Ordinary(s) => {
                s.snapshot_points(|attrs, &value, exemplar| (Arc::clone(attrs), value, exemplar))
            }
            #[cfg(feature = "experimental-striped-counter")]
            CounterStore::Bindable(s) => s.directory.snapshot(),
        }?;
        let meta = self.meta();
        Some(MetricSnapshot::Counter {
            name: meta.name.clone(),
            description: meta.description.clone(),
            unit: meta.unit.clone(),
            data_points,
        })
    }

    #[cfg(test)]
    pub(super) fn seed_test_exemplar(&self, exemplar: Exemplar) {
        let s = match &self.store {
            CounterStore::Ordinary(s) => s,
            #[cfg(feature = "experimental-striped-counter")]
            CounterStore::Bindable(_) => panic!("test fixture requires ordinary storage"),
        };
        let mut data = lock(&s.data);
        for entry in data.values_mut() {
            entry.2 = Some(exemplar.clone());
        }
    }

    /// Add a value to the counter for the given attribute set.
    ///
    /// Values above `i64::MAX` are clamped (OTLP counters use signed int64).
    pub fn add(&self, value: u64, attrs: &[(&str, &str)]) {
        let clamped = i64::try_from(value).unwrap_or(i64::MAX);
        let exemplar = capture_exemplar(self.meta().capture_exemplars, ExemplarValue::Int(clamped));
        match &self.store {
            CounterStore::Ordinary(s) => s.record(
                attrs,
                exemplar,
                |total| *total = total.saturating_add(clamped),
                || clamped,
            ),
            #[cfg(feature = "experimental-striped-counter")]
            CounterStore::Bindable(s) => s.directory.add(
                attrs,
                clamped,
                exemplar,
                s.meta.max_cardinality,
                &s.meta.name,
            ),
        }
    }
}

#[cfg(feature = "experimental-striped-counter")]
impl BindableSeries {
    fn bind(
        &self,
        attrs: &[(&str, &str)],
        storage: super::RowStorage,
    ) -> Result<super::BoundCounter, super::BindError> {
        self.directory.bind(
            attrs,
            storage,
            self.meta.max_cardinality,
            &self.meta.name,
            self.meta.capture_exemplars,
        )
    }
}

// --- Gauge ---

/// A last-value f64 gauge. Clone is cheap (Arc).
#[derive(Clone)]
pub struct Gauge {
    inner: Arc<Series<f64>>,
}

impl std::fmt::Debug for Gauge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Gauge")
            .field("name", &self.meta().name)
            .field("unit", &self.meta().unit)
            .finish_non_exhaustive()
    }
}

impl Gauge {
    pub(super) fn new(meta: InstrumentMeta) -> Self {
        Self {
            inner: Arc::new(Series::new(meta)),
        }
    }

    pub(super) fn meta(&self) -> &InstrumentMeta {
        &self.inner.meta
    }

    pub(super) fn snapshot(&self) -> Option<MetricSnapshot> {
        let data_points = self
            .inner
            .snapshot_points(|attrs, &value, exemplar| (Arc::clone(attrs), value, exemplar))?;
        let meta = self.meta();
        Some(MetricSnapshot::Gauge {
            name: meta.name.clone(),
            description: meta.description.clone(),
            unit: meta.unit.clone(),
            data_points,
        })
    }

    /// Set the gauge to a value for the given attribute set.
    ///
    /// Non-finite values (NaN, Infinity) are rejected.
    pub fn set(&self, value: f64, attrs: &[(&str, &str)]) {
        if !value.is_finite() {
            return;
        }
        let exemplar =
            capture_exemplar(self.meta().capture_exemplars, ExemplarValue::Double(value));
        self.inner
            .record(attrs, exemplar, |last| *last = value, || value);
    }
}

// --- Histogram ---

/// Index of the bucket that counts `value`, in `0..=boundaries.len()`.
///
/// OTel explicit-bucket histograms use inclusive upper bounds: a value equal
/// to a boundary belongs to the bucket that boundary closes, so with bounds
/// `[1.0, 5.0]` the value `5.0` lands in bucket 1, `(1.0, 5.0]`.
/// `boundaries` must be sorted ascending.
pub(super) fn bucket_index(boundaries: &[f64], value: f64) -> usize {
    boundaries.partition_point(|&b| b < value)
}

struct HistogramState {
    bucket_counts: Vec<u64>,
    sum: f64,
    count: u64,
    min: f64,
    max: f64,
}

struct HistogramInner {
    boundaries: Vec<f64>,
    series: Series<HistogramState>,
}

/// A histogram with client-side bucketing. Clone is cheap (Arc).
#[derive(Clone)]
pub struct Histogram {
    inner: Arc<HistogramInner>,
}

impl std::fmt::Debug for Histogram {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Histogram")
            .field("name", &self.meta().name)
            .field("unit", &self.meta().unit)
            .finish_non_exhaustive()
    }
}

impl Histogram {
    /// `boundaries` must already be finite, sorted, and deduplicated.
    pub(super) fn new(meta: InstrumentMeta, boundaries: Vec<f64>) -> Self {
        Self {
            inner: Arc::new(HistogramInner {
                boundaries,
                series: Series::new(meta),
            }),
        }
    }

    pub(super) fn meta(&self) -> &InstrumentMeta {
        &self.inner.series.meta
    }

    pub(super) fn matches_boundaries(&self, boundaries: &[f64]) -> bool {
        self.inner.boundaries == boundaries
    }

    pub(super) fn snapshot(&self) -> Option<MetricSnapshot> {
        let data_points = self
            .inner
            .series
            .snapshot_points(|attrs, state, exemplar| HistogramDataPoint {
                attrs: Arc::clone(attrs),
                bucket_counts: state.bucket_counts.clone(),
                sum: state.sum,
                count: state.count,
                min: state.min,
                max: state.max,
                exemplar,
            })?;
        let meta = self.meta();
        Some(MetricSnapshot::Histogram {
            name: meta.name.clone(),
            description: meta.description.clone(),
            unit: meta.unit.clone(),
            boundaries: self.inner.boundaries.clone(),
            data_points,
        })
    }

    /// Record an observed value for the given attribute set. Non-finite values
    /// are ignored. After any negative observation the cumulative OTLP point
    /// still reports counts, buckets and extrema but omits the optional sum.
    pub fn observe(&self, value: f64, attrs: &[(&str, &str)]) {
        if !value.is_finite() {
            return;
        }
        let exemplar =
            capture_exemplar(self.meta().capture_exemplars, ExemplarValue::Double(value));
        let bucket_idx = bucket_index(&self.inner.boundaries, value);
        self.inner.series.record(
            attrs,
            exemplar,
            |state| {
                state.bucket_counts[bucket_idx] += 1;
                state.sum += value;
                state.count += 1;
                if value < state.min {
                    state.min = value;
                }
                if value > state.max {
                    state.max = value;
                }
            },
            || {
                let mut bucket_counts = vec![0u64; self.inner.boundaries.len() + 1];
                bucket_counts[bucket_idx] = 1;
                HistogramState {
                    bucket_counts,
                    sum: value,
                    count: 1,
                    min: value,
                    max: value,
                }
            },
        );
    }
}

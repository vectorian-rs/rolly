//! Instrument storage, updates, and per-instrument snapshots.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use super::attributes::{attrs_hash_unordered, attrs_match, owned_attrs, IdentityBuildHasher};
use super::exemplars::capture_exemplar;
use super::{lock, Attrs, Exemplar, ExemplarValue, HistogramDataPoint, MetricSnapshot};

// --- Shared metadata and storage ---

/// Identity and limits fixed when an instrument is first registered.
pub(super) struct InstrumentMeta {
    name: String,
    description: String,
    unit: String,
    max_cardinality: usize,
    capture_exemplars: bool,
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
        }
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

/// Attribute-keyed data points behind a single instrument.
struct Series<P> {
    meta: InstrumentMeta,
    overflow_warned: AtomicBool,
    data: Mutex<HashMap<u64, Entry<P>, IdentityBuildHasher>>,
}

impl<P> Series<P> {
    fn new(meta: InstrumentMeta) -> Self {
        Self {
            meta,
            overflow_warned: AtomicBool::new(false),
            data: Mutex::new(HashMap::with_hasher(IdentityBuildHasher::default())),
        }
    }

    /// Apply `update` to the data point for `attrs`, or insert `init()` for a
    /// new attribute set. New sets beyond the cardinality limit are dropped
    /// (with a one-time warning), as are sets whose hash collides with another.
    fn record(
        &self,
        attrs: &[(&str, &str)],
        exemplar: Option<Exemplar>,
        update: impl FnOnce(&mut P),
        init: impl FnOnce() -> P,
    ) {
        let key = attrs_hash_unordered(attrs); // 0 for no attributes
        let mut data = lock(&self.data);
        if !data.contains_key(&key) && data.len() >= self.meta.max_cardinality {
            if !self.overflow_warned.swap(true, Ordering::Relaxed) {
                tracing::warn!(
                    metric = self.meta.name,
                    limit = self.meta.max_cardinality,
                    "metric cardinality limit reached, dropping new attribute sets"
                );
            }
            return;
        }
        if let Some(existing) = data.get_mut(&key) {
            // Verify attrs match (detect hash collision)
            if !attrs_match(&existing.0, attrs) {
                return;
            }
            update(&mut existing.1);
            if exemplar.is_some() {
                existing.2 = exemplar;
            }
        } else {
            data.insert(key, (owned_attrs(attrs), init(), exemplar));
        }
    }

    /// Build one point per attribute set, consuming each pending exemplar.
    /// Returns `None` when nothing has been recorded.
    fn snapshot_points<T>(
        &self,
        mut point: impl FnMut(&Attrs, &P, Option<Exemplar>) -> T,
    ) -> Option<Vec<T>> {
        let mut data = lock(&self.data);
        if data.is_empty() {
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
    inner: Arc<Series<i64>>,
}

impl Counter {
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
        Some(MetricSnapshot::Counter {
            name: meta.name.clone(),
            description: meta.description.clone(),
            unit: meta.unit.clone(),
            data_points,
        })
    }

    #[cfg(test)]
    pub(super) fn seed_test_exemplar(&self, exemplar: Exemplar) {
        let mut data = lock(&self.inner.data);
        for entry in data.values_mut() {
            entry.2 = Some(exemplar.clone());
        }
    }

    /// Add a value to the counter for the given attribute set.
    ///
    /// Values above `i64::MAX` are clamped (OTLP counters use signed int64).
    pub fn add(&self, value: u64, attrs: &[(&str, &str)]) {
        let clamped = value.min(i64::MAX as u64) as i64;
        let exemplar = capture_exemplar(self.meta().capture_exemplars, ExemplarValue::Int(clamped));
        self.inner.record(
            attrs,
            exemplar,
            |total| *total = total.saturating_add(clamped),
            || clamped,
        );
    }
}

// --- Gauge ---

/// A last-value f64 gauge. Clone is cheap (Arc).
#[derive(Clone)]
pub struct Gauge {
    inner: Arc<Series<f64>>,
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

    /// Record an observed value for the given attribute set.
    pub fn observe(&self, value: f64, attrs: &[(&str, &str)]) {
        if !value.is_finite() {
            return;
        }
        let exemplar =
            capture_exemplar(self.meta().capture_exemplars, ExemplarValue::Double(value));
        // OTel explicit-bucket histograms use inclusive upper bounds:
        // value exactly equal to a boundary stays in the lower bucket.
        let bucket_idx = self.inner.boundaries.partition_point(|&b| b < value);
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

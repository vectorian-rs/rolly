//! Instrument storage, updates, and per-instrument snapshots.

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use super::attributes::{attrs_hash_unordered, attrs_match, owned_attrs, IdentityBuildHasher};
use super::exemplars::capture_exemplar;
use super::{
    Attrs, CounterDataPoint, Exemplar, ExemplarValue, GaugeDataPoint, HistogramDataPoint,
    MetricSnapshot,
};

// --- Counter ---

struct CounterInner {
    name: String,
    description: String,
    unit: String,
    capture_exemplars: bool,
    max_cardinality: usize,
    overflow_warned: AtomicBool,
    data: Mutex<HashMap<u64, CounterDataPoint, IdentityBuildHasher>>,
}

/// A monotonic u64 counter. Clone is cheap (Arc).
#[derive(Clone)]
pub struct Counter {
    inner: Arc<CounterInner>,
}

impl Counter {
    pub(super) fn new(
        name: &str,
        description: &str,
        unit: &str,
        max_cardinality: usize,
        capture_exemplars: bool,
    ) -> Self {
        Self {
            inner: Arc::new(CounterInner {
                name: name.to_string(),
                description: description.to_string(),
                unit: unit.to_string(),
                capture_exemplars,
                max_cardinality,
                overflow_warned: AtomicBool::new(false),
                data: Mutex::new(HashMap::with_hasher(IdentityBuildHasher::default())),
            }),
        }
    }

    pub(super) fn matches_metadata(
        &self,
        description: &str,
        unit: &str,
        max_cardinality: usize,
    ) -> bool {
        self.inner.description == description
            && self.inner.unit == unit
            && self.inner.max_cardinality == max_cardinality
    }

    pub(super) fn snapshot(&self) -> Option<MetricSnapshot> {
        let mut data = self.inner.data.lock().unwrap_or_else(|p| p.into_inner());
        if data.is_empty() {
            return None;
        }
        let data_points: Vec<_> = data
            .values_mut()
            .map(|(attrs, val, exemplar)| (Arc::clone(attrs), *val, exemplar.take()))
            .collect();
        Some(MetricSnapshot::Counter {
            name: self.inner.name.clone(),
            description: self.inner.description.clone(),
            unit: self.inner.unit.clone(),
            data_points,
        })
    }

    #[cfg(test)]
    pub(super) fn seed_test_exemplar(&self, exemplar: Exemplar) {
        let mut data = self.inner.data.lock().unwrap_or_else(|p| p.into_inner());
        for entry in data.values_mut() {
            entry.2 = Some(exemplar.clone());
        }
    }

    /// Add a value to the counter for the given attribute set.
    ///
    /// Values above `i64::MAX` are clamped (OTLP counters use signed int64).
    pub fn add(&self, value: u64, attrs: &[(&str, &str)]) {
        let clamped = value.min(i64::MAX as u64) as i64;
        let exemplar = capture_exemplar(self.inner.capture_exemplars, ExemplarValue::Int(clamped));
        let key = if attrs.is_empty() {
            0
        } else {
            attrs_hash_unordered(attrs)
        };
        let mut data = self.inner.data.lock().unwrap_or_else(|p| p.into_inner());
        if !data.contains_key(&key) && data.len() >= self.inner.max_cardinality {
            if !self
                .inner
                .overflow_warned
                .swap(true, std::sync::atomic::Ordering::Relaxed)
            {
                tracing::warn!(
                    metric = self.inner.name,
                    limit = self.inner.max_cardinality,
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
            existing.1 = existing.1.saturating_add(clamped);
            if exemplar.is_some() {
                existing.2 = exemplar;
            }
        } else {
            data.insert(key, (owned_attrs(attrs), clamped, exemplar));
        }
    }
}

// --- Gauge ---

struct GaugeInner {
    name: String,
    description: String,
    unit: String,
    capture_exemplars: bool,
    max_cardinality: usize,
    overflow_warned: AtomicBool,
    data: Mutex<HashMap<u64, GaugeDataPoint, IdentityBuildHasher>>,
}

/// A last-value f64 gauge. Clone is cheap (Arc).
#[derive(Clone)]
pub struct Gauge {
    inner: Arc<GaugeInner>,
}

impl Gauge {
    pub(super) fn new(
        name: &str,
        description: &str,
        unit: &str,
        max_cardinality: usize,
        capture_exemplars: bool,
    ) -> Self {
        Self {
            inner: Arc::new(GaugeInner {
                name: name.to_string(),
                description: description.to_string(),
                unit: unit.to_string(),
                capture_exemplars,
                max_cardinality,
                overflow_warned: AtomicBool::new(false),
                data: Mutex::new(HashMap::with_hasher(IdentityBuildHasher::default())),
            }),
        }
    }

    pub(super) fn matches_metadata(
        &self,
        description: &str,
        unit: &str,
        max_cardinality: usize,
    ) -> bool {
        self.inner.description == description
            && self.inner.unit == unit
            && self.inner.max_cardinality == max_cardinality
    }

    pub(super) fn snapshot(&self) -> Option<MetricSnapshot> {
        let mut data = self.inner.data.lock().unwrap_or_else(|p| p.into_inner());
        if data.is_empty() {
            return None;
        }
        let data_points: Vec<_> = data
            .values_mut()
            .map(|(attrs, val, exemplar)| (Arc::clone(attrs), *val, exemplar.take()))
            .collect();
        Some(MetricSnapshot::Gauge {
            name: self.inner.name.clone(),
            description: self.inner.description.clone(),
            unit: self.inner.unit.clone(),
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
        let exemplar = capture_exemplar(self.inner.capture_exemplars, ExemplarValue::Double(value));
        let key = if attrs.is_empty() {
            0
        } else {
            attrs_hash_unordered(attrs)
        };
        let mut data = self.inner.data.lock().unwrap_or_else(|p| p.into_inner());
        if !data.contains_key(&key) && data.len() >= self.inner.max_cardinality {
            if !self
                .inner
                .overflow_warned
                .swap(true, std::sync::atomic::Ordering::Relaxed)
            {
                tracing::warn!(
                    metric = self.inner.name,
                    limit = self.inner.max_cardinality,
                    "metric cardinality limit reached, dropping new attribute sets"
                );
            }
            return;
        }
        if let Some(existing) = data.get_mut(&key) {
            if !attrs_match(&existing.0, attrs) {
                return;
            }
            existing.1 = value;
            if exemplar.is_some() {
                existing.2 = exemplar;
            }
        } else {
            data.insert(key, (owned_attrs(attrs), value, exemplar));
        }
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

type HistogramEntry = (Attrs, HistogramState, Option<Exemplar>);

struct HistogramInner {
    name: String,
    description: String,
    unit: String,
    capture_exemplars: bool,
    boundaries: Vec<f64>,
    max_cardinality: usize,
    overflow_warned: AtomicBool,
    data: Mutex<HashMap<u64, HistogramEntry, IdentityBuildHasher>>,
}

/// A histogram with client-side bucketing. Clone is cheap (Arc).
#[derive(Clone)]
pub struct Histogram {
    inner: Arc<HistogramInner>,
}

impl Histogram {
    pub(super) fn new(
        name: &str,
        description: &str,
        unit: &str,
        boundaries: Vec<f64>,
        max_cardinality: usize,
        capture_exemplars: bool,
    ) -> Self {
        Self {
            inner: Arc::new(HistogramInner {
                name: name.to_string(),
                description: description.to_string(),
                unit: unit.to_string(),
                capture_exemplars,
                boundaries,
                max_cardinality,
                overflow_warned: AtomicBool::new(false),
                data: Mutex::new(HashMap::with_hasher(IdentityBuildHasher::default())),
            }),
        }
    }

    pub(super) fn matches_metadata(
        &self,
        description: &str,
        unit: &str,
        max_cardinality: usize,
    ) -> bool {
        self.inner.description == description
            && self.inner.unit == unit
            && self.inner.max_cardinality == max_cardinality
    }

    pub(super) fn matches_boundaries(&self, boundaries: &[f64]) -> bool {
        self.inner.boundaries == boundaries
    }

    pub(super) fn snapshot(&self) -> Option<MetricSnapshot> {
        let mut data = self.inner.data.lock().unwrap_or_else(|p| p.into_inner());
        if data.is_empty() {
            return None;
        }
        let data_points: Vec<_> = data
            .values_mut()
            .map(|(attrs, state, exemplar)| HistogramDataPoint {
                attrs: Arc::clone(attrs),
                bucket_counts: state.bucket_counts.clone(),
                sum: state.sum,
                count: state.count,
                min: state.min,
                max: state.max,
                exemplar: exemplar.take(),
            })
            .collect();
        Some(MetricSnapshot::Histogram {
            name: self.inner.name.clone(),
            description: self.inner.description.clone(),
            unit: self.inner.unit.clone(),
            boundaries: self.inner.boundaries.clone(),
            data_points,
        })
    }

    /// Record an observed value for the given attribute set.
    pub fn observe(&self, value: f64, attrs: &[(&str, &str)]) {
        if !value.is_finite() {
            return;
        }
        let exemplar = capture_exemplar(self.inner.capture_exemplars, ExemplarValue::Double(value));
        // OTel explicit-bucket histograms use inclusive upper bounds:
        // value exactly equal to a boundary stays in the lower bucket.
        let bucket_idx = self.inner.boundaries.partition_point(|&b| b < value);
        let key = if attrs.is_empty() {
            0
        } else {
            attrs_hash_unordered(attrs)
        };
        let mut data = self.inner.data.lock().unwrap_or_else(|p| p.into_inner());
        if !data.contains_key(&key) && data.len() >= self.inner.max_cardinality {
            if !self
                .inner
                .overflow_warned
                .swap(true, std::sync::atomic::Ordering::Relaxed)
            {
                tracing::warn!(
                    metric = self.inner.name,
                    limit = self.inner.max_cardinality,
                    "metric cardinality limit reached, dropping new attribute sets"
                );
            }
            return;
        }
        if let Some(existing) = data.get_mut(&key) {
            if !attrs_match(&existing.0, attrs) {
                return;
            }
            existing.1.bucket_counts[bucket_idx] += 1;
            existing.1.sum += value;
            existing.1.count += 1;
            if value < existing.1.min {
                existing.1.min = value;
            }
            if value > existing.1.max {
                existing.1.max = value;
            }
            if exemplar.is_some() {
                existing.2 = exemplar;
            }
        } else {
            let num_buckets = self.inner.boundaries.len() + 1;
            let mut bucket_counts = vec![0u64; num_buckets];
            bucket_counts[bucket_idx] = 1;
            data.insert(
                key,
                (
                    owned_attrs(attrs),
                    HistogramState {
                        bucket_counts,
                        sum: value,
                        count: 1,
                        min: value,
                        max: value,
                    },
                    exemplar,
                ),
            );
        }
    }
}

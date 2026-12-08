//! Metric instruments, registry, and public snapshot types.

mod attributes;
mod exemplars;
mod instruments;
mod registry;

use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

pub use instruments::{Counter, Gauge, Histogram};
pub use registry::{global_registry, MetricsRegistry};

/// Registration options shared by counters, gauges, and histograms.
///
/// By default the instrument has no unit and uses the registry's cardinality limit.
/// Options apply to the first registration of a name and instrument type.
#[derive(Debug, Default, Clone, Copy)]
pub struct InstrumentOptions<'a> {
    unit: &'a str,
    max_cardinality: Option<usize>,
}

impl<'a> InstrumentOptions<'a> {
    /// Set the OTLP unit metadata (for example `s` for seconds).
    /// Recorded values and histogram boundaries are not converted.
    pub fn with_unit(mut self, unit: &'a str) -> Self {
        self.unit = unit;
        self
    }

    /// Set the maximum number of distinct attribute sets for this instrument.
    /// Once full, new series are dropped, but existing series still update.
    pub fn with_max_cardinality(mut self, limit: usize) -> Self {
        self.max_cardinality = Some(limit);
        self
    }
}

// Recover from lock poisoning instead of cascading panics.
// An observability library must never crash the application.
fn lock<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|p| p.into_inner())
}

fn read_lock<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(|p| p.into_inner())
}

fn write_lock<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(|p| p.into_inner())
}

/// Snapshot of a single histogram data point.
pub struct HistogramDataPoint {
    pub attrs: Arc<Vec<(String, String)>>,
    pub bucket_counts: Vec<u64>,
    /// Sum of all observations. Each observation is finite, but the running
    /// sum can overflow to ±infinity; it then stays non-finite, and the OTLP
    /// encoder omits the optional `sum` field instead of exporting it.
    pub sum: f64,
    pub count: u64,
    pub min: f64,
    pub max: f64,
    pub exemplar: Option<Exemplar>,
}

/// An exemplar linking a metric data point to a trace.
#[derive(Clone, Debug)]
pub struct Exemplar {
    pub trace_id: [u8; 16],
    pub span_id: [u8; 8],
    pub time_unix_nano: u64,
    pub value: ExemplarValue,
}

/// The measured value attached to an exemplar.
#[derive(Clone, Debug)]
pub enum ExemplarValue {
    Int(i64),
    Double(f64),
}

/// Sorted attribute pairs. Wrapped in `Arc` for zero-copy snapshots during `collect()`.
pub type Attrs = Arc<Vec<(String, String)>>;

/// A counter data point: (attrs, cumulative value, optional exemplar).
pub type CounterDataPoint = (Attrs, i64, Option<Exemplar>);

/// A gauge data point: (attrs, last value, optional exemplar).
pub type GaugeDataPoint = (Attrs, f64, Option<Exemplar>);

/// A snapshot of a single metric for encoding.
pub enum MetricSnapshot {
    Counter {
        name: String,
        description: String,
        unit: String,
        data_points: Vec<CounterDataPoint>,
    },
    Gauge {
        name: String,
        description: String,
        unit: String,
        data_points: Vec<GaugeDataPoint>,
    },
    Histogram {
        name: String,
        description: String,
        unit: String,
        boundaries: Vec<f64>,
        data_points: Vec<HistogramDataPoint>,
    },
}

/// Get or create a named counter from the global registry.
pub fn counter(name: &str, description: &str) -> Counter {
    global_registry().counter(name, description)
}

/// Get or create a named gauge from the global registry.
pub fn gauge(name: &str, description: &str) -> Gauge {
    global_registry().gauge(name, description)
}

/// Get or create a named histogram from the global registry.
pub fn histogram(name: &str, description: &str, boundaries: &[f64]) -> Histogram {
    global_registry().histogram(name, description, boundaries)
}

#[cfg(test)]
mod tests;

#[cfg(kani)]
mod kani_proofs;

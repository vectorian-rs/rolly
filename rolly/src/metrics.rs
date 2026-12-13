//! Metric instruments and registry.
//!
//! For fixed attributes, supply unique keys in ascending order to skip copying
//! and sorting on each recording. Other orders work; duplicate keys keep the
//! last value. First admission can still allocate.
//!
//! The default-off `experimental-striped-counter` feature and APIs available
//! only with it may change in a minor release. Ordinary counters remain stable.

mod attributes;
mod exemplars;
mod instruments;
mod registry;
pub(crate) mod snapshot;
#[cfg(feature = "experimental-striped-counter")]
mod striped;
#[cfg(feature = "experimental-striped-counter")]
pub use striped::{BindError, BoundCounter, RowStorage};

#[derive(Clone, Copy, PartialEq, Eq)]
enum CounterMode {
    Ordinary,
    #[cfg(feature = "experimental-striped-counter")]
    Rows(RowStorage),
}

use std::sync::{Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

pub use exemplars::{set_trace_context_source, TraceContextSource};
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
    #[must_use]
    pub fn with_unit(mut self, unit: &'a str) -> Self {
        self.unit = unit;
        self
    }

    /// Set the maximum number of distinct attribute sets for this instrument.
    /// Once full, new series are dropped, but existing series still update.
    #[must_use]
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
mod test_cardinality;
#[cfg(test)]
mod test_exemplars;
#[cfg(test)]
mod test_instruments;
#[cfg(test)]
mod test_registry;
#[cfg(test)]
mod test_series_identity;

#[cfg(kani)]
mod kani_proofs;

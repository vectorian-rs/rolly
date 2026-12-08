//! Instrument registration, registry lifetime, and snapshot collection.

use std::collections::HashMap;
use std::sync::{OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};

use super::{Counter, Gauge, Histogram, MetricSnapshot};

/// Recover from lock poisoning instead of cascading panics.
/// An observability library must never crash the application.
fn read_lock<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(|p| p.into_inner())
}

fn write_lock<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(|p| p.into_inner())
}

const DEFAULT_MAX_CARDINALITY: usize = 2000;

/// Global metrics registry.
static GLOBAL_REGISTRY: OnceLock<MetricsRegistry> = OnceLock::new();

/// Get or initialize the global registry.
pub fn global_registry() -> &'static MetricsRegistry {
    GLOBAL_REGISTRY.get_or_init(MetricsRegistry::with_exemplars)
}

#[derive(Debug, Clone, Copy)]
enum MetricKind {
    Counter,
    Gauge,
    Histogram,
}

impl MetricKind {
    fn as_str(self) -> &'static str {
        match self {
            MetricKind::Counter => "counter",
            MetricKind::Gauge => "gauge",
            MetricKind::Histogram => "histogram",
        }
    }
}

/// Central registry holding all counters, gauges, and histograms.
///
/// Counters and histograms accumulate for the registry's lifetime, so their
/// exported start time is the registry's creation time. Restarting an
/// exporter over the same registry does not reset cumulative series.
pub struct MetricsRegistry {
    counters: RwLock<HashMap<String, Counter>>,
    gauges: RwLock<HashMap<String, Gauge>>,
    histograms: RwLock<HashMap<String, Histogram>>,
    default_max_cardinality: usize,
    capture_exemplars: bool,
    start_time_unix_nano: u64,
}

impl Default for MetricsRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl MetricsRegistry {
    /// Create an app-owned registry with exemplar capture disabled.
    pub fn new() -> Self {
        Self::with_options(DEFAULT_MAX_CARDINALITY, false)
    }

    /// Create an app-owned registry that captures exemplars when a rolly
    /// tracing layer provides a sampled span context.
    pub fn with_exemplars() -> Self {
        Self::with_options(DEFAULT_MAX_CARDINALITY, true)
    }

    /// Create a registry with a custom default cardinality limit and no exemplars.
    pub fn with_max_cardinality(max_cardinality: usize) -> Self {
        Self::with_options(max_cardinality, false)
    }

    /// Configure default cardinality and whether to capture exemplars.
    pub fn with_options(max_cardinality: usize, capture_exemplars: bool) -> Self {
        Self {
            counters: RwLock::new(HashMap::new()),
            gauges: RwLock::new(HashMap::new()),
            histograms: RwLock::new(HashMap::new()),
            default_max_cardinality: max_cardinality,
            capture_exemplars,
            start_time_unix_nano: crate::otlp_layer::now_nanos(),
        }
    }

    /// Start of the cumulative accumulation period (nanos since epoch).
    pub(crate) fn start_time_unix_nano(&self) -> u64 {
        self.start_time_unix_nano
    }

    /// Warn if a metric name is already used by a different instrument type.
    /// Called on the slow path only (first registration).
    fn warn_cross_type_conflict(&self, name: &str, kind: MetricKind) {
        let conflict = match kind {
            MetricKind::Counter => {
                read_lock(&self.gauges).contains_key(name)
                    || read_lock(&self.histograms).contains_key(name)
            }
            MetricKind::Gauge => {
                read_lock(&self.counters).contains_key(name)
                    || read_lock(&self.histograms).contains_key(name)
            }
            MetricKind::Histogram => {
                read_lock(&self.counters).contains_key(name)
                    || read_lock(&self.gauges).contains_key(name)
            }
        };

        if conflict {
            tracing::warn!(
                metric = name,
                requested = kind.as_str(),
                "metric name already registered as a different instrument type"
            );
        }
    }

    /// Get or create a counter by name.
    pub fn counter(&self, name: &str, description: &str) -> Counter {
        self.counter_with_max_cardinality(name, description, self.default_max_cardinality)
    }

    /// Get or create a counter by name with a per-metric cardinality limit.
    pub fn counter_with_max_cardinality(
        &self,
        name: &str,
        description: &str,
        max_cardinality: usize,
    ) -> Counter {
        self.register_counter(name, description, "", max_cardinality)
    }

    /// Get or create a counter with an OTLP unit (for example `s` for seconds).
    pub fn counter_with_unit(&self, name: &str, description: &str, unit: &str) -> Counter {
        self.register_counter(name, description, unit, self.default_max_cardinality)
    }

    fn register_counter(
        &self,
        name: &str,
        description: &str,
        unit: &str,
        max_cardinality: usize,
    ) -> Counter {
        // Fast path: read lock
        {
            let counters = read_lock(&self.counters);
            if let Some(c) = counters.get(name) {
                if !c.matches_metadata(description, unit, max_cardinality) {
                    tracing::warn!(
                        metric = name,
                        "counter re-registered with different metadata; using original"
                    );
                }
                return c.clone();
            }
        }
        // Slow path: write lock
        self.warn_cross_type_conflict(name, MetricKind::Counter);
        let mut counters = write_lock(&self.counters);
        counters
            .entry(name.to_string())
            .or_insert_with(|| {
                Counter::new(
                    name,
                    description,
                    unit,
                    max_cardinality,
                    self.capture_exemplars,
                )
            })
            .clone()
    }

    /// Get or create a gauge by name.
    pub fn gauge(&self, name: &str, description: &str) -> Gauge {
        self.gauge_with_max_cardinality(name, description, self.default_max_cardinality)
    }

    /// Get or create a gauge by name with a per-metric cardinality limit.
    pub fn gauge_with_max_cardinality(
        &self,
        name: &str,
        description: &str,
        max_cardinality: usize,
    ) -> Gauge {
        self.register_gauge(name, description, "", max_cardinality)
    }

    /// Get or create a gauge with an OTLP unit (for example `s` for seconds).
    pub fn gauge_with_unit(&self, name: &str, description: &str, unit: &str) -> Gauge {
        self.register_gauge(name, description, unit, self.default_max_cardinality)
    }

    fn register_gauge(
        &self,
        name: &str,
        description: &str,
        unit: &str,
        max_cardinality: usize,
    ) -> Gauge {
        // Fast path: read lock
        {
            let gauges = read_lock(&self.gauges);
            if let Some(g) = gauges.get(name) {
                if !g.matches_metadata(description, unit, max_cardinality) {
                    tracing::warn!(
                        metric = name,
                        "gauge re-registered with different metadata; using original"
                    );
                }
                return g.clone();
            }
        }
        // Slow path: write lock
        self.warn_cross_type_conflict(name, MetricKind::Gauge);
        let mut gauges = write_lock(&self.gauges);
        gauges
            .entry(name.to_string())
            .or_insert_with(|| {
                Gauge::new(
                    name,
                    description,
                    unit,
                    max_cardinality,
                    self.capture_exemplars,
                )
            })
            .clone()
    }

    /// Get or create a histogram by name.
    /// Boundaries are sorted and deduplicated at creation time.
    pub fn histogram(&self, name: &str, description: &str, boundaries: &[f64]) -> Histogram {
        self.histogram_with_max_cardinality(
            name,
            description,
            boundaries,
            self.default_max_cardinality,
        )
    }

    /// Get or create a histogram by name with a per-metric cardinality limit.
    /// Boundaries are sorted and deduplicated at creation time.
    pub fn histogram_with_max_cardinality(
        &self,
        name: &str,
        description: &str,
        boundaries: &[f64],
        max_cardinality: usize,
    ) -> Histogram {
        self.register_histogram(name, description, "", boundaries, max_cardinality)
    }

    /// Get or create a histogram with an OTLP unit (for example `s` for seconds).
    pub fn histogram_with_unit(
        &self,
        name: &str,
        description: &str,
        unit: &str,
        boundaries: &[f64],
    ) -> Histogram {
        self.register_histogram(
            name,
            description,
            unit,
            boundaries,
            self.default_max_cardinality,
        )
    }

    fn register_histogram(
        &self,
        name: &str,
        description: &str,
        unit: &str,
        boundaries: &[f64],
        max_cardinality: usize,
    ) -> Histogram {
        // Fast path: read lock
        {
            let histograms = read_lock(&self.histograms);
            if let Some(h) = histograms.get(name) {
                if !h.matches_metadata(description, unit, max_cardinality) {
                    tracing::warn!(
                        metric = name,
                        "histogram re-registered with different metadata; using original"
                    );
                } else if !h.matches_boundaries(&normalize_boundaries(boundaries)) {
                    tracing::warn!(
                        metric = name,
                        "histogram re-registered with different boundaries; using original"
                    );
                }
                return h.clone();
            }
        }
        // Slow path: write lock
        self.warn_cross_type_conflict(name, MetricKind::Histogram);
        let sorted = normalize_boundaries(boundaries);
        let mut histograms = write_lock(&self.histograms);
        histograms
            .entry(name.to_string())
            .or_insert_with(|| {
                Histogram::new(
                    name,
                    description,
                    unit,
                    sorted,
                    max_cardinality,
                    self.capture_exemplars,
                )
            })
            .clone()
    }

    /// Snapshot all metrics for encoding. Does not reset counters (cumulative).
    /// Exemplars are consumed (reset to `None`) on each collect — fresh sample each interval.
    pub fn collect(&self) -> Vec<MetricSnapshot> {
        let mut snapshots = Vec::new();

        {
            let counters = read_lock(&self.counters);
            snapshots.extend(counters.values().filter_map(Counter::snapshot));
        }

        {
            let gauges = read_lock(&self.gauges);
            snapshots.extend(gauges.values().filter_map(Gauge::snapshot));
        }

        {
            let histograms = read_lock(&self.histograms);
            snapshots.extend(histograms.values().filter_map(Histogram::snapshot));
        }

        snapshots
    }
}

fn normalize_boundaries(boundaries: &[f64]) -> Vec<f64> {
    let mut sorted: Vec<f64> = boundaries
        .iter()
        .copied()
        .filter(|b| b.is_finite())
        .collect();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    sorted.dedup();
    sorted
}

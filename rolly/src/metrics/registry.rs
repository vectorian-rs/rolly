//! Instrument registration, registry lifetime, and snapshot collection.

use std::collections::HashMap;
use std::sync::{OnceLock, RwLock};

use super::instruments::InstrumentMeta;
use super::snapshot::MetricSnapshot;
use super::{read_lock, write_lock, Counter, CounterMode, Gauge, Histogram, InstrumentOptions};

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

impl std::fmt::Debug for MetricsRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MetricsRegistry")
            .field("default_max_cardinality", &self.default_max_cardinality)
            .field("capture_exemplars", &self.capture_exemplars)
            .finish_non_exhaustive()
    }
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
            start_time_unix_nano: crate::trace_id::now_nanos(),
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
            eprintln!(
                "rolly: metric {name:?}: already registered as a different instrument type than {}",
                kind.as_str()
            );
        }
    }

    /// Get or create a counter by name.
    pub fn counter(&self, name: &str, description: &str) -> Counter {
        self.counter_with_options(name, description, InstrumentOptions::default())
    }

    /// Get or create a counter by name with a per-metric cardinality limit.
    pub fn counter_with_max_cardinality(
        &self,
        name: &str,
        description: &str,
        max_cardinality: usize,
    ) -> Counter {
        self.counter_with_options(
            name,
            description,
            InstrumentOptions::default().with_max_cardinality(max_cardinality),
        )
    }

    /// Get or create a counter with an OTLP unit (for example `s` for seconds).
    pub fn counter_with_unit(&self, name: &str, description: &str, unit: &str) -> Counter {
        self.counter_with_options(
            name,
            description,
            InstrumentOptions::default().with_unit(unit),
        )
    }

    /// Get or create a counter with custom unit and cardinality options.
    pub fn counter_with_options(
        &self,
        name: &str,
        description: &str,
        options: InstrumentOptions<'_>,
    ) -> Counter {
        self.register_counter(name, description, options, CounterMode::Ordinary)
    }

    /// Experimental counter for many threads recording the same series.
    /// New series reserve eight padded cells unless explicitly bound otherwise.
    /// Collection sums them into one cumulative point. The first registration
    /// of the name wins, including the choice of counter storage.
    #[cfg(feature = "experimental-striped-counter")]
    pub fn striped_counter(
        &self,
        name: &str,
        description: &str,
        options: InstrumentOptions<'_>,
    ) -> Counter {
        self.bindable_counter(name, description, options, super::RowStorage::Striped)
    }

    /// Opt in to stable series handles. The storage policy applies to newly
    /// admitted label sets, including dynamic adds. First registration wins.
    /// Bind known hot labels before any dynamic add to those labels: a later
    /// request for different storage does not migrate a live point.
    ///
    /// ```
    /// use rolly::{InstrumentOptions, MetricsRegistry, metrics::RowStorage};
    /// let registry = MetricsRegistry::new();
    /// let c = registry.bindable_counter("requests_total", "", InstrumentOptions::default(), RowStorage::Atomic);
    /// let hot = c.bind_with_storage(&[("route", "/checkout")], RowStorage::Striped)?;
    /// hot.add(1); // cache this handle instead of binding per request
    /// c.add(1, &[("route", "/contact")]); // dynamic labels still work
    /// # Ok::<(), rolly::metrics::BindError>(())
    /// ```
    #[cfg(feature = "experimental-striped-counter")]
    pub fn bindable_counter(
        &self,
        name: &str,
        description: &str,
        options: InstrumentOptions<'_>,
        storage: super::RowStorage,
    ) -> Counter {
        self.register_counter(name, description, options, CounterMode::Rows(storage))
    }

    fn register_counter(
        &self,
        name: &str,
        description: &str,
        options: InstrumentOptions<'_>,
        mode: CounterMode,
    ) -> Counter {
        let unit = options.unit;
        let max_cardinality = options
            .max_cardinality
            .unwrap_or(self.default_max_cardinality);
        self.get_or_register(
            &self.counters,
            MetricKind::Counter,
            name,
            |c| {
                c.meta()
                    .mismatch(description, unit, max_cardinality)
                    .or_else(|| (c.mode() != mode).then_some("counter storage"))
            },
            || {
                Counter::new(
                    self.instrument_meta(name, description, unit, max_cardinality),
                    mode,
                )
            },
        )
    }

    /// Get or create a gauge by name.
    pub fn gauge(&self, name: &str, description: &str) -> Gauge {
        self.gauge_with_options(name, description, InstrumentOptions::default())
    }

    /// Get or create a gauge by name with a per-metric cardinality limit.
    pub fn gauge_with_max_cardinality(
        &self,
        name: &str,
        description: &str,
        max_cardinality: usize,
    ) -> Gauge {
        self.gauge_with_options(
            name,
            description,
            InstrumentOptions::default().with_max_cardinality(max_cardinality),
        )
    }

    /// Get or create a gauge with an OTLP unit (for example `s` for seconds).
    pub fn gauge_with_unit(&self, name: &str, description: &str, unit: &str) -> Gauge {
        self.gauge_with_options(
            name,
            description,
            InstrumentOptions::default().with_unit(unit),
        )
    }

    /// Get or create a gauge with custom unit and cardinality options.
    pub fn gauge_with_options(
        &self,
        name: &str,
        description: &str,
        options: InstrumentOptions<'_>,
    ) -> Gauge {
        let unit = options.unit;
        let max_cardinality = options
            .max_cardinality
            .unwrap_or(self.default_max_cardinality);
        self.get_or_register(
            &self.gauges,
            MetricKind::Gauge,
            name,
            |g| g.meta().mismatch(description, unit, max_cardinality),
            || Gauge::new(self.instrument_meta(name, description, unit, max_cardinality)),
        )
    }

    /// Get or create a histogram by name.
    /// Boundaries are sorted and deduplicated at creation time.
    pub fn histogram(&self, name: &str, description: &str, boundaries: &[f64]) -> Histogram {
        self.histogram_with_options(name, description, boundaries, InstrumentOptions::default())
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
        self.histogram_with_options(
            name,
            description,
            boundaries,
            InstrumentOptions::default().with_max_cardinality(max_cardinality),
        )
    }

    /// Get or create a histogram with an OTLP unit (for example `s` for seconds).
    pub fn histogram_with_unit(
        &self,
        name: &str,
        description: &str,
        unit: &str,
        boundaries: &[f64],
    ) -> Histogram {
        self.histogram_with_options(
            name,
            description,
            boundaries,
            InstrumentOptions::default().with_unit(unit),
        )
    }

    /// Get or create a histogram with custom unit and cardinality options.
    /// Boundaries are sorted and deduplicated at creation time.
    pub fn histogram_with_options(
        &self,
        name: &str,
        description: &str,
        boundaries: &[f64],
        options: InstrumentOptions<'_>,
    ) -> Histogram {
        let unit = options.unit;
        let max_cardinality = options
            .max_cardinality
            .unwrap_or(self.default_max_cardinality);
        self.get_or_register(
            &self.histograms,
            MetricKind::Histogram,
            name,
            |h| {
                h.meta()
                    .mismatch(description, unit, max_cardinality)
                    .or_else(|| {
                        (!h.matches_boundaries(&normalize_boundaries(boundaries)))
                            .then_some("boundaries")
                    })
            },
            || {
                Histogram::new(
                    self.instrument_meta(name, description, unit, max_cardinality),
                    normalize_boundaries(boundaries),
                )
            },
        )
    }

    /// Return the instrument registered under `name`, or create it.
    ///
    /// Fast path: a read lock, plus whatever `mismatch` costs (nothing for
    /// counters and gauges; histograms normalize the requested boundaries to
    /// compare them). If an existing instrument differs (`mismatch` names what
    /// differs), the original is kept and a warning is logged.
    fn get_or_register<I: Clone>(
        &self,
        instruments: &RwLock<HashMap<String, I>>,
        kind: MetricKind,
        name: &str,
        mismatch: impl FnOnce(&I) -> Option<&'static str>,
        create: impl FnOnce() -> I,
    ) -> I {
        if let Some(existing) = read_lock(instruments).get(name) {
            if let Some(what) = mismatch(existing) {
                // Lookups are frequent; report the first mismatch only.
                static WARNED: std::sync::atomic::AtomicBool =
                    std::sync::atomic::AtomicBool::new(false);
                if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    eprintln!(
                        "rolly: metric {name:?}: {} re-registered with different {what}; \
                         using the original (further mismatches are not reported)",
                        kind.as_str()
                    );
                }
            }
            return existing.clone();
        }
        // Slow path: write lock
        self.warn_cross_type_conflict(name, kind);
        write_lock(instruments)
            .entry(name.to_string())
            .or_insert_with(create)
            .clone()
    }

    fn instrument_meta(
        &self,
        name: &str,
        description: &str,
        unit: &str,
        max_cardinality: usize,
    ) -> InstrumentMeta {
        InstrumentMeta::new(
            name,
            description,
            unit,
            max_cardinality,
            self.capture_exemplars,
        )
    }

    /// Snapshot all metrics for encoding. Does not reset counters (cumulative).
    /// Exemplars are consumed (reset to `None`) on each collect — fresh sample each interval.
    pub(crate) fn collect(&self) -> Vec<MetricSnapshot> {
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

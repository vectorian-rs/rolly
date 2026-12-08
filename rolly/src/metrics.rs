use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};

/// Recover from lock poisoning instead of cascading panics.
/// An observability library must never crash the application.
fn read_lock<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(|p| p.into_inner())
}

fn write_lock<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(|p| p.into_inner())
}

const DEFAULT_MAX_CARDINALITY: usize = 2000;

/// Pass-through hasher for pre-hashed u64 keys. Avoids double-hashing in
/// `HashMap<u64, ..>` where keys are already well-distributed FNV-1a hashes.
#[derive(Default)]
struct IdentityHasher(u64);

impl Hasher for IdentityHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, _bytes: &[u8]) {
        unreachable!("IdentityHasher only supports write_u64");
    }
    fn write_u64(&mut self, n: u64) {
        self.0 = n;
    }
}

type IdentityBuildHasher = BuildHasherDefault<IdentityHasher>;

/// Global metrics registry.
static GLOBAL_REGISTRY: OnceLock<MetricsRegistry> = OnceLock::new();

/// Get or initialize the global registry.
pub fn global_registry() -> &'static MetricsRegistry {
    GLOBAL_REGISTRY.get_or_init(MetricsRegistry::with_exemplars)
}

/// Snapshot of a single histogram data point.
pub struct HistogramDataPoint {
    pub attrs: Arc<Vec<(String, String)>>,
    pub bucket_counts: Vec<u64>,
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
                if c.inner.description != description
                    || c.inner.unit != unit
                    || c.inner.max_cardinality != max_cardinality
                {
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
            .or_insert_with(|| Counter {
                inner: Arc::new(CounterInner {
                    name: name.to_string(),
                    description: description.to_string(),
                    unit: unit.to_string(),
                    capture_exemplars: self.capture_exemplars,
                    max_cardinality,
                    overflow_warned: AtomicBool::new(false),
                    data: Mutex::new(HashMap::with_hasher(IdentityBuildHasher::default())),
                }),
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
                if g.inner.description != description
                    || g.inner.unit != unit
                    || g.inner.max_cardinality != max_cardinality
                {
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
            .or_insert_with(|| Gauge {
                inner: Arc::new(GaugeInner {
                    name: name.to_string(),
                    description: description.to_string(),
                    unit: unit.to_string(),
                    capture_exemplars: self.capture_exemplars,
                    max_cardinality,
                    overflow_warned: AtomicBool::new(false),
                    data: Mutex::new(HashMap::with_hasher(IdentityBuildHasher::default())),
                }),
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
                if h.inner.description != description
                    || h.inner.unit != unit
                    || h.inner.max_cardinality != max_cardinality
                {
                    tracing::warn!(
                        metric = name,
                        "histogram re-registered with different metadata; using original"
                    );
                } else {
                    // Normalize incoming boundaries for comparison
                    let mut incoming: Vec<f64> = boundaries
                        .iter()
                        .copied()
                        .filter(|b| b.is_finite())
                        .collect();
                    incoming.sort_by(|a, b| a.partial_cmp(b).unwrap());
                    incoming.dedup();
                    if h.inner.boundaries != incoming {
                        tracing::warn!(
                            metric = name,
                            "histogram re-registered with different boundaries; using original"
                        );
                    }
                }
                return h.clone();
            }
        }
        // Slow path: write lock
        self.warn_cross_type_conflict(name, MetricKind::Histogram);
        let mut sorted: Vec<f64> = boundaries
            .iter()
            .copied()
            .filter(|b| b.is_finite())
            .collect();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
        sorted.dedup();
        let mut histograms = write_lock(&self.histograms);
        histograms
            .entry(name.to_string())
            .or_insert_with(|| Histogram {
                inner: Arc::new(HistogramInner {
                    name: name.to_string(),
                    description: description.to_string(),
                    unit: unit.to_string(),
                    capture_exemplars: self.capture_exemplars,
                    boundaries: sorted,
                    max_cardinality,
                    overflow_warned: AtomicBool::new(false),
                    data: Mutex::new(HashMap::with_hasher(IdentityBuildHasher::default())),
                }),
            })
            .clone()
    }

    /// Snapshot all metrics for encoding. Does not reset counters (cumulative).
    /// Exemplars are consumed (reset to `None`) on each collect — fresh sample each interval.
    pub fn collect(&self) -> Vec<MetricSnapshot> {
        let mut snapshots = Vec::new();

        {
            let counters = read_lock(&self.counters);
            for counter in counters.values() {
                let mut data = counter.inner.data.lock().unwrap_or_else(|p| p.into_inner());
                if data.is_empty() {
                    continue;
                }
                let data_points: Vec<_> = data
                    .values_mut()
                    .map(|(attrs, val, exemplar)| (Arc::clone(attrs), *val, exemplar.take()))
                    .collect();
                snapshots.push(MetricSnapshot::Counter {
                    name: counter.inner.name.clone(),
                    description: counter.inner.description.clone(),
                    unit: counter.inner.unit.clone(),
                    data_points,
                });
            }
        }

        {
            let gauges = read_lock(&self.gauges);
            for gauge in gauges.values() {
                let mut data = gauge.inner.data.lock().unwrap_or_else(|p| p.into_inner());
                if data.is_empty() {
                    continue;
                }
                let data_points: Vec<_> = data
                    .values_mut()
                    .map(|(attrs, val, exemplar)| (Arc::clone(attrs), *val, exemplar.take()))
                    .collect();
                snapshots.push(MetricSnapshot::Gauge {
                    name: gauge.inner.name.clone(),
                    description: gauge.inner.description.clone(),
                    unit: gauge.inner.unit.clone(),
                    data_points,
                });
            }
        }

        {
            let histograms = read_lock(&self.histograms);
            for histogram in histograms.values() {
                let mut data = histogram
                    .inner
                    .data
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                if data.is_empty() {
                    continue;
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
                snapshots.push(MetricSnapshot::Histogram {
                    name: histogram.inner.name.clone(),
                    description: histogram.inner.description.clone(),
                    unit: histogram.inner.unit.clone(),
                    boundaries: histogram.inner.boundaries.clone(),
                    data_points,
                });
            }
        }

        snapshots
    }
}

/// Order-independent hash of attribute pairs using commutative wrapping-add of
/// per-pair FNV-1a hashes. Single pass, zero allocations.
fn attrs_hash_unordered(attrs: &[(&str, &str)]) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf29ce484222325;
    const FNV_PRIME: u64 = 0x100000001b3;

    let mut combined: u64 = 0;
    for &(k, v) in attrs {
        let mut h: u64 = FNV_OFFSET;
        for byte in k.as_bytes() {
            h ^= *byte as u64;
            h = h.wrapping_mul(FNV_PRIME);
        }
        // separator so ("ab","c") != ("a","bc")
        h ^= 0xff;
        h = h.wrapping_mul(FNV_PRIME);
        for byte in v.as_bytes() {
            h ^= *byte as u64;
            h = h.wrapping_mul(FNV_PRIME);
        }
        combined = combined.wrapping_add(h);
    }
    combined
}

/// Sort and own attribute pairs, wrapped in Arc for zero-copy snapshots.
fn owned_attrs(attrs: &[(&str, &str)]) -> Arc<Vec<(String, String)>> {
    let mut owned: Vec<(String, String)> = attrs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    owned.sort();
    Arc::new(owned)
}

/// Check whether stored attrs match incoming attrs (order-independent).
/// Returns false on hash collision (different attr sets with same hash).
///
/// Fast path: if incoming is already sorted (common case when callers
/// are consistent), comparison is O(n) with zero allocation.
fn attrs_match(stored: &[(String, String)], incoming: &[(&str, &str)]) -> bool {
    if stored.len() != incoming.len() {
        return false;
    }
    // Try direct comparison first (zero-alloc if incoming is already sorted)
    let direct_match = stored
        .iter()
        .zip(incoming.iter())
        .all(|((sk, sv), (ik, iv))| sk.as_str() == *ik && sv.as_str() == *iv);
    if direct_match {
        return true;
    }
    // Fallback: sort incoming for order-independent comparison
    let mut incoming_sorted: Vec<(&str, &str)> = incoming.to_vec();
    incoming_sorted.sort();
    stored
        .iter()
        .zip(incoming_sorted.iter())
        .all(|((sk, sv), (ik, iv))| sk.as_str() == *ik && sv.as_str() == *iv)
}

/// Read the current span's trace_id and span_id from the tracing subscriber.
/// Returns `None` when no span is active or no `SpanFields` extension is found.
fn current_trace_context() -> Option<([u8; 16], [u8; 8])> {
    let mut result = None;
    tracing::Span::current().with_subscriber(|(id, dispatch)| {
        use tracing_subscriber::registry::LookupSpan;
        if let Some(registry) = dispatch.downcast_ref::<tracing_subscriber::Registry>() {
            if let Some(span_ref) = registry.span(id) {
                let ext = span_ref.extensions();
                if let Some(fields) = ext.get::<crate::otlp_layer::SpanFields>() {
                    result = Some((fields.trace_id, fields.span_id));
                } else {
                    for ancestor in span_ref.scope().skip(1) {
                        let ext = ancestor.extensions();
                        if let Some(fields) = ext.get::<crate::otlp_layer::SpanFields>() {
                            result = Some((fields.trace_id, fields.span_id));
                            break;
                        }
                    }
                }
            }
        }
    });
    result
}

/// Capture an exemplar from the current trace context if enabled and available.
/// Skips all-zero trace_ids (no active trace).
fn capture_exemplar(enabled: bool, value: ExemplarValue) -> Option<Exemplar> {
    // Fast bail: single Relaxed atomic load (~1ns) when no tracing subscriber is installed.
    if !enabled || !tracing::dispatcher::has_been_set() {
        return None;
    }
    let (trace_id, span_id) = current_trace_context()?;
    if trace_id == [0u8; 16] {
        return None;
    }
    let time_unix_nano = crate::otlp_layer::now_nanos();
    Some(Exemplar {
        trace_id,
        span_id,
        time_unix_nano,
        value,
    })
}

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

// --- Public API ---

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
mod kani_proofs {
    use super::*;

    /// attrs_hash_unordered never panics for 0..=3 attributes
    /// with key/value lengths 0..=3 bytes each.
    #[kani::proof]
    #[kani::unwind(5)]
    fn attrs_hash_no_panic() {
        let count: usize = kani::any();
        kani::assume(count <= 3);

        let k0: [u8; 3] = kani::any();
        let v0: [u8; 3] = kani::any();
        let k1: [u8; 3] = kani::any();
        let v1: [u8; 3] = kani::any();
        let k2: [u8; 3] = kani::any();
        let v2: [u8; 3] = kani::any();

        let kl0: usize = kani::any();
        kani::assume(kl0 <= 3);
        let vl0: usize = kani::any();
        kani::assume(vl0 <= 3);
        let kl1: usize = kani::any();
        kani::assume(kl1 <= 3);
        let vl1: usize = kani::any();
        kani::assume(vl1 <= 3);
        let kl2: usize = kani::any();
        kani::assume(kl2 <= 3);
        let vl2: usize = kani::any();
        kani::assume(vl2 <= 3);

        // Ensure all bytes are valid UTF-8 (ASCII subset)
        for b in k0
            .iter()
            .chain(v0.iter())
            .chain(k1.iter())
            .chain(v1.iter())
            .chain(k2.iter())
            .chain(v2.iter())
        {
            kani::assume(*b < 128);
        }

        let s_k0 = core::str::from_utf8(&k0[..kl0]).unwrap();
        let s_v0 = core::str::from_utf8(&v0[..vl0]).unwrap();
        let s_k1 = core::str::from_utf8(&k1[..kl1]).unwrap();
        let s_v1 = core::str::from_utf8(&v1[..vl1]).unwrap();
        let s_k2 = core::str::from_utf8(&k2[..kl2]).unwrap();
        let s_v2 = core::str::from_utf8(&v2[..vl2]).unwrap();

        let all = [(s_k0, s_v0), (s_k1, s_v1), (s_k2, s_v2)];
        let _ = attrs_hash_unordered(&all[..count]);
    }

    /// wrapping_add is commutative, so hash is order-independent for 2 attrs.
    #[kani::proof]
    #[kani::unwind(5)]
    fn attrs_hash_order_independent() {
        let k0: [u8; 2] = kani::any();
        let v0: [u8; 2] = kani::any();
        let k1: [u8; 2] = kani::any();
        let v1: [u8; 2] = kani::any();

        for b in k0.iter().chain(v0.iter()).chain(k1.iter()).chain(v1.iter()) {
            kani::assume(*b < 128);
        }

        let sk0 = core::str::from_utf8(&k0).unwrap();
        let sv0 = core::str::from_utf8(&v0).unwrap();
        let sk1 = core::str::from_utf8(&k1).unwrap();
        let sv1 = core::str::from_utf8(&v1).unwrap();

        let ab = [(sk0, sv0), (sk1, sv1)];
        let ba = [(sk1, sv1), (sk0, sv0)];

        assert!(attrs_hash_unordered(&ab) == attrs_hash_unordered(&ba));
    }

    /// Empty attrs always hashes to 0.
    #[kani::proof]
    fn attrs_hash_empty_is_zero() {
        let empty: &[(&str, &str)] = &[];
        assert!(attrs_hash_unordered(empty) == 0);
    }

    /// partition_point on histogram boundaries never panics and returns
    /// a valid bucket index for any f64 value and any boundary set.
    #[kani::proof]
    #[kani::unwind(5)]
    fn partition_point_valid_bucket() {
        let count: usize = kani::any();
        kani::assume(count <= 3);

        let b0: f64 = kani::any();
        let b1: f64 = kani::any();
        let b2: f64 = kani::any();

        // Boundaries must be finite and sorted ascending (as in real histogram setup)
        kani::assume(b0.is_finite() && b1.is_finite() && b2.is_finite());
        kani::assume(b0 <= b1 && b1 <= b2);

        let boundaries = [b0, b1, b2];
        let bounds = &boundaries[..count];

        let value: f64 = kani::any();
        kani::assume(value.is_finite());

        let idx = bounds.partition_point(|&b| b <= value);
        // bucket_counts has len = boundaries.len() + 1
        assert!(idx <= count);
    }
}

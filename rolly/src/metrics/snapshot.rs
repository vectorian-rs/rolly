//! Internal metric snapshots shared by collection and the OTLP encoder.

use std::sync::Arc;

/// Snapshot of a single histogram data point.
pub struct HistogramDataPoint {
    /// Attribute set identifying the time series.
    pub attrs: Attrs,
    /// Observation counts by bucket, including the final unbounded bucket.
    pub bucket_counts: Vec<u64>,
    /// Sum of all observations. Each observation is finite, but the running
    /// sum can overflow to ±infinity; it then stays non-finite, and the OTLP
    /// encoder omits the optional `sum` field instead of exporting it.
    pub sum: f64,
    /// Total observations in the series.
    pub count: u64,
    /// Smallest observed value.
    pub min: f64,
    /// Largest observed value.
    pub max: f64,
    /// Most recent sampled observation, if present.
    pub exemplar: Option<Exemplar>,
}

/// An exemplar linking a metric data point to a trace.
#[derive(Clone, Debug)]
pub struct Exemplar {
    /// Trace in which the measurement was recorded.
    pub trace_id: [u8; 16],
    /// Span in which the measurement was recorded.
    pub span_id: [u8; 8],
    /// Measurement timestamp in nanoseconds since the Unix epoch.
    pub time_unix_nano: u64,
    /// Value observed in the sampled span.
    pub value: ExemplarValue,
}

/// The measured value attached to an exemplar.
#[derive(Clone, Debug)]
pub enum ExemplarValue {
    /// Integer counter measurement.
    Int(i64),
    /// Floating-point gauge or histogram measurement.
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
    /// Cumulative monotonic sum.
    Counter {
        /// Instrument name.
        name: String,
        /// Instrument description.
        description: String,
        /// Measurement unit.
        unit: String,
        /// One cumulative value per attribute set.
        data_points: Vec<CounterDataPoint>,
    },
    /// Last recorded values.
    Gauge {
        /// Instrument name.
        name: String,
        /// Instrument description.
        description: String,
        /// Measurement unit.
        unit: String,
        /// One last value per attribute set.
        data_points: Vec<GaugeDataPoint>,
    },
    /// Cumulative distribution of observations.
    Histogram {
        /// Instrument name.
        name: String,
        /// Instrument description.
        description: String,
        /// Measurement unit.
        unit: String,
        /// Sorted, inclusive upper bounds of the finite buckets.
        boundaries: Vec<f64>,
        /// One distribution per attribute set.
        data_points: Vec<HistogramDataPoint>,
    },
}

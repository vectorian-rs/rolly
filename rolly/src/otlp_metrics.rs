use crate::metrics::snapshot::{
    CounterDataPoint, Exemplar, ExemplarValue, GaugeDataPoint, HistogramDataPoint, MetricSnapshot,
};
use crate::otlp_trace::{encode_resource, encode_scope, KeyValue};
use crate::proto::*;

/// Encode a KeyValue from (String, String) attribute pairs.
/// Uses field 1 = key (string), field 2 = value (AnyValue message with string_value field 1).
fn encode_attr_key_value(buf: &mut Vec<u8>, key: &str, value: &str) {
    encode_string_field(buf, 1, key);
    encode_message_field_in_place(buf, 2, |buf| {
        encode_string_field(buf, 1, value); // AnyValue.string_value = field 1
    });
}

/// Encode an Exemplar message.
///
/// Exemplar fields:
///   time_unix_nano(2), as_double(3), span_id(4), trace_id(5), as_int(6)
fn encode_exemplar(buf: &mut Vec<u8>, exemplar: &Exemplar) {
    encode_fixed64_field(buf, 2, exemplar.time_unix_nano);
    match exemplar.value {
        ExemplarValue::Double(v) => {
            encode_fixed64_field_always(buf, 3, v.to_bits());
        }
        ExemplarValue::Int(v) => {
            encode_fixed64_field_always(buf, 6, v as u64);
        }
    }
    encode_bytes_field(buf, 4, &exemplar.span_id);
    encode_bytes_field(buf, 5, &exemplar.trace_id);
}

/// Encode a NumberDataPoint for a counter (as_int, field 6 = sfixed64).
///
/// NumberDataPoint fields:
///   attributes(7), start_time_unix_nano(2), time_unix_nano(3), exemplars(5), as_int(6)
fn encode_counter_data_point(
    buf: &mut Vec<u8>,
    attrs: &[(String, String)],
    start_time_unix_nano: u64,
    time_unix_nano: u64,
    value: i64,
    exemplar: &Option<Exemplar>,
) {
    encode_fixed64_field(buf, 2, start_time_unix_nano);
    encode_fixed64_field(buf, 3, time_unix_nano);
    if let Some(ex) = exemplar {
        encode_message_field_in_place(buf, 5, |buf| {
            encode_exemplar(buf, ex);
        });
    }
    // as_int: field 6, fixed64 (sfixed64 on the wire)
    encode_fixed64_field_always(buf, 6, value as u64);
    for (k, v) in attrs {
        encode_message_field_in_place(buf, 7, |buf| {
            encode_attr_key_value(buf, k, v);
        });
    }
}

/// Encode a NumberDataPoint for a gauge (as_double, field 4 = fixed64).
///
/// NumberDataPoint fields:
///   attributes(7), start_time_unix_nano(2), time_unix_nano(3), as_double(4), exemplars(5)
fn encode_gauge_data_point(
    buf: &mut Vec<u8>,
    attrs: &[(String, String)],
    start_time_unix_nano: u64,
    time_unix_nano: u64,
    value: f64,
    exemplar: &Option<Exemplar>,
) {
    encode_fixed64_field(buf, 2, start_time_unix_nano);
    encode_fixed64_field(buf, 3, time_unix_nano);
    // as_double: field 4, fixed64
    encode_fixed64_field_always(buf, 4, value.to_bits());
    if let Some(ex) = exemplar {
        encode_message_field_in_place(buf, 5, |buf| {
            encode_exemplar(buf, ex);
        });
    }
    for (k, v) in attrs {
        encode_message_field_in_place(buf, 7, |buf| {
            encode_attr_key_value(buf, k, v);
        });
    }
}

/// Encode a Sum message (field 7 of Metric).
///
/// Sum fields:
///   data_points(1), aggregation_temporality(2), is_monotonic(3)
fn encode_sum(buf: &mut Vec<u8>, data_points: &[CounterDataPoint], start_time: u64, time: u64) {
    for (attrs, value, exemplar) in data_points {
        encode_message_field_in_place(buf, 1, |buf| {
            encode_counter_data_point(buf, attrs, start_time, time, *value, exemplar);
        });
    }
    // CUMULATIVE = 2
    encode_varint_field(buf, 2, 2);
    // is_monotonic = true
    encode_varint_field(buf, 3, 1);
}

/// Encode a Gauge message (field 5 of Metric).
///
/// Gauge fields:
///   data_points(1)
fn encode_gauge_msg(buf: &mut Vec<u8>, data_points: &[GaugeDataPoint], start_time: u64, time: u64) {
    for (attrs, value, exemplar) in data_points {
        encode_message_field_in_place(buf, 1, |buf| {
            encode_gauge_data_point(buf, attrs, start_time, time, *value, exemplar);
        });
    }
}

/// Encode a HistogramDataPoint.
///
/// HistogramDataPoint fields:
///   start_time_unix_nano(2), time_unix_nano(3), count(4), sum(5),
///   bucket_counts(6), explicit_bounds(7), attributes(9), min(11), max(12)
fn encode_histogram_data_point(
    buf: &mut Vec<u8>,
    dp: &HistogramDataPoint,
    boundaries: &[f64],
    start_time_unix_nano: u64,
    time_unix_nano: u64,
) {
    encode_fixed64_field(buf, 2, start_time_unix_nano);
    encode_fixed64_field(buf, 3, time_unix_nano);
    // count: field 4, fixed64 — always encode
    encode_fixed64_field_always(buf, 4, dp.count);
    // sum: field 5 (optional double), fixed64 bits. Encoded even when zero,
    // but omitted when finite observations overflowed it to ±infinity.
    if dp.sum.is_finite() {
        encode_fixed64_field_always(buf, 5, dp.sum.to_bits());
    }
    // bucket_counts: field 6, packed repeated fixed64
    encode_packed_fixed64_field(buf, 6, &dp.bucket_counts);
    // explicit_bounds: field 7, packed repeated double
    encode_packed_double_field(buf, 7, boundaries);
    // attributes: field 9, repeated KeyValue
    for (k, v) in dp.attrs.iter() {
        encode_message_field_in_place(buf, 9, |buf| {
            encode_attr_key_value(buf, k, v);
        });
    }
    // exemplars: field 8, repeated Exemplar
    if let Some(ref ex) = dp.exemplar {
        encode_message_field_in_place(buf, 8, |buf| {
            encode_exemplar(buf, ex);
        });
    }
    // min: field 11, double as fixed64 bits — always encode
    encode_fixed64_field_always(buf, 11, dp.min.to_bits());
    // max: field 12, double as fixed64 bits — always encode
    encode_fixed64_field_always(buf, 12, dp.max.to_bits());
}

/// Encode a Histogram message (field 9 of Metric).
///
/// Histogram fields:
///   data_points(1), aggregation_temporality(2)
fn encode_histogram_msg(
    buf: &mut Vec<u8>,
    data_points: &[HistogramDataPoint],
    boundaries: &[f64],
    start_time: u64,
    time: u64,
) {
    for dp in data_points {
        encode_message_field_in_place(buf, 1, |buf| {
            encode_histogram_data_point(buf, dp, boundaries, start_time, time);
        });
    }
    // CUMULATIVE = 2
    encode_varint_field(buf, 2, 2);
}

/// Encode a single Metric message.
///
/// Metric fields:
///   name(1), description(2), unit(3), gauge(5), sum(7), histogram(9)
fn encode_metric(buf: &mut Vec<u8>, snapshot: &MetricSnapshot, start_time: u64, time: u64) {
    match snapshot {
        MetricSnapshot::Counter {
            name,
            description,
            unit,
            data_points,
        } => {
            encode_string_field(buf, 1, name);
            encode_string_field(buf, 2, description);
            encode_string_field(buf, 3, unit);
            // Sum (field 7)
            encode_message_field_in_place(buf, 7, |buf| {
                encode_sum(buf, data_points, start_time, time);
            });
        }
        MetricSnapshot::Gauge {
            name,
            description,
            unit,
            data_points,
        } => {
            encode_string_field(buf, 1, name);
            encode_string_field(buf, 2, description);
            encode_string_field(buf, 3, unit);
            // Gauge (field 5)
            encode_message_field_in_place(buf, 5, |buf| {
                encode_gauge_msg(buf, data_points, start_time, time);
            });
        }
        MetricSnapshot::Histogram {
            name,
            description,
            unit,
            boundaries,
            data_points,
        } => {
            encode_string_field(buf, 1, name);
            encode_string_field(buf, 2, description);
            encode_string_field(buf, 3, unit);
            // Histogram (field 9)
            encode_message_field_in_place(buf, 9, |buf| {
                encode_histogram_msg(buf, data_points, boundaries, start_time, time);
            });
        }
    }
}

/// Encode a full ExportMetricsServiceRequest.
///
/// Structure:
///   ExportMetricsServiceRequest { resource_metrics: \[ResourceMetrics\] }
///     ResourceMetrics { resource(1), scope_metrics(2) }
///       ScopeMetrics { scope(1), metrics(2) }
pub fn encode_export_metrics_request(
    resource_attrs: &[KeyValue],
    scope_name: &str,
    scope_version: &str,
    snapshots: &[MetricSnapshot],
    start_time_unix_nano: u64,
    time_unix_nano: u64,
) -> Vec<u8> {
    let mut request_buf = Vec::new();
    // ResourceMetrics (field 1 of ExportMetricsServiceRequest)
    encode_message_field_in_place(&mut request_buf, 1, |buf| {
        // Resource (field 1 of ResourceMetrics)
        encode_message_field_in_place(buf, 1, |buf| {
            encode_resource(buf, resource_attrs);
        });
        // ScopeMetrics (field 2 of ResourceMetrics)
        encode_message_field_in_place(buf, 2, |buf| {
            // InstrumentationScope (field 1 of ScopeMetrics)
            encode_message_field_in_place(buf, 1, |buf| {
                encode_scope(buf, scope_name, scope_version);
            });
            // Metrics (field 2 of ScopeMetrics, repeated)
            for snapshot in snapshots {
                encode_message_field_in_place(buf, 2, |buf| {
                    encode_metric(buf, snapshot, start_time_unix_nano, time_unix_nano);
                });
            }
        });
    });
    request_buf
}

#[cfg(test)]
mod tests;

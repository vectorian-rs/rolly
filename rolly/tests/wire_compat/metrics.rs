use std::sync::Arc;

use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use prost::Message;
use rolly::bench::{
    encode_export_metrics_request, Exemplar, ExemplarValue, HistogramDataPoint, MetricSnapshot,
};

use super::resource_attrs;

#[test]
fn counter_metric_decodes_via_prost() {
    let snapshots = vec![MetricSnapshot::Counter {
        name: "http_requests_total".into(),
        description: "Total HTTP requests".into(),
        unit: String::new(),
        data_points: vec![(
            Arc::new(vec![
                ("method".into(), "GET".into()),
                ("status".into(), "200".into()),
            ]),
            42,
            None,
        )],
    }];

    let bytes = encode_export_metrics_request(
        &resource_attrs(),
        "rolly",
        "1.0.0",
        &snapshots,
        1_000_000_000,
        2_000_000_000,
    );
    let req = ExportMetricsServiceRequest::decode(bytes.as_slice()).expect("decode failed");

    assert_eq!(req.resource_metrics.len(), 1);
    let rm = &req.resource_metrics[0];
    let sm = &rm.scope_metrics[0];
    assert_eq!(sm.metrics.len(), 1);

    let m = &sm.metrics[0];
    assert_eq!(m.name, "http_requests_total");
    assert_eq!(m.description, "Total HTTP requests");

    // Sum
    let sum = m.data.as_ref().unwrap();
    match sum {
        opentelemetry_proto::tonic::metrics::v1::metric::Data::Sum(s) => {
            assert!(s.is_monotonic);
            assert_eq!(s.aggregation_temporality, 2); // CUMULATIVE
            assert_eq!(s.data_points.len(), 1);
            let dp = &s.data_points[0];
            assert_eq!(
                dp.value,
                Some(opentelemetry_proto::tonic::metrics::v1::number_data_point::Value::AsInt(42))
            );
            // Attributes
            assert_eq!(dp.attributes.len(), 2);
        }
        other => panic!("expected Sum, got {:?}", other),
    }
}

#[test]
fn gauge_metric_decodes_via_prost() {
    let snapshots = vec![MetricSnapshot::Gauge {
        name: "cpu_usage".into(),
        description: "CPU usage".into(),
        unit: String::new(),
        data_points: vec![(Arc::new(vec![("core".into(), "0".into())]), 75.5, None)],
    }];

    let bytes = encode_export_metrics_request(
        &resource_attrs(),
        "rolly",
        "1.0.0",
        &snapshots,
        1_000_000_000,
        2_000_000_000,
    );
    let req = ExportMetricsServiceRequest::decode(bytes.as_slice()).expect("decode failed");

    let m = &req.resource_metrics[0].scope_metrics[0].metrics[0];
    assert_eq!(m.name, "cpu_usage");

    match m.data.as_ref().unwrap() {
        opentelemetry_proto::tonic::metrics::v1::metric::Data::Gauge(g) => {
            assert_eq!(g.data_points.len(), 1);
            let dp = &g.data_points[0];
            assert_eq!(
                dp.value,
                Some(
                    opentelemetry_proto::tonic::metrics::v1::number_data_point::Value::AsDouble(
                        75.5
                    )
                )
            );
        }
        other => panic!("expected Gauge, got {:?}", other),
    }
}

#[test]
fn histogram_metric_decodes_via_prost() {
    let snapshots = vec![MetricSnapshot::Histogram {
        name: "request_duration_ms".into(),
        description: "Request duration in milliseconds".into(),
        unit: String::new(),
        boundaries: vec![10.0, 50.0, 100.0, 500.0],
        data_points: vec![HistogramDataPoint {
            attrs: Arc::new(vec![
                ("method".into(), "GET".into()),
                ("path".into(), "/api".into()),
            ]),
            bucket_counts: vec![5, 15, 8, 3, 1],
            sum: 2345.6,
            count: 32,
            min: 2.1,
            max: 750.0,
            exemplar: None,
        }],
    }];

    let bytes = encode_export_metrics_request(
        &resource_attrs(),
        "rolly",
        "1.0.0",
        &snapshots,
        1_000_000_000,
        2_000_000_000,
    );
    let req = ExportMetricsServiceRequest::decode(bytes.as_slice()).expect("decode failed");

    let m = &req.resource_metrics[0].scope_metrics[0].metrics[0];
    assert_eq!(m.name, "request_duration_ms");
    assert_eq!(m.description, "Request duration in milliseconds");

    match m.data.as_ref().unwrap() {
        opentelemetry_proto::tonic::metrics::v1::metric::Data::Histogram(h) => {
            assert_eq!(h.aggregation_temporality, 2); // CUMULATIVE
            assert_eq!(h.data_points.len(), 1);

            let dp = &h.data_points[0];
            assert_eq!(dp.count, 32);
            assert!((dp.sum.unwrap() - 2345.6).abs() < f64::EPSILON);
            assert_eq!(dp.bucket_counts, vec![5, 15, 8, 3, 1]);
            assert_eq!(dp.explicit_bounds, vec![10.0, 50.0, 100.0, 500.0]);
            assert!((dp.min.unwrap() - 2.1).abs() < f64::EPSILON);
            assert!((dp.max.unwrap() - 750.0).abs() < f64::EPSILON);

            // Attributes
            assert_eq!(dp.attributes.len(), 2);
            let attr_keys: Vec<&str> = dp.attributes.iter().map(|a| a.key.as_str()).collect();
            assert!(attr_keys.contains(&"method"));
            assert!(attr_keys.contains(&"path"));
        }
        other => panic!("expected Histogram, got {:?}", other),
    }
}

#[test]
fn histogram_multiple_data_points_decode() {
    let snapshots = vec![MetricSnapshot::Histogram {
        name: "latency".into(),
        description: String::new(),
        unit: String::new(),
        boundaries: vec![10.0, 100.0],
        data_points: vec![
            HistogramDataPoint {
                attrs: Arc::new(vec![("method".into(), "GET".into())]),
                bucket_counts: vec![5, 3, 1],
                sum: 200.0,
                count: 9,
                min: 1.0,
                max: 150.0,
                exemplar: None,
            },
            HistogramDataPoint {
                attrs: Arc::new(vec![("method".into(), "POST".into())]),
                bucket_counts: vec![2, 8, 0],
                sum: 450.0,
                count: 10,
                min: 3.0,
                max: 95.0,
                exemplar: None,
            },
        ],
    }];

    let bytes =
        encode_export_metrics_request(&resource_attrs(), "rolly", "1.0.0", &snapshots, 0, 0);
    let req = ExportMetricsServiceRequest::decode(bytes.as_slice()).expect("decode failed");

    match req.resource_metrics[0].scope_metrics[0].metrics[0]
        .data
        .as_ref()
        .unwrap()
    {
        opentelemetry_proto::tonic::metrics::v1::metric::Data::Histogram(h) => {
            assert_eq!(h.data_points.len(), 2);
        }
        other => panic!("expected Histogram, got {:?}", other),
    }
}

#[test]
fn mixed_metrics_decode() {
    let snapshots = vec![
        MetricSnapshot::Counter {
            name: "requests".into(),
            description: String::new(),
            unit: String::new(),
            data_points: vec![(Arc::new(vec![]), 100, None)],
        },
        MetricSnapshot::Gauge {
            name: "temperature".into(),
            description: String::new(),
            unit: String::new(),
            data_points: vec![(Arc::new(vec![]), 36.6, None)],
        },
        MetricSnapshot::Histogram {
            name: "latency".into(),
            description: String::new(),
            unit: String::new(),
            boundaries: vec![10.0],
            data_points: vec![HistogramDataPoint {
                attrs: Arc::new(vec![]),
                bucket_counts: vec![1, 1],
                sum: 15.0,
                count: 2,
                min: 5.0,
                max: 10.0,
                exemplar: None,
            }],
        },
    ];

    let bytes =
        encode_export_metrics_request(&resource_attrs(), "rolly", "1.0.0", &snapshots, 0, 0);
    let req = ExportMetricsServiceRequest::decode(bytes.as_slice()).expect("decode failed");

    let metrics = &req.resource_metrics[0].scope_metrics[0].metrics;
    assert_eq!(metrics.len(), 3);

    let names: Vec<&str> = metrics.iter().map(|m| m.name.as_str()).collect();
    assert!(names.contains(&"requests"));
    assert!(names.contains(&"temperature"));
    assert!(names.contains(&"latency"));

    // Verify types
    for m in metrics {
        match m.name.as_str() {
            "requests" => assert!(matches!(
                m.data,
                Some(opentelemetry_proto::tonic::metrics::v1::metric::Data::Sum(
                    _
                ))
            )),
            "temperature" => assert!(matches!(
                m.data,
                Some(opentelemetry_proto::tonic::metrics::v1::metric::Data::Gauge(_))
            )),
            "latency" => assert!(matches!(
                m.data,
                Some(opentelemetry_proto::tonic::metrics::v1::metric::Data::Histogram(_))
            )),
            other => panic!("unexpected metric: {}", other),
        }
    }
}

#[test]
fn counter_with_exemplar_decodes_via_prost() {
    let exemplar = Some(Exemplar {
        trace_id: [
            0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0x0C, 0x0D, 0x0E,
            0x0F, 0x10,
        ],
        span_id: [0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7, 0xA8],
        time_unix_nano: 5_000_000_000,
        value: ExemplarValue::Int(42),
    });
    let snapshots = vec![MetricSnapshot::Counter {
        name: "exemplar_counter".into(),
        description: String::new(),
        unit: String::new(),
        data_points: vec![(Arc::new(vec![]), 42, exemplar)],
    }];

    let bytes = encode_export_metrics_request(
        &resource_attrs(),
        "rolly",
        "1.0.0",
        &snapshots,
        1_000_000_000,
        2_000_000_000,
    );
    let req = ExportMetricsServiceRequest::decode(bytes.as_slice()).expect("decode failed");

    let m = &req.resource_metrics[0].scope_metrics[0].metrics[0];
    match m.data.as_ref().unwrap() {
        opentelemetry_proto::tonic::metrics::v1::metric::Data::Sum(s) => {
            let dp = &s.data_points[0];
            assert_eq!(dp.exemplars.len(), 1);
            let ex = &dp.exemplars[0];
            assert_eq!(
                ex.trace_id,
                vec![
                    0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0x0C, 0x0D,
                    0x0E, 0x0F, 0x10
                ]
            );
            assert_eq!(
                ex.span_id,
                vec![0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7, 0xA8]
            );
            assert_eq!(ex.time_unix_nano, 5_000_000_000);
            assert_eq!(
                ex.value,
                Some(opentelemetry_proto::tonic::metrics::v1::exemplar::Value::AsInt(42))
            );
        }
        other => panic!("expected Sum, got {:?}", other),
    }
}

#[test]
fn histogram_with_exemplar_decodes_via_prost() {
    let exemplar = Some(Exemplar {
        trace_id: [0xAA; 16],
        span_id: [0xBB; 8],
        time_unix_nano: 9_000_000_000,
        value: ExemplarValue::Double(42.5),
    });
    let snapshots = vec![MetricSnapshot::Histogram {
        name: "exemplar_hist".into(),
        description: String::new(),
        unit: String::new(),
        boundaries: vec![10.0],
        data_points: vec![HistogramDataPoint {
            attrs: Arc::new(vec![]),
            bucket_counts: vec![1, 0],
            sum: 42.5,
            count: 1,
            min: 42.5,
            max: 42.5,
            exemplar,
        }],
    }];

    let bytes = encode_export_metrics_request(
        &resource_attrs(),
        "rolly",
        "1.0.0",
        &snapshots,
        1_000_000_000,
        2_000_000_000,
    );
    let req = ExportMetricsServiceRequest::decode(bytes.as_slice()).expect("decode failed");

    let m = &req.resource_metrics[0].scope_metrics[0].metrics[0];
    match m.data.as_ref().unwrap() {
        opentelemetry_proto::tonic::metrics::v1::metric::Data::Histogram(h) => {
            let dp = &h.data_points[0];
            assert_eq!(dp.exemplars.len(), 1);
            let ex = &dp.exemplars[0];
            assert_eq!(ex.trace_id, vec![0xAA; 16]);
            assert_eq!(ex.span_id, vec![0xBB; 8]);
            assert_eq!(ex.time_unix_nano, 9_000_000_000);
            assert_eq!(
                ex.value,
                Some(opentelemetry_proto::tonic::metrics::v1::exemplar::Value::AsDouble(42.5))
            );
        }
        other => panic!("expected Histogram, got {:?}", other),
    }
}

/// Observe `values` in a fresh registry histogram (bounds `[1.0]`), encode it,
/// and decode the single data point with the reference protobuf types.
fn decode_histogram_point(
    values: &[f64],
) -> opentelemetry_proto::tonic::metrics::v1::HistogramDataPoint {
    let registry = rolly::MetricsRegistry::new();
    let histogram = registry.histogram("h", "test", &[1.0]);
    for &value in values {
        histogram.observe(value, &[]);
    }
    snapshot_histogram(&registry)
}

fn snapshot_histogram(
    registry: &rolly::MetricsRegistry,
) -> opentelemetry_proto::tonic::metrics::v1::HistogramDataPoint {
    use opentelemetry_proto::tonic::metrics::v1::metric::Data;
    use rolly::{collect_and_encode_registry, MetricsExportConfig};

    let mut config = MetricsExportConfig::new("app");
    config.service_version = "test".into();
    config.environment = "test".into();
    config.scope_name = "test".into();
    config.scope_version = "test".into();
    let payload = collect_and_encode_registry(registry, &config).unwrap();
    let request = ExportMetricsServiceRequest::decode(payload.as_slice()).unwrap();
    match request.resource_metrics[0].scope_metrics[0].metrics[0]
        .data
        .as_ref()
    {
        Some(Data::Histogram(h)) => h.data_points[0].clone(),
        other => panic!("expected Histogram, got {:?}", other),
    }
}

#[test]
fn negative_observations_suppress_even_a_positive_cumulative_sum() {
    let registry = rolly::MetricsRegistry::new();
    let histogram = registry.histogram("h", "test", &[1.0]);
    histogram.observe(5.0, &[]);
    assert_eq!(snapshot_histogram(&registry).sum, Some(5.0));
    for (value, count) in [(-2.0, 2), (1.0, 3)] {
        histogram.observe(value, &[]);
        let dp = snapshot_histogram(&registry);
        assert_eq!(dp.sum, None);
        assert_eq!(dp.count, count);
        assert_eq!(dp.bucket_counts, vec![dp.count - 1, 1]);
        assert_eq!((dp.min, dp.max), (Some(-2.0), Some(5.0)));
    }
}

#[test]
fn overflowed_histogram_sum_is_omitted() {
    let dp = decode_histogram_point(&[f64::MAX, f64::MAX]);
    assert_eq!(dp.sum, None, "an infinite sum must not be exported");
    assert_eq!(dp.count, 2);
    assert_eq!(dp.bucket_counts, vec![0, 2]);
    assert_eq!(dp.min, Some(f64::MAX));
    assert_eq!(dp.max, Some(f64::MAX));
}

#[test]
fn finite_and_zero_histogram_sums_are_encoded() {
    let finite = decode_histogram_point(&[0.25, 2.0]);
    assert_eq!(finite.sum, Some(2.25));
    assert_eq!(finite.count, 2);
    assert_eq!(finite.bucket_counts, vec![1, 1]);

    let zero = decode_histogram_point(&[0.0]);
    assert_eq!(zero.sum, Some(0.0), "a zero sum is still present");
    assert_eq!(zero.count, 1);
}

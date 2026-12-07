use super::*;

#[test]
fn config_with_none_endpoint_does_not_panic() {
    let _config = TelemetryConfig {
        service_name: "test-service".into(),
        service_version: "0.0.1".into(),
        log_to_stderr: false,
        ..Default::default()
    };
}

#[test]
fn telemetry_dropped_total_is_callable() {
    let _count = telemetry_dropped_total();
}

#[test]
fn null_sink_accepts_data() {
    let sink: Box<dyn TelemetrySink> = Box::new(NullSink);
    sink.send_traces(vec![1, 2, 3]);
    sink.send_logs(vec![4, 5, 6]);
    sink.send_metrics(vec![7, 8, 9]);
}

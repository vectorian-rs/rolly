mod fields;
mod logs;
mod sampling;
mod spans;
mod trace_context;

use std::sync::Arc;

// ─── Mock TelemetrySink backed by std::sync::mpsc ───

#[derive(Debug)]
pub(super) enum MockMessage {
    Traces(Vec<u8>),
    Logs(Vec<u8>),
    #[allow(dead_code)] // Payload is never inspected by the layer tests.
    Metrics(Vec<u8>),
}

struct MockSink {
    tx: std::sync::mpsc::Sender<MockMessage>,
}

impl crate::TelemetrySink for MockSink {
    fn send_traces(&self, data: Vec<u8>) {
        let _ = self.tx.send(MockMessage::Traces(data));
    }
    fn send_logs(&self, data: Vec<u8>) {
        let _ = self.tx.send(MockMessage::Logs(data));
    }
    fn send_metrics(&self, data: Vec<u8>) {
        let _ = self.tx.send(MockMessage::Metrics(data));
    }
}

pub(super) fn mock_sink() -> (
    Arc<dyn crate::TelemetrySink>,
    std::sync::mpsc::Receiver<MockMessage>,
) {
    let (tx, rx) = std::sync::mpsc::channel();
    (Arc::new(MockSink { tx }), rx)
}

/// Layer config shared by the tests: all signals exported, every trace sampled.
/// Override individual fields with struct-update syntax.
pub(super) fn test_config(sink: Arc<dyn crate::TelemetrySink>) -> super::OtlpLayerConfig<'static> {
    super::OtlpLayerConfig {
        sink,
        service_name: "test-svc",
        service_version: "0.0.1",
        environment: "test",
        resource_attributes: &[],
        export_traces: true,
        export_logs: true,
        sampling_rate: 1.0,
        scope_name: "rolly",
        scope_version: "test",
    }
}

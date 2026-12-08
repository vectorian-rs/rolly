use std::sync::Arc;

// ─── Mock TelemetrySink backed by std::sync::mpsc ───

#[derive(Debug)]
#[allow(dead_code)]
pub(super) enum MockMessage {
    Traces(Vec<u8>),
    Logs(Vec<u8>),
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

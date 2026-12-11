use super::*;
use std::{
    io::{self, Write},
    sync::{Arc, Mutex},
};
use tracing_subscriber::layer::SubscriberExt;

#[derive(Clone, Default)]
struct Output(Arc<Mutex<Vec<u8>>>);
impl Write for Output {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn current_span_json_preserves_initial_fields_and_merges_recorded_values() {
    let bytes = Output::default();
    let writer = bytes.clone();
    let layer = JsonStderr(
        fmt::layer()
            .json()
            .with_current_span(true)
            .with_span_list(false)
            .with_writer(move || writer.clone()),
    );
    tracing::subscriber::with_default(tracing_subscriber::registry().with(layer), || {
        let span = tracing::info_span!("request", id = 7, count = 0, text = tracing::field::Empty);
        span.record("text", "updated");
        span.record("count", 2);
        span.in_scope(|| tracing::info!("finished"));
    });
    let event: Value = serde_json::from_slice(&bytes.0.lock().unwrap()).unwrap();
    assert_eq!(
        event["span"],
        serde_json::json!({"name":"request", "id":7, "count":2, "text":"updated"})
    );
}

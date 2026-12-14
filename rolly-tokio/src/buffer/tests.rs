use super::*;

const PAYLOAD: usize = 4;
const COST: usize = PAYLOAD + PAYLOAD_OVERHEAD;

fn drain_bodies(buffer: &Arc<Buffer>, signal: usize) -> Vec<Bytes> {
    let mut bodies = Vec::new();
    while let Some(batch) = buffer.take(signal, None, true) {
        bodies.push(batch.body);
    }
    bodies
}

#[test]
fn drops_the_oldest_payloads_of_the_largest_queue() {
    let buffer = Arc::new(Buffer::new(4 * COST, 1, usize::MAX));
    let wake = Notify::new();
    for byte in 1..=3 {
        assert_eq!(buffer.push(0, vec![byte; PAYLOAD], &wake), Ok(0));
    }
    assert_eq!(buffer.push(1, vec![10; PAYLOAD], &wake), Ok(0));
    // Full: the larger trace queue loses its oldest payload first...
    assert_eq!(buffer.push(1, vec![11; PAYLOAD], &wake), Ok(1));
    // ...then logs are the larger queue and lose their oldest.
    assert_eq!(buffer.push(1, vec![12; PAYLOAD], &wake), Ok(1));
    assert_eq!(buffer.usage_by_signal(), ([2 * COST, 2 * COST, 0], 0));
    assert_eq!(
        drain_bodies(&buffer, 0),
        [vec![2; PAYLOAD], vec![3; PAYLOAD]]
    );
    assert_eq!(
        drain_bodies(&buffer, 1),
        [vec![11; PAYLOAD], vec![12; PAYLOAD]]
    );
}

#[test]
fn empty_payloads_still_use_the_budget() {
    let buffer = Arc::new(Buffer::new(4 * PAYLOAD_OVERHEAD, 512, usize::MAX));
    let wake = Notify::new();
    let dropped: u64 = (0..10)
        .map(|_| buffer.push(0, Vec::new(), &wake).unwrap())
        .sum();
    assert_eq!(dropped, 6);
    assert_eq!(buffer.queued_len(0), 4);
}

#[test]
fn uploads_in_flight_use_at_most_half_and_are_never_dropped() {
    let buffer = Arc::new(Buffer::new(6 * COST, 512, usize::MAX));
    let wake = Notify::new();
    for byte in 0..6 {
        buffer.push(0, vec![byte; PAYLOAD], &wake).unwrap();
    }
    let batch = buffer.take(0, None, true).unwrap();
    assert_eq!(batch.body.len(), 3 * PAYLOAD);
    assert_eq!((batch.payloads, batch.remaining), (3, 3));
    assert_eq!(buffer.usage_by_signal(), ([3 * COST, 0, 0], 3 * COST));
    // No room for another upload until this one finishes.
    assert!(buffer.take(0, None, true).is_none());
    // New data evicts queued payloads only, never the upload in flight.
    for byte in 10..20 {
        buffer.push(1, vec![byte; PAYLOAD], &wake).unwrap();
    }
    assert_eq!(buffer.usage_by_signal(), ([2 * COST, COST, 0], 3 * COST));
    drop(batch);
    assert_eq!(buffer.usage_by_signal().1, 0);
    assert_eq!(
        drain_bodies(&buffer, 0),
        [[[4; PAYLOAD], [5; PAYLOAD]].concat()]
    );
    assert_eq!(drain_bodies(&buffer, 1), [vec![19; PAYLOAD]]);
}

#[test]
fn payloads_too_large_for_half_the_budget_are_dropped() {
    let buffer = Arc::new(Buffer::new(2 * COST, 512, usize::MAX));
    let wake = Notify::new();
    assert_eq!(
        buffer.push(0, vec![0; PAYLOAD + 1], &wake),
        Err(Rejected::OverBudget)
    );
    assert_eq!(buffer.push(0, vec![0; PAYLOAD], &wake), Ok(0));
    assert_eq!(buffer.queued_len(0), 1);
}

#[test]
fn a_barrier_limits_a_drain_to_earlier_payloads() {
    let buffer = Arc::new(Buffer::new(16 * COST, 512, usize::MAX));
    let wake = Notify::new();
    buffer.push(0, vec![1; PAYLOAD], &wake).unwrap();
    buffer.push(0, vec![2; PAYLOAD], &wake).unwrap();
    let barrier = buffer.barrier();
    buffer.push(0, vec![3; PAYLOAD], &wake).unwrap();
    let batch = buffer.take(0, Some(barrier), true).unwrap();
    assert_eq!(batch.body, [[1; PAYLOAD], [2; PAYLOAD]].concat());
    assert!(buffer.take(0, Some(barrier), true).is_none());
    assert_eq!(buffer.close(), barrier + 1);
    assert_eq!(
        buffer.push(0, vec![4; PAYLOAD], &wake),
        Err(Rejected::Closed)
    );
    assert_eq!(buffer.take(0, None, true).unwrap().body, vec![3; PAYLOAD]);
}

#[tokio::test]
async fn wakes_the_worker_once_a_batch_is_full() {
    let buffer = Arc::new(Buffer::new(16 * COST, 2, usize::MAX));
    let wake = Notify::new();
    buffer.push(0, vec![1; PAYLOAD], &wake).unwrap();
    assert!(
        buffer.take(0, None, false).is_none(),
        "waits for a full batch"
    );
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(10), wake.notified())
            .await
            .is_err()
    );
    buffer.push(0, vec![2; PAYLOAD], &wake).unwrap();
    wake.notified().await;
}

#[test]
fn batches_stop_before_the_request_limit() {
    // Three 4-byte payloads with a 9-byte request limit: two fit, one waits.
    let buffer = Arc::new(Buffer::new(64 * COST, 512, 2 * PAYLOAD + 1));
    let wake = Notify::new();
    for byte in 1..=3 {
        assert_eq!(buffer.push(0, vec![byte; PAYLOAD], &wake), Ok(0));
    }
    let bodies = drain_bodies(&buffer, 0);
    assert_eq!(
        bodies,
        [
            [vec![1; PAYLOAD], vec![2; PAYLOAD]].concat(),
            vec![3; PAYLOAD]
        ]
    );
}

#[test]
fn a_payload_larger_than_a_request_is_dropped() {
    let buffer = Arc::new(Buffer::new(64 * COST, 512, PAYLOAD - 1));
    let wake = Notify::new();
    assert_eq!(
        buffer.push(0, vec![1; PAYLOAD], &wake),
        Err(Rejected::OverRequestLimit)
    );
    assert_eq!(buffer.usage_by_signal(), ([0; 3], 0));
    // A payload exactly at the limit is queued.
    assert_eq!(buffer.push(0, vec![1; PAYLOAD - 1], &wake), Ok(0));
}

#[tokio::test]
async fn a_request_worth_of_bytes_is_a_full_batch() {
    // 512 payloads make a batch, but two already fill a request.
    let buffer = Arc::new(Buffer::new(64 * COST, 512, 2 * PAYLOAD));
    let wake = Notify::new();
    buffer.push(0, vec![1; PAYLOAD], &wake).unwrap();
    assert!(
        buffer.take(0, None, false).is_none(),
        "half a request waits"
    );
    buffer.push(0, vec![2; PAYLOAD], &wake).unwrap();
    // The worker is woken and takes it without waiting for the timer.
    tokio::time::timeout(std::time::Duration::from_secs(1), wake.notified())
        .await
        .expect("woken by a request's worth of bytes");
    let batch = buffer.take(0, None, false).unwrap();
    assert_eq!(batch.body, [[1; PAYLOAD], [2; PAYLOAD]].concat());
}

#[test]
fn a_batch_carries_its_resource_once() {
    use rolly::__private::{Envelope, KeyValue, SpanData, SpanKind};

    let envelope = Envelope::new(&[] as &[KeyValue], "rolly", "test");
    let span = |n: u8| SpanData {
        trace_id: [n; 16],
        span_id: [n; 8],
        parent_span_id: [0; 8],
        trace_state: None,
        flags: 0,
        name: format!("span-{n}").into(),
        kind: SpanKind::Internal,
        start_time_unix_nano: 1,
        end_time_unix_nano: 2,
        attributes: Vec::new(),
        events: Vec::new(),
        dropped_events_count: 0,
        status: None,
    };
    let buffer = Arc::new(Buffer::new(usize::MAX, 512, usize::MAX));
    let wake = Notify::new();
    for n in 1..=3 {
        buffer.push(0, envelope.traces(&[span(n)]), &wake).unwrap();
    }

    let batch = buffer.take(0, None, true).unwrap();

    assert_eq!(batch.payloads, 3);
    assert_eq!(batch.body, envelope.traces(&[span(1), span(2), span(3)]));
}

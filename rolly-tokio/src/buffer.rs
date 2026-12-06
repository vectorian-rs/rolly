//! Shared in-memory buffer for traces, logs and caller-supplied metrics.
//!
//! One byte budget covers queued payloads and uploads in flight. Each payload
//! is charged its length plus a fixed overhead, so empty payloads still count.
//! When a new payload does not fit, the oldest queued payloads are dropped,
//! starting with the signal that holds the most queued bytes (on a tie, the
//! signal being pushed, so a stream only evicts a larger one). Uploads in
//! flight are never dropped and may use at most half of the budget, so the
//! application always has room for new data.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use bytes::Bytes;
use tokio::sync::Notify;

/// Bookkeeping cost charged for every payload on top of its length.
pub(crate) const PAYLOAD_OVERHEAD: usize = 64;

/// Recover from a poisoned lock: telemetry must never crash the application.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) struct Buffer {
    limit: usize,
    batch_size: usize,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    queues: [VecDeque<Entry>; 3],
    /// Charged bytes queued per signal.
    queued: [usize; 3],
    in_flight: usize,
    next_seq: u64,
    closed: bool,
}

struct Entry {
    seq: u64,
    data: Bytes,
}

/// Payloads taken for one upload, concatenated into one request body.
pub(crate) struct Batch {
    pub(crate) body: Bytes,
    /// Payloads in `body`.
    pub(crate) payloads: usize,
    /// Payloads still queued for the same signal.
    pub(crate) remaining: usize,
    pub(crate) reservation: Reservation,
}

/// Holds a batch's share of the budget until the upload finishes.
pub(crate) struct Reservation {
    buffer: Arc<Buffer>,
    cost: usize,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        lock(&self.buffer.state).in_flight -= self.cost;
    }
}

fn cost(data: &[u8]) -> usize {
    data.len() + PAYLOAD_OVERHEAD
}

impl Buffer {
    pub(crate) fn new(limit: usize, batch_size: usize) -> Self {
        Self {
            limit,
            batch_size,
            state: Mutex::default(),
        }
    }

    /// Queue a payload and return how many payloads were dropped to make room,
    /// including this one if it can never fit. `wake` is notified when the
    /// signal has a full batch.
    pub(crate) fn push(&self, signal: usize, data: Vec<u8>, wake: &Notify) -> u64 {
        if cost(&data) > self.limit / 2 {
            return 1;
        }
        let data = Bytes::from(data.into_boxed_slice());
        let mut dropped = Vec::new();
        let mut state = lock(&self.state);
        if state.closed {
            return 1;
        }
        let seq = state.next_seq;
        state.next_seq += 1;
        state.queued[signal] += cost(&data);
        state.queues[signal].push_back(Entry { seq, data });
        // In-flight bytes never exceed half the budget, so the queues hold
        // more than half while over budget and are never empty here.
        while state.queued.iter().sum::<usize>() + state.in_flight > self.limit {
            let largest = (0..3)
                .max_by_key(|&s| (state.queued[s], s == signal))
                .unwrap_or(signal);
            let Some(oldest) = state.queues[largest].pop_front() else {
                break;
            };
            state.queued[largest] -= cost(&oldest.data);
            dropped.push(oldest.data);
        }
        let full_batch = state.queues[signal].len() == self.batch_size;
        drop(state);
        if full_batch {
            wake.notify_one();
        }
        // Evicted payloads are freed here, outside the lock.
        dropped.len() as u64
    }

    /// Take the next batch for a signal, limited to `batch_size` payloads and
    /// to what keeps uploads in flight within half the budget. Without
    /// `partial`, wait for a full batch. With a barrier, take only payloads
    /// queued before it.
    pub(crate) fn take(
        self: &Arc<Self>,
        signal: usize,
        barrier: Option<u64>,
        partial: bool,
    ) -> Option<Batch> {
        let mut payloads = Vec::new();
        let mut batch_cost = 0;
        let mut state = lock(&self.state);
        if !partial && state.queues[signal].len() < self.batch_size {
            return None;
        }
        let room = (self.limit / 2).saturating_sub(state.in_flight);
        while payloads.len() < self.batch_size {
            let Some(front) = state.queues[signal].front() else {
                break;
            };
            if barrier.is_some_and(|barrier| front.seq >= barrier)
                || batch_cost + cost(&front.data) > room
            {
                break;
            }
            let entry = state.queues[signal].pop_front().unwrap();
            batch_cost += cost(&entry.data);
            payloads.push(entry.data);
        }
        if payloads.is_empty() {
            return None;
        }
        state.queued[signal] -= batch_cost;
        state.in_flight += batch_cost;
        let remaining = state.queues[signal].len();
        drop(state);

        let reservation = Reservation {
            buffer: self.clone(),
            cost: batch_cost,
        };
        let count = payloads.len();
        // A single payload is sent as is; a batch is copied into one body.
        let body = match <[Bytes; 1]>::try_from(payloads) {
            Ok([body]) => body,
            Err(payloads) => Bytes::from(payloads.concat()),
        };
        Some(Batch {
            body,
            payloads: count,
            remaining,
            reservation,
        })
    }

    pub(crate) fn queued_len(&self, signal: usize) -> usize {
        lock(&self.state).queues[signal].len()
    }

    /// Sequence number that separates payloads queued so far from later ones.
    pub(crate) fn barrier(&self) -> u64 {
        lock(&self.state).next_seq
    }

    /// Charged bytes queued and in flight.
    #[cfg(test)]
    pub(crate) fn usage(&self) -> (usize, usize) {
        let state = lock(&self.state);
        (state.queued.iter().sum(), state.in_flight)
    }

    /// Reject new payloads. Returns a barrier past everything still queued.
    pub(crate) fn close(&self) -> u64 {
        let mut state = lock(&self.state);
        state.closed = true;
        state.next_seq
    }

    /// Reject new payloads and drop everything queued. Returns how many
    /// payloads were dropped.
    pub(crate) fn discard(&self) -> u64 {
        let mut state = lock(&self.state);
        state.closed = true;
        state.queued = [0; 3];
        let queues = std::mem::take(&mut state.queues);
        drop(state);
        // Freed here, outside the lock.
        queues.iter().map(|queue| queue.len() as u64).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAYLOAD: usize = 4;
    const COST: usize = PAYLOAD + PAYLOAD_OVERHEAD;

    fn queued(buffer: &Buffer) -> ([usize; 3], usize) {
        let state = lock(&buffer.state);
        (state.queued, state.in_flight)
    }

    fn drain_bodies(buffer: &Arc<Buffer>, signal: usize) -> Vec<Bytes> {
        let mut bodies = Vec::new();
        while let Some(batch) = buffer.take(signal, None, true) {
            bodies.push(batch.body);
        }
        bodies
    }

    #[test]
    fn drops_the_oldest_payloads_of_the_largest_queue() {
        let buffer = Arc::new(Buffer::new(4 * COST, 1));
        let wake = Notify::new();
        for byte in 1..=3 {
            assert_eq!(buffer.push(0, vec![byte; PAYLOAD], &wake), 0);
        }
        assert_eq!(buffer.push(1, vec![10; PAYLOAD], &wake), 0);
        // Full: the larger trace queue loses its oldest payload first...
        assert_eq!(buffer.push(1, vec![11; PAYLOAD], &wake), 1);
        // ...then logs are the larger queue and lose their oldest.
        assert_eq!(buffer.push(1, vec![12; PAYLOAD], &wake), 1);
        assert_eq!(queued(&buffer), ([2 * COST, 2 * COST, 0], 0));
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
        let buffer = Arc::new(Buffer::new(4 * PAYLOAD_OVERHEAD, 512));
        let wake = Notify::new();
        let dropped: u64 = (0..10).map(|_| buffer.push(0, Vec::new(), &wake)).sum();
        assert_eq!(dropped, 6);
        assert_eq!(buffer.queued_len(0), 4);
    }

    #[test]
    fn uploads_in_flight_use_at_most_half_and_are_never_dropped() {
        let buffer = Arc::new(Buffer::new(6 * COST, 512));
        let wake = Notify::new();
        for byte in 0..6 {
            buffer.push(0, vec![byte; PAYLOAD], &wake);
        }
        let batch = buffer.take(0, None, true).unwrap();
        assert_eq!(batch.body.len(), 3 * PAYLOAD);
        assert_eq!((batch.payloads, batch.remaining), (3, 3));
        assert_eq!(queued(&buffer), ([3 * COST, 0, 0], 3 * COST));
        // No room for another upload until this one finishes.
        assert!(buffer.take(0, None, true).is_none());
        // New data evicts queued payloads only, never the upload in flight.
        for byte in 10..20 {
            buffer.push(1, vec![byte; PAYLOAD], &wake);
        }
        assert_eq!(queued(&buffer), ([2 * COST, COST, 0], 3 * COST));
        drop(batch);
        assert_eq!(queued(&buffer).1, 0);
        assert_eq!(
            drain_bodies(&buffer, 0),
            [[[4; PAYLOAD], [5; PAYLOAD]].concat()]
        );
        assert_eq!(drain_bodies(&buffer, 1), [vec![19; PAYLOAD]]);
    }

    #[test]
    fn payloads_too_large_for_half_the_budget_are_dropped() {
        let buffer = Arc::new(Buffer::new(2 * COST, 512));
        let wake = Notify::new();
        assert_eq!(buffer.push(0, vec![0; PAYLOAD + 1], &wake), 1);
        assert_eq!(buffer.push(0, vec![0; PAYLOAD], &wake), 0);
        assert_eq!(buffer.queued_len(0), 1);
    }

    #[test]
    fn a_barrier_limits_a_drain_to_earlier_payloads() {
        let buffer = Arc::new(Buffer::new(16 * COST, 512));
        let wake = Notify::new();
        buffer.push(0, vec![1; PAYLOAD], &wake);
        buffer.push(0, vec![2; PAYLOAD], &wake);
        let barrier = buffer.barrier();
        buffer.push(0, vec![3; PAYLOAD], &wake);
        let batch = buffer.take(0, Some(barrier), true).unwrap();
        assert_eq!(batch.body, [[1; PAYLOAD], [2; PAYLOAD]].concat());
        assert!(buffer.take(0, Some(barrier), true).is_none());
        assert_eq!(buffer.close(), barrier + 1);
        assert_eq!(buffer.push(0, vec![4; PAYLOAD], &wake), 1);
        assert_eq!(buffer.take(0, None, true).unwrap().body, vec![3; PAYLOAD]);
    }

    #[tokio::test]
    async fn wakes_the_worker_once_a_batch_is_full() {
        let buffer = Arc::new(Buffer::new(16 * COST, 2));
        let wake = Notify::new();
        buffer.push(0, vec![1; PAYLOAD], &wake);
        assert!(
            buffer.take(0, None, false).is_none(),
            "waits for a full batch"
        );
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), wake.notified())
                .await
                .is_err()
        );
        buffer.push(0, vec![2; PAYLOAD], &wake);
        wake.notified().await;
    }
}

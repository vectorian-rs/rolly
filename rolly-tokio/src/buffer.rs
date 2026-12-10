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
    /// Largest request body a batch may form.
    max_request: usize,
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

/// Payloads taken for one upload, joined into one request body.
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
    charge(data.len())
}

fn charge(len: usize) -> usize {
    len + PAYLOAD_OVERHEAD
}

/// Why a payload was not queued.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Rejected {
    /// Larger than a request may be.
    OverRequestLimit,
    /// Larger than uploads in flight may use: half the budget.
    OverBudget,
    /// The buffer no longer accepts payloads.
    Closed,
}

impl Buffer {
    pub(crate) fn new(limit: usize, batch_size: usize, max_request: usize) -> Self {
        Self {
            limit,
            batch_size,
            max_request,
            state: Mutex::default(),
        }
    }

    /// Queue a payload and return how many older payloads were dropped to
    /// make room. `wake` is notified when the signal has a full batch.
    pub(crate) fn push(
        &self,
        signal: usize,
        data: Vec<u8>,
        wake: &Notify,
    ) -> Result<u64, Rejected> {
        if data.len() > self.max_request {
            return Err(Rejected::OverRequestLimit);
        }
        if charge(data.len()) > self.limit / 2 {
            return Err(Rejected::OverBudget);
        }
        let data = Bytes::from(data.into_boxed_slice());
        let mut dropped = Vec::new();
        let mut state = lock(&self.state);
        if state.closed {
            return Err(Rejected::Closed);
        }
        let was_full = self.full_batch(&state, signal);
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
        let full_batch = !was_full && self.full_batch(&state, signal);
        drop(state);
        if full_batch {
            wake.notify_one();
        }
        // Evicted payloads are freed here, outside the lock.
        Ok(dropped.len() as u64)
    }

    /// Take the next batch for a signal, limited to `batch_size` payloads, to
    /// a body of at most `max_request` bytes, and to what keeps uploads in
    /// flight within half the budget. Without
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
        let mut body_len = 0;
        let mut state = lock(&self.state);
        if !partial && !self.full_batch(&state, signal) {
            return None;
        }
        let room = (self.limit / 2).saturating_sub(state.in_flight);
        while payloads.len() < self.batch_size {
            let Some(front) = state.queues[signal].front() else {
                break;
            };
            // `push` keeps every payload within `max_request` on its own.
            if barrier.is_some_and(|barrier| front.seq >= barrier)
                || batch_cost + cost(&front.data) > room
                || body_len + front.data.len() > self.max_request
            {
                break;
            }
            let entry = state.queues[signal].pop_front().unwrap();
            batch_cost += cost(&entry.data);
            body_len += entry.data.len();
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
        // A single payload is sent as is; a batch is joined into one body
        // that combines adjacent matching resources and scopes.
        let body = match <[Bytes; 1]>::try_from(payloads) {
            Ok([body]) => body,
            Err(payloads) => Bytes::from(rolly::__private::merge_requests(&payloads)),
        };
        Some(Batch {
            body,
            payloads: count,
            remaining,
            reservation,
        })
    }

    /// Whether `signal` has a batch worth sending now: `batch_size`
    /// payloads, or a request's worth of bytes.
    fn full_batch(&self, state: &State, signal: usize) -> bool {
        let payloads = state.queues[signal].len();
        // Queued bytes are charged with a fixed overhead per payload.
        let body = state.queued[signal] - payloads * PAYLOAD_OVERHEAD;
        payloads >= self.batch_size || body >= self.max_request
    }

    pub(crate) fn queued_len(&self, signal: usize) -> usize {
        lock(&self.state).queues[signal].len()
    }

    /// Sequence number that separates payloads queued so far from later ones.
    pub(crate) fn barrier(&self) -> u64 {
        lock(&self.state).next_seq
    }

    /// Charged bytes queued per signal, and in flight.
    pub(crate) fn usage_by_signal(&self) -> ([usize; 3], usize) {
        let state = lock(&self.state);
        (state.queued, state.in_flight)
    }

    /// Charged bytes queued and in flight.
    #[cfg(test)]
    pub(crate) fn usage(&self) -> (usize, usize) {
        let (queued, in_flight) = self.usage_by_signal();
        (queued.iter().sum(), in_flight)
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
mod tests;

//! Synchronization policy shared by Tokio telemetry components.

use std::sync::{Mutex, MutexGuard, PoisonError};

/// Recover from a poisoned lock: telemetry must never crash the application.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

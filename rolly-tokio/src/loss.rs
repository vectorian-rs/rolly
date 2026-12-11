//! Drop accounting across async upload jobs and blocking spool operations.

/// Counts payloads if their job is cancelled before ownership is transferred.
pub(crate) struct PendingLoss(pub(crate) u64);

impl PendingLoss {
    pub(crate) fn disarm(&mut self) {
        self.0 = 0;
    }
}

impl Drop for PendingLoss {
    fn drop(&mut self) {
        if self.0 != 0 {
            rolly::__private::add_dropped_total(self.0);
        }
    }
}

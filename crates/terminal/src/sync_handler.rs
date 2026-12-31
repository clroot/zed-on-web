use std::time::Duration;

use vte::ansi::Timeout;
use web_time::Instant;

/// Stands in for `vte::ansi::StdSyncHandler`, which panics in browsers when a program begins a
/// synchronized update, because the standard library has no clock there.
#[derive(Default)]
pub(crate) struct SyncHandler {
    deadline: Option<Instant>,
}

impl SyncHandler {
    pub(crate) fn remaining_time(&self) -> Option<Duration> {
        self.deadline
            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
    }
}

impl Timeout for SyncHandler {
    fn set_timeout(&mut self, duration: Duration) {
        self.deadline = Some(Instant::now() + duration);
    }

    fn clear_timeout(&mut self) {
        self.deadline = None;
    }

    fn pending_timeout(&self) -> bool {
        self.deadline.is_some()
    }
}

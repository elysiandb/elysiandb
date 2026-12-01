use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use crate::gocompat::errors::{self, BoxError};
use crate::log;

use super::engine::{ENGINE_LOG, Engine};

pub const PAGE_SYNC_ATTEMPTS: u32 = 3;
pub const PAGE_SYNC_RETRY_AFTER: Duration = Duration::from_secs(10);
pub const DEFAULT_STOPPED_LOG_LIMIT: i64 = 512 << 20;

#[doc(hidden)]
pub fn stopped_limit(
    dirty: i64,
    flush: i64,
    log_since_checkpoint: i64,
    log_limit: i64,
) -> Option<&'static str> {
    if dirty >= 2 * flush {
        return Some("dirty_pages");
    }
    if log_since_checkpoint >= log_limit {
        return Some("log_size");
    }

    None
}

#[derive(Default)]
pub(crate) struct PageSyncState {
    failures: u32,
    retry_at: Option<Instant>,
    last_error: String,
}

impl Engine {
    pub(crate) fn page_sync_gate(&self) -> Option<BoxError> {
        if self.checkpoints_stopped() {
            return Some(errors::new(
                "checkpoints are stopped until a restart: pages could not be synced",
            ));
        }

        let st = self.page_sync.lock();
        if st.retry_at.is_some() {
            return Some(errors::new(format!(
                "pages could not be synced, the checkpoint will be retried: {}",
                st.last_error
            )));
        }

        None
    }

    pub(crate) fn page_sync_retry_due(&self) -> Option<bool> {
        let at = self.page_sync.lock().retry_at?;
        Some(Instant::now() >= at)
    }

    pub(crate) fn page_sync_waiting(&self) -> bool {
        self.checkpoints_stopped() || self.page_sync.lock().retry_at.is_some()
    }

    pub(crate) fn checkpoint_try(&self, force: bool) -> Result<(), BoxError> {
        let res = self.checkpoint_once(force);
        match &res {
            Ok(()) => {
                let mut st = self.page_sync.lock();
                st.failures = 0;
                st.retry_at = None;
            }
            Err(err) => {
                if self.pages.take_sync_failure() {
                    self.note_page_sync_failure(err);
                }
            }
        }

        res
    }

    pub(crate) fn note_page_sync_failure(&self, err: &BoxError) {
        self.ahead_stopped.store(true, Ordering::SeqCst);

        let failures = {
            let mut st = self.page_sync.lock();
            st.failures += 1;
            st.last_error = err.to_string();
            if st.failures >= PAGE_SYNC_ATTEMPTS {
                st.retry_at = None;
            } else {
                st.retry_at = Some(Instant::now() + PAGE_SYNC_RETRY_AFTER);
            }
            st.failures
        };

        if failures < PAGE_SYNC_ATTEMPTS {
            ENGINE_LOG.error(
                "pages could not be synced, the checkpoint will be retried",
                crate::kv![
                    "attempt" => format!("{failures}/{PAGE_SYNC_ATTEMPTS}"),
                    "retry_in_s" => PAGE_SYNC_RETRY_AFTER.as_secs(),
                    "err" => log::display(err),
                ],
            );
            return;
        }

        self.sync_stopped.store(true, Ordering::SeqCst);
        ENGINE_LOG.error(
            &format!(
                "pages could not be synced after {PAGE_SYNC_ATTEMPTS} attempts, checkpoints are stopped until a restart"
            ),
            crate::kv!["err" => log::display(err)],
        );
        self.signal_flushed();
    }

    pub fn checkpoint_patiently(&self) -> Result<(), BoxError> {
        struct Patient<'a>(&'a Engine);
        impl Drop for Patient<'_> {
            fn drop(&mut self) {
                self.0.patient.store(false, Ordering::SeqCst);
            }
        }
        self.patient.store(true, Ordering::SeqCst);
        let _patient = Patient(self);

        loop {
            if self.checkpoints_stopped()
                && let Some(err) = self.page_sync_gate()
            {
                return Err(err);
            }

            let at = self.page_sync.lock().retry_at;
            if let Some(at) = at {
                let wait = at.saturating_duration_since(Instant::now());
                if wait > Duration::ZERO {
                    std::thread::sleep(wait);
                }
            }

            let before = self.page_sync.lock().failures;
            match self.checkpoint_try(true) {
                Ok(()) => return Ok(()),
                Err(err) => {
                    if self.page_sync.lock().failures == before || self.checkpoints_stopped() {
                        return Err(err);
                    }
                }
            }
        }
    }

    pub(crate) fn stopped_log_limit(&self) -> i64 {
        if self.opts.max_replay_bytes > 0 {
            return self.opts.max_replay_bytes;
        }

        DEFAULT_STOPPED_LOG_LIMIT
    }

    pub(crate) fn sealed_now(&self) -> bool {
        if !self.checkpoints_stopped() {
            return false;
        }
        if self.sealed.load(Ordering::SeqCst) {
            return true;
        }

        let Some(limit) = stopped_limit(
            self.dirty.load(Ordering::SeqCst),
            self.dirty_flush_bytes(),
            self.log_since_checkpoint(),
            self.stopped_log_limit(),
        ) else {
            return false;
        };

        if self
            .sealed
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            ENGINE_LOG.error(
                "checkpoints are stopped and a limit is reached, writes and deletes are refused until a restart",
                crate::kv!["limit" => limit],
            );
        }

        true
    }
}

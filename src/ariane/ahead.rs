use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use crate::durable;
use crate::gocompat::errors::{self, BoxError};

use super::engine::{Engine, Wake};
use super::entity::Entity;

pub const AHEAD_SLICE_BYTES: i64 = 16 << 20;
pub const AHEAD_PASS_SPACING: Duration = Duration::from_secs(1);

#[derive(Default)]
pub(crate) struct AheadState {
    pass: u32,
    cursor: Option<Vec<u8>>,
    running: bool,
    ended: Option<Instant>,
}

impl Engine {
    pub(crate) fn ahead_start(&self) -> i64 {
        self.dirty_flush_bytes() / 4
    }

    pub(crate) fn ahead_running(&self) -> bool {
        self.ahead.lock().running && !self.ahead_stopped.load(Ordering::SeqCst)
    }

    pub(crate) fn slice_pause(&self, pause: Duration) -> bool {
        if !self.slicing.load(Ordering::SeqCst) {
            return false;
        }

        *self.slice_pause.lock() += pause;
        true
    }

    #[doc(hidden)]
    pub fn write_ahead(&self, budget: i64) -> Result<i64, BoxError> {
        if self.closed.load(Ordering::SeqCst)
            || self.ahead_stopped.load(Ordering::SeqCst)
            || self.page_sync_waiting()
            || self.write_refusal().is_some()
        {
            self.ahead.lock().running = false;
            return Ok(0);
        }

        let ck = self.ckpt.lock();

        let (pass, cursor) = {
            let mut st = self.ahead.lock();
            if !st.running {
                st.pass = st.pass.wrapping_add(1).max(1);
                st.cursor = None;
                st.running = true;
            }
            (st.pass, st.cursor.clone())
        };

        let mut ents: Vec<Arc<Entity>> = self.all_entities();
        ents.sort_by(|a, b| a.name.cmp(&b.name));
        if let Some(c) = &cursor {
            ents.retain(|e| e.name >= *c);
        }

        struct Slicing<'a>(&'a Engine);
        impl Drop for Slicing<'_> {
            fn drop(&mut self) {
                self.0.slicing.store(false, Ordering::SeqCst);
            }
        }
        self.slicing.store(true, Ordering::SeqCst);
        let slicing = Slicing(self);
        let mut written = 0i64;
        let mut stopped_at: Option<Vec<u8>> = None;
        let mut failure: Option<BoxError> = None;
        durable::run_gently(|| {
            for ent in &ents {
                let r = ent.root.load_full();
                let mut full = false;
                let res = r.slots.for_each_dirty(|rf, p| {
                    if !p.leaf() {
                        return Ok(());
                    }
                    match rf.mark(pass) {
                        None => {
                            rf.take_hot();
                            return Ok(());
                        }
                        Some(prev) if prev == pass => return Ok(()),
                        Some(_) => {}
                    }
                    if written >= budget {
                        full = true;
                        return Err(errors::new("the slice is full"));
                    }
                    self.pages.write_ahead(rf, p)?;
                    self.stats.ahead_pages.fetch_add(1, Ordering::SeqCst);
                    written += i64::from(rf.size()) + durable::PAGE_HEADER_SIZE;
                    Ok(())
                });
                if full {
                    stopped_at = Some(ent.name.clone());
                    return;
                }
                if let Err(err) = res {
                    failure = Some(err);
                    return;
                }
            }
        });

        let mut result = failure.map(|err| errors::wrap("cannot write pages ahead: ", err));
        if result.is_none()
            && written > 0
            && let Err(err) = self.pages.sync()
        {
            result = Some(errors::wrap(
                "cannot sync pages written ahead: ",
                Box::new(err),
            ));
        }
        drop(slicing);

        {
            let mut st = self.ahead.lock();
            match (&result, stopped_at) {
                (None, Some(name)) => st.cursor = Some(name),
                _ => {
                    st.running = false;
                    st.cursor = None;
                    st.ended = Some(Instant::now());
                }
            }
        }
        drop(ck);

        match result {
            Some(err) => {
                self.ahead_stopped.store(true, Ordering::SeqCst);
                if self.pages.take_sync_failure() {
                    self.note_page_sync_failure(&err);
                }
                Err(err)
            }
            None => Ok(written),
        }
    }

    pub(crate) fn write_ahead_if_due(&self) -> bool {
        {
            let mut st = self.ahead.lock();
            if self.dirty.load(Ordering::SeqCst) < self.ahead_start() {
                st.running = false;
                st.cursor = None;
                return false;
            }
            if !st.running && st.ended.is_some_and(|t| t.elapsed() < AHEAD_PASS_SPACING) {
                return false;
            }
        }

        *self.slice_pause.lock() = Duration::ZERO;
        let written = self.write_ahead(AHEAD_SLICE_BYTES);
        let pause = std::mem::take(&mut *self.slice_pause.lock());

        let wrote = matches!(written, Ok(n) if n > 0);
        if wrote {
            self.measure_dirty();
            self.signal_flushed();
        }

        if pause > Duration::ZERO
            && let Wake::Flush = self.bell.wait_flush_or(Instant::now() + pause)
        {
            self.request_flush();
        }

        wrote && self.ahead_running()
    }
}

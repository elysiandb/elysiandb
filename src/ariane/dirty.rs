use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use crate::memory::{self, Level};

use super::engine::{Engine, Wake};
use super::release::release_under_critical_pressure;

pub const DEFAULT_DIRTY_FLUSH_BYTES: i64 = 256 << 20;
pub const DIRTY_INTERVAL: Duration = Duration::from_millis(200);
const DIRTY_FAST_INTERVAL: Duration = Duration::from_millis(20);
const DIRTY_MEASURE_SHARE: u32 = 10;
pub const WRITER_WAIT_LIMIT: Duration = Duration::from_secs(30);
pub const BRAKE_PER_OP: Duration = Duration::from_millis(2);
pub const BRAKE_LIMIT: Duration = Duration::from_millis(900);
pub const BRAKE_FULL_PERCENT: i64 = 175;

#[doc(hidden)]
pub fn write_brake(pressure: i64, start: i64, full: i64, ops: usize) -> Duration {
    if full <= start || pressure <= start || ops == 0 {
        return Duration::ZERO;
    }

    let x = ((pressure - start) as f64 / (full - start) as f64).min(1.0);
    let nanos = BRAKE_PER_OP.as_nanos() as f64 * x * x * ops as f64;

    Duration::from_nanos(nanos.min(BRAKE_LIMIT.as_nanos() as f64) as u64)
}

fn measure_period(dirty: i64, flush: i64, took: Duration) -> Duration {
    if dirty < flush / 2 {
        return DIRTY_INTERVAL;
    }

    took.saturating_mul(DIRTY_MEASURE_SHARE)
        .clamp(DIRTY_FAST_INTERVAL, DIRTY_INTERVAL)
}

impl Engine {
    pub(crate) fn dirty_flush_bytes(&self) -> i64 {
        if self.opts.dirty_flush_bytes > 0 {
            return self.opts.dirty_flush_bytes
                + (memory::elastic() / 2).min(self.opts.dirty_flush_bytes);
        }

        DEFAULT_DIRTY_FLUSH_BYTES
    }

    pub fn dirty_bytes(&self) -> i64 {
        self.dirty.load(Ordering::SeqCst)
    }

    pub(crate) fn measure_dirty(&self) -> i64 {
        let mut n = 0i64;
        let mut count = |_: &std::sync::Arc<crate::pagetree::Ref>,
                         p: &std::sync::Arc<crate::pagetree::Page>|
         -> Result<(), crate::gocompat::errors::BoxError> {
            n += p.bytes();
            Ok(())
        };

        for ent in self.all_entities() {
            let r = ent.root.load_full();
            let _ = r.slots.for_each_dirty(&mut count);
            let _ = r.ids.for_each_dirty(&mut count);
            for idx in r.indexes.values() {
                if idx.ready {
                    let _ = idx.tree.for_each_dirty(&mut count);
                }
            }
        }

        self.dirty.store(n, Ordering::SeqCst);

        n
    }

    pub(crate) fn dirty_loop(&self) {
        let mut period = DIRTY_INTERVAL;
        let mut checked = Instant::now();
        while !self.bell.wait_until(Instant::now() + period) {
            let from = Instant::now();
            let dirty = self.measure_dirty();
            let flush = self.dirty_flush_bytes();
            if dirty >= flush {
                self.request_flush();
            }
            period = measure_period(dirty, flush, from.elapsed());

            if from.saturating_duration_since(checked) >= DIRTY_INTERVAL {
                checked = from;
                self.follow_pressure();
                self.check_disk();
            }
        }
    }

    pub(crate) fn request_flush(&self) {
        self.bell.request_flush();
    }

    pub(crate) fn signal_flushed(&self) {
        self.bell.signal_flushed();
    }

    pub(crate) fn wait_for_dirty(&self) {
        let limit = 2 * self.dirty_flush_bytes();
        if !self.opts.background
            || self.dirty.load(Ordering::SeqCst) < limit
            || self.checkpoints_stopped()
            || self.write_refusal().is_some()
        {
            return;
        }

        self.stats.wall_waits.fetch_add(1, Ordering::SeqCst);
        let deadline = Instant::now() + WRITER_WAIT_LIMIT;
        while self.dirty.load(Ordering::SeqCst) >= limit
            && !self.closed.load(Ordering::SeqCst)
            && !self.checkpoints_stopped()
            && Instant::now() < deadline
        {
            let seen = self.bell.flushed();
            self.request_flush();

            match self
                .bell
                .wait_flushed(seen, Instant::now() + DIRTY_INTERVAL)
            {
                Wake::Flush => {
                    self.measure_dirty();
                }
                Wake::Stop => return,
                Wake::Tick => {}
            }
        }
    }

    pub(crate) fn brake_until(&self, ops: usize) -> Option<Instant> {
        if !self.opts.background || self.closed.load(Ordering::SeqCst) {
            return None;
        }

        let flush = self.dirty_flush_bytes();
        let backlog = self.backlog_limit();
        let full = |start: i64| start.saturating_mul(BRAKE_FULL_PERCENT) / 100;
        let pause = write_brake(self.dirty.load(Ordering::SeqCst), flush, full(flush), ops).max(
            write_brake(
                self.backlog_bytes.load(Ordering::SeqCst),
                backlog,
                full(backlog),
                ops,
            ),
        );
        if pause.is_zero() || self.checkpoints_stopped() || self.write_refusal().is_some() {
            return None;
        }

        Some(Instant::now() + pause)
    }

    pub(crate) fn follow_pressure(&self) {
        let level = memory::current();
        let elastic = memory::elastic();

        if self.opts.cache_bytes > 0 {
            self.cache
                .set_limit(scaled(self.opts.cache_bytes + elastic / 4, level));
        }

        if self.opts.page_cache_bytes > 0 {
            self.pages
                .set_limit(scaled(self.opts.page_cache_bytes + elastic * 3 / 4, level));
        }

        if level == Level::Critical {
            release_under_critical_pressure();
        }
    }
}

pub(crate) fn scaled(base: i64, level: Level) -> i64 {
    if base <= 0 {
        return base;
    }

    match level {
        Level::High => base / 2,
        Level::Critical => base / 4,
        Level::Normal => base,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_dirty_pages_are_measured_more_often_from_half_the_threshold() {
        let quick = Duration::from_micros(100);
        assert_eq!(measure_period(49, 100, quick), DIRTY_INTERVAL);
        assert_eq!(measure_period(50, 100, quick), DIRTY_FAST_INTERVAL);
        assert_eq!(
            measure_period(300, 100, Duration::from_millis(5)),
            Duration::from_millis(50)
        );
        assert_eq!(
            measure_period(300, 100, Duration::from_secs(1)),
            DIRTY_INTERVAL
        );
    }
}

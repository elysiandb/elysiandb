use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::sync::{Stop, spawn};

use super::histogram::{Hist, Histogram, nanos};

pub const PATH_STAGES: usize = 5;

pub const STAGE_READ: usize = 0;
pub const STAGE_WORKER_WAIT: usize = 1;
pub const STAGE_SLOT_WAIT: usize = 2;
pub const STAGE_HANDLER: usize = 3;
pub const STAGE_WRITE: usize = 4;

pub static HTTP_PATH: [Histogram; PATH_STAGES] = [const { Histogram::new() }; PATH_STAGES];
pub static SCHED_DELAY: Histogram = Histogram::new();
static SCHED_MAX: AtomicU64 = AtomicU64::new(0);

pub const SCHED_PERIOD: Duration = Duration::from_millis(10);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PathTimes {
    pub read: Duration,
    pub worker_wait: Duration,
    pub slot_wait: Duration,
    pub handler: Duration,
    pub write: Duration,
}

pub fn observe_http_path(t: &PathTimes) {
    HTTP_PATH[STAGE_READ].observe(t.read);
    HTTP_PATH[STAGE_WORKER_WAIT].observe(t.worker_wait);
    HTTP_PATH[STAGE_SLOT_WAIT].observe(t.slot_wait);
    HTTP_PATH[STAGE_HANDLER].observe(t.handler);
    HTTP_PATH[STAGE_WRITE].observe(t.write);
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Timed {
    pub(super) hist: Hist,
    pub(super) sum: u64,
}

impl Timed {
    pub(super) fn of(h: &Histogram) -> Timed {
        Timed {
            hist: h.snapshot(),
            sum: h.sum.load(Ordering::SeqCst),
        }
    }

    pub(super) fn mean_ms(&self, prev: &Timed) -> f64 {
        let count = (self.hist - prev.hist).total();
        if count == 0 || self.sum < prev.sum {
            return f64::NAN;
        }
        (self.sum - prev.sum) as f64 / count as f64 / 1e6
    }

    pub(super) fn p95_ms(&self, prev: &Timed) -> f64 {
        let hist = self.hist - prev.hist;
        if hist.total() > 0 && self.sum == prev.sum {
            return 0.0;
        }
        hist.quantile(0.95)
    }
}

thread_local! {
    static SLOT_WAIT: Cell<Duration> = const { Cell::new(Duration::ZERO) };
}

pub fn slot_wait_add(d: Duration) {
    SLOT_WAIT.with(|w| w.set(w.get().saturating_add(d)));
}

pub fn slot_wait_take() -> Duration {
    SLOT_WAIT.with(|w| w.replace(Duration::ZERO))
}

pub fn observe_sched_delay(late: Duration) {
    SCHED_DELAY.observe(late);
    let n = u64::try_from(nanos(late)).unwrap_or(0).saturating_add(1);
    SCHED_MAX.fetch_max(n, Ordering::SeqCst);
}

pub(super) fn take_sched_max_ms() -> f64 {
    match SCHED_MAX.swap(0, Ordering::SeqCst) {
        0 => f64::NAN,
        n => (n - 1) as f64 / 1e6,
    }
}

pub(super) fn reset_path() {
    for h in &HTTP_PATH {
        h.zero();
    }
    SCHED_DELAY.zero();
    SCHED_MAX.store(0, Ordering::SeqCst);
}

pub(super) struct Probe {
    stop: Arc<Stop>,
    handle: JoinHandle<()>,
}

impl Probe {
    pub(super) fn start() -> Probe {
        let stop = Arc::new(Stop::new());
        let signal = stop.clone();
        let handle = spawn("sched-probe", move || {
            loop {
                let target = Instant::now() + SCHED_PERIOD;
                if signal.wait_until(target) {
                    return;
                }
                observe_sched_delay(Instant::now().saturating_duration_since(target));
            }
        });
        Probe { stop, handle }
    }

    pub(super) fn stop(self) {
        self.stop.stop();
        let _ = self.handle.join();
    }
}

#[cfg(target_os = "linux")]
pub fn current_thread_id() -> Option<u64> {
    let link = std::fs::read_link("/proc/thread-self").ok()?;
    link.file_name()?.to_str()?.parse().ok()
}

#[cfg(not(target_os = "linux"))]
pub fn current_thread_id() -> Option<u64> {
    None
}

#[cfg(target_os = "linux")]
pub(super) fn thread_cpu_seconds(tid: u64) -> f64 {
    let base = format!("/proc/self/task/{tid}");
    if let Ok(text) = std::fs::read_to_string(format!("{base}/schedstat"))
        && let Some(ns) = text
            .split_ascii_whitespace()
            .next()
            .and_then(|f| f.parse::<u64>().ok())
    {
        return ns as f64 / 1e9;
    }
    let Ok(text) = std::fs::read_to_string(format!("{base}/stat")) else {
        return f64::NAN;
    };
    let Some(end) = text.rfind(')') else {
        return f64::NAN;
    };
    let fields: Vec<&str> = text[end + 1..].split_ascii_whitespace().collect();
    let tick = |i: usize| fields.get(i).and_then(|f| f.parse::<u64>().ok());
    match (tick(11), tick(12)) {
        (Some(user), Some(system)) => user.saturating_add(system) as f64 / 100.0,
        _ => f64::NAN,
    }
}

#[cfg(not(target_os = "linux"))]
pub(super) fn thread_cpu_seconds(_tid: u64) -> f64 {
    f64::NAN
}

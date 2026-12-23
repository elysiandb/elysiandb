use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::durable::filepath;

pub const MARKER: &str = "RESTORING";

const RUNNING: u64 = 1;
const INCOMPLETE: u64 = 2;
const STEP: u64 = 4;
const POLL: Duration = Duration::from_millis(10);

static STATE: AtomicU64 = AtomicU64::new(0);
static WRITES: AtomicU64 = AtomicU64::new(0);
static WRITE_WAIT_MS: AtomicU64 = AtomicU64::new(30_000);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Running,
    Incomplete,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct State(u64);

impl State {
    pub fn phase(self) -> Phase {
        match self.0 % STEP {
            RUNNING => Phase::Running,
            INCOMPLETE => Phase::Incomplete,
            _ => Phase::Idle,
        }
    }

    pub fn restores(self) -> u64 {
        self.0 / STEP
    }
}

pub fn state() -> State {
    State(STATE.load(Ordering::SeqCst))
}

pub fn phase() -> Phase {
    state().phase()
}

pub struct Write(());

impl Drop for Write {
    fn drop(&mut self) {
        WRITES.fetch_sub(1, Ordering::SeqCst);
    }
}

pub fn enter_write() -> Result<Write, Phase> {
    WRITES.fetch_add(1, Ordering::SeqCst);
    let write = Write(());
    match phase() {
        Phase::Idle => Ok(write),
        refused => Err(refused),
    }
}

pub struct Restoring {
    folder: PathBuf,
}

pub fn begin(folder: PathBuf) -> Restoring {
    let _ = STATE.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |v| {
        Some((v / STEP + 1) * STEP + RUNNING)
    });

    Restoring { folder }
}

impl Restoring {
    pub fn wait_for_writes(&self, stopping: impl Fn() -> bool) -> bool {
        let limit = Duration::from_millis(WRITE_WAIT_MS.load(Ordering::SeqCst));
        let start = Instant::now();
        while WRITES.load(Ordering::SeqCst) > 0 {
            if stopping() || start.elapsed() >= limit {
                return false;
            }
            thread::sleep(POLL);
        }

        !stopping()
    }
}

impl Drop for Restoring {
    fn drop(&mut self) {
        follow_mark(&self.folder);
    }
}

pub(crate) fn follow_mark(folder: &Path) {
    let phase = match fs::metadata(filepath::join(folder, MARKER)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
        _ => INCOMPLETE,
    };
    let _ = STATE.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |v| {
        Some(v / STEP * STEP + phase)
    });
}

#[doc(hidden)]
pub fn set_write_wait(wait: Duration) -> Duration {
    let wait = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX);
    Duration::from_millis(WRITE_WAIT_MS.swap(wait, Ordering::SeqCst))
}

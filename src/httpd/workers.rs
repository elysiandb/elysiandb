use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use crate::globals::procs;
use crate::log::{self, Logger, Throttle};
use crate::sync::{Condvar, Mutex, panic_message};

const POOL_LOG: Logger = log::for_component("workers");
static PANIC_THROTTLE: Throttle = Throttle::new(Duration::from_secs(60));

pub(crate) struct Turn {
    pub(crate) expired: bool,
    pub(crate) reserve: bool,
}

pub(crate) type Job = Box<dyn FnOnce(Turn) + Send>;

const WORKER_STACK_SIZE: usize = 8 << 20;
const WORKERS_PER_PROC: usize = 2;
const MIN_WORKERS: usize = 16;
const MAX_WORKERS: usize = 32;
const SPAWN_RETRY_MIN: Duration = Duration::from_millis(5);
const SPAWN_RETRY_MAX: Duration = Duration::from_secs(1);

pub const RESERVE_WORKERS: usize = 2;
pub const RESERVED_QUEUE: usize = 64;

pub fn worker_limit() -> usize {
    (procs() * WORKERS_PER_PROC).clamp(MIN_WORKERS, MAX_WORKERS)
}

struct Waiting {
    job: Job,
    expires: Option<Instant>,
}

struct State {
    ordinary: VecDeque<Waiting>,
    reserved: VecDeque<Job>,
    idle: Vec<usize>,
    idle_reserve: usize,
    closed: bool,
}

struct Shared {
    state: Mutex<State>,
    wake: Vec<Condvar>,
    watch: Condvar,
}

pub(crate) struct Pool {
    shared: Arc<Shared>,
    threads: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PoolView {
    pub ordinary_queue: usize,
    pub reserved_queue: usize,
    pub busy: usize,
}

static POOL: OnceLock<Pool> = OnceLock::new();

pub(crate) fn pool() -> &'static Pool {
    POOL.get_or_init(|| Pool::new("worker", WORKER_STACK_SIZE, worker_limit(), RESERVE_WORKERS))
}

pub(crate) fn started_pool() -> Option<&'static Pool> {
    POOL.get()
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.shared.state.lock().closed = true;
        for cv in &self.shared.wake {
            cv.notify_all();
        }
        self.shared.watch.notify_all();
    }
}

impl Pool {
    pub(crate) fn new(
        name: &'static str,
        stack_size: usize,
        workers: usize,
        reserve: usize,
    ) -> Pool {
        let workers = workers.max(1);
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                ordinary: VecDeque::new(),
                reserved: VecDeque::new(),
                idle: Vec::with_capacity(workers),
                idle_reserve: 0,
                closed: false,
            }),
            wake: (0..workers).map(|_| Condvar::new()).collect(),
            watch: Condvar::new(),
        });
        let mut threads = 0;
        let slots: Vec<Option<usize>> = (0..workers)
            .map(Some)
            .chain((0..reserve).map(|_| None))
            .collect();
        let mut delay = SPAWN_RETRY_MIN;
        let mut started_ordinary = false;
        for slot in slots {
            loop {
                if spawn(name, stack_size, &shared, slot) {
                    threads += 1;
                    started_ordinary |= slot.is_some();
                    break;
                }
                if slot.is_none() || started_ordinary {
                    break;
                }
                std::thread::sleep(delay);
                delay = (delay * 2).min(SPAWN_RETRY_MAX);
            }
        }
        Pool { shared, threads }
    }

    pub(crate) fn threads(&self) -> usize {
        self.threads
    }

    pub(crate) fn view(&self) -> PoolView {
        let st = self.shared.state.lock();
        PoolView {
            ordinary_queue: st.ordinary.len(),
            reserved_queue: st.reserved.len(),
            busy: self
                .threads
                .saturating_sub(st.idle.len())
                .saturating_sub(st.idle_reserve),
        }
    }

    pub(crate) fn submit(&self, job: Job, reserved: bool, expires: Option<Instant>) {
        let mut st = self.shared.state.lock();
        if reserved && st.reserved.len() < RESERVED_QUEUE {
            st.reserved.push_back(job);
            let reserve = st.idle_reserve > 0;
            let worker = if st.reserved.len() > st.idle_reserve {
                st.idle.pop()
            } else {
                None
            };
            drop(st);
            if reserve {
                self.shared.watch.notify_one();
            }
            if let Some(i) = worker {
                self.shared.wake[i].notify_one();
            }
            return;
        }
        st.ordinary.push_back(Waiting { job, expires });
        let watch = expires.is_some() && st.ordinary.len() > st.idle.len() && st.idle_reserve > 0;
        let worker = st.idle.pop();
        drop(st);
        if let Some(i) = worker {
            self.shared.wake[i].notify_one();
        }
        if watch {
            self.shared.watch.notify_one();
        }
    }

    pub(crate) fn submit_first(&self, job: Job, expires: Option<Instant>) {
        let mut st = self.shared.state.lock();
        st.ordinary.push_front(Waiting { job, expires });
        let worker = st.idle.pop();
        let watch = expires.is_some() && worker.is_none() && st.idle_reserve > 0;
        drop(st);
        if let Some(i) = worker {
            self.shared.wake[i].notify_one();
        }
        if watch {
            self.shared.watch.notify_one();
        }
    }
}

fn spawn(name: &'static str, stack_size: usize, shared: &Arc<Shared>, slot: Option<usize>) -> bool {
    let shared = shared.clone();
    std::thread::Builder::new()
        .name(name.to_string())
        .stack_size(stack_size)
        .spawn(move || crate::sync::run_fatal(|| run(&shared, slot)))
        .is_ok()
}

fn run(shared: &Shared, slot: Option<usize>) {
    loop {
        let mut st = shared.state.lock();
        let (job, expired) = loop {
            if st.closed {
                return;
            }
            if let Some(job) = st.reserved.pop_front() {
                break (job, false);
            }
            if let Some(i) = slot {
                if let Some(w) = st.ordinary.pop_front() {
                    let expired = w.expires.is_some_and(|at| at <= Instant::now());
                    break (w.job, expired);
                }
                st.idle.push(i);
                st = shared.wake[i].wait(st);
                if let Some(pos) = st.idle.iter().rposition(|&x| x == i) {
                    st.idle.remove(pos);
                }
                continue;
            }
            let now = Instant::now();
            let due = st.ordinary.front().and_then(|w| w.expires);
            if due.is_some_and(|at| at <= now)
                && let Some(w) = st.ordinary.pop_front()
            {
                break (w.job, true);
            }
            st.idle_reserve += 1;
            st = match due {
                Some(at) => shared.watch.wait_timeout(st, at - now).0,
                None => shared.watch.wait(st),
            };
            st.idle_reserve -= 1;
        };
        drop(st);
        let turn = Turn {
            expired,
            reserve: slot.is_none(),
        };
        if let Err(payload) = catch_unwind(AssertUnwindSafe(|| job(turn))) {
            let (suppressed, ok) = PANIC_THROTTLE.allow("panic");
            if ok {
                POOL_LOG.error(
                    "a task stopped on a panic, the worker goes on",
                    &log::with_suppressed(
                        crate::kv!["panic" => panic_message(payload.as_ref())],
                        suppressed,
                    ),
                );
            }
        }
    }
}

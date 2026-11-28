use std::collections::VecDeque;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use crate::globals::procs;
use crate::sync::{Condvar, Mutex};

pub(crate) struct Turn {
    pub(crate) expired: bool,
    pub(crate) reserve: bool,
}

pub(crate) type Job = Box<dyn FnOnce(Turn) + Send>;

const WORKER_STACK_SIZE: usize = 8 << 20;
const WORKERS_PER_PROC: usize = 4;
const MIN_WORKERS: usize = 4;
const MAX_WORKERS: usize = 64;
const SPAWN_RETRY_MIN: Duration = Duration::from_millis(5);
const SPAWN_RETRY_MAX: Duration = Duration::from_secs(1);

pub const RESERVE_WORKERS: usize = 2;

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
    idle: usize,
    idle_reserve: usize,
    closed: bool,
}

struct Shared {
    state: Mutex<State>,
    work: Condvar,
    watch: Condvar,
}

pub(crate) struct Pool {
    shared: Arc<Shared>,
    threads: usize,
}

static POOL: OnceLock<Pool> = OnceLock::new();

pub(crate) fn pool() -> &'static Pool {
    POOL.get_or_init(|| {
        Pool::new(
            "http-worker",
            WORKER_STACK_SIZE,
            worker_limit(),
            RESERVE_WORKERS,
        )
    })
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.shared.state.lock().closed = true;
        self.shared.work.notify_all();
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
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                ordinary: VecDeque::new(),
                reserved: VecDeque::new(),
                idle: 0,
                idle_reserve: 0,
                closed: false,
            }),
            work: Condvar::new(),
            watch: Condvar::new(),
        });
        let mut threads = 0;
        for (count, reserve) in [(workers.max(1), false), (reserve, true)] {
            let mut started = 0;
            let mut delay = SPAWN_RETRY_MIN;
            while started < count {
                if spawn(name, stack_size, &shared, reserve) {
                    started += 1;
                    continue;
                }
                if started > 0 {
                    break;
                }
                std::thread::sleep(delay);
                delay = (delay * 2).min(SPAWN_RETRY_MAX);
            }
            threads += started;
        }
        Pool { shared, threads }
    }

    pub(crate) fn threads(&self) -> usize {
        self.threads
    }

    pub(crate) fn submit(&self, job: Job, reserved: bool, expires: Option<Instant>) {
        let mut st = self.shared.state.lock();
        if reserved {
            st.reserved.push_back(job);
            let (reserve, ordinary) = (st.idle_reserve > 0, st.idle > 0);
            drop(st);
            if reserve {
                self.shared.watch.notify_one();
            } else if ordinary {
                self.shared.work.notify_one();
            }
            return;
        }
        st.ordinary.push_back(Waiting { job, expires });
        let wake = st.idle > 0;
        let watch = expires.is_some() && st.ordinary.len() > st.idle && st.idle_reserve > 0;
        drop(st);
        if wake {
            self.shared.work.notify_one();
        }
        if watch {
            self.shared.watch.notify_one();
        }
    }
}

fn spawn(name: &'static str, stack_size: usize, shared: &Arc<Shared>, reserve: bool) -> bool {
    let shared = shared.clone();
    std::thread::Builder::new()
        .name(name.to_string())
        .stack_size(stack_size)
        .spawn(move || crate::sync::run_fatal(|| run(&shared, reserve)))
        .is_ok()
}

fn run(shared: &Shared, reserve: bool) {
    loop {
        let mut st = shared.state.lock();
        let (job, expired) = loop {
            if st.closed {
                return;
            }
            if let Some(job) = st.reserved.pop_front() {
                break (job, false);
            }
            if !reserve {
                if let Some(w) = st.ordinary.pop_front() {
                    let expired = w.expires.is_some_and(|at| at <= Instant::now());
                    break (w.job, expired);
                }
                st.idle += 1;
                st = shared.work.wait(st);
                st.idle -= 1;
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
        job(Turn { expired, reserve });
    }
}

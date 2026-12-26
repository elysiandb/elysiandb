use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use crate::globals::procs;
use crate::kv;
use crate::log::{self, Logger, Throttle};
use crate::sync::{Condvar, Mutex, MutexGuard, panic_message};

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

pub(crate) const HTTP_QUEUE_PER_WORKER: usize = 64;
const SHED_FULL_AFTER: Duration = Duration::from_millis(100);
const SHED_TARGET: Duration = Duration::from_millis(200);
const SHED_AFTER: Duration = Duration::from_secs(1);
const SHED_EPISODE_GAP: Duration = Duration::from_secs(5);

pub fn worker_limit() -> usize {
    worker_limit_for(procs())
}

pub fn worker_limit_for(procs: usize) -> usize {
    procs
        .saturating_mul(WORKERS_PER_PROC)
        .clamp(MIN_WORKERS, MAX_WORKERS)
}

struct Waiting {
    job: Job,
    expires: Option<Instant>,
    http: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Overload {
    pub(crate) queued: usize,
    pub(crate) oldest_wait: Duration,
}

#[derive(Default)]
struct Shedding {
    arrivals: VecDeque<Instant>,
    above_since: Option<Instant>,
    active: bool,
    last: Option<Instant>,
}

impl Shedding {
    fn oldest_wait(&self, now: Instant) -> Duration {
        self.arrivals
            .front()
            .map_or(Duration::ZERO, |&at| now.saturating_duration_since(at))
    }

    fn overload(&self, now: Instant) -> Overload {
        Overload {
            queued: self.arrivals.len(),
            oldest_wait: self.oldest_wait(now),
        }
    }

    fn recent(&self, now: Instant) -> bool {
        self.last
            .is_some_and(|t| now.saturating_duration_since(t) <= SHED_EPISODE_GAP)
    }

    fn assess(&mut self, now: Instant, timed: bool) -> bool {
        if self.oldest_wait(now) <= SHED_TARGET {
            self.above_since = None;
            if self.active {
                self.active = false;
                self.last = Some(now);
            }
            return false;
        }
        let since = *self.above_since.get_or_insert(now);
        if self.active {
            self.last = Some(now);
            return false;
        }
        if !timed {
            return false;
        }
        if now.saturating_duration_since(since) < SHED_AFTER && !self.recent(now) {
            return false;
        }
        let fresh = !self.recent(now);
        self.active = true;
        self.last = Some(now);
        fresh
    }

    fn refused(&mut self, now: Instant) -> bool {
        let fresh = !self.active && !self.recent(now);
        self.last = Some(now);
        fresh
    }

    fn left(&mut self, now: Instant) {
        self.arrivals.pop_front();
        self.assess(now, false);
    }
}

struct State {
    ordinary: VecDeque<Waiting>,
    reserved: VecDeque<Job>,
    idle: Vec<usize>,
    idle_reserve: usize,
    closed: bool,
    shedding: Shedding,
}

struct Shared {
    state: Mutex<State>,
    wake: Vec<Condvar>,
    watch: Condvar,
}

pub(crate) struct Pool {
    shared: Arc<Shared>,
    threads: usize,
    ordinary: usize,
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
        Pool::start(workers, reserve, |s, i| spawn(name, stack_size, s, i))
    }

    fn start(
        workers: usize,
        reserve: usize,
        mut spawn: impl FnMut(&Arc<Shared>, Option<usize>) -> bool,
    ) -> Pool {
        let workers = workers.max(1);
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                ordinary: VecDeque::new(),
                reserved: VecDeque::new(),
                idle: Vec::with_capacity(workers),
                idle_reserve: 0,
                closed: false,
                shedding: Shedding::default(),
            }),
            wake: (0..workers).map(|_| Condvar::new()).collect(),
            watch: Condvar::new(),
        });
        let mut threads = 0;
        let mut ordinary = 0;
        let slots: Vec<Option<usize>> = (0..workers)
            .map(Some)
            .chain((0..reserve).map(|_| None))
            .collect();
        let mut delay = SPAWN_RETRY_MIN;
        let mut started_ordinary = false;
        for slot in slots {
            loop {
                if spawn(&shared, slot) {
                    threads += 1;
                    ordinary += usize::from(slot.is_some());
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
        if threads < workers + reserve {
            POOL_LOG.warn(
                "fewer workers started than requested",
                kv!["requested" => workers + reserve, "started" => threads],
            );
        }
        Pool {
            shared,
            threads,
            ordinary,
        }
    }

    pub(crate) fn threads(&self) -> usize {
        self.threads
    }

    pub(crate) fn counts(&self) -> (usize, usize) {
        (self.ordinary, self.threads.saturating_sub(self.ordinary))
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
        self.push_ordinary(
            st,
            Waiting {
                job,
                expires,
                http: false,
            },
        );
    }

    fn push_ordinary(&self, mut st: MutexGuard<'_, State>, waiting: Waiting) {
        let expires = waiting.expires;
        st.ordinary.push_back(waiting);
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

    pub(crate) fn submit_http<T>(
        &self,
        item: T,
        at: Instant,
        expires: Option<Instant>,
        wrap: impl FnOnce(T) -> Job,
    ) -> Result<(), (T, Option<Overload>)> {
        let mut st = self.shared.state.lock();
        let fresh = st.shedding.assess(at, expires.is_some());
        let full = st.shedding.arrivals.len()
            >= self.ordinary.max(1).saturating_mul(HTTP_QUEUE_PER_WORKER)
            && st.shedding.oldest_wait(at) > SHED_FULL_AFTER;
        if st.shedding.active || full {
            let fresh = st.shedding.refused(at) || fresh;
            let overload = fresh.then(|| st.shedding.overload(at));
            return Err((item, overload));
        }
        st.shedding.arrivals.push_back(at);
        self.push_ordinary(
            st,
            Waiting {
                job: wrap(item),
                expires,
                http: true,
            },
        );
        Ok(())
    }

    pub(crate) fn submit_first(&self, job: Job, expires: Option<Instant>) {
        let mut st = self.shared.state.lock();
        st.ordinary.push_front(Waiting {
            job,
            expires,
            http: false,
        });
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
                    let now = Instant::now();
                    if w.http {
                        st.shedding.left(now);
                    }
                    let expired = w.expires.is_some_and(|at| at <= now);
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
            let late = st.ordinary.iter().position(|w| w.expires.is_some());
            let due = late.and_then(|i| st.ordinary[i].expires);
            if due.is_some_and(|at| at <= now)
                && let Some(w) = late.and_then(|i| st.ordinary.remove(i))
            {
                if w.http {
                    st.shedding.left(now);
                }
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

#[cfg(test)]
mod shedding_tests {
    use super::*;
    use std::sync::mpsc;

    const MS: Duration = Duration::from_millis(1);

    fn block(pool: &Pool) -> mpsc::Sender<()> {
        let (release, wait) = mpsc::channel::<()>();
        let (started, running) = mpsc::channel::<()>();
        pool.submit(
            Box::new(move |_| {
                let _ = started.send(());
                let _ = wait.recv();
            }),
            false,
            None,
        );
        running.recv().expect("the worker runs");
        release
    }

    fn drain(pool: &Pool, release: &mpsc::Sender<()>) {
        release.send(()).expect("release the worker");
        let deadline = Instant::now() + Duration::from_secs(20);
        while pool.view() != PoolView::default() {
            assert!(Instant::now() < deadline, "the queue drains");
            std::thread::sleep(MS);
        }
    }

    fn noop(_: ()) -> Job {
        Box::new(|_| {})
    }

    fn offer(pool: &Pool, at: Instant) -> Result<(), Option<Overload>> {
        let expires = Some(at + Duration::from_secs(60));
        pool.submit_http((), at, expires, noop).map_err(|(_, o)| o)
    }

    #[test]
    fn test_workers_that_could_not_be_started_are_reported_with_the_number_asked() {
        if !log::buffer_enabled() {
            log::configure(&log::Options {
                level: "info".to_string(),
                format: "text".to_string(),
                buffer_lines: 10_000,
            })
            .expect("log configured");
        }
        let reports = || -> Vec<Option<log::AttrValue>> {
            log::logs(&log::Query {
                text: b"fewer workers started than requested".to_vec(),
                limit: log::MAX_QUERY_LIMIT,
                ..log::Query::default()
            })
            .entries
            .iter()
            .filter(|e| {
                e.level == "WARN"
                    && e.component == b"workers"
                    && matches!(e.attrs.get("requested"), Some(log::AttrValue::Uint(9)))
            })
            .map(|e| e.attrs.get("started").cloned())
            .collect()
        };
        let mut left = 9;
        let pool = Pool::start(7, 2, |_, _| true);
        assert_eq!((pool.threads(), reports()), (9, Vec::new()));
        let pool = Pool::start(7, 2, |_, _| {
            left -= 1;
            left >= 2
        });
        assert_eq!(pool.counts(), (7, 0));
        assert_eq!(reports(), [Some(log::AttrValue::Uint(7))]);
    }

    #[test]
    fn test_an_episode_opened_as_a_request_leaves_is_still_reported() {
        let mut s = Shedding::default();
        let t0 = Instant::now();
        s.arrivals.push_back(t0);
        s.arrivals.push_back(t0 + 300 * MS);
        s.assess(t0 + 300 * MS, true);
        s.left(t0 + 1400 * MS);
        let t = t0 + 1500 * MS;
        let fresh = s.assess(t, true);
        assert!(s.refused(t) || fresh);
    }

    #[test]
    fn test_a_full_http_queue_refuses_and_reports_once() {
        let pool = Pool::new("test-worker", 1 << 20, 1, 0);
        let release = block(&pool);
        let now = Instant::now();
        for _ in 0..HTTP_QUEUE_PER_WORKER {
            assert_eq!(
                pool.submit_http((), now, None, noop).map_err(|_| ()),
                Ok(())
            );
        }
        let late = now + SHED_FULL_AFTER + MS;
        let first = pool.submit_http((), late, None, noop).map_err(|(_, o)| o);
        assert_eq!(
            first,
            Err(Some(Overload {
                queued: HTTP_QUEUE_PER_WORKER,
                oldest_wait: SHED_FULL_AFTER + MS,
            }))
        );
        assert_eq!(
            pool.submit_http((), late, None, noop).map_err(|(_, o)| o),
            Err(None)
        );
        drain(&pool, &release);
    }

    #[test]
    fn test_a_late_task_behind_one_without_a_limit_is_still_expired() {
        let pool = Pool::new("test-worker", 1 << 20, 1, 1);
        let release = block(&pool);
        let (done, ran) = mpsc::channel::<(&str, bool)>();
        let first = done.clone();
        pool.submit(
            Box::new(move |turn| {
                let _ = first.send(("unlimited", turn.expired));
            }),
            false,
            None,
        );
        pool.submit(
            Box::new(move |turn| {
                let _ = done.send(("limited", turn.expired));
            }),
            false,
            Some(Instant::now() + 20 * MS),
        );
        let patience = Duration::from_secs(20);
        assert_eq!(ran.recv_timeout(patience), Ok(("limited", true)));
        release.send(()).expect("release the worker");
        assert_eq!(ran.recv_timeout(patience), Ok(("unlimited", false)));
    }

    #[test]
    fn test_requests_taken_once_expired_leave_the_http_queue() {
        let pool = Pool::new("test-worker", 1 << 20, 1, 1);
        let release = block(&pool);
        let now = Instant::now();
        for _ in 0..HTTP_QUEUE_PER_WORKER {
            assert_eq!(
                pool.submit_http((), now, Some(now), noop).map_err(|_| ()),
                Ok(())
            );
        }
        let deadline = Instant::now() + Duration::from_secs(20);
        while pool.view().ordinary_queue > 0 {
            assert!(Instant::now() < deadline, "the reserve worker takes them");
            std::thread::sleep(MS);
        }
        assert_eq!(
            pool.submit_http((), now, None, noop).map_err(|_| ()),
            Ok(())
        );
        drain(&pool, &release);
    }

    #[test]
    fn test_tasks_outside_the_http_bounds_are_never_shed() {
        let pool = Pool::new("test-worker", 1 << 20, 1, 0);
        let release = block(&pool);
        let now = Instant::now();
        for _ in 0..HTTP_QUEUE_PER_WORKER {
            assert!(pool.submit_http((), now, None, noop).is_ok());
        }
        let late = now + SHED_FULL_AFTER + MS;
        let (done, ran) = mpsc::channel::<&str>();
        let tcp = done.clone();
        pool.submit(
            Box::new(move |_| {
                let _ = tcp.send("submit");
            }),
            false,
            None,
        );
        pool.submit_first(
            Box::new(move |_| {
                let _ = done.send("submit_first");
            }),
            None,
        );
        assert_eq!(pool.view().ordinary_queue, HTTP_QUEUE_PER_WORKER + 2);
        assert!(pool.submit_http((), late, None, noop).is_err());
        drain(&pool, &release);
        let mut seen = [ran.recv().expect("ran"), ran.recv().expect("ran")];
        seen.sort_unstable();
        assert_eq!(seen, ["submit", "submit_first"]);
    }

    #[test]
    fn test_a_full_queue_whose_oldest_waited_less_than_its_limit_refuses_nothing() {
        let pool = Pool::new("test-worker", 1 << 20, 1, 0);
        let release = block(&pool);
        let base = Instant::now();
        let step = Duration::from_micros(300);
        for i in 0..4 * HTTP_QUEUE_PER_WORKER {
            let at = base + step * u32::try_from(i).expect("small");
            assert_eq!(offer(&pool, at), Ok(()));
        }
        assert_eq!(offer(&pool, base + SHED_FULL_AFTER), Ok(()));
        assert_eq!(pool.view().ordinary_queue, 4 * HTTP_QUEUE_PER_WORKER + 1);
        drain(&pool, &release);
    }

    #[test]
    fn test_a_full_queue_whose_oldest_waited_too_long_refuses_at_once() {
        let pool = Pool::new("test-worker", 1 << 20, 1, 0);
        let release = block(&pool);
        let base = Instant::now();
        for _ in 0..HTTP_QUEUE_PER_WORKER {
            assert_eq!(offer(&pool, base), Ok(()));
        }
        assert_eq!(offer(&pool, base + SHED_FULL_AFTER), Ok(()));
        assert_eq!(
            offer(&pool, base + SHED_FULL_AFTER + MS),
            Err(Some(Overload {
                queued: HTTP_QUEUE_PER_WORKER + 1,
                oldest_wait: SHED_FULL_AFTER + MS,
            }))
        );
        assert_eq!(offer(&pool, base + SHED_FULL_AFTER + MS), Err(None));
        drain(&pool, &release);
    }

    #[test]
    fn test_without_time_limit_a_full_queue_still_refuses_past_its_wait() {
        let pool = Pool::new("test-worker", 1 << 20, 1, 0);
        let release = block(&pool);
        let base = Instant::now();
        for _ in 0..HTTP_QUEUE_PER_WORKER {
            assert_eq!(
                pool.submit_http((), base, None, noop).map_err(|_| ()),
                Ok(())
            );
        }
        assert_eq!(
            pool.submit_http((), base + SHED_FULL_AFTER, None, noop)
                .map_err(|_| ()),
            Ok(())
        );
        assert_eq!(
            pool.submit_http((), base + SHED_FULL_AFTER + MS, None, noop)
                .map_err(|(_, o)| o),
            Err(Some(Overload {
                queued: HTTP_QUEUE_PER_WORKER + 1,
                oldest_wait: SHED_FULL_AFTER + MS,
            }))
        );
        drain(&pool, &release);
    }

    #[test]
    fn test_a_queue_slow_for_a_whole_second_refuses_new_requests() {
        let pool = Pool::new("test-worker", 1 << 20, 1, 0);
        let release = block(&pool);
        let base = Instant::now();
        assert_eq!(offer(&pool, base), Ok(()));
        assert_eq!(offer(&pool, base + 300 * MS), Ok(()));
        assert_eq!(offer(&pool, base + 1299 * MS), Ok(()));
        assert_eq!(
            offer(&pool, base + 1300 * MS),
            Err(Some(Overload {
                queued: 3,
                oldest_wait: 1300 * MS,
            }))
        );
        assert_eq!(offer(&pool, base + 1400 * MS), Err(None));
        drain(&pool, &release);
    }

    #[test]
    fn test_a_queue_that_is_never_slow_long_enough_refuses_nothing() {
        let pool = Pool::new("test-worker", 1 << 20, 1, 0);
        let release = block(&pool);
        let base = Instant::now();
        assert_eq!(offer(&pool, base), Ok(()));
        assert_eq!(offer(&pool, base + 900 * MS), Ok(()));
        assert_eq!(offer(&pool, base + 1800 * MS), Ok(()));
        drain(&pool, &release);
    }

    #[test]
    fn test_no_time_limit_means_no_refusal_on_time() {
        let pool = Pool::new("test-worker", 1 << 20, 1, 0);
        let release = block(&pool);
        let base = Instant::now();
        for at in [0, 300, 1300, 5000] {
            assert_eq!(
                pool.submit_http((), base + at * MS, None, noop)
                    .map_err(|_| ()),
                Ok(())
            );
        }
        drain(&pool, &release);
    }

    #[test]
    fn test_a_new_overload_within_five_seconds_continues_the_same_episode() {
        let pool = Pool::new("test-worker", 1 << 20, 1, 0);
        let release = block(&pool);
        let base = Instant::now();
        assert_eq!(offer(&pool, base), Ok(()));
        assert_eq!(offer(&pool, base + 300 * MS), Ok(()));
        assert!(matches!(offer(&pool, base + 1300 * MS), Err(Some(_))));
        drain(&pool, &release);

        let release = block(&pool);
        let again = base + 2000 * MS;
        assert_eq!(offer(&pool, again), Ok(()));
        assert_eq!(offer(&pool, again + 201 * MS), Err(None));
        drain(&pool, &release);
    }

    #[test]
    fn test_an_overload_after_five_calm_seconds_is_a_new_episode() {
        let pool = Pool::new("test-worker", 1 << 20, 1, 0);
        let release = block(&pool);
        let base = Instant::now();
        assert_eq!(offer(&pool, base), Ok(()));
        assert_eq!(offer(&pool, base + 300 * MS), Ok(()));
        assert!(matches!(offer(&pool, base + 1300 * MS), Err(Some(_))));
        drain(&pool, &release);

        let release = block(&pool);
        let later = base + 10_000 * MS;
        assert_eq!(offer(&pool, later), Ok(()));
        assert_eq!(offer(&pool, later + 300 * MS), Ok(()));
        assert!(matches!(offer(&pool, later + 1300 * MS), Err(Some(_))));
        drain(&pool, &release);
    }

    #[test]
    fn test_an_empty_queue_ends_the_refusals() {
        let pool = Pool::new("test-worker", 1 << 20, 1, 0);
        let release = block(&pool);
        let base = Instant::now();
        assert_eq!(offer(&pool, base), Ok(()));
        assert_eq!(offer(&pool, base + 300 * MS), Ok(()));
        assert!(offer(&pool, base + 1300 * MS).is_err());
        drain(&pool, &release);

        let release = block(&pool);
        assert_eq!(offer(&pool, base + 1400 * MS), Ok(()));
        drain(&pool, &release);
    }
}

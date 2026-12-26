use std::cell::Cell;
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::super::ctx::RequestCtx;
use super::{ConnState, OpenGuard, PendingHold, Sent, ServerInner, ServingMark, Shape, http_log};
use crate::globals::procs;
use crate::gocompat::errors::BoxError;
use crate::journal::{Outbox, Verdict};
use crate::metrics::PathTimes;
use crate::sync::{Condvar, Mutex, MutexGuard, panic_message, spawn_with_stack};

const PARKED_LIMIT: usize = 4096;
const PARKED_BYTES_LIMIT: usize = 32 << 20;
const ANSWER_STACK_SIZE: usize = 2 << 20;

pub(crate) type Rescue = Box<dyn FnOnce(u64, Arc<dyn Outbox>, &BoxError)>;

pub(crate) trait Unsettled: Send {
    fn is_settled(&self) -> bool;
    fn watch(&self, id: u64, to: Arc<dyn Outbox>) -> Option<Verdict>;
    fn until(&self) -> Option<Instant>;
    fn rescuer(&self) -> Rescue;
    fn wait(&self) -> Verdict;
    fn finish(self: Box<Self>, ctx: &mut RequestCtx, verdict: Verdict);
}

pub(super) struct Held {
    pub(super) server: Arc<ServerInner>,
    pub(super) st: ConnState,
    pub(super) ctx: RequestCtx,
    pub(super) write: Box<dyn Unsettled>,
    pub(super) shape: Shape,
    pub(super) hold: PendingHold,
    pub(super) size: usize,
}

enum News {
    Journal(Verdict),
    Final(Verdict),
}

#[derive(Default)]
struct State {
    held: HashMap<u64, Held>,
    ready: VecDeque<(u64, News)>,
    timers: BTreeSet<(Instant, u64)>,
    count: usize,
    bytes: usize,
    last_id: u64,
    threads: usize,
    closed: bool,
}

pub(super) struct Answers {
    state: Mutex<State>,
    wake: Condvar,
    most: usize,
    most_bytes: usize,
}

impl Default for Answers {
    fn default() -> Answers {
        Answers::with_limits(PARKED_LIMIT, PARKED_BYTES_LIMIT)
    }
}

impl Answers {
    pub(super) fn with_limits(most: usize, most_bytes: usize) -> Answers {
        Answers {
            state: Mutex::default(),
            wake: Condvar::new(),
            most,
            most_bytes,
        }
    }

    pub(super) fn held(&self) -> (usize, usize) {
        let state = self.state.lock();
        (state.count, state.bytes)
    }

    pub(super) fn admit(self: &Arc<Self>, size: usize) -> bool {
        let mut state = self.state.lock();
        let room = !state.closed
            && state.count < self.most
            && state.bytes.saturating_add(size) <= self.most_bytes;
        if !room || !self.start_threads(&mut state) {
            return false;
        }

        state.count += 1;
        state.bytes += size;
        true
    }

    pub(super) fn park(self: &Arc<Self>, held: Held) {
        let mut state = self.state.lock();
        state.last_id += 1;
        let id = state.last_id;
        let now = held.write.watch(id, self.clone());
        state.held.insert(id, held);
        if let Some(verdict) = now {
            state.ready.push_back((id, News::Journal(verdict)));
            self.wake.notify_one();
        }
    }

    pub(super) fn close(&self) {
        self.state.lock().closed = true;
        self.wake.notify_all();
    }

    fn start_threads(self: &Arc<Self>, state: &mut State) -> bool {
        if state.threads == 0 {
            for _ in 0..procs().clamp(2, 4) {
                let answers = self.clone();
                let run = move || answers.run();
                if spawn_with_stack("http-answer", ANSWER_STACK_SIZE, run).is_ok() {
                    state.threads += 1;
                }
            }
        }

        state.threads > 0
    }

    fn run(self: &Arc<Self>) {
        let mut state = self.state.lock();
        loop {
            if let Some((id, news)) = state.ready.pop_front() {
                if !state.ready.is_empty() {
                    self.wake.notify_one();
                }
                state = self.take_news(state, id, news);
                continue;
            }

            let now = Instant::now();
            let next = state.timers.first().copied();
            if let Some((at, id)) = next
                && at <= now
            {
                state.timers.pop_first();
                state = self.complete(state, id, Ok(()));
                continue;
            }

            if state.closed && state.held.is_empty() {
                return;
            }

            state = match next {
                Some((at, _)) => self.wake.wait_timeout(state, at - now).0,
                None => self.wake.wait(state),
            };
        }
    }

    fn take_news<'a>(
        self: &'a Arc<Self>,
        mut state: MutexGuard<'a, State>,
        id: u64,
        news: News,
    ) -> MutexGuard<'a, State> {
        match news {
            News::Journal(Err(err)) => {
                let Some(held) = state.held.get(&id) else {
                    return state;
                };
                let rescue = held.write.rescuer();
                drop(state);
                rescue(id, self.clone(), &err);
                self.state.lock()
            }
            News::Journal(Ok(())) => {
                let until = state.held.get(&id).and_then(|held| held.write.until());
                match until.filter(|&at| at > Instant::now()) {
                    Some(at) => {
                        state.timers.insert((at, id));
                        state
                    }
                    None => self.complete(state, id, Ok(())),
                }
            }
            News::Final(verdict) => self.complete(state, id, verdict),
        }
    }

    fn complete<'a>(
        &'a self,
        mut state: MutexGuard<'a, State>,
        id: u64,
        verdict: Verdict,
    ) -> MutexGuard<'a, State> {
        let Some(held) = state.held.remove(&id) else {
            return state;
        };
        state.count -= 1;
        state.bytes -= held.size;
        drop(state);
        if let Err(payload) = catch_unwind(AssertUnwindSafe(|| held.answer(verdict))) {
            http_log().error(
                "a response stopped on a panic, its connection is closed",
                crate::kv!["panic" => panic_message(payload.as_ref())],
            );
        }
        self.state.lock()
    }
}

impl Outbox for Answers {
    fn deliver(&self, news: Vec<(u64, Verdict)>) {
        let mut state = self.state.lock();
        state.ready.extend(
            news.into_iter()
                .map(|(id, verdict)| (id, News::Journal(verdict))),
        );
        drop(state);
        self.wake.notify_one();
    }

    fn conclude(&self, id: u64, verdict: Verdict) {
        self.state
            .lock()
            .ready
            .push_back((id, News::Final(verdict)));
        self.wake.notify_one();
    }
}

impl Held {
    fn answer(self, verdict: Verdict) {
        let Held {
            server,
            st,
            mut ctx,
            write,
            shape,
            hold,
            ..
        } = self;
        let serving = ServingMark::resume(&server.phases.workers);
        let guard = OpenGuard {
            server: &server,
            counted: Cell::new(true),
        };
        write.finish(&mut ctx, verdict);
        let now = Instant::now();
        let shape = Shape {
            times: PathTimes {
                handler: shape.times.handler + now.saturating_duration_since(shape.write_from),
                write: Duration::ZERO,
                ..shape.times
            },
            write_from: now,
            ..shape
        };
        let mut place = None;
        let sent = server.send_answer(st, &mut ctx, None, &shape, &mut place, Some(hold));
        serving.leave();
        guard.counted.set(false);
        drop(place);
        match sent {
            Sent::Over(outcome) => server.proceed(outcome),
            Sent::On(st) => server.follow_answered(st, ctx),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::interim_tests::pair;
    use super::super::{Server, ServerConfig, handler};
    use super::*;
    use std::io::Read;
    use std::sync::atomic::Ordering;

    struct Braked(Instant);

    impl Unsettled for Braked {
        fn is_settled(&self) -> bool {
            false
        }

        fn watch(&self, _: u64, _: Arc<dyn Outbox>) -> Option<Verdict> {
            Some(Ok(()))
        }

        fn until(&self) -> Option<Instant> {
            Some(self.0)
        }

        fn rescuer(&self) -> Rescue {
            Box::new(|_, _, _| {})
        }

        fn wait(&self) -> Verdict {
            Ok(())
        }

        fn finish(self: Box<Self>, _: &mut RequestCtx, _: Verdict) {}
    }

    #[test]
    fn test_a_braked_answer_is_not_sent_before_its_pause_ends() {
        let mut cfg = ServerConfig::new(handler(|_| {}));
        cfg.workers = 1;
        let server = Server::new(cfg).inner;
        let (st, mut peer) = pair();
        server.open.fetch_add(1, Ordering::SeqCst);
        let mut ctx = RequestCtx::new();
        ctx.set_body("later");
        let hold = server.reserve_as(5, true).expect("room");
        assert!(server.answers.admit(5));
        let started = Instant::now();
        let pause = Duration::from_millis(300);
        server.answers.park(Held {
            server: server.clone(),
            st,
            ctx,
            write: Box::new(Braked(started + pause)),
            shape: Shape {
                connection_close: true,
                write_timeout: Duration::from_secs(5),
                times: PathTimes::default(),
                write_from: started,
                hijacked: false,
                hijack_no_response: false,
            },
            hold,
            size: 5,
        });
        let mut got = String::new();
        peer.read_to_string(&mut got).expect("the answer");
        assert!(started.elapsed() >= pause, "sent before its pause ended");
        assert!(got.starts_with("HTTP/1.1 200 OK"), "{got}");
        assert!(got.ends_with("later"), "{got}");
        assert_eq!(server.answers.held(), (0, 0));
    }

    #[test]
    fn test_answers_past_a_limit_are_not_taken() {
        let by_count = Arc::new(Answers::with_limits(2, 100));
        assert!(by_count.admit(10));
        assert!(by_count.admit(10));
        assert!(!by_count.admit(10));
        assert_eq!(by_count.held(), (2, 20));
        by_count.close();

        let by_bytes = Arc::new(Answers::with_limits(10, 100));
        assert!(by_bytes.admit(100));
        assert!(!by_bytes.admit(1));
        assert_eq!(by_bytes.held(), (1, 100));
        by_bytes.close();
        assert!(!by_bytes.admit(0));
    }
}

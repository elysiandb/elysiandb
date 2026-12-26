use std::collections::{BTreeSet, HashMap};
use std::io;
use std::os::fd::RawFd;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::listener::WakePipe;
use super::sys::Selector;
use crate::sync::Mutex;

const WAKE_TOKEN: u64 = u64::MAX;
const STOP_TICK: Duration = Duration::from_millis(100);
const RESUME_BATCH: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Interest {
    Read,
    Write,
}

pub(crate) trait Parked: Send {
    fn fd(&self) -> RawFd;

    fn interest(&self) -> Interest {
        Interest::Read
    }
}

pub(crate) trait Host<T>: Send + Sync {
    fn stopping(&self) -> bool;
    fn accept_finished(&self) -> bool;
    fn expired(self: &Arc<Self>, conn: T);
    fn drained(&self, conn: T);
    fn ready(self: &Arc<Self>, conn: T);

    fn woke(&self, _now: Instant) {}

    fn may_resume(&self) -> bool {
        true
    }

    fn resumed(self: &Arc<Self>, conn: T) {
        self.ready(conn);
    }
}

struct Entry<T> {
    conn: T,
    interest: Interest,
    deadline: Option<Instant>,
    closable_at: Option<Instant>,
    held: Option<Instant>,
}

struct Registry<T> {
    entries: HashMap<u64, Entry<T>>,
    deadlines: BTreeSet<(Instant, u64)>,
    held: BTreeSet<(Instant, u64)>,
    next_token: u64,
    exited: bool,
}

impl<T> Registry<T> {
    fn insert(&mut self, entry: Entry<T>) -> u64 {
        let token = self.next_token;
        self.next_token += 1;
        if let Some(d) = entry.deadline {
            self.deadlines.insert((d, token));
        }
        if let Some(since) = entry.held {
            self.held.insert((since, token));
        }
        self.entries.insert(token, entry);
        token
    }

    fn remove(&mut self, token: u64) -> Option<Entry<T>> {
        let entry = self.entries.remove(&token)?;
        if let Some(d) = entry.deadline {
            self.deadlines.remove(&(d, token));
        }
        if let Some(since) = entry.held {
            self.held.remove(&(since, token));
        }
        Some(entry)
    }
}

pub(crate) struct Poller<T> {
    selector: Selector,
    wake: WakePipe,
    registry: Mutex<Registry<T>>,
}

impl<T: Parked> Poller<T> {
    pub(crate) fn new() -> io::Result<Poller<T>> {
        let selector = Selector::new()?;
        let wake = WakePipe::new()?;
        selector.add(wake.read_fd(), WAKE_TOKEN, false, Interest::Read)?;
        Ok(Poller {
            selector,
            wake,
            registry: Mutex::new(Registry {
                entries: HashMap::new(),
                deadlines: BTreeSet::new(),
                held: BTreeSet::new(),
                next_token: 1,
                exited: false,
            }),
        })
    }

    pub(crate) fn wake(&self) {
        self.wake.wake();
    }

    pub(crate) fn register(
        &self,
        conn: T,
        deadline: Option<Instant>,
        closable_at: Option<Instant>,
    ) -> Result<(), T> {
        let mut reg = self.registry.lock();
        if reg.exited {
            return Err(conn);
        }
        let fd = conn.fd();
        let interest = conn.interest();
        let token = reg.insert(Entry {
            conn,
            interest,
            deadline,
            closable_at,
            held: None,
        });
        if self.selector.add(fd, token, true, interest).is_err() {
            return match reg.remove(token) {
                Some(e) => Err(e.conn),
                None => Ok(()),
            };
        }
        let wakes = !reg.held.is_empty()
            || deadline.is_some_and(|d| reg.deadlines.first() == Some(&(d, token)));
        drop(reg);
        if wakes {
            self.wake();
        }
        Ok(())
    }

    pub(crate) fn hold(
        &self,
        conn: T,
        deadline: Option<Instant>,
        since: Instant,
    ) -> Result<usize, T> {
        let mut reg = self.registry.lock();
        if reg.exited {
            return Err(conn);
        }
        let interest = conn.interest();
        reg.insert(Entry {
            conn,
            interest,
            deadline,
            closable_at: None,
            held: Some(since),
        });
        Ok(reg.held.len())
    }

    fn take(&self, reg: &mut Registry<T>, token: u64) -> Option<T> {
        let entry = reg.remove(token)?;
        if entry.held.is_none() {
            let _ = self.selector.delete(entry.conn.fd(), entry.interest);
        }
        Some(entry.conn)
    }

    fn take_held(&self) -> Option<T> {
        let mut reg = self.registry.lock();
        let (_, token) = reg.held.first().copied()?;
        self.take(&mut reg, token)
    }

    fn resume<H: Host<T>>(&self, host: &Arc<H>) {
        for _ in 0..RESUME_BATCH {
            if !host.may_resume() {
                return;
            }
            let Some(conn) = self.take_held() else {
                return;
            };
            host.resumed(conn);
        }
    }

    pub(crate) fn run<H: Host<T>>(self: &Arc<Self>, host: &Arc<H>) {
        let mut ready = Vec::new();
        loop {
            let stopping = host.stopping();
            let timeout = {
                let mut reg = self.registry.lock();
                if stopping && reg.entries.is_empty() && host.accept_finished() {
                    reg.exited = true;
                    return;
                }
                let next = reg.deadlines.iter().next().map(|(d, _)| *d);
                let now = Instant::now();
                let mut t = next.map(|d| d.saturating_duration_since(now));
                if !reg.held.is_empty() && host.may_resume() {
                    t = Some(Duration::ZERO);
                } else if stopping || !reg.held.is_empty() {
                    t = Some(t.map_or(STOP_TICK, |t| t.min(STOP_TICK)));
                }
                t
            };
            if self.selector.wait(&mut ready, timeout).is_err() {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            let mut dispatch = Vec::new();
            let mut expired = Vec::new();
            let mut drained = Vec::new();
            let (woke_at, holds) = {
                let mut reg = self.registry.lock();
                for &token in &ready {
                    if token == WAKE_TOKEN {
                        self.wake.drain();
                        continue;
                    }
                    if let Some(conn) = self.take(&mut reg, token) {
                        dispatch.push(conn);
                    }
                }
                let now = Instant::now();
                let due: Vec<u64> = reg
                    .deadlines
                    .iter()
                    .take_while(|(d, _)| *d <= now)
                    .map(|(_, t)| *t)
                    .collect();
                for token in due {
                    if let Some(conn) = self.take(&mut reg, token) {
                        expired.push(conn);
                    }
                }
                if host.stopping() {
                    let closable: Vec<u64> = reg
                        .entries
                        .iter()
                        .filter(|(_, e)| e.closable_at.is_some_and(|at| at <= now))
                        .map(|(t, _)| *t)
                        .collect();
                    for token in closable {
                        if let Some(conn) = self.take(&mut reg, token) {
                            drained.push(conn);
                        }
                    }
                }
                (now, !reg.held.is_empty())
            };
            host.woke(woke_at);
            for conn in expired {
                host.expired(conn);
            }
            for conn in drained {
                host.drained(conn);
            }
            if holds {
                self.resume(host);
            }
            for conn in dispatch {
                host.ready(conn);
            }
        }
    }
}

#[cfg(test)]
impl<T> Poller<T> {
    pub(crate) fn held(&self) -> usize {
        self.registry.lock().held.len()
    }

    pub(crate) fn woken(&self) -> bool {
        let mut ready = Vec::new();
        self.selector
            .wait(&mut ready, Some(Duration::ZERO))
            .expect("look at the selector");
        ready.contains(&WAKE_TOKEN)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::net::{TcpListener, TcpStream};
    use std::os::fd::AsRawFd;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use super::*;

    struct Waiting {
        id: usize,
        stream: Option<TcpStream>,
    }

    impl Waiting {
        fn new(id: usize) -> Waiting {
            Waiting { id, stream: None }
        }
    }

    impl Parked for Waiting {
        fn fd(&self) -> RawFd {
            self.stream.as_ref().map_or(-1, AsRawFd::as_raw_fd)
        }
    }

    #[derive(Default)]
    struct Seen {
        stop: AtomicBool,
        resumes: AtomicBool,
        rounds: AtomicUsize,
        resumed: Mutex<Vec<(usize, usize)>>,
        expired: Mutex<Vec<usize>>,
        ready: Mutex<Vec<usize>>,
        order: Mutex<Vec<usize>>,
    }

    impl Host<Waiting> for Seen {
        fn stopping(&self) -> bool {
            self.stop.load(Ordering::SeqCst)
        }

        fn accept_finished(&self) -> bool {
            true
        }

        fn expired(self: &Arc<Self>, conn: Waiting) {
            self.expired.lock().push(conn.id);
        }

        fn drained(&self, _conn: Waiting) {}

        fn ready(self: &Arc<Self>, conn: Waiting) {
            self.ready.lock().push(conn.id);
            self.order.lock().push(conn.id);
        }

        fn woke(&self, _now: Instant) {
            self.rounds.fetch_add(1, Ordering::SeqCst);
        }

        fn may_resume(&self) -> bool {
            self.resumes.load(Ordering::SeqCst)
        }

        fn resumed(self: &Arc<Self>, conn: Waiting) {
            let round = self.rounds.load(Ordering::SeqCst);
            self.resumed.lock().push((round, conn.id));
            self.order.lock().push(conn.id);
        }
    }

    struct Running {
        seen: Arc<Seen>,
        poller: Arc<Poller<Waiting>>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Running {
        fn start(poller: Poller<Waiting>, resumes: bool) -> Running {
            let poller = Arc::new(poller);
            let seen = Arc::new(Seen::default());
            seen.resumes.store(resumes, Ordering::SeqCst);
            let (p, s) = (poller.clone(), seen.clone());
            let thread = std::thread::spawn(move || p.run(&s));
            Running {
                seen,
                poller,
                thread: Some(thread),
            }
        }

        fn finish(&mut self) {
            self.seen.resumes.store(true, Ordering::SeqCst);
            self.seen.stop.store(true, Ordering::SeqCst);
            self.poller.wake();
            if let Some(t) = self.thread.take() {
                t.join().expect("the poller ends");
            }
        }
    }

    impl Drop for Running {
        fn drop(&mut self) {
            if !std::thread::panicking() {
                self.finish();
            }
        }
    }

    fn poller() -> Poller<Waiting> {
        Poller::new().expect("poller")
    }

    fn hold(poller: &Poller<Waiting>, id: usize, deadline: Option<Instant>, since: Instant) {
        assert!(poller.hold(Waiting::new(id), deadline, since).is_ok());
    }

    fn wait_for(what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn test_held_connections_come_back_oldest_first() {
        let p = poller();
        let start = Instant::now();
        for (id, after) in [(0, 30), (1, 10), (2, 20), (3, 10)] {
            hold(&p, id, None, start + Duration::from_millis(after));
        }
        let r = Running::start(p, true);

        wait_for("every connection comes back", || {
            r.seen.resumed.lock().len() == 4
        });
        let order: Vec<usize> = r.seen.resumed.lock().iter().map(|(_, id)| *id).collect();
        assert_eq!(order, [1, 3, 2, 0]);
        assert_eq!(r.poller.held(), 0);
    }

    #[test]
    fn test_many_held_connections_come_back_in_bounded_batches_without_pauses() {
        let p = poller();
        let start = Instant::now();
        let total = RESUME_BATCH * 20;
        for id in 0..total {
            hold(&p, id, None, start);
        }
        let from = Instant::now();
        let r = Running::start(p, true);

        wait_for("every connection comes back", || {
            r.seen.resumed.lock().len() == total
        });
        let took = from.elapsed();
        assert!(took < STOP_TICK * 10, "{took:?}");
        let mut per_round = HashMap::new();
        for (round, _) in r.seen.resumed.lock().iter() {
            *per_round.entry(*round).or_insert(0) += 1;
        }
        assert!(per_round.values().all(|&n| n <= RESUME_BATCH));
    }

    #[test]
    fn test_the_poller_paces_itself_while_held_connections_cannot_come_back() {
        let p = poller();
        hold(&p, 0, None, Instant::now());
        let from = Instant::now();
        let r = Running::start(p, false);

        wait_for("the poller looks again", || {
            r.seen.rounds.load(Ordering::SeqCst) >= 3
        });
        let rounds = r.seen.rounds.load(Ordering::SeqCst);
        let ticks = from.elapsed().as_millis() / STOP_TICK.as_millis();
        assert!(
            rounds as u128 <= ticks + 1,
            "{rounds} rounds, {ticks} ticks"
        );
        assert!(r.seen.resumed.lock().is_empty());

        r.seen.resumes.store(true, Ordering::SeqCst);
        wait_for("the connection comes back", || {
            r.seen.resumed.lock().len() == 1
        });
    }

    #[test]
    fn test_the_poller_sleeps_when_nothing_is_held() {
        let r = Running::start(poller(), true);

        std::thread::sleep(STOP_TICK * 4);
        assert_eq!(r.seen.rounds.load(Ordering::SeqCst), 0);
    }

    fn quiet(id: usize) -> (Waiting, TcpStream) {
        let ln = TcpListener::bind("127.0.0.1:0").expect("bind");
        let peer = TcpStream::connect(ln.local_addr().expect("local addr")).expect("connect");
        let (stream, _) = ln.accept().expect("accept");
        let conn = Waiting {
            id,
            stream: Some(stream),
        };
        (conn, peer)
    }

    #[test]
    fn test_a_deadline_wakes_the_poller_only_when_nearest_or_while_requests_are_held() {
        let p = poller();
        let now = Instant::now();
        let mut peers = Vec::new();
        let mut register = |id: usize, after: Option<u64>| {
            let (conn, peer) = quiet(id);
            peers.push(peer);
            let deadline = after.map(|s| now + Duration::from_secs(s));
            assert!(p.register(conn, deadline, None).is_ok());
            let woken = p.woken();
            p.wake.drain();
            woken
        };

        assert!(!register(0, None));
        assert!(register(1, Some(60)));
        assert!(!register(2, Some(90)));
        assert!(!register(3, Some(60)));
        assert!(!register(4, None));
        assert!(register(5, Some(30)));

        hold(&p, 6, None, now);
        assert!(register(7, Some(90)));
        assert!(register(8, None));
    }

    #[test]
    fn test_a_nearer_deadline_registered_while_the_poller_sleeps_expires_in_time() {
        let r = Running::start(poller(), true);
        let (far, _far_peer) = quiet(1);
        let now = Instant::now();
        assert!(
            r.poller
                .register(far, Some(now + Duration::from_secs(60)), None)
                .is_ok()
        );
        std::thread::sleep(STOP_TICK * 2);

        let (near, _near_peer) = quiet(2);
        let soon = Instant::now() + Duration::from_millis(50);
        assert!(r.poller.register(near, Some(soon), None).is_ok());
        wait_for("the nearer deadline expires", || {
            !r.seen.expired.lock().is_empty()
        });
        assert_eq!(*r.seen.expired.lock(), [2]);
    }

    fn with_input(id: usize) -> (Waiting, TcpStream) {
        let ln = TcpListener::bind("127.0.0.1:0").expect("bind");
        let mut peer = TcpStream::connect(ln.local_addr().expect("local addr")).expect("connect");
        let (stream, _) = ln.accept().expect("accept");
        peer.write_all(b"hello").expect("send");
        let conn = Waiting {
            id,
            stream: Some(stream),
        };
        (conn, peer)
    }

    #[test]
    fn test_held_connections_come_back_before_new_input_is_handled() {
        let p = poller();
        let (conn, _peer) = with_input(1);
        assert!(p.register(conn, None, None).is_ok());
        std::thread::sleep(Duration::from_millis(50));
        hold(&p, 2, None, Instant::now());
        let r = Running::start(p, true);

        wait_for("both are handled", || r.seen.order.lock().len() == 2);
        assert_eq!(*r.seen.order.lock(), [2, 1]);
    }

    #[test]
    fn test_a_held_connection_is_not_watched_for_input() {
        let p = poller();
        let (conn, _peer) = with_input(7);
        assert!(p.hold(conn, None, Instant::now()).is_ok());
        let r = Running::start(p, false);

        std::thread::sleep(STOP_TICK * 3);
        assert!(r.seen.ready.lock().is_empty());
        assert_eq!(r.poller.held(), 1);
    }

    #[test]
    fn test_each_hold_tells_how_many_connections_are_held() {
        let p = poller();
        let now = Instant::now();
        assert_eq!(p.hold(Waiting::new(1), None, now).ok(), Some(1));
        assert_eq!(p.hold(Waiting::new(2), None, now).ok(), Some(2));
        assert_eq!(p.held(), 2);
    }

    #[test]
    fn test_a_held_connection_past_its_deadline_expires_once() {
        let p = poller();
        let now = Instant::now();
        hold(&p, 3, Some(now + Duration::from_millis(50)), now);
        let mut r = Running::start(p, false);

        wait_for("the connection expires", || {
            !r.seen.expired.lock().is_empty()
        });
        assert_eq!(r.poller.held(), 0);
        r.finish();
        assert_eq!(*r.seen.expired.lock(), [3]);
        assert!(r.seen.resumed.lock().is_empty());
    }

    #[test]
    fn test_a_poller_that_ended_gives_back_a_connection_to_hold() {
        let mut r = Running::start(poller(), true);
        r.finish();

        let back = r.poller.hold(Waiting::new(5), None, Instant::now());
        assert_eq!(back.err().map(|c| c.id), Some(5));
        assert_eq!(r.poller.held(), 0);
    }
}

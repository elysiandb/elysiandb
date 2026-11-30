use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

use elysiandb::httpd::{PathView, RequestCtx, Server};
use elysiandb::metrics::path::{HTTP_PATH, PATH_STAGES};
use elysiandb::metrics::{self, PathTimes};
use elysiandb::sync::{Condvar, Mutex};

use super::support::{TestServer, elysian_config};

const WAIT_LIMIT: Duration = Duration::from_secs(10);
const SLOT_WAIT: Duration = Duration::from_millis(5);
const IDLE_GAP: Duration = Duration::from_millis(100);
const QUEUE_TIMEOUT: Duration = Duration::from_millis(50);
const LARGE_BODY: usize = 32 << 20;

type Collected = Arc<Mutex<Vec<PathTimes>>>;

#[derive(Default)]
struct Gate {
    open: Mutex<bool>,
    cv: Condvar,
}

impl Gate {
    fn wait(&self) {
        let mut open = self.open.lock();
        while !*open {
            open = self.cv.wait(open);
        }
    }

    fn open(&self) {
        *self.open.lock() = true;
        self.cv.notify_all();
    }
}

fn wait_until(what: &str, mut ok: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT_LIMIT;
    while !ok() {
        if Instant::now() >= deadline {
            panic!("timed out waiting for {what}");
        }
        std::thread::yield_now();
    }
}

fn collected(c: &Collected, n: usize) -> Vec<PathTimes> {
    wait_until(&format!("{n} observed requests"), || c.lock().len() >= n);
    c.lock().clone()
}

fn handler(gate: Arc<Gate>) -> impl Fn(&mut RequestCtx) + Send + Sync + 'static {
    move |ctx: &mut RequestCtx| {
        let path = ctx.path().to_vec();
        if path == b"/slot" {
            metrics::slot_wait_add(SLOT_WAIT);
        }
        if path == b"/block" {
            gate.wait();
        }
        if path == b"/large" {
            ctx.set_body(vec![b'x'; LARGE_BODY]);
            return;
        }
        if path == b"/hijack" {
            let gate = gate.clone();
            ctx.hijack_set_no_response(true);
            ctx.hijack(move |_, _| gate.wait());
            return;
        }
        ctx.set_body_string("ok");
    }
}

fn server(workers: usize, queue_timeout: Duration) -> (TestServer, Collected, Arc<Gate>) {
    let gate = Arc::new(Gate::default());
    let seen: Collected = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    let mut cfg = elysian_config(handler(gate.clone()));
    cfg.workers = workers;
    cfg.queue_timeout = queue_timeout;
    cfg.observe_path = Some(Arc::new(move |t: &PathTimes| sink.lock().push(*t)));
    (TestServer::start(cfg), seen, gate)
}

fn get(path: &str) -> Vec<u8> {
    format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").into_bytes()
}

fn read_responses(conn: &mut TcpStream, n: usize) -> String {
    let _ = conn.set_read_timeout(Some(WAIT_LIMIT));
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let text = String::from_utf8_lossy(&out).into_owned();
        if text.matches("HTTP/1.1 ").count() >= n && (text.ends_with("ok") || text.ends_with('}')) {
            return text;
        }
        match conn.read(&mut buf) {
            Ok(0) => return text,
            Ok(k) => out.extend_from_slice(&buf[..k]),
            Err(e) => panic!("read: {e} after {text:?}"),
        }
    }
}

fn exchange(conn: &mut TcpStream, request: &[u8], n: usize) -> (String, Duration) {
    let sent = Instant::now();
    conn.write_all(request).expect("write");
    let text = read_responses(conn, n);
    (text, sent.elapsed())
}

fn total(t: &PathTimes) -> Duration {
    t.read + t.worker_wait + t.slot_wait + t.handler + t.write
}

fn view(s: &Server) -> PathView {
    s.path_view()
}

fn assert_states_add_up(s: &Server) {
    let v = view(s);
    assert_eq!(
        v.waiting + v.queued + v.serving + v.writing,
        i64::from(s.open_connections()),
        "{v:?}"
    );
}

#[test]
fn served_request_feeds_every_stage_of_the_global_path() {
    let before: Vec<u64> = HTTP_PATH.iter().map(|h| h.snapshot().total()).collect();
    let mut ts = TestServer::start(elysian_config(|ctx: &mut RequestCtx| {
        ctx.set_body_string("ok");
    }));
    let mut conn = ts.connect();
    let (text, _) = exchange(&mut conn, &get("/"), 1);
    assert!(text.starts_with("HTTP/1.1 200 OK"), "{text}");
    for stage in 0..PATH_STAGES {
        wait_until(&format!("stage {stage}"), || {
            HTTP_PATH[stage].snapshot().total() > before[stage]
        });
    }
    drop(conn);
    ts.stop();
}

#[test]
fn stages_cover_each_request_from_its_first_byte_to_its_last_written_byte() {
    let (mut ts, seen, _gate) = server(0, Duration::ZERO);
    let mut conn = ts.connect();

    let (text, rtt) = exchange(&mut conn, &get("/slot"), 1);
    assert!(text.starts_with("HTTP/1.1 200 OK"), "{text}");
    let first = collected(&seen, 1)[0];
    assert_eq!(first.slot_wait, SLOT_WAIT);
    assert!(
        total(&first) - SLOT_WAIT <= rtt,
        "{first:?} longer than {rtt:?}"
    );

    let idle_from = Instant::now();
    while idle_from.elapsed() < IDLE_GAP {
        std::thread::yield_now();
    }

    let (text, rtt) = exchange(&mut conn, &get("/plain"), 1);
    assert!(text.starts_with("HTTP/1.1 200 OK"), "{text}");
    let second = collected(&seen, 2)[1];
    assert_eq!(second.slot_wait, Duration::ZERO);
    assert!(
        total(&second) <= rtt,
        "the keep-alive idle time must not count: {second:?} longer than {rtt:?}"
    );

    let mut both = get("/plain");
    both.extend_from_slice(&get("/plain"));
    let (text, rtt) = exchange(&mut conn, &both, 2);
    assert_eq!(text.matches("HTTP/1.1 200 OK").count(), 2, "{text}");
    let all = collected(&seen, 4);
    let (third, fourth) = (all[2], all[3]);
    assert_eq!(
        fourth.worker_wait,
        Duration::ZERO,
        "a pipelined request is served by the same worker"
    );
    assert!(total(&third) <= rtt, "{third:?} longer than {rtt:?}");
    assert!(total(&fourth) <= rtt, "{fourth:?} longer than {rtt:?}");

    drop(conn);
    ts.stop();
}

#[test]
fn refused_request_is_timed_without_handler_or_slot() {
    let (mut ts, seen, gate) = server(1, QUEUE_TIMEOUT);
    let mut blocked = ts.connect();
    blocked.write_all(&get("/block")).expect("write");
    wait_until("the blocked request", || view(&ts.server).serving == 1);

    let mut refused = ts.connect();
    let (text, _) = exchange(&mut refused, &get("/plain"), 1);
    assert!(text.starts_with("HTTP/1.1 503"), "{text}");
    let refusal = collected(&seen, 1)[0];
    assert_eq!(refusal.handler, Duration::ZERO);
    assert_eq!(refusal.slot_wait, Duration::ZERO);
    assert!(
        refusal.worker_wait >= QUEUE_TIMEOUT,
        "the refusal comes after the queue timeout: {refusal:?}"
    );

    gate.open();
    let text = read_responses(&mut blocked, 1);
    assert!(text.starts_with("HTTP/1.1 200 OK"), "{text}");
    let served = collected(&seen, 2)[1];
    assert!(served.handler > Duration::ZERO, "{served:?}");

    drop(blocked);
    drop(refused);
    ts.stop();
}

#[test]
fn connection_states_and_pool_view_follow_the_connections() {
    let (mut ts, seen, gate) = server(1, Duration::ZERO);
    let start = view(&ts.server);
    assert_eq!(
        (start.waiting, start.queued, start.serving, start.writing),
        (0, 0, 0, 0)
    );

    let mut a = ts.connect();
    a.write_all(&get("/block")).expect("write");
    wait_until("a request being served", || {
        let v = view(&ts.server);
        v.serving == 1 && v.pool.busy >= 1
    });
    assert_states_add_up(&ts.server);

    let mut b = ts.connect();
    b.write_all(&get("/plain")).expect("write");
    wait_until("a queued request", || {
        let v = view(&ts.server);
        v.queued == 1 && v.pool.ordinary_queue == 1
    });
    assert_states_add_up(&ts.server);

    let c = ts.connect();
    wait_until("an idle connection", || view(&ts.server).waiting == 1);
    assert_states_add_up(&ts.server);
    assert!(view(&ts.server).accepted >= 3);
    assert_eq!(view(&ts.server).pool.reserved_queue, 0);

    gate.open();
    let text = read_responses(&mut a, 1);
    assert!(text.starts_with("HTTP/1.1 200 OK"), "{text}");
    let text = read_responses(&mut b, 1);
    assert!(text.starts_with("HTTP/1.1 200 OK"), "{text}");
    collected(&seen, 2);
    wait_until("three idle connections", || {
        let v = view(&ts.server);
        v.waiting == 3 && v.queued == 0 && v.serving == 0
    });
    assert_states_add_up(&ts.server);

    drop(a);
    drop(b);
    drop(c);
    wait_until("every connection state back to zero", || {
        let v = view(&ts.server);
        (v.waiting, v.queued, v.serving, v.writing) == (0, 0, 0, 0)
    });
    assert_eq!(ts.server.open_connections(), 0);
    ts.stop();
}

#[test]
fn hijacked_connection_leaves_the_connection_states() {
    let (mut ts, _seen, gate) = server(0, Duration::ZERO);
    let mut held = ts.connect();
    held.write_all(&get("/hijack")).expect("write");
    let idle = ts.connect();
    wait_until("the hijacked connection out of the states", || {
        let v = view(&ts.server);
        v.waiting == 1 && v.serving == 0 && ts.server.open_connections() == 1
    });
    assert_states_add_up(&ts.server);

    gate.open();
    drop(held);
    drop(idle);
    wait_until("every connection state back to zero", || {
        let v = view(&ts.server);
        (v.waiting, v.queued, v.serving, v.writing) == (0, 0, 0, 0)
    });
    assert_states_add_up(&ts.server);
    ts.stop();
}

#[test]
fn deferred_write_is_timed_until_the_poller_sends_the_last_byte() {
    let (mut ts, seen, _gate) = server(0, Duration::ZERO);
    let mut conn = ts.connect();
    let sent = Instant::now();
    conn.write_all(&get("/large")).expect("write");
    wait_until("an answer left to the poller", || {
        let v = view(&ts.server);
        v.writing == 1 && v.serving == 0
    });
    assert_states_add_up(&ts.server);
    assert!(seen.lock().is_empty(), "the write is not over yet");

    let _ = conn.set_read_timeout(Some(WAIT_LIMIT));
    let mut got = 0usize;
    let mut head = Vec::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut body_from = None;
    loop {
        let n = conn.read(&mut buf).expect("read");
        assert!(n > 0, "closed after {got} bytes");
        got += n;
        if body_from.is_none() {
            head.extend_from_slice(&buf[..n]);
            body_from = head
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .map(|p| p + 4);
        }
        if body_from.is_some_and(|b| got >= b + LARGE_BODY) {
            break;
        }
    }
    let rtt = sent.elapsed();

    let times = collected(&seen, 1)[0];
    assert!(times.write > Duration::ZERO, "{times:?}");
    assert!(total(&times) <= rtt, "{times:?} longer than {rtt:?}");
    wait_until("the connection back to waiting", || {
        let v = view(&ts.server);
        v.writing == 0 && v.waiting == 1
    });
    assert_states_add_up(&ts.server);

    drop(conn);
    ts.stop();
}

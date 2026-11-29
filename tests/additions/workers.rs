use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use elysiandb::boot;
use elysiandb::httpd::{
    RESERVE_WORKERS, RESERVED_QUEUE, RequestCtx, RequestHeader, Server, ServerConfig, bind_tcp4,
    handler, worker_limit,
};

use crate::boot::{ping, quiet_log, start_tcp, threads};
use crate::tempdir::TempDir;

const PARTIAL_CLIENTS: usize = 30;
const HTTP_CLIENTS: usize = 40;
const TCP_CLIENTS: usize = 200;
const SPARE_THREADS: usize = 8;

struct Running {
    server: Server,
    addr: SocketAddr,
    thread: Option<JoinHandle<std::io::Result<()>>>,
}

impl Running {
    fn start(cfg: ServerConfig) -> Running {
        let ln = bind_tcp4("127.0.0.1:0").expect("bind");
        let addr = ln.local_addr().expect("local addr");
        let server = Server::new(cfg);
        let s = server.clone();
        let thread = std::thread::spawn(move || s.serve(ln));
        Running {
            server,
            addr,
            thread: Some(thread),
        }
    }

    fn connect(&self) -> TcpStream {
        let conn = TcpStream::connect(self.addr).expect("connect");
        conn.set_read_timeout(Some(Duration::from_secs(10)))
            .expect("read timeout");
        conn
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.server.shutdown_with_timeout(Duration::from_secs(5));
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct Reply {
    status: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn read_reply(conn: &mut TcpStream) -> Reply {
    let mut raw = Vec::new();
    let mut b = [0u8; 1];
    while !raw.ends_with(b"\r\n\r\n") {
        let n = conn.read(&mut b).expect("read the response head");
        assert_eq!(n, 1, "the connection ended inside the response head");
        raw.push(b[0]);
    }
    let head = String::from_utf8(raw).expect("response head");
    let mut lines = head.split("\r\n").filter(|l| !l.is_empty());
    let status = lines.next().expect("status line").to_string();
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(": "))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let length: usize = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("Content-Length"))
        .and_then(|(_, v)| v.parse().ok())
        .expect("Content-Length");
    let mut body = vec![0u8; length];
    conn.read_exact(&mut body).expect("read the response body");
    Reply {
        status,
        headers,
        body,
    }
}

fn closed_by_server(conn: &mut TcpStream) -> bool {
    let mut b = [0u8; 1];
    matches!(conn.read(&mut b), Ok(0))
}

fn wait_for(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

struct Gate {
    open: AtomicBool,
    entered: AtomicUsize,
}

impl Gate {
    fn new() -> Arc<Gate> {
        Arc::new(Gate {
            open: AtomicBool::new(false),
            entered: AtomicUsize::new(0),
        })
    }

    fn pass(&self) {
        self.entered.fetch_add(1, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(20);
        while !self.open.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

fn health_only(h: &RequestHeader) -> bool {
    h.request_uri() == b"/health"
}

#[test]
fn test_requests_on_many_connections_are_served() {
    let _serial = crate::serial();
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    let mut cfg = ServerConfig::new(handler(move |ctx: &mut RequestCtx| {
        c.fetch_add(1, Ordering::SeqCst);
        let body = ctx.request.body().to_vec();
        ctx.set_body(body);
    }));
    cfg.workers = 2;
    cfg.read_timeout = Duration::from_secs(20);
    let s = Running::start(cfg);

    let mut bodies = Vec::new();
    let mut heads = Vec::new();
    for _ in 0..PARTIAL_CLIENTS {
        let mut conn = s.connect();
        conn.write_all(b"POST /a HTTP/1.1\r\nHost: h\r\nContent-Length: 10\r\n\r\nabc")
            .expect("partial body");
        bodies.push(conn);
        let mut conn = s.connect();
        conn.write_all(b"POST /b HTTP/1.1\r\nHost: h\r\nContent-Le")
            .expect("partial head");
        heads.push(conn);
    }
    std::thread::sleep(Duration::from_millis(200));

    let start = Instant::now();
    let mut conn = s.connect();
    conn.write_all(b"POST /c HTTP/1.1\r\nHost: h\r\nContent-Length: 4\r\n\r\nwxyz")
        .expect("complete request");
    let reply = read_reply(&mut conn);
    assert_eq!(reply.status, "HTTP/1.1 200 OK");
    assert_eq!(reply.body, b"wxyz");
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "a complete request waited {:?} behind partial ones",
        start.elapsed()
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let mut conn = bodies.pop().expect("a partial body");
    conn.write_all(b"defghij").expect("rest of the body");
    let reply = read_reply(&mut conn);
    assert_eq!(reply.status, "HTTP/1.1 200 OK");
    assert_eq!(reply.body, b"abcdefghij");

    let mut conn = heads.pop().expect("a partial head");
    conn.write_all(b"ngth: 2\r\n\r\nok")
        .expect("rest of the head");
    let reply = read_reply(&mut conn);
    assert_eq!(reply.status, "HTTP/1.1 200 OK");
    assert_eq!(reply.body, b"ok");
    assert_eq!(calls.load(Ordering::SeqCst), 3);
}

#[test]
fn test_server_busy_answer_follows_the_documented_form() {
    let _serial = crate::serial();
    let gate = Gate::new();
    let writes = Arc::new(AtomicUsize::new(0));
    let (g, w) = (gate.clone(), writes.clone());
    let mut cfg = ServerConfig::new(handler(move |ctx: &mut RequestCtx| {
        if ctx.path() == b"/hold" {
            g.pass();
        } else {
            w.fetch_add(1, Ordering::SeqCst);
        }
        ctx.set_body_string("done");
    }));
    cfg.name = "ElysianDB".to_string();
    cfg.workers = 1;
    cfg.queue_timeout = Duration::from_millis(200);
    let s = Running::start(cfg);

    let mut held = s.connect();
    held.write_all(b"GET /hold HTTP/1.1\r\nHost: h\r\n\r\n")
        .expect("held request");
    wait_for("the held request did not start", || {
        gate.entered.load(Ordering::SeqCst) == 1
    });

    let start = Instant::now();
    let mut waiting = s.connect();
    waiting
        .write_all(b"PUT /write HTTP/1.1\r\nHost: h\r\nContent-Length: 1\r\n\r\nx")
        .expect("waiting request");
    let reply = read_reply(&mut waiting);
    let waited = start.elapsed();
    assert_eq!(reply.status, "HTTP/1.1 503 Service Unavailable");
    assert_eq!(reply.header("Content-Type"), Some("application/json"));
    assert_eq!(reply.header("Retry-After"), Some("1"));
    assert_eq!(reply.header("Connection"), Some("close"));
    assert_eq!(reply.header("Server"), Some("ElysianDB"));
    assert_eq!(reply.body, br#"{"error":"server busy"}"#);
    assert!(closed_by_server(&mut waiting));
    assert!(
        waited >= Duration::from_millis(150) && waited < Duration::from_secs(3),
        "the refusal came after {waited:?}"
    );

    gate.open.store(true, Ordering::SeqCst);
    let reply = read_reply(&mut held);
    assert_eq!(reply.status, "HTTP/1.1 200 OK");
    held.write_all(b"GET /hold HTTP/1.1\r\nHost: h\r\n\r\n")
        .expect("second request");
    assert_eq!(read_reply(&mut held).body, b"done");
    assert_eq!(writes.load(Ordering::SeqCst), 0);
}

#[test]
fn test_health_and_metrics_have_workers_of_their_own() {
    let _serial = crate::serial();
    let gate = Gate::new();
    let g = gate.clone();
    let mut cfg = ServerConfig::new(handler(move |ctx: &mut RequestCtx| {
        if ctx.path() == b"/hold" {
            g.pass();
        }
        let path = ctx.path().to_vec();
        ctx.set_body(path);
    }));
    cfg.workers = 1;
    cfg.reserved = Some(health_only);
    let s = Running::start(cfg);

    let mut held = s.connect();
    held.write_all(b"GET /hold HTTP/1.1\r\nHost: h\r\n\r\n")
        .expect("held request");
    wait_for("the held request did not start", || {
        gate.entered.load(Ordering::SeqCst) == 1
    });
    let mut queued = s.connect();
    queued
        .write_all(b"GET /queued HTTP/1.1\r\nHost: h\r\n\r\n")
        .expect("queued request");

    let start = Instant::now();
    let mut health = s.connect();
    for _ in 0..3 {
        health
            .write_all(b"GET /health HTTP/1.1\r\nHost: h\r\n\r\n")
            .expect("health request");
        let reply = read_reply(&mut health);
        assert_eq!(reply.status, "HTTP/1.1 200 OK");
        assert_eq!(reply.body, b"/health");
    }
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "the reserved route waited {:?}",
        start.elapsed()
    );
    assert_eq!(gate.entered.load(Ordering::SeqCst), 1);

    gate.open.store(true, Ordering::SeqCst);
    assert_eq!(read_reply(&mut held).body, b"/hold");
    assert_eq!(read_reply(&mut queued).body, b"/queued");
}

#[test]
fn test_http_worker_pool_has_its_configured_size() {
    let _serial = crate::serial();
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let (a, p) = (active.clone(), peak.clone());
    let mut cfg = ServerConfig::new(handler(move |ctx: &mut RequestCtx| {
        let now = a.fetch_add(1, Ordering::SeqCst) + 1;
        p.fetch_max(now, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(20));
        a.fetch_sub(1, Ordering::SeqCst);
        ctx.set_body_string("ok");
    }));
    cfg.workers = 3;
    let s = Running::start(cfg);
    assert_eq!(s.server.worker_threads(), 3 + RESERVE_WORKERS);

    let mut conns: Vec<TcpStream> = (0..HTTP_CLIENTS).map(|_| s.connect()).collect();
    for conn in &mut conns {
        conn.write_all(b"GET / HTTP/1.1\r\nHost: h\r\n\r\n")
            .expect("request");
    }
    for conn in &mut conns {
        assert_eq!(read_reply(conn).body, b"ok");
    }

    let peak = peak.load(Ordering::SeqCst);
    assert!((1..=3).contains(&peak), "{peak} handlers ran at once");
    assert_eq!(s.server.worker_threads(), 3 + RESERVE_WORKERS);
}

#[test]
fn test_tcp_worker_pool_has_its_configured_size() {
    let _serial = crate::serial();
    let _log = quiet_log();
    let dir = TempDir::new();
    let addr = start_tcp(dir.path(), Some("workers-token"));
    assert_eq!(boot::tcp_worker_threads(), worker_limit() + RESERVE_WORKERS);
    let threads_before = threads();

    let mut conns: Vec<TcpStream> = (0..TCP_CLIENTS)
        .map(|_| TcpStream::connect(addr).expect("connect"))
        .collect();
    for _ in 0..3 {
        for conn in &mut conns {
            conn.write_all(b"PING\n").expect("ping");
        }
        for conn in &mut conns {
            let mut answer = [0u8; 5];
            conn.read_exact(&mut answer).expect("pong");
            assert_eq!(&answer, b"PONG\n");
        }
    }
    let mut fresh = TcpStream::connect(addr).expect("connect");
    ping(&mut fresh);

    let busy = threads();
    assert!(
        busy <= threads_before + SPARE_THREADS,
        "{TCP_CLIENTS} connections run on {busy} threads, {threads_before} before"
    );
    assert_eq!(boot::tcp_worker_threads(), worker_limit() + RESERVE_WORKERS);
}

#[test]
fn test_sequential_requests_are_served_by_the_same_worker() {
    let _serial = crate::serial();
    let mut cfg = ServerConfig::new(handler(|ctx: &mut RequestCtx| {
        let id = format!("{:?}", std::thread::current().id());
        ctx.set_body_string(id);
    }));
    cfg.workers = 4;
    let s = Running::start(cfg);

    let mut conn = s.connect();
    let mut seen = std::collections::BTreeSet::new();
    for _ in 0..20 {
        conn.write_all(b"GET / HTTP/1.1\r\nHost: h\r\n\r\n")
            .expect("request");
        seen.insert(read_reply(&mut conn).body);
        std::thread::sleep(Duration::from_millis(5));
    }

    assert!(seen.len() <= 2, "{} workers served 20 requests", seen.len());
}

static WAITING_READ: AtomicUsize = AtomicUsize::new(0);

fn every_route_counting_waiting(h: &RequestHeader) -> bool {
    if h.request_uri() == b"/waiting" {
        WAITING_READ.fetch_add(1, Ordering::SeqCst);
    }
    true
}

#[test]
fn test_the_reserved_queue_holds_a_bounded_number_of_requests() {
    let _serial = crate::serial();
    let gate = Gate::new();
    let g = gate.clone();
    let mut cfg = ServerConfig::new(handler(move |ctx: &mut RequestCtx| {
        if ctx.path() == b"/hold" {
            g.pass();
        }
        let path = ctx.path().to_vec();
        ctx.set_body(path);
    }));
    cfg.workers = 1;
    let queue_timeout = Duration::from_millis(200);
    cfg.reserved = Some(every_route_counting_waiting);
    cfg.queue_timeout = queue_timeout;
    WAITING_READ.store(0, Ordering::SeqCst);
    let s = Running::start(cfg);

    let busy = 1 + RESERVE_WORKERS;
    let mut held: Vec<TcpStream> = (0..busy).map(|_| s.connect()).collect();
    wait_for("the held connections were not accepted", || {
        s.server.open_connections() == busy as i32
    });
    for conn in &mut held {
        conn.write_all(b"GET /hold HTTP/1.1\r\nHost: h\r\n\r\n")
            .expect("held request");
    }
    wait_for("the held requests did not start", || {
        gate.entered.load(Ordering::SeqCst) == busy
    });

    let mut waiting = Vec::new();
    for _ in 0..RESERVED_QUEUE + 1 {
        let mut conn = s.connect();
        conn.write_all(b"GET /waiting HTTP/1.1\r\nHost: h\r\n\r\n")
            .expect("waiting request");
        waiting.push(conn);
    }
    wait_for("the waiting requests were not read", || {
        WAITING_READ.load(Ordering::SeqCst) == RESERVED_QUEUE + 1
    });
    std::thread::sleep(queue_timeout * 3);
    gate.open.store(true, Ordering::SeqCst);

    for conn in &mut held {
        assert_eq!(read_reply(conn).body, b"/hold");
    }
    let mut served = 0;
    let mut refused = 0;
    for conn in &mut waiting {
        let reply = read_reply(conn);
        match reply.status.as_str() {
            "HTTP/1.1 200 OK" => {
                assert_eq!(reply.body, b"/waiting");
                served += 1;
            }
            "HTTP/1.1 503 Service Unavailable" => refused += 1,
            other => panic!("unexpected answer {other}"),
        }
    }
    assert_eq!(served, RESERVED_QUEUE, "{refused} refused");
    assert_eq!(refused, 1, "{served} served");
}

#[test]
fn test_a_task_that_panics_leaves_the_worker_serving() {
    let _serial = crate::serial();
    let _log = quiet_log();
    let mut cfg = ServerConfig::new(handler(|ctx: &mut RequestCtx| {
        if ctx.path() == b"/fail" {
            panic!("the task stops here");
        }
        ctx.set_body(b"ok");
    }));
    cfg.workers = 1;
    let s = Running::start(cfg);

    let mut failing = s.connect();
    failing
        .write_all(b"GET /fail HTTP/1.1\r\nHost: h\r\n\r\n")
        .expect("failing request");
    assert!(
        closed_by_server(&mut failing),
        "the failed connection stays open"
    );

    for _ in 0..3 {
        let mut conn = s.connect();
        conn.write_all(b"GET /ok HTTP/1.1\r\nHost: h\r\n\r\n")
            .expect("request");
        let reply = read_reply(&mut conn);
        assert_eq!(reply.status, "HTTP/1.1 200 OK");
        assert_eq!(reply.body, b"ok");
    }

    let started = Instant::now();
    assert!(
        s.server
            .shutdown_with_timeout(Duration::from_secs(5))
            .is_ok(),
        "the server does not stop after a failed task"
    );
    assert!(started.elapsed() < Duration::from_secs(5));
}

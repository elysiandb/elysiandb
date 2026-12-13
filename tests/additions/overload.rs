use std::collections::BTreeSet;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use elysiandb::api;
use elysiandb::boot;
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::httpd::{
    Handler, MSG_SERVER_BUSY, RequestCtx, RequestHeader, Server, ServerConfig, bind_tcp4, handler,
};
use elysiandb::log::{self, AttrValue, Entry, Level, Options, Query};
use elysiandb::metrics::counters::{C_HTTP, C_HTTP5XX, C_REQUESTS_ABANDONED, COUNTERS};
use elysiandb::sync::Mutex;
use elysiandb::transport::http::observe;

const QUEUE: usize = 64;
const FULL_WAIT: Duration = Duration::from_millis(100);
const SHED_LINE: &str = "http requests shed, worker queue overloaded";

static REFUSED: AtomicUsize = AtomicUsize::new(0);

fn count_refused() {
    REFUSED.fetch_add(1, Ordering::SeqCst);
}

fn refused() -> usize {
    REFUSED.load(Ordering::SeqCst)
}

#[derive(Default)]
struct Gates {
    open: Mutex<BTreeSet<String>>,
    served: Mutex<Vec<String>>,
}

impl Gates {
    fn pass(&self, uri: &str) {
        if !uri.contains("block") {
            return;
        }
        while !self.open.lock().contains(uri) {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn release(&self, uri: &str) {
        self.open.lock().insert(uri.to_string());
    }

    fn served(&self, uri: &str) -> bool {
        self.served.lock().iter().any(|u| u == uri)
    }
}

struct Running {
    server: Server,
    addr: SocketAddr,
    gates: Arc<Gates>,
    thread: Option<JoinHandle<io::Result<()>>>,
}

impl Running {
    fn start(tune: impl FnOnce(&mut ServerConfig)) -> Running {
        Running::wrapping(None, tune)
    }

    fn wrapping(inner: Option<Handler>, tune: impl FnOnce(&mut ServerConfig)) -> Running {
        let gates = Arc::new(Gates::default());
        let seen = gates.clone();
        let mut cfg = ServerConfig::new(handler(move |ctx: &mut RequestCtx| {
            let uri = String::from_utf8_lossy(ctx.request.header.request_uri()).into_owned();
            seen.served.lock().push(uri.clone());
            seen.pass(&uri);
            match &inner {
                Some(h) => h(ctx),
                None => ctx.set_body_string(uri),
            }
        }));
        cfg.workers = 1;
        cfg.queue_timeout = Duration::ZERO;
        cfg.read_timeout = Duration::from_secs(60);
        cfg.reserved = Some(is_health);
        cfg.refused = Some(count_refused);
        tune(&mut cfg);
        let ln = bind_tcp4("127.0.0.1:0").expect("bind");
        let addr = ln.local_addr().expect("local addr");
        let server = Server::new(cfg);
        let s = server.clone();
        let thread = std::thread::spawn(move || s.serve(ln));
        Running {
            server,
            addr,
            gates,
            thread: Some(thread),
        }
    }

    fn connect(&self) -> TcpStream {
        let conn = TcpStream::connect(self.addr).expect("connect");
        conn.set_read_timeout(Some(Duration::from_secs(20)))
            .expect("read timeout");
        conn
    }

    fn send(&self, path: &str) -> TcpStream {
        let mut conn = self.connect();
        conn.write_all(format!("GET {path} HTTP/1.1\r\nHost: h\r\n\r\n").as_bytes())
            .expect("send the request");
        conn
    }

    fn block(&self, path: &str) -> TcpStream {
        let conn = self.send(path);
        wait_for("the blocking request runs", || self.gates.served(path));
        conn
    }

    fn queued(&self) -> usize {
        self.server.path_view().pool.ordinary_queue
    }

    fn reserved_queued(&self) -> usize {
        self.server.path_view().pool.reserved_queue
    }

    fn wait_queued(&self, n: usize) {
        wait_for(&format!("{n} requests wait for a worker"), || {
            self.queued() == n
        });
    }

    fn fill_now(&self) -> Vec<TcpStream> {
        let conns = (0..QUEUE)
            .map(|i| self.send(&format!("/q?n={i}")))
            .collect();
        self.wait_queued(QUEUE);
        conns
    }

    fn fill(&self) -> Vec<TcpStream> {
        let conns = self.fill_now();
        std::thread::sleep(FULL_WAIT + Duration::from_millis(10));
        conns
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

fn is_health(h: &RequestHeader) -> bool {
    h.request_uri().starts_with(b"/health")
}

fn wait_for(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

struct Reply {
    head: String,
    body: String,
}

impl Reply {
    fn status(&self) -> &str {
        self.head.lines().next().unwrap_or_default()
    }

    fn without_date(&self) -> String {
        let head: Vec<&str> = self
            .head
            .lines()
            .filter(|l| !l.starts_with("Date: "))
            .collect();
        format!("{}\n{}", head.join("\n"), self.body)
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
    let length: usize = head
        .lines()
        .filter_map(|l| l.split_once(": "))
        .find(|(k, _)| k.eq_ignore_ascii_case("Content-Length"))
        .and_then(|(_, v)| v.parse().ok())
        .expect("Content-Length");
    let mut body = vec![0u8; length];
    conn.read_exact(&mut body).expect("read the response body");
    Reply {
        head,
        body: String::from_utf8(body).expect("utf-8 body"),
    }
}

fn served_ok(conn: &mut TcpStream, body: &str) {
    let reply = read_reply(conn);
    assert_eq!(reply.status(), "HTTP/1.1 200 OK");
    assert_eq!(reply.body, body);
}

fn busy(conn: &mut TcpStream) -> Reply {
    let reply = read_reply(conn);
    assert_eq!(reply.status(), "HTTP/1.1 503 Service Unavailable");
    assert_eq!(reply.body, MSG_SERVER_BUSY);
    assert!(reply.head.contains("Retry-After: 1\r\n"), "{}", reply.head);
    assert!(
        reply.head.contains("Connection: close\r\n"),
        "{}",
        reply.head
    );
    closed(conn);
    reply
}

fn closed(conn: &mut TcpStream) {
    let mut rest = Vec::new();
    conn.read_to_end(&mut rest)
        .expect("the connection is closed");
    assert!(rest.is_empty(), "{}", String::from_utf8_lossy(&rest));
}

fn finish(conns: &mut [TcpStream]) {
    for (i, conn) in conns.iter_mut().enumerate() {
        served_ok(conn, &format!("/q?n={i}"));
    }
}

#[derive(Clone, Default)]
struct Captured(Arc<StdMutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self.0.lock() {
            Ok(mut v) => v.extend_from_slice(buf),
            Err(p) => p.into_inner().extend_from_slice(buf),
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Captured {
    fn count(&self, line: &str) -> usize {
        let text = match self.0.lock() {
            Ok(v) => String::from_utf8_lossy(&v).into_owned(),
            Err(p) => String::from_utf8_lossy(&p.into_inner()).into_owned(),
        };
        text.matches(line).count()
    }
}

struct RestoreLog;

impl Drop for RestoreLog {
    fn drop(&mut self) {
        log::set_output(None, false);
        let _ = log::configure(&Options::default());
    }
}

fn capture_log() -> (Captured, RestoreLog) {
    let captured = Captured::default();
    let _ = log::configure(&Options::default());
    log::set_output(Some(Box::new(captured.clone())), false);
    (captured, RestoreLog)
}

fn shed_on_arrival() -> Reply {
    let s = Running::start(|_| {});
    let _block = s.block("/block");
    let mut waiting = s.fill();
    let reply = busy(&mut s.send("/late"));
    s.gates.release("/block");
    finish(&mut waiting);
    reply
}

fn refused_after_waiting() -> Reply {
    let s = Running::start(|cfg| cfg.queue_timeout = Duration::from_millis(200));
    let _block = s.block("/block");
    let mut late = s.send("/late");
    let reply = busy(&mut late);
    s.gates.release("/block");
    reply
}

#[test]
fn test_a_full_queue_answers_server_busy_at_once() {
    let _serial = crate::serial();
    let before = refused();
    let s = Running::start(|_| {});
    let _block = s.block("/block");
    let mut waiting = s.fill();

    busy(&mut s.send("/late"));
    assert_eq!(refused() - before, 1);
    assert_eq!(s.queued(), QUEUE);

    s.gates.release("/block");
    finish(&mut waiting);
    assert!(!s.gates.served("/late"));
    wait_for("no connection is left waiting for a worker", || {
        s.server.path_view().queued == 0
    });
}

#[test]
fn test_a_full_queue_that_waited_less_than_its_limit_serves_new_requests() {
    let _serial = crate::serial();
    for _ in 0..5 {
        let before = refused();
        let s = Running::start(|_| {});
        let _block = s.block("/block");
        let mut waiting = s.fill_now();
        let mut late = s.send("/late");
        wait_for("the late request waits or is refused", || {
            s.queued() == QUEUE + 1 || refused() != before
        });
        let shed = refused() != before;
        s.gates.release("/block");
        if shed {
            busy(&mut late);
            finish(&mut waiting);
            continue;
        }
        served_ok(&mut late, "/late");
        finish(&mut waiting);
        assert_eq!(refused() - before, 0);
        return;
    }
    panic!("the late request was refused every time");
}

#[test]
fn test_a_queue_that_stays_slow_answers_new_requests_at_once() {
    let _serial = crate::serial();
    let (captured, _restore) = capture_log();
    let before = refused();
    let s = Running::start(|cfg| cfg.queue_timeout = Duration::from_secs(60));
    let _block = s.block("/block");
    let mut first = s.send("/first");
    s.wait_queued(1);
    std::thread::sleep(Duration::from_millis(300));
    let mut second = s.send("/second");
    s.wait_queued(2);
    std::thread::sleep(Duration::from_millis(1100));

    busy(&mut s.send("/late"));
    assert_eq!(refused() - before, 1);
    assert_eq!(captured.count(SHED_LINE), 1);

    s.gates.release("/block");
    served_ok(&mut first, "/first");
    served_ok(&mut second, "/second");
}

#[test]
fn test_a_new_overload_soon_after_the_last_one_is_refused_at_once_without_a_new_log_line() {
    let _serial = crate::serial();
    let (captured, _restore) = capture_log();
    let s = Running::start(|cfg| cfg.queue_timeout = Duration::from_secs(60));
    let _block = s.block("/block");
    let mut first = s.send("/first");
    s.wait_queued(1);
    std::thread::sleep(Duration::from_millis(300));
    let mut second = s.send("/second");
    s.wait_queued(2);
    std::thread::sleep(Duration::from_millis(1100));
    busy(&mut s.send("/late"));
    s.gates.release("/block");
    served_ok(&mut first, "/first");
    served_ok(&mut second, "/second");

    let mut after = s.send("/after");
    served_ok(&mut after, "/after");

    let _again = s.block("/block-again");
    let mut third = s.send("/third");
    s.wait_queued(1);
    std::thread::sleep(Duration::from_millis(300));
    busy(&mut s.send("/late-again"));
    assert_eq!(captured.count(SHED_LINE), 1);

    s.gates.release("/block-again");
    served_ok(&mut third, "/third");
}

#[test]
fn test_a_request_that_waited_too_long_is_answered_server_busy_and_counted() {
    let _serial = crate::serial();
    let before = refused();
    refused_after_waiting();
    assert_eq!(refused() - before, 1);
}

#[test]
fn test_a_request_refused_on_arrival_gets_the_answer_of_one_refused_after_waiting() {
    let _serial = crate::serial();
    assert_eq!(
        shed_on_arrival().without_date(),
        refused_after_waiting().without_date()
    );
}

#[test]
fn test_no_request_is_refused_below_capacity() {
    let _serial = crate::serial();
    let before = refused();
    let s = Running::start(|cfg| {
        cfg.workers = 4;
        cfg.queue_timeout = Duration::from_secs(10);
    });
    for round in 0..20 {
        let mut conns: Vec<TcpStream> = (0..3)
            .map(|i| s.send(&format!("/q?r={round}&n={i}")))
            .collect();
        for (i, conn) in conns.iter_mut().enumerate() {
            served_ok(conn, &format!("/q?r={round}&n={i}"));
        }
    }
    assert_eq!(refused() - before, 0);
}

#[test]
fn test_health_requests_are_never_refused_even_past_their_own_queue() {
    let _serial = crate::serial();
    let s = Running::start(|_| {});
    let _block = s.block("/block");
    let mut reserve: Vec<TcpStream> = (0..2)
        .map(|i| s.block(&format!("/health/block?n={i}")))
        .collect();
    let mut waiting = s.fill();
    let mut health: Vec<TcpStream> = (0..QUEUE)
        .map(|i| s.send(&format!("/health?n={i}")))
        .collect();
    wait_for("the reserved queue is full", || {
        s.reserved_queued() == QUEUE
    });
    let mut over = s.send("/health?n=over");
    s.wait_queued(QUEUE + 1);

    busy(&mut s.send("/late"));

    s.gates.release("/block");
    for i in 0..2 {
        s.gates.release(&format!("/health/block?n={i}"));
    }
    for (i, conn) in reserve.iter_mut().enumerate() {
        served_ok(conn, &format!("/health/block?n={i}"));
    }
    for (i, conn) in health.iter_mut().enumerate() {
        served_ok(conn, &format!("/health?n={i}"));
    }
    served_ok(&mut over, "/health?n=over");
    finish(&mut waiting);
}

#[test]
fn test_a_request_whose_read_expired_is_never_refused_by_the_queue() {
    let _serial = crate::serial();
    let s = Running::start(|cfg| cfg.read_timeout = Duration::from_millis(300));
    let _block = s.block("/block");
    let mut waiting = s.fill();
    let mut partial = s.connect();
    partial
        .write_all(b"POST /partial HTTP/1.1\r\nHost: h\r\nContent-Length: 10\r\n\r\nabc")
        .expect("send part of the request");
    s.wait_queued(QUEUE + 1);

    s.gates.release("/block");
    finish(&mut waiting);
    let mut rest = Vec::new();
    let _ = partial.read_to_end(&mut rest);
    let rest = String::from_utf8_lossy(&rest);
    assert!(!rest.contains(MSG_SERVER_BUSY), "{rest}");
    assert!(!s.gates.served("/partial"));
}

#[test]
fn test_a_request_sent_behind_a_health_check_goes_through_the_queue_bounds() {
    let _serial = crate::serial();
    let s = Running::start(|_| {});
    let _block = s.block("/block");
    let mut waiting = s.fill();
    let mut conn = s.connect();
    conn.write_all(b"GET /health HTTP/1.1\r\nHost: h\r\n\r\nGET /next HTTP/1.1\r\nHost: h\r\n\r\n")
        .expect("send both requests");

    served_ok(&mut conn, "/health");
    busy(&mut conn);

    s.gates.release("/block");
    finish(&mut waiting);
    assert!(!s.gates.served("/next"));
}

#[test]
fn test_a_connection_refused_for_too_many_connections_is_counted() {
    let _serial = crate::serial();
    let before = refused();
    let s = Running::start(|cfg| cfg.concurrency = 1);
    let mut first = s.send("/first");
    served_ok(&mut first, "/first");

    let mut second = s.connect();
    let mut rest = Vec::new();
    second
        .read_to_end(&mut rest)
        .expect("the connection is answered and closed");
    let rest = String::from_utf8_lossy(&rest);
    assert!(rest.starts_with("HTTP/1.1 503 "), "{rest}");
    assert!(rest.ends_with("too many connections"), "{rest}");
    assert_eq!(refused() - before, 1);
}

#[test]
fn test_refused_requests_count_in_the_http_series() {
    let _serial = crate::serial();
    let http = COUNTERS[C_HTTP].load(Ordering::SeqCst);
    let failed = COUNTERS[C_HTTP5XX].load(Ordering::SeqCst);
    for _ in 0..1000 {
        elysiandb::metrics::request_refused();
    }
    assert!(COUNTERS[C_HTTP].load(Ordering::SeqCst) - http >= 1000);
    assert!(COUNTERS[C_HTTP5XX].load(Ordering::SeqCst) - failed >= 1000);
}

fn api_server() -> Running {
    let h = boot::new_http_handler(boot::new_router());
    Running::wrapping(Some(h), |_| {})
}

fn half_closed(s: &Running, request: &str) -> TcpStream {
    let mut conn = s.connect();
    conn.write_all(request.as_bytes())
        .expect("send the request");
    conn.shutdown(Shutdown::Write)
        .expect("close the sending side");
    s.wait_queued(1);
    std::thread::sleep(Duration::from_millis(50));
    conn
}

fn abandoned() -> u64 {
    COUNTERS[C_REQUESTS_ABANDONED].load(Ordering::SeqCst)
}

fn text(e: &Entry, key: &str) -> Option<String> {
    match e.attrs.get(key) {
        Some(AttrValue::Str(s)) => Some(String::from_utf8_lossy(s).into_owned()),
        _ => None,
    }
}

fn logged(message: &str, route: &str) -> Vec<Arc<Entry>> {
    log::logs(&Query {
        min_level: Level::DEBUG,
        ..Query::default()
    })
    .entries
    .into_iter()
    .filter(|e| e.message == message && text(e, "route").as_deref() == Some(route))
    .collect()
}

#[test]
fn test_a_list_whose_client_left_while_it_waited_for_a_worker_is_logged_with_status_499() {
    let _setup = crate::hook::setup_with(|cfg| {
        cfg.security.authentication.enabled = false;
        cfg.log.access_log = true;
    });
    let _restore = RestoreLog;
    let _ = log::configure(&Options::default());
    log::configure(&Options {
        level: "debug".to_string(),
        buffer_lines: 1000,
        ..Options::default()
    })
    .expect("configure the log");
    log::set_output(Some(Box::new(io::sink())), false);
    observe::reset_throttles();
    let mut list: Vec<Map> = (0..100)
        .map(|i| {
            Map::from([
                ("id".to_string(), Value::String(format!("b{i}"))),
                ("title".to_string(), Value::String(format!("title {i}"))),
            ])
        })
        .collect();
    api::write_list_of_entities(b"books", &mut list);
    let before = abandoned();
    let s = api_server();
    for gate in ["/block", "/block2"] {
        let _block = s.block(gate);
        let mut conn = half_closed(
            &s,
            "GET /api/books?fields=title HTTP/1.1\r\nHost: h\r\n\r\n",
        );
        s.gates.release(gate);
        let answer = read_all(&mut conn);
        assert!(answer.starts_with("HTTP/1.1 499 "), "{answer}");
    }
    wait_for("both requests are logged", || {
        logged("request", "/api/{entity}").len() == 2
    });

    let lines = logged("request", "/api/{entity}");
    assert_eq!(lines.len(), 2, "{lines:?}");
    let line = &lines[0];
    assert_eq!(line.level, "INFO", "{line:?}");
    assert_eq!(line.component, b"http".to_vec(), "{line:?}");
    assert_eq!(text(line, "method").as_deref(), Some("GET"), "{line:?}");
    assert_eq!(
        line.attrs.get("status"),
        Some(&AttrValue::Int(499)),
        "{line:?}"
    );
    let body = r#"{"error":"request abandoned by the client"}"#;
    assert_eq!(
        line.attrs.get("bytes"),
        Some(&AttrValue::Int(body.len() as i64)),
        "{line:?}"
    );
    let keys: Vec<&str> = line.attrs.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        [
            "bytes",
            "duration_ms",
            "method",
            "remote_addr",
            "request_id",
            "route",
            "status"
        ],
        "{line:?}"
    );
    let rejected = logged("request rejected", "/api/{entity}");
    assert_eq!(rejected.len(), 1, "{rejected:?}");
    let warn = &rejected[0];
    assert_eq!(warn.level, "WARN", "{warn:?}");
    assert_eq!(warn.component, b"http".to_vec(), "{warn:?}");
    assert_eq!(text(warn, "method").as_deref(), Some("GET"), "{warn:?}");
    assert_eq!(text(warn, "reason").as_deref(), Some("client gone"));
    assert_eq!(
        warn.attrs.get("status"),
        Some(&AttrValue::Int(499)),
        "{warn:?}"
    );
    let keys: Vec<&str> = warn.attrs.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        ["method", "reason", "request_id", "route", "status"],
        "{warn:?}"
    );
    assert!(abandoned() - before >= 2);
}

#[test]
fn test_a_write_whose_client_closed_its_sending_side_while_it_waited_is_applied() {
    let _setup = crate::hook::setup_with(|cfg| {
        cfg.security.authentication.enabled = false;
    });
    let s = api_server();
    let _block = s.block("/block");
    let body = r#"{"id":"w1","title":"kept"}"#;
    let mut conn = half_closed(
        &s,
        &format!(
            "POST /api/books HTTP/1.1\r\nHost: h\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ),
    );

    s.gates.release("/block");
    let reply = read_reply(&mut conn);
    assert!(reply.status().starts_with("HTTP/1.1 2"), "{}", reply.head);
    assert!(s.gates.served("/api/books"));
    let doc = api::read_entity_by_id(b"books", b"w1").expect("the write is applied");
    assert_eq!(
        doc.get("title").and_then(|v| v.as_str()),
        Some("kept"),
        "{doc:?}"
    );
}

#[test]
fn test_a_read_whose_client_left_is_served_when_cancel_on_disconnect_is_off() {
    let _setup = crate::hook::setup_with(|cfg| {
        cfg.security.authentication.enabled = false;
        cfg.api.query.cancel_on_disconnect = Some(false);
    });
    let s = api_server();
    let _block = s.block("/block");
    let mut conn = half_closed(&s, "GET /api/books HTTP/1.1\r\nHost: h\r\n\r\n");

    s.gates.release("/block");
    let reply = read_reply(&mut conn);
    assert_eq!(reply.status(), "HTTP/1.1 200 OK");
    assert!(s.gates.served("/api/books"));
}

#[test]
fn test_a_write_sent_behind_a_read_whose_client_left_is_applied() {
    let _setup = crate::hook::setup_with(|cfg| {
        cfg.security.authentication.enabled = false;
    });
    let s = api_server();
    let _block = s.block("/block");
    let body = r#"{"id":"w2","title":"behind"}"#;
    let mut conn = half_closed(
        &s,
        &format!(
            "GET /api/books HTTP/1.1\r\nHost: h\r\n\r\nPOST /api/books HTTP/1.1\r\nHost: h\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ),
    );

    s.gates.release("/block");
    let mut rest = Vec::new();
    let _ = conn.read_to_end(&mut rest);
    wait_for("the write is applied", || {
        api::read_entity_by_id(b"books", b"w2").is_some()
    });
}

#[test]
fn test_a_malformed_read_whose_client_left_is_answered() {
    let _setup = crate::hook::setup_with(|cfg| {
        cfg.security.authentication.enabled = false;
    });
    let s = api_server();
    let valid = "GET /api/books HTTP/1.1\r\nHost: h\r\n\r\n";
    let malformed = "GET /api/books HTTP/1.1\r\nHost hh\r\n\r\n";
    assert_eq!(valid.len(), malformed.len());
    let mut conn = s.connect();
    conn.write_all(valid.as_bytes())
        .expect("send the first request");
    let first = read_reply(&mut conn);
    assert_eq!(first.status(), "HTTP/1.1 200 OK");

    let _block = s.block("/block");
    conn.write_all(malformed.as_bytes())
        .expect("send the malformed request");
    conn.shutdown(Shutdown::Write)
        .expect("close the sending side");
    s.wait_queued(1);
    std::thread::sleep(Duration::from_millis(50));

    s.gates.release("/block");
    let answer = read_all(&mut conn);
    assert!(answer.starts_with("HTTP/1.1 400 "), "{answer}");
}

fn read_all(conn: &mut TcpStream) -> String {
    let mut out = Vec::new();
    let _ = conn.read_to_end(&mut out);
    String::from_utf8_lossy(&out).into_owned()
}

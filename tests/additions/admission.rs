use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use elysiandb::api;
use elysiandb::boot;
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::hook::{self, Hook};
use elysiandb::httpd::{Admission, Request, RequestCtx, Server, ServerConfig, bind_tcp4, handler};
use elysiandb::metrics::PathTimes;
use elysiandb::sync::Mutex;
use elysiandb::transport::http::api::admission_route;

const WORKERS: usize = 4;
const ADMISSION_QUEUE: usize = 64;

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

    fn queued(&self) -> i64 {
        self.server.path_view().queued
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
    body: Vec<u8>,
}

impl Reply {
    fn body(&self) -> &str {
        std::str::from_utf8(&self.body).expect("utf-8 body")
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
    Reply { status, body }
}

fn wait_for(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

struct Heavy {
    allowed: AtomicUsize,
    entered: AtomicUsize,
    refused: AtomicUsize,
    inside: AtomicUsize,
    most: AtomicUsize,
    order: Mutex<Vec<String>>,
    times: Mutex<Vec<PathTimes>>,
}

impl Heavy {
    fn new() -> Arc<Heavy> {
        Arc::new(Heavy {
            allowed: AtomicUsize::new(0),
            entered: AtomicUsize::new(0),
            refused: AtomicUsize::new(0),
            inside: AtomicUsize::new(0),
            most: AtomicUsize::new(0),
            order: Mutex::new(Vec::new()),
            times: Mutex::new(Vec::new()),
        })
    }

    fn serve(&self, name: String) {
        let ticket = self.entered.fetch_add(1, Ordering::SeqCst);
        let inside = self.inside.fetch_add(1, Ordering::SeqCst) + 1;
        self.most.fetch_max(inside, Ordering::SeqCst);
        self.order.lock().push(name);
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.allowed.load(Ordering::SeqCst) <= ticket && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        self.inside.fetch_sub(1, Ordering::SeqCst);
    }

    fn release_one(&self) {
        self.allowed.fetch_add(1, Ordering::SeqCst);
    }

    fn release_all(&self) {
        self.allowed.store(usize::MAX / 2, Ordering::SeqCst);
    }

    fn entered(&self) -> usize {
        self.entered.load(Ordering::SeqCst)
    }

    fn refused(&self) -> usize {
        self.refused.load(Ordering::SeqCst)
    }
}

struct Released(Arc<Heavy>);

impl Drop for Released {
    fn drop(&mut self) {
        self.0.release_all();
    }
}

fn slow_requests(raw: &[u8]) -> bool {
    raw.starts_with(b"GET /slow") || raw.starts_with(b"POST /slow") || admission_route(raw)
}

fn one_permit() -> usize {
    1
}

fn two_permits() -> usize {
    2
}

fn server(heavy: &Arc<Heavy>, permits: fn() -> usize, queue_timeout: Duration) -> Running {
    start(heavy, permits, queue_timeout, |_| {})
}

fn start(
    heavy: &Arc<Heavy>,
    permits: fn() -> usize,
    queue_timeout: Duration,
    tune: impl FnOnce(&mut ServerConfig),
) -> Running {
    let h = heavy.clone();
    let mut cfg = ServerConfig::new(handler(move |ctx: &mut RequestCtx| {
        if ctx.admission_refused() {
            h.refused.fetch_add(1, Ordering::SeqCst);
            ctx.set_status_code(503);
            ctx.set_body_string("refused");
            return;
        }
        let uri = String::from_utf8_lossy(ctx.request.header.request_uri()).into_owned();
        if uri.starts_with("/slow") || uri.starts_with("/api/query") {
            h.serve(uri.clone());
        }
        ctx.set_body_string(&uri);
    }));
    cfg.workers = WORKERS;
    cfg.queue_timeout = queue_timeout;
    cfg.read_timeout = Duration::from_secs(30);
    cfg.admission = Some(Admission {
        classify: slow_requests,
        permits,
    });
    let times = heavy.clone();
    cfg.observe_path = Some(Arc::new(move |t: &PathTimes| times.times.lock().push(*t)));
    tune(&mut cfg);
    Running::start(cfg)
}

#[test]
fn test_light_requests_are_served_while_heavy_ones_wait_for_admission() {
    let _serial = crate::serial();
    let heavy = Heavy::new();
    let _released = Released(heavy.clone());
    let s = server(&heavy, two_permits, Duration::from_secs(60));

    let mut slow: Vec<TcpStream> = Vec::new();
    for i in 0..2 {
        slow.push(s.send(&format!("/slow?n={i}")));
        wait_for("a heavy request is admitted", || heavy.entered() == i + 1);
    }
    for i in 2_i64..6 {
        slow.push(s.send(&format!("/slow?n={i}")));
        let queued = i - 1;
        wait_for("a heavy request waits for admission", || {
            s.queued() == queued
        });
    }
    assert_eq!(heavy.entered(), 2);

    for _ in 0..3 {
        let mut conn = s.send("/fast");
        let reply = read_reply(&mut conn);
        assert_eq!(reply.status, "HTTP/1.1 200 OK");
        assert_eq!(reply.body(), "/fast");
    }
    assert_eq!(heavy.entered(), 2);

    heavy.release_all();
    for (i, conn) in slow.iter_mut().enumerate() {
        let reply = read_reply(conn);
        assert_eq!(reply.status, "HTTP/1.1 200 OK");
        assert_eq!(reply.body(), format!("/slow?n={i}"));
    }
    assert_eq!(heavy.entered(), 6);
    assert_eq!(heavy.most.load(Ordering::SeqCst), 2);
}

#[test]
fn test_deferred_requests_are_admitted_in_arrival_order() {
    let _serial = crate::serial();
    let heavy = Heavy::new();
    let _released = Released(heavy.clone());
    let s = server(&heavy, one_permit, Duration::from_secs(60));

    let mut slow = vec![s.send("/slow?n=0")];
    wait_for("the first heavy request is admitted", || {
        heavy.entered() == 1
    });
    for i in 1..5 {
        slow.push(s.send(&format!("/slow?n={i}")));
        let queued = i64::from(i);
        wait_for("a heavy request waits for admission", || {
            s.queued() == queued
        });
    }

    for i in 1..5 {
        heavy.release_one();
        wait_for("the next heavy request is admitted", || {
            heavy.entered() == i + 1
        });
    }
    heavy.release_all();
    for conn in &mut slow {
        assert_eq!(read_reply(conn).status, "HTTP/1.1 200 OK");
    }

    let order = heavy.order.lock().clone();
    let expected: Vec<String> = (0..5).map(|i| format!("/slow?n={i}")).collect();
    assert_eq!(order, expected);
    assert_eq!(heavy.most.load(Ordering::SeqCst), 1);
}

#[test]
fn test_a_pipelined_heavy_request_is_admitted_like_the_others() {
    let _serial = crate::serial();
    let heavy = Heavy::new();
    let _released = Released(heavy.clone());
    let s = server(&heavy, one_permit, Duration::from_secs(60));

    let mut first = s.send("/slow?n=held");
    wait_for("the first heavy request is admitted", || {
        heavy.entered() == 1
    });

    let mut conn = s.connect();
    conn.write_all(
        b"GET /fast HTTP/1.1\r\nHost: h\r\n\r\nGET /slow?n=pipelined HTTP/1.1\r\nHost: h\r\n\r\n",
    )
    .expect("pipelined requests");
    let reply = read_reply(&mut conn);
    assert_eq!(reply.status, "HTTP/1.1 200 OK");
    assert_eq!(reply.body(), "/fast");
    wait_for("the pipelined heavy request waits for admission", || {
        s.queued() == 1
    });
    assert_eq!(heavy.entered(), 1);

    heavy.release_all();
    assert_eq!(read_reply(&mut first).body(), "/slow?n=held");
    let reply = read_reply(&mut conn);
    assert_eq!(reply.status, "HTTP/1.1 200 OK");
    assert_eq!(reply.body(), "/slow?n=pipelined");
    assert_eq!(heavy.most.load(Ordering::SeqCst), 1);
}

#[test]
fn test_a_request_waiting_too_long_for_admission_is_refused() {
    let _serial = crate::serial();
    let heavy = Heavy::new();
    let _released = Released(heavy.clone());
    let s = server(&heavy, one_permit, Duration::from_millis(200));

    let mut first = s.send("/slow?n=held");
    wait_for("the first heavy request is admitted", || {
        heavy.entered() == 1
    });

    let mut late = s.send("/slow?n=late");
    let reply = read_reply(&mut late);
    assert_eq!(reply.status, "HTTP/1.1 503 Service Unavailable");
    assert_eq!(reply.body(), "refused");
    assert_eq!(heavy.entered(), 1);

    heavy.release_all();
    assert_eq!(read_reply(&mut first).status, "HTTP/1.1 200 OK");
    late.write_all(b"GET /slow?n=again HTTP/1.1\r\nHost: h\r\n\r\n")
        .expect("next request on the same connection");
    let reply = read_reply(&mut late);
    assert_eq!(reply.status, "HTTP/1.1 200 OK");
    assert_eq!(reply.body(), "/slow?n=again");
}

#[test]
fn test_a_full_admission_queue_refuses_at_once() {
    let _serial = crate::serial();
    let heavy = Heavy::new();
    let _released = Released(heavy.clone());
    let s = server(&heavy, one_permit, Duration::from_secs(60));

    let mut slow = vec![s.send("/slow?n=held")];
    wait_for("the first heavy request is admitted", || {
        heavy.entered() == 1
    });
    for i in 1..=ADMISSION_QUEUE {
        slow.push(s.send(&format!("/slow?n={i}")));
        let queued = i64::try_from(i).expect("small count");
        wait_for("a heavy request waits for admission", || {
            s.queued() == queued
        });
    }

    let mut over = s.send("/slow?n=over");
    let reply = read_reply(&mut over);
    assert_eq!(reply.status, "HTTP/1.1 503 Service Unavailable");
    assert_eq!(reply.body(), "refused");

    heavy.release_all();
    for conn in &mut slow {
        assert_eq!(read_reply(conn).status, "HTTP/1.1 200 OK");
    }
    assert_eq!(heavy.most.load(Ordering::SeqCst), 1);
}

#[test]
fn test_the_path_decomposition_of_a_deferred_request_adds_up() {
    let _serial = crate::serial();
    let heavy = Heavy::new();
    let _released = Released(heavy.clone());
    let s = server(&heavy, one_permit, Duration::from_secs(60));

    let mut first = s.send("/slow?n=held");
    wait_for("the first heavy request is admitted", || {
        heavy.entered() == 1
    });

    let sent = Instant::now();
    let mut deferred = s.send("/slow?n=deferred");
    wait_for("the second heavy request waits for admission", || {
        s.queued() == 1
    });
    let held_from = Instant::now();
    std::thread::sleep(Duration::from_millis(50));
    let held = held_from.elapsed();
    heavy.release_all();

    assert_eq!(read_reply(&mut first).status, "HTTP/1.1 200 OK");
    assert_eq!(read_reply(&mut deferred).status, "HTTP/1.1 200 OK");
    let client = sent.elapsed();

    wait_for("both requests are observed", || {
        heavy.times.lock().len() == 2
    });
    let times = heavy.times.lock().clone();
    let t = times
        .iter()
        .max_by_key(|t| t.slot_wait)
        .copied()
        .expect("a deferred request");
    let total = t.read + t.worker_wait + t.slot_wait + t.handler + t.write;
    assert!(t.slot_wait >= held, "{t:?} waited at least {held:?}");
    assert!(total <= client, "{t:?} adds up to more than {client:?}");
}

#[test]
fn test_shutdown_serves_waiting_requests_like_queued_ones() {
    let _serial = crate::serial();
    let heavy = Heavy::new();
    let _released = Released(heavy.clone());
    let s = server(&heavy, one_permit, Duration::from_secs(60));

    let mut first = s.send("/slow?n=held");
    wait_for("the first heavy request is admitted", || {
        heavy.entered() == 1
    });
    let mut second = s.send("/slow?n=deferred");
    wait_for("the second heavy request waits for admission", || {
        s.queued() == 1
    });

    let server = s.server.clone();
    let stop = std::thread::spawn(move || server.shutdown_with_timeout(Duration::from_secs(30)));
    let addr = s.addr;
    wait_for("the shutdown closes the listener", || {
        TcpStream::connect(addr).is_err()
    });
    assert_eq!(s.queued(), 1);
    assert_eq!(heavy.entered(), 1);

    heavy.release_all();
    assert_eq!(read_reply(&mut first).status, "HTTP/1.1 200 OK");
    let reply = read_reply(&mut second);
    assert_eq!(reply.status, "HTTP/1.1 200 OK");
    assert_eq!(reply.body(), "/slow?n=deferred");
    assert_eq!(heavy.refused(), 0);
    assert!(stop.join().expect("shutdown thread").is_ok());
}

fn post_with_expect(s: &Running, path: &str) -> TcpStream {
    let mut conn = s.connect();
    conn.write_all(
        format!(
            "POST {path} HTTP/1.1\r\nHost: h\r\nExpect: 100-continue\r\nContent-Length: 5\r\n\r\n"
        )
        .as_bytes(),
    )
    .expect("send the head");
    let mut interim = [0u8; 25];
    conn.read_exact(&mut interim)
        .expect("read the interim answer");
    assert_eq!(&interim, b"HTTP/1.1 100 Continue\r\n\r\n");
    conn.write_all(b"hello").expect("send the body");
    conn
}

#[test]
fn test_a_request_read_after_an_interim_answer_is_admitted_when_a_permit_is_free() {
    let _serial = crate::serial();
    let heavy = Heavy::new();
    let _released = Released(heavy.clone());
    let s = server(&heavy, one_permit, Duration::from_secs(60));

    let mut conn = post_with_expect(&s, "/slow?n=continued");
    wait_for("the request is admitted", || heavy.entered() == 1);
    heavy.release_all();
    let reply = read_reply(&mut conn);
    assert_eq!(reply.status, "HTTP/1.1 200 OK");
    assert_eq!(reply.body(), "/slow?n=continued");
}

#[test]
fn test_a_request_read_after_an_interim_answer_never_waits_for_admission() {
    let _serial = crate::serial();
    let heavy = Heavy::new();
    let _released = Released(heavy.clone());
    let s = server(&heavy, one_permit, Duration::from_secs(60));

    let mut first = s.send("/slow?n=held");
    wait_for("the first heavy request is admitted", || {
        heavy.entered() == 1
    });

    let mut conn = post_with_expect(&s, "/slow?n=continued");
    let reply = read_reply(&mut conn);
    assert_eq!(reply.status, "HTTP/1.1 503 Service Unavailable");
    assert_eq!(reply.body(), "refused");
    assert_eq!(s.queued(), 0);

    heavy.release_all();
    assert_eq!(read_reply(&mut first).status, "HTTP/1.1 200 OK");
}

#[test]
fn test_the_admission_queue_is_bounded_in_bytes() {
    let _serial = crate::serial();
    let heavy = Heavy::new();
    let _released = Released(heavy.clone());
    let s = start(&heavy, one_permit, Duration::from_secs(60), |cfg| {
        cfg.max_request_body_size = 8 << 20;
    });

    let mut first = s.send("/slow?n=held");
    wait_for("the first heavy request is admitted", || {
        heavy.entered() == 1
    });

    let body = vec![b'x'; 3 << 20];
    let mut waiting = Vec::new();
    let mut refused = None;
    for i in 0..ADMISSION_QUEUE {
        let mut conn = s.connect();
        conn.write_all(
            format!(
                "POST /slow?n={i} HTTP/1.1\r\nHost: h\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )
            .as_bytes(),
        )
        .expect("send the head");
        conn.write_all(&body).expect("send the body");
        let queued = s.queued();
        let before = heavy.refused();
        wait_for("the request is queued or refused", || {
            s.queued() > queued || heavy.refused() > before
        });
        if heavy.refused() > before {
            refused = Some((i, conn));
            break;
        }
        waiting.push(conn);
    }

    let (at, mut conn) = refused.expect("a refusal before the queue is full by count");
    assert!(at > 0 && at < ADMISSION_QUEUE, "refused at {at}");
    let reply = read_reply(&mut conn);
    assert_eq!(reply.status, "HTTP/1.1 503 Service Unavailable");

    heavy.release_all();
    assert_eq!(read_reply(&mut first).status, "HTTP/1.1 200 OK");
    for conn in &mut waiting {
        assert_eq!(read_reply(conn).status, "HTTP/1.1 200 OK");
    }
}

fn post_chunked_query(s: &Running) -> TcpStream {
    let mut conn = s.connect();
    conn.write_all(
        b"POST /api/query HTTP/1.1\r\nHost: h\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n",
    )
    .expect("send a chunked query");
    conn
}

#[test]
fn test_a_chunked_query_is_admitted_when_a_permit_is_free() {
    let _serial = crate::serial();
    let heavy = Heavy::new();
    let _released = Released(heavy.clone());
    let s = server(&heavy, one_permit, Duration::from_secs(60));

    let mut conn = post_chunked_query(&s);
    wait_for("the chunked query is admitted", || heavy.entered() == 1);
    heavy.release_all();
    let reply = read_reply(&mut conn);
    assert_eq!(reply.status, "HTTP/1.1 200 OK");
    assert_eq!(reply.body(), "/api/query");
}

#[test]
fn test_a_chunked_query_never_waits_for_admission() {
    let _serial = crate::serial();
    let heavy = Heavy::new();
    let _released = Released(heavy.clone());
    let s = server(&heavy, one_permit, Duration::from_secs(60));

    let mut first = s.send("/slow?n=held");
    wait_for("the first heavy request is admitted", || {
        heavy.entered() == 1
    });

    let mut conn = post_chunked_query(&s);
    let reply = read_reply(&mut conn);
    assert_eq!(reply.status, "HTTP/1.1 503 Service Unavailable");
    assert_eq!(reply.body(), "refused");
    assert_eq!(s.queued(), 0);
    assert_eq!(heavy.entered(), 1);

    heavy.release_all();
    assert_eq!(read_reply(&mut first).status, "HTTP/1.1 200 OK");
}

fn route(line: &str) -> bool {
    admission_route(format!("{line}\r\nHost: h\r\n\r\n").as_bytes())
}

#[test]
fn test_requests_that_may_wait_for_a_slot_are_classified_on_arrival() {
    let _setup = crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = true;
        cfg.security.authentication.enabled = false;
    });
    hook::init_hooks();
    let mut post_read = Hook {
        name: "shape".to_string(),
        entity: "hooked".to_string(),
        event: "post_read".to_string(),
        language: "javascript".to_string(),
        script: hook::get_default_hook_script_js_for_post_read(),
        enabled: true,
        ..Hook::default()
    };
    hook::create_hook(&mut post_read).expect("create the hook");

    for line in [
        "GET /api/books HTTP/1.1",
        "GET /api/books?filter[title][eq]=a&limit=3 HTTP/1.1",
        "GET /api/books#top HTTP/1.1",
        "GET /api/books/ HTTP/1.1",
        "GET /api/hooked/1 HTTP/1.1",
        "GET /api/hooked/1?fields=a HTTP/1.1",
        "GET /api/hook%65d/1 HTTP/1.1",
        "GET http://h/api/books HTTP/1.1",
        "GET HTTPS://h/api/books HTTP/1.1",
        "POST http://h/api/query HTTP/1.1",
        "HEAD /api/books HTTP/1.1",
        "POST /api/query HTTP/1.1",
        "POST /api/query?x=1 HTTP/1.1",
        "\r\nGET /api/books HTTP/1.1",
    ] {
        assert!(route(line), "{line:?} may wait for a slot");
    }

    for line in [
        "GET /api/books/1 HTTP/1.1",
        "GET /api/books/1/exists HTTP/1.1",
        "GET /api/books/count/x HTTP/1.1",
        "GET /api/export HTTP/1.1",
        "GET /api/backup HTTP/1.1",
        "POST /api/books HTTP/1.1",
        "PUT /api/books HTTP/1.1",
        "DELETE /api/books HTTP/1.1",
        "GET /kv/books HTTP/1.1",
        "GET /health HTTP/1.1",
        "GET /ready HTTP/1.1",
        "GET /monitoring/series HTTP/1.1",
        "POST /api/queryx HTTP/1.1",
        "GET //x/api/books HTTP/1.1",
        "HEAD //x/api/books HTTP/1.1",
        "POST //x/api/query HTTP/1.1",
        "GET //x/api/books?u=https://y HTTP/1.1",
        "GET ftp://h/api/books HTTP/1.1",
    ] {
        assert!(!route(line), "{line:?} never waits for a slot");
    }

    assert!(!admission_route(b"GET /api/books"));
}

#[test]
fn test_by_id_reads_are_light_when_hooks_are_disabled() {
    let _setup = crate::hook::setup_with(|cfg| cfg.api.hooks.enabled = false);
    assert!(!route("GET /api/hooked/1 HTTP/1.1"));
    assert!(route("GET /api/hooked HTTP/1.1"));
}

fn refused(h: &elysiandb::httpd::Handler, method: &str, path: &str, body: &str) -> RequestCtx {
    let mut req = Request::new();
    req.header.set_method(method);
    req.set_request_uri(path);
    if !body.is_empty() {
        req.header.set_content_type("application/json");
        req.set_body_string(body);
    }
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    ctx.refuse_admission();
    h(&mut ctx);
    ctx
}

#[test]
fn test_a_refused_admission_answers_the_server_busy_response() {
    let _setup = crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = true;
        cfg.security.authentication.enabled = false;
    });
    hook::init_hooks();
    let mut post_read = Hook {
        name: "shape".to_string(),
        entity: "hooked".to_string(),
        event: "post_read".to_string(),
        language: "javascript".to_string(),
        script: hook::get_default_hook_script_js_for_post_read(),
        enabled: true,
        ..Hook::default()
    };
    hook::create_hook(&mut post_read).expect("create the hook");
    let mut doc = Map::from([("id".to_string(), Value::String("h1".to_string()))]);
    api::write_entity(b"hooked", &mut doc);
    let h = boot::new_http_handler(boot::new_router());

    for (method, path, body) in [
        ("GET", "/api/books", ""),
        ("GET", "/api/hooked/h1", ""),
        ("POST", "/api/query", r#"{"entity":"books"}"#),
    ] {
        let mut ctx = refused(&h, method, path, body);
        assert_eq!(ctx.response.status_code(), 503, "{method} {path}");
        assert_eq!(ctx.response.body(), br#"{"error":"server busy"}"#);
        assert_eq!(ctx.response.header.peek("Retry-After"), b"1");
        assert_eq!(
            ctx.response.header.peek("Content-Type"),
            b"application/json"
        );
        assert!(!ctx.response.header.peek("X-Elysian-Version").is_empty());
        assert!(!ctx.response.connection_close());
    }

    let ctx = refused(&h, "GET", "/api/hooked/missing", "");
    assert_eq!(ctx.response.status_code(), 404);
    let ctx = refused(&h, "GET", "/api/books/b1", "");
    assert_eq!(ctx.response.status_code(), 404);
    let ctx = refused(&h, "POST", "/api/query", "not json");
    assert_eq!(ctx.response.status_code(), 400);
    let ctx = refused(&h, "GET", "/api/books/b1/exists", "");
    assert_eq!(ctx.response.status_code(), 200);
}

#[test]
fn test_a_refused_admission_still_requires_authentication() {
    let _setup = crate::hook::setup_with(|cfg| {
        cfg.security.authentication.enabled = true;
        cfg.security.authentication.mode = "basic".to_string();
    });
    let h = boot::new_http_handler(boot::new_router());

    let ctx = refused(&h, "GET", "/api/books", "");
    assert_eq!(ctx.response.status_code(), 401);
}

#[test]
fn test_every_request_that_reaches_a_heavy_controller_is_classified() {
    let _setup = crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = true;
        cfg.security.authentication.enabled = false;
    });
    hook::init_hooks();
    let mut post_read = Hook {
        name: "shape".to_string(),
        entity: "hooked".to_string(),
        event: "post_read".to_string(),
        language: "javascript".to_string(),
        script: hook::get_default_hook_script_js_for_post_read(),
        enabled: true,
        ..Hook::default()
    };
    hook::create_hook(&mut post_read).expect("create the hook");
    let mut doc = Map::from([("id".to_string(), Value::String("h1".to_string()))]);
    api::write_entity(b"hooked", &mut doc);
    let h = boot::new_http_handler(boot::new_router());

    let paths = [
        "/api/books",
        "/api//books",
        "/api/./books",
        "/api/x/../books",
        "/api/books/",
        "/api/books//",
        "//api/books",
        "/api/books/.",
        "/api/books/..",
        "/./api/books",
        "/api/books?x=/../y",
        "/API/books",
        "/api/%62ooks",
        "/api/hooked/h1",
        "/api//hooked/h1",
        "/api/hooked//h1",
        "/api/./hooked/h1",
        "/api/hooked/./h1",
        "/api/x/../hooked/h1",
        "/api/hooked/h1/",
        "/api/hooked/h1/.",
        "/api/hooked/x/../h1",
        "/api/hook%65d/h1",
        "/api/query",
        "/api//query",
        "/api/./query",
    ];
    let mut reached = 0;
    for path in paths {
        for method in ["GET", "POST", "HEAD"] {
            let body = if method == "POST" {
                r#"{"entity":"books"}"#
            } else {
                ""
            };
            let ctx = refused(&h, method, path, body);
            let heavy = ctx.response.status_code() == 503;
            let classified = route(&format!("{method} {path} HTTP/1.1"));
            assert!(
                !heavy || classified,
                "{method} {path} reached a heavy controller without being classified"
            );
            reached += usize::from(heavy);
        }
    }
    assert!(
        reached >= 5,
        "only {reached} requests reached a heavy controller"
    );
}

#[test]
fn test_classification_leaves_the_hook_registry_unchanged() {
    let _setup = crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = true;
        cfg.security.authentication.enabled = false;
    });
    hook::init_hooks();
    let mut post_read = Hook {
        name: "shape".to_string(),
        entity: "hooked".to_string(),
        event: "post_read".to_string(),
        language: "javascript".to_string(),
        script: hook::get_default_hook_script_js_for_post_read(),
        enabled: true,
        ..Hook::default()
    };
    hook::create_hook(&mut post_read).expect("create the hook");
    assert!(route("GET /api/hooked/1 HTTP/1.1"));
    assert!(hook::entity_has_post_read_hooks("hooked"));

    let before = hook::registered_entities();
    for i in 0..500 {
        for line in [
            format!("GET /api/books{i}/1 HTTP/1.1"),
            format!("GET /api/u.{i}-x_y/{i} HTTP/1.1"),
            format!("GET /api/{}/1 HTTP/1.1", "e".repeat(i % 50 + 1)),
        ] {
            assert!(!route(&line), "{line:?}");
        }
    }
    assert!(route("GET /api/hooked/1 HTTP/1.1"));
    assert_eq!(hook::registered_entities(), before);
}

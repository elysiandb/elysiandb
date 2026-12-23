use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use elysiandb::api;
use elysiandb::boot;
use elysiandb::gocompat::base64::STD_ENCODING;
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::hook::{self, Hook};
use elysiandb::httpd::{
    Admission, CutLabels, Long, RequestCtx, Server, ServerConfig, bind_tcp4, handler,
    worker_limit_for,
};
use elysiandb::security::{self, BasicUser, Role};
use elysiandb::transport::http::api::{close_after_unread_body, streaming_routes};

const SMALL: usize = 1000;
const MEDIUM: usize = 32 << 10;
const LARGE: usize = 300 << 10;
const HUGE: usize = 32 << 20;
const REQUESTS: usize = 40_000;
const BULK: usize = 256;

struct Running {
    server: Server,
    addr: SocketAddr,
    served: Arc<AtomicUsize>,
    thread: Option<JoinHandle<std::io::Result<()>>>,
}

impl Running {
    fn start(tune: impl FnOnce(&mut ServerConfig)) -> Running {
        let served = Arc::new(AtomicUsize::new(0));
        let counter = served.clone();
        let mut cfg = ServerConfig::new(handler(move |ctx: &mut RequestCtx| {
            counter.fetch_add(1, Ordering::SeqCst);
            ctx.set_authenticated();
            if ctx.request.header.request_uri() == b"/pieces" {
                ctx.set_body_stream_writer(|w| {
                    let _ = w.write_all(&vec![b'x'; LARGE]);
                });
                return;
            }
            if ctx.request.header.request_uri() == b"/panic" {
                assert!(ctx.long_exchange(Long::List), "no place was left");
                panic!("a handler that stops while it holds a place");
            }
            if ctx.request.header.request_uri() == b"/place" {
                let free = ctx.long_exchange(Long::List);
                ctx.set_body(if free { "yes" } else { "no!" });
                return;
            }
            if ctx.request.header.request_uri() == b"/huge-pieces" {
                ctx.set_body_stream_writer(|w| {
                    let _ = w.write_all(&vec![b'x'; HUGE]);
                });
                return;
            }
            if ctx.request.header.request_uri() == b"/huge" {
                ctx.set_body(vec![b'x'; HUGE]);
                return;
            }
            let size = match ctx.request.header.request_uri() {
                b"/small" => SMALL,
                b"/medium" => MEDIUM,
                _ => LARGE,
            };
            ctx.set_body(vec![b'x'; size]);
        }));
        cfg.workers = 2;
        cfg.read_timeout = Duration::from_secs(60);
        cfg.write_timeout = Duration::from_secs(3);
        tune(&mut cfg);
        Running::serve(cfg, served)
    }

    fn serve(cfg: ServerConfig, served: Arc<AtomicUsize>) -> Running {
        let ln = bind_tcp4("127.0.0.1:0").expect("bind");
        let addr = ln.local_addr().expect("local addr");
        let server = Server::new(cfg);
        let s = server.clone();
        let thread = std::thread::spawn(move || s.serve(ln));
        Running {
            server,
            addr,
            served,
            thread: Some(thread),
        }
    }

    fn connect(&self) -> TcpStream {
        let conn = TcpStream::connect(self.addr).expect("connect");
        conn.set_read_timeout(Some(Duration::from_secs(20)))
            .expect("read timeout");
        conn
    }

    fn assert_still_sending(&self) {
        let view = self.server.path_view();
        let served = self.served();
        assert!(served < REQUESTS, "every request was served: {served}");
        assert!(
            view.waiting + view.writing + view.serving > 0,
            "no client is stalled: {view:?}"
        );
    }

    fn served(&self) -> usize {
        self.served.load(Ordering::SeqCst)
    }

    fn settled(&self) -> usize {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut last = self.served();
        let mut since = Instant::now();
        while since.elapsed() < Duration::from_secs(1) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
            let now = self.served();
            if now != last {
                last = now;
                since = Instant::now();
            }
        }
        last
    }

    fn flood(&self) -> TcpStream {
        let conn = self.connect();
        let mut writer = conn.try_clone().expect("clone");
        writer
            .set_write_timeout(Some(Duration::from_secs(5)))
            .expect("write timeout");
        std::thread::spawn(move || {
            let requests = b"GET /small HTTP/1.1\r\nHost: h\r\n\r\n".repeat(REQUESTS);
            let _ = writer.write_all(&requests);
        });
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

fn ask(conn: &mut TcpStream, path: &str) {
    conn.write_all(format!("GET {path} HTTP/1.1\r\nHost: h\r\n\r\n").as_bytes())
        .expect("send the request");
}

fn head(conn: &mut TcpStream) -> usize {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        conn.read_exact(&mut byte).expect("read the head");
        head.push(byte[0]);
    }
    let head = String::from_utf8(head).expect("head");
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    let length: usize = head
        .lines()
        .find_map(|l| l.strip_prefix("Content-Length: "))
        .expect("length")
        .trim()
        .parse()
        .expect("a number");
    length
}

fn answer(conn: &mut TcpStream) -> usize {
    let length = head(conn);
    let mut body = vec![0u8; length];
    conn.read_exact(&mut body).expect("read the whole body");
    length
}

#[test]
fn test_requests_sent_without_reading_the_answers_stop_being_served() {
    let _serial = crate::serial();
    let s = Running::start(|_| {});
    let _conn = s.flood();
    let served = s.settled();
    s.assert_still_sending();
    assert!(served > 0);
    assert!(served < 2000, "{served} answers were given to the system");
}

#[test]
fn test_requests_waiting_behind_answers_are_served_once_they_are_read() {
    let _serial = crate::serial();
    let s = Running::start(|_| {});
    let mut conn = s.connect();
    ask(&mut conn, "/large");
    ask(&mut conn, "/large");
    ask(&mut conn, "/small");
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(answer(&mut conn), LARGE);
    assert_eq!(answer(&mut conn), LARGE);
    assert_eq!(answer(&mut conn), SMALL);
}

#[test]
fn test_a_client_that_pauses_before_reading_gets_its_whole_answer_and_the_next() {
    let _serial = crate::serial();
    let s = Running::start(|_| {});
    for path in ["/huge", "/medium"] {
        let mut conn = s.connect();
        ask(&mut conn, path);
        std::thread::sleep(Duration::from_secs(10));
        if path == "/huge" {
            let view = s.server.path_view();
            assert!(view.writing > 0, "the answer is already sent: {view:?}");
        }
        answer(&mut conn);
        ask(&mut conn, "/small");
        assert_eq!(answer(&mut conn), SMALL);
    }
}

#[test]
fn test_a_client_is_served_whole_when_no_room_is_left_to_hold_answers() {
    let _serial = crate::serial();
    let s = Running::start(|cfg| {
        cfg.workers = 1;
        cfg.max_pending_write_bytes = 0;
    });
    let stalled: Vec<TcpStream> = (0..20).map(|_| s.flood()).collect();
    let served = s.settled();
    assert!(served < 20 * REQUESTS, "every request was served: {served}");
    let view = s.server.path_view();
    assert_eq!(view.waiting + view.writing + view.serving, 20, "{view:?}");

    let mut conn = s.connect();
    for _ in 0..3 {
        ask(&mut conn, "/medium");
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(answer(&mut conn), MEDIUM);
    }
    drop(stalled);
}

#[test]
fn test_a_client_that_never_reads_is_closed_and_served_no_further() {
    let _serial = crate::serial();
    let s = Running::start(|cfg| cfg.stall_window = Duration::from_secs(4));
    let mut conn = s.flood();
    let served = s.settled();
    s.assert_still_sending();
    std::thread::sleep(Duration::from_secs(6));
    assert_eq!(s.served(), served);
    assert_eq!(s.server.path_view().waiting, 0);
    let mut rest = Vec::new();
    let _ = conn.read_to_end(&mut rest);
    assert!(rest.len() < REQUESTS * SMALL);
}

#[test]
fn test_requests_after_an_answer_written_in_pieces_are_held_back_again() {
    let _serial = crate::serial();
    let s = Running::start(|_| {});
    let mut conn = s.connect();
    ask(&mut conn, "/pieces");
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"0\r\n\r\n") {
        conn.read_exact(&mut byte).expect("read the answer");
        head.push(byte[0]);
    }
    assert!(head.len() > LARGE);

    let mut writer = conn.try_clone().expect("clone");
    writer
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("write timeout");
    std::thread::spawn(move || {
        let requests = b"GET /small HTTP/1.1\r\nHost: h\r\n\r\n".repeat(REQUESTS);
        let _ = writer.write_all(&requests);
    });
    let served = s.settled();
    s.assert_still_sending();
    assert!(served > 1);
    assert!(served < 2000, "{served} answers were given to the system");
}

#[test]
fn test_a_stop_does_not_wait_for_a_client_that_does_not_read() {
    let _serial = crate::serial();
    let s = Running::start(|_| {});
    let _conn = s.flood();
    s.settled();
    s.assert_still_sending();
    let from = Instant::now();
    s.server
        .shutdown_with_timeout(Duration::from_secs(10))
        .expect("stop");
    assert!(
        from.elapsed() < Duration::from_secs(3),
        "{:?}",
        from.elapsed()
    );
}

#[test]
fn test_simple_requests_are_answered_when_stalled_clients_outnumber_the_workers() {
    let _serial = crate::serial();
    let s = Running::start(|cfg| {
        cfg.max_pending_write_bytes = 0;
        cfg.write_timeout = Duration::from_secs(8);
    });
    let stalled: Vec<TcpStream> = (0..8)
        .map(|_| {
            let mut conn = s.connect();
            ask(&mut conn, "/huge");
            conn
        })
        .collect();
    assert_eq!(s.settled(), 8);
    assert!(s.server.long_exchanges().0 > 0, "no client is stalled");

    let mut conn = s.connect();
    let from = Instant::now();
    ask(&mut conn, "/small");
    assert_eq!(answer(&mut conn), SMALL);
    conn.write_all(b"POST /small HTTP/1.1\r\nHost: h\r\nContent-Length: 2\r\n\r\n{}")
        .expect("send the write");
    assert_eq!(answer(&mut conn), SMALL);
    assert!(
        from.elapsed() < Duration::from_secs(4),
        "{:?}",
        from.elapsed()
    );
    drop(stalled);
}

#[test]
fn test_a_large_document_is_served_whole_when_no_room_is_left_with_and_without_a_password() {
    for mode in ["", "basic"] {
        let _setup = crate::hook::setup_with(|cfg| {
            cfg.api.cache.enabled = false;
            cfg.security.authentication.enabled = !mode.is_empty();
            cfg.security.authentication.mode = mode.to_string();
        });
        let text = "x".repeat(HUGE);
        let mut doc = Map::from([
            ("id".to_string(), Value::String("d1".to_string())),
            ("text".to_string(), Value::String(text)),
        ]);
        api::write_entity(b"wide", &mut doc);
        if !mode.is_empty() {
            security::create_basic_user(&BasicUser {
                username: b"wide-reader".to_vec(),
                password: b"wide-reader-password".to_vec(),
                role: Role::admin(),
            })
            .unwrap_or_else(|_| panic!("the user was not created"));
        }
        let credentials = STD_ENCODING.encode_to_string(b"wide-reader:wide-reader-password");
        let mut cfg = ServerConfig::new(boot::new_http_handler(boot::new_router()));
        cfg.workers = 2;
        cfg.write_timeout = Duration::from_secs(30);
        cfg.max_pending_write_bytes = 0;
        let s = Running::serve(cfg, Arc::default());

        let mut conn = s.connect();
        for _ in 0..3 {
            conn.write_all(
                format!(
                    "GET /api/wide/d1 HTTP/1.1\r\nHost: h\r\nAuthorization: Basic {credentials}\r\n\r\n"
                )
                .as_bytes(),
            )
            .expect("send the request");
            wait_for_places(&s, (1, 0));
            std::thread::sleep(Duration::from_millis(500));
            assert!(answer(&mut conn) > HUGE, "{mode}");
        }
    }
}

#[test]
fn test_a_write_delay_longer_than_the_stall_window_is_the_one_that_counts() {
    let _serial = crate::serial();
    let s = Running::start(|cfg| cfg.write_timeout = Duration::from_secs(40));
    let _conn = s.flood();
    s.settled();
    std::thread::sleep(Duration::from_secs(31));
    s.assert_still_sending();
}

fn bulky_store() -> crate::hook::Setup {
    bulky_store_with(false)
}

fn bulky_store_with(hooks: bool) -> crate::hook::Setup {
    let setup = crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = hooks;
        cfg.api.cache.enabled = false;
        cfg.api.response.spool_mb = 1;
        cfg.security.authentication.enabled = false;
    });
    let text = "x".repeat(128 << 10);
    for i in 0..BULK {
        let mut doc = Map::from([
            ("id".to_string(), Value::String(format!("d{i}"))),
            ("text".to_string(), Value::String(text.clone())),
        ]);
        api::write_entity(b"bulk", &mut doc);
    }
    let mut tiny = Map::from([("id".to_string(), Value::String("t1".to_string()))]);
    api::write_entity(b"tiny", &mut tiny);
    setup
}

fn bulk_server() -> Running {
    let mut cfg = ServerConfig::new(boot::new_http_handler(boot::new_router()));
    cfg.workers = 2;
    cfg.write_timeout = Duration::from_secs(3);
    Running::serve(cfg, Arc::default())
}

fn readers(
    s: &Running,
    paths: &[&str],
    piece: usize,
    pause: Duration,
    done: &Arc<AtomicBool>,
) -> Vec<JoinHandle<()>> {
    paths
        .iter()
        .map(|path| {
            let mut conn = s.connect();
            ask(&mut conn, path);
            let done = done.clone();
            std::thread::spawn(move || {
                let mut some = vec![0u8; piece];
                while !done.load(Ordering::SeqCst) && conn.read_exact(&mut some).is_ok() {
                    std::thread::sleep(pause);
                }
            })
        })
        .collect()
}

fn stop(done: &Arc<AtomicBool>, readers: Vec<JoinHandle<()>>) {
    done.store(true, Ordering::SeqCst);
    for reader in readers {
        reader.join().expect("reader");
    }
}

#[test]
fn test_a_simple_read_is_answered_while_very_slow_clients_outnumber_the_workers() {
    let _setup = bulky_store();
    let s = bulk_server();
    let done = Arc::new(AtomicBool::new(false));
    let slow = readers(
        &s,
        &["/api/export", "/api/bulk"].repeat(3),
        2,
        Duration::from_millis(500),
        &done,
    );
    std::thread::sleep(Duration::from_secs(1));
    assert!(s.server.path_view().serving > 0);

    let mut conn = s.connect();
    let from = Instant::now();
    ask(&mut conn, "/api/tiny/t1");
    assert!(answer(&mut conn) > 0);
    let waited = from.elapsed();
    stop(&done, slow);
    assert!(waited < Duration::from_secs(15), "{waited:?}");
}

#[test]
fn test_clients_that_read_just_fast_enough_keep_their_workers() {
    let _setup = bulky_store();
    let s = bulk_server();
    let done = Arc::new(AtomicBool::new(false));
    let steady = readers(
        &s,
        &["/api/export", "/api/bulk"],
        128 << 10,
        Duration::from_millis(100),
        &done,
    );
    std::thread::sleep(Duration::from_secs(8));
    let serving = s.server.path_view().serving;
    stop(&done, steady);
    assert_eq!(serving, 2);
}

#[test]
fn test_a_slow_client_gets_its_whole_answer_when_no_room_is_left() {
    let _serial = crate::serial();
    let s = Running::start(|cfg| {
        cfg.max_pending_write_bytes = 0;
        cfg.write_timeout = Duration::from_secs(30);
    });
    let mut conn = s.connect();
    ask(&mut conn, "/huge");
    let mut left = head(&mut conn);
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        s.server.long_exchanges().0 > 0,
        "the answer is already sent"
    );
    let mut some = vec![0u8; 1 << 20];
    while left > 0 {
        let size = some.len().min(left);
        conn.read_exact(&mut some[..size]).expect("read the body");
        left -= size;
        std::thread::sleep(Duration::from_millis(100));
    }
    ask(&mut conn, "/small");
    assert_eq!(answer(&mut conn), SMALL);
}

#[test]
fn test_a_place_is_given_back_after_a_handler_stops_on_a_panic() {
    let _serial = crate::serial();
    let s = Running::start(|_| {});
    for _ in 0..3 {
        let mut conn = s.connect();
        ask(&mut conn, "/panic");
        let mut rest = Vec::new();
        let _ = conn.read_to_end(&mut rest);

        let mut conn = s.connect();
        ask(&mut conn, "/place");
        let length = head(&mut conn);
        let mut body = vec![0u8; length];
        conn.read_exact(&mut body).expect("read the body");
        assert_eq!(body, b"yes");
    }
}

#[test]
fn test_an_answer_with_no_room_and_no_place_is_cut_short() {
    let _serial = crate::serial();
    let s = Running::start(|cfg| {
        cfg.max_pending_write_bytes = 0;
        cfg.write_timeout = Duration::from_secs(8);
    });
    let mut first = s.connect();
    ask(&mut first, "/huge");
    std::thread::sleep(Duration::from_millis(500));
    assert!(s.server.long_exchanges().0 > 0, "no client is stalled");

    let mut second = s.connect();
    ask(&mut second, "/huge");
    std::thread::sleep(Duration::from_millis(500));
    let length = head(&mut second);
    let mut body = Vec::new();
    let _ = second.read_to_end(&mut body);
    assert!(body.len() < length, "{} of {length}", body.len());
    drop(first);
}

fn status_of(conn: &mut TcpStream, method: &str, path: &str) -> (String, String) {
    conn.write_all(
        format!("{method} {path} HTTP/1.1\r\nHost: h\r\nContent-Length: 0\r\n\r\n").as_bytes(),
    )
    .expect("send the request");
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        conn.read_exact(&mut byte).expect("read the head");
        head.push(byte[0]);
    }
    let head = String::from_utf8(head).expect("head");
    let status = head.split(' ').nth(1).unwrap_or_default().to_string();

    (status, head)
}

fn wait_until_serving(s: &Running, n: i64) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while s.server.path_view().serving != n {
        assert!(Instant::now() < deadline, "{:?}", s.server.path_view());
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn test_transfers_beyond_the_places_are_refused_before_they_start() {
    let _setup = bulky_store();
    let mut cfg = ServerConfig::new(close_after_unread_body(boot::new_http_handler(
        boot::new_router(),
    )));
    cfg.workers = 16;
    cfg.write_timeout = Duration::from_secs(20);
    cfg.header_received = Some(streaming_routes);
    let s = Running::serve(cfg, Arc::default());

    let stalled: Vec<TcpStream> = (0..3)
        .map(|_| {
            let mut conn = s.connect();
            ask(&mut conn, "/api/export");
            conn
        })
        .collect();
    wait_until_serving(&s, 3);

    for (method, path) in [
        ("GET", "/api/export"),
        ("GET", "/api/backup"),
        ("POST", "/api/restore"),
    ] {
        let (status, head) = status_of(&mut s.connect(), method, path);
        assert_eq!(status, "503", "{path}: {head}");
        assert!(head.contains("\r\nRetry-After: 1\r\n"), "{path}: {head}");
    }
    let mut unsent = s.connect();
    unsent
        .write_all(b"POST /api/restore HTTP/1.1\r\nHost: h\r\nContent-Length: 1000\r\n\r\n")
        .expect("send the head");
    let mut refused = String::new();
    unsent
        .read_to_string(&mut refused)
        .expect("an answer and then a closed connection");
    assert!(refused.starts_with("HTTP/1.1 503 "), "{refused}");
    assert!(refused.contains("\r\nRetry-After: 1\r\n"), "{refused}");
    assert!(refused.contains("\r\nConnection: close\r\n"), "{refused}");

    let (status, _) = status_of(&mut s.connect(), "GET", "/api/tiny/t1");
    assert_eq!(status, "200");

    drop(stalled);
    wait_until_serving(&s, 0);
    let (status, _) = status_of(&mut s.connect(), "GET", "/api/export");
    assert_eq!(status, "200");
}

#[test]
fn test_an_answer_cut_while_written_in_pieces_has_no_end_mark() {
    let _serial = crate::serial();
    let s = Running::start(|cfg| cfg.write_timeout = Duration::from_secs(1));
    let mut conn = s.connect();
    ask(&mut conn, "/huge-pieces");
    std::thread::sleep(Duration::from_secs(3));
    let mut received = Vec::new();
    let _ = conn.read_to_end(&mut received);
    assert!(received.len() < HUGE);
    assert!(!received.ends_with(b"0\r\n\r\n"));
}

fn wait_for_export(s: &Running, want: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (status, head) = status_of(&mut s.connect(), "GET", "/api/export");
        if status == want {
            return;
        }
        assert!(Instant::now() < deadline, "{head}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn test_the_place_of_a_restore_comes_back_when_its_client_leaves() {
    let _setup = bulky_store();
    let mut cfg = ServerConfig::new(close_after_unread_body(boot::new_http_handler(
        boot::new_router(),
    )));
    cfg.workers = 16;
    cfg.write_timeout = Duration::from_secs(20);
    cfg.header_received = Some(streaming_routes);
    let s = Running::serve(cfg, Arc::default());

    let stalled: Vec<TcpStream> = (0..2)
        .map(|_| {
            let mut conn = s.connect();
            ask(&mut conn, "/api/export");
            conn
        })
        .collect();
    wait_until_serving(&s, 2);

    let mut upload = s.connect();
    upload
        .write_all(
            b"POST /api/restore HTTP/1.1\r\nHost: h\r\nContent-Type: application/gzip\r\nContent-Length: 1000\r\n\r\nsome",
        )
        .expect("send the start of the archive");
    std::thread::sleep(Duration::from_millis(500));
    let (status, head) = status_of(&mut s.connect(), "GET", "/api/export");
    assert_eq!(status, "503", "{head}");

    drop(upload);
    wait_for_export(&s, "200");
    drop(stalled);
}

fn wait_open(gate: &AtomicBool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !gate.load(Ordering::SeqCst) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn wait_for_places(s: &Running, want: (usize, usize)) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while s.server.long_exchanges() != want {
        assert!(Instant::now() < deadline, "{:?}", s.server.long_exchanges());
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn listing(permits: fn() -> usize, gates: [Arc<AtomicBool>; 2]) -> Running {
    let served = Arc::new(AtomicUsize::new(0));
    let counter = served.clone();
    let [converting, holding] = gates;
    let mut cfg = ServerConfig::new(handler(move |ctx: &mut RequestCtx| {
        counter.fetch_add(1, Ordering::SeqCst);
        ctx.set_authenticated();
        match ctx.request.header.request_uri() {
            b"/list/large" => {
                let _ = ctx.long_exchange(Long::List);
                ctx.set_body_stream_writer(|w| {
                    let _ = w.write_all(&vec![b'x'; HUGE]);
                });
            }
            b"/list/convert" => {
                let _ = ctx.long_exchange(Long::List);
                wait_open(&converting);
                ctx.set_body(b"converted");
            }
            b"/list/hold" => {
                wait_open(&holding);
                ctx.set_body(b"held");
            }
            _ => ctx.set_body(b"small"),
        }
    }));
    cfg.workers = 16;
    cfg.write_timeout = Duration::from_secs(20);
    cfg.admission = Some(Admission {
        classify: |head| head.starts_with(b"GET /list/"),
        permits,
    });
    Running::serve(cfg, served)
}

#[test]
fn test_long_lists_do_not_use_up_the_places_of_the_reading_limit() {
    let _serial = crate::serial();
    let s = listing(|| 3, Default::default());
    let stalled: Vec<TcpStream> = (0..8)
        .map(|_| {
            let mut conn = s.connect();
            ask(&mut conn, "/list/large");
            conn
        })
        .collect();
    wait_for_places(&s, (8, 0));

    let mut conn = s.connect();
    let from = Instant::now();
    ask(&mut conn, "/list/small");
    assert_eq!(answer(&mut conn), 5);
    assert!(from.elapsed() < Duration::from_secs(5));

    drop(stalled);
    wait_for_places(&s, (0, 0));
}

#[test]
fn test_a_list_that_turns_long_frees_its_reading_place_once() {
    let _serial = crate::serial();
    let gates: [Arc<AtomicBool>; 2] = Default::default();
    let s = listing(|| 1, gates.clone());
    let [converting, holding] = gates;

    let mut first = s.connect();
    ask(&mut first, "/list/convert");
    wait_for_places(&s, (1, 0));
    let mut second = s.connect();
    ask(&mut second, "/list/hold");
    assert_eq!(s.settled(), 2);

    converting.store(true, Ordering::SeqCst);
    assert_eq!(answer(&mut first), 9);
    wait_for_places(&s, (0, 0));
    let mut third = s.connect();
    ask(&mut third, "/list/small");
    assert_eq!(s.settled(), 2);

    holding.store(true, Ordering::SeqCst);
    assert_eq!(answer(&mut second), 4);
    assert_eq!(answer(&mut third), 5);
}

#[test]
fn test_a_place_is_given_back_before_the_next_request_of_a_connection() {
    let _serial = crate::serial();
    let s = Running::start(|_| {});
    let mut conn = s.connect();
    for _ in 0..2 {
        ask(&mut conn, "/place");
        let length = head(&mut conn);
        let mut body = vec![0u8; length];
        conn.read_exact(&mut body).expect("read the body");
        assert_eq!(body, b"yes");
        wait_for_places(&s, (0, 0));
    }
}

#[test]
fn test_no_place_is_lost_over_a_hundred_long_lists() {
    let _serial = crate::serial();
    let s = listing(|| 3, Default::default());
    for i in 0..100 {
        let mut conn = s.connect();
        ask(&mut conn, "/list/large");
        let mut some = [0u8; 1024];
        conn.read_exact(&mut some).expect("the answer starts");
        if i % 2 == 0 {
            let mut rest = Vec::new();
            while !rest.ends_with(b"\r\n0\r\n\r\n") {
                let mut piece = [0u8; 64 << 10];
                let n = conn.read(&mut piece).expect("read the answer");
                assert!(n > 0, "the answer was cut");
                rest.extend_from_slice(&piece[..n]);
            }
        }
    }
    wait_for_places(&s, (0, 0));
}

#[test]
fn test_an_answer_cut_for_an_http_1_0_client_has_no_end_mark() {
    let _serial = crate::serial();
    let s = Running::start(|cfg| cfg.write_timeout = Duration::from_secs(1));
    let mut conn = s.connect();
    conn.write_all(b"GET /huge-pieces HTTP/1.0\r\nHost: h\r\n\r\n")
        .expect("send the request");
    std::thread::sleep(Duration::from_secs(3));
    let mut received = Vec::new();
    let _ = conn.read_to_end(&mut received);
    let start = String::from_utf8_lossy(&received[..received.len().min(512)]).into_owned();
    assert!(start.contains("Transfer-Encoding: chunked"), "{start}");
    assert!(received.len() < HUGE);
    assert!(!received.ends_with(b"0\r\n\r\n"));
}

#[test]
fn test_small_requests_are_answered_while_slow_exports_outnumber_the_workers() {
    let _setup = bulky_store();
    let mut cfg = ServerConfig::new(boot::new_http_handler(boot::new_router()));
    cfg.workers = 16;
    cfg.write_timeout = Duration::from_secs(60);
    let s = Running::serve(cfg, Arc::default());
    let done = Arc::new(AtomicBool::new(false));
    let slow = readers(
        &s,
        &["/api/export"].repeat(24),
        4 << 10,
        Duration::from_millis(100),
        &done,
    );
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(s.server.long_exchanges(), (0, 3));

    let from = Instant::now();
    let mut conn = s.connect();
    ask(&mut conn, "/api/tiny/t1");
    assert!(answer(&mut conn) > 0);
    let (status, head) = status_of(&mut s.connect(), "GET", "/api/tiny");
    assert_eq!(status, "200", "{head}");
    let mut write = s.connect();
    write
        .write_all(
            b"POST /api/tiny HTTP/1.1\r\nHost: h\r\nContent-Type: application/json\r\nContent-Length: 11\r\n\r\n{\"id\":\"t2\"}",
        )
        .expect("send the write");
    assert!(answer(&mut write) > 0);
    let waited = from.elapsed();
    stop(&done, slow);
    assert!(waited < Duration::from_secs(5), "{waited:?}");
}

#[test]
fn test_a_cut_answer_leaves_a_line_that_names_its_request() {
    let _serial = crate::serial();
    let (captured, _restore) = crate::page_sync::capture_log();
    let s = Running::start(|cfg| {
        cfg.stall_window = Duration::from_secs(1);
        cfg.write_timeout = Duration::from_secs(1);
        cfg.cut_labels = Some(|_| CutLabels {
            method: "GET".to_string(),
            route: "/huge".to_string(),
            request_id: "r1".to_string(),
        });
    });
    let mut conn = s.connect();
    ask(&mut conn, "/huge");

    let deadline = Instant::now() + Duration::from_secs(20);
    while captured.count("response cut") == 0 {
        assert!(Instant::now() < deadline, "no line was written");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(captured.count("response cut"), 1);
    assert_eq!(captured.count("method=GET route=/huge"), 1);
    assert_eq!(captured.count("request_id=r1"), 1);
    drop(conn);
}

fn store_mid_list() {
    let text = "y".repeat(100 << 10);
    for i in 0..20 {
        let mut doc = Map::from([
            ("id".to_string(), Value::String(format!("m{i}"))),
            ("text".to_string(), Value::String(text.clone())),
        ]);
        api::write_entity(b"mid", &mut doc);
    }
}

fn listing_server(tune: impl FnOnce(&mut ServerConfig)) -> Running {
    let mut cfg = ServerConfig::new(boot::new_http_handler(boot::new_router()));
    cfg.workers = 16;
    cfg.write_timeout = Duration::from_secs(60);
    tune(&mut cfg);
    Running::serve(cfg, Arc::default())
}

fn fill_the_places(s: &Running) -> Vec<TcpStream> {
    let stalled: Vec<TcpStream> = (0..8)
        .map(|_| {
            let mut conn = s.connect();
            ask(&mut conn, "/api/bulk");
            conn
        })
        .collect();
    wait_for_places(s, (8, 0));
    stalled
}

fn line(conn: &mut TcpStream) -> String {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    while !line.ends_with(b"\r\n") {
        conn.read_exact(&mut byte).expect("read a line");
        line.push(byte[0]);
    }
    line.truncate(line.len() - 2);
    String::from_utf8(line).expect("a line")
}

fn fetch(mut conn: TcpStream, path: &str) -> (String, Vec<u8>) {
    ask(&mut conn, path);
    receive(conn)
}

fn receive(mut conn: TcpStream) -> (String, Vec<u8>) {
    let mut head = String::new();
    loop {
        let next = line(&mut conn);
        if next.is_empty() {
            break;
        }
        head.push_str(&next);
        head.push('\n');
    }
    let mut body = Vec::new();
    let length = head
        .lines()
        .find_map(|l| l.strip_prefix("Content-Length: "));
    if let Some(length) = length {
        body = vec![0u8; length.trim().parse().expect("a number")];
        conn.read_exact(&mut body).expect("read the whole body");
        return (head, body);
    }
    loop {
        let size = usize::from_str_radix(&line(&mut conn), 16).expect("a chunk size");
        let mut piece = vec![0u8; size];
        conn.read_exact(&mut piece).expect("read a chunk");
        assert!(line(&mut conn).is_empty());
        if size == 0 {
            return (head, body);
        }
        body.extend_from_slice(&piece);
    }
}

fn wait_for_reserve(s: &Running, done: impl Fn(usize) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done(s.server.pending_list_bytes()) {
        assert!(
            Instant::now() < deadline,
            "{}",
            s.server.pending_list_bytes()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn whole_beyond_the_places(path: &'static str) {
    let _setup = bulky_store();
    store_mid_list();
    let s = listing_server(|_| {});
    let (head, want) = fetch(s.connect(), path);
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    assert!(want.len() > 1 << 20, "{}", want.len());
    let stalled = fill_the_places(&s);

    for _ in 0..3 {
        let readers: Vec<_> = (0..16)
            .map(|_| {
                let conn = s.connect();
                std::thread::spawn(move || fetch(conn, path))
            })
            .collect();
        for reader in readers {
            let (head, body) = reader.join().expect("reader");
            assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
            assert!(body == want, "{} of {}", body.len(), want.len());
        }
    }

    wait_for_reserve(&s, |n| n == 0);
    assert_eq!(s.server.long_exchanges(), (8, 0));
    drop(stalled);
}

#[test]
fn test_lists_beyond_the_places_are_sent_whole_without_a_worker() {
    whole_beyond_the_places("/api/mid");
}

#[test]
fn test_lists_from_a_temporary_file_are_sent_whole_beyond_the_places() {
    whole_beyond_the_places("/api/mid?fields=id,text");
}

#[test]
fn test_the_reserve_of_waiting_lists_is_bounded_and_comes_back() {
    let _setup = bulky_store();
    store_mid_list();
    let s = listing_server(|cfg| cfg.max_pending_write_bytes = 8 << 20);
    let stalled = fill_the_places(&s);
    let waiting: Vec<TcpStream> = (0..2)
        .map(|_| {
            let mut conn = s.connect();
            ask(&mut conn, "/api/mid");
            conn
        })
        .collect();
    wait_for_reserve(&s, |n| n > 3 << 20);

    let (head, _) = fetch(s.connect(), "/api/mid");
    assert!(head.starts_with("HTTP/1.1 503 "), "{head}");
    assert!(head.contains("Retry-After: 1\n"), "{head}");
    let (head, _) = fetch(s.connect(), "/api/tiny");
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");

    drop(waiting);
    wait_for_reserve(&s, |n| n == 0);
    drop(stalled);
}

#[test]
fn test_the_reserve_is_the_size_of_the_list_until_its_last_byte() {
    let _setup = bulky_store();
    store_mid_list();
    let s = listing_server(|_| {});
    let (_, want) = fetch(s.connect(), "/api/mid");
    let stalled = fill_the_places(&s);

    let mut conn = s.connect();
    ask(&mut conn, "/api/mid");
    wait_for_reserve(&s, |n| n > 0);
    assert_eq!(s.server.pending_list_bytes(), want.len());
    let mut body = Vec::new();
    while !line(&mut conn).is_empty() {}
    loop {
        let size = usize::from_str_radix(&line(&mut conn), 16).expect("a chunk size");
        let mut piece = vec![0u8; size];
        conn.read_exact(&mut piece).expect("read a chunk");
        assert!(line(&mut conn).is_empty());
        if size == 0 {
            break;
        }
        body.extend_from_slice(&piece);
    }
    assert!(body == want, "{} of {}", body.len(), want.len());
    wait_for_reserve(&s, |n| n == 0);
    drop(stalled);
}

fn store_large_list(entity: &[u8], documents: usize) {
    let text = "z".repeat(128 << 10);
    for i in 0..documents {
        let mut doc = Map::from([
            ("id".to_string(), Value::String(format!("l{i}"))),
            ("text".to_string(), Value::String(text.clone())),
        ]);
        api::write_entity(entity, &mut doc);
    }
}

#[test]
fn test_sixteen_fast_clients_get_lists_of_every_size_whole() {
    let _setup = bulky_store();
    store_mid_list();
    store_large_list(b"eight", 63);
    store_large_list(b"sixteen", 127);
    let s = listing_server(|_| {});
    for path in ["/api/mid", "/api/eight", "/api/sixteen"] {
        let (head, want) = fetch(s.connect(), path);
        assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
        for _ in 0..2 {
            let readers: Vec<_> = (0..16)
                .map(|_| {
                    let conn = s.connect();
                    std::thread::spawn(move || fetch(conn, path))
                })
                .collect();
            for reader in readers {
                let (head, body) = reader.join().expect("reader");
                if path != "/api/mid" && head.starts_with("HTTP/1.1 503 ") {
                    assert!(head.contains("Retry-After: 1\n"), "{head}");
                    continue;
                }
                assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
                assert!(body == want, "{} of {}", body.len(), want.len());
            }
        }
    }
}

#[test]
fn test_the_fewest_workers_leave_places_for_lists_exports_and_small_requests() {
    let _serial = crate::serial();
    assert_eq!(worker_limit_for(1), worker_limit_for(2));
    let fewest = worker_limit_for(1);
    assert_eq!(fewest, 16);
    let mut cfg = ServerConfig::new(handler(|ctx: &mut RequestCtx| {
        ctx.set_authenticated();
        let long = match ctx.request.header.request_uri() {
            b"/list/large" => Long::List,
            b"/transfer" => Long::Transfer,
            _ => return ctx.set_body(b"small"),
        };
        if ctx.long_exchange(long) {
            ctx.set_body_stream_writer(|w| {
                let _ = w.write_all(&vec![b'x'; HUGE]);
            });
        } else {
            ctx.set_body(b"refused");
        }
    }));
    cfg.workers = fewest;
    cfg.write_timeout = Duration::from_secs(20);
    cfg.admission = Some(Admission {
        classify: |head| head.starts_with(b"GET /list/"),
        permits: || 3,
    });
    let s = Running::serve(cfg, Arc::default());
    let stalled: Vec<TcpStream> = ["/list/large"; 8]
        .iter()
        .chain(&["/transfer"; 3])
        .map(|path| {
            let mut conn = s.connect();
            ask(&mut conn, path);
            conn
        })
        .collect();
    wait_for_places(&s, (8, 3));

    for path in ["/list/small", "/small"] {
        let mut conn = s.connect();
        ask(&mut conn, path);
        assert_eq!(answer(&mut conn), 5);
    }
    let mut conn = s.connect();
    ask(&mut conn, "/transfer");
    assert_eq!(answer(&mut conn), 7);
    drop(stalled);
    wait_for_places(&s, (0, 0));
}

#[test]
fn test_a_fast_reader_of_a_waiting_list_does_not_keep_the_poller() {
    let _setup = bulky_store();
    store_large_list(b"eight", 63);
    let s = listing_server(|_| {});
    let (head, want) = fetch(s.connect(), "/api/eight");
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    let stalled = fill_the_places(&s);

    for _ in 0..20 {
        let conn = s.connect();
        let reader = std::thread::spawn(move || fetch(conn, "/api/eight"));
        let (head, _) = fetch(s.connect(), "/api/tiny");
        assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
        let (head, body) = reader.join().expect("reader");
        assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
        assert!(body == want, "{} of {}", body.len(), want.len());
        if s.server.longest_feed_pass() >= 1 << 20 {
            break;
        }
    }

    let longest = s.server.longest_feed_pass();
    assert!(longest >= 1 << 20, "no pass reached the limit: {longest}");
    assert!(longest <= (1 << 20) + (64 << 10), "{longest}");
    drop(stalled);
}

fn send(conn: &mut TcpStream, path: &str, body: &str, close: bool) {
    let length = body.len();
    let close = if close { "Connection: close\r\n" } else { "" };
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: h\r\nContent-Type: application/json\r\n\
         {close}Content-Length: {length}\r\n\r\n{body}"
    );
    conn.write_all(request.as_bytes())
        .expect("send the request");
}

const BULK_QUERY: &str = r#"{"entity":"bulk"}"#;

const SHAPED: usize = 64;

const SHAPED_QUERY: &str = r#"{"entity":"shaped"}"#;

const SHAPE: &str = r#"function postRead(ctx) {
  const entity = ctx.entity
  entity.text = "x".repeat(131072)
  return entity
}
"#;

fn store_shaped_list() {
    for i in 0..SHAPED {
        let mut doc = Map::from([("id".to_string(), Value::String(format!("s{i}")))]);
        api::write_entity(b"shaped", &mut doc);
    }
    hook::init_hooks();
    let mut post_read = Hook {
        name: "shape".to_string(),
        entity: "shaped".to_string(),
        event: "post_read".to_string(),
        language: "javascript".to_string(),
        script: SHAPE.to_string(),
        enabled: true,
        ..Hook::default()
    };
    hook::create_hook(&mut post_read).expect("create the hook");
}

fn query(s: &Running, body: &str) -> TcpStream {
    let mut conn = s.connect();
    send(&mut conn, "/api/query", body, false);
    conn
}

fn refused(conn: TcpStream) {
    let (head, body) = receive(conn);
    assert!(head.starts_with("HTTP/1.1 503 "), "{head}");
    assert!(head.contains("Retry-After: 1\n"), "{head}");
    assert_eq!(body, br#"{"error":"server busy"}"#);
}

#[test]
fn test_a_query_takes_a_place_then_the_reserve_then_is_refused() {
    let _setup = bulky_store();
    let s = listing_server(|cfg| cfg.max_pending_write_bytes = 160 << 20);

    let holding: Vec<TcpStream> = (0..8).map(|_| query(&s, BULK_QUERY)).collect();
    wait_for_places(&s, (8, 0));
    assert_eq!(s.server.pending_list_bytes(), 0);
    let waiting: Vec<TcpStream> = (0..2).map(|_| query(&s, BULK_QUERY)).collect();
    wait_for_reserve(&s, |n| n > 48 << 20);
    assert_eq!(s.server.long_exchanges(), (8, 0));

    refused(query(&s, BULK_QUERY));

    drop(holding);
    drop(waiting);
    wait_for_places(&s, (0, 0));
    wait_for_reserve(&s, |n| n == 0);
}

#[test]
fn test_a_hooked_query_takes_a_place_then_the_reserve_then_is_refused() {
    let _setup = bulky_store_with(true);
    store_shaped_list();
    let s = listing_server(|cfg| cfg.max_pending_write_bytes = 40 << 20);

    let mut holding: Vec<TcpStream> = (0..7)
        .map(|_| {
            let mut conn = s.connect();
            ask(&mut conn, "/api/bulk");
            conn
        })
        .collect();
    wait_for_places(&s, (7, 0));
    holding.push(query(&s, SHAPED_QUERY));
    wait_for_places(&s, (8, 0));
    assert_eq!(s.server.pending_list_bytes(), 0);
    let first = query(&s, SHAPED_QUERY);
    wait_for_reserve(&s, |n| n > 4 << 20);
    let second = query(&s, SHAPED_QUERY);
    wait_for_reserve(&s, |n| n > 12 << 20);
    assert_eq!(s.server.long_exchanges(), (8, 0));

    refused(query(&s, SHAPED_QUERY));

    drop(holding);
    drop(first);
    drop(second);
    wait_for_places(&s, (0, 0));
    wait_for_reserve(&s, |n| n == 0);
}

#[test]
fn test_a_write_that_was_applied_is_never_told_the_server_is_busy() {
    let _setup = bulky_store();
    let s = listing_server(|cfg| cfg.max_pending_write_bytes = 0);
    let stalled = fill_the_places(&s);
    let text = "w".repeat(100 << 10);
    let documents: Vec<String> = (0..20)
        .map(|i| format!(r#"{{"id":"w{i}","text":"{text}"}}"#))
        .collect();

    let mut conn = s.connect();
    send(
        &mut conn,
        "/api/written",
        &format!("[{}]", documents.join(",")),
        true,
    );
    std::thread::sleep(Duration::from_secs(1));
    let mut received = Vec::new();
    let _ = conn.read_to_end(&mut received);

    let head = String::from_utf8_lossy(&received[..received.len().min(512)]).into_owned();
    assert!(
        head.is_empty() || head.starts_with("HTTP/1.1 200 "),
        "{head}"
    );
    assert!(!head.contains("server busy"), "{head}");
    if !head.is_empty() {
        let length = head
            .lines()
            .find_map(|l| l.strip_prefix("Content-Length: "));
        let length: usize = length.expect("a length").trim().parse().expect("a number");
        assert!(length > 1 << 20, "{length}");
    }
    let (head, _) = fetch(s.connect(), "/api/written/w19");
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    drop(stalled);
}

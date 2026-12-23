use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use elysiandb::httpd::{RequestCtx, Server, ServerConfig, bind_tcp4, handler};

const BIG: usize = 48 << 20;
const WAIT: Duration = Duration::from_secs(10);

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
        conn.set_read_timeout(Some(WAIT)).expect("read timeout");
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

fn pattern(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i % 251) as u8).collect()
}

fn server(workers: usize, write_timeout: Duration, big: usize) -> (Running, Arc<AtomicUsize>) {
    let served = Arc::new(AtomicUsize::new(0));
    let seen = served.clone();
    let mut cfg = ServerConfig::new(handler(move |ctx: &mut RequestCtx| {
        if ctx.path() == b"/big" {
            ctx.set_body(pattern(big));
            seen.fetch_add(1, Ordering::SeqCst);
            return;
        }
        ctx.set_body(b"ok");
    }));
    cfg.workers = workers;
    cfg.write_timeout = write_timeout;
    cfg.stall_window = write_timeout;
    (Running::start(cfg), served)
}

struct Reply {
    status: String,
    close: bool,
    body: Vec<u8>,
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
        .map(|(k, v)| (k.to_ascii_lowercase(), v.to_string()))
        .collect();
    let length: usize = headers
        .iter()
        .find(|(k, _)| k == "content-length")
        .and_then(|(_, v)| v.parse().ok())
        .expect("Content-Length");
    let close = headers
        .iter()
        .any(|(k, v)| k == "connection" && v.eq_ignore_ascii_case("close"));
    let mut body = vec![0u8; length];
    conn.read_exact(&mut body).expect("read the response body");
    Reply {
        status,
        close,
        body,
    }
}

fn assert_big(reply: &Reply, n: usize) {
    assert_eq!(reply.status, "HTTP/1.1 200 OK");
    assert_eq!(reply.body.len(), n, "the body was cut");
    let wrong = reply
        .body
        .iter()
        .enumerate()
        .position(|(i, &b)| b != (i % 251) as u8);
    assert_eq!(wrong, None, "the body differs from what was sent");
}

fn wait_for(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn test_a_client_that_does_not_read_leaves_the_workers_free() {
    let _serial = crate::serial();
    let (s, served) = server(1, Duration::from_secs(60), BIG);

    let mut slow = s.connect();
    slow.write_all(b"GET /big HTTP/1.1\r\nHost: h\r\n\r\n")
        .expect("slow request");
    wait_for("the large response was not produced", || {
        served.load(Ordering::SeqCst) == 1
    });

    let mut other = s.connect();
    other
        .write_all(b"GET /small HTTP/1.1\r\nHost: h\r\n\r\n")
        .expect("other request");
    let reply = read_reply(&mut other);
    assert_eq!(reply.status, "HTTP/1.1 200 OK");
    assert_eq!(reply.body, b"ok");

    assert_big(&read_reply(&mut slow), BIG);
    slow.write_all(b"GET /small HTTP/1.1\r\nHost: h\r\n\r\n")
        .expect("next request");
    assert_eq!(read_reply(&mut slow).body, b"ok");
}

#[test]
fn test_a_client_that_stops_reading_is_closed_after_the_write_timeout() {
    let _serial = crate::serial();
    let (s, served) = server(1, Duration::from_millis(300), BIG);

    let mut slow = s.connect();
    slow.write_all(b"GET /big HTTP/1.1\r\nHost: h\r\n\r\n")
        .expect("slow request");
    wait_for("the large response was not produced", || {
        served.load(Ordering::SeqCst) == 1
    });
    wait_for("the connection stayed open", || {
        s.server.open_connections() == 0
    });
}

#[test]
fn test_a_slow_reader_receives_the_whole_response() {
    let _serial = crate::serial();
    let size = BIG / 4;
    let (s, _) = server(1, Duration::from_secs(3), size);

    let mut slow = s.connect();
    slow.write_all(b"GET /big HTTP/1.1\r\nHost: h\r\n\r\n")
        .expect("slow request");
    let mut raw = Vec::new();
    let mut chunk = vec![0u8; 256 << 10];
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(120) {
        std::thread::sleep(Duration::from_millis(250));
        let n = slow.read(&mut chunk).expect("read");
        assert!(n > 0, "the connection ended after {} bytes", raw.len());
        raw.extend_from_slice(&chunk[..n]);
        let Some(head) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        if raw.len() >= head + 4 + size {
            let reply = Reply {
                status: String::from_utf8_lossy(
                    &raw[..raw.iter().position(|&b| b == b'\r').unwrap_or(0)],
                )
                .into_owned(),
                close: false,
                body: raw[head + 4..].to_vec(),
            };
            assert_big(&reply, size);
            return;
        }
    }
    panic!("the response did not arrive");
}

#[test]
fn test_a_reader_that_stops_is_closed_after_the_write_timeout() {
    let _serial = crate::serial();
    let (s, _) = server(1, Duration::from_millis(300), BIG);

    let mut slow = s.connect();
    slow.write_all(b"GET /big HTTP/1.1\r\nHost: h\r\n\r\n")
        .expect("slow request");
    let mut received = 0usize;
    let mut buf = vec![0u8; 64 << 10];
    while received < 1 << 20 {
        let n = slow.read(&mut buf).expect("read");
        assert!(n > 0, "the connection ended after {received} bytes");
        received += n;
    }
    wait_for("the connection stayed open", || {
        s.server.open_connections() == 0
    });
    let mut rest = Vec::new();
    let _ = slow.read_to_end(&mut rest);
    assert!(
        received + rest.len() < BIG,
        "the whole response was sent to a reader that stopped"
    );
}

#[test]
fn test_requests_sent_behind_a_large_response_are_answered_in_order() {
    let _serial = crate::serial();
    let (s, _) = server(1, Duration::from_secs(60), BIG);

    let mut conn = s.connect();
    conn.write_all(
        b"GET /big HTTP/1.1\r\nHost: h\r\n\r\nGET /small HTTP/1.1\r\nHost: h\r\n\r\nGET /big HTTP/1.1\r\nHost: h\r\n\r\n",
    )
    .expect("pipelined requests");
    assert_big(&read_reply(&mut conn), BIG);
    assert_eq!(read_reply(&mut conn).body, b"ok");
    assert_big(&read_reply(&mut conn), BIG);
}

#[test]
fn test_a_large_response_with_connection_close_ends_the_connection() {
    let _serial = crate::serial();
    let (s, _) = server(1, Duration::from_secs(60), BIG);

    let mut conn = s.connect();
    conn.write_all(b"GET /big HTTP/1.1\r\nHost: h\r\nConnection: close\r\n\r\n")
        .expect("request");
    let reply = read_reply(&mut conn);
    assert!(reply.close, "the response does not announce the close");
    assert_big(&reply, BIG);
    let mut b = [0u8; 1];
    assert!(
        matches!(conn.read(&mut b), Ok(0)),
        "the connection stayed open"
    );
}

fn bounded(authenticated: bool) -> (Running, Arc<AtomicUsize>) {
    let served = Arc::new(AtomicUsize::new(0));
    let seen = served.clone();
    let mut cfg = ServerConfig::new(handler(move |ctx: &mut RequestCtx| {
        if authenticated {
            ctx.set_authenticated();
        }
        if ctx.path() == b"/big" {
            ctx.set_body(pattern(BIG));
            seen.fetch_add(1, Ordering::SeqCst);
            return;
        }
        ctx.set_body(b"ok");
    }));
    cfg.workers = 1;
    cfg.write_timeout = Duration::from_secs(60);
    cfg.max_pending_write_bytes = 1 << 20;
    (Running::start(cfg), served)
}

#[test]
fn test_authenticated_responses_beyond_the_pending_bound_are_still_sent_whole() {
    let _serial = crate::serial();
    let (s, served) = bounded(true);

    let mut conns: Vec<TcpStream> = (0..2).map(|_| s.connect()).collect();
    for conn in &mut conns {
        conn.write_all(b"GET /big HTTP/1.1\r\nHost: h\r\n\r\n")
            .expect("request");
    }
    wait_for("the first large response was not produced", || {
        served.load(Ordering::SeqCst) >= 1
    });
    for conn in &mut conns {
        assert_big(&read_reply(conn), BIG);
    }
}

#[test]
fn test_other_responses_beyond_the_pending_bound_end_the_connection() {
    let _serial = crate::serial();
    let (s, served) = bounded(false);

    let mut slow = s.connect();
    slow.write_all(b"GET /big HTTP/1.1\r\nHost: h\r\n\r\n")
        .expect("request");
    wait_for("the large response was not produced", || {
        served.load(Ordering::SeqCst) == 1
    });
    wait_for("the connection stayed open", || {
        s.server.open_connections() == 0
    });
    let mut received = Vec::new();
    let _ = slow.read_to_end(&mut received);
    assert!(
        received.len() < BIG,
        "the whole response was sent ({} bytes)",
        received.len()
    );

    let mut other = s.connect();
    other
        .write_all(b"GET /small HTTP/1.1\r\nHost: h\r\n\r\n")
        .expect("other request");
    assert_eq!(read_reply(&mut other).body, b"ok");
}

fn marked(wrap: fn(elysiandb::httpd::Handler) -> elysiandb::httpd::Handler) -> bool {
    let h = wrap(handler(|ctx: &mut RequestCtx| ctx.set_body(b"ok")));
    let mut req = elysiandb::httpd::Request::new();
    req.set_request_uri("/api/items");
    req.header.set_method("GET");
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    h(&mut ctx);
    ctx.authenticated()
}

#[test]
fn test_requests_that_pass_authentication_are_marked() {
    use elysiandb::security;
    use elysiandb::transport::http::adminui;

    {
        let _s = crate::hook::setup_with(|cfg| {
            cfg.security.authentication.enabled = false;
        });
        assert!(marked(security::authenticate), "an open instance");
        assert!(
            marked(adminui::admin_auth),
            "an open instance, admin routes"
        );
    }
    {
        let _s = crate::hook::setup_with(|cfg| {
            cfg.security.authentication.enabled = true;
            cfg.security.authentication.mode = "user".to_string();
        });
        assert!(!marked(security::authenticate), "a request without session");
        assert!(
            !marked(adminui::admin_auth),
            "a request without session, admin routes"
        );
    }
}

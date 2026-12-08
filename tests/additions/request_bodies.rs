use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use elysiandb::httpd::{
    RESERVE_WORKERS, RequestCtx, RequestHeader, Server, ServerConfig, bind_tcp4, handler,
};
use elysiandb::sync::Mutex;

const WORKERS: usize = 2;
const PROCEED: &[u8] = b"HTTP/1.1 100 Continue\r\n\r\n";

struct Running {
    server: Server,
    addr: SocketAddr,
    served: Arc<Mutex<Vec<String>>>,
    thread: Option<JoinHandle<std::io::Result<()>>>,
}

impl Running {
    fn start() -> Running {
        Running::with(|_| {})
    }

    fn with(tune: impl FnOnce(&mut ServerConfig)) -> Running {
        let served = Arc::new(Mutex::new(Vec::new()));
        let seen = served.clone();
        let mut cfg = ServerConfig::new(handler(move |ctx: &mut RequestCtx| {
            let uri = String::from_utf8_lossy(ctx.request.header.request_uri()).into_owned();
            let body = String::from_utf8_lossy(ctx.post_body()).into_owned();
            seen.lock().push(uri.clone());
            ctx.set_body_string(format!("{uri}|{body}"));
        }));
        cfg.workers = WORKERS;
        cfg.queue_timeout = Duration::from_secs(60);
        cfg.read_timeout = Duration::from_secs(60);
        cfg.reserved = Some(is_health);
        tune(&mut cfg);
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

    fn served(&self, uri: &str) -> bool {
        self.served.lock().iter().any(|u| u == uri)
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

fn head(path: &str) -> String {
    format!("POST {path} HTTP/1.1\r\nHost: h\r\nExpect: 100-continue\r\nContent-Length: 5\r\n\r\n")
}

fn proceed(conn: &mut TcpStream) {
    let mut got = [0u8; 25];
    conn.read_exact(&mut got).expect("read the interim answer");
    assert_eq!(&got, PROCEED);
}

fn read_reply(conn: &mut TcpStream) -> (String, String) {
    let mut raw = Vec::new();
    let mut b = [0u8; 1];
    while !raw.ends_with(b"\r\n\r\n") {
        let n = conn.read(&mut b).expect("read the response head");
        assert_eq!(n, 1, "the connection ended inside the response head");
        raw.push(b[0]);
    }
    let head = String::from_utf8(raw).expect("response head");
    let status = head.lines().next().expect("status line").to_string();
    let length: usize = head
        .lines()
        .filter_map(|l| l.split_once(": "))
        .find(|(k, _)| k.eq_ignore_ascii_case("Content-Length"))
        .and_then(|(_, v)| v.parse().ok())
        .expect("Content-Length");
    let mut body = vec![0u8; length];
    conn.read_exact(&mut body).expect("read the response body");
    (status, String::from_utf8(body).expect("utf-8 body"))
}

fn wait_for(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn get(s: &Running, path: &str) -> TcpStream {
    let mut conn = s.connect();
    conn.write_all(format!("GET {path} HTTP/1.1\r\nHost: h\r\n\r\n").as_bytes())
        .expect("send the request");
    conn
}

fn finish(conns: &mut [TcpStream], path: &str) {
    for (i, conn) in conns.iter_mut().enumerate() {
        conn.write_all(b"hello").expect("send the body");
        let (status, body) = read_reply(conn);
        assert_eq!(status, "HTTP/1.1 200 OK");
        assert_eq!(body, format!("{path}?n={i}|hello"));
    }
}

#[test]
fn test_requests_are_served_while_other_bodies_are_still_on_their_way() {
    let _serial = crate::serial();
    let s = Running::start();

    let mut waiting = Vec::new();
    for i in 0..WORKERS {
        let mut conn = s.connect();
        conn.write_all(head(&format!("/upload?n={i}")).as_bytes())
            .expect("send the head");
        proceed(&mut conn);
        waiting.push(conn);
    }

    let mut light = get(&s, "/fast");
    wait_for("the light request is served", || s.served("/fast"));
    assert_eq!(
        read_reply(&mut light),
        ("HTTP/1.1 200 OK".to_string(), "/fast|".to_string())
    );

    finish(&mut waiting, "/upload");
}

#[test]
fn test_health_is_served_while_other_bodies_are_still_on_their_way() {
    let _serial = crate::serial();
    let s = Running::start();

    let mut waiting = Vec::new();
    for i in 0..WORKERS + RESERVE_WORKERS {
        let mut conn = s.connect();
        conn.write_all(head(&format!("/health?n={i}")).as_bytes())
            .expect("send the head");
        proceed(&mut conn);
        waiting.push(conn);
    }

    let mut light = get(&s, "/health");
    wait_for("the health request is served", || s.served("/health"));
    assert_eq!(
        read_reply(&mut light),
        ("HTTP/1.1 200 OK".to_string(), "/health|".to_string())
    );

    finish(&mut waiting, "/health");
}

#[test]
fn test_requests_are_served_while_a_body_sent_behind_another_request_is_on_its_way() {
    let _serial = crate::serial();
    let s = Running::start();

    let mut waiting = Vec::new();
    for i in 0..WORKERS {
        let mut conn = s.connect();
        let both = format!(
            "GET /first?n={i} HTTP/1.1\r\nHost: h\r\n\r\n{}",
            head(&format!("/upload?n={i}"))
        );
        conn.write_all(both.as_bytes()).expect("send both requests");
        assert_eq!(
            read_reply(&mut conn),
            ("HTTP/1.1 200 OK".to_string(), format!("/first?n={i}|"))
        );
        proceed(&mut conn);
        waiting.push(conn);
    }

    let mut light = get(&s, "/fast");
    wait_for("the light request is served", || s.served("/fast"));
    assert_eq!(
        read_reply(&mut light),
        ("HTTP/1.1 200 OK".to_string(), "/fast|".to_string())
    );

    finish(&mut waiting, "/upload");
}

#[test]
fn test_each_request_on_one_connection_gets_its_own_interim_answer() {
    let _serial = crate::serial();
    let s = Running::start();

    let mut conn = s.connect();
    for i in 0..3 {
        conn.write_all(head(&format!("/upload?n={i}")).as_bytes())
            .expect("send the head");
        proceed(&mut conn);
        conn.write_all(b"hello").expect("send the body");
        assert_eq!(
            read_reply(&mut conn),
            (
                "HTTP/1.1 200 OK".to_string(),
                format!("/upload?n={i}|hello")
            )
        );
    }
}

#[test]
fn test_a_connection_past_its_write_deadline_is_closed_at_once() {
    let _serial = crate::serial();
    let s = Running::with(|cfg| cfg.write_timeout = Duration::from_millis(200));

    let mut conn = get(&s, "/plain");
    assert_eq!(
        read_reply(&mut conn),
        ("HTTP/1.1 200 OK".to_string(), "/plain|".to_string())
    );
    std::thread::sleep(Duration::from_millis(400));
    conn.write_all(head("/upload").as_bytes())
        .expect("send the head");
    let mut rest = Vec::new();
    conn.read_to_end(&mut rest)
        .expect("the connection is closed before the read timeout");
    assert!(rest.is_empty(), "{}", String::from_utf8_lossy(&rest));
    assert!(!s.served("/upload"));
}

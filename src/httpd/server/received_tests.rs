use std::io::Read;
use std::sync::OnceLock;

use super::interim_tests::{pair, without_date};
use super::*;

const LIMIT: usize = 64 << 10;
const BODY: usize = 20 << 10;
const BIG: usize = 16 << 20;

struct Running {
    server: Server,
    addr: SocketAddr,
    served: Arc<Mutex<Vec<String>>>,
    counted: Arc<Mutex<Vec<usize>>>,
    open: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<io::Result<()>>>,
}

fn limited(mut cfg: ServerConfig, limit: usize) -> Server {
    cfg.read_buffer_size = 64 << 10;
    let mut server = Server::new(cfg);
    Arc::get_mut(&mut server.inner)
        .expect("one owner")
        .received_limit = limit;
    server
}

fn still(limit: usize) -> Server {
    let mut cfg = ServerConfig::new(handler(|_| {}));
    cfg.workers = 1;
    cfg.read_timeout = Duration::from_secs(60);
    limited(cfg, limit)
}

impl Running {
    fn start() -> Running {
        Running::with(|_| {})
    }

    fn with(tune: impl FnOnce(&mut ServerConfig)) -> Running {
        Running::with_limit(LIMIT, tune)
    }

    fn with_limit(limit: usize, tune: impl FnOnce(&mut ServerConfig)) -> Running {
        let served = Arc::new(Mutex::new(Vec::new()));
        let counted = Arc::new(Mutex::new(Vec::new()));
        let open = Arc::new(AtomicBool::new(false));
        let total: Arc<OnceLock<Arc<Received>>> = Arc::new(OnceLock::new());
        let (seen, counts, gate, t) =
            (served.clone(), counted.clone(), open.clone(), total.clone());
        let mut cfg = ServerConfig::new(handler(move |ctx: &mut RequestCtx| {
            let uri = String::from_utf8_lossy(ctx.request.header.request_uri()).into_owned();
            seen.lock().push(uri.clone());
            counts.lock().extend(t.get().map(|r| r.bytes()));
            if uri == "/block" {
                let deadline = Instant::now() + Duration::from_secs(20);
                while !gate.load(Ordering::SeqCst) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
            let n = ctx.post_body().len();
            if uri == "/big" {
                ctx.set_body(vec![b'b'; BIG]);
                return;
            }
            ctx.set_body_string(format!("{uri}|{n}"));
        }));
        cfg.workers = 1;
        cfg.queue_timeout = Duration::from_secs(60);
        cfg.read_timeout = Duration::from_secs(60);
        tune(&mut cfg);
        let server = limited(cfg, limit);
        assert!(total.set(server.inner.received.clone()).is_ok());
        let ln = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = ln.local_addr().expect("local addr");
        let s = server.clone();
        let thread = std::thread::spawn(move || s.serve(ln));
        wait_for("the poller starts", || server.inner.poller.lock().is_some());
        Running {
            server,
            addr,
            served,
            counted,
            open,
            thread: Some(thread),
        }
    }

    fn crowd(&self) -> ReceivedHold {
        let mut hold = ReceivedHold::new(self.server.inner.received.clone());
        hold.resize(self.server.inner.received_limit);
        hold
    }

    fn fill(&self) -> [ReceivedHold; 2] {
        let mut first = ReceivedHold::new(self.server.inner.received.clone());
        first.lead();
        assert!(first.leads());
        [self.crowd(), first]
    }

    fn connect(&self) -> TcpStream {
        let conn = TcpStream::connect(self.addr).expect("connect");
        conn.set_read_timeout(Some(Duration::from_secs(20)))
            .expect("read timeout");
        conn
    }

    fn send(&self, raw: &[u8]) -> TcpStream {
        let mut conn = self.connect();
        conn.write_all(raw).expect("send");
        conn
    }

    fn held(&self) -> usize {
        let poller = self.server.inner.poller.lock().clone();
        poller.map_or(0, |p| p.held())
    }

    fn wait_held(&self, n: usize) {
        wait_for("the connections are held", || self.held() == n);
    }

    fn bytes(&self) -> usize {
        self.server.inner.received.bytes()
    }

    fn wait_empty(&self) {
        wait_for("nothing is counted any more", || {
            self.bytes() == 0 && !self.server.inner.received.led()
        });
    }

    fn queued(&self) -> usize {
        self.server.path_view().pool.ordinary_queue
    }

    fn served(&self) -> Vec<String> {
        self.served.lock().clone()
    }

    fn block(&self) -> TcpStream {
        let conn = self.send(b"GET /block HTTP/1.1\r\nHost: h\r\n\r\n");
        wait_for("the worker is busy", || {
            self.served().contains(&"/block".to_string())
        });
        conn
    }

    fn stop(&mut self) {
        self.open.store(true, Ordering::SeqCst);
        self.server
            .shutdown_with_timeout(Duration::from_secs(10))
            .expect("the server stops");
        if let Some(t) = self.thread.take() {
            t.join().expect("join").expect("serve");
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.open.store(true, Ordering::SeqCst);
        let _ = self.server.shutdown_with_timeout(Duration::from_secs(5));
    }
}

fn wait_for(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn head(method: &str, path: &str, extra: &str) -> Vec<u8> {
    format!("{method} {path} HTTP/1.1\r\nHost: h\r\n{extra}\r\n").into_bytes()
}

fn post(path: &str, length: usize, sent: usize) -> Vec<u8> {
    let mut raw = head("POST", path, &format!("Content-Length: {length}\r\n"));
    raw.resize(raw.len() + sent, b'x');
    raw
}

fn read_reply(conn: &mut TcpStream) -> (u16, String) {
    let mut raw = Vec::new();
    let mut b = [0u8; 1];
    while !raw.ends_with(b"\r\n\r\n") {
        let n = conn.read(&mut b).expect("read the response head");
        assert_eq!(n, 1, "the connection ended inside the response head");
        raw.push(b[0]);
    }
    let head = String::from_utf8(raw).expect("response head");
    let status = head
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .expect("status");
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

fn silent(conn: &TcpStream, during: Duration) -> bool {
    conn.set_read_timeout(Some(during)).expect("read timeout");
    let got = (&mut &*conn).read(&mut [0u8; 1]);
    conn.set_read_timeout(Some(Duration::from_secs(20)))
        .expect("read timeout");
    got.is_err_and(|e| {
        matches!(
            e.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        )
    })
}

#[test]
fn test_a_new_server_takes_the_common_limit() {
    let server = Server::new(ServerConfig::new(handler(|_| {})));
    assert_eq!(server.inner.received_limit, MAX_RECEIVED_BYTES);
}

#[test]
fn test_room_ends_at_the_limit_and_one_request_may_pass_it() {
    let server = still(LIMIT);
    let inner = &server.inner;
    let mut hold = ReceivedHold::new(inner.received.clone());
    let mut first = ReceivedHold::new(inner.received.clone());
    hold.resize(LIMIT - 1);
    assert!(inner.has_room() && inner.may_resume());
    hold.resize(LIMIT);
    assert!(!inner.has_room() && inner.may_resume());
    first.lead();
    assert!(!inner.may_resume());
    hold.resize(LIMIT - 1);
    assert!(inner.may_resume());
}

#[test]
fn test_short_requests_are_served_above_the_limit() {
    let s = Running::start();
    let _full = s.fill();

    for (method, path) in [
        ("GET", "/health"),
        ("HEAD", "/ready"),
        ("GET", "/api/items"),
        ("DELETE", "/api/items/1"),
    ] {
        let mut conn = s.send(&head(method, path, "Connection: close\r\n"));
        let mut all = String::new();
        conn.read_to_string(&mut all).expect("read the answer");
        assert!(
            all.starts_with("HTTP/1.1 200 OK\r\n"),
            "{method} {path}: {all}"
        );
    }
    let mut conn = s.send(&post("/small", 1000, 1000));
    assert_eq!(read_reply(&mut conn), (200, "/small|1000".to_string()));
}

#[test]
fn test_a_short_head_in_pieces_is_served_above_the_limit() {
    let s = Running::start();
    let _full = s.fill();

    let raw = head(
        "GET",
        "/pieces",
        &format!("X-Pad: {}\r\n", "p".repeat(3000)),
    );
    let mut conn = s.connect();
    for piece in raw.chunks(700) {
        conn.write_all(piece).expect("send a piece");
        std::thread::sleep(Duration::from_millis(30));
    }
    assert_eq!(read_reply(&mut conn), (200, "/pieces|0".to_string()));
}

#[test]
fn test_a_short_body_in_pieces_is_served_above_the_limit() {
    let s = Running::start();
    let _full = s.fill();

    let mut conn = s.send(&post("/pieces", 3000, 0));
    for _ in 0..3 {
        std::thread::sleep(Duration::from_millis(30));
        conn.write_all(&[b'x'; 1000]).expect("send a piece");
    }
    assert_eq!(read_reply(&mut conn), (200, "/pieces|3000".to_string()));
}

#[test]
fn test_longer_requests_wait_for_room_whatever_their_method() {
    let s = Running::start();
    let full = s.fill();

    let sized = format!("Content-Length: {BODY}\r\n");
    let long = format!("X-Pad: {}\r\n", "p".repeat(6000));
    let mut chunked = head("POST", "/chunked", "Transfer-Encoding: chunked\r\n");
    chunked.extend_from_slice(b"1400\r\n");
    chunked.resize(chunked.len() + 5000, b'x');
    let mut read = head("GET", "/read", &sized);
    read.resize(read.len() + BODY, b'x');
    let mut conns = [
        (s.send(&post("/post", BODY, BODY)), "/post|20480"),
        (s.send(&read), "/read|20480"),
        (s.send(&head("GET", "/long", &long)), "/long|0"),
        (s.send(&chunked), "/chunked|5120"),
    ];

    s.wait_held(4);
    std::thread::sleep(Duration::from_millis(250));
    assert_eq!(s.held(), 4);
    assert!(s.served().is_empty());
    assert_eq!(s.bytes(), LIMIT);

    drop(full);
    conns[3]
        .0
        .write_all(&[&[b'x'; 120][..], b"\r\n0\r\n\r\n"].concat())
        .expect("send the end");
    for (conn, want) in &mut conns {
        assert_eq!(read_reply(conn), (200, (*want).to_string()));
    }
    s.wait_empty();
}

#[test]
fn test_waiting_requests_finish_in_the_order_they_began() {
    let s = Running::start();
    let mut conns = Vec::new();
    for i in 0..4 {
        let path = format!("/{i}");
        conns.push((s.send(&post(&path, BODY, 1000)), path));
        std::thread::sleep(Duration::from_millis(60));
    }

    let full = s.fill();
    for (i, (conn, _)) in conns.iter_mut().rev().enumerate() {
        conn.write_all(&vec![b'x'; BODY - 1000])
            .expect("send the rest");
        s.wait_held(i + 1);
    }
    drop(full);

    for (conn, path) in &mut conns {
        assert_eq!(read_reply(conn), (200, format!("{path}|{BODY}")));
    }
    assert_eq!(s.served(), ["/0", "/1", "/2", "/3"]);
    s.wait_empty();
}

#[test]
fn test_a_body_larger_than_the_limit_is_read_whole() {
    let s = Running::with(|cfg| cfg.read_timeout = Duration::from_secs(10));
    let size = 3 << 20;

    let mut conn = s.send(&post("/large", size, size));
    assert_eq!(read_reply(&mut conn), (200, format!("/large|{size}")));
    s.wait_empty();
}

#[test]
fn test_bodies_waiting_for_a_worker_stay_within_the_limit_and_one_more() {
    const CLIENTS: usize = 8;
    const SIZE: usize = 256 << 10;
    let s = Running::start();
    let mut busy = s.block();

    let clients: Vec<_> = (0..CLIENTS)
        .map(|i| {
            let mut conn = s.connect();
            std::thread::spawn(move || {
                conn.write_all(&post(&format!("/{i}"), SIZE, SIZE))
                    .expect("send");
                read_reply(&mut conn)
            })
        })
        .collect();
    wait_for("one body waits for the worker", || s.queued() == 1);
    s.wait_held(CLIENTS - 1);
    let mut most = 0;
    for _ in 0..200 {
        most = most.max(s.bytes());
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(s.queued(), 1);
    assert_eq!(s.held(), CLIENTS - 1);
    assert!(s.server.inner.received.led());
    assert!(most >= LIMIT, "{most}");
    assert!(most < LIMIT + SIZE, "{most}");

    s.open.store(true, Ordering::SeqCst);
    assert_eq!(read_reply(&mut busy).0, 200);
    for (i, client) in clients.into_iter().enumerate() {
        assert_eq!(
            client.join().expect("client"),
            (200, format!("/{i}|{SIZE}"))
        );
    }
    s.wait_empty();
}

#[test]
fn test_a_waiting_request_gets_its_interim_answer_only_once_there_is_room() {
    let s = Running::start();
    let full = s.fill();
    let expect = format!("Expect: 100-continue\r\nContent-Length: {BODY}\r\n");
    let mut conn = s.send(&head("POST", "/expect", &expect));

    s.wait_held(1);
    assert!(silent(&conn, Duration::from_millis(300)));

    drop(full);
    let mut got = [0u8; CONTINUE.len()];
    conn.read_exact(&mut got).expect("the interim answer");
    assert_eq!(got, CONTINUE);
    conn.write_all(&[b'x'; BODY]).expect("send the body");
    assert_eq!(read_reply(&mut conn), (200, format!("/expect|{BODY}")));
}

#[test]
fn test_a_waiting_request_still_owed_its_interim_answer_is_answered_408_at_its_deadline() {
    let s = Running::with(|cfg| cfg.read_timeout = Duration::from_millis(400));
    let full = s.fill();
    let from = Instant::now();
    let expect = format!("Expect: 100-continue\r\nContent-Length: {BODY}\r\n");
    let mut conn = s.send(&head("POST", "/expect", &expect));
    let mut plain = s.send(&post("/plain", BODY, BODY));

    let mut all = Vec::new();
    conn.read_to_end(&mut all).expect("the connection ends");
    let took = from.elapsed();
    assert!(took >= Duration::from_millis(350), "{took:?}");
    assert!(took < Duration::from_secs(5), "{took:?}");
    let mut ordinary = Vec::new();
    plain
        .read_to_end(&mut ordinary)
        .expect("the connection ends");
    assert!(
        String::from_utf8_lossy(&ordinary).starts_with("HTTP/1.1 408 Request Timeout\r\n"),
        "{}",
        String::from_utf8_lossy(&ordinary)
    );
    assert_eq!(without_date(&all), without_date(&ordinary));
    assert!(s.served().is_empty());
    assert_eq!(s.held(), 0);
    drop(full);
    s.wait_empty();
}

#[test]
fn test_a_waiting_body_without_an_interim_answer_is_still_read_by_a_worker_at_its_deadline() {
    let s = Running::with(|cfg| cfg.read_timeout = Duration::from_millis(400));
    let full = s.fill();
    let mut conn = s.send(&post("/late", BODY, BODY));
    s.wait_held(1);
    let dispatched = s
        .server
        .inner
        .phases
        .poller
        .dispatched
        .load(Ordering::Relaxed);

    assert_eq!(read_reply(&mut conn), (408, "request timeout".to_string()));
    assert_eq!(
        s.server
            .inner
            .phases
            .poller
            .dispatched
            .load(Ordering::Relaxed),
        dispatched + 1
    );
    assert!(s.served().is_empty());
    drop(full);
    s.wait_empty();
}

#[test]
fn test_a_waiting_body_is_answered_408_at_its_deadline() {
    let s = Running::with(|cfg| cfg.read_timeout = Duration::from_millis(400));
    let full = s.fill();
    let from = Instant::now();
    let mut conn = s.send(&post("/late", BODY, BODY));

    assert_eq!(read_reply(&mut conn), (408, "request timeout".to_string()));
    let took = from.elapsed();
    assert!(took >= Duration::from_millis(350), "{took:?}");
    assert!(took < Duration::from_secs(5), "{took:?}");
    assert!(s.served().is_empty());
    assert_eq!(s.held(), 0);
    drop(full);
    s.wait_empty();
}

#[test]
fn test_nothing_is_counted_once_a_worker_has_the_request() {
    let s = Running::start();
    let mut conn = s.send(&post("/body", BODY, BODY));

    assert_eq!(read_reply(&mut conn), (200, format!("/body|{BODY}")));
    assert_eq!(*s.counted.lock(), [0]);
}

#[test]
fn test_nothing_is_counted_after_the_peer_leaves() {
    let s = Running::start();
    let conn = s.send(&post("/body", BODY, 10_000));
    wait_for("the beginning is counted", || {
        s.bytes() >= 10_000 - RECEIVE_FIRST
    });
    drop(conn);
    s.wait_empty();
}

#[test]
fn test_nothing_is_counted_after_a_partial_body_expires() {
    let s = Running::with(|cfg| cfg.read_timeout = Duration::from_millis(400));
    let mut conn = s.send(&post("/body", BODY, 10_000));
    wait_for("the beginning is counted", || {
        s.bytes() >= 10_000 - RECEIVE_FIRST
    });
    assert_eq!(read_reply(&mut conn).0, 408);
    s.wait_empty();
}

#[test]
fn test_a_queued_body_is_counted_until_it_is_refused() {
    let s = Running::with(|cfg| cfg.queue_timeout = Duration::from_millis(500));
    let mut busy = s.block();
    let mut conn = s.send(&post("/body", BODY, BODY));
    wait_for("the body waits for a worker", || s.queued() == 1);
    assert!(s.bytes() >= BODY - RECEIVE_FIRST);

    assert_eq!(read_reply(&mut conn).0, 503);
    s.wait_empty();
    s.open.store(true, Ordering::SeqCst);
    assert_eq!(read_reply(&mut busy).0, 200);
}

#[test]
fn test_a_request_sent_back_to_the_queue_is_counted_until_it_is_taken() {
    let s = Running::start();
    let mut busy = s.block();
    let (mut st, mut peer) = pair();
    st.leftover = post("/again", BODY, BODY);
    let n = st.leftover.capacity() - RECEIVE_FIRST;
    s.server.inner.open.fetch_add(1, Ordering::SeqCst);

    s.server.inner.requeue(st);
    assert_eq!(s.bytes(), n);
    s.open.store(true, Ordering::SeqCst);
    assert_eq!(read_reply(&mut busy).0, 200);
    assert_eq!(read_reply(&mut peer), (200, format!("/again|{BODY}")));
    s.wait_empty();
}

#[test]
fn test_bytes_kept_behind_an_answer_are_counted_until_the_end() {
    let server = still(LIMIT);
    let inner = &server.inner;
    *inner.poller.lock() = Some(Arc::new(Poller::new().expect("poller")));
    for flushed in [false, true] {
        let (mut st, _peer) = pair();
        st.leftover = vec![b'x'; BODY];
        st.out = Some(Pending {
            bytes: b"answer".to_vec(),
            fixed: &[],
            sent: 0,
            close_after: true,
            rolling: true,
            timeout: Duration::from_secs(60),
            timing: Box::new(PendingTiming {
                times: PathTimes::default(),
                write_from: Instant::now(),
            }),
            _hold: inner.reserve(6).expect("room to write"),
            feed: None,
        });
        if flushed {
            inner.count_received(&mut st);
            assert_eq!(inner.received.bytes(), BODY - RECEIVE_FIRST);
            inner.flush_pending(st);
        } else {
            inner.park_writing(st);
            assert_eq!(inner.received.bytes(), BODY - RECEIVE_FIRST);
            *inner.poller.lock() = None;
        }
        assert_eq!(inner.received.bytes(), 0);
    }
}

#[test]
fn test_nothing_is_counted_when_a_connection_cannot_be_parked() {
    let server = still(LIMIT);
    for (held, ended) in [(false, false), (true, false), (false, true), (true, true)] {
        if ended {
            let poller = Arc::new(Poller::new().expect("poller"));
            server.inner.stopping.store(true, Ordering::SeqCst);
            poller.run(&server.inner);
            *server.inner.poller.lock() = Some(poller);
        }
        let (mut st, _peer) = pair();
        st.leftover = vec![b'x'; BODY];
        server.inner.count_received(&mut st);
        server.inner.hold_of(&mut st).lead();
        let conn = st.inner.clone();
        if held {
            server.inner.hold_back(st, Instant::now());
        } else {
            server.inner.register(st, None, None);
        }
        assert!(conn.is_closed());
        assert_eq!(server.inner.received.bytes(), 0);
        assert!(!server.inner.received.led());
    }
}

#[test]
fn test_nothing_is_counted_after_a_stop_with_waiting_requests() {
    let mut s = Running::with(|cfg| cfg.read_timeout = Duration::from_millis(800));
    let full = s.fill();
    let _waiting = [
        s.send(&post("/a", BODY, BODY)),
        s.send(&post("/b", BODY, 5000)),
    ];
    s.wait_held(2);
    s.stop();
    assert_eq!(s.held(), 0);
    drop(full);
    assert_eq!(s.bytes(), 0);
    assert!(!s.server.inner.received.led());
}

#[test]
fn test_a_barely_begun_body_keeps_only_its_first_bytes() {
    let server = still(LIMIT);
    let (mut st, mut peer) = pair();
    peer.write_all(&post("/upload", 1 << 20, 10)).expect("send");
    while st.leftover.is_empty() {
        assert!(matches!(
            server.inner.fill(&mut st, Instant::now()),
            Filled::More
        ));
    }

    assert!(st.leftover.capacity() <= RECEIVE_FIRST);
    assert_eq!(server.inner.received.bytes(), 0);
}

#[test]
fn test_a_body_under_way_keeps_its_buffer_and_is_counted_whole() {
    let server = still(1 << 20);
    let (mut st, mut peer) = pair();
    let raw = post("/upload", 1 << 20, 5000);
    peer.write_all(&raw).expect("send");
    while st.leftover.len() < raw.len() {
        assert!(matches!(
            server.inner.fill(&mut st, Instant::now()),
            Filled::More
        ));
    }

    let capacity = st.leftover.capacity();
    assert!(capacity >= raw.len() + RECEIVE_STEP, "{capacity}");
    assert_eq!(server.inner.received.bytes(), capacity - RECEIVE_FIRST);
    drop(st);
    assert_eq!(server.inner.received.bytes(), 0);
}

#[test]
fn test_a_short_head_above_the_limit_never_outgrows_the_first_bytes() {
    let server = still(0);
    let (mut st, mut peer) = pair();
    st.leftover = head("GET", "/", &format!("X-Pad: {}\r\n", "p".repeat(3000)));
    st.leftover.truncate(3000);
    st.leftover.shrink_to_fit();
    st.stage = Stage::Head(Heading::default());
    peer.write_all(&[b'p'; 8000]).expect("send");
    while st.leftover.len() < RECEIVE_FIRST {
        server.inner.fill(&mut st, Instant::now());
    }

    assert_eq!(st.leftover.len(), RECEIVE_FIRST);
    assert_eq!(st.leftover.capacity(), RECEIVE_FIRST);
    assert!(matches!(
        server.inner.fill(&mut st, Instant::now()),
        Filled::Held
    ));
}

fn receive(server: &Server, st: &mut ConnState, peer: &mut TcpStream, piece: &[u8]) {
    let want = st.leftover.len() + piece.len();
    peer.write_all(piece).expect("send");
    while st.leftover.len() < want {
        assert!(matches!(
            server.inner.fill(st, Instant::now()),
            Filled::More
        ));
    }
}

#[test]
fn test_a_body_counts_at_most_four_times_what_was_sent() {
    let raw = post("/upload", 1 << 20, 64 << 10);
    for size in [
        4097,
        8 << 10,
        16 << 10,
        (16 << 10) + 1,
        20_481,
        32 << 10,
        (32 << 10) + 1,
        64 << 10,
    ] {
        for piece in [size, 1000] {
            let server = still(1 << 20);
            let (mut st, mut peer) = pair();
            peer.set_nodelay(true).expect("no delay");
            for part in raw[..size].chunks(piece) {
                receive(&server, &mut st, &mut peer, part);
            }
            let counted = server.inner.received.bytes();
            assert_eq!(counted, st.leftover.capacity() - RECEIVE_FIRST);
            assert!(
                counted <= 4 * size,
                "{size} sent by {piece}: {counted} counted"
            );
        }
    }
}

#[test]
fn test_a_long_body_in_pieces_seldom_moves_its_buffer() {
    let server = still(16 << 20);
    let (mut st, mut peer) = pair();
    peer.set_nodelay(true).expect("no delay");
    let raw = post("/upload", 1 << 20, 600 << 10);
    let mut moves = 0;
    let mut capacity = 0;
    for part in raw.chunks(2000) {
        receive(&server, &mut st, &mut peer, part);
        if st.leftover.len() > RECEIVE_EXACT {
            moves += usize::from(st.leftover.capacity() != capacity);
        }
        capacity = st.leftover.capacity();
    }
    assert!(moves <= 6, "{moves}");
}

#[test]
fn test_other_requests_are_served_while_a_large_body_is_still_on_its_way() {
    let s = Running::start();
    let size = 4 * LIMIT;
    let mut large = s.send(&post("/large", size, 3 * LIMIT));
    wait_for("the large body is read past the limit", || {
        s.server.inner.received.led() && s.held() == 0 && s.bytes() == 0
    });

    for _ in 0..3 {
        let mut conn = s.send(&post("/other", BODY, BODY));
        assert_eq!(read_reply(&mut conn), (200, format!("/other|{BODY}")));
    }
    assert!(s.server.inner.received.led());
    assert_eq!(s.served(), ["/other", "/other", "/other"]);

    large.write_all(&vec![b'x'; LIMIT]).expect("send the rest");
    assert_eq!(read_reply(&mut large), (200, format!("/large|{size}")));
    s.wait_empty();
}

#[test]
fn test_little_is_kept_behind_an_answer_sent_in_part() {
    let long = format!("X-Pad: {}\r\n", "p".repeat(10_000));
    let longer = format!("X-Pad: {}\r\n", "p".repeat(40_000));
    let sized = format!("Content-Length: {BODY}\r\n");
    let chunked = "Transfer-Encoding: chunked\r\nConnection: close\r\n";
    let chunked_open = "Transfer-Encoding: chunked\r\n";
    let pieces = [b"1400\r\n", &[b'x'; 5120][..], b"\r\n0\r\n\r\n"].concat();
    for (extra, body) in [
        (long.as_str(), Vec::new()),
        (longer.as_str(), Vec::new()),
        (sized.as_str(), vec![b'x'; BODY]),
        (chunked, pieces.clone()),
        (chunked_open, pieces),
    ] {
        let s = Running::with(|cfg| cfg.write_timeout = Duration::from_secs(60));
        let mut raw = head("POST", "/big", extra);
        raw.extend_from_slice(&body);
        raw.resize(raw.len() + 40_000, b'n');
        let conn = s.send(&raw);
        wait_for("the answer waits for its reader", || {
            s.server.path_view().writing == 1
        });
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(s.bytes(), 0, "{}", &extra[..20]);
        drop(conn);
        s.wait_empty();
    }
}

#[test]
fn test_what_follows_a_request_is_kept_in_a_buffer_of_its_size() {
    let (mut st, _peer) = pair();
    let mut br = BufReader::with_capacity(
        2600,
        PrefixReader::new(vec![b'x'; 3100], None, st.inner.clone()),
    );
    let mut one = [0u8; 1];
    assert_eq!(br.read(&mut one).expect("read"), 1);

    st.keep_rest(&mut br);
    assert_eq!(st.leftover.len(), 3099);
    assert_eq!(st.leftover.capacity(), 3099);
}

#[test]
fn test_a_resumed_request_leads_only_without_room() {
    let server = still(LIMIT);
    let inner = &server.inner;
    for crowded in [false, true] {
        *inner.poller.lock() = Some(Arc::new(Poller::new().expect("poller")));
        let mut hold = ReceivedHold::new(inner.received.clone());
        hold.resize(if crowded { LIMIT } else { 0 });
        let (mut st, _peer) = pair();
        st.leftover = post("/body", BODY, 100);
        st.stage = Stage::Head(Heading::default());
        inner.resumed(st);
        assert_eq!(inner.received.led(), crowded);
        *inner.poller.lock() = None;
        assert!(!inner.received.led());
    }
}

#[test]
fn test_a_released_buffer_is_no_longer_counted() {
    let server = still(LIMIT);
    let (mut st, _peer) = pair();
    st.leftover = vec![b'x'; BODY];
    server.inner.count_received(&mut st);
    assert_eq!(server.inner.received.bytes(), BODY - RECEIVE_FIRST);
    st.leftover = Vec::new();
    server.inner.count_received(&mut st);
    assert_eq!(server.inner.received.bytes(), 0);
}

#[test]
fn test_a_request_of_exactly_the_first_bytes_is_served_above_the_limit() {
    let s = Running::start();
    let _full = s.fill();
    let length = RECEIVE_FIRST - post("/exact", 1000, 0).len();
    let raw = post("/exact", length, length);
    assert_eq!(raw.len(), RECEIVE_FIRST);

    let mut conn = s.send(&raw[..2000]);
    std::thread::sleep(Duration::from_millis(50));
    conn.write_all(&raw[2000..]).expect("send the rest");
    assert_eq!(read_reply(&mut conn), (200, format!("/exact|{length}")));
}

#[test]
fn test_a_short_chunked_body_in_pieces_is_served_above_the_limit() {
    let s = Running::start();
    let _full = s.fill();
    let mut conn = s.send(&head("POST", "/chunks", "Transfer-Encoding: chunked\r\n"));
    for piece in ["5\r\nhel", "lo\r\n", "0\r\n\r\n"] {
        std::thread::sleep(Duration::from_millis(30));
        conn.write_all(piece.as_bytes()).expect("send a piece");
    }
    assert_eq!(read_reply(&mut conn), (200, "/chunks|5".to_string()));
}

#[test]
fn test_a_waiting_chunked_request_gets_its_interim_answer_only_once_there_is_room() {
    let s = Running::start();
    let full = s.fill();
    let extra = "Expect: 100-continue\r\nTransfer-Encoding: chunked\r\n";
    let mut conn = s.send(&head("POST", "/expect", extra));

    s.wait_held(1);
    assert!(silent(&conn, Duration::from_millis(300)));

    drop(full);
    let mut got = [0u8; CONTINUE.len()];
    conn.read_exact(&mut got).expect("the interim answer");
    assert_eq!(got, CONTINUE);
    conn.write_all(b"5\r\nhello\r\n0\r\n\r\n")
        .expect("send the body");
    assert_eq!(read_reply(&mut conn), (200, "/expect|5".to_string()));
}

#[test]
fn test_an_unsupported_transfer_encoding_is_refused_at_once_above_the_limit() {
    let s = Running::start();
    let _full = s.fill();
    for extra in [
        "Transfer-Encoding: gzip\r\n",
        "Transfer-Encoding: identity\r\n",
        "Transfer-Encoding: identity\r\nContent-Length: 5\r\n",
        "Transfer-Encoding: identity\r\nTransfer-Encoding: chunked\r\n",
        "Transfer-Encoding: chunked\r\nTransfer-Encoding: identity\r\n",
    ] {
        let extra = format!("Expect: 100-continue\r\n{extra}");
        let mut conn = s.send(&head("POST", "/expect", &extra));
        let mut raw = Vec::new();
        conn.read_to_end(&mut raw).expect("read until the end");
        assert_eq!(
            without_date(&raw),
            "HTTP/1.1 400 Bad Request\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: 11\r\nConnection: close\r\n\r\nbad request",
            "{extra:?}"
        );
    }
    assert!(s.served().is_empty());
}

#[test]
fn test_a_space_before_a_colon_is_refused_at_once_above_the_limit() {
    let s = Running::start();
    let _full = s.fill();
    for extra in [
        "Expect: 100-continue\r\nContent-Length : 5\r\n",
        "Content-Length : 5\r\nExpect: 100-continue\r\nContent-Length: 5\r\n",
        "Expect: 100-continue\r\nTransfer-Encoding : chunked\r\n",
        "Expect: 100-continue\r\nTransfer-Encoding: chunked\r\nX-Foo  : 1\r\n",
        "Expect : 100-continue\r\nContent-Length: 5\r\n",
    ] {
        let mut conn = s.send(&head("POST", "/expect", extra));
        let mut raw = Vec::new();
        conn.read_to_end(&mut raw).expect("read until the end");
        assert_eq!(
            without_date(&raw),
            "HTTP/1.1 400 Bad Request\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: 11\r\nConnection: close\r\n\r\nbad request",
            "{extra:?}"
        );
    }
    assert!(s.served().is_empty());
}

#[test]
fn test_a_worker_wakes_the_poller_only_for_the_request_that_led() {
    let server = still(LIMIT);
    let inner = &server.inner;
    let poller = Arc::new(Poller::new().expect("poller"));
    *inner.poller.lock() = Some(poller.clone());
    for led in [false, true] {
        let (mut st, _peer) = pair();
        st.leftover = post("/body", BODY, BODY);
        inner.count_received(&mut st);
        if led {
            inner.hold_of(&mut st).lead();
        }
        inner.run_conn(
            st,
            &Turn {
                expired: true,
                reserve: false,
            },
        );
        assert_eq!(poller.woken(), led);
        assert_eq!(inner.received.bytes(), 0);
        assert!(!inner.received.led());
    }
}

#[test]
fn test_requests_that_lead_in_turn_follow_each_other_without_pauses() {
    const CLIENTS: usize = 30;
    let s = Running::start();
    let full = s.fill();
    let mut conns: Vec<_> = (0..CLIENTS)
        .map(|_| s.send(&post("/turn", BODY, BODY)))
        .collect();
    s.wait_held(CLIENTS);

    let [_crowd, first] = full;
    let from = Instant::now();
    drop(first);
    for conn in &mut conns {
        assert_eq!(read_reply(conn), (200, format!("/turn|{BODY}")));
    }
    let took = from.elapsed();
    assert!(took < Duration::from_millis(1500), "{took:?}");
}

#[test]
fn test_a_long_head_in_pieces_fills_its_buffer_before_a_larger_one() {
    let server = still(1 << 20);
    let (mut st, mut peer) = pair();
    peer.set_nodelay(true).expect("no delay");
    let raw = head("GET", "/", &format!("X-Pad: {}\r\n", "p".repeat(12_000)));
    receive(&server, &mut st, &mut peer, &raw[..4500]);
    for part in raw[4500..8000].chunks(500) {
        receive(&server, &mut st, &mut peer, part);
        assert_eq!(st.leftover.capacity(), 2 * RECEIVE_FIRST);
    }
    receive(&server, &mut st, &mut peer, &raw[8000..8500]);
    assert_eq!(st.leftover.capacity(), 3 * RECEIVE_FIRST);
}

#[test]
fn test_nothing_is_counted_while_a_refusal_is_written() {
    let total: Arc<OnceLock<Arc<Received>>> = Arc::new(OnceLock::new());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (t, counts) = (total.clone(), seen.clone());
    let mut cfg = ServerConfig::new(handler(|_| {}));
    cfg.workers = 1;
    cfg.observe_path = Some(Arc::new(move |_| {
        counts.lock().extend(t.get().map(|r| (r.bytes(), r.led())));
    }));
    let server = limited(cfg, LIMIT);
    let inner = &server.inner;
    assert!(total.set(inner.received.clone()).is_ok());
    for led in [false, true] {
        let (mut st, _peer) = pair();
        st.leftover = post("/body", BODY, BODY);
        inner.count_received(&mut st);
        if led {
            inner.hold_of(&mut st).lead();
        }
        inner.run_conn(
            st,
            &Turn {
                expired: true,
                reserve: false,
            },
        );
    }
    assert_eq!(*seen.lock(), [(0, false), (0, false)]);
}

#[test]
fn test_a_short_chunked_body_above_the_limit_never_outgrows_the_first_bytes() {
    let server = still(0);
    let (mut st, mut peer) = pair();
    let mut raw = head("POST", "/", "Transfer-Encoding: chunked\r\n");
    raw.extend_from_slice(b"4000\r\n");
    peer.write_all(&raw).expect("send");
    while st.leftover.len() < raw.len() {
        server.inner.fill(&mut st, Instant::now());
    }
    peer.write_all(&[b'x'; 12_000]).expect("send more");
    while st.leftover.len() < RECEIVE_FIRST {
        server.inner.fill(&mut st, Instant::now());
    }

    assert_eq!(st.leftover.len(), RECEIVE_FIRST);
    assert_eq!(st.leftover.capacity(), RECEIVE_FIRST);
    assert!(matches!(
        server.inner.fill(&mut st, Instant::now()),
        Filled::Held
    ));
}

#[test]
fn test_waiting_requests_that_come_back_together_are_all_queued_and_served() {
    const CLIENTS: usize = 100;
    const SIZE: usize = 5 << 10;
    let s = Running::with_limit(1 << 20, |_| {});
    let mut busy = s.block();
    let full = s.fill();
    let mut conns: Vec<_> = (0..CLIENTS)
        .map(|i| s.send(&post(&format!("/{i}"), SIZE, SIZE)))
        .collect();
    s.wait_held(CLIENTS);
    assert_eq!(s.queued(), 0);

    drop(full);
    wait_for("the requests are queued", || s.queued() == CLIENTS);
    assert!(s.queued() > crate::httpd::workers::HTTP_QUEUE_PER_WORKER);
    assert_eq!(s.held(), 0);
    s.open.store(true, Ordering::SeqCst);
    assert_eq!(read_reply(&mut busy).0, 200);
    for (i, conn) in conns.iter_mut().enumerate() {
        assert_eq!(read_reply(conn), (200, format!("/{i}|{SIZE}")));
    }
    s.wait_empty();
}

#[test]
fn test_a_chunked_body_finished_by_the_worker_keeps_little_of_what_follows() {
    const MAX: usize = 20 << 10;
    let s = Running::with_limit(1 << 20, |cfg| {
        cfg.write_timeout = Duration::from_secs(60);
        cfg.max_request_body_size = MAX;
    });
    let mut raw = head("POST", "/big", "Transfer-Encoding: chunked\r\n");
    for _ in 0..MAX {
        raw.extend_from_slice(b"1\r\nx\r\n");
    }
    raw.extend_from_slice(b"0\r\n\r\n");
    raw.resize(raw.len() + 40_000, b'n');
    let conn = s.send(&raw);
    wait_for("the answer waits for its reader", || {
        s.server.path_view().writing == 1
    });
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(s.bytes(), 0);
    assert_eq!(s.served(), vec!["/big".to_string()]);
    drop(conn);
    s.wait_empty();
}

#[test]
fn test_waiting_requests_that_come_back_to_a_full_queue_are_refused_like_new_ones() {
    const QUEUED: usize = crate::httpd::workers::HTTP_QUEUE_PER_WORKER;
    let s = Running::start();
    let mut busy = s.block();
    let mut queued: Vec<_> = (0..QUEUED)
        .map(|i| s.send(head("GET", &format!("/q{i}"), "").as_slice()))
        .collect();
    wait_for("the queue is full", || s.queued() == QUEUED);
    std::thread::sleep(Duration::from_millis(150));
    let full = s.fill();
    let mut waiting: Vec<_> = (0..3)
        .map(|i| s.send(&post(&format!("/w{i}"), BODY, BODY)))
        .collect();
    s.wait_held(3);

    drop(full);
    for conn in &mut waiting {
        let (status, _) = read_reply(conn);
        assert_eq!(status, 503);
        let mut rest = Vec::new();
        conn.read_to_end(&mut rest).expect("the close");
        assert!(rest.is_empty());
    }
    s.open.store(true, Ordering::SeqCst);
    assert_eq!(read_reply(&mut busy).0, 200);
    for (i, conn) in queued.iter_mut().enumerate() {
        assert_eq!(read_reply(conn), (200, format!("/q{i}|0")));
    }
    s.wait_empty();
}

fn held_lines(held: u64) -> usize {
    if !log::buffer_enabled() {
        log::configure(&log::Options {
            level: "info".to_string(),
            format: "text".to_string(),
            buffer_lines: 10_000,
        })
        .expect("log configured");
    }
    log::logs(&log::Query {
        min_level: log::Level::WARN,
        component: b"http".to_vec(),
        text: b"http requests held".to_vec(),
        limit: log::MAX_QUERY_LIMIT,
        ..log::Query::default()
    })
    .entries
    .iter()
    .filter(|e| {
        e.message == "http requests held, body memory full"
            && e.level == "WARN"
            && e.component == b"http"
            && matches!(e.attrs.get("held"), Some(log::AttrValue::Uint(n)) if *n == held)
            && e.attrs.contains_key("received_bytes")
    })
    .count()
}

#[test]
fn test_a_request_put_on_wait_is_reported_at_most_once_a_minute() {
    held_lines(0);
    let server = still(LIMIT);
    let start = Instant::now();
    for (held, after, logged) in [
        (7_001, 0, true),
        (7_002, 30, false),
        (7_003, 60, false),
        (7_004, 61, true),
        (7_005, 90, false),
    ] {
        let now = start + Duration::from_secs(after);
        assert_eq!(server.inner.note_held(held, now), logged, "{after} s");
        assert_eq!(held_lines(held as u64), usize::from(logged), "{after} s");
    }
}

#[test]
fn test_requests_put_on_wait_are_reported_once() {
    held_lines(0);
    let s = Running::start();
    assert!(s.server.inner.last_held_log.lock().is_none());
    let full = s.fill();
    let mut first = s.send(&post("/a", BODY, BODY));
    s.wait_held(1);
    wait_for("the wait is reported", || {
        s.server.inner.last_held_log.lock().is_some()
    });
    let reported = *s.server.inner.last_held_log.lock();
    assert!(reported.is_some());
    let mut second = s.send(&post("/b", BODY, BODY));
    s.wait_held(2);
    assert_eq!(*s.server.inner.last_held_log.lock(), reported);
    drop(full);
    assert_eq!(read_reply(&mut first), (200, format!("/a|{BODY}")));
    assert_eq!(read_reply(&mut second), (200, format!("/b|{BODY}")));
    assert_eq!(*s.server.inner.last_held_log.lock(), reported);
}

#[test]
fn test_requests_that_never_wait_are_not_reported() {
    let s = Running::start();
    for i in 0..4 {
        let mut conn = s.send(&post(&format!("/{i}"), BODY, BODY));
        assert_eq!(read_reply(&mut conn), (200, format!("/{i}|{BODY}")));
    }
    let full = s.fill();
    let mut short = s.send(&head("GET", "/short", ""));
    assert_eq!(read_reply(&mut short).0, 200);
    drop(full);
    assert_eq!(s.held(), 0);
    assert!(s.server.inner.last_held_log.lock().is_none());
}

#[test]
fn test_a_head_received_byte_by_byte_is_parsed_once_its_lines_can_end() {
    let server = still(0);
    let mut raw = b"\r\n\r\nGET /h HTTP/1.1\r\n".to_vec();
    for i in 0..200 {
        raw.extend_from_slice(format!("X-{i}: v\r\n").as_bytes());
    }
    raw.extend_from_slice(b"\r\n");
    let (mut st, _peer) = pair();
    st.stage = Stage::Head(Heading::default());
    for (i, &b) in raw.iter().enumerate() {
        st.leftover.push(b);
        let verdict = server.inner.frame(&mut st);
        if i + 1 < raw.len() {
            assert_eq!(verdict, Verdict::More, "{i}");
            let Stage::Head(h) = st.stage else {
                panic!("{i} {:?}", st.stage);
            };
            assert_eq!(h.searched, i + 1);
            assert!(h.parsed <= 1, "{i} {}", h.parsed);
        } else {
            assert_eq!(verdict, Verdict::Go);
        }
    }
    assert_eq!(st.stage, Stage::Ready);

    let (mut st, _peer) = pair();
    for &b in b"BAD\r" {
        st.leftover.push(b);
        assert_eq!(server.inner.frame(&mut st), Verdict::More);
    }
    st.leftover.push(b'\n');
    assert_eq!(server.inner.frame(&mut st), Verdict::Go);
}

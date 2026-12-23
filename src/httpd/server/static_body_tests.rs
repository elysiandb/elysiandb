use std::io::Read;
use std::sync::OnceLock;

use super::interim_tests::{pair, without_date};
use super::shed_tests::{fill, pending, serving_with};
use super::*;

const LARGE: usize = 16 << 20;
const BUFFER: usize = 64 << 10;
const ROOM: usize = 256 << 20;

fn text() -> &'static [u8] {
    static TEXT: OnceLock<Vec<u8>> = OnceLock::new();
    TEXT.get_or_init(|| (0..LARGE).map(|i| b'0' + (i % 73) as u8).collect())
}

fn answer(ctx: &mut RequestCtx) {
    let path = String::from_utf8_lossy(ctx.path()).into_owned();
    let mut parts = path.split('/').skip(1);
    let kind = parts.next().unwrap_or_default();
    let length = parts.next().and_then(|n| n.parse().ok()).unwrap_or(0);
    let status = parts.next().and_then(|n| n.parse().ok()).unwrap_or(200);
    let body = &text()[..length];
    match kind {
        "copied" => ctx.set_body(body),
        _ => ctx.set_static_body(body),
    }
    if ctx.request.header.peek("Authorization") == b"yes" {
        ctx.set_authenticated();
    }
    ctx.set_status_code(status);
}

struct Serving {
    server: Server,
    thread: Option<std::thread::JoinHandle<io::Result<()>>>,
}

impl Serving {
    fn with(room: usize, write_timeout: Duration) -> Serving {
        let (server, thread) = serving_with(|cfg| {
            cfg.handler = handler(answer);
            cfg.max_pending_write_bytes = room;
            cfg.write_timeout = write_timeout;
            cfg.write_buffer_size = BUFFER;
        });
        Serving {
            server,
            thread: Some(thread),
        }
    }

    fn start() -> Serving {
        Serving::with(ROOM, Duration::from_secs(60))
    }

    fn inner(&self) -> &Arc<ServerInner> {
        &self.server.inner
    }

    fn run(&self, mut st: ConnState, request: &[u8]) {
        st.leftover = request.to_vec();
        st.stage = Stage::Ready;
        self.inner().open.fetch_add(1, Ordering::SeqCst);
        self.inner().run_conn(
            st,
            &Turn {
                expired: false,
                reserve: false,
            },
        );
    }

    fn wait_pending(&self, want: (usize, i64)) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while pending(self.inner()) != want {
            assert!(
                Instant::now() < deadline,
                "{:?} instead of {want:?}",
                pending(self.inner())
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

impl Drop for Serving {
    fn drop(&mut self) {
        let _ = self.server.shutdown_with_timeout(Duration::from_secs(5));
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn request(method: &str, path: &str, extra: &str) -> Vec<u8> {
    format!("{method} {path} HTTP/1.1\r\nHost: h\r\n{extra}\r\n").into_bytes()
}

fn last(path: &str) -> Vec<u8> {
    request("GET", path, "Connection: close\r\n")
}

fn read_all(peer: &mut TcpStream) -> Vec<u8> {
    let mut all = Vec::new();
    peer.read_to_end(&mut all)
        .expect("the answer, then the end");
    all
}

fn expected(length: usize) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{}",
        String::from_utf8_lossy(&text()[..length])
    )
}

fn head_length(raw: &[u8]) -> usize {
    raw.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|at| at + 4)
        .expect("the end of the head")
}

#[test]
fn test_a_static_body_gives_the_same_answer_as_a_copied_one() {
    let s = Serving::start();
    for length in [
        0,
        1,
        1000,
        BUFFER - 200,
        BUFFER - 1,
        BUFFER,
        BUFFER + 1,
        LARGE,
    ] {
        for method in ["GET", "HEAD"] {
            for status in [200, 204, 304, 404] {
                let mut answers = ["static", "copied"].map(|kind| {
                    let (st, mut peer) = pair();
                    let reader = std::thread::spawn(move || read_all(&mut peer));
                    let path = format!("/{kind}/{length}/{status}");
                    s.run(st, &request(method, &path, "Connection: close\r\n"));
                    without_date(&reader.join().expect("the reader"))
                });
                let copied = std::mem::take(&mut answers[1]);
                assert!(answers[0] == copied, "{method} {length} {status}");
                if method == "GET" && status == 200 && length > 0 {
                    assert!(copied == expected(length), "{length}");
                }
            }
        }
    }
    s.wait_pending((0, 0));
}

#[test]
fn test_a_static_body_sent_in_part_reserves_nothing_and_is_sent_whole() {
    let s = Serving::start();
    let (st, mut peer) = pair();
    s.run(st, &last(&format!("/static/{LARGE}")));

    assert_eq!(pending(s.inner()), (0, 1));
    assert_eq!(s.server.path_view().writing, 1);
    assert!(without_date(&read_all(&mut peer)) == expected(LARGE));
    s.wait_pending((0, 0));
}

#[test]
fn test_a_copied_body_sent_in_part_is_still_reserved() {
    let s = Serving::start();
    let (st, mut peer) = pair();
    s.run(st, &last(&format!("/copied/{LARGE}")));

    let (bytes, writes) = pending(s.inner());
    assert!(bytes > 0 && bytes < LARGE, "{bytes}");
    assert_eq!(writes, 1);
    let all = read_all(&mut peer);
    assert!(without_date(&all) == expected(LARGE));
    s.wait_pending((0, 0));
}

#[test]
fn test_the_next_requests_are_answered_after_a_static_body_sent_in_part() {
    let s = Serving::start();
    let (st, mut peer) = pair();
    let mut requests = request("GET", &format!("/static/{LARGE}"), "");
    requests.extend_from_slice(&request("GET", &format!("/static/{}", LARGE - 1), ""));
    requests.extend_from_slice(&last("/copied/10"));
    s.run(st, &requests);
    assert_eq!(pending(s.inner()), (0, 1));

    let all = read_all(&mut peer);
    let mut rest = all.as_slice();
    for length in [LARGE, LARGE - 1, 10] {
        assert!(rest.starts_with(b"HTTP/1.1 200 OK\r\n"), "{length}");
        let (_, from) = rest.split_at(head_length(rest));
        let (body, next) = from.split_at(length);
        assert!(body == &text()[..length], "{length}");
        rest = next;
    }
    assert!(rest.is_empty());
    s.wait_pending((0, 0));
}

#[test]
fn test_only_the_unsent_head_is_reserved_before_a_static_body() {
    let s = Serving::start();
    for length in [1000, LARGE] {
        let mut seen = false;
        for _ in 0..10 {
            let (st, mut peer) = pair();
            let filler = fill(&st);
            s.run(st, &last(&format!("/static/{length}")));
            let (bytes, writes) = pending(s.inner());

            let all = read_all(&mut peer);
            let got = &all[filler..];
            assert!(all[..filler].iter().all(|&b| b == b'x'));
            assert!(without_date(got) == expected(length), "{length}");
            s.wait_pending((0, 0));
            if bytes > 0 {
                assert_eq!(writes, 1);
                assert!(bytes <= head_length(got), "{bytes}");
                seen = true;
                break;
            }
        }
        assert!(seen, "the head never had to wait for the socket");
    }
}

#[test]
fn test_nothing_stays_counted_when_the_reader_of_a_static_body_leaves() {
    let s = Serving::start();
    let (st, peer) = pair();
    s.run(st, &last(&format!("/static/{LARGE}")));
    assert_eq!(pending(s.inner()), (0, 1));

    drop(peer);
    s.wait_pending((0, 0));
}

#[test]
fn test_a_static_body_left_unsent_ends_at_the_longer_of_its_two_delays() {
    let (server, thread) = serving_with(|cfg| {
        cfg.handler = handler(answer);
        cfg.max_pending_write_bytes = ROOM;
        cfg.write_timeout = Duration::from_secs(1);
        cfg.write_buffer_size = BUFFER;
        cfg.stall_window = Duration::from_secs(2);
    });
    let s = Serving {
        server,
        thread: Some(thread),
    };
    let (st, mut peer) = pair();
    let conn = st.inner.clone();
    let from = Instant::now();
    s.run(st, &last(&format!("/static/{LARGE}")));
    assert_eq!(pending(s.inner()), (0, 1));

    s.wait_pending((0, 0));
    assert!(from.elapsed() >= Duration::from_secs(2));
    assert!(conn.is_closed());
    assert!(read_all(&mut peer).len() < LARGE);
}

#[test]
fn test_a_static_body_is_sent_whole_without_room_to_reserve() {
    let s = Serving::with(0, Duration::from_secs(60));
    let (st, mut peer) = pair();
    s.run(st, &last(&format!("/static/{LARGE}")));
    assert_eq!(pending(s.inner()), (0, 1));
    assert!(without_date(&read_all(&mut peer)) == expected(LARGE));
    s.wait_pending((0, 0));
}

#[test]
fn test_a_worker_writes_the_head_and_the_static_body_without_room_to_reserve() {
    let s = Serving::with(0, Duration::from_secs(60));
    for length in [1000, LARGE] {
        let mut seen = false;
        for _ in 0..10 {
            let (st, mut peer) = pair();
            st.inner.send_whole(true);
            let filler = fill(&st);
            st.inner.send_whole(false);
            let asked = request(
                "GET",
                &format!("/static/{length}"),
                "Connection: close\r\nAuthorization: yes\r\n",
            );
            let all = std::thread::scope(|scope| {
                let worker = scope.spawn(|| s.run(st, &asked));
                std::thread::sleep(Duration::from_millis(200));
                seen = !worker.is_finished() && pending(s.inner()) == (0, 0);
                read_all(&mut peer)
            });
            assert!(without_date(&all[filler..]) == expected(length), "{length}");
            s.wait_pending((0, 0));
            if seen {
                break;
            }
        }
        assert!(seen, "the worker never had to wait for the socket");
    }
}

#[test]
fn test_a_small_answer_waits_when_no_room_and_no_place_are_left() {
    let s = Serving::with(0, Duration::from_secs(60));
    let mut places = Vec::new();
    while let Some(place) = s.inner().take_place(Long::List, None) {
        places.push(place);
    }
    assert!(!places.is_empty());
    let small = || {
        let total = s.inner().small_bytes.lock();
        (total.bytes, total.writes)
    };
    let asked = request(
        "GET",
        &format!("/copied/{SEND_BLOCK}"),
        "Connection: close\r\nAuthorization: yes\r\n",
    );
    let mut seen = false;
    for _ in 0..10 {
        let (st, mut peer) = pair();
        st.inner.send_whole(true);
        let filler = fill(&st);
        st.inner.send_whole(false);
        s.run(st, &asked);
        let (bytes, writes) = small();
        let writing = s.server.path_view().writing;
        let unchanged = small() == (bytes, writes);

        let all = read_all(&mut peer);
        assert!(without_date(&all[filler..]) == expected(SEND_BLOCK));
        let deadline = Instant::now() + Duration::from_secs(20);
        while small() != (0, 0) {
            assert!(Instant::now() < deadline, "{:?}", small());
            std::thread::sleep(Duration::from_millis(2));
        }
        s.wait_pending((0, 0));
        if bytes > 0 {
            assert_eq!(writes, 1);
            assert!(!unchanged || writing == 1, "{writing}");
            seen = true;
            break;
        }
    }
    assert!(seen, "the answer never had to wait for the socket");
}

#[test]
fn test_a_write_resumes_anywhere_in_the_head_or_the_static_body() {
    let server = Server::new(ServerConfig::new(handler(|_| {})));
    let inner = &server.inner;
    let whole = b"headbody";
    for sent in 0..=whole.len() {
        let (mut st, mut peer) = pair();
        st.out = Some(Pending {
            bytes: b"head".to_vec(),
            fixed: b"body",
            sent,
            close_after: true,
            rolling: true,
            timeout: Duration::from_secs(60),
            timing: Box::new(PendingTiming {
                times: PathTimes::default(),
                write_from: Instant::now(),
            }),
            _hold: inner.reserve(4).expect("room to write"),
            feed: None,
        });
        inner.flush_pending(st);
        assert_eq!(read_all(&mut peer), &whole[sent..], "{sent}");
        assert_eq!(pending(inner), (0, 0));
    }
}

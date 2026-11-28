use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use elysiandb::httpd::{RequestCtx, Server, ServerConfig, bind_tcp4, handler};
use elysiandb::memory;

const WRITE_TIMEOUT: Duration = Duration::from_millis(300);
const PAUSE: Duration = Duration::from_millis(150);
const PARTS: usize = 6;

struct Running {
    server: Server,
    addr: SocketAddr,
    thread: Option<JoinHandle<std::io::Result<()>>>,
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.server.shutdown_with_timeout(Duration::from_secs(5));
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn start(h: impl Fn(&mut RequestCtx) + Send + Sync + 'static) -> Running {
    let mut cfg = ServerConfig::new(handler(h));
    cfg.name = "ElysianDB".to_string();
    cfg.read_buffer_size = 64 << 10;
    cfg.write_buffer_size = 64 << 10;
    cfg.read_timeout = Duration::from_secs(5);
    cfg.write_timeout = WRITE_TIMEOUT;
    cfg.idle_timeout = Duration::from_secs(5);
    let ln = bind_tcp4("127.0.0.1:0").expect("bind");
    let addr = ln.local_addr().expect("local addr");
    let server = Server::new(cfg);
    let s = server.clone();
    let thread = thread::spawn(move || s.serve(ln));
    Running {
        server,
        addr,
        thread: Some(thread),
    }
}

#[test]
fn test_a_streamed_response_may_last_longer_than_the_write_timeout() {
    let _serial = crate::serial();
    let running = start(|ctx| {
        ctx.set_content_type("text/plain");
        ctx.set_body_stream_writer(|w| {
            for i in 0..PARTS {
                let _ = w.write_all(format!("part{i};").as_bytes());
                let _ = w.flush();
                thread::sleep(PAUSE);
            }
        });
    });

    let mut conn = TcpStream::connect(running.addr).expect("connect");
    conn.set_read_timeout(Some(Duration::from_secs(10)))
        .expect("read timeout");
    conn.write_all(b"GET /stream HTTP/1.1\r\nHost: h\r\nConnection: close\r\n\r\n")
        .expect("request");
    let mut out = Vec::new();
    let _ = conn.read_to_end(&mut out);
    let text = String::from_utf8_lossy(&out);

    assert!(text.starts_with("HTTP/1.1 200 OK\r\n"), "{text}");
    for i in 0..PARTS {
        assert!(
            text.contains(&format!("part{i};")),
            "part {i} missing in {text}"
        );
    }
    assert!(text.ends_with("0\r\n\r\n"), "{text}");
}

#[test]
fn test_a_request_body_is_stored_as_it_arrives() {
    let _serial = crate::serial();
    let running = start(|ctx| {
        let n = ctx.post_body().len();
        ctx.set_body_string(n.to_string());
    });

    let declared = 4 << 20;
    let mut conn = TcpStream::connect(running.addr).expect("connect");
    conn.set_read_timeout(Some(Duration::from_secs(10)))
        .expect("read timeout");
    let before = memory::allocated();
    conn.write_all(
        format!(
            "POST /body HTTP/1.1\r\nHost: h\r\nConnection: close\r\nExpect: 100-continue\r\nContent-Length: {declared}\r\n\r\n"
        )
        .as_bytes(),
    )
    .expect("head");
    let mut cont = [0u8; 25];
    conn.read_exact(&mut cont).expect("continue");
    assert_eq!(&cont, b"HTTP/1.1 100 Continue\r\n\r\n");
    conn.write_all(&[b'x'; 1024]).expect("first bytes");
    thread::sleep(Duration::from_millis(200));
    let grown = memory::allocated() - before;
    assert!(grown < (declared as i64) / 2, "{grown}");

    conn.write_all(&vec![b'x'; declared - 1024]).expect("rest");
    let mut out = Vec::new();
    let _ = conn.read_to_end(&mut out);
    let text = String::from_utf8_lossy(&out);
    assert!(text.starts_with("HTTP/1.1 200 OK\r\n"), "{text}");
    assert!(text.ends_with(&declared.to_string()), "{text}");
}

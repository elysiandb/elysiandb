#[path = "internal/tempdir.rs"]
mod tempdir;

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use elysiandb::boot;
use elysiandb::configuration::Config;
use elysiandb::globals;
use elysiandb::log;
use elysiandb::storage;

use tempdir::TempDir;

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap_or_else(|e| e.into_inner())).into_owned()
    }
}

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn test_a_stop_closes_idle_connections_at_once_and_ends_one_that_does_not_read() {
    let dir = TempDir::new();
    let mut cfg = Config::default();
    cfg.store.folder = dir.path().join("data").to_string_lossy().into_owned();
    cfg.store.shards = 4;
    cfg.server.tcp.enabled = true;
    cfg.server.tcp.host = "127.0.0.1".to_string();
    cfg.server.tcp.port = 0;
    cfg.log.level = "debug".to_string();
    cfg.log.format = "text".to_string();
    globals::set_config(Some(Arc::new(cfg.clone())));
    log::configure(&log::Options {
        level: cfg.log.level.clone(),
        format: cfg.log.format.clone(),
        ..log::Options::default()
    })
    .unwrap_or_else(|err| panic!("{err}"));
    let captured = Captured::default();
    log::set_output(Some(Box::new(captured.clone())), false);
    boot::init_db();
    std::thread::spawn(boot::init_tcp);
    let deadline = Instant::now() + Duration::from_secs(10);
    let addr = loop {
        if let Some(addr) = boot::tcp_listener_addr() {
            break addr;
        }
        assert!(Instant::now() < deadline, "{}", captured.text());
        std::thread::sleep(Duration::from_millis(10));
    };

    let connect = || TcpStream::connect(addr).unwrap_or_else(|err| panic!("{err}"));
    let silent = connect();
    let mut answered = connect();
    answered.write_all(b"PING\n").expect("ping");
    let mut pong = [0u8; 5];
    answered.read_exact(&mut pong).expect("pong");
    assert_eq!(&pong, b"PONG\n");
    let mut partial = connect();
    partial.write_all(b"PING").expect("partial line");

    let mut slow = connect();
    let mut set = b"SET big ".to_vec();
    set.extend(std::iter::repeat_n(b'x', 100_000));
    set.push(b'\n');
    slow.write_all(&set).expect("set");
    let mut ok = [0u8; 3];
    slow.read_exact(&mut ok).expect("answer");
    assert_eq!(&ok, b"OK\n");
    slow.write_all(&b"GET big\n".repeat(400)).expect("gets");
    let mut unread = vec![0u8; 100_000];
    let deadline = Instant::now() + Duration::from_secs(20);
    while !matches!(slow.peek(&mut unread), Ok(n) if n == unread.len()) {
        assert!(Instant::now() < deadline, "no answer to the GET lines");
        std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(Duration::from_millis(200));

    let start = Instant::now();
    let stopping = std::thread::spawn(|| boot::stop_tcp(Duration::from_secs(5)));
    for (name, mut conn) in [
        ("silent", silent),
        ("answered", answered),
        ("partial", partial),
    ] {
        let _ = conn.set_read_timeout(Some(Duration::from_secs(10)));
        let mut rest = Vec::new();
        match conn.read_to_end(&mut rest) {
            Ok(_) => assert!(rest.is_empty(), "{name}: {rest:?}"),
            Err(err) => panic!("{name}: {err}"),
        }
        assert!(start.elapsed() < Duration::from_secs(4), "{name}");
    }
    stopping.join().expect("stop");
    let drained = start.elapsed();
    let _ = slow.shutdown(Shutdown::Both);
    log::set_output(None, false);
    let _ = storage::close();

    let text = captured.text();
    assert!(
        (Duration::from_secs(4)..Duration::from_secs(10)).contains(&drained),
        "{drained:?}\n{text}"
    );
    assert!(!text.contains("msg=\"connection error\""), "{text}");
    let ended = text.find(
        "msg=\"connection ended\" component=tcp op=flush remote_addr=127.0.0.1 err=\"Broken pipe (os error 32)\"",
    );
    let ended = ended.unwrap_or_else(|| panic!("{text}"));
    assert!(
        text[ended..].contains("msg=\"connection closed\" component=tcp remote_addr=127.0.0.1"),
        "{text}"
    );
}

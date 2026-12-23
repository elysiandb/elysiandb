use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use elysiandb::boot;
use elysiandb::gocompat::json::{self, Map, Value};
use elysiandb::httpd::{RequestCtx, Server, handler};
use elysiandb::log::{self, Options};
use elysiandb::transport::http::observe;

use crate::long_transfers::Running;

const WORKERS: usize = 16;

#[derive(Default)]
struct Hold {
    entered: AtomicUsize,
    open: AtomicBool,
}

struct Release(Arc<Hold>);

impl Drop for Release {
    fn drop(&mut self) {
        self.0.open.store(true, Ordering::SeqCst);
    }
}

#[derive(Clone, Default)]
struct Captured(Arc<StdMutex<Vec<u8>>>);

impl Captured {
    fn text(&self) -> String {
        let written = self.0.lock().unwrap_or_else(|p| p.into_inner());
        String::from_utf8_lossy(&written).into_owned()
    }
}

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct RestoreLog;

impl Drop for RestoreLog {
    fn drop(&mut self) {
        log::set_output(None, false);
        let _ = log::configure(&Options::default());
    }
}

fn holding_server(hold: Arc<Hold>) -> Server {
    let mut cfg = boot::new_http_server().config().clone();
    cfg.workers = WORKERS;
    let inner = cfg.handler.clone();
    cfg.handler = handler(move |ctx: &mut RequestCtx| {
        if ctx.request.header.request_uri() != b"/hold" {
            return inner(ctx);
        }
        hold.entered.fetch_add(1, Ordering::SeqCst);
        while !hold.open.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
        ctx.set_body_string("held");
    });
    Server::new(cfg)
}

fn metric_value(s: &Running, name: &str) -> f64 {
    let answer = read_all(&mut s.get("/metrics"));
    assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");
    let prefix = format!("{name} ");
    answer
        .lines()
        .find_map(|line| line.strip_prefix(&prefix))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| panic!("{name} is missing:\n{answer}"))
}

fn read_all(conn: &mut TcpStream) -> String {
    let mut out = Vec::new();
    let _ = conn.read_to_end(&mut out);
    String::from_utf8_lossy(&out).into_owned()
}

fn log_lines(log: &str, msg: &str) -> Vec<Map> {
    log.lines()
        .filter_map(|line| match json::unmarshal_value(line.as_bytes()) {
            Ok(Value::Object(ref m)) => Some(m.clone()),
            _ => None,
        })
        .filter(|m| m.get("msg") == Some(&Value::String(msg.to_string())))
        .collect()
}

fn field(m: &Map, key: &str) -> String {
    match m.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Int(n)) => n.to_string(),
        other => format!("{other:?}"),
    }
}

#[test]
fn test_an_overloaded_server_counts_its_refusals_and_logs_abandoned_reads() {
    let _setup = crate::hook::setup_with(|cfg| {
        cfg.security.authentication.enabled = false;
        cfg.monitoring.prometheus.enabled = true;
        cfg.log.access_log = true;
    });
    let _restore = RestoreLog;
    log::configure(&Options {
        level: "info".to_string(),
        format: "json".to_string(),
        ..Options::default()
    })
    .expect("configure the log");
    let captured = Captured::default();
    log::set_output(Some(Box::new(captured.clone())), false);
    observe::reset_throttles();

    let hold = Arc::new(Hold::default());
    let s = Running::serve(holding_server(hold.clone()));
    let release = Release(hold.clone());
    let books: Vec<String> = (0..100)
        .map(|i| format!(r#"{{"id":"b{i}","title":"title {i}"}}"#))
        .collect();
    let books = format!("[{}]", books.join(","));
    let seeded = read_all(&mut s.send(
        format!(
            "POST /api/books HTTP/1.1\r\nHost: h\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{books}",
            books.len()
        )
        .as_bytes(),
    ));
    assert!(seeded.starts_with("HTTP/1.1 200 "), "{seeded}");

    let failed = "elysiandb_http_requests_total{status_class=\"5xx\"}";
    let abandoned = "elysiandb_requests_abandoned_total";
    let failed_before = metric_value(&s, failed);
    let abandoned_before = metric_value(&s, abandoned);

    let mut holding: Vec<TcpStream> = (0..WORKERS).map(|_| s.get("/hold")).collect();
    let deadline = Instant::now() + Duration::from_secs(20);
    while hold.entered.load(Ordering::SeqCst) < WORKERS {
        assert!(
            Instant::now() < deadline,
            "every worker is held:\n{}",
            captured.text()
        );
        std::thread::sleep(Duration::from_millis(2));
    }

    let read = b"GET /api/books HTTP/1.1\r\nHost: h\r\n\r\n";
    let mut gone = s.send(b"GET /api/books?fields=title HTTP/1.1\r\nHost: h\r\n\r\n");
    gone.shutdown(Shutdown::Write)
        .unwrap_or_else(|e| panic!("{e}"));
    std::thread::sleep(Duration::from_millis(500));
    let mut waiting = s.send(read);
    std::thread::sleep(Duration::from_secs(2));
    let mut late = s.send(read);
    let refused = read_all(&mut late);
    assert!(refused.starts_with("HTTP/1.1 503 "), "{refused}");
    assert!(refused.ends_with(r#"{"error":"server busy"}"#), "{refused}");

    drop(release);
    for conn in &mut holding {
        let answer = read_all(conn);
        assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");
    }
    let left = read_all(&mut gone);
    assert!(left.starts_with("HTTP/1.1 499 "), "{left}");
    let mut answer = [0u8; 12];
    waiting
        .read_exact(&mut answer)
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(&answer, b"HTTP/1.1 200");
    let restored = read_all(&mut s.send(
        b"POST /api/restore HTTP/1.1\r\nHost: h\r\nConnection: close\r\nContent-Type: application/gzip\r\nContent-Length: 10\r\n\r\nnotgzipped",
    ));
    assert!(restored.starts_with("HTTP/1.1 400 "), "{restored}");

    assert_eq!(metric_value(&s, failed) - failed_before, 1.0);
    assert_eq!(metric_value(&s, abandoned) - abandoned_before, 1.0);

    let log = captured.text();
    let access: Vec<Map> = log_lines(&log, "request")
        .into_iter()
        .filter(|m| field(m, "status") == "499")
        .collect();
    assert_eq!(access.len(), 1, "{log}");
    let line = &access[0];
    assert_eq!(field(line, "level"), "INFO");
    assert_eq!(field(line, "component"), "http");
    assert_eq!(field(line, "method"), "GET");
    assert_eq!(field(line, "route"), "/api/{entity}");
    let answer = r#"{"error":"request abandoned by the client"}"#;
    assert_eq!(field(line, "bytes"), answer.len().to_string());
    let mut keys: Vec<&str> = line.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "bytes",
            "component",
            "duration_ms",
            "level",
            "method",
            "msg",
            "remote_addr",
            "request_id",
            "route",
            "status",
            "time"
        ],
        "{line:?}"
    );
    let rejected: Vec<Map> = log_lines(&log, "request rejected")
        .into_iter()
        .filter(|m| field(m, "reason") == "client gone")
        .collect();
    assert_eq!(rejected.len(), 1, "{log}");
    assert_eq!(field(&rejected[0], "status"), "499");

    drop((gone, waiting, late));
    assert_eq!(
        s.server.shutdown_with_timeout(Duration::from_secs(5)),
        Ok(())
    );
}

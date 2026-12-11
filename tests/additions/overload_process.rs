use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use elysiandb::gocompat::json::{self, Map, Value};
use elysiandb::httpd::worker_limit_for;

use crate::process::{Server, binary, free_port, spawn_with, write_private};
use crate::tempdir::TempDir;

struct Terminate(Arc<Server>);

impl Drop for Terminate {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            self.0.terminate();
        }
    }
}

fn uploads_left(folder: &Path) -> usize {
    std::fs::read_dir(folder)
        .map(|entries| {
            entries
                .filter_map(|e| e.ok())
                .filter(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .starts_with(".restore-upload-")
                })
                .count()
        })
        .unwrap_or_default()
}

fn metric_value(s: &Server, name: &str) -> f64 {
    let (status, body) = s.fetch("GET", "/metrics", "", "metrics");
    assert_eq!(status, 200, "metrics");
    let body = String::from_utf8_lossy(&body);
    let prefix = format!("{name} ");
    body.lines()
        .find_map(|line| line.strip_prefix(&prefix))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| panic!("{name} is missing:\n{body}"))
}

fn connect(port: u16) -> TcpStream {
    let conn = TcpStream::connect(("127.0.0.1", port)).unwrap_or_else(|e| panic!("{e}"));
    conn.set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap_or_else(|e| panic!("{e}"));
    conn
}

fn send_raw(port: u16, request: &str) -> TcpStream {
    let mut conn = connect(port);
    conn.write_all(request.as_bytes())
        .unwrap_or_else(|e| panic!("{e}"));
    conn
}

fn read_all(conn: &mut TcpStream) -> String {
    let mut out = Vec::new();
    let _ = conn.read_to_end(&mut out);
    String::from_utf8_lossy(&out).into_owned()
}

fn log_lines(s: &Server, msg: &str) -> Vec<Map> {
    s.log
        .string()
        .lines()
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
    let _serial = crate::serial();
    let dir = TempDir::new();
    let folder = dir.path().join("data");
    let port = free_port();
    let config = PathBuf::from(format!("{}.yaml", folder.display()));
    write_private(
        &config,
        format!(
            "store:
  folder: {}
  shards: 2
engine:
  name: internal
server:
  http: {{ enabled: true, host: 127.0.0.1, port: {port} }}
  tcp: {{ enabled: false, host: 127.0.0.1, port: 1 }}
security:
  authentication: {{ enabled: false }}
monitoring: {{ prometheus: {{ enabled: true }} }}
log: {{ level: info, format: json, accessLog: true }}
",
            folder.display()
        )
        .as_bytes(),
    );
    let s = spawn_with(
        &binary(),
        &config,
        port,
        &folder,
        None,
        &[("ELYSIANDB_PROCS", "1")],
    );
    let _stop = Terminate(s.clone());
    let books: Vec<String> = (0..100)
        .map(|i| format!(r#"{{"id":"b{i}","title":"title {i}"}}"#))
        .collect();
    let (status, body) = s.fetch(
        "POST",
        "/api/books",
        &format!("[{}]", books.join(",")),
        "seed",
    );
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));

    let restore = "POST /api/restore HTTP/1.1\r\nHost: h\r\nContent-Type: application/gzip\r\nContent-Length: 10\r\n\r\n";
    let workers = worker_limit_for(1);
    let mut holding: Vec<TcpStream> = (0..workers).map(|_| send_raw(port, restore)).collect();
    let deadline = Instant::now() + Duration::from_secs(20);
    while uploads_left(&folder) < workers {
        if Instant::now() > deadline {
            panic!("every worker holds an upload:\n{}", s.log.string());
        }
        std::thread::sleep(Duration::from_millis(2));
    }

    let read = "GET /api/books HTTP/1.1\r\nHost: h\r\n\r\n";
    let mut gone = send_raw(
        port,
        "GET /api/books?fields=title HTTP/1.1\r\nHost: h\r\n\r\n",
    );
    gone.shutdown(Shutdown::Write)
        .unwrap_or_else(|e| panic!("{e}"));
    std::thread::sleep(Duration::from_millis(500));
    let mut waiting = send_raw(port, read);
    std::thread::sleep(Duration::from_secs(2));
    let mut late = send_raw(port, read);
    let refused = read_all(&mut late);
    assert!(refused.starts_with("HTTP/1.1 503 "), "{refused}");
    assert!(refused.ends_with(r#"{"error":"server busy"}"#), "{refused}");

    for conn in &mut holding {
        conn.write_all(b"notgzipped")
            .unwrap_or_else(|e| panic!("{e}"));
        let answer = read_all(conn);
        assert!(answer.starts_with("HTTP/1.1 400 "), "{answer}");
    }
    let left = read_all(&mut gone);
    assert!(left.starts_with("HTTP/1.1 499 "), "{left}");
    let mut answer = [0u8; 12];
    waiting
        .read_exact(&mut answer)
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(&answer, b"HTTP/1.1 200");

    assert_eq!(
        metric_value(&s, "elysiandb_http_requests_total{status_class=\"5xx\"}"),
        1.0
    );
    assert_eq!(metric_value(&s, "elysiandb_requests_abandoned_total"), 1.0);

    let access: Vec<Map> = log_lines(&s, "request")
        .into_iter()
        .filter(|m| field(m, "status") == "499")
        .collect();
    assert_eq!(access.len(), 1, "{}", s.log.string());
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
    let rejected: Vec<Map> = log_lines(&s, "request rejected")
        .into_iter()
        .filter(|m| field(m, "reason") == "client gone")
        .collect();
    assert_eq!(rejected.len(), 1, "{}", s.log.string());
    assert_eq!(field(&rejected[0], "status"), "499");
}

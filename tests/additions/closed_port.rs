use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use elysiandb::boot;
use elysiandb::configuration::{Config, load_config};
use elysiandb::globals;
use elysiandb::log;
use elysiandb::metrics;

use crate::process::free_port;
use crate::tempdir::TempDir;

const NOT_OPENED: &str = "level=WARN msg=\"TCP is enabled in the configuration, but it is deprecated and disabled in this version: the TCP port is not opened. Use the KV HTTP API instead.\"";
const NO_PORT: &str = "level=ERROR msg=\"No port is open: HTTP is disabled and TCP is not available in this version. Set server.http.enabled to true.\"";

fn distinct_ports() -> (u16, u16) {
    let http = free_port();
    loop {
        let tcp = free_port();
        if tcp != http {
            return (http, tcp);
        }
    }
}

fn config_file(dir: &Path, http_enabled: bool, http: u16, tcp: u16) -> PathBuf {
    let path = dir.join("elysian.yaml");
    let text = format!(
        "store:
  folder: {}
  shards: 2
server:
  http: {{ enabled: {http_enabled}, host: 127.0.0.1, port: {http} }}
  tcp: {{ enabled: true, host: 127.0.0.1, port: {tcp} }}
security:
  authentication: {{ enabled: false }}
log: {{ level: info, format: text }}
",
        dir.join("data").display()
    );
    std::fs::write(&path, text).unwrap_or_else(|err| panic!("{err}"));
    path
}

struct Running {
    child: Child,
    out: PathBuf,
}

impl Running {
    fn start(dir: &Path, config: &Path) -> Running {
        let out = dir.join("server.log");
        let file = std::fs::File::create(&out).unwrap_or_else(|err| panic!("{err}"));
        let child = Command::new(env!("CARGO_BIN_EXE_elysiandb"))
            .arg("--config")
            .arg(config)
            .stdin(Stdio::null())
            .stdout(file)
            .stderr(Stdio::null())
            .spawn()
            .unwrap_or_else(|err| panic!("cannot start the server: {err}"));
        Running { child, out }
    }

    fn text(&self) -> String {
        std::fs::read_to_string(&self.out).unwrap_or_default()
    }

    fn wait_for(&mut self, wanted: &str) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !self.text().contains(wanted) {
            let exited = matches!(self.child.try_wait(), Ok(Some(_)));
            assert!(
                !exited && Instant::now() < deadline,
                "missing {wanted}:\n{}",
                self.text()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn stop(&mut self) -> Option<i32> {
        unsafe {
            libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM);
        }
        self.child
            .wait()
            .unwrap_or_else(|err| panic!("{err}"))
            .code()
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn health(port: u16) -> Option<String> {
    let mut conn = TcpStream::connect(("127.0.0.1", port)).ok()?;
    let _ = conn.set_read_timeout(Some(Duration::from_secs(5)));
    conn.write_all(b"GET /health HTTP/1.1\r\nHost: h\r\nConnection: close\r\n\r\n")
        .ok()?;
    let mut reply = Vec::new();
    let _ = conn.read_to_end(&mut reply);
    Some(String::from_utf8_lossy(&reply).into_owned())
}

fn refused(port: u16) -> bool {
    TcpStream::connect(("127.0.0.1", port)).is_err()
}

#[test]
fn test_the_shipped_files_name_no_tcp_server_and_open_no_tcp_port() {
    let _serial = crate::serial();
    for (file, folder) in [
        ("elysian.yaml", "/tmp/elysiandb"),
        ("docker/elysian.yaml", "/data"),
    ] {
        let dir = TempDir::new();
        let http = free_port();
        let shipped = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(file))
            .unwrap_or_else(|err| panic!("{file}: {err}"));
        assert!(!shipped.contains("tcp:"), "{file}");
        let throwaway = shipped
            .replacen(
                &format!("folder: {folder}\n"),
                &format!("folder: {}\n", dir.path().join("data").display()),
                1,
            )
            .replacen(
                "host: 0.0.0.0, port: 8089",
                &format!("host: 127.0.0.1, port: {http}"),
                1,
            );
        assert!(
            !throwaway.contains(&format!("folder: {folder}\n")),
            "{file}"
        );
        assert!(!throwaway.contains("0.0.0.0"), "{file}");
        let config = dir.path().join("elysian.yaml");
        std::fs::write(&config, throwaway).unwrap_or_else(|err| panic!("{err}"));
        let loaded = load_config(&config).unwrap_or_else(|err| panic!("{file}: {err}"));
        assert!(!loaded.server.tcp.enabled, "{file}");
        let mut server = Running::start(dir.path(), &config);

        server.wait_for("msg=\"ready to serve\"");
        let deadline = Instant::now() + Duration::from_secs(10);
        let reply = loop {
            if let Some(reply) = health(http) {
                break reply;
            }
            assert!(Instant::now() < deadline, "{}", server.text());
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(reply.starts_with("HTTP/1.1 200"), "{file}: {reply}");

        let text = server.text();
        assert!(text.contains("tcp=disabled"), "{file}: {text}");
        assert!(!text.contains("msg=\"tcp listening\""), "{file}: {text}");
        assert!(
            !text
                .lines()
                .any(|line| line.contains("level=WARN") && line.to_lowercase().contains("tcp")),
            "{file}: {text}"
        );
    }
}

#[test]
fn test_an_enabled_tcp_setting_opens_no_port() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (http, tcp) = distinct_ports();
    let config = config_file(dir.path(), true, http, tcp);
    let mut server = Running::start(dir.path(), &config);

    server.wait_for("msg=\"ready to serve\"");
    let deadline = Instant::now() + Duration::from_secs(10);
    let reply = loop {
        if let Some(reply) = health(http) {
            break reply;
        }
        assert!(Instant::now() < deadline, "{}", server.text());
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
    std::thread::sleep(Duration::from_millis(200));
    assert!(refused(tcp), "{}", server.text());

    assert_eq!(server.stop(), Some(0), "{}", server.text());
    let text = server.text();
    assert!(text.contains(NOT_OPENED), "{text}");
    assert!(!text.contains(NO_PORT), "{text}");
    assert!(!text.contains("msg=\"tcp listening\""), "{text}");
    assert!(text.contains("tcp=disabled"), "{text}");
}

#[test]
fn test_the_server_starts_and_says_that_no_port_is_open() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (http, tcp) = distinct_ports();
    let config = config_file(dir.path(), false, http, tcp);
    let mut server = Running::start(dir.path(), &config);

    server.wait_for("msg=\"ready to serve\"");
    std::thread::sleep(Duration::from_millis(200));
    assert!(refused(http) && refused(tcp), "{}", server.text());

    assert_eq!(server.stop(), Some(0), "{}", server.text());
    let text = server.text();
    assert!(text.contains(NOT_OPENED), "{text}");
    assert!(text.contains(NO_PORT), "{text}");
}

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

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
fn test_monitoring_shows_tcp_off_and_ignores_its_address() {
    let _serial = crate::serial();
    let mut cfg = Config::default();
    cfg.server.http.enabled = true;
    cfg.server.http.host = "127.0.0.1".to_string();
    cfg.server.tcp.enabled = true;
    cfg.server.tcp.host = "0.0.0.0".to_string();
    cfg.security.authentication.enabled = false;
    globals::set_config(Some(Arc::new(cfg)));

    let captured = Captured::default();
    log::set_output(Some(Box::new(captured.clone())), false);
    boot::warn_if_authentication_is_off_on_public_address();
    log::set_output(None, false);
    let instance = metrics::current_instance();
    globals::set_config(None);

    let text =
        String::from_utf8_lossy(&captured.0.lock().unwrap_or_else(|e| e.into_inner())).into_owned();
    assert!(!text.contains("authentication is disabled"), "{text}");
    assert!(!instance.tcp.enabled);
    assert!(instance.http.enabled);
}

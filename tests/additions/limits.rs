use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

use elysiandb::boot;
use elysiandb::configuration::{Config, load_config};
use elysiandb::globals;
use elysiandb::httpd::RequestHeader;
use elysiandb::journal::Mode;
use elysiandb::storage::{self, OpenMode};
use elysiandb::transport::http::api as http_api;

use crate::tempdir::TempDir;

fn http_config(f: impl FnOnce(&mut Config)) -> elysiandb::httpd::ServerConfig {
    let mut cfg = Config::default();
    f(&mut cfg);
    globals::set_config(Some(Arc::new(cfg)));
    boot::new_http_server().config().clone()
}

#[test]
fn test_http_limits_follow_the_configuration() {
    let _serial = crate::serial();

    let defaults = http_config(|_| {});
    assert_eq!(defaults.max_request_body_size, 4 << 20);
    assert_eq!(defaults.read_buffer_size, 64 << 10);
    assert_eq!(defaults.queue_timeout, Duration::from_secs(10));

    let set = http_config(|cfg| {
        cfg.server.http.max_request_body_mb = 2;
        cfg.server.http.max_header_kb = 16;
        cfg.server.http.queue_timeout_ms = 2500;
    });
    assert_eq!(set.max_request_body_size, 2 << 20);
    assert_eq!(set.read_buffer_size, 16 << 10);
    assert_eq!(set.queue_timeout, Duration::from_millis(2500));

    let unlimited = http_config(|cfg| cfg.server.http.queue_timeout_ms = -1);
    assert_eq!(unlimited.queue_timeout, Duration::ZERO);
}

fn route_limit(method: &str, uri: &str) -> Option<usize> {
    let mut h = RequestHeader::new();
    h.set_method(method);
    h.set_request_uri(uri);
    http_api::streaming_routes(&mut h).max_request_body_size
}

#[test]
fn test_the_import_body_limit_follows_its_own_key() {
    let _serial = crate::serial();

    globals::set_config(Some(Arc::new(Config::default())));
    assert_eq!(route_limit("POST", "/api/import"), None);

    let mut cfg = Config::default();
    cfg.api.import.max_body_mb = 16;
    globals::set_config(Some(Arc::new(cfg)));
    assert_eq!(route_limit("POST", "/api/import"), Some(16 << 20));
    assert_eq!(route_limit("POST", "/api/import?x=1"), Some(16 << 20));
    assert_eq!(route_limit("POST", "/api/books"), None);
    assert_eq!(route_limit("GET", "/api/import"), None);
}

fn start_tcp_with_line_limit(folder: &std::path::Path, kb: i64) -> std::net::SocketAddr {
    let mut cfg = Config::default();
    cfg.store.folder = folder.join("data").to_string_lossy().into_owned();
    cfg.store.shards = 4;
    cfg.server.tcp.enabled = true;
    cfg.server.tcp.host = "127.0.0.1".to_string();
    cfg.server.tcp.port = 0;
    cfg.server.tcp.max_line_kb = kb;
    globals::set_config(Some(Arc::new(cfg)));
    boot::init_db();

    let before = boot::tcp_listener_addr();
    std::thread::spawn(boot::init_tcp);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(addr) = boot::tcp_listener_addr()
            && Some(addr) != before
        {
            return addr;
        }
        assert!(Instant::now() < deadline, "the TCP listener did not start");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn test_a_tcp_line_longer_than_the_configured_limit_ends_the_connection() {
    let _serial = crate::serial();
    let _quiet = crate::boot::quiet_log();
    let dir = TempDir::new();
    let addr = start_tcp_with_line_limit(dir.path(), 1);

    let mut conn = TcpStream::connect(addr).expect("connect");
    conn.set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");
    crate::boot::ping(&mut conn);

    let mut long = vec![b'a'; 2048];
    long.push(b'\n');
    let _ = conn.write_all(&long);
    let mut buf = [0u8; 16];
    match conn.read(&mut buf) {
        Ok(0) => {}
        Ok(n) => panic!("unexpected answer {:?}", &buf[..n]),
        Err(e) => assert!(
            matches!(e.kind(), ErrorKind::ConnectionReset | ErrorKind::BrokenPipe),
            "{e}"
        ),
    }
}

#[test]
fn test_the_durability_follows_the_configuration() {
    let dir = TempDir::new();
    let path = dir.path().join("elysian.yaml");
    let recovery = [
        ("", true),
        ("  crashRecovery:\n    enabled: true\n", true),
        ("  crashRecovery:\n    enabled: false\n", false),
    ];
    let values = [
        ("", None),
        ("  durability: default\n", None),
        ("  durability: DEFAULT\n", None),
        ("  durability: write\n", Some(Mode::Write)),
        ("  durability: Write\n", Some(Mode::Write)),
        ("  durability: fsync\n", Some(Mode::Sync)),
        ("  durability: FSYNC\n", Some(Mode::Sync)),
        ("  durability: \" fsync \"\n", Some(Mode::Sync)),
        ("  durability: \" write \"\n", Some(Mode::Write)),
        ("  durability: \" default \"\n", None),
    ];
    for (crash, on) in recovery {
        for (value, chosen) in values {
            let yaml = format!("store:\n  folder: data\n{crash}{value}");
            std::fs::write(&path, &yaml).expect("write the configuration");
            let cfg = match load_config(&path) {
                Ok(cfg) => cfg,
                Err(e) => panic!("{yaml}: {e}"),
            };
            let want = match (chosen, on) {
                (Some(Mode::Sync), _) => Mode::Sync,
                (_, false) => Mode::Background,
                (Some(mode), true) => mode,
                (None, true) => Mode::Sync,
            };
            let opts = storage::options(&cfg, OpenMode::Server);
            assert_eq!(opts.durability, want, "{yaml}");
        }
    }

    std::fs::write(&path, "store:\n  durability: always\n").expect("write the configuration");
    match load_config(&path) {
        Ok(_) => panic!("an unknown durability was accepted"),
        Err(e) => assert!(e.to_string().contains("use default, write or fsync"), "{e}"),
    }
}

#[test]
fn test_crash_recovery_is_on_unless_the_configuration_turns_it_off() {
    let dir = TempDir::new();
    let path = dir.path().join("elysian.yaml");
    let cases: [(&str, bool, bool); 4] = [
        ("store:\n  folder: data\n", true, false),
        (
            "store:\n  folder: data\n  crashRecovery:\n    maxLogMB: 100\n",
            true,
            false,
        ),
        (
            "store:\n  folder: data\n  crashRecovery:\n    enabled: true\n",
            true,
            true,
        ),
        (
            "store:\n  folder: data\n  crashRecovery:\n    enabled: false\n",
            false,
            false,
        ),
    ];
    for (yaml, on, legacy) in cases {
        std::fs::write(&path, yaml).expect("write the configuration");
        let cfg = match load_config(&path) {
            Ok(cfg) => cfg,
            Err(e) => panic!("{yaml}: {e}"),
        };
        assert_eq!(cfg.store.crash_recovery.recovers(), on, "{yaml}");
        let opts = storage::options(&cfg, OpenMode::Server);
        let want = if on { Mode::Sync } else { Mode::Background };
        assert_eq!(opts.durability, want, "{yaml}");
        assert_eq!(opts.legacy_recovery, legacy, "{yaml}");
    }
}

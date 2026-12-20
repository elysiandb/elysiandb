use std::net::SocketAddr;
use std::sync::Arc;

use elysiandb::api;
use elysiandb::ariane::{ERR_DISK_FULL, ERR_WRITE_FAILED};
use elysiandb::boot;
use elysiandb::configuration::Config;
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::gocompat::time::Duration;
use elysiandb::httpd::{Request, RequestCtx};
use elysiandb::metrics::{self, EngineSample, Moment, SEVERITY_CRITICAL, STATUS_CRITICAL, Sources};
use elysiandb::storage;
use elysiandb::transport::tcp::tcp_routing::{self, Conn, Security};

const ENTITY: &[u8] = b"books";
const GAUGE_ON: &str = "elysiandb_checkpoints_stopped 1\n";
const GAUGE_OFF: &str = "elysiandb_checkpoints_stopped 0\n";
const REPLAY_MB: i64 = 1;
const PAD: usize = 2000;

struct Reply {
    status: u16,
    body: String,
    retry_after: String,
}

fn send(method: &str, path: &str, body: &[u8]) -> Reply {
    let h = boot::new_http_handler(boot::new_router());
    let mut req = Request::new();
    req.header.set_method(method);
    req.set_request_uri(path);
    if !body.is_empty() {
        req.header.set_content_type("application/json");
        req.set_body(body);
    }
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    h(&mut ctx);

    Reply {
        status: ctx.response.status_code(),
        body: String::from_utf8_lossy(ctx.response.body()).into_owned(),
        retry_after: String::from_utf8_lossy(ctx.response.header.peek("Retry-After")).into_owned(),
    }
}

fn open_config(cfg: &mut Config) {
    cfg.api.hooks.enabled = false;
    cfg.api.schema.enabled = false;
    cfg.security.authentication.enabled = false;
}

fn seed() {
    let mut doc = Map::from([
        ("id".to_string(), Value::String("b1".to_string())),
        ("title".to_string(), Value::String("Kept".to_string())),
    ]);
    api::write_entity(ENTITY, &mut doc);
    assert_eq!(api::take_write_failure(), None);
    if let Err(err) = storage::put_key_value(b"k", b"v") {
        panic!("cannot seed the key: {err}");
    }
}

struct FakeConn;

impl Conn for FakeConn {
    fn close(&self) {}

    fn remote_addr(&self) -> Option<SocketAddr> {
        None
    }
}

struct OpenTcp {
    previous: Security,
}

impl OpenTcp {
    fn new() -> OpenTcp {
        let previous = tcp_routing::security();
        tcp_routing::set_security(Security {
            credentials_are_required: Some(Arc::new(|| false)),
            ..Security::default()
        });
        OpenTcp { previous }
    }

    fn run(&self, line: &str) -> String {
        let mut session = tcp_routing::new_session();
        let reply = tcp_routing::route_line(line.as_bytes(), &FakeConn, &mut session);
        String::from_utf8_lossy(&reply).into_owned()
    }
}

impl Drop for OpenTcp {
    fn drop(&mut self) {
        tcp_routing::set_security(self.previous.clone());
    }
}

struct Monitoring;

impl Monitoring {
    fn start(sources: Sources) -> Monitoring {
        metrics::reset();
        metrics::set_sources(sources);
        let t0 = Moment::now();
        metrics::tick(t0.clone());
        metrics::tick(t0.add(Duration::SECOND));
        Monitoring
    }
}

impl Drop for Monitoring {
    fn drop(&mut self) {
        metrics::reset();
    }
}

fn engine_sample(stopped: bool) -> Sources {
    Sources {
        engine: Some(Arc::new(move || EngineSample {
            checkpoints_stopped: stopped,
            ..EngineSample::default()
        })),
        ..Sources::default()
    }
}

fn has_stopped_problem() -> bool {
    metrics::current_status()
        .problems
        .iter()
        .any(|p| p.code == "checkpoints_stopped" && p.severity == SEVERITY_CRITICAL)
}

fn prometheus_text() -> String {
    String::from_utf8_lossy(&metrics::prometheus()).into_owned()
}

struct PreviousHooks(storage::Hooks);

impl Drop for PreviousHooks {
    fn drop(&mut self) {
        storage::set_hooks(self.0.clone());
        let _ = storage::close();
    }
}

fn stop_checkpoints_and_reach_a_bound(fs: &crate::page_sync::FailingSyncFs) {
    fs.fail_syncs(3);
    assert!(
        storage::checkpoint_patiently().is_err(),
        "three failed page syncs are reported"
    );
    assert_eq!(fs.sync_failures(), 3);

    let most = (REPLAY_MB << 20) as usize / PAD + 1;
    let mut n = 0usize;
    while !storage::refuses_deletes() {
        assert!(n < most, "no bound was reached after {n} writes");
        let mut doc = Map::from([
            ("id".to_string(), Value::String(format!("p{n}"))),
            ("pad".to_string(), Value::String("p".repeat(PAD))),
        ]);
        api::write_entity(ENTITY, &mut doc);
        let _ = api::take_write_failure();
        n += 1;
    }
}

#[test]
fn test_deletes_are_refused_only_once_the_engine_refuses_them() {
    assert_eq!(boot::refusal_for(false, None, false), None);
    assert_eq!(boot::refusal_for(true, None, false), None);
    assert_eq!(
        boot::refusal_for(false, Some(ERR_DISK_FULL), false),
        Some(ERR_DISK_FULL)
    );
    assert_eq!(boot::refusal_for(true, Some(ERR_DISK_FULL), false), None);
    assert_eq!(
        boot::refusal_for(false, Some(ERR_WRITE_FAILED), false),
        Some(ERR_WRITE_FAILED)
    );
    assert_eq!(boot::refusal_for(true, Some(ERR_WRITE_FAILED), false), None);
    assert_eq!(
        boot::refusal_for(true, Some(ERR_WRITE_FAILED), true),
        Some(ERR_WRITE_FAILED)
    );
    assert_eq!(boot::refusal_for(true, None, true), Some(ERR_WRITE_FAILED));
    assert_eq!(boot::refusal_for(false, None, true), Some(ERR_WRITE_FAILED));
    assert_eq!(
        boot::refusal_for(true, Some(ERR_DISK_FULL), true),
        Some(ERR_DISK_FULL)
    );
}

#[test]
fn test_stopped_checkpoints_raise_a_critical_problem_and_the_gauge() {
    let _serial = crate::serial();

    {
        let _monitoring = Monitoring::start(engine_sample(false));
        assert!(!has_stopped_problem());
        assert!(prometheus_text().contains(GAUGE_OFF));
    }

    let _monitoring = Monitoring::start(engine_sample(true));
    assert!(has_stopped_problem(), "{:?}", metrics::current_status());
    assert_eq!(metrics::current_status().level, STATUS_CRITICAL);
    let text = prometheus_text();
    assert!(text.contains("# TYPE elysiandb_checkpoints_stopped gauge\n"));
    assert!(text.contains(GAUGE_ON), "{text}");
}

fn has_flush_failing() -> bool {
    metrics::tick(Moment::now());
    metrics::current_status()
        .problems
        .iter()
        .any(|p| p.code == "flush_failing" && p.severity == SEVERITY_CRITICAL)
}

#[test]
fn test_background_checkpoints_raise_and_clear_flush_failing() {
    let _serial = crate::serial();
    metrics::record_background_flush("store", None);
    let _monitoring = Monitoring::start(Sources::default());
    assert!(!has_flush_failing());

    let err = std::io::Error::other("injected checkpoint failure");
    metrics::record_background_flush("store", Some(&err));
    assert!(has_flush_failing(), "{:?}", metrics::current_status());

    metrics::record_background_flush("store", None);
    assert!(!has_flush_failing(), "{:?}", metrics::current_status());
}

#[test]
fn test_deletes_are_served_while_checkpoints_run() {
    let _setup = crate::hook::setup_with(open_config);
    seed();
    assert!(!storage::refuses_deletes());

    let reply = send("DELETE", "/api/books/b1", b"");
    assert!(reply.status < 300, "{} {}", reply.status, reply.body);
    assert!(api::read_entity_by_id(ENTITY, b"b1").is_none());

    let reply = send("DELETE", "/kv/k", b"");
    assert!(reply.status < 300, "{} {}", reply.status, reply.body);

    let tcp = OpenTcp::new();
    assert_eq!(tcp.run("SET t v"), "OK");
    assert_eq!(tcp.run("DEL t"), "Deleted 1");
    assert_eq!(tcp.run("RESET"), "OK");
}

#[test]
fn test_stopped_checkpoints_past_a_bound_refuse_writes_and_deletes() {
    let fs = crate::page_sync::FailingSyncFs::new();
    let previous = storage::hooks();
    let _setup = crate::hook::setup_with(|cfg| {
        let mut hooks = previous.clone();
        hooks.fs = Some(Arc::new(fs.clone()));
        hooks.dirty_flush_bytes = Some(Arc::new(|_: &Config| 64 << 10));
        storage::set_hooks(hooks);
        open_config(cfg);
        cfg.store.crash_recovery.enabled = Some(true);
        cfg.store.crash_recovery.max_replay_mb = REPLAY_MB;
        cfg.store.durability = "write".to_string();
    });
    let _hooks = PreviousHooks(previous.clone());
    seed();
    let refused_before = storage::refused_writes();

    stop_checkpoints_and_reach_a_bound(&fs);
    let Some(e) = storage::engine() else {
        panic!("the storage engine is not open");
    };
    assert!(e.checkpoints_stopped());
    assert!(storage::refuses_deletes());

    for (method, path, body) in [
        ("POST", "/api/books", br#"{"id":"b2"}"#.as_slice()),
        ("DELETE", "/api/books/b1", b"".as_slice()),
        ("DELETE", "/api/books", b"".as_slice()),
        ("PUT", "/kv/k", b"w".as_slice()),
        ("DELETE", "/kv/k", b"".as_slice()),
        ("POST", "/reset", b"".as_slice()),
    ] {
        let reply = send(method, path, body);
        assert_eq!(reply.status, 503, "{method} {path}: {}", reply.body);
        assert_eq!(
            reply.body, r#"{"error":"storage write failed"}"#,
            "{method} {path}"
        );
        assert_eq!(reply.retry_after, "30", "{method} {path}");
    }

    assert!(api::read_entity_by_id(ENTITY, b"b1").is_some());
    let reply = send("GET", "/api/books/b1", b"");
    assert_eq!(reply.status, 200, "{}", reply.body);
    let reply = send("GET", "/kv/k", b"");
    assert_eq!(reply.status, 200, "{}", reply.body);

    let tcp = OpenTcp::new();
    assert_eq!(tcp.run("SET t v"), "ERR");
    assert_eq!(tcp.run("DEL k"), "ERR");
    assert_eq!(tcp.run("DEL *"), "ERR");
    assert_eq!(tcp.run("RESET"), "ERR");
    assert_ne!(tcp.run("GET k"), "ERR");
    assert!(storage::get_by_key(b"k").is_ok());
    assert!(storage::refused_writes() > refused_before);

    let _monitoring = Monitoring::start(boot::monitoring_sources());
    assert!(has_stopped_problem(), "{:?}", metrics::current_status());
    assert!(prometheus_text().contains(GAUGE_ON));
}

#[test]
fn test_stopped_checkpoints_refuse_writes_during_a_log_error_then_resume() {
    let fs = crate::page_sync::FailingSyncFs::new();
    let previous = storage::hooks();
    let _setup = crate::hook::setup_with(|cfg| {
        let mut hooks = previous.clone();
        hooks.fs = Some(Arc::new(fs.clone()));
        storage::set_hooks(hooks);
        open_config(cfg);
        cfg.store.crash_recovery.enabled = Some(true);
    });
    let _hooks = PreviousHooks(previous.clone());
    seed();

    fs.fail_syncs(3);
    assert!(
        storage::checkpoint_patiently().is_err(),
        "three failed page syncs are reported"
    );
    let Some(e) = storage::engine() else {
        panic!("the storage engine is not open");
    };
    assert!(e.checkpoints_stopped());
    assert!(!storage::refuses_deletes());
    assert!(storage::write_refusal().is_none());

    fs.fail_log_writes(true);
    assert!(storage::put_key_value(b"during", b"error").is_err());
    assert!(storage::refuses_deletes());
    let reply = send("DELETE", "/kv/k", b"");
    assert_eq!(reply.status, 503, "{}", reply.body);
    let tcp = OpenTcp::new();
    assert_eq!(tcp.run("SET t v"), "ERR");
    assert_eq!(tcp.run("DEL k"), "ERR");
    assert_ne!(tcp.run("GET k"), "ERR");

    fs.fail_log_writes(false);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(90);
    while storage::refuses_deletes() {
        assert!(std::time::Instant::now() < deadline, "writes never resumed");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(e.checkpoints_stopped());
    assert!(storage::write_refusal().is_none());
    storage::put_key_value(b"after", b"repair").unwrap_or_else(|err| panic!("{err}"));
    let reply = send("DELETE", "/kv/k", b"");
    assert!(reply.status < 300, "{} {}", reply.status, reply.body);
    assert_eq!(tcp.run("SET t v"), "OK");
}

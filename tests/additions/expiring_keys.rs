use std::io::{self, Write};
use std::net::SocketAddr;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use elysiandb::ariane::{self, Engine};
use elysiandb::boot;
use elysiandb::httpd::{Request, RequestCtx};
use elysiandb::journal;
use elysiandb::log;
use elysiandb::metrics;
use elysiandb::storage;
use elysiandb::sync::Mutex;
use elysiandb::transport::tcp::tcp_routing::{self, Conn, Security};

use crate::hook::{self, Setup};
use crate::page_sync::FailingSyncFs;

const OLD: &[u8] = b"old";
const NEW: &[u8] = b"new";
const HELPER: &str = "ELYSIANDB_TEST_EXPIRING_KEYS_HELPER";
const REFUSED: &str = "log write failed, writes are refused until the disk accepts them";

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
}

impl Drop for OpenTcp {
    fn drop(&mut self) {
        tcp_routing::set_security(self.previous.clone());
    }
}

struct ReadHook {
    previous: storage::Hooks,
}

impl ReadHook {
    fn new(f: impl Fn(&[u8]) + Send + Sync + 'static) -> ReadHook {
        let previous = storage::hooks();
        let mut hooks = previous.clone();
        hooks.expired_key_read = Some(Arc::new(f));
        storage::set_hooks(hooks);
        ReadHook { previous }
    }
}

impl Drop for ReadHook {
    fn drop(&mut self) {
        storage::set_hooks(self.previous.clone());
    }
}

fn setup() -> (OpenTcp, Setup) {
    let setup = hook::setup_with(|cfg| cfg.api.hooks.enabled = false);
    (OpenTcp::new(), setup)
}

fn engine() -> Arc<Engine> {
    match storage::engine() {
        Some(e) => e,
        None => panic!("the storage is not open"),
    }
}

fn unix_now() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(e) => panic!("the clock is before 1970: {e}"),
    }
}

fn next_second() -> i64 {
    let start = unix_now();
    while unix_now() == start {
        std::thread::sleep(Duration::from_millis(1));
    }
    unix_now()
}

fn put_at(key: &str, value: &[u8], expires_at: i64) {
    storage::put_key_value_with_expiration(key.as_bytes(), value, expires_at)
        .unwrap_or_else(|err| panic!("put {key}: {err}"));
}

fn put_expired(key: &str) {
    put_at(key, OLD, unix_now() - 10);
}

fn stored(key: &str) -> Option<(Vec<u8>, i64)> {
    engine()
        .kv_get(key.as_bytes())
        .map(|(value, expires_at)| (value.ok().flatten().unwrap_or_default(), expires_at))
}

fn http(method: &str, uri: &str, body: &[u8]) -> (u16, String) {
    let h = boot::new_http_handler(boot::new_router());
    let mut req = Request::new();
    req.header.set_method(method);
    req.set_request_uri(uri);
    req.set_body(body);
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    h(&mut ctx);

    (
        ctx.response.status_code(),
        String::from_utf8_lossy(ctx.response.body()).into_owned(),
    )
}

fn tcp(line: &str) -> String {
    let mut session = tcp_routing::new_session();
    let reply = tcp_routing::route_line(line.as_bytes(), &FakeConn, &mut session);
    String::from_utf8_lossy(&reply).into_owned()
}

fn read(command: &str) -> String {
    match command.strip_prefix("GET /") {
        Some(path) => {
            let (status, body) = http("GET", &format!("/{path}"), b"");
            format!("{status} {body}")
        }
        None => tcp(command),
    }
}

fn differences(keys: &[&str], value: &[u8], expires_at: i64) -> Vec<String> {
    keys.iter()
        .filter_map(|key| {
            let got = stored(key);
            if got == Some((value.to_vec(), expires_at)) {
                return None;
            }
            let got = got.map(|(v, at)| (String::from_utf8_lossy(&v).into_owned(), at));
            Some(format!("{key}: {got:?}"))
        })
        .collect()
}

fn replay_log() {
    let e = engine();
    e.flush_log()
        .unwrap_or_else(|err| panic!("flush the log: {err}"));
    e.abandon();
    storage::load_db();
    assert!(engine().replayed_records() > 0, "nothing was replayed");
}

fn restart() {
    storage::close().unwrap_or_else(|err| panic!("close: {err}"));
    storage::load_db();
}

fn assert_kept(keys: &[&str], value: &[u8], expires_at: i64) {
    let none = Vec::<String>::new();
    assert_eq!(
        differences(keys, value, expires_at),
        none,
        "before a restart"
    );
    replay_log();
    assert_eq!(
        differences(keys, value, expires_at),
        none,
        "after a log replay"
    );
    restart();
    assert_eq!(
        differences(keys, value, expires_at),
        none,
        "after a restart"
    );
}

#[test]
fn plain_write_on_an_expired_key_creates_a_new_key() {
    let _setup = setup();
    let keys = ["http-put", "http-ttl-0", "tcp-set", "tcp-ttl-0"];
    for key in keys {
        put_expired(key);
    }

    assert_eq!(http("PUT", "/kv/http-put", NEW).0, 204);
    assert_eq!(http("PUT", "/kv/http-ttl-0?ttl=0", NEW).0, 204);
    assert_eq!(tcp("SET tcp-set new"), "OK");
    assert_eq!(tcp("SET TTL=0 tcp-ttl-0 new"), "OK");

    assert_kept(&keys, NEW, 0);
    assert_eq!(storage::count_keys(), (4, 0));
}

#[test]
fn plain_write_keeps_the_ttl_of_a_live_key() {
    let _setup = setup();
    let keys = ["http-put", "http-ttl-0", "tcp-set", "tcp-ttl-0"];
    let expires_at = unix_now() + 3600;
    for key in keys {
        put_at(key, OLD, expires_at);
    }

    assert_eq!(http("PUT", "/kv/http-put", NEW).0, 204);
    assert_eq!(http("PUT", "/kv/http-ttl-0?ttl=0", NEW).0, 204);
    assert_eq!(tcp("SET tcp-set new"), "OK");
    assert_eq!(tcp("SET TTL=0 tcp-ttl-0 new"), "OK");

    assert_kept(&keys, NEW, expires_at);
    assert_eq!(storage::count_keys(), (4, 4));
}

#[test]
fn an_explicit_ttl_replaces_the_ttl_of_a_live_key() {
    let _setup = setup();
    let keys = ["http-put", "tcp-set"];
    for key in keys {
        put_at(key, OLD, unix_now() + 3600);
    }

    let before = unix_now();
    assert_eq!(http("PUT", "/kv/http-put?ttl=60", NEW).0, 204);
    assert_eq!(tcp("SET TTL=60 tcp-set new"), "OK");
    let after = unix_now();

    for key in keys {
        let Some((value, expires_at)) = stored(key) else {
            panic!("{key} is missing");
        };
        assert_eq!(value, NEW, "{key}");
        assert!(
            (before + 60..=after + 60).contains(&expires_at),
            "{key}: expires at {expires_at}, written between {before} and {after}"
        );
    }
}

#[test]
fn a_read_by_pattern_deletes_the_expired_key() {
    let _setup = setup();
    put_expired("http-glob:1");
    put_expired("tcp-glob:1");

    assert_eq!(
        read("GET /kv/http-glob:*"),
        "200 [{\"key\":\"http-glob:*\",\"value\":null}]"
    );
    assert_eq!(stored("http-glob:1"), None);
    assert_eq!(read("GET tcp-glob:*"), "tcp-glob:*=not found");
    assert_eq!(stored("tcp-glob:1"), None);
}

const READS: [(&str, &str, &str); 7] = [
    (
        "http-get",
        "GET /kv/http-get",
        "404 {\"key\":\"http-get\",\"value\":null}",
    ),
    (
        "http-mget",
        "GET /kv/mget?keys=http-mget",
        "200 [{\"key\":\"http-mget\",\"value\":null}]",
    ),
    (
        "http-glob:1",
        "GET /kv/http-glob:*",
        "200 [{\"key\":\"http-glob:*\",\"value\":null}]",
    ),
    ("http-mglob:1", "GET /kv/mget?keys=http-mglob:*", "200 []"),
    ("tcp-get", "GET tcp-get", "tcp-get=not found"),
    ("tcp-mget", "MGET tcp-mget", "tcp-mget=not found"),
    ("tcp-glob:1", "GET tcp-glob:*", "tcp-glob:*=not found"),
];

fn rewrite_during_reads(expires_at: i64) {
    for (key, _, _) in READS {
        put_expired(key);
    }

    let rewritten = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = rewritten.clone();
    let hook = ReadHook::new(move |key| {
        let key = String::from_utf8_lossy(key).into_owned();
        put_at(&key, NEW, expires_at);
        seen.lock().push(key);
    });
    for (_, command, reply) in READS {
        assert_eq!(read(command), reply, "{command}");
    }
    drop(hook);

    let keys = READS.map(|(key, _, _)| key);
    assert_eq!(*rewritten.lock(), keys, "keys rewritten during a read");
    assert_kept(&keys, NEW, expires_at);
    for (key, command, _) in READS {
        let reply = read(command);
        assert!(reply.contains("new"), "{key}, next read: {reply}");
    }
}

#[test]
fn expired_key_read_during_a_write() {
    let _setup = setup();
    rewrite_during_reads(0);
}

#[test]
fn expired_key_read_during_a_write_with_a_ttl() {
    let _setup = setup();
    rewrite_during_reads(unix_now() + 3600);
}

#[test]
fn write_and_read_agree_at_the_second_of_expiration() {
    let _setup = setup();

    for _ in 0..5 {
        let at = next_second();
        for key in ["read", "glob:1", "http-put", "tcp-set"] {
            put_at(key, OLD, at);
        }
        let single = read("GET /kv/read");
        let pattern = read("GET /kv/glob:*");
        let status = http("PUT", "/kv/http-put", NEW).0;
        let answer = tcp("SET tcp-set new");
        if unix_now() != at {
            continue;
        }

        assert_eq!(single, "404 {\"key\":\"read\",\"value\":null}");
        assert_eq!(pattern, "200 [{\"key\":\"glob:*\",\"value\":null}]");
        assert_eq!((status, answer.as_str()), (204, "OK"));
        assert_kept(&["http-put", "tcp-set"], NEW, 0);
        return;
    }

    panic!("five attempts did not fit in one second");
}

fn expired_keys_counted() -> String {
    let text = String::from_utf8_lossy(&metrics::prometheus()).into_owned();
    match text
        .lines()
        .find(|line| line.starts_with("elysiandb_kv_expired_keys_total "))
    {
        Some(line) => line.to_string(),
        None => panic!("the counter of expired keys is missing"),
    }
}

#[test]
fn reading_an_expired_key_journals_a_delete_and_counts_no_expired_key() {
    let _setup = setup();
    put_expired("gone");
    let counted = expired_keys_counted();

    assert_eq!(read("GET /kv/gone").split(' ').next(), Some("404"));
    assert_eq!(stored("gone"), None);
    assert_eq!(expired_keys_counted(), counted);

    let e = engine();
    e.flush_log()
        .unwrap_or_else(|err| panic!("flush the log: {err}"));
    e.abandon();
    let log = journal::open(
        &e.folder().join(ariane::LOG_FOLDER),
        journal::Options::default(),
    )
    .unwrap_or_else(|err| panic!("open the log: {err}"));
    let mut kinds = Vec::new();
    log.replay(journal::Position::default(), |records| {
        for record in records.iter() {
            if record.key == b"gone" {
                kinds.push(record.kind);
            }
        }
        Ok(())
    })
    .unwrap_or_else(|err| panic!("replay the log: {err}"));
    log.close()
        .unwrap_or_else(|err| panic!("close the log: {err}"));

    assert_eq!(kinds, [journal::KIND_KV_PUT, journal::KIND_KV_DELETE]);
}

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock()).into_owned()
    }
}

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct FailingLog {
    fs: FailingSyncFs,
    previous: storage::Hooks,
}

impl Drop for FailingLog {
    fn drop(&mut self) {
        self.fs.fail_log_writes(false);
        log::set_output(None, false);
        let _ = storage::close();
        storage::set_hooks(self.previous.clone());
    }
}

fn run_alone(name: &str) {
    let out = Command::new(std::env::current_exe().expect("test binary"))
        .args([name, "--exact", "--test-threads=1"])
        .env(HELPER, "1")
        .output()
        .unwrap_or_else(|err| panic!("cannot run the helper: {err}"));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && text.contains("1 passed"),
        "{text}{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn an_expired_key_read_reports_a_failing_log_like_a_delete() {
    if std::env::var_os(HELPER).is_none() {
        run_alone("expiring_keys::an_expired_key_read_reports_a_failing_log_like_a_delete");
        return;
    }

    let fs = FailingSyncFs::new();
    let previous = storage::hooks();
    let _setup = hook::setup_with(|cfg| {
        let mut hooks = previous.clone();
        hooks.fs = Some(Arc::new(fs.clone()));
        storage::set_hooks(hooks);
        cfg.api.hooks.enabled = false;
        cfg.store.durability = "fsync".to_string();
    });
    let _failing = FailingLog {
        fs: fs.clone(),
        previous: previous.clone(),
    };
    put_expired("gone");
    let logs = Captured::default();
    log::set_output(Some(Box::new(logs.clone())), false);
    let refused = storage::refused_writes();

    fs.fail_log_writes(true);
    assert_eq!(
        read("GET /kv/gone"),
        "404 {\"key\":\"gone\",\"value\":null}"
    );
    assert_eq!(storage::refused_writes(), refused + 1);
    let text = logs.text();
    assert!(text.contains(REFUSED), "no {REFUSED:?} in:\n{text}");

    assert_eq!(
        http("PUT", "/kv/gone", NEW),
        (503, "{\"error\":\"storage write failed\"}".to_string())
    );
    assert_eq!(storage::refused_writes(), refused + 2);
}

use std::fs::File;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::Duration;

use elysiandb::archive::gzip;
use elysiandb::ariane::{self, Engine, KvFault, KvUnreadable, KvValue, Options, UnreadableKeys};
use elysiandb::backup;
use elysiandb::boot;
use elysiandb::gocompat::time::Time;
use elysiandb::httpd::{
    BufReader, ChunkedReader, Request, RequestCtx, Server, ServerConfig, bind_tcp4,
};
use elysiandb::log;
use elysiandb::storage;
use elysiandb::sync::Mutex;
use elysiandb::transport::http::api as http_api;
use elysiandb::transport::tcp::handler::{handle_get, handle_multi_get};

use crate::binary_keys::{entries, pack};
use crate::hook::{self, Setup};
use crate::tempdir::TempDir;

const SECRET: &str = "very-secret-key-name";

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct DebugLog(Captured);

impl DebugLog {
    fn new() -> DebugLog {
        let captured = Captured::default();
        let options = log::Options {
            level: "debug".to_string(),
            ..log::Options::default()
        };
        log::configure(&options).unwrap_or_else(|err| panic!("{err}"));
        log::set_output(Some(Box::new(captured.clone())), false);
        DebugLog(captured)
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.0.lock()).into_owned()
    }
}

impl Drop for DebugLog {
    fn drop(&mut self) {
        log::set_output(None, false);
        let _ = log::configure(&log::Options::default());
    }
}

fn setup() -> Setup {
    hook::setup_with(|cfg| cfg.api.hooks.enabled = false)
}

fn engine() -> Arc<Engine> {
    storage::engine().expect("the storage is not open")
}

fn put(key: &str, value: &[u8]) {
    storage::put_key_value(key.as_bytes(), value).unwrap_or_else(|err| panic!("put {key}: {err}"));
}

fn mark(key: &str) {
    assert!(engine().mark_kv_unreadable(key.as_bytes(), KvFault::Missing));
}

fn http(uri: &str) -> (u16, String) {
    let h = boot::new_http_handler(boot::new_router());
    let mut req = Request::new();
    req.header.set_method("GET");
    req.set_request_uri(uri);
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    h(&mut ctx);

    (
        ctx.response.status_code(),
        String::from_utf8_lossy(ctx.response.body()).into_owned(),
    )
}

fn failed() -> (u16, String) {
    (500, "Error processing request".to_string())
}

#[test]
fn test_the_mark_does_not_make_a_value_bigger() {
    assert_eq!(
        std::mem::size_of::<KvValue>(),
        std::mem::size_of::<Option<Vec<u8>>>()
    );
}

#[test]
fn test_every_read_of_an_unreadable_key_fails() {
    let _setup = setup();
    put(SECRET, b"value");
    put("other", b"fine");
    mark(SECRET);
    let log = DebugLog::new();

    for uri in [
        format!("/kv/{SECRET}"),
        "/kv/*".to_string(),
        format!("/kv/mget?keys=other,{SECRET}"),
        "/kv/mget?keys=*".to_string(),
    ] {
        assert_eq!(http(&uri), failed(), "{uri}");
    }
    assert_eq!(handle_get(SECRET.as_bytes()), b"ERR");
    assert_eq!(handle_get(b"*"), b"ERR");
    let both = format!("other {SECRET}");
    assert_eq!(handle_multi_get(both.as_bytes()), b"ERR");
    assert_eq!(handle_multi_get(b"*"), b"ERR");
    let err = match storage::get_by_key(SECRET.as_bytes()) {
        Ok(value) => panic!("read {value:?}"),
        Err(err) => err,
    };
    assert_eq!(
        err.downcast_ref::<KvUnreadable>().map(|e| e.fault),
        Some(KvFault::Missing)
    );
    assert!(storage::get_by_wildcard_key(b"very*").is_err());

    assert_eq!(storage::get_by_key(b"other").ok(), Some(b"fine".to_vec()));
    let text = log.text();
    assert!(text.contains("a KV key cannot be read"), "{text}");
    assert!(text.contains("is missing (log/"), "{text}");
    assert!(!text.contains(SECRET), "{text}");
}

#[test]
fn test_an_unreadable_key_can_be_written_again_or_deleted() {
    let _setup = setup();
    put("a", b"old");
    put("b", b"old");
    mark("a");
    mark("b");

    put("a", b"new");
    assert!(engine().kv_delete(b"b"));

    assert_eq!(storage::get_by_key(b"a").ok(), Some(b"new".to_vec()));
    assert!(engine().kv_get(b"b").is_none());
}

#[test]
fn test_an_expired_unreadable_key_blocks_nothing() {
    let _setup = setup();
    put("kept", b"v");
    let past = Time::now().unix() - 10;
    storage::put_key_value_with_expiration(b"gone", b"v", past)
        .unwrap_or_else(|err| panic!("{err}"));
    mark("gone");

    let dir = TempDir::new();
    let (path, manifest) =
        backup::write_file(dir.path(), Time::now()).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(manifest.format_version, 1);
    for (name, body) in entries(&path) {
        assert!(
            !String::from_utf8_lossy(&body).contains("skipped"),
            "{name}"
        );
    }
    assert_eq!(http("/kv/gone").0, 404);
}

#[test]
fn test_an_unreadable_key_fails_the_backup_and_its_name_stays_out() {
    let _setup = setup();
    put(SECRET, b"value");
    put("a b", b"value");
    put("other", b"fine");
    mark(SECRET);
    mark("a b");
    let dir = TempDir::new();
    let log = DebugLog::new();

    let err = match backup::write_file(dir.path(), Time::now()) {
        Ok((path, _)) => panic!("written to {}", path.display()),
        Err(err) => err,
    };
    let keys = err
        .downcast_ref::<UnreadableKeys>()
        .unwrap_or_else(|| panic!("{err}"));
    assert!(
        err.to_string()
            .starts_with("KV keys that cannot be read: 2, log segment "),
        "{err}"
    );
    assert!(!format!("{err} {keys:?}").contains(SECRET), "{keys:?}");
    assert!(
        keys.counted().starts_with("2, log segment "),
        "{}",
        keys.counted()
    );
    backup::run_periodic(&dir.path().to_string_lossy(), 1);

    let left: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap_or_else(|err| panic!("{err}"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
    let text = log.text();
    assert!(text.contains("periodic backup failed"), "{text}");
    assert!(!text.contains(SECRET), "{text}");
}

#[test]
fn test_an_unreadable_key_stops_the_export_before_any_file() {
    let _setup = setup();
    put(SECRET, b"value");
    mark(SECRET);
    let dir = TempDir::new();
    let folder = dir.path().join("export");

    let err = match engine().export_legacy(&folder) {
        Ok(_) => panic!("exported"),
        Err(err) => err,
    };

    assert!(err.downcast_ref::<UnreadableKeys>().is_some(), "{err}");
    assert!(!err.to_string().contains(SECRET), "{err}");
    assert!(!folder.exists());
}

#[test]
fn test_skipping_an_unreadable_key_writes_an_incomplete_archive() {
    let _setup = setup();
    put(SECRET, b"value");
    put("other", b"fine");
    mark(SECRET);
    let dir = TempDir::new();
    let log = DebugLog::new();

    let (path, manifest) = backup::write_file_skipping_unreadable(dir.path(), Time::now())
        .unwrap_or_else(|err| panic!("{err}"));

    assert!(
        path.to_string_lossy().ends_with("-incomplete.tar.gz"),
        "{}",
        path.display()
    );
    assert_eq!(manifest.format_version, 2);
    assert_eq!(manifest.skipped_kv_keys, 1);
    assert_eq!(manifest.kv_keys, 1);
    assert!(manifest.skipped.is_empty());
    assert_eq!(
        manifest.missing_summary(),
        "KV keys that could not be read are missing: 1"
    );
    for (name, body) in entries(&path) {
        assert!(!String::from_utf8_lossy(&body).contains(SECRET), "{name}");
    }
    let file = File::open(&path).unwrap_or_else(|err| panic!("{err}"));
    let verified = backup::verify(file).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(verified.skipped_kv_keys, 1);
    let text = log.text();
    assert!(
        text.contains("KV keys are left out of the archive"),
        "{text}"
    );
    assert_eq!(text.matches("left out of the archive").count(), 1, "{text}");
}

#[test]
fn test_segments_that_keep_unreadable_keys_do_not_hold_back_the_others() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let engine = ariane::open(Options {
        folder: dir.path().to_path_buf(),
        shards: 4,
        segment_size: 4 << 10,
        ..Options::default()
    })
    .unwrap_or_else(|err| panic!("{err}"));
    let put = |key: &str, value: &[u8]| {
        engine
            .kv_put(key.as_bytes(), value, 0)
            .unwrap_or_else(|err| panic!("put {key}: {err}"));
    };
    for i in 0..4 {
        put(&format!("k{i}"), b"v");
        put("filler", &[b'y'; 1000]);
        put("filler", &[b'x'; 5000]);
    }
    put("filler", b"small");
    for i in 0..3 {
        assert!(engine.mark_kv_unreadable(format!("k{i}").as_bytes(), KvFault::Missing));
    }
    engine.checkpoint().unwrap_or_else(|err| panic!("{err}"));
    let before = engine.kv_lsn(b"k3");

    let done = engine.compact(1).unwrap_or_else(|err| panic!("{err}"));

    assert_eq!(done, 1);
    assert_ne!(engine.kv_lsn(b"k3"), before);
    engine.close().unwrap_or_else(|err| panic!("{err}"));
}

#[test]
fn test_an_impossible_skipped_key_count_is_refused() {
    let _setup = setup();
    put(SECRET, b"value");
    mark(SECRET);
    let dir = TempDir::new();
    let (path, _) = backup::write_file_skipping_unreadable(dir.path(), Time::now())
        .unwrap_or_else(|err| panic!("{err}"));
    let parts = entries(&path);

    for (count, expected) in [
        ("-1", "invalid KV key count -1"),
        ("1", "format version 1 cannot list skipped documents"),
    ] {
        let mut changed = parts.clone();
        for (name, body) in &mut changed {
            if name == "manifest.json" {
                let text = String::from_utf8_lossy(body)
                    .replace(r#""format_version": 2"#, r#""format_version": 1"#)
                    .replace(
                        r#""skipped_kv_keys": 1"#,
                        &format!(r#""skipped_kv_keys": {count}"#),
                    );
                *body = text.into_bytes();
            }
        }
        let tampered = dir.path().join("changed.tar.gz");
        pack(&changed, &tampered);

        let file = File::open(&tampered).unwrap_or_else(|err| panic!("{err}"));
        let refused = match backup::verify(file) {
            Ok(_) => panic!("the archive was accepted"),
            Err(err) => err.to_string(),
        };

        assert!(refused.contains(expected), "{count}: {refused}");
    }
}

#[test]
fn test_the_log_gives_the_number_of_unreadable_keys_without_their_names() {
    let _setup = setup();
    for n in 0..13 {
        let key = format!("lost{n:02}");
        put(&key, b"value");
        mark(&key);
    }
    let dir = TempDir::new();
    let log = DebugLog::new();

    let (_, manifest) = backup::write_file_skipping_unreadable(dir.path(), Time::now())
        .unwrap_or_else(|err| panic!("{err}"));

    let text = log.text();
    assert_eq!(manifest.skipped_kv_keys, 13);
    assert!(text.contains("KV keys that cannot be read: 13, "), "{text}");
    assert!(!text.contains("lost0"), "{text}");
}

fn download_backup() -> Vec<u8> {
    let server = Server::new(ServerConfig::new(http_api::close_after_unread_body(
        boot::new_http_handler(boot::new_router()),
    )));
    let ln = bind_tcp4("127.0.0.1:0").unwrap_or_else(|err| panic!("{err}"));
    let addr = ln.local_addr().unwrap_or_else(|err| panic!("{err}"));
    let serving = server.clone();
    let thread = std::thread::spawn(move || serving.serve(ln));

    let mut conn = TcpStream::connect(addr).unwrap_or_else(|err| panic!("{err}"));
    let _ = conn.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = conn.write_all(b"GET /api/backup HTTP/1.1\r\nHost: h\r\nConnection: close\r\n\r\n");
    let mut answer = Vec::new();
    let _ = conn.read_to_end(&mut answer);
    let _ = server.shutdown();
    let _ = thread.join();

    answer
}

fn archive_data_sent(answer: &[u8]) -> Vec<u8> {
    let body = answer
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|at| &answer[at + 4..])
        .unwrap_or_default();
    let mut compressed = Vec::new();
    let _ =
        ChunkedReader::new(BufReader::with_capacity(64 << 10, body)).read_to_end(&mut compressed);
    let mut data = Vec::new();
    if let Ok(mut reader) = gzip::new_reader(compressed.as_slice()) {
        let _ = reader.read_to_end(&mut data);
    }

    data
}

fn failed_downloads(log: &DebugLog) -> usize {
    log.text()
        .lines()
        .filter(|line| line.contains("msg=\"backup failed\"") && line.contains("output=download"))
        .count()
}

#[test]
fn test_no_key_name_reaches_the_log_or_an_answer() {
    let _setup = setup();
    put(SECRET, b"value");
    assert!(!archive_data_sent(&download_backup()).is_empty());
    storage::put_key_value(b"hidden\xff", b"v").unwrap_or_else(|err| panic!("{err}"));
    let dir = TempDir::new();
    let log = DebugLog::new();
    let mut seen = String::new();

    for unreadable in [false, true] {
        if unreadable {
            mark(SECRET);
        }
        backup::run_periodic(&dir.path().to_string_lossy(), 1);
        let failures = failed_downloads(&log);
        let answer = download_backup();
        assert_eq!(failed_downloads(&log), failures + 1, "{}", log.text());
        assert!(archive_data_sent(&answer).is_empty(), "{unreadable}");
        seen.push_str(&String::from_utf8_lossy(&answer));
    }

    seen.push_str(&log.text());
    assert!(seen.contains("periodic backup failed"), "{seen}");
    for name in ["hidden", SECRET] {
        assert!(!seen.contains(name), "{name}: {seen}");
    }
}

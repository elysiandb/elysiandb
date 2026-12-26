use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use elysiandb::api;
use elysiandb::ariane::{self, Engine, INDEX_SORT, IndexSpec, Options, Snapshot};
use elysiandb::boot;
use elysiandb::configuration::Config;
use elysiandb::durable::{DirEntry, File, Fs, FsError, OpenFlags, OsFs};
use elysiandb::gocompat::json::{self, Map, Value};
use elysiandb::httpd::RequestCtx;
use elysiandb::journal;
use elysiandb::log::{self, Options as LogOptions};
use elysiandb::storage;
use elysiandb::sync::Mutex;
use elysiandb::transport::http::api as http_api;

use crate::long_transfers::{
    KeptStore, Running, dechunk, documents, fill, read_until_len, reopen, store_with, text,
    write_document,
};
use crate::tempdir::TempDir;

const DOCUMENTS: usize = 512;
const BYTES: usize = 64 << 10;

fn id(i: usize) -> String {
    format!("d{i:05}")
}

fn checkpoint() {
    storage::checkpoint().unwrap_or_else(|err| panic!("cannot checkpoint: {err}"));
}

fn write_and_checkpoint(rounds: std::ops::Range<usize>) {
    for round in rounds {
        write_document(&id(1), format!("round {round}"));
        checkpoint();
    }
}

fn rewrite_compact_and_retire() {
    for i in (0..DOCUMENTS).filter(|i| i % 4 != 0) {
        write_document(&id(i), text(i + DOCUMENTS, BYTES));
    }
    checkpoint();
    let engine = storage::engine().expect("the engine");
    let compacted = engine
        .compact(1000)
        .unwrap_or_else(|err| panic!("cannot compact: {err}"));
    assert!(compacted > 0, "nothing was compacted");
    write_and_checkpoint(0..2);
    thread::sleep(Duration::from_millis(50));
    write_and_checkpoint(2..4);
    thread::sleep(Duration::from_millis(100));

    let first = engine.folder().join("log").join(journal::segment_name(1));
    assert!(
        !first.exists(),
        "the first log segment was not retired, the test proves nothing"
    );
}

#[test]
fn test_an_export_keeps_every_document_while_its_files_are_retired() {
    let _setup = crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = false;
        cfg.server.http.write_timeout_seconds = 120;
    });
    let _store = store_with(|hooks| {
        hooks.retired_file_grace = Some(Duration::from_millis(1));
        hooks.segment_size = Some(1 << 20);
    });
    fill(DOCUMENTS, BYTES);

    let running = Running::serve(boot::new_http_server());
    let mut conn = running.get("/api/export");
    let mut raw = Vec::new();
    read_until_len(&mut conn, &mut raw, 1 << 20);

    rewrite_compact_and_retire();
    assert_eq!(
        running.server.open_connections(),
        1,
        "the export was over before the files were retired"
    );
    conn.read_to_end(&mut raw).expect("the rest of the export");

    let head = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("no response head");
    eprintln!("export: {:?}", String::from_utf8_lossy(&raw[..head]));
    let body = dechunk(&raw).expect("the export was cut");
    let exported = documents(&body);
    eprintln!(
        "export: complete response of {} bytes, {} of {DOCUMENTS} documents",
        body.len(),
        exported.len()
    );

    assert_eq!(exported.len(), DOCUMENTS);
    for i in 0..DOCUMENTS {
        assert!(
            exported.get(&id(i)) == Some(&text(i, BYTES)),
            "document {i} is not the one of the start of the export"
        );
    }
}

const MARKER: &str = "this document cannot be read";

#[derive(Clone, Default)]
struct Damage {
    armed: Arc<AtomicBool>,
    refused: Arc<AtomicUsize>,
}

struct DamagedFile {
    file: Arc<dyn File>,
    log: bool,
    damage: Damage,
}

impl File for DamagedFile {
    fn read_at(&self, buf: &mut [u8], off: u64) -> (usize, Option<FsError>) {
        let (n, err) = self.file.read_at(buf, off);
        if self.log
            && self.damage.armed.load(Ordering::SeqCst)
            && buf[..n]
                .windows(MARKER.len())
                .any(|w| w == MARKER.as_bytes())
        {
            self.damage.refused.fetch_add(1, Ordering::SeqCst);
            return (
                0,
                Some(FsError::bare(io::Error::other("injected read failure"))),
            );
        }
        (n, err)
    }

    fn write_at(&self, buf: &[u8], off: u64) -> (usize, Option<FsError>) {
        self.file.write_at(buf, off)
    }

    fn sync(&self) -> Result<(), FsError> {
        self.file.sync()
    }

    fn truncate(&self, size: u64) -> Result<(), FsError> {
        self.file.truncate(size)
    }

    fn close(&self) -> Result<(), FsError> {
        self.file.close()
    }

    fn size(&self) -> Result<u64, FsError> {
        self.file.size()
    }
}

struct DamagedFs {
    damage: Damage,
}

impl Fs for DamagedFs {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        let file = OsFs.open_file(path, flags, mode)?;
        Ok(Arc::new(DamagedFile {
            file,
            log: path.extension().is_some_and(|x| x == "seg"),
            damage: self.damage.clone(),
        }))
    }

    fn remove(&self, path: &Path) -> Result<(), FsError> {
        OsFs.remove(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<(), FsError> {
        OsFs.rename(from, to)
    }

    fn read_dir(&self, path: &Path) -> Result<Vec<DirEntry>, FsError> {
        OsFs.read_dir(path)
    }

    fn mkdir_all(&self, path: &Path, mode: u32) -> Result<(), FsError> {
        OsFs.mkdir_all(path, mode)
    }

    fn sync_dir(&self, path: &Path) -> Result<(), FsError> {
        OsFs.sync_dir(path)
    }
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

struct RestoreLog;

impl Drop for RestoreLog {
    fn drop(&mut self) {
        log::set_output(None, false);
        let _ = log::configure(&LogOptions::default());
    }
}

#[test]
fn test_an_export_with_an_unreadable_document_is_cut_and_names_it() {
    let _setup = crate::hook::setup_with(|cfg| cfg.api.hooks.enabled = false);
    let damage = Damage::default();
    let _store = store_with(|hooks| {
        hooks.fs = Some(Arc::new(DamagedFs {
            damage: damage.clone(),
        }));
        hooks.value_cache_bytes = Some(Arc::new(|_: &Config| 1));
    });
    fill(5, 100);
    write_document("unreadable-doc", MARKER.to_string());
    reopen();

    let captured = Captured::default();
    let _ = log::configure(&LogOptions::default());
    log::set_output(Some(Box::new(captured.clone())), false);
    let _restore = RestoreLog;
    log::info("capture probe", &[]);
    assert!(
        captured.text().contains("capture probe"),
        "the log is not captured"
    );

    let running = Running::serve(boot::new_http_server());
    damage.armed.store(true, Ordering::SeqCst);
    let mut conn = running.get("/api/export");
    let mut raw = Vec::new();
    let _ = conn.read_to_end(&mut raw);
    damage.armed.store(false, Ordering::SeqCst);

    eprintln!("export: received {:?}", String::from_utf8_lossy(&raw));
    let text = captured.text();
    eprintln!(
        "export: errors logged {:?}",
        text.lines()
            .filter(|line| line.contains("level=ERROR"))
            .collect::<Vec<_>>()
    );
    assert!(
        damage.refused.load(Ordering::SeqCst) >= 1,
        "the document was not refused, the test proves nothing"
    );
    assert!(
        dechunk(&raw).is_none(),
        "the export ended as a complete response without the document"
    );
    assert!(
        text.lines().any(|line| line.contains("level=ERROR")
            && line.contains("a document cannot be read, the export was cut")
            && line.contains("items")
            && line.contains("unreadable-doc")),
        "no error names the document: {text}"
    );
}

const HTTP_11: &[u8] = b"GET /api/export HTTP/1.1\r\nHost: h\r\nConnection: close\r\n\r\n";
const HTTP_10: &[u8] = b"GET /api/export HTTP/1.0\r\nHost: h\r\n\r\n";
const UNREADABLE_DOCUMENT: &str = "a document cannot be read, the export was cut";
const UNREADABLE_PAGE: &str = "a page cannot be read, the export was cut";
const NULL_DOCUMENT: &str = "a document stored as null was left out of the export";
const BROKEN: &[u8] = br#"{"id":"broken","#;

fn capture() -> (Captured, RestoreLog) {
    let captured = Captured::default();
    let _ = log::configure(&LogOptions::default());
    log::set_output(Some(Box::new(captured.clone())), false);
    let restore = RestoreLog;
    log::info("capture probe", &[]);
    assert!(
        captured.text().contains("capture probe"),
        "the log is not captured"
    );
    (captured, restore)
}

fn lines(captured: &Captured, needle: &str) -> Vec<String> {
    captured
        .text()
        .lines()
        .filter(|line| line.contains(needle))
        .map(str::to_string)
        .collect()
}

fn field<'a>(line: &'a str, name: &str) -> &'a str {
    let key = format!(" {name}=");
    let start = line
        .find(&key)
        .unwrap_or_else(|| panic!("no {name} in {line}"))
        + key.len();
    let rest = &line[start..];
    &rest[..rest.find(' ').unwrap_or(rest.len())]
}

fn write_other(entity: &[u8], id: &str, body: String) {
    let mut d = Map::from([
        ("id".to_string(), Value::String(id.to_string())),
        ("body".to_string(), Value::String(body)),
    ]);
    assert!(api::write_entity(entity, &mut d).is_empty());
}

fn store_raw(entity: &[u8], id: &str, bytes: &[u8]) {
    storage::engine()
        .expect("the engine")
        .update(|tx| tx.put_bytes(entity, id.as_bytes(), bytes.to_vec(), None))
        .unwrap_or_else(|err| panic!("cannot write: {err}"));
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn read_all(running: &Running, request: &[u8]) -> Vec<u8> {
    let mut conn = running.send(request);
    let mut raw = Vec::new();
    let _ = conn.read_to_end(&mut raw);
    raw
}

fn received(raw: &[u8]) -> Vec<u8> {
    let Some(head) = find(raw, b"\r\n\r\n") else {
        assert!(raw.is_empty(), "a response without the end of its head");
        return Vec::new();
    };
    let mut rest = &raw[head + 4..];
    let mut out = Vec::new();
    while let Some(line) = find(rest, b"\r\n") {
        let size = std::str::from_utf8(&rest[..line])
            .ok()
            .and_then(|s| usize::from_str_radix(s, 16).ok())
            .expect("a chunk size");
        assert!(size != 0, "the last chunk was sent");
        rest = &rest[line + 2..];
        out.extend_from_slice(&rest[..size.min(rest.len())]);
        rest = rest.get(size + 2..).unwrap_or_default();
    }
    out
}

fn assert_cut(raw: &[u8]) -> Vec<u8> {
    assert!(dechunk(raw).is_none(), "the response is complete");
    let body = received(raw);
    assert!(
        json::unmarshal_value(&body).is_err(),
        "the received body is valid JSON"
    );
    body
}

fn complete_export(running: &Running) -> Vec<u8> {
    dechunk(&read_all(running, HTTP_11)).expect("the export was cut")
}

fn post_import(running: &Running, dump: &[u8]) -> (String, String) {
    post(running, "/api/import", dump)
}

fn post(running: &Running, path: &str, body: &[u8]) -> (String, String) {
    let mut request = format!(
        "POST {path} HTTP/1.1\r\nHost: h\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    request.extend_from_slice(body);
    let raw = read_all(running, &request);
    let head = find(&raw, b"\r\n\r\n").expect("no response head");
    let status = String::from_utf8_lossy(&raw[..find(&raw, b"\r\n").expect("a status line")]);
    (
        status.into_owned(),
        String::from_utf8_lossy(&raw[head + 4..]).into_owned(),
    )
}

fn without_hooks() -> crate::hook::Setup {
    crate::hook::setup_with(|cfg| cfg.api.hooks.enabled = false)
}

fn small_cache_store() -> KeptStore {
    store_with(|hooks| hooks.value_cache_bytes = Some(Arc::new(|_: &Config| 1)))
}

fn two_entities(size: usize) {
    fill(12, size);
    for i in 0..3 {
        write_other(b"zz", &format!("z{i}"), text(100 + i, size));
    }
}

#[test]
fn test_a_damaged_document_cuts_the_export_wherever_it_is() {
    let _setup = without_hooks();
    let _store = small_cache_store();
    two_entities(2000);
    let (captured, _restore) = capture();
    let running = Running::serve(boot::new_http_server());
    let good = complete_export(&running);

    let places: [(&[u8], &str, String); 4] = [
        (b"items", "d00000", text(0, 2000)),
        (b"items", "d00006", text(6, 2000)),
        (b"items", "d00011", text(11, 2000)),
        (b"zz", "z2", text(102, 2000)),
    ];
    for (entity, id, body) in places {
        store_raw(entity, id, BROKEN);
        let before = find(&good, format!("\"{id}\"").as_bytes()).expect("the document");
        for request in [HTTP_11, HTTP_10] {
            let errors = lines(&captured, UNREADABLE_DOCUMENT).len();
            let raw = read_all(&running, request);
            let got = assert_cut(&raw);
            assert!(good.starts_with(&got), "{id}: other bytes were sent");
            assert!(got.len() < before, "{id}: {} bytes received", got.len());
            if before > 8192 {
                assert!(
                    raw.starts_with(b"HTTP/1.1 200 "),
                    "{id}: nothing was received"
                );
                assert!(find(&raw, b"Transfer-Encoding: chunked").is_some());
                assert!(!got.is_empty(), "{id}: no body was received");
            }
            running.wait_closed();
            let logged = lines(&captured, UNREADABLE_DOCUMENT);
            assert_eq!(logged.len(), errors + 1, "{id}");
            let line = logged.last().expect("a line");
            assert!(line.contains("level=ERROR"), "{line}");
            assert!(line.contains("component=api"), "{line}");
            assert_eq!(field(line, "entity").as_bytes(), entity);
            assert_eq!(field(line, "id"), id);
            assert!(line.contains(" err="), "{line}");
        }
        write_other(entity, id, body);
        assert!(complete_export(&running) == good, "{id} was not put back");
    }
}

#[test]
fn test_an_export_writes_nothing_after_an_unreadable_document() {
    let _setup = without_hooks();
    let _store = small_cache_store();
    two_entities(100);
    let written = || {
        let mut ctx = RequestCtx::new();
        http_api::export_controller(&mut ctx);
        ctx.response.body().to_vec()
    };
    let good = written();

    for (entity, id, body, first) in [
        (b"items".as_slice(), "d00000", text(0, 100), true),
        (b"items", "d00011", text(11, 100), false),
        (b"zz", "z0", text(100, 100), true),
        (b"zz", "z2", text(102, 100), false),
    ] {
        store_raw(entity, id, BROKEN);
        let at = find(&good, format!("\"id\":\"{id}\"").as_bytes()).expect("the document");
        let start = good[..at]
            .iter()
            .rposition(|&b| b == b'{')
            .expect("the start of the document");
        let end = if first { start } else { start - 1 };
        assert_eq!(
            String::from_utf8_lossy(&written()),
            String::from_utf8_lossy(&good[..end]),
            "{id}"
        );
        write_other(entity, id, body);
    }
}

#[test]
fn test_a_small_export_with_a_damaged_document_is_cut() {
    let _setup = without_hooks();
    let _store = small_cache_store();
    fill(3, 20);
    let (captured, _restore) = capture();
    let running = Running::serve(boot::new_http_server());
    let good = complete_export(&running);
    assert!(good.len() < 4096);

    for id in ["d00000", "d00002"] {
        store_raw(b"items", id, BROKEN);
        for request in [HTTP_11, HTTP_10] {
            let raw = read_all(&running, request);
            let got = assert_cut(&raw);
            assert!(good.starts_with(&got));
            running.wait_closed();
        }
        write_document(id, text(0, 20));
    }
    assert_eq!(lines(&captured, UNREADABLE_DOCUMENT).len(), 4);
}

#[test]
fn test_an_unreadable_hook_is_deleted_and_created_again_with_the_same_id() {
    let _setup = crate::hook::setup_with(|_| {});
    let _store = small_cache_store();
    fill(3, 20);
    let (captured, _restore) = capture();
    let running = Running::serve(boot::new_http_server());
    let hook = br#"{"id":"hk","name":"audit","event":"post_read","language":"javascript","script":"function postRead(ctx) { return ctx.entity; }","priority":1,"enabled":false}"#;
    let (status, body) = post(&running, "/api/hook/items", hook);
    assert!(status.contains(" 200 "), "{status} {body}");
    let good = complete_export(&running);
    assert!(find(&good, br#""id":"hk""#).is_some());

    store_raw(b"_elysiandb_core_hook", "hk", BROKEN);
    assert_cut(&read_all(&running, HTTP_11));
    running.wait_closed();
    let logged = lines(&captured, UNREADABLE_DOCUMENT);
    assert_eq!(logged.len(), 1);
    assert_eq!(field(&logged[0], "entity"), "_elysiandb_core_hook");
    assert_eq!(field(&logged[0], "id"), "hk");

    let delete = b"DELETE /api/hook/items/hk HTTP/1.1\r\nHost: h\r\nConnection: close\r\n\r\n";
    let answer = read_all(&running, delete);
    assert!(
        answer.starts_with(b"HTTP/1.1 200 "),
        "{}",
        String::from_utf8_lossy(&answer)
    );
    let (status, body) = post(&running, "/api/hook/items", hook);
    assert!(status.contains(" 200 "), "{status} {body}");
    assert!(
        complete_export(&running) == good,
        "the hook was not put back"
    );

    drop(running);
    reopen();
    let running = Running::serve(boot::new_http_server());
    assert!(complete_export(&running) == good, "lost by the restart");
}

#[test]
fn test_a_replaced_unreadable_document_is_found_by_its_new_value_only() {
    let _setup = without_hooks();
    let damage = Damage::default();
    let _store = store_with(|hooks| {
        hooks.fs = Some(Arc::new(DamagedFs {
            damage: damage.clone(),
        }));
        hooks.value_cache_bytes = Some(Arc::new(|_: &Config| 1));
    });
    for (key, color, body) in [
        ("other-red", "red", "readable"),
        ("unreadable-doc", "red", MARKER),
        ("other-blue", "blue", "readable"),
    ] {
        let mut d = Map::from([
            ("id".to_string(), Value::String(key.to_string())),
            ("color".to_string(), Value::String(color.to_string())),
            ("body".to_string(), Value::String(body.to_string())),
        ]);
        assert!(api::write_entity(b"items", &mut d).is_empty());
    }
    reopen();

    let found = |running: &Running, color: &str| {
        let request = format!(
            "GET /api/items?filter[color][eq]={color} HTTP/1.1\r\nHost: h\r\nConnection: close\r\n\r\n"
        );
        let raw = read_all(running, request.as_bytes());
        assert!(
            raw.starts_with(b"HTTP/1.1 200 "),
            "{}",
            String::from_utf8_lossy(&raw)
        );
        find(&raw, br#""unreadable-doc""#).is_some()
    };

    let running = Running::serve(boot::new_http_server());
    let engine = storage::engine().expect("the engine");
    for kind in [ariane::INDEX_FILTER, ariane::INDEX_SORT] {
        assert!(
            engine.ensure_index(b"items", &ariane::IndexSpec::new(kind, "color")),
            "the index is not built"
        );
    }
    drop(engine);
    assert!(found(&running, "red"));
    assert!(!found(&running, "blue"));

    damage.armed.store(true, Ordering::SeqCst);
    assert_cut(&read_all(&running, HTTP_11));
    running.wait_closed();
    assert!(
        damage.refused.load(Ordering::SeqCst) >= 1,
        "the document was not refused, the test proves nothing"
    );

    let (status, body) = post(
        &running,
        "/api/items",
        br#"{"id":"unreadable-doc","color":"blue","body":"replaced"}"#,
    );
    assert!(status.contains(" 200 "), "{status} {body}");
    damage.armed.store(false, Ordering::SeqCst);
    assert!(!found(&running, "red"), "found by its old value");
    assert!(found(&running, "blue"), "not found by its new value");

    checkpoint();
    drop(running);
    reopen();
    let running = Running::serve(boot::new_http_server());
    assert!(
        !found(&running, "red"),
        "found by its old value after a restart"
    );
    assert!(
        found(&running, "blue"),
        "not found by its new value after a restart"
    );
}

#[test]
fn test_a_document_that_is_not_an_object_cuts_the_export() {
    let _setup = without_hooks();
    let _store = small_cache_store();
    fill(3, 20);
    let (captured, _restore) = capture();
    let running = Running::serve(boot::new_http_server());

    for bytes in [br#""text""#.as_slice(), b"[1]", b" null"] {
        store_raw(b"items", "d00001", bytes);
        assert_cut(&read_all(&running, HTTP_11));
        running.wait_closed();
    }
    assert_eq!(lines(&captured, UNREADABLE_DOCUMENT).len(), 3);
}

#[test]
fn test_the_cut_of_an_export_is_logged_with_the_request_id_of_the_access_log() {
    let _setup = crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = false;
        cfg.log.access_log = true;
    });
    let _store = small_cache_store();
    fill(3, 20);
    store_raw(b"items", "d00001", BROKEN);
    let (captured, _restore) = capture();
    let running = Running::serve(boot::new_http_server());

    let named = b"GET /api/export HTTP/1.1\r\nHost: h\r\nX-Request-Id: cut-me.1\r\nConnection: close\r\n\r\n";
    for (request, given) in [(named.as_slice(), Some("cut-me.1")), (HTTP_11, None)] {
        let seen = lines(&captured, UNREADABLE_DOCUMENT).len();
        assert_cut(&read_all(&running, request));
        running.wait_closed();
        let logged = lines(&captured, UNREADABLE_DOCUMENT);
        assert_eq!(logged.len(), seen + 1);
        let id = field(logged.last().expect("a line"), "request_id").to_string();
        assert!(!id.is_empty() && id != "\"\"", "no request id");
        if let Some(given) = given {
            assert_eq!(id, given);
        }
        let access = lines(&captured, "msg=request ");
        let last = access.last().expect("an access line");
        assert_eq!(field(last, "request_id"), id, "{last}");
    }
}

#[test]
fn test_a_document_stored_as_null_is_left_out_and_the_export_imports() {
    let _setup = without_hooks();
    let _store = small_cache_store();
    fill(5, 20);
    write_other(b"only", "o1", text(1, 20));
    store_raw(b"items", "d00000", b"null");
    store_raw(b"items", "d00004", b"null");
    store_raw(b"only", "o1", b"null");
    let (captured, _restore) = capture();
    let running = Running::serve(boot::new_http_server());

    let body = complete_export(&running);
    let kept = documents(&body);
    assert_eq!(
        kept.keys().map(String::as_str).collect::<Vec<_>>(),
        ["d00001", "d00002", "d00003"]
    );
    assert!(find(&body, br#""only":[]"#).is_some());
    let warned = lines(&captured, NULL_DOCUMENT);
    assert_eq!(
        warned
            .iter()
            .map(|line| (field(line, "entity"), field(line, "id")))
            .collect::<Vec<_>>(),
        [("items", "d00000"), ("items", "d00004"), ("only", "o1")]
    );
    assert!(warned.iter().all(|line| line.contains("level=WARN")));
    assert!(lines(&captured, "level=ERROR").is_empty());

    let (status, answer) = post_import(&running, &body);
    assert!(status.starts_with("HTTP/1.1 200 "), "{status}: {answer}");
    assert!(
        complete_export(&running) == body,
        "the import changed the data"
    );
}

#[test]
fn test_a_cut_export_file_is_refused_by_the_import_and_nothing_is_written() {
    let _setup = without_hooks();
    let _store = small_cache_store();
    fill(12, 2000);
    let running = Running::serve(boot::new_http_server());
    let good = complete_export(&running);
    store_raw(b"items", "d00011", BROKEN);
    let cut = assert_cut(&read_all(&running, HTTP_11));
    assert!(!cut.is_empty());
    write_document("d00011", text(11, 2000));
    write_document("d00000", "changed since".to_string());
    let now = complete_export(&running);

    for dump in [cut.as_slice(), &good[..good.len() - 1]] {
        let (status, answer) = post_import(&running, dump);
        assert!(status.starts_with("HTTP/1.1 400 "), "{status}: {answer}");
        assert_eq!(answer, r#"{"error":"invalid JSON dump"}"#);
        assert!(complete_export(&running) == now, "something was written");
    }
}

#[test]
fn test_an_export_with_an_unreadable_page_is_cut_and_logged() {
    let _setup = without_hooks();
    let damage = PageDamage::default();
    let _store = store_with(|hooks| {
        hooks.fs = Some(Arc::new(PageFs {
            damage: damage.clone(),
        }));
        hooks.page_cache_bytes = Some(Arc::new(|_: &Config| 1));
    });
    fill(3000, 20);
    checkpoint();
    reopen();
    let (captured, _restore) = capture();
    let running = Running::serve(boot::new_http_server());

    damage.armed.store(true, Ordering::SeqCst);
    for request in [HTTP_11, HTTP_10] {
        assert_cut(&read_all(&running, request));
        running.wait_closed();
    }
    damage.armed.store(false, Ordering::SeqCst);

    assert!(
        damage.refused.load(Ordering::SeqCst) >= 1,
        "no page was refused, the test proves nothing"
    );
    let logged = lines(&captured, UNREADABLE_PAGE);
    assert_eq!(logged.len(), 2, "{}", captured.text());
    for line in &logged {
        assert!(line.contains("level=ERROR"), "{line}");
        assert!(line.contains("component=api"), "{line}");
        assert_eq!(field(line, "entity"), "items");
        assert!(line.contains(" err="), "{line}");
        assert!(line.contains(" request_id="), "{line}");
    }
}

#[test]
fn test_an_export_stops_reading_and_logs_no_error_when_its_reader_goes_away() {
    let _setup = crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = false;
        cfg.server.http.write_timeout_seconds = 1;
    });
    let reads = Arc::new(AtomicUsize::new(0));
    let _store = store_with(|hooks| {
        hooks.fs = Some(Arc::new(CountingFs {
            reads: reads.clone(),
        }));
        hooks.value_cache_bytes = Some(Arc::new(|_: &Config| 1));
    });
    fill(DOCUMENTS, BYTES);
    reopen();
    let (captured, _restore) = capture();
    let running = Running::serve(boot::new_http_server());

    for silent in [false, true] {
        reads.store(0, Ordering::SeqCst);
        let mut conn = running.get("/api/export");
        let mut raw = Vec::new();
        read_until_len(&mut conn, &mut raw, 256 << 10);
        let kept = silent.then_some(conn);
        running.wait_closed();
        drop(kept);
        let read = reads.load(Ordering::SeqCst);
        assert!(
            read > 0 && read < DOCUMENTS / 2,
            "silent {silent}: {read} documents read"
        );
    }
    assert!(
        lines(&captured, "the export was cut").is_empty(),
        "{}",
        captured.text()
    );
}

#[derive(Clone, Default)]
struct PageDamage {
    armed: Arc<AtomicBool>,
    refused: Arc<AtomicUsize>,
}

struct PageFile {
    file: Arc<dyn File>,
    pages: bool,
    damage: PageDamage,
}

impl File for PageFile {
    fn read_at(&self, buf: &mut [u8], off: u64) -> (usize, Option<FsError>) {
        if self.pages && self.damage.armed.load(Ordering::SeqCst) {
            self.damage.refused.fetch_add(1, Ordering::SeqCst);
            return (
                0,
                Some(FsError::bare(io::Error::other("injected page failure"))),
            );
        }
        self.file.read_at(buf, off)
    }

    fn write_at(&self, buf: &[u8], off: u64) -> (usize, Option<FsError>) {
        self.file.write_at(buf, off)
    }

    fn sync(&self) -> Result<(), FsError> {
        self.file.sync()
    }

    fn truncate(&self, size: u64) -> Result<(), FsError> {
        self.file.truncate(size)
    }

    fn close(&self) -> Result<(), FsError> {
        self.file.close()
    }

    fn size(&self) -> Result<u64, FsError> {
        self.file.size()
    }
}

struct PageFs {
    damage: PageDamage,
}

impl Fs for PageFs {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        let file = OsFs.open_file(path, flags, mode)?;
        Ok(Arc::new(PageFile {
            file,
            pages: path.extension().is_some_and(|x| x == "pgs"),
            damage: self.damage.clone(),
        }))
    }

    fn remove(&self, path: &Path) -> Result<(), FsError> {
        OsFs.remove(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<(), FsError> {
        OsFs.rename(from, to)
    }

    fn read_dir(&self, path: &Path) -> Result<Vec<DirEntry>, FsError> {
        OsFs.read_dir(path)
    }

    fn mkdir_all(&self, path: &Path, mode: u32) -> Result<(), FsError> {
        OsFs.mkdir_all(path, mode)
    }

    fn sync_dir(&self, path: &Path) -> Result<(), FsError> {
        OsFs.sync_dir(path)
    }
}

struct CountingFile {
    file: Arc<dyn File>,
    log: bool,
    reads: Arc<AtomicUsize>,
}

impl File for CountingFile {
    fn read_at(&self, buf: &mut [u8], off: u64) -> (usize, Option<FsError>) {
        if self.log && buf.len() >= BYTES {
            self.reads.fetch_add(1, Ordering::SeqCst);
        }
        self.file.read_at(buf, off)
    }

    fn write_at(&self, buf: &[u8], off: u64) -> (usize, Option<FsError>) {
        self.file.write_at(buf, off)
    }

    fn sync(&self) -> Result<(), FsError> {
        self.file.sync()
    }

    fn truncate(&self, size: u64) -> Result<(), FsError> {
        self.file.truncate(size)
    }

    fn close(&self) -> Result<(), FsError> {
        self.file.close()
    }

    fn size(&self) -> Result<u64, FsError> {
        self.file.size()
    }
}

struct CountingFs {
    reads: Arc<AtomicUsize>,
}

impl Fs for CountingFs {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        let file = OsFs.open_file(path, flags, mode)?;
        Ok(Arc::new(CountingFile {
            file,
            log: path.extension().is_some_and(|x| x == "seg"),
            reads: self.reads.clone(),
        }))
    }

    fn remove(&self, path: &Path) -> Result<(), FsError> {
        OsFs.remove(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<(), FsError> {
        OsFs.rename(from, to)
    }

    fn read_dir(&self, path: &Path) -> Result<Vec<DirEntry>, FsError> {
        OsFs.read_dir(path)
    }

    fn mkdir_all(&self, path: &Path, mode: u32) -> Result<(), FsError> {
        OsFs.mkdir_all(path, mode)
    }

    fn sync_dir(&self, path: &Path) -> Result<(), FsError> {
        OsFs.sync_dir(path)
    }
}

#[derive(Clone, Default)]
struct Tracked {
    open: Arc<Mutex<BTreeMap<PathBuf, usize>>>,
    removed: Arc<Mutex<Vec<PathBuf>>>,
    fail_pages: Arc<AtomicBool>,
    refused: Arc<AtomicUsize>,
}

impl Tracked {
    fn held(&self, extension: &str) -> usize {
        let open = self.open.lock();
        self.removed
            .lock()
            .iter()
            .filter(|path| path.extension().is_some_and(|x| x == extension))
            .filter(|path| open.get(*path).is_some_and(|&n| n > 0))
            .count()
    }

    fn removed(&self, extension: &str) -> usize {
        self.removed
            .lock()
            .iter()
            .filter(|path| path.extension().is_some_and(|x| x == extension))
            .count()
    }

    fn wait_released(&self, mut write: impl FnMut()) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.held("seg") + self.held("pgs") > 0 {
            assert!(
                Instant::now() < deadline,
                "{} log files and {} page files are still held",
                self.held("seg"),
                self.held("pgs")
            );
            write();
            thread::sleep(Duration::from_millis(20));
        }
    }
}

struct TrackedFile {
    file: Arc<dyn File>,
    path: PathBuf,
    tracked: Tracked,
}

impl Drop for TrackedFile {
    fn drop(&mut self) {
        if let Some(n) = self.tracked.open.lock().get_mut(&self.path) {
            *n -= 1;
        }
    }
}

impl File for TrackedFile {
    fn read_at(&self, buf: &mut [u8], off: u64) -> (usize, Option<FsError>) {
        if self.path.extension().is_some_and(|x| x == "pgs")
            && self.tracked.fail_pages.load(Ordering::SeqCst)
        {
            self.tracked.refused.fetch_add(1, Ordering::SeqCst);
            return (
                0,
                Some(FsError::bare(io::Error::other("injected page failure"))),
            );
        }
        self.file.read_at(buf, off)
    }

    fn write_at(&self, buf: &[u8], off: u64) -> (usize, Option<FsError>) {
        self.file.write_at(buf, off)
    }

    fn sync(&self) -> Result<(), FsError> {
        self.file.sync()
    }

    fn truncate(&self, size: u64) -> Result<(), FsError> {
        self.file.truncate(size)
    }

    fn close(&self) -> Result<(), FsError> {
        self.file.close()
    }

    fn size(&self) -> Result<u64, FsError> {
        self.file.size()
    }
}

struct TrackedFs {
    tracked: Tracked,
}

impl Fs for TrackedFs {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        let file = OsFs.open_file(path, flags, mode)?;
        *self
            .tracked
            .open
            .lock()
            .entry(path.to_path_buf())
            .or_default() += 1;
        Ok(Arc::new(TrackedFile {
            file,
            path: path.to_path_buf(),
            tracked: self.tracked.clone(),
        }))
    }

    fn remove(&self, path: &Path) -> Result<(), FsError> {
        self.tracked.removed.lock().push(path.to_path_buf());
        OsFs.remove(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<(), FsError> {
        OsFs.rename(from, to)
    }

    fn read_dir(&self, path: &Path) -> Result<Vec<DirEntry>, FsError> {
        OsFs.read_dir(path)
    }

    fn mkdir_all(&self, path: &Path, mode: u32) -> Result<(), FsError> {
        OsFs.mkdir_all(path, mode)
    }

    fn sync_dir(&self, path: &Path) -> Result<(), FsError> {
        OsFs.sync_dir(path)
    }
}

fn tracked_store(tracked: &Tracked) -> KeptStore {
    store_with(|hooks| {
        hooks.fs = Some(Arc::new(TrackedFs {
            tracked: tracked.clone(),
        }));
        hooks.retired_file_grace = Some(Duration::from_millis(1));
        hooks.segment_size = Some(1 << 20);
        hooks.value_cache_bytes = Some(Arc::new(|_: &Config| 1));
        hooks.page_cache_bytes = Some(Arc::new(|_: &Config| 1));
    })
}

#[test]
fn test_an_interrupted_export_leaves_no_file_held() {
    let _setup = crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = false;
        cfg.server.http.write_timeout_seconds = 120;
    });
    let tracked = Tracked::default();
    let _store = tracked_store(&tracked);
    fill(DOCUMENTS, BYTES);
    checkpoint();
    reopen();
    let (captured, _restore) = capture();
    let running = Running::serve(boot::new_http_server());

    tracked.fail_pages.store(true, Ordering::SeqCst);
    assert_cut(&read_all(&running, HTTP_11));
    running.wait_closed();
    tracked.fail_pages.store(false, Ordering::SeqCst);
    assert!(tracked.refused.load(Ordering::SeqCst) >= 1);
    assert_eq!(lines(&captured, UNREADABLE_PAGE).len(), 1);

    store_raw(b"items", &id(200), BROKEN);
    assert_cut(&read_all(&running, HTTP_11));
    running.wait_closed();
    write_document(&id(200), text(200, BYTES));
    assert_eq!(lines(&captured, UNREADABLE_DOCUMENT).len(), 1);

    let mut conn = running.get("/api/export");
    read_until_len(&mut conn, &mut Vec::new(), 1 << 20);
    drop(conn);
    running.wait_closed();

    let mut ctx = RequestCtx::new();
    http_api::export_controller(&mut ctx);
    drop(ctx);

    rewrite_compact_and_retire();
    assert!(tracked.removed("seg") > 0, "no log file was removed");
    tracked.wait_released(|| write_document(&id(1), "after".to_string()));
}

#[test]
fn test_an_export_keeps_its_files_after_another_one_has_stopped() {
    let _setup = crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = false;
        cfg.server.http.write_timeout_seconds = 120;
    });
    let tracked = Tracked::default();
    let _store = tracked_store(&tracked);
    fill(DOCUMENTS, BYTES);
    let running = Running::serve(boot::new_http_server());

    let mut first = running.get("/api/export");
    read_until_len(&mut first, &mut Vec::new(), 1 << 20);
    let mut second = running.get("/api/export");
    let mut raw = Vec::new();
    read_until_len(&mut second, &mut raw, 1 << 20);

    drop(first);
    let deadline = Instant::now() + Duration::from_secs(30);
    while running.server.open_connections() != 1 {
        assert!(Instant::now() < deadline, "the first export did not stop");
        thread::sleep(Duration::from_millis(20));
    }

    rewrite_compact_and_retire();
    assert!(
        tracked.held("seg") > 0,
        "nothing is held for the second export"
    );
    second
        .read_to_end(&mut raw)
        .expect("the rest of the export");
    let exported = documents(&dechunk(&raw).expect("the export was cut"));
    assert_eq!(exported.len(), DOCUMENTS);
    for i in 0..DOCUMENTS {
        assert!(
            exported.get(&id(i)) == Some(&text(i, BYTES)),
            "document {i} is not the one of the start of the export"
        );
    }
    running.wait_closed();
    tracked.wait_released(|| write_document(&id(1), "after".to_string()));
}

fn put(e: &Engine, count: usize, v: &str) {
    e.update(|tx| {
        tx.ensure_type(b"items");
        for i in 0..count {
            let key = id(i);
            let doc = Map::from([
                ("id".to_string(), Value::String(key.clone())),
                ("v".to_string(), Value::String(v.to_string())),
            ]);
            tx.put(b"items", key.as_bytes(), &doc)?;
        }
        Ok(())
    })
    .unwrap_or_else(|err| panic!("cannot write: {err}"));
}

#[test]
fn test_held_log_and_page_files_are_closed_once_every_hold_is_dropped() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let tracked = Tracked::default();
    let e = ariane::open(Options {
        folder: dir.path().to_path_buf(),
        shards: 4,
        durability: journal::Mode::Write,
        segment_size: 4 << 10,
        page_segment_size: 32 << 10,
        page_cache_bytes: 64 << 20,
        cache_bytes: 1,
        retired_file_grace: Duration::from_millis(1),
        background: true,
        fs: Some(Arc::new(TrackedFs {
            tracked: tracked.clone(),
        })),
        ..Options::default()
    })
    .unwrap_or_else(|err| panic!("cannot open the engine: {err}"));
    put(&e, 2000, "old");
    e.checkpoint().expect("checkpoint");

    let first = e.hold_files();
    let second = e.hold_files();
    for round in 0..6 {
        put(&e, 2000, &format!("round {round}"));
        e.checkpoint().expect("checkpoint");
        e.compact(1000).expect("compact");
        e.compact_pages().expect("compact the pages");
    }
    thread::sleep(Duration::from_millis(50));
    put(&e, 1, "after");

    for extension in ["seg", "pgs"] {
        assert!(tracked.removed(extension) > 0, "no {extension} was removed");
    }
    let held = (tracked.held("seg"), tracked.held("pgs"));
    assert!(held.0 > 0 && held.1 > 0, "nothing is held: {held:?}");

    drop(first);
    thread::sleep(Duration::from_millis(100));
    put(&e, 1, "one hold left");
    assert!(tracked.held("seg") >= held.0 && tracked.held("pgs") >= held.1);

    drop(second);
    tracked.wait_released(|| put(&e, 1, "released"));
    e.close()
        .unwrap_or_else(|err| panic!("cannot close: {err}"));
}

fn retiring_engine(dir: &Path, tracked: &Tracked) -> Arc<Engine> {
    ariane::open(Options {
        folder: dir.to_path_buf(),
        shards: 4,
        durability: journal::Mode::Write,
        page_segment_size: 32 << 10,
        page_cache_bytes: 1,
        cache_bytes: 1,
        retired_file_grace: Duration::from_millis(1),
        background: true,
        fs: Some(Arc::new(TrackedFs {
            tracked: tracked.clone(),
        })),
        ..Options::default()
    })
    .unwrap_or_else(|err| panic!("cannot open the engine: {err}"))
}

fn wait_for_the_index(e: &Engine, spec: &IndexSpec) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while e.snapshot(b"items").index(spec).is_none() {
        assert!(Instant::now() < deadline, "the index is not ready");
        e.ensure_index(b"items", spec);
        thread::sleep(Duration::from_millis(10));
    }
}

fn rewrite_and_clean(e: &Engine, v: &str) {
    put(e, RETIRED_DOCUMENTS, v);
    e.checkpoint().expect("checkpoint");
    e.compact_pages().expect("compact the pages");
}

const RETIRED_DOCUMENTS: usize = 2000;

fn assert_reads(snap: &Snapshot, v: &str, count: usize) {
    for i in 0..count {
        let doc = snap
            .get(id(i).as_bytes())
            .unwrap_or_else(|| panic!("document {i} is missing"))
            .decode()
            .unwrap_or_else(|err| panic!("document {i} cannot be read: {err}"));
        assert_eq!(
            doc.get("v").and_then(Value::as_str),
            Some(v),
            "document {i}"
        );
    }
}

fn wait_for_the_closer() {
    thread::sleep(Duration::from_millis(100));
}

#[test]
fn a_slow_list_and_its_index_view_read_retired_pages_until_dropped() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let tracked = Tracked::default();
    let e = retiring_engine(dir.path(), &tracked);
    let sort = IndexSpec::new(INDEX_SORT, "v");
    put(&e, RETIRED_DOCUMENTS, "old");
    wait_for_the_index(&e, &sort);
    e.checkpoint().expect("checkpoint");

    let list = e.snapshot(b"items");
    let view = e
        .snapshot(b"items")
        .index(&sort)
        .expect("the index is ready");
    let before = tracked.removed("pgs");
    for round in 0..3 {
        rewrite_and_clean(&e, &format!("round {round}"));
    }
    wait_for_the_closer();

    let gone = tracked.removed("pgs") - before;
    assert!(gone > 0, "no page segment was removed");
    assert!(tracked.held("pgs") >= gone, "a removed file was closed");
    let loads = e.page_stats().loads;
    assert_reads(&list, "old", RETIRED_DOCUMENTS);
    assert!(e.page_stats().loads > loads, "no page was read from disk");
    drop(list);

    wait_for_the_closer();
    assert!(
        tracked.held("pgs") >= gone,
        "the index view was not protected"
    );
    let mut entries = 0;
    view.scan_prefix(b"", |_, _| {
        entries += 1;
        true
    });
    assert_eq!(entries, RETIRED_DOCUMENTS);
    drop(view);

    tracked.wait_released(|| {});
    e.close()
        .unwrap_or_else(|err| panic!("cannot close: {err}"));
}

#[test]
fn a_reader_older_than_two_removals_keeps_both_open() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let tracked = Tracked::default();
    let e = retiring_engine(dir.path(), &tracked);
    put(&e, RETIRED_DOCUMENTS, "old");
    e.checkpoint().expect("checkpoint");

    let first = e.snapshot(b"items");
    let before = tracked.removed("pgs");
    rewrite_and_clean(&e, "second");
    let after_first = tracked.removed("pgs") - before;
    let second = e.snapshot(b"items");
    rewrite_and_clean(&e, "third");
    let after_second = tracked.removed("pgs") - before;
    assert!(
        after_first > 0 && after_second > after_first,
        "two removals were expected: {after_first} then {after_second}"
    );

    drop(second);
    wait_for_the_closer();
    assert!(
        tracked.held("pgs") >= after_second,
        "a file was closed while an older reader was alive"
    );
    assert_reads(&first, "old", RETIRED_DOCUMENTS);

    drop(first);
    tracked.wait_released(|| {});
    e.close()
        .unwrap_or_else(|err| panic!("cannot close: {err}"));
}

#[test]
fn a_backup_reads_retired_pages_until_released() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let tracked = Tracked::default();
    let e = retiring_engine(dir.path(), &tracked);
    put(&e, RETIRED_DOCUMENTS, "old");
    e.checkpoint().expect("checkpoint");

    let point = e.point_in_time();
    let before = tracked.removed("pgs");
    for round in 0..3 {
        rewrite_and_clean(&e, &format!("round {round}"));
    }
    wait_for_the_closer();

    let gone = tracked.removed("pgs") - before;
    assert!(gone > 0, "no page segment was removed");
    assert!(tracked.held("pgs") >= gone, "a removed file was closed");
    assert_reads(
        &point.snapshots[b"items".as_slice()],
        "old",
        RETIRED_DOCUMENTS,
    );

    point.release();
    drop(point);
    tracked.wait_released(|| {});
    e.close()
        .unwrap_or_else(|err| panic!("cannot close: {err}"));
}

#[test]
fn removed_page_files_are_given_back_while_short_reads_go_on() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let tracked = Tracked::default();
    let e = retiring_engine(dir.path(), &tracked);
    put(&e, RETIRED_DOCUMENTS, "round 0");
    e.checkpoint().expect("checkpoint");

    let stop = Arc::new(AtomicBool::new(false));
    let reads = Arc::new(AtomicUsize::new(0));
    let reader = {
        let (e, stop, reads) = (e.clone(), stop.clone(), reads.clone());
        thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                let snap = e.snapshot(b"items");
                let v = snap
                    .get(id(0).as_bytes())
                    .and_then(|d| d.decode().ok())
                    .and_then(|m| m.get("v").and_then(Value::as_str).map(str::to_string))
                    .expect("the first document");
                assert_reads(&snap, &v, 200);
                reads.fetch_add(1, Ordering::SeqCst);
            }
        })
    };

    let before = tracked.removed("pgs");
    for round in 1..=8 {
        rewrite_and_clean(&e, &format!("round {round}"));
        tracked.wait_released(|| {});
    }
    stop.store(true, Ordering::SeqCst);
    reader.join().expect("a read failed");

    assert!(
        tracked.removed("pgs") > before,
        "no page segment was removed"
    );
    assert!(reads.load(Ordering::SeqCst) > 0, "the reader never ran");
    e.close()
        .unwrap_or_else(|err| panic!("cannot close: {err}"));
}

#[test]
fn an_entity_left_idle_does_not_keep_removed_files() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let tracked = Tracked::default();
    let e = retiring_engine(dir.path(), &tracked);
    e.update(|tx| {
        tx.ensure_type(b"quiet");
        tx.put(
            b"quiet",
            b"one",
            &Map::from([("id".to_string(), Value::String("one".to_string()))]),
        )
    })
    .unwrap_or_else(|err| panic!("cannot write: {err}"));
    put(&e, RETIRED_DOCUMENTS, "old");
    e.checkpoint().expect("checkpoint");

    let before = tracked.removed("pgs");
    for round in 0..3 {
        rewrite_and_clean(&e, &format!("round {round}"));
    }

    assert!(
        tracked.removed("pgs") > before,
        "no page segment was removed"
    );
    tracked.wait_released(|| {});
    assert!(e.snapshot(b"quiet").get(b"one").is_some());
    e.close()
        .unwrap_or_else(|err| panic!("cannot close: {err}"));
}

fn send_again_and_check(running: Running, id: &str) {
    let replacement = format!(r#"{{"id":"{id}","body":"sent again"}}"#);
    let (status, answer) = post(&running, "/api/items", replacement.as_bytes());
    assert!(status.starts_with("HTTP/1.1 200 "), "{status}: {answer}");
    let body = complete_export(&running);
    let kept = documents(&body);
    assert_eq!(kept.len(), 5);
    assert_eq!(kept.get(id).map(String::as_str), Some("sent again"));
    drop(running);

    reopen();
    let running = Running::serve(boot::new_http_server());
    assert!(
        complete_export(&running) == body,
        "the restart changed the data"
    );
}

#[test]
fn test_sending_a_damaged_or_truncated_document_again_replaces_it() {
    let _setup = without_hooks();
    let _store = small_cache_store();
    let whole = format!(r#"{{"id":"d00002","body":"{}"}}"#, text(2, 100));
    let forms: [&[u8]; 3] = [
        b"\x00\xffnot json",
        &whole.as_bytes()[..whole.len() / 2],
        b"[1]",
    ];
    for bytes in forms {
        fill(5, 100);
        store_raw(b"items", "d00002", bytes);
        let (captured, _restore) = capture();
        let running = Running::serve(boot::new_http_server());
        assert_cut(&read_all(&running, HTTP_11));
        running.wait_closed();
        let logged = lines(&captured, UNREADABLE_DOCUMENT);
        let line = logged.last().expect("no error names the document");
        assert_eq!(field(line, "entity"), "items");
        assert_eq!(field(line, "id"), "d00002");

        send_again_and_check(running, "d00002");
    }
}

#[test]
fn test_sending_a_document_the_disk_refuses_again_replaces_it() {
    let _setup = without_hooks();
    let damage = Damage::default();
    let _store = store_with(|hooks| {
        hooks.fs = Some(Arc::new(DamagedFs {
            damage: damage.clone(),
        }));
        hooks.value_cache_bytes = Some(Arc::new(|_: &Config| 1));
    });
    fill(4, 100);
    write_document("unreadable-doc", MARKER.to_string());
    reopen();
    let (captured, _restore) = capture();
    let running = Running::serve(boot::new_http_server());
    damage.armed.store(true, Ordering::SeqCst);
    assert_cut(&read_all(&running, HTTP_11));
    running.wait_closed();
    assert!(damage.refused.load(Ordering::SeqCst) >= 1);
    let logged = lines(&captured, UNREADABLE_DOCUMENT);
    let line = logged.last().expect("no error names the document");
    assert_eq!(field(line, "id"), "unreadable-doc");

    send_again_and_check(running, "unreadable-doc");
}

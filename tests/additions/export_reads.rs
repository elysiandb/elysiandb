use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use elysiandb::api;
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

const DOCUMENTS: usize = 400;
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
    let mut request = format!(
        "POST /api/import HTTP/1.1\r\nHost: h\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        dump.len()
    )
    .into_bytes();
    request.extend_from_slice(dump);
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

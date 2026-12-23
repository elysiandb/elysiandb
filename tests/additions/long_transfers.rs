use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use elysiandb::api;
use elysiandb::ariane::{self, Engine, Options};
use elysiandb::boot;
use elysiandb::configuration::Config;
use elysiandb::durable::{DirEntry, File, Fs, FsError, OpenFlags, OsFs};
use elysiandb::gocompat::json::{self, Map, Value};
use elysiandb::httpd::{HeaderReceived, Request, RequestConfig, RequestHeader, Server, bind_tcp4};
use elysiandb::journal;
use elysiandb::storage;
use elysiandb::transport::http::api as http_api;

use crate::tempdir::TempDir;

const PATIENCE: Duration = Duration::from_secs(120);
const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub(crate) fn text(seed: usize, len: usize) -> String {
    let mut x = (seed as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            ALPHABET[(x >> 58) as usize] as char
        })
        .collect()
}

pub(crate) fn write_document(id: &str, body: String) {
    let mut d = Map::from([
        ("id".to_string(), Value::String(id.to_string())),
        ("body".to_string(), Value::String(body)),
    ]);
    assert!(api::write_entity(b"items", &mut d).is_empty());
}

pub(crate) fn fill(count: usize, size: usize) {
    for i in 0..count {
        write_document(&format!("d{i:05}"), text(i, size));
    }
}

pub(crate) struct Running {
    pub(crate) server: Server,
    addr: SocketAddr,
    thread: Option<JoinHandle<std::io::Result<()>>>,
}

impl Running {
    pub(crate) fn serve(server: Server) -> Running {
        let ln = bind_tcp4("127.0.0.1:0").expect("bind");
        let addr = ln.local_addr().expect("local addr");
        let s = server.clone();
        let thread = thread::spawn(move || s.serve(ln));
        Running {
            server,
            addr,
            thread: Some(thread),
        }
    }

    pub(crate) fn get(&self, path: &str) -> TcpStream {
        self.send(format!("GET {path} HTTP/1.1\r\nHost: h\r\nConnection: close\r\n\r\n").as_bytes())
    }

    pub(crate) fn send(&self, request: &[u8]) -> TcpStream {
        let mut conn = TcpStream::connect(self.addr).expect("connect");
        conn.set_read_timeout(Some(PATIENCE)).expect("read timeout");
        conn.write_all(request).expect("request");
        conn
    }

    pub(crate) fn wait_closed(&self) {
        let deadline = Instant::now() + PATIENCE;
        while self.server.open_connections() != 0 {
            assert!(Instant::now() < deadline, "the connection stayed open");
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.server.shutdown_with_timeout(Duration::from_secs(5));
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

pub(crate) fn read_until_len(conn: &mut TcpStream, raw: &mut Vec<u8>, len: usize) {
    let mut chunk = vec![0u8; 64 << 10];
    while raw.len() < len {
        let n = conn.read(&mut chunk).expect("read");
        assert!(n > 0, "the connection ended after {} bytes", raw.len());
        raw.extend_from_slice(&chunk[..n]);
    }
}

pub(crate) fn dechunk(raw: &[u8]) -> Option<Vec<u8>> {
    let head = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    assert!(raw.starts_with(b"HTTP/1.1 200 "), "not a 200");
    let mut rest = &raw[head + 4..];
    let mut out = Vec::new();
    loop {
        let line = rest.windows(2).position(|w| w == b"\r\n")?;
        let size = usize::from_str_radix(std::str::from_utf8(&rest[..line]).ok()?, 16).ok()?;
        rest = &rest[line + 2..];
        if size == 0 {
            return Some(out);
        }
        out.extend_from_slice(rest.get(..size)?);
        rest = rest.get(size + 2..)?;
    }
}

pub(crate) fn documents(export: &[u8]) -> BTreeMap<String, String> {
    let all = json::unmarshal_value(export).unwrap_or_else(|e| panic!("not JSON: {e}"));
    let Value::Object(m) = &all else {
        panic!("the export is not an object");
    };
    let found: Vec<&Map> = match m.get("items") {
        Some(Value::Array(a)) => a
            .iter()
            .map(|d| match d {
                Value::Object(d) => d,
                _ => panic!("a document is not an object"),
            })
            .collect(),
        Some(Value::DocList(a)) => a.iter().collect(),
        _ => panic!("the export has no items"),
    };
    found
        .into_iter()
        .map(|d| {
            let field = |name: &str| {
                d.get(name)
                    .and_then(Value::as_str)
                    .unwrap_or_else(|| panic!("a document has no {name}"))
                    .to_string()
            };
            (field("id"), field("body"))
        })
        .collect()
}

const EXPORTED: usize = 1024;
const EXPORTED_BYTES: usize = 64 << 10;
const WRITE_TIMEOUT: Duration = Duration::from_secs(1);

#[test]
fn test_an_export_follows_the_write_timeout() {
    let _setup = crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = false;
        cfg.server.http.write_timeout_seconds = 1;
    });
    fill(EXPORTED, EXPORTED_BYTES);
    let running = Running::serve(boot::new_http_server());
    assert_eq!(running.server.config().write_timeout, WRITE_TIMEOUT);

    let mut conn = running.get("/api/export");
    let started = Instant::now();
    let mut raw = Vec::new();
    for step in 1..=5 {
        read_until_len(&mut conn, &mut raw, step * (2 << 20));
        thread::sleep(Duration::from_millis(450));
        assert_eq!(
            running.server.open_connections(),
            1,
            "the server finished writing, the system buffers hold the rest of the export"
        );
    }
    assert!(started.elapsed() > 2 * WRITE_TIMEOUT);
    conn.read_to_end(&mut raw).expect("the rest of the export");
    let body = dechunk(&raw).expect("the export was cut");
    let count = documents(&body).len();
    eprintln!(
        "export: the slow reader got {} bytes and {count} documents in {:?}",
        body.len(),
        started.elapsed()
    );
    assert_eq!(count, EXPORTED);
    running.wait_closed();

    let mut conn = running.get("/api/export");
    let mut raw = Vec::new();
    read_until_len(&mut conn, &mut raw, 512 << 10);
    let silent = Instant::now();
    running.wait_closed();
    let after = silent.elapsed();
    let before = raw.len();
    let _ = conn.read_to_end(&mut raw);
    eprintln!(
        "export: the silent reader was closed after {after:?}, {before} bytes read before, {} in all",
        raw.len()
    );

    assert!(
        after >= Duration::from_millis(500),
        "closed after {after:?}"
    );
    assert!(after < Duration::from_secs(30), "closed after {after:?}");
    assert!(raw.len() < EXPORTED * EXPORTED_BYTES);
    assert!(dechunk(&raw).is_none(), "the whole export was sent");
}

const DOCS: usize = 200;
const BATCH: usize = 10;

fn engine(dir: &Path, grace: Duration, cache_bytes: i64) -> Arc<Engine> {
    ariane::open(Options {
        folder: dir.to_path_buf(),
        shards: 4,
        durability: journal::Mode::Write,
        segment_size: 4 << 10,
        page_segment_size: 32 << 10,
        page_cache_bytes: 64 << 20,
        cache_bytes,
        retired_file_grace: grace,
        ..Options::default()
    })
    .unwrap_or_else(|err| panic!("cannot open the engine: {err}"))
}

fn put(e: &Engine, ids: &[usize], v: &str) {
    e.update(|tx| {
        tx.ensure_type(b"items");
        for &i in ids {
            let key = format!("d{i:05}");
            let doc = Map::from([
                ("id".to_string(), Value::String(key.clone())),
                ("pad".to_string(), Value::String("p".repeat(120))),
                ("v".to_string(), Value::String(v.to_string())),
            ]);
            tx.put(b"items", key.as_bytes(), &doc)?;
        }
        Ok(())
    })
    .unwrap_or_else(|err| panic!("cannot write: {err}"));
}

fn checkpoint(e: &Engine) {
    e.checkpoint()
        .unwrap_or_else(|err| panic!("cannot checkpoint: {err}"));
}

fn rewrite_compact_and_retire(e: &Engine, dir: &Path) {
    let changed: Vec<usize> = (0..DOCS).filter(|i| i % 4 != 0).collect();
    for batch in changed.chunks(BATCH) {
        put(e, batch, "new");
    }
    checkpoint(e);
    let compacted = e
        .compact(1000)
        .unwrap_or_else(|err| panic!("cannot compact: {err}"));
    assert!(compacted > 0, "nothing was compacted");
    for round in 0..2 {
        put(e, &[1], &format!("round{round}"));
        checkpoint(e);
    }
    thread::sleep(Duration::from_millis(50));
    put(e, &[1], "after");
    put(e, &[1], "after again");

    let first = dir.join("log").join(journal::segment_name(1));
    assert!(
        !first.exists(),
        "the first log segment was not retired, the test proves nothing"
    );
}

fn read_as_an_export_does(grace: Duration, cache_bytes: i64, held: bool) -> (usize, Vec<String>) {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let e = engine(dir.path(), grace, cache_bytes);
    let all: Vec<usize> = (0..DOCS).collect();
    for batch in all.chunks(BATCH) {
        put(&e, batch, "old");
    }
    checkpoint(&e);

    let point = held.then(|| e.point_in_time());
    let unheld = match &point {
        Some(_) => Default::default(),
        None => e.snapshot_all(),
    };
    let snaps = point.as_ref().map_or(&unheld, |p| &p.snapshots);
    let snap = snaps.get(b"items".as_slice()).expect("the entity");
    let mut churned = false;
    let mut read = 0;
    let mut changed = 0;
    let mut errors: Vec<String> = Vec::new();
    snap.ascend(0, |d| {
        match d.bytes() {
            Ok(b) => {
                read += 1;
                if !String::from_utf8_lossy(&b).contains(r#""v":"old""#) {
                    changed += 1;
                }
            }
            Err(err) => errors.push(err.to_string()),
        }
        if !churned {
            churned = true;
            rewrite_compact_and_retire(&e, dir.path());
        }
        true
    });

    eprintln!(
        "read: grace {grace:?}, value cache {cache_bytes}, held {held}: {read} of {DOCS} documents, {} missing, first error {:?}",
        errors.len(),
        errors.first()
    );
    assert_eq!(changed, 0, "documents of a later state were read");
    if let Some(point) = &point {
        point.release();
    }
    drop(unheld);
    drop(point);
    e.close()
        .unwrap_or_else(|err| panic!("cannot close: {err}"));
    (read, errors)
}

#[test]
fn test_a_long_read_keeps_every_document_while_retired_files_stay_open() {
    let (read, _) = read_as_an_export_does(Duration::from_secs(3600), 1, false);
    assert_eq!(read, DOCS);
}

#[test]
fn test_a_long_read_of_a_held_point_in_time_keeps_every_document() {
    for cache_bytes in [1, 0] {
        let (read, errors) = read_as_an_export_does(Duration::from_millis(1), cache_bytes, true);
        assert_eq!(read, DOCS, "first error: {:?}", errors.first());
    }
}

const BACKED_UP: usize = 720;

fn backup_window<const MILLIS: u64>(h: &mut RequestHeader) -> RequestConfig {
    let mut route = http_api::streaming_routes(h);
    if route.write_timeout.is_some() {
        route.write_timeout = Some(Duration::from_millis(MILLIS));
    }
    route
}

fn serve_with_backup_window(window: HeaderReceived) -> Running {
    let mut cfg = boot::new_http_server().config().clone();
    cfg.header_received = Some(window);
    Running::serve(Server::new(cfg))
}

#[test]
fn test_the_backup_route_sets_ten_minutes_for_each_send() {
    let mut req = Request::new();
    req.header.set_method("GET");
    req.set_request_uri("/api/backup");

    assert_eq!(
        http_api::streaming_routes(&mut req.header).write_timeout,
        Some(Duration::from_secs(10 * 60))
    );
}

#[derive(Clone, Default)]
struct Slowness {
    delay_ms: Arc<AtomicU64>,
    from_len: Arc<AtomicUsize>,
    slowed: Arc<AtomicUsize>,
}

struct SlowFile {
    file: Arc<dyn File>,
    log: bool,
    slow: Slowness,
}

impl File for SlowFile {
    fn read_at(&self, buf: &mut [u8], off: u64) -> (usize, Option<FsError>) {
        let delay = self.slow.delay_ms.load(Ordering::SeqCst);
        if self.log && delay > 0 && buf.len() >= self.slow.from_len.load(Ordering::SeqCst) {
            self.slow.slowed.fetch_add(1, Ordering::SeqCst);
            thread::sleep(Duration::from_millis(delay));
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

struct SlowFs {
    slow: Slowness,
}

impl Fs for SlowFs {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        let file = OsFs.open_file(path, flags, mode)?;
        Ok(Arc::new(SlowFile {
            file,
            log: path.extension().is_some_and(|x| x == "seg"),
            slow: self.slow.clone(),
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

pub(crate) struct KeptStore(Option<storage::Hooks>);

impl Drop for KeptStore {
    fn drop(&mut self) {
        let _ = storage::close();
        if let Some(hooks) = self.0.take() {
            storage::set_hooks(hooks);
        }
    }
}

pub(crate) fn reopen() {
    let _ = storage::close();
    storage::load_db();
    storage::load_json_db();
}

pub(crate) fn store_with(change: impl FnOnce(&mut storage::Hooks)) -> KeptStore {
    let before = storage::hooks();
    let mut hooks = before.clone();
    change(&mut hooks);
    let kept = KeptStore(Some(before));
    storage::set_hooks(hooks);
    reopen();
    kept
}

fn slow_store(slow: &Slowness) -> KeptStore {
    store_with(|hooks| {
        hooks.fs = Some(Arc::new(SlowFs { slow: slow.clone() }));
        hooks.value_cache_bytes = Some(Arc::new(|_: &Config| 1));
    })
}

struct Burst {
    first: Duration,
    last: Duration,
}

fn arrivals(conn: &mut TcpStream, raw: &mut Vec<u8>) -> Vec<Burst> {
    let started = Instant::now();
    let mut chunk = vec![0u8; 256 << 10];
    let mut seen: Vec<Burst> = Vec::new();
    loop {
        let n = conn.read(&mut chunk).expect("read");
        if n == 0 {
            return seen;
        }
        raw.extend_from_slice(&chunk[..n]);
        let at = started.elapsed();
        match seen.last_mut() {
            Some(burst) if at - burst.last < Duration::from_millis(200) => burst.last = at,
            _ => seen.push(Burst {
                first: at,
                last: at,
            }),
        }
    }
}

fn longest_gap(seen: &[Burst]) -> Duration {
    let mut before = Duration::ZERO;
    let mut longest = Duration::ZERO;
    for burst in seen {
        longest = longest.max(burst.first - before);
        before = burst.last;
    }
    longest
}

#[test]
fn test_a_backup_keeps_sending_between_slow_reads_and_a_silent_reader_is_cut() {
    let _setup = crate::hook::setup_with(|cfg| cfg.api.hooks.enabled = false);
    let slow = Slowness::default();
    let _store = slow_store(&slow);
    fill(BACKED_UP, 64 << 10);
    reopen();
    slow.from_len.store(1 << 20, Ordering::SeqCst);
    slow.delay_ms.store(1050, Ordering::SeqCst);

    let running = serve_with_backup_window(backup_window::<1000>);
    let mut conn = running.get("/api/backup");
    let mut raw = Vec::new();
    let mut chunk = vec![0u8; 64 << 10];
    let mut last = Instant::now();
    for block in 0..3 {
        let n = conn.read(&mut chunk).expect("read");
        let gap = last.elapsed();
        last = Instant::now();
        raw.extend_from_slice(&chunk[..n]);
        eprintln!("backup: block {block} of {n} bytes after {gap:?}");
        assert!(n > 0 && n < 4 << 10, "block {block} holds {n} bytes");
        assert!(
            gap >= Duration::from_millis(900),
            "block {block} after {gap:?}"
        );
    }
    slow.delay_ms.store(0, Ordering::SeqCst);
    assert!(
        slow.slowed.load(Ordering::SeqCst) >= 3,
        "reads were not slowed"
    );

    let wanted = raw.len() + (512 << 10);
    read_until_len(&mut conn, &mut raw, wanted);
    assert_eq!(
        running.server.open_connections(),
        1,
        "the server finished writing, the system buffers hold the rest of the backup"
    );
    let silent = Instant::now();
    running.wait_closed();
    let after = silent.elapsed();
    let before = raw.len();
    let _ = conn.read_to_end(&mut raw);
    eprintln!(
        "backup: the silent reader was closed after {after:?}, {before} bytes read before, {} in all",
        raw.len()
    );

    assert!(
        after >= Duration::from_millis(500),
        "closed after {after:?}"
    );
    assert!(after < Duration::from_secs(60), "closed after {after:?}");
    assert!(dechunk(&raw).is_none(), "the whole backup was sent");
}

#[test]
fn test_one_slow_large_document_does_not_cut_a_backup_reader_that_waits() {
    let _setup = crate::hook::setup_with(|cfg| cfg.api.hooks.enabled = false);
    let slow = Slowness::default();
    let _store = slow_store(&slow);
    fill(8, 64 << 10);
    write_document("large", text(7, 5 << 20));
    reopen();
    slow.from_len.store(5 << 20, Ordering::SeqCst);
    slow.delay_ms.store(1200, Ordering::SeqCst);

    let running = serve_with_backup_window(backup_window::<500>);
    let mut conn = running.get("/api/backup");
    let mut raw = Vec::new();
    let seen = arrivals(&mut conn, &mut raw);
    slow.delay_ms.store(0, Ordering::SeqCst);

    eprintln!(
        "backup: slow reads {}, longest silence {:?}",
        slow.slowed.load(Ordering::SeqCst),
        longest_gap(&seen)
    );
    assert!(
        slow.slowed.load(Ordering::SeqCst) >= 1,
        "the large document was not slowed"
    );
    assert!(longest_gap(&seen) > Duration::from_secs(1));
    assert!(dechunk(&raw).is_some(), "the backup was cut");
}

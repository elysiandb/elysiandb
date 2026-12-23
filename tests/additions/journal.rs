use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use elysiandb::api;
use elysiandb::ariane::{self, ERR_WRITE_FAILED, Engine, Options, is_error};
use elysiandb::boot;
use elysiandb::durable::{DirEntry, File, Fs, FsError, OpenFlags, OsFs};
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::httpd::{Request, RequestCtx};
use elysiandb::journal;
use elysiandb::storage;
use elysiandb::transport::tcp::tcp_routing::{self, Conn, Security};

use crate::tempdir::TempDir;

const GUARD: Duration = Duration::from_secs(60);
const SHUTDOWN_GUARD: Duration = Duration::from_secs(20);

#[derive(Default)]
struct State {
    ranges: Mutex<HashMap<PathBuf, Vec<(u64, usize)>>>,
    fail_next: AtomicUsize,
    failing: AtomicBool,
    failures: AtomicUsize,
    hold_armed: AtomicBool,
    hold_skip: AtomicUsize,
    hold_waiting: AtomicBool,
    held_written: AtomicBool,
    hold_failed: AtomicBool,
    sync_hold: AtomicBool,
    sync_holding: AtomicBool,
    sync_release: AtomicBool,
    dir_fail_next: AtomicUsize,
    dir_failing: AtomicBool,
    dir_synced: AtomicUsize,
    log_writes: AtomicUsize,
    slow_writes: AtomicBool,
    sync_stall: AtomicBool,
}

#[derive(Clone)]
struct FaultyFs {
    inner: Arc<dyn Fs>,
    st: Arc<State>,
}

impl FaultyFs {
    fn new() -> FaultyFs {
        FaultyFs {
            inner: Arc::new(OsFs),
            st: Arc::new(State::default()),
        }
    }

    fn failures(&self) -> usize {
        self.st.failures.load(Ordering::SeqCst)
    }
}

fn is_log_file(path: &Path) -> bool {
    path.extension().is_some_and(|x| x == "seg")
}

fn wait_flag(flag: &AtomicBool) {
    let deadline = Instant::now() + GUARD;
    while !flag.load(Ordering::SeqCst) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
}

impl Fs for FaultyFs {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        let file = self.inner.open_file(path, flags, mode)?;
        Ok(Arc::new(FaultyFile {
            file,
            path: path.to_path_buf(),
            st: self.st.clone(),
        }))
    }

    fn remove(&self, path: &Path) -> Result<(), FsError> {
        self.inner.remove(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<(), FsError> {
        self.inner.rename(from, to)
    }

    fn read_dir(&self, path: &Path) -> Result<Vec<DirEntry>, FsError> {
        self.inner.read_dir(path)
    }

    fn mkdir_all(&self, path: &Path, mode: u32) -> Result<(), FsError> {
        self.inner.mkdir_all(path, mode)
    }

    fn sync_dir(&self, path: &Path) -> Result<(), FsError> {
        let once = self
            .st
            .dir_fail_next
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |v| v.checked_sub(1))
            .is_ok();
        if once || self.st.dir_failing.load(Ordering::SeqCst) {
            return Err(FsError::new(
                "sync",
                path,
                io::Error::other("injected storage error"),
            ));
        }
        self.inner.sync_dir(path)?;
        self.st.dir_synced.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

struct FaultyFile {
    file: Arc<dyn File>,
    path: PathBuf,
    st: Arc<State>,
}

impl FaultyFile {
    fn note(&self, off: u64, len: usize) {
        self.st
            .ranges
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(self.path.clone())
            .or_default()
            .push((off, len));
    }

    fn fail(&self) -> FsError {
        let ranges = self
            .st
            .ranges
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.path)
            .unwrap_or_default();
        for (off, len) in ranges {
            let _ = self.file.write_at(&vec![0u8; len], off);
        }
        self.st.failures.fetch_add(1, Ordering::SeqCst);
        FsError::new(
            "flush",
            &self.path,
            io::Error::other("injected storage error"),
        )
    }
}

impl File for FaultyFile {
    fn read_at(&self, buf: &mut [u8], off: u64) -> (usize, Option<FsError>) {
        self.file.read_at(buf, off)
    }

    fn write_at(&self, buf: &[u8], off: u64) -> (usize, Option<FsError>) {
        if !is_log_file(&self.path) {
            return self.file.write_at(buf, off);
        }
        let hold = self.st.hold_waiting.load(Ordering::SeqCst)
            && !self.st.held_written.load(Ordering::SeqCst)
            && self
                .st
                .hold_skip
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |v| v.checked_sub(1))
                .is_err();
        if self.st.slow_writes.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(200));
        }
        let res = self.file.write_at(buf, off);
        self.st.log_writes.fetch_add(1, Ordering::SeqCst);
        self.note(off, buf.len());
        if hold {
            self.st.held_written.store(true, Ordering::SeqCst);
            wait_flag(&self.st.hold_failed);
        }
        res
    }

    fn sync(&self) -> Result<(), FsError> {
        if is_log_file(&self.path) {
            if self.st.sync_hold.swap(false, Ordering::SeqCst) {
                self.st.sync_holding.store(true, Ordering::SeqCst);
                wait_flag(&self.st.sync_release);
                return Err(self.fail());
            }
            if self.st.hold_armed.swap(false, Ordering::SeqCst) {
                self.st.hold_waiting.store(true, Ordering::SeqCst);
                wait_flag(&self.st.held_written);
                let err = self.fail();
                self.st.hold_failed.store(true, Ordering::SeqCst);
                return Err(err);
            }
            let once = self
                .st
                .fail_next
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |v| v.checked_sub(1))
                .is_ok();
            if once || self.st.failing.load(Ordering::SeqCst) {
                return Err(self.fail());
            }
            if self.st.sync_stall.swap(false, Ordering::SeqCst) {
                self.st.sync_holding.store(true, Ordering::SeqCst);
                wait_flag(&self.st.sync_release);
            }
            self.st
                .ranges
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&self.path);
        }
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

fn options(dir: &Path, fs: Option<Arc<dyn Fs>>) -> Options {
    Options {
        folder: dir.to_path_buf(),
        shards: 4,
        durability: journal::Mode::Write,
        cache_bytes: 1,
        fs,
        ..Options::default()
    }
}

fn open(opts: &Options) -> Arc<Engine> {
    ariane::open(opts.clone()).unwrap_or_else(|e| panic!("{e}"))
}

fn doc(id: &str, v: &str) -> Map {
    let mut m = Map::new();
    m.insert("id".to_string(), Value::String(id.to_string()));
    m.insert("v".to_string(), Value::String(v.to_string()));
    m.insert("pad".to_string(), Value::String("p".repeat(200)));
    m
}

fn put(e: &Engine, i: usize, v: &str) -> Result<(), String> {
    let id = format!("d{i:04}");
    e.update(|tx| {
        tx.ensure_type(b"a");
        tx.put(b"a", id.as_bytes(), &doc(&id, v))
    })
    .map_err(|err| err.to_string())
}

fn value(e: &Engine, i: usize) -> Option<String> {
    let d = e.snapshot(b"a").get(format!("d{i:04}").as_bytes())?;
    let m = d.decode().ok()?;
    m.get("v").and_then(Value::as_str).map(str::to_string)
}

fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    let deadline = Instant::now() + GUARD;
    while !ok() {
        assert!(Instant::now() < deadline, "{what} never happened");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn key(e: &Engine, k: &[u8]) -> Option<Vec<u8>> {
    e.kv_get(k).and_then(|(v, _)| v.ok().flatten())
}

#[test]
fn journal_keeps_acknowledged_writes_across_storage_errors() {
    let tmp = TempDir::new();
    let fs = FaultyFs::new();
    let e = open(&options(tmp.path(), Some(Arc::new(fs.clone()))));
    for i in 0..50 {
        put(&e, i, "one").unwrap_or_else(|err| panic!("{err}"));
    }
    e.kv_put(b"key", b"value", 0)
        .unwrap_or_else(|err| panic!("{err}"));

    fs.st.fail_next.store(1, Ordering::SeqCst);
    let _ = e.checkpoint();
    wait_for("the storage error", || fs.failures() > 0);
    wait_for("a checkpoint", || e.checkpoint().is_ok());
    e.close().unwrap_or_else(|err| panic!("{err}"));

    let e = open(&options(tmp.path(), None));
    for i in 0..50 {
        assert_eq!(
            value(&e, i).as_deref(),
            Some("one"),
            "document d{i:04} is missing after reopening"
        );
    }
    assert_eq!(
        key(&e, b"key").as_deref(),
        Some(&b"value"[..]),
        "key is missing after reopening"
    );
    e.close().unwrap_or_else(|err| panic!("{err}"));
}

#[test]
fn journal_keeps_a_write_in_progress_across_storage_errors() {
    let tmp = TempDir::new();
    let fs = FaultyFs::new();
    let e = open(&options(tmp.path(), Some(Arc::new(fs.clone()))));
    let big = vec![b'x'; 9 << 20];

    fs.st.hold_armed.store(true, Ordering::SeqCst);
    e.kv_put(b"big", &big, 0)
        .unwrap_or_else(|err| panic!("{err}"));
    wait_flag(&fs.st.hold_waiting);
    assert!(
        fs.st.hold_waiting.load(Ordering::SeqCst),
        "no background flush started"
    );

    let small = std::thread::scope(|sc| {
        let h = sc.spawn(|| e.kv_put(b"small", b"value", 0).is_ok());
        h.join().unwrap_or_else(|p| std::panic::resume_unwind(p))
    });
    assert!(fs.st.hold_failed.load(Ordering::SeqCst));

    wait_for("the recovery", || e.write_refusal().is_none());
    e.close().unwrap_or_else(|err| panic!("{err}"));

    let e = open(&options(tmp.path(), None));
    assert_eq!(
        key(&e, b"big").map(|v| v.len()),
        Some(big.len()),
        "key big is missing after reopening"
    );
    if small {
        assert_eq!(
            key(&e, b"small").as_deref(),
            Some(&b"value"[..]),
            "key small is missing after reopening"
        );
    }
    e.close().unwrap_or_else(|err| panic!("{err}"));
}

#[test]
fn journal_reports_each_storage_error() {
    let tmp = TempDir::new();
    let fs = FaultyFs::new();
    let reported = Arc::new(AtomicUsize::new(0));
    let seen = reported.clone();
    let opts = Options {
        on_write_error: Some(Arc::new(
            move |_: &(dyn std::error::Error + Send + Sync + 'static)| {
                seen.fetch_add(1, Ordering::SeqCst);
            },
        )),
        ..options(tmp.path(), Some(Arc::new(fs.clone())))
    };
    let e = open(&opts);

    fs.st.fail_next.store(1, Ordering::SeqCst);
    e.kv_put(b"big", &vec![b'x'; 9 << 20], 0)
        .unwrap_or_else(|err| panic!("{err}"));
    wait_for("the background storage error", || fs.failures() > 0);
    wait_for("the report", || reported.load(Ordering::SeqCst) > 0);
    wait_for("the recovery", || e.write_refusal().is_none());
    assert_eq!(fs.failures(), 1);
    assert_eq!(reported.load(Ordering::SeqCst), 1);
    e.close().unwrap_or_else(|err| panic!("{err}"));

    let e = open(&options(tmp.path(), None));
    assert_eq!(key(&e, b"big").map(|v| v.len()), Some(9 << 20));
    e.close().unwrap_or_else(|err| panic!("{err}"));
}

#[test]
fn journal_serves_reads_while_storage_fails() {
    let tmp = TempDir::new();
    let fs = FaultyFs::new();
    let e = open(&options(tmp.path(), Some(Arc::new(fs.clone()))));
    for i in 0..50 {
        put(&e, i, "one").unwrap_or_else(|err| panic!("{err}"));
    }

    fs.st.failing.store(true, Ordering::SeqCst);
    assert!(e.checkpoint().is_err());
    for i in 0..50 {
        assert_eq!(value(&e, i).as_deref(), Some("one"), "document d{i:04}");
    }

    fs.st.failing.store(false, Ordering::SeqCst);
    wait_for("the recovery", || e.write_refusal().is_none());
    e.close().unwrap_or_else(|err| panic!("{err}"));
}

#[test]
fn journal_stops_in_bounded_time_while_storage_fails() {
    let tmp = TempDir::new();
    let fs = FaultyFs::new();
    let e = open(&options(tmp.path(), Some(Arc::new(fs.clone()))));
    for i in 0..20 {
        put(&e, i, "one").unwrap_or_else(|err| panic!("{err}"));
    }

    fs.st.failing.store(true, Ordering::SeqCst);
    assert!(e.checkpoint().is_err());
    assert!(e.refuses_deletes());

    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let closing = e.clone();
    std::thread::spawn(move || {
        let _ = done_tx.send(closing.close().is_err());
    });
    let failed = done_rx
        .recv_timeout(GUARD)
        .unwrap_or_else(|_| panic!("the shutdown did not finish"));
    assert!(failed, "the shutdown reported no error");

    fs.st.failing.store(false, Ordering::SeqCst);
    let e = open(&options(tmp.path(), None));
    e.checkpoint().unwrap_or_else(|err| panic!("{err}"));
    put(&e, 100, "two").unwrap_or_else(|err| panic!("{err}"));
    e.close().unwrap_or_else(|err| panic!("{err}"));
}

#[test]
fn journal_refuses_writes_and_deletes_while_storage_fails() {
    let tmp = TempDir::new();
    let fs = FaultyFs::new();
    let e = open(&options(tmp.path(), Some(Arc::new(fs.clone()))));
    for i in 0..50 {
        put(&e, i, "one").unwrap_or_else(|err| panic!("{err}"));
    }
    e.kv_put(b"key", b"value", 0)
        .unwrap_or_else(|err| panic!("{err}"));

    fs.st.failing.store(true, Ordering::SeqCst);
    assert!(e.checkpoint().is_err(), "the storage error is reported");
    assert!(
        e.write_refusal().is_some_and(|err| err == ERR_WRITE_FAILED),
        "writes are accepted during a storage error"
    );
    assert!(e.refuses_deletes());

    let refused = e.refused_writes();
    assert!(put(&e, 100, "two").is_err(), "a write was accepted");
    let deleted = e.update(|tx| {
        tx.delete(b"a", b"d0001");
        Ok(())
    });
    assert!(
        deleted.is_err_and(|err| is_error(err.as_ref(), ERR_WRITE_FAILED)),
        "a delete was accepted"
    );
    assert!(!e.kv_delete(b"key"), "a key delete was accepted");
    assert!(e.kv_reset().is_err(), "a reset was accepted");
    assert!(e.refused_writes() > refused);
    assert_eq!(value(&e, 1).as_deref(), Some("one"));
    assert!(e.kv_get(b"key").is_some());

    fs.st.failing.store(false, Ordering::SeqCst);
    wait_for("the recovery", || e.write_refusal().is_none());
    assert!(!e.refuses_deletes());
    e.checkpoint().unwrap_or_else(|err| panic!("{err}"));
    put(&e, 100, "two").unwrap_or_else(|err| panic!("{err}"));
    e.close().unwrap_or_else(|err| panic!("{err}"));

    let e = open(&options(tmp.path(), None));
    for i in 0..50 {
        assert_eq!(value(&e, i).as_deref(), Some("one"), "document d{i:04}");
    }
    assert_eq!(value(&e, 100).as_deref(), Some("two"));
    assert!(e.kv_get(b"key").is_some());
    e.close().unwrap_or_else(|err| panic!("{err}"));
}

fn record(key: &str, value: &[u8]) -> journal::Record {
    journal::Record {
        kind: journal::KIND_KV_PUT,
        key: key.as_bytes().to_vec(),
        value: value.to_vec(),
        ..journal::Record::default()
    }
}

#[test]
fn journal_recovers_from_a_storage_error_with_nothing_pending() {
    let tmp = TempDir::new();
    let fs = FaultyFs::new();
    let opts = journal::Options {
        mode: journal::Mode::Write,
        segment_size: 4 << 10,
        fs: Some(Arc::new(fs.clone())),
        ..journal::Options::default()
    };
    let j = journal::open(tmp.path(), opts.clone()).unwrap_or_else(|err| panic!("{err}"));
    j.start();

    let first = j
        .append(&mut [record("first", b"one")])
        .unwrap_or_else(|err| panic!("{err}"));
    first.wait().unwrap_or_else(|err| panic!("{err}"));
    j.flush().unwrap_or_else(|err| panic!("{err}"));

    fs.st.hold_skip.store(1, Ordering::SeqCst);
    fs.st.hold_waiting.store(true, Ordering::SeqCst);
    let big = vec![b'x'; 100 << 10];
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let writer = j.clone();
    let rec = record("second", &big);
    std::thread::spawn(move || {
        let res = writer.append(&mut [rec]).map(|t| t.wait().is_ok());
        let _ = done_tx.send(res.unwrap_or(false));
    });
    wait_flag(&fs.st.held_written);
    assert!(
        fs.st.held_written.load(Ordering::SeqCst),
        "the write was not held"
    );

    fs.st.fail_next.store(1, Ordering::SeqCst);
    assert!(j.flush_written().is_err(), "the storage error is reported");
    fs.st.hold_failed.store(true, Ordering::SeqCst);
    let _ = done_rx.recv_timeout(GUARD);

    wait_for("the recovery", || j.failure().is_none());
    let (flushed_tx, flushed_rx) = std::sync::mpsc::channel();
    let flusher = j.clone();
    std::thread::spawn(move || {
        let _ = flushed_tx.send(flusher.flush().is_ok());
    });
    assert_eq!(
        flushed_rx.recv_timeout(GUARD).ok(),
        Some(true),
        "the flush did not finish"
    );

    let third = j
        .append(&mut [record("third", b"three")])
        .unwrap_or_else(|err| panic!("{err}"));
    third.wait().unwrap_or_else(|err| panic!("{err}"));
    j.close().unwrap_or_else(|err| panic!("{err}"));

    let j = journal::open(tmp.path(), journal::Options::default())
        .unwrap_or_else(|err| panic!("{err}"));
    let mut keys = Vec::new();
    j.replay(journal::Position::default(), |recs| {
        for r in recs.iter() {
            keys.push((String::from_utf8_lossy(&r.key).into_owned(), r.value.len()));
        }
        Ok(())
    })
    .unwrap_or_else(|err| panic!("{err}"));
    assert!(keys.contains(&("first".to_string(), 3)), "{keys:?}");
    assert!(
        keys.contains(&("second".to_string(), big.len())),
        "{keys:?}"
    );
    assert!(keys.contains(&("third".to_string(), 5)), "{keys:?}");
    j.close().unwrap_or_else(|err| panic!("{err}"));
}

struct Reply {
    status: u16,
    body: String,
    retry_after: String,
}

#[test]
fn journal_flush_fails_while_storage_fails() {
    let tmp = TempDir::new();
    let fs = FaultyFs::new();
    let opts = journal::Options {
        mode: journal::Mode::Write,
        fs: Some(Arc::new(fs.clone())),
        ..journal::Options::default()
    };
    let j = journal::open(tmp.path(), opts).unwrap_or_else(|err| panic!("{err}"));
    j.start();

    let first = j
        .append(&mut [record("first", b"one")])
        .unwrap_or_else(|err| panic!("{err}"));
    first.wait().unwrap_or_else(|err| panic!("{err}"));

    fs.st.sync_hold.store(true, Ordering::SeqCst);
    let (synced_tx, synced_rx) = std::sync::mpsc::channel();
    let syncer = j.clone();
    std::thread::spawn(move || {
        let _ = synced_tx.send(syncer.flush_written().is_ok());
    });
    wait_flag(&fs.st.sync_holding);
    assert!(
        fs.st.sync_holding.load(Ordering::SeqCst),
        "the sync was not held"
    );

    fs.st.hold_waiting.store(true, Ordering::SeqCst);
    let (flushed_tx, flushed_rx) = std::sync::mpsc::channel();
    let flusher = j.clone();
    std::thread::spawn(move || {
        let _ = flushed_tx.send(flusher.flush().is_ok());
    });
    std::thread::sleep(Duration::from_millis(300));

    fs.st.sync_release.store(true, Ordering::SeqCst);
    assert_eq!(
        synced_rx.recv_timeout(GUARD).ok(),
        Some(false),
        "the storage error is reported"
    );
    assert_eq!(
        flushed_rx.recv_timeout(GUARD).ok(),
        Some(false),
        "flush returned Ok"
    );

    fs.st.hold_failed.store(true, Ordering::SeqCst);
    wait_for("the recovery", || j.failure().is_none());
    j.flush().unwrap_or_else(|err| panic!("{err}"));
    j.close().unwrap_or_else(|err| panic!("{err}"));

    let j = journal::open(tmp.path(), journal::Options::default())
        .unwrap_or_else(|err| panic!("{err}"));
    let mut keys = Vec::new();
    j.replay(journal::Position::default(), |recs| {
        for r in recs.iter() {
            keys.push(String::from_utf8_lossy(&r.key).into_owned());
        }
        Ok(())
    })
    .unwrap_or_else(|err| panic!("{err}"));
    assert!(keys.contains(&"first".to_string()), "{keys:?}");
    j.close().unwrap_or_else(|err| panic!("{err}"));
}

#[test]
fn journal_counts_held_bytes() {
    let tmp = TempDir::new();
    let fs = FaultyFs::new();
    let opts = journal::Options {
        mode: journal::Mode::Write,
        fs: Some(Arc::new(fs.clone())),
        ..journal::Options::default()
    };
    let j = journal::open(tmp.path(), opts).unwrap_or_else(|err| panic!("{err}"));
    j.start();
    let write = |key: String| {
        let t = j
            .append(&mut [record(&key, b"value")])
            .unwrap_or_else(|err| panic!("{err}"));
        t.wait().unwrap_or_else(|err| panic!("{err}"));
    };
    let check = |what: &str| {
        let (counted, held) = j.held_bytes();
        assert_eq!(counted, held, "{what}");
        held
    };

    for i in 0..20 {
        write(format!("a{i}"));
    }
    assert!(check("after writes") > 0);

    j.flush_written().unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(check("after a sync"), 0);

    for i in 0..20 {
        write(format!("b{i}"));
    }
    assert!(check("before a failure") > 0);
    fs.st.fail_next.store(1, Ordering::SeqCst);
    assert!(j.flush_written().is_err(), "the storage error is reported");
    check("after a failure");

    wait_for("the recovery", || j.failure().is_none());
    check("after the recovery");
    for i in 0..20 {
        write(format!("c{i}"));
    }
    assert!(check("after the recovery and writes") > 0);
    j.close().unwrap_or_else(|err| panic!("{err}"));
}

#[test]
fn journal_sync_write_fails_while_storage_fails() {
    let tmp = TempDir::new();
    let fs = FaultyFs::new();
    let opts = journal::Options {
        mode: journal::Mode::Sync,
        segment_size: 4 << 10,
        fs: Some(Arc::new(fs.clone())),
        ..journal::Options::default()
    };
    let j = journal::open(tmp.path(), opts).unwrap_or_else(|err| panic!("{err}"));
    j.start();

    let first = j
        .append(&mut [record("first", b"one")])
        .unwrap_or_else(|err| panic!("{err}"));
    first.wait().unwrap_or_else(|err| panic!("{err}"));

    fs.st.hold_skip.store(1, Ordering::SeqCst);
    fs.st.hold_waiting.store(true, Ordering::SeqCst);
    let big = vec![b'x'; 100 << 10];
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let writer = j.clone();
    let rec = record("second", &big);
    std::thread::spawn(move || {
        let ok = match writer.append(&mut [rec]) {
            Ok(t) => t.wait().is_ok(),
            Err(_) => false,
        };
        let _ = done_tx.send(ok);
    });
    wait_flag(&fs.st.held_written);
    assert!(
        fs.st.held_written.load(Ordering::SeqCst),
        "the write was not held"
    );

    fs.st.sync_hold.store(true, Ordering::SeqCst);
    let (synced_tx, synced_rx) = std::sync::mpsc::channel();
    let syncer = j.clone();
    std::thread::spawn(move || {
        let _ = synced_tx.send(syncer.flush_written().is_ok());
    });
    wait_flag(&fs.st.sync_holding);
    assert!(
        fs.st.sync_holding.load(Ordering::SeqCst),
        "the sync was not held"
    );

    fs.st.hold_failed.store(true, Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(300));
    fs.st.sync_release.store(true, Ordering::SeqCst);
    assert_eq!(
        synced_rx.recv_timeout(GUARD).ok(),
        Some(false),
        "the storage error is reported"
    );
    assert_eq!(
        done_rx.recv_timeout(GUARD).ok(),
        Some(false),
        "write returned Ok"
    );

    wait_for("the recovery", || j.failure().is_none());
    j.close().unwrap_or_else(|err| panic!("{err}"));

    let j = journal::open(tmp.path(), journal::Options::default())
        .unwrap_or_else(|err| panic!("{err}"));
    let mut keys = Vec::new();
    j.replay(journal::Position::default(), |recs| {
        for r in recs.iter() {
            keys.push(String::from_utf8_lossy(&r.key).into_owned());
        }
        Ok(())
    })
    .unwrap_or_else(|err| panic!("{err}"));
    assert!(keys.contains(&"first".to_string()), "{keys:?}");
    assert!(keys.contains(&"second".to_string()), "{keys:?}");
    j.close().unwrap_or_else(|err| panic!("{err}"));
}

#[test]
fn journal_keeps_expiring_keys_while_storage_fails() {
    let tmp = TempDir::new();
    let fs = FaultyFs::new();
    let e = open(&options(tmp.path(), Some(Arc::new(fs.clone()))));
    let at = 4_000_000_000;
    e.kv_put(b"key", b"value", at)
        .unwrap_or_else(|err| panic!("{err}"));

    fs.st.failing.store(true, Ordering::SeqCst);
    assert!(e.checkpoint().is_err(), "the storage error is reported");
    assert!(e.refuses_deletes());
    assert_eq!(e.expire_due(at), 0, "a key expired during a storage error");
    assert!(e.kv_get(b"key").is_some());

    fs.st.failing.store(false, Ordering::SeqCst);
    wait_for("the recovery", || e.write_refusal().is_none());
    assert_eq!(e.expire_due(at), 1, "expected the key to stay scheduled");
    assert!(e.kv_get(b"key").is_none());
    e.close().unwrap_or_else(|err| panic!("{err}"));
}

fn send(method: &str, path: &str) -> Reply {
    let h = boot::new_http_handler(boot::new_router());
    let mut req = Request::new();
    req.header.set_method(method);
    req.set_request_uri(path);
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    h(&mut ctx);

    Reply {
        status: ctx.response.status_code(),
        body: String::from_utf8_lossy(ctx.response.body()).into_owned(),
        retry_after: String::from_utf8_lossy(ctx.response.header.peek("Retry-After")).into_owned(),
    }
}

fn assert_refused(reply: &Reply, what: &str) {
    assert_eq!(reply.status, 503, "{what}: {}", reply.body);
    assert_eq!(reply.body, "{\"error\":\"storage write failed\"}", "{what}");
    assert_eq!(reply.retry_after, "30", "{what}");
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

struct PreviousHooks(storage::Hooks);

impl Drop for PreviousHooks {
    fn drop(&mut self) {
        storage::set_hooks(self.0.clone());
        let _ = storage::close();
    }
}

#[test]
fn journal_refuses_http_and_tcp_deletes_while_storage_fails() {
    let fs = FaultyFs::new();
    let previous = storage::hooks();
    let _setup = crate::hook::setup_with(|cfg| {
        let mut hooks = previous.clone();
        hooks.fs = Some(Arc::new(fs.clone()));
        storage::set_hooks(hooks);
        cfg.api.hooks.enabled = false;
        cfg.api.schema.enabled = false;
        cfg.security.authentication.enabled = false;
    });
    let _hooks = PreviousHooks(previous.clone());

    let mut b1 = Map::new();
    b1.insert("id".to_string(), Value::String("b1".to_string()));
    b1.insert("title".to_string(), Value::String("Kept".to_string()));
    api::write_entity(b"books", &mut b1);
    assert_eq!(api::take_write_failure(), None);
    storage::put_key_value(b"k", b"v").unwrap_or_else(|err| panic!("{err}"));
    let tcp = OpenTcp::new();
    assert!(!storage::refuses_deletes());

    fs.st.failing.store(true, Ordering::SeqCst);
    assert!(
        storage::checkpoint().is_err(),
        "the storage error is reported"
    );
    assert!(storage::refuses_deletes());

    assert_refused(&send("POST", "/reset"), "reset");
    assert_refused(&send("DELETE", "/kv/k"), "key delete");
    assert_refused(&send("DELETE", "/api/books/b1"), "document delete");
    assert_refused(&send("DELETE", "/api/books"), "entity delete");
    assert_eq!(tcp.run("DEL k"), "ERR");
    assert_eq!(tcp.run("RESET"), "ERR");
    assert_eq!(send("GET", "/api/books/b1").status, 200);
    assert_eq!(send("GET", "/kv/k").status, 200);
    assert_eq!(tcp.run("GET k"), "k=v");

    fs.st.failing.store(false, Ordering::SeqCst);
    wait_for("the recovery", || !storage::refuses_deletes());
    assert!(send("DELETE", "/kv/k").status < 300);
    assert_eq!(tcp.run("SET t v"), "OK");
    assert_eq!(tcp.run("DEL t"), "Deleted 1");
    assert!(send("POST", "/reset").status < 300);
}

fn replayed_keys(dir: &Path) -> Vec<String> {
    let j = journal::open(dir, journal::Options::default()).unwrap_or_else(|err| panic!("{err}"));
    let mut keys = Vec::new();
    j.replay(journal::Position::default(), |recs| {
        for r in recs.iter() {
            keys.push(String::from_utf8_lossy(&r.key).into_owned());
        }
        Ok(())
    })
    .unwrap_or_else(|err| panic!("{err}"));
    j.close().unwrap_or_else(|err| panic!("{err}"));
    keys
}

#[test]
fn journal_syncs_the_folder_again_after_a_folder_sync_error() {
    let tmp = TempDir::new();
    let fs = FaultyFs::new();
    let opts = journal::Options {
        mode: journal::Mode::Write,
        segment_size: 4 << 10,
        fs: Some(Arc::new(fs.clone())),
        ..journal::Options::default()
    };
    let j = journal::open(tmp.path(), opts).unwrap_or_else(|err| panic!("{err}"));
    j.start();

    let first = j
        .append(&mut [record("first", b"one")])
        .unwrap_or_else(|err| panic!("{err}"));
    first.wait().unwrap_or_else(|err| panic!("{err}"));
    j.flush().unwrap_or_else(|err| panic!("{err}"));
    let synced = fs.st.dir_synced.load(Ordering::SeqCst);

    fs.st.dir_failing.store(true, Ordering::SeqCst);
    let active = j.active_segment();
    let second = j
        .append(&mut [record("second", &[b'x'; 8 << 10])])
        .unwrap_or_else(|err| panic!("{err}"));
    let _ = second.wait();
    assert!(j.active_segment() > active, "no segment was created");
    assert!(j.flush().is_err(), "the folder sync error is reported");
    assert!(
        j.failure().is_some(),
        "writes are accepted during a folder sync error"
    );

    fs.st.dir_failing.store(false, Ordering::SeqCst);
    wait_for("the recovery", || j.failure().is_none());
    j.flush().unwrap_or_else(|err| panic!("{err}"));
    assert!(
        fs.st.dir_synced.load(Ordering::SeqCst) > synced,
        "expected a folder sync"
    );
    j.close().unwrap_or_else(|err| panic!("{err}"));

    let keys = replayed_keys(tmp.path());
    assert!(keys.contains(&"first".to_string()), "{keys:?}");
    assert!(keys.contains(&"second".to_string()), "{keys:?}");
}

#[test]
fn journal_sync_write_follows_segment_creation() {
    let tmp = TempDir::new();
    let fs = FaultyFs::new();
    let opts = journal::Options {
        mode: journal::Mode::Sync,
        segment_size: 4 << 10,
        fs: Some(Arc::new(fs.clone())),
        ..journal::Options::default()
    };
    let j = journal::open(tmp.path(), opts).unwrap_or_else(|err| panic!("{err}"));
    j.start();

    let first = j
        .append(&mut [record("first", b"one")])
        .unwrap_or_else(|err| panic!("{err}"));
    first.wait().unwrap_or_else(|err| panic!("{err}"));
    let synced = fs.st.dir_synced.load(Ordering::SeqCst);

    fs.st.dir_fail_next.store(1, Ordering::SeqCst);
    let active = j.active_segment();
    let second = j
        .append(&mut [record("second", &[b'x'; 8 << 10])])
        .unwrap_or_else(|err| panic!("{err}"));
    let acknowledged = second.wait().is_ok();
    assert!(j.active_segment() > active, "no segment was created");
    assert_eq!(
        fs.st.dir_fail_next.load(Ordering::SeqCst),
        0,
        "the folder sync was not attempted"
    );
    if acknowledged {
        assert!(
            fs.st.dir_synced.load(Ordering::SeqCst) > synced,
            "write returned Ok"
        );
    }

    wait_for("the recovery", || j.failure().is_none());
    j.flush().unwrap_or_else(|err| panic!("{err}"));
    assert!(
        fs.st.dir_synced.load(Ordering::SeqCst) > synced,
        "expected a folder sync"
    );
    j.close().unwrap_or_else(|err| panic!("{err}"));

    let keys = replayed_keys(tmp.path());
    assert!(keys.contains(&"first".to_string()), "{keys:?}");
    assert!(keys.contains(&"second".to_string()), "{keys:?}");
}

#[test]
fn journal_bounds_the_bytes_it_holds() {
    let tmp = TempDir::new();
    let fs = FaultyFs::new();
    let opts = journal::Options {
        mode: journal::Mode::Write,
        fs: Some(Arc::new(fs.clone())),
        ..journal::Options::default()
    };
    let j = journal::open(tmp.path(), opts).unwrap_or_else(|err| panic!("{err}"));
    j.start();

    fs.st.sync_hold.store(true, Ordering::SeqCst);
    let synced = j
        .append(&mut [record(
            "synced",
            &vec![b'x'; journal::journal::HELD_HARD_LIMIT / 8 * 5],
        )])
        .unwrap_or_else(|err| panic!("{err}"));
    synced.wait().unwrap_or_else(|err| panic!("{err}"));
    wait_flag(&fs.st.sync_holding);
    assert!(
        fs.st.sync_holding.load(Ordering::SeqCst),
        "the sync was not held"
    );

    let held = j
        .append(&mut [record(
            "held",
            &vec![b'y'; journal::journal::HELD_HARD_LIMIT / 2],
        )])
        .unwrap_or_else(|err| panic!("{err}"));
    held.wait().unwrap_or_else(|err| panic!("{err}"));
    let writes = fs.st.log_writes.load(Ordering::SeqCst);

    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let writer = j.clone();
    std::thread::spawn(move || {
        let res = writer
            .append(&mut [record("small", b"value")])
            .map(|t| t.wait().is_ok());
        let _ = done_tx.send(res.unwrap_or(false));
    });
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        fs.st.log_writes.load(Ordering::SeqCst),
        writes,
        "expected the write to wait"
    );

    fs.st.sync_release.store(true, Ordering::SeqCst);
    let _ = done_rx.recv_timeout(GUARD);
    wait_for("the recovery", || j.failure().is_none());
    j.flush().unwrap_or_else(|err| panic!("{err}"));
    let (counted, kept) = j.held_bytes();
    assert_eq!(counted, kept);
    j.close().unwrap_or_else(|err| panic!("{err}"));

    let keys = replayed_keys(tmp.path());
    for key in ["synced", "held", "small"] {
        assert!(keys.contains(&key.to_string()), "{keys:?}");
    }
}

fn storage_on(fs: &FaultyFs, recovers: bool) -> (crate::hook::Setup, PreviousHooks) {
    storage_with(fs, recovers, "write")
}

fn storage_with(
    fs: &FaultyFs,
    recovers: bool,
    durability: &str,
) -> (crate::hook::Setup, PreviousHooks) {
    let durability = durability.to_string();
    let previous = storage::hooks();
    let setup = crate::hook::setup_with(|cfg| {
        let mut hooks = previous.clone();
        hooks.fs = Some(Arc::new(fs.clone()));
        storage::set_hooks(hooks);
        cfg.api.hooks.enabled = false;
        cfg.api.schema.enabled = false;
        cfg.security.authentication.enabled = false;
        cfg.store.crash_recovery.enabled = Some(recovers);
        cfg.store.durability = durability;
    });
    (setup, PreviousHooks(previous))
}

fn shut_down(deadline: Duration) -> Result<bool, String> {
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let res = storage::close_within(Instant::now() + deadline, Duration::from_secs(3));
        let _ = done_tx.send(res.map_err(|err| err.to_string()));
    });
    done_rx
        .recv_timeout(SHUTDOWN_GUARD)
        .unwrap_or_else(|_| panic!("the shutdown did not finish"))
}

fn copy_log(from: &Path, to: &Path) {
    for entry in std::fs::read_dir(from).unwrap_or_else(|err| panic!("{err}")) {
        let path = entry.unwrap_or_else(|err| panic!("{err}")).path();
        if is_log_file(&path) {
            let name = path.file_name().unwrap_or_else(|| panic!("no file name"));
            std::fs::copy(&path, to.join(name)).unwrap_or_else(|err| panic!("{err}"));
        }
    }
}

#[test]
fn shutdown_ends_by_the_deadline_while_the_log_sync_hangs() {
    let fs = FaultyFs::new();
    let (_setup, _hooks) = storage_on(&fs, true);
    storage::put_key_value(b"k", b"v").unwrap_or_else(|err| panic!("{err}"));

    fs.st.sync_hold.store(true, Ordering::SeqCst);
    let res = shut_down(Duration::from_millis(300));
    fs.st.sync_release.store(true, Ordering::SeqCst);
    assert_eq!(res, Ok(false), "expected the shutdown to report an error");
}

#[test]
fn shutdown_reports_a_log_error_without_flushing() {
    let fs = FaultyFs::new();
    let (_setup, _hooks) = storage_on(&fs, true);
    storage::put_key_value(b"k", b"v").unwrap_or_else(|err| panic!("{err}"));

    fs.st.failing.store(true, Ordering::SeqCst);
    let res = shut_down(Duration::from_secs(8));
    fs.st.failing.store(false, Ordering::SeqCst);
    assert_ne!(res, Ok(true), "expected the shutdown to report an error");
}

#[test]
fn shutdown_with_synced_writes_has_nothing_to_flush_while_the_log_sync_hangs() {
    let fs = FaultyFs::new();
    let (_setup, _hooks) = storage_with(&fs, true, "");
    storage::put_key_value(b"k", b"v").unwrap_or_else(|err| panic!("{err}"));

    fs.st.sync_hold.store(true, Ordering::SeqCst);
    let res = shut_down(Duration::from_millis(300));
    fs.st.sync_release.store(true, Ordering::SeqCst);
    assert_eq!(res, Ok(true), "a synced write left something to flush");
    assert_logged(&log_folder(), &["k"]);
}

#[test]
fn shutdown_with_synced_writes_ends_by_the_deadline_while_a_write_waits_for_the_log() {
    let fs = FaultyFs::new();
    let (_setup, _hooks) = storage_with(&fs, true, "");
    storage::put_key_value(b"k", b"v").unwrap_or_else(|err| panic!("{err}"));

    fs.st.sync_hold.store(true, Ordering::SeqCst);
    let waiting = std::thread::spawn(|| storage::put_key_value(b"waiting", b"v"));
    wait_flag(&fs.st.sync_holding);

    let deadline = Duration::from_millis(300);
    let start = Instant::now();
    let _ = shut_down(deadline);
    let took = start.elapsed();
    fs.st.sync_release.store(true, Ordering::SeqCst);
    let _ = waiting.join();

    assert!(
        took < deadline + Duration::from_secs(1),
        "the shutdown took {took:?}"
    );
    assert_logged(&log_folder(), &["k"]);
}

#[test]
fn shutdown_during_a_log_error_keeps_every_synced_write() {
    let fs = FaultyFs::new();
    let (_setup, _hooks) = storage_with(&fs, true, "");
    storage::put_key_value(b"k", b"v").unwrap_or_else(|err| panic!("{err}"));

    fs.st.failing.store(true, Ordering::SeqCst);
    let refused = storage::put_key_value(b"refused", b"v");
    let res = shut_down(Duration::from_secs(8));
    fs.st.failing.store(false, Ordering::SeqCst);
    assert!(
        refused.is_err(),
        "a write was confirmed during the log error"
    );
    assert!(res.is_err(), "the shutdown hid the log error: {res:?}");
    assert_logged(&log_folder(), &["k"]);
}

#[test]
fn shutdown_without_crash_recovery_writes_the_whole_log_past_the_deadline() {
    let fs = FaultyFs::new();
    let (_setup, _hooks) = storage_on(&fs, false);
    let folder = PathBuf::from(
        &elysiandb::globals::config()
            .unwrap_or_else(|| panic!("no configuration"))
            .store
            .folder,
    );
    let value = vec![b'v'; 10 << 10];
    let keys: Vec<String> = (0..20).map(|i| format!("key{i:02}")).collect();

    fs.st.slow_writes.store(true, Ordering::SeqCst);
    for k in &keys {
        storage::put_key_value(k.as_bytes(), &value).unwrap_or_else(|err| panic!("{err}"));
    }
    let _ = shut_down(Duration::from_millis(100));

    let copy = TempDir::new();
    copy_log(&folder.join("log"), copy.path());
    fs.st.slow_writes.store(false, Ordering::SeqCst);
    let replayed = replayed_keys(copy.path());
    for k in &keys {
        assert!(replayed.contains(k), "expected {k} in the log");
    }
}

fn log_folder() -> PathBuf {
    PathBuf::from(
        &elysiandb::globals::config()
            .unwrap_or_else(|| panic!("no configuration"))
            .store
            .folder,
    )
    .join("log")
}

fn assert_logged(log: &Path, keys: &[&str]) {
    let copy = TempDir::new();
    copy_log(log, copy.path());
    let replayed = replayed_keys(copy.path());
    for k in keys {
        assert!(replayed.contains(&k.to_string()), "expected {k} in the log");
    }
}

#[test]
fn shutdown_without_crash_recovery_writes_the_log_past_the_hard_limit() {
    let fs = FaultyFs::new();
    let (_setup, _hooks) = storage_on(&fs, false);
    let limit = journal::journal::HELD_HARD_LIMIT;

    fs.st.sync_stall.store(true, Ordering::SeqCst);
    storage::put_key_value(b"first", &vec![b'x'; limit / 8 * 5])
        .unwrap_or_else(|err| panic!("{err}"));
    wait_flag(&fs.st.sync_holding);
    assert!(
        fs.st.sync_holding.load(Ordering::SeqCst),
        "the sync was not held"
    );

    let writes = fs.st.log_writes.load(Ordering::SeqCst);
    storage::put_key_value(b"second", &vec![b'y'; limit / 2]).unwrap_or_else(|err| panic!("{err}"));
    wait_for("the second write", || {
        fs.st.log_writes.load(Ordering::SeqCst) > writes
    });
    storage::put_key_value(b"third", b"value").unwrap_or_else(|err| panic!("{err}"));

    let res = shut_down(Duration::from_millis(100));
    assert_logged(&log_folder(), &["first", "second", "third"]);
    fs.st.sync_release.store(true, Ordering::SeqCst);
    assert_eq!(res, Ok(false), "expected the shutdown to report an error");
}

#[test]
fn shutdown_without_crash_recovery_writes_the_log_while_a_rewrite_sync_hangs() {
    let fs = FaultyFs::new();
    let (_setup, _hooks) = storage_on(&fs, false);

    fs.st.hold_armed.store(true, Ordering::SeqCst);
    storage::put_key_value(b"first", &vec![b'x'; 17 << 20]).unwrap_or_else(|err| panic!("{err}"));
    wait_flag(&fs.st.hold_waiting);
    assert!(
        fs.st.hold_waiting.load(Ordering::SeqCst),
        "no background flush started"
    );

    fs.st.sync_stall.store(true, Ordering::SeqCst);
    storage::put_key_value(b"second", b"value").unwrap_or_else(|err| panic!("{err}"));
    std::thread::spawn(|| {
        let _ = storage::checkpoint();
    });
    wait_flag(&fs.st.sync_holding);
    assert!(
        fs.st.hold_failed.load(Ordering::SeqCst),
        "the write was not held"
    );
    assert!(
        fs.st.sync_holding.load(Ordering::SeqCst),
        "the sync was not held"
    );

    let res = shut_down(Duration::from_millis(100));
    assert_logged(&log_folder(), &["first", "second"]);
    fs.st.sync_release.store(true, Ordering::SeqCst);
    assert_ne!(res, Ok(true), "expected the shutdown to report an error");
}

#[test]
fn shutdown_without_crash_recovery_keeps_the_log_across_storage_errors() {
    let fs = FaultyFs::new();
    let (_setup, _hooks) = storage_on(&fs, false);
    for k in ["first", "second"] {
        storage::put_key_value(k.as_bytes(), b"value").unwrap_or_else(|err| panic!("{err}"));
    }

    fs.st.sync_hold.store(true, Ordering::SeqCst);
    storage::put_key_value(b"third", &vec![b'x'; 17 << 20]).unwrap_or_else(|err| panic!("{err}"));
    wait_flag(&fs.st.sync_holding);
    assert!(
        fs.st.sync_holding.load(Ordering::SeqCst),
        "the sync was not held"
    );

    fs.st.sync_holding.store(false, Ordering::SeqCst);
    fs.st.slow_writes.store(true, Ordering::SeqCst);
    fs.st.sync_stall.store(true, Ordering::SeqCst);
    fs.st.sync_release.store(true, Ordering::SeqCst);
    wait_for("the storage error", storage::refuses_deletes);
    fs.st.sync_release.store(false, Ordering::SeqCst);

    let res = shut_down(Duration::from_millis(100));
    assert_logged(&log_folder(), &["first", "second", "third"]);
    fs.st.slow_writes.store(false, Ordering::SeqCst);
    fs.st.sync_release.store(true, Ordering::SeqCst);
    assert_ne!(res, Ok(true), "expected the shutdown to report an error");
}

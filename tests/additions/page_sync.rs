use std::collections::{BTreeMap, HashMap};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use elysiandb::ariane::{
    self, DEFAULT_STOPPED_LOG_LIMIT, ERR_WRITE_FAILED, Engine, INDEX_SORT, IndexSpec,
    MANIFEST_FILE, Options, is_error, stopped_limit,
};
use elysiandb::durable::{DirEntry, File, Fs, FsError, OpenFlags, OsFs};
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::journal;
use elysiandb::log;

use crate::tempdir::TempDir;

const GUARD: Duration = Duration::from_secs(90);

type LogPause = (Vec<u8>, Box<dyn FnOnce() + Send>);

#[derive(Default)]
struct FailingSyncState {
    unsynced: Mutex<HashMap<PathBuf, Vec<(u64, usize)>>>,
    fail_syncs: AtomicUsize,
    fail_writes: AtomicUsize,
    sync_failures: AtomicUsize,
    fail_log_writes: AtomicBool,
    disk_full_marker: Mutex<Option<Vec<u8>>>,
    log_disk_full: AtomicBool,
    log_pause: Mutex<Option<LogPause>>,
}

#[derive(Clone)]
pub(crate) struct FailingSyncFs {
    inner: Arc<dyn Fs>,
    st: Arc<FailingSyncState>,
}

impl FailingSyncFs {
    pub(crate) fn new() -> FailingSyncFs {
        FailingSyncFs {
            inner: Arc::new(OsFs),
            st: Arc::new(FailingSyncState::default()),
        }
    }

    pub(crate) fn fail_syncs(&self, n: usize) {
        self.st.fail_syncs.store(n, Ordering::SeqCst);
    }

    fn fail_writes(&self, n: usize) {
        self.st.fail_writes.store(n, Ordering::SeqCst);
    }

    pub(crate) fn fail_log_writes(&self, on: bool) {
        self.st.fail_log_writes.store(on, Ordering::SeqCst);
    }

    pub(crate) fn fill_log_disk_at(&self, marker: &str) {
        *self
            .st
            .disk_full_marker
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(marker.as_bytes().to_vec());
    }

    pub(crate) fn free_log_disk(&self) {
        *self
            .st
            .disk_full_marker
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        self.st.log_disk_full.store(false, Ordering::SeqCst);
    }

    pub(crate) fn before_log_write_of(&self, marker: &str, run: impl FnOnce() + Send + 'static) {
        *self.st.log_pause.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((marker.as_bytes().to_vec(), Box::new(run)));
    }

    pub(crate) fn sync_failures(&self) -> usize {
        self.st.sync_failures.load(Ordering::SeqCst)
    }
}

fn contains(buf: &[u8], marker: &[u8]) -> bool {
    buf.windows(marker.len()).any(|w| w == marker)
}

impl FailingSyncState {
    fn pause_log_write(&self, buf: &[u8]) {
        let due = self
            .log_pause
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take_if(|(marker, _)| contains(buf, marker));
        if let Some((_, run)) = due {
            run();
        }
    }

    fn fills_log_disk(&self, buf: &[u8]) -> bool {
        let marker = self
            .disk_full_marker
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if marker.as_ref().is_some_and(|m| contains(buf, m)) {
            self.log_disk_full.store(true, Ordering::SeqCst);
        }
        self.log_disk_full.load(Ordering::SeqCst)
    }
}

fn is_page_file(path: &Path) -> bool {
    path.extension().is_some_and(|x| x == "pgs")
}

fn take_one(n: &AtomicUsize) -> bool {
    n.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |v| v.checked_sub(1))
        .is_ok()
}

impl Fs for FailingSyncFs {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        let file = self.inner.open_file(path, flags, mode)?;
        Ok(Arc::new(FailingSyncFile {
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
        self.inner.sync_dir(path)
    }
}

struct FailingSyncFile {
    file: Arc<dyn File>,
    path: PathBuf,
    st: Arc<FailingSyncState>,
}

impl File for FailingSyncFile {
    fn read_at(&self, buf: &mut [u8], off: u64) -> (usize, Option<FsError>) {
        self.file.read_at(buf, off)
    }

    fn write_at(&self, buf: &[u8], off: u64) -> (usize, Option<FsError>) {
        let is_log = self.path.extension().is_some_and(|x| x == "seg");
        if is_log {
            self.st.pause_log_write(buf);
        }
        if is_log && self.st.fills_log_disk(buf) {
            return (
                0,
                Some(FsError::new(
                    "write",
                    &self.path,
                    io::Error::from_raw_os_error(libc::ENOSPC),
                )),
            );
        }
        if is_log && self.st.fail_log_writes.load(Ordering::SeqCst) {
            return (
                0,
                Some(FsError::new(
                    "write",
                    &self.path,
                    io::Error::other("injected log write failure"),
                )),
            );
        }
        if is_page_file(&self.path) {
            if take_one(&self.st.fail_writes) {
                return (
                    0,
                    Some(FsError::new(
                        "write",
                        &self.path,
                        io::Error::other("injected write failure"),
                    )),
                );
            }
            self.st
                .unsynced
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .entry(self.path.clone())
                .or_default()
                .push((off, buf.len()));
        }
        self.file.write_at(buf, off)
    }

    fn sync(&self) -> Result<(), FsError> {
        if is_page_file(&self.path) {
            let dropped = self
                .st
                .unsynced
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&self.path)
                .unwrap_or_default();
            if take_one(&self.st.fail_syncs) {
                for (off, len) in dropped {
                    let _ = self.file.write_at(&vec![0u8; len], off);
                }
                self.st.sync_failures.fetch_add(1, Ordering::SeqCst);
                return Err(FsError::new(
                    "sync",
                    &self.path,
                    io::Error::other("injected sync failure"),
                ));
            }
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

#[derive(Clone, Default)]
pub(crate) struct Captured(Arc<Mutex<Vec<u8>>>);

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

impl Captured {
    pub(crate) fn count(&self, needle: &str) -> usize {
        String::from_utf8_lossy(&self.0.lock().unwrap_or_else(|e| e.into_inner()))
            .matches(needle)
            .count()
    }

    fn count_under(&self, folder: &Path, needle: &str) -> usize {
        let folder = format!("{}/", folder.display());
        String::from_utf8_lossy(&self.0.lock().unwrap_or_else(|e| e.into_inner()))
            .lines()
            .filter(|line| line.contains(&folder) && line.contains(needle))
            .count()
    }
}

pub(crate) struct RestoreLog;

impl Drop for RestoreLog {
    fn drop(&mut self) {
        log::set_output(None, false);
        let _ = log::configure(&log::Options::default());
    }
}

pub(crate) fn capture_log() -> (Captured, RestoreLog) {
    let captured = Captured::default();
    let _ = log::configure(&log::Options::default());
    log::set_output(Some(Box::new(captured.clone())), false);
    (captured, RestoreLog)
}

const RETRIED: &str = "pages could not be synced, the checkpoint will be retried";
const STOPPED: &str = "checkpoints are stopped until a restart";
const LIMIT: &str = "writes and deletes are refused until a restart";

fn id(i: usize) -> String {
    format!("doc{:06}", (i * 7919) % 100_003)
}

fn doc(key: &str, v: &str, n: usize) -> Map {
    let mut m = Map::new();
    m.insert("id".to_string(), Value::String(key.to_string()));
    m.insert("v".to_string(), Value::String(v.to_string()));
    m.insert("n".to_string(), Value::Number(n as f64));
    m.insert("pad".to_string(), Value::String("p".repeat(120)));
    m
}

fn put_range(e: &Engine, from: usize, to: usize, v: &str) -> Result<(), String> {
    for start in (from..to).step_by(50) {
        e.update(|tx| {
            tx.ensure_type(b"a");
            for i in start..(start + 50).min(to) {
                let key = id(i);
                tx.put(b"a", key.as_bytes(), &doc(&key, v, i))?;
            }
            Ok(())
        })
        .map_err(|err| err.to_string())?;
    }
    Ok(())
}

fn value(e: &Engine, i: usize) -> Option<String> {
    let d = e.snapshot(b"a").get(id(i).as_bytes())?;
    let m = d.decode().unwrap_or_else(|err| panic!("{err}"));
    m.get("v").and_then(Value::as_str).map(str::to_string)
}

fn check_all(label: &str, e: &Engine, want: &BTreeMap<usize, String>) {
    for (i, v) in want {
        assert_eq!(
            value(e, *i).as_deref(),
            Some(v.as_str()),
            "{label}: document {} is wrong",
            id(*i)
        );
    }
}

fn spec() -> IndexSpec {
    IndexSpec::new(INDEX_SORT, "n")
}

fn wait_index(e: &Engine) {
    e.ensure_index(b"a", &spec());
    wait_for("the index", || {
        e.indexed_snapshot(b"a").index(&spec()).is_some()
    });
}

fn check_index(label: &str, e: &Engine, docs: usize) {
    wait_index(e);
    let snap = e.indexed_snapshot(b"a");
    let view = snap
        .index(&spec())
        .unwrap_or_else(|| panic!("{label}: the index is not ready"));
    let mut n = 0usize;
    view.scan_range(None, None, |_, _| {
        n += 1;
        true
    });
    assert_eq!(
        n, docs,
        "{label}: the index has {n} entries for {docs} documents"
    );
}

fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    let deadline = Instant::now() + GUARD;
    while !ok() {
        assert!(Instant::now() < deadline, "{what} never happened");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn options(dir: &Path, fs: Option<Arc<dyn Fs>>, background: bool, flush: i64) -> Options {
    Options {
        folder: dir.to_path_buf(),
        shards: 4,
        durability: journal::Mode::Write,
        page_segment_size: 32 << 10,
        page_cache_bytes: 64 << 10,
        cache_bytes: 1,
        background,
        dirty_flush_bytes: flush,
        fs,
        ..Options::default()
    }
}

fn open(opts: &Options) -> Arc<Engine> {
    ariane::open(opts.clone()).unwrap_or_else(|e| panic!("{e}"))
}

fn manifest(dir: &Path) -> Vec<u8> {
    std::fs::read(dir.join(MANIFEST_FILE)).unwrap_or_default()
}

#[test]
fn the_limits_after_a_stop() {
    let limit = DEFAULT_STOPPED_LOG_LIMIT;
    assert_eq!(limit, 512 << 20);
    assert_eq!(stopped_limit(0, 100, 0, limit), None);
    assert_eq!(stopped_limit(199, 100, limit - 1, limit), None);
    assert_eq!(stopped_limit(200, 100, 0, limit), Some("dirty_pages"));
    assert_eq!(stopped_limit(0, 100, limit, limit), Some("log_size"));
    assert_eq!(stopped_limit(0, 100, 1000, 1000), Some("log_size"));
}

#[test]
fn a_page_sync_failing_twice_is_retried_from_memory_then_succeeds() {
    let _serial = crate::serial();
    let (logs, _restore) = capture_log();
    let tmp = TempDir::new();
    let fs = FailingSyncFs::new();
    let opts = options(tmp.path(), Some(Arc::new(fs.clone())), true, 64 << 20);
    let e = open(&opts);
    put_range(&e, 0, 600, "one").unwrap_or_else(|err| panic!("{err}"));
    wait_index(&e);
    e.checkpoint().unwrap_or_else(|err| panic!("{err}"));
    put_range(&e, 0, 600, "two").unwrap_or_else(|err| panic!("{err}"));
    let before = manifest(tmp.path());
    let done = e.stats().checkpoints;

    fs.fail_syncs(2);
    assert!(e.checkpoint().is_err(), "the failed sync is reported");
    assert!(e.checkpoint().is_err(), "a request does not retry");
    assert_eq!(fs.sync_failures(), 1, "a request started a new attempt");
    assert_eq!(
        manifest(tmp.path()),
        before,
        "a manifest followed a failed sync"
    );

    wait_for("a successful retry", || e.stats().checkpoints > done);
    assert_eq!(fs.sync_failures(), 2);
    assert_ne!(manifest(tmp.path()), before);
    assert!(!e.checkpoints_stopped());
    assert_eq!(logs.count_under(tmp.path(), RETRIED), 2);
    assert_eq!(logs.count_under(tmp.path(), "attempt=1/3"), 1);
    assert_eq!(logs.count_under(tmp.path(), "attempt=2/3"), 1);
    assert_eq!(logs.count_under(tmp.path(), STOPPED), 0);
    e.close().unwrap_or_else(|err| panic!("{err}"));

    let e = open(&options(tmp.path(), None, false, 64 << 20));
    let want: BTreeMap<usize, String> = (0..600).map(|i| (i, "two".to_string())).collect();
    check_all("after a restart", &e, &want);
    check_index("after a restart", &e, 600);
    e.close().unwrap_or_else(|err| panic!("{err}"));
}

#[test]
fn three_page_sync_failures_stop_checkpoints_then_a_limit_refuses_writes() {
    let _serial = crate::serial();
    let (logs, _restore) = capture_log();
    let tmp = TempDir::new();
    let fs = FailingSyncFs::new();
    let opts = options(tmp.path(), Some(Arc::new(fs.clone())), true, 256 << 10);
    let e = open(&opts);
    let mut want: BTreeMap<usize, String> = BTreeMap::new();
    put_range(&e, 0, 300, "one").unwrap_or_else(|err| panic!("{err}"));
    for i in 0..300 {
        want.insert(i, "one".to_string());
    }
    e.kv_put(b"key", b"value", 0)
        .unwrap_or_else(|err| panic!("{err}"));
    e.checkpoint().unwrap_or_else(|err| panic!("{err}"));
    let before = manifest(tmp.path());

    fs.fail_syncs(3);
    put_range(&e, 300, 320, "two").unwrap_or_else(|err| panic!("{err}"));
    for i in 300..320 {
        want.insert(i, "two".to_string());
    }
    assert!(e.checkpoint().is_err());
    wait_for("the stop", || e.checkpoints_stopped());
    assert_eq!(fs.sync_failures(), 3);
    assert_eq!(logs.count(RETRIED), 2);
    assert_eq!(logs.count(STOPPED), 1);
    assert!(e.checkpoint().is_err());
    assert_eq!(fs.sync_failures(), 3, "a stopped engine tried again");
    assert_eq!(manifest(tmp.path()), before);
    assert!(e.stats().checkpoints_stopped);

    let walls = e.smoothing_counters().wall_waits;
    let mut refused = None;
    let mut next = 1000usize;
    let deadline = Instant::now() + GUARD;
    while refused.is_none() {
        assert!(Instant::now() < deadline, "no limit was ever reached");
        match put_range(&e, next, next + 200, "three") {
            Ok(()) => {
                for i in next..next + 200 {
                    want.insert(i, "three".to_string());
                }
            }
            Err(err) => refused = Some(err),
        }
        next += 200;
    }
    assert_eq!(
        e.smoothing_counters().wall_waits,
        walls,
        "a write waited at the wall after the stop"
    );
    assert!(
        e.write_refusal().is_some_and(|err| err == ERR_WRITE_FAILED),
        "the refusal is the existing write failure"
    );
    assert!(e.refuses_deletes());
    assert_eq!(logs.count(LIMIT), 1);
    assert_eq!(logs.count("limit=dirty_pages"), 1);

    let deleted = e.update(|tx| {
        tx.delete(b"a", id(0).as_bytes());
        Ok(())
    });
    assert!(
        deleted.is_err_and(|err| is_error(err.as_ref(), ERR_WRITE_FAILED)),
        "a delete was accepted"
    );
    assert!(!e.kv_delete(b"key"), "a key delete was accepted");
    check_all("reads after the limit", &e, &want);
    assert!(e.kv_get(b"key").is_some());

    e.close().unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(manifest(tmp.path()), before, "close wrote a checkpoint");

    let fs = FailingSyncFs::new();
    fs.fail_syncs(1);
    let (logs, _restore) = capture_log();
    let e = open(&options(
        tmp.path(),
        Some(Arc::new(fs.clone())),
        true,
        256 << 10,
    ));
    check_all("after a restart", &e, &want);
    assert!(!e.checkpoints_stopped());
    assert!(e.checkpoint().is_err());
    assert_eq!(logs.count("attempt=1/3"), 1, "the count starts again");
    e.close().unwrap_or_else(|err| panic!("{err}"));

    let e = open(&options(tmp.path(), None, false, 256 << 10));
    check_all("after a second restart", &e, &want);
    e.close().unwrap_or_else(|err| panic!("{err}"));
}

#[test]
fn failed_page_writes_are_not_counted() {
    let tmp = TempDir::new();
    let fs = FailingSyncFs::new();
    let opts = options(tmp.path(), Some(Arc::new(fs.clone())), false, 64 << 20);
    let e = open(&opts);
    put_range(&e, 0, 600, "one").unwrap_or_else(|err| panic!("{err}"));

    fs.fail_writes(5);
    for n in 0..5 {
        assert!(e.checkpoint().is_err(), "write failure {n} is reported");
    }
    e.checkpoint().unwrap_or_else(|err| panic!("{err}"));
    assert!(!e.checkpoints_stopped());
    e.close().unwrap_or_else(|err| panic!("{err}"));

    let e = open(&options(tmp.path(), None, false, 64 << 20));
    let want: BTreeMap<usize, String> = (0..600).map(|i| (i, "one".to_string())).collect();
    check_all("after a restart", &e, &want);
    e.close().unwrap_or_else(|err| panic!("{err}"));
}

#[test]
fn background_checkpoints_report_their_failures() {
    let tmp = TempDir::new();
    let fs = FailingSyncFs::new();
    let seen = Arc::new(Mutex::new(Vec::<bool>::new()));
    let record = seen.clone();
    let mut opts = options(tmp.path(), Some(Arc::new(fs.clone())), true, 16 << 10);
    opts.on_checkpoint = Some(Arc::new(move |err| {
        record
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(err.is_none());
    }));
    let e = open(&opts);

    fs.fail_writes(usize::MAX);
    put_range(&e, 0, 600, "one").unwrap_or_else(|err| panic!("{err}"));
    wait_for("a failed background checkpoint", || {
        seen.lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&false)
    });

    fs.fail_writes(0);
    wait_for("a successful background checkpoint", || {
        let seen = seen.lock().unwrap_or_else(|e| e.into_inner());
        seen.iter()
            .rposition(|ok| !ok)
            .is_some_and(|last| seen[last + 1..].contains(&true))
    });
    assert!(!e.checkpoints_stopped());
    e.close().unwrap_or_else(|err| panic!("{err}"));
}

#[test]
fn a_slice_whose_sync_fails_is_written_again_by_the_retry() {
    let tmp = TempDir::new();
    let fs = FailingSyncFs::new();
    let opts = options(tmp.path(), Some(Arc::new(fs.clone())), true, 64 << 20);
    let e = open(&opts);
    put_range(&e, 0, 600, "one").unwrap_or_else(|err| panic!("{err}"));
    let done = e.stats().checkpoints;
    e.write_ahead(1 << 40).unwrap_or_else(|err| panic!("{err}"));

    fs.fail_syncs(1);
    assert!(
        e.write_ahead(1 << 40).is_err(),
        "the failed sync is reported"
    );
    assert!(e.checkpoint().is_err(), "a request does not retry");
    wait_for("a successful retry", || e.stats().checkpoints > done);
    e.close().unwrap_or_else(|err| panic!("{err}"));

    let e = open(&options(tmp.path(), None, false, 64 << 20));
    let want: BTreeMap<usize, String> = (0..600).map(|i| (i, "one".to_string())).collect();
    check_all("after a restart", &e, &want);
    e.close().unwrap_or_else(|err| panic!("{err}"));
}

pub(crate) fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap_or_else(|err| panic!("{err}"));
    for entry in std::fs::read_dir(from).unwrap_or_else(|err| panic!("{err}")) {
        let entry = entry.unwrap_or_else(|err| panic!("{err}"));
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap_or_else(|err| panic!("{err}"));
        }
    }
}

pub(crate) fn documents(e: &Engine) -> usize {
    let mut n = 0usize;
    for t in e.types() {
        e.snapshot(&t).ascend(0, |_| {
            n += 1;
            true
        });
    }
    n
}

fn retried_conversion(fixture: &str, failures: usize) -> (usize, Result<(), String>) {
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(fixture);
    let tmp = TempDir::new();

    let reference = tmp.path().join("reference");
    copy_tree(&fixture, &reference);
    let e = open(&options(&reference, None, false, 64 << 20));
    let want = documents(&e);
    assert!(want > 0, "the fixture holds nothing");
    e.close().unwrap_or_else(|err| panic!("{err}"));

    let probe = tmp.path().join("probe");
    copy_tree(&fixture, &probe);
    let fs = FailingSyncFs::new();
    fs.fail_syncs(failures);
    let res = match ariane::open(options(&probe, Some(Arc::new(fs.clone())), false, 64 << 20)) {
        Ok(e) => {
            assert_eq!(documents(&e), want, "the converted data differs");
            e.close().unwrap_or_else(|err| panic!("{err}"));
            Ok(())
        }
        Err(err) => Err(err.to_string()),
    };
    let failed = fs.sync_failures();

    let e = open(&options(&probe, None, false, 64 << 20));
    assert_eq!(documents(&e), want, "the data differs after a restart");
    e.close().unwrap_or_else(|err| panic!("{err}"));

    (failed, res)
}

#[test]
fn a_format_1_upgrade_succeeds_after_two_failed_page_syncs() {
    let (failed, res) = retried_conversion("tests/compat/testdata/pr-format1/format1", 2);
    assert_eq!(failed, 2);
    res.unwrap_or_else(|err| panic!("{err}"));
}

#[test]
fn a_format_1_upgrade_fails_after_three_failed_page_syncs() {
    let (failed, res) = retried_conversion("tests/compat/testdata/pr-format1/format1", 3);
    assert_eq!(failed, 3);
    assert!(
        res.is_err_and(|err| err.contains("cannot write the upgraded checkpoint")),
        "the upgrade went on after three failed syncs"
    );
}

#[test]
fn a_0_2_4_migration_succeeds_after_two_failed_page_syncs() {
    let (failed, res) = retried_conversion("tests/compat/testdata/v0.2.4/full", 2);
    assert_eq!(failed, 2);
    res.unwrap_or_else(|err| panic!("{err}"));
}

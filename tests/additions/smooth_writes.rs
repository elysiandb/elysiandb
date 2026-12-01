use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use elysiandb::ariane::{
    self, BRAKE_FULL_PERCENT, BRAKE_LIMIT, BRAKE_PER_OP, Engine, INDEX_SORT, IndexSpec,
    MAX_FLUSH_PAUSE, Options, flush_pause_at, write_brake,
};
use elysiandb::durable::{self, DirEntry, File, Fs, FsError, OpenFlags, OsFs, PAGES_FOLDER};
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::journal;
use elysiandb::pagetree::{self, Loader, Page, Ref, Tree};

use crate::tempdir::TempDir;

const GUARD: Duration = Duration::from_secs(60);
const QUIET: Duration = Duration::from_millis(300);
const BIG: i64 = 1 << 40;

fn doc(id: &str, v: &str) -> Map {
    let mut m = Map::new();
    m.insert("id".to_string(), Value::String(id.to_string()));
    m.insert("v".to_string(), Value::String(v.to_string()));
    m.insert("pad".to_string(), Value::String("p".repeat(120)));
    m
}

fn id(i: usize) -> String {
    format!("doc{:06}", (i * 7919) % 100_003)
}

fn put(e: &Engine, i: usize, v: &str) {
    let key = id(i);
    e.update(|tx| {
        tx.ensure_type(b"a");
        tx.put(b"a", key.as_bytes(), &doc(&key, v))
    })
    .unwrap_or_else(|err| panic!("{err}"));
}

fn put_all(e: &Engine, n: usize, v: &str) {
    for start in (0..n).step_by(50) {
        e.update(|tx| {
            tx.ensure_type(b"a");
            for i in start..(start + 50).min(n) {
                let key = id(i);
                tx.put(b"a", key.as_bytes(), &doc(&key, v))?;
            }
            Ok(())
        })
        .unwrap_or_else(|err| panic!("{err}"));
    }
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

fn options(dir: &Path, fs: Option<Arc<dyn Fs>>) -> Options {
    Options {
        folder: dir.to_path_buf(),
        shards: 4,
        durability: journal::Mode::Write,
        page_segment_size: 32 << 10,
        page_cache_bytes: 64 << 10,
        cache_bytes: 1,
        fs,
        ..Options::default()
    }
}

fn open(opts: &Options) -> Arc<Engine> {
    ariane::open(opts.clone()).unwrap_or_else(|e| panic!("{e}"))
}

fn page_segments(dir: &Path) -> BTreeSet<String> {
    std::fs::read_dir(dir.join(PAGES_FOLDER))
        .unwrap_or_else(|e| panic!("{e}"))
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".pgs"))
        .collect()
}

type Gate = (SyncSender<()>, Receiver<()>);

#[derive(Clone)]
struct TraceFs {
    inner: Arc<dyn Fs>,
    log: Arc<Mutex<Vec<String>>>,
    hold_remove: Arc<Mutex<Option<Gate>>>,
    fail_write: Arc<AtomicBool>,
    fail_kv: Arc<AtomicBool>,
    kv_attempts: Arc<AtomicUsize>,
}

struct Held {
    reached: Receiver<()>,
    release: SyncSender<()>,
}

impl TraceFs {
    fn new() -> TraceFs {
        TraceFs {
            inner: Arc::new(OsFs),
            log: Arc::new(Mutex::new(Vec::new())),
            hold_remove: Arc::new(Mutex::new(None)),
            fail_write: Arc::new(AtomicBool::new(false)),
            fail_kv: Arc::new(AtomicBool::new(false)),
            kv_attempts: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn note(&self, what: String) {
        self.log
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(what);
    }

    fn ops(&self) -> Vec<String> {
        self.log.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn hold_next_page_remove(&self) -> Held {
        let (reached_tx, reached) = mpsc::sync_channel(1);
        let (release, release_rx) = mpsc::sync_channel(1);
        *self.hold_remove.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((reached_tx, release_rx));
        Held { reached, release }
    }
}

fn is_page_file(path: &Path) -> bool {
    path.extension().is_some_and(|x| x == "pgs")
}

impl Fs for TraceFs {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if name.starts_with("kv-") && name.ends_with(".ckpt.tmp") {
            self.kv_attempts.fetch_add(1, Ordering::SeqCst);
            if self.fail_kv.load(Ordering::SeqCst) {
                return Err(FsError::new(
                    "open",
                    path,
                    io::Error::other("injected checkpoint failure"),
                ));
            }
        }
        let file = self.inner.open_file(path, flags, mode)?;
        Ok(Arc::new(TraceFile {
            file,
            path: path.to_path_buf(),
            fs: self.clone(),
        }))
    }

    fn remove(&self, path: &Path) -> Result<(), FsError> {
        if is_page_file(path) {
            let held = self
                .hold_remove
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some((reached, release)) = held {
                self.note(format!("remove-start {}", path.display()));
                let _ = reached.send(());
                let _ = release.recv_timeout(GUARD);
            }
            let res = self.inner.remove(path);
            self.note(format!("remove-done {}", path.display()));
            return res;
        }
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

struct TraceFile {
    file: Arc<dyn File>,
    path: PathBuf,
    fs: TraceFs,
}

impl File for TraceFile {
    fn read_at(&self, buf: &mut [u8], off: u64) -> (usize, Option<FsError>) {
        self.file.read_at(buf, off)
    }

    fn write_at(&self, buf: &[u8], off: u64) -> (usize, Option<FsError>) {
        if is_page_file(&self.path) {
            if self.fs.fail_write.swap(false, Ordering::SeqCst) {
                return (
                    0,
                    Some(FsError::new(
                        "write",
                        &self.path,
                        io::Error::other("injected write failure"),
                    )),
                );
            }
            self.fs.note(format!("page-write {}", self.path.display()));
        }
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

#[test]
fn a_first_pass_only_marks_and_the_next_one_writes_cold_leaves() {
    let tmp = TempDir::new();
    let e = open(&options(tmp.path(), None));
    put_all(&e, 600, "one");

    let before = e.page_stats().writes;
    assert_eq!(e.write_ahead(BIG).unwrap_or_else(|err| panic!("{err}")), 0);
    assert_eq!(e.page_stats().writes, before, "a first pass writes nothing");

    let written = e.write_ahead(BIG).unwrap_or_else(|err| panic!("{err}"));
    assert!(written > 0, "the second pass writes the cold leaves");
    assert_eq!(e.write_ahead(BIG).unwrap_or_else(|err| panic!("{err}")), 0);
    e.close().unwrap_or_else(|err| panic!("{err}"));
}

#[test]
fn a_page_written_ahead_and_left_alone_is_never_written_again() {
    let plain = TempDir::new();
    let e = open(&options(plain.path(), None));
    put_all(&e, 600, "one");
    let before = e.page_stats().writes;
    e.checkpoint().unwrap_or_else(|err| panic!("{err}"));
    let by_checkpoint = e.page_stats().writes - before;
    e.close().unwrap_or_else(|err| panic!("{err}"));

    let ahead = TempDir::new();
    let e = open(&options(ahead.path(), None));
    put_all(&e, 600, "one");
    let before = e.page_stats().writes;
    for _ in 0..3 {
        e.write_ahead(BIG).unwrap_or_else(|err| panic!("{err}"));
    }
    let by_slices = e.page_stats().writes - before;
    e.checkpoint().unwrap_or_else(|err| panic!("{err}"));
    let total = e.page_stats().writes - before;
    e.close().unwrap_or_else(|err| panic!("{err}"));

    assert!(by_slices > 0);
    assert_eq!(
        total, by_checkpoint,
        "slices and the checkpoint together write each page once"
    );
}

#[test]
fn a_leaf_changed_after_its_mark_waits_for_another_pass() {
    let write_second_pass = |change: bool| -> i64 {
        let tmp = TempDir::new();
        let e = open(&options(tmp.path(), None));
        put_all(&e, 600, "one");
        e.write_ahead(BIG).unwrap_or_else(|err| panic!("{err}"));
        if change {
            put(&e, 300, "two");
        }
        let n = e.write_ahead(BIG).unwrap_or_else(|err| panic!("{err}"));
        e.abandon();
        n
    };

    assert!(
        write_second_pass(true) < write_second_pass(false),
        "a leaf replaced since the last pass is not written"
    );
}

#[test]
fn slices_wait_for_page_cleaning_and_reads_do_not() {
    let tmp = TempDir::new();
    let fs = TraceFs::new();
    let opts = options(tmp.path(), Some(Arc::new(fs.clone())));
    let e = open(&opts);
    let mut want = BTreeMap::new();
    for round in 0..4 {
        let v = format!("r{round}");
        put_all(&e, 400, &v);
        e.checkpoint().unwrap_or_else(|err| panic!("{err}"));
        for i in 0..400 {
            want.insert(i, v.clone());
        }
    }
    for start in (0..400).step_by(50) {
        e.update(|tx| {
            tx.ensure_type(b"b");
            for i in start..start + 50 {
                let key = id(i);
                tx.put(b"b", key.as_bytes(), &doc(&key, "cold"))?;
            }
            Ok(())
        })
        .unwrap_or_else(|err| panic!("{err}"));
    }
    e.checkpoint().unwrap_or_else(|err| panic!("{err}"));
    e.close().unwrap_or_else(|err| panic!("{err}"));

    let e = open(&opts);
    put_all(&e, 400, "fresh");
    for i in 0..400 {
        want.insert(i, "fresh".to_string());
    }
    e.write_ahead(BIG).unwrap_or_else(|err| panic!("{err}"));

    let held = fs.hold_next_page_remove();
    let done = AtomicBool::new(false);
    let e = &e;
    std::thread::scope(|sc| {
        let cleaner = sc.spawn(|| e.compact_pages().unwrap_or_else(|err| panic!("{err}")));
        held.reached
            .recv_timeout(GUARD)
            .unwrap_or_else(|_| panic!("no page segment was removed"));

        let loads = e.page_stats().loads;
        let (read_tx, read_rx) = mpsc::sync_channel(1);
        let reader = sc.spawn(move || {
            let got: Vec<Option<String>> = (0..400)
                .step_by(7)
                .map(|i| {
                    let d = e.snapshot(b"b").get(id(i).as_bytes())?;
                    let m = d.decode().ok()?;
                    m.get("v").and_then(Value::as_str).map(str::to_string)
                })
                .collect();
            let _ = read_tx.send(());
            got
        });
        read_rx
            .recv_timeout(GUARD)
            .unwrap_or_else(|_| panic!("a read waited for a page segment removal"));
        assert!(
            e.page_stats().loads > loads,
            "the reads did not go to the disk"
        );

        let done = &done;
        let slicer = sc.spawn(move || {
            let n = e.write_ahead(BIG).unwrap_or_else(|err| panic!("{err}"));
            done.store(true, Ordering::SeqCst);
            n
        });
        std::thread::sleep(QUIET);
        assert!(
            !done.load(Ordering::SeqCst),
            "a slice ran while the checkpoint was cleaning pages"
        );

        let _ = held.release.send(());
        cleaner
            .join()
            .unwrap_or_else(|p| std::panic::resume_unwind(p));
        slicer
            .join()
            .unwrap_or_else(|p| std::panic::resume_unwind(p));
        for (n, got) in reader
            .join()
            .unwrap_or_else(|p| std::panic::resume_unwind(p))
            .into_iter()
            .enumerate()
        {
            assert_eq!(got.as_deref(), Some("cold"), "read {n}");
        }
    });

    let ops = fs.ops();
    let start = ops
        .iter()
        .position(|o| o.starts_with("remove-start"))
        .unwrap_or_else(|| panic!("the held removal is not logged"));
    let done = ops[start..]
        .iter()
        .position(|o| o.starts_with("remove-done"))
        .map(|p| p + start)
        .unwrap_or_else(|| panic!("the held removal never ended"));
    assert!(
        !ops[start..done].iter().any(|o| o.starts_with("page-write")),
        "a page was written while a page segment was being removed: {:?}",
        &ops[start..=done]
    );

    check_all("after cleaning", e, &want);
    e.close().unwrap_or_else(|err| panic!("{err}"));
    let e = open(&opts);
    check_all("after a restart", &e, &want);
    e.close().unwrap_or_else(|err| panic!("{err}"));
}

#[test]
fn a_failed_slice_stops_slices_until_a_checkpoint_succeeds() {
    let tmp = TempDir::new();
    let fs = TraceFs::new();
    let opts = options(tmp.path(), Some(Arc::new(fs.clone())));
    let e = open(&opts);
    put_all(&e, 600, "one");
    e.write_ahead(BIG).unwrap_or_else(|err| panic!("{err}"));

    fs.fail_write.store(true, Ordering::SeqCst);
    assert!(
        e.write_ahead(BIG).is_err(),
        "the injected failure is reported"
    );
    for i in (0..600).step_by(41) {
        assert_eq!(value(&e, i).as_deref(), Some("one"));
    }

    put_all(&e, 600, "two");
    e.write_ahead(BIG).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(
        e.write_ahead(BIG).unwrap_or_else(|err| panic!("{err}")),
        0,
        "no slice after a failure"
    );

    e.checkpoint().unwrap_or_else(|err| panic!("{err}"));
    put_all(&e, 600, "three");
    e.write_ahead(BIG).unwrap_or_else(|err| panic!("{err}"));
    assert!(
        e.write_ahead(BIG).unwrap_or_else(|err| panic!("{err}")) > 0,
        "slices resume after a checkpoint"
    );
    e.close().unwrap_or_else(|err| panic!("{err}"));

    let e = open(&opts);
    let want: BTreeMap<usize, String> = (0..600).map(|i| (i, "three".to_string())).collect();
    check_all("after a restart", &e, &want);
    e.close().unwrap_or_else(|err| panic!("{err}"));
}

#[test]
fn pages_written_ahead_before_a_crash_are_ignored_then_removed() {
    let tmp = TempDir::new();
    let opts = options(tmp.path(), None);
    let e = open(&opts);
    put_all(&e, 600, "one");
    e.checkpoint().unwrap_or_else(|err| panic!("{err}"));
    let kept = page_segments(tmp.path());

    put_all(&e, 600, "two");
    for _ in 0..2 {
        e.write_ahead(BIG).unwrap_or_else(|err| panic!("{err}"));
    }
    let orphans: BTreeSet<String> = page_segments(tmp.path())
        .difference(&kept)
        .cloned()
        .collect();
    assert!(!orphans.is_empty(), "the slices wrote new page segments");
    e.abandon();

    let e = open(&opts);
    let want: BTreeMap<usize, String> = (0..600).map(|i| (i, "two".to_string())).collect();
    check_all("after the crash", &e, &want);
    e.checkpoint().unwrap_or_else(|err| panic!("{err}"));
    e.compact_pages().unwrap_or_else(|err| panic!("{err}"));
    let left: Vec<String> = page_segments(tmp.path())
        .intersection(&orphans)
        .cloned()
        .collect();
    assert!(left.is_empty(), "orphan page segments are kept: {left:?}");
    check_all("after cleaning", &e, &want);
    e.close().unwrap_or_else(|err| panic!("{err}"));

    let e = open(&opts);
    check_all("after a restart", &e, &want);
    e.close().unwrap_or_else(|err| panic!("{err}"));
}

#[test]
fn a_long_reader_keeps_reading_pages_cleaned_after_slices() {
    let tmp = TempDir::new();
    let opts = options(tmp.path(), None);
    let e = open(&opts);
    put_all(&e, 600, "old");
    e.checkpoint().unwrap_or_else(|err| panic!("{err}"));
    put_all(&e, 600, "mid");
    for _ in 0..2 {
        e.write_ahead(BIG).unwrap_or_else(|err| panic!("{err}"));
    }

    let point = e.point_in_time();
    for round in 0..3 {
        put_all(&e, 600, &format!("new{round}"));
        for _ in 0..2 {
            e.write_ahead(BIG).unwrap_or_else(|err| panic!("{err}"));
        }
        e.compact_pages().unwrap_or_else(|err| panic!("{err}"));
    }

    let snap = point
        .snapshots
        .get(b"a".as_slice())
        .unwrap_or_else(|| panic!("no snapshot of a"));
    let mut seen = 0usize;
    snap.scan_values(|_, raw| {
        let raw = raw.unwrap_or_else(|err| panic!("{err}"));
        assert!(
            String::from_utf8_lossy(raw).contains("\"mid\""),
            "the long reader sees another state"
        );
        seen += 1;
        true
    });
    assert_eq!(seen, 600);
    point.release();
    e.close().unwrap_or_else(|err| panic!("{err}"));
}

#[test]
fn writers_readers_slices_and_checkpoints_run_together() {
    let tmp = TempDir::new();
    let opts = options(tmp.path(), None);
    let e = open(&opts);
    put_all(&e, 300, "v0");

    const ROUNDS: usize = 40;
    let stop = AtomicBool::new(false);
    let reads = AtomicUsize::new(0);
    std::thread::scope(|sc| {
        let writer = sc.spawn(|| {
            for round in 1..=ROUNDS {
                for i in (round % 3..300).step_by(3) {
                    put(&e, i, &format!("v{round}"));
                }
            }
        });
        let mut readers = Vec::new();
        for _ in 0..3 {
            readers.push(sc.spawn(|| {
                let mut k = 0usize;
                while !stop.load(Ordering::SeqCst) {
                    let i = (k * 13) % 300;
                    let got = value(&e, i).unwrap_or_else(|| panic!("{} vanished", id(i)));
                    assert!(got.starts_with('v'), "{} reads {got:?}", id(i));
                    reads.fetch_add(1, Ordering::SeqCst);
                    k += 1;
                }
            }));
        }
        let keeper = sc.spawn(|| {
            let mut n = 0usize;
            while !stop.load(Ordering::SeqCst) {
                e.write_ahead(64 << 10)
                    .unwrap_or_else(|err| panic!("{err}"));
                if n % 5 == 4 {
                    e.checkpoint().unwrap_or_else(|err| panic!("{err}"));
                }
                if n % 17 == 16 {
                    e.compact_pages().unwrap_or_else(|err| panic!("{err}"));
                }
                n += 1;
            }
        });

        writer
            .join()
            .unwrap_or_else(|p| std::panic::resume_unwind(p));
        stop.store(true, Ordering::SeqCst);
        keeper
            .join()
            .unwrap_or_else(|p| std::panic::resume_unwind(p));
        for r in readers {
            r.join().unwrap_or_else(|p| std::panic::resume_unwind(p));
        }
    });
    assert!(reads.load(Ordering::SeqCst) > 0);

    let want: BTreeMap<usize, String> = (0..300)
        .map(|i| {
            let last = (1..=ROUNDS).rev().find(|r| r % 3 == i % 3);
            (i, last.map_or("v0".to_string(), |r| format!("v{r}")))
        })
        .collect();
    check_all("after the run", &e, &want);
    e.close().unwrap_or_else(|err| panic!("{err}"));
    let e = open(&opts);
    check_all("after a restart", &e, &want);
    e.close().unwrap_or_else(|err| panic!("{err}"));
}

fn page_of(n: usize) -> Arc<Page> {
    let mut t = pagetree::Tree::new(None);
    for i in 0..n {
        t = t.put(format!("k{i:04}").as_bytes(), b"value").0;
    }
    let root = t.root().cloned().unwrap_or_else(|| unreachable!());
    t.page(&root).into_arc()
}

#[test]
fn a_written_page_stays_in_memory_until_its_bytes_reach_the_file() {
    let tmp = TempDir::new();
    let store =
        durable::open_page_store(None, tmp.path(), 1, 0).unwrap_or_else(|err| panic!("{err}"));

    let mut written: Vec<(Arc<Ref>, Arc<Page>)> = Vec::new();
    for n in 1..=20 {
        let p = page_of(n);
        let r = Ref::new(p.clone());
        store.write(&r, &p).unwrap_or_else(|err| panic!("{err}"));
        assert!(r.id() != 0);
        written.push((r, p));
    }
    for (r, _) in &written {
        assert!(
            r.resident().is_some(),
            "a page left memory before its bytes reached the file"
        );
    }

    store.sync().unwrap_or_else(|err| panic!("{err}"));
    for (r, p) in &written {
        let got = store.load(r).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(got.len(), p.len());
    }
    store.close().unwrap_or_else(|err| panic!("{err}"));
}

#[test]
fn pages_stay_in_memory_when_their_write_fails_and_land_on_retry() {
    let tmp = TempDir::new();
    let fs = TraceFs::new();
    let store = durable::open_page_store(Some(Arc::new(fs.clone())), tmp.path(), 1, 0)
        .unwrap_or_else(|err| panic!("{err}"));

    let mut written: Vec<(Arc<Ref>, Arc<Page>)> = Vec::new();
    for n in 1..=10 {
        let p = page_of(n);
        let r = Ref::new(p.clone());
        store.write(&r, &p).unwrap_or_else(|err| panic!("{err}"));
        written.push((r, p));
    }

    fs.fail_write.store(true, Ordering::SeqCst);
    assert!(store.sync().is_err(), "the injected failure is reported");
    assert!(
        !store.take_sync_failure(),
        "a failed write is not a failed sync"
    );
    for (r, _) in &written {
        assert_eq!(r.id(), 0, "a page whose write failed is still written");
        assert!(
            r.resident().is_some(),
            "a page whose write failed left memory"
        );
    }

    for (r, _) in &written {
        let p = r.resident().unwrap_or_else(|| unreachable!());
        store.write(r, &p).unwrap_or_else(|err| panic!("{err}"));
    }
    store.sync().unwrap_or_else(|err| panic!("{err}"));
    store.close().unwrap_or_else(|err| panic!("{err}"));

    let store =
        durable::open_page_store(None, tmp.path(), 1, 0).unwrap_or_else(|err| panic!("{err}"));
    for (r, p) in &written {
        let again = Ref::stored(r.id(), r.size());
        let got = store.load(&again).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(got.len(), p.len());
    }
    store.close().unwrap_or_else(|err| panic!("{err}"));
}

#[test]
fn the_brake_starts_at_the_threshold_and_is_full_below_the_wall() {
    assert!((150..200).contains(&BRAKE_FULL_PERCENT));
    let (start, full) = (1000i64, 1000 * BRAKE_FULL_PERCENT / 100);
    let mid = (start + full) / 2;

    assert_eq!(write_brake(0, start, full, 500), Duration::ZERO);
    assert_eq!(write_brake(start, start, full, 500), Duration::ZERO);
    assert_eq!(write_brake(mid, start, full, 0), Duration::ZERO);
    assert_eq!(write_brake(mid, start, start, 500), Duration::ZERO);

    assert_eq!(write_brake(full, start, full, 1), BRAKE_PER_OP);
    assert_eq!(write_brake(mid, start, full, 4), BRAKE_PER_OP);
    assert_eq!(write_brake(2 * start, start, full, 1), BRAKE_PER_OP);

    let mut last = Duration::ZERO;
    for p in (start..=full).step_by(25) {
        let d = write_brake(p, start, full, 100);
        assert!(d >= last, "the brake fell from {last:?} to {d:?} at {p}");
        last = d;
    }
}

#[test]
fn the_brake_never_exceeds_its_limit() {
    assert!(BRAKE_LIMIT < Duration::from_secs(1));
    assert_eq!(write_brake(2000, 1000, 2000, 100_000), BRAKE_LIMIT);
    assert_eq!(write_brake(i64::MAX, 0, 1, usize::MAX), BRAKE_LIMIT);
    for ops in [1usize, 64, 500, 5000] {
        for p in (0..=3000).step_by(100) {
            assert!(write_brake(p, 1000, 2000, ops) <= BRAKE_LIMIT);
        }
    }
}

#[test]
fn flush_pauses_stop_as_soon_as_writers_are_throttled() {
    let synced = Duration::from_millis(40);
    let flush = 1000i64;

    assert_eq!(flush_pause_at(synced, 0, 0, flush), synced);
    assert_eq!(
        flush_pause_at(synced, flush - 1, flush / 2 - 1, flush),
        synced
    );
    assert_eq!(
        flush_pause_at(Duration::from_secs(5), 0, 0, flush),
        MAX_FLUSH_PAUSE
    );
    assert_eq!(flush_pause_at(synced, flush, 0, flush), Duration::ZERO);
    assert_eq!(flush_pause_at(synced, 0, flush / 2, flush), Duration::ZERO);
    assert_eq!(flush_pause_at(synced, 3 * flush, 0, flush), Duration::ZERO);
}

#[test]
fn throttled_writes_are_never_refused_and_return_within_the_bound() {
    let tmp = TempDir::new();
    let opts = Options {
        background: true,
        dirty_flush_bytes: 64 << 10,
        ..options(tmp.path(), None)
    };
    let e = open(&opts);
    let bound = Duration::from_secs(60) + BRAKE_LIMIT;

    for round in 0..20 {
        let v = format!("r{round}");
        let started = std::time::Instant::now();
        e.update(|tx| {
            tx.ensure_type(b"a");
            for i in 0..200 {
                let key = id(i + round * 200);
                tx.put(b"a", key.as_bytes(), &doc(&key, &v))?;
            }
            Ok(())
        })
        .unwrap_or_else(|err| panic!("round {round}: {err}"));
        assert!(started.elapsed() <= bound, "round {round} waited too long");
    }
    assert_eq!(e.refused_writes(), 0);
    e.close().unwrap_or_else(|err| panic!("{err}"));
}

#[test]
fn only_slot_leaves_are_written_ahead() {
    let spec = IndexSpec::new(INDEX_SORT, "big");
    let load = |e: &Engine| {
        for start in (0..600).step_by(50) {
            e.update(|tx| {
                tx.ensure_type(b"a");
                for i in start..start + 50 {
                    let key = id(i);
                    let mut d = doc(&key, "v");
                    d.insert(
                        "big".to_string(),
                        Value::String(format!("{key}{}", "b".repeat(600))),
                    );
                    tx.put(b"a", key.as_bytes(), &d)?;
                }
                Ok(())
            })
            .unwrap_or_else(|err| panic!("{err}"));
        }
        e.ensure_index(b"a", &spec);
        let deadline = std::time::Instant::now() + GUARD;
        while e.indexed_snapshot(b"a").index(&spec).is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "the index never became ready"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    };

    let plain = TempDir::new();
    let e = open(&options(plain.path(), None));
    load(&e);
    let before = e.page_stats().writes;
    e.checkpoint().unwrap_or_else(|err| panic!("{err}"));
    let all = e.page_stats().writes - before;
    e.abandon();

    let ahead = TempDir::new();
    let e = open(&options(ahead.path(), None));
    load(&e);
    let before = e.page_stats().writes;
    for _ in 0..3 {
        e.write_ahead(BIG).unwrap_or_else(|err| panic!("{err}"));
    }
    let sliced = e.page_stats().writes - before;
    e.checkpoint().unwrap_or_else(|err| panic!("{err}"));
    let rest = e.page_stats().writes - before - sliced;
    e.abandon();

    assert!(sliced > 0, "slot leaves are written ahead");
    assert_eq!(sliced + rest, all);
    assert!(
        sliced * 4 < all,
        "slices wrote {sliced} of {all} pages: more than the slot leaves"
    );
}

#[test]
fn pages_written_by_a_checkpoint_stay_cached_and_cold_slice_pages_are_released() {
    let tmp = TempDir::new();
    let store = durable::open_page_store(None, tmp.path(), 1 << 30, 0)
        .unwrap_or_else(|err| panic!("{err}"));

    let fresh = page_of(5);
    let by_checkpoint = Ref::new(fresh.clone());
    store
        .write(&by_checkpoint, &fresh)
        .unwrap_or_else(|err| panic!("{err}"));

    let cold = page_of(6);
    let cold_ref = Ref::new(cold.clone());
    store
        .write_ahead(&cold_ref, &cold)
        .unwrap_or_else(|err| panic!("{err}"));

    let read = page_of(7);
    let read_ref = Ref::new(read.clone());
    store
        .write_ahead(&read_ref, &read)
        .unwrap_or_else(|err| panic!("{err}"));
    let ld: Arc<dyn Loader> = store.clone();
    let t = Tree::open(Some(ld), Some(read_ref.clone()));
    assert!(t.get(b"k0003").is_some());
    assert!(
        cold_ref.resident().is_some(),
        "a slice page left memory before its sync"
    );

    store.sync().unwrap_or_else(|err| panic!("{err}"));

    assert!(
        by_checkpoint.resident().is_some(),
        "a page written by a checkpoint left the cache"
    );
    assert!(
        read_ref.resident().is_some(),
        "a slice page read since its write left the cache"
    );
    assert!(
        cold_ref.resident().is_none(),
        "a slice page nobody read stayed in the cache"
    );
    let again = store.load(&cold_ref).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(again.len(), cold.len());
    store.close().unwrap_or_else(|err| panic!("{err}"));
}

fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + GUARD;
    while !ok() {
        assert!(
            std::time::Instant::now() < deadline,
            "{what} never happened"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_failing_checkpoint_during_a_pass_does_not_spin_the_maintenance_loop() {
    let tmp = TempDir::new();
    let fs = TraceFs::new();
    fs.fail_kv.store(true, Ordering::SeqCst);
    let opts = Options {
        background: true,
        dirty_flush_bytes: 64 << 20,
        checkpoint_every: Duration::from_secs(1),
        ..options(tmp.path(), Some(Arc::new(fs.clone())))
    };
    let e = open(&opts);
    put_all(&e, 600, "zero");
    wait_for("a failed checkpoint", || {
        fs.kv_attempts.load(Ordering::SeqCst) > 0
    });

    put_all(&e, 600, "one");
    e.write_ahead(1).unwrap_or_else(|err| panic!("{err}"));
    e.write_ahead(1).unwrap_or_else(|err| panic!("{err}"));

    let before = fs.kv_attempts.load(Ordering::SeqCst);
    std::thread::sleep(Duration::from_secs(3));
    let attempts = fs.kv_attempts.load(Ordering::SeqCst) - before;
    assert!(
        attempts <= 10,
        "a failing checkpoint was retried {attempts} times in 3 s"
    );

    fs.fail_kv.store(false, Ordering::SeqCst);
    e.close().unwrap_or_else(|err| panic!("{err}"));
}

#[test]
fn background_slices_write_ahead_and_the_brake_applies_then_releases() {
    const FLUSH: i64 = 256 << 10;
    let tmp = TempDir::new();
    let opts = Options {
        background: true,
        dirty_flush_bytes: FLUSH,
        ..options(tmp.path(), None)
    };
    let e = open(&opts);

    let mut next = 0usize;
    let deadline = std::time::Instant::now() + GUARD;
    while e.smoothing_counters().ahead_pages == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "the background thread never wrote pages ahead"
        );
        if e.dirty_bytes() < FLUSH * 3 / 4 {
            e.update(|tx| {
                tx.ensure_type(b"a");
                for i in next..next + 50 {
                    let key = id(i);
                    tx.put(b"a", key.as_bytes(), &doc(&key, "one"))?;
                }
                Ok(())
            })
            .unwrap_or_else(|err| panic!("{err}"));
            next += 50;
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    let deadline = std::time::Instant::now() + GUARD;
    let mut round = 0usize;
    while e.smoothing_counters().braked_writes == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "writers were never throttled"
        );
        e.update(|tx| {
            tx.ensure_type(b"a");
            for i in 0..500 {
                let key = format!("bulk{round:04}-{i:04}");
                tx.put(b"a", key.as_bytes(), &doc(&key, "two"))?;
            }
            Ok(())
        })
        .unwrap_or_else(|err| panic!("round {round}: {err}"));
        round += 1;
    }
    assert_eq!(e.refused_writes(), 0);

    e.checkpoint().unwrap_or_else(|err| panic!("{err}"));
    wait_for("the dirty pages to be written", || e.dirty_bytes() < FLUSH);
    let braked = e.smoothing_counters().braked_writes;
    put(&e, 0, "three");
    assert_eq!(
        e.smoothing_counters().braked_writes,
        braked,
        "a write was throttled after the pressure fell"
    );
    assert_eq!(value(&e, 0).as_deref(), Some("three"));
    e.close().unwrap_or_else(|err| panic!("{err}"));
}

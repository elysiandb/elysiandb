use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use elysiandb::ariane::{self, CompactionClock, Engine, LOG_FOLDER, Options};
use elysiandb::durable::{DirEntry, File, Fs, FsError, OpenFlags, OsFile, OsFs};
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::journal::{self, record::encoded_len};

use crate::tempdir::TempDir;

const ENTRIES: usize = 600;
const SEGMENT: i64 = 4 << 10;
const ROUNDS: usize = 20;
const SETTLED: usize = 10;
const LARGE: usize = 1200;
const ITEMS: &[u8] = b"items";
const GUARD: Duration = Duration::from_secs(30);

type Keys = BTreeMap<Vec<u8>, Vec<u8>>;
type Docs = BTreeMap<String, String>;

struct Gate {
    left: usize,
    after: bool,
    reached: SyncSender<()>,
    release: Receiver<()>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Handle {
    path: PathBuf,
    open: AtomicBool,
    unlinked: AtomicBool,
    length: AtomicU64,
}

#[derive(Default)]
struct Disk {
    written: AtomicU64,
    handles: Mutex<Vec<Arc<Handle>>>,
    gate: Mutex<Option<Gate>>,
    reads: Mutex<Vec<u32>>,
}

impl Disk {
    fn written(&self) -> u64 {
        self.written.load(Ordering::SeqCst)
    }

    fn unlinked_but_open(&self) -> u64 {
        let mut files: BTreeMap<PathBuf, u64> = BTreeMap::new();
        for h in lock(&self.handles).iter() {
            if h.open.load(Ordering::SeqCst) && h.unlinked.load(Ordering::SeqCst) {
                files.insert(h.path.clone(), h.length.load(Ordering::SeqCst));
            }
        }
        files.values().sum()
    }

    fn take_reads(&self) -> Vec<u32> {
        std::mem::take(&mut *lock(&self.reads))
    }

    fn hold_segment_read(&self, nth: usize) -> (Receiver<()>, SyncSender<()>) {
        self.hold(nth, false)
    }

    fn hold_after_segment_read(&self, nth: usize) -> (Receiver<()>, SyncSender<()>) {
        self.hold(nth, true)
    }

    fn hold(&self, nth: usize, after: bool) -> (Receiver<()>, SyncSender<()>) {
        let (reached_tx, reached) = mpsc::sync_channel(1);
        let (release, release_rx) = mpsc::sync_channel(1);
        *lock(&self.gate) = Some(Gate {
            left: nth,
            after,
            reached: reached_tx,
            release: release_rx,
        });
        (reached, release)
    }

    fn pass_gate(&self, after: bool) {
        let held = {
            let mut gate = lock(&self.gate);
            if let Some(g) = gate.as_mut()
                && g.after == after
            {
                g.left -= 1;
            }
            gate.take_if(|g| g.left == 0)
        };
        if let Some(g) = held {
            let _ = g.reached.send(());
            let _ = g.release.recv_timeout(GUARD);
        }
    }
}

struct MeterFs {
    inner: Arc<dyn Fs>,
    disk: Arc<Disk>,
}

impl Fs for MeterFs {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        let file = self.inner.open_file(path, flags, mode)?;
        let handle = Arc::new(Handle {
            path: path.to_path_buf(),
            open: AtomicBool::new(true),
            unlinked: AtomicBool::new(false),
            length: AtomicU64::new(0),
        });
        lock(&self.disk.handles).push(handle.clone());
        Ok(Arc::new(MeterFile {
            file,
            handle,
            disk: self.disk.clone(),
        }))
    }

    fn remove(&self, path: &Path) -> Result<(), FsError> {
        let length = std::fs::metadata(path).map_or(0, |m| m.len());
        self.inner.remove(path)?;
        for h in lock(&self.disk.handles).iter() {
            if h.path == path && !h.unlinked.load(Ordering::SeqCst) {
                h.length.store(length, Ordering::SeqCst);
                h.unlinked.store(true, Ordering::SeqCst);
            }
        }
        Ok(())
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

struct MeterFile {
    file: Arc<dyn File>,
    handle: Arc<Handle>,
    disk: Arc<Disk>,
}

impl Drop for MeterFile {
    fn drop(&mut self) {
        self.handle.open.store(false, Ordering::SeqCst);
    }
}

impl File for MeterFile {
    fn read_at(&self, buf: &mut [u8], off: u64) -> (usize, Option<FsError>) {
        let segment = self
            .handle
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".seg"))
            .and_then(|n| n.parse::<u32>().ok());
        let Some(id) = segment else {
            return self.file.read_at(buf, off);
        };
        lock(&self.disk.reads).push(id);
        self.disk.pass_gate(false);
        let out = self.file.read_at(buf, off);
        self.disk.pass_gate(true);
        out
    }

    fn write_at(&self, buf: &[u8], off: u64) -> (usize, Option<FsError>) {
        let (n, err) = self.file.write_at(buf, off);
        self.disk.written.fetch_add(n as u64, Ordering::SeqCst);
        (n, err)
    }

    fn sync(&self) -> Result<(), FsError> {
        self.file.sync()
    }

    fn truncate(&self, size: u64) -> Result<(), FsError> {
        self.file.truncate(size)
    }

    fn close(&self) -> Result<(), FsError> {
        self.handle.open.store(false, Ordering::SeqCst);
        self.file.close()
    }

    fn size(&self) -> Result<u64, FsError> {
        self.file.size()
    }

    fn os_file(&self) -> Option<&OsFile> {
        self.file.os_file()
    }
}

fn open(dir: &Path) -> (Arc<Engine>, Arc<Disk>) {
    open_with(dir, |_| {})
}

fn open_with(dir: &Path, tweak: impl FnOnce(&mut Options)) -> (Arc<Engine>, Arc<Disk>) {
    let disk = Arc::new(Disk::default());
    let mut opts = Options {
        folder: dir.to_path_buf(),
        shards: 4,
        durability: journal::Mode::Write,
        segment_size: SEGMENT,
        background: false,
        retired_file_grace: Duration::from_nanos(1),
        fs: Some(Arc::new(MeterFs {
            inner: Arc::new(OsFs),
            disk: disk.clone(),
        })),
        ..Options::default()
    };
    tweak(&mut opts);
    let e = ariane::open(opts).unwrap_or_else(|err| panic!("{err}"));
    (e, disk)
}

fn later_clock() -> (Arc<AtomicU64>, CompactionClock) {
    let ahead = Arc::new(AtomicU64::new(0));
    let seen = ahead.clone();
    let clock: CompactionClock =
        Arc::new(move || Instant::now() + Duration::from_secs(seen.load(Ordering::SeqCst)));
    (ahead, clock)
}

fn examined_once_each(disk: &Disk) -> Vec<u32> {
    let mut reads = disk.take_reads();
    reads.dedup();
    reads
}

fn spawn_pass(e: &Arc<Engine>) -> thread::JoinHandle<Result<usize, String>> {
    let e = e.clone();
    thread::spawn(move || e.compact(usize::MAX).map_err(|err| err.to_string()))
}

fn join_pass(pass: thread::JoinHandle<Result<usize, String>>) -> Result<usize, String> {
    pass.join().unwrap_or_else(|_| panic!("the pass panicked"))
}

fn wait_for(reached: &Receiver<()>) {
    reached
        .recv_timeout(GUARD)
        .unwrap_or_else(|err| panic!("the held read never came: {err}"));
}

fn flush(e: &Engine) {
    e.flush_log().unwrap_or_else(|err| panic!("{err}"));
}

fn checkpoint(e: &Engine) {
    flush(e);
    e.checkpoint().unwrap_or_else(|err| panic!("{err}"));
}

fn compact(e: &Engine, max: usize) -> usize {
    e.compact(max)
        .unwrap_or_else(|err| panic!("the compaction failed: {err}"))
}

fn log_files(dir: &Path) -> BTreeMap<String, u64> {
    std::fs::read_dir(dir.join(LOG_FOLDER))
        .unwrap_or_else(|err| panic!("{err}"))
        .filter_map(Result::ok)
        .map(|f| {
            (
                f.file_name().to_string_lossy().into_owned(),
                f.metadata().map_or(0, |m| m.len()),
            )
        })
        .collect()
}

fn log_size(dir: &Path) -> u64 {
    log_files(dir).values().sum()
}

fn full_segments(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = log_files(dir)
        .into_keys()
        .filter(|n| n.ends_with(".seg"))
        .collect();
    names.pop();
    names
}

struct Rounds {
    written: Vec<u64>,
    compacted: i64,
}

impl Rounds {
    fn total(&self) -> u64 {
        self.written.iter().sum()
    }

    fn tail(&self) -> u64 {
        self.written[self.written.len() - SETTLED..].iter().sum()
    }
}

fn rounds(e: &Engine, disk: &Disk) -> Rounds {
    let before = e.stats().compacted_segments;
    let written = (0..ROUNDS)
        .map(|_| {
            let start = disk.written();
            compact(e, 8);
            checkpoint(e);
            disk.written() - start
        })
        .collect();
    Rounds {
        written,
        compacted: e.stats().compacted_segments - before,
    }
}

fn key(i: usize) -> Vec<u8> {
    format!("session:user:{i:08}").into_bytes()
}

fn id(i: usize) -> String {
    format!("{i:08}")
}

fn doc(id: &str, extra: Option<&str>) -> Map {
    let mut m = Map::from([("id".to_string(), Value::String(id.to_string()))]);
    if let Some(v) = extra {
        m.insert("v".to_string(), Value::String(v.to_string()));
    }
    m
}

fn put_key(e: &Engine, want: &mut Keys, key: &[u8], value: &[u8]) {
    e.kv_put(key, value, 0)
        .unwrap_or_else(|err| panic!("{err}"));
    want.insert(key.to_vec(), value.to_vec());
}

fn delete_key(e: &Engine, want: &mut Keys, key: &[u8]) {
    assert!(e.kv_delete(key), "a key was not there to delete");
    want.remove(key);
}

fn put_docs(e: &Engine, want: &mut Docs, ids: &[String], extra: Option<&str>) {
    e.update(|tx| {
        for id in ids {
            tx.put(ITEMS, id.as_bytes(), &doc(id, extra))?;
        }
        Ok(())
    })
    .unwrap_or_else(|err| panic!("{err}"));
    for id in ids {
        want.insert(id.clone(), extra.unwrap_or_default().to_string());
    }
}

fn delete_doc(e: &Engine, want: &mut Docs, id: &str) {
    e.update(|tx| {
        tx.delete(ITEMS, id.as_bytes());
        Ok(())
    })
    .unwrap_or_else(|err| panic!("{err}"));
    want.remove(id);
}

fn small_keys(e: &Engine) -> Keys {
    let mut want = Keys::new();
    for i in 0..ENTRIES {
        put_key(e, &mut want, &key(i), b"1");
    }
    want
}

fn small_docs(e: &Engine, batch: usize) -> Docs {
    let mut want = Docs::new();
    let ids: Vec<String> = (0..ENTRIES).map(id).collect();
    for chunk in ids.chunks(batch) {
        put_docs(e, &mut want, chunk, None);
    }
    want
}

fn start(e: &Engine, dir: &Path) {
    checkpoint(e);
    let s = e.stats();
    assert!(
        full_segments(dir).len() >= 3,
        "setup: too few closed segments"
    );
    assert!(
        s.log_bytes > 2 * s.live_bytes,
        "setup: log {} live {}",
        s.log_bytes,
        s.live_bytes
    );
}

fn check(label: &str, e: &Engine, keys: &Keys, docs: &Docs) {
    for (k, v) in keys {
        assert_eq!(
            e.kv_get(k)
                .and_then(|(got, _)| got.ok().map(Option::unwrap_or_default)),
            Some(v.clone()),
            "{label}: key {}",
            String::from_utf8_lossy(k)
        );
    }
    assert_eq!(e.kv_keys().len(), keys.len(), "{label}: number of keys");

    let snapshot = e.snapshot(ITEMS);
    for i in 0..ENTRIES {
        let id = id(i);
        let got = snapshot.get(id.as_bytes()).map(|d| {
            let m = d.decode().unwrap_or_else(|err| panic!("{label}: {err}"));
            assert_eq!(
                m.get("id").and_then(Value::as_str),
                Some(id.as_str()),
                "{label}: document {id}"
            );
            m.get("v")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        });
        assert_eq!(got.as_ref(), docs.get(&id), "{label}: document {id}");
    }
}

fn check_across_restarts(e: Arc<Engine>, dir: &Path, keys: &Keys, docs: &Docs) {
    check("after the rounds", &e, keys, docs);
    e.close().unwrap_or_else(|err| panic!("{err}"));
    drop(e);

    let (e, _) = open(dir);
    check("after a close", &e, keys, docs);
    flush(&e);
    e.abandon();
    drop(e);

    let (e, _) = open(dir);
    check("after an abandon", &e, keys, docs);
    e.close().unwrap_or_else(|err| panic!("{err}"));
}

fn assert_left_in_place(
    name: &str,
    e: Arc<Engine>,
    disk: &Disk,
    dir: &Path,
    keys: &Keys,
    docs: &Docs,
) {
    let files = log_files(dir);
    let start = log_size(dir);
    let r = rounds(&e, disk);
    let after = log_files(dir);
    let end = log_size(dir);
    let report = format!(
        "{name}: {} bytes written in {ROUNDS} rounds, {} segments compacted, log {start} -> {end} bytes",
        r.total(),
        r.compacted
    );
    eprintln!("{report}");
    check_across_restarts(e, dir, keys, docs);

    assert_eq!(r.compacted, 0, "{report}");
    assert_eq!(r.total(), 0, "{report}");
    assert_eq!(after, files, "{report}");
}

#[test]
fn upkeep_of_small_keys() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (e, disk) = open(dir.path());
    let keys = small_keys(&e);
    start(&e, dir.path());

    assert_left_in_place("small keys", e, &disk, dir.path(), &keys, &Docs::new());
}

#[test]
fn upkeep_of_small_documents() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (e, disk) = open(dir.path());
    let docs = small_docs(&e, 1);
    start(&e, dir.path());

    assert_left_in_place("small documents", e, &disk, dir.path(), &Keys::new(), &docs);
}

fn assert_settled(name: &str, e: Arc<Engine>, disk: &Disk, dir: &Path, keys: &Keys, docs: &Docs) {
    checkpoint(&e);
    let start = log_size(dir);
    let r = rounds(&e, disk);
    let report = format!(
        "{name}: bytes written per round {:?}, {} segments compacted, log {start} -> {} bytes",
        r.written,
        r.compacted,
        log_size(dir)
    );
    eprintln!("{report}");
    check_across_restarts(e, dir, keys, docs);

    assert_eq!(r.tail(), 0, "{report}");
}

#[test]
fn upkeep_of_batched_documents_after_a_quarter_is_deleted() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (e, disk) = open(dir.path());
    let mut docs = small_docs(&e, 20);
    start(&e, dir.path());
    for i in (0..ENTRIES).step_by(4) {
        delete_doc(&e, &mut docs, &id(i));
    }

    assert_settled("documents", e, &disk, dir.path(), &Keys::new(), &docs);
}

#[test]
fn upkeep_of_keys_after_a_quarter_is_deleted() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (e, disk) = open(dir.path());
    let mut keys = small_keys(&e);
    start(&e, dir.path());
    for i in (0..ENTRIES).step_by(4) {
        delete_key(&e, &mut keys, &key(i));
    }

    assert_settled("keys", e, &disk, dir.path(), &keys, &Docs::new());
}

struct Phases {
    intact: Rounds,
    reduced: Rounds,
    start: u64,
    end: u64,
}

fn phases(e: &Engine, disk: &Disk, dir: &Path, reduce: impl FnOnce()) -> Phases {
    let start = log_size(dir);
    let intact = rounds(e, disk);
    reduce();
    checkpoint(e);
    let reduced = rounds(e, disk);
    Phases {
        intact,
        reduced,
        start,
        end: log_size(dir),
    }
}

impl Phases {
    fn assert(&self, report: &str) {
        assert_eq!(self.intact.compacted, 0, "{report}");
        assert_eq!(self.intact.total(), 0, "{report}");
        assert!(self.reduced.compacted > 0, "{report}");
        assert!(3 * self.end < 2 * self.start, "{report}");
        assert_eq!(self.reduced.tail(), 0, "{report}");
    }

    fn report(&self, name: &str) -> String {
        let report = format!(
            "{name}: first rounds wrote {} bytes and compacted {}, last rounds wrote {:?} and compacted {}, log {} -> {} bytes",
            self.intact.total(),
            self.intact.compacted,
            self.reduced.written,
            self.reduced.compacted,
            self.start,
            self.end
        );
        eprintln!("{report}");
        report
    }
}

#[test]
fn upkeep_of_keys_after_most_are_deleted() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (e, disk) = open(dir.path());
    let mut keys = small_keys(&e);
    start(&e, dir.path());

    let p = phases(&e, &disk, dir.path(), || {
        for i in (0..ENTRIES).filter(|i| i % 4 != 0) {
            delete_key(&e, &mut keys, &key(i));
        }
    });
    let report = p.report("keys");
    check_across_restarts(e, dir.path(), &keys, &Docs::new());

    p.assert(&report);
}

#[test]
fn upkeep_of_documents_after_most_are_deleted() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (e, disk) = open(dir.path());
    let mut docs = small_docs(&e, 1);
    start(&e, dir.path());

    let p = phases(&e, &disk, dir.path(), || {
        for i in (0..ENTRIES).filter(|i| i % 4 != 0) {
            delete_doc(&e, &mut docs, &id(i));
        }
    });
    let report = p.report("documents");
    check_across_restarts(e, dir.path(), &Keys::new(), &docs);

    p.assert(&report);
}

fn large_among_small(name: &str, value: &[u8]) {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (e, disk) = open(dir.path());
    let large = vec![b'x'; LARGE];
    let mut keys = Keys::new();
    let mut segments = 0;
    let mut larges = 0usize;
    for i in 0..ENTRIES {
        let now = e.stats().segments;
        if now != segments {
            put_key(
                &e,
                &mut keys,
                format!("large:{larges:04}").as_bytes(),
                &large,
            );
            larges += 1;
            segments = e.stats().segments;
        }
        put_key(&e, &mut keys, &key(i), value);
    }
    start(&e, dir.path());
    assert_eq!(
        larges,
        full_segments(dir.path()).len() + 1,
        "setup: one large value per segment"
    );

    let p = phases(&e, &disk, dir.path(), || {
        for i in 0..ENTRIES {
            delete_key(&e, &mut keys, &key(i));
        }
    });
    let report = p.report(name);
    check_across_restarts(e, dir.path(), &keys, &Docs::new());

    p.assert(&report);
}

#[test]
fn upkeep_of_a_large_value_among_small_keys() {
    large_among_small("small values", b"1");
}

#[test]
fn upkeep_of_a_large_value_among_empty_values() {
    large_among_small("empty values", b"");
}

#[test]
fn upkeep_before_the_next_checkpoint() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (e, disk) = open(dir.path());
    let mut keys = small_keys(&e);
    start(&e, dir.path());
    for i in (0..ENTRIES).filter(|i| i % 4 != 0) {
        delete_key(&e, &mut keys, &key(i));
    }
    checkpoint(&e);

    assert!(compact(&e, usize::MAX) > 0, "setup: nothing was compacted");
    flush(&e);
    let counted = e.stats();
    let written = disk.written();
    let again = compact(&e, usize::MAX);
    flush(&e);
    let now = e.stats();

    assert_eq!(again, 0, "the second pass compacted segments");
    assert_eq!(now.compacted_segments, counted.compacted_segments);
    assert_eq!(now.compacted_bytes, counted.compacted_bytes);
    assert_eq!(disk.written(), written, "the second pass wrote");
    check("after the passes", &e, &keys, &Docs::new());
    e.close().unwrap_or_else(|err| panic!("{err}"));
}

fn still_there(dir: &Path, names: &[String]) -> Vec<String> {
    let now = log_files(dir);
    names
        .iter()
        .filter(|n| now.contains_key(*n))
        .cloned()
        .collect()
}

#[derive(Clone, Copy, PartialEq)]
enum Entries {
    Keys,
    Documents,
}

#[derive(Clone, Copy, PartialEq)]
enum Segments {
    Rewritten,
    LeftInPlace,
}

fn left_in_five(entries: Entries, left: usize, expected: Segments) {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (e, disk) = open(dir.path());
    let (mut keys, mut docs) = match entries {
        Entries::Keys => (small_keys(&e), Docs::new()),
        Entries::Documents => (Keys::new(), small_docs(&e, 1)),
    };
    start(&e, dir.path());
    let full = full_segments(dir.path());
    for i in (0..ENTRIES).filter(|i| i % 5 >= left) {
        match entries {
            Entries::Keys => delete_key(&e, &mut keys, &key(i)),
            Entries::Documents => delete_doc(&e, &mut docs, &id(i)),
        }
    }
    checkpoint(&e);

    let r = rounds(&e, &disk);
    let there = still_there(dir.path(), &full);
    let report = format!(
        "{left} {} in five: {} segments compacted, bytes written per round {:?}, left {there:?}",
        if entries == Entries::Keys {
            "keys"
        } else {
            "documents"
        },
        r.compacted,
        r.written
    );
    eprintln!("{report}");
    check_across_restarts(e, dir.path(), &keys, &docs);

    match expected {
        Segments::Rewritten => assert_eq!(there, Vec::<String>::new(), "{report}"),
        Segments::LeftInPlace => assert_eq!(there, full, "{report}"),
    }
    assert_eq!(r.tail(), 0, "{report}");
}

#[test]
fn upkeep_with_two_keys_in_five_left() {
    left_in_five(Entries::Keys, 2, Segments::Rewritten);
}

#[test]
fn upkeep_with_three_keys_in_five_left() {
    left_in_five(Entries::Keys, 3, Segments::LeftInPlace);
}

#[test]
fn upkeep_with_two_documents_in_five_left() {
    left_in_five(Entries::Documents, 2, Segments::Rewritten);
}

#[test]
fn upkeep_with_three_documents_in_five_left() {
    left_in_five(Entries::Documents, 3, Segments::LeftInPlace);
}

#[test]
fn upkeep_with_a_held_point() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (e, disk) = open(dir.path());
    let keys = small_keys(&e);
    start(&e, dir.path());
    let occupied = || log_size(dir.path()) + disk.unlinked_but_open();

    let point = e.point_in_time();
    let start = occupied();
    let sizes: Vec<u64> = (0..ROUNDS)
        .map(|_| {
            compact(&e, 8);
            checkpoint(&e);
            occupied()
        })
        .collect();
    let end = occupied();
    let report = format!(
        "held point: occupied {start} -> {end} bytes, of which {} in the folder and {} removed but open, per round {sizes:?}",
        log_size(dir.path()),
        disk.unlinked_but_open()
    );
    eprintln!("{report}");
    assert_eq!(point.kv.len(), keys.len(), "{report}");
    for item in &point.kv {
        assert_eq!(
            item.value.as_ref().ok().and_then(Option::as_ref),
            keys.get(&item.key),
            "{report}"
        );
    }
    point.release();
    assert_eq!(disk.unlinked_but_open(), 0, "files stayed open: {report}");
    check_across_restarts(e, dir.path(), &keys, &Docs::new());

    assert!(sizes.iter().all(|&n| n <= start), "{report}");
}

fn write_while_held_at_read(nth: usize) {
    let dir = TempDir::new();
    let (e, disk) = open(dir.path());
    let mut keys = Keys::new();
    let mut docs = Docs::new();
    for i in 0..ENTRIES {
        put_key(&e, &mut keys, &key(i), b"1");
        put_docs(&e, &mut docs, &[id(i)], None);
    }
    start(&e, dir.path());
    for i in (0..ENTRIES).filter(|i| i % 4 != 0) {
        delete_key(&e, &mut keys, &key(i));
        delete_doc(&e, &mut docs, &id(i));
    }
    checkpoint(&e);

    let (reached, release) = disk.hold_segment_read(nth);
    let pass = {
        let e = e.clone();
        thread::spawn(move || e.compact(usize::MAX).map_err(|err| err.to_string()))
    };
    reached
        .recv_timeout(GUARD)
        .unwrap_or_else(|err| panic!("read {nth} never came: {err}"));
    for i in (0..ENTRIES).step_by(4) {
        if i % 8 == 0 {
            delete_key(&e, &mut keys, &key(i));
            delete_doc(&e, &mut docs, &id(i));
        } else {
            put_key(&e, &mut keys, &key(i), b"rewritten");
            put_docs(&e, &mut docs, &[id(i)], Some("rewritten"));
        }
    }
    release.send(()).unwrap_or_else(|err| panic!("{err}"));
    let done = pass.join().unwrap_or_else(|_| panic!("the pass panicked"));
    assert!(done.is_ok(), "read {nth}: the pass failed: {done:?}");

    check(&format!("read {nth}, after the pass"), &e, &keys, &docs);
    rounds(&e, &disk);
    check_across_restarts(e, dir.path(), &keys, &docs);
}

#[test]
fn writes_during_upkeep() {
    let _serial = crate::serial();
    for nth in 1..=3 {
        write_while_held_at_read(nth);
    }
}

fn delete_three_in_four_keys(e: &Engine, keys: &mut Keys, entries: usize) {
    for i in (0..entries).filter(|i| i % 4 != 0) {
        delete_key(e, keys, &key(i));
    }
}

#[test]
fn upkeep_after_a_partial_pass() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (ahead, clock) = later_clock();
    let held = Arc::new(AtomicBool::new(true));
    let holding = held.clone();
    let (e, disk) = open_with(dir.path(), |o| {
        o.compaction_clock = Some(clock);
        o.compaction_postpone = Some(Arc::new(move |k: &[u8]| {
            holding.load(Ordering::SeqCst) && k == key(0).as_slice()
        }));
    });
    let mut keys = small_keys(&e);
    start(&e, dir.path());
    delete_three_in_four_keys(&e, &mut keys, ENTRIES);
    checkpoint(&e);

    assert!(compact(&e, usize::MAX) > 0, "setup: nothing was compacted");
    checkpoint(&e);
    disk.take_reads();
    compact(&e, usize::MAX);
    assert!(disk.take_reads().contains(&1), "the segment was not read");
    checkpoint(&e);

    held.store(false, Ordering::SeqCst);
    compact(&e, usize::MAX);
    assert!(!disk.take_reads().contains(&1), "read again too early");
    checkpoint(&e);
    assert!(log_files(dir.path()).contains_key("000001.seg"));
    check("before the delay", &e, &keys, &Docs::new());

    ahead.store(600, Ordering::SeqCst);
    compact(&e, usize::MAX);
    assert!(disk.take_reads().contains(&1), "not read after the delay");
    checkpoint(&e);
    assert!(!log_files(dir.path()).contains_key("000001.seg"));
    check_across_restarts(e, dir.path(), &keys, &Docs::new());
}

#[test]
fn upkeep_of_more_segments_than_one_pass() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (ahead, clock) = later_clock();
    let held = Arc::new(AtomicBool::new(true));
    let holding = held.clone();
    let (e, disk) = open_with(dir.path(), |o| {
        o.compaction_clock = Some(clock);
        o.compaction_postpone = Some(Arc::new(move |_: &[u8]| holding.load(Ordering::SeqCst)));
    });
    let mut keys = Keys::new();
    for i in 0..2 * ENTRIES {
        put_key(&e, &mut keys, &key(i), b"1");
    }
    start(&e, dir.path());
    assert!(
        full_segments(dir.path()).len() >= 12,
        "setup: too few segments"
    );
    delete_three_in_four_keys(&e, &mut keys, 2 * ENTRIES);
    checkpoint(&e);
    disk.take_reads();

    assert_eq!(compact(&e, 1), 0);
    assert_eq!(examined_once_each(&disk), (1..=8).collect::<Vec<u32>>());
    assert_eq!(e.stats().compacted_segments, 0);
    assert_eq!(e.stats().compacted_bytes, 0);

    held.store(false, Ordering::SeqCst);
    assert_eq!(compact(&e, 1), 1);
    assert_eq!(examined_once_each(&disk), vec![9]);

    ahead.store(600, Ordering::SeqCst);
    assert_eq!(compact(&e, 1), 1);
    assert_eq!(examined_once_each(&disk), vec![10]);
    check_across_restarts(e, dir.path(), &keys, &Docs::new());
}

#[test]
fn upkeep_of_keys_with_empty_values() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (e, disk) = open(dir.path());
    let mut keys = Keys::new();
    for i in 0..ENTRIES {
        put_key(&e, &mut keys, &key(i), b"");
    }
    flush(&e);
    let full = full_segments(dir.path());
    assert!(full.len() >= 3, "setup: too few closed segments");
    checkpoint(&e);
    put_key(&e, &mut keys, b"other", b"1");
    checkpoint(&e);

    assert_eq!(still_there(dir.path(), &full), Vec::<String>::new());
    disk.take_reads();
    assert_eq!(compact(&e, usize::MAX), 0);
    assert_eq!(disk.take_reads(), Vec::<u32>::new());
    check_across_restarts(e, dir.path(), &keys, &Docs::new());
}

#[test]
fn upkeep_with_a_checkpoint_asked_for() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (e, disk) = open_with(dir.path(), |o| o.dirty_flush_bytes = 1);
    let mut docs = small_docs(&e, 1);
    start(&e, dir.path());
    for i in (0..ENTRIES).filter(|i| i % 4 != 0) {
        delete_doc(&e, &mut docs, &id(i));
    }
    checkpoint(&e);
    disk.take_reads();

    let (reached, release) = disk.hold_segment_read(1);
    let pass = spawn_pass(&e);
    wait_for(&reached);
    put_docs(&e, &mut docs, &[id(1)], None);
    assert!(e.measure_dirty_now() >= 2, "setup: nothing is dirty");
    release.send(()).unwrap_or_else(|err| panic!("{err}"));

    assert_eq!(join_pass(pass), Ok(1));
    assert_eq!(examined_once_each(&disk), vec![1]);
    assert_eq!(compact(&e, usize::MAX), 1);
    assert_eq!(examined_once_each(&disk), vec![2]);
    check_across_restarts(e, dir.path(), &Keys::new(), &docs);
}

#[test]
fn upkeep_with_a_checkpoint_due_by_age() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (e, disk) = open_with(dir.path(), |o| o.checkpoint_every = Duration::from_nanos(1));
    let mut keys = Keys::new();
    for i in 0..2 * ENTRIES {
        put_key(&e, &mut keys, &key(i), b"1");
    }
    start(&e, dir.path());
    delete_three_in_four_keys(&e, &mut keys, 2 * ENTRIES);
    checkpoint(&e);
    put_key(&e, &mut keys, b"written-since", b"1");
    let spacing = e.stats().last_checkpoint_ms * 10.0 / 1000.0;
    thread::sleep(Duration::from_secs_f64(spacing) + Duration::from_millis(10));
    disk.take_reads();
    let checkpoints = e.stats().checkpoints;

    let done = e
        .compact_then_maintain(8)
        .unwrap_or_else(|err| panic!("the compaction failed: {err}"));

    assert_eq!(done, 8);
    assert_eq!(examined_once_each(&disk), (1..=8).collect::<Vec<u32>>());
    assert_eq!(e.stats().checkpoints, checkpoints + 1);
    check_across_restarts(e, dir.path(), &keys, &Docs::new());
}

#[test]
fn upkeep_with_a_reclaim_round_due() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (e, disk) = open_with(dir.path(), |o| {
        o.compaction_postpone = Some(Arc::new(|_: &[u8]| true));
    });
    e.update(|tx| tx.put(b"other", b"1", &doc("1", None)))
        .unwrap_or_else(|err| panic!("{err}"));
    let mut keys = Keys::new();
    for i in 0..2 * ENTRIES {
        put_key(&e, &mut keys, &key(i), b"1");
    }
    start(&e, dir.path());
    delete_three_in_four_keys(&e, &mut keys, 2 * ENTRIES);
    checkpoint(&e);
    e.update(|tx| {
        tx.reset_entity(b"other");
        Ok(())
    })
    .unwrap_or_else(|err| panic!("{err}"));
    flush(&e);
    disk.take_reads();
    let checkpoints = e.stats().checkpoints;

    let done = e
        .compact_then_maintain(8)
        .unwrap_or_else(|err| panic!("the compaction failed: {err}"));

    assert_eq!(done, 0);
    assert_eq!(examined_once_each(&disk), (1..=8).collect::<Vec<u32>>());
    assert_eq!(e.stats().checkpoints, checkpoints + 1);
    check_across_restarts(e, dir.path(), &keys, &Docs::new());
}

#[test]
fn upkeep_of_one_segment_a_pass_while_a_checkpoint_is_due() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (e, disk) = open_with(dir.path(), |o| o.dirty_flush_bytes = 1);
    let mut docs = small_docs(&e, 1);
    start(&e, dir.path());
    for i in (0..ENTRIES).filter(|i| i % 4 != 0) {
        delete_doc(&e, &mut docs, &id(i));
    }
    checkpoint(&e);
    put_docs(&e, &mut docs, &[id(1)], None);
    assert!(e.measure_dirty_now() >= 2, "setup: nothing is dirty");
    disk.take_reads();

    for segment in 1..=3 {
        assert_eq!(compact(&e, usize::MAX), 1);
        assert_eq!(examined_once_each(&disk), vec![segment]);
    }
    check_across_restarts(e, dir.path(), &Keys::new(), &docs);
}

#[test]
fn upkeep_after_an_entity_is_emptied() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (ahead, clock) = later_clock();
    let (e, disk) = open_with(dir.path(), |o| o.compaction_clock = Some(clock));
    let mut docs = small_docs(&e, 1);
    start(&e, dir.path());
    e.update(|tx| {
        tx.reset_entity(ITEMS);
        Ok(())
    })
    .unwrap_or_else(|err| panic!("{err}"));
    docs.clear();
    flush(&e);
    disk.take_reads();
    let written = disk.written();

    assert_eq!(compact(&e, usize::MAX), 0);
    assert!(!disk.take_reads().is_empty(), "setup: nothing was read");
    for _ in 0..5 {
        assert_eq!(compact(&e, usize::MAX), 0);
    }
    ahead.store(600, Ordering::SeqCst);
    assert_eq!(compact(&e, usize::MAX), 0);
    flush(&e);

    assert_eq!(disk.take_reads(), Vec::<u32>::new());
    assert_eq!(disk.written(), written);
    assert_eq!(e.stats().compacted_segments, 0);
    assert_eq!(e.stats().compacted_bytes, 0);
    check_across_restarts(e, dir.path(), &Keys::new(), &docs);
}

#[test]
fn upkeep_closed_during_a_pass() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (e, disk) = open(dir.path());
    let mut keys = small_keys(&e);
    start(&e, dir.path());
    delete_three_in_four_keys(&e, &mut keys, ENTRIES);
    checkpoint(&e);
    disk.take_reads();

    let (reached, release) = disk.hold_after_segment_read(1);
    let pass = spawn_pass(&e);
    wait_for(&reached);
    e.close().unwrap_or_else(|err| panic!("{err}"));
    release.send(()).unwrap_or_else(|err| panic!("{err}"));

    assert_eq!(join_pass(pass), Ok(0));
    assert_eq!(disk.take_reads(), vec![1]);
    assert_eq!(e.examined_segments(), Vec::<u32>::new());
    drop(e);

    let (e, _) = open(dir.path());
    check_across_restarts(e, dir.path(), &keys, &Docs::new());
}

fn segment_removed_during_a_pass(file_closed: bool) {
    let dir = TempDir::new();
    let (e, disk) = open(dir.path());
    let mut keys = small_keys(&e);
    start(&e, dir.path());
    delete_three_in_four_keys(&e, &mut keys, ENTRIES);
    checkpoint(&e);

    let (reached, release) = disk.hold_segment_read(1);
    let pass = spawn_pass(&e);
    wait_for(&reached);
    for i in (0..ENTRIES).step_by(4) {
        delete_key(&e, &mut keys, &key(i));
    }
    put_key(&e, &mut keys, b"first", b"1");
    checkpoint(&e);
    put_key(&e, &mut keys, b"second", b"1");
    checkpoint(&e);
    assert!(
        !log_files(dir.path()).contains_key("000001.seg"),
        "setup: the segment is still there"
    );
    if file_closed {
        e.point_in_time().release();
        assert_eq!(disk.unlinked_but_open(), 0, "setup: the file is open");
    }
    let written = disk.written();
    release.send(()).unwrap_or_else(|err| panic!("{err}"));

    assert_eq!(join_pass(pass), Ok(0), "file closed: {file_closed}");
    flush(&e);
    assert_eq!(disk.written(), written, "file closed: {file_closed}");
    assert_eq!(compact(&e, usize::MAX), 0);
    assert!(
        !e.examined_segments().contains(&1),
        "file closed: {file_closed}"
    );
    check_across_restarts(e, dir.path(), &keys, &Docs::new());
}

#[test]
fn upkeep_of_a_segment_removed_during_a_pass() {
    let _serial = crate::serial();
    segment_removed_during_a_pass(false);
    segment_removed_during_a_pass(true);
}

#[test]
fn upkeep_after_deletes_during_a_pass() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (e, disk) = open(dir.path());
    let mut docs = small_docs(&e, 1);
    start(&e, dir.path());
    disk.take_reads();

    let (reached, release) = disk.hold_segment_read(1);
    let pass = spawn_pass(&e);
    wait_for(&reached);
    for i in (0..66).step_by(3) {
        delete_doc(&e, &mut docs, &id(i));
    }
    checkpoint(&e);
    release.send(()).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(join_pass(pass), Ok(0));
    disk.take_reads();

    assert_eq!(compact(&e, usize::MAX), 0);
    let reads = disk.take_reads();
    assert_eq!(reads.iter().filter(|&&s| s == 1).count(), 1, "{reads:?}");
    assert!(!reads.contains(&2), "{reads:?}");
    assert_eq!(compact(&e, usize::MAX), 0);
    assert!(!disk.take_reads().contains(&1), "read a third time");
    check_across_restarts(e, dir.path(), &Keys::new(), &docs);
}

#[test]
fn upkeep_after_a_failed_read() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (ahead, clock) = later_clock();
    let (e, disk) = open_with(dir.path(), |o| o.compaction_clock = Some(clock));
    let mut keys = small_keys(&e);
    start(&e, dir.path());
    delete_three_in_four_keys(&e, &mut keys, ENTRIES);
    checkpoint(&e);
    let path = dir.path().join(LOG_FOLDER).join("000001.seg");
    let mut bytes = std::fs::read(&path).unwrap_or_else(|err| panic!("{err}"));
    bytes[35] ^= 0xff;
    std::fs::write(&path, bytes).unwrap_or_else(|err| panic!("{err}"));
    disk.take_reads();

    assert!(
        e.compact(usize::MAX).is_err(),
        "the damage was not reported"
    );
    assert!(disk.take_reads().contains(&1));
    assert!(compact(&e, usize::MAX) > 0, "the other segments wait");
    assert!(!disk.take_reads().contains(&1), "read again too early");
    checkpoint(&e);

    ahead.store(600, Ordering::SeqCst);
    assert!(e.compact(usize::MAX).is_err(), "not read after the delay");
    assert!(disk.take_reads().contains(&1));
    e.abandon();
}

#[test]
fn record_lengths_add_up_to_the_segment_files() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (e, _) = open(dir.path());
    for (i, len) in [0, 1, 127, 128, 300]
        .into_iter()
        .cycle()
        .take(100)
        .enumerate()
    {
        let expires_at = if i % 3 == 0 { 4_000_000_000 } else { 0 };
        e.kv_put(&key(i), &vec![b'x'; len], expires_at)
            .unwrap_or_else(|err| panic!("{err}"));
    }
    let mut docs = small_docs(&e, 20);
    delete_doc(&e, &mut docs, &id(0));
    assert!(e.kv_delete(&key(0)), "setup: no key to delete");
    e.close().unwrap_or_else(|err| panic!("{err}"));
    drop(e);

    let j = journal::open(&dir.path().join(LOG_FOLDER), journal::Options::default())
        .unwrap_or_else(|err| panic!("{err}"));
    let segments = j.segments().unwrap_or_else(|err| panic!("{err}"));
    assert!(segments.len() >= 3, "setup: too few segments");
    for seg in segments {
        let mut total = 16;
        j.scan_segment(seg.id, |recs| {
            total += 16;
            for r in recs.iter() {
                total += encoded_len(
                    r.r#gen,
                    r.expires_at,
                    r.entity.len(),
                    r.key.len(),
                    r.value.len(),
                );
            }
            Ok(())
        })
        .unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(total as i64, seg.size, "segment {}", seg.id);
    }
    j.abandon();
}

#[test]
fn upkeep_while_checkpoints_are_asked_for() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (e, _) = open(dir.path());
    let mut docs = small_docs(&e, 20);
    start(&e, dir.path());

    let stop = Arc::new(AtomicBool::new(false));
    let saver = {
        let e = e.clone();
        let stop = stop.clone();
        thread::spawn(move || {
            let mut longest = Duration::ZERO;
            loop {
                let asked = Instant::now();
                e.checkpoint().unwrap_or_else(|err| panic!("{err}"));
                longest = longest.max(asked.elapsed());
                if stop.load(Ordering::SeqCst) {
                    return longest;
                }
            }
        })
    };

    for wave in 0..ROUNDS {
        let ids: Vec<String> = (0..ENTRIES).filter(|i| i % 4 != wave % 4).map(id).collect();
        for chunk in ids.chunks(20) {
            put_docs(&e, &mut docs, chunk, Some(&format!("wave-{wave}")));
        }
        checkpoint(&e);
        compact(&e, usize::MAX);
    }
    stop.store(true, Ordering::SeqCst);
    let longest = saver
        .join()
        .unwrap_or_else(|_| panic!("a checkpoint failed"));

    assert!(longest < GUARD, "a checkpoint waited {longest:?}");
    assert!(e.stats().compacted_segments > 0, "setup: nothing was moved");
    check_across_restarts(e, dir.path(), &Keys::new(), &docs);
}

#[test]
fn upkeep_held_while_a_checkpoint_starts() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (reached_tx, reached) = mpsc::sync_channel::<Vec<u8>>(1);
    let (release, release_rx) = mpsc::sync_channel::<()>(1);
    let gate = Mutex::new(Some((reached_tx, release_rx)));
    let (e, _) = open_with(dir.path(), |o| {
        o.compaction_postpone = Some(Arc::new(move |k: &[u8]| {
            let Some((reached, release)) = lock(&gate).take() else {
                return true;
            };
            let _ = reached.send(k.to_vec());
            let _ = release.recv_timeout(GUARD);
            false
        }));
    });
    let mut docs = small_docs(&e, 20);
    start(&e, dir.path());
    for i in (0..ENTRIES).filter(|i| i % 4 != 0) {
        delete_doc(&e, &mut docs, &id(i));
    }
    checkpoint(&e);
    let mut keys = Keys::new();
    put_key(&e, &mut keys, b"written-since", b"1");
    let checkpoints = e.stats().checkpoints;

    let pass = spawn_pass(&e);
    let held = reached
        .recv_timeout(GUARD)
        .unwrap_or_else(|err| panic!("the held move never came: {err}"));
    let before = e.snapshot(ITEMS).get(&held).map(|d| d.lsn());
    let (asked_tx, asked) = mpsc::sync_channel(1);
    let saver = {
        let e = e.clone();
        thread::spawn(move || {
            let _ = asked_tx.send(());
            e.checkpoint().map_err(|err| err.to_string())
        })
    };
    wait_for(&asked);
    thread::sleep(Duration::from_millis(300));
    release.send(()).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(join_pass(pass), Ok(1));
    assert_eq!(
        saver
            .join()
            .unwrap_or_else(|_| panic!("the checkpoint panicked")),
        Ok(())
    );
    assert_eq!(e.stats().checkpoints, checkpoints + 1);

    let newest = {
        let snap = e.snapshot(ITEMS);
        assert!(
            snap.get(&held).map(|d| d.lsn()) > before,
            "setup: the held document did not move"
        );
        docs.keys()
            .filter_map(|id| snap.get(id.as_bytes()))
            .map(|d| d.lsn())
            .max()
            .unwrap_or(0)
    };
    let manifest =
        std::fs::read(dir.path().join(ariane::MANIFEST_FILE)).unwrap_or_else(|err| panic!("{err}"));
    let saved = ariane::parse_manifest(&manifest)
        .unwrap_or_else(|err| panic!("{err}"))
        .lsn;
    assert!(newest <= saved, "document {newest}, checkpoint {saved}");
    check_across_restarts(e, dir.path(), &keys, &docs);
}

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Barrier, Mutex};
use std::time::Duration;

use elysiandb::ariane::{
    self, Engine, INDEX_BITMAP, INDEX_COMPOSITE, INDEX_FILTER, INDEX_SEARCH, INDEX_SORT,
    IRREGULAR_KEY, IndexSpec, LOG_FOLDER, Options, composite_spec,
};
use elysiandb::durable::{DirEntry, File, Fs, FsError, OpenFlags, OsFs, PAGES_FOLDER};
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::gocompat::time::Duration as GoDuration;
use elysiandb::journal;

use super::tempdir::TempDir;

const GUARD: Duration = Duration::from_secs(60);
const HELD: &str = "held-writer";
const HOLDER: &str = "lock-holder";
const NAMELESS: &[u8] = b"";
const PAUSE: Duration = Duration::from_secs(1);
const LIMIT: Duration = Duration::from_secs(20);

struct Armed {
    thread: String,
    folder: String,
    fail: bool,
    reached: SyncSender<()>,
    release: Receiver<()>,
}

fn doc(pairs: Vec<(&str, Value)>) -> Map {
    let mut m = Map::new();
    for (k, v) in pairs {
        m.insert(k.to_string(), v);
    }
    m
}

fn text(v: impl Into<String>) -> Value {
    Value::String(v.into())
}

#[derive(Clone)]
pub(crate) struct ReadGate {
    inner: Arc<dyn Fs>,
    armed: Arc<Mutex<Vec<Armed>>>,
}

struct Gate {
    reached: Receiver<()>,
    release: SyncSender<()>,
}

impl ReadGate {
    pub(crate) fn new() -> ReadGate {
        ReadGate {
            inner: Arc::new(OsFs),
            armed: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn arm(&self, thread: &str, folder: &str) -> Gate {
        let (reached_tx, reached) = mpsc::sync_channel(1);
        let (release, release_rx) = mpsc::sync_channel(1);
        self.armed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(Armed {
                thread: thread.to_string(),
                folder: folder.to_string(),
                fail: false,
                reached: reached_tx,
                release: release_rx,
            });
        Gate { reached, release }
    }

    pub(crate) fn fail_once(&self, thread: &str, folder: &str) {
        let (reached, _) = mpsc::sync_channel(1);
        let (_, release) = mpsc::sync_channel(1);
        self.armed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(Armed {
                thread: thread.to_string(),
                folder: folder.to_string(),
                fail: true,
                reached,
                release,
            });
    }

    pub(crate) fn disarm(&self) -> usize {
        let mut armed = self.armed.lock().unwrap_or_else(|e| e.into_inner());
        let left = armed.len();
        armed.clear();
        left
    }

    pub(crate) fn consumed(&self, thread: &str) -> bool {
        !self
            .armed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|a| a.thread == thread)
    }

    fn hold(&self, path: &Path) -> Option<FsError> {
        let name = std::thread::current()
            .name()
            .unwrap_or_default()
            .to_string();
        let armed = {
            let mut g = self.armed.lock().unwrap_or_else(|e| e.into_inner());
            let at = g.iter().position(|a| {
                a.thread == name
                    && path
                        .components()
                        .any(|c| c.as_os_str() == a.folder.as_str())
            });
            at.map(|i| g.remove(i))
        };

        let a = armed?;
        if a.fail {
            return Some(FsError::new(
                "read",
                path,
                io::Error::other("injected read failure"),
            ));
        }
        let _ = a.reached.send(());
        let _ = a.release.recv_timeout(GUARD);
        None
    }
}

impl Fs for ReadGate {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        let file = self.inner.open_file(path, flags, mode)?;

        Ok(Arc::new(GatedFile {
            file,
            path: path.to_path_buf(),
            gate: self.clone(),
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

struct GatedFile {
    file: Arc<dyn File>,
    path: PathBuf,
    gate: ReadGate,
}

impl File for GatedFile {
    fn read_at(&self, buf: &mut [u8], off: u64) -> (usize, Option<FsError>) {
        if let Some(err) = self.gate.hold(&self.path) {
            return (0, Some(err));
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

fn gated_options(dir: &Path, gate: &ReadGate, background: bool) -> Options {
    let fs: Arc<dyn Fs> = Arc::new(gate.clone());
    Options {
        folder: dir.to_path_buf(),
        shards: 4,
        durability: journal::Mode::Write,
        cache_bytes: 1,
        page_cache_bytes: 64 << 10,
        background,
        index_workers: 2,
        fs: Some(fs),
        ..Options::default()
    }
}

fn open(opts: &Options) -> Arc<Engine> {
    ariane::open(opts.clone()).unwrap_or_else(|e| panic!("{e}"))
}

fn put(e: &Engine, entity: &[u8], d: &Map) {
    let id = d
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    e.update(|tx| {
        tx.ensure_type(entity);
        tx.put(entity, id.as_bytes(), d)
    })
    .unwrap_or_else(|err| panic!("{err}"));
}

fn delete(e: &Engine, entity: &[u8], id: &str) {
    e.update(|tx| {
        tx.delete(entity, id.as_bytes());
        Ok(())
    })
    .unwrap_or_else(|err| panic!("{err}"));
}

fn tagged(id: &str, v: &str, n: f64) -> Map {
    doc(vec![
        ("id", text(id)),
        ("v", text(v)),
        ("n", Value::Number(n)),
        ("tags", Value::Array(vec![text(v), text("all")])),
        ("text", text(format!("note {v} body"))),
    ])
}

fn specs() -> Vec<IndexSpec> {
    vec![
        IndexSpec::new(INDEX_FILTER, "v"),
        IndexSpec::new(INDEX_SORT, "n"),
        IndexSpec::new(INDEX_BITMAP, "tags"),
        composite_spec(b"v", b"n"),
    ]
}

fn search_spec() -> IndexSpec {
    IndexSpec::new(INDEX_SEARCH, b"".as_slice())
}

fn wait_ready(e: &Engine, entity: &[u8], specs: &[IndexSpec]) {
    let deadline = std::time::Instant::now() + GUARD;
    loop {
        let snap = e.indexed_snapshot(entity);
        if specs.iter().all(|s| snap.index(s).is_some()) {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the indexes of {entity:?} never became ready"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn index_entries(e: &Engine, entity: &[u8], spec: &IndexSpec) -> Vec<(Vec<u8>, u32)> {
    let snap = e.indexed_snapshot(entity);
    let view = snap
        .index(spec)
        .unwrap_or_else(|| panic!("index {:?} is not ready", spec.name()));
    let mut out = Vec::new();
    view.scan_range(None, None, |k, seq| {
        out.push((k.to_vec(), seq));
        true
    });
    out
}

fn assert_indexes_exact(e: &Engine, entity: &[u8], specs: &[IndexSpec], label: &str) {
    wait_ready(e, entity, specs);
    let live: Vec<Vec<(Vec<u8>, u32)>> =
        specs.iter().map(|s| index_entries(e, entity, s)).collect();

    let mut seqs: BTreeSet<u32> = BTreeSet::new();
    e.snapshot(entity).ascend(0, |d| {
        seqs.insert(d.seq());
        true
    });
    for (spec, entries) in specs.iter().zip(&live) {
        for (k, seq) in entries {
            if spec.kind == INDEX_COMPOSITE && k.as_slice() == IRREGULAR_KEY {
                continue;
            }
            assert!(
                seqs.contains(seq),
                "{label}: index {:?} keeps an entry for a missing document (seq {seq})",
                String::from_utf8_lossy(&spec.name())
            );
        }
    }

    let dropped = e.drop_idle_indexes(GoDuration(-GoDuration::MINUTE.0));
    assert!(
        dropped >= specs.len(),
        "{label}: the indexes were not released for the rebuild ({dropped})"
    );
    for spec in specs {
        e.ensure_index(entity, spec);
    }
    wait_ready(e, entity, specs);

    for (spec, before) in specs.iter().zip(&live) {
        let rebuilt = index_entries(e, entity, spec);
        assert!(
            *before == rebuilt,
            "{label}: index {:?} differs from a rebuild ({} vs {} entries)",
            String::from_utf8_lossy(&spec.name()),
            before.len(),
            rebuilt.len()
        );
    }
}

fn spawn_named<T: Send + 'static>(
    name: &str,
    f: impl FnOnce() -> T + Send + 'static,
) -> Receiver<T> {
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name(name.to_string())
        .spawn(move || {
            let _ = tx.send(f());
        })
        .unwrap_or_else(|e| panic!("{e}"));
    rx
}

fn seeded(background: bool) -> (TempDir, ReadGate, Options, Arc<Engine>) {
    let dir = TempDir::new();
    let gate = ReadGate::new();
    let opts = gated_options(dir.path(), &gate, background);
    let e = open(&opts);
    for i in 0..400 {
        put(
            &e,
            b"t",
            &tagged(&format!("d{i:04}"), &format!("v{}", i % 7), i as f64),
        );
    }
    put(&e, b"t", &tagged("x", "one", 1.0));
    for spec in specs() {
        e.ensure_index(b"t", &spec);
    }
    wait_ready(&e, b"t", &specs());
    e.flush_log().unwrap_or_else(|err| panic!("{err}"));
    (dir, gate, opts, e)
}

struct Holder {
    gate: Gate,
    done: Receiver<()>,
}

impl Holder {
    fn release(self) {
        let _ = self.gate.release.send(());
        self.done
            .recv_timeout(GUARD)
            .unwrap_or_else(|_| panic!("the lock holder never finished"));
    }
}

fn hold_entity(e: &Arc<Engine>, gate: &ReadGate, folder: &str, id: &str) -> Holder {
    hold_in(e, gate, folder, b"t", id)
}

fn hold_in(
    e: &Arc<Engine>,
    gate: &ReadGate,
    folder: &str,
    entity: &'static [u8],
    id: &str,
) -> Holder {
    e.flush_log().unwrap_or_else(|err| panic!("{err}"));
    let g = gate.arm(HOLDER, folder);
    let holder = e.clone();
    let id = id.to_string();
    let done = spawn_named(HOLDER, move || delete(&holder, entity, &id));
    g.reached
        .recv_timeout(GUARD)
        .unwrap_or_else(|_| panic!("the lock holder never read the {folder} folder"));
    Holder { gate: g, done }
}

fn wait_consumed(gate: &ReadGate, thread: &str) {
    let deadline = std::time::Instant::now() + GUARD;
    while !gate.consumed(thread) {
        assert!(
            std::time::Instant::now() < deadline,
            "{thread} never reached its read"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn run_held_delete(e: &Arc<Engine>, gate: &ReadGate, folder: &str, other: Map) {
    let holder = hold_entity(e, gate, folder, "d0000");
    let g = gate.arm(HELD, folder);

    let held = e.clone();
    let deleted = spawn_named(HELD, move || delete(&held, b"t", "x"));
    g.reached
        .recv_timeout(GUARD)
        .unwrap_or_else(|_| panic!("the delete never read the {folder} folder while warming"));
    holder.release();

    let writer = e.clone();
    let wrote = spawn_named("free-writer", move || put(&writer, b"t", &other));
    let done = wrote.recv_timeout(GUARD);

    let _ = g.release.send(());
    deleted
        .recv_timeout(GUARD)
        .unwrap_or_else(|_| panic!("the held delete never finished"));
    assert!(
        done.is_ok(),
        "a write on the same entity waited for a cold read of the held delete ({folder})"
    );
}

#[test]
fn a_cold_value_read_is_not_under_the_entity_lock() {
    let (_dir, gate, _opts, e) = seeded(false);

    run_held_delete(&e, &gate, LOG_FOLDER, tagged("x", "two", 2.0));

    assert!(
        e.snapshot(b"t").get(b"x").is_none(),
        "the delete was applied after the concurrent rewrite"
    );
    for (k, _) in index_entries(&e, b"t", &IndexSpec::new(INDEX_FILTER, "v")) {
        assert!(
            !k.windows(3).any(|w| w == b"two") && !k.windows(3).any(|w| w == b"one"),
            "a deleted document left an index entry {:?}",
            String::from_utf8_lossy(&k)
        );
    }
    assert_indexes_exact(&e, b"t", &specs(), "changed between warming and lock");
    let _ = e.close();
}

#[test]
fn a_document_changed_after_warming_uses_the_current_value() {
    let (_dir, gate, _opts, e) = seeded(false);

    let holder = hold_entity(&e, &gate, LOG_FOLDER, "d0000");
    let g = gate.arm(HELD, LOG_FOLDER);
    let held = e.clone();
    let rewritten = spawn_named(HELD, move || {
        put(&held, b"t", &tagged("x", "three", 3.0));
    });
    g.reached
        .recv_timeout(GUARD)
        .unwrap_or_else(|_| panic!("the rewrite never read the old value while warming"));
    holder.release();

    put(&e, b"t", &tagged("x", "two", 2.0));

    let _ = g.release.send(());
    rewritten
        .recv_timeout(GUARD)
        .unwrap_or_else(|_| panic!("the held rewrite never finished"));

    let got = e
        .snapshot(b"t")
        .get(b"x")
        .and_then(|d| d.decode().ok())
        .unwrap_or_default();
    assert_eq!(
        got.get("v").and_then(Value::as_str),
        Some("three"),
        "the last committed write wins"
    );
    let hits: Vec<Vec<u8>> = index_entries(&e, b"t", &IndexSpec::new(INDEX_FILTER, "v"))
        .into_iter()
        .map(|(k, _)| k)
        .filter(|k| k.windows(3).any(|w| w == b"two"))
        .collect();
    assert!(
        hits.is_empty(),
        "the value replaced after warming is still indexed"
    );
    assert_indexes_exact(&e, b"t", &specs(), "rewrite after warming");
    let _ = e.close();
}

#[test]
fn a_cold_page_read_is_not_under_the_entity_lock() {
    let (_dir, gate, opts, e) = seeded(false);
    e.checkpoint().unwrap_or_else(|err| panic!("{err}"));
    e.close().unwrap_or_else(|err| panic!("{err}"));
    drop(e);

    let e = open(&opts);
    wait_ready(&e, b"t", &specs());

    run_held_delete(&e, &gate, PAGES_FOLDER, tagged("fresh", "two", 2.0));

    assert!(e.snapshot(b"t").get(b"x").is_none(), "x is deleted");
    assert!(e.snapshot(b"t").get(b"fresh").is_some(), "fresh is written");
    assert_indexes_exact(&e, b"t", &specs(), "cold pages");
    let _ = e.close();
}

#[test]
fn a_failed_read_while_warming_falls_back_to_the_read_under_the_lock() {
    for folder in [LOG_FOLDER, PAGES_FOLDER] {
        let (_dir, gate, opts, e) = seeded(false);
        let e = if folder == PAGES_FOLDER {
            e.checkpoint().unwrap_or_else(|err| panic!("{err}"));
            e.close().unwrap_or_else(|err| panic!("{err}"));
            drop(e);
            let e = open(&opts);
            wait_ready(&e, b"t", &specs());
            e
        } else {
            e
        };
        let holder = hold_entity(&e, &gate, folder, "d0000");
        gate.fail_once(HELD, folder);
        let held = e.clone();
        let deleted = spawn_named(HELD, move || {
            held.update(|tx| {
                tx.delete(b"t", b"x");
                Ok(())
            })
            .map_err(|err| err.to_string())
        });
        wait_consumed(&gate, HELD);
        holder.release();
        let res = deleted
            .recv_timeout(GUARD)
            .unwrap_or_else(|_| panic!("the delete never finished ({folder})"));

        assert!(res.is_ok(), "the delete failed ({folder}): {res:?}");
        assert!(
            e.snapshot(b"t").get(b"x").is_none(),
            "x is deleted ({folder})"
        );
        assert_indexes_exact(&e, b"t", &specs(), folder);
        let _ = e.close();
    }
}

#[test]
fn a_free_lock_is_taken_without_warming() {
    let (_dir, gate, _opts, e) = seeded(false);

    let holder = hold_entity(&e, &gate, LOG_FOLDER, "d0000");
    let writer = e.clone();
    let wrote = spawn_named("free-writer", move || {
        put(&writer, b"t", &tagged("fresh", "two", 2.0))
    });
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        wrote.try_recv().is_err(),
        "an uncontended delete read its old value outside the entity lock"
    );

    holder.release();
    wrote
        .recv_timeout(GUARD)
        .unwrap_or_else(|_| panic!("the writer never finished"));
    assert!(e.snapshot(b"t").get(b"d0000").is_none(), "d0000 is deleted");
    assert_indexes_exact(&e, b"t", &specs(), "free lock");
    let _ = e.close();
}

fn cache_counts(e: &Engine) -> (i64, i64) {
    let s = e.stats();
    (s.value_cache_hits, s.value_cache_misses)
}

fn counted(e: &Engine, f: impl FnOnce()) -> (i64, i64) {
    let (hits, misses) = cache_counts(e);
    f();
    let (h, m) = cache_counts(e);
    (h - hits, m - misses)
}

#[test]
fn warming_leaves_the_value_cache_counters_as_before() {
    let dir = TempDir::new();
    let gate = ReadGate::new();
    let mut opts = gated_options(dir.path(), &gate, false);
    opts.cache_bytes = 64 << 20;
    let e = open(&opts);
    for id in ["x", "y", "z"] {
        put(&e, b"t", &tagged(id, "old", 1.0));
    }
    put(&e, b"plain", &tagged("p", "old", 1.0));
    for spec in specs() {
        e.ensure_index(b"t", &spec);
    }
    wait_ready(&e, b"t", &specs());

    assert_eq!(
        counted(&e, || delete(&e, b"t", "x")),
        (1, 0),
        "an indexed delete of a cached document looks it up once"
    );
    assert_eq!(
        counted(&e, || put(&e, b"t", &tagged("y", "new", 2.0))),
        (1, 0),
        "an indexed rewrite looks the old value up before it drops it from the cache"
    );
    assert_eq!(
        counted(&e, || put(&e, b"t", &tagged("w", "new", 2.0))),
        (0, 0),
        "a new document looks nothing up"
    );
    assert_eq!(
        counted(&e, || delete(&e, b"plain", "p")),
        (0, 0),
        "a delete without index or watch looks nothing up"
    );
    let _ = e.close();

    let (_dir, gate, _opts, e) = seeded(false);
    assert_eq!(
        counted(&e, || delete(&e, b"t", "d0001")),
        (0, 1),
        "an indexed delete of a cold document misses once"
    );
    assert_eq!(
        counted(&e, || run_held_delete(
            &e,
            &gate,
            LOG_FOLDER,
            tagged("x", "two", 2.0)
        )),
        (0, 3),
        "the lock holder, a rewrite and a delete that falls back each miss once"
    );

    let held = e.clone();
    assert_eq!(
        counted(&e, || {
            let holder = hold_entity(&e, &gate, LOG_FOLDER, "d0002");
            let g = gate.arm(HELD, LOG_FOLDER);
            let deleted = spawn_named(HELD, move || delete(&held, b"t", "d0003"));
            g.reached
                .recv_timeout(GUARD)
                .unwrap_or_else(|_| panic!("the delete never warmed"));
            let _ = g.release.send(());
            holder.release();
            deleted
                .recv_timeout(GUARD)
                .unwrap_or_else(|_| panic!("the warmed delete never finished"));
        }),
        (0, 2),
        "the lock holder and a warmed delete each miss once"
    );
    let _ = e.close();
}

struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }
}

fn concurrent_writes(background: bool) {
    const THREADS: usize = 8;
    const ROUNDS: usize = 150;
    const IDS: u64 = 12;

    let (_dir, _gate, _opts, e) = seeded(background);
    e.ensure_index(b"t", &search_spec());
    let all = {
        let mut s = specs();
        s.push(search_spec());
        s
    };
    wait_ready(&e, b"t", &all);

    let stamp = Arc::new(AtomicU64::new(0));
    let written: Arc<Mutex<BTreeMap<String, BTreeSet<String>>>> =
        Arc::new(Mutex::new(BTreeMap::new()));
    let barrier = Arc::new(Barrier::new(THREADS));
    let mut done = Vec::new();
    for t in 0..THREADS {
        let e = e.clone();
        let stamp = stamp.clone();
        let written = written.clone();
        let barrier = barrier.clone();
        done.push(spawn_named(&format!("writer-{t}"), move || {
            let mut r = Lcg(t as u64 + 1);
            barrier.wait();
            for _ in 0..ROUNDS {
                let id = format!("c{}", r.next() % IDS);
                if r.next().is_multiple_of(4) {
                    delete(&e, b"t", &id);
                    continue;
                }
                let v = format!("s{}", stamp.fetch_add(1, Ordering::SeqCst));
                written
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .entry(id.clone())
                    .or_default()
                    .insert(v.clone());
                put(&e, b"t", &tagged(&id, &v, (r.next() % 50) as f64));
            }
        }));
    }
    for rx in done {
        rx.recv_timeout(GUARD * 4)
            .unwrap_or_else(|_| panic!("a writer never finished"));
    }

    let counters: Vec<Arc<AtomicU64>> = (0..IDS).map(|_| Arc::new(AtomicU64::new(0))).collect();
    let barrier = Arc::new(Barrier::new(THREADS));
    let mut done = Vec::new();
    for t in 0..THREADS {
        let e = e.clone();
        let counters = counters.clone();
        let barrier = barrier.clone();
        done.push(spawn_named(&format!("counter-{t}"), move || {
            let mut r = Lcg(100 + t as u64);
            barrier.wait();
            for _ in 0..ROUNDS {
                let i = r.next() % IDS;
                let id = format!("k{i}");
                e.update(|tx| {
                    let n = tx
                        .read(b"t", id.as_bytes())
                        .and_then(|d| d.get("n").and_then(Value::as_f64))
                        .unwrap_or(0.0);
                    tx.put(
                        b"t",
                        id.as_bytes(),
                        &tagged(&id, &format!("k{}", n as u64 + 1), n + 1.0),
                    )
                })
                .unwrap_or_else(|err| panic!("{err}"));
                counters[i as usize].fetch_add(1, Ordering::SeqCst);
            }
        }));
    }
    for rx in done {
        rx.recv_timeout(GUARD * 4)
            .unwrap_or_else(|_| panic!("a counter never finished"));
    }

    let snap = e.snapshot(b"t");
    let written = written.lock().unwrap_or_else(|e| e.into_inner()).clone();
    for i in 0..IDS {
        let id = format!("c{i}");
        if let Some(d) = snap.get(id.as_bytes()) {
            let m = d.decode().unwrap_or_default();
            let v = m.get("v").and_then(Value::as_str).unwrap_or_default();
            assert!(
                written.get(&id).is_some_and(|s| s.contains(v)),
                "{id} holds a value nobody wrote: {v}"
            );
        }

        let id = format!("k{i}");
        let want = counters[i as usize].load(Ordering::SeqCst);
        let got = snap
            .get(id.as_bytes())
            .and_then(|d| d.decode().ok())
            .and_then(|m| m.get("n").and_then(Value::as_f64))
            .unwrap_or(0.0) as u64;
        assert_eq!(got, want, "{id} lost increments");
    }

    let searched = e
        .search_candidates(b"t", b"*body*")
        .unwrap_or_else(|| panic!("the search index is not ready"));
    snap.ascend(0, |d| {
        assert!(
            searched.has(d.seq()),
            "the search index misses {:?}",
            String::from_utf8_lossy(&d.id())
        );
        true
    });

    assert_indexes_exact(
        &e,
        b"t",
        &specs(),
        if background {
            "concurrent writes, background"
        } else {
            "concurrent writes, inline"
        },
    );
    let _ = e.close();
}

#[test]
fn concurrent_writes_and_deletes_keep_documents_and_indexes_exact() {
    concurrent_writes(false);
}

#[test]
fn concurrent_writes_and_deletes_keep_indexes_exact_in_background() {
    concurrent_writes(true);
}

fn put_case(e: &Engine, entity: &[u8], id: &str) {
    e.update(|tx| tx.put(entity, id.as_bytes(), &tagged(id, "two", 2.0)))
        .unwrap_or_else(|err| panic!("{err}"));
}

fn seeded_cases() -> (TempDir, ReadGate, Arc<Engine>) {
    let (dir, gate, _opts, e) = seeded(false);
    for id in ["a", "b", "c", "shared"] {
        put_case(&e, NAMELESS, id);
    }
    for spec in specs() {
        e.ensure_index(NAMELESS, &spec);
    }
    wait_ready(&e, NAMELESS, &specs());
    e.flush_log().unwrap_or_else(|err| panic!("{err}"));
    (dir, gate, e)
}

type HeldWrite = (&'static str, &'static str, fn(&Engine));

#[test]
fn test_nameless_collection_case_1() {
    let (_dir, gate, e) = seeded_cases();
    let writes: [HeldWrite; 3] = [
        ("put", "a", |e| put_case(e, NAMELESS, "shared")),
        ("delete", "b", |e| delete(e, NAMELESS, "shared")),
        ("reset", "c", |e| {
            e.update(|tx| {
                tx.reset_entity(NAMELESS);
                Ok(())
            })
            .unwrap_or_else(|err| panic!("{err}"));
        }),
    ];

    for (label, held_id, write) in writes {
        let holder = hold_in(&e, &gate, LOG_FOLDER, NAMELESS, held_id);
        let before = e.log_since_checkpoint();
        let writer = e.clone();
        let wrote = spawn_named("case-writer", move || write(&writer));
        std::thread::sleep(PAUSE);
        let logged = e.log_since_checkpoint() - before;

        holder.release();
        wrote
            .recv_timeout(GUARD)
            .unwrap_or_else(|_| panic!("case 1 {label}: timeout"));
        assert_eq!(logged, 0, "case 1 {label}");
    }
    let _ = e.close();
}

#[test]
fn test_nameless_collection_case_2() {
    let (_dir, _gate, _opts, e) = seeded(false);

    e.update(|tx| {
        tx.clear_all();
        Ok(())
    })
    .unwrap_or_else(|err| panic!("{err}"));

    assert!(!e.snapshot_all().contains_key(NAMELESS), "case 2");
    let _ = e.close();
}

#[test]
fn test_nameless_collection_case_3() {
    let (_dir, gate, e) = seeded_cases();
    let holder = hold_in(&e, &gate, LOG_FOLDER, NAMELESS, "a");

    let writers: Vec<Receiver<()>> = ["first", "second"]
        .into_iter()
        .map(|field| {
            let (read_tx, read) = mpsc::channel();
            let writer = e.clone();
            let done = spawn_named(field, move || {
                writer
                    .update(|tx| {
                        let Some(mut current) = tx.read(NAMELESS, b"shared") else {
                            panic!("case 3: setup");
                        };
                        let _ = read_tx.send(());
                        current.insert(field.to_string(), text("set"));
                        tx.put(NAMELESS, b"shared", &current)
                    })
                    .unwrap_or_else(|err| panic!("{err}"));
            });
            read.recv_timeout(GUARD)
                .unwrap_or_else(|_| panic!("case 3 {field}: timeout"));
            done
        })
        .collect();
    std::thread::sleep(PAUSE);

    holder.release();
    for done in writers {
        done.recv_timeout(GUARD)
            .unwrap_or_else(|_| panic!("case 3: timeout"));
    }

    let got = e
        .snapshot(NAMELESS)
        .get(b"shared")
        .and_then(|d| d.decode().ok())
        .unwrap_or_default();
    for field in ["first", "second"] {
        assert_eq!(
            got.get(field).and_then(Value::as_str),
            Some("set"),
            "case 3 {field}"
        );
    }
    let _ = e.close();
}

#[test]
fn test_nameless_collection_case_4() {
    let (_dir, gate, e) = seeded_cases();
    let holder = hold_entity(&e, &gate, LOG_FOLDER, "d0000");

    let reader = e.clone();
    let first_done = spawn_named("case-reader", move || reader.point_in_time().release());
    std::thread::sleep(PAUSE);

    let writer = e.clone();
    let second_done = spawn_named("case-writer", move || {
        put(&writer, NAMELESS, &tagged("new", "two", 2.0))
    });
    std::thread::sleep(PAUSE);

    holder.release();
    assert!(first_done.recv_timeout(LIMIT).is_ok(), "case 4 a");
    assert!(second_done.recv_timeout(LIMIT).is_ok(), "case 4 b");
    let _ = e.close();
}

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak, mpsc};

use elysiandb::ariane::{
    self, Engine, INDEX_BITMAP, INDEX_COMPOSITE, INDEX_SORT, IRREGULAR_KEY, IndexSpec, Options,
    composite_spec,
};
use elysiandb::durable::{DirEntry, File, Fs, FsError, OpenFlags, OsFs, PAGES_FOLDER};
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::journal;
use elysiandb::memory::{self, Level};

use crate::tempdir::TempDir;

const CLEANER: &str = "page-cleaner";
const INDEXER: &str = "backlog";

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

fn put_all(e: &Engine, n: usize, v: &str) {
    for start in (0..n).step_by(50) {
        e.update(|tx| {
            tx.ensure_type(b"a");
            for i in start..(start + 50).min(n) {
                let key = id(i);
                tx.put(b"a", key.as_bytes(), &doc(&key, &format!("{v}-{i}")))?;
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

fn check_all(label: &str, e: &Engine, want: &BTreeMap<usize, Option<String>>) {
    for (i, v) in want {
        assert_eq!(
            value(e, *i).as_deref(),
            v.as_deref(),
            "{label}: document {} is wrong",
            id(*i)
        );
    }
}

fn options(dir: &Path, fs: Arc<dyn Fs>, segment: i64) -> Options {
    Options {
        folder: dir.to_path_buf(),
        shards: 4,
        durability: journal::Mode::Write,
        page_segment_size: segment,
        page_cache_bytes: 8 << 10,
        cache_bytes: 1,
        fs: Some(fs),
        ..Options::default()
    }
}

const BUILD_SEGMENT: i64 = 256 << 20;

fn building(opts: &Options) -> Options {
    Options {
        page_segment_size: BUILD_SEGMENT,
        ..opts.clone()
    }
}

fn open(opts: &Options, fs: &LoadFs) -> Arc<Engine> {
    let e = ariane::open(opts.clone()).unwrap_or_else(|err| panic!("{err}"));
    *fs.engine.lock().unwrap_or_else(|p| p.into_inner()) = Arc::downgrade(&e);
    e
}

thread_local! {
    static CHURNING: Cell<bool> = const { Cell::new(false) };
}

type Hook = Box<dyn FnOnce(&Arc<Engine>) + Send>;

#[derive(Clone, Default)]
struct LoadFs {
    engine: Arc<Mutex<Weak<Engine>>>,
    loads: Arc<AtomicUsize>,
    locked: Arc<AtomicUsize>,
    churn: Arc<AtomicUsize>,
    hook: Arc<Mutex<Option<(i64, Hook)>>>,
    gate: Arc<Mutex<Option<Gate>>>,
}

type Gate = (mpsc::SyncSender<()>, mpsc::Receiver<()>);

impl LoadFs {
    fn hold(&self) {
        if std::thread::current().name() != Some(INDEXER) {
            return;
        }
        let gate = self.gate.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some((held, release)) = gate {
            let _ = held.send(());
            let _ = release.recv_timeout(std::time::Duration::from_secs(60));
        }
    }

    fn note(&self) {
        if std::thread::current().name() != Some(CLEANER) || CHURNING.with(Cell::get) {
            return;
        }
        self.loads.fetch_add(1, Ordering::SeqCst);
        let Some(e) = self
            .engine
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .upgrade()
        else {
            return;
        };
        if e.entity_lock_held(b"a") || e.entity_lock_held(b"b") {
            self.locked.fetch_add(1, Ordering::SeqCst);
            return;
        }
        let hook = {
            let mut g = self.hook.lock().unwrap_or_else(|p| p.into_inner());
            match g.take() {
                Some((after, h)) if e.relocation_counters().1 >= after => Some(h),
                other => {
                    *g = other;
                    None
                }
            }
        };
        if let Some(h) = hook {
            CHURNING.with(|c| c.set(true));
            h(&e);
            CHURNING.with(|c| c.set(false));
        }
        let churn = self.churn.load(Ordering::SeqCst);
        if churn == 0 {
            return;
        }
        CHURNING.with(|c| c.set(true));
        for k in 0..4 {
            let i = (self.loads.load(Ordering::SeqCst) * 31 + k * 977) % churn;
            let _ = e.snapshot(b"a").get(id(i).as_bytes());
        }
        CHURNING.with(|c| c.set(false));
    }
}

impl Fs for LoadFs {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        let file = OsFs.open_file(path, flags, mode)?;
        Ok(Arc::new(LoadFile {
            file,
            path: path.to_path_buf(),
            fs: self.clone(),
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

struct LoadFile {
    file: Arc<dyn File>,
    path: PathBuf,
    fs: LoadFs,
}

impl File for LoadFile {
    fn read_at(&self, buf: &mut [u8], off: u64) -> (usize, Option<FsError>) {
        if self.path.extension().is_some_and(|x| x == "pgs") {
            self.fs.hold();
            self.fs.note();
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

fn cold_entity(
    tmp: &TempDir,
    fs: &LoadFs,
    docs: usize,
    segment: i64,
    quiet: usize,
) -> (Options, BTreeMap<usize, Option<String>>) {
    let opts = options(tmp.path(), Arc::new(fs.clone()), segment);
    let build = building(&opts);
    let e = open(&build, fs);
    for start in (0..quiet).step_by(50) {
        e.update(|tx| {
            tx.ensure_type(b"b");
            for i in start..(start + 50).min(quiet) {
                let key = id(i);
                tx.put(b"b", key.as_bytes(), &doc(&key, &format!("b-{i}")))?;
            }
            Ok(())
        })
        .unwrap_or_else(|err| panic!("{err}"));
    }
    if quiet > 0 {
        e.close().unwrap_or_else(|err| panic!("{err}"));
    }
    let e = if quiet > 0 { open(&build, fs) } else { e };
    e.ensure_index(b"a", &IndexSpec::new(INDEX_SORT, "v"));
    let mut want = BTreeMap::new();
    for round in 0..4 {
        let v = format!("r{round}");
        put_all(&e, docs, &v);
        e.checkpoint().unwrap_or_else(|err| panic!("{err}"));
        for i in 0..docs {
            want.insert(i, Some(format!("{v}-{i}")));
        }
    }
    e.close().unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(
        page_segments(tmp.path()).len(),
        1 + usize::from(quiet > 0),
        "the preparation did not fit in one page segment"
    );

    let e = open(&opts, fs);
    for i in (0..docs).step_by(3) {
        let v = format!("last-{i}");
        let key = id(i);
        e.update(|tx| tx.put(b"a", key.as_bytes(), &doc(&key, &v)))
            .unwrap_or_else(|err| panic!("{err}"));
        want.insert(i, Some(v));
    }
    e.close().unwrap_or_else(|err| panic!("{err}"));
    (opts, want)
}

fn page_segments(dir: &Path) -> BTreeSet<String> {
    std::fs::read_dir(dir.join(PAGES_FOLDER))
        .unwrap_or_else(|err| panic!("{err}"))
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".pgs"))
        .collect()
}

fn clean(e: &Arc<Engine>) -> usize {
    let e = e.clone();
    std::thread::Builder::new()
        .name(CLEANER.to_string())
        .spawn(move || e.compact_pages().unwrap_or_else(|err| panic!("{err}")))
        .unwrap_or_else(|err| panic!("{err}"))
        .join()
        .unwrap_or_else(|p| std::panic::resume_unwind(p))
}

#[test]
fn relocation_loads_no_page_under_the_entity_lock() {
    let _g = crate::serial();
    let tmp = TempDir::new();
    let fs = LoadFs::default();
    let (opts, want) = cold_entity(&tmp, &fs, 600, 32 << 10, 0);

    let e = open(&opts, &fs);
    let before = e.page_stats().loads;
    let segments = page_segments(tmp.path());
    clean(&e);

    assert!(
        segments
            .difference(&page_segments(tmp.path()))
            .next()
            .is_some(),
        "no page segment was cleaned"
    );
    assert!(
        e.page_stats().loads > before && fs.loads.load(Ordering::SeqCst) > 0,
        "the cleaning read no page from the disk"
    );
    assert_eq!(
        fs.locked.load(Ordering::SeqCst),
        0,
        "pages were loaded from the disk under the entity lock"
    );
    check_all("after cleaning", &e, &want);
    e.close().unwrap_or_else(|err| panic!("{err}"));

    let e = open(&opts, &fs);
    check_all("after a restart", &e, &want);
    e.close().unwrap_or_else(|err| panic!("{err}"));
}

#[test]
fn writes_and_deletes_during_relocation_keep_every_document() {
    let _g = crate::serial();
    let tmp = TempDir::new();
    let fs = LoadFs::default();
    let (opts, mut want) = cold_entity(&tmp, &fs, 600, 32 << 10, 0);

    let e = open(&opts, &fs);
    let before = page_segments(tmp.path());
    let writer = {
        let e = e.clone();
        std::thread::spawn(move || {
            let mut done = BTreeMap::new();
            for round in 0..6 {
                for i in (round..600).step_by(7) {
                    let key = id(i);
                    if (i + round) % 2 == 0 {
                        e.update(|tx| {
                            tx.delete(b"a", key.as_bytes());
                            Ok(())
                        })
                        .unwrap_or_else(|err| panic!("{err}"));
                        done.insert(i, None);
                    } else {
                        let v = format!("w{round}-{i}");
                        e.update(|tx| tx.put(b"a", key.as_bytes(), &doc(&key, &v)))
                            .unwrap_or_else(|err| panic!("{err}"));
                        done.insert(i, Some(v));
                    }
                }
            }
            done
        })
    };
    clean(&e);
    let done = writer
        .join()
        .unwrap_or_else(|p| std::panic::resume_unwind(p));
    want.extend(done);

    assert!(
        before
            .difference(&page_segments(tmp.path()))
            .next()
            .is_some(),
        "no page segment was cleaned"
    );
    check_all("after cleaning", &e, &want);
    e.checkpoint().unwrap_or_else(|err| panic!("{err}"));
    clean(&e);
    check_all("after a second cleaning", &e, &want);
    e.close().unwrap_or_else(|err| panic!("{err}"));

    let e = open(&opts, &fs);
    check_all("after a restart", &e, &want);
    e.close().unwrap_or_else(|err| panic!("{err}"));
}

#[test]
fn relocation_over_several_batches_loads_no_page_under_the_entity_lock() {
    let _g = crate::serial();
    let tmp = TempDir::new();
    let fs = LoadFs::default();
    let (opts, want) = cold_entity(&tmp, &fs, 12_000, 1 << 20, 0);

    let e = open(&opts, &fs);
    let before = page_segments(tmp.path());
    let (builds, batches) = e.relocation_counters();
    clean(&e);
    let (builds, batches) = {
        let (b, n) = e.relocation_counters();
        (b - builds, n - batches)
    };
    assert!(
        builds >= 1 && batches > builds,
        "the internal pages were pinned {builds} times for {batches} batches"
    );

    assert!(
        before
            .difference(&page_segments(tmp.path()))
            .next()
            .is_some(),
        "no page segment was cleaned"
    );
    assert_eq!(
        fs.locked.load(Ordering::SeqCst),
        0,
        "pages were loaded from the disk under the entity lock"
    );
    check_all("after cleaning", &e, &want);
    e.close().unwrap_or_else(|err| panic!("{err}"));

    let e = open(&opts, &fs);
    check_all("after a restart", &e, &want);
    e.close().unwrap_or_else(|err| panic!("{err}"));
}

struct Pressure {
    before: Level,
}

impl Pressure {
    fn high() -> Pressure {
        let before = memory::current();
        memory::set_level(Level::High);
        Pressure { before }
    }
}

impl Drop for Pressure {
    fn drop(&mut self) {
        memory::set_level(self.before);
    }
}

#[test]
fn under_memory_pressure_only_the_batch_pages_are_pinned() {
    let _g = crate::serial();
    let tmp = TempDir::new();
    let fs = LoadFs::default();
    let (opts, want) = cold_entity(&tmp, &fs, 12_000, 1 << 20, 0);

    let e = open(&opts, &fs);
    let before = page_segments(tmp.path());
    let (builds, batches) = e.relocation_counters();
    {
        let _p = Pressure::high();
        clean(&e);
    }
    let (b, n) = e.relocation_counters();
    assert_eq!(
        b, builds,
        "the internal pages were pinned under memory pressure"
    );
    assert!(n > batches, "no batch ran");

    assert!(
        before
            .difference(&page_segments(tmp.path()))
            .next()
            .is_some(),
        "no page segment was cleaned"
    );
    check_all("after cleaning", &e, &want);
    e.close().unwrap_or_else(|err| panic!("{err}"));

    let e = open(&opts, &fs);
    check_all("after a restart", &e, &want);
    e.close().unwrap_or_else(|err| panic!("{err}"));
}

fn value_b(e: &Engine, i: usize) -> Option<String> {
    let d = e.snapshot(b"b").get(id(i).as_bytes())?;
    let m = d.decode().unwrap_or_else(|err| panic!("{err}"));
    m.get("v").and_then(Value::as_str).map(str::to_string)
}

fn check_b(label: &str, e: &Engine, n: usize) {
    for i in 0..n {
        assert_eq!(
            value_b(e, i).as_deref(),
            Some(format!("b-{i}").as_str()),
            "{label}: document {} of b is wrong",
            id(i)
        );
    }
}

#[test]
fn an_entity_without_victims_reads_nothing_under_the_entity_lock() {
    let _g = crate::serial();
    let tmp = TempDir::new();
    let fs = LoadFs::default();
    let (opts, want) = cold_entity(&tmp, &fs, 12_000, 1 << 20, 12_000);
    let quiet = 12_000;

    let e = open(&opts, &fs);
    let before = page_segments(tmp.path());
    assert_eq!(value_b(&e, 0).as_deref(), Some("b-0"));
    fs.churn.store(12_000, Ordering::SeqCst);
    clean(&e);
    fs.churn.store(0, Ordering::SeqCst);

    assert!(
        before
            .difference(&page_segments(tmp.path()))
            .next()
            .is_some(),
        "no page segment was cleaned"
    );
    assert_eq!(
        fs.locked.load(Ordering::SeqCst),
        0,
        "pages were loaded from the disk under an entity lock"
    );
    check_all("after cleaning", &e, &want);
    check_b("after cleaning", &e, quiet);
    e.close().unwrap_or_else(|err| panic!("{err}"));

    let e = open(&opts, &fs);
    check_all("after a restart", &e, &want);
    check_b("after a restart", &e, quiet);
    e.close().unwrap_or_else(|err| panic!("{err}"));
}

fn rich(id: &str, i: usize, round: usize) -> Map {
    let mut m = doc(id, &format!("g{}", (i + round) % 9));
    if i.is_multiple_of(6) {
        m.insert("v".to_string(), Value::Number(((i + round) % 9) as f64));
    }
    if !i.is_multiple_of(4) {
        m.insert(
            "n".to_string(),
            Value::Number(((i * 31 + round) % 1000) as f64),
        );
    }
    m.insert(
        "tags".to_string(),
        Value::Array(vec![
            Value::String(format!("t{}", i % 5)),
            Value::String(format!("r{round}")),
        ]),
    );
    m
}

fn rich_specs() -> Vec<IndexSpec> {
    vec![
        IndexSpec::new(INDEX_SORT, "v"),
        IndexSpec::new(INDEX_BITMAP, "tags"),
        composite_spec(b"v", b"n"),
    ]
}

fn all_entries(e: &Engine, specs: &[IndexSpec]) -> Vec<Vec<(Vec<u8>, u32)>> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let snap = e.indexed_snapshot(b"a");
        if specs.iter().all(|s| snap.index(s).is_some()) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the indexes never became ready"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let snap = e.indexed_snapshot(b"a");
    specs
        .iter()
        .map(|s| {
            let view = snap
                .index(s)
                .unwrap_or_else(|| panic!("index {:?} is not ready", s.name()));
            let mut out = Vec::new();
            view.scan_range(None, None, |k, seq| {
                out.push((k.to_vec(), seq));
                true
            });
            out
        })
        .collect()
}

#[test]
fn every_index_kind_stays_exact_through_a_relocation() {
    let _g = crate::serial();
    let tmp = TempDir::new();
    let fs = LoadFs::default();
    let opts = Options {
        index_workers: 2,
        ..options(tmp.path(), Arc::new(fs.clone()), 256 << 10)
    };
    let specs = rich_specs();
    let docs = 3_000;

    let e = open(&building(&opts), &fs);
    for round in 0..4 {
        for start in (0..docs).step_by(50) {
            e.update(|tx| {
                tx.ensure_type(b"a");
                for i in start..(start + 50).min(docs) {
                    let key = id(i);
                    tx.put(b"a", key.as_bytes(), &rich(&key, i, round))?;
                }
                Ok(())
            })
            .unwrap_or_else(|err| panic!("{err}"));
        }
        if round == 0 {
            for spec in &specs {
                e.ensure_index(b"a", spec);
            }
            all_entries(&e, &specs);
        }
        e.checkpoint().unwrap_or_else(|err| panic!("{err}"));
    }
    e.close().unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(
        page_segments(tmp.path()).len(),
        1,
        "the preparation did not fit in one page segment"
    );

    let e = open(&opts, &fs);
    for i in (0..docs).step_by(3) {
        let key = id(i);
        e.update(|tx| tx.put(b"a", key.as_bytes(), &rich(&key, i, 9)))
            .unwrap_or_else(|err| panic!("{err}"));
    }
    e.close().unwrap_or_else(|err| panic!("{err}"));

    let e = open(&opts, &fs);
    let want = all_entries(&e, &specs);
    let composite = specs
        .iter()
        .position(|s| s.kind == INDEX_COMPOSITE)
        .unwrap_or_else(|| panic!("no composite index"));
    assert!(
        want[composite]
            .iter()
            .any(|(k, _)| k.as_slice() == IRREGULAR_KEY),
        "the composite index has no irregular entry"
    );
    let before = page_segments(tmp.path());
    let (_, batches) = e.relocation_counters();
    clean(&e);
    let (_, after) = e.relocation_counters();
    assert!(after > batches, "no batch ran");
    assert!(
        before
            .difference(&page_segments(tmp.path()))
            .next()
            .is_some(),
        "no page segment was cleaned"
    );
    assert_eq!(
        fs.locked.load(Ordering::SeqCst),
        0,
        "pages were loaded from the disk under the entity lock"
    );
    assert!(
        all_entries(&e, &specs) == want,
        "an index changed during the relocation"
    );
    e.close().unwrap_or_else(|err| panic!("{err}"));

    let e = open(&opts, &fs);
    assert!(
        all_entries(&e, &specs) == want,
        "an index changed after a restart"
    );
    e.close().unwrap_or_else(|err| panic!("{err}"));
}

#[test]
fn a_batch_whose_pages_were_rewritten_does_not_end_the_relocation() {
    let _g = crate::serial();
    let tmp = TempDir::new();
    let fs = LoadFs::default();
    let docs = 30_000;
    let (opts, _) = cold_entity(&tmp, &fs, docs, 1 << 20, 0);

    let e = open(&opts, &fs);
    let (_, start) = e.relocation_counters();
    let hook: Hook = Box::new(move |e: &Arc<Engine>| {
        let e = e.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for start in (0..docs).step_by(500) {
                e.update(|tx| {
                    for i in start..(start + 500).min(docs) {
                        tx.delete(b"a", id(i).as_bytes());
                    }
                    Ok(())
                })
                .unwrap_or_else(|err| panic!("{err}"));
            }
            let _ = tx.send(());
        });
        rx.recv_timeout(std::time::Duration::from_secs(60))
            .unwrap_or_else(|_| panic!("the deletes never ended"));
    });
    *fs.hook.lock().unwrap_or_else(|p| p.into_inner()) = Some((start + 1, hook));
    clean(&e);
    assert!(
        fs.hook.lock().unwrap_or_else(|p| p.into_inner()).is_none(),
        "the documents were not deleted during the relocation"
    );
    let (_, end) = e.relocation_counters();
    assert!(
        end - start > 2,
        "the relocation stopped after {} batches",
        end - start
    );
    assert_eq!(
        fs.locked.load(Ordering::SeqCst),
        0,
        "pages were loaded from the disk under the entity lock"
    );
    for i in 0..docs {
        assert_eq!(value(&e, i), None, "document {} is back", id(i));
    }
    e.close().unwrap_or_else(|err| panic!("{err}"));

    let e = open(&opts, &fs);
    for i in 0..docs {
        assert_eq!(
            value(&e, i),
            None,
            "document {} is back after a restart",
            id(i)
        );
    }
    e.close().unwrap_or_else(|err| panic!("{err}"));
}

#[test]
fn an_index_that_ends_its_pass_during_the_relocation_is_not_read_under_the_lock() {
    let _g = crate::serial();
    let tmp = TempDir::new();
    let fs = LoadFs::default();
    let docs = 30_000;
    let opts = options(tmp.path(), Arc::new(fs.clone()), 1 << 20);
    let spec = IndexSpec::new(INDEX_SORT, "v");
    let mut want = BTreeMap::new();
    let e = open(&building(&opts), &fs);
    let value_of = |i: usize, round: usize| {
        if round >= 1 && i < docs * 3 / 5 {
            format!("z-{i:06}")
        } else if round >= 1 && i.is_multiple_of(600) {
            format!("v-{i:06}-b")
        } else {
            format!("v-{i:06}")
        }
    };
    for round in 0..4 {
        for start in (0..docs).step_by(500) {
            e.update(|tx| {
                tx.ensure_type(b"a");
                for i in start..(start + 500).min(docs) {
                    let key = id(i);
                    let mut d = doc(&key, &value_of(i, round));
                    d.insert("w".to_string(), Value::String(format!("w{round}")));
                    tx.put(b"a", key.as_bytes(), &d)?;
                }
                Ok(())
            })
            .unwrap_or_else(|err| panic!("{err}"));
        }
        e.checkpoint().unwrap_or_else(|err| panic!("{err}"));
        if round == 0 {
            e.ensure_index(b"a", &spec);
            assert!(
                e.indexed_snapshot(b"a").index(&spec).is_some(),
                "the index is not ready"
            );
            e.checkpoint().unwrap_or_else(|err| panic!("{err}"));
        }
    }
    for i in 0..docs {
        want.insert(i, Some(value_of(i, 3)));
    }
    e.close().unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(
        page_segments(tmp.path()).len(),
        1,
        "the preparation did not fit in one page segment"
    );

    let e = open(&opts, &fs);
    e.update(|tx| {
        for i in (0..docs).step_by(1000) {
            let key = id(i);
            let v = format!("{}-c", value_of(i, 3));
            tx.put(b"a", key.as_bytes(), &doc(&key, &v))?;
            want.insert(i, Some(v));
        }
        Ok(())
    })
    .unwrap_or_else(|err| panic!("{err}"));
    e.close().unwrap_or_else(|err| panic!("{err}"));
    let opts = Options {
        background: true,
        checkpoint_every: std::time::Duration::from_secs(3600),
        ..opts
    };

    let e = open(&opts, &fs);
    e.update(|tx| {
        for i in 0..100 {
            let key = id(i);
            let v = match want.get(&i) {
                Some(Some(v)) if i != 50 => v.clone(),
                _ => format!("moved-{i}"),
            };
            tx.put(b"a", key.as_bytes(), &doc(&key, &v))?;
        }
        Ok(())
    })
    .unwrap_or_else(|err| panic!("{err}"));
    for i in 0..100 {
        if i == 50 || !matches!(want.get(&i), Some(Some(_))) {
            want.insert(i, Some(format!("moved-{i}")));
        }
    }
    assert!(
        e.index_backlog_bytes() > 0,
        "the index changes were not deferred"
    );

    let (held_tx, held_rx) = mpsc::sync_channel(1);
    let (release_tx, release_rx) = mpsc::sync_channel(1);
    *fs.gate.lock().unwrap_or_else(|p| p.into_inner()) = Some((held_tx, release_rx));
    held_rx
        .recv_timeout(std::time::Duration::from_secs(60))
        .unwrap_or_else(|_| panic!("the index pass never read a page"));

    let (_, start) = e.relocation_counters();
    let hook: Hook = Box::new(move |e: &Arc<Engine>| {
        let _ = release_tx.send(());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while e.index_backlog_bytes() > 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the index pass never ended"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    });
    *fs.hook.lock().unwrap_or_else(|p| p.into_inner()) = Some((start + 1, hook));
    fs.churn.store(docs, Ordering::SeqCst);
    clean(&e);
    fs.churn.store(0, Ordering::SeqCst);

    assert!(
        fs.hook.lock().unwrap_or_else(|p| p.into_inner()).is_none(),
        "the index pass did not end during the relocation"
    );
    let (_, end) = e.relocation_counters();
    assert!(end - start > 2, "only {} batches ran", end - start);
    assert_eq!(
        fs.locked.load(Ordering::SeqCst),
        0,
        "pages were loaded from the disk under the entity lock"
    );
    check_all("after cleaning", &e, &want);
    let entries = e.indexed_snapshot(b"a").index(&spec).map(|v| v.len());
    assert_eq!(entries, Some(docs as i64), "the index lost entries");
    e.close().unwrap_or_else(|err| panic!("{err}"));

    let e = open(&opts, &fs);
    check_all("after a restart", &e, &want);
    e.close().unwrap_or_else(|err| panic!("{err}"));
}

fn cold_full_segment(
    tmp: &TempDir,
    fs: &LoadFs,
    docs: usize,
) -> (Options, BTreeMap<usize, Option<String>>) {
    let opts = options(tmp.path(), Arc::new(fs.clone()), 1 << 20);
    let e = open(&building(&opts), fs);
    e.ensure_index(b"a", &IndexSpec::new(INDEX_SORT, "v"));
    let mut want = BTreeMap::new();
    for round in 0..4 {
        let v = format!("r{round}");
        put_all(&e, docs, &v);
        e.checkpoint().unwrap_or_else(|err| panic!("{err}"));
        for i in 0..docs {
            want.insert(i, Some(format!("{v}-{i}")));
        }
    }
    e.close().unwrap_or_else(|err| panic!("{err}"));

    let e = open(&opts, fs);
    overwrite(&e, &mut want, 0, "moved-on");
    e.checkpoint().unwrap_or_else(|err| panic!("{err}"));
    e.close().unwrap_or_else(|err| panic!("{err}"));
    (opts, want)
}

fn overwrite(e: &Engine, want: &mut BTreeMap<usize, Option<String>>, i: usize, v: &str) {
    let key = id(i);
    let value = format!("{v}-{i}");
    e.update(|tx| tx.put(b"a", key.as_bytes(), &doc(&key, &value)))
        .unwrap_or_else(|err| panic!("{err}"));
    want.insert(i, Some(value));
}

fn page_bytes(dir: &Path) -> u64 {
    std::fs::read_dir(dir.join(PAGES_FOLDER))
        .unwrap_or_else(|err| panic!("{err}"))
        .filter_map(|e| e.ok()?.metadata().ok())
        .map(|m| m.len())
        .sum()
}

#[test]
fn listed_pages_are_moved_in_slices_while_writes_go_on() {
    let _g = crate::serial();
    let tmp = TempDir::new();
    let crash = TempDir::new();
    let fs = LoadFs::default();
    let (opts, mut want) = cold_full_segment(&tmp, &fs, 24_000);

    let e = open(&opts, &fs);
    let before = page_segments(tmp.path());
    let mut written = Vec::new();
    let mut at_crash = BTreeMap::new();
    for round in 0..4 {
        let writes = e.page_stats().writes;
        for i in [round, 8_000 + round, 16_000 + round] {
            overwrite(&e, &mut want, i, &format!("w{round}"));
        }
        e.checkpoint().unwrap_or_else(|err| panic!("{err}"));
        written.push(e.page_stats().writes - writes);
        if round == 2 {
            crate::repair_pages::copy_folder(tmp.path(), crash.path());
            at_crash = want.clone();
        }
    }
    assert!(
        written[2] >= 150 && written[3] >= 150,
        "the listed pages were not moved after a checkpoint: {written:?}"
    );
    check_all("between two slices", &e, &want);
    e.compact_pages().unwrap_or_else(|err| panic!("{err}"));
    assert!(
        before
            .difference(&page_segments(tmp.path()))
            .next()
            .is_some(),
        "no page segment was cleaned"
    );
    check_all("after cleaning", &e, &want);
    e.close().unwrap_or_else(|err| panic!("{err}"));

    let e = open(&opts, &fs);
    check_all("after a restart", &e, &want);
    e.close().unwrap_or_else(|err| panic!("{err}"));

    let e = open(
        &Options {
            folder: crash.path().to_path_buf(),
            ..opts.clone()
        },
        &fs,
    );
    check_all("after a stop between two slices", &e, &at_crash);
    e.compact_pages().unwrap_or_else(|err| panic!("{err}"));
    check_all("after cleaning the stopped folder", &e, &at_crash);
    e.close().unwrap_or_else(|err| panic!("{err}"));
}

#[test]
fn page_segments_stay_bounded_under_continuous_overwrites() {
    let _g = crate::serial();
    let tmp = TempDir::new();
    let fs = LoadFs::default();
    let (opts, mut want) = cold_full_segment(&tmp, &fs, 24_000);

    let e = open(&opts, &fs);
    let before = page_segments(tmp.path());
    for round in 0..150 {
        let docs: Vec<usize> = (0..10).map(|k| (round * 37 + k * 2_399) % 24_000).collect();
        e.update(|tx| {
            for &i in &docs {
                let key = id(i);
                tx.put(b"a", key.as_bytes(), &doc(&key, &format!("w{round}-{i}")))?;
            }
            Ok(())
        })
        .unwrap_or_else(|err| panic!("{err}"));
        for &i in &docs {
            want.insert(i, Some(format!("w{round}-{i}")));
        }
        e.checkpoint().unwrap_or_else(|err| panic!("{err}"));
    }
    let under_load = page_bytes(tmp.path());
    assert!(
        before
            .difference(&page_segments(tmp.path()))
            .next()
            .is_some(),
        "no page segment was cleaned under load"
    );
    check_all("under load", &e, &want);
    e.compact_pages().unwrap_or_else(|err| panic!("{err}"));
    let compacted = page_bytes(tmp.path());
    assert!(
        under_load <= 3 * compacted + (8 << 20),
        "pages took {under_load} bytes under load for {compacted} once cleaned"
    );
    check_all("after cleaning", &e, &want);
    e.close().unwrap_or_else(|err| panic!("{err}"));
}

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};

use elysiandb::ariane::{self, Engine, INDEX_SORT, IndexSpec, Options};
use elysiandb::durable::{DirEntry, File, Fs, FsError, OpenFlags, OsFs, PAGES_FOLDER};
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::journal;
use elysiandb::memory::{self, Level};

use crate::tempdir::TempDir;

const CLEANER: &str = "page-cleaner";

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

fn open(opts: &Options, fs: &LoadFs) -> Arc<Engine> {
    let e = ariane::open(opts.clone()).unwrap_or_else(|err| panic!("{err}"));
    *fs.engine.lock().unwrap_or_else(|p| p.into_inner()) = Arc::downgrade(&e);
    e
}

thread_local! {
    static CHURNING: Cell<bool> = const { Cell::new(false) };
}

#[derive(Clone, Default)]
struct LoadFs {
    engine: Arc<Mutex<Weak<Engine>>>,
    loads: Arc<AtomicUsize>,
    locked: Arc<AtomicUsize>,
    churn: Arc<AtomicUsize>,
}

impl LoadFs {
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
    let e = open(&opts, fs);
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
    let e = if quiet > 0 { open(&opts, fs) } else { e };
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
    for i in (0..docs).step_by(3) {
        let v = format!("last-{i}");
        let key = id(i);
        e.update(|tx| tx.put(b"a", key.as_bytes(), &doc(&key, &v)))
            .unwrap_or_else(|err| panic!("{err}"));
        want.insert(i, Some(v));
    }
    e.checkpoint().unwrap_or_else(|err| panic!("{err}"));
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
    let removed = clean(&e);

    assert!(removed > 0, "no page segment was cleaned");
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
    assert!(
        fs.locked.load(Ordering::SeqCst) > 0,
        "the internal pages were pinned under memory pressure"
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
fn an_entity_without_victims_keeps_its_internal_pages_pinned() {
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

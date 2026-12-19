use std::collections::BTreeMap;
use std::io::{self, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, ThreadId};

use elysiandb::ariane::{
    self, Engine, INDEX_FILTER, INDEX_SEARCH, IndexSpec, LOG_FOLDER, MANIFEST_FILE, Options,
};
use elysiandb::durable::{self, DirEntry, File, Fs, FsError, OpenFlags, OsFs};
use elysiandb::gocompat::errors::{self, BoxError};
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::gocompat::time::Duration as GoDuration;
use elysiandb::journal::{self, KIND_DOC_MOVE, KIND_DOC_PUT, Location};
use elysiandb::log::{self, Options as LogOptions};

use crate::tempdir::TempDir;

const ITEMS: &[u8] = b"items";
const OTHERS: &[u8] = b"others";
const DOCS: usize = 400;
const OTHER_DOCS: usize = 60;
const ROUNDS: usize = 6;
const RIVALS: usize = 4;
const RIVAL_UPDATES: usize = 25;
const SHARED: [&str; 3] = ["shared-0", "shared-1", "shared-2"];
const BUILD_THREAD: &str = "index-build";
const CHECKPOINT_THREAD: &str = "held-checkpoint";
const HELPER: &str = "ELYSIANDB_SEGMENTS_HELPER";
const FOLDER: &str = "ELYSIANDB_SEGMENTS_FOLDER";
const FAILED_BATCH: &str = "a batch could not be applied";
const IN_BATCH: &str = "kept-by-the-replay";
const AFTER_BATCH: &str = "never-acknowledged";
const STOPS: &str =
    "the server stops, the next start replays the log; restore a backup if this failure repeats";

#[derive(Clone)]
struct PageReadFs {
    inner: Arc<dyn Fs>,
    failing: Arc<AtomicBool>,
    holding: Arc<AtomicBool>,
    held: Arc<AtomicI64>,
    reads: Arc<AtomicI64>,
    allowed: Arc<AtomicI64>,
    holding_writes: Arc<Mutex<Option<ThreadId>>>,
    held_writes: Arc<AtomicI64>,
}

impl PageReadFs {
    fn new() -> PageReadFs {
        PageReadFs {
            inner: Arc::new(OsFs),
            failing: Arc::new(AtomicBool::new(false)),
            holding: Arc::new(AtomicBool::new(false)),
            held: Arc::new(AtomicI64::new(0)),
            reads: Arc::new(AtomicI64::new(0)),
            allowed: Arc::new(AtomicI64::new(-1)),
            holding_writes: Arc::new(Mutex::new(None)),
            held_writes: Arc::new(AtomicI64::new(0)),
        }
    }

    fn hold_checkpoint_writes(&self, on: bool) {
        let free = on.then(|| thread::current().id());
        match self.holding_writes.lock() {
            Ok(mut g) => *g = free,
            Err(p) => *p.into_inner() = free,
        }
    }

    fn held_checkpoint_writes(&self) -> i64 {
        self.held_writes.load(Ordering::SeqCst)
    }

    fn page_reads(&self) -> i64 {
        self.reads.load(Ordering::SeqCst)
    }

    fn fail_reads_after(&self, allowed: i64) {
        self.reads.store(0, Ordering::SeqCst);
        self.allowed.store(allowed, Ordering::SeqCst);
    }

    fn hold_build_reads(&self, on: bool) {
        self.holding.store(on, Ordering::SeqCst);
    }

    fn held_build_reads(&self) -> i64 {
        self.held.load(Ordering::SeqCst)
    }

    fn fail_reads(&self, on: bool) {
        self.failing.store(on, Ordering::SeqCst);
    }
}

fn is_page_segment(path: &Path) -> bool {
    path.extension().is_some_and(|x| x == "pgs")
        && path
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|n| n == durable::PAGES_FOLDER)
}

impl Fs for PageReadFs {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        let file = self.inner.open_file(path, flags, mode)?;
        Ok(Arc::new(PageReadFile {
            file,
            page: is_page_segment(path),
            failing: self.failing.clone(),
            holding: self.holding.clone(),
            held: self.held.clone(),
            reads: self.reads.clone(),
            allowed: self.allowed.clone(),
            holding_writes: self.holding_writes.clone(),
            held_writes: self.held_writes.clone(),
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

struct PageReadFile {
    file: Arc<dyn File>,
    page: bool,
    failing: Arc<AtomicBool>,
    holding: Arc<AtomicBool>,
    held: Arc<AtomicI64>,
    reads: Arc<AtomicI64>,
    allowed: Arc<AtomicI64>,
    holding_writes: Arc<Mutex<Option<ThreadId>>>,
    held_writes: Arc<AtomicI64>,
}

impl PageReadFile {
    fn writes_held(&self) -> bool {
        let free = match self.holding_writes.lock() {
            Ok(g) => *g,
            Err(p) => *p.into_inner(),
        };
        free.is_some_and(|id| id != thread::current().id())
    }
}

impl File for PageReadFile {
    fn read_at(&self, buf: &mut [u8], off: u64) -> (usize, Option<FsError>) {
        if self.holding.load(Ordering::SeqCst) && thread::current().name() == Some(BUILD_THREAD) {
            self.held.fetch_add(1, Ordering::SeqCst);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
            while self.holding.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
                thread::sleep(std::time::Duration::from_millis(1));
            }
        }

        let refused = self.page && {
            let done = self.reads.fetch_add(1, Ordering::SeqCst);
            let allowed = self.allowed.load(Ordering::SeqCst);
            self.failing.load(Ordering::SeqCst) || (allowed >= 0 && done >= allowed)
        };
        if refused {
            return (0, Some(FsError::bare(io::Error::other("read refused"))));
        }

        self.file.read_at(buf, off)
    }

    fn write_at(&self, buf: &[u8], off: u64) -> (usize, Option<FsError>) {
        if self.page && self.writes_held() {
            self.held_writes.fetch_add(1, Ordering::SeqCst);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
            while self.writes_held() && std::time::Instant::now() < deadline {
                thread::sleep(std::time::Duration::from_millis(1));
            }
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

struct Exited(i32);

fn exit_by_panic(code: i32) -> ! {
    std::panic::panic_any(Exited(code))
}

struct ExitHook;

impl ExitHook {
    fn install() -> ExitHook {
        log::set_exit_hook(Some(exit_by_panic));
        ExitHook
    }
}

impl Drop for ExitHook {
    fn drop(&mut self) {
        log::set_exit_hook(None);
    }
}

fn assert_stopped(stopped: std::thread::Result<Result<(), BoxError>>) {
    match stopped {
        Err(payload) => match payload.downcast_ref::<Exited>() {
            Some(Exited(code)) => assert_eq!(*code, 1, "the stop used another exit code"),
            None => panic!("the batch panicked instead of stopping the process"),
        },
        Ok(res) => panic!(
            "the batch returned instead of stopping the process: {:?}",
            res.err().map(|e| e.to_string())
        ),
    }
}

fn open(dir: &Path, fs: &PageReadFs) -> Arc<Engine> {
    open_with(dir, fs, false)
}

fn open_with(dir: &Path, fs: &PageReadFs, background: bool) -> Arc<Engine> {
    open_options(dir, fs, background, 0)
}

fn open_options(dir: &Path, fs: &PageReadFs, background: bool, cache_bytes: i64) -> Arc<Engine> {
    let files: Arc<dyn Fs> = Arc::new(fs.clone());
    let opts = Options {
        cache_bytes,
        folder: dir.to_path_buf(),
        shards: 4,
        durability: journal::Mode::Sync,
        segment_size: 4 << 10,
        fs: Some(files),
        background,
        ..Options::default()
    };
    match ariane::open(opts) {
        Ok(e) => e,
        Err(err) => panic!("cannot open the engine: {err}"),
    }
}

fn close(e: Arc<Engine>) {
    if let Err(err) = e.close() {
        panic!("cannot close the engine: {err}");
    }
}

fn checkpoint(e: &Engine) {
    if let Err(err) = e.checkpoint() {
        panic!("the checkpoint failed: {err}");
    }
}

fn id_of(i: usize) -> String {
    format!("d{i:04}")
}

fn doc(id: &str, body: &str) -> Map {
    Map::from([
        ("id".to_string(), Value::String(id.to_string())),
        ("body".to_string(), Value::String(body.to_string())),
    ])
}

fn body_of(e: &Engine, entity: &[u8], id: &str) -> Option<String> {
    let d = e.snapshot(entity).get(id.as_bytes())?;
    let m = match d.decode() {
        Ok(m) => m,
        Err(err) => panic!("document {id} cannot be read: {err}"),
    };
    match m.get("body") {
        Some(Value::String(s)) => Some(s.clone()),
        _ => None,
    }
}

type Model = BTreeMap<String, String>;

fn write(e: &Engine, entity: &[u8], model: &mut Model, changes: &[(String, Option<String>)]) {
    let res = e.update(|tx| {
        for (id, body) in changes {
            match body {
                Some(b) => tx.put(entity, id.as_bytes(), &doc(id, b))?,
                None => tx.delete(entity, id.as_bytes()),
            }
        }
        Ok(())
    });
    if let Err(err) = res {
        panic!("the batch failed: {err}");
    }

    for (id, body) in changes {
        match body {
            Some(b) => model.insert(id.clone(), b.clone()),
            None => model.remove(id),
        };
    }
}

fn manifest_live(e: &Engine) -> BTreeMap<u32, i64> {
    let path = e.folder().join(MANIFEST_FILE);
    let data = match std::fs::read(&path) {
        Ok(data) => data,
        Err(err) => panic!("cannot read {}: {err}", path.display()),
    };
    let m = match ariane::parse_manifest(&data) {
        Ok(m) => m,
        Err(err) => panic!("{err}"),
    };

    let mut live = BTreeMap::new();
    for (seg, &n) in &m.live {
        let seg = match std::str::from_utf8(seg)
            .ok()
            .and_then(|s| s.parse::<u32>().ok())
        {
            Some(seg) => seg,
            None => panic!("the manifest names an invalid segment {seg:?}"),
        };
        live.insert(seg, n);
    }

    live
}

fn recomputed(e: &Engine, entities: &[&[u8]]) -> BTreeMap<u32, i64> {
    let j = match journal::open(&e.folder().join(LOG_FOLDER), journal::Options::default()) {
        Ok(j) => j,
        Err(err) => panic!("cannot open the log: {err}"),
    };
    let segments = match j.segments() {
        Ok(segments) => segments,
        Err(err) => {
            j.abandon();
            panic!("cannot list the log segments: {err}");
        }
    };

    let mut stored: BTreeMap<u64, (Vec<u8>, Vec<u8>, Location)> = BTreeMap::new();
    for seg in segments {
        let scanned = j.scan_segment(seg.id, |recs| {
            for r in recs.iter() {
                if r.kind == KIND_DOC_PUT || r.kind == KIND_DOC_MOVE {
                    stored.insert(r.lsn, (r.entity.clone(), r.key.clone(), r.loc));
                }
            }
            Ok(())
        });
        if let Err(err) = scanned {
            j.abandon();
            panic!("cannot read log segment {}: {err}", seg.id);
        }
    }
    j.abandon();

    let mut live: BTreeMap<u32, i64> = BTreeMap::new();
    let mut lost: Vec<String> = Vec::new();
    for &entity in entities {
        e.snapshot(entity).ascend(0, |d| {
            match stored.get(&d.lsn()) {
                Some((name, key, loc))
                    if name.as_slice() == entity && key.as_slice() == d.id().as_ref() =>
                {
                    *live.entry(loc.segment).or_default() += i64::from(loc.length);
                }
                _ => lost.push(String::from_utf8_lossy(&d.id()).into_owned()),
            }
            true
        });
    }
    assert!(
        lost.is_empty(),
        "current documents have no record in the log: {lost:?}"
    );

    live
}

fn assert_counts(e: &Engine, entities: &[&[u8]], when: &str) {
    checkpoint(e);
    assert_eq!(
        manifest_live(e),
        recomputed(e, entities),
        "the segment counts differ from the current documents {when}"
    );
}

fn assert_documents(e: &Engine, entity: &[u8], model: &Model, when: &str) {
    let mut found: Model = BTreeMap::new();
    e.snapshot(entity).ascend(0, |d| {
        let id = String::from_utf8_lossy(&d.id()).into_owned();
        let body = match d.decode() {
            Ok(m) => match m.get("body") {
                Some(Value::String(s)) => s.clone(),
                _ => String::new(),
            },
            Err(err) => panic!("document {id} cannot be read {when}: {err}"),
        };
        found.insert(id, body);
        true
    });
    assert_eq!(&found, model, "the documents differ {when}");
}

fn rival(e: Arc<Engine>, n: usize) {
    for k in 0..RIVAL_UPDATES {
        let id = SHARED[(n + k) % SHARED.len()];
        let res = e.update(|tx| {
            let grown = match tx.read(ITEMS, id.as_bytes()) {
                Some(current) => match current.get("body") {
                    Some(Value::String(s)) => format!("{s}{n}"),
                    _ => n.to_string(),
                },
                None => n.to_string(),
            };
            tx.put(ITEMS, id.as_bytes(), &doc(id, &grown))
        });
        if let Err(err) = res {
            panic!("a rival update failed: {err}");
        }
    }
}

#[test]
fn test_segment_counts_match_the_current_documents_after_mixed_batches() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let fs = PageReadFs::new();
    let e = open(dir.path(), &fs);
    let mut items: Model = BTreeMap::new();
    let mut others: Model = BTreeMap::new();

    let created: Vec<(String, Option<String>)> = (0..DOCS)
        .map(|i| (id_of(i), Some(format!("first-{i}"))))
        .chain(
            SHARED
                .iter()
                .map(|id| (id.to_string(), Some(String::new()))),
        )
        .collect();
    write(&e, ITEMS, &mut items, &created);
    let created: Vec<(String, Option<String>)> = (0..OTHER_DOCS)
        .map(|i| (id_of(i), Some(format!("other-{i}"))))
        .collect();
    write(&e, OTHERS, &mut others, &created);
    assert_counts(&e, &[ITEMS, OTHERS], "after the first writes");

    for round in 0..ROUNDS {
        let mut changes: Vec<(String, Option<String>)> = Vec::new();
        for i in 0..DOCS {
            if i % 5 == round % 5 {
                continue;
            }
            if i % 17 == round {
                changes.push((id_of(i), None));
                continue;
            }
            let size = 1 + (i + round) % 7;
            changes.push((id_of(i), Some(format!("round-{round}-").repeat(size))));
        }
        for i in 0..round * 3 {
            changes.push((format!("new-{round}-{i}"), Some(format!("added-{round}"))));
        }
        for chunk in changes.chunks(37) {
            write(&e, ITEMS, &mut items, chunk);
        }

        let rejected = e.update(|tx| {
            tx.put(ITEMS, id_of(1).as_bytes(), &doc(&id_of(1), "rejected"))?;
            tx.put(ITEMS, b"never", &doc("never", "rejected"))?;
            tx.delete(ITEMS, id_of(2).as_bytes());
            Err(errors::new("the batch is not valid"))
        });
        assert!(rejected.is_err(), "the rejected batch was written");

        if round == 2 {
            let res = e.update(|tx| {
                tx.reset_entity(OTHERS);
                for i in 0..OTHER_DOCS / 2 {
                    tx.put(OTHERS, id_of(i).as_bytes(), &doc(&id_of(i), "again"))?;
                }
                Ok(())
            });
            if let Err(err) = res {
                panic!("the reset failed: {err}");
            }
            others = (0..OTHER_DOCS / 2)
                .map(|i| (id_of(i), "again".to_string()))
                .collect();
        }
    }

    let rivals: Vec<thread::JoinHandle<()>> = (0..RIVALS)
        .map(|n| {
            let e = e.clone();
            thread::spawn(move || rival(e, n))
        })
        .collect();
    for r in rivals {
        if r.join().is_err() {
            panic!("a rival panicked");
        }
    }
    let grown: usize = SHARED
        .iter()
        .map(|id| body_of(&e, ITEMS, id).map_or(0, |b| b.len()))
        .sum();
    assert_eq!(
        grown,
        RIVALS * RIVAL_UPDATES,
        "an update of a shared document was lost"
    );
    for id in SHARED {
        if let Some(b) = body_of(&e, ITEMS, id) {
            items.insert(id.to_string(), b);
        }
    }

    assert_counts(&e, &[ITEMS, OTHERS], "after the mixed batches");
    assert_documents(&e, ITEMS, &items, "after the mixed batches");
    assert_documents(&e, OTHERS, &others, "after the mixed batches");

    let compacted = match e.compact(usize::MAX) {
        Ok(n) => n,
        Err(err) => panic!("the compaction failed: {err}"),
    };
    assert!(compacted > 0, "no segment was compacted");
    assert_counts(&e, &[ITEMS, OTHERS], "after the compaction");
    assert_documents(&e, ITEMS, &items, "after the compaction");

    close(e);
    let e = open(dir.path(), &fs);
    assert_documents(&e, ITEMS, &items, "after a restart");
    assert_documents(&e, OTHERS, &others, "after a restart");
    write(
        &e,
        ITEMS,
        &mut items,
        &[(id_of(3), Some("after the restart".to_string()))],
    );
    assert_counts(&e, &[ITEMS, OTHERS], "after a restart");
    close(e);
}

#[test]
fn test_a_batch_stopped_by_a_read_error_leaves_the_segment_counts_exact() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let fs = PageReadFs::new();
    let e = open(dir.path(), &fs);
    let mut items: Model = BTreeMap::new();
    let created: Vec<(String, Option<String>)> = (0..DOCS)
        .map(|i| (id_of(i), Some("first".to_string())))
        .collect();
    for chunk in created.chunks(50) {
        write(&e, ITEMS, &mut items, chunk);
    }
    checkpoint(&e);
    close(e);

    let e = open(dir.path(), &fs);
    let first = id_of(0);
    let last = id_of(DOCS - 1);
    assert_eq!(body_of(&e, ITEMS, &first).as_deref(), Some("first"));

    let hook = ExitHook::install();
    fs.fail_reads(true);
    let stopped = catch_unwind(AssertUnwindSafe(|| -> Result<(), BoxError> {
        e.update(|tx| {
            tx.put(ITEMS, first.as_bytes(), &doc(&first, &"changed".repeat(20)))?;
            tx.put(ITEMS, last.as_bytes(), &doc(&last, "changed"))
        })
    }));
    fs.fail_reads(false);
    drop(hook);
    assert_stopped(stopped);
    assert!(
        e.checkpoints_stopped(),
        "checkpoints were not stopped by the failed batch"
    );
    if let Err(err) = e.flush_log() {
        panic!("the log could not be flushed: {err}");
    }
    e.abandon();
    items.insert(first.clone(), "changed".repeat(20));
    items.insert(last.clone(), "changed".to_string());

    let e = open(dir.path(), &fs);
    write(
        &e,
        ITEMS,
        &mut items,
        &[(id_of(1), Some("after the error".to_string()))],
    );
    assert_counts(&e, &[ITEMS], "after a stopped batch");
    assert_documents(&e, ITEMS, &items, "after a stopped batch");
    close(e);
}

const BULK: usize = 64;
const BUILD_DOCS: usize = 1200;

fn cold_others(dir: &Path, fs: &PageReadFs) -> Arc<Engine> {
    let e = open(dir, fs);
    let mut others: Model = BTreeMap::new();
    let created: Vec<(String, Option<String>)> = (0..DOCS)
        .map(|i| (id_of(i), Some("other".to_string())))
        .collect();
    for chunk in created.chunks(50) {
        write(&e, OTHERS, &mut others, chunk);
    }
    checkpoint(&e);
    close(e);

    open_with(dir, fs, true)
}

fn wait_index(e: &Engine, entity: &[u8], spec: &IndexSpec) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while e.indexed_snapshot(entity).index(spec).is_none() {
        assert!(
            std::time::Instant::now() < deadline,
            "the index never became ready"
        );
        e.ensure_index(entity, spec);
        thread::sleep(std::time::Duration::from_millis(5));
    }
}

fn bulk(e: &Engine, body: &str) {
    let res = e.update(|tx| {
        for i in 0..BULK {
            let id = id_of(i);
            tx.put(ITEMS, id.as_bytes(), &doc(&id, body))?;
        }
        Ok(())
    });
    if let Err(err) = res {
        panic!("the bulk batch failed: {err}");
    }
}

fn stop_on_cold_read(e: &Engine, fs: &PageReadFs, f: impl Fn(&mut ariane::Tx<'_>)) {
    let cold = id_of(DOCS - 1);
    let hook = ExitHook::install();
    fs.fail_reads(true);
    let stopped = catch_unwind(AssertUnwindSafe(|| -> Result<(), BoxError> {
        e.update(|tx| {
            f(tx);
            tx.put(OTHERS, cold.as_bytes(), &doc(&cold, "changed"))
        })
    }));
    fs.fail_reads(false);
    drop(hook);
    assert_stopped(stopped);
    assert!(
        e.checkpoints_stopped(),
        "checkpoints were not stopped by the failed batch"
    );
}

fn index_entries(e: &Engine, spec: &IndexSpec) -> Vec<(Vec<u8>, u32)> {
    let snap = e.indexed_snapshot(ITEMS);
    let view = match snap.index(spec) {
        Some(v) => v,
        None => panic!("the index is not ready"),
    };
    let mut out = Vec::new();
    view.scan_range(None, None, |k, seq| {
        out.push((k.to_vec(), seq));
        true
    });
    out
}

fn assert_index_matches_a_rebuild(e: &Engine, spec: &IndexSpec) {
    let live = index_entries(e, spec);
    let dropped = e.drop_idle_indexes(GoDuration(-GoDuration::MINUTE.0));
    assert!(dropped >= 1, "the index was not released for the rebuild");
    wait_index(e, ITEMS, spec);
    let rebuilt = index_entries(e, spec);
    assert!(
        live == rebuilt,
        "the index differs from a rebuild ({} vs {} entries)",
        live.len(),
        rebuilt.len()
    );
}

#[test]
fn test_a_stopped_reset_keeps_the_pending_index_work_of_the_entity() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let fs = PageReadFs::new();
    let e = cold_others(dir.path(), &fs);

    let spec = IndexSpec::new(INDEX_FILTER, "body");
    bulk(&e, "first");
    wait_index(&e, ITEMS, &spec);
    bulk(&e, "second");
    assert!(
        e.index_backlog_bytes() > 0,
        "the bulk batch left no pending index work"
    );

    stop_on_cold_read(&e, &fs, |tx| tx.reset_entity(ITEMS));

    assert_eq!(body_of(&e, ITEMS, &id_of(0)).as_deref(), Some("second"));
    assert_index_matches_a_rebuild(&e, &spec);
    close(e);
}

#[test]
fn test_a_stopped_batch_keeps_the_pending_search_work_of_the_entity() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let fs = PageReadFs::new();
    let e = cold_others(dir.path(), &fs);

    let spec = IndexSpec::new(INDEX_SEARCH, b"".as_slice());
    bulk(&e, "seed");
    wait_index(&e, ITEMS, &spec);
    let rounds = (2 * BULK + 1024) / BULK;
    for round in 0..rounds - 1 {
        bulk(&e, &format!("round{round:02}"));
    }
    bulk(&e, "lastround");
    assert!(
        e.index_backlog_bytes() > 0,
        "the bulk batch left no pending index work"
    );

    let first = id_of(0);
    stop_on_cold_read(&e, &fs, |tx| {
        let _ = tx.put(ITEMS, first.as_bytes(), &doc(&first, "stopped"));
    });

    let found = match e.search_candidates(ITEMS, b"lastround") {
        Some(set) => set.count(),
        None => panic!("the search index is not usable"),
    };
    assert_eq!(found, BULK, "the search index lost pending work");

    let res = e.update(|tx| tx.put(ITEMS, first.as_bytes(), &doc(&first, "after")));
    if let Err(err) = res {
        panic!("the batch failed: {err}");
    }
    assert!(
        e.indexed_snapshot(ITEMS).index_dormant(&spec),
        "the search index did not count the updates made before the stopped batch"
    );
    close(e);
}

#[test]
fn test_a_reset_drops_the_pending_index_work_of_the_entity() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let fs = PageReadFs::new();
    let e = open_with(dir.path(), &fs, true);

    let spec = IndexSpec::new(INDEX_FILTER, "body");
    bulk(&e, "first");
    wait_index(&e, ITEMS, &spec);
    bulk(&e, "second");
    assert!(
        e.index_backlog_bytes() > 0,
        "the bulk batch left no pending index work"
    );

    let res = e.update(|tx| {
        tx.reset_entity(ITEMS);
        let id = id_of(BULK);
        tx.put(ITEMS, id.as_bytes(), &doc(&id, "third"))
    });
    if let Err(err) = res {
        panic!("the reset failed: {err}");
    }

    assert_eq!(body_of(&e, ITEMS, &id_of(0)), None);
    assert_index_matches_a_rebuild(&e, &spec);
    close(e);
}

fn index_ready_within(e: &Engine, spec: &IndexSpec, limit: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + limit;
    loop {
        if e.indexed_snapshot(ITEMS).index(spec).is_some() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[test]
fn test_an_index_build_in_progress_finishes_after_a_stopped_reset() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let fs = PageReadFs::new();
    let e = open(dir.path(), &fs);
    let mut items: Model = BTreeMap::new();
    let mut others: Model = BTreeMap::new();
    let created: Vec<(String, Option<String>)> = (0..BUILD_DOCS)
        .map(|i| (id_of(i), Some(format!("body {i}"))))
        .collect();
    for chunk in created.chunks(100) {
        write(&e, ITEMS, &mut items, chunk);
        write(&e, OTHERS, &mut others, chunk);
    }
    checkpoint(&e);
    close(e);

    let e = open_options(dir.path(), &fs, true, 64 << 20);
    let spec = IndexSpec::new(INDEX_FILTER, "body");
    fs.hold_build_reads(true);
    assert!(
        !e.ensure_index(ITEMS, &spec),
        "the index was built inline instead of in the background"
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while fs.held_build_reads() == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "the index build never started"
        );
        thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(
        e.indexed_snapshot(ITEMS).index(&spec).is_none(),
        "the index is ready while its build is held"
    );

    stop_on_cold_read(&e, &fs, |tx| tx.reset_entity(ITEMS));
    fs.hold_build_reads(false);

    assert!(
        index_ready_within(&e, &spec, std::time::Duration::from_secs(20)),
        "the index build never finished after the stopped batch"
    );
    assert_eq!(body_of(&e, ITEMS, &id_of(0)).as_deref(), Some("body 0"));
    assert_index_matches_a_rebuild(&e, &spec);
    close(e);
}

#[test]
fn test_changes_stay_exact_across_a_stopped_reset() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let fs = PageReadFs::new();
    let e = cold_others(dir.path(), &fs);

    bulk(&e, "first");
    let before = e.snapshot(ITEMS).version();
    let one = id_of(1);
    let two = id_of(2);
    let res = e.update(|tx| tx.put(ITEMS, one.as_bytes(), &doc(&one, "changed")));
    if let Err(err) = res {
        panic!("the batch failed: {err}");
    }
    let snap = e.snapshot(ITEMS);
    let seq_one = match snap.get(one.as_bytes()) {
        Some(d) => d.seq(),
        None => panic!("document {one} is missing"),
    };
    assert_eq!(snap.changed_since(before), Some(vec![seq_one]));

    stop_on_cold_read(&e, &fs, |tx| tx.reset_entity(ITEMS));

    let res = e.update(|tx| tx.put(ITEMS, two.as_bytes(), &doc(&two, "changed")));
    if let Err(err) = res {
        panic!("the batch failed: {err}");
    }

    let snap = e.snapshot(ITEMS);
    let mut expected: Vec<u32> = [&one, &two]
        .iter()
        .map(|id| match snap.get(id.as_bytes()) {
            Some(d) => d.seq(),
            None => panic!("document {id} is missing"),
        })
        .collect();
    expected.sort_unstable();
    let mut changed = match snap.changed_since(before) {
        Some(seqs) => seqs,
        None => panic!("the changes since the first batch were forgotten"),
    };
    changed.sort_unstable();
    assert_eq!(changed, expected);
    close(e);
}

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self.0.lock() {
            Ok(mut v) => v.extend_from_slice(buf),
            Err(p) => p.into_inner().extend_from_slice(buf),
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Captured {
    fn text(&self) -> String {
        match self.0.lock() {
            Ok(v) => String::from_utf8_lossy(&v).into_owned(),
            Err(p) => String::from_utf8_lossy(&p.into_inner()).into_owned(),
        }
    }
}

struct RestoreLog;

impl Drop for RestoreLog {
    fn drop(&mut self) {
        log::set_output(None, false);
        let _ = log::configure(&LogOptions::default());
    }
}

fn capture_log() -> (Captured, RestoreLog) {
    let captured = Captured::default();
    let _ = log::configure(&LogOptions::default());
    log::set_output(Some(Box::new(captured.clone())), false);
    (captured, RestoreLog)
}

fn helper_folder() -> Option<PathBuf> {
    std::env::var_os(HELPER)?;
    match std::env::var_os(FOLDER) {
        Some(f) => Some(PathBuf::from(f)),
        None => panic!("the helper has no folder"),
    }
}

fn run_helper(name: &str, folder: &Path) -> Output {
    match std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args([name, "--exact", "--test-threads=1", "--nocapture"])
        .env(HELPER, "1")
        .env(FOLDER, folder)
        .env_remove("RUST_BACKTRACE")
        .output()
    {
        Ok(out) => out,
        Err(err) => panic!("cannot run the helper: {err}"),
    }
}

fn folder_state(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        let entries = match std::fs::read_dir(&d) {
            Ok(entries) => entries,
            Err(err) => panic!("cannot list {}: {err}", d.display()),
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                todo.push(path);
                continue;
            }
            match std::fs::read(&path) {
                Ok(b) => {
                    out.insert(path, b);
                }
                Err(err) => panic!("cannot read {}: {err}", path.display()),
            }
        }
    }
    out
}

fn manifests(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    folder_state(dir)
        .into_iter()
        .filter(|(p, _)| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(MANIFEST_FILE))
        })
        .collect()
}

fn seed(dir: &Path, fs: &PageReadFs, with_others: bool) {
    let e = open(dir, fs);
    let mut items: Model = BTreeMap::new();
    let mut others: Model = BTreeMap::new();
    let created: Vec<(String, Option<String>)> = (0..DOCS)
        .map(|i| (id_of(i), Some("first".to_string())))
        .collect();
    for chunk in created.chunks(50) {
        write(&e, ITEMS, &mut items, chunk);
        if with_others {
            write(&e, OTHERS, &mut others, chunk);
        }
    }
    checkpoint(&e);
    close(e);
}

fn assert_stopped_process(out: &Output) {
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stdout}\n{stderr}");
    let failed: Vec<&str> = stdout
        .lines()
        .filter(|l| l.contains(FAILED_BATCH))
        .collect();
    assert_eq!(failed.len(), 1, "{stdout}");
    assert!(failed[0].contains("level=ERROR"), "{stdout}");
    assert!(failed[0].contains("lsn="), "{stdout}");
    assert!(failed[0].contains("records="), "{stdout}");
    assert!(failed[0].contains("err=\"pagetree: "), "{stdout}");
    assert!(stdout.contains(STOPS), "{stdout}");
    assert!(!stdout.contains("acknowledged"), "{stdout}");
    for secret in [IN_BATCH, AFTER_BATCH, "d0000", "d0001", "d0399"] {
        assert!(
            !stdout.contains(secret) && !stderr.contains(secret),
            "the output shows document data ({secret}): {stdout}\n{stderr}"
        );
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Replayed,
    Untouched,
}

fn batch_outcome(e: &Engine) -> Outcome {
    let first = id_of(0);
    let last = id_of(DOCS - 1);
    assert_eq!(e.snapshot(ITEMS).len(), DOCS);
    let changed: Vec<String> = (0..DOCS)
        .map(id_of)
        .filter(|id| body_of(e, ITEMS, id).as_deref() != Some("first"))
        .collect();
    if changed.is_empty() {
        return Outcome::Untouched;
    }

    assert_eq!(
        changed,
        [first.clone(), last.clone()],
        "only part of the batch came back"
    );
    for id in [&first, &last] {
        assert_eq!(body_of(e, ITEMS, id).as_deref(), Some(IN_BATCH), "{id}");
    }
    Outcome::Replayed
}

fn reset_outcome(e: &Engine) -> Outcome {
    let cold = id_of(DOCS - 1);
    assert_eq!(e.snapshot(OTHERS).len(), DOCS);
    for i in 0..DOCS - 1 {
        let id = id_of(i);
        assert_eq!(body_of(e, OTHERS, &id).as_deref(), Some("first"), "{id}");
    }

    match body_of(e, OTHERS, &cold).as_deref() {
        Some("changed") => {
            assert_eq!(
                e.snapshot(ITEMS).len(),
                0,
                "only part of the batch came back"
            );
            Outcome::Replayed
        }
        Some("first") => {
            assert_eq!(
                e.snapshot(ITEMS).len(),
                DOCS,
                "only part of the batch came back"
            );
            for i in 0..DOCS {
                let id = id_of(i);
                assert_eq!(body_of(e, ITEMS, &id).as_deref(), Some("first"), "{id}");
            }
            Outcome::Untouched
        }
        other => panic!("unexpected body for {cold}: {other:?}"),
    }
}

fn replay_after_a_failed_start(
    dir: &Path,
    fs: &PageReadFs,
    f: impl Fn(&mut ariane::Tx<'_>) -> Result<(), BoxError>,
) -> Arc<Engine> {
    fs.fail_reads_after(-1);
    let e = open(dir, fs);
    let restore_reads = fs.page_reads();
    if let Err(err) = e.update(|tx| f(tx)) {
        panic!("the batch failed: {err}");
    }
    if let Err(err) = e.flush_log() {
        panic!("the log could not be flushed: {err}");
    }
    e.abandon();
    let before = folder_state(dir);

    let (_captured, restore_log) = capture_log();
    fs.fail_reads_after(restore_reads);
    let opened = catch_unwind(AssertUnwindSafe(|| {
        let files: Arc<dyn Fs> = Arc::new(fs.clone());
        ariane::open(Options {
            folder: dir.to_path_buf(),
            shards: 4,
            durability: journal::Mode::Sync,
            segment_size: 4 << 10,
            fs: Some(files),
            ..Options::default()
        })
    }));
    fs.fail_reads_after(-1);
    drop(restore_log);
    match opened {
        Ok(Err(_)) => {}
        Ok(Ok(e)) => {
            e.abandon();
            panic!("the engine opened while its log could not be replayed");
        }
        Err(_) => panic!("opening the engine panicked instead of returning an error"),
    }
    assert!(
        folder_state(dir) == before,
        "the failed start changed the data folder"
    );

    open(dir, fs)
}

#[test]
fn test_a_batch_failing_while_applied_stops_the_process_and_comes_back_whole() {
    const NAME: &str =
        "segments::test_a_batch_failing_while_applied_stops_the_process_and_comes_back_whole";
    let first = id_of(0);
    let last = id_of(DOCS - 1);
    if let Some(folder) = helper_folder() {
        let fs = PageReadFs::new();
        let e = open(&folder, &fs);
        fs.fail_reads(true);
        let res = e.update(|tx| {
            tx.put(ITEMS, first.as_bytes(), &doc(&first, IN_BATCH))?;
            tx.put(ITEMS, last.as_bytes(), &doc(&last, IN_BATCH))
        });
        println!("the batch was acknowledged: {:?}", res.is_ok());
        return;
    }

    let _serial = crate::serial();
    let dir = TempDir::new();
    let fs = PageReadFs::new();
    seed(dir.path(), &fs, false);
    let before = manifests(dir.path());

    let out = run_helper(NAME, dir.path());
    assert_stopped_process(&out);
    assert_eq!(
        manifests(dir.path()),
        before,
        "a checkpoint was written after the failed batch"
    );

    let e = open(dir.path(), &fs);
    batch_outcome(&e);
    close(e);
}

#[test]
fn test_no_write_follows_a_reset_that_failed_while_applied() {
    const NAME: &str = "segments::test_no_write_follows_a_reset_that_failed_while_applied";
    let cold = id_of(DOCS - 1);
    let other = id_of(1);
    if let Some(folder) = helper_folder() {
        let fs = PageReadFs::new();
        let e = open(&folder, &fs);
        fs.fail_reads(true);
        let res = e.update(|tx| {
            tx.reset_entity(ITEMS);
            tx.put(OTHERS, cold.as_bytes(), &doc(&cold, "changed"))
        });
        fs.fail_reads(false);
        println!("the reset was acknowledged: {:?}", res.is_ok());
        let res = e.update(|tx| tx.put(ITEMS, other.as_bytes(), &doc(&other, AFTER_BATCH)));
        println!("the next write was acknowledged: {:?}", res.is_ok());
        return;
    }

    let _serial = crate::serial();
    let dir = TempDir::new();
    let fs = PageReadFs::new();
    seed(dir.path(), &fs, true);
    let before = manifests(dir.path());

    let out = run_helper(NAME, dir.path());
    assert_stopped_process(&out);
    assert_eq!(
        manifests(dir.path()),
        before,
        "a checkpoint was written after the failed batch"
    );

    let e = open(dir.path(), &fs);
    reset_outcome(&e);
    assert_ne!(body_of(&e, ITEMS, &other).as_deref(), Some(AFTER_BATCH));
    close(e);
}

#[test]
fn test_a_logged_batch_comes_back_whole_after_a_start_that_could_not_apply_it() {
    let _serial = crate::serial();
    let first = id_of(0);
    let last = id_of(DOCS - 1);
    let dir = TempDir::new();
    let fs = PageReadFs::new();
    seed(dir.path(), &fs, false);
    let e = open(dir.path(), &fs);
    assert_eq!(batch_outcome(&e), Outcome::Untouched);
    close(e);
    let e = replay_after_a_failed_start(dir.path(), &fs, |tx| {
        tx.put(ITEMS, first.as_bytes(), &doc(&first, IN_BATCH))?;
        tx.put(ITEMS, last.as_bytes(), &doc(&last, IN_BATCH))
    });
    assert_eq!(batch_outcome(&e), Outcome::Replayed);
    close(e);

    let cold = id_of(DOCS - 1);
    let dir = TempDir::new();
    let fs = PageReadFs::new();
    seed(dir.path(), &fs, true);
    let e = open(dir.path(), &fs);
    assert_eq!(reset_outcome(&e), Outcome::Untouched);
    close(e);
    let e = replay_after_a_failed_start(dir.path(), &fs, |tx| {
        tx.reset_entity(ITEMS);
        tx.put(OTHERS, cold.as_bytes(), &doc(&cold, "changed"))
    });
    assert_eq!(reset_outcome(&e), Outcome::Replayed);
    close(e);
}

#[test]
fn test_a_log_that_cannot_be_replayed_refuses_to_open_and_changes_nothing() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let fs = PageReadFs::new();
    seed(dir.path(), &fs, false);

    fs.fail_reads_after(-1);
    let e = open(dir.path(), &fs);
    let restore_reads = fs.page_reads();
    let mut items: Model = BTreeMap::new();
    write(
        &e,
        ITEMS,
        &mut items,
        &[(id_of(DOCS - 1), Some("logged".to_string()))],
    );
    if let Err(err) = e.flush_log() {
        panic!("the log could not be flushed: {err}");
    }
    e.abandon();
    let before = folder_state(dir.path());

    let (captured, restore_log) = capture_log();
    fs.fail_reads_after(restore_reads);
    let opened = catch_unwind(AssertUnwindSafe(|| {
        let files: Arc<dyn Fs> = Arc::new(fs.clone());
        ariane::open(Options {
            folder: dir.path().to_path_buf(),
            shards: 4,
            durability: journal::Mode::Sync,
            segment_size: 4 << 10,
            fs: Some(files),
            ..Options::default()
        })
    }));
    fs.fail_reads_after(-1);
    drop(restore_log);
    let text = captured.text();
    match opened {
        Ok(Err(err)) => {
            let msg = err.to_string();
            assert!(
                msg.starts_with("cannot replay the log: a logged batch could not be applied (lsn "),
                "{msg}"
            );
            assert!(
                msg.ends_with("; restore a backup if this failure repeats"),
                "{msg}"
            );
        }
        Ok(Ok(e)) => {
            e.abandon();
            panic!("the engine opened while its log could not be replayed");
        }
        Err(_) => panic!("opening the engine panicked instead of returning an error"),
    }
    let failed: Vec<&str> = text.lines().filter(|l| l.contains(FAILED_BATCH)).collect();
    assert_eq!(failed.len(), 1, "{text}");
    assert!(failed[0].contains("level=ERROR"), "{text}");
    assert!(failed[0].contains("err=\"pagetree: "), "{text}");
    assert!(!text.contains("logged"), "{text}");
    assert!(
        folder_state(dir.path()) == before,
        "the failed replay changed the data folder"
    );

    let e = open(dir.path(), &fs);
    assert_eq!(
        body_of(&e, ITEMS, &id_of(DOCS - 1)).as_deref(),
        Some("logged")
    );
    close(e);
}

#[test]
fn test_a_checkpoint_in_progress_does_not_commit_after_a_failed_batch() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let fs = PageReadFs::new();
    seed(dir.path(), &fs, true);
    let e = open(dir.path(), &fs);
    let mut items: Model = BTreeMap::new();
    let changed: Vec<(String, Option<String>)> = (0..DOCS / 2)
        .map(|i| (id_of(i), Some("second".to_string())))
        .collect();
    for chunk in changed.chunks(50) {
        write(&e, ITEMS, &mut items, chunk);
    }
    let before = manifests(dir.path());

    fs.hold_checkpoint_writes(true);
    let held = e.clone();
    let checkpointer = match thread::Builder::new()
        .name(CHECKPOINT_THREAD.to_string())
        .spawn(move || held.checkpoint().map_err(|err| err.to_string()))
    {
        Ok(h) => h,
        Err(err) => panic!("cannot start the checkpoint: {err}"),
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while fs.held_checkpoint_writes() == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "the checkpoint never wrote a page"
        );
        thread::sleep(std::time::Duration::from_millis(1));
    }

    stop_on_cold_read(&e, &fs, |_| {});
    fs.hold_checkpoint_writes(false);

    let done = match checkpointer.join() {
        Ok(res) => res,
        Err(_) => panic!("the checkpoint panicked"),
    };
    assert!(
        done.is_err(),
        "the checkpoint committed after the failed batch"
    );
    assert_eq!(
        manifests(dir.path()),
        before,
        "a manifest was written after the failed batch"
    );
    e.abandon();
}

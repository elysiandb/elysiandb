use std::collections::BTreeMap;
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::thread;

use elysiandb::ariane::{
    self, Engine, INDEX_FILTER, INDEX_SEARCH, IndexSpec, LOG_FOLDER, MANIFEST_FILE, Options,
};
use elysiandb::durable::{self, DirEntry, File, Fs, FsError, OpenFlags, OsFs};
use elysiandb::gocompat::errors::{self, BoxError};
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::gocompat::time::Duration as GoDuration;
use elysiandb::journal::{self, KIND_DOC_MOVE, KIND_DOC_PUT, Location};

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

#[derive(Clone)]
struct PageReadFs {
    inner: Arc<dyn Fs>,
    failing: Arc<AtomicBool>,
    holding: Arc<AtomicBool>,
    held: Arc<AtomicI64>,
}

impl PageReadFs {
    fn new() -> PageReadFs {
        PageReadFs {
            inner: Arc::new(OsFs),
            failing: Arc::new(AtomicBool::new(false)),
            holding: Arc::new(AtomicBool::new(false)),
            held: Arc::new(AtomicI64::new(0)),
        }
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

        if self.page && self.failing.load(Ordering::SeqCst) {
            return (0, Some(FsError::bare(io::Error::other("read refused"))));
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

    fs.fail_reads(true);
    let stopped = catch_unwind(AssertUnwindSafe(|| -> Result<(), BoxError> {
        e.update(|tx| {
            tx.put(ITEMS, first.as_bytes(), &doc(&first, &"changed".repeat(20)))?;
            tx.put(ITEMS, last.as_bytes(), &doc(&last, "changed"))
        })
    }));
    fs.fail_reads(false);
    assert!(
        stopped.is_err(),
        "the batch was not stopped by the read error"
    );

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
    fs.fail_reads(true);
    let stopped = catch_unwind(AssertUnwindSafe(|| -> Result<(), BoxError> {
        e.update(|tx| {
            f(tx);
            tx.put(OTHERS, cold.as_bytes(), &doc(&cold, "changed"))
        })
    }));
    fs.fail_reads(false);
    assert!(
        stopped.is_err(),
        "the batch was not stopped by the read error"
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

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use elysiandb::ariane::{
    self, Engine, LOG_FOLDER, MANIFEST_FILE, Manifest, Options, PageKind, decode_slot_value,
    parse_manifest,
};
use elysiandb::durable::{
    DirEntry, File, Fs, FsError, OpenFlags, OsFile, OsFs, PAGE_HEADER_SIZE, PAGES_FOLDER,
    page_segment_name,
};
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::journal;

use crate::tempdir::TempDir;

const DOCS: usize = 600;
const SEGMENT: i64 = 4 << 10;
const PAGE_SEGMENT: i64 = 16 << 10;
const GUARD: Duration = Duration::from_secs(30);
const UNSEEN: Duration = Duration::from_secs(5);
const ALPHA: &[u8] = b"alpha";
const BETA: &[u8] = b"beta";
const COUNT_THREAD: &str = "recount";
const RELEASE_THREAD: &str = "release-values";

type Docs = BTreeMap<String, String>;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Armed {
    thread: &'static str,
    reached: SyncSender<()>,
    release: Receiver<()>,
}

struct Gate {
    reached: Receiver<()>,
    release: SyncSender<()>,
}

impl Gate {
    fn reached(&self) -> bool {
        self.reached.recv_timeout(UNSEEN).is_ok()
    }

    fn release(&self) {
        let _ = self.release.send(());
    }
}

#[derive(Default)]
struct Disk {
    armed: Mutex<Vec<Armed>>,
    full: AtomicBool,
}

impl Disk {
    fn arm(&self, thread: &'static str) -> Gate {
        let (reached_tx, reached) = mpsc::sync_channel(1);
        let (release, release_rx) = mpsc::sync_channel(1);
        lock(&self.armed).push(Armed {
            thread,
            reached: reached_tx,
            release: release_rx,
        });
        Gate { reached, release }
    }

    fn pause(&self, path: &Path) {
        if !path.components().any(|c| c.as_os_str() == PAGES_FOLDER) {
            return;
        }
        let current = thread::current();
        let armed = {
            let mut armed = lock(&self.armed);
            let at = armed.iter().position(|a| current.name() == Some(a.thread));
            at.map(|i| armed.remove(i))
        };
        if let Some(a) = armed {
            let _ = a.reached.send(());
            let _ = a.release.recv_timeout(GUARD);
        }
    }
}

struct GateFs {
    disk: Arc<Disk>,
}

impl Fs for GateFs {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        Ok(Arc::new(GateFile {
            file: OsFs.open_file(path, flags, mode)?,
            path: path.to_path_buf(),
            disk: self.disk.clone(),
        }))
    }

    fn remove(&self, path: &Path) -> Result<(), FsError> {
        OsFs.remove(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<(), FsError> {
        let manifest = to
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with(MANIFEST_FILE));
        if manifest && self.disk.full.load(Ordering::SeqCst) {
            return Err(FsError::new(
                "rename",
                to,
                std::io::Error::from_raw_os_error(libc::ENOSPC),
            ));
        }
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

struct GateFile {
    file: Arc<dyn File>,
    path: PathBuf,
    disk: Arc<Disk>,
}

impl File for GateFile {
    fn read_at(&self, buf: &mut [u8], off: u64) -> (usize, Option<FsError>) {
        self.disk.pause(&self.path);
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

    fn os_file(&self) -> Option<&OsFile> {
        self.file.os_file()
    }
}

fn options(dir: &Path, disk: &Arc<Disk>, background: bool) -> Options {
    Options {
        folder: dir.to_path_buf(),
        shards: 4,
        durability: journal::Mode::Write,
        segment_size: SEGMENT,
        page_segment_size: PAGE_SEGMENT,
        cache_bytes: 1,
        page_cache_bytes: 64 << 10,
        index_workers: 1,
        retired_file_grace: Duration::from_nanos(1),
        background,
        fs: Some(Arc::new(GateFs { disk: disk.clone() })),
        ..Options::default()
    }
}

fn open(dir: &Path, disk: &Arc<Disk>, background: bool) -> Arc<Engine> {
    ariane::open(options(dir, disk, background)).unwrap_or_else(|e| panic!("{e}"))
}

fn close(e: &Engine) {
    e.close().unwrap_or_else(|e| panic!("{e}"));
}

fn checkpoint(e: &Engine) {
    e.checkpoint().unwrap_or_else(|e| panic!("{e}"));
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let began = Instant::now();
    while !done() {
        assert!(began.elapsed() < GUARD, "{what}");
        thread::sleep(Duration::from_millis(20));
    }
}

fn put(e: &Engine, entity: &[u8], want: &mut Docs, i: usize, round: &str) {
    let id = format!("{}-{i:04}", String::from_utf8_lossy(entity));
    let value = format!("{round}-{i:04}-{}", "x".repeat(24));
    let doc = Map::from([
        ("id".to_string(), Value::String(id.clone())),
        ("v".to_string(), Value::String(value.clone())),
    ]);
    e.update(|tx| {
        tx.ensure_type(entity);
        tx.put(entity, id.as_bytes(), &doc)
    })
    .unwrap_or_else(|e| panic!("{e}"));
    want.insert(id, value);
}

fn fill(e: &Engine, alpha: &mut Docs, beta: &mut Docs, docs: usize, round: &str) {
    for i in 0..docs {
        put(e, ALPHA, alpha, i, round);
        put(e, BETA, beta, i, round);
    }
}

fn reset(e: &Engine, entity: &[u8]) {
    e.update(|tx| {
        tx.reset_entity(entity);
        Ok(())
    })
    .unwrap_or_else(|e| panic!("{e}"));
}

fn check(e: &Engine, entity: &[u8], want: &Docs) {
    let mut missing = Vec::new();
    e.update(|tx| {
        missing.clear();
        for (id, value) in want {
            let found = tx.read(entity, id.as_bytes());
            if found.and_then(|d| d.get("v").and_then(Value::as_str).map(str::to_string))
                != Some(value.clone())
            {
                missing.push(id.clone());
            }
        }
        Ok(())
    })
    .unwrap_or_else(|e| panic!("{e}"));
    assert!(
        missing.is_empty(),
        "{} of {} documents do not match, the first is {}",
        missing.len(),
        want.len(),
        missing[0]
    );
}

fn manifest(dir: &Path) -> Manifest {
    let data = std::fs::read(dir.join(MANIFEST_FILE)).unwrap();
    parse_manifest(&data).unwrap_or_else(|e| panic!("{e}"))
}

fn has_version(dir: &Path) -> bool {
    !manifest(dir).version.is_empty()
}

fn as_written_before(dir: &Path, tweak: impl FnOnce(&mut Manifest)) {
    let mut m = manifest(dir);
    m.version.clear();
    tweak(&mut m);
    std::fs::write(dir.join(MANIFEST_FILE), m.encode().unwrap()).unwrap();
}

fn empty_count(m: &mut Manifest) {
    m.live.clear();
}

fn small_count(m: &mut Manifest) {
    for n in m.live.values_mut() {
        *n = 1;
    }
}

fn inflated_count(m: &mut Manifest) {
    for n in m.live.values_mut() {
        *n += 1000;
    }
}

fn older_folder(tweak: impl FnOnce(&mut Manifest)) -> (TempDir, Docs, Docs) {
    let dir = TempDir::new();
    let (mut alpha, mut beta) = (Docs::new(), Docs::new());
    let e = open(dir.path(), &Arc::default(), false);
    fill(&e, &mut alpha, &mut beta, DOCS, "first");
    checkpoint(&e);
    close(&e);
    as_written_before(dir.path(), tweak);
    (dir, alpha, beta)
}

fn files(dir: &Path, folder: &str) -> BTreeSet<PathBuf> {
    std::fs::read_dir(dir.join(folder))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect()
}

fn gone(before: &BTreeSet<PathBuf>) -> Vec<&PathBuf> {
    before.iter().filter(|path| !path.exists()).collect()
}

fn slot_sums(e: &Engine) -> BTreeMap<Vec<u8>, i64> {
    let mut sums: BTreeMap<Vec<u8>, i64> = BTreeMap::new();
    assert!(e.read_pages(|read| {
        if read.kind != PageKind::Documents {
            return;
        }
        let page = read.page.unwrap_or_else(|e| panic!("{e}"));
        if !page.leaf() {
            return;
        }
        for i in 0..page.len() {
            let loc = decode_slot_value(0, page.val(i)).loc;
            *sums
                .entry(loc.segment.to_string().into_bytes())
                .or_default() += i64::from(loc.length);
        }
    }));
    sums
}

fn force_checkpoint(e: &Engine) {
    e.compact_pages().unwrap_or_else(|e| panic!("{e}"));
}

fn count_is_exact(e: &Engine, dir: &Path) {
    until("the count never matched the documents", || {
        force_checkpoint(e);
        let m = manifest(dir);
        !m.version.is_empty() && m.live == slot_sums(e)
    });
}

#[test]
fn a_new_folder_records_the_version_and_is_not_counted() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (mut alpha, mut beta) = (Docs::new(), Docs::new());
    let e = open(dir.path(), &Arc::default(), true);
    fill(&e, &mut alpha, &mut beta, 20, "first");
    close(&e);
    assert!(has_version(dir.path()));

    let disk = Arc::new(Disk::default());
    let gate = disk.arm(COUNT_THREAD);
    let e = open(dir.path(), &disk, true);
    assert!(
        gate.reached
            .recv_timeout(Duration::from_millis(500))
            .is_err()
    );
    check(&e, ALPHA, &alpha);
    close(&e);
}

#[test]
fn no_segment_is_removed_before_the_count_is_done() {
    let _serial = crate::serial();
    let (dir, mut alpha, mut beta) = older_folder(empty_count);
    let segments = files(dir.path(), LOG_FOLDER);

    let disk = Arc::new(Disk::default());
    let gate = disk.arm(COUNT_THREAD);
    let e = open(dir.path(), &disk, true);
    let held = gate.reached();
    for round in ["second", "third"] {
        put(&e, ALPHA, &mut alpha, 0, round);
        put(&e, BETA, &mut beta, 0, round);
        checkpoint(&e);
    }
    assert_eq!(gone(&segments), Vec::<&PathBuf>::new());
    assert!(held);
    assert!(!has_version(dir.path()));
    assert_eq!(e.stats().live_bytes, 0);

    gate.release();
    count_is_exact(&e, dir.path());
    close(&e);

    let e = open(dir.path(), &Arc::default(), true);
    check(&e, ALPHA, &alpha);
    check(&e, BETA, &beta);
    close(&e);
}

#[test]
fn no_segment_is_removed_before_a_small_count_is_done() {
    let _serial = crate::serial();
    let mut counted = Vec::new();
    let (dir, mut alpha, beta) = older_folder(|m| {
        counted = m.live.keys().cloned().collect();
        small_count(m);
    });
    assert!(counted.len() > 3);
    let segments = files(dir.path(), LOG_FOLDER);

    let disk = Arc::new(Disk::default());
    let gate = disk.arm(COUNT_THREAD);
    let e = open(dir.path(), &disk, true);
    let held = gate.reached();
    for (first, round) in [(0, "second"), (4, "third")] {
        for i in (first..DOCS).step_by(8) {
            put(&e, ALPHA, &mut alpha, i, round);
        }
        checkpoint(&e);
    }
    assert_eq!(gone(&segments), Vec::<&PathBuf>::new());
    assert!(held);
    assert!(!has_version(dir.path()));
    let live = manifest(dir.path()).live;
    let emptied = counted.iter().filter(|id| !live.contains_key(*id)).count();
    assert!(
        emptied > counted.len() / 2,
        "only {emptied} of {} counts reached zero",
        counted.len()
    );
    assert_eq!(e.stats().live_bytes, 0);

    gate.release();
    count_is_exact(&e, dir.path());
    close(&e);

    let e = open(dir.path(), &Arc::default(), true);
    check(&e, ALPHA, &alpha);
    check(&e, BETA, &beta);
    close(&e);
}

#[test]
fn a_type_emptied_in_the_log_is_subtracted_once() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (mut alpha, mut beta) = (Docs::new(), Docs::new());
    let e = open(dir.path(), &Arc::default(), false);
    fill(&e, &mut alpha, &mut beta, DOCS, "first");
    checkpoint(&e);
    checkpoint(&e);
    reset(&e, ALPHA);
    e.abandon();
    as_written_before(dir.path(), |_| {});

    let disk = Arc::new(Disk::default());
    let gate = disk.arm(RELEASE_THREAD);
    let e = open(dir.path(), &disk, true);
    let held = gate.reached();
    until("the count was never recorded", || has_version(dir.path()));
    assert!(held);

    gate.release();
    thread::sleep(Duration::from_secs(1));
    force_checkpoint(&e);
    check(&e, BETA, &beta);
    count_is_exact(&e, dir.path());
    close(&e);

    let e = open(dir.path(), &Arc::default(), true);
    check(&e, BETA, &beta);
    close(&e);
}

#[test]
fn writes_and_resets_during_the_count_are_counted_once() {
    let _serial = crate::serial();
    let (dir, mut alpha, mut beta) = older_folder(inflated_count);

    let disk = Arc::new(Disk::default());
    let gate = disk.arm(COUNT_THREAD);
    let e = open(dir.path(), &disk, true);
    let held = gate.reached();
    for i in 0..40 {
        put(&e, BETA, &mut beta, i, "second");
    }
    checkpoint(&e);
    reset(&e, ALPHA);
    alpha.clear();
    checkpoint(&e);
    for i in 0..40 {
        put(&e, ALPHA, &mut alpha, i, "third");
    }
    checkpoint(&e);

    gate.release();
    count_is_exact(&e, dir.path());
    assert!(held);
    check(&e, ALPHA, &alpha);
    check(&e, BETA, &beta);
    close(&e);
}

#[test]
fn pages_removed_during_the_count_are_still_read() {
    let _serial = crate::serial();
    let (dir, mut alpha, mut beta) = older_folder(inflated_count);
    let pages = files(dir.path(), PAGES_FOLDER);

    let disk = Arc::new(Disk::default());
    let gate = disk.arm(COUNT_THREAD);
    let e = open(dir.path(), &disk, true);
    let held = gate.reached();
    for round in ["second", "third", "fourth"] {
        fill(&e, &mut alpha, &mut beta, DOCS, round);
        force_checkpoint(&e);
    }
    let removed = gone(&pages).len();

    gate.release();
    count_is_exact(&e, dir.path());
    assert!(held);
    assert!(removed > 0, "no page file was removed during the count");
    close(&e);
}

#[test]
fn space_comes_back_after_a_full_disk_without_any_write() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (mut alpha, mut beta) = (Docs::new(), Docs::new());
    let e = open(dir.path(), &Arc::default(), false);
    put(&e, ALPHA, &mut alpha, 0, "first");
    checkpoint(&e);
    fill(&e, &mut alpha, &mut beta, 100, "first");
    fill(&e, &mut alpha, &mut beta, 100, "second");
    let mut unused = files(dir.path(), LOG_FOLDER);
    checkpoint(&e);
    e.abandon();
    as_written_before(dir.path(), |m| {
        unused.retain(|path| {
            let id: u32 = path.file_stem().unwrap().to_str().unwrap().parse().unwrap();
            !m.live.contains_key(id.to_string().as_bytes()) && id < m.segment
        });
        for path in &unused {
            let id: u32 = path.file_stem().unwrap().to_str().unwrap().parse().unwrap();
            m.live.insert(id.to_string().into_bytes(), 100);
        }
    });
    assert!(!unused.is_empty());
    assert_eq!(gone(&unused), Vec::<&PathBuf>::new());

    let disk = Arc::new(Disk::default());
    disk.full.store(true, Ordering::SeqCst);
    let e = open(dir.path(), &disk, true);
    thread::sleep(Duration::from_millis(2500));
    assert_eq!(gone(&unused), Vec::<&PathBuf>::new());
    assert!(!has_version(dir.path()));

    disk.full.store(false, Ordering::SeqCst);
    until("the space never came back", || {
        gone(&unused).len() == unused.len()
    });
    check(&e, ALPHA, &alpha);
    check(&e, BETA, &beta);
    close(&e);
}

fn stop_while_counting(stop: impl FnOnce(&Engine) + Send + 'static) {
    let (dir, alpha, beta) = older_folder(empty_count);
    let segments = files(dir.path(), LOG_FOLDER);

    let disk = Arc::new(Disk::default());
    let gate = disk.arm(COUNT_THREAD);
    let e = open(dir.path(), &disk, true);
    let held = gate.reached();
    let stopping = {
        let e = e.clone();
        thread::spawn(move || stop(&e))
    };
    until("the engine never closed", || e.is_closed());
    gate.release();
    stopping.join().unwrap();
    assert!(held);
    assert!(!has_version(dir.path()));
    assert_eq!(gone(&segments), Vec::<&PathBuf>::new());

    let e = open(dir.path(), &Arc::default(), true);
    until("the count was never recorded", || has_version(dir.path()));
    check(&e, ALPHA, &alpha);
    check(&e, BETA, &beta);
    close(&e);
}

#[test]
fn a_clean_stop_during_the_count_records_no_version() {
    let _serial = crate::serial();
    stop_while_counting(close);
}

#[test]
fn a_sudden_stop_during_the_count_records_no_version() {
    let _serial = crate::serial();
    stop_while_counting(Engine::abandon);
}

#[test]
fn a_sudden_stop_before_the_next_checkpoint_records_no_version() {
    let _serial = crate::serial();
    let (dir, alpha, beta) = older_folder(empty_count);
    let segments = files(dir.path(), LOG_FOLDER);

    let disk = Arc::new(Disk::default());
    disk.full.store(true, Ordering::SeqCst);
    let e = open(dir.path(), &disk, true);
    thread::sleep(Duration::from_millis(2500));
    e.abandon();
    assert!(!has_version(dir.path()));
    assert_eq!(gone(&segments), Vec::<&PathBuf>::new());

    let e = open(dir.path(), &Arc::default(), true);
    until("the count was never recorded", || has_version(dir.path()));
    check(&e, ALPHA, &alpha);
    check(&e, BETA, &beta);
    close(&e);
}

#[test]
fn a_command_removes_nothing_and_records_no_version() {
    let _serial = crate::serial();
    let (dir, mut alpha, beta) = older_folder(empty_count);
    let segments = files(dir.path(), LOG_FOLDER);

    let e = open(dir.path(), &Arc::default(), false);
    for round in ["second", "third"] {
        put(&e, ALPHA, &mut alpha, 0, round);
        checkpoint(&e);
    }
    assert_eq!(e.compact(8).unwrap_or_else(|e| panic!("{e}")), 0);
    close(&e);
    assert_eq!(gone(&segments), Vec::<&PathBuf>::new());
    assert!(!has_version(dir.path()));

    let e = open(dir.path(), &Arc::default(), true);
    until("the count was never recorded", || has_version(dir.path()));
    check(&e, ALPHA, &alpha);
    check(&e, BETA, &beta);
    close(&e);
}

fn damage_a_document_page(dir: &Path) {
    let copy = open(dir, &Arc::default(), false);
    let mut found = None;
    copy.read_pages(|read| {
        if found.is_none()
            && read.entity == ALPHA
            && read.kind == PageKind::Documents
            && read.page.as_ref().is_ok_and(|p| p.leaf())
        {
            found = Some((read.segment, read.offset));
        }
    });
    copy.abandon();

    let (segment, offset) = found.unwrap();
    let path = dir.join(PAGES_FOLDER).join(page_segment_name(segment));
    let mut data = std::fs::read(&path).unwrap();
    data[(offset + PAGE_HEADER_SIZE) as usize] ^= 0xff;
    std::fs::write(&path, data).unwrap();
}

#[test]
fn an_unreadable_page_blocks_removal_and_leaves_the_server_open() {
    let _serial = crate::serial();
    let (dir, _, mut beta) = older_folder(empty_count);
    let segments = files(dir.path(), LOG_FOLDER);
    let mut added = Docs::new();
    damage_a_document_page(dir.path());

    let e = open(dir.path(), &Arc::default(), true);
    thread::sleep(Duration::from_millis(2500));
    put(&e, BETA, &mut beta, 0, "second");
    put(&e, BETA, &mut added, DOCS, "second");
    checkpoint(&e);
    checkpoint(&e);
    check(&e, BETA, &beta);
    check(&e, BETA, &added);
    assert_eq!(e.stats().live_bytes, 0);
    close(&e);
    assert!(!has_version(dir.path()));
    assert_eq!(gone(&segments), Vec::<&PathBuf>::new());
}

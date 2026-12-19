use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

use elysiandb::ariane::{self, Engine, LOG_FOLDER, MANIFEST_FILE, Options};
use elysiandb::durable::{
    self, DirEntry, File, Fs, FsError, OpenFlags, OsFs, PAGES_FOLDER, PageStore, dir_sync_result,
    open_page_store, write_file_atomic,
};
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::journal;
use elysiandb::pagetree::{Loader, Token, Tree};
use elysiandb::sync::Mutex;

use crate::tempdir::TempDir;

const MIGRATION_FOLDER: &str = ".migration";

type RenameMatch = Box<dyn Fn(&Path, &Path) -> bool + Send + Sync>;

#[derive(Default)]
struct DirSyncState {
    page_dir_failures: AtomicUsize,
    log_dir_failing: AtomicBool,
    page_removes_fail: AtomicBool,
    after_rename: Mutex<Option<RenameMatch>>,
    fail_next_dir_sync: Mutex<Option<ThreadId>>,
    dir_sync_failures: AtomicUsize,
}

#[derive(Clone)]
struct DirSyncFs {
    inner: Arc<dyn Fs>,
    st: Arc<DirSyncState>,
}

impl DirSyncFs {
    fn new() -> DirSyncFs {
        DirSyncFs {
            inner: Arc::new(OsFs),
            st: Arc::new(DirSyncState::default()),
        }
    }

    fn fail_page_dir_syncs(&self, n: usize) {
        self.st.page_dir_failures.store(n, Ordering::SeqCst);
    }

    fn fail_log_dir_syncs(&self, on: bool) {
        self.st.log_dir_failing.store(on, Ordering::SeqCst);
    }

    fn fail_page_removes(&self, on: bool) {
        self.st.page_removes_fail.store(on, Ordering::SeqCst);
    }

    fn fail_dir_sync_after_rename(&self, m: RenameMatch) {
        *self.st.after_rename.lock() = Some(m);
    }

    fn failures(&self) -> usize {
        self.st.dir_sync_failures.load(Ordering::SeqCst)
    }

    fn injected(&self, path: &Path) -> Result<(), FsError> {
        self.st.dir_sync_failures.fetch_add(1, Ordering::SeqCst);
        self.inner.sync_dir(path)?;
        dir_sync_result(path, Err(io::Error::from_raw_os_error(libc::EIO)))
    }
}

fn is_page_folder(path: &Path) -> bool {
    path.file_name().is_some_and(|n| n == PAGES_FOLDER)
}

fn is_page_file(path: &Path) -> bool {
    path.extension().is_some_and(|x| x == "pgs")
}

impl Fs for DirSyncFs {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        self.inner.open_file(path, flags, mode)
    }

    fn remove(&self, path: &Path) -> Result<(), FsError> {
        if is_page_file(path) && self.st.page_removes_fail.load(Ordering::SeqCst) {
            return Err(FsError::new(
                "remove",
                path,
                io::Error::from_raw_os_error(libc::EIO),
            ));
        }
        self.inner.remove(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<(), FsError> {
        self.inner.rename(from, to)?;
        let mut armed = self.st.after_rename.lock();
        if armed.as_ref().is_some_and(|m| m(from, to)) {
            *armed = None;
            *self.st.fail_next_dir_sync.lock() = Some(thread::current().id());
        }
        Ok(())
    }

    fn read_dir(&self, path: &Path) -> Result<Vec<DirEntry>, FsError> {
        self.inner.read_dir(path)
    }

    fn mkdir_all(&self, path: &Path, mode: u32) -> Result<(), FsError> {
        self.inner.mkdir_all(path, mode)
    }

    fn sync_dir(&self, path: &Path) -> Result<(), FsError> {
        let mine = {
            let mut next = self.st.fail_next_dir_sync.lock();
            let mine = *next == Some(thread::current().id());
            if mine {
                *next = None;
            }
            mine
        };
        if mine {
            return self.injected(path);
        }
        if is_page_folder(path)
            && self
                .st
                .page_dir_failures
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |v| v.checked_sub(1))
                .is_ok()
        {
            return self.injected(path);
        }
        if path.file_name().is_some_and(|n| n == LOG_FOLDER)
            && self.st.log_dir_failing.load(Ordering::SeqCst)
        {
            return self.injected(path);
        }
        self.inner.sync_dir(path)
    }
}

fn id(i: usize) -> String {
    format!("doc{i:06}")
}

fn doc(key: &str, v: &str) -> Map {
    let mut m = Map::new();
    m.insert("id".to_string(), Value::String(key.to_string()));
    m.insert("v".to_string(), Value::String(v.to_string()));
    m.insert("pad".to_string(), Value::String("p".repeat(120)));
    m
}

fn put_range(e: &Engine, from: usize, to: usize, v: &str) {
    e.update(|tx| {
        tx.ensure_type(b"a");
        for i in from..to {
            let key = id(i);
            tx.put(b"a", key.as_bytes(), &doc(&key, v))?;
        }
        Ok(())
    })
    .unwrap_or_else(|err| panic!("{err}"));
}

fn check_range(e: &Engine, from: usize, to: usize, v: &str) {
    let snap = e.snapshot(b"a");
    for i in from..to {
        let d = snap
            .get(id(i).as_bytes())
            .unwrap_or_else(|| panic!("document {} is missing", id(i)));
        let m = d.decode().unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(
            m.get("v").and_then(Value::as_str),
            Some(v),
            "document {} is wrong",
            id(i)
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
        background: false,
        dirty_flush_bytes: 64 << 20,
        fs,
        ..Options::default()
    }
}

fn open(opts: Options) -> Arc<Engine> {
    ariane::open(opts).unwrap_or_else(|err| panic!("{err}"))
}

fn page_segments(dir: &Path) -> BTreeSet<(String, u64)> {
    let mut out = BTreeSet::new();
    let Ok(entries) = std::fs::read_dir(dir.join(PAGES_FOLDER)) else {
        return out;
    };
    for entry in entries {
        let entry = entry.unwrap_or_else(|err| panic!("{err}"));
        if is_page_file(&entry.path()) {
            let size = entry.metadata().map(|m| m.len()).unwrap_or_default();
            out.insert((entry.file_name().to_string_lossy().into_owned(), size));
        }
    }
    out
}

fn names(set: &BTreeSet<(String, u64)>) -> BTreeSet<String> {
    set.iter().map(|(n, _)| n.clone()).collect()
}

fn copy_tree(from: &Path, to: &Path) {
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

fn documents(e: &Engine) -> usize {
    let mut n = 0usize;
    for t in e.types() {
        e.snapshot(&t).ascend(0, |_| {
            n += 1;
            true
        });
    }
    n
}

#[test]
fn a_folder_sync_error_is_reported_unless_the_folder_cannot_be_synced() {
    let path = Path::new("/data");
    assert!(dir_sync_result(path, Ok(())).is_ok());
    for code in [libc::EINVAL, libc::ENOTSUP, libc::EOPNOTSUPP] {
        assert!(
            dir_sync_result(path, Err(io::Error::from_raw_os_error(code))).is_ok(),
            "errno {code} was reported"
        );
    }
    for code in [libc::EIO, libc::ENOSPC, libc::EROFS, libc::EBADF] {
        let err = dir_sync_result(path, Err(io::Error::from_raw_os_error(code)))
            .expect_err("the folder sync error was dropped");
        assert_eq!(err.op(), Some("sync"));
        assert_eq!(err.path(), Some(path));
        assert_eq!(err.io_error().raw_os_error(), Some(code));
    }
}

#[test]
fn the_os_syncs_a_real_folder_and_reports_a_missing_one() {
    let tmp = TempDir::new();
    durable::OS
        .sync_dir(tmp.path())
        .unwrap_or_else(|err| panic!("{err}"));

    let missing = tmp.path().join("missing");
    let err = durable::OS
        .sync_dir(&missing)
        .expect_err("a missing folder was synced");
    assert_eq!(err.op(), Some("open"));
}

#[test]
fn the_os_reports_a_sync_error_and_keeps_an_unsupported_one_quiet() {
    let res = durable::OS.sync_dir(Path::new("/dev/null"));
    if cfg!(target_vendor = "apple") {
        let err = res.expect_err("the sync error of /dev/null was dropped");
        assert_eq!(err.op(), Some("sync"));
        assert_eq!(err.io_error().raw_os_error(), Some(libc::ENODEV));
    } else {
        res.unwrap_or_else(|err| panic!("an unsupported sync was reported: {err}"));
    }
}

#[test]
fn an_atomic_write_reports_a_folder_sync_error_after_the_rename() {
    let tmp = TempDir::new();
    let target = tmp.path().join("file");
    std::fs::write(&target, b"old").unwrap_or_else(|err| panic!("{err}"));

    let fs = DirSyncFs::new();
    let want = target.clone();
    fs.fail_dir_sync_after_rename(Box::new(move |_, to| to == want));

    let err = write_file_atomic(&fs, &target, |w| w.write(b"new"))
        .expect_err("the folder sync error was dropped");
    assert_eq!(err.op(), Some("sync"));
    assert_eq!(fs.failures(), 1);
    assert_eq!(
        std::fs::read(&target).unwrap_or_else(|err| panic!("{err}")),
        b"new"
    );
    assert!(!tmp.path().join("file.tmp").exists());

    write_file_atomic(&fs, &target, |w| w.write(b"again")).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(
        std::fs::read(&target).unwrap_or_else(|err| panic!("{err}")),
        b"again"
    );
}

#[test]
fn a_page_segment_left_by_a_folder_sync_error_is_removed_and_the_next_rotation_succeeds() {
    let _serial = crate::serial();
    let tmp = TempDir::new();
    let fs = DirSyncFs::new();
    let e = open(options(tmp.path(), Some(Arc::new(fs.clone()))));
    put_range(&e, 0, 300, "one");
    let before = page_segments(tmp.path());

    fs.fail_page_dir_syncs(1);
    assert!(e.checkpoint().is_err(), "the folder sync error was dropped");
    assert_eq!(fs.failures(), 1);
    assert_eq!(
        page_segments(tmp.path()),
        before,
        "the segment created before the error was kept"
    );
    assert!(!e.checkpoints_stopped());

    e.checkpoint().unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(page_segments(tmp.path()).len(), before.len() + 1);
    put_range(&e, 300, 400, "two");
    e.checkpoint().unwrap_or_else(|err| panic!("{err}"));
    e.close().unwrap_or_else(|err| panic!("{err}"));

    let e = open(options(tmp.path(), None));
    check_range(&e, 0, 300, "one");
    check_range(&e, 300, 400, "two");
    e.close().unwrap_or_else(|err| panic!("{err}"));
}

#[test]
fn a_page_segment_that_cannot_be_removed_does_not_block_the_next_rotation() {
    let _serial = crate::serial();
    let tmp = TempDir::new();
    let fs = DirSyncFs::new();
    let e = open(options(tmp.path(), Some(Arc::new(fs.clone()))));
    put_range(&e, 0, 300, "one");
    let before = page_segments(tmp.path());

    fs.fail_page_dir_syncs(1);
    fs.fail_page_removes(true);
    assert!(e.checkpoint().is_err(), "the folder sync error was dropped");
    fs.fail_page_removes(false);
    let left = page_segments(tmp.path());
    let orphans: Vec<_> = left.difference(&before).cloned().collect();
    assert_eq!(orphans.len(), 1, "{left:?}");
    let orphan = orphans[0].0.clone();
    assert_eq!(orphans[0].1, 0, "the orphan segment holds data");

    put_range(&e, 300, 400, "two");
    e.checkpoint().unwrap_or_else(|err| panic!("{err}"));
    put_range(&e, 400, 450, "three");
    e.checkpoint().unwrap_or_else(|err| panic!("{err}"));
    let after = page_segments(tmp.path());
    assert!(after.contains(&(orphan.clone(), 0)), "{after:?}");
    e.close().unwrap_or_else(|err| panic!("{err}"));

    let e = open(options(tmp.path(), None));
    check_range(&e, 0, 300, "one");
    check_range(&e, 300, 400, "two");
    check_range(&e, 400, 450, "three");
    assert!(page_segments(tmp.path()).contains(&(orphan.clone(), 0)));
    put_range(&e, 450, 500, "four");
    e.checkpoint().unwrap_or_else(|err| panic!("{err}"));
    assert!(
        !names(&page_segments(tmp.path())).contains(&orphan),
        "the orphan segment was not cleaned"
    );
    e.close().unwrap_or_else(|err| panic!("{err}"));

    let e = open(options(tmp.path(), None));
    check_range(&e, 0, 300, "one");
    check_range(&e, 300, 400, "two");
    check_range(&e, 400, 450, "three");
    check_range(&e, 450, 500, "four");
    e.close().unwrap_or_else(|err| panic!("{err}"));
}

fn fill_tree(store: &Arc<PageStore>, prefix: &str, n: usize) -> Tree {
    let tok = Token::new();
    let ld: Arc<dyn Loader> = store.clone();
    let mut tree = Tree::new(Some(ld)).with_token(Some(&tok));
    let value = vec![b'v'; 64];
    for i in 0..n {
        tree = tree.put(format!("{prefix}-{i:06}").as_bytes(), &value).0;
    }
    tok.freeze();
    tree.with_token(None)
}

fn check_tree(tree: &Tree, prefix: &str, n: usize) {
    for i in 0..n {
        let key = format!("{prefix}-{i:06}");
        assert_eq!(
            tree.get(key.as_bytes()).as_deref(),
            Some(&[b'v'; 64][..]),
            "{key} is not read back"
        );
    }
}

#[test]
fn a_failed_rotation_never_moves_the_current_segment() {
    let tmp = TempDir::new();
    let dir = tmp.path().join(PAGES_FOLDER);
    let fs = DirSyncFs::new();
    let store = open_page_store(Some(Arc::new(fs.clone())), &dir, 1 << 30, 64 << 10)
        .unwrap_or_else(|err| panic!("{err}"));

    let first = fill_tree(&store, "first", 500);
    store
        .flush_tree(&first)
        .unwrap_or_else(|err| panic!("{err}"));
    store.sync().unwrap_or_else(|err| panic!("{err}"));
    let current = store.current_segment();
    let before = page_segments(tmp.path());

    fs.fail_page_dir_syncs(1);
    fs.fail_page_removes(true);
    assert!(store.rotate().is_err(), "the folder sync error was dropped");
    fs.fail_page_removes(false);
    assert_eq!(
        store.current_segment(),
        current,
        "a failed rotation moved the current segment"
    );
    let left = page_segments(tmp.path());
    assert_eq!(left.difference(&before).count(), 1, "{left:?}");

    let second = fill_tree(&store, "second", 500);
    store
        .flush_tree(&second)
        .unwrap_or_else(|err| panic!("{err}"));
    store.sync().unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(store.current_segment(), current + 2);

    store.set_limit(1);
    store.set_limit(1 << 30);
    check_tree(&first, "first", 500);
    check_tree(&second, "second", 500);
}

#[test]
fn a_manifest_folder_sync_error_fails_the_checkpoint_and_the_next_one_succeeds() {
    let _serial = crate::serial();
    let tmp = TempDir::new();
    let fs = DirSyncFs::new();
    let e = open(options(tmp.path(), Some(Arc::new(fs.clone()))));
    put_range(&e, 0, 300, "one");
    e.checkpoint().unwrap_or_else(|err| panic!("{err}"));
    let done = e.stats().checkpoints;
    put_range(&e, 0, 300, "two");

    let manifest = tmp.path().join(MANIFEST_FILE);
    let want = manifest.clone();
    fs.fail_dir_sync_after_rename(Box::new(move |_, to| to == want));
    let before = std::fs::read(&manifest).unwrap_or_else(|err| panic!("{err}"));
    let err = e
        .checkpoint()
        .expect_err("the folder sync error was dropped");
    assert!(
        err.to_string().contains("cannot write the manifest"),
        "{err}"
    );
    assert_eq!(fs.failures(), 1);
    assert_eq!(e.stats().checkpoints, done);
    assert_ne!(
        std::fs::read(&manifest).unwrap_or_else(|err| panic!("{err}")),
        before
    );
    check_range(&e, 0, 300, "two");

    e.checkpoint().unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(e.stats().checkpoints, done + 1);
    put_range(&e, 300, 350, "three");
    e.close().unwrap_or_else(|err| panic!("{err}"));

    let e = open(options(tmp.path(), None));
    check_range(&e, 0, 300, "two");
    check_range(&e, 300, 350, "three");
    e.close().unwrap_or_else(|err| panic!("{err}"));
}

fn migration_with_a_folder_sync_error(fail_on_manifest: bool) {
    let fixture =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/compat/testdata/v0.2.4/full");
    let tmp = TempDir::new();

    let reference = tmp.path().join("reference");
    copy_tree(&fixture, &reference);
    let e = open(options(&reference, None));
    let want = documents(&e);
    assert!(want > 0, "the fixture holds nothing");
    e.close().unwrap_or_else(|err| panic!("{err}"));

    let probe = tmp.path().join("probe");
    copy_tree(&fixture, &probe);
    let fs = DirSyncFs::new();
    let manifest = probe.join(MANIFEST_FILE);
    fs.fail_dir_sync_after_rename(Box::new(move |from, to| {
        let migrated = from
            .parent()
            .is_some_and(|p| p.file_name().is_some_and(|n| n == MIGRATION_FOLDER));
        migrated && (to == manifest) == fail_on_manifest
    }));
    let res = ariane::open(options(&probe, Some(Arc::new(fs.clone()))));
    assert!(res.is_err(), "the folder sync error was dropped");
    assert_eq!(fs.failures(), 1);
    assert_eq!(probe.join(MANIFEST_FILE).exists(), fail_on_manifest);

    let e = open(options(&probe, None));
    assert_eq!(documents(&e), want, "the data differs after a restart");
    e.close().unwrap_or_else(|err| panic!("{err}"));
}

#[test]
fn a_folder_sync_error_while_migrated_files_are_moved_fails_the_start_then_it_succeeds() {
    let _serial = crate::serial();
    migration_with_a_folder_sync_error(false);
}

#[test]
fn a_folder_sync_error_after_the_migrated_manifest_is_moved_fails_the_start_then_it_succeeds() {
    let _serial = crate::serial();
    migration_with_a_folder_sync_error(true);
}

fn put_one(e: &Engine, i: usize, v: &str) -> Result<(), String> {
    e.update(|tx| {
        tx.ensure_type(b"a");
        let key = id(i);
        tx.put(b"a", key.as_bytes(), &doc(&key, v))
    })
    .map_err(|err| err.to_string())
}

fn value(e: &Engine, i: usize) -> Option<String> {
    let d = e.snapshot(b"a").get(id(i).as_bytes())?;
    let m = d.decode().unwrap_or_else(|err| panic!("{err}"));
    m.get("v").and_then(Value::as_str).map(str::to_string)
}

fn log_segments(dir: &Path) -> usize {
    std::fs::read_dir(dir.join(LOG_FOLDER))
        .map(|rd| {
            rd.filter_map(Result::ok)
                .filter(|e| e.path().extension().is_some_and(|x| x == "seg"))
                .count()
        })
        .unwrap_or(0)
}

fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !ok() {
        assert!(Instant::now() < deadline, "{what} never happened");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_synced_write_is_not_acknowledged_while_its_new_log_segment_cannot_be_synced() {
    let _serial = crate::serial();
    let tmp = TempDir::new();
    let fs = DirSyncFs::new();
    let opts = Options {
        durability: journal::Mode::Sync,
        segment_size: 16 << 10,
        ..options(tmp.path(), Some(Arc::new(fs.clone())))
    };
    let e = open(opts);

    let mut acked = Vec::new();
    for i in 0..5 {
        put_one(&e, i, "acked").unwrap_or_else(|err| panic!("{err}"));
        acked.push(i);
    }

    fs.fail_log_dir_syncs(true);
    let mut failed = None;
    for i in 5..5000 {
        let segments = log_segments(tmp.path());
        match put_one(&e, i, "acked") {
            Ok(()) => {
                assert_eq!(
                    fs.failures(),
                    0,
                    "write {i} was acknowledged after a folder sync error"
                );
                acked.push(i);
            }
            Err(err) => {
                assert!(
                    fs.failures() > 0,
                    "write {i} failed without a folder sync error: {err}"
                );
                assert!(
                    log_segments(tmp.path()) > segments,
                    "write {i} failed without a new segment"
                );
                failed = Some(i);
                break;
            }
        }
    }
    let failed = failed.unwrap_or_else(|| panic!("the folder sync error never reached a writer"));
    assert!(
        acked.len() > 5,
        "no write was acknowledged in the first segment"
    );

    let refused: Vec<usize> = (failed + 1..failed + 4).collect();
    for &i in &refused {
        assert!(
            put_one(&e, i, "refused").is_err(),
            "write {i} was accepted during the folder sync error"
        );
    }
    assert!(e.write_refusal().is_some());

    fs.fail_log_dir_syncs(false);
    wait_for("the recovery", || e.write_refusal().is_none());
    let after = failed + 10;
    put_one(&e, after, "after").unwrap_or_else(|err| panic!("{err}"));
    e.close().unwrap_or_else(|err| panic!("{err}"));

    let e = open(options(tmp.path(), None));
    for &i in &acked {
        assert_eq!(
            value(&e, i).as_deref(),
            Some("acked"),
            "acknowledged write {i} is lost"
        );
    }
    for &i in &refused {
        assert_eq!(value(&e, i), None, "refused write {i} came back");
    }
    assert!(
        matches!(value(&e, failed).as_deref(), None | Some("acked")),
        "the failed write {failed} came back changed"
    );
    assert_eq!(value(&e, after).as_deref(), Some("after"));
    e.close().unwrap_or_else(|err| panic!("{err}"));
}

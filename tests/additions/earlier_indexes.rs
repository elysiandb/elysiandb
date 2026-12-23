use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use elysiandb::ariane::{
    self, Engine, INDEX_BITMAP, INDEX_FILTER, INDEX_REFS, INDEX_SORT, IndexSpec, LOG_FOLDER,
    MANIFEST_FILE, Options, PageKind, composite_spec, parse_manifest, search_spec,
};
use elysiandb::configuration::Config;
use elysiandb::durable::{
    DirEntry, File, Fs, FsError, OpenFlags, OsFile, OsFs, PAGE_HEADER_SIZE, PAGES_FOLDER,
    page_segment_name,
};
use elysiandb::globals;
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::hook::{self, Hook};
use elysiandb::journal;
use elysiandb::storage;

use crate::page_sync::capture_log;
use crate::tempdir::TempDir;

const DOCS: usize = 600;
const GUARD: Duration = Duration::from_secs(60);
const EARLIER: &str = "tests/compat/testdata/v0.4.0-three-types";
const TWO_TYPES: &str = "tests/compat/testdata/v0.4.0-two-types";
const MEMBER: &[u8] = b"member";
const MOVIE: &[u8] = b"movie";
const AUTHOR: &[u8] = b"author";
const BOOK: &[u8] = b"book";

type States = BTreeMap<(Vec<u8>, Vec<u8>), (&'static str, i64)>;

struct Pause {
    reached: SyncSender<()>,
    release: Receiver<()>,
}

#[derive(Default)]
struct Disk {
    pause: Mutex<Option<Pause>>,
    full: AtomicBool,
}

impl Disk {
    fn pause_index_build(&self) -> (Receiver<()>, SyncSender<()>) {
        let (reached_tx, reached) = mpsc::sync_channel(1);
        let (release, release_rx) = mpsc::sync_channel(1);
        *self.pause.lock().unwrap_or_else(PoisonError::into_inner) = Some(Pause {
            reached: reached_tx,
            release: release_rx,
        });
        (reached, release)
    }

    fn pass(&self, path: &Path) {
        if thread::current().name() != Some("index-build")
            || !path.components().any(|c| c.as_os_str() == LOG_FOLDER)
        {
            return;
        }
        let pause = self
            .pause
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(p) = pause {
            let _ = p.reached.send(());
            let _ = p.release.recv_timeout(GUARD);
        }
    }
}

struct PausingFs {
    disk: Arc<Disk>,
}

impl Fs for PausingFs {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        Ok(Arc::new(PausingFile {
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

struct PausingFile {
    file: Arc<dyn File>,
    path: PathBuf,
    disk: Arc<Disk>,
}

impl File for PausingFile {
    fn read_at(&self, buf: &mut [u8], off: u64) -> (usize, Option<FsError>) {
        self.disk.pass(&self.path);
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

fn open(dir: &Path, disk: &Arc<Disk>, background: bool) -> Arc<Engine> {
    ariane::open(Options {
        folder: dir.to_path_buf(),
        shards: 4,
        durability: journal::Mode::Write,
        segment_size: 32 << 10,
        page_segment_size: 256 << 10,
        cache_bytes: 1,
        page_cache_bytes: 64 << 10,
        index_workers: 1,
        background,
        fs: Some(Arc::new(PausingFs { disk: disk.clone() })),
        ..Options::default()
    })
    .unwrap_or_else(|e| panic!("{e}"))
}

fn command(dir: &Path) -> Arc<Engine> {
    open(dir, &Arc::default(), false)
}

fn server(dir: &Path) -> Arc<Engine> {
    open(dir, &Arc::default(), true)
}

fn close(e: &Engine) {
    e.close().unwrap_or_else(|e| panic!("{e}"));
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

fn copy(folder: &str) -> TempDir {
    let dir = TempDir::new();
    copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join(folder),
        dir.path(),
    );
    dir
}

fn has_version(dir: &Path) -> bool {
    let data = std::fs::read(dir.join(MANIFEST_FILE)).unwrap();
    !parse_manifest(&data)
        .unwrap_or_else(|e| panic!("{e}"))
        .version
        .is_empty()
}

fn specs() -> Vec<IndexSpec> {
    vec![
        IndexSpec::new(INDEX_FILTER, "v"),
        IndexSpec::new(INDEX_SORT, "n"),
        IndexSpec::new(INDEX_REFS, ""),
        search_spec(),
        IndexSpec::new(INDEX_BITMAP, "tags"),
        composite_spec(b"v", b"n"),
    ]
}

fn document(entity: &[u8], i: usize) -> (String, Map) {
    let id = format!("{}-{i:04}", String::from_utf8_lossy(entity));
    let text = |v: &str| Value::String(v.to_string());
    let doc = Map::from([
        ("id".to_string(), text(&id)),
        ("v".to_string(), text("same")),
        ("n".to_string(), Value::Number(i as f64)),
        (
            "tags".to_string(),
            Value::Array(vec![text("same"), text("all")]),
        ),
        ("text".to_string(), text("note same body")),
        (
            "owner".to_string(),
            Value::Object(Map::from([
                ("@entity".to_string(), text("filler")),
                ("id".to_string(), text("filler-0000")),
            ])),
        ),
    ]);
    (id, doc)
}

fn states(e: &Engine) -> States {
    e.index_states()
        .into_iter()
        .map(|s| ((s.entity, s.index), (s.state, s.entries)))
        .collect()
}

fn complete() -> States {
    static COMPLETE: Mutex<Option<States>> = Mutex::new(None);
    let mut complete = COMPLETE.lock().unwrap_or_else(PoisonError::into_inner);
    complete
        .get_or_insert_with(|| {
            let dir = TempDir::new();
            let e = command(dir.path());
            for entity in [AUTHOR, BOOK] {
                for i in 0..DOCS {
                    let (id, doc) = document(entity, i);
                    e.update(|tx| {
                        tx.ensure_type(entity);
                        tx.put(entity, id.as_bytes(), &doc)
                    })
                    .unwrap_or_else(|e| panic!("{e}"));
                }
            }
            for spec in specs() {
                e.ensure_index(AUTHOR, &spec);
            }
            for spec in &specs()[..2] {
                e.ensure_index(BOOK, spec);
            }
            let states = states(&e);
            assert_eq!(states.len(), 8);
            assert!(states.values().all(|(state, _)| *state == "ready"));
            close(&e);
            states
        })
        .clone()
}

fn assert_none_served(e: &Engine) {
    let states = states(e);
    assert_eq!(states.len(), 8, "{states:?}");
    let served: Vec<_> = states
        .iter()
        .filter(|(_, (state, _))| *state != "released")
        .collect();
    assert!(
        served.is_empty(),
        "served from the earlier folder: {served:?}"
    );
}

fn assert_ready_ones_match(e: &Engine) {
    let complete = complete();
    for (name, (state, entries)) in states(e) {
        if state == "ready" {
            assert_eq!(
                entries, complete[&name].1,
                "{name:?} is served with other entries"
            );
        }
    }
}

fn assert_all_listed(e: &Engine) {
    assert_ready_ones_match(e);
    let listed: Vec<_> = states(e).into_keys().collect();
    let expected: Vec<_> = complete().into_keys().collect();
    assert_eq!(listed, expected, "the listed indexes do not match");
}

fn wait_complete(e: &Engine) {
    let complete = complete();
    let began = Instant::now();
    while states(e) != complete {
        assert_ready_ones_match(e);
        assert!(
            began.elapsed() < GUARD,
            "the indexes are not built again: {:?}",
            states(e)
        );
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_command_serves_no_index_of_an_earlier_folder() {
    let _serial = crate::serial();
    let dir = copy(EARLIER);
    assert!(!has_version(dir.path()));
    let e = command(dir.path());
    assert_none_served(&e);
    close(&e);
    assert!(!has_version(dir.path()));

    let e = server(dir.path());
    wait_complete(&e);
    close(&e);
}

#[test]
fn the_server_builds_the_indexes_of_an_earlier_folder_again_once() {
    let _serial = crate::serial();
    let dir = copy(EARLIER);
    let e = server(dir.path());
    assert_ready_ones_match(&e);
    wait_complete(&e);
    close(&e);
    assert!(has_version(dir.path()));

    let e = command(dir.path());
    assert_eq!(states(&e), complete());
    close(&e);
}

#[test]
fn a_sudden_stop_before_the_first_checkpoint_starts_again() {
    let _serial = crate::serial();
    let dir = copy(EARLIER);
    let disk = Arc::new(Disk::default());
    disk.full.store(true, Ordering::SeqCst);
    let e = open(dir.path(), &disk, true);
    wait_complete(&e);
    thread::sleep(Duration::from_millis(1500));
    e.abandon();
    assert!(!has_version(dir.path()));

    let e = command(dir.path());
    assert_none_served(&e);
    close(&e);

    let e = server(dir.path());
    wait_complete(&e);
    close(&e);
}

fn stop_during_the_rebuild(stop: fn(&Engine)) {
    let dir = copy(EARLIER);
    let disk = Arc::new(Disk::default());
    let (reached, release) = disk.pause_index_build();
    let e = open(dir.path(), &disk, true);
    reached
        .recv_timeout(GUARD)
        .expect("no index is built again");
    let stopping = {
        let e = e.clone();
        thread::spawn(move || stop(&e))
    };
    while !e.is_closed() {
        thread::sleep(Duration::from_millis(5));
    }
    release.send(()).unwrap();
    stopping.join().unwrap();

    let e = command(dir.path());
    assert_all_listed(&e);
    close(&e);

    let e = server(dir.path());
    assert_all_listed(&e);
    e.wake_indexes();
    wait_complete(&e);
    close(&e);
}

#[test]
fn a_clean_stop_during_the_rebuild_starts_it_again() {
    let _serial = crate::serial();
    stop_during_the_rebuild(close);
}

#[test]
fn a_sudden_stop_during_the_rebuild_starts_it_again() {
    let _serial = crate::serial();
    stop_during_the_rebuild(Engine::abandon);
}

fn damage_a_slots_leaf(dir: &Path, entity: &[u8]) {
    let e = command(dir);
    let mut leaves = Vec::new();
    e.read_pages(|read| {
        if read.entity == entity
            && read.kind == PageKind::Documents
            && read.page.as_ref().is_ok_and(|p| p.leaf())
        {
            leaves.push((read.segment, read.offset));
        }
    });
    e.abandon();
    assert!(leaves.len() > 1, "the documents hold on one page");

    let (segment, offset) = leaves[leaves.len() - 1];
    let path = dir.join(PAGES_FOLDER).join(page_segment_name(segment));
    let mut data = std::fs::read(&path).unwrap();
    data[(offset + PAGE_HEADER_SIZE) as usize] ^= 0xff;
    std::fs::write(&path, data).unwrap();
}

fn damage_an_index_root(dir: &Path, entity: &[u8]) {
    let data = std::fs::read(dir.join(MANIFEST_FILE)).unwrap();
    let manifest = parse_manifest(&data).unwrap_or_else(|e| panic!("{e}"));
    let root = manifest
        .entities
        .iter()
        .find(|m| m.name == entity)
        .and_then(|m| m.indexes.iter().find(|i| !i.dormant && i.root.id != 0))
        .map(|i| i.root.id)
        .expect("no index is in use");

    let (segment, offset) = ((root >> 32) as u32, root & u64::from(u32::MAX));
    let path = dir.join(PAGES_FOLDER).join(page_segment_name(segment));
    let mut data = std::fs::read(&path).unwrap();
    data[offset as usize + PAGE_HEADER_SIZE as usize] ^= 0xff;
    std::fs::write(&path, data).unwrap();
}

const ALONE: &str = "ELYSIANDB_TEST_INDEX_ROOT_ALONE";

fn run_alone(name: &str) {
    let out = Command::new(std::env::current_exe().expect("test binary"))
        .args([name, "--exact", "--test-threads=1"])
        .env(ALONE, "1")
        .output()
        .unwrap_or_else(|err| panic!("cannot run the helper: {err}"));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && text.contains("1 passed"),
        "{text}{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn count_page_panics() -> Arc<AtomicUsize> {
    let count = Arc::new(AtomicUsize::new(0));
    let seen = count.clone();
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if elysiandb::sync::panic_message(info.payload()).starts_with("pagetree: cannot load page")
        {
            seen.fetch_add(1, Ordering::SeqCst);
        }
        previous(info);
    }));
    count
}

#[test]
fn an_unreadable_index_root_of_an_earlier_folder_is_built_again() {
    if std::env::var_os(ALONE).is_none() {
        run_alone("earlier_indexes::an_unreadable_index_root_of_an_earlier_folder_is_built_again");
        return;
    }
    let _serial = crate::serial();
    let panics = count_page_panics();
    let (logged, _restore) = capture_log();
    let dir = copy(TWO_TYPES);
    damage_an_index_root(dir.path(), MEMBER);
    let filter = IndexSpec::new(INDEX_FILTER, "v").name();

    let e = server(dir.path());
    let began = Instant::now();
    for entity in [MEMBER, MOVIE] {
        let index = (entity.to_vec(), filter.clone());
        while states(&e)[&index] != ("ready", 900) {
            assert!(
                began.elapsed() < GUARD,
                "the indexes are not built again: {:?}",
                states(&e)
            );
            thread::sleep(Duration::from_millis(20));
        }
    }
    e.checkpoint().unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(e.stats().live_page_bytes, 0);
    e.compact_pages().unwrap_or_else(|e| panic!("{e}"));
    assert!(e.stats().live_page_bytes > 0);
    close(&e);
    assert_eq!(panics.load(Ordering::SeqCst), 1);
    assert_eq!(logged.count("a background task failed"), 1);
    assert_eq!(
        logged.count(
            r#"level=ERROR msg="a background task failed, it will run again" component=storage task="page cleaning""#
        ),
        1
    );
}

#[test]
fn an_unreadable_page_met_by_the_rebuild_leaves_the_server_open() {
    let _serial = crate::serial();
    let dir = copy(TWO_TYPES);
    damage_a_slots_leaf(dir.path(), MEMBER);
    let filter = IndexSpec::new(INDEX_FILTER, "v").name();
    let member = (MEMBER.to_vec(), filter.clone());
    let movie = (MOVIE.to_vec(), filter);

    let e = server(dir.path());
    let began = Instant::now();
    while states(&e)[&movie] != ("ready", 900) {
        assert!(
            began.elapsed() < GUARD,
            "the other indexes are not built again: {:?}",
            states(&e)
        );
        thread::sleep(Duration::from_millis(20));
    }
    assert!(!e.is_closed());
    assert_ne!(states(&e)[&member].0, "ready");
    let (id, doc) = document(MOVIE, 0);
    e.update(|tx| tx.put(MOVIE, id.as_bytes(), &doc))
        .unwrap_or_else(|e| panic!("{e}"));
    close(&e);
}

struct PreviousHooks(storage::Hooks);

impl Drop for PreviousHooks {
    fn drop(&mut self) {
        let _ = storage::close();
        storage::set_hooks(self.0.clone());
    }
}

#[test]
fn an_unreadable_page_met_by_a_hook_index_leaves_the_server_open() {
    let _serial = crate::serial();
    let _ = storage::close();
    let dir = copy(TWO_TYPES);
    damage_a_slots_leaf(dir.path(), MEMBER);
    let mut cfg = Config::default();
    cfg.store.folder = dir.path().to_string_lossy().into_owned();
    cfg.store.shards = 4;
    cfg.api.hooks.enabled = true;
    globals::set_config(Some(Arc::new(cfg)));
    let previous = storage::hooks();
    let mut hooks = previous.clone();
    hooks.value_cache_bytes = Some(Arc::new(|_: &Config| 1));
    storage::set_hooks(hooks);
    let _previous = PreviousHooks(previous);
    storage::open(storage::MODE_SERVER).unwrap_or_else(|e| panic!("{e}"));
    hook::init_hooks();
    let e = storage::engine().expect("the storage engine is not open");
    let woken = (MOVIE.to_vec(), IndexSpec::new(INDEX_FILTER, "v").name());
    let began = Instant::now();
    while states(&e)[&woken].0 != "ready" {
        assert!(began.elapsed() < GUARD, "the indexes are not built again");
        thread::sleep(Duration::from_millis(20));
    }

    let mut filtering = Hook {
        name: "shape".to_string(),
        entity: "movie".to_string(),
        event: "post_read".to_string(),
        language: "javascript".to_string(),
        script: r#"function postRead(ctx) {
    ctx.entity.matching = ctx.query("member", { n: { eq: 1 } });
    return ctx.entity;
}"#
        .to_string(),
        enabled: true,
        ..Hook::default()
    };
    hook::create_hook(&mut filtering).expect("create the hook");

    let asked = (MEMBER.to_vec(), IndexSpec::new(INDEX_FILTER, "n").name());
    let began = Instant::now();
    while !states(&e).contains_key(&asked) {
        assert!(began.elapsed() < GUARD, "the hook asks for no index");
        thread::sleep(Duration::from_millis(20));
    }
    thread::sleep(Duration::from_secs(1));
    assert!(!e.is_closed());
    assert_ne!(states(&e)[&asked].0, "ready");
    let (id, doc) = document(MOVIE, 0);
    e.update(|tx| tx.put(MOVIE, id.as_bytes(), &doc))
        .unwrap_or_else(|e| panic!("{e}"));
    storage::close().unwrap_or_else(|e| panic!("{e}"));
}

#[test]
fn a_sudden_stop_after_a_checkpoint_during_the_rebuild_lists_every_index() {
    let _serial = crate::serial();
    let dir = copy(EARLIER);
    let disk = Arc::new(Disk::default());
    let (reached, release) = disk.pause_index_build();
    let e = open(dir.path(), &disk, true);
    reached
        .recv_timeout(GUARD)
        .expect("no index is built again");
    let began = Instant::now();
    while !has_version(dir.path()) {
        assert!(began.elapsed() < GUARD, "the count is never recorded");
        thread::sleep(Duration::from_millis(20));
    }
    let (id, doc) = document(b"filler", 0);
    e.update(|tx| tx.put(b"filler", id.as_bytes(), &doc))
        .unwrap_or_else(|e| panic!("{e}"));
    e.checkpoint().unwrap_or_else(|e| panic!("{e}"));

    let stopping = {
        let e = e.clone();
        thread::spawn(move || e.abandon())
    };
    while !e.is_closed() {
        thread::sleep(Duration::from_millis(5));
    }
    release.send(()).unwrap();
    stopping.join().unwrap();
    assert!(has_version(dir.path()));

    let e = command(dir.path());
    assert_all_listed(&e);
    close(&e);

    let e = server(dir.path());
    assert_all_listed(&e);
    e.wake_indexes();
    wait_complete(&e);
    close(&e);
}

#[test]
fn a_fallback_on_an_earlier_manifest_serves_none_of_its_indexes() {
    let _serial = crate::serial();
    let dir = copy(EARLIER);
    std::fs::write(dir.path().join(MANIFEST_FILE), b"{").unwrap();
    let e = command(dir.path());
    assert_none_served(&e);
    close(&e);

    let e = server(dir.path());
    for spec in specs() {
        e.ensure_index(AUTHOR, &spec);
    }
    for spec in &specs()[..2] {
        e.ensure_index(BOOK, spec);
    }
    wait_complete(&e);
    close(&e);
}

#[test]
fn a_fallback_on_a_current_manifest_keeps_its_indexes() {
    let _serial = crate::serial();
    let dir = copy(EARLIER);
    let e = server(dir.path());
    wait_complete(&e);
    close(&e);
    let e = server(dir.path());
    let (id, doc) = document(AUTHOR, 0);
    e.update(|tx| tx.put(AUTHOR, id.as_bytes(), &doc))
        .unwrap_or_else(|e| panic!("{e}"));
    close(&e);
    std::fs::write(dir.path().join(MANIFEST_FILE), b"{").unwrap();

    let e = command(dir.path());
    assert_eq!(states(&e), complete());
    close(&e);
}

#[test]
fn a_folder_older_than_the_page_format_serves_none_of_its_indexes() {
    let _serial = crate::serial();
    for folder in [
        "tests/compat/testdata/pr-format1/format1",
        "tests/compat/testdata/pr-format2/format2",
    ] {
        let dir = copy(folder);
        let e = command(dir.path());
        let states = states(&e);
        assert!(!states.is_empty(), "{folder} has no index");
        assert!(
            states.values().all(|(state, _)| *state == "released"),
            "{folder}: {states:?}"
        );
        close(&e);
        assert!(!folder.contains("format1") || has_version(dir.path()));
    }
}

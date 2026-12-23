use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use elysiandb::ariane::{self, Engine, LOG_FOLDER, Options};
use elysiandb::cmd;
use elysiandb::durable::{self, DirEntry, File, Fs, FsError, OpenFlags, OsFs};
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::journal;
use elysiandb::legacy;

use crate::memfs::{MemFs, new_mem_fs};
use crate::tempdir::TempDir;

const ITEMS: &[u8] = b"items";
const DOCS: usize = 400;
const LOGGED: &str = "written-after-the-checkpoint";
const HELPER: &str = "ELYSIANDB_REPAIR_LOG_HELPER";
const FOLDER: &str = "ELYSIANDB_REPAIR_LOG_FOLDER";
const ALLOWED: &str = "ELYSIANDB_REPAIR_LOG_ALLOWED";
const MOMENT: &str = "ELYSIANDB_REPAIR_LOG_MOMENT";
const NO_BATCH_NAMED: &str = "The check stopped (signal 9) outside the replay of a batch, for example while reading the log: no batch is named, because the check cannot tell which one is the cause. Run the check again; if memory ran out, give it more memory.";
const MARK: &str = "\u{1e}repair-log ";
const MARK_BATCH: &str = "\u{1e}repair-log batch ";
const MARK_END: &str = "\u{1e}repair-log end";
const BEFORE: &[u8] = b"before";
const LATER: &[u8] = b"later";

#[derive(Clone)]
struct PagesFs {
    inner: Arc<dyn Fs>,
    reads: Arc<AtomicI64>,
    allowed: Arc<AtomicI64>,
    kill: Arc<AtomicBool>,
    manifest_unreadable: Arc<AtomicBool>,
    log_syncs_before_failure: Arc<AtomicI64>,
    log_syncs: Arc<AtomicI64>,
    log_reads_before_kill: Arc<AtomicI64>,
}

impl PagesFs {
    fn new() -> PagesFs {
        PagesFs::over(Arc::new(OsFs))
    }

    fn over(inner: Arc<dyn Fs>) -> PagesFs {
        PagesFs {
            inner,
            reads: Arc::new(AtomicI64::new(0)),
            allowed: Arc::new(AtomicI64::new(-1)),
            kill: Arc::new(AtomicBool::new(false)),
            manifest_unreadable: Arc::new(AtomicBool::new(false)),
            log_syncs_before_failure: Arc::new(AtomicI64::new(-1)),
            log_syncs: Arc::new(AtomicI64::new(0)),
            log_reads_before_kill: Arc::new(AtomicI64::new(-1)),
        }
    }

    fn fail_reads_after(&self, allowed: i64) {
        self.reads.store(0, Ordering::SeqCst);
        self.allowed.store(allowed, Ordering::SeqCst);
    }

    fn kill_instead(&self) {
        self.kill.store(true, Ordering::SeqCst);
    }

    fn readable_after_the_replay(&self, out: cmd::Sink) -> cmd::Sink {
        let fs = self.clone();
        Arc::new(move |b: &[u8]| {
            if b.starts_with(b"Reading the data pages") {
                fs.fail_reads_after(-1);
            }
            out(b)
        })
    }

    fn page_reads(&self) -> i64 {
        self.reads.load(Ordering::SeqCst)
    }
}

fn is_page_segment(path: &Path) -> bool {
    path.extension().is_some_and(|x| x == "pgs")
        && path
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|n| n == durable::PAGES_FOLDER)
}

impl Fs for PagesFs {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        let file = self.inner.open_file(path, flags, mode)?;
        Ok(Arc::new(PagesFile {
            file,
            page: is_page_segment(path),
            log: path.extension().is_some_and(|x| x == "seg"),
            manifest: path.file_name().is_some_and(|n| n == ariane::MANIFEST_FILE),
            fs: self.clone(),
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
        if path.file_name().is_some_and(|n| n == LOG_FOLDER) {
            self.log_syncs.fetch_add(1, Ordering::SeqCst);
            let left = self.log_syncs_before_failure.load(Ordering::SeqCst);
            if left == 0 {
                self.log_syncs_before_failure.store(-1, Ordering::SeqCst);
                return Err(FsError::new(
                    "sync",
                    path,
                    io::Error::from_raw_os_error(libc::EIO),
                ));
            }
            if left > 0 {
                self.log_syncs_before_failure
                    .store(left - 1, Ordering::SeqCst);
            }
        }
        self.inner.sync_dir(path)
    }
}

struct PagesFile {
    file: Arc<dyn File>,
    page: bool,
    log: bool,
    manifest: bool,
    fs: PagesFs,
}

fn kill_self() {
    let pid = std::process::id().to_string();
    let _ = Command::new("kill").args(["-9", &pid]).status();
    thread::sleep(std::time::Duration::from_secs(60));
}

impl File for PagesFile {
    fn read_at(&self, buf: &mut [u8], off: u64) -> (usize, Option<FsError>) {
        if self.manifest && self.fs.manifest_unreadable.load(Ordering::SeqCst) {
            return (
                0,
                Some(FsError::bare(io::Error::other("manifest read refused"))),
            );
        }
        if self.log && self.fs.log_reads_before_kill.fetch_sub(1, Ordering::SeqCst) == 0 {
            kill_self();
        }
        if self.page {
            let done = self.fs.reads.fetch_add(1, Ordering::SeqCst);
            let allowed = self.fs.allowed.load(Ordering::SeqCst);
            if allowed >= 0 && done >= allowed {
                if self.fs.kill.load(Ordering::SeqCst) {
                    kill_self();
                }
                return (0, Some(FsError::bare(io::Error::other("read refused"))));
            }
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

fn options(dir: &Path, fs: &PagesFs, background: bool) -> Options {
    let files: Arc<dyn Fs> = Arc::new(fs.clone());
    Options {
        folder: dir.to_path_buf(),
        shards: 4,
        durability: journal::Mode::Sync,
        segment_size: 4 << 10,
        fs: Some(files),
        background,
        ..Options::default()
    }
}

fn open(dir: &Path, fs: &PagesFs) -> Arc<Engine> {
    match ariane::open(options(dir, fs, false)) {
        Ok(e) => e,
        Err(err) => panic!("cannot open the engine: {err}"),
    }
}

fn close(e: Arc<Engine>) {
    if let Err(err) = e.close() {
        panic!("cannot close the engine: {err}");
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

fn body_of(e: &Engine, id: &str) -> Option<String> {
    let d = e.snapshot(ITEMS).get(id.as_bytes())?;
    let m = match d.decode() {
        Ok(m) => m,
        Err(err) => panic!("document {id} cannot be read: {err}"),
    };
    match m.get("body") {
        Some(Value::String(s)) => Some(s.clone()),
        _ => None,
    }
}

fn put(e: &Engine, ids: &[String], body: &str) {
    let res = e.update(|tx| {
        for id in ids {
            tx.put(ITEMS, id.as_bytes(), &doc(id, body))?;
        }
        Ok(())
    });
    if let Err(err) = res {
        panic!("the write failed: {err}");
    }
}

fn seed(dir: &Path, fs: &PagesFs) -> i64 {
    let e = open(dir, fs);
    let ids: Vec<String> = (0..DOCS).map(id_of).collect();
    for chunk in ids.chunks(50) {
        put(&e, chunk, "first");
    }
    if let Err(err) = e.checkpoint() {
        panic!("the checkpoint failed: {err}");
    }
    close(e);

    fs.fail_reads_after(-1);
    let e = open(dir, fs);
    let restore_reads = fs.page_reads();
    put(&e, &[id_of(DOCS - 1)], LOGGED);
    if let Err(err) = e.flush_log() {
        panic!("the log could not be flushed: {err}");
    }
    e.abandon();
    restore_reads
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

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    fn sink(&self) -> cmd::Sink {
        let buf = self.0.clone();
        Arc::new(move |b: &[u8]| {
            buf.lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend_from_slice(b)
        })
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap_or_else(|e| e.into_inner())).into_owned()
    }
}

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn check(dir: &Path, fs: &PagesFs) -> (i32, String) {
    let captured = Captured::default();
    let code = cmd::check_worker(options(dir, fs, true), captured.sink());
    (code, captured.text())
}

fn assert_no_document_data(text: &str) {
    for secret in [LOGGED, "first", "d0000", "d0399"] {
        assert!(
            !text.contains(secret),
            "the output shows document data ({secret}): {text}"
        );
    }
}

fn announced(text: &str) -> usize {
    text.lines().filter(|l| l.starts_with(MARK)).count()
}

#[test]
fn test_check_names_the_batch_that_cannot_be_applied() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let fs = PagesFs::new();
    let restore_reads = seed(dir.path(), &fs);
    let before = folder_state(dir.path());

    fs.fail_reads_after(restore_reads);
    let (code, text) = check(dir.path(), &fs);
    fs.fail_reads_after(-1);

    assert_eq!(code, cmd::EXIT_FAILING_BATCH, "{text}");
    let line = text
        .lines()
        .find(|l| l.starts_with("Batch lsn "))
        .unwrap_or_else(|| panic!("no batch named: {text}"));
    assert!(line.contains("could not be applied: pagetree: "), "{text}");
    assert!(line.contains("entities items"), "{text}");
    assert!(
        text.contains("To skip it: elysiandb repair-log --lsn "),
        "{text}"
    );
    assert!(announced(&text) >= 1, "{text}");
    assert_no_document_data(&text);
    assert!(
        folder_state(dir.path()) == before,
        "the check changed the data folder"
    );

    let e = open(dir.path(), &fs);
    assert_eq!(body_of(&e, &id_of(DOCS - 1)).as_deref(), Some(LOGGED));
    close(e);
}

#[test]
fn test_a_refused_header_is_reported_before_the_failing_batch() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let fs = PagesFs::new();
    let restore_reads = seed(dir.path(), &fs);
    let last = log_segments(dir.path())
        .last()
        .and_then(|p| p.file_stem()?.to_str()?.parse::<u32>().ok())
        .unwrap_or_else(|| panic!("the log has no segment"));
    let added = last + 1;
    let path = dir
        .path()
        .join(LOG_FOLDER)
        .join(journal::segment_name(added));
    if let Err(err) = std::fs::write(&path, [0xAA; 64]) {
        panic!("cannot write {}: {err}", path.display());
    }
    let refused = format!(
        "cannot replay the log: the header of {} is damaged and the file cannot be recognised as segment {added}. Nothing was changed. ",
        path.display()
    );
    let before = folder_state(dir.path());

    fs.fail_reads_after(restore_reads);
    let (code, text) = check(dir.path(), &fs);
    assert_eq!(code, cmd::EXIT_ERROR, "{text}");
    assert!(text.contains(&refused), "{text}");
    assert!(!text.contains("The check failed"), "{text}");
    assert!(!text.contains("could not be applied"), "{text}");

    fs.fail_reads_after(restore_reads);
    let captured = Captured::default();
    let code = cmd::skip_batches(
        options(dir.path(), &fs, true),
        &[(u64::MAX, u64::MAX)],
        &mut io::empty(),
        captured.sink(),
    );
    let text = captured.text();
    assert_eq!(code, cmd::EXIT_ERROR, "{text}");
    assert!(
        text.contains(&format!("The repair failed: {refused}")),
        "{text}"
    );

    fs.fail_reads_after(restore_reads);
    match ariane::open(options(dir.path(), &fs, false)) {
        Ok(e) => {
            e.abandon();
            panic!("the folder opened");
        }
        Err(err) => assert!(err.to_string().starts_with(&refused), "{err}"),
    }
    fs.fail_reads_after(-1);
    assert!(
        folder_state(dir.path()) == before,
        "the data folder changed"
    );
}

#[test]
fn test_check_replays_a_whole_log_without_changing_the_folder() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let fs = PagesFs::new();
    seed(dir.path(), &fs);

    let segments = log_segments(dir.path());
    let last = segments
        .last()
        .unwrap_or_else(|| panic!("the log has no segment"))
        .clone();
    let mut tail = match std::fs::OpenOptions::new().append(true).open(&last) {
        Ok(f) => f,
        Err(err) => panic!("cannot open {}: {err}", last.display()),
    };
    if let Err(err) = tail.write_all(b"ELB1-torn") {
        panic!("cannot tear the log: {err}");
    }
    drop(tail);
    let before = folder_state(dir.path());

    let (code, text) = check(dir.path(), &fs);

    assert_eq!(code, cmd::EXIT_DONE, "{text}");
    assert!(text.contains("The log replays cleanly: "), "{text}");
    assert!(
        text.contains("The next start drops a torn batch of 9 bytes at the end of the log."),
        "{text}"
    );
    assert_no_document_data(&text);
    assert!(
        folder_state(dir.path()) == before,
        "the check changed the data folder"
    );

    let e = open(dir.path(), &fs);
    assert_eq!(body_of(&e, &id_of(DOCS - 1)).as_deref(), Some(LOGGED));
    assert_eq!(e.snapshot(ITEMS).len(), DOCS);
    close(e);
}

#[test]
fn test_check_refuses_a_folder_held_by_another_process() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let fs = PagesFs::new();
    seed(dir.path(), &fs);

    let e = open(dir.path(), &fs);
    let (code, text) = check(dir.path(), &fs);
    close(e);

    assert_eq!(code, cmd::EXIT_LOCKED, "{text}");
    assert!(
        text.contains("is used by another ElysianDB process"),
        "{text}"
    );
}

#[test]
fn test_check_refuses_a_folder_it_would_have_to_change() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let fs = PagesFs::new();
    seed(dir.path(), &fs);
    let old = dir.path().join(legacy::FILES[0]);
    if let Err(err) = std::fs::write(&old, b"{}") {
        panic!("cannot write {}: {err}", old.display());
    }
    let before = folder_state(dir.path());

    let (code, text) = check(dir.path(), &fs);
    assert_eq!(code, cmd::EXIT_ERROR, "{text}");
    assert!(text.contains("0.2.4 files"), "{text}");
    assert!(folder_state(dir.path()) == before);

    let empty = TempDir::new();
    let (code, text) = check(empty.path(), &fs);
    assert_eq!(code, cmd::EXIT_ERROR, "{text}");
    assert!(text.contains("is not a data folder"), "{text}");
    assert!(folder_state(empty.path()).is_empty());
}

fn log_segments(dir: &Path) -> Vec<PathBuf> {
    let mut segments: Vec<PathBuf> = folder_state(&dir.join(LOG_FOLDER))
        .into_keys()
        .filter(|p| p.extension().is_some_and(|x| x == "seg"))
        .collect();
    segments.sort();
    segments
}

#[test]
fn test_check_reports_damage_before_the_end_without_changing_the_folder() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let fs = PagesFs::new();
    seed(dir.path(), &fs);

    let e = open(dir.path(), &fs);
    for i in 0..120 {
        put(&e, &[id_of(i)], "second");
    }
    e.abandon();

    let segments = log_segments(dir.path());
    assert!(segments.len() >= 3, "the log has too few segments");
    let damaged = &segments[segments.len() - 2];
    let mut bytes = match std::fs::read(damaged) {
        Ok(b) => b,
        Err(err) => panic!("cannot read {}: {err}", damaged.display()),
    };
    bytes[40] ^= 0xff;
    if let Err(err) = std::fs::write(damaged, &bytes) {
        panic!("cannot damage {}: {err}", damaged.display());
    }
    let before = folder_state(dir.path());

    let (code, text) = check(dir.path(), &fs);

    assert_eq!(code, cmd::EXIT_ERROR, "{text}");
    assert!(text.contains("The log is damaged: "), "{text}");
    assert!(
        text.contains(
            " and the writes after the damage cannot. Nothing was changed, see the documentation."
        ),
        "{text}"
    );
    assert!(!text.contains("The log replays cleanly: "), "{text}");
    assert_no_document_data(&text);
    assert!(
        folder_state(dir.path()) == before,
        "the check changed the data folder"
    );
}

#[test]
fn test_check_stops_before_any_write() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let fs = PagesFs::new();
    seed(dir.path(), &fs);
    let pages = dir.path().join(durable::PAGES_FOLDER);
    if let Err(err) = std::fs::remove_dir_all(&pages) {
        panic!("cannot remove {}: {err}", pages.display());
    }
    let before = folder_state(dir.path());

    let (code, text) = check(dir.path(), &fs);

    assert_eq!(code, cmd::EXIT_ERROR, "{text}");
    assert!(
        text.contains("The replay cannot go on without writing to the data folder (mkdir "),
        "{text}"
    );
    assert!(!pages.exists(), "the check created the page folder");
    assert!(folder_state(dir.path()) == before);
}

#[test]
fn test_read_only_files_refuse_every_change() {
    let dir = TempDir::new();
    let file = dir.path().join("kept");
    if let Err(err) = std::fs::write(&file, b"kept") {
        panic!("cannot write {}: {err}", file.display());
    }
    let ro = journal::ReadOnlyFs::new(Arc::new(OsFs));

    let f = match ro.open_file(&file, OpenFlags::RDWR, 0o600) {
        Ok(f) => f,
        Err(err) => panic!("an existing file could not be opened: {err}"),
    };
    let mut buf = [0u8; 4];
    assert_eq!(f.read_at(&mut buf, 0).0, 4);
    assert_eq!(&buf, b"kept");
    assert!(f.write_at(b"lost", 0).1.is_some());
    assert!(f.truncate(0).is_err());
    let _ = f.close();
    assert_eq!(ro.refused(), Some(format!("write {}", file.display())));

    assert!(
        ro.open_file(&file, OpenFlags::RDWR | OpenFlags::TRUNC, 0o600)
            .is_err()
    );
    assert!(
        ro.open_file(
            &dir.path().join("new"),
            OpenFlags::RDWR | OpenFlags::CREATE,
            0o600
        )
        .is_err()
    );
    assert!(ro.remove(&file).is_err());
    assert!(ro.rename(&file, &dir.path().join("moved")).is_err());
    assert!(ro.mkdir_all(&dir.path().join("sub"), 0o700).is_err());
    assert!(ro.mkdir_all(dir.path(), 0o700).is_ok());

    let state = folder_state(dir.path());
    assert_eq!(state.len(), 1);
    assert_eq!(state.get(&file).map(Vec::as_slice), Some(&b"kept"[..]));
}

fn helper() -> Option<(PathBuf, i64)> {
    std::env::var_os(HELPER)?;
    let folder = std::env::var_os(FOLDER).unwrap_or_else(|| panic!("the helper has no folder"));
    let allowed = std::env::var(ALLOWED)
        .ok()
        .and_then(|a| a.parse().ok())
        .unwrap_or_else(|| panic!("the helper has no read count"));
    Some((PathBuf::from(folder), allowed))
}

fn stdout_sink() -> cmd::Sink {
    Arc::new(|b: &[u8]| {
        let mut out = io::stdout().lock();
        let _ = out.write_all(b);
        let _ = out.flush();
    })
}

#[test]
fn test_check_names_the_batch_when_the_replay_is_killed() {
    const NAME: &str = "repair_log::test_check_names_the_batch_when_the_replay_is_killed";
    if let Some((folder, allowed)) = helper() {
        let fs = PagesFs::new();
        fs.kill_instead();
        fs.fail_reads_after(allowed);
        let code = cmd::check_worker(options(&folder, &fs, true), stdout_sink());
        std::process::exit(code);
    }

    let _serial = crate::serial();
    let dir = TempDir::new();
    let fs = PagesFs::new();
    let restore_reads = seed(dir.path(), &fs);
    let before = folder_state(dir.path());

    let exe = std::env::current_exe().unwrap_or_else(|e| panic!("test binary: {e}"));
    let mut helper = Command::new(exe);
    helper
        .args([NAME, "--exact", "--test-threads=1", "--nocapture"])
        .env(HELPER, "1")
        .env(FOLDER, dir.path())
        .env(ALLOWED, restore_reads.to_string())
        .env_remove("RUST_BACKTRACE");

    let captured = Captured::default();
    let previous = cmd::set_stdout(Some(Box::new(captured.clone())));
    let code = cmd::supervise(helper);
    cmd::set_stdout(previous);
    let text = captured.text();

    assert_eq!(code, cmd::EXIT_FAILING_BATCH, "{text}");
    assert!(
        text.contains("The check stopped (signal 9) while applying batch lsn "),
        "{text}"
    );
    assert!(
        text.contains("To skip it: elysiandb repair-log --lsn "),
        "{text}"
    );
    assert!(!text.contains(MARK), "{text}");
    assert_no_document_data(&text);
    assert!(
        folder_state(dir.path()) == before,
        "the check changed the data folder"
    );
}

fn killed_at() -> Option<(PathBuf, String, i64)> {
    let moment = std::env::var(MOMENT).ok()?;
    let folder = std::env::var_os(FOLDER).unwrap_or_else(|| panic!("the helper has no folder"));
    let (what, n) = moment
        .split_once(':')
        .unwrap_or_else(|| panic!("the helper has no moment: {moment}"));
    let n = n
        .parse()
        .unwrap_or_else(|e| panic!("the helper has no moment: {e}"));
    Some((PathBuf::from(folder), what.to_string(), n))
}

fn check_killed(folder: &Path, what: &str, n: i64) -> ! {
    let fs = PagesFs::new();
    if what == "read" {
        fs.log_reads_before_kill.store(n, Ordering::SeqCst);
    }
    let ends = AtomicI64::new(0);
    let kill_on_end = what == "end";
    let out = stdout_sink();
    let sink: cmd::Sink = Arc::new(move |b: &[u8]| {
        out(b);
        if kill_on_end
            && b.starts_with(MARK_END.as_bytes())
            && ends.fetch_add(1, Ordering::SeqCst) + 1 == n
        {
            kill_self();
        }
    });
    let code = cmd::check_worker(options(folder, &fs, true), sink);
    std::process::exit(code);
}

fn supervise_killed(name: &str, folder: &Path, moment: &str) -> (i32, String) {
    let exe = std::env::current_exe().unwrap_or_else(|e| panic!("test binary: {e}"));
    let mut helper = Command::new(exe);
    helper
        .args([name, "--exact", "--test-threads=1", "--nocapture"])
        .env(MOMENT, moment)
        .env(FOLDER, folder)
        .env_remove("RUST_BACKTRACE");

    let captured = Captured::default();
    let previous = cmd::set_stdout(Some(Box::new(captured.clone())));
    let code = cmd::supervise(helper);
    cmd::set_stdout(previous);
    (code, captured.text())
}

fn assert_no_batch_named(dir: &Path, name: &str, moment: &str) {
    let before = folder_state(dir);
    let (code, text) = supervise_killed(name, dir, moment);
    assert_eq!(code, cmd::EXIT_ERROR, "{moment}: {text}");
    assert!(text.contains(NO_BATCH_NAMED), "{moment}: {text}");
    assert!(!text.contains("lsn"), "{moment}: {text}");
    assert!(!text.contains("To skip it"), "{moment}: {text}");
    assert!(!text.contains(MARK), "{moment}: {text}");
    assert_no_document_data(&text);
    assert!(
        folder_state(dir) == before,
        "{moment}: the check changed the data folder"
    );
}

fn seed_segments(dir: &Path, fs: &PagesFs) -> usize {
    seed(dir, fs);
    let e = open(dir, fs);
    for i in 0..120 {
        put(&e, &[id_of(i)], "second");
    }
    e.abandon();
    let replayed = batches(dir, fs).len();
    assert!(replayed > 120, "only {replayed} batches are replayed");
    replayed
}

#[test]
fn test_check_names_no_batch_when_killed_while_reading_the_log() {
    const NAME: &str = "repair_log::test_check_names_no_batch_when_killed_while_reading_the_log";
    if let Some((folder, what, n)) = killed_at() {
        check_killed(&folder, &what, n);
    }

    let _serial = crate::serial();
    let dir = TempDir::new();
    let fs = PagesFs::new();
    seed_segments(dir.path(), &fs);
    for moment in ["read:1", "read:0"] {
        assert_no_batch_named(dir.path(), NAME, moment);
    }
}

#[test]
fn test_check_names_no_batch_when_killed_between_batches() {
    const NAME: &str = "repair_log::test_check_names_no_batch_when_killed_between_batches";
    if let Some((folder, what, n)) = killed_at() {
        check_killed(&folder, &what, n);
    }

    let _serial = crate::serial();
    let dir = TempDir::new();
    let fs = PagesFs::new();
    let replayed = seed_segments(dir.path(), &fs);
    for moment in ["end:2".to_string(), format!("end:{replayed}")] {
        assert_no_batch_named(dir.path(), NAME, &moment);
    }
}

fn write_config(dir: &Path, folder: &Path) -> PathBuf {
    let port = {
        let ln =
            std::net::TcpListener::bind("127.0.0.1:0").unwrap_or_else(|e| panic!("free port: {e}"));
        ln.local_addr()
            .unwrap_or_else(|e| panic!("free port: {e}"))
            .port()
    };
    let config = format!(
        "store:
  folder: {}
  shards: 4
server:
  http: {{ enabled: true, host: 127.0.0.1, port: {port} }}
  tcp: {{ enabled: false, host: 127.0.0.1, port: 1 }}
log: {{ level: info, format: text }}
",
        folder.display()
    );
    let path = dir.join("elysian.yaml");
    if let Err(err) = std::fs::write(&path, config) {
        panic!("cannot write the configuration: {err}");
    }
    path
}

fn run_binary(config: &Path, args: &[&str]) -> (Option<i32>, String) {
    let spawned = Command::new(env!("CARGO_BIN_EXE_elysiandb"))
        .arg("--config")
        .arg(config)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(err) => panic!("cannot run the binary: {err}"),
    };
    let mut readers: Vec<thread::JoinHandle<Vec<u8>>> = Vec::new();
    if let Some(mut out) = child.stdout.take() {
        readers.push(thread::spawn(move || {
            let mut b = Vec::new();
            let _ = out.read_to_end(&mut b);
            b
        }));
    }
    if let Some(mut err) = child.stderr.take() {
        readers.push(thread::spawn(move || {
            let mut b = Vec::new();
            let _ = err.read_to_end(&mut b);
            b
        }));
    }
    let status = child
        .wait()
        .unwrap_or_else(|e| panic!("cannot wait for the binary: {e}"));
    let mut text = Vec::new();
    for r in readers {
        text.extend(r.join().unwrap_or_default());
    }
    (status.code(), String::from_utf8_lossy(&text).into_owned())
}

#[test]
fn test_check_command_runs_from_the_binary() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let folder = dir.path().join("data");
    let fs = PagesFs::new();
    seed(&folder, &fs);
    let config = write_config(dir.path(), &folder);
    let before = folder_state(&folder);

    let (code, text) = run_binary(&config, &["repair-log", "--check"]);
    assert_eq!(code, Some(cmd::EXIT_DONE), "{text}");
    assert_eq!(text.matches("configuration loaded").count(), 1, "{text}");
    assert!(text.contains("The log replays cleanly: "), "{text}");
    assert!(!text.contains(MARK), "{text}");
    assert_no_document_data(&text);
    assert!(
        folder_state(&folder) == before,
        "the check changed the data folder"
    );

    let e = open(&folder, &fs);
    let (code, text) = run_binary(&config, &["repair-log", "--check"]);
    close(e);
    assert_eq!(code, Some(cmd::EXIT_LOCKED), "{text}");

    let (code, text) = run_binary(&config, &["repair-log"]);
    assert_eq!(code, Some(cmd::EXIT_ERROR), "{text}");
    assert!(
        text.contains("usage: elysiandb repair-log --check"),
        "{text}"
    );
}

fn put_in(e: &Engine, entity: &[u8], ids: &[String], body: &str) {
    let res = e.update(|tx| {
        for id in ids {
            tx.put(entity, id.as_bytes(), &doc(id, body))?;
        }
        Ok(())
    });
    if let Err(err) = res {
        panic!("the write failed: {err}");
    }
}

fn body_in(e: &Engine, entity: &[u8], id: &str) -> Option<String> {
    let d = e.snapshot(entity).get(id.as_bytes())?;
    match d.decode() {
        Ok(m) => match m.get("body") {
            Some(Value::String(s)) => Some(s.clone()),
            _ => None,
        },
        Err(err) => panic!("document {id} cannot be read: {err}"),
    }
}

fn names(prefix: &str, n: usize) -> Vec<String> {
    (0..n).map(|i| format!("{prefix}{i}")).collect()
}

fn seed_around(dir: &Path, fs: &PagesFs, failing_batches: usize) -> i64 {
    let e = open(dir, fs);
    let ids: Vec<String> = (0..DOCS).map(id_of).collect();
    for chunk in ids.chunks(50) {
        put(&e, chunk, "first");
    }
    if let Err(err) = e.checkpoint() {
        panic!("the checkpoint failed: {err}");
    }
    close(e);

    fs.fail_reads_after(-1);
    let e = open(dir, fs);
    let restore_reads = fs.page_reads();
    put_in(&e, BEFORE, &names("b", 2), "kept-before");
    for p in 0..failing_batches {
        put(&e, &[id_of(DOCS - 1 - p)], LOGGED);
    }
    put_in(&e, LATER, &names("l", 3), "kept-later");
    put_in(&e, LATER, &names("m", 1), "kept-later");
    if let Err(err) = e.flush_log() {
        panic!("the log could not be flushed: {err}");
    }
    e.abandon();
    restore_reads
}

fn batches(dir: &Path, fs: &PagesFs) -> Vec<(u64, u64, usize)> {
    fs.fail_reads_after(-1);
    let (code, text) = check(dir, fs);
    assert_eq!(code, cmd::EXIT_DONE, "{text}");
    text.lines()
        .filter_map(|l| l.strip_prefix(MARK_BATCH))
        .map(|l| {
            let f: Vec<u64> = l
                .split(' ')
                .map(|n| n.parse().unwrap_or_else(|e| panic!("{l}: {e}")))
                .collect();
            (f[0], f[1], f[4] as usize)
        })
        .collect()
}

fn range(b: (u64, u64, usize)) -> String {
    format!("{}-{}", b.0, b.1)
}

fn skip(dir: &Path, fs: &PagesFs, ranges: &[(u64, u64)], answer: &str) -> (i32, String) {
    let captured = Captured::default();
    let mut input = io::Cursor::new(answer.as_bytes().to_vec());
    let code = cmd::skip_batches(
        options(dir, fs, true),
        ranges,
        &mut input,
        fs.readable_after_the_replay(captured.sink()),
    );
    (code, captured.text())
}

fn answers(ranges: &[(u64, u64)]) -> String {
    ranges.iter().map(|(a, b)| format!("{a}-{b}\n")).collect()
}

fn mode_of(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(path) {
        Ok(m) => m.permissions().mode() & 0o777,
        Err(err) => panic!("cannot stat {}: {err}", path.display()),
    }
}

#[test]
fn test_a_batch_that_cannot_be_applied_on_the_previous_checkpoint_asks_for_a_backup() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let fs = PagesFs::new();
    let restore_reads = seed(dir.path(), &fs);
    std::fs::write(dir.path().join(ariane::MANIFEST_FILE), b"{}")
        .unwrap_or_else(|err| panic!("{err}"));
    let before = folder_state(dir.path());

    fs.fail_reads_after(restore_reads);
    let captured = Captured::default();
    let code = cmd::accept_loss(
        options(dir.path(), &fs, false),
        &mut io::empty(),
        captured.sink(),
    );
    fs.fail_reads_after(-1);
    let text = captured.text();
    assert_eq!(code, cmd::EXIT_REFUSED, "{text}");
    assert!(
        text.contains(
            "Nothing was accepted, the data folder was not changed. This batch cannot be skipped, because the start uses the previous checkpoint. Restore a backup into an empty folder."
        ),
        "{text}"
    );
    assert!(folder_state(dir.path()) == before, "{text}");
}

#[test]
fn test_a_batch_to_skip_comes_before_a_loss() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let fs = PagesFs::new();
    let restore_reads = seed(dir.path(), &fs);
    let failing = *batches(dir.path(), &fs)
        .last()
        .unwrap_or_else(|| panic!("no batch"));
    let e = open(dir.path(), &fs);
    for i in 0..4 {
        put_in(&e, LATER, &[id_of(i)], &"x".repeat(3000));
    }
    if let Err(err) = e.flush_log() {
        panic!("the log could not be flushed: {err}");
    }
    e.abandon();
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir.path().join(LOG_FOLDER))
        .unwrap_or_else(|err| panic!("cannot list the log: {err}"))
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.to_string_lossy().ends_with(".seg"))
        .collect();
    files.sort();
    std::fs::remove_file(&files[files.len() - 2]).unwrap_or_else(|err| panic!("{err}"));
    let before = folder_state(dir.path());

    fs.fail_reads_after(restore_reads);
    let captured = Captured::default();
    let code = cmd::accept_loss(
        options(dir.path(), &fs, false),
        &mut io::empty(),
        captured.sink(),
    );
    fs.fail_reads_after(-1);
    let text = captured.text();
    assert_eq!(code, cmd::EXIT_FAILING_BATCH, "{text}");
    let hint = format!("elysiandb repair-log --lsn {}", range(failing));
    assert!(text.contains(&hint), "{text}");
    assert!(folder_state(dir.path()) == before, "{text}");
    assert!(ariane::open(options(dir.path(), &fs, false)).is_err());

    fs.fail_reads_after(restore_reads);
    let target = [(failing.0, failing.1)];
    let (code, text) = skip(dir.path(), &fs, &target, &answers(&target));
    fs.fail_reads_after(-1);
    assert_eq!(code, cmd::EXIT_DONE, "{text}");
    assert!(text.contains("The log is also incomplete"), "{text}");
    assert!(text.contains("The log is still incomplete"), "{text}");
    assert!(!text.contains("The next start replays"), "{text}");
    assert!(ariane::open(options(dir.path(), &fs, false)).is_err());
}

#[test]
fn test_a_skipped_batch_lets_the_folder_open_with_every_other_batch() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let fs = PagesFs::new();
    let restore_reads = seed_around(dir.path(), &fs, 1);
    let all = batches(dir.path(), &fs);
    assert_eq!(all.len(), 4, "{all:?}");
    let failing = all[1];

    fs.fail_reads_after(restore_reads);
    let opened = ariane::open(options(dir.path(), &fs, false));
    match opened {
        Ok(e) => {
            e.abandon();
            panic!("the folder opened while a batch cannot be applied");
        }
        Err(err) => assert!(
            err.to_string()
                .contains(&format!("(lsn {} to {}", failing.0, failing.1)),
            "{err}"
        ),
    }

    fs.fail_reads_after(restore_reads);
    let target = [(failing.0, failing.1)];
    let (code, text) = skip(dir.path(), &fs, &target, &answers(&target));
    assert_eq!(code, cmd::EXIT_DONE, "{text}");
    assert!(
        text.contains("The log cannot tell whether this batch was confirmed to a client"),
        "{text}"
    );
    assert!(
        text.contains(&format!("Batch lsn {} to {} skipped", failing.0, failing.1)),
        "{text}"
    );
    assert_no_document_data(&text);

    fs.fail_reads_after(restore_reads);
    let e = open(dir.path(), &fs);
    fs.fail_reads_after(-1);
    assert_eq!(body_of(&e, &id_of(DOCS - 1)).as_deref(), Some("first"));
    assert_eq!(body_in(&e, BEFORE, "b1").as_deref(), Some("kept-before"));
    assert_eq!(body_in(&e, LATER, "l2").as_deref(), Some("kept-later"));
    assert_eq!(body_in(&e, LATER, "m0").as_deref(), Some("kept-later"));
    assert_eq!(e.snapshot(ITEMS).len(), DOCS);
    put(&e, &[id_of(0)], "after-the-repair");
    close(e);

    let e = open(dir.path(), &fs);
    assert_eq!(body_of(&e, &id_of(0)).as_deref(), Some("after-the-repair"));
    assert_eq!(body_of(&e, &id_of(DOCS - 1)).as_deref(), Some("first"));
    close(e);
}

#[test]
fn test_the_skipped_batch_is_kept_in_a_private_copy() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let fs = PagesFs::new();
    seed_around(dir.path(), &fs, 1);
    let failing = batches(dir.path(), &fs)[1];

    let target = [(failing.0, failing.1)];
    let (code, text) = skip(dir.path(), &fs, &target, &answers(&target));
    assert_eq!(code, cmd::EXIT_DONE, "{text}");

    let log = dir.path().join(LOG_FOLDER);
    let list = log.join(journal::SKIPPED_FILE);
    let copy = log.join(journal::copy_name(failing.0, failing.1));
    assert_eq!(mode_of(&list), 0o600);
    assert_eq!(mode_of(&copy), 0o600);
    assert!(text.contains(&copy.display().to_string()), "{text}");

    let entries = journal::read_skipped(&OsFs, &log).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(entries.len(), 1);
    let entry = entries[0];
    assert_eq!((entry.first_lsn, entry.last_lsn), (failing.0, failing.1));
    let listed = std::fs::read_to_string(&list).unwrap_or_else(|e| panic!("{e}"));
    assert!(
        listed.starts_with("elysiandb skipped batches 1\n"),
        "{listed}"
    );

    let segment = log.join(journal::segment_name(entry.segment));
    let bytes = std::fs::read(&segment).unwrap_or_else(|e| panic!("{e}"));
    let kept = std::fs::read(&copy).unwrap_or_else(|e| panic!("{e}"));
    let at = entry.offset as usize;
    assert_eq!(kept, bytes[at..at + entry.size as usize]);

    let recs = journal::read_batch_file(&OsFs, &copy).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(recs.len(), failing.2);
    assert_eq!(journal::lsn_range(&recs), (failing.0, failing.1));
    assert!(recs.iter().all(|r| r.entity == ITEMS));
}

#[test]
fn test_repair_refuses_a_range_that_is_not_a_whole_batch() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let fs = PagesFs::new();
    seed_around(dir.path(), &fs, 1);
    let all = batches(dir.path(), &fs);
    let three = all[2];
    assert_eq!(three.2, 3, "{all:?}");
    let before = folder_state(dir.path());

    for (ranges, wanted) in [
        (vec![(three.0, three.0 + 1)], "No batch spans exactly"),
        (vec![(three.0 + 1, three.1)], "No batch spans exactly"),
        (vec![(three.0, three.1 + 1)], "No batch spans exactly"),
        (vec![(all[1].0, three.1)], "No batch spans exactly"),
        (vec![(1, 1)], "is before the last checkpoint"),
        (
            vec![(all[3].1 + 10, all[3].1 + 10)],
            "is before the last checkpoint",
        ),
    ] {
        let (code, text) = skip(dir.path(), &fs, &ranges, &answers(&ranges));
        assert_eq!(code, cmd::EXIT_REFUSED, "{ranges:?}: {text}");
        assert!(text.contains(wanted), "{ranges:?}: {text}");
        assert!(!text.contains("Type "), "{ranges:?}: {text}");
        assert!(
            folder_state(dir.path()) == before,
            "a refused repair changed the data folder"
        );
    }
}

#[test]
fn test_repair_asks_for_the_range_before_writing() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let fs = PagesFs::new();
    seed_around(dir.path(), &fs, 1);
    let failing = batches(dir.path(), &fs)[1];
    let target = [(failing.0, failing.1)];
    let before = folder_state(dir.path());

    for answer in [
        "",
        "\n",
        "yes\n",
        "y\n",
        &format!("{}\n", failing.0),
        "1-1\n",
    ] {
        let (code, text) = skip(dir.path(), &fs, &target, answer);
        assert_eq!(code, cmd::EXIT_REFUSED, "{answer:?}: {text}");
        assert!(
            text.contains(&format!("Type {} to skip this batch:", range(failing))),
            "{text}"
        );
        assert!(text.ends_with("Skip aborted.\n"), "{answer:?}: {text}");
        assert!(
            folder_state(dir.path()) == before,
            "an aborted repair changed the data folder"
        );
    }

    let (code, text) = skip(
        dir.path(),
        &fs,
        &target,
        &format!("  {}  \n", range(failing)),
    );
    assert_eq!(code, cmd::EXIT_DONE, "{text}");
}

#[test]
fn test_repair_names_another_batch_that_cannot_be_applied() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let fs = PagesFs::new();
    let restore_reads = seed_around(dir.path(), &fs, 2);
    let all = batches(dir.path(), &fs);
    assert_eq!(all.len(), 5, "{all:?}");
    let (first, second) = (all[1], all[2]);
    let before = folder_state(dir.path());

    fs.fail_reads_after(restore_reads);
    let target = [(first.0, first.1)];
    let (code, text) = skip(dir.path(), &fs, &target, &answers(&target));
    assert_eq!(code, cmd::EXIT_REFUSED, "{text}");
    assert!(
        text.contains(&format!(
            "Even without the batches to skip, batch lsn {} to {}",
            second.0, second.1
        )),
        "{text}"
    );
    assert!(
        text.contains(&format!("Add --lsn {} to skip it too.", range(second))),
        "{text}"
    );
    assert!(folder_state(dir.path()) == before);

    fs.fail_reads_after(restore_reads);
    let both = [(first.0, first.1), (second.0, second.1)];
    let (code, text) = skip(dir.path(), &fs, &both, &answers(&both));
    assert_eq!(code, cmd::EXIT_DONE, "{text}");

    fs.fail_reads_after(restore_reads);
    let e = open(dir.path(), &fs);
    fs.fail_reads_after(-1);
    assert_eq!(body_in(&e, LATER, "l0").as_deref(), Some("kept-later"));
    close(e);
}

#[test]
fn test_repair_refuses_a_folder_held_by_another_process() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let fs = PagesFs::new();
    seed_around(dir.path(), &fs, 1);
    let failing = batches(dir.path(), &fs)[1];
    let target = [(failing.0, failing.1)];

    let e = open(dir.path(), &fs);
    let (code, text) = skip(dir.path(), &fs, &target, &answers(&target));
    close(e);
    assert_eq!(code, cmd::EXIT_LOCKED, "{text}");
    assert!(
        !dir.path()
            .join(LOG_FOLDER)
            .join(journal::SKIPPED_FILE)
            .exists()
    );
}

#[test]
fn test_compaction_leaves_a_skipped_batch_out() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let fs = PagesFs::new();
    let e = open(dir.path(), &fs);
    put(&e, &names("d", 50), "first");
    if let Err(err) = e.kv_put(b"k1", b"old", 0) {
        panic!("{err}");
    }
    if let Err(err) = e.checkpoint() {
        panic!("{err}");
    }
    put(&e, &["d1".to_string()], "skipped");
    if let Err(err) = e.kv_put(b"k1", b"skipped", 0) {
        panic!("{err}");
    }
    if let Err(err) = e.flush_log() {
        panic!("{err}");
    }
    e.abandon();

    let all = batches(dir.path(), &fs);
    assert_eq!(all.len(), 2, "{all:?}");
    let targets = [(all[0].0, all[0].1), (all[1].0, all[1].1)];
    let (code, text) = skip(dir.path(), &fs, &targets, &answers(&targets));
    assert_eq!(code, cmd::EXIT_DONE, "{text}");

    let e = open(dir.path(), &fs);
    assert_eq!(body_of(&e, "d1").as_deref(), Some("first"));
    assert_eq!(
        e.kv_get(b"k1").and_then(|v| v.0.ok().flatten()),
        Some(b"old".to_vec())
    );
    let others: Vec<String> = names("d", 50).into_iter().filter(|d| d != "d1").collect();
    put(&e, &others, "moved");
    for round in 0..40 {
        put_in(&e, LATER, &names("f", 20), &format!("fill-{round}"));
    }
    if let Err(err) = e.checkpoint() {
        panic!("{err}");
    }
    let compacted = e.compact(1000).unwrap_or_else(|err| panic!("{err}"));
    assert!(compacted > 0, "nothing was compacted");
    if let Err(err) = e.checkpoint() {
        panic!("{err}");
    }
    assert_eq!(body_of(&e, "d1").as_deref(), Some("first"));
    assert_eq!(
        e.kv_get(b"k1").and_then(|v| v.0.ok().flatten()),
        Some(b"old".to_vec())
    );
    close(e);

    let e = open(dir.path(), &fs);
    assert_eq!(body_of(&e, "d1").as_deref(), Some("first"));
    assert_eq!(
        e.kv_get(b"k1").and_then(|v| v.0.ok().flatten()),
        Some(b"old".to_vec())
    );
    close(e);
}

#[test]
fn test_skipped_batches_stay_exact_across_a_clear_and_inert_ones_are_dropped() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let fs = PagesFs::new();
    seed_around(dir.path(), &fs, 1);
    let failing = batches(dir.path(), &fs)[1];
    let target = [(failing.0, failing.1)];
    let (code, text) = skip(dir.path(), &fs, &target, &answers(&target));
    assert_eq!(code, cmd::EXIT_DONE, "{text}");

    let e = open(dir.path(), &fs);
    if let Err(err) = e.update(|tx| {
        tx.clear_all();
        Ok(())
    }) {
        panic!("{err}");
    }
    put(&e, &[id_of(DOCS - 1)], "after-the-clear");
    close(e);

    let e = open(dir.path(), &fs);
    assert_eq!(e.snapshot(ITEMS).len(), 1);
    assert_eq!(
        body_of(&e, &id_of(DOCS - 1)).as_deref(),
        Some("after-the-clear")
    );
    if let Err(err) = e.checkpoint() {
        panic!("{err}");
    }
    put(&e, &[id_of(1)], "next");
    if let Err(err) = e.flush_log() {
        panic!("{err}");
    }
    e.abandon();

    let (code, text) = check(dir.path(), &fs);
    assert_eq!(code, cmd::EXIT_DONE, "{text}");
    assert!(!text.contains("skipped as recorded"), "{text}");

    let next = batches(dir.path(), &fs)[0];
    let target = [(next.0, next.1)];
    let (code, text) = skip(dir.path(), &fs, &target, &answers(&target));
    assert_eq!(code, cmd::EXIT_DONE, "{text}");
    let log = dir.path().join(LOG_FOLDER);
    let entries = journal::read_skipped(&OsFs, &log).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(entries.len(), 1);
    assert_eq!(
        (entries[0].first_lsn, entries[0].last_lsn),
        (next.0, next.1)
    );
    assert!(log.join(journal::copy_name(failing.0, failing.1)).exists());

    let e = open(dir.path(), &fs);
    assert_eq!(body_of(&e, &id_of(1)), None);
    assert_eq!(
        body_of(&e, &id_of(DOCS - 1)).as_deref(),
        Some("after-the-clear")
    );
    close(e);
}

#[test]
fn test_an_unreadable_list_of_skipped_batches_refuses_the_start() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let fs = PagesFs::new();
    seed_around(dir.path(), &fs, 0);
    let list = dir.path().join(LOG_FOLDER).join(journal::SKIPPED_FILE);

    for bad in [
        "",
        "elysiandb skipped batches 1",
        "elysiandb skipped batches 2\n",
        "elysiandb skipped batches 1\n1 2 3\n",
        "elysiandb skipped batches 1\n1 16 40 9 8 7\n",
        "elysiandb skipped batches 1\n1 16 40 8 9 x\n",
    ] {
        if let Err(err) = std::fs::write(&list, bad) {
            panic!("{err}");
        }
        match ariane::open(options(dir.path(), &fs, false)) {
            Ok(e) => {
                e.abandon();
                panic!("the folder opened with {bad:?}");
            }
            Err(err) => assert!(err.to_string().contains("is malformed"), "{err}"),
        }
        let (code, text) = check(dir.path(), &fs);
        assert_eq!(code, cmd::EXIT_ERROR, "{text}");
        assert!(text.contains("is malformed"), "{text}");
    }

    if let Err(err) = std::fs::write(&list, "elysiandb skipped batches 1\n") {
        panic!("{err}");
    }
    let e = open(dir.path(), &fs);
    assert_eq!(body_in(&e, LATER, "l0").as_deref(), Some("kept-later"));
    close(e);
}

fn mem_options(dir: &Path, fs: &PagesFs) -> Options {
    options(dir, fs, true)
}

fn mem_open(dir: &Path, fs: &PagesFs) -> Result<Arc<Engine>, String> {
    ariane::open(Options {
        background: false,
        ..mem_options(dir, fs)
    })
    .map_err(|e| e.to_string())
}

fn mem_skip(dir: &Path, mem: &MemFs, target: &[(u64, u64)], crash_at: i64) -> i32 {
    mem.set_ops(0);
    mem.set_crash_at(crash_at);
    let fs = PagesFs::over(Arc::new(mem.clone()));
    let captured = Captured::default();
    let mut input = io::Cursor::new(answers(target).into_bytes());
    cmd::skip_batches(mem_options(dir, &fs), target, &mut input, captured.sink())
}

#[test]
fn test_a_repair_cut_at_any_step_leaves_the_folder_before_or_after() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let mem = new_mem_fs();
    let fs = PagesFs::over(Arc::new(mem.clone()));
    let restore_reads = seed_around(dir.path(), &fs, 1);
    let failing = batches(dir.path(), &fs)[1];
    let target = [(failing.0, failing.1)];
    let base = mem.after_process_crash();

    let full = base.after_process_crash();
    assert_eq!(mem_skip(dir.path(), &full, &target, 0), cmd::EXIT_DONE);
    let total = full.ops();

    let mut cuts = 0;
    for at in 1..=total {
        let cut = base.after_process_crash();
        let code = mem_skip(dir.path(), &cut, &target, at);
        let after = cut.after_power_loss();
        let fs = PagesFs::over(Arc::new(after.clone()));

        fs.fail_reads_after(restore_reads);
        match mem_open(dir.path(), &fs) {
            Ok(e) => {
                fs.fail_reads_after(-1);
                let copy = dir
                    .path()
                    .join(LOG_FOLDER)
                    .join(journal::copy_name(failing.0, failing.1));
                assert!(
                    durable::read_file(&after, &copy).is_ok_and(|b| !b.is_empty()),
                    "cut at {at}: the batch is skipped without its copy"
                );
                assert_eq!(
                    code,
                    cmd::EXIT_DONE,
                    "cut at {at}: the batch is skipped but the repair failed"
                );
                assert_eq!(
                    body_of(&e, &id_of(DOCS - 1)).as_deref(),
                    Some("first"),
                    "cut at {at}"
                );
                assert_eq!(
                    body_in(&e, LATER, "l2").as_deref(),
                    Some("kept-later"),
                    "cut at {at}"
                );
                e.abandon();
            }
            Err(err) => {
                cuts += 1;
                assert!(
                    err.contains(&format!("(lsn {} to {}", failing.0, failing.1)),
                    "cut at {at}: {err}"
                );
                after.set_ops(0);
                after.set_crash_at(0);
                let fs = PagesFs::over(Arc::new(after.clone()));
                fs.fail_reads_after(restore_reads);
                let captured = Captured::default();
                let mut input = io::Cursor::new(answers(&target).into_bytes());
                let code = cmd::skip_batches(
                    mem_options(dir.path(), &fs),
                    &target,
                    &mut input,
                    fs.readable_after_the_replay(captured.sink()),
                );
                assert_eq!(code, cmd::EXIT_DONE, "cut at {at}: {}", captured.text());
                fs.fail_reads_after(restore_reads);
                match mem_open(dir.path(), &fs) {
                    Ok(e) => e.abandon(),
                    Err(err) => {
                        panic!("cut at {at}: the second repair did not open the folder: {err}")
                    }
                }
            }
        }
    }
    assert!(cuts > 0, "no cut left the folder as it was");
}

#[test]
fn test_other_commands_keep_the_configuration_line_with_the_worker_variable() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let folder = dir.path().join("data");
    let config = write_config(dir.path(), &folder);

    let out = match Command::new(env!("CARGO_BIN_EXE_elysiandb"))
        .arg("--config")
        .arg(&config)
        .arg("help")
        .env("ELYSIANDB_REPAIR_LOG_CHECK", "1")
        .stdin(Stdio::null())
        .output()
    {
        Ok(out) => out,
        Err(err) => panic!("cannot run the binary: {err}"),
    };
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(text.matches("configuration loaded").count(), 1, "{text}");

    let mut server = match Command::new(env!("CARGO_BIN_EXE_elysiandb"))
        .arg("--config")
        .arg(&config)
        .arg("server")
        .env("ELYSIANDB_REPAIR_LOG_CHECK", "1")
        .env("ELYSIANDB_ADMIN_PASSWORD", "repair-log-test-password")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(err) => panic!("cannot run the server: {err}"),
    };
    let stdout = server
        .stdout
        .take()
        .unwrap_or_else(|| panic!("the server has no output"));
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let mut reader = io::BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            match io::BufRead::read_line(&mut reader, &mut line) {
                Ok(0) | Err(_) => return,
                Ok(_) => {
                    if line.contains("configuration loaded") {
                        let _ = tx.send(());
                        return;
                    }
                }
            }
        }
    });
    let seen = rx.recv_timeout(std::time::Duration::from_secs(60)).is_ok();
    let _ = server.kill();
    let _ = server.wait();
    assert!(seen, "the server did not log its configuration");
}

fn update(
    e: &Engine,
    f: impl FnMut(&mut ariane::Tx<'_>) -> Result<(), elysiandb::gocompat::errors::BoxError>,
) {
    if let Err(err) = e.update(f) {
        panic!("the write failed: {err}");
    }
}

fn kv_text(e: &Engine, key: &[u8]) -> Option<String> {
    e.kv_get(key)
        .and_then(|(v, _)| v.ok().flatten())
        .map(|v| String::from_utf8_lossy(&v).into_owned())
}

fn assert_guarded(e: &Engine, when: &str) {
    assert_eq!(body_of(e, "d1").as_deref(), Some("first"), "{when}");
    assert_eq!(body_of(e, "d2").as_deref(), Some("second"), "{when}");
    assert_eq!(body_of(e, "d3").as_deref(), Some("first"), "{when}");
    assert_eq!(kv_text(e, b"k1").as_deref(), Some("old"), "{when}");
    assert_eq!(kv_text(e, b"k2").as_deref(), Some("second"), "{when}");
}

#[test]
fn test_compaction_never_brings_back_a_skipped_batch() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let fs = PagesFs::new();
    let filler = "x".repeat(300);

    let e = open(dir.path(), &fs);
    put(&e, &names("f", 12), &filler);
    put(
        &e,
        &["d1".to_string(), "d2".to_string(), "d3".to_string()],
        "first",
    );
    for key in [b"k1", b"k2"] {
        if let Err(err) = e.kv_put(key, b"old", 0) {
            panic!("{err}");
        }
    }
    for _ in 0..3 {
        put(&e, &names("f", 12), "dead");
    }
    for round in 0..20 {
        put_in(&e, LATER, &names("r", 10), &format!("{filler}{round}"));
    }
    if let Err(err) = e.checkpoint() {
        panic!("{err}");
    }

    put(&e, &["d1".to_string()], "skipped");
    if let Err(err) = e.kv_put(b"k1", b"skipped", 0) {
        panic!("{err}");
    }
    put(&e, &["d2".to_string()], "second");
    if let Err(err) = e.kv_put(b"k2", b"second", 0) {
        panic!("{err}");
    }
    let compacted = e.compact(1000).unwrap_or_else(|err| panic!("{err}"));
    assert!(compacted > 0, "nothing was compacted");
    if let Err(err) = e.flush_log() {
        panic!("{err}");
    }
    e.abandon();

    let all = batches(dir.path(), &fs);
    assert!(all.len() >= 4, "{all:?}");
    let targets = [(all[0].0, all[0].1), (all[1].0, all[1].1)];
    let (code, text) = skip(dir.path(), &fs, &targets, &answers(&targets));
    assert_eq!(code, cmd::EXIT_DONE, "{text}");

    let e = open(dir.path(), &fs);
    assert_guarded(&e, "after the replay");
    if let Err(err) = e.checkpoint() {
        panic!("{err}");
    }
    close(e);

    let e = open(dir.path(), &fs);
    assert_guarded(&e, "after a checkpoint and a new start");
    close(e);
}

fn manifest_backup(dir: &Path) -> Vec<u8> {
    std::fs::read(dir.join(ariane::MANIFEST_FILE)).unwrap_or_else(|e| panic!("{e}"))
}

#[test]
fn test_repair_refuses_after_falling_back_to_the_previous_checkpoint() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let fs = PagesFs::new();
    let e = open(dir.path(), &fs);
    put(&e, &names("d", 20), "first");
    if let Err(err) = e.checkpoint() {
        panic!("{err}");
    }
    put(&e, &names("d", 5), "second");
    if let Err(err) = e.checkpoint() {
        panic!("{err}");
    }
    put(&e, &["d1".to_string()], "third");
    if let Err(err) = e.flush_log() {
        panic!("{err}");
    }
    e.abandon();

    let last = batches(dir.path(), &fs);
    let target = [(last[0].0, last[0].1)];
    let manifest = manifest_backup(dir.path());
    let path = dir.path().join(ariane::MANIFEST_FILE);

    for case in ["invalid", "missing"] {
        if case == "invalid" {
            if let Err(err) = std::fs::write(&path, b"{}") {
                panic!("{err}");
            }
        } else if let Err(err) = std::fs::remove_file(&path) {
            panic!("{err}");
        }
        let before = folder_state(dir.path());

        let (code, text) = check(dir.path(), &fs);
        assert_eq!(code, cmd::EXIT_DONE, "{case}: {text}");
        assert!(
            text.contains("The last checkpoint is missing or damaged: the start replays the log from the previous one."),
            "{case}: {text}"
        );

        let (code, text) = skip(dir.path(), &fs, &target, &answers(&target));
        assert_eq!(code, cmd::EXIT_REFUSED, "{case}: {text}");
        assert!(
            text.contains(
                "The last checkpoint is missing or damaged and the replay starts from the previous one"
            ),
            "{case}: {text}"
        );
        assert!(!text.contains("Type "), "{case}: {text}");
        assert!(
            folder_state(dir.path()) == before,
            "{case}: a refused repair changed the data folder"
        );

        if let Err(err) = std::fs::write(&path, &manifest) {
            panic!("{err}");
        }
    }

    fs.manifest_unreadable.store(true, Ordering::SeqCst);
    let before = folder_state(dir.path());
    let (code, text) = check(dir.path(), &fs);
    assert_eq!(code, cmd::EXIT_ERROR, "{text}");
    assert!(
        text.contains("The check failed: cannot read MANIFEST: manifest read refused. "),
        "{text}"
    );
    let (code, text) = skip(dir.path(), &fs, &target, &answers(&target));
    assert_eq!(code, cmd::EXIT_ERROR, "{text}");
    assert!(
        text.contains("The repair failed: cannot read MANIFEST: manifest read refused. "),
        "{text}"
    );
    assert!(!text.contains("Type "), "{text}");
    assert!(
        folder_state(dir.path()) == before,
        "a refused command changed the data folder"
    );
    fs.manifest_unreadable.store(false, Ordering::SeqCst);

    let (code, text) = skip(dir.path(), &fs, &target, &answers(&target));
    assert_eq!(code, cmd::EXIT_DONE, "{text}");
}

fn refused_without_change(dir: &Path, fs: &PagesFs, target: (u64, u64, usize), wanted: &str) {
    let before = folder_state(dir);
    let ranges = [(target.0, target.1)];
    let (code, text) = skip(dir, fs, &ranges, &answers(&ranges));
    assert_eq!(code, cmd::EXIT_REFUSED, "{text}");
    assert!(text.contains(wanted), "{text}");
    assert!(text.contains("Restore a backup instead."), "{text}");
    assert!(!text.contains("Type "), "{text}");
    assert!(
        folder_state(dir) == before,
        "a refused repair changed the data folder"
    );
}

fn accepted(dir: &Path, fs: &PagesFs, target: (u64, u64, usize)) {
    let ranges = [(target.0, target.1)];
    let (code, text) = skip(dir, fs, &ranges, &answers(&ranges));
    assert_eq!(code, cmd::EXIT_DONE, "{text}");
}

#[test]
fn test_repair_refuses_a_reset_followed_by_later_writes() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let fs = PagesFs::new();
    let e = open(dir.path(), &fs);
    put(&e, &names("d", 10), "first");
    if let Err(err) = e.checkpoint() {
        panic!("{err}");
    }
    update(&e, |tx| {
        tx.reset_entity(ITEMS);
        tx.put(ITEMS, b"d0", &doc("d0", "after-reset"))
    });
    put(&e, &["d1".to_string()], "confirmed-later");
    if let Err(err) = e.flush_log() {
        panic!("{err}");
    }
    e.abandon();

    let all = batches(dir.path(), &fs);
    assert_eq!(all.len(), 2, "{all:?}");
    refused_without_change(
        dir.path(),
        &fs,
        all[0],
        &format!(
            "Later records write to entity items after batch lsn {} to {} resets it",
            all[0].0, all[0].1
        ),
    );

    let e = open(dir.path(), &fs);
    assert_eq!(body_of(&e, "d1").as_deref(), Some("confirmed-later"));
    update(&e, |tx| {
        tx.reset_entity(ITEMS);
        tx.put(ITEMS, b"d5", &doc("d5", "after-second-reset"))
    });
    put(&e, &["d6".to_string()], "later-again");
    if let Err(err) = e.flush_log() {
        panic!("{err}");
    }
    e.abandon();

    let all = batches(dir.path(), &fs);
    assert_eq!(all.len(), 4, "{all:?}");
    refused_without_change(dir.path(), &fs, all[0], "resets it");

    let e = open(dir.path(), &fs);
    if let Err(err) = e.checkpoint() {
        panic!("{err}");
    }
    update(&e, |tx| {
        tx.reset_entity(ITEMS);
        Ok(())
    });
    update(&e, |tx| {
        tx.reset_entity(ITEMS);
        tx.put(ITEMS, b"d7", &doc("d7", "after-third-reset"))
    });
    put(&e, &["d8".to_string()], "after-the-next-reset");
    if let Err(err) = e.flush_log() {
        panic!("{err}");
    }
    e.abandon();

    let all = batches(dir.path(), &fs);
    assert_eq!(all.len(), 3, "{all:?}");
    accepted(dir.path(), &fs, all[0]);
    let e = open(dir.path(), &fs);
    assert_eq!(body_of(&e, "d7").as_deref(), Some("after-third-reset"));
    assert_eq!(body_of(&e, "d8").as_deref(), Some("after-the-next-reset"));
    assert_eq!(e.snapshot(ITEMS).len(), 2);
    close(e);
}

#[test]
fn test_repair_skips_a_reset_that_was_never_applied() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let fs = PagesFs::new();
    let others: &[u8] = b"others";
    let e = open(dir.path(), &fs);
    let ids: Vec<String> = (0..DOCS).map(id_of).collect();
    for chunk in ids.chunks(50) {
        put(&e, chunk, "first");
        put_in(&e, others, chunk, "first");
    }
    if let Err(err) = e.checkpoint() {
        panic!("{err}");
    }
    close(e);

    fs.fail_reads_after(-1);
    let e = open(dir.path(), &fs);
    let restore_reads = fs.page_reads();
    let cold = id_of(DOCS - 1);
    update(&e, |tx| {
        tx.reset_entity(ITEMS);
        tx.put(others, cold.as_bytes(), &doc(&cold, "changed"))
    });
    put_in(&e, LATER, &names("l", 2), "kept-later");
    if let Err(err) = e.flush_log() {
        panic!("{err}");
    }
    e.abandon();

    let all = batches(dir.path(), &fs);
    assert_eq!(all.len(), 2, "{all:?}");

    fs.fail_reads_after(restore_reads);
    if let Ok(e) = ariane::open(options(dir.path(), &fs, false)) {
        e.abandon();
        panic!("the folder opened while the reset batch cannot be applied");
    }

    fs.fail_reads_after(restore_reads);
    accepted(dir.path(), &fs, all[0]);

    fs.fail_reads_after(restore_reads);
    let e = open(dir.path(), &fs);
    fs.fail_reads_after(-1);
    assert_eq!(e.snapshot(ITEMS).len(), DOCS);
    assert_eq!(body_of(&e, &cold).as_deref(), Some("first"));
    assert_eq!(body_in(&e, others, &cold).as_deref(), Some("first"));
    assert_eq!(body_in(&e, LATER, "l1").as_deref(), Some("kept-later"));
    put(&e, std::slice::from_ref(&cold), "after-the-repair");
    if let Err(err) = e.checkpoint() {
        panic!("{err}");
    }
    close(e);

    let e = open(dir.path(), &fs);
    assert_eq!(body_of(&e, &cold).as_deref(), Some("after-the-repair"));
    assert_eq!(e.snapshot(ITEMS).len(), DOCS);
    close(e);
}

#[test]
fn test_repair_handles_entity_creation_and_removal() {
    let _serial = crate::serial();
    let fresh: &[u8] = b"fresh";
    let gone: &[u8] = b"gone";

    for later in [true, false] {
        let dir = TempDir::new();
        let fs = PagesFs::new();
        let e = open(dir.path(), &fs);
        update(&e, |tx| {
            tx.ensure_type(gone);
            tx.put(gone, b"g0", &doc("g0", "first"))
        });
        if let Err(err) = e.checkpoint() {
            panic!("{err}");
        }
        update(&e, |tx| {
            tx.ensure_type(fresh);
            tx.put(fresh, b"n0", &doc("n0", "created"))
        });
        if later {
            put_in(&e, fresh, &["n1".to_string()], "confirmed-later");
        }
        if let Err(err) = e.flush_log() {
            panic!("{err}");
        }
        e.abandon();

        let all = batches(dir.path(), &fs);
        if later {
            refused_without_change(dir.path(), &fs, all[0], "creates it");
            continue;
        }
        accepted(dir.path(), &fs, all[0]);
        let e = open(dir.path(), &fs);
        assert!(!e.type_exists(fresh));
        assert_eq!(body_in(&e, fresh, "n0"), None);
        assert!(e.type_exists(gone));
        close(e);
    }

    for later in [true, false] {
        let dir = TempDir::new();
        let fs = PagesFs::new();
        let e = open(dir.path(), &fs);
        update(&e, |tx| {
            tx.ensure_type(gone);
            tx.put(gone, b"g0", &doc("g0", "first"))
        });
        if let Err(err) = e.checkpoint() {
            panic!("{err}");
        }
        update(&e, |tx| {
            tx.drop_type(gone);
            Ok(())
        });
        if later {
            put_in(&e, gone, &["g1".to_string()], "confirmed-later");
        }
        if let Err(err) = e.flush_log() {
            panic!("{err}");
        }
        e.abandon();

        let all = batches(dir.path(), &fs);
        if later {
            refused_without_change(dir.path(), &fs, all[0], "drops it");
            continue;
        }
        accepted(dir.path(), &fs, all[0]);
        let e = open(dir.path(), &fs);
        assert!(e.type_exists(gone));
        assert_eq!(body_in(&e, gone, "g0").as_deref(), Some("first"));
        close(e);
    }
}

#[test]
fn test_a_repair_stopped_by_a_folder_sync_error_completes_when_run_again() {
    let _serial = crate::serial();
    for (syncs_before, recorded) in [(1i64, true), (0i64, false)] {
        let dir = TempDir::new();
        let fs = PagesFs::new();
        let restore_reads = seed_around(dir.path(), &fs, 1);
        let failing = batches(dir.path(), &fs)[1];
        let target = [(failing.0, failing.1)];
        let log = dir.path().join(LOG_FOLDER);
        let list = log.join(journal::SKIPPED_FILE);
        let copy = log.join(journal::copy_name(failing.0, failing.1));

        fs.fail_reads_after(restore_reads);
        fs.log_syncs_before_failure
            .store(syncs_before, Ordering::SeqCst);
        let (code, text) = skip(dir.path(), &fs, &target, &answers(&target));
        fs.log_syncs_before_failure.store(-1, Ordering::SeqCst);
        assert_eq!(code, cmd::EXIT_ERROR, "{syncs_before}: {text}");
        assert!(
            text.contains("The repair failed: "),
            "{syncs_before}: {text}"
        );
        assert!(copy.exists(), "{syncs_before}: the copy is missing");
        assert_eq!(list.exists(), recorded, "{syncs_before}");

        if recorded {
            fs.fail_reads_after(restore_reads);
            fs.log_syncs_before_failure.store(0, Ordering::SeqCst);
            let (code, text) = skip(dir.path(), &fs, &target, &answers(&target));
            fs.log_syncs_before_failure.store(-1, Ordering::SeqCst);
            assert_eq!(code, cmd::EXIT_ERROR, "{text}");
            assert!(text.contains("is already skipped."), "{text}");
            assert!(text.contains("The repair failed: "), "{text}");
        }

        fs.fail_reads_after(restore_reads);
        let syncs = fs.log_syncs.load(Ordering::SeqCst);
        let (code, text) = skip(dir.path(), &fs, &target, &answers(&target));
        assert_eq!(code, cmd::EXIT_DONE, "{syncs_before}: {text}");
        assert!(
            fs.log_syncs.load(Ordering::SeqCst) > syncs,
            "{syncs_before}: the run again did not sync the log folder"
        );
        if recorded {
            assert!(
                text.contains(&format!(
                    "Batch lsn {} to {} is already skipped.",
                    failing.0, failing.1
                )),
                "{text}"
            );
        } else {
            assert!(
                text.contains(&format!("Batch lsn {} to {} skipped", failing.0, failing.1)),
                "{text}"
            );
        }
        let entries = journal::read_skipped(&OsFs, &log).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(entries.len(), 1, "{syncs_before}");

        fs.fail_reads_after(restore_reads);
        let e = open(dir.path(), &fs);
        fs.fail_reads_after(-1);
        assert_eq!(body_of(&e, &id_of(DOCS - 1)).as_deref(), Some("first"));
        assert_eq!(body_in(&e, LATER, "l2").as_deref(), Some("kept-later"));
        close(e);
    }
}

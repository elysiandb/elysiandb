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

use crate::tempdir::TempDir;

const ITEMS: &[u8] = b"items";
const DOCS: usize = 400;
const LOGGED: &str = "written-after-the-checkpoint";
const HELPER: &str = "ELYSIANDB_SKIP_BATCH_HELPER";
const FOLDER: &str = "ELYSIANDB_SKIP_BATCH_FOLDER";
const ALLOWED: &str = "ELYSIANDB_SKIP_BATCH_ALLOWED";
const MARK: &str = "\u{1e}skip-batch ";

#[derive(Clone)]
struct PagesFs {
    inner: Arc<dyn Fs>,
    reads: Arc<AtomicI64>,
    allowed: Arc<AtomicI64>,
    kill: Arc<AtomicBool>,
}

impl PagesFs {
    fn new() -> PagesFs {
        PagesFs {
            inner: Arc::new(OsFs),
            reads: Arc::new(AtomicI64::new(0)),
            allowed: Arc::new(AtomicI64::new(-1)),
            kill: Arc::new(AtomicBool::new(false)),
        }
    }

    fn fail_reads_after(&self, allowed: i64) {
        self.reads.store(0, Ordering::SeqCst);
        self.allowed.store(allowed, Ordering::SeqCst);
    }

    fn kill_instead(&self) {
        self.kill.store(true, Ordering::SeqCst);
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
        self.inner.sync_dir(path)
    }
}

struct PagesFile {
    file: Arc<dyn File>,
    page: bool,
    fs: PagesFs,
}

fn kill_self() {
    let pid = std::process::id().to_string();
    let _ = Command::new("kill").args(["-9", &pid]).status();
    thread::sleep(std::time::Duration::from_secs(60));
}

impl File for PagesFile {
    fn read_at(&self, buf: &mut [u8], off: u64) -> (usize, Option<FsError>) {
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
        text.contains("To skip it: elysiandb skip-batch --lsn "),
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

    assert_eq!(code, cmd::EXIT_DONE, "{text}");
    assert!(
        text.contains("The log is damaged before its end: the next start replays nothing after the damage and sets the rest aside."),
        "{text}"
    );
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
        text.contains("The check cannot go on without writing to the data folder (mkdir "),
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
    const NAME: &str = "skip_batch::test_check_names_the_batch_when_the_replay_is_killed";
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
        text.contains("To skip it: elysiandb skip-batch --lsn "),
        "{text}"
    );
    assert!(!text.contains(MARK), "{text}");
    assert_no_document_data(&text);
    assert!(
        folder_state(dir.path()) == before,
        "the check changed the data folder"
    );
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

    let (code, text) = run_binary(&config, &["skip-batch", "--check"]);
    assert_eq!(code, Some(cmd::EXIT_DONE), "{text}");
    assert!(text.contains("The log replays cleanly: "), "{text}");
    assert!(!text.contains(MARK), "{text}");
    assert_no_document_data(&text);
    assert!(
        folder_state(&folder) == before,
        "the check changed the data folder"
    );

    let e = open(&folder, &fs);
    let (code, text) = run_binary(&config, &["skip-batch", "--check"]);
    close(e);
    assert_eq!(code, Some(cmd::EXIT_LOCKED), "{text}");

    let (code, text) = run_binary(&config, &["skip-batch"]);
    assert_eq!(code, Some(cmd::EXIT_ERROR), "{text}");
    assert!(
        text.contains("usage: elysiandb skip-batch --check"),
        "{text}"
    );
}

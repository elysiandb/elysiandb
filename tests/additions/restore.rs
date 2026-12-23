use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, ThreadId};

use elysiandb::acl;
use elysiandb::api;
use elysiandb::backup;
use elysiandb::cmd;
use elysiandb::configuration::Config;
use elysiandb::globals;
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::security;
use elysiandb::storage;

use crate::tempdir::TempDir;

const HELPER: &str = "RUN_RESTORE_HELPER";
const FOLDER: &str = "RESTORE_HELPER_FOLDER";
const DOCUMENTS: usize = 3000;
const KV_KEYS: usize = 4000;
const STOP: &str = "the archive stops here";

fn configure(folder: &Path) {
    let mut cfg = Config::default();
    cfg.store.folder = folder.to_string_lossy().into_owned();
    cfg.store.shards = 4;
    cfg.store.durability = "write".to_string();
    globals::set_config(Some(Arc::new(cfg)));
}

fn noise(seed: usize) -> String {
    let mut x = (seed as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut out = String::with_capacity(64);
    for _ in 0..4 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.push_str(&format!("{x:016x}"));
    }
    out
}

fn archive() -> Vec<u8> {
    for i in 0..DOCUMENTS {
        let mut d = Map::from([
            ("id".to_string(), Value::String(format!("d{i}"))),
            ("body".to_string(), Value::String(noise(i))),
        ]);
        assert!(api::write_entity(b"items", &mut d).is_empty());
    }
    for i in 0..KV_KEYS {
        if let Err(err) = storage::put_key_value(format!("k{i}").as_bytes(), noise(i).as_bytes()) {
            panic!("cannot write a key: {err}");
        }
    }

    let mut buf = Vec::new();
    if let Err(err) = backup::create(&mut buf, elysiandb::gocompat::time::Time::now()) {
        panic!("cannot create the archive: {err}");
    }
    buf
}

struct StoppingReader {
    inner: Cursor<Vec<u8>>,
    main: ThreadId,
    helped: Arc<AtomicBool>,
}

impl std::io::Seek for StoppingReader {
    fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(to)
    }
}

impl Read for StoppingReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let current = thread::current();
        if current.name() == Some("restore-reader") {
            self.helped.store(true, Ordering::SeqCst);
        } else if current.id() == self.main && self.helped.load(Ordering::SeqCst) {
            std::panic::panic_any(STOP);
        }
        self.inner.read(buf)
    }
}

fn run_helper() {
    elysiandb::sync::install_base_panic_hook();
    let Some(folder) = std::env::var_os(FOLDER) else {
        panic!("the helper has no folder");
    };
    configure(Path::new(&folder));
    storage::load_db();
    storage::load_json_db();
    if let Err(err) = security::init_admin_user_if_not_exists() {
        panic!("cannot create the default admin: {err}");
    }

    let data = archive();
    let manifest = match backup::verify(Cursor::new(data.clone())) {
        Ok(m) => m,
        Err(err) => panic!("the archive is not valid: {err}"),
    };
    let src = StoppingReader {
        inner: Cursor::new(data),
        main: thread::current().id(),
        helped: Arc::new(AtomicBool::new(false)),
    };
    let res = backup::apply(src, &manifest);
    panic!("the restore returned instead of stopping: {:?}", res.err());
}

fn helper(name: &str, folder: &Path) -> Output {
    match std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args([name, "--exact", "--test-threads=1"])
        .env(HELPER, "1")
        .env(FOLDER, folder)
        .env_remove("RUST_BACKTRACE")
        .output()
    {
        Ok(out) => out,
        Err(err) => panic!("cannot run the helper: {err}"),
    }
}

fn marker(folder: &Path) -> PathBuf {
    folder.join("RESTORING")
}

#[test]
fn test_a_restore_that_panics_ends_the_process() {
    const NAME: &str = "restore::test_a_restore_that_panics_ends_the_process";
    if std::env::var_os(HELPER).is_some() {
        run_helper();
        return;
    }

    let _serial = crate::serial();
    let dir = TempDir::new();
    let out = helper(NAME, dir.path());
    let stderr = String::from_utf8_lossy(&out.stderr);

    assert_eq!(out.status.code(), Some(2), "{:?}: {stderr}", out.status);
    assert!(
        stderr.contains(&format!("fatal error: {STOP}\n")),
        "{stderr}"
    );
    assert!(
        marker(dir.path()).exists(),
        "the interrupted restore left no marker"
    );

    let _ = storage::close();
    configure(dir.path());
    assert!(
        backup::restore_was_interrupted(),
        "the next start does not see the interrupted restore"
    );
}

const REFUSAL: &str = "a restore was interrupted, run `elysiandb restore` again before starting";
const RUN_LIMIT: std::time::Duration = std::time::Duration::from_secs(20);

pub(crate) fn free_port() -> u16 {
    match std::net::TcpListener::bind("127.0.0.1:0").and_then(|ln| ln.local_addr()) {
        Ok(addr) => addr.port(),
        Err(err) => panic!("no free port: {err}"),
    }
}

pub(crate) fn write_config(dir: &Path, folder: &Path, port: u16) -> PathBuf {
    let config = format!(
        "store:
  folder: {}
  shards: 4
server:
  http: {{ enabled: true, host: 127.0.0.1, port: {port} }}
  tcp: {{ enabled: false, host: 127.0.0.1, port: 1 }}
security:
  authentication: {{ enabled: true, mode: user }}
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

pub(crate) fn run_binary(config: &Path, args: &[&str]) -> (Option<i32>, String) {
    run_binary_with(config, args, "restore-test-password", "")
}

pub(crate) fn run_binary_with(
    config: &Path,
    args: &[&str],
    password: &str,
    input: &str,
) -> (Option<i32>, String) {
    let spawned = std::process::Command::new(env!("CARGO_BIN_EXE_elysiandb"))
        .arg("--config")
        .arg(config)
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .env("ELYSIANDB_ADMIN_PASSWORD", password)
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(err) => panic!("cannot run the binary: {err}"),
    };

    if let Some(mut stdin) = child.stdin.take() {
        let _ = std::io::Write::write_all(&mut stdin, input.as_bytes());
    }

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

    let deadline = std::time::Instant::now() + RUN_LIMIT;
    let code = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code(),
            Ok(None) if std::time::Instant::now() < deadline => {
                thread::sleep(std::time::Duration::from_millis(10));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };

    let mut text = String::new();
    for r in readers {
        if let Ok(b) = r.join() {
            text.push_str(&String::from_utf8_lossy(&b));
        }
    }
    (code, text)
}

fn names(folder: &Path) -> Vec<String> {
    let mut names: Vec<String> = match std::fs::read_dir(folder) {
        Ok(entries) => entries
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect(),
        Err(err) => panic!("cannot list {}: {err}", folder.display()),
    };
    names.sort();
    names
}

fn interrupted(dir: &Path) -> PathBuf {
    let folder = dir.join("data");
    if let Err(err) = std::fs::create_dir_all(&folder) {
        panic!("cannot create the data folder: {err}");
    }
    if let Err(err) = std::fs::write(marker(&folder), "2026-11-29T12:00:00Z\n") {
        panic!("cannot write the marker: {err}");
    }
    folder
}

#[test]
fn test_every_command_that_opens_the_storage_refuses_after_an_interrupted_restore() {
    let dir = TempDir::new();
    let folder = interrupted(dir.path());
    let config = write_config(dir.path(), &folder, free_port());
    let output = dir.path().join("out");
    let legacy = dir.path().join("legacy");
    let output = output.to_string_lossy().into_owned();
    let legacy = legacy.to_string_lossy().into_owned();

    let commands: Vec<Vec<&str>> = vec![
        vec![],
        vec!["server"],
        vec!["backup", "--output", &output],
        vec!["export-legacy", "--output", &legacy],
        vec!["reset", "--force"],
        vec!["create-user"],
        vec!["delete-user"],
        vec!["change-password"],
    ];
    for args in &commands {
        let (code, text) = run_binary(&config, args);
        assert_eq!(code, Some(1), "{args:?} did not refuse: {text}");
        assert!(
            text.contains(REFUSAL) && text.contains("component=boot") && text.contains("ERROR"),
            "{args:?} gave another answer: {text}"
        );
        assert_eq!(
            names(&folder),
            vec!["RESTORING".to_string()],
            "{args:?} touched the data folder"
        );
    }

    let (code, text) = run_binary(&config, &["help"]);
    assert_eq!(code, Some(0), "help failed: {text}");
    assert!(text.contains("restore"), "help listed nothing: {text}");
    assert!(!text.contains(REFUSAL), "help refused: {text}");
    assert_eq!(names(&folder), vec!["RESTORING".to_string()]);

    let (code, text) = run_binary(&config, &["backup", "--url", "http://127.0.0.1:1"]);
    assert!(code.is_some(), "the remote backup did not end: {text}");
    assert!(
        !text.contains(REFUSAL),
        "the remote backup was refused: {text}"
    );
    assert_eq!(names(&folder), vec!["RESTORING".to_string()]);
}

fn health(port: u16) -> bool {
    use std::io::Write;

    let Ok(mut conn) = std::net::TcpStream::connect(("127.0.0.1", port)) else {
        return false;
    };
    let _ = conn.set_read_timeout(Some(std::time::Duration::from_secs(5)));
    if conn
        .write_all(b"GET /health HTTP/1.1\r\nHost: h\r\nConnection: close\r\n\r\n")
        .is_err()
    {
        return false;
    }
    let mut reply = Vec::new();
    let _ = conn.read_to_end(&mut reply);
    reply.starts_with(b"HTTP/1.1 200")
}

#[test]
fn test_the_server_starts_again_once_the_restore_is_complete() {
    let dir = TempDir::new();
    let source = dir.path().join("source");
    if let Err(err) = std::fs::create_dir_all(&source) {
        panic!("cannot create the source folder: {err}");
    }
    let source_config = write_config(&source, &source.join("data"), free_port());
    let archives = dir.path().join("archives");
    if let Err(err) = std::fs::create_dir_all(&archives) {
        panic!("cannot create the archive folder: {err}");
    }
    let archives_text = archives.to_string_lossy().into_owned();
    let (code, text) = run_binary(&source_config, &["backup", "--output", &archives_text]);
    assert_eq!(code, Some(0), "the backup failed: {text}");
    let archive = match names(&archives).into_iter().next() {
        Some(name) => archives.join(name),
        None => panic!("the backup wrote no archive"),
    };

    let folder = interrupted(dir.path());
    let port = free_port();
    let config = write_config(dir.path(), &folder, port);
    let archive_text = archive.to_string_lossy().into_owned();
    let (code, text) = run_binary(&config, &["restore", &archive_text, "--force"]);
    assert_eq!(code, Some(0), "the restore failed: {text}");
    assert!(!marker(&folder).exists(), "the restore left its marker");

    let mut child = match std::process::Command::new(env!("CARGO_BIN_EXE_elysiandb"))
        .arg("--config")
        .arg(&config)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .env("ELYSIANDB_ADMIN_PASSWORD", "restore-test-password")
        .spawn()
    {
        Ok(child) => child,
        Err(err) => panic!("cannot start the server: {err}"),
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut up = false;
    while std::time::Instant::now() < deadline {
        if health(port) {
            up = true;
            break;
        }
        if let Ok(Some(status)) = child.try_wait() {
            panic!("the server stopped: {status}");
        }
        thread::sleep(std::time::Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
    assert!(up, "the server did not answer after the restore");
}

#[derive(Clone)]
struct CheckpointFs {
    inner: Arc<dyn elysiandb::durable::Fs>,
    failing: Arc<AtomicBool>,
}

impl elysiandb::durable::Fs for CheckpointFs {
    fn open_file(
        &self,
        path: &Path,
        flags: elysiandb::durable::OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn elysiandb::durable::File>, elysiandb::durable::FsError> {
        let checkpoint = path
            .file_name()
            .map(|n| n.to_string_lossy())
            .is_some_and(|n| n.starts_with("kv-") && n.contains(".ckpt"));
        if checkpoint && self.failing.load(Ordering::SeqCst) {
            return Err(elysiandb::durable::FsError::bare(std::io::Error::other(
                "write refused",
            )));
        }
        self.inner.open_file(path, flags, mode)
    }

    fn remove(&self, path: &Path) -> Result<(), elysiandb::durable::FsError> {
        self.inner.remove(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<(), elysiandb::durable::FsError> {
        self.inner.rename(from, to)
    }

    fn read_dir(
        &self,
        path: &Path,
    ) -> Result<Vec<elysiandb::durable::DirEntry>, elysiandb::durable::FsError> {
        self.inner.read_dir(path)
    }

    fn mkdir_all(&self, path: &Path, mode: u32) -> Result<(), elysiandb::durable::FsError> {
        self.inner.mkdir_all(path, mode)
    }

    fn sync_dir(&self, path: &Path) -> Result<(), elysiandb::durable::FsError> {
        self.inner.sync_dir(path)
    }
}

struct KeptHooks(Option<storage::Hooks>);

impl Drop for KeptHooks {
    fn drop(&mut self) {
        let _ = storage::close();
        if let Some(h) = self.0.take() {
            storage::set_hooks(h);
        }
    }
}

#[test]
fn test_a_restore_whose_final_write_fails_keeps_the_marker() {
    let _s = crate::hook::setup_with(|cfg| cfg.api.hooks.enabled = false);
    let fs = CheckpointFs {
        inner: Arc::new(elysiandb::durable::OsFs),
        failing: Arc::new(AtomicBool::new(false)),
    };
    let before = storage::hooks();
    let mut hooks = before.clone();
    hooks.fs = Some(Arc::new(fs.clone()));
    let _kept = KeptHooks(Some(before));
    let _ = storage::close();
    storage::set_hooks(hooks);
    storage::load_db();
    storage::load_json_db();
    if let Err(err) = security::init_admin_user_if_not_exists() {
        panic!("cannot create the default admin: {err}");
    }

    let mut d = Map::from([
        ("id".to_string(), Value::String("d1".to_string())),
        ("body".to_string(), Value::String("kept".to_string())),
    ]);
    assert!(api::write_entity(b"items", &mut d).is_empty());
    let mut data = Vec::new();
    if let Err(err) = backup::create(&mut data, elysiandb::gocompat::time::Time::now()) {
        panic!("cannot create the archive: {err}");
    }

    fs.failing.store(true, Ordering::SeqCst);
    let mut req = elysiandb::httpd::Request::new();
    req.set_request_uri("/api/restore");
    req.header.set_method("POST");
    req.header.set_content_type("application/gzip");
    req.set_body(&data);
    let mut ctx = elysiandb::httpd::RequestCtx::new();
    ctx.init(&req, None);
    elysiandb::transport::http::api::restore_controller(&mut ctx);
    fs.failing.store(false, Ordering::SeqCst);

    let body = String::from_utf8_lossy(ctx.response.body_bytes()).into_owned();
    assert_eq!(ctx.response.status_code(), 500, "{body}");
    let folder = match globals::config() {
        Some(cfg) => PathBuf::from(&cfg.store.folder),
        None => panic!("the configuration is not set"),
    };
    assert!(
        marker(&folder).exists(),
        "the failed restore left no marker"
    );

    let _ = storage::close();
    let dir = TempDir::new();
    let config = write_config(dir.path(), &folder, free_port());
    let (code, text) = run_binary(&config, &[]);
    assert_eq!(code, Some(1), "the next start was not refused: {text}");
    assert!(text.contains(REFUSAL), "{text}");
}

#[derive(Clone)]
struct MarkerSyncFs {
    inner: Arc<dyn elysiandb::durable::Fs>,
    armed: Arc<AtomicBool>,
    renamed: Arc<elysiandb::sync::Mutex<Option<ThreadId>>>,
}

impl elysiandb::durable::Fs for MarkerSyncFs {
    fn open_file(
        &self,
        path: &Path,
        flags: elysiandb::durable::OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn elysiandb::durable::File>, elysiandb::durable::FsError> {
        self.inner.open_file(path, flags, mode)
    }

    fn remove(&self, path: &Path) -> Result<(), elysiandb::durable::FsError> {
        self.inner.remove(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<(), elysiandb::durable::FsError> {
        self.inner.rename(from, to)?;
        if to.file_name().is_some_and(|n| n == "RESTORING") && self.armed.load(Ordering::SeqCst) {
            *self.renamed.lock() = Some(thread::current().id());
        }
        Ok(())
    }

    fn read_dir(
        &self,
        path: &Path,
    ) -> Result<Vec<elysiandb::durable::DirEntry>, elysiandb::durable::FsError> {
        self.inner.read_dir(path)
    }

    fn mkdir_all(&self, path: &Path, mode: u32) -> Result<(), elysiandb::durable::FsError> {
        self.inner.mkdir_all(path, mode)
    }

    fn sync_dir(&self, path: &Path) -> Result<(), elysiandb::durable::FsError> {
        let mine = {
            let mut renamed = self.renamed.lock();
            let mine = *renamed == Some(thread::current().id());
            if mine {
                *renamed = None;
            }
            mine
        };
        if mine {
            self.armed.store(false, Ordering::SeqCst);
            return Err(elysiandb::durable::FsError::new(
                "sync",
                path,
                std::io::Error::from_raw_os_error(libc::EIO),
            ));
        }
        self.inner.sync_dir(path)
    }
}

fn restore_with_a_marker_sync_error(marked_before: bool) {
    let _s = crate::hook::setup_with(|cfg| cfg.api.hooks.enabled = false);
    let fs = MarkerSyncFs {
        inner: Arc::new(elysiandb::durable::OsFs),
        armed: Arc::new(AtomicBool::new(false)),
        renamed: Arc::new(elysiandb::sync::Mutex::new(None)),
    };
    let before = storage::hooks();
    let mut hooks = before.clone();
    hooks.fs = Some(Arc::new(fs.clone()));
    let _kept = KeptHooks(Some(before));
    let _ = storage::close();
    storage::set_hooks(hooks);
    storage::load_db();
    storage::load_json_db();
    if let Err(err) = security::init_admin_user_if_not_exists() {
        panic!("cannot create the default admin: {err}");
    }

    let mut d = Map::from([
        ("id".to_string(), Value::String("d1".to_string())),
        ("body".to_string(), Value::String("archived".to_string())),
    ]);
    assert!(api::write_entity(b"items", &mut d).is_empty());
    let mut data = Vec::new();
    if let Err(err) = backup::create(&mut data, elysiandb::gocompat::time::Time::now()) {
        panic!("cannot create the archive: {err}");
    }
    let mut d = Map::from([
        ("id".to_string(), Value::String("d1".to_string())),
        ("body".to_string(), Value::String("current".to_string())),
    ]);
    assert!(api::write_entity(b"items", &mut d).is_empty());

    let folder = match globals::config() {
        Some(cfg) => PathBuf::from(&cfg.store.folder),
        None => panic!("the configuration is not set"),
    };
    let key_path = folder.join(security::KEY_FILENAME);
    let key = std::fs::read(&key_path).unwrap_or_else(|err| panic!("{err}"));
    let stale = b"2020-01-01T00:00:00Z\n";
    if marked_before {
        std::fs::write(marker(&folder), stale).unwrap_or_else(|err| panic!("{err}"));
    }

    fs.armed.store(true, Ordering::SeqCst);
    let err = backup::restore(Cursor::new(data)).expect_err("the folder sync error was dropped");
    assert!(
        !fs.armed.load(Ordering::SeqCst),
        "the marker was not renamed"
    );
    assert!(err.to_string().contains("sync"), "{err}");

    if marked_before {
        assert!(
            marker(&folder).exists(),
            "the marker of an earlier interrupted restore was removed"
        );
    } else {
        assert!(
            !marker(&folder).exists(),
            "the failed restore left a marker"
        );
    }
    assert_eq!(
        std::fs::read(&key_path).unwrap_or_else(|err| panic!("{err}")),
        key,
        "the key changed"
    );
    let got = api::read_entity_by_id(b"items", b"d1").unwrap_or_else(|| panic!("d1 is gone"));
    assert_eq!(
        got.get("body").and_then(Value::as_str),
        Some("current"),
        "the data changed"
    );
    assert_eq!(backup::restore_was_interrupted(), marked_before);
}

#[test]
fn test_a_marker_sync_error_leaves_no_marker_and_touches_nothing() {
    restore_with_a_marker_sync_error(false);
}

#[test]
fn test_a_marker_sync_error_keeps_the_marker_of_an_earlier_interrupted_restore() {
    restore_with_a_marker_sync_error(true);
}

#[derive(Clone, Default)]
struct LogSyncState {
    syncs: Arc<std::sync::atomic::AtomicUsize>,
    slow: Arc<AtomicBool>,
    fail_after: Arc<elysiandb::sync::Mutex<Option<Vec<u8>>>>,
    failing: Arc<AtomicBool>,
    pause_ms: Arc<std::sync::atomic::AtomicU64>,
    since_sync: Arc<std::sync::atomic::AtomicUsize>,
    most_between_syncs: Arc<std::sync::atomic::AtomicUsize>,
}

#[derive(Clone)]
struct LogSyncFs {
    inner: Arc<dyn elysiandb::durable::Fs>,
    st: LogSyncState,
}

struct LogSyncFile {
    file: Arc<dyn elysiandb::durable::File>,
    log: bool,
    st: LogSyncState,
}

impl elysiandb::durable::File for LogSyncFile {
    fn read_at(&self, buf: &mut [u8], off: u64) -> (usize, Option<elysiandb::durable::FsError>) {
        self.file.read_at(buf, off)
    }

    fn write_at(&self, buf: &[u8], off: u64) -> (usize, Option<elysiandb::durable::FsError>) {
        if self.log {
            let hit = self
                .st
                .fail_after
                .lock()
                .as_ref()
                .is_some_and(|k| buf.windows(k.len()).any(|w| w == k.as_slice()));
            if hit {
                self.st.failing.store(true, Ordering::SeqCst);
            }
            if self.st.failing.load(Ordering::SeqCst) {
                return (
                    0,
                    Some(elysiandb::durable::FsError::bare(std::io::Error::other(
                        "injected log write failure",
                    ))),
                );
            }
            self.st.since_sync.fetch_add(buf.len(), Ordering::SeqCst);
        }
        self.file.write_at(buf, off)
    }

    fn sync(&self) -> Result<(), elysiandb::durable::FsError> {
        if self.log {
            self.st.syncs.fetch_add(1, Ordering::SeqCst);
            let since = self.st.since_sync.swap(0, Ordering::SeqCst);
            self.st
                .most_between_syncs
                .fetch_max(since, Ordering::SeqCst);
            if self.st.slow.load(Ordering::SeqCst) {
                thread::sleep(std::time::Duration::from_millis(2));
            }
            let pause = self.st.pause_ms.load(Ordering::SeqCst);
            if pause > 0 {
                thread::sleep(std::time::Duration::from_millis(pause));
            }
        }
        self.file.sync()
    }

    fn truncate(&self, size: u64) -> Result<(), elysiandb::durable::FsError> {
        self.file.truncate(size)
    }

    fn close(&self) -> Result<(), elysiandb::durable::FsError> {
        self.file.close()
    }

    fn size(&self) -> Result<u64, elysiandb::durable::FsError> {
        self.file.size()
    }
}

impl elysiandb::durable::Fs for LogSyncFs {
    fn open_file(
        &self,
        path: &Path,
        flags: elysiandb::durable::OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn elysiandb::durable::File>, elysiandb::durable::FsError> {
        let file = self.inner.open_file(path, flags, mode)?;
        Ok(Arc::new(LogSyncFile {
            file,
            log: path.extension().is_some_and(|x| x == "seg"),
            st: self.st.clone(),
        }))
    }

    fn remove(&self, path: &Path) -> Result<(), elysiandb::durable::FsError> {
        self.inner.remove(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<(), elysiandb::durable::FsError> {
        self.inner.rename(from, to)
    }

    fn read_dir(
        &self,
        path: &Path,
    ) -> Result<Vec<elysiandb::durable::DirEntry>, elysiandb::durable::FsError> {
        self.inner.read_dir(path)
    }

    fn mkdir_all(&self, path: &Path, mode: u32) -> Result<(), elysiandb::durable::FsError> {
        self.inner.mkdir_all(path, mode)
    }

    fn sync_dir(&self, path: &Path) -> Result<(), elysiandb::durable::FsError> {
        self.inner.sync_dir(path)
    }
}

const RESTORED_KEYS: usize = 3000;

fn open_with_durability(folder: &Path, durability: &str) {
    let _ = storage::close();
    let mut cfg = Config::default();
    cfg.store.folder = folder.to_string_lossy().into_owned();
    cfg.store.shards = 4;
    cfg.store.durability = durability.to_string();
    cfg.api.hooks.enabled = false;
    globals::set_config(Some(Arc::new(cfg)));
    storage::load_db();
    storage::load_json_db();
}

fn key_archive(
    folder: &Path,
    fs: &LogSyncFs,
    keys: usize,
    value_len: usize,
) -> (Vec<u8>, KeptHooks) {
    let before = storage::hooks();
    let mut hooks = before.clone();
    hooks.fs = Some(Arc::new(fs.clone()));
    let kept = KeptHooks(Some(before));
    let _ = storage::close();
    storage::set_hooks(hooks);
    open_with_durability(folder, "write");
    if let Err(err) = security::init_admin_user_if_not_exists() {
        panic!("cannot create the default admin: {err}");
    }

    let mut d = Map::from([
        ("id".to_string(), Value::String("d1".to_string())),
        ("body".to_string(), Value::String("kept".to_string())),
    ]);
    assert!(api::write_entity(b"items", &mut d).is_empty());
    for i in 0..keys {
        let value = if value_len == 0 {
            noise(i).into_bytes()
        } else {
            vec![b'v'; value_len]
        };
        if let Err(err) = storage::put_key_value(format!("rk{i:05}").as_bytes(), &value) {
            panic!("cannot write a key: {err}");
        }
    }
    let mut data = Vec::new();
    if let Err(err) = backup::create(&mut data, elysiandb::gocompat::time::Time::now()) {
        panic!("cannot create the archive: {err}");
    }

    open_with_durability(folder, "fsync");
    (data, kept)
}

#[test]
fn test_a_synced_restore_waits_for_the_log_once_per_batch_of_keys() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let fs = LogSyncFs {
        inner: Arc::new(elysiandb::durable::OsFs),
        st: LogSyncState::default(),
    };
    let (data, _kept) = key_archive(dir.path(), &fs, RESTORED_KEYS, 0);

    fs.st.syncs.store(0, Ordering::SeqCst);
    fs.st.slow.store(true, Ordering::SeqCst);
    let report = backup::restore(Cursor::new(data)).unwrap_or_else(|err| panic!("{err}"));
    fs.st.slow.store(false, Ordering::SeqCst);
    let syncs = fs.st.syncs.load(Ordering::SeqCst);

    assert_eq!(report.kv_keys, RESTORED_KEYS as i64);
    assert!(syncs > 0, "the restore never synced the log");
    assert!(
        syncs <= RESTORED_KEYS / 10,
        "{syncs} log syncs for {RESTORED_KEYS} keys"
    );
    assert!(!marker(dir.path()).exists());
    for i in [0, RESTORED_KEYS / 2, RESTORED_KEYS - 1] {
        assert_eq!(
            storage::get_by_key(format!("rk{i:05}").as_bytes()).unwrap_or_default(),
            noise(i).into_bytes()
        );
    }
}

#[test]
fn test_a_log_failure_while_keys_are_restored_is_an_incomplete_restore() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let fs = LogSyncFs {
        inner: Arc::new(elysiandb::durable::OsFs),
        st: LogSyncState::default(),
    };
    let (data, _kept) = key_archive(dir.path(), &fs, RESTORED_KEYS, 0);

    *fs.st.fail_after.lock() = Some(b"rk01500".to_vec());
    let err = backup::restore(Cursor::new(data)).expect_err("the log failure was dropped");
    fs.st.failing.store(false, Ordering::SeqCst);
    *fs.st.fail_after.lock() = None;

    assert!(
        err.downcast_ref::<backup::IncompleteRestoreError>()
            .is_some(),
        "the log failure is not an incomplete restore: {err}"
    );
    assert!(
        marker(dir.path()).exists(),
        "the failed restore left no marker"
    );
    assert!(backup::restore_was_interrupted());
}

#[test]
fn test_a_log_failure_after_the_last_batch_of_keys_is_an_incomplete_restore() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let fs = LogSyncFs {
        inner: Arc::new(elysiandb::durable::OsFs),
        st: LogSyncState::default(),
    };
    let (data, _kept) = key_archive(dir.path(), &fs, 2500, 0);

    *fs.st.fail_after.lock() = Some(b"rk02499".to_vec());
    let err = backup::restore(Cursor::new(data)).expect_err("the log failure was dropped");
    fs.st.failing.store(false, Ordering::SeqCst);
    *fs.st.fail_after.lock() = None;

    let Some(incomplete) = err.downcast_ref::<backup::IncompleteRestoreError>() else {
        panic!("the log failure is not an incomplete restore: {err}");
    };
    assert!(
        elysiandb::ariane::is_error(incomplete.err.as_ref(), elysiandb::ariane::ERR_WRITE_FAILED),
        "the log failure was not reported by the restore of the keys: {err}"
    );
    assert!(
        marker(dir.path()).exists(),
        "the failed restore left no marker"
    );
    assert!(backup::restore_was_interrupted());
}

#[test]
fn test_a_synced_restore_of_large_keys_waits_for_the_log_every_8_mb() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let fs = LogSyncFs {
        inner: Arc::new(elysiandb::durable::OsFs),
        st: LogSyncState::default(),
    };
    let (data, _kept) = key_archive(dir.path(), &fs, 40, 1 << 20);

    fs.st.syncs.store(0, Ordering::SeqCst);
    fs.st.most_between_syncs.store(0, Ordering::SeqCst);
    fs.st.pause_ms.store(200, Ordering::SeqCst);
    let report = backup::restore(Cursor::new(data)).unwrap_or_else(|err| panic!("{err}"));
    fs.st.pause_ms.store(0, Ordering::SeqCst);
    let most = fs.st.most_between_syncs.load(Ordering::SeqCst);
    let syncs = fs.st.syncs.load(Ordering::SeqCst);

    assert_eq!(report.kv_keys, 40);
    assert!(
        most <= 10 << 20,
        "{most} bytes of keys were written between two log syncs"
    );
    assert!(syncs >= 5, "{syncs} log syncs for 40 MB of keys");
    assert_eq!(
        storage::get_by_key(b"rk00039").unwrap_or_default().len(),
        1 << 20
    );
}

const NEW_PASSWORD: &str = "a-new-long-password";
const MISSING_ADMIN: &str = "the admin account is missing from this archive. Set ELYSIANDB_ADMIN_PASSWORD to a new password of at least 8 characters, then restore it again. The data was not changed.";

fn open_with_accounts(folder: &Path) {
    let _ = storage::close();
    let mut cfg = Config::default();
    cfg.store.folder = folder.to_string_lossy().into_owned();
    cfg.store.shards = 4;
    cfg.store.durability = "write".to_string();
    cfg.security.authentication.enabled = true;
    cfg.security.authentication.mode = "user".to_string();
    globals::set_config(Some(Arc::new(cfg)));
    storage::load_db();
    storage::load_json_db();
}

fn add_account_item(id: &str) {
    let mut d = Map::from([("id".to_string(), Value::String(id.to_string()))]);
    assert!(api::write_entity(b"items", &mut d).is_empty());
}

fn account_item_exists(id: &str) -> bool {
    api::read_entity_by_id(b"items", id.as_bytes()).is_some()
}

fn accounts_and_items(folder: &Path) {
    open_with_accounts(folder);
    security::init_admin_user_if_not_exists()
        .unwrap_or_else(|err| panic!("cannot create the default admin: {err}"));
    security::create_basic_user(&security::BasicUser {
        username: b"bob".to_vec(),
        password: b"bob-password".to_vec(),
        role: security::Role::user(),
    })
    .unwrap_or_else(|err| panic!("cannot create a user: {err}"));
    add_account_item("d1");
    acl::init_acl().unwrap_or_else(|err| panic!("cannot create the ACLs: {err}"));
}

fn damage_document(entity: &str, id: &str) {
    let e = storage::engine().expect("the storage engine is not open");
    e.update(|tx| tx.put_bytes(entity.as_bytes(), id.as_bytes(), b"{broken".to_vec(), None))
        .unwrap_or_else(|err| panic!("the write failed: {err}"));
}

fn incomplete_archive(dir: &Path) -> PathBuf {
    backup::write_file_skipping_unreadable(dir, elysiandb::gocompat::time::Time::now())
        .unwrap_or_else(|err| panic!("the backup failed: {err}"))
        .0
}

fn permissions(user: &str) -> Option<acl::Permissions> {
    acl::get_acl_entity_for_username(b"items", user.as_bytes())
        .unwrap()
        .map(|a| a.permissions)
}

#[test]
fn test_a_missing_acl_gives_no_access_after_an_incomplete_restore() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let data = dir.path().join("data");
    accounts_and_items(&data);
    damage_document(acl::ACL_ENTITY, "bob::items");
    let path = incomplete_archive(dir.path());
    let file = path.to_string_lossy().into_owned();

    let report = cmd::run_restore(&[file.as_str()], &mut &b"incomplete\n"[..])
        .unwrap_or_else(|err| panic!("{err}"));

    assert_eq!(
        report.no_access,
        vec![("bob".to_string(), "items".to_string())]
    );
    assert_eq!(permissions("bob"), Some(acl::new_permissions()));
    assert_eq!(permissions("admin"), Some([true; 8]));
    open_with_accounts(&data);
    acl::init_acl().unwrap_or_else(|err| panic!("cannot create the ACLs: {err}"));
    assert_eq!(permissions("bob"), Some(acl::new_permissions()));
    assert!(!marker(&data).exists());
}

#[test]
fn test_an_acl_refused_by_the_disk_keeps_the_marker() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let data = dir.path().join("data");
    let fs = LogSyncFs {
        inner: Arc::new(elysiandb::durable::OsFs),
        st: LogSyncState::default(),
    };
    let before = storage::hooks();
    let mut hooks = before.clone();
    hooks.fs = Some(Arc::new(fs.clone()));
    let _kept = KeptHooks(Some(before));
    let _ = storage::close();
    storage::set_hooks(hooks);
    accounts_and_items(&data);
    damage_document(acl::ACL_ENTITY, "bob::items");
    let archive = std::fs::read(incomplete_archive(dir.path()))
        .unwrap_or_else(|err| panic!("cannot read the archive: {err}"));
    let manifest = backup::verify_restore(archive.as_slice())
        .unwrap_or_else(|err| panic!("the archive is refused: {err}"));
    *fs.st.fail_after.lock() = Some(b"bob::items".to_vec());

    assert!(backup::apply(Cursor::new(archive), &manifest).is_err());

    assert!(fs.st.failing.load(Ordering::SeqCst), "no write was refused");
    assert!(marker(&data).exists());
}

#[test]
fn test_an_incomplete_restore_without_the_admin_account_needs_a_password() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let data = dir.path().join("data");
    accounts_and_items(&data);
    damage_document(security::USER_ENTITY, security::DEFAULT_ADMIN_USERNAME);
    storage::close().unwrap_or_else(|err| panic!("cannot close: {err}"));
    let config = write_config(dir.path(), &data, free_port());
    let out = dir.path().to_string_lossy().into_owned();

    let (code, text) = run_binary(&config, &["backup", "--output", &out, "--skip-unreadable"]);
    assert_eq!(code, Some(3), "{text}");
    assert!(text.contains("documents cannot be read"), "{text}");
    assert!(text.contains(security::USER_ENTITY), "{text}");
    let path = std::fs::read_dir(dir.path())
        .unwrap_or_else(|err| panic!("cannot read the folder: {err}"))
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| p.to_string_lossy().ends_with("-incomplete.tar.gz"))
        .expect("no archive was written");
    let file = path.to_string_lossy().into_owned();
    open_with_accounts(&data);
    add_account_item("later");
    storage::close().unwrap_or_else(|err| panic!("cannot close: {err}"));

    for password in ["", "short12"] {
        let (code, text) = run_binary_with(&config, &["restore", &file], password, "incomplete\n");
        assert_eq!(code, Some(1), "{text}");
        assert!(text.contains(MISSING_ADMIN), "{text}");
        assert!(!text.contains("short12"), "{text}");
    }
    open_with_accounts(&data);
    assert!(account_item_exists("later"));
    storage::close().unwrap_or_else(|err| panic!("cannot close: {err}"));

    let (code, text) = run_binary_with(&config, &["restore", &file], NEW_PASSWORD, "incomplete\n");

    assert_eq!(code, Some(0), "{text}");
    assert!(
        text.contains("The admin account is missing: it will be created"),
        "{text}"
    );
    assert!(!text.contains(NEW_PASSWORD), "{text}");
    open_with_accounts(&data);
    assert!(security::basic_user_exists(b"admin"));
    assert!(!account_item_exists("later"));
    assert!(account_item_exists("d1"));
}

#[test]
fn test_a_damaged_admin_in_the_folder_does_not_block_a_restore() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let data = dir.path().join("data");
    accounts_and_items(&data);
    let (path, _) = backup::write_file(dir.path(), elysiandb::gocompat::time::Time::now())
        .unwrap_or_else(|err| panic!("the backup failed: {err}"));
    damage_document(security::USER_ENTITY, security::DEFAULT_ADMIN_USERNAME);
    storage::close().unwrap_or_else(|err| panic!("cannot close: {err}"));
    let config = write_config(dir.path(), &data, free_port());
    let file = path.to_string_lossy().into_owned();

    let (code, text) = run_binary_with(&config, &["restore", &file], "", "yes\n");

    assert_eq!(code, Some(0), "{text}");
    open_with_accounts(&data);
    assert!(security::basic_user_exists(b"admin"));
    assert!(account_item_exists("d1"));
}

const MISSING_ADMIN_HTTP: &str = "the admin account is missing from this archive. Set ELYSIANDB_ADMIN_PASSWORD to a new password of at least 8 characters, restart the server, then restore it again. The data was not changed.";

fn archive_without_accounts(dir: &Path) -> PathBuf {
    let _ = storage::close();
    let mut cfg = Config::default();
    cfg.store.folder = dir.join("source").to_string_lossy().into_owned();
    cfg.store.shards = 4;
    globals::set_config(Some(Arc::new(cfg)));
    storage::load_db();
    storage::load_json_db();
    security::write_key("0123456789abcdef".repeat(64).as_bytes()).expect("users key");
    add_account_item("d1");
    backup::write_file(dir, elysiandb::gocompat::time::Time::now())
        .unwrap_or_else(|err| panic!("the backup failed: {err}"))
        .0
}

fn restore_over_http(archive: &Path) -> (u16, String) {
    let data = std::fs::read(archive).unwrap_or_else(|err| panic!("cannot read: {err}"));
    let mut req = elysiandb::httpd::Request::new();
    req.set_request_uri("/api/restore");
    req.header.set_method("POST");
    req.header.set_content_type("application/gzip");
    req.set_body(&data);
    let mut ctx = elysiandb::httpd::RequestCtx::new();
    ctx.init(&req, None);
    elysiandb::transport::http::api::restore_controller(&mut ctx);
    let body = String::from_utf8_lossy(ctx.response.body_bytes()).into_owned();
    (ctx.response.status_code(), body)
}

#[test]
fn test_a_command_refuses_an_archive_without_the_admin_account() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let archive = archive_without_accounts(dir.path());
    let data = dir.path().join("data");
    open_with_accounts(&data);
    add_account_item("later");
    storage::close().unwrap_or_else(|err| panic!("cannot close: {err}"));
    let config = write_config(dir.path(), &data, free_port());
    let file = archive.to_string_lossy().into_owned();

    let (code, text) = run_binary_with(&config, &["restore", &file], "", "yes\n");

    assert_eq!(code, Some(1), "{text}");
    assert!(text.contains(MISSING_ADMIN), "{text}");
    open_with_accounts(&data);
    assert!(account_item_exists("later"));
    assert!(!account_item_exists("d1"));
    storage::close().unwrap_or_else(|err| panic!("cannot close: {err}"));

    let (code, text) = run_binary_with(&config, &["restore", &file], NEW_PASSWORD, "yes\n");

    assert_eq!(code, Some(0), "{text}");
    assert!(!text.contains(NEW_PASSWORD), "{text}");
    open_with_accounts(&data);
    assert!(security::authenticate_user(b"admin", NEW_PASSWORD.as_bytes()).is_some());
    assert!(security::authenticate_user(b"admin", b"admin").is_none());
    assert!(account_item_exists("d1"));
    let _ = storage::close();
}

#[test]
fn test_an_archive_of_a_null_admin_account_needs_a_password() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let source = dir.path().join("source");
    accounts_and_items(&source);
    let e = storage::engine().expect("the storage engine is not open");
    e.update(|tx| {
        tx.put_bytes(
            security::USER_ENTITY.as_bytes(),
            security::DEFAULT_ADMIN_USERNAME.as_bytes(),
            b"null".to_vec(),
            None,
        )
    })
    .unwrap_or_else(|err| panic!("the write failed: {err}"));
    drop(e);
    let (archive, _) = backup::write_file(dir.path(), elysiandb::gocompat::time::Time::now())
        .unwrap_or_else(|err| panic!("the backup failed: {err}"));
    storage::close().unwrap_or_else(|err| panic!("cannot close: {err}"));
    let config = write_config(dir.path(), &dir.path().join("data"), free_port());
    let file = archive.to_string_lossy().into_owned();

    let (code, text) = run_binary_with(&config, &["restore", &file], "", "yes\n");

    assert_eq!(code, Some(1), "{text}");
    assert!(text.contains(MISSING_ADMIN), "{text}");
}

fn stored_accounts() -> Vec<(Vec<u8>, Vec<u8>)> {
    let e = storage::engine().expect("the storage engine is not open");
    let mut out = Vec::new();
    e.snapshot(security::USER_ENTITY.as_bytes())
        .scan_values(|d, raw| {
            let raw = raw.unwrap_or_else(|err| panic!("cannot read an account: {err}"));
            out.push((d.id().into_owned(), raw.to_vec()));
            true
        });
    out
}

#[test]
fn test_a_refused_archive_leaves_the_accounts_and_the_key_as_they_were() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let archive = archive_without_accounts(dir.path());
    let file = archive.to_string_lossy().into_owned();

    for name in ["absent", "unreadable"] {
        let data = dir.path().join(name);
        accounts_and_items(&data);
        if name == "absent" {
            api::delete_entity_by_id(
                security::USER_ENTITY.as_bytes(),
                security::DEFAULT_ADMIN_USERNAME.as_bytes(),
            );
        } else {
            damage_document(security::USER_ENTITY, security::DEFAULT_ADMIN_USERNAME);
        }
        let accounts = stored_accounts();
        let key = std::fs::read(data.join(security::KEY_FILENAME))
            .unwrap_or_else(|err| panic!("cannot read the key: {err}"));
        storage::close().unwrap_or_else(|err| panic!("cannot close: {err}"));
        let config = write_config(dir.path(), &data, free_port());

        let (code, text) = run_binary_with(&config, &["restore", &file], "", "yes\n");

        assert_eq!(code, Some(1), "{name}: {text}");
        assert!(text.contains(MISSING_ADMIN), "{name}: {text}");
        assert!(!marker(&data).exists(), "{name}");
        open_with_accounts(&data);
        assert_eq!(stored_accounts(), accounts, "{name}");
        assert!(account_item_exists("d1"), "{name}");
        assert_eq!(
            std::fs::read(data.join(security::KEY_FILENAME)).ok(),
            Some(key),
            "{name}"
        );
        let _ = storage::close();
    }
}

#[test]
fn test_the_api_refuses_an_archive_without_the_admin_account() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let archive = archive_without_accounts(dir.path());
    let data = dir.path().join("data");
    open_with_accounts(&data);
    add_account_item("later");

    let (status, body) = restore_over_http(&archive);

    assert_eq!(status, 400, "{body}");
    assert!(body.contains(MISSING_ADMIN_HTTP), "{body}");
    assert!(account_item_exists("later"));
    assert!(!marker(&data).exists());
    let _ = storage::close();
}

#[test]
fn test_without_passwords_an_archive_without_the_admin_account_creates_none() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let archive = archive_without_accounts(dir.path());
    let _ = storage::close();
    let mut cfg = Config::default();
    cfg.store.folder = dir.path().join("data").to_string_lossy().into_owned();
    cfg.store.shards = 4;
    globals::set_config(Some(Arc::new(cfg)));
    storage::load_db();
    storage::load_json_db();

    let (status, body) = restore_over_http(&archive);

    assert_eq!(status, 200, "{body}");
    assert!(account_item_exists("d1"));
    assert!(!security::basic_user_exists(b"admin"));
    let _ = storage::close();
}

const UNFINISHED: &str = "the restore did not finish, run it again: ";

fn block_the_key(folder: &Path) {
    let key_path = folder.join(security::KEY_FILENAME);
    std::fs::remove_file(&key_path).unwrap_or_else(|err| panic!("{err}"));
    std::fs::create_dir_all(key_path.join("blocked")).unwrap_or_else(|err| panic!("{err}"));
}

fn unblock_the_key(folder: &Path) {
    let key_path = folder.join(security::KEY_FILENAME);
    std::fs::remove_dir_all(&key_path).unwrap_or_else(|err| panic!("{err}"));
}

fn write_item(id: &str) {
    let mut d = Map::from([("id".to_string(), Value::String(id.to_string()))]);
    assert!(api::write_entity(b"items", &mut d).is_empty());
}

fn has_item(id: &str) -> bool {
    elysiandb::engine::read_entity_by_id(b"items", id.as_bytes()).is_some()
}

fn archive_then_change() -> (Vec<u8>, PathBuf, Vec<u8>) {
    if let Err(err) = security::init_admin_user_if_not_exists() {
        panic!("cannot create the default admin: {err}");
    }
    write_item("archived");
    let mut data = Vec::new();
    if let Err(err) = backup::create(&mut data, elysiandb::gocompat::time::Time::now()) {
        panic!("cannot create the archive: {err}");
    }
    write_item("later");

    let folder = match globals::config() {
        Some(cfg) => PathBuf::from(&cfg.store.folder),
        None => panic!("the configuration is not set"),
    };
    let key =
        std::fs::read(folder.join(security::KEY_FILENAME)).unwrap_or_else(|err| panic!("{err}"));
    (data, folder, key)
}

#[test]
fn test_a_restore_runs_again_after_a_key_write_failure() {
    let _s = crate::hook::setup_with(|cfg| cfg.api.hooks.enabled = false);
    let (data, folder, key) = archive_then_change();

    block_the_key(&folder);
    let err = backup::restore(Cursor::new(data.clone())).expect_err("the failure was dropped");
    assert!(
        err.downcast_ref::<backup::UnfinishedRestoreError>()
            .is_some(),
        "another error: {err}"
    );
    assert!(err.to_string().starts_with(UNFINISHED), "{err}");
    assert!(
        marker(&folder).exists(),
        "the failed restore left no marker"
    );
    assert!(has_item("later"), "the data was changed");

    unblock_the_key(&folder);
    backup::restore(Cursor::new(data)).unwrap_or_else(|err| panic!("{err}"));
    assert!(!marker(&folder).exists(), "the marker is still there");
    assert!(has_item("archived"));
    assert!(!has_item("later"), "the data was not replaced");
    assert_eq!(
        std::fs::read(folder.join(security::KEY_FILENAME)).ok(),
        Some(key)
    );
}

#[test]
fn test_the_restore_command_runs_again_after_a_key_write_failure() {
    let _s = crate::hook::setup_with(|cfg| cfg.api.hooks.enabled = false);
    let (data, folder, key) = archive_then_change();

    block_the_key(&folder);
    let err = backup::restore(Cursor::new(data.clone())).expect_err("the failure was dropped");
    assert!(err.to_string().starts_with(UNFINISHED), "{err}");
    let _ = storage::close();

    let dir = TempDir::new();
    let config = write_config(dir.path(), &folder, free_port());
    let archive = dir.path().join("archive.tar.gz");
    std::fs::write(&archive, &data).unwrap_or_else(|err| panic!("{err}"));
    let archive = archive.to_string_lossy().into_owned();
    let command = ["restore", archive.as_str(), "--force"];

    let (code, text) = run_binary(&config, &command);
    assert_eq!(code, Some(1), "{text}");
    assert!(text.contains(UNFINISHED), "{text}");
    assert!(marker(&folder).exists());

    unblock_the_key(&folder);
    std::fs::write(folder.join(security::KEY_FILENAME), "another-key")
        .unwrap_or_else(|err| panic!("{err}"));
    let (code, text) = run_binary(&config, &command);
    assert_eq!(code, Some(0), "{text}");
    assert!(text.contains("Restore completed."), "{text}");
    assert!(text.contains("items: 1 documents"), "{text}");
    assert!(!marker(&folder).exists(), "the marker is still there");
    assert_eq!(
        std::fs::read(folder.join(security::KEY_FILENAME)).ok(),
        Some(key)
    );

    let output = dir.path().join("out");
    std::fs::create_dir(&output).unwrap_or_else(|err| panic!("{err}"));
    let output = output.to_string_lossy().into_owned();
    let (code, text) = run_binary(&config, &["backup", "--output", &output]);
    assert_eq!(code, Some(0), "{text}");
}

fn with_half_zeroed_key(archive: &[u8]) -> Vec<u8> {
    let gz = elysiandb::archive::gzip::new_reader(archive).expect("a gzip archive");
    let mut reader = elysiandb::archive::tar::Reader::new(gz);
    let mut entries = Vec::new();
    while let Some(header) = reader.next().expect("a tar archive") {
        let mut data = Vec::new();
        reader.read_to_end(&mut data).expect("an entry");
        entries.push((header.name, data));
    }

    let mut manifest = Map::new();
    elysiandb::gocompat::json::unmarshal(&entries[0].1, &mut manifest).expect("a manifest");
    let mut sums = Map::new();
    for (name, data) in entries.iter_mut().skip(1) {
        if name.as_slice() == b"security/users.key" {
            data[512..].fill(0);
        }
        let sum: String = elysiandb::crypto::sha256::sum256(data)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        sums.insert(
            String::from_utf8_lossy(name).into_owned(),
            Value::String(sum),
        );
    }
    manifest.insert("files".to_string(), Value::Object(sums));
    entries[0].1 = elysiandb::gocompat::json::marshal(&manifest).expect("a manifest");

    let gz = elysiandb::archive::gzip::Writer::new_level(
        Vec::new(),
        elysiandb::archive::gzip::BEST_SPEED,
    )
    .expect("a gzip writer");
    let mut writer = elysiandb::archive::tar::Writer::new(gz);
    for (name, data) in &entries {
        writer
            .write_header(&elysiandb::archive::tar::Header {
                name: name.clone(),
                mode: 0o600,
                size: data.len() as i64,
                typeflag: elysiandb::archive::tar::TYPE_REG,
                ..Default::default()
            })
            .expect("a header");
        std::io::Write::write_all(&mut writer, data).expect("an entry");
    }
    writer.close().expect("close the archive");
    let mut gz = writer.into_inner();
    gz.close().expect("close the archive");
    gz.get_ref().clone()
}

#[test]
fn test_a_restore_refuses_a_users_key_with_a_zero_byte() {
    let dir = TempDir::new();
    let folder = dir.path().join("data");
    let config = write_config(dir.path(), &folder, free_port());
    let archives = dir.path().join("archives");
    std::fs::create_dir_all(&archives).expect("create the archive folder");
    let archives_text = archives.to_string_lossy().into_owned();
    let (code, text) = run_binary(&config, &["backup", "--output", &archives_text]);
    assert_eq!(code, Some(0), "the backup failed: {text}");
    let archive = archives.join(names(&archives).remove(0));
    let data = std::fs::read(&archive).expect("the archive");
    std::fs::write(&archive, with_half_zeroed_key(&data)).expect("write the archive");
    let key = std::fs::read(folder.join("users.key")).expect("the key");

    let archive_text = archive.to_string_lossy().into_owned();
    let (code, text) = run_binary(&config, &["restore", &archive_text, "--force"]);
    assert_eq!(code, Some(1), "the restore was accepted: {text}");
    assert!(
        text.contains("security/users.key does not hold a valid key"),
        "{text}"
    );
    assert!(!marker(&folder).exists(), "{text}");
    assert_eq!(
        std::fs::read(folder.join("users.key")).expect("the key"),
        key
    );
}

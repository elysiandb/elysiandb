use std::io::{Cursor, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

use elysiandb::acl;
use elysiandb::api;
use elysiandb::backup;
use elysiandb::cmd;
use elysiandb::configuration::Config;
use elysiandb::globals;
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::httpd::{Handler, Long, RequestCtx, Server, ServerConfig, bind_tcp4};
use elysiandb::schema::ValidationError;
use elysiandb::security;
use elysiandb::storage;
use elysiandb::storage::restoring::{self, Phase};
use elysiandb::transaction;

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

#[test]
fn a_refused_remote_backup_fails_and_leaves_no_file() {
    let dir = TempDir::new();
    let folder = dir.path().join("data");
    let config = write_config(dir.path(), &folder, free_port());
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("local addr"));
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut conn) = conn else { return };
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") && conn.read_exact(&mut byte).is_ok() {
                head.push(byte[0]);
            }
            let _ = conn.write_all(
                b"HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nRetry-After: 1\r\nContent-Length: 23\r\nConnection: close\r\n\r\n{\"error\":\"server busy\"}",
            );
        }
    });
    let output = dir.path().join("out");
    std::fs::create_dir_all(&output).expect("output folder");

    let (code, text) = run_binary(
        &config,
        &[
            "backup",
            "--url",
            &url,
            "--output",
            &output.to_string_lossy(),
        ],
    );

    assert_ne!(code, Some(0), "{text}");
    assert!(text.contains("503"), "{text}");
    let left = std::fs::read_dir(&output).map(|d| d.count()).unwrap_or(0);
    assert_eq!(left, 0, "{text}");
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

const BUSY: &str = "a restore is already running";

struct GatedReader {
    inner: Cursor<Vec<u8>>,
    marker: PathBuf,
    reached: Option<mpsc::Sender<()>>,
    release: mpsc::Receiver<()>,
}

impl std::io::Seek for GatedReader {
    fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(to)
    }
}

impl Read for GatedReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.marker.exists()
            && let Some(reached) = self.reached.take()
        {
            let _ = reached.send(());
            let _ = self.release.recv();
        }
        let n = buf.len().min(64);
        self.inner.read(&mut buf[..n])
    }
}

fn post_restore(data: &[u8]) -> (u16, String) {
    let mut req = elysiandb::httpd::Request::new();
    req.set_request_uri("/api/restore");
    req.header.set_method("POST");
    req.header.set_content_type("application/gzip");
    req.set_body(data);
    let mut ctx = elysiandb::httpd::RequestCtx::new();
    ctx.init(&req, None);
    elysiandb::transport::http::api::restore_controller(&mut ctx);
    let body = String::from_utf8_lossy(ctx.response.body_bytes()).into_owned();
    (ctx.response.status_code(), body)
}

#[test]
fn test_a_second_restore_is_refused_while_one_runs() {
    let _s = crate::hook::setup_with(|cfg| cfg.api.hooks.enabled = false);
    for i in 0..DOCUMENTS {
        let mut d = Map::from([
            ("id".to_string(), Value::String(format!("d{i}"))),
            ("body".to_string(), Value::String(noise(i))),
        ]);
        assert!(api::write_entity(b"items", &mut d).is_empty());
    }
    let (data, folder, _) = archive_then_change();

    thread::scope(|scope| {
        let (reached_tx, reached_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let gated = GatedReader {
            inner: Cursor::new(data.clone()),
            marker: marker(&folder),
            reached: Some(reached_tx),
            release: release_rx,
        };
        let first = scope.spawn(move || backup::restore(gated).map_err(|e| e.to_string()));
        reached_rx
            .recv_timeout(Duration::from_secs(60))
            .expect("the first restore did not start");

        let direct = backup::restore(Cursor::new(data.clone())).map_err(|e| e.to_string());
        let (code, body) = post_restore(&data);
        let marked = marker(&folder).exists();
        let _ = release_tx.send(());
        let first = first.join().expect("the first restore panicked");

        assert_eq!(direct.expect_err("a second restore ran"), BUSY);
        assert_eq!(code, 409, "{body}");
        assert!(body.contains(BUSY), "{body}");
        assert!(marked, "the mark of the first restore was removed");
        first.unwrap_or_else(|err| panic!("the first restore failed: {err}"));
    });

    assert!(!marker(&folder).exists(), "the marker is still there");
    assert!(has_item("archived"));
    assert!(!has_item("later"), "the data was not replaced");

    let (code, body) = post_restore(&data);
    assert_eq!(code, 200, "{body}");
}

fn upload_started(folder: &Path) -> bool {
    std::fs::read_dir(folder).is_ok_and(|entries| {
        entries.filter_map(Result::ok).any(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(".restore-upload-")
        })
    })
}

#[test]
fn test_a_restore_sent_during_another_is_refused_even_if_its_body_ends_later() {
    let _s = crate::hook::setup_with(|cfg| cfg.api.hooks.enabled = false);
    for i in 0..DOCUMENTS {
        let mut d = Map::from([
            ("id".to_string(), Value::String(format!("d{i}"))),
            ("body".to_string(), Value::String(noise(i))),
        ]);
        assert!(api::write_entity(b"items", &mut d).is_empty());
    }
    let (data, folder, _) = archive_then_change();

    let handler: Handler = Arc::new(elysiandb::transport::http::api::restore_controller);
    let mut cfg = ServerConfig::new(elysiandb::transport::http::api::close_after_unread_body(
        handler,
    ));
    cfg.header_received = Some(elysiandb::transport::http::api::streaming_routes);
    let listener = bind_tcp4("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let server = Server::new(cfg);
    let serving = server.clone();
    let served = thread::spawn(move || serving.serve(listener));

    let response = thread::scope(|scope| {
        let (reached_tx, reached_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let gated = GatedReader {
            inner: Cursor::new(data.clone()),
            marker: marker(&folder),
            reached: Some(reached_tx),
            release: release_rx,
        };
        let first = scope.spawn(move || backup::restore(gated).map_err(|e| e.to_string()));
        reached_rx
            .recv_timeout(Duration::from_secs(60))
            .expect("the first restore did not start");

        let mut conn = TcpStream::connect(addr).expect("connect");
        conn.set_read_timeout(Some(Duration::from_secs(60)))
            .expect("read timeout");
        conn.set_write_timeout(Some(Duration::from_secs(60)))
            .expect("write timeout");
        let half = vec![0u8; 32 << 20];
        let head = format!(
            "POST /api/restore HTTP/1.1\r\nHost: h\r\nContent-Type: application/gzip\r\nContent-Length: {}\r\n\r\n",
            half.len() * 2
        );
        conn.write_all(head.as_bytes()).expect("head");
        conn.write_all(&half).expect("first half");
        assert!(
            !upload_started(&folder),
            "the refused archive is being written"
        );

        let _ = release_tx.send(());
        first
            .join()
            .expect("the first restore panicked")
            .unwrap_or_else(|err| panic!("the first restore failed: {err}"));
        write_item("after");

        conn.write_all(&half).expect("second half");
        let mut out = Vec::new();
        let _ = conn.read_to_end(&mut out);
        String::from_utf8_lossy(&out).into_owned()
    });

    let _ = server.shutdown_with_timeout(Duration::from_secs(5));
    let _ = served.join();

    assert!(response.starts_with("HTTP/1.1 409 "), "{response}");
    assert!(response.contains(BUSY), "{response}");
    assert!(has_item("after"), "the second restore replaced the data");
}

struct Release(Arc<AtomicBool>);

impl Drop for Release {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

fn assert_refusal(answer: &str, status: u16, error: &str, retry_after: Option<u32>) {
    assert!(
        answer.starts_with(&format!("HTTP/1.1 {status} ")),
        "{answer}"
    );
    assert!(
        answer.contains("Content-Type: application/json\r\n"),
        "{answer}"
    );
    assert!(
        answer.ends_with(&format!(r#"{{"error":"{error}"}}"#)),
        "{answer}"
    );
    match retry_after {
        Some(delay) => assert!(
            answer.contains(&format!("\r\nRetry-After: {delay}\r\n")),
            "{answer}"
        ),
        None => assert!(!answer.contains("Retry-After"), "{answer}"),
    }
}

#[test]
fn test_every_request_left_without_a_place_gets_its_own_answer() {
    let _s = crate::hook::setup_with(|cfg| cfg.api.hooks.enabled = false);
    many_documents();
    let (data, folder, _) = archive_then_change();

    let release = Release(Arc::new(AtomicBool::new(false)));
    let released = release.0.clone();
    let routes = server_handler();
    let handler: Handler = Arc::new(move |ctx: &mut RequestCtx| {
        if ctx.request.header.request_uri() == b"/hold" {
            assert!(ctx.long_exchange(Long::Transfer), "no place was left");
            while !released.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(5));
            }
            return;
        }
        routes(ctx);
    });
    let mut cfg = ServerConfig::new(elysiandb::transport::http::api::close_after_unread_body(
        handler,
    ));
    cfg.header_received = Some(elysiandb::transport::http::api::streaming_routes);
    let listener = bind_tcp4("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let server = Server::new(cfg);
    let serving = server.clone();
    let served = thread::spawn(move || serving.serve(listener));

    let send = |request: &str| {
        let mut conn = TcpStream::connect(addr).expect("connect");
        conn.set_read_timeout(Some(Duration::from_secs(20)))
            .expect("read timeout");
        conn.write_all(request.as_bytes()).expect("request");
        conn
    };
    let holders: Vec<TcpStream> = (0..3)
        .map(|_| send("GET /hold HTTP/1.1\r\nHost: h\r\n\r\n"))
        .collect();
    let deadline = Instant::now() + Duration::from_secs(20);
    while server.long_exchanges().1 < holders.len() {
        assert!(Instant::now() < deadline, "{:?}", server.long_exchanges());
        thread::sleep(Duration::from_millis(5));
    }

    let three_requests = || {
        [
            "POST /api/restore HTTP/1.1\r\nHost: h\r\nContent-Type: application/gzip\r\nContent-Length: 10\r\n\r\n",
            "GET /api/backup HTTP/1.1\r\nHost: h\r\nConnection: close\r\n\r\n",
            "GET /api/export HTTP/1.1\r\nHost: h\r\nConnection: close\r\n\r\n",
        ]
        .map(|request| {
            let mut out = Vec::new();
            send(request)
                .read_to_end(&mut out)
                .expect("the connection was not closed");
            String::from_utf8_lossy(&out).into_owned()
        })
    };
    let during = |archive: Vec<u8>, gate: PathBuf| {
        thread::scope(|scope| {
            let (reached_tx, reached_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let gated = GatedReader {
                inner: Cursor::new(archive),
                marker: gate,
                reached: Some(reached_tx),
                release: release_rx,
            };
            let first = scope.spawn(move || backup::restore(gated).map_err(|e| e.to_string()));
            reached_rx
                .recv_timeout(Duration::from_secs(60))
                .expect("the first restore did not start");

            let answers = three_requests();
            let _ = release_tx.send(());
            let first = first.join().expect("the first restore panicked");
            (answers, first)
        })
    };

    let idle = three_requests();
    let (verifying, rejected) = during(data[..20].to_vec(), folder.clone());
    let kept = has_item("later");
    let (replacing, replaced) = during(data.clone(), marker(&folder));

    drop(release);
    drop(holders);
    let _ = server.shutdown_with_timeout(Duration::from_secs(5));
    let _ = served.join();

    for answer in &idle {
        assert_refusal(answer, 503, "server busy", Some(1));
    }
    assert_refusal(&verifying[0], 409, BUSY, None);
    assert_refusal(&verifying[1], 503, "server busy", Some(1));
    assert_refusal(&verifying[2], 503, "server busy", Some(1));
    assert_refusal(&replacing[0], 409, BUSY, None);
    assert_refusal(&replacing[1], 503, "a restore is running", Some(30));
    assert_refusal(&replacing[2], 503, "a restore is running", Some(30));

    rejected.expect_err("a cut archive was restored");
    assert!(kept, "the data changed before the restore replaced it");
    replaced.unwrap_or_else(|err| panic!("the first restore failed: {err}"));
    assert!(has_item("archived"));
    assert!(!has_item("later"), "the data was not replaced");
}

#[test]
fn test_an_unreadable_restore_mark_refuses_every_command_with_its_cause() {
    let dir = TempDir::new();
    let folder = dir.path().join("data");
    std::fs::create_dir_all(&folder).expect("data folder");
    std::os::unix::fs::symlink("RESTORING", marker(&folder)).expect("symlink");
    let config = write_config(dir.path(), &folder, free_port());

    let commands: Vec<Vec<&str>> = vec![
        vec!["server"],
        vec!["reset", "--force"],
        vec!["repair-log", "--check"],
    ];
    for args in &commands {
        let (code, text) = run_binary(&config, args);
        assert_eq!(code, Some(1), "{args:?} did not refuse: {text}");
        assert!(
            text.contains("cannot read RESTORING: ") && text.contains("Nothing was changed."),
            "{args:?} gave another answer: {text}"
        );
        assert!(
            !text.contains("interrupted"),
            "{args:?} gave another answer: {text}"
        );
        assert_eq!(names(&folder), vec!["RESTORING".to_string()]);
    }
}

const UNFINISHED_BACKUP: &str =
    "the last restore did not finish, no backup is made until a restore succeeds";
const RUNNING_BACKUP: &str = "a restore is running";

fn get_backup() -> (u16, String, String) {
    let mut req = elysiandb::httpd::Request::new();
    req.set_request_uri("/api/backup");
    req.header.set_method("GET");
    let mut ctx = elysiandb::httpd::RequestCtx::new();
    ctx.init(&req, None);
    elysiandb::transport::http::api::backup_controller(&mut ctx);
    let retry = String::from_utf8_lossy(ctx.response.header.peek("Retry-After")).into_owned();
    let body = String::from_utf8_lossy(ctx.response.body_bytes()).into_owned();
    (ctx.response.status_code(), retry, body)
}

fn refused_backup() -> String {
    let mut out = Vec::new();
    backup::create(&mut out, elysiandb::gocompat::time::Time::now())
        .expect_err("a backup was made")
        .to_string()
}

fn old_archive(dir: &Path) -> String {
    let name = "elysiandb-backup-20200101T000000Z.tar.gz".to_string();
    std::fs::write(dir.join(&name), b"good").expect("old archive");
    name
}

#[test]
fn test_no_backup_is_made_after_a_failed_restore() {
    let _s = crate::hook::setup_with(|cfg| cfg.api.hooks.enabled = false);
    let (data, folder, _) = archive_then_change();
    let backups = TempDir::new();
    let old = old_archive(backups.path());

    block_the_key(&folder);
    backup::restore(Cursor::new(data.clone())).expect_err("the restore did not fail");

    assert_eq!(refused_backup(), UNFINISHED_BACKUP);
    let (code, retry, body) = get_backup();
    assert_eq!(code, 503, "{body}");
    assert_eq!(retry, "", "{body}");
    assert!(body.contains(UNFINISHED_BACKUP), "{body}");
    backup::run_periodic(&backups.path().to_string_lossy(), 1);
    assert_eq!(names(backups.path()), vec![old.clone()]);
    let status = backup::current_status();
    assert!(!status.last_ok);
    assert_eq!(status.last_error, UNFINISHED_BACKUP);
    assert!(
        !folder.join(security::KEY_FILENAME).is_file(),
        "a key was created"
    );

    unblock_the_key(&folder);
    backup::restore(Cursor::new(data)).unwrap_or_else(|err| panic!("{err}"));
    let (code, _, body) = get_backup();
    assert_eq!(code, 200, "{body}");
    backup::create(&mut Vec::new(), elysiandb::gocompat::time::Time::now())
        .unwrap_or_else(|err| panic!("a backup is still refused: {err}"));
    backup::run_periodic(&backups.path().to_string_lossy(), 1);
    let kept = names(backups.path());
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_ne!(kept[0], old, "the rotation did not resume");
}

#[test]
fn test_no_backup_is_made_while_the_data_is_replaced() {
    let _s = crate::hook::setup_with(|cfg| cfg.api.hooks.enabled = false);
    for i in 0..DOCUMENTS {
        let mut d = Map::from([
            ("id".to_string(), Value::String(format!("d{i}"))),
            ("body".to_string(), Value::String(noise(i))),
        ]);
        assert!(api::write_entity(b"items", &mut d).is_empty());
    }
    let (data, folder, _) = archive_then_change();
    let backups = TempDir::new();
    let old = old_archive(backups.path());

    thread::scope(|scope| {
        let (reached_tx, reached_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let gated = GatedReader {
            inner: Cursor::new(data.clone()),
            marker: marker(&folder),
            reached: Some(reached_tx),
            release: release_rx,
        };
        let first = scope.spawn(move || backup::restore(gated).map_err(|e| e.to_string()));
        reached_rx
            .recv_timeout(Duration::from_secs(60))
            .expect("the restore did not start");

        let direct = refused_backup();
        let (code, retry, body) = get_backup();
        backup::run_periodic(&backups.path().to_string_lossy(), 1);
        let kept = names(backups.path());
        let _ = release_tx.send(());
        first
            .join()
            .expect("the restore panicked")
            .unwrap_or_else(|err| panic!("the restore failed: {err}"));

        assert_eq!(direct, RUNNING_BACKUP);
        assert_eq!(code, 503, "{body}");
        assert_eq!(retry, "30", "{body}");
        assert!(body.contains(RUNNING_BACKUP), "{body}");
        assert_eq!(kept, vec![old.clone()]);
    });

    let (code, _, body) = get_backup();
    assert_eq!(code, 200, "{body}");
}

#[derive(Clone)]
struct KeptMarkFs {
    inner: Arc<dyn elysiandb::durable::Fs>,
    failing: Arc<AtomicBool>,
}

impl elysiandb::durable::Fs for KeptMarkFs {
    fn open_file(
        &self,
        path: &Path,
        flags: elysiandb::durable::OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn elysiandb::durable::File>, elysiandb::durable::FsError> {
        self.inner.open_file(path, flags, mode)
    }

    fn remove(&self, path: &Path) -> Result<(), elysiandb::durable::FsError> {
        if self.failing.load(Ordering::SeqCst) && path.file_name().is_some_and(|n| n == "RESTORING")
        {
            return Err(elysiandb::durable::FsError::new(
                "remove",
                path,
                std::io::Error::from_raw_os_error(libc::EIO),
            ));
        }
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

#[test]
fn test_a_mark_that_cannot_be_removed_is_an_error() {
    let _s = crate::hook::setup_with(|cfg| cfg.api.hooks.enabled = false);
    let fs = KeptMarkFs {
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
    let (data, folder, _) = archive_then_change();

    fs.failing.store(true, Ordering::SeqCst);
    let (code, body) = post_restore(&data);
    fs.failing.store(false, Ordering::SeqCst);

    assert_eq!(code, 500, "{body}");
    assert!(body.contains(UNFINISHED), "{body}");
    assert!(marker(&folder).exists(), "the marker is gone");
    assert_eq!(refused_backup(), UNFINISHED_BACKUP);

    let (code, body) = post_restore(&data);
    assert_eq!(code, 200, "{body}");
    assert!(!marker(&folder).exists(), "the marker is still there");
}

#[test]
fn test_a_wipe_the_log_refuses_is_an_error() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let fs = LogSyncFs {
        inner: Arc::new(elysiandb::durable::OsFs),
        st: LogSyncState::default(),
    };
    let (data, _kept) = key_archive(dir.path(), &fs, 1, 0);

    fs.st.failing.store(true, Ordering::SeqCst);
    let wiped = elysiandb::engine::wipe_all();
    let restored = backup::restore(std::io::Cursor::new(data));
    fs.st.failing.store(false, Ordering::SeqCst);

    assert!(wiped.is_err(), "the refused wipe was reported as done");
    let refused = match restored {
        Ok(_) => panic!("a restore was reported as done over a refused wipe"),
        Err(err) => err.to_string(),
    };
    assert!(refused.starts_with(UNFINISHED), "{refused}");
}

struct HeldCommit {
    reached: elysiandb::sync::Mutex<mpsc::Sender<()>>,
    release: elysiandb::sync::Mutex<mpsc::Receiver<()>>,
}

impl transaction::Storage for HeldCommit {
    fn write_entity(&self, entity: &[u8], data: &mut Map) -> Vec<ValidationError> {
        transaction::RealStorage.write_entity(entity, data)
    }

    fn update_entity_by_id(&self, entity: &[u8], id: &[u8], data: &Map) -> Option<Map> {
        transaction::RealStorage.update_entity_by_id(entity, id, data)
    }

    fn delete_entity_by_id(&self, entity: &[u8], id: &[u8]) {
        transaction::RealStorage.delete_entity_by_id(entity, id);
    }

    fn as_batch_committer(&self) -> Option<&dyn transaction::BatchCommitter> {
        Some(self)
    }
}

impl transaction::BatchCommitter for HeldCommit {
    fn commit_batch(
        &self,
        ops: &[transaction::TxOperation],
    ) -> (bool, Result<(), elysiandb::gocompat::errors::BoxError>) {
        let _ = self.reached.lock().send(());
        let _ = self.release.lock().recv();
        transaction::RealStorage.commit_batch(ops)
    }
}

struct RealCommits;

impl Drop for RealCommits {
    fn drop(&mut self) {
        transaction::set_storage_impl(Arc::new(transaction::RealStorage));
    }
}

fn open_write(id: &str) -> String {
    let tx = transaction::begin_transaction(b"owner").unwrap_or_else(|err| panic!("{err}"));
    let op = transaction::TxOperation {
        kind: "write".to_string(),
        entity: b"items".to_vec(),
        data: Map::from([("id".to_string(), Value::String(id.to_string()))]),
        ..transaction::TxOperation::default()
    };
    transaction::add_operation(&tx.id, b"owner", op).unwrap_or_else(|err| panic!("{err}"));
    tx.id
}

#[test]
fn test_a_backup_a_commit_and_a_restore_at_once_do_not_block_each_other() {
    let _s = crate::hook::setup_with(|cfg| cfg.api.hooks.enabled = false);
    let (data, folder, _) = archive_then_change();
    let committing = open_write("committing");
    let waiting = open_write("waiting");
    let _real = RealCommits;

    thread::scope(|scope| {
        let (reached_tx, reached_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        transaction::set_storage_impl(Arc::new(HeldCommit {
            reached: elysiandb::sync::Mutex::new(reached_tx),
            release: elysiandb::sync::Mutex::new(release_rx),
        }));
        let commit = scope.spawn(|| {
            transaction::commit_transaction(&committing, b"owner").map_err(|e| e.to_string())
        });
        reached_rx
            .recv_timeout(Duration::from_secs(60))
            .expect("the commit did not start");

        let restore =
            scope.spawn(|| backup::restore(Cursor::new(data.clone())).map_err(|e| e.to_string()));
        let started = Instant::now();
        while !marker(&folder).exists() {
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "the restore did not start"
            );
            thread::sleep(Duration::from_millis(10));
        }

        let (answer_tx, answer_rx) = mpsc::channel();
        scope.spawn(move || {
            let mut out = Vec::new();
            let made = backup::create(&mut out, elysiandb::gocompat::time::Time::now());
            let _ = answer_tx.send(made.map(|_| ()).map_err(|e| e.to_string()));
        });
        let backup_answer = answer_rx.recv_timeout(Duration::from_secs(60));
        thread::sleep(Duration::from_millis(500));
        let replaced_early = restore.is_finished() || !has_item("later");

        let _ = release_tx.send(());
        commit
            .join()
            .expect("the commit panicked")
            .unwrap_or_else(|err| panic!("the commit failed: {err}"));
        restore
            .join()
            .expect("the restore panicked")
            .unwrap_or_else(|err| panic!("the restore failed: {err}"));

        assert_eq!(
            backup_answer.expect("the backup was blocked"),
            Err(RUNNING_BACKUP.to_string())
        );
        assert!(!replaced_early, "the data was replaced during a commit");
    });

    assert!(has_item("archived"));
    assert!(!has_item("committing"), "a commit survived the restore");
    let late = transaction::commit_transaction(&waiting, b"owner").map_err(|e| e.to_string());
    assert_eq!(late, Err("transaction not found".to_string()));
    assert!(!has_item("waiting"));
}

const INCOMPLETE: &str = "the last restore did not finish, the data is not available";
const WRITES: &str = "writes are still running, the data was not changed, run the restore again";

const REFUSED: [(&str, &str); 19] = [
    ("GET", "/api/items"),
    ("GET", "/api/items/later"),
    ("HEAD", "/api/items"),
    ("GET", "/kv/k"),
    ("GET", "/api/export"),
    ("POST", "/api/query"),
    ("POST", "/api/items"),
    ("POST", "http://h/api/items"),
    ("PUT", "/api/items/later"),
    ("PUT", "/kv/k"),
    ("DELETE", "/kv/k"),
    ("DELETE", "/api/items/later"),
    ("DELETE", "/api/items"),
    ("POST", "/api/import"),
    ("POST", "/api/tx/begin"),
    ("POST", "/reset"),
    ("POST", "/api/%72estore"),
    ("POST", "/api/%71uery"),
    ("DELETE", "/api/security/log1"),
];

struct Answer {
    code: u16,
    retry: String,
    body: String,
}

fn served(
    handler: &Handler,
    method: &str,
    uri: &str,
    session: Option<&str>,
    body: &[u8],
) -> Answer {
    let mut req = elysiandb::httpd::Request::new();
    req.set_request_uri(uri);
    req.header.set_method(method);
    req.header.set_content_type(if uri == "/api/restore" {
        "application/gzip"
    } else {
        "application/json"
    });
    if let Some(id) = session {
        req.header.set_cookie(security::SESSION_COOKIE_NAME, id);
    }
    req.set_body(body);
    let mut ctx = elysiandb::httpd::RequestCtx::new();
    ctx.init(&req, "127.0.0.1:50000".parse().ok());
    handler(&mut ctx);
    Answer {
        code: ctx.response.status_code(),
        retry: String::from_utf8_lossy(ctx.response.header.peek("Retry-After")).into_owned(),
        body: String::from_utf8_lossy(ctx.response.body()).into_owned(),
    }
}

fn call(handler: &Handler, method: &str, uri: &str) -> Answer {
    served(handler, method, uri, None, br#"{"id":"refused"}"#)
}

fn server_handler() -> Handler {
    elysiandb::boot::new_http_handler(elysiandb::boot::new_router())
}

fn many_documents() {
    for i in 0..DOCUMENTS {
        let mut d = Map::from([
            ("id".to_string(), Value::String(format!("d{i}"))),
            ("body".to_string(), Value::String(noise(i))),
        ]);
        assert!(api::write_entity(b"items", &mut d).is_empty());
    }
}

fn while_replacing(data: &[u8], folder: &Path, during: impl FnOnce()) {
    thread::scope(|scope| {
        let (reached_tx, reached_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let gated = GatedReader {
            inner: Cursor::new(data.to_vec()),
            marker: marker(folder),
            reached: Some(reached_tx),
            release: release_rx,
        };
        let restore = scope.spawn(move || backup::restore(gated).map_err(|e| e.to_string()));
        reached_rx
            .recv_timeout(Duration::from_secs(60))
            .expect("the restore did not start");

        let checked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(during));
        let _ = release_tx.send(());
        let restored = restore.join().expect("the restore panicked");
        if let Err(panic) = checked {
            std::panic::resume_unwind(panic);
        }
        restored.unwrap_or_else(|err| panic!("the restore failed: {err}"));
    });
}

#[test]
fn test_data_is_refused_after_a_restore_that_did_not_finish() {
    let _s = crate::hook::setup_with(|cfg| cfg.api.hooks.enabled = false);
    let fs = KeptMarkFs {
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
    let (data, _, _) = archive_then_change();
    let handler = server_handler();
    assert_eq!(call(&handler, "GET", "/api/items/later").code, 200);

    fs.failing.store(true, Ordering::SeqCst);
    let failed = served(&handler, "POST", "/api/restore", None, &data);
    fs.failing.store(false, Ordering::SeqCst);
    assert_eq!(failed.code, 500, "{}", failed.body);
    assert_eq!(restoring::phase(), Phase::Incomplete);

    for (method, uri) in REFUSED {
        let answer = call(&handler, method, uri);
        assert_eq!(answer.code, 503, "{method} {uri}: {}", answer.body);
        assert_eq!(answer.retry, "", "{method} {uri}");
        assert!(
            answer.body.contains(INCOMPLETE),
            "{method} {uri}: {}",
            answer.body
        );
    }
    let answer = call(&handler, "GET", "/api/backup");
    assert_eq!(answer.code, 503, "{}", answer.body);
    assert!(answer.body.contains(UNFINISHED_BACKUP), "{}", answer.body);

    assert_eq!(call(&handler, "GET", "/health").code, 200);
    let refused = served(&handler, "POST", "/api/restore", None, b"not an archive");
    assert_eq!(refused.code, 400, "{}", refused.body);
    assert_eq!(restoring::phase(), Phase::Incomplete);

    let _ = storage::close();
    storage::load_db();
    storage::load_json_db();
    assert_eq!(restoring::phase(), Phase::Incomplete);
    assert!(has_item("archived"), "a refusal erased the restored data");
    assert!(!has_item("later"));
    assert!(!has_item("refused"), "a refused write was applied");

    let again = served(&handler, "POST", "/api/restore", None, &data);
    assert_eq!(again.code, 200, "{}", again.body);
    assert_eq!(restoring::phase(), Phase::Idle);
    assert_eq!(call(&handler, "GET", "/api/items/archived").code, 200);
    let written = call(&handler, "POST", "/api/items");
    assert_eq!(written.code, 200, "{}", written.body);
    assert_eq!(call(&handler, "GET", "/api/backup").code, 200);
    let backups = TempDir::new();
    let old = old_archive(backups.path());
    backup::run_periodic(&backups.path().to_string_lossy(), 1);
    let kept = names(backups.path());
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_ne!(kept[0], old, "the rotation did not resume");
}

#[test]
fn test_data_is_refused_while_a_restore_replaces_it() {
    let _s = crate::hook::setup_with(|cfg| cfg.api.hooks.enabled = false);
    many_documents();
    let (data, folder, _) = archive_then_change();
    let handler = server_handler();

    while_replacing(&data, &folder, || {
        for (method, uri) in REFUSED.into_iter().chain([("GET", "/api/backup")]) {
            let answer = call(&handler, method, uri);
            assert_eq!(answer.code, 503, "{method} {uri}: {}", answer.body);
            assert_eq!(answer.retry, "30", "{method} {uri}");
            assert!(
                answer.body.contains(RUNNING_BACKUP),
                "{method} {uri}: {}",
                answer.body
            );
        }
        assert_eq!(call(&handler, "GET", "/health").code, 200);
        let second = served(&handler, "POST", "/api/restore", None, &data);
        assert_eq!(second.code, 409, "{}", second.body);
    });

    assert_eq!(call(&handler, "GET", "/api/items/archived").code, 200);
    assert!(!has_item("refused"), "a refused write was applied");
}

struct WriteWait(Duration);

impl WriteWait {
    fn of(wait: Duration) -> WriteWait {
        WriteWait(restoring::set_write_wait(wait))
    }
}

impl Drop for WriteWait {
    fn drop(&mut self) {
        restoring::set_write_wait(self.0);
    }
}

#[test]
fn test_a_restore_gives_up_on_writes_that_do_not_finish() {
    let _s = crate::hook::setup_with(|cfg| cfg.api.hooks.enabled = false);
    let (data, folder, key) = archive_then_change();
    let handler = server_handler();
    let open = open_write("held");
    let _wait = WriteWait::of(Duration::from_millis(200));
    let write = restoring::enter_write().expect("no restore runs");

    let refused = backup::restore(Cursor::new(data.clone()))
        .map(|_| ())
        .map_err(|e| e.to_string());
    assert_eq!(refused, Err(WRITES.to_string()));
    let over_http = served(&handler, "POST", "/api/restore", None, &data);
    assert_eq!(over_http.code, 503, "{}", over_http.body);
    assert_eq!(over_http.retry, "30");
    assert!(over_http.body.contains(WRITES), "{}", over_http.body);
    assert!(!marker(&folder).exists(), "the data was marked");
    assert_eq!(restoring::phase(), Phase::Idle);
    assert!(has_item("later"), "the data was changed");
    assert_eq!(
        std::fs::read(folder.join(security::KEY_FILENAME)).ok(),
        Some(key)
    );

    drop(write);
    let next = call(&handler, "POST", "/api/items");
    assert_eq!(next.code, 200, "{}", next.body);
    assert!(has_item("refused"), "the next write was not applied");
    transaction::commit_transaction(&open, b"owner").unwrap_or_else(|err| panic!("{err}"));
    assert!(has_item("held"));
}

#[test]
fn test_a_restore_waits_for_the_writes_in_progress() {
    let _s = crate::hook::setup_with(|cfg| cfg.api.hooks.enabled = false);
    let (data, folder, _) = archive_then_change();
    let write = restoring::enter_write().expect("no restore runs");

    thread::scope(|scope| {
        let restore =
            scope.spawn(|| backup::restore(Cursor::new(data.clone())).map_err(|e| e.to_string()));
        let started = Instant::now();
        while restoring::phase() != Phase::Running {
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "the restore did not start"
            );
            thread::sleep(Duration::from_millis(10));
        }
        thread::sleep(Duration::from_millis(500));
        let early = restore.is_finished() || marker(&folder).exists() || !has_item("later");
        let refused = restoring::enter_write().map(|_| ()).err();
        drop(write);
        restore
            .join()
            .expect("the restore panicked")
            .unwrap_or_else(|err| panic!("the restore failed: {err}"));

        assert!(!early, "the data was replaced during a write");
        assert_eq!(refused, Some(Phase::Running));
    });

    assert!(!has_item("later"));
}

#[test]
fn test_a_read_that_spans_a_restore_is_refused() {
    let _s = crate::hook::setup_with(|cfg| cfg.api.hooks.enabled = false);
    let (data, _, _) = archive_then_change();
    let inner: Handler = Arc::new(move |ctx: &mut elysiandb::httpd::RequestCtx| {
        backup::restore(Cursor::new(data.clone())).unwrap_or_else(|err| panic!("{err}"));
        ctx.set_status_code(200);
        ctx.set_body_string("stale");
    });
    let handler = elysiandb::boot::refuse_during_restore(inner);

    for (method, uri) in [("GET", "/api/items/later"), ("POST", "/api/query")] {
        let answer = call(&handler, method, uri);
        assert_eq!(answer.code, 503, "{method} {uri}: {}", answer.body);
        assert_eq!(answer.retry, "30", "{method} {uri}");
        assert!(answer.body.contains(RUNNING_BACKUP), "{}", answer.body);
        assert!(!answer.body.contains("stale"), "{}", answer.body);
    }
    let answer = call(&handler, "GET", "/api/backup");
    assert_eq!(answer.body, "stale");
}

#[test]
fn test_an_export_started_before_a_restore_holds_the_data_from_before_it() {
    let _s = crate::hook::setup_with(|cfg| cfg.api.hooks.enabled = false);
    let (data, _, _) = archive_then_change();
    let handler = server_handler();
    let mut req = elysiandb::httpd::Request::new();
    req.set_request_uri("/api/export");
    req.header.set_method("GET");
    let mut ctx = elysiandb::httpd::RequestCtx::new();
    ctx.init(&req, None);
    handler(&mut ctx);
    assert_eq!(ctx.response.status_code(), 200);

    backup::restore(Cursor::new(data)).unwrap_or_else(|err| panic!("{err}"));
    let body = String::from_utf8_lossy(ctx.response.body()).into_owned();

    assert!(
        body.contains("archived") && body.contains("later"),
        "{body}"
    );
}

#[test]
fn test_a_write_that_panics_does_not_hold_the_next_restore() {
    let _s = crate::hook::setup_with(|cfg| cfg.api.hooks.enabled = false);
    let (data, _, _) = archive_then_change();
    let inner: Handler = Arc::new(|ctx: &mut elysiandb::httpd::RequestCtx| {
        assert!(ctx.is_get(), "the write handler panics");
    });
    let handler = elysiandb::boot::refuse_during_restore(inner);
    let _wait = WriteWait::of(Duration::from_millis(200));

    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        call(&handler, "POST", "/api/items");
    }));
    assert!(panicked.is_err());

    backup::restore(Cursor::new(data)).unwrap_or_else(|err| panic!("{err}"));
}

#[test]
fn test_a_restore_does_not_wait_for_writes_while_the_server_stops() {
    let _s = crate::hook::setup_with(|cfg| cfg.api.hooks.enabled = false);
    let (_, folder, _) = archive_then_change();
    let write = restoring::enter_write().expect("no restore runs");
    let running = restoring::begin(folder);

    let started = Instant::now();
    assert!(!running.wait_for_writes(|| true));
    assert!(started.elapsed() < Duration::from_secs(10));
    drop(write);
    assert!(!running.wait_for_writes(|| true));
    assert!(running.wait_for_writes(|| false));
}

#[test]
fn test_the_session_is_still_read_after_a_restore_that_did_not_finish() {
    let _s = crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = false;
        cfg.security.authentication.enabled = true;
        cfg.security.authentication.mode = "user".to_string();
    });
    let (data, folder, _) = archive_then_change();
    let handler = server_handler();
    let session = security::create_session(
        security::DEFAULT_ADMIN_USERNAME.as_bytes(),
        security::Role::admin(),
        Duration::from_secs(3600),
    )
    .unwrap_or_else(|err| panic!("{err}"));
    block_the_key(&folder);
    backup::restore(Cursor::new(data)).expect_err("the restore did not fail");
    assert_eq!(restoring::phase(), Phase::Incomplete);

    let me = served(&handler, "GET", "/api/security/me", Some(&session.id), b"");
    assert_eq!(me.code, 200, "{}", me.body);
    let read = served(&handler, "GET", "/api/items", Some(&session.id), b"");
    assert_eq!(read.code, 503, "{}", read.body);
    unblock_the_key(&folder);
}

#[test]
fn test_a_late_refusal_drops_an_earlier_retry_delay() {
    let _s = crate::hook::setup_with(|cfg| cfg.api.hooks.enabled = false);
    let (data, folder, _) = archive_then_change();
    block_the_key(&folder);
    let inner: Handler = Arc::new(move |ctx: &mut elysiandb::httpd::RequestCtx| {
        ctx.response.header.set("Retry-After", "1");
        backup::restore(Cursor::new(data.clone())).expect_err("the restore did not fail");
    });
    let handler = elysiandb::boot::refuse_during_restore(inner);

    let answer = call(&handler, "GET", "/api/items/later");

    assert_eq!(answer.code, 503, "{}", answer.body);
    assert_eq!(answer.retry, "", "{}", answer.body);
    assert!(answer.body.contains(INCOMPLETE), "{}", answer.body);
    unblock_the_key(&folder);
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

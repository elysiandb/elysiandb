use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use elysiandb::api;
use elysiandb::ariane::{self, LOG_FOLDER};
use elysiandb::backup;
use elysiandb::boot;
use elysiandb::cmd;
use elysiandb::configuration::Config;
use elysiandb::durable::{DirEntry, File, Fs, FsError, OpenFlags, OsFs, PAGES_FOLDER};
use elysiandb::globals;
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::gocompat::time::Time;
use elysiandb::httpd::{
    BufReader, ChunkedReader, RequestConfig, RequestHeader, Server, ServerConfig, bind_tcp4,
};
use elysiandb::journal;
use elysiandb::log;
use elysiandb::schema::SCHEMA_ENTITY;
use elysiandb::security;
use elysiandb::storage;
use elysiandb::transport::http::api as http_api;

use crate::restore::{free_port, run_binary, write_config};
use crate::tempdir::TempDir;

const ITEMS: &[u8] = b"items";
const SLOW_READ: i32 = 0;
const SLOW_READ_PAUSE: Duration = Duration::from_millis(600);
const OLD_ARCHIVE: &str = "elysiandb-backup-20000101T000000Z.tar.gz";

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct RestoreLog;

impl Drop for RestoreLog {
    fn drop(&mut self) {
        log::set_output(None, false);
    }
}

pub(crate) fn failures_of_a_periodic_backup(out: &Path, runs: usize) -> Vec<String> {
    let captured = Captured::default();
    log::set_output(Some(Box::new(captured.clone())), false);
    let restore_log = RestoreLog;
    for _ in 0..runs {
        backup::run_periodic(&out.to_string_lossy(), 1);
    }
    drop(restore_log);

    let bytes = captured.0.lock().unwrap_or_else(|e| e.into_inner());
    String::from_utf8_lossy(&bytes)
        .lines()
        .filter(|line| line.contains("periodic backup failed"))
        .map(str::to_string)
        .collect()
}

fn keep_an_old_archive(out: &Path) {
    std::fs::write(out.join(OLD_ARCHIVE), b"kept")
        .unwrap_or_else(|err| panic!("cannot write: {err}"));
}

#[derive(Clone)]
struct Rule {
    folder: &'static str,
    file: Option<PathBuf>,
    from: u64,
    to: u64,
    errno: i32,
    left: usize,
}

#[derive(Clone)]
struct FaultFs {
    inner: Arc<dyn Fs>,
    rules: Arc<Mutex<Vec<Rule>>>,
    hits: Arc<AtomicUsize>,
}

impl FaultFs {
    fn fault(&self, rule: Rule) {
        self.rules
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(rule);
    }

    fn failure(&self, path: &Path, off: u64, len: u64) -> Option<FsError> {
        let mut rules = self.rules.lock().unwrap_or_else(|e| e.into_inner());
        let rule = rules.iter_mut().find(|r| {
            r.left > 0
                && path.components().any(|c| c.as_os_str() == r.folder)
                && r.file.as_deref().is_none_or(|f| f == path)
                && off < r.to
                && off + len > r.from
        })?;
        rule.left -= 1;
        self.hits.fetch_add(1, Ordering::Relaxed);
        if rule.errno == SLOW_READ {
            std::thread::sleep(SLOW_READ_PAUSE);
            return None;
        }

        Some(FsError::errno(rule.errno))
    }
}

impl Fs for FaultFs {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        let file = self.inner.open_file(path, flags, mode)?;

        Ok(Arc::new(FaultFile {
            file,
            path: path.to_path_buf(),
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

struct FaultFile {
    file: Arc<dyn File>,
    path: PathBuf,
    fs: FaultFs,
}

impl File for FaultFile {
    fn read_at(&self, buf: &mut [u8], off: u64) -> (usize, Option<FsError>) {
        if let Some(err) = self.fs.failure(&self.path, off, buf.len() as u64) {
            return (0, Some(err));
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

struct Faulty {
    fs: FaultFs,
    before: Option<storage::Hooks>,
}

impl Faulty {
    fn new() -> Faulty {
        let fs = FaultFs {
            inner: Arc::new(OsFs),
            rules: Arc::default(),
            hits: Arc::default(),
        };
        let before = storage::hooks();
        let mut hooks = before.clone();
        hooks.fs = Some(Arc::new(fs.clone()));
        let _ = storage::close();
        storage::set_hooks(hooks);

        Faulty {
            fs,
            before: Some(before),
        }
    }
}

impl Drop for Faulty {
    fn drop(&mut self) {
        let _ = storage::close();
        if let Some(hooks) = self.before.take() {
            storage::set_hooks(hooks);
        }
    }
}

fn open(folder: &Path) {
    let _ = storage::close();
    let mut cfg = Config::default();
    cfg.store.folder = folder.to_string_lossy().into_owned();
    cfg.store.shards = 4;
    cfg.store.durability = "write".to_string();
    globals::set_config(Some(Arc::new(cfg)));
    storage::load_db();
    storage::load_json_db();
    security::write_key("0123456789abcdef".repeat(64).as_bytes()).expect("users key");
}

fn value_of(id: &str) -> String {
    format!("needle-{id}")
}

fn add(id: &str) {
    let mut d = Map::from([
        ("id".to_string(), Value::String(id.to_string())),
        ("v".to_string(), Value::String(value_of(id))),
    ]);
    assert!(api::write_entity(ITEMS, &mut d).is_empty());
}

fn reopen(folder: &Path) {
    let e = storage::engine().expect("the storage engine is not open");
    e.checkpoint()
        .unwrap_or_else(|err| panic!("the checkpoint failed: {err}"));
    open(folder);
}

fn three_documents(folder: &Path) {
    open(folder);
    for id in ["d1", "d2", "d3"] {
        add(id);
    }
    reopen(folder);
}

fn place(folder: &Path, id: &str) -> (PathBuf, u64) {
    let needle = value_of(id).into_bytes();
    let log = std::fs::read_dir(folder.join(LOG_FOLDER))
        .unwrap_or_else(|err| panic!("cannot read the log folder: {err}"));
    for entry in log.filter_map(Result::ok) {
        let data = std::fs::read(entry.path())
            .unwrap_or_else(|err| panic!("cannot read a segment: {err}"));
        if let Some(at) = data.windows(needle.len()).position(|w| w == needle) {
            return (entry.path(), at as u64);
        }
    }

    panic!("the document {id} is not in the log")
}

fn broken(folder: &Path, id: &str, errno: i32, left: usize) -> Rule {
    let (file, at) = place(folder, id);
    Rule {
        folder: LOG_FOLDER,
        file: Some(file),
        from: at,
        to: at + 1,
        errno,
        left,
    }
}

fn out(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::create_dir_all(&path).unwrap_or_else(|err| panic!("cannot create a folder: {err}"));
    path
}

fn files(folder: &Path) -> usize {
    std::fs::read_dir(folder)
        .unwrap_or_else(|err| panic!("cannot read the folder: {err}"))
        .count()
}

fn failure(out: &Path) -> String {
    match backup::write_file(out, Time::now()) {
        Ok((path, _)) => panic!("the backup was written to {}", path.display()),
        Err(err) => err.to_string(),
    }
}

fn skipping(out: &Path) -> (PathBuf, backup::Manifest) {
    backup::write_file_skipping_unreadable(out, Time::now())
        .unwrap_or_else(|err| panic!("the backup failed: {err}"))
}

fn listed(manifest: &backup::Manifest) -> Vec<(String, i64, Vec<String>)> {
    manifest
        .skipped
        .iter()
        .map(|e| {
            (
                String::from_utf8_lossy(e.name.as_bytes()).into_owned(),
                e.documents,
                e.ids
                    .iter()
                    .map(|id| String::from_utf8_lossy(id.as_bytes()).into_owned())
                    .collect(),
            )
        })
        .collect()
}

fn restored_ids(path: &Path, folder: &Path) -> Vec<&'static str> {
    open(folder);
    let file = path.to_string_lossy().into_owned();
    cmd::run_restore(&[file.as_str()], &mut &b"incomplete\n"[..])
        .unwrap_or_else(|err| panic!("the restore failed: {err}"));

    ["d1", "d2", "d3"]
        .into_iter()
        .filter(|id| api::read_entity_by_id(ITEMS, id.as_bytes()).is_some())
        .collect()
}

#[test]
fn test_a_disk_error_stops_the_backup_and_names_the_document() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let data = dir.path().join("data");
    let faulty = Faulty::new();
    three_documents(&data);
    faulty.fs.fault(broken(&data, "d2", libc::EIO, usize::MAX));
    let out = out(dir.path(), "out");

    let err = failure(&out);

    assert!(
        err.starts_with(r#"document "d2" of "items" cannot be read: "#),
        "{err}"
    );
    assert_eq!(files(&out), 0);
}

#[test]
fn test_skipping_leaves_out_only_the_document_the_disk_refuses() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let data = dir.path().join("data");
    let faulty = Faulty::new();
    three_documents(&data);
    faulty.fs.fault(broken(&data, "d2", libc::EIO, usize::MAX));
    let out = out(dir.path(), "out");

    let (path, manifest) = skipping(&out);

    assert_eq!(
        listed(&manifest),
        vec![("items".to_string(), 1, vec!["d2".to_string()])]
    );
    assert_eq!(files(&out), 1);
    assert_eq!(
        restored_ids(&path, &dir.path().join("target")),
        ["d1", "d3"]
    );
}

#[test]
fn test_a_disk_error_that_goes_away_loses_nothing() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let data = dir.path().join("data");
    let faulty = Faulty::new();
    three_documents(&data);
    faulty.fs.fault(broken(&data, "d2", libc::EIO, 2));
    let out = out(dir.path(), "out");

    let (_, manifest) = skipping(&out);

    assert!(manifest.skipped.is_empty());
    assert_eq!(
        manifest.entities.iter().map(|e| e.documents).sum::<i64>(),
        3
    );
}

#[test]
fn test_an_error_that_is_not_a_loss_stops_the_backup() {
    let _serial = crate::serial();
    for errno in [libc::EACCES, libc::EMFILE] {
        let dir = TempDir::new();
        let data = dir.path().join("data");
        let faulty = Faulty::new();
        three_documents(&data);
        faulty.fs.fault(broken(&data, "d2", errno, usize::MAX));
        let out = out(dir.path(), "out");

        assert!(failure(&out).contains("cannot be read"));
        assert!(backup::write_file_skipping_unreadable(&out, Time::now()).is_err());
        assert_eq!(files(&out), 0);
    }
}

#[test]
fn test_a_missing_segment_is_counted_as_a_loss() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let data = dir.path().join("data");
    let faulty = Faulty::new();
    three_documents(&data);
    faulty
        .fs
        .fault(broken(&data, "d2", libc::ENOENT, usize::MAX));
    let out = out(dir.path(), "out");

    assert_eq!(
        failure(&out),
        "1 documents cannot be read (\"items\": 1), their ids are in the log"
    );
    let (_, manifest) = skipping(&out);

    assert_eq!(
        listed(&manifest),
        vec![("items".to_string(), 1, vec!["d2".to_string()])]
    );
}

#[test]
fn test_a_log_cut_inside_a_document_names_what_is_lost() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let data = dir.path().join("data");
    three_documents(&data);
    let _ = storage::close();
    let e = ariane::open(ariane::Options {
        folder: data.clone(),
        shards: 4,
        durability: journal::Mode::Write,
        segment_size: 4 << 10,
        background: false,
        ..ariane::Options::default()
    })
    .unwrap_or_else(|err| panic!("{err}"));
    e.kv_put(b"later", &[b'x'; 5000], 0)
        .unwrap_or_else(|err| panic!("the write failed: {err}"));
    e.checkpoint()
        .unwrap_or_else(|err| panic!("the checkpoint failed: {err}"));
    e.close()
        .unwrap_or_else(|err| panic!("cannot close the engine: {err}"));
    open(&data);
    let (segment, at) = place(&data, "d2");
    assert!(segment.with_file_name("000002.seg").exists());
    std::fs::OpenOptions::new()
        .write(true)
        .open(&segment)
        .and_then(|f| f.set_len(at + 3))
        .unwrap_or_else(|err| panic!("cannot cut the segment: {err}"));
    let out = out(dir.path(), "out");

    assert_eq!(
        failure(&out),
        "2 documents cannot be read (\"items\": 2), their ids are in the log"
    );
    assert_eq!(files(&out), 0);
    let (path, manifest) = skipping(&out);

    assert_eq!(
        listed(&manifest),
        vec![(
            "items".to_string(),
            2,
            vec!["d2".to_string(), "d3".to_string()]
        )]
    );
    assert_eq!(restored_ids(&path, &dir.path().join("target")), ["d1"]);
    open(&data);
    for id in ["d2", "d3"] {
        api::delete_entity_by_id(ITEMS, id.as_bytes());
        add(id);
    }
    let (_, manifest) = backup::write_file(&out, Time::now().add_date(0, 0, 1))
        .unwrap_or_else(|err| panic!("the backup failed: {err}"));
    assert_eq!(
        manifest.entities.iter().map(|e| e.documents).sum::<i64>(),
        3
    );
    let _ = storage::close();
}

#[test]
fn test_a_page_that_cannot_be_read_fails_the_backup() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let data = dir.path().join("data");
    let faulty = Faulty::new();
    open(&data);
    for n in 0..3000 {
        add(&format!("d{n}"));
    }
    reopen(&data);
    faulty.fs.fault(Rule {
        folder: PAGES_FOLDER,
        file: None,
        from: 0,
        to: u64::MAX,
        errno: libc::EIO,
        left: usize::MAX,
    });
    let out = out(dir.path(), "out");

    let err = failure(&out);

    assert!(err.starts_with("the backup stopped: "), "{err}");
    assert!(backup::write_file_skipping_unreadable(&out, Time::now()).is_err());
    assert_eq!(files(&out), 0);
}

#[test]
fn test_accounts_without_their_key_fail_the_backup_and_no_key_is_made() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let data = dir.path().join("data");
    open(&data);
    security::init_admin_user_if_not_exists()
        .unwrap_or_else(|err| panic!("cannot create the default admin: {err}"));
    let key = data.join(security::KEY_FILENAME);
    let out = out(dir.path(), "out");
    std::fs::write(&key, b"").unwrap_or_else(|err| panic!("cannot empty the key: {err}"));

    let err = failure(&out);

    assert!(err.starts_with("users.key is missing or empty"), "{err}");
    assert_eq!(std::fs::metadata(&key).map(|m| m.len()).ok(), Some(0));
    std::fs::remove_file(&key).unwrap_or_else(|err| panic!("cannot remove the key: {err}"));

    let err = failure(&out);

    assert!(err.starts_with("users.key is missing or empty"), "{err}");
    assert!(!key.exists());
    assert_eq!(files(&out), 0);
    let _ = storage::close();
}

fn scaled_windows(h: &mut RequestHeader) -> RequestConfig {
    let mut cfg = http_api::streaming_routes(h);
    cfg.write_timeout = cfg.write_timeout.map(|window| window / 2000);
    cfg
}

#[test]
fn test_the_backup_route_gives_each_write_ten_minutes() {
    let mut h = RequestHeader::new();
    h.set_method("GET");
    h.set_request_uri("/api/backup");

    let window = http_api::streaming_routes(&mut h).write_timeout;

    assert_eq!(window, Some(Duration::from_secs(10 * 60)));
}

#[test]
fn test_a_backup_is_not_cut_while_it_reads_for_longer_than_the_write_window() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let data = dir.path().join("data");
    let faulty = Faulty::new();
    open(&data);
    for id in ["d1", "d2", "d3"] {
        add(id);
    }
    reopen(&data);
    faulty.fs.fault(Rule {
        folder: LOG_FOLDER,
        file: None,
        from: 0,
        to: u64::MAX,
        errno: SLOW_READ,
        left: 2,
    });

    let mut cfg = ServerConfig::new(http_api::close_after_unread_body(boot::new_http_handler(
        boot::new_router(),
    )));
    cfg.header_received = Some(scaled_windows);
    let ln = bind_tcp4("127.0.0.1:0").unwrap_or_else(|err| panic!("{err}"));
    let addr = ln.local_addr().unwrap_or_else(|err| panic!("{err}"));
    let server = Server::new(cfg);
    let serving = server.clone();
    let thread = std::thread::spawn(move || serving.serve(ln));

    let mut conn = TcpStream::connect(addr).unwrap_or_else(|err| panic!("{err}"));
    let _ = conn.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = conn.write_all(b"GET /api/backup HTTP/1.1\r\nHost: h\r\nConnection: close\r\n\r\n");
    let started = Instant::now();
    let mut out = Vec::new();
    let _ = conn.read_to_end(&mut out);

    assert!(started.elapsed() >= SLOW_READ_PAUSE, "no read was slow");
    let body = out
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|at| &out[at + 4..])
        .unwrap_or_default();
    let mut archive = Vec::new();
    ChunkedReader::new(BufReader::with_capacity(64 << 10, body))
        .read_to_end(&mut archive)
        .unwrap_or_else(|err| panic!("the response is cut: {err}"));
    backup::verify(archive.as_slice()).unwrap_or_else(|err| panic!("{err}"));
    let _ = server.shutdown();
    let _ = thread.join();
}

#[test]
fn test_a_periodic_backup_without_the_users_key_deletes_nothing() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let data = dir.path().join("data");
    open(&data);
    security::init_admin_user_if_not_exists()
        .unwrap_or_else(|err| panic!("cannot create the default admin: {err}"));
    std::fs::remove_file(data.join(security::KEY_FILENAME))
        .unwrap_or_else(|err| panic!("cannot remove the key: {err}"));
    let out = out(dir.path(), "out");
    keep_an_old_archive(&out);

    let failures = failures_of_a_periodic_backup(&out, 2);

    assert_eq!(failures.len(), 2, "{failures:?}");
    for line in &failures {
        assert!(line.contains("users.key is missing or empty"), "{line}");
    }
    assert!(out.join(OLD_ARCHIVE).exists());
    assert_eq!(files(&out), 1);
    let _ = storage::close();
}

#[test]
fn test_a_periodic_backup_survives_a_schema_page_that_cannot_be_read() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let data = dir.path().join("data");
    let faulty = Faulty::new();
    open(&data);
    let fields = Map::from([("rank".to_string(), Value::String("number".to_string()))]);
    for n in 0..3000 {
        api::update_entity_schema(format!("kind{n}").as_bytes(), &fields);
    }
    reopen(&data);
    faulty.fs.fault(Rule {
        folder: PAGES_FOLDER,
        file: None,
        from: 0,
        to: u64::MAX,
        errno: libc::EIO,
        left: usize::MAX,
    });
    let out = out(dir.path(), "out");
    keep_an_old_archive(&out);

    let failures = failures_of_a_periodic_backup(&out, 1);

    assert!(
        faulty.fs.hits.load(Ordering::Relaxed) > 0,
        "no page was read"
    );
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert!(
        failures[0].contains("the backup stopped: pagetree: cannot")
            && failures[0].contains("page "),
        "{failures:?}"
    );
    assert_eq!(files(&out), 1);
}

const TWO_OLD_ARCHIVES: [(&str, &[u8]); 2] = [
    (OLD_ARCHIVE, b"the first kept archive"),
    (
        "elysiandb-backup-20000102T000000Z.tar.gz",
        b"the second kept archive",
    ),
];

fn archives(out: &Path) -> BTreeMap<String, Vec<u8>> {
    std::fs::read_dir(out)
        .unwrap_or_else(|err| panic!("cannot read the folder: {err}"))
        .filter_map(Result::ok)
        .map(|entry| {
            let content = std::fs::read(entry.path())
                .unwrap_or_else(|err| panic!("cannot read an archive: {err}"));
            (entry.file_name().to_string_lossy().into_owned(), content)
        })
        .collect()
}

fn failed_periodic_backup_that_keeps_two_archives(out: &Path) -> String {
    for (name, content) in TWO_OLD_ARCHIVES {
        std::fs::write(out.join(name), content).unwrap_or_else(|err| panic!("cannot write: {err}"));
    }
    let before = archives(out);
    let captured = Captured::default();
    log::set_output(Some(Box::new(captured.clone())), false);
    let restore_log = RestoreLog;
    backup::run_periodic(&out.to_string_lossy(), 2);
    drop(restore_log);

    assert_eq!(archives(out), before);
    let bytes = captured.0.lock().unwrap_or_else(|e| e.into_inner());
    let failures: Vec<String> = String::from_utf8_lossy(&bytes)
        .lines()
        .filter(|line| line.contains("periodic backup failed"))
        .map(str::to_string)
        .collect();
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert!(failures[0].contains("level=ERROR"), "{failures:?}");
    failures[0].clone()
}

#[test]
fn test_a_periodic_backup_with_a_damaged_schema_keeps_every_archive() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    open(&dir.path().join("data"));
    add("d1");
    let e = storage::engine().expect("the storage engine is not open");
    e.update(|tx| tx.put_bytes(SCHEMA_ENTITY.as_bytes(), ITEMS, b"{broken".to_vec(), None))
        .unwrap_or_else(|err| panic!("the write failed: {err}"));
    drop(e);
    let out = out(dir.path(), "out");

    let failure = failed_periodic_backup_that_keeps_two_archives(&out);

    assert!(failure.contains(SCHEMA_ENTITY), "{failure}");
    let _ = storage::close();
}

#[test]
fn test_a_periodic_backup_with_an_unreadable_schema_page_keeps_every_archive() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let data = dir.path().join("data");
    let faulty = Faulty::new();
    open(&data);
    let fields = Map::from([("rank".to_string(), Value::String("number".to_string()))]);
    for n in 0..3000 {
        api::update_entity_schema(format!("kind{n}").as_bytes(), &fields);
    }
    reopen(&data);
    faulty.fs.fault(Rule {
        folder: PAGES_FOLDER,
        file: None,
        from: 0,
        to: u64::MAX,
        errno: libc::EIO,
        left: usize::MAX,
    });
    let out = out(dir.path(), "out");

    let failure = failed_periodic_backup_that_keeps_two_archives(&out);

    assert!(
        faulty.fs.hits.load(Ordering::Relaxed) > 0,
        "no page was read"
    );
    assert!(
        failure.contains("the backup stopped: pagetree: cannot"),
        "{failure}"
    );
}

#[test]
fn test_the_manifest_lists_a_bounded_number_of_skipped_ids() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let data = dir.path().join("data");
    open(&data);
    add("kept");
    let mut d = Map::from([("id".to_string(), Value::String("kept".to_string()))]);
    assert!(api::write_entity(b"other", &mut d).is_empty());
    let e = storage::engine().expect("the storage engine is not open");
    e.update(|tx| {
        for n in 0..1001 {
            let id = format!("d{n:04}");
            tx.put_bytes(ITEMS, id.as_bytes(), b"{broken".to_vec(), None)?;
        }
        tx.put_bytes(b"other", b"a\xffb", b"{broken".to_vec(), None)
    })
    .unwrap_or_else(|err| panic!("the write failed: {err}"));
    let out = out(dir.path(), "out");

    let (_, manifest) = skipping(&out);

    let of = |name: &str| {
        manifest
            .skipped
            .iter()
            .find(|e| e.name.as_bytes() == name.as_bytes())
            .unwrap_or_else(|| panic!("no entry for {name}"))
    };
    assert_eq!(of("items").documents, 1001);
    assert_eq!(of("items").ids.len(), 1000);
    assert!(of("items").ids_truncated);
    assert_eq!(of("other").ids_percent_encoded, vec!["a%FFb".to_string()]);
    assert!(of("other").ids.is_empty());
    assert!(!of("other").ids_truncated);
    assert!(manifest.entities.iter().all(|e| e.ids.is_empty()));
    let _ = storage::close();
}

#[test]
fn test_disk_errors_are_no_longer_retried_after_twenty() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let data = dir.path().join("data");
    let faulty = Faulty::new();
    open(&data);
    for n in 0..40 {
        add(&format!("d{n:02}"));
    }
    reopen(&data);
    faulty.fs.fault(Rule {
        folder: LOG_FOLDER,
        file: None,
        from: 0,
        to: u64::MAX,
        errno: libc::EIO,
        left: usize::MAX,
    });
    let out = out(dir.path(), "out");

    let (_, manifest) = skipping(&out);

    assert_eq!(manifest.skipped[0].documents, 40);
    let hits = faulty.fs.hits.load(Ordering::Relaxed);
    assert!(hits <= 100, "{hits} reads");
}

#[test]
fn test_a_disk_error_is_told_apart_from_the_other_errors() {
    let _serial = crate::serial();
    for (errno, disk) in [(libc::EIO, true), (libc::EACCES, false)] {
        let dir = TempDir::new();
        let data = dir.path().join("data");
        let faulty = Faulty::new();
        three_documents(&data);
        faulty.fs.fault(broken(&data, "d2", errno, usize::MAX));
        let out = out(dir.path(), "out");
        let target = out.to_string_lossy().into_owned();

        let err =
            cmd::run_backup(&["--output", target.as_str()]).expect_err("the backup was written");

        let stopped = err
            .downcast_ref::<backup::ReadStoppedError>()
            .unwrap_or_else(|| panic!("{err}"));
        assert_eq!(stopped.disk, disk, "{err}");
    }
}

#[test]
fn test_an_unreadable_schema_is_listed() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let data = dir.path().join("data");
    let faulty = Faulty::new();
    open(&data);
    add("d1");
    let fields = Map::from([(
        "needle-schema".to_string(),
        Value::String("string".to_string()),
    )]);
    api::update_entity_schema(ITEMS, &fields);
    reopen(&data);
    faulty
        .fs
        .fault(broken(&data, "schema", libc::EIO, usize::MAX));
    let out = out(dir.path(), "out");

    let (_, manifest) = skipping(&out);

    assert_eq!(
        listed(&manifest),
        vec![(SCHEMA_ENTITY.to_string(), 1, vec!["items".to_string()])]
    );
}

#[test]
fn test_the_command_names_what_a_removed_segment_takes_away() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let data = dir.path().join("data");
    open(&data);
    add("first");
    reopen(&data);
    let _ = storage::close();
    let e = ariane::open(ariane::Options {
        folder: data.clone(),
        shards: 4,
        durability: journal::Mode::Write,
        segment_size: 4 << 10,
        background: false,
        ..ariane::Options::default()
    })
    .unwrap_or_else(|err| panic!("{err}"));
    for n in 0..12 {
        let id = format!("d{n:02}");
        let body = format!(
            r#"{{"id":"{id}","v":"{}{}"}}"#,
            value_of(&id),
            "x".repeat(1500)
        );
        e.update(|tx| tx.put_bytes(ITEMS, id.as_bytes(), body.clone().into_bytes(), None))
            .unwrap_or_else(|err| panic!("the write failed: {err}"));
    }
    e.checkpoint()
        .unwrap_or_else(|err| panic!("the checkpoint failed: {err}"));
    e.close()
        .unwrap_or_else(|err| panic!("cannot close the engine: {err}"));
    let (segment, _) = place(&data, "d04");
    std::fs::remove_file(&segment).unwrap_or_else(|err| panic!("cannot remove: {err}"));
    let config = write_config(dir.path(), &data, free_port());
    let out = out(dir.path(), "out");
    let target = out.to_string_lossy().into_owned();

    let (code, text) = run_binary(&config, &["backup", "--output", &target]);
    assert_eq!(code, Some(1), "{text}");
    assert!(text.contains("a log segment is missing"), "{text}");
    assert_eq!(files(&out), 0);

    let (code, text) = run_binary(
        &config,
        &["backup", "--output", &target, "--skip-unreadable"],
    );
    assert_eq!(code, Some(3), "{text}");
    assert_eq!(files(&out), 1);

    let archive = std::fs::read_dir(&out)
        .unwrap_or_else(|err| panic!("cannot read the folder: {err}"))
        .filter_map(Result::ok)
        .map(|entry| entry.path().to_string_lossy().into_owned())
        .next()
        .unwrap_or_default();
    let (_, text) = run_binary(&config, &["restore", &archive]);
    assert!(text.contains(r#""items": "d04""#), "{text}");
}

#[test]
fn test_an_unreadable_admin_is_named_and_not_created_again() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let data = dir.path().join("data");
    open(&data);
    security::init_admin_user_if_not_exists()
        .unwrap_or_else(|err| panic!("cannot create the default admin: {err}"));
    let e = storage::engine().expect("the storage engine is not open");
    let users = security::USER_ENTITY.as_bytes();
    e.update(|tx| tx.put_bytes(users, b"admin", b"{broken".to_vec(), None))
        .unwrap_or_else(|err| panic!("the write failed: {err}"));
    let _ = storage::close();
    let config = write_config(dir.path(), &data, free_port());
    let out = out(dir.path(), "out");
    let target = out.to_string_lossy().into_owned();

    let (code, text) = run_binary(
        &config,
        &["backup", "--output", &target, "--skip-unreadable"],
    );

    assert_eq!(code, Some(3), "{text}");
    open(&data);
    let e = storage::engine().expect("the storage engine is not open");
    let stored = e
        .snapshot(users)
        .get(b"admin")
        .map(|d| d.bytes().map(|raw| raw.to_vec()).unwrap_or_default());
    assert_eq!(stored, Some(b"{broken".to_vec()));
    let _ = storage::close();
}

fn wait_for_the_body(conn: &TcpStream) {
    let mut seen = [0u8; 4096];
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let n = conn
            .peek(&mut seen)
            .unwrap_or_else(|err| panic!("no response: {err}"));
        let head = seen[..n].windows(4).position(|w| w == b"\r\n\r\n");
        if head.is_some_and(|at| n > at + 4) {
            return;
        }
        assert!(Instant::now() < deadline, "no body was sent");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn fill_with_noise(documents: usize, size: usize) {
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    for n in 0..documents {
        let data: String = (0..size)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                char::from(b'!' + (state % 90) as u8)
            })
            .collect();
        let mut d = Map::from([
            ("id".to_string(), Value::String(format!("b{n:06}"))),
            ("data".to_string(), Value::String(data)),
        ]);
        assert!(api::write_entity(ITEMS, &mut d).is_empty());
    }
}

#[test]
fn test_a_client_that_stops_reading_a_backup_loses_it_after_the_write_window() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    open(&dir.path().join("data"));
    fill_with_noise(3000, 8000);
    let captured = Captured::default();
    log::set_output(Some(Box::new(captured.clone())), false);
    let _restore_log = RestoreLog;

    let mut cfg = ServerConfig::new(http_api::close_after_unread_body(boot::new_http_handler(
        boot::new_router(),
    )));
    cfg.header_received = Some(scaled_windows);
    let ln = bind_tcp4("127.0.0.1:0").unwrap_or_else(|err| panic!("{err}"));
    let addr = ln.local_addr().unwrap_or_else(|err| panic!("{err}"));
    let server = Server::new(cfg);
    let serving = server.clone();
    let thread = std::thread::spawn(move || serving.serve(ln));

    let mut conn = TcpStream::connect(addr).unwrap_or_else(|err| panic!("{err}"));
    let _ = conn.set_read_timeout(Some(Duration::from_secs(60)));
    let _ = conn.write_all(b"GET /api/backup HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    wait_for_the_body(&conn);
    let deadline = Instant::now() + Duration::from_secs(60);
    while !String::from_utf8_lossy(&captured.0.lock().unwrap_or_else(|e| e.into_inner()))
        .contains("msg=\"backup failed\"")
    {
        assert!(
            Instant::now() < deadline,
            "the server still waits for the client"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    let mut answer = Vec::new();
    let _ = conn.read_to_end(&mut answer);

    let head = answer.windows(4).position(|w| w == b"\r\n\r\n");
    let head = head.expect("no response head") + 4;
    assert!(answer.starts_with(b"HTTP/1.1 200"));
    let mut body = Vec::new();
    let _ = ChunkedReader::new(BufReader::with_capacity(64 << 10, &answer[head..]))
        .read_to_end(&mut body);
    assert!(
        backup::verify(&body[..]).is_err(),
        "the whole archive was still sent"
    );
    let _ = server.shutdown();
    let _ = thread.join();
    let _ = storage::close();
}

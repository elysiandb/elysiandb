use std::io::{ErrorKind, Read};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use elysiandb::acl;
use elysiandb::api;
use elysiandb::ariane::LOG_FOLDER;
use elysiandb::boot;
use elysiandb::durable::{DirEntry, File, Fs, FsError, OpenFlags, OsFs};
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::httpd::worker_limit;
use elysiandb::security::{self, BasicUser, Role};
use elysiandb::storage::{self, restoring};
use elysiandb::sync::{Condvar, Mutex};

use crate::fresh_segment::logged_by;
use crate::hook::Setup;
use crate::long_transfers::{KeptStore, Running, reopen, store_with, write_document};
use crate::tempdir::TempDir;

const WRITES: usize = 200;
const PATIENCE: Duration = Duration::from_secs(60);

#[derive(Default)]
struct DiskState {
    held: bool,
    failing: bool,
    failing_once: bool,
    writes_held: bool,
    writes_failing: bool,
    failing_after_one: bool,
    synced: usize,
    failures: usize,
    blocked: usize,
    lost: Vec<Range>,
    rewritten: Vec<Range>,
}

#[derive(Clone)]
struct Range {
    path: PathBuf,
    start: u64,
    end: u64,
}

impl Range {
    fn covers(&self, other: &Range) -> bool {
        self.path == other.path && self.start <= other.start && other.end <= self.end
    }
}

#[derive(Default)]
struct Disk {
    state: Mutex<DiskState>,
    changed: Condvar,
}

impl Disk {
    fn pass(&self, path: &Path) -> Result<(), FsError> {
        let mut state = self.state.lock();
        while state.held && !state.failing_once {
            state.blocked += 1;
            state = self.changed.wait(state);
            state.blocked -= 1;
        }
        if state.failing_once {
            state.failing_once = false;
            state.held = true;
        } else if !state.failing {
            state.synced += 1;
            state.failing = std::mem::take(&mut state.failing_after_one);
            return Ok(());
        }
        state.failures += 1;
        Err(FsError::new(
            "sync",
            path,
            std::io::Error::from_raw_os_error(libc::EIO),
        ))
    }

    fn fail_once_then_hold(&self) {
        let mut state = self.state.lock();
        state.held = false;
        state.failing_once = true;
        drop(state);
        self.changed.notify_all();
    }

    fn holds_a_sync_after_a_failure(&self) -> bool {
        let state = self.state.lock();
        state.failures > 0 && state.blocked > 0
    }

    fn lost_bytes_were_written_again(&self) -> bool {
        let state = self.state.lock();
        !state.lost.is_empty()
            && state
                .lost
                .iter()
                .all(|lost| state.rewritten.iter().any(|again| again.covers(lost)))
    }

    fn pass_write(&self, path: &Path) -> Result<(), FsError> {
        let mut state = self.state.lock();
        while state.writes_held {
            state = self.changed.wait(state);
        }
        if !state.writes_failing {
            return Ok(());
        }
        Err(FsError::new(
            "write",
            path,
            std::io::Error::from_raw_os_error(libc::EIO),
        ))
    }

    fn set_writes(&self, held: bool, failing: bool) {
        let mut state = self.state.lock();
        state.writes_held = held;
        state.writes_failing = failing;
        drop(state);
        self.changed.notify_all();
    }

    fn set(&self, held: bool, failing: bool) {
        let mut state = self.state.lock();
        state.held = held;
        state.failing = failing;
        drop(state);
        self.changed.notify_all();
    }

    fn fail_after_one_more_sync(&self) {
        let mut state = self.state.lock();
        state.held = false;
        state.failing_after_one = true;
        drop(state);
        self.changed.notify_all();
    }

    fn synced(&self) -> usize {
        self.state.lock().synced
    }

    fn failures(&self) -> usize {
        self.state.lock().failures
    }
}

struct Hold(Arc<Disk>);

impl Hold {
    fn new(disk: &Arc<Disk>) -> Hold {
        disk.set(true, false);
        Hold(disk.clone())
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        self.0.set(false, false);
    }
}

struct WriteHold(Arc<Disk>);

impl WriteHold {
    fn new(disk: &Arc<Disk>) -> WriteHold {
        disk.set_writes(true, false);
        WriteHold(disk.clone())
    }
}

impl Drop for WriteHold {
    fn drop(&mut self) {
        self.0.set_writes(false, false);
    }
}

struct HeldFs(Arc<Disk>);

impl Fs for HeldFs {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        let file = OsFs.open_file(path, flags, mode)?;
        let log = path
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name == LOG_FOLDER);
        if !log {
            return Ok(file);
        }
        Ok(Arc::new(HeldFile {
            file,
            disk: self.0.clone(),
            path: path.to_path_buf(),
            unsynced: Mutex::default(),
        }))
    }

    fn remove(&self, path: &Path) -> Result<(), FsError> {
        OsFs.remove(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<(), FsError> {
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

struct HeldFile {
    file: Arc<dyn File>,
    disk: Arc<Disk>,
    path: PathBuf,
    unsynced: Mutex<Vec<(u64, Vec<u8>, u64)>>,
}

impl HeldFile {
    fn range(&self, off: u64, len: usize) -> Range {
        Range {
            path: self.path.clone(),
            start: off,
            end: off + len as u64,
        }
    }
}

impl File for HeldFile {
    fn read_at(&self, buf: &mut [u8], off: u64) -> (usize, Option<FsError>) {
        self.file.read_at(buf, off)
    }

    fn write_at(&self, buf: &[u8], off: u64) -> (usize, Option<FsError>) {
        let size = self.file.size().expect("the size of the log");
        let mut before = vec![0; buf.len()];
        let (read, _) = self.file.read_at(&mut before, off);
        before.truncate(read);
        self.unsynced.lock().push((off, before, size));
        if let Err(err) = self.disk.pass_write(&self.path) {
            return (0, Some(err));
        }
        let mut state = self.disk.state.lock();
        if state.failures > 0 {
            state.rewritten.push(self.range(off, buf.len()));
        }
        drop(state);
        self.file.write_at(buf, off)
    }

    fn sync(&self) -> Result<(), FsError> {
        if let Err(err) = self.disk.pass(&self.path) {
            let lost = std::mem::take(&mut *self.unsynced.lock());
            let written = lost
                .iter()
                .map(|(off, before, _)| self.range(*off, before.len()));
            self.disk.state.lock().lost.extend(written);
            for (off, before, size) in lost.into_iter().rev() {
                assert!(self.file.write_at(&before, off).1.is_none());
                if self.file.size().expect("the size of the log") > size {
                    self.file.truncate(size).expect("the log cut back");
                }
            }
            return Err(err);
        }
        self.unsynced.lock().clear();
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

struct Served {
    running: Running,
    disk: Arc<Disk>,
    _store: KeptStore,
    _setup: Setup,
}

fn served(durability: &str, segment_size: Option<i64>) -> Served {
    served_as(durability, segment_size, false, -1, false)
}

fn served_as(
    durability: &str,
    segment_size: Option<i64>,
    users: bool,
    queue_timeout_ms: i64,
    schema: bool,
) -> Served {
    let setup = crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = false;
        cfg.api.schema.enabled = schema;
        cfg.security.authentication.enabled = users;
        cfg.security.authentication.mode = "user".to_string();
        cfg.store.durability = durability.to_string();
        cfg.store.crash_recovery.enabled = Some(durability == "write");
        cfg.server.http.queue_timeout_ms = queue_timeout_ms;
        cfg.server.http.max_request_body_mb = 32;
    });
    let disk = Arc::new(Disk::default());
    let fs = disk.clone();
    let store = store_with(|hooks| {
        hooks.fs = Some(Arc::new(HeldFs(fs)));
        hooks.segment_size = segment_size;
    });
    write_document("seed", "kept".to_string());
    if users {
        security::write_key("0123456789abcdef".repeat(64).as_bytes()).expect("users key");
        security::create_basic_user(&BasicUser {
            username: b"admin".to_vec(),
            password: b"password-one".to_vec(),
            role: Role::admin(),
        })
        .expect("account");
    }
    Served {
        running: Running::serve(boot::new_http_server()),
        disk,
        _store: store,
        _setup: setup,
    }
}

fn wait_for(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        thread::sleep(Duration::from_millis(5));
    }
}

fn parked(s: &Served, count: usize) {
    wait_for("the writes were not all parked", || {
        s.running.server.parked_answers().0 == count
    });
}

fn settled(s: &Served) {
    wait_for("answers or connections were left behind", || {
        s.running.server.parked_answers() == (0, 0) && s.running.server.open_connections() == 0
    });
}

fn text(method: &str, path: &str, body: &str, connection: &str) -> String {
    format!(
        "{method} {path} HTTP/1.1\r\nHost: h\r\nConnection: {connection}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

fn send(s: &Served, method: &str, path: &str, body: &str) -> TcpStream {
    s.running.send(text(method, path, body, "close").as_bytes())
}

fn crash_and_restart(s: Served) -> (KeptStore, Setup) {
    let Served {
        running,
        _store,
        _setup,
        ..
    } = s;
    drop(running);
    storage::engine().expect("the engine").abandon();
    reopen();
    (_store, _setup)
}

fn answer(conn: &mut TcpStream) -> String {
    let mut got = String::new();
    conn.read_to_string(&mut got).expect("an answer");
    got
}

fn status(conn: &mut TcpStream) -> String {
    answer(conn).lines().next().unwrap_or_default().to_string()
}

fn unanswered(conn: &TcpStream) -> bool {
    conn.set_nonblocking(true).expect("nonblocking");
    let waiting = matches!(conn.peek(&mut [0]), Err(e) if e.kind() == ErrorKind::WouldBlock);
    conn.set_nonblocking(false).expect("blocking");
    waiting
}

fn comparable(answer: &str) -> String {
    answer
        .split("\r\n")
        .filter(|line| !line.starts_with("Date: ") && !line.starts_with("X-Request-Id: "))
        .collect::<Vec<_>>()
        .join("\r\n")
}

#[test]
fn test_reads_pass_while_many_writes_wait_for_the_disk() {
    let s = served("fsync", None);
    let hold = Hold::new(&s.disk);
    let mut writes: Vec<TcpStream> = (0..WRITES)
        .map(|id| send(&s, "POST", "/api/items", &format!(r#"{{"id":"w{id}"}}"#)))
        .collect();
    parked(&s, WRITES);

    let got = answer(&mut s.running.get("/api/items/seed"));
    assert!(got.starts_with("HTTP/1.1 200 OK"), "{got}");
    assert!(
        writes.iter().all(unanswered),
        "a write was answered before the disk had it"
    );

    drop(hold);
    for write in &mut writes {
        assert_eq!(status(write), "HTTP/1.1 200 OK");
    }
    settled(&s);
}

#[test]
fn test_every_write_route_answers_once_the_disk_has_it() {
    let s = served("fsync", None);
    assert_eq!(
        status(&mut send(&s, "PUT", "/kv/old", "v")),
        "HTTP/1.1 204 No Content"
    );
    write_document("d1", "kept".to_string());
    write_document("d2", "kept".to_string());
    let begun = answer(&mut send(&s, "POST", "/api/tx/begin", ""));
    let transaction = begun
        .split(r#""transaction_id":""#)
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .expect("a transaction")
        .to_string();
    let added = format!("/api/tx/{transaction}/entity/items");
    assert_eq!(
        status(&mut send(&s, "POST", &added, r#"{"id":"t1"}"#)),
        "HTTP/1.1 200 OK"
    );

    let hold = Hold::new(&s.disk);
    let commit = format!("/api/tx/{transaction}/commit");
    let mut writes = [
        (send(&s, "PUT", "/kv/new", "v"), "HTTP/1.1 204 No Content"),
        (send(&s, "DELETE", "/kv/old", ""), "HTTP/1.1 204 No Content"),
        (
            send(&s, "POST", "/api/items", r#"{"id":"c1"}"#),
            "HTTP/1.1 200 OK",
        ),
        (
            send(&s, "PUT", "/api/items", r#"[{"id":"d1","v":1}]"#),
            "HTTP/1.1 200 OK",
        ),
        (
            send(&s, "PUT", "/api/items/d1", r#"{"v":2}"#),
            "HTTP/1.1 200 OK",
        ),
        (
            send(&s, "DELETE", "/api/items/d2", ""),
            "HTTP/1.1 204 No Content",
        ),
        (send(&s, "POST", &commit, ""), "HTTP/1.1 200 OK"),
    ];
    parked(&s, writes.len());
    assert!(writes.iter().all(|(conn, _)| unanswered(conn)));

    drop(hold);
    for (conn, expected) in &mut writes {
        assert_eq!(status(conn), *expected);
    }
    settled(&s);
}

#[test]
fn test_a_disk_repaired_in_time_answers_success() {
    let s = served("fsync", None);
    let hold = Hold::new(&s.disk);
    let mut writes: Vec<TcpStream> = (0..8)
        .map(|id| send(&s, "PUT", &format!("/kv/k{id}"), "v"))
        .collect();
    parked(&s, writes.len());

    s.disk.set(false, true);
    wait_for("the disk never failed", || s.disk.failures() > 0);
    s.disk.set(false, false);

    for write in &mut writes {
        assert_eq!(status(write), "HTTP/1.1 204 No Content");
    }
    drop(hold);
    settled(&s);
}

#[test]
fn test_keys_deleted_by_pattern_on_a_failing_disk_are_answered_once_and_stay_deleted() {
    let s = served("fsync", None);
    let keys: Vec<String> = (0..5).map(|id| format!("/kv/gone{id}")).collect();
    for key in &keys {
        assert_eq!(
            status(&mut send(&s, "PUT", key, "v")),
            "HTTP/1.1 204 No Content"
        );
    }

    let hold = Hold::new(&s.disk);
    let mut delete = send(&s, "DELETE", "/kv/gone*", "");
    parked(&s, 1);
    s.disk.set(false, true);
    let got = answer(&mut delete);
    assert!(got.starts_with("HTTP/1.1 503"), "{got}");
    assert_eq!(got.matches("HTTP/1.1").count(), 1, "{got}");

    drop(hold);
    wait_for("the log was not written once the disk was back", || {
        storage::write_refusal().is_none()
    });
    settled(&s);
    write_document("after", "kept".to_string());
    let _kept = crash_and_restart(s);
    for key in &keys {
        assert!(
            storage::get_by_key(key.trim_start_matches("/kv/").as_bytes()).is_err(),
            "{key} came back"
        );
    }
}

fn parked_keys(s: &Served) -> Vec<TcpStream> {
    let writes: Vec<TcpStream> = (0..5)
        .map(|id| send(s, "PUT", &format!("/kv/k{id}"), "v"))
        .collect();
    parked(s, writes.len());
    writes
}

#[test]
fn test_writes_confirmed_after_a_disk_that_lost_them_are_there_after_a_restart() {
    let s = served("fsync", None);
    let hold = Hold::new(&s.disk);
    let mut writes = parked_keys(&s);

    s.disk.fail_once_then_hold();
    wait_for("the log was not synced again", || {
        s.disk.holds_a_sync_after_a_failure()
    });
    assert!(
        s.disk.lost_bytes_were_written_again(),
        "the lost bytes were not written again before the next sync"
    );
    assert!(
        writes.iter().all(unanswered),
        "a write was answered before its bytes were synced again"
    );

    drop(hold);
    for write in &mut writes {
        assert_eq!(status(write), "HTTP/1.1 204 No Content");
    }
    settled(&s);

    let _kept = crash_and_restart(s);
    for id in 0..writes.len() {
        let key = format!("k{id}");
        assert!(storage::get_by_key(key.as_bytes()).is_ok(), "{key} is lost");
    }
}

#[test]
fn test_a_disk_back_too_late_never_answers_success() {
    let s = served("fsync", None);
    let hold = Hold::new(&s.disk);
    let mut writes = parked_keys(&s);

    s.disk.set(false, true);
    for write in &mut writes {
        let got = answer(write);
        assert!(got.starts_with("HTTP/1.1 503"), "{got}");
    }
    drop(hold);
    settled(&s);
}

#[test]
fn test_a_shutdown_while_the_disk_fails_never_answers_success() {
    let s = served("fsync", None);
    let hold = Hold::new(&s.disk);
    let mut writes = parked_keys(&s);

    s.disk.set(false, true);
    let server = s.running.server.clone();
    let stopping = thread::spawn(move || server.shutdown_with_timeout(PATIENCE));
    for write in &mut writes {
        let got = answer(write);
        assert!(got.starts_with("HTTP/1.1 503"), "{got}");
    }
    stopping
        .join()
        .expect("the shutdown")
        .expect("within its time");
    drop(hold);
    settled(&s);
}

#[test]
fn test_a_document_and_its_rights_survive_a_failing_disk_and_a_restart() {
    let s = served_as("fsync", None, true, -1, false);
    let account = r#"{"username":"admin","password":"password-one"}"#;
    let login = answer(&mut send(&s, "POST", "/api/security/login", account));
    let session = login
        .lines()
        .find_map(|line| line.strip_prefix("Set-Cookie: "))
        .and_then(|value| value.split(';').next())
        .expect("a session");
    let hold = Hold::new(&s.disk);
    let body = r#"{"id":"b1"}"#;
    let request = format!(
        "POST /api/books HTTP/1.1\r\nHost: h\r\nConnection: close\r\nCookie: {session}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let mut write = s.running.send(request.as_bytes());
    parked(&s, 1);

    s.disk.set(false, true);
    let got = answer(&mut write);
    assert!(got.starts_with("HTTP/1.1 503"), "{got}");
    drop(hold);
    settled(&s);
    wait_for("the log was not written once the disk was back", || {
        storage::write_refusal().is_none()
    });
    write_document("after", "kept".to_string());

    let present = || {
        assert!(api::read_entity_by_id(b"books", b"b1").is_some());
        let rights = acl::get_acl_entity_for_username(b"books", b"admin");
        assert!(matches!(rights, Ok(Some(_))));
    };
    present();
    let _kept = crash_and_restart(s);
    present();
}

#[test]
fn test_a_refused_write_is_answered_alike_parked_or_on_its_worker() {
    let s = served("fsync", None);
    let hold = Hold::new(&s.disk);
    let mut parked_write = send(&s, "PUT", "/kv/small", "v");
    parked(&s, 1);
    let mut on_worker = send(&s, "PUT", "/kv/big", &"x".repeat(17 << 20));
    wait_for("the large write did not reach a worker", || {
        s.running.server.path_view().serving == 2
    });
    assert_eq!(s.running.server.parked_answers().0, 1);

    s.disk.set(false, true);
    let first = answer(&mut parked_write);
    let second = answer(&mut on_worker);
    assert!(first.starts_with("HTTP/1.1 503"), "{first}");
    assert!(first.contains("\r\nRetry-After: 30\r\n"), "{first}");
    assert!(first.contains("\r\nX-Request-Id: "), "{first}");
    assert_eq!(comparable(&first), comparable(&second));

    drop(hold);
    settled(&s);
}

#[test]
fn test_a_journal_abandoned_under_parked_writes_answers_them() {
    let s = served("fsync", None);
    let hold = Hold::new(&s.disk);
    let mut key = send(&s, "PUT", "/kv/k", "v");
    let mut document = send(&s, "POST", "/api/items", r#"{"id":"gone"}"#);
    parked(&s, 2);

    let engine = storage::engine().expect("the engine");
    let abandoning = thread::spawn(move || engine.abandon());

    let got = answer(&mut key);
    assert!(got.starts_with("HTTP/1.1 400"), "{got}");
    assert!(got.ends_with("Failed to store key-value pair"), "{got}");
    assert!(got.contains("\r\nX-Request-Id: "), "{got}");
    let got = answer(&mut document);
    assert!(got.starts_with("HTTP/1.1 503"), "{got}");
    assert!(got.contains("server shutting down"), "{got}");

    drop(hold);
    abandoning.join().expect("the abandon");
    settled(&s);
}

#[test]
fn test_a_client_that_leaves_does_not_keep_its_parked_answer() {
    let s = served("fsync", None);
    let hold = Hold::new(&s.disk);
    let conn = send(&s, "PUT", "/kv/left", "v");
    parked(&s, 1);
    drop(conn);

    drop(hold);
    settled(&s);
    let got = answer(&mut s.running.get("/kv/left"));
    assert!(got.starts_with("HTTP/1.1 200 OK"), "{got}");
}

#[test]
fn test_a_request_sent_behind_a_parked_write_is_answered_after_it() {
    let s = served("fsync", None);
    let hold = Hold::new(&s.disk);
    let mut both = text("PUT", "/kv/first", "v", "keep-alive");
    both.push_str(&text("GET", "/kv/first", "", "close"));
    let mut conn = s.running.send(both.as_bytes());
    parked(&s, 1);
    assert!(unanswered(&conn));

    drop(hold);
    let got = answer(&mut conn);
    assert!(got.starts_with("HTTP/1.1 204 No Content"), "{got}");
    assert!(got.contains("HTTP/1.1 200 OK"), "{got}");
    settled(&s);
}

#[test]
fn test_a_large_parked_answer_reaches_a_client_that_reads_late() {
    let s = served("fsync", None);
    let hold = Hold::new(&s.disk);
    let text = "x".repeat(12 << 20);
    let document = format!(r#"{{"id":"big","text":"{text}"}}"#);
    let mut late = send(&s, "POST", "/api/items", &document);
    parked(&s, 1);
    drop(hold);
    wait_for("the answer was not left for the client to read", || {
        s.running.server.path_view().writing == 1
    });
    assert_eq!(s.running.server.parked_answers(), (0, 0));

    let mut small = send(&s, "PUT", "/kv/k", "v");
    assert_eq!(status(&mut small), "HTTP/1.1 204 No Content");
    let got = answer(&mut s.running.get("/api/items/seed"));
    assert!(got.starts_with("HTTP/1.1 200 OK"), "{got}");

    let got = answer(&mut late);
    assert!(got.starts_with("HTTP/1.1 200 OK"));
    assert!(
        got.contains(&text),
        "the answer was cut: {} bytes",
        got.len()
    );
    settled(&s);
}

fn typed(s: &Served) {
    for name in ["books", "games"] {
        let path = format!("/api/{name}");
        assert_eq!(
            status(&mut send(s, "POST", &path, r#"{"id":"d1"}"#)),
            "HTTP/1.1 200 OK"
        );
    }
}

#[test]
fn test_type_changes_are_answered_and_audited_once_the_disk_has_them() {
    let s = served_as("fsync", None, false, -1, true);
    typed(&s);
    let fields = r#"{"fields":{}}"#;
    let audits = [
        "entity type created",
        "schema changed",
        "entities destroyed",
    ];
    let mut held = None;
    let before = logged_by(|| {
        let hold = Hold::new(&s.disk);
        let writes = [
            (
                send(&s, "POST", "/api/films/create", fields),
                "HTTP/1.1 200 OK",
            ),
            (
                send(&s, "PUT", "/api/games/schema", fields),
                "HTTP/1.1 200 OK",
            ),
            (
                send(&s, "DELETE", "/api/books", ""),
                "HTTP/1.1 204 No Content",
            ),
        ];
        parked(&s, writes.len());
        assert!(writes.iter().all(|(conn, _)| unanswered(conn)));
        held = Some((hold, writes));
    });
    for audit in audits {
        assert!(!before.contains(audit), "audited before the disk: {before}");
    }

    let after = logged_by(|| {
        let (hold, mut writes) = held.take().expect("the writes");
        drop(hold);
        for (conn, expected) in &mut writes {
            assert_eq!(status(conn), *expected);
        }
    });
    for audit in audits {
        assert_eq!(after.matches(audit).count(), 1, "{audit}: {after}");
    }
    settled(&s);
}

#[test]
fn test_a_type_change_refused_by_the_disk_is_not_audited() {
    let s = served_as("fsync", None, false, -1, true);
    typed(&s);
    let lines = logged_by(|| {
        let hold = Hold::new(&s.disk);
        let mut write = send(&s, "DELETE", "/api/books", "");
        parked(&s, 1);
        s.disk.set(false, true);
        let got = answer(&mut write);
        assert!(got.starts_with("HTTP/1.1 503"), "{got}");
        drop(hold);
    });
    assert!(!lines.contains("entities destroyed"), "{lines}");
    settled(&s);
}

#[test]
fn test_without_schemas_a_document_named_schema_is_an_ordinary_write() {
    let s = served("fsync", None);
    typed(&s);
    assert_eq!(
        status(&mut send(&s, "POST", "/api/books", r#"{"id":"schema"}"#)),
        "HTTP/1.1 200 OK"
    );
    let lines = logged_by(|| {
        let hold = Hold::new(&s.disk);
        let mut write = send(&s, "PUT", "/api/books/schema", r#"{"v":1}"#);
        parked(&s, 1);
        drop(hold);
        assert_eq!(status(&mut write), "HTTP/1.1 200 OK");
    });
    assert!(!lines.contains("schema changed"), "{lines}");
    settled(&s);
}

fn created_by_an_admin(s: &Served) -> TcpStream {
    let conn = create_as_an_admin(s, r#"{"fields":{}}"#);
    parked(s, 1);
    conn
}

fn create_as_an_admin(s: &Served, body: &str) -> TcpStream {
    let session = admin_session(s);
    send_as(s, &session, "POST", "/api/films/create", body)
}

fn admin_session(s: &Served) -> String {
    let account = r#"{"username":"admin","password":"password-one"}"#;
    let login = answer(&mut send(s, "POST", "/api/security/login", account));
    login
        .lines()
        .find_map(|line| line.strip_prefix("Set-Cookie: "))
        .and_then(|value| value.split(';').next())
        .expect("a session")
        .to_string()
}

fn send_as(s: &Served, session: &str, method: &str, path: &str, body: &str) -> TcpStream {
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: h\r\nConnection: close\r\nCookie: {session}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    s.running.send(request.as_bytes())
}

#[test]
fn test_creating_a_type_with_its_rights_costs_at_most_two_syncs() {
    let s = served_as("fsync", None, true, -1, true);
    let hold = Hold::new(&s.disk);
    let before = s.disk.synced();
    let mut write = created_by_an_admin(&s);
    drop(hold);
    assert_eq!(status(&mut write), "HTTP/1.1 200 OK");
    let syncs = s.disk.synced() - before;
    assert!(syncs <= 2, "{syncs} syncs");
    settled(&s);
}

#[test]
fn test_a_type_on_the_disk_is_audited_even_if_its_rights_are_not() {
    let s = served_as("fsync", None, true, -1, true);
    let lines = logged_by(|| {
        let hold = Hold::new(&s.disk);
        let mut write = created_by_an_admin(&s);
        s.disk.fail_after_one_more_sync();
        let got = answer(&mut write);
        assert!(got.starts_with("HTTP/1.1 "), "{got}");
        drop(hold);
    });
    assert_eq!(lines.matches("entity type created").count(), 1, "{lines}");
    settled(&s);
}

#[test]
fn test_a_type_written_on_its_worker_is_audited_even_if_its_rights_are_not_stored() {
    let s = served_as("fsync", None, true, -1, true);
    let body = format!(
        r#"{{"fields":{{"{}":{{"type":"string"}}}}}}"#,
        "f".repeat(17 << 20)
    );
    let lines = logged_by(|| {
        s.disk.fail_after_one_more_sync();
        let got = answer(&mut create_as_an_admin(&s, &body));
        assert!(
            got.starts_with("HTTP/1.1 503"),
            "{}",
            &got[..got.len().min(200)]
        );
        s.disk.set(false, false);
    });
    assert_eq!(
        lines.matches("entity type created").count(),
        1,
        "{} bytes of log lines",
        lines.len()
    );
    settled(&s);
}

#[test]
fn test_a_type_change_is_audited_when_its_client_has_left() {
    let s = served_as("fsync", None, false, -1, true);
    typed(&s);
    let lines = logged_by(|| {
        let hold = Hold::new(&s.disk);
        let write = send(&s, "DELETE", "/api/books", "");
        parked(&s, 1);
        drop(write);
        drop(hold);
        settled(&s);
    });
    assert_eq!(lines.matches("entities destroyed").count(), 1, "{lines}");
}

#[test]
fn test_a_type_change_is_audited_when_the_server_is_stopping() {
    let s = served_as("fsync", None, false, -1, true);
    typed(&s);
    let lines = logged_by(|| {
        let hold = Hold::new(&s.disk);
        let mut write = send(&s, "DELETE", "/api/books", "");
        parked(&s, 1);
        let server = s.running.server.clone();
        let stopping = thread::spawn(move || server.shutdown_with_timeout(PATIENCE));
        drop(hold);
        assert_eq!(status(&mut write), "HTTP/1.1 204 No Content");
        stopping
            .join()
            .expect("the shutdown")
            .expect("within its time");
    });
    assert_eq!(lines.matches("entities destroyed").count(), 1, "{lines}");
}

#[test]
fn test_no_write_is_refused_with_many_writers_on_a_held_disk() {
    let budget = crate::boot::connection_budget();
    assert!(budget >= 1000, "only {budget} connections may be opened");
    for writers in [200, 1000] {
        let s = served_as("fsync", None, false, 0, false);
        let hold = Hold::new(&s.disk);
        let mut writes: Vec<TcpStream> = (0..writers)
            .map(|id| send(&s, "PUT", &format!("/kv/k{id}"), "v"))
            .collect();
        parked(&s, writers);

        drop(hold);
        for write in &mut writes {
            assert_eq!(
                status(write),
                "HTTP/1.1 204 No Content",
                "{writers} writers"
            );
        }
        settled(&s);
    }
}

const MIGRATION: &str = r#"[{"set":{"moved":1}}]"#;

#[test]
fn test_writes_past_the_write_limit_wait_their_turn_while_reads_pass() {
    let s = served_as("fsync", None, false, 2_000, false);
    let long = worker_limit() / 2;
    let short = worker_limit() * 3 / 4 - long;
    for id in 0..long {
        let mut document = Map::from([("id".to_string(), Value::String("d".to_string()))]);
        assert!(api::write_entity(format!("gone{id}").as_bytes(), &mut document).is_empty());
    }
    let hold = Hold::new(&s.disk);
    let mut kept: Vec<TcpStream> = (0..long)
        .map(|id| send(&s, "POST", &format!("/api/gone{id}/migrate"), MIGRATION))
        .collect();
    wait_for("the migrations did not take their places", || {
        s.running.server.path_view().serving == long as i64
    });
    wait_for("the log is not held", || s.disk.state.lock().blocked > 0);
    let mut large = send(&s, "PUT", "/kv/large", &"x".repeat(17 << 20));
    wait_for("the large write is not in the log", || {
        storage::get_by_key(b"large").is_ok()
    });
    let mut small: Vec<TcpStream> = (1..short)
        .map(|id| send(&s, "PUT", &format!("/kv/k{id}"), "v"))
        .collect();
    wait_for("the writes did not take every place", || {
        s.running.server.path_view().serving == (long + short) as i64
    });

    assert_eq!(s.running.server.parked_answers().0, 0);

    let mut both = text("GET", "/api/items/seed", "", "keep-alive");
    both.push_str(&text("PUT", "/kv/behind", "v", "close"));
    let mut behind = s.running.send(both.as_bytes());
    wait_for("the read was not answered", || !unanswered(&behind));

    let mut late = send(&s, "PUT", "/kv/late", "v");
    let got = answer(&mut s.running.get("/api/items/seed"));
    assert!(got.starts_with("HTTP/1.1 200 OK"), "{got}");
    assert_eq!(status(&mut late), "HTTP/1.1 503 Service Unavailable");
    assert!(
        storage::get_by_key(b"behind").is_err(),
        "a write behind a read ran past the limit"
    );

    drop(hold);
    for write in &mut kept {
        assert_eq!(status(write), "HTTP/1.1 200 OK");
    }
    assert_eq!(status(&mut large), "HTTP/1.1 204 No Content");
    for write in &mut small {
        assert_eq!(status(write), "HTTP/1.1 204 No Content");
    }
    let got = answer(&mut behind);
    assert!(got.contains("HTTP/1.1 204 No Content"), "{got}");
    settled(&s);
}

#[test]
fn test_a_long_write_sent_behind_a_short_one_waits_for_its_own_place() {
    let s = served("fsync", None);
    let most = worker_limit() / 2;
    for id in 0..=most {
        let mut document = Map::from([("id".to_string(), Value::String("d".to_string()))]);
        assert!(api::write_entity(format!("gone{id}").as_bytes(), &mut document).is_empty());
    }
    let hold = Hold::new(&s.disk);
    let change = r#"[{"set":{"moved":1}}]"#;
    let mut kept: Vec<TcpStream> = (0..most)
        .map(|id| send(&s, "POST", &format!("/api/gone{id}/migrate"), change))
        .collect();
    wait_for("the migrations did not take their places", || {
        s.running.server.path_view().serving == most as i64
    });

    let mut both = text("PUT", "/api/items", "{", "keep-alive");
    both.push_str(&text(
        "POST",
        &format!("/api/gone{most}/migrate"),
        change,
        "close",
    ));
    let mut behind = s.running.send(both.as_bytes());
    wait_for("the write before it was not answered", || {
        !unanswered(&behind)
    });
    wait_for("the migration behind it did not queue", || {
        let view = s.running.server.path_view();
        view.serving == most as i64 && view.queued == 1
    });

    drop(hold);
    for write in &mut kept {
        assert_eq!(status(write), "HTTP/1.1 200 OK");
    }
    let got = answer(&mut behind);
    assert!(got.contains("HTTP/1.1 400 Bad Request"), "{got}");
    assert!(got.contains("HTTP/1.1 200 OK"), "{got}");
    settled(&s);
}

#[test]
fn test_as_many_long_writes_as_workers_wait_their_turn_without_a_time_limit() {
    let s = served_as("fsync", None, false, 500, false);
    let workers = worker_limit();
    let running = workers / 2;
    for id in 0..=workers {
        let mut document = Map::from([("id".to_string(), Value::String("d".to_string()))]);
        assert!(api::write_entity(format!("gone{id}").as_bytes(), &mut document).is_empty());
    }
    let hold = Hold::new(&s.disk);
    let change = r#"[{"set":{"moved":1}}]"#;
    let migrate = |id: usize| send(&s, "POST", &format!("/api/gone{id}/migrate"), change);
    let mut kept: Vec<TcpStream> = (0..workers).map(migrate).collect();
    wait_for("the migrations did not take their places", || {
        let view = s.running.server.path_view();
        view.serving == running as i64 && view.queued == (workers - running) as i64
    });
    let mut small = send(&s, "PUT", "/kv/small", "v");
    parked(&s, 1);

    thread::sleep(Duration::from_millis(1500));
    assert!(
        kept.iter().all(unanswered),
        "a waiting migration was refused"
    );
    let mut over = migrate(workers);
    assert_eq!(status(&mut over), "HTTP/1.1 503 Service Unavailable");

    let server = s.running.server.clone();
    let stopping = thread::spawn(move || server.shutdown_with_timeout(PATIENCE));
    thread::sleep(Duration::from_millis(200));
    assert!(!stopping.is_finished(), "the shutdown did not wait");

    drop(hold);
    for write in &mut kept {
        assert_eq!(status(write), "HTTP/1.1 200 OK");
    }
    assert_eq!(status(&mut small), "HTTP/1.1 204 No Content");
    stopping
        .join()
        .expect("the shutdown")
        .expect("within its time");
    settled(&s);
}

#[test]
fn test_a_password_change_does_not_wait_for_the_long_writes() {
    let s = served_as("fsync", None, true, -1, false);
    let running = worker_limit() / 2;
    for id in 0..running {
        let mut document = Map::from([("id".to_string(), Value::String("d".to_string()))]);
        assert!(api::write_entity(format!("gone{id}").as_bytes(), &mut document).is_empty());
    }
    let session = admin_session(&s);
    let hold = Hold::new(&s.disk);
    let change = r#"[{"set":{"moved":1}}]"#;
    let mut kept: Vec<TcpStream> = (0..running)
        .map(|id| {
            let path = format!("/api/gone{id}/migrate");
            send_as(&s, &session, "POST", &path, change)
        })
        .collect();
    wait_for("the migrations did not take their places", || {
        s.running.server.path_view().serving == running as i64
    });

    let path = "/api/security/user/admin/password";
    let new = r#"{"password":"password-two"}"#;
    let mut password = send_as(&s, &session, "PUT", path, new);
    wait_for("the password change waited for the migrations", || {
        let view = s.running.server.path_view();
        view.serving == running as i64 + 1 && view.queued == 0
    });

    drop(hold);
    assert_eq!(status(&mut password), "HTTP/1.1 200 OK");
    for write in &mut kept {
        assert_eq!(status(write), "HTTP/1.1 200 OK");
    }
    settled(&s);
}

#[test]
fn test_writes_past_the_unwritten_limit_wait_on_their_workers() {
    let s = served("fsync", None);
    let hold = Hold::new(&s.disk);
    let body = "x".repeat(2 << 20);
    let mut writes: Vec<TcpStream> = (0..12)
        .map(|id| send(&s, "PUT", &format!("/kv/k{id}"), &body))
        .collect();
    wait_for("the writes did not all reach a worker", || {
        s.running.server.path_view().serving == writes.len() as i64
    });
    wait_for("no write was parked", || {
        s.running.server.parked_answers().0 > 0
    });
    assert!(s.running.server.parked_answers().0 < writes.len());

    drop(hold);
    for write in &mut writes {
        assert_eq!(status(write), "HTTP/1.1 204 No Content");
    }
    settled(&s);
}

#[test]
fn test_a_shutdown_waits_for_the_parked_answers() {
    let s = served("fsync", None);
    let hold = Hold::new(&s.disk);
    let mut writes: Vec<TcpStream> = (0..8)
        .map(|id| send(&s, "PUT", &format!("/kv/k{id}"), "v"))
        .collect();
    parked(&s, writes.len());

    let server = s.running.server.clone();
    let stopping = thread::spawn(move || server.shutdown_with_timeout(PATIENCE));
    thread::sleep(Duration::from_millis(200));
    assert!(!stopping.is_finished(), "the shutdown did not wait");

    drop(hold);
    for write in &mut writes {
        assert_eq!(status(write), "HTTP/1.1 204 No Content");
    }
    stopping
        .join()
        .expect("the shutdown")
        .expect("within its time");
    settled(&s);
}

#[test]
fn test_a_restore_waits_for_a_parked_write() {
    let s = served("fsync", None);
    let hold = Hold::new(&s.disk);
    let mut write = send(&s, "PUT", "/kv/k", "v");
    parked(&s, 1);

    let folder = TempDir::new();
    let before = restoring::set_write_wait(Duration::from_millis(200));
    let blocked = restoring::begin(folder.path().to_path_buf()).wait_for_writes(|| false);
    restoring::set_write_wait(before);
    assert!(!blocked, "a restore did not wait for a parked write");

    drop(hold);
    assert_eq!(status(&mut write), "HTTP/1.1 204 No Content");
    assert!(restoring::begin(folder.path().to_path_buf()).wait_for_writes(|| false));
    settled(&s);
}

#[test]
fn test_writes_parked_across_log_segments_are_all_answered() {
    let s = served("fsync", Some(1 << 20));
    let hold = Hold::new(&s.disk);
    let body = "x".repeat(100 << 10);
    let mut writes: Vec<TcpStream> = (0..40)
        .map(|id| send(&s, "PUT", &format!("/kv/k{id}"), &body))
        .collect();
    wait_for("the writes did not all reach a worker", || {
        s.running.server.path_view().serving == writes.len() as i64
    });

    drop(hold);
    for write in &mut writes {
        assert_eq!(status(write), "HTTP/1.1 204 No Content");
    }
    settled(&s);
}

#[test]
fn test_writes_answered_at_once_in_the_background_are_not_parked() {
    let s = served("background", None);
    let hold = Hold::new(&s.disk);
    let mut write = send(&s, "PUT", "/kv/k", "v");
    assert_eq!(status(&mut write), "HTTP/1.1 204 No Content");
    assert_eq!(s.running.server.parked_answers(), (0, 0));
    drop(hold);
}

#[test]
fn test_in_write_mode_an_answer_waits_for_the_log_to_be_written_and_reads_pass() {
    let s = served("write", None);
    let hold = WriteHold::new(&s.disk);
    let mut writes = parked_keys(&s);

    let got = answer(&mut s.running.get("/api/items/seed"));
    assert!(got.starts_with("HTTP/1.1 200 OK"), "{got}");
    assert!(
        writes.iter().all(unanswered),
        "a write was answered before the log had it"
    );

    drop(hold);
    for write in &mut writes {
        assert_eq!(status(write), "HTTP/1.1 204 No Content");
    }
    settled(&s);
}

#[test]
fn test_in_write_mode_a_write_the_log_refuses_is_answered_with_the_refusal() {
    let s = served("write", None);
    let hold = WriteHold::new(&s.disk);
    let mut write = send(&s, "PUT", "/kv/k", "v");
    parked(&s, 1);

    s.disk.set_writes(false, true);
    let got = answer(&mut write);
    assert!(got.starts_with("HTTP/1.1 503"), "{got}");
    assert!(got.contains("\r\nRetry-After: 30\r\n"), "{got}");
    assert!(got.contains("\r\nX-Request-Id: "), "{got}");

    drop(hold);
    settled(&s);
}

#[test]
fn test_a_request_that_waits_for_nothing_is_answered_while_the_disk_is_held() {
    let s = served("fsync", None);
    let hold = Hold::new(&s.disk);
    let mut missing = send(&s, "DELETE", "/kv/never", "");
    assert_eq!(status(&mut missing), "HTTP/1.1 204 No Content");
    drop(hold);
    settled(&s);
}

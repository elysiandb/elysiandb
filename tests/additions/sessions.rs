use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

use elysiandb::acl;
use elysiandb::api;
use elysiandb::backup;
use elysiandb::boot;
use elysiandb::durable::{self, DirEntry, Fs, FsError, OpenFlags, OsFs};
use elysiandb::globals;
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::gocompat::time::Time;
use elysiandb::httpd::{Request, RequestCtx};
use elysiandb::log;
use elysiandb::security::{self, BasicUser, Role, SecurityError, Session};
use elysiandb::storage;
use elysiandb::sync::Mutex;

const HOUR: Duration = Duration::from_secs(3600);
const GUARD: Duration = Duration::from_secs(20);
const PAUSE: Duration = Duration::from_millis(300);
const USERNAME: &str = "keeper";
const PASSWORD: &str = "keeper-password";
const OTHER: &str = "other";

const NOT_VALID: &str = "the sessions file is not valid, every session ends";
const NOT_SAVED: &str = "cannot save the sessions, a closed session can come back after a restart";
const NOT_SAVED_HINT: &str =
    "stop the server and delete sessions.json before the next start, all sessions will end";

struct Store {
    folder: PathBuf,
    _setup: crate::hook::Setup,
}

impl Store {
    fn file(&self) -> PathBuf {
        self.folder.join(security::SESSIONS_FILENAME)
    }

    fn temporary_file(&self) -> PathBuf {
        self.folder
            .join(format!("{}.tmp", security::SESSIONS_FILENAME))
    }

    fn stored_sessions(&self) -> Vec<Session> {
        match security::read_sessions_file(&self.file().to_string_lossy()) {
            Ok(sf) => sf.sessions.unwrap_or_default(),
            Err(err) => panic!("cannot read the sessions file: {err}"),
        }
    }

    fn holds(&self, s: &Session) -> bool {
        self.stored_sessions()
            .iter()
            .any(|stored| stored.token_hash == s.token_hash)
    }
}

fn setup() -> Store {
    let setup = crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = false;
        cfg.security.authentication.enabled = true;
        cfg.security.authentication.mode = "user".to_string();
    });
    security::reset_login_attempts();
    for name in [USERNAME, OTHER] {
        let user = BasicUser {
            username: name.as_bytes().to_vec(),
            password: PASSWORD.as_bytes().to_vec(),
            role: Role::admin(),
        };
        if let Err(err) = security::create_basic_user(&user) {
            panic!("cannot create {name}: {err}");
        }
    }
    let folder = match globals::config() {
        Some(cfg) => PathBuf::from(&cfg.store.folder),
        None => panic!("the configuration is not set"),
    };

    Store {
        folder,
        _setup: setup,
    }
}

fn restart() {
    let Some(cfg) = globals::config() else {
        panic!("the configuration is not set");
    };
    let mut next = (*cfg).clone();
    next.store.folder.push_str("/.");
    globals::set_config(Some(Arc::new(next)));
}

fn open_session(username: &str) -> Session {
    match security::create_session(username.as_bytes(), Role::admin(), HOUR) {
        Ok(s) => s,
        Err(err) => panic!("cannot create a session for {username}: {err}"),
    }
}

fn is_open(s: &Session) -> bool {
    matches!(security::get_session(s.id.as_bytes()), Ok(Some(_)))
}

fn call(method: &str, path: &str, body: &str, cookie: &str) -> u16 {
    let h = boot::new_http_handler(boot::new_router());
    let mut req = Request::new();
    req.header.set_method(method);
    req.set_request_uri(path);
    if !body.is_empty() {
        req.header.set_content_type("application/json");
        req.set_body_string(body);
    }
    if !cookie.is_empty() {
        req.header.set_cookie(security::SESSION_COOKIE_NAME, cookie);
    }
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    h(&mut ctx);

    ctx.response.status_code()
}

fn login() -> u16 {
    let body = format!(r#"{{"username":"{USERNAME}","password":"{PASSWORD}"}}"#);

    call("POST", "/api/security/login", &body, "")
}

fn me(s: &Session) -> u16 {
    call("GET", "/api/security/me", "", &s.id)
}

fn logout(s: &Session) -> u16 {
    call("POST", "/api/security/logout", "", &s.id)
}

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Captured {
    fn lines(&self, message: &str) -> Vec<String> {
        let message = format!("msg=\"{message}\"");

        String::from_utf8_lossy(&self.0.lock())
            .lines()
            .filter(|line| line.contains(&message))
            .map(str::to_string)
            .collect()
    }
}

struct RestoreLog;

impl Drop for RestoreLog {
    fn drop(&mut self) {
        log::set_output(None, false);
        let _ = log::configure(&log::Options::default());
    }
}

fn capture_log() -> (Captured, RestoreLog) {
    let captured = Captured::default();
    let _ = log::configure(&log::Options::default());
    log::set_output(Some(Box::new(captured.clone())), false);

    (captured, RestoreLog)
}

fn assert_line(line: &str, level: &str, message: &str, path: &str, hint: &str) {
    let start = format!("level={level} msg=\"{message}\" component=security path={path} err=");
    let Some((_, fields)) = line.split_once(&start) else {
        panic!("expected {start:?} in {line:?}");
    };
    let end = format!(" hint=\"{hint}\"");
    assert!(
        fields.ends_with(&end) && fields.len() > end.len(),
        "unexpected end of {line:?}"
    );
}

fn configured_file() -> String {
    match globals::config() {
        Some(cfg) => format!("{}/{}", cfg.store.folder, security::SESSIONS_FILENAME),
        None => panic!("the configuration is not set"),
    }
}

fn assert_not_valid_reported_once(captured: &Captured) {
    let lines = captured.lines(NOT_VALID);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_line(
        &lines[0],
        "WARN",
        NOT_VALID,
        &configured_file(),
        "log in again",
    );
}

fn assert_not_saved(captured: &Captured, times: usize) {
    let lines = captured.lines(NOT_SAVED);
    assert_eq!(lines.len(), times, "{lines:?}");
    for line in &lines {
        assert_line(line, "ERROR", NOT_SAVED, &configured_file(), NOT_SAVED_HINT);
    }
}

const INVALID: [&str; 4] = ["empty", "cut", "zeros", "not json"];

fn invalid_content(kind: &str, valid: &[u8]) -> Vec<u8> {
    match kind {
        "empty" => Vec::new(),
        "cut" => valid[..valid.len() / 2].to_vec(),
        "zeros" => vec![0; valid.len()],
        _ => br#"{"sessions":5}"#.to_vec(),
    }
}

#[test]
fn test_users_can_log_in_with_any_sessions_file() {
    for kind in INVALID {
        let store = setup();
        let old = open_session(USERNAME);
        let valid = fs::read(store.file()).unwrap_or_else(|err| panic!("{err}"));
        restart();
        assert_eq!(me(&old), 200, "{kind}: the intact file grants the session");

        let content = invalid_content(kind, &valid);
        fs::write(store.file(), &content).unwrap_or_else(|err| panic!("{err}"));
        restart();
        let (captured, _restore) = capture_log();

        assert_eq!(me(&old), 401, "{kind}: the old cookie");
        assert_eq!(me(&old), 401, "{kind}: the old cookie again");
        assert_eq!(security::active_session_count(), 0, "{kind}");
        assert_eq!(
            fs::read(store.file()).ok(),
            Some(content),
            "{kind}: reading does not change the file"
        );
        assert_eq!(login(), 200, "{kind}: log in");
        assert_eq!(store.stored_sessions().len(), 1, "{kind}: the new file");
        assert_eq!(me(&old), 401, "{kind}: the old cookie after the login");
        assert_not_valid_reported_once(&captured);
        assert_not_saved(&captured, 0);
    }
}

#[test]
fn test_account_changes_work_with_any_sessions_file() {
    type Change = fn() -> Result<(), SecurityError>;
    let changes: [(&str, Change); 3] = [
        ("password", || {
            security::change_user_password(OTHER.as_bytes(), b"another-password")
        }),
        ("role", || {
            security::change_user_role(OTHER.as_bytes(), b"user")
        }),
        ("delete", || security::delete_basic_user(OTHER.as_bytes())),
    ];

    for kind in INVALID {
        for (name, change) in changes {
            let store = setup();
            let content = invalid_content(kind, br#"{"sessions":[]}"#);
            fs::write(store.file(), &content).unwrap_or_else(|err| panic!("{err}"));
            let (captured, _restore) = capture_log();

            let changed = change();

            assert!(changed.is_ok(), "{kind}, {name}: {changed:?}");
            assert_eq!(
                security::basic_user_exists(OTHER.as_bytes()),
                name != "delete",
                "{kind}, {name}"
            );
            assert_not_valid_reported_once(&captured);
            assert_not_saved(&captured, 0);
        }
    }
}

#[test]
fn test_a_valid_or_absent_sessions_file_is_used_without_a_message() {
    let store = setup();
    let (captured, _restore) = capture_log();

    assert_eq!(security::active_session_count(), 0);
    let kept = open_session(USERNAME);
    restart();
    assert_eq!(me(&kept), 200);
    assert_eq!(login(), 200);
    assert_eq!(logout(&kept), 204);
    assert_eq!(me(&kept), 401);
    assert!(security::delete_user_sessions(OTHER.as_bytes()).is_ok());
    assert!(security::delete_all_sessions().is_ok());
    assert!(!store.file().exists());
    restart();
    assert_eq!(security::active_session_count(), 0);

    assert!(captured.lines(NOT_VALID).is_empty());
    assert_not_saved(&captured, 0);
}

#[test]
fn test_sessions_file_read_errors_are_returned() {
    let store = setup();
    fs::create_dir(store.file()).unwrap_or_else(|err| panic!("{err}"));
    let (captured, _restore) = capture_log();

    assert!(matches!(
        security::create_session(USERNAME.as_bytes(), Role::admin(), HOUR),
        Err(SecurityError::Fs(_))
    ));
    assert!(matches!(
        security::get_session(b"some-session"),
        Err(SecurityError::Fs(_))
    ));
    assert_eq!(login(), 500);
    assert!(captured.lines(NOT_VALID).is_empty());

    fs::remove_dir(store.file()).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(login(), 200);
}

#[test]
fn test_sessions_errors_are_logged() {
    let store = setup();
    fs::create_dir(store.file()).unwrap_or_else(|err| panic!("{err}"));
    let (captured, _restore) = capture_log();

    assert!(security::delete_session(b"some-session").is_err());
    assert!(security::delete_user_sessions(OTHER.as_bytes()).is_err());

    assert_not_saved(&captured, 2);
}

#[derive(Clone)]
struct TraceFs {
    folder: PathBuf,
    events: Arc<Mutex<Vec<String>>>,
    failing: Arc<Mutex<Option<&'static str>>>,
}

impl TraceFs {
    fn new(folder: &Path) -> TraceFs {
        TraceFs {
            folder: folder.to_path_buf(),
            events: Arc::default(),
            failing: Arc::default(),
        }
    }

    fn step(&self, op: &'static str, path: &Path) -> Result<(), FsError> {
        let name = if path == self.folder {
            "folder".to_string()
        } else {
            path.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        };
        let event = format!("{op} {name}");
        let fails = self.failing.lock().is_some_and(|f| f == op || f == event);
        self.events.lock().push(event);
        if fails {
            return Err(FsError::new(op, path, io::Error::other("injected failure")));
        }

        Ok(())
    }

    fn fail(&self, op: Option<&'static str>) {
        *self.failing.lock() = op;
    }

    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.events.lock())
    }
}

struct TraceFile {
    file: Arc<dyn durable::File>,
    path: PathBuf,
    trace: TraceFs,
}

impl durable::File for TraceFile {
    fn read_at(&self, buf: &mut [u8], off: u64) -> (usize, Option<FsError>) {
        self.file.read_at(buf, off)
    }

    fn write_at(&self, buf: &[u8], off: u64) -> (usize, Option<FsError>) {
        if let Err(err) = self.trace.step("write", &self.path) {
            return (0, Some(err));
        }
        self.file.write_at(buf, off)
    }

    fn sync(&self) -> Result<(), FsError> {
        self.trace.step("sync", &self.path)?;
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

impl Fs for TraceFs {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn durable::File>, FsError> {
        self.step("open", path)?;
        let file = OsFs.open_file(path, flags, mode)?;

        Ok(Arc::new(TraceFile {
            file,
            path: path.to_path_buf(),
            trace: self.clone(),
        }))
    }

    fn remove(&self, path: &Path) -> Result<(), FsError> {
        self.step("remove", path)?;
        OsFs.remove(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<(), FsError> {
        self.step("rename", to)?;
        OsFs.rename(from, to)
    }

    fn read_dir(&self, path: &Path) -> Result<Vec<DirEntry>, FsError> {
        OsFs.read_dir(path)
    }

    fn mkdir_all(&self, path: &Path, mode: u32) -> Result<(), FsError> {
        OsFs.mkdir_all(path, mode)
    }

    fn sync_dir(&self, path: &Path) -> Result<(), FsError> {
        self.step("sync_dir", path)?;
        OsFs.sync_dir(path)
    }
}

struct KeptHooks(Option<storage::Hooks>);

impl Drop for KeptHooks {
    fn drop(&mut self) {
        if let Some(h) = self.0.take() {
            storage::set_hooks(h);
        }
    }
}

fn trace(store: &Store) -> (TraceFs, KeptHooks) {
    let fs = TraceFs::new(&store.folder);
    let before = storage::hooks();
    let mut hooks = before.clone();
    hooks.fs = Some(Arc::new(fs.clone()));
    storage::set_hooks(hooks);

    (fs, KeptHooks(Some(before)))
}

const REPLACED: [&str; 6] = [
    "remove sessions.json.tmp",
    "open sessions.json.tmp",
    "write sessions.json.tmp",
    "sync sessions.json.tmp",
    "rename sessions.json",
    "sync_dir folder",
];

#[test]
fn test_sessions_are_saved_in_order() {
    let store = setup();
    let (fs, _kept) = trace(&store);

    let s = open_session(USERNAME);
    assert_eq!(fs.take(), REPLACED, "create");

    assert!(security::delete_session(s.id.as_bytes()).is_ok());
    assert_eq!(fs.take(), REPLACED, "log out");

    open_session(OTHER);
    fs.take();
    assert!(security::delete_user_sessions(OTHER.as_bytes()).is_ok());
    assert_eq!(fs.take(), REPLACED, "end the sessions of a user");

    assert!(security::delete_all_sessions().is_ok());
    assert_eq!(
        fs.take(),
        ["remove sessions.json", "sync_dir folder"],
        "end every session"
    );
}

#[test]
fn test_a_new_session_is_saved_before_use() {
    let store = setup();
    let kept = open_session(USERNAME);
    let (fs, _kept) = trace(&store);
    let (captured, _restore) = capture_log();

    for op in ["open", "write", "sync", "rename", "sync_dir"] {
        fs.fail(Some(op));
        let created = security::create_session(USERNAME.as_bytes(), Role::admin(), HOUR);
        assert!(created.is_err(), "{op}: {created:?}");
        assert_eq!(security::active_session_count(), 1, "{op}");
        assert!(is_open(&kept), "{op}");
    }
    fs.fail(None);

    assert_not_saved(&captured, 0);
    open_session(USERNAME);
    assert_eq!(security::active_session_count(), 2);
}

#[test]
fn test_the_sessions_folder_is_synced() {
    let store = setup();
    let first = open_session(USERNAME);
    let second = open_session(OTHER);
    let (fs, _kept) = trace(&store);
    let (captured, _restore) = capture_log();

    fs.fail(Some("sync_dir"));
    assert!(security::delete_session(first.id.as_bytes()).is_err());
    assert!(!is_open(&first));
    assert!(security::delete_all_sessions().is_err());
    assert!(!is_open(&second));
    assert_eq!(security::active_session_count(), 0);

    assert_not_saved(&captured, 2);
}

fn block_writes(store: &Store) {
    fs::create_dir(store.temporary_file()).unwrap_or_else(|err| panic!("{err}"));
    fs::write(store.temporary_file().join("kept"), b"x").unwrap_or_else(|err| panic!("{err}"));
}

fn allow_writes(store: &Store) {
    fs::remove_dir_all(store.temporary_file()).unwrap_or_else(|err| panic!("{err}"));
}

#[test]
fn test_a_log_out_is_saved() {
    let store = setup();
    let closed = open_session(USERNAME);
    let other = open_session(OTHER);
    block_writes(&store);
    let (captured, _restore) = capture_log();

    assert_eq!(logout(&closed), 503);
    assert_eq!(me(&closed), 401);
    assert!(is_open(&other));
    assert!(store.holds(&closed), "the file could not be written");
    assert_not_saved(&captured, 1);

    assert!(security::delete_user_sessions(USERNAME.as_bytes()).is_ok());
    assert!(store.holds(&closed), "the file could not be written");
    assert_not_saved(&captured, 2);

    allow_writes(&store);
    assert!(security::delete_user_sessions(USERNAME.as_bytes()).is_ok());
    assert!(!store.holds(&closed), "the next write removes the session");
    assert!(store.holds(&other));
    assert_not_saved(&captured, 2);
}

#[test]
fn test_user_sessions_are_saved_when_they_end() {
    let store = setup();
    let ended = open_session(OTHER);
    block_writes(&store);
    let (captured, _restore) = capture_log();

    assert!(security::delete_user_sessions(OTHER.as_bytes()).is_err());
    assert!(!is_open(&ended));
    assert!(store.holds(&ended), "the file could not be written");
    assert_not_saved(&captured, 1);

    allow_writes(&store);
    let next = open_session(USERNAME);
    assert!(!store.holds(&ended), "the next write removes the session");
    assert!(store.holds(&next));
    assert_not_saved(&captured, 1);
}

#[test]
fn test_ending_every_session_removes_the_file() {
    let store = setup();
    let ended = open_session(USERNAME);
    let (fs, _kept) = trace(&store);
    let (captured, _restore) = capture_log();

    fs.fail(Some("remove sessions.json"));
    assert!(security::delete_all_sessions().is_err());
    assert!(!is_open(&ended));
    assert!(store.holds(&ended), "the file could not be removed");
    assert_not_saved(&captured, 1);

    fs.fail(None);
    assert!(security::delete_user_sessions(OTHER.as_bytes()).is_ok());
    assert!(!store.holds(&ended), "the next write removes the session");
    assert_not_saved(&captured, 1);
}

#[test]
fn test_a_restore_ends_every_session() {
    let store = setup();
    let admin = BasicUser {
        username: security::DEFAULT_ADMIN_USERNAME.as_bytes().to_vec(),
        password: PASSWORD.as_bytes().to_vec(),
        role: Role::admin(),
    };
    if let Err(err) = security::create_basic_user(&admin) {
        panic!("cannot create the admin: {err}");
    }
    let old = open_session(USERNAME);
    let mut archive = Vec::new();
    if let Err(err) = backup::create(&mut archive, Time::now()) {
        panic!("cannot create the archive: {err}");
    }
    assert_eq!(me(&old), 200);
    let (fs, _kept) = trace(&store);
    let (captured, _restore) = capture_log();

    fs.fail(Some("remove sessions.json"));
    let restored = backup::restore(io::Cursor::new(archive));
    fs.fail(None);

    assert!(restored.is_err(), "the restore must not complete");
    assert!(backup::restore_was_interrupted(), "the marker is gone");
    assert!(store.holds(&old), "the file could not be removed");
    assert_eq!(me(&old), 401, "the old cookie");
    assert!(!is_open(&old));
    assert_eq!(security::active_session_count(), 0);
    assert_not_saved(&captured, 1);
}

#[test]
fn test_deleting_a_user_removes_its_permissions() {
    let store = setup();
    let mut book = Map::from([("id".to_string(), Value::String("b1".to_string()))]);
    assert!(api::write_entity(b"books", &mut book).is_empty());
    if let Err(err) = acl::init_acl() {
        panic!("cannot create the permissions: {err:?}");
    }
    let permissions = || acl::get_acl_entity_for_username(b"books", OTHER.as_bytes()).unwrap();
    assert!(permissions().is_some());
    let admin = open_session(USERNAME);
    let closed = open_session(USERNAME);
    block_writes(&store);
    let (captured, _restore) = capture_log();
    assert_eq!(logout(&closed), 503);
    assert_not_saved(&captured, 1);

    let path = format!("/api/security/user/{OTHER}");
    assert_eq!(call("DELETE", &path, "", &admin.id), 200);

    assert!(!security::basic_user_exists(OTHER.as_bytes()));
    assert!(permissions().is_none(), "the permissions are still there");
    assert_not_saved(&captured, 2);
}

fn make_pipe(path: &Path) {
    let made = std::process::Command::new("mkfifo").arg(path).status();
    assert!(made.as_ref().is_ok_and(|s| s.success()), "mkfifo: {made:?}");
}

fn open_writer(path: PathBuf) -> File {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || tx.send(OpenOptions::new().write(true).open(path)));
    match rx.recv_timeout(GUARD) {
        Ok(Ok(file)) => file,
        other => panic!("nothing reads the sessions file: {other:?}"),
    }
}

type Found = Result<Option<Session>, SecurityError>;

fn read_session(id: &str) -> Receiver<Found> {
    let (tx, rx) = mpsc::channel();
    let id = id.to_string();
    thread::spawn(move || tx.send(security::get_session(id.as_bytes())));

    rx
}

fn pipe_in_place_of_the_file(store: &Store) -> (Session, Vec<u8>) {
    let s = open_session(USERNAME);
    let content = fs::read(store.file()).unwrap_or_else(|err| panic!("{err}"));
    fs::remove_file(store.file()).unwrap_or_else(|err| panic!("{err}"));
    make_pipe(&store.file());
    restart();

    (s, content)
}

#[test]
fn test_ending_every_session_leaves_none() {
    let store = setup();
    let (s, content) = pipe_in_place_of_the_file(&store);

    let found = read_session(&s.id);
    let mut writer = open_writer(store.file());
    let (tx, ended) = mpsc::channel();
    let ending = thread::spawn(move || tx.send(security::delete_all_sessions().is_ok()));
    let early = ended.recv_timeout(PAUSE).ok();
    writer
        .write_all(&content)
        .unwrap_or_else(|err| panic!("{err}"));
    drop(writer);

    assert!(found.recv_timeout(GUARD).is_ok(), "the read never ended");
    let done = match early {
        Some(done) => Some(done),
        None => ended.recv_timeout(GUARD).ok(),
    };
    assert_eq!(done, Some(true), "ending every session");
    let _ = ending.join();

    assert_eq!(security::active_session_count(), 0);
    assert!(!is_open(&s));
}

#[test]
fn test_the_sessions_file_is_read_once() {
    let store = setup();
    let (s, content) = pipe_in_place_of_the_file(&store);

    let first = read_session(&s.id);
    let mut writer = open_writer(store.file());
    let second = read_session(&s.id);
    thread::sleep(PAUSE);
    writer
        .write_all(&content)
        .unwrap_or_else(|err| panic!("{err}"));
    drop(writer);

    let first = first.recv_timeout(GUARD);
    let second = match second.recv_timeout(PAUSE * 10) {
        Ok(found) => found,
        Err(err) => {
            let writer = open_writer(store.file());
            thread::sleep(PAUSE);
            drop(writer);
            let _ = second.recv_timeout(GUARD);
            panic!("the second read did not use the first one: {err}");
        }
    };

    assert!(matches!(first, Ok(Ok(Some(_)))), "{first:?}");
    assert!(matches!(second, Ok(Some(_))), "{second:?}");
}

#[test]
fn test_the_sessions_file_stays_private() {
    let store = setup();
    fs::write(store.temporary_file(), b"left").unwrap_or_else(|err| panic!("{err}"));
    fs::set_permissions(store.temporary_file(), Permissions::from_mode(0o644))
        .unwrap_or_else(|err| panic!("{err}"));

    open_session(USERNAME);

    let mode = fs::metadata(store.file()).map(|m| m.permissions().mode() & 0o777);
    assert!(matches!(mode, Ok(0o600)), "{mode:?}");
    assert!(!store.temporary_file().exists());
}

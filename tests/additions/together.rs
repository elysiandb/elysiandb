use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, ThreadId};
use std::time::Duration;

use elysiandb::acl;
use elysiandb::api;
use elysiandb::boot;
use elysiandb::configuration::Config;
use elysiandb::durable::{DirEntry, File, Fs, FsError, OpenFlags, OsFs};
use elysiandb::globals;
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::httpd::{Request, RequestCtx};
use elysiandb::log;
use elysiandb::security::{self, BasicUser, Role};
use elysiandb::storage;
use elysiandb::sync::Mutex;
use elysiandb::transport::http::adminui;

use crate::tempdir::TempDir;

pub const LIMIT: Duration = Duration::from_secs(10);
const OTHER_LIMIT: Duration = Duration::from_secs(2);

enum Event<R> {
    Stopped,
    Finished(R),
}

struct Armed {
    thread: ThreadId,
    reads_left: usize,
    fail: bool,
    reached: Box<dyn Fn() + Send>,
    release: Receiver<()>,
}

#[derive(Clone, Default)]
pub struct Reads {
    armed: Arc<Mutex<Option<Armed>>>,
    failing: Arc<AtomicBool>,
    writes_failing: Arc<Mutex<Option<i32>>>,
    writes_holding: Arc<Mutex<Option<Vec<u8>>>>,
    writes_allowed: Arc<Mutex<Option<usize>>>,
    reads_failing: Arc<Mutex<Option<i32>>>,
    content_failing: Arc<Mutex<Option<&'static [u8]>>>,
}

impl Reads {
    pub fn fail_all(&self) {
        self.failing.store(true, Ordering::SeqCst);
    }

    pub fn read_all(&self) {
        self.failing.store(false, Ordering::SeqCst);
    }

    pub fn fail_writes(&self, errno: i32) {
        *self.writes_failing.lock() = Some(errno);
    }

    pub fn fail_writes_holding(&self, part: Vec<u8>) {
        *self.writes_holding.lock() = Some(part);
    }

    pub fn allow_writes(&self, count: usize) {
        *self.writes_allowed.lock() = Some(count);
    }

    pub fn accept_writes(&self) {
        *self.writes_failing.lock() = None;
        *self.writes_holding.lock() = None;
        *self.writes_allowed.lock() = None;
    }

    pub fn fail_nth_of_this_thread(&self, n: usize) {
        let (_, release) = mpsc::channel();
        *self.armed.lock() = Some(Armed {
            thread: thread::current().id(),
            reads_left: n,
            fail: true,
            reached: Box::new(|| {}),
            release,
        });
    }

    pub fn fail_reads(&self, errno: i32) {
        *self.reads_failing.lock() = Some(errno);
    }

    pub fn fail_reads_of(&self, content: &'static [u8]) {
        *self.content_failing.lock() = Some(content);
    }

    pub fn restore_reads(&self) {
        *self.reads_failing.lock() = None;
        *self.content_failing.lock() = None;
    }

    fn disarm(&self) {
        *self.armed.lock() = None;
    }

    fn after_read(&self) -> bool {
        let armed = {
            let mut slot = self.armed.lock();
            match slot.as_mut() {
                Some(a) if a.thread == thread::current().id() => {
                    a.reads_left -= 1;
                    if a.reads_left == 0 { slot.take() } else { None }
                }
                _ => None,
            }
        };

        let Some(armed) = armed else {
            return false;
        };
        if armed.fail {
            return true;
        }
        (armed.reached)();
        let _ = armed.release.recv_timeout(LIMIT);
        false
    }
}

struct LogFile {
    file: Arc<dyn File>,
    log: bool,
    reads: Reads,
}

fn failure(op: &'static str) -> FsError {
    FsError::new(op, Path::new("log"), io::Error::other("injected failure"))
}

impl File for LogFile {
    fn read_at(&self, buf: &mut [u8], off: u64) -> (usize, Option<FsError>) {
        let errno = *self.reads.reads_failing.lock();
        if self.log
            && let Some(errno) = errno
        {
            let err = io::Error::from_raw_os_error(errno);
            return (0, Some(FsError::new("read", Path::new("log"), err)));
        }
        if self.log && self.reads.failing.load(Ordering::SeqCst) {
            return (0, Some(failure("read")));
        }
        let done = self.file.read_at(buf, off);
        if self.log {
            let content = *self.reads.content_failing.lock();
            if content.is_some_and(|content| buf.windows(content.len()).any(|w| w == content)) {
                let err = io::Error::from_raw_os_error(libc::EIO);
                return (0, Some(FsError::new("read", Path::new("log"), err)));
            }
            if self.reads.after_read() {
                return (0, Some(failure("read")));
            }
        }
        done
    }

    fn write_at(&self, buf: &[u8], off: u64) -> (usize, Option<FsError>) {
        if self.log
            && self
                .reads
                .writes_holding
                .lock()
                .as_ref()
                .is_some_and(|part| buf.windows(part.len()).any(|w| w == part.as_slice()))
        {
            return (0, Some(failure("write")));
        }
        if self.log
            && let Some(left) = self.reads.writes_allowed.lock().as_mut()
        {
            if *left == 0 {
                return (0, Some(failure("write")));
            }
            *left -= 1;
        }
        let errno = *self.reads.writes_failing.lock();
        if self.log
            && let Some(errno) = errno
        {
            let err = io::Error::from_raw_os_error(errno);
            return (0, Some(FsError::new("write", Path::new("log"), err)));
        }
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

struct LogFs {
    inner: OsFs,
    reads: Reads,
}

impl Fs for LogFs {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        let file = self.inner.open_file(path, flags, mode)?;
        Ok(Arc::new(LogFile {
            file,
            log: path.extension().is_some_and(|x| x == "seg"),
            reads: self.reads.clone(),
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

pub struct Store {
    dir: TempDir,
    pub reads: Reads,
    previous: storage::Hooks,
}

impl Store {
    fn sessions_file(&self) -> PathBuf {
        self.dir.path().join(security::SESSIONS_FILENAME)
    }

    fn sessions_draft(&self) -> PathBuf {
        self.dir
            .path()
            .join(format!("{}.tmp", security::SESSIONS_FILENAME))
    }

    pub fn block_sessions_writes(&self) {
        std::fs::create_dir(self.sessions_draft()).expect("directory");
        std::fs::write(self.sessions_draft().join("kept"), b"x").expect("file");
    }

    pub fn block_sessions_reads(&self) {
        let file = self.sessions_file();
        std::fs::rename(&file, file.with_extension("kept")).expect("rename");
        std::fs::create_dir(&file).expect("directory");
    }

    pub fn accept_sessions_reads(&self) {
        let file = self.sessions_file();
        std::fs::remove_dir(&file).expect("directory");
        std::fs::rename(file.with_extension("kept"), &file).expect("rename");
    }

    pub fn restart(&self) {
        let _ = storage::close();
        let config = globals::config().expect("configuration");
        let empty = TempDir::new();
        let mut elsewhere = (*config).clone();
        elsewhere.store.folder = empty.path().to_string_lossy().into_owned();
        globals::set_config(Some(Arc::new(elsewhere)));
        security::active_session_count();
        globals::set_config(Some(config));
        storage::load_db();
        storage::load_json_db();
    }
}

#[derive(Clone, Default)]
pub struct Captured(Arc<StdMutex<Vec<u8>>>);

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

impl Captured {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap_or_else(|e| e.into_inner())).into_owned()
    }
}

pub struct RestoreLog;

impl Drop for RestoreLog {
    fn drop(&mut self) {
        log::set_output(None, false);
        let _ = log::configure(&log::Options::default());
    }
}

pub fn capture_log() -> (Captured, RestoreLog) {
    let captured = Captured::default();
    let _ = log::configure(&log::Options::default());
    log::set_output(Some(Box::new(captured.clone())), false);
    (captured, RestoreLog)
}

pub fn give_rights(name: &str, entity: &str) {
    api::add_entity_type(entity.as_bytes());
    acl::reset_acl_entity_to_default(entity.as_bytes(), name.as_bytes()).expect("rights");
    assert!(has_rights(name, entity));
}

pub fn has_rights(name: &str, entity: &str) -> bool {
    api::entity_exists(
        acl::ACL_ENTITY.as_bytes(),
        &acl::get_acl_entity_id(name.as_bytes(), entity.as_bytes()),
    )
}

pub fn serve(method: &str, uri: &str, body: &str, session: &str) -> Answer {
    let handler = boot::new_http_handler(boot::new_router());
    let mut ctx = request(method, uri, body, session);
    handler(&mut ctx);
    answer(ctx)
}

pub fn open_session(name: &str, role: Role) -> String {
    security::create_session(name.as_bytes(), role, Duration::from_secs(3600))
        .expect("session")
        .id
}

impl Drop for Store {
    fn drop(&mut self) {
        self.reads.disarm();
        self.reads.read_all();
        self.reads.accept_writes();
        self.reads.restore_reads();
        let _ = storage::close();
        storage::set_hooks(self.previous.clone());
    }
}

pub fn setup() -> Store {
    setup_with(|_| {})
}

pub fn setup_with(configure: fn(&mut Config)) -> Store {
    let dir = TempDir::new();
    let mut cfg = Config::default();
    cfg.store.folder = dir.path().to_string_lossy().into_owned();
    cfg.store.shards = 4;
    cfg.store.durability = "write".to_string();
    cfg.security.authentication.enabled = true;
    cfg.security.authentication.mode = "user".to_string();
    configure(&mut cfg);

    let _ = storage::close();
    globals::set_config(Some(Arc::new(cfg)));
    security::reset_login_attempts();

    let reads = Reads::default();
    let previous = storage::hooks();
    let mut hooks = previous.clone();
    hooks.fs = Some(Arc::new(LogFs {
        inner: OsFs,
        reads: reads.clone(),
    }));
    hooks.value_cache_bytes = Some(Arc::new(|_| 64));
    storage::set_hooks(hooks);

    let store = Store {
        dir,
        reads,
        previous,
    };
    storage::load_db();
    storage::load_json_db();
    security::init_basic_users_storage().expect("user storage");
    security::init_admin_user_if_not_exists().expect("default admin");
    store
}

pub fn add_account(name: &str, password: &str, role: Role) {
    security::create_basic_user(&BasicUser {
        username: name.as_bytes().to_vec(),
        password: password.as_bytes().to_vec(),
        role,
    })
    .expect("account");
}

pub fn accepts(name: &str, password: &str) -> bool {
    security::authenticate_user(name.as_bytes(), password.as_bytes()).is_some()
}

pub fn role_of(name: &str) -> Option<String> {
    let account = security::get_basic_user_by_username(name.as_bytes()).ok()?;
    account
        .get("role")
        .and_then(Value::as_str)
        .map(str::to_string)
}

pub fn store_document(name: &str, document: Option<&Map>) {
    storage::engine()
        .expect("engine")
        .update(|tx| tx.put_opt(security::USER_ENTITY.as_bytes(), name.as_bytes(), document))
        .expect("document");
}

pub fn stored_document(name: &str) -> Option<Vec<u8>> {
    let engine = storage::engine().expect("engine");
    let found = engine
        .snapshot(security::USER_ENTITY.as_bytes())
        .get(name.as_bytes())?;
    Some(found.bytes().expect("bytes").to_vec())
}

pub fn interleave<R, A, B>(store: &Store, n: usize, first: A, second: B) -> (R, bool)
where
    R: Send + 'static,
    A: FnOnce() -> R + Send + 'static,
    B: FnOnce() + Send + 'static,
{
    let (events_tx, events) = mpsc::channel::<Event<R>>();
    let (release, released) = mpsc::channel();
    let reads = store.reads.clone();
    thread::spawn(move || {
        let stopped: Sender<Event<R>> = events_tx.clone();
        *reads.armed.lock() = Some(Armed {
            thread: thread::current().id(),
            reads_left: n,
            fail: false,
            reached: Box::new(move || {
                let _ = stopped.send(Event::Stopped);
            }),
            release: released,
        });
        let result = first();
        reads.disarm();
        let _ = events_tx.send(Event::Finished(result));
    });

    match events.recv_timeout(LIMIT).expect("the first call") {
        Event::Finished(result) => (result, false),
        Event::Stopped => {
            let (done_tx, done) = mpsc::channel();
            thread::spawn(move || {
                second();
                let _ = done_tx.send(());
            });
            let early = done.recv_timeout(OTHER_LIMIT);
            let _ = release.send(());
            if early.is_err() {
                done.recv_timeout(LIMIT).expect("the second call");
            }
            match events
                .recv_timeout(LIMIT)
                .expect("the end of the first call")
            {
                Event::Finished(result) => (result, true),
                Event::Stopped => panic!("the first call stopped twice"),
            }
        }
    }
}

pub struct Answer {
    pub status: u16,
    pub body: String,
    pub content_type: String,
    pub cookie: String,
    pub set_cookie: String,
    pub retry_after: String,
}

pub fn request(method: &str, uri: &str, body: &str, session: &str) -> RequestCtx {
    let mut req = Request::new();
    req.set_request_uri(uri);
    req.header.set_method(method);
    if !body.is_empty() {
        req.set_body_string(body);
    }
    if !session.is_empty() {
        req.header
            .set_cookie(security::SESSION_COOKIE_NAME, session);
    }
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    ctx
}

pub fn answer(mut ctx: RequestCtx) -> Answer {
    let cookie = String::from_utf8_lossy(
        ctx.response
            .header
            .peek_cookie(security::SESSION_COOKIE_NAME),
    )
    .into_owned();
    let value = cookie
        .split_once('=')
        .and_then(|(_, rest)| rest.split(';').next())
        .unwrap_or_default()
        .to_string();

    Answer {
        set_cookie: cookie.clone(),
        retry_after: String::from_utf8_lossy(ctx.response.header.peek("Retry-After")).into_owned(),
        status: ctx.response.status_code(),
        content_type: String::from_utf8_lossy(ctx.response.header.peek("Content-Type"))
            .into_owned(),
        body: String::from_utf8_lossy(ctx.response.body()).into_owned(),
        cookie: value,
    }
}

pub fn log_in(name: &str, password: &str) -> Answer {
    let body = format!(r#"{{"username":"{name}","password":"{password}"}}"#);
    let mut ctx = request("POST", "/api/security/login", &body, "");
    adminui::login_controller(&mut ctx);
    answer(ctx)
}

pub fn session_is_accepted(id: &str) -> bool {
    security::get_session(id.as_bytes())
        .expect("sessions")
        .is_some()
}

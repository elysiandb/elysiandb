use std::io::{self, Cursor, Write};
use std::path::Path;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use elysiandb::acl;
use elysiandb::api;
use elysiandb::cmd;
use elysiandb::configuration::Config;
use elysiandb::durable::{self, DirEntry, FsError, OpenFlags};
use elysiandb::globals;
use elysiandb::gocompat::json::{self, Map};
use elysiandb::security::{self, BasicUser, Role};
use elysiandb::storage;

use crate::tempdir::TempDir;

struct Closed;

impl Drop for Closed {
    fn drop(&mut self) {
        let _ = storage::close();
    }
}

fn strip_ansi(b: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == 0x1b {
            i += 1;
            while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'[' || b[i] == b';') {
                i += 1;
            }
            if i < b.len() {
                i += 1;
            }
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    out
}

fn contains(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|w| w == needle.as_bytes())
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

#[derive(Clone, Default)]
struct Buffer(Arc<Mutex<Vec<u8>>>);

impl Buffer {
    fn bytes(&self) -> Vec<u8> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl Write for Buffer {
    fn write(&mut self, p: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend_from_slice(p);
        Ok(p.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct StdinGuard(Option<cmd::Input>);

impl Drop for StdinGuard {
    fn drop(&mut self) {
        cmd::set_stdin(self.0.take());
    }
}

fn mock_stdin(input: &str) -> StdinGuard {
    StdinGuard(cmd::set_stdin(Some(Box::new(Cursor::new(
        input.as_bytes().to_vec(),
    )))))
}

struct PrintfGuard(Option<cmd::PrintfHook>);

impl Drop for PrintfGuard {
    fn drop(&mut self) {
        cmd::set_printf(self.0.take());
    }
}

fn capture_cmd_output() -> (Buffer, PrintfGuard) {
    let buf = Buffer::default();
    let mut sink = buf.clone();
    let previous = cmd::set_printf(Some(Box::new(move |text: &[u8]| {
        let _ = sink.write_all(text);
    })));
    (buf, PrintfGuard(previous))
}

struct PasswordGuard(Option<cmd::ReadPasswordHook>);

impl Drop for PasswordGuard {
    fn drop(&mut self) {
        cmd::set_read_password(self.0.take());
    }
}

fn stub_read_password(f: impl FnMut(i32) -> io::Result<Vec<u8>> + Send + 'static) -> PasswordGuard {
    PasswordGuard(cmd::set_read_password(Some(Box::new(f))))
}

fn auth(enabled: bool, mode: &str) -> Config {
    let mut cfg = Config::default();
    cfg.security.authentication.enabled = enabled;
    cfg.security.authentication.mode = mode.to_string();
    cfg
}

fn init_cmd_store(mut cfg: Config) -> Option<TempDir> {
    let mut dir = None;
    if cfg.store.folder.is_empty() {
        let d = TempDir::new();
        cfg.store.folder = d.path().to_string_lossy().into_owned();
        dir = Some(d);
    }
    if cfg.store.shards == 0 {
        cfg.store.shards = 8;
    }
    globals::set_config(Some(Arc::new(cfg)));
    storage::load_db();
    storage::load_json_db();
    security::write_key("0123456789abcdef".repeat(64).as_bytes()).expect("users key");
    dir
}

fn create_basic_user(username: &str, password: &str, role: Role) {
    if let Err(err) = security::create_basic_user(&BasicUser {
        username: username.as_bytes().to_vec(),
        password: password.as_bytes().to_vec(),
        role,
    }) {
        panic!("failed to create user: {err}");
    }
}

fn object(text: &str) -> Map {
    let mut m = Map::new();
    json::unmarshal(text.as_bytes(), &mut m).unwrap_or_else(|e| panic!("{text}: {e}"));
    m
}

fn write_entity(entity: &str, doc: &str) {
    let errs = api::write_entity(entity.as_bytes(), &mut object(doc));
    assert!(errs.is_empty(), "cannot write {doc}");
}

fn give_rights(username: &str) {
    write_entity("items", r#"{"id":"one"}"#);
    if let Err(err) = acl::reset_acl_entity_to_default(b"items", username.as_bytes()) {
        panic!("cannot give rights: {err:?}");
    }
    assert!(has_rights(username));
}

fn has_rights(username: &str) -> bool {
    api::entity_exists(
        acl::ACL_ENTITY.as_bytes(),
        &acl::get_acl_entity_id(username.as_bytes(), b"items"),
    )
}

fn delete_user_output(username: &str) -> Vec<u8> {
    let _restore_in = mock_stdin(&format!("{username}\n"));
    let (buf, _restore) = capture_cmd_output();

    cmd::delete_user();

    strip_ansi(&buf.bytes())
}

fn block_sessions_writes(dir: &Option<TempDir>) {
    let folder = dir.as_ref().expect("folder").path();
    let draft = folder.join(format!("{}.tmp", security::SESSIONS_FILENAME));
    std::fs::create_dir(&draft).expect("directory");
    std::fs::write(draft.join("kept"), b"x").expect("file");
}

#[test]
fn delete_user_removes_the_rights() {
    let _s = crate::serial();
    let _ = storage::close();
    let _dir = init_cmd_store(auth(true, "basic"));
    let _closed = Closed;
    create_basic_user("bob", "x", Role::user());
    give_rights("bob");

    let out = delete_user_output("bob");

    assert!(contains(&out, "deleted successfully"), "{}", text(&out));
    assert!(!has_rights("bob"), "the rights are still there");
}

#[test]
fn delete_user_removes_the_rights_left_under_a_free_name() {
    let _s = crate::serial();
    let _ = storage::close();
    let _dir = init_cmd_store(auth(true, "basic"));
    let _closed = Closed;
    create_basic_user("bob", "x", Role::user());
    give_rights("bob");
    api::delete_entity_by_id(security::USER_ENTITY.as_bytes(), b"bob");
    assert!(has_rights("bob"));

    cmd::take_failed();
    let out = delete_user_output("bob");

    assert!(contains(&out, "user \"bob\" not found"), "{}", text(&out));
    assert!(cmd::take_failed(), "{}", text(&out));
    assert!(!has_rights("bob"), "the rights are still there");
}

#[test]
fn delete_user_succeeds_when_sessions_cannot_be_saved() {
    let _s = crate::serial();
    let _ = storage::close();
    let dir = init_cmd_store(auth(true, "user"));
    let _closed = Closed;
    create_basic_user("bob", "x", Role::user());
    give_rights("bob");
    security::create_session(b"bob", Role::user(), Duration::from_secs(3600)).expect("session");
    block_sessions_writes(&dir);

    let out = delete_user_output("bob");

    assert!(
        contains(&out, "User 'bob' deleted successfully."),
        "{}",
        text(&out)
    );
    assert!(!security::basic_user_exists(b"bob"));
    assert!(!has_rights("bob"), "the rights are still there");
}

#[test]
fn change_password_succeeds_when_sessions_cannot_be_saved() {
    let _s = crate::serial();
    let _ = storage::close();
    let dir = init_cmd_store(auth(true, "user"));
    let _closed = Closed;
    create_basic_user("bob", "password-one", Role::user());
    security::create_session(b"bob", Role::user(), Duration::from_secs(3600)).expect("session");
    block_sessions_writes(&dir);
    let _stdin = mock_stdin("bob\n");
    let _password = stub_read_password(|_| Ok(b"password-two".to_vec()));
    let (buf, _printf) = capture_cmd_output();

    cmd::change_password();

    let out = strip_ansi(&buf.bytes());
    assert!(
        contains(&out, "Password updated successfully for user 'bob'."),
        "{}",
        text(&out)
    );
    assert!(security::authenticate_user(b"bob", b"password-two").is_some());
}

#[test]
fn delete_user_keeps_the_rights_of_a_kept_account() {
    let _s = crate::serial();
    let _ = storage::close();
    let _dir = init_cmd_store(auth(true, "basic"));
    let _closed = Closed;
    create_basic_user("ops", "x", Role::admin());
    give_rights("ops");

    let out = delete_user_output("ops");

    assert!(contains(&out, "was not deleted"), "{}", text(&out));
    assert!(security::basic_user_exists(b"ops"));
    assert!(has_rights("ops"), "the rights are gone");
}

struct FailingLog {
    errno: Arc<AtomicI32>,
}

struct FailingFile {
    file: Arc<dyn durable::File>,
    log: bool,
    errno: Arc<AtomicI32>,
}

impl durable::File for FailingFile {
    fn read_at(&self, buf: &mut [u8], off: u64) -> (usize, Option<FsError>) {
        self.file.read_at(buf, off)
    }

    fn write_at(&self, buf: &[u8], off: u64) -> (usize, Option<FsError>) {
        let errno = self.errno.load(Ordering::SeqCst);
        if self.log && errno != 0 {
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

impl durable::Fs for FailingLog {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn durable::File>, FsError> {
        let file = durable::OsFs.open_file(path, flags, mode)?;
        Ok(Arc::new(FailingFile {
            file,
            log: path.extension().is_some_and(|x| x == "seg"),
            errno: self.errno.clone(),
        }))
    }

    fn remove(&self, path: &Path) -> Result<(), FsError> {
        durable::OsFs.remove(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<(), FsError> {
        durable::OsFs.rename(from, to)
    }

    fn read_dir(&self, path: &Path) -> Result<Vec<DirEntry>, FsError> {
        durable::OsFs.read_dir(path)
    }

    fn mkdir_all(&self, path: &Path, mode: u32) -> Result<(), FsError> {
        durable::OsFs.mkdir_all(path, mode)
    }

    fn sync_dir(&self, path: &Path) -> Result<(), FsError> {
        durable::OsFs.sync_dir(path)
    }
}

struct HooksGuard(storage::Hooks);

impl Drop for HooksGuard {
    fn drop(&mut self) {
        let _ = storage::close();
        storage::set_hooks(self.0.clone());
    }
}

fn set_config(cfg: Config) {
    globals::set_config(Some(Arc::new(cfg)));
}

fn output_on_a_failing_log(errno: i32, command: fn(), input: &str) -> String {
    let dir = TempDir::new();
    let mut cfg = auth(true, "basic");
    cfg.store.folder = dir.path().to_string_lossy().into_owned();
    cfg.store.durability = "write".to_string();

    let failing = Arc::new(AtomicI32::new(0));
    let previous = storage::hooks();
    let mut hooks = previous.clone();
    hooks.fs = Some(Arc::new(FailingLog {
        errno: failing.clone(),
    }));
    let _ = storage::close();
    set_config(cfg);
    storage::set_hooks(hooks);
    let _hooks = HooksGuard(previous);
    storage::load_db();
    storage::load_json_db();
    security::write_key("0123456789abcdef".repeat(64).as_bytes()).expect("users key");
    create_basic_user("bob", "password-one", Role::user());

    let _stdin = mock_stdin(input);
    let _password = stub_read_password(|_| Ok(b"password-two".to_vec()));
    let (buf, _printf) = capture_cmd_output();

    failing.store(errno, Ordering::SeqCst);
    command();
    failing.store(0, Ordering::SeqCst);

    text(&strip_ansi(&buf.bytes()))
}

#[test]
fn a_refused_account_write_is_reported() {
    let _s = crate::serial();
    let causes = [
        (libc::ENOSPC, "disk full"),
        (libc::EIO, "storage write failed"),
    ];
    let commands: [(fn(), &str, &str); 3] = [
        (cmd::create_user, "ann\n2\n", "Failed to create user: "),
        (cmd::change_password, "bob\n", "Failed to update password: "),
        (cmd::delete_user, "bob\n", "Failed to delete user 'bob': "),
    ];

    for (errno, cause) in causes {
        for (command, input, prefix) in commands {
            let out = output_on_a_failing_log(errno, command, input);

            let last = out.lines().last().unwrap_or_default();
            assert!(last.ends_with(&format!("{prefix}{cause}")), "{out}");
            assert!(!out.contains("successfully"), "{out}");
        }
    }
}

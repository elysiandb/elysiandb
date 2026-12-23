use std::collections::VecDeque;
use std::io::{self, Cursor, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex};

use elysiandb::acl;
use elysiandb::cmd;
use elysiandb::configuration::Config;
use elysiandb::durable::{DirEntry, File, Fs, FsError, OpenFlags, OsFs};
use elysiandb::globals::{self, GOLD, RED, RESET};
use elysiandb::security::{self, BasicUser, Role};
use elysiandb::storage;

use crate::tempdir::TempDir;

type Typed<'a> = [Option<&'a str>; 2];

type CommandCase<'a> = (fn(), &'a str, Typed<'a>, &'a str);

type Restart = (fn(), fn());

struct FailingLog {
    errno: Arc<AtomicI32>,
    marker: &'static [u8],
}

struct FailingFile {
    file: Arc<dyn File>,
    log: bool,
    errno: Arc<AtomicI32>,
    marker: &'static [u8],
}

impl File for FailingFile {
    fn read_at(&self, buf: &mut [u8], off: u64) -> (usize, Option<FsError>) {
        self.file.read_at(buf, off)
    }

    fn write_at(&self, buf: &[u8], off: u64) -> (usize, Option<FsError>) {
        let errno = self.errno.load(Ordering::SeqCst);
        let marked = self.marker.is_empty()
            || buf
                .windows(self.marker.len())
                .any(|part| part == self.marker);
        if self.log && errno != 0 && marked {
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

impl Fs for FailingLog {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        let file = OsFs.open_file(path, flags, mode)?;
        Ok(Arc::new(FailingFile {
            file,
            log: path.extension().is_some_and(|x| x == "seg"),
            errno: self.errno.clone(),
            marker: self.marker,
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

struct HooksGuard(storage::Hooks);

impl Drop for HooksGuard {
    fn drop(&mut self) {
        let _ = storage::close();
        storage::set_hooks(self.0.clone());
    }
}

struct StdinGuard(Option<cmd::Input>);

impl Drop for StdinGuard {
    fn drop(&mut self) {
        cmd::set_stdin(self.0.take());
    }
}

struct PrintfGuard(Option<cmd::PrintfHook>);

impl Drop for PrintfGuard {
    fn drop(&mut self) {
        cmd::set_printf(self.0.take());
    }
}

struct StdoutGuard(Option<cmd::Output>);

impl Drop for StdoutGuard {
    fn drop(&mut self) {
        cmd::set_stdout(self.0.take());
    }
}

#[derive(Clone, Default)]
struct Printed(Arc<Mutex<Vec<u8>>>);

impl Write for Printed {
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

struct PasswordGuard(Option<cmd::ReadPasswordHook>);

impl Drop for PasswordGuard {
    fn drop(&mut self) {
        cmd::set_read_password(self.0.take());
    }
}

fn output_on_a_failing_log(errno: i32, command: fn(), input: &str) -> String {
    let typed = Some("password-two");

    output_of(errno, command, input, [typed, typed])
}

fn output_of(errno: i32, command: fn(), input: &str, typed: [Option<&str>; 2]) -> String {
    output_after(errno, b"", || {}, command, input, typed, || {})
}

fn output_after(
    errno: i32,
    marker: &'static [u8],
    prepare: fn(),
    command: fn(),
    input: &str,
    typed: [Option<&str>; 2],
    then: fn(),
) -> String {
    let dir = TempDir::new();
    let mut cfg = Config::default();
    cfg.store.folder = dir.path().to_string_lossy().into_owned();
    cfg.store.shards = 4;
    cfg.store.durability = "write".to_string();
    cfg.security.authentication.enabled = true;
    cfg.security.authentication.mode = "basic".to_string();

    let failing = Arc::new(AtomicI32::new(0));
    let previous = storage::hooks();
    let mut hooks = previous.clone();
    hooks.fs = Some(Arc::new(FailingLog {
        errno: failing.clone(),
        marker,
    }));
    let _ = storage::close();
    globals::set_config(Some(Arc::new(cfg)));
    storage::set_hooks(hooks);
    let _hooks = HooksGuard(previous);
    storage::load_db();
    storage::load_json_db();
    security::write_key("0123456789abcdef".repeat(64).as_bytes()).expect("users key");
    security::create_basic_user(&BasicUser {
        username: b"bob".to_vec(),
        password: b"password-one".to_vec(),
        role: Role::user(),
    })
    .expect("account");
    prepare();

    let _stdin = StdinGuard(cmd::set_stdin(Some(Box::new(Cursor::new(
        input.as_bytes().to_vec(),
    )))));
    let mut typed: VecDeque<Option<Vec<u8>>> = typed
        .iter()
        .map(|password| password.map(|p| p.as_bytes().to_vec()))
        .collect();
    let _password = PasswordGuard(cmd::set_read_password(Some(Box::new(move |_| {
        typed
            .pop_front()
            .flatten()
            .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))
    }))));
    let printed = Printed::default();
    let mut sink = printed.clone();
    let _printf = PrintfGuard(cmd::set_printf(Some(Box::new(move |text: &[u8]| {
        let _ = sink.write_all(text);
    }))));
    let _stdout = StdoutGuard(cmd::set_stdout(Some(Box::new(printed.clone()))));

    cmd::take_failed();
    failing.store(errno, Ordering::SeqCst);
    command();
    failing.store(0, Ordering::SeqCst);
    then();

    let printed = printed.0.lock().unwrap_or_else(|e| e.into_inner());
    String::from_utf8_lossy(&printed).into_owned()
}

fn run_binary(command: &str, authentication: &str, input: &str) -> (Option<i32>, String) {
    run_binary_in(&TempDir::new(), command, authentication, input)
}

fn run_binary_in(
    dir: &TempDir,
    command: &str,
    authentication: &str,
    input: &str,
) -> (Option<i32>, String) {
    let config = dir.path().join("elysian.yaml");
    let port = crate::process::free_port();
    std::fs::write(
        &config,
        format!(
            "store:
  folder: {}
  shards: 4
server:
  http: {{ enabled: true, host: 127.0.0.1, port: {port} }}
  tcp: {{ enabled: false, host: 127.0.0.1, port: 1 }}
security:
  authentication: {authentication}
",
            dir.path().join("data").display()
        ),
    )
    .expect("configuration");

    let mut child = Command::new(env!("CARGO_BIN_EXE_elysiandb"))
        .arg("--config")
        .arg(&config)
        .arg(command)
        .current_dir(dir.path())
        .env("ELYSIANDB_ADMIN_PASSWORD", "account-test-password")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("run the binary");
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input.as_bytes());
    }
    let out = child.wait_with_output().expect("wait for the binary");

    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

#[test]
fn test_a_refused_account_write_is_reported_as_a_failure() {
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

            assert!(
                out.ends_with(&format!("{RED}{prefix}{cause}{RESET}\n")),
                "{out:?}"
            );
            assert!(!out.contains("successfully"), "{out:?}");
            assert!(cmd::take_failed(), "{out:?}");
        }
    }

    for (command, input, _) in commands {
        let out = output_on_a_failing_log(0, command, input);

        assert!(out.contains("successfully"), "{out:?}");
        assert!(!cmd::take_failed(), "{out:?}");
    }
}

#[test]
fn test_a_failed_account_command_is_remembered_as_failed() {
    let _s = crate::serial();
    let typed = Some("password-two");
    let other = Some("password-six");
    let short = Some("short");
    let too_short = "password must be at least 8 characters long";
    let unreadable = "Failed to read password: unexpected end of file";
    let unconfirmed = "Failed to read password confirmation: unexpected end of file";
    let mismatch = "Passwords do not match.";
    let commands: [CommandCase; 10] = [
        (cmd::create_user, "ann\n2\n", [None, None], unreadable),
        (cmd::create_user, "ann\n2\n", [typed, None], unconfirmed),
        (cmd::create_user, "ann\n2\n", [typed, other], mismatch),
        (cmd::create_user, "ann\n2\n", [short, short], too_short),
        (
            cmd::create_user,
            "bob\n2\n",
            [typed, typed],
            "user already exists",
        ),
        (cmd::change_password, "bob\n", [None, None], unreadable),
        (cmd::change_password, "bob\n", [typed, None], unconfirmed),
        (cmd::change_password, "bob\n", [typed, other], mismatch),
        (cmd::change_password, "bob\n", [short, short], too_short),
        (
            cmd::change_password,
            "ghost\n",
            [typed, typed],
            "user 'ghost' not found",
        ),
    ];

    for (command, input, passwords, answer) in commands {
        let out = output_of(0, command, input, passwords);

        assert!(out.contains(answer), "{answer}: {out:?}");
        assert!(cmd::take_failed(), "{answer}: {out:?}");
    }
}

#[test]
fn test_a_failed_account_command_exits_with_code_one() {
    const OFF: &str = "{ enabled: false }";
    const TOKEN: &str = "{ enabled: true, mode: token, token: cli-token }";
    const USER: &str = "{ enabled: true, mode: user }";
    let disabled = "Authentication is disabled in the configuration.";
    let create_modes = "Create user command only supports basic and user authentication modes.";
    let delete_modes = "Delete user command only supports basic and user authentication modes.";
    let kept = "User 'admin' was not deleted: the default admin user cannot be deleted.";
    let cases = [
        ("create-user", OFF, "", 1, disabled),
        ("change-password", OFF, "", 1, disabled),
        ("delete-user", OFF, "", 1, disabled),
        ("create-user", TOKEN, "", 1, create_modes),
        ("change-password", TOKEN, "", 1, create_modes),
        ("delete-user", TOKEN, "", 1, delete_modes),
        ("delete-user", USER, "", 1, "username cannot be empty"),
        ("delete-user", USER, "admin\n", 1, kept),
        (
            "delete-user",
            USER,
            "ghost\n",
            1,
            r#"user "ghost" not found"#,
        ),
    ];

    for (command, authentication, input, code, answer) in cases {
        let (exit, out) = run_binary(command, authentication, input);

        assert!(out.contains(answer), "{command} {authentication}: {out}");
        assert_eq!(exit, Some(code), "{command} {authentication}: {out}");
    }
}

#[test]
fn test_a_successful_account_command_exits_with_code_zero() {
    let _s = crate::serial();
    let dir = TempDir::new();
    let data = dir.path().join("data");
    std::fs::create_dir_all(&data).expect("data folder");
    let mut cfg = Config::default();
    cfg.store.folder = data.to_string_lossy().into_owned();
    cfg.store.shards = 4;
    cfg.store.durability = "write".to_string();
    let _ = storage::close();
    globals::set_config(Some(Arc::new(cfg)));
    storage::load_db();
    storage::load_json_db();
    security::write_key("0123456789abcdef".repeat(64).as_bytes()).expect("users key");
    security::create_basic_user(&BasicUser {
        username: b"bob".to_vec(),
        password: b"password-one".to_vec(),
        role: Role::user(),
    })
    .expect("account");
    storage::close().expect("closed");

    let (exit, out) = run_binary_in(
        &dir,
        "delete-user",
        "{ enabled: true, mode: user }",
        "bob\n",
    );

    assert!(out.contains("User 'bob' deleted successfully."), "{out}");
    assert_eq!(exit, Some(0), "{out}");
}

fn with_rights_on_books() {
    let mut cfg = (*globals::config().expect("configuration")).clone();
    cfg.security.authentication.mode = "user".to_string();
    globals::set_config(Some(Arc::new(cfg)));
    elysiandb::api::storage::create_entity_type(b"book").expect("type");
    acl::init_acl().expect("rights");
    assert!(
        acl::get_acl_entity_for_username(b"book", b"bob")
            .unwrap()
            .is_some()
    );
}

fn with_rights_left_behind() {
    with_rights_on_books();
    storage::engine()
        .expect("engine")
        .update(|tx| {
            tx.delete(security::USER_ENTITY.as_bytes(), b"bob");
            Ok(())
        })
        .expect("removal");
}

#[test]
fn test_rights_that_cannot_be_removed_are_reported_as_a_failure() {
    let _s = crate::serial();
    let causes = [
        (libc::ENOSPC, "disk full"),
        (libc::EIO, "storage write failed"),
    ];
    let cases: [Restart; 2] = [
        (
            with_rights_on_books,
            the_account_and_rights_survive_a_restart,
        ),
        (with_rights_left_behind, the_rights_survive_a_restart),
    ];

    for (errno, cause) in causes {
        for (prepare, kept) in cases {
            let out = output_after(
                errno,
                b"bob::",
                prepare,
                delete_then_abandon_the_engine,
                "bob\n",
                [None, None],
                kept,
            );

            let failed = "Failed to delete user 'bob': ";
            assert!(
                out.ends_with(&format!("{RED}{failed}{cause}{RESET}\n")),
                "{out:?}"
            );
            assert!(!out.contains("successfully"), "{out:?}");
            assert!(cmd::take_failed(), "{out:?}");
        }
    }
}

fn delete_then_abandon_the_engine() {
    cmd::delete_user();
    storage::engine().expect("engine").abandon();
    let _ = storage::close();
}

fn the_account_and_rights_survive_a_restart() {
    storage::load_db();
    storage::load_json_db();
    the_account_and_rights_are_kept();
}

fn the_rights_survive_a_restart() {
    storage::load_db();
    storage::load_json_db();
    the_rights_are_kept();
}

fn the_account_and_rights_are_kept() {
    assert!(elysiandb::api::storage::entity_exists(
        security::USER_ENTITY.as_bytes(),
        b"bob"
    ));
    the_rights_are_kept();
}

fn the_rights_are_kept() {
    assert!(
        acl::get_acl_entity_for_username(b"book", b"bob")
            .unwrap()
            .is_some()
    );
}

fn delete_then_end_the_process() {
    cmd::delete_user();
    let _ = storage::close();
}

fn delete_again_in_a_new_process() {
    assert!(cmd::take_failed());
    storage::load_db();
    storage::load_json_db();
    the_account_and_rights_are_kept();
    cmd::set_stdin(Some(Box::new(Cursor::new(b"bob\n".to_vec()))));

    cmd::delete_user();

    assert!(!elysiandb::api::storage::entity_exists(
        security::USER_ENTITY.as_bytes(),
        b"bob"
    ));
    assert!(
        acl::get_acl_entity_for_username(b"book", b"bob")
            .unwrap()
            .is_none()
    );
}

#[test]
fn test_a_second_deletion_removes_the_rights_the_first_one_kept() {
    let _s = crate::serial();

    let out = output_after(
        libc::ENOSPC,
        b"bob::",
        with_rights_on_books,
        delete_then_end_the_process,
        "bob\n",
        [None, None],
        delete_again_in_a_new_process,
    );

    assert_eq!(
        out.matches("Failed to delete user 'bob': disk full")
            .count(),
        1,
        "{out:?}"
    );
    assert!(
        out.ends_with(&format!("{GOLD}User 'bob' deleted successfully.{RESET}\n")),
        "{out:?}"
    );
    assert!(!cmd::take_failed(), "{out:?}");
}

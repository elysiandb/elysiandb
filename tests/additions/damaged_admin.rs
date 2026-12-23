use std::io::Cursor;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use elysiandb::acl;
use elysiandb::api;
use elysiandb::ariane::LOG_FOLDER;
use elysiandb::backup;
use elysiandb::boot;
use elysiandb::configuration::Config;
use elysiandb::globals;
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::log;
use elysiandb::security::{self, AdminAccount, BasicUser, Role, SecurityError};
use elysiandb::storage;

use crate::entity_lock::ReadGate;
use crate::missing_admin::Captured;
use crate::page_sync::FailingSyncFs;
use crate::process::{Server, binary, spawn};
use crate::pty;
use crate::repair_pages::{Level, copy_folder, damage, pages_of};
use crate::restore::{free_port, run_binary_with};
use crate::tempdir::TempDir;

const ACCOUNTS: &[u8] = b"_elysiandb_core_user";
const PASSWORD: &str = "damaged-admin-test-password";
const NEW_PASSWORD: &[u8] = b"another-test-password";
const DAMAGED: &str = "the admin account is damaged";
const CHECK_THE_DISK: &str = "check the disk and the permissions of the data folder and try again. If it still fails, restore a backup";
const WRITTEN_AGAIN: &str =
    "the admin account was damaged, it is written again with the new password";
const DAMAGED_RECORDS: [&[u8]; 4] = [
    b"{broken",
    b"null ",
    b"[1]",
    br#"{"id":"admin","username":"admin"}"#,
];

fn open(folder: &Path) {
    let _ = storage::close();
    let mut cfg = Config::default();
    cfg.store.folder = folder.to_string_lossy().into_owned();
    cfg.store.shards = 4;
    cfg.security.authentication.enabled = true;
    cfg.security.authentication.mode = "user".to_string();
    globals::set_config(Some(Arc::new(cfg)));
    storage::load_db();
    storage::load_json_db();
}

fn close() {
    let e = storage::engine().expect("the storage engine is not open");
    e.checkpoint()
        .unwrap_or_else(|err| panic!("the checkpoint failed: {err}"));
    drop(e);
    let _ = storage::close();
}

fn put_admin(bytes: &[u8]) {
    let e = storage::engine().expect("the storage engine is not open");
    e.update(|tx| tx.put_bytes(ACCOUNTS, b"admin", bytes.to_vec(), None))
        .unwrap_or_else(|err| panic!("the write failed: {err}"));
}

fn admin_bytes() -> Option<Vec<u8>> {
    let e = storage::engine().expect("the storage engine is not open");
    let doc = e.snapshot(ACCOUNTS).get(b"admin")?;
    doc.bytes().ok().map(|b| b.to_vec())
}

fn damaged_folder(dir: &Path, record: &[u8]) -> PathBuf {
    let folder = dir.join("data");
    open(&folder);
    security::init_admin_user_if_not_exists().expect("init admin");
    put_admin(record);
    close();
    folder
}

fn stored_admin(folder: &Path) -> Option<Vec<u8>> {
    open(folder);
    let found = admin_bytes();
    close();
    found
}

fn config(dir: &Path, folder: &Path, mode: &str) -> (PathBuf, u16) {
    let port = free_port();
    let path = dir.join(format!("{mode}.yaml"));
    let text = format!(
        "store:
  folder: {}
  shards: 4
server:
  http: {{ enabled: true, host: 127.0.0.1, port: {port} }}
  tcp: {{ enabled: false, host: 127.0.0.1, port: 1 }}
security:
  authentication: {{ enabled: true, mode: {mode}, token: damaged-admin-token }}
log: {{ level: info, format: text }}
",
        folder.display()
    );
    std::fs::write(&path, text).unwrap_or_else(|err| panic!("{err}"));
    (path, port)
}

#[test]
fn test_a_damaged_admin_is_never_replaced_at_start() {
    let _serial = crate::serial();
    for record in DAMAGED_RECORDS {
        let dir = TempDir::new();
        let folder = damaged_folder(dir.path(), record);

        for mode in ["basic", "user"] {
            for password in ["", PASSWORD] {
                let (path, _) = config(dir.path(), &folder, mode);
                let (code, text) = run_binary_with(&path, &[], password, "");
                assert_eq!(code, Some(1), "{mode} {password:?}: {text}");
                assert!(text.contains(DAMAGED), "{mode}: {text}");
            }
        }

        assert_eq!(stored_admin(&folder), Some(record.to_vec()));
    }
}

#[test]
fn test_a_damaged_admin_does_not_stop_a_server_without_passwords() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let folder = damaged_folder(dir.path(), b"{broken");

    let (path, port) = config(dir.path(), &folder, "token");
    let server = spawn(&binary(), &path, port, &folder, Some(PASSWORD));
    let log = server.log.string();
    assert!(log.contains(DAMAGED), "{log}");
    assert!(
        log.contains("accounts are not used in this authentication mode"),
        "{log}"
    );
    server.terminate();

    assert_eq!(stored_admin(&folder), Some(b"{broken".to_vec()));
}

#[test]
fn test_commands_that_use_accounts_refuse_a_damaged_admin() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let folder = damaged_folder(dir.path(), b"{broken");
    let (path, _) = config(dir.path(), &folder, "user");
    let exported = dir.path().join("exported").to_string_lossy().into_owned();

    for args in [
        vec!["create-user"],
        vec!["delete-user"],
        vec!["export-legacy", "--output", &exported],
    ] {
        let (code, text) = run_binary_with(&path, &args, PASSWORD, "");
        assert_eq!(code, Some(1), "{args:?}: {text}");
        assert!(text.contains(DAMAGED), "{args:?}: {text}");
    }

    assert_eq!(stored_admin(&folder), Some(b"{broken".to_vec()));
}

#[test]
fn test_changing_the_password_writes_a_damaged_admin_again() {
    let _serial = crate::serial();
    for record in DAMAGED_RECORDS {
        let dir = TempDir::new();
        let folder = dir.path().join("data");
        open(&folder);
        security::init_admin_user_if_not_exists().expect("init admin");
        let session = security::create_session(b"admin", Role::admin(), security::SESSION_TTL)
            .expect("open a session");
        put_admin(record);
        close();

        open(&folder);
        assert_eq!(security::active_session_count(), 1);
        let captured = Captured::default();
        log::set_output(Some(Box::new(captured.clone())), false);
        let repaired = security::change_password_offline(b"admin", NEW_PASSWORD);
        log::set_output(None, false);
        repaired.expect("repair");
        let text = captured.text();
        assert!(text.contains(WRITTEN_AGAIN), "{text}");
        let left = security::get_session(session.id.as_bytes()).expect("read the sessions");
        assert!(left.is_none(), "the session is still open");
        assert_eq!(security::active_session_count(), 0);
        let user = security::authenticate_user(b"admin", NEW_PASSWORD).expect("log in");
        assert!(user.role.is_admin());
        assert!(security::authenticate_user(b"admin", b"admin").is_none());
        assert!(matches!(
            security::check_admin_account(),
            Ok(AdminAccount::Readable)
        ));
        close();
    }
}

#[test]
fn test_a_damaged_admin_is_kept_when_the_key_is_missing() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let folder = damaged_folder(dir.path(), b"{broken");
    std::fs::remove_file(folder.join("users.key")).expect("remove the key");

    open(&folder);
    let err = security::change_password_offline(b"admin", NEW_PASSWORD).expect_err("no key");
    assert!(matches!(err, SecurityError::AdminKeyMissing(_)), "{err:?}");
    assert!(err.to_string().contains("restore a backup"), "{err}");
    assert_eq!(admin_bytes(), Some(b"{broken".to_vec()));
    assert!(!folder.join("users.key").exists(), "a key was created");
    close();
}

#[test]
fn test_an_admin_that_cannot_be_read_is_not_written_again() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let folder = dir.path().join("data");
    open(&folder);
    security::init_admin_user_if_not_exists().expect("init admin");
    close();
    let before = stored_admin(&folder);

    let gate = ReadGate::new();
    let hooks = storage::hooks();
    let mut faulty = hooks.clone();
    faulty.fs = Some(Arc::new(gate.clone()));
    storage::set_hooks(faulty);
    open(&folder);
    let thread = std::thread::current();
    gate.fail_once(thread.name().unwrap_or_default(), LOG_FOLDER);
    let result = security::change_password_offline(b"admin", NEW_PASSWORD);
    let left = gate.disarm();
    close();
    storage::set_hooks(hooks);

    assert_eq!(left, 0, "the account was never read from the log");
    assert!(
        matches!(result, Err(SecurityError::AdminNotChanged(_))),
        "{result:?}"
    );
    assert_eq!(stored_admin(&folder), before);
}

#[test]
fn test_a_refused_repair_is_not_announced() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let folder = damaged_folder(dir.path(), b"{broken");

    let fs = FailingSyncFs::new();
    let hooks = storage::hooks();
    let mut faulty = hooks.clone();
    faulty.fs = Some(Arc::new(fs.clone()));
    storage::set_hooks(faulty);
    open(&folder);
    fs.fill_log_disk_at("admin");
    let captured = Captured::default();
    log::set_output(Some(Box::new(captured.clone())), false);
    let result = security::change_password_offline(b"admin", NEW_PASSWORD);
    log::set_output(None, false);
    let _ = storage::close();
    fs.free_log_disk();
    storage::set_hooks(hooks);

    assert!(
        matches!(result, Err(SecurityError::AdminNotWritten(_))),
        "{result:?}"
    );
    let text = captured.text();
    assert!(!text.contains(WRITTEN_AGAIN), "{text}");
    assert_eq!(stored_admin(&folder), Some(b"{broken".to_vec()));
}

#[test]
fn test_a_damaged_page_of_the_accounts_is_reported() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let folder = dir.path().join("data");
    open(&folder);
    security::init_admin_user_if_not_exists().expect("init admin");
    let e = storage::engine().expect("the storage engine is not open");
    e.update(|tx| {
        for i in 0..2000 {
            let id = format!("reader-{i:05}");
            let account = format!(r#"{{"id":"{id}","username":"{id}"}}"#);
            tx.put_bytes(ACCOUNTS, id.as_bytes(), account.into_bytes(), None)?;
        }
        Ok(())
    })
    .unwrap_or_else(|err| panic!("the write failed: {err}"));
    drop(e);
    close();

    let accounts = String::from_utf8_lossy(ACCOUNTS);
    let leaves = pages_of(&folder, &accounts, "documents", Level::Leaf);
    damage(&folder, leaves.first().expect("a leaf page"));

    let (path, _) = config(dir.path(), &folder, "user");
    for command in ["create-user", "delete-user", "change-password"] {
        let (code, text) = run_binary_with(&path, &[command], PASSWORD, "");
        assert_eq!(code, Some(1), "{command}: {text}");
        assert!(text.contains("cannot read the accounts"), "{text}");
        assert!(!text.contains("change-password`"), "{text}");
        assert!(text.contains(CHECK_THE_DISK), "{text}");
        assert!(!text.contains("user=admin"), "{text}");
    }

    let limited = std::fs::read_to_string(&path)
        .expect("read the configuration")
        .replace("  shards: 4\n", "  shards: 4\n  memory: { limitMB: 256 }\n");
    std::fs::write(&path, limited).expect("write the configuration");
    let (code, text) = run_binary_with(&path, &[], PASSWORD, "");
    assert_eq!(code, Some(1), "{text}");
    assert!(text.contains("cannot read the accounts"), "{text}");
}

#[test]
fn test_a_restore_completes_with_a_damaged_admin() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let folder = damaged_folder(dir.path(), br#"{"id":"admin","username":"admin"}"#);
    let (path, _) = config(dir.path(), &folder, "token");
    let out = dir.path().join("out");
    std::fs::create_dir_all(&out).expect("create the output folder");
    let target = out.to_string_lossy().into_owned();
    let (code, text) = run_binary_with(&path, &["backup", "--output", &target], "", "");
    assert_eq!(code, Some(0), "{text}");
    let archive = std::fs::read_dir(&out)
        .expect("read the output folder")
        .flatten()
        .next()
        .expect("no archive")
        .path();

    let (path, _) = config(dir.path(), &folder, "user");
    let archive = archive.to_string_lossy().into_owned();
    let (code, text) = run_binary_with(&path, &["restore", &archive, "--force"], "", "");
    assert_eq!(code, Some(0), "{text}");
    assert!(text.contains(DAMAGED), "{text}");
    assert_eq!(
        stored_admin(&folder),
        Some(br#"{"id":"admin","username":"admin"}"#.to_vec())
    );

    open(&folder);
    assert!(security::authenticate_user(b"admin", b"admin").is_none());
    assert!(security::authenticate_user(b"admin", PASSWORD.as_bytes()).is_none());
    close();
}

struct Variable;

impl Variable {
    fn set(password: &str) -> Variable {
        unsafe { std::env::set_var(security::ADMIN_PASSWORD_ENV_VAR, password) };
        Variable
    }
}

impl Drop for Variable {
    fn drop(&mut self) {
        unsafe { std::env::remove_var(security::ADMIN_PASSWORD_ENV_VAR) };
    }
}

struct ExitHook;

fn exit_by_panic(code: i32) -> ! {
    std::panic::panic_any(code)
}

impl ExitHook {
    fn install() -> ExitHook {
        log::set_exit_hook(Some(exit_by_panic));
        ExitHook
    }
}

impl Drop for ExitHook {
    fn drop(&mut self) {
        log::set_exit_hook(None);
    }
}

fn healthy_folder(dir: &Path) -> PathBuf {
    let folder = dir.join("data");
    let _variable = Variable::set(PASSWORD);
    open(&folder);
    security::init_admin_user_if_not_exists().expect("init admin");
    close();
    folder
}

fn assert_the_old_password_still_works() {
    assert!(security::authenticate_user(b"admin", PASSWORD.as_bytes()).is_some());
    assert!(security::authenticate_user(b"admin", NEW_PASSWORD).is_none());
}

#[test]
fn test_a_passing_read_failure_at_start_never_replaces_a_healthy_admin() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let folder = healthy_folder(dir.path());
    let before = stored_admin(&folder);
    let variable = Variable::set(&String::from_utf8_lossy(NEW_PASSWORD));

    let gate = ReadGate::new();
    let hooks = storage::hooks();
    let mut faulty = hooks.clone();
    faulty.fs = Some(Arc::new(gate.clone()));
    storage::set_hooks(faulty);
    open(&folder);
    let thread = std::thread::current();
    let name = thread.name().unwrap_or_default();

    gate.fail_once(name, LOG_FOLDER);
    let exit = ExitHook::install();
    let stopped = catch_unwind(AssertUnwindSafe(|| boot::refuse_damaged_admin(false)));
    drop(exit);
    assert_eq!(gate.disarm(), 0, "the account was never read from the log");
    assert_eq!(
        stopped.err().and_then(|p| p.downcast_ref::<i32>().copied()),
        Some(1)
    );

    gate.fail_once(name, LOG_FOLDER);
    let result = security::init_admin_user_if_not_exists();
    assert_eq!(gate.disarm(), 0, "the account was never read from the log");
    assert!(
        matches!(result, Err(SecurityError::AdminUnreadable(_))),
        "{result:?}"
    );
    close();
    storage::set_hooks(hooks);
    assert_eq!(stored_admin(&folder), before);

    open(&folder);
    boot::refuse_damaged_admin(false);
    security::init_admin_user_if_not_exists().expect("a healthy admin");
    assert_the_old_password_still_works();
    close();
    drop(variable);
}

#[test]
fn test_a_passing_read_failure_after_a_restore_never_replaces_the_admin() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let folder = healthy_folder(dir.path());
    let (path, _) = config(dir.path(), &folder, "token");
    let out = dir.path().join("out");
    std::fs::create_dir_all(&out).expect("create the output folder");
    let target = out.to_string_lossy().into_owned();
    let (code, text) = run_binary_with(&path, &["backup", "--output", &target], "", "");
    assert_eq!(code, Some(0), "{text}");
    let archive = std::fs::read_dir(&out)
        .expect("read the output folder")
        .flatten()
        .next()
        .expect("no archive")
        .path();
    let data = std::fs::read(archive).expect("read the archive");
    let _variable = Variable::set(&String::from_utf8_lossy(NEW_PASSWORD));

    let gate = ReadGate::new();
    let hooks = storage::hooks();
    let mut faulty = hooks.clone();
    faulty.fs = Some(Arc::new(gate.clone()));
    faulty.value_cache_bytes = Some(Arc::new(|_: &Config| 1));
    storage::set_hooks(faulty);
    open(&folder);
    let thread = std::thread::current();
    gate.fail_once(thread.name().unwrap_or_default(), LOG_FOLDER);
    let restored = backup::restore(Cursor::new(data.clone()));
    let left = gate.disarm();
    close();
    storage::set_hooks(hooks);

    assert_eq!(left, 0, "the account was never read from the log");
    let err = match restored {
        Ok(_) => panic!("the restore did not stop"),
        Err(err) => err.to_string(),
    };
    assert!(err.contains("cannot read the accounts"), "{err}");

    open(&folder);
    backup::restore(Cursor::new(data)).unwrap_or_else(|err| panic!("restore: {err}"));
    assert_the_old_password_still_works();
    close();
}

fn stored_account(folder: &Path, name: &[u8]) -> Vec<u8> {
    open(folder);
    let e = storage::engine().expect("the storage engine is not open");
    let doc = e.snapshot(ACCOUNTS).get(name).expect("the account");
    let bytes = doc.bytes().expect("read the account").to_vec();
    drop(e);
    close();
    bytes
}

fn change_password_on_terminal(config: &Path, username: &str, password: &[u8]) -> (bool, String) {
    let mut term = pty::open();
    let mut child = Command::new(binary())
        .arg("--config")
        .arg(config)
        .arg("change-password")
        .env_remove("ELYSIANDB_ADMIN_PASSWORD")
        .stdin(Stdio::from(term.slave_copy()))
        .stdout(Stdio::from(term.slave_copy()))
        .stderr(Stdio::from(term.slave_copy()))
        .spawn()
        .expect("start change-password");

    assert!(term.wait_for(b"Enter username: "), "no username prompt");
    term.type_text(format!("{username}\n").as_bytes());
    for prompt in [&b"Enter new password: "[..], b"Re-enter new password: "] {
        assert!(term.wait_for(prompt), "no password prompt");
        std::thread::sleep(Duration::from_millis(300));
        term.type_text(&[password, b"\n"].concat());
    }

    let status = child.wait().expect("wait for change-password");
    term.drain();
    (
        status.success(),
        String::from_utf8_lossy(&term.seen).into_owned(),
    )
}

fn login_status(server: &Server, username: &str, password: &str) -> u16 {
    let body = format!(r#"{{"username":"{username}","password":"{password}"}}"#);
    server
        .call("POST", "/api/security/login", &body)
        .unwrap_or_else(|err| panic!("{err}"))
        .0
}

#[test]
fn test_a_damaged_admin_is_repaired_with_the_server_stopped() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let folder = dir.path().join("data");
    open(&folder);
    security::init_admin_user_if_not_exists().expect("init admin");
    security::create_basic_user(&BasicUser {
        username: b"reader".to_vec(),
        password: PASSWORD.as_bytes().to_vec(),
        role: Role::admin(),
    })
    .expect("create the reader");
    put_admin(b"{broken");
    close();
    let reader = stored_account(&folder, b"reader");

    let (path, port) = config(dir.path(), &folder, "user");
    let (code, text) = run_binary_with(&path, &[], "", "");
    assert_eq!(code, Some(1), "{text}");
    assert!(text.contains(DAMAGED), "{text}");

    let copy = dir.path().join("copy");
    copy_folder(&folder, &copy);

    let new_password = String::from_utf8_lossy(NEW_PASSWORD).into_owned();
    let (changed, text) = change_password_on_terminal(&path, "admin", NEW_PASSWORD);
    assert!(changed, "{text}");
    assert!(text.contains("Password updated successfully"), "{text}");
    assert!(text.contains(WRITTEN_AGAIN), "{text}");

    let server = spawn(&binary(), &path, port, &folder, None);
    assert_eq!(login_status(&server, "admin", &new_password), 200);
    assert_eq!(login_status(&server, "admin", "admin"), 401);
    assert_eq!(login_status(&server, "reader", PASSWORD), 200);
    server.terminate();

    open(&folder);
    let admin = security::authenticate_user(b"admin", NEW_PASSWORD).expect("log in");
    assert!(admin.role.is_admin());
    close();
    assert_eq!(stored_account(&folder, b"reader"), reader);
    assert_eq!(stored_admin(&copy), Some(b"{broken".to_vec()));
}

fn archive_with_an_incomplete_admin(dir: &Path) -> Vec<u8> {
    let source = dir.join("source");
    open(&source);
    security::init_admin_user_if_not_exists().expect("init admin");
    security::create_basic_user(&BasicUser {
        username: b"reader".to_vec(),
        password: PASSWORD.as_bytes().to_vec(),
        role: Role::admin(),
    })
    .expect("create the reader");
    let mut document = Map::from([
        ("id".to_string(), Value::String("kept".to_string())),
        ("title".to_string(), Value::String("archived".to_string())),
    ]);
    assert!(api::write_entity(b"book", &mut document).is_empty());
    acl::init_acl().expect("create the ACLs");
    put_admin(br#"{"id":"admin","username":"admin"}"#);
    close();

    let (path, _) = config(dir, &source, "token");
    let out = dir.join("out");
    std::fs::create_dir_all(&out).expect("create the output folder");
    let target = out.to_string_lossy().into_owned();
    let (code, text) = run_binary_with(&path, &["backup", "--output", &target], "", "");
    assert_eq!(code, Some(0), "{text}");
    let archive = std::fs::read_dir(&out)
        .expect("read the output folder")
        .flatten()
        .next()
        .expect("no archive")
        .path();

    std::fs::read(archive).expect("read the archive")
}

fn wait_for_log(server: &Server, text: &str) {
    for _ in 0..250 {
        if server.log.string().contains(text) {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("{text} is not in the log:\n{}", server.log.string());
}

#[test]
fn test_a_restore_over_http_with_an_incomplete_admin_can_be_repaired() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let archive = archive_with_an_incomplete_admin(dir.path());
    let folder = dir.path().join("data");
    let (path, port) = config(dir.path(), &folder, "user");

    let server = spawn(&binary(), &path, port, &folder, Some(PASSWORD));
    server.login("admin", PASSWORD);
    let answer = server
        .client
        .send("POST", "/api/restore", Some("application/gzip"), &archive)
        .unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(answer.status, 200, "{}", answer.text());
    wait_for_log(&server, DAMAGED);
    assert_eq!(login_status(&server, "admin", PASSWORD), 401);
    server.terminate();

    let (code, text) = run_binary_with(&path, &[], "", "");
    assert_eq!(code, Some(1), "{text}");
    assert!(text.contains(DAMAGED), "{text}");
    assert!(text.contains("elysiandb change-password"), "{text}");

    let new_password = String::from_utf8_lossy(NEW_PASSWORD).into_owned();
    let (changed, text) = change_password_on_terminal(&path, "admin", NEW_PASSWORD);
    assert!(changed, "{text}");
    assert!(text.contains(WRITTEN_AGAIN), "{text}");

    let server = spawn(&binary(), &path, port, &folder, None);
    assert_eq!(login_status(&server, "reader", PASSWORD), 200);
    server.login("admin", &new_password);
    let (status, body) = server.fetch("GET", "/api/book/kept", "", "read the document");
    let body = String::from_utf8_lossy(&body);
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("archived"), "{body}");
    server.terminate();
}

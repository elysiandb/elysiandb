use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use elysiandb::acl;
use elysiandb::api;
use elysiandb::ariane::LOG_FOLDER;
use elysiandb::configuration::Config;
use elysiandb::globals;
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::log;
use elysiandb::security::{self, BasicUser, Role, SecurityError};
use elysiandb::storage;

use crate::entity_lock::ReadGate;
use crate::page_sync::FailingSyncFs;
use crate::process::{binary, spawn};
use crate::restore::{free_port, run_binary_with};
use crate::tempdir::TempDir;

const ACCOUNTS: &[u8] = b"_elysiandb_core_user";
const PASSWORD: &str = "missing-admin-test-password";
const OTHERS_EXIST: &str =
    "the admin account is missing but other accounts exist, no account was changed";
const ADVICE: &str = "Switch to basic or user mode and start once with ELYSIANDB_ADMIN_PASSWORD set to at least 8 characters.";
const ADMIN_DAMAGED: &str = "the admin account is damaged";
const ADMIN_EMPTY: &str =
    "the admin account is empty and there is no other account, no account was changed";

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

fn add_account(name: &str, role: Role) {
    if security::users_key().is_err() {
        security::write_key("0123456789abcdef".repeat(64).as_bytes()).expect("users key");
    }
    security::create_basic_user(&BasicUser {
        username: name.as_bytes().to_vec(),
        password: PASSWORD.as_bytes().to_vec(),
        role,
    })
    .unwrap_or_else(|err| panic!("cannot create the account: {err}"));
}

fn add_other_admin() {
    add_account("other", Role::admin());
}

fn add_reader_with_rights() {
    add_account("reader", Role::user());
    let mut d = Map::from([("id".to_string(), Value::String("i1".to_string()))]);
    assert!(api::write_entity(b"items", &mut d).is_empty());
    acl::init_acl().unwrap_or_else(|err| panic!("{}", String::from_utf8_lossy(err.message())));
    let mut permissions = acl::new_permissions();
    permissions[1] = true;
    acl::update_acl_entity_for_username(b"items", b"reader", permissions)
        .unwrap_or_else(|err| panic!("{}", String::from_utf8_lossy(err.message())));
}

fn bytes_of(entity: &[u8], id: &str) -> Option<Vec<u8>> {
    let e = storage::engine().expect("the storage engine is not open");
    let doc = e.snapshot(entity).get(id.as_bytes())?;
    doc.bytes().ok().map(|b| b.to_vec())
}

fn stored(folder: &Path) -> Vec<Option<Vec<u8>>> {
    open(folder);
    let found = [
        (ACCOUNTS, "admin"),
        (ACCOUNTS, "other"),
        (ACCOUNTS, "reader"),
        (acl::ACL_ENTITY.as_bytes(), "other::items"),
        (acl::ACL_ENTITY.as_bytes(), "reader::items"),
    ]
    .into_iter()
    .map(|(entity, id)| bytes_of(entity, id))
    .collect();
    close();
    found
}

fn put_raw(id: &str, bytes: &[u8]) {
    let e = storage::engine().expect("the storage engine is not open");
    e.update(|tx| tx.put_bytes(ACCOUNTS, id.as_bytes(), bytes.to_vec(), None))
        .unwrap_or_else(|err| panic!("the write failed: {err}"));
}

fn holds_admin(folder: &Path) -> bool {
    open(folder);
    let held = security::basic_user_exists(b"admin");
    close();
    held
}

fn config(dir: &Path, folder: &Path, mode: &str) -> (PathBuf, u16) {
    let port = free_port();
    let path = dir.join(format!("{mode}.yaml"));
    let authentication = match mode {
        "none" => "{ enabled: false, mode: basic }".to_string(),
        mode => format!("{{ enabled: true, mode: {mode}, token: missing-admin-token }}"),
    };
    let text = format!(
        "store:
  folder: {}
  shards: 4
server:
  http: {{ enabled: true, host: 127.0.0.1, port: {port} }}
  tcp: {{ enabled: false, host: 127.0.0.1, port: 1 }}
security:
  authentication: {authentication}
log: {{ level: info, format: text }}
",
        folder.display()
    );
    std::fs::write(&path, text).unwrap_or_else(|err| panic!("{err}"));
    (path, port)
}

fn refused(dir: &Path, folder: &Path, password: &str, message: &str) {
    for mode in ["basic", "user"] {
        let (path, _) = config(dir, folder, mode);
        let (code, text) = run_binary_with(&path, &[], password, "");
        assert_eq!(code, Some(1), "{mode} {password:?}: {text}");
        assert!(text.contains(message), "{mode}: {text}");
    }
}

fn backed_up(dir: &Path, folder: &Path, mode: &str, password: &str) -> PathBuf {
    let (path, _) = config(dir, folder, mode);
    let out = dir.join(format!("out-{mode}-{}", password.len()));
    std::fs::create_dir_all(&out).unwrap_or_else(|err| panic!("{err}"));
    let (code, text) = run_binary_with(
        &path,
        &["backup", "--output", &out.to_string_lossy()],
        password,
        "",
    );
    assert_eq!(code, Some(0), "{text}");
    std::fs::read_dir(&out)
        .unwrap_or_else(|err| panic!("{err}"))
        .flatten()
        .next()
        .expect("no archive")
        .path()
}

fn restored(dir: &Path, folder: &Path, mode: &str, archive: &Path, password: &str) {
    let (path, _) = config(dir, folder, mode);
    let (code, text) = run_binary_with(
        &path,
        &["restore", &archive.to_string_lossy(), "--force"],
        password,
        "",
    );
    assert_eq!(code, Some(0), "{text}");
}

fn login_status(server: &crate::process::Server, user: &str, password: &str) -> u16 {
    let body = format!(r#"{{"username":"{user}","password":"{password}"}}"#);
    server
        .call("POST", "/api/security/login", &body)
        .unwrap_or_else(|err| panic!("{err}"))
        .0
}

fn created_again(dir: &Path, folder: &Path, other: bool) {
    let (path, port) = config(dir, folder, "user");
    let s = spawn(&binary(), &path, port, folder, Some(PASSWORD));
    assert_eq!(login_status(&s, "admin", PASSWORD), 200);
    assert_ne!(login_status(&s, "admin", "admin"), 200);
    if other {
        assert_eq!(login_status(&s, "other", PASSWORD), 200);
    }
    let log = s.log.string();
    assert!(
        log.contains("the admin account was missing, it is created again"),
        "{log}"
    );
    s.terminate();
}

#[test]
fn test_a_missing_admin_is_only_created_with_the_password_from_the_variable() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let folder = dir.path().join("data");
    open(&folder);
    add_other_admin();
    add_reader_with_rights();
    close();
    let before = stored(&folder);
    assert!(before[0].is_none());
    assert!(before[1..].iter().all(Option::is_some));

    refused(dir.path(), &folder, "", OTHERS_EXIST);
    refused(dir.path(), &folder, "short", OTHERS_EXIST);
    assert!(stored(&folder) == before);

    created_again(dir.path(), &folder, true);
    let after = stored(&folder);
    assert!(after[0].is_some());
    assert!(after[1..] == before[1..]);
}

#[test]
fn test_an_empty_admin_is_only_replaced_with_the_password_from_the_variable() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    for (name, other) in [("alone", false), ("with-another", true)] {
        let folder = dir.path().join(name);
        open(&folder);
        if other {
            add_other_admin();
        } else {
            security::write_key("0123456789abcdef".repeat(64).as_bytes())
                .unwrap_or_else(|err| panic!("cannot create the key: {err}"));
        }
        put_raw("admin", b"null");
        close();

        let message = if other { OTHERS_EXIST } else { ADMIN_EMPTY };
        refused(dir.path(), &folder, "", message);
        assert_eq!(stored(&folder)[0].as_deref(), Some(&b"null"[..]));
        created_again(dir.path(), &folder, other);
    }
}

#[test]
fn test_a_damaged_admin_is_not_overwritten_with_the_default_password() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let folder = dir.path().join("data");
    open(&folder);
    add_other_admin();
    put_raw("admin", b"{broken");
    close();

    refused(dir.path(), &folder, "", ADMIN_DAMAGED);
    refused(dir.path(), &folder, PASSWORD, ADMIN_DAMAGED);
    assert_eq!(stored(&folder)[0].as_deref(), Some(&b"{broken"[..]));
}

#[test]
fn test_an_admin_that_cannot_be_read_is_not_overwritten() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let folder = dir.path().join("data");
    open(&folder);
    security::init_admin_user_if_not_exists()
        .unwrap_or_else(|err| panic!("cannot create the admin: {err}"));
    close();
    let before = stored(&folder);

    let gate = ReadGate::new();
    let hooks = storage::hooks();
    let mut faulty = hooks.clone();
    faulty.fs = Some(Arc::new(gate.clone()));
    storage::set_hooks(faulty);
    open(&folder);
    let thread = std::thread::current();
    gate.fail_once(thread.name().unwrap_or_default(), LOG_FOLDER);
    let result = security::init_admin_user_if_not_exists();
    let left = gate.disarm();
    close();
    storage::set_hooks(hooks);

    assert_eq!(left, 0, "the account was never read from the log");
    assert!(
        matches!(result, Err(SecurityError::AdminUnreadable(_))),
        "{result:?}"
    );
    assert!(stored(&folder) == before);
}

#[test]
fn test_a_failed_admin_write_is_refused_and_not_announced() {
    let _serial = crate::serial();
    let dir = TempDir::new();

    for only_the_account in [true, false] {
        let folder = dir.path().join(format!("data-{only_the_account}"));
        open(&folder);
        add_other_admin();
        add_reader_with_rights();
        close();
        let before = stored(&folder);

        let fs = FailingSyncFs::new();
        let hooks = storage::hooks();
        let mut faulty = hooks.clone();
        faulty.fs = Some(Arc::new(fs.clone()));
        storage::set_hooks(faulty);
        open(&folder);
        if only_the_account {
            fs.fill_log_disk_at("admin");
        } else {
            fs.fail_log_writes(true);
        }
        let captured = Captured::default();
        log::set_output(Some(Box::new(captured.clone())), false);
        unsafe { std::env::set_var(security::ADMIN_PASSWORD_ENV_VAR, PASSWORD) };
        let result = security::init_admin_user_if_not_exists();
        unsafe { std::env::remove_var(security::ADMIN_PASSWORD_ENV_VAR) };
        log::set_output(None, false);
        let _ = storage::close();
        fs.fail_log_writes(false);
        fs.free_log_disk();
        storage::set_hooks(hooks);

        assert!(
            matches!(result, Err(SecurityError::AdminNotWritten(_))),
            "{only_the_account}: {result:?}"
        );
        let text = captured.text();
        assert!(!text.contains("it is created again"), "{text}");
        assert!(stored(&folder) == before, "{only_the_account}");
    }
}

#[test]
fn test_without_other_accounts_an_unreadable_key_only_stops_a_server_with_passwords() {
    let _serial = crate::serial();
    let dir = TempDir::new();

    for mode in ["user", "none"] {
        let folder = dir.path().join(format!("data-{mode}"));
        unusable_key(&folder);
        let (path, port) = config(dir.path(), &folder, mode);
        if mode == "user" {
            let (code, text) = run_binary_with(&path, &[], "", "");
            assert_eq!(code, Some(1), "{text}");
            assert!(text.contains("cannot read the users key"), "{text}");
        } else {
            let s = spawn(&binary(), &path, port, &folder, None);
            let log = s.log.string();
            assert!(log.contains("cannot read the users key"), "{log}");
            s.terminate();
        }
        assert!(folder.join(security::KEY_FILENAME).is_dir(), "{mode}");
        assert!(!holds_admin(&folder), "{mode}");
    }
}

#[test]
fn test_an_empty_admin_without_a_key_is_replaced_once_the_key_is_made_again() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let folder = dir.path().join("data");
    open(&folder);
    put_raw("admin", b"null");
    close();
    let key = folder.join(security::KEY_FILENAME);
    assert!(!key.exists());

    refused(
        dir.path(),
        &folder,
        PASSWORD,
        "the users key is missing but accounts exist",
    );
    assert!(!key.exists());
    assert_eq!(stored(&folder)[0].as_deref(), Some(&b"null"[..]));

    std::fs::write(&key, format!("{}\n", "0123456789abcdef".repeat(64)))
        .unwrap_or_else(|err| panic!("{err}"));
    created_again(dir.path(), &folder, false);
}

#[test]
fn test_with_other_accounts_any_failed_admin_creation_refuses_the_start() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let folder = dir.path().join("data");
    open(&folder);
    add_other_admin();
    close();
    unusable_key(&folder);

    for mode in ["basic", "user"] {
        let (path, _) = config(dir.path(), &folder, mode);
        let (code, text) = run_binary_with(&path, &[], PASSWORD, "");

        assert_eq!(code, Some(1), "{mode}: {text}");
        assert!(text.contains("cannot read the users key"), "{text}");
        assert!(!text.contains("it is created again"), "{text}");
    }
    assert!(!holds_admin(&folder));
}

fn unusable_key(folder: &Path) {
    let key = folder.join(security::KEY_FILENAME);
    let _ = std::fs::remove_file(&key);
    std::fs::create_dir_all(&key).unwrap_or_else(|err| panic!("{err}"));
}

#[derive(Clone, Default)]
pub(crate) struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    pub(crate) fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap_or_else(|e| e.into_inner())).into_owned()
    }
}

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

#[test]
fn test_accounts_of_a_type_missing_from_the_list_count() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let folder = dir.path().join("data");
    open(&folder);
    security::write_key("0123456789abcdef".repeat(64).as_bytes()).expect("users key");
    put_raw("other", br#"{"id":"other","username":"other"}"#);
    close();

    refused(dir.path(), &folder, "", OTHERS_EXIST);
    assert!(!holds_admin(&folder));
}

#[test]
fn test_without_passwords_the_server_starts_and_creates_nothing() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let folder = dir.path().join("data");
    open(&folder);
    add_other_admin();
    close();

    for mode in ["none", "token"] {
        let (path, port) = config(dir.path(), &folder, mode);
        let s = spawn(&binary(), &path, port, &folder, Some(PASSWORD));
        let log = s.log.string();
        assert!(log.contains(OTHERS_EXIST), "{mode}: {log}");
        assert!(log.contains("accounts are not used"), "{mode}: {log}");
        s.terminate();
        assert!(!holds_admin(&folder), "{mode}");
    }
}

#[test]
fn test_a_command_creates_no_admin_when_accounts_exist() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let folder = dir.path().join("data");
    open(&folder);
    add_other_admin();
    close();

    for password in ["", PASSWORD] {
        backed_up(dir.path(), &folder, "user", password);
        assert!(!holds_admin(&folder), "{password:?}");
    }

    let folder = dir.path().join("unlisted");
    open(&folder);
    security::write_key("0123456789abcdef".repeat(64).as_bytes())
        .unwrap_or_else(|err| panic!("cannot create the key: {err}"));
    put_raw("other", br#"{"id":"other","username":"other"}"#);
    close();
    let (path, _) = config(dir.path(), &folder, "user");
    let out = dir.path().join("out-unlisted");
    std::fs::create_dir_all(&out).unwrap_or_else(|err| panic!("{err}"));
    let (code, text) = run_binary_with(
        &path,
        &["backup", "--output", &out.to_string_lossy()],
        "",
        "",
    );
    assert_eq!(code, Some(0), "{text}");
    assert!(!holds_admin(&folder));
}

#[test]
fn test_the_advice_given_by_a_restore_creates_the_admin() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let source = dir.path().join("source");
    open(&source);
    add_other_admin();
    close();
    let archive = backed_up(dir.path(), &source, "token", "");

    for mode in ["basic", "user"] {
        let folder = dir.path().join(format!("restored-{mode}"));
        let (path, _) = config(dir.path(), &folder, "token");
        let (code, text) = run_binary_with(
            &path,
            &["restore", &archive.to_string_lossy(), "--force"],
            "",
            "",
        );
        assert_eq!(code, Some(0), "{text}");
        assert!(text.contains(ADVICE), "{text}");

        let (path, port) = config(dir.path(), &folder, mode);
        let s = spawn(&binary(), &path, port, &folder, Some(PASSWORD));
        s.terminate();
        assert!(holds_admin(&folder), "{mode}");

        let s = spawn(&binary(), &path, port, &folder, None);
        if mode == "user" {
            assert_eq!(login_status(&s, "admin", PASSWORD), 200);
        }
        s.terminate();
    }
}

#[test]
fn test_no_default_admin_appears_after_a_restore_without_one() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let source = dir.path().join("source");
    open(&source);
    add_other_admin();
    close();
    let archive = backed_up(dir.path(), &source, "token", "");

    let folder = dir.path().join("restored");
    restored(dir.path(), &folder, "token", &archive, "");
    refused(dir.path(), &folder, "", OTHERS_EXIST);
    assert!(!holds_admin(&folder));

    let folder = dir.path().join("restored-with-the-variable");
    restored(dir.path(), &folder, "user", &archive, PASSWORD);
    let (path, port) = config(dir.path(), &folder, "user");
    let s = spawn(&binary(), &path, port, &folder, None);
    assert_eq!(login_status(&s, "admin", PASSWORD), 200);
    assert_eq!(login_status(&s, "other", PASSWORD), 200);
    s.terminate();
}

fn cut_the_first_start(folder: &Path, account_written: bool) {
    open(folder);
    if account_written {
        security::init_admin_user_if_not_exists()
            .unwrap_or_else(|err| panic!("cannot create the admin: {err}"));
    } else {
        security::init_basic_users_storage()
            .unwrap_or_else(|err| panic!("cannot create the accounts: {err}"));
        security::write_key("0123456789abcdef".repeat(64).as_bytes())
            .unwrap_or_else(|err| panic!("cannot create the key: {err}"));
    }
    let e = storage::engine().expect("the storage engine is not open");
    e.flush_log()
        .unwrap_or_else(|err| panic!("the log could not be flushed: {err}"));
    e.abandon();
    drop(e);
    let _ = storage::close();
}

fn copy_folder(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap_or_else(|err| panic!("{err}"));
    for entry in std::fs::read_dir(from)
        .unwrap_or_else(|err| panic!("{err}"))
        .flatten()
    {
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_folder(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap_or_else(|err| panic!("{err}"));
        }
    }
}

fn tear_the_last_batch(folder: &Path) {
    let segment = std::fs::read_dir(folder.join(LOG_FOLDER))
        .unwrap_or_else(|err| panic!("{err}"))
        .flatten()
        .map(|entry| entry.path())
        .max()
        .expect("no log segment");
    let data = std::fs::read(&segment).unwrap_or_else(|err| panic!("{err}"));
    let written = data
        .iter()
        .rposition(|&b| b != 0)
        .expect("an empty log segment");
    std::fs::write(&segment, &data[..written - 2]).unwrap_or_else(|err| panic!("{err}"));
}

#[test]
fn test_a_first_start_cut_while_it_creates_the_admin_is_not_refused() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    for (name, account_written, torn) in [
        ("before", false, false),
        ("after", true, false),
        ("torn", true, true),
    ] {
        let folder = dir.path().join(name);
        cut_the_first_start(&folder, account_written);
        if torn {
            tear_the_last_batch(&folder);
        }
        let copy = dir.path().join(format!("{name}-copy"));
        copy_folder(&folder, &copy);
        assert_eq!(holds_admin(&copy), account_written && !torn, "{name}");

        let (path, port) = config(dir.path(), &folder, "user");
        let s = spawn(&binary(), &path, port, &folder, None);
        assert_eq!(login_status(&s, "admin", "admin"), 200, "{name}");
        s.terminate();
    }
}

#[test]
fn test_a_new_data_folder_still_gets_the_default_admin() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let folder = dir.path().join("data");
    let (path, port) = config(dir.path(), &folder, "user");
    let s = spawn(&binary(), &path, port, &folder, None);
    assert_eq!(login_status(&s, "admin", "admin"), 200);
    s.terminate();
}

use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use elysiandb::api;
use elysiandb::configuration::Config;
use elysiandb::durable::{DirEntry, File, Fs, FsError, OpenFlags, OsFs};
use elysiandb::globals;
use elysiandb::security;
use elysiandb::storage;

use crate::http::Client;
use crate::process::free_port;
use crate::tempdir::TempDir;

const PASSWORD: &str = "key-test-password";
const NEW_PASSWORD: &str = "another-password";
const COMPLETE: usize = 1024;
const WAIT: Duration = Duration::from_secs(60);

struct Folder {
    _dir: TempDir,
    data: PathBuf,
    config: PathBuf,
    backups: PathBuf,
    port: u16,
}

impl Folder {
    fn new() -> Folder {
        Folder::in_mode(Some("user"))
    }

    fn in_mode(mode: Option<&str>) -> Folder {
        let dir = TempDir::new();
        let data = dir.path().join("data");
        let backups = dir.path().join("backups");
        let port = free_port();
        let security = match mode {
            Some(mode) => format!(
                "{{ enabled: true, mode: {mode}, token: a-long-enough-test-token-0123456789 }}"
            ),
            None => "{ enabled: false }".to_string(),
        };
        let config = dir.path().join("elysian.yaml");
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
  authentication: {security}
log: {{ level: info, format: text }}
",
                data.display()
            ),
        )
        .expect("write the configuration");

        Folder {
            _dir: dir,
            data,
            config,
            backups,
            port,
        }
    }

    fn key(&self) -> PathBuf {
        self.data.join("users.key")
    }

    fn key_bytes(&self) -> Option<Vec<u8>> {
        std::fs::read(self.key()).ok()
    }

    fn write_key(&self, data: &[u8]) {
        std::fs::create_dir_all(&self.data).expect("create the data folder");
        std::fs::write(self.key(), data).expect("write the key");
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_elysiandb"));
        command
            .arg("--config")
            .arg(&self.config)
            .args(args)
            .current_dir(self._dir.path())
            .env("ELYSIANDB_ADMIN_PASSWORD", PASSWORD)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn run(&self, args: &[&str]) -> (Option<i32>, String) {
        let child = self.command(args).spawn().expect("run the binary");
        finish(child, args)
    }

    fn confirm(&self, args: &[&str]) -> (Option<i32>, String) {
        let mut child = self
            .command(args)
            .stdin(Stdio::piped())
            .spawn()
            .expect("run the binary");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(b"yes\n")
            .expect("answer");
        finish(child, args)
    }

    fn change_password(&self, user: &str, password: &str) {
        let mut term = crate::pty::open();
        let mut command = self.command(&["change-password"]);
        command
            .stdin(term.slave_copy())
            .stderr(term.slave_copy())
            .stdout(term.slave());
        let mut child = command.spawn().expect("run change-password");
        drop(command);

        for (prompt, answer) in [
            ("Enter username: ", user),
            ("Enter new password: ", password),
            ("Re-enter new password: ", password),
        ] {
            if !term.wait_for(prompt.as_bytes()) {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{prompt}: {}", String::from_utf8_lossy(&term.seen));
            }
            term.type_text(format!("{answer}\n").as_bytes());
        }

        let updated = term.wait_for(b"Password updated successfully");
        term.drain();
        let shown = String::from_utf8_lossy(&term.seen).into_owned();
        if !updated {
            let _ = child.kill();
        }
        let status = child.wait().expect("wait for change-password");
        assert!(updated && status.success(), "{status}: {shown}");
    }

    fn start(&self) -> Started {
        let mut child = self.command(&[]).spawn().expect("run the server");
        let output = collect(&mut child);
        let mut running = Running {
            child,
            output: Some(output),
        };
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(status) = running.child.try_wait().expect("wait for the server") {
                let output = running.output.take().map(join).unwrap_or_default();
                return Started::Stopped(status.code(), output);
            }
            if self
                .client()
                .get("/health")
                .is_ok_and(|answer| answer.status == 200)
            {
                return Started::Up(running);
            }
            assert!(Instant::now() < deadline, "the server never answered");
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn up(&self) -> Running {
        match self.start() {
            Started::Up(running) => running,
            Started::Stopped(code, output) => panic!("the server stopped with {code:?}: {output}"),
        }
    }

    fn refused(&self) -> String {
        match self.start() {
            Started::Up(running) => panic!("the server started: {}", running.stop()),
            Started::Stopped(code, output) => {
                assert_eq!(code, Some(1), "{output}");
                output
            }
        }
    }

    fn client(&self) -> Client {
        let addr: SocketAddr = format!("127.0.0.1:{}", self.port)
            .parse()
            .expect("an address");
        Client::new(addr, Duration::from_secs(20))
    }
}

type Output = [thread::JoinHandle<Vec<u8>>; 2];

fn collect(child: &mut Child) -> Output {
    let mut out = child.stdout.take().expect("stdout");
    let mut err = child.stderr.take().expect("stderr");
    [
        thread::spawn(move || {
            let mut data = Vec::new();
            let _ = out.read_to_end(&mut data);
            data
        }),
        thread::spawn(move || {
            let mut data = Vec::new();
            let _ = err.read_to_end(&mut data);
            data
        }),
    ]
}

fn join(output: Output) -> String {
    output
        .into_iter()
        .map(|reader| String::from_utf8_lossy(&reader.join().unwrap_or_default()).into_owned())
        .collect()
}

fn finish(mut child: Child, args: &[&str]) -> (Option<i32>, String) {
    let output = collect(&mut child);
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(status) = child.try_wait().expect("wait for the command") {
            return (status.code(), join(output));
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{args:?} did not end: {}", join(output));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

enum Started {
    Up(Running),
    Stopped(Option<i32>, String),
}

struct Running {
    child: Child,
    output: Option<Output>,
}

impl Running {
    fn stop(mut self) -> String {
        let _ = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status();
        let _ = self.child.wait();
        self.output.take().map(join).unwrap_or_default()
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn login(client: &Client, password: &str) -> u16 {
    let body = format!(r#"{{"username":"admin","password":"{password}"}}"#);
    client
        .send(
            "POST",
            "/api/security/login",
            Some("application/json"),
            body.as_bytes(),
        )
        .expect("login")
        .status
}

fn seeded() -> Folder {
    let folder = Folder::new();
    folder.up().stop();
    assert_eq!(folder.key_bytes().map(|key| key.len()), Some(COMPLETE));
    folder
}

const MISSING: &str = "the users key is missing but accounts exist";
const UNREADABLE: &str = "cannot read the users key";

#[test]
fn test_a_missing_key_is_not_replaced_when_accounts_exist() {
    let _serial = crate::serial();
    let folder = seeded();
    std::fs::remove_file(folder.key()).expect("remove the key");

    for _ in 0..2 {
        let output = folder.refused();
        assert!(output.contains(MISSING), "{output}");
        assert!(!folder.key().exists(), "a key was created: {output}");
    }
}

#[test]
fn test_an_unusable_key_is_kept_when_accounts_exist() {
    let _serial = crate::serial();
    let folder = seeded();
    let complete = folder.key_bytes().expect("the key");
    let mut half_zero = complete[..512].to_vec();
    half_zero.resize(COMPLETE, 0);

    for (content, message) in [
        (Vec::new(), MISSING),
        (b"  \n".to_vec(), UNREADABLE),
        (vec![0; COMPLETE], UNREADABLE),
        (half_zero, UNREADABLE),
    ] {
        folder.write_key(&content);
        let output = folder.refused();
        assert!(output.contains(message), "{content:?}: {output}");
        assert_eq!(folder.key_bytes(), Some(content), "{output}");
    }

    std::fs::remove_file(folder.key()).expect("remove the key");
    std::fs::create_dir(folder.key()).expect("put a folder in its place");
    let output = folder.refused();
    assert!(output.contains(UNREADABLE), "{output}");
}

#[test]
fn test_a_short_key_is_reported_and_still_used() {
    let _serial = crate::serial();
    let folder = seeded();
    let short = folder.key_bytes().expect("the key")[..512].to_vec();

    let server = folder.up();
    let client = folder.client();
    assert_eq!(login(&client, PASSWORD), 200);
    server.stop();
    folder.write_key(&short);

    let server = folder.up();
    let changed = client
        .send(
            "PUT",
            "/api/security/user/admin/password",
            Some("application/json"),
            br#"{"password":"another-password"}"#,
        )
        .expect("change the password");
    assert_eq!(changed.status, 200, "{}", changed.text());
    server.stop();

    let server = folder.up();
    assert_eq!(login(&folder.client(), "another-password"), 200);
    let output = server.stop();
    assert!(output.contains("shorter than expected"), "{output}");
    assert!(output.contains("length=512"), "{output}");
    assert_eq!(folder.key_bytes(), Some(short));
}

#[test]
fn test_a_key_followed_by_a_newline_is_complete() {
    let _serial = crate::serial();
    let folder = seeded();
    let mut key = folder.key_bytes().expect("the key");
    key.push(b'\n');
    folder.write_key(&key);

    let server = folder.up();
    assert_eq!(login(&folder.client(), PASSWORD), 200);
    let output = server.stop();
    assert!(!output.contains("shorter than expected"), "{output}");
}

#[test]
fn test_a_read_only_key_verifies_passwords() {
    let _serial = crate::serial();
    let folder = seeded();
    std::fs::set_permissions(folder.key(), std::fs::Permissions::from_mode(0o400))
        .expect("protect the key");
    if std::fs::OpenOptions::new()
        .write(true)
        .open(folder.key())
        .is_ok()
    {
        return;
    }

    let server = folder.up();
    assert_eq!(login(&folder.client(), PASSWORD), 200);
    server.stop();
}

type Case = (&'static str, Option<Vec<u8>>, Option<Vec<u8>>, bool);

#[test]
fn test_a_first_start_can_be_resumed() {
    let _serial = crate::serial();
    let complete = "ab".repeat(COMPLETE / 2).into_bytes();
    let cases: [Case; 6] = [
        ("nothing", None, None, false),
        ("an empty key", Some(Vec::new()), None, false),
        ("half a key", Some(complete[..512].to_vec()), None, false),
        ("zeros", Some(vec![0; COMPLETE]), None, false),
        (
            "a leftover temporary file",
            None,
            Some(b"abc".to_vec()),
            false,
        ),
        ("a complete key", Some(complete.clone()), None, true),
    ];

    for (label, key, leftover, keep) in cases {
        let folder = Folder::new();
        std::fs::create_dir_all(&folder.data).expect("create the data folder");
        if let Some(key) = &key {
            folder.write_key(key);
        }
        if let Some(leftover) = &leftover {
            std::fs::write(folder.data.join("users.key.tmp"), leftover).expect("write a leftover");
        }

        let server = folder.up();
        assert_eq!(login(&folder.client(), PASSWORD), 200, "{label}");
        server.stop();

        let stored = folder.key_bytes().expect("the key");
        assert_eq!(stored.len(), COMPLETE, "{label}");
        assert_eq!(stored == complete, keep, "{label}");
        assert!(!folder.data.join("users.key.tmp").exists(), "{label}");
        let mode = std::fs::metadata(folder.key())
            .expect("the key")
            .permissions()
            .mode();
        assert_eq!(mode & 0o077, 0, "{label}");

        folder.up().stop();
    }
}

#[test]
fn test_the_first_start_goes_on_when_the_key_cannot_be_saved() {
    let _serial = crate::serial();
    let folder = Folder::new();
    let blocker = folder.data.join("users.key.tmp");
    std::fs::create_dir_all(blocker.join("inside")).expect("block the key");

    let server = folder.up();
    assert_ne!(login(&folder.client(), PASSWORD), 200);
    let output = server.stop();
    assert!(output.contains("default admin creation failed"), "{output}");
    assert!(!folder.key().exists(), "{output}");

    std::fs::remove_dir_all(&blocker).expect("unblock the key");
    let server = folder.up();
    assert_eq!(login(&folder.client(), PASSWORD), 200);
    server.stop();
}

#[test]
fn test_a_lost_key_can_be_replaced_and_the_password_set_again() {
    let _serial = crate::serial();
    let folder = seeded();
    std::fs::remove_file(folder.key()).expect("remove the key");
    let output = folder.refused();
    assert!(output.contains(MISSING), "{output}");

    let mut key = "c7f0a91b".repeat(COMPLETE / 8).into_bytes();
    key.push(b'\n');
    folder.write_key(&key);
    folder.change_password("admin", NEW_PASSWORD);

    let server = folder.up();
    assert_eq!(login(&folder.client(), NEW_PASSWORD), 200);
    assert_eq!(login(&folder.client(), PASSWORD), 401);
    let output = server.stop();
    assert!(!output.contains("shorter than expected"), "{output}");
    assert_eq!(folder.key_bytes(), Some(key));
}

#[test]
fn test_commands_do_not_replace_a_missing_key() {
    let _serial = crate::serial();
    let folder = seeded();
    std::fs::remove_file(folder.key()).expect("remove the key");
    let exported = folder.data.with_file_name("exported");
    let exported = exported.to_string_lossy().into_owned();

    for args in [
        vec!["create-user"],
        vec!["delete-user"],
        vec!["change-password"],
        vec!["export-legacy", exported.as_str()],
    ] {
        let (code, output) = folder.run(&args);
        assert_eq!(code, Some(1), "{args:?}: {output}");
        assert!(output.contains(MISSING), "{args:?}: {output}");
        assert!(!folder.key().exists(), "{args:?}");
    }

    std::fs::create_dir_all(&folder.backups).expect("create the backup folder");
    let backups = folder.backups.to_string_lossy().into_owned();
    let (code, output) = folder.run(&["backup", "--output", &backups]);
    assert_eq!(code, Some(1), "{output}");
    assert!(!folder.key().exists(), "{output}");
}

#[test]
fn test_restore_and_reset_run_without_the_key() {
    let _serial = crate::serial();
    let folder = seeded();
    std::fs::create_dir_all(&folder.backups).expect("create the backup folder");
    let backups = folder.backups.to_string_lossy().into_owned();
    let (code, output) = folder.run(&["backup", "--output", &backups]);
    assert_eq!(code, Some(0), "{output}");
    let archive = std::fs::read_dir(&folder.backups)
        .expect("the backups")
        .next()
        .expect("an archive")
        .expect("an entry")
        .path();
    let key = folder.key_bytes();
    std::fs::remove_file(folder.key()).expect("remove the key");

    let output = folder.refused();
    assert!(output.contains("`elysiandb restore <file>`"), "{output}");
    let (code, output) = folder.confirm(&["restore", &archive.to_string_lossy()]);
    assert_eq!(code, Some(0), "{output}");
    assert_eq!(folder.key_bytes(), key);

    let server = folder.up();
    assert_eq!(login(&folder.client(), PASSWORD), 200);
    server.stop();

    std::fs::remove_file(folder.key()).expect("remove the key");
    let (code, output) = folder.confirm(&["reset", "--force"]);
    assert_eq!(code, Some(0), "{output}");
    assert!(!folder.data.exists(), "{output}");
}

#[test]
fn test_restore_and_reset_are_not_stopped_by_a_folder_without_accounts() {
    let _serial = crate::serial();
    let source = seeded();
    std::fs::create_dir_all(&source.backups).expect("create the backup folder");
    let backups = source.backups.to_string_lossy().into_owned();
    let (code, output) = source.run(&["backup", "--output", &backups]);
    assert_eq!(code, Some(0), "{output}");
    let archive = std::fs::read_dir(&source.backups)
        .expect("the backups")
        .next()
        .expect("an archive")
        .expect("an entry")
        .path();

    let folder = Folder::new();
    std::fs::create_dir_all(folder.data.join("users.key.tmp").join("inside"))
        .expect("block the key");
    let (code, output) = folder.confirm(&["reset", "--force"]);
    assert_eq!(code, Some(0), "{output}");

    let folder = Folder::new();
    folder.write_key(b"unreadable");
    std::fs::set_permissions(folder.key(), std::fs::Permissions::from_mode(0o000))
        .expect("protect the key");
    let (code, output) = folder.run(&["restore", &archive.to_string_lossy(), "--force"]);
    assert_eq!(code, Some(0), "{output}");
    assert_eq!(folder.key_bytes(), source.key_bytes());
}

#[test]
fn test_a_server_without_passwords_starts_without_the_key() {
    let _serial = crate::serial();
    for mode in [None, Some("token")] {
        let folder = Folder::in_mode(mode);
        folder.up().stop();
        assert!(folder.key().exists(), "{mode:?}");
        std::fs::remove_file(folder.key()).expect("remove the key");

        let output = folder.up().stop();
        assert!(output.contains(MISSING), "{mode:?}: {output}");
        assert!(
            output.contains("accounts are not used in this authentication mode"),
            "{mode:?}: {output}"
        );
        assert!(!folder.key().exists(), "{mode:?}");
    }
}

#[test]
fn test_a_running_server_never_creates_a_key() {
    let _serial = crate::serial();
    let folder = seeded();
    let server = folder.up();
    let admin = folder.client();
    assert_eq!(login(&admin, PASSWORD), 200);

    for content in [
        None,
        Some(Vec::new()),
        Some(b" \n".to_vec()),
        Some(vec![0; COMPLETE]),
    ] {
        match &content {
            Some(content) => folder.write_key(content),
            None => std::fs::remove_file(folder.key()).expect("remove the key"),
        }

        assert_eq!(login(&folder.client(), PASSWORD), 401, "{content:?}");

        let created = admin
            .send(
                "POST",
                "/api/security/user",
                Some("application/json"),
                br#"{"username":"other","password":"other-password","role":"user"}"#,
            )
            .expect("create a user");
        let changed = admin
            .send(
                "PUT",
                "/api/security/user/admin/password",
                Some("application/json"),
                br#"{"password":"another-password"}"#,
            )
            .expect("change the password");
        for answer in [created, changed] {
            assert_eq!(answer.status, 500, "{content:?}: {}", answer.text());
            assert_eq!(
                answer.text(),
                r#"{"error":"cannot read the users key"}"#,
                "{content:?}"
            );
        }

        let backup = admin.get("/api/backup").expect("a backup");
        assert_eq!(backup.status, 500, "{content:?}");
        let me = admin.get("/api/security/me").expect("the session");
        assert_eq!(me.status, 200, "{content:?}");
        assert_eq!(folder.key_bytes(), content, "{content:?}");
    }

    let output = server.stop();
    assert_eq!(
        output
            .matches("cannot read the users key, passwords cannot be verified")
            .count(),
        1,
        "{output}"
    );
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Fault {
    FileSync,
    FolderSync,
}

struct KeySyncFs {
    fault: Fault,
}

struct UnsyncedFile {
    inner: Arc<dyn File>,
    path: PathBuf,
}

fn refused_sync(path: &Path) -> FsError {
    FsError::new("sync", path, io::Error::other("sync refused"))
}

impl File for UnsyncedFile {
    fn read_at(&self, buf: &mut [u8], off: u64) -> (usize, Option<FsError>) {
        self.inner.read_at(buf, off)
    }

    fn write_at(&self, buf: &[u8], off: u64) -> (usize, Option<FsError>) {
        self.inner.write_at(buf, off)
    }

    fn sync(&self) -> Result<(), FsError> {
        Err(refused_sync(&self.path))
    }

    fn truncate(&self, size: u64) -> Result<(), FsError> {
        self.inner.truncate(size)
    }

    fn close(&self) -> Result<(), FsError> {
        self.inner.close()
    }

    fn size(&self) -> Result<u64, FsError> {
        self.inner.size()
    }
}

impl Fs for KeySyncFs {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        let inner = OsFs.open_file(path, flags, mode)?;
        if self.fault != Fault::FileSync {
            return Ok(inner);
        }
        Ok(Arc::new(UnsyncedFile {
            inner,
            path: path.to_path_buf(),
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
        if self.fault == Fault::FolderSync {
            return Err(refused_sync(path));
        }
        OsFs.sync_dir(path)
    }
}

struct OpenStore {
    previous: storage::Hooks,
}

impl OpenStore {
    fn new(folder: &Path) -> OpenStore {
        let _ = storage::close();
        let mut cfg = Config::default();
        cfg.store.folder = folder.to_string_lossy().into_owned();
        cfg.store.shards = 4;
        globals::set_config(Some(Arc::new(cfg)));
        storage::load_db();
        storage::load_json_db();
        OpenStore {
            previous: storage::hooks(),
        }
    }
}

impl Drop for OpenStore {
    fn drop(&mut self) {
        storage::set_hooks(self.previous.clone());
        let _ = storage::close();
    }
}

fn accounts() -> usize {
    api::count_entities(security::USER_ENTITY.as_bytes())
}

#[test]
fn test_no_account_is_created_before_the_key_is_synced() {
    let _serial = crate::serial();
    for stored in [false, true] {
        for fault in [Fault::FileSync, Fault::FolderSync] {
            let dir = TempDir::new();
            let store = OpenStore::new(dir.path());
            if stored {
                std::fs::write(dir.path().join("users.key"), "ab".repeat(COMPLETE / 2))
                    .expect("write the key");
            }

            let mut hooks = store.previous.clone();
            hooks.fs = Some(Arc::new(KeySyncFs { fault }));
            storage::set_hooks(hooks);
            let result = security::init_admin_user_if_not_exists();
            assert!(result.is_err(), "{stored} {fault:?}");
            assert_eq!(accounts(), 0, "{stored} {fault:?}");

            storage::set_hooks(store.previous.clone());
            security::init_admin_user_if_not_exists().expect("init admin");
            assert_eq!(accounts(), 1, "{stored} {fault:?}");
        }
    }
}

#[test]
fn test_an_account_type_without_an_account_or_a_key_is_a_first_start() {
    let _serial = crate::serial();
    for backup in [false, true] {
        let folder = Folder::new();
        std::fs::create_dir_all(&folder.data).expect("create the data folder");
        {
            let _store = OpenStore::new(&folder.data);
            storage::engine()
                .expect("engine")
                .update(|tx| {
                    tx.ensure_type(security::USER_ENTITY.as_bytes());
                    Ok(())
                })
                .expect("create the type");
        }
        {
            let _store = OpenStore::new(&folder.data);
            assert!(api::entity_type_exists(security::USER_ENTITY.as_bytes()));
            assert_eq!(accounts(), 0);
        }
        assert!(!folder.key().exists());

        if backup {
            std::fs::create_dir_all(&folder.backups).expect("create the backup folder");
            let backups = folder.backups.to_string_lossy().into_owned();
            let (code, output) = folder.run(&["backup", "--output", &backups]);
            assert_eq!(code, Some(0), "{output}");
            let _store = OpenStore::new(&folder.data);
            assert_eq!(accounts(), 0);
        }

        let server = folder.up();
        assert_eq!(login(&folder.client(), PASSWORD), 200, "{backup}");
        server.stop();
        assert_eq!(folder.key_bytes().map(|key| key.len()), Some(COMPLETE));
    }
}

#[test]
fn test_the_advised_commands_work_as_written() {
    let _serial = crate::serial();
    let folder = seeded();
    std::fs::create_dir_all(&folder.backups).expect("create the backup folder");
    let backups = folder.backups.to_string_lossy().into_owned();
    let (code, output) = folder.run(&["backup", "--output", &backups]);
    assert_eq!(code, Some(0), "{output}");
    let archive = std::fs::read_dir(&folder.backups)
        .expect("the backups")
        .next()
        .expect("an archive")
        .expect("an entry")
        .path();
    let copy = folder.key_bytes().expect("the key");

    folder.write_key(b"  \n");
    let output = folder.refused();
    assert!(output.contains("`elysiandb restore <file>`"), "{output}");
    let (code, output) = folder.confirm(&["restore", &archive.to_string_lossy()]);
    assert_eq!(code, Some(0), "{output}");
    let server = folder.up();
    assert_eq!(login(&folder.client(), PASSWORD), 200);
    server.stop();

    folder.write_key(&[0; COMPLETE]);
    folder.refused();
    folder.write_key(&copy);
    let server = folder.up();
    assert_eq!(login(&folder.client(), PASSWORD), 200);
    server.stop();
}

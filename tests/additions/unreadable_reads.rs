use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use elysiandb::acl;
use elysiandb::api::{self, BatchOperation, ByteFields, Report, WriteFailure};
use elysiandb::ariane;
use elysiandb::boot;
use elysiandb::durable::{DirEntry, File, Fs, FsError, OpenFlags, OsFs};
use elysiandb::gocompat::json::{self, Map};
use elysiandb::httpd::{Request, RequestCtx};
use elysiandb::log;
use elysiandb::security::{self, BasicUser, Role};
use elysiandb::storage;

use crate::tempdir::TempDir;

const BROKEN: &[u8] = b"{broken";
const FAILED: &str = r#"{"error":"Error processing request"}"#;

fn map(text: &str) -> Map {
    let mut m = Map::new();
    json::unmarshal(text.as_bytes(), &mut m).unwrap_or_else(|e| panic!("{text}: {e}"));
    m
}

fn setup() -> crate::hook::Setup {
    crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = false;
        cfg.api.schema.enabled = true;
    })
}

fn send(method: &str, path: &str, body: &str) -> (u16, String) {
    dispatch(Request::new(), method, path, body)
}

fn send_as(role: Role, name: &str, method: &str, path: &str, body: &str) -> (u16, String) {
    if !security::basic_user_exists(name.as_bytes()) {
        let _ = security::create_basic_user(&BasicUser {
            username: name.as_bytes().to_vec(),
            password: format!("{name}-password").into_bytes(),
            role: role.clone(),
        });
    }
    let session = security::create_session(name.as_bytes(), role, Duration::from_secs(3600))
        .unwrap_or_default();
    let mut req = Request::new();
    req.header
        .set_cookie(security::SESSION_COOKIE_NAME, &session.id);

    dispatch(req, method, path, body)
}

fn dispatch(mut req: Request, method: &str, path: &str, body: &str) -> (u16, String) {
    let h = boot::new_http_handler(boot::new_router());
    req.header.set_method(method);
    req.set_request_uri(path);
    req.header.set_content_type("application/json");
    req.set_body(body.as_bytes());
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    h(&mut ctx);

    (
        ctx.response.status_code(),
        String::from_utf8_lossy(ctx.response.body()).into_owned(),
    )
}

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap_or_else(|e| e.into_inner())).into_owned()
    }
}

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

struct RestoreLog;

impl Drop for RestoreLog {
    fn drop(&mut self) {
        log::set_output(None, false);
    }
}

fn capture_log() -> (Captured, RestoreLog) {
    let captured = Captured::default();
    let _ = log::configure(&log::Options::default());
    log::set_output(Some(Box::new(captured.clone())), false);
    (captured, RestoreLog)
}

fn damage(entity: &str, id: &str) {
    let engine = storage::engine().expect("the store is open");
    engine
        .update(|tx| {
            tx.put_bytes(
                entity.as_bytes(),
                id.as_bytes(),
                BROKEN.to_vec(),
                Some(map(&format!(r#"{{"id":"{id}"}}"#))),
            )
        })
        .unwrap_or_else(|err| panic!("cannot damage {entity}/{id}: {err}"));
}

fn bytes(entity: &str, id: &str) -> Option<Vec<u8>> {
    api::read_entity_bytes_by_id(entity.as_bytes(), id.as_bytes()).map(|b| b.to_vec())
}

fn write(entity: &str, text: &str) {
    assert!(api::write_entity(entity.as_bytes(), &mut map(text)).is_empty());
}

fn assert_failed(reply: (u16, String)) {
    assert_eq!(reply, (500, FAILED.to_string()));
}

#[test]
fn a_nested_write_reads_the_document_it_updates() {
    let _s = setup();
    write("person", r#"{"id":"p1","name":"Ann","city":"Paris"}"#);
    write("book", r#"{"id":"b1","title":"T"}"#);
    damage("person", "p1");

    let body = r#"{"id":"b2","author":{"@entity":"person","id":"p1","name":"Bob"}}"#;
    assert_failed(send("POST", "/api/book", body));
    let put = r#"{"author":{"@entity":"person","id":"p1","name":"Bob"}}"#;
    assert_failed(send("PUT", "/api/book/b1", put));
    let list = format!(r#"[{{"id":"b3","title":"ok"}},{body}]"#);
    assert_failed(send("POST", "/api/book", &list));

    assert_eq!(bytes("person", "p1").as_deref(), Some(BROKEN));
    assert_eq!(bytes("book", "b2"), None);
    assert_eq!(bytes("book", "b3"), None);
    let kept = bytes("book", "b1").expect("b1");
    assert!(!String::from_utf8_lossy(&kept).contains("author"));
}

#[test]
fn a_commit_reads_the_documents_it_updates() {
    let _s = setup();
    write("book", r#"{"id":"b1","title":"T"}"#);
    damage("book", "b1");
    api::take_write_failure();

    let result = api::commit_batch(&[BatchOperation {
        kind: "update".to_string(),
        entity: b"book".to_vec(),
        id: b"b1".to_vec(),
        data: map(r#"{"title":"U"}"#),
        fields: ByteFields::new(),
    }]);
    let err = result.expect_err("the commit succeeded");
    assert!(api::note_write_failure(&err), "{err}");
    assert_eq!(api::take_write_failure(), Some(WriteFailure::Unreadable));
    assert_eq!(bytes("book", "b1").as_deref(), Some(BROKEN));
}

#[test]
fn a_write_reads_the_schema_of_its_entity() {
    let _s = setup();
    write("thing", r#"{"id":"t1","n":1}"#);
    damage("_elysiandb_core_schema", "thing");

    assert_failed(send("POST", "/api/thing", r#"{"id":"t2","n":2}"#));
    assert_eq!(bytes("thing", "t2"), None);

    let deleted = send("DELETE", "/api/thing", "");
    assert!(deleted.0 < 300, "{deleted:?}");
    assert_eq!(bytes("thing", "t1"), None);
    assert_eq!(bytes("_elysiandb_core_schema", "thing"), None);
}

#[test]
fn a_reset_does_not_need_readable_schemas() {
    let _s = setup();
    write("thing", r#"{"id":"t1","n":1}"#);
    damage("_elysiandb_core_schema", "thing");
    api::take_write_failure();

    api::delete_all();

    assert_eq!(api::take_write_failure(), None);
    assert_eq!(bytes("thing", "t1"), None);
}

#[test]
fn a_damaged_document_can_still_be_deleted_or_replaced() {
    let _s = setup();
    write("person", r#"{"id":"p1","name":"Ann"}"#);
    write("person", r#"{"id":"p2","name":"Bob"}"#);
    damage("person", "p1");
    damage("person", "p2");
    api::take_write_failure();

    api::delete_entity_by_id(b"person", b"p2");
    assert_eq!(bytes("person", "p2"), None);
    assert_eq!(
        send("POST", "/api/person", r#"{"id":"p1","name":"New"}"#).0,
        200
    );
    let kept = bytes("person", "p1").expect("p1");
    assert!(String::from_utf8_lossy(&kept).contains("New"));
    assert_eq!(api::take_write_failure(), None);
}

#[derive(Clone)]
struct FailingReadFs {
    failing: Arc<AtomicBool>,
}

impl Fs for FailingReadFs {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        Ok(Arc::new(FailingReadFile {
            file: OsFs.open_file(path, flags, mode)?,
            path: path.to_path_buf(),
            failing: self.failing.clone(),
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

struct FailingReadFile {
    file: Arc<dyn File>,
    path: PathBuf,
    failing: Arc<AtomicBool>,
}

impl File for FailingReadFile {
    fn read_at(&self, buf: &mut [u8], off: u64) -> (usize, Option<FsError>) {
        if self.path.extension().is_some_and(|x| x == "seg") && self.failing.load(Ordering::SeqCst)
        {
            return (
                0,
                Some(FsError::new(
                    "read",
                    &self.path,
                    io::Error::other("injected read failure"),
                )),
            );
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

struct Failing {
    setup: crate::hook::Setup,
    previous: storage::Hooks,
    failing: Arc<AtomicBool>,
}

impl Drop for Failing {
    fn drop(&mut self) {
        self.failing.store(false, Ordering::SeqCst);
        storage::set_hooks(self.previous.clone());
    }
}

impl Failing {
    fn start(mode: &str) -> Failing {
        let previous = storage::hooks();
        let failing = Arc::new(AtomicBool::new(false));
        let mut hooks = previous.clone();
        hooks.fs = Some(Arc::new(FailingReadFs {
            failing: failing.clone(),
        }));
        hooks.value_cache_bytes = Some(Arc::new(|_| 1));
        storage::set_hooks(hooks);
        let setup = crate::hook::setup_with(|cfg| {
            cfg.api.hooks.enabled = false;
            cfg.api.schema.enabled = true;
            cfg.security.authentication.enabled = !mode.is_empty();
            cfg.security.authentication.mode = mode.to_string();
        });

        Failing {
            setup,
            previous,
            failing,
        }
    }

    fn reads_fail(&self) {
        let _ = &self.setup;
        storage::close().expect("close the store");
        storage::load_db();
        self.failing.store(true, Ordering::SeqCst);
    }

    fn reads_work(&self) {
        self.failing.store(false, Ordering::SeqCst);
    }
}

#[test]
fn a_nested_write_stops_when_the_disk_cannot_be_read() {
    let f = Failing::start("");
    write("person", r#"{"id":"p1","name":"Ann","city":"Paris"}"#);
    f.reads_fail();

    let body = r#"{"id":"b1","author":{"@entity":"person","id":"p1","name":"Bob"}}"#;
    assert_failed(send("POST", "/api/book", body));

    f.reads_work();
    assert_eq!(bytes("book", "b1"), None);
    let kept = bytes("person", "p1").expect("p1");
    assert!(String::from_utf8_lossy(&kept).contains("Paris"));
    assert!(String::from_utf8_lossy(&kept).contains("Ann"));
}

#[test]
fn a_write_stops_when_the_schema_cannot_be_read() {
    let f = Failing::start("");
    write("thing", r#"{"id":"t1","n":1}"#);
    f.reads_fail();

    assert_failed(send("POST", "/api/thing", r#"{"id":"t2","n":2}"#));

    f.reads_work();
    assert_eq!(bytes("thing", "t2"), None);
}

#[test]
fn a_type_is_deleted_when_its_schema_cannot_be_read() {
    let f = Failing::start("");
    write("thing", r#"{"id":"t1","n":1}"#);
    f.reads_fail();

    let (captured, _restore) = capture_log();
    let deleted = send("DELETE", "/api/thing", "");
    assert!(deleted.0 < 300, "{deleted:?}");
    let text = captured.text();
    assert!(
        text.contains("removing an unreadable schema with its entity type"),
        "{text}"
    );

    f.reads_work();
    assert_eq!(bytes("thing", "t1"), None);
    assert_eq!(bytes("_elysiandb_core_schema", "thing"), None);
}

#[test]
fn only_an_admin_deletes_a_type_with_an_unreadable_schema() {
    let f = Failing::start("user");
    write("thing", r#"{"id":"t1","n":1}"#);
    damage("_elysiandb_core_schema", "thing");

    let refused = send_as(Role::user(), "carol", "DELETE", "/api/thing", "");
    assert_eq!(refused.0, 403, "{refused:?}");
    assert!(bytes("thing", "t1").is_some());
    assert_eq!(
        bytes("_elysiandb_core_schema", "thing").as_deref(),
        Some(BROKEN)
    );

    let deleted = send_as(Role::admin(), "root", "DELETE", "/api/thing", "");
    assert!(deleted.0 < 300, "{deleted:?}");
    assert_eq!(bytes("thing", "t1"), None);

    let text = r#"{"id":"t2","label":"new"}"#;
    let created = send_as(Role::admin(), "root", "POST", "/api/thing", text);
    assert_eq!(created.0, 200, "{created:?}");
    let schema = bytes("_elysiandb_core_schema", "thing").expect("a new schema");
    let schema = String::from_utf8_lossy(&schema);
    assert!(schema.contains("label"), "{schema}");
    assert!(!schema.contains("\"n\""), "{schema}");
    drop(f);
}

#[test]
fn a_commit_over_an_unreadable_document_answers_500() {
    let _s = setup();
    write("book", r#"{"id":"b1","title":"T"}"#);
    let begun = send("POST", "/api/tx/begin", "");
    let id = begun
        .1
        .split('"')
        .nth(3)
        .expect("a transaction id")
        .to_string();
    let added = send(
        "PUT",
        &format!("/api/tx/{id}/entity/book/b1"),
        r#"{"title":"U"}"#,
    );
    assert_eq!(added.0, 200, "{added:?}");
    damage("book", "b1");

    assert_failed(send("POST", &format!("/api/tx/{id}/commit"), ""));

    assert_eq!(bytes("book", "b1").as_deref(), Some(BROKEN));
}

#[test]
fn a_damaged_document_is_reported_once_a_minute() {
    let _s = setup();
    write("person", r#"{"id":"p1","name":"Ann"}"#);
    damage("person", "p1");
    api::forget_unreadable_reports();
    let (captured, _restore) = capture_log();

    let body = r#"{"id":"b1","author":{"@entity":"person","id":"p1","name":"Bob"}}"#;
    assert_failed(send("POST", "/api/book", body));
    assert_failed(send("POST", "/api/book", body));

    let text = captured.text();
    let lines: Vec<&str> = text
        .lines()
        .filter(|l| l.contains("a stored document cannot be read"))
        .collect();
    assert_eq!(lines.len(), 1, "{text}");
    assert!(lines[0].contains("entity=person id=p1 err="), "{text}");
    assert!(!text.contains("write failed"), "{text}");
}

#[test]
fn reports_are_limited_in_time_and_number() {
    let start = Instant::now();
    let mut reports = api::UnreadableReports::new();
    assert_eq!(
        reports.note(start, b"e", b"1"),
        Report::Document { suppressed: 0 }
    );
    assert_eq!(reports.note(start, b"e", b"1"), Report::Silent);
    assert_eq!(
        reports.note(start + Duration::from_secs(61), b"e", b"1"),
        Report::Document { suppressed: 1 }
    );

    let mut reports = api::UnreadableReports::new();
    for i in 0..1000u32 {
        reports.note(start, b"e", &i.to_le_bytes());
    }
    assert_eq!(
        reports.note(start, b"e", b"more"),
        Report::Crowded { count: 1 }
    );
    assert_eq!(reports.note(start, b"e", b"again"), Report::Silent);
    assert_eq!(
        reports.note(start + Duration::from_secs(61), b"e", b"later"),
        Report::Document { suppressed: 0 }
    );
}

#[test]
fn a_read_that_fails_while_the_engine_closes_is_a_closed_engine() {
    let dir = TempDir::new();
    let failing = Arc::new(AtomicBool::new(false));
    let open = || {
        ariane::open(ariane::Options {
            folder: dir.path().to_path_buf(),
            shards: 4,
            cache_bytes: 1,
            fs: Some(Arc::new(FailingReadFs {
                failing: failing.clone(),
            })),
            ..ariane::Options::default()
        })
        .expect("open the engine")
    };
    let e = open();
    e.update(|tx| tx.put(b"items", b"i1", &map(r#"{"id":"i1"}"#)))
        .expect("write");
    e.close().expect("close");
    let e = open();

    let closer = e.clone();
    let mut handle = None;
    let result = e.update(|tx| {
        let engine = closer.clone();
        handle = Some(std::thread::spawn(move || engine.close()));
        while !closer.is_closed() {
            std::thread::yield_now();
        }
        failing.store(true, Ordering::SeqCst);
        tx.read(b"items", b"i1");
        Ok(())
    });

    let err = result.expect_err("the update succeeded");
    assert!(ariane::is_error(err.as_ref(), ariane::ERR_CLOSED), "{err}");
    failing.store(false, Ordering::SeqCst);
    handle
        .expect("closing thread")
        .join()
        .expect("close thread")
        .expect("close");
}

fn acl_of(user: &str, entity: &str) -> bool {
    let id = format!("{user}::{entity}");
    api::entity_exists(acl::ACL_ENTITY.as_bytes(), id.as_bytes())
}

fn grant(user: &str, entity: &str) {
    let a = acl::Acl {
        username: user.as_bytes().to_vec(),
        entity: entity.as_bytes().to_vec(),
        permissions: acl::new_permissions(),
    };
    api::write_entity(acl::ACL_ENTITY.as_bytes(), &mut a.to_data_map());
}

#[test]
fn deleting_a_type_removes_the_rights_of_an_unreadable_account() {
    let _f = Failing::start("user");
    write("thing", r#"{"id":"t1"}"#);
    let _ = security::create_basic_user(&BasicUser {
        username: b"carol".to_vec(),
        password: b"carol-password".to_vec(),
        role: Role::user(),
    });
    grant("carol", "thing");
    damage(security::USER_ENTITY, "carol");

    let deleted = send_as(Role::admin(), "root", "DELETE", "/api/thing", "");

    assert!(deleted.0 < 300, "{deleted:?}");
    assert!(!acl_of("carol", "thing"));
}

#[test]
fn a_refused_deletion_keeps_the_rights() {
    let fs = crate::page_sync::FailingSyncFs::new();
    let previous = storage::hooks();
    let mut hooks = previous.clone();
    hooks.fs = Some(Arc::new(fs.clone()));
    storage::set_hooks(hooks);
    let _setup = crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = false;
        cfg.security.authentication.enabled = true;
        cfg.security.authentication.mode = "user".to_string();
        cfg.store.durability = "fsync".to_string();
    });
    let _hooks = PreviousHooks(previous);
    write("thing", r#"{"id":"t1"}"#);
    let _ = security::create_basic_user(&BasicUser {
        username: b"carol".to_vec(),
        password: b"carol-password".to_vec(),
        role: Role::user(),
    });
    grant("carol", "thing");

    fs.fail_log_writes(true);
    let refused = send_as(Role::admin(), "root", "DELETE", "/api/thing", "");
    fs.fail_log_writes(false);

    assert!(refused.0 >= 500, "{refused:?}");
    assert!(acl_of("carol", "thing"));
}

struct PreviousHooks(storage::Hooks);

impl Drop for PreviousHooks {
    fn drop(&mut self) {
        storage::set_hooks(self.0.clone());
        let _ = storage::close();
    }
}

fn store_null(entity: &str, id: &str) {
    let engine = storage::engine().expect("the store is open");
    engine
        .update(|tx| tx.put_bytes(entity.as_bytes(), id.as_bytes(), b"null".to_vec(), None))
        .expect("store null");
}

#[test]
fn a_stored_null_is_absent() {
    let _s = setup();
    write("book", r#"{"id":"b1","title":"T"}"#);
    store_null("book", "b1");
    store_null("person", "p1");
    api::take_write_failure();

    let result = api::commit_batch(&[BatchOperation {
        kind: "update".to_string(),
        entity: b"book".to_vec(),
        id: b"b1".to_vec(),
        data: map(r#"{"title":"U"}"#),
        fields: ByteFields::new(),
    }]);
    assert_eq!(
        result.map_err(|e| e.to_string()),
        Err("update failed".to_string())
    );
    let body = r#"{"id":"b2","author":{"@entity":"person","id":"p1","name":"Bob"}}"#;
    assert_eq!(send("POST", "/api/book", body).0, 200);
    assert_eq!(api::take_write_failure(), None);
    let person = bytes("person", "p1").expect("p1");
    assert!(String::from_utf8_lossy(&person).contains("Bob"));
}

#[test]
fn a_write_stops_when_the_manual_schema_cannot_be_read() {
    let f = Failing::start("");
    write("thing", r#"{"id":"t1","n":1}"#);
    api::update_entity_schema(b"thing", &map(r#"{"n":"number"}"#));
    let before = bytes("_elysiandb_core_schema", "thing").expect("a schema");
    f.reads_fail();

    assert_failed(send("POST", "/api/thing", r#"{"id":"t2","n":"text"}"#));

    f.reads_work();
    assert_eq!(bytes("thing", "t2"), None);
    assert_eq!(bytes("_elysiandb_core_schema", "thing"), Some(before));
}

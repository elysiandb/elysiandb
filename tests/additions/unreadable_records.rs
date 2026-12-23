use std::collections::BTreeMap;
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
use elysiandb::httpd::{Request, RequestCtx, handler};
use elysiandb::httprouter::Router;
use elysiandb::log;
use elysiandb::security::{self, BasicUser, Role};
use elysiandb::storage;
use elysiandb::transport::http::api::destroy_controller;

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
fn an_update_reads_the_schema_of_its_entity() {
    let _s = setup();
    write("thing", r#"{"id":"t1","n":1}"#);
    let before = bytes("thing", "t1");
    damage("_elysiandb_core_schema", "thing");

    assert_failed(send("PUT", "/api/thing/t1", r#"{"n":2}"#));
    assert_failed(send("PUT", "/api/thing", r#"[{"id":"t1","n":2}]"#));

    assert_eq!(bytes("thing", "t1"), before);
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
    marker: &'static [u8],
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

struct FailingReadFile {
    file: Arc<dyn File>,
    path: PathBuf,
    failing: Arc<AtomicBool>,
    marker: &'static [u8],
}

impl File for FailingReadFile {
    fn read_at(&self, buf: &mut [u8], off: u64) -> (usize, Option<FsError>) {
        let (read, err) = self.file.read_at(buf, off);
        if self.path.extension().is_some_and(|x| x == "seg")
            && self.failing.load(Ordering::SeqCst)
            && (self.marker.is_empty()
                || buf[..read]
                    .windows(self.marker.len())
                    .any(|window| window == self.marker))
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
        (read, err)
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
        Failing::on(mode, b"")
    }

    fn on(mode: &str, marker: &'static [u8]) -> Failing {
        let previous = storage::hooks();
        let failing = Arc::new(AtomicBool::new(false));
        let mut hooks = previous.clone();
        hooks.fs = Some(Arc::new(FailingReadFs {
            failing: failing.clone(),
            marker,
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
fn a_copy_holding_a_document_the_disk_cannot_read_is_kept() {
    let f = Failing::on("", b"OnlyOnDisk");
    write("person", r#"{"id":"p1","name":"Ann"}"#);
    write("pet", r#"{"id":"c1","name":"OnlyOnDisk"}"#);
    let held = r#"{"@entity":"person","id":"p1","name":"Old","pet":{"@entity":"pet","id":"c1","name":"Gone"}}"#;
    let other = r#"{"@entity":"person","id":"p1","name":"Old"}"#;
    let link = r#"{"@entity":"person","id":"p1"}"#;
    let doc = map(&format!(r#"{{"id":"b1","lead":{held},"second":{other}}}"#));
    storage::engine()
        .expect("the store is open")
        .update(|tx| tx.put(b"book", b"b1", &doc))
        .expect("seed");
    f.reads_fail();

    let reply = send("PUT", "/api/book/b1", r#"{"title":"X"}"#);

    f.reads_work();
    assert_eq!(reply.0, 200, "{reply:?}");
    assert_eq!(
        api::read_entity_by_id(b"book", b"b1"),
        Some(map(&format!(
            r#"{{"id":"b1","title":"X","lead":{held},"second":{link}}}"#
        )))
    );
    assert_eq!(send("PUT", "/api/book/b1", r#"{"title":"Y"}"#).0, 200);
    assert_eq!(
        api::read_entity_by_id(b"book", b"b1"),
        Some(map(&format!(
            r#"{{"id":"b1","title":"Y","lead":{link},"second":{link}}}"#
        )))
    );
}

#[test]
fn a_write_stops_when_the_schema_cannot_be_read() {
    let f = Failing::start("");
    write("thing", r#"{"id":"t1","n":1}"#);
    f.reads_fail();

    assert_failed(send("POST", "/api/thing", r#"{"id":"t2","n":2}"#));

    f.reads_work();
    assert_eq!(bytes("thing", "t2"), None);
    assert_eq!(send("POST", "/api/thing", r#"{"id":"t2","n":2}"#).0, 200);
}

#[test]
fn a_type_is_kept_when_its_schema_cannot_be_read() {
    let f = Failing::start("");
    write("thing", r#"{"id":"t1","n":1}"#);
    api::update_entity_schema(b"thing", &map(r#"{"n":"number"}"#));
    write("thing", r#"{"id":"t2","n":2}"#);
    let before = bytes("_elysiandb_core_schema", "thing").expect("a schema");
    f.reads_fail();

    let (captured, _restore) = capture_log();
    assert_failed(send("DELETE", "/api/thing", ""));
    let text = captured.text();
    assert!(!text.contains("removing an unreadable schema"), "{text}");
    assert!(!text.contains("entities destroyed"), "{text}");

    f.reads_work();
    assert!(bytes("thing", "t1").is_some());
    assert_eq!(
        bytes("_elysiandb_core_schema", "thing"),
        Some(before.clone())
    );

    let deleted = send("DELETE", "/api/thing", "");
    assert!(deleted.0 < 300, "{deleted:?}");
    assert_eq!(bytes("thing", "t1"), None);
    assert_eq!(bytes("_elysiandb_core_schema", "thing"), Some(before));
}

#[test]
fn a_damaged_schema_is_removed_with_its_type_and_said_once() {
    let _s = setup();
    write("thing", r#"{"id":"t1","n":1}"#);
    damage("_elysiandb_core_schema", "thing");
    let (captured, _restore) = capture_log();

    let deleted = send("DELETE", "/api/thing", "");

    assert!(deleted.0 < 300, "{deleted:?}");
    let text = captured.text();
    assert_eq!(
        text.matches("removing an unreadable schema with its entity type")
            .count(),
        1,
        "{text}"
    );
    assert!(text.contains("entities destroyed"), "{text}");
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
                marker: b"",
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
fn a_type_deletion_that_fails_answers_an_error() {
    let f = Failing::start("");
    write("thing", r#"{"id":"t1","n":1}"#);
    f.reads_fail();

    let mut router = Router::new();
    router.handle("DELETE", "/api/{entity}", handler(destroy_controller));
    let mut req = Request::new();
    req.header.set_method("DELETE");
    req.set_request_uri("/api/thing");
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    router.handler(&mut ctx);

    assert_eq!(ctx.response.status_code(), 500);
    assert_eq!(
        ctx.response.body(),
        br#"{"error":"Error processing request"}"#
    );
    f.reads_work();
    assert!(bytes("thing", "t1").is_some());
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

#[test]
fn a_long_name_is_cut_in_the_log_on_a_character() {
    let _s = setup();
    api::forget_unreadable_reports();
    let (captured, _restore) = capture_log();
    let long = format!("a{}", "é".repeat(600));
    let shown = format!("a{}", "é".repeat(511));
    let document = ariane::Unreadable::new(long.as_bytes(), long.as_bytes(), &"boom");

    api::report_unreadable(&document);

    let text = captured.text();
    assert_eq!(text.matches(&shown).count(), 2, "{text}");
    assert!(!text.contains(&format!("{shown}é")), "{text}");
    assert_eq!(
        document.to_string(),
        format!("cannot read the document {shown} of {shown}: boom")
    );
}

const IMPORT: &str = r#"{"alpha":[{"id":"a2"}],"beta":[{"id":"b2"}]}"#;

fn assert_nothing_imported() {
    assert!(bytes("alpha", "a1").is_some());
    assert!(bytes("beta", "b1").is_some());
    assert_eq!(bytes("alpha", "a2"), None);
    assert_eq!(bytes("beta", "b2"), None);
}

#[test]
fn an_import_over_a_damaged_schema_empties_nothing() {
    let _s = setup();
    write("alpha", r#"{"id":"a1"}"#);
    write("beta", r#"{"id":"b1"}"#);
    damage("_elysiandb_core_schema", "beta");

    assert_failed(send("POST", "/api/import", IMPORT));

    assert_nothing_imported();
}

#[test]
fn an_import_empties_nothing_when_a_schema_cannot_be_read() {
    let f = Failing::start("");
    write("alpha", r#"{"id":"a1"}"#);
    write("beta", r#"{"id":"b1"}"#);
    f.reads_fail();

    assert_failed(send("POST", "/api/import", IMPORT));

    f.reads_work();
    assert_nothing_imported();
}

#[test]
fn an_import_that_meets_an_unreadable_document_says_so() {
    let _s = setup();
    write("person", r#"{"id":"p1","name":"Ann"}"#);
    damage("person", "p1");
    write("book", r#"{"id":"b0"}"#);
    let kept = bytes("book", "b0");
    let book = r#"{"id":"b1","author":{"@entity":"person","id":"p1","name":"Bob"}}"#;

    assert_failed(send(
        "POST",
        "/api/import",
        &format!(r#"{{"book":[{book}]}}"#),
    ));
    assert_eq!(bytes("person", "p1").as_deref(), Some(BROKEN));
    assert_eq!(bytes("book", "b1"), None);

    let mut data = BTreeMap::from([(b"book".to_vec(), vec![map(book)])]);
    let rejected = api::import_all(&mut data);
    let messages: Vec<&str> = rejected
        .iter()
        .flat_map(|r| r.errors.iter().map(|e| e.message.as_str()))
        .collect();
    assert_eq!(messages, ["Error processing request"]);
    assert_eq!(bytes("book", "b1"), None);
    assert_eq!(bytes("book", "b0"), kept);
}

#[test]
fn an_import_reads_only_what_it_writes() {
    let _s = setup();
    write("person", r#"{"id":"p1","name":"Ann"}"#);
    damage("_elysiandb_core_schema", "person");
    write("author", r#"{"id":"a1","name":"Ann"}"#);
    damage("author", "a1");

    let link = r#"{"book":[{"id":"b1","by":{"@entity":"person","id":"p1"}}]}"#;
    assert_eq!(send("POST", "/api/import", link).0, 200);

    let replaced = r#"{"author":[{"id":"a2"}],"book":[{"id":"b2","by":{"@entity":"author","id":"a1","name":"Bob"}}]}"#;
    assert_eq!(send("POST", "/api/import", replaced).0, 200);
    assert!(bytes("book", "b2").is_some());
}

#[test]
fn an_import_keeps_a_nested_document_of_the_entity_it_replaces() {
    let _s = setup();
    write("person", r#"{"id":"p1","name":"Ann"}"#);
    damage("person", "p1");

    let dump = r#"{"person":[{"id":"p2","friend":{"@entity":"person","id":"p1","name":"Bob"}}]}"#;
    assert_eq!(send("POST", "/api/import", dump).0, 200);

    assert_eq!(bytes("person", "p1"), None);
    let holder = bytes("person", "p2").expect("p2");
    assert!(String::from_utf8_lossy(&holder).contains("Bob"));
}

#[test]
fn an_import_does_not_read_a_kept_copy() {
    let _s = setup();
    write("person", r#"{"id":"p1","name":"Ann"}"#);
    damage("person", "p1");

    let dump = r#"{"book":[{"id":"b1","author":{"@entity":"person","id":"p1","name":"Bob"}}],"person":[{"id":"p2"}]}"#;
    assert_eq!(send("POST", "/api/import", dump).0, 200);

    let holder = bytes("book", "b1").expect("b1");
    assert!(String::from_utf8_lossy(&holder).contains("Bob"));
    assert_eq!(bytes("person", "p1"), None);
    assert!(bytes("person", "p2").is_some());
}

#[test]
fn an_import_repairs_a_listed_document_that_is_also_nested() {
    let _s = setup();
    write("person", r#"{"id":"p1","name":"Ann"}"#);
    damage("person", "p1");

    let body = r#"{"book":[{"id":"b1","by":{"@entity":"person","id":"p1","name":"Old"}}],"person":[{"id":"p1","name":"Bob"}]}"#;
    let reply = send("POST", "/api/import", body);

    assert_eq!(reply.0, 200, "{reply:?}");
    let repaired = bytes("person", "p1").expect("p1");
    assert!(String::from_utf8_lossy(&repaired).contains("Bob"));
    assert!(bytes("book", "b1").is_some());
}

#[test]
fn a_new_schema_lets_writes_through_again() {
    let _s = setup();
    write("thing", r#"{"id":"t1","n":1}"#);
    damage("_elysiandb_core_schema", "thing");
    assert_failed(send("POST", "/api/thing", r#"{"id":"t2","n":2}"#));

    let replaced = send(
        "PUT",
        "/api/thing/schema",
        r#"{"fields":{"n":{"type":"number"}}}"#,
    );

    assert_eq!(replaced.0, 200, "{replaced:?}");
    assert_eq!(send("POST", "/api/thing", r#"{"id":"t2","n":2}"#).0, 200);
}

fn open_engine(dir: &TempDir) -> Arc<ariane::Engine> {
    ariane::open(ariane::Options {
        folder: dir.path().to_path_buf(),
        shards: 4,
        ..ariane::Options::default()
    })
    .expect("open the engine")
}

#[test]
fn a_damaged_document_is_present() {
    let dir = TempDir::new();
    let e = open_engine(&dir);
    e.update(|tx| tx.put_bytes(b"items", b"d", BROKEN.to_vec(), None))
        .expect("write");

    e.update(|tx| {
        assert!(tx.exists(b"items", b"d"));
        assert!(!tx.exists(b"items", b"missing"));
        tx.put(b"items", b"i1", &map(r#"{"id":"i1"}"#))
    })
    .expect("an existence check read the content");
    e.close().expect("close");
}

#[test]
fn a_read_that_fails_after_conflicts_still_fails_the_write() {
    let dir = TempDir::new();
    let e = open_engine(&dir);
    e.update(|tx| {
        tx.put(b"items", b"c", &map(r#"{"id":"c"}"#))?;
        tx.put_bytes(b"items", b"d", BROKEN.to_vec(), None)
    })
    .expect("write");

    let other = e.clone();
    let mut calls = 0;
    let result = e.update(|tx| {
        calls += 1;
        tx.read(b"items", b"c");
        if calls <= 8 {
            let writer = other.clone();
            let n = calls;
            std::thread::spawn(move || {
                writer.update(|tx| tx.put(b"items", b"c", &map(&format!(r#"{{"n":{n}}}"#))))
            })
            .join()
            .expect("writer thread")
            .expect("concurrent write");
        } else {
            tx.read(b"items", b"d");
        }
        tx.put(b"items", b"e", &map(r#"{"id":"e"}"#))
    });

    let err = result.expect_err("the update succeeded");
    assert!(
        err.to_string().contains("cannot read the document d"),
        "{err}"
    );
    assert_eq!(calls, 9);
    assert!(e.snapshot(b"items").get(b"e").is_none());
    e.close().expect("close");
}

#[test]
fn a_crowded_table_counts_what_it_did_not_name() {
    let start = Instant::now();
    let later = start + Duration::from_secs(61);
    let mut reports = api::UnreadableReports::new();
    for i in 0..1000u32 {
        reports.note(start, b"e", &i.to_le_bytes());
    }
    reports.note(start, b"e", b"more");
    reports.note(start, b"e", b"again");
    for i in 0..1000u32 {
        reports.note(later, b"e", &i.to_le_bytes());
    }

    assert_eq!(
        reports.note(later, b"e", b"last"),
        Report::Crowded { count: 2 }
    );
}

#[test]
fn a_very_deep_document_does_not_block_its_type() {
    let _s = setup();
    let deep = format!("{}1{}", r#"{"a":"#.repeat(5100), "}".repeat(5100));
    write("thing", r#"{"id":"t1","n":1}"#);
    let before = bytes("_elysiandb_core_schema", "thing").expect("a schema");

    assert_eq!(send("POST", "/api/thing", &deep).0, 200);
    assert_eq!(
        bytes("_elysiandb_core_schema", "thing"),
        Some(before.clone())
    );
    assert_eq!(send("POST", "/api/thing", r#"{"id":"t2","n":2}"#).0, 200);

    assert_eq!(send("POST", "/api/other", &deep).0, 200);
    assert_eq!(bytes("_elysiandb_core_schema", "other"), None);
    assert_eq!(send("POST", "/api/other", r#"{"id":"o2"}"#).0, 200);
}

fn nested_schema(levels: usize) -> String {
    format!(
        r#"{{"fields":{}{{"a":"number"}}{}}}"#,
        r#"{"a":{"fields":"#.repeat(levels - 1),
        "}}".repeat(levels - 1)
    )
}

#[test]
fn a_schema_at_the_deepest_level_is_accepted_and_read_back() {
    let _s = setup();
    write("thing", r#"{"id":"t1"}"#);

    let replaced = send("PUT", "/api/thing/schema", &nested_schema(4999));

    assert_eq!(replaced.0, 200);
    let stored = api::read_entity_by_id(b"_elysiandb_core_schema", b"thing");
    assert!(stored.is_some_and(|schema| schema.contains_key("_manual")));
    assert_eq!(send("POST", "/api/thing", r#"{"id":"t2"}"#).0, 200);
}

#[test]
fn a_schema_one_level_too_deep_is_refused_and_nothing_changes() {
    let _s = setup();
    write("thing", r#"{"id":"t1","n":1}"#);
    let before = bytes("_elysiandb_core_schema", "thing").expect("a schema");
    let refused = (
        400,
        r#"{"error":"schema is too deep: at most 10000 levels"}"#.to_string(),
    );

    assert_eq!(
        send("PUT", "/api/thing/schema", &nested_schema(5000)),
        refused
    );
    assert_eq!(bytes("_elysiandb_core_schema", "thing"), Some(before));

    assert_eq!(
        send("POST", "/api/fresh/create", &nested_schema(5000)),
        refused
    );
    assert_eq!(bytes("_elysiandb_core_schema", "fresh"), None);
    assert!(!api::entity_type_exists(b"fresh"));
}

fn deep_fields(prefix: &str, suffix: &str) -> Vec<u8> {
    format!(
        "{prefix}{}1{}{suffix}",
        r#"{"a":"#.repeat(10001),
        "}".repeat(10001)
    )
    .into_bytes()
}

fn store_schema(entity: &str, value: Vec<u8>) {
    let engine = storage::engine().expect("the store is open");
    engine
        .update(|tx| {
            tx.put_bytes(
                b"_elysiandb_core_schema",
                entity.as_bytes(),
                value.clone(),
                None,
            )
        })
        .expect("store the schema");
}

#[test]
fn a_stored_inferred_schema_that_is_too_deep_is_rewritten() {
    let _s = setup();
    write("thing", r#"{"id":"t1","n":1}"#);
    store_schema("thing", deep_fields(r#"{"fields":"#, r#","id":"thing"}"#));

    assert_eq!(send("POST", "/api/thing", r#"{"id":"t2","n":2}"#).0, 200);

    let schema = api::read_entity_by_id(b"_elysiandb_core_schema", b"thing");
    assert!(schema.is_some());
}

#[test]
fn a_stored_manual_schema_that_is_too_deep_is_kept() {
    let _s = setup();
    write("thing", r#"{"id":"t1","n":1}"#);
    let value = deep_fields(r#"{"_manual":true,"fields":"#, r#","id":"thing"}"#);
    store_schema("thing", value.clone());

    assert_failed(send("POST", "/api/thing", r#"{"id":"t2","n":2}"#));
    assert_eq!(bytes("_elysiandb_core_schema", "thing"), Some(value));

    let replaced = send(
        "PUT",
        "/api/thing/schema",
        r#"{"fields":{"n":{"type":"number"}}}"#,
    );
    assert_eq!(replaced.0, 200, "{replaced:?}");
    assert_eq!(send("POST", "/api/thing", r#"{"id":"t2","n":2}"#).0, 200);
}

#[test]
fn an_inferred_schema_damaged_before_the_depth_limit_is_not_rewritten() {
    let _s = setup();
    write("thing", r#"{"id":"t1","n":1}"#);
    let value = deep_fields(r#"{"fields":{"b":?,"c":"#, r#"},"id":"thing"}"#);
    store_schema("thing", value.clone());

    assert_failed(send("POST", "/api/thing", r#"{"id":"t2","n":2}"#));
    assert_eq!(bytes("_elysiandb_core_schema", "thing"), Some(value));
}

#[test]
fn a_very_deep_document_leaves_a_manual_schema_as_it_was() {
    let _s = setup();
    let deep = format!("{}1{}", r#"{"z":"#.repeat(5100), "}".repeat(5100));
    write("thing", r#"{"id":"t1","n":1}"#);
    api::update_entity_schema(b"thing", &map(r#"{"n":"number"}"#));
    let before = bytes("_elysiandb_core_schema", "thing").expect("a schema");

    assert_eq!(send("POST", "/api/thing", &deep).0, 200);

    assert_eq!(bytes("_elysiandb_core_schema", "thing"), Some(before));
    assert_eq!(send("POST", "/api/thing", r#"{"id":"t2","n":2}"#).0, 200);
}

fn levels(count: usize) -> String {
    format!("{}1{}", r#"{"z":"#.repeat(count), "}".repeat(count))
}

fn with_field(id: &str, depth: usize) -> String {
    format!(r#"{{"id":"{id}","z":{}}}"#, levels(depth - 1))
}

fn schema_bytes(entity: &str) -> Vec<u8> {
    bytes("_elysiandb_core_schema", entity).unwrap_or_else(|| panic!("no schema for {entity}"))
}

fn assert_readable_schema(entity: &str) {
    let schema = api::read_entity_by_id(b"_elysiandb_core_schema", entity.as_bytes());
    assert!(schema.is_some(), "{entity}");
}

#[test]
fn an_inferred_schema_is_recorded_up_to_the_deepest_level() {
    let _s = setup();
    write("fits", r#"{"id":"t1","n":1}"#);
    let before = schema_bytes("fits");
    assert_eq!(send("POST", "/api/fits", &with_field("t2", 4999)).0, 200);
    assert_ne!(schema_bytes("fits"), before);
    assert_readable_schema("fits");

    write("over", r#"{"id":"t1","n":1}"#);
    let before = schema_bytes("over");
    assert_eq!(send("POST", "/api/over", &with_field("t2", 5000)).0, 200);
    assert_eq!(schema_bytes("over"), before);
    assert_eq!(send("POST", "/api/over", r#"{"id":"t3","m":2}"#).0, 200);
    assert_ne!(schema_bytes("over"), before);
}

#[test]
fn no_write_path_records_a_schema_that_is_too_deep() {
    let _s = setup();
    for entity in ["listed", "linked", "updated", "queued"] {
        write(entity, r#"{"id":"t1","n":1}"#);
    }
    write("parent", r#"{"id":"p1"}"#);
    let deep = with_field("t2", 5000);
    let kept = |entity: &str, before: Vec<u8>| {
        assert_eq!(schema_bytes(entity), before, "{entity}");
        assert_readable_schema(entity);
    };

    let before = schema_bytes("listed");
    assert_eq!(send("POST", "/api/listed", &format!("[{deep}]")).0, 200);
    kept("listed", before);

    let before = schema_bytes("linked");
    let nested = format!(
        r#"{{"id":"p2","child":{{"@entity":"linked","id":"t2","z":{}}}}}"#,
        levels(4999)
    );
    assert_eq!(send("POST", "/api/parent", &nested).0, 200);
    kept("linked", before);

    let before = schema_bytes("updated");
    let update = format!(r#"{{"z":{}}}"#, levels(4999));
    assert_eq!(send("PUT", "/api/updated/t1", &update).0, 200);
    kept("updated", before);

    let before = schema_bytes("queued");
    let begun = send("POST", "/api/tx/begin", "");
    let id = begun.1.split('"').nth(3).expect("a transaction id");
    assert_eq!(
        send("POST", &format!("/api/tx/{id}/entity/queued"), &deep).0,
        200
    );
    assert_eq!(send("POST", &format!("/api/tx/{id}/commit"), "").0, 200);
    kept("queued", before);

    let dump = format!(r#"{{"imported":[{deep}]}}"#);
    assert_eq!(send("POST", "/api/import", &dump).0, 200);
    assert!(bytes("imported", "t2").is_some());
    assert!(bytes("_elysiandb_core_schema", "imported").is_none());
}

#[test]
fn a_too_deep_stored_schema_waits_for_an_ordinary_document() {
    let _s = setup();
    write("thing", r#"{"id":"t1","n":1}"#);
    let stored = deep_fields(r#"{"fields":"#, r#","id":"thing"}"#);
    store_schema("thing", stored.clone());

    assert_eq!(send("POST", "/api/thing", &with_field("t2", 5000)).0, 200);
    assert_eq!(schema_bytes("thing"), stored);

    assert_eq!(send("POST", "/api/thing", r#"{"id":"t3","n":3}"#).0, 200);
    assert_readable_schema("thing");
}

#[test]
fn a_type_with_a_too_deep_inferred_schema_is_deleted_whole() {
    let _s = setup();
    write("thing", r#"{"id":"t1","n":1}"#);
    store_schema("thing", deep_fields(r#"{"fields":"#, r#","id":"thing"}"#));

    assert_eq!(send("DELETE", "/api/thing", "").0, 204);

    assert!(bytes("_elysiandb_core_schema", "thing").is_none());
    assert!(bytes("thing", "t1").is_none());
    assert!(!api::entity_type_exists(b"thing"));
}

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use elysiandb::acl;
use elysiandb::api;
use elysiandb::backup;
use elysiandb::cmd;
use elysiandb::configuration::Config;
use elysiandb::globals;
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::gocompat::time::Time;
use elysiandb::security::{self, Role};
use elysiandb::storage;
use elysiandb::transport::http::api as api_controller;

use crate::tempdir::TempDir;

const NAME: &[u8] = b"a\xffb";

fn start(folder: &Path) {
    let _ = storage::close();
    let mut cfg = Config::default();
    cfg.store.folder = folder.to_string_lossy().into_owned();
    cfg.store.shards = 4;
    cfg.api.schema.enabled = true;
    globals::set_config(Some(Arc::new(cfg)));
    storage::load_db();
    storage::load_json_db();
    security::write_key("0123456789abcdef".repeat(64).as_bytes()).expect("users key");
}

fn seed() {
    let mut d = Map::from([("id".to_string(), Value::String("d1".to_string()))]);
    assert!(api::write_entity(NAME, &mut d).is_empty());
    let fields = Map::from([("rank".to_string(), Value::String("number".to_string()))]);
    api::update_entity_schema(NAME, &fields);
    storage::put_key_value(b"kept", b"v").unwrap_or_else(|err| panic!("the write failed: {err}"));
}

fn out(dir: &Path) -> PathBuf {
    let out = dir.join("out");
    std::fs::create_dir_all(&out).unwrap_or_else(|err| panic!("cannot create a folder: {err}"));
    out
}

#[test]
fn test_names_that_are_not_utf_8_fail_the_backup() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    seed();
    let out = out(dir.path());

    let text = match backup::write_file(&out, Time::now()) {
        Ok(_) => panic!("the backup succeeded"),
        Err(err) => err.to_string(),
    };

    assert_eq!(
        text,
        r#"entity names that are not valid UTF-8: 1 ("a\xffb")"#
    );
    assert_eq!(std::fs::read_dir(&out).map(Iterator::count).ok(), Some(0));
    let _ = storage::close();
}

#[test]
fn test_skipping_names_that_are_not_utf_8_writes_an_incomplete_archive() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    seed();
    let out = out(dir.path());

    let (path, manifest) = backup::write_file_skipping_unreadable(&out, Time::now())
        .unwrap_or_else(|err| panic!("the backup failed: {err}"));

    assert!(path.to_string_lossy().ends_with("-incomplete.tar.gz"));
    assert_eq!(
        manifest.missing_summary(),
        r#"2 documents are missing ("_elysiandb_core_schema": 1, "a\xffb": 1)"#
    );

    start(&dir.path().join("target"));
    let file = path.to_string_lossy().into_owned();
    cmd::run_restore(&[file.as_str()], &mut &b"incomplete\n"[..])
        .unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(storage::get_by_key(b"kept").ok(), Some(b"v".to_vec()));
    assert!(api::read_entity_by_id(NAME, b"d1").is_none());
    let _ = storage::close();
}

#[test]
fn test_an_empty_entity_with_a_manual_schema_does_not_stop_the_backup() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    let fields = Map::from([("rank".to_string(), Value::String("number".to_string()))]);
    api::create_entity_type(NAME).unwrap_or_else(|err| panic!("cannot create the type: {err}"));
    api::update_entity_schema(NAME, &fields);
    api::update_entity_schema(b"schema\xffonly", &fields);
    storage::put_key_value(b"kept", b"v").unwrap_or_else(|err| panic!("the write failed: {err}"));
    let out = out(dir.path());

    let (path, manifest) =
        backup::write_file(&out, Time::now()).unwrap_or_else(|err| panic!("{err}"));

    assert_eq!(manifest.format_version, 1);
    assert!(manifest.schemas.is_empty());
    assert!(manifest.entities.is_empty());

    start(&dir.path().join("target"));
    let file = path.to_string_lossy().into_owned();
    cmd::run_restore(&[file.as_str()], &mut &b"yes\n"[..]).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(storage::get_by_key(b"kept").ok(), Some(b"v".to_vec()));
    let _ = storage::close();
}

#[test]
fn test_an_emptied_entity_with_an_inferred_schema_does_not_stop_the_backup() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let data = dir.path().join("data");
    start(&data);
    let mut d = Map::from([
        ("id".to_string(), Value::String("d1".to_string())),
        ("title".to_string(), Value::String("a".to_string())),
    ]);
    assert!(api::write_entity(NAME, &mut d).is_empty());
    assert_eq!(request("DELETE", b"/api/a\xffb/d1", ""), 204);
    storage::checkpoint().unwrap_or_else(|err| panic!("the checkpoint failed: {err}"));
    start(&data);
    let schema = api::get_entity_schema(NAME);
    assert!(schema.is_some_and(|s| !s.contains_key("_manual")));
    let captured = Captured::default();
    elysiandb::log::set_output(Some(Box::new(captured.clone())), false);

    let written = backup::write_file(&out(dir.path()), Time::now());

    elysiandb::log::set_output(None, false);
    let (_, manifest) = written.unwrap_or_else(|err| panic!("the backup failed: {err}"));
    assert_eq!(manifest.format_version, 1);
    assert!(manifest.schemas.is_empty());
    assert!(manifest.entities.is_empty());
    let text = String::from_utf8_lossy(&captured.0.lock().unwrap_or_else(|err| err.into_inner()))
        .into_owned();
    assert!(text.contains("it is left out of the archive"), "{text}");
    assert!(text.contains(r"a\\xffb"), "{text}");
    let _ = storage::close();
}

#[test]
fn test_an_entity_with_an_unreadable_document_still_fails_the_backup() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let data = dir.path().join("data");
    start(&data);
    let mut d = Map::from([
        ("id".to_string(), Value::String("d1".to_string())),
        ("title".to_string(), Value::String("a".to_string())),
    ]);
    assert!(api::write_entity(NAME, &mut d).is_empty());
    storage::engine()
        .expect("the storage engine is not open")
        .update(|tx| tx.put_bytes(NAME, b"d1", b"{broken".to_vec(), None))
        .unwrap_or_else(|err| panic!("the write failed: {err}"));
    storage::checkpoint().unwrap_or_else(|err| panic!("the checkpoint failed: {err}"));
    start(&data);
    let schema = api::get_entity_schema(NAME);
    assert!(schema.is_some_and(|s| !s.contains_key("_manual")));
    assert!(api::read_entity_by_id(NAME, b"d1").is_none());
    let out = out(dir.path());

    let text = match backup::write_file(&out, Time::now()) {
        Ok(_) => panic!("the backup succeeded"),
        Err(err) => err.to_string(),
    };

    assert_eq!(
        text,
        r#"entity names that are not valid UTF-8: 1 ("a\xffb")"#
    );
    assert_eq!(std::fs::read_dir(&out).map(Iterator::count).ok(), Some(0));
    let _ = storage::close();
}

fn answered(method: &str, path: impl AsRef<[u8]>, body: &str) -> (u16, Vec<u8>) {
    let handler = elysiandb::boot::new_http_handler(elysiandb::boot::new_router());
    let mut req = elysiandb::httpd::Request::new();
    req.header.set_method(method);
    req.set_request_uri(path);
    req.header.set_content_type("application/json");
    req.set_body(body.as_bytes());
    let mut ctx = elysiandb::httpd::RequestCtx::new();
    ctx.init(&req, None);
    handler(&mut ctx);
    (ctx.response.status_code(), ctx.response.body().to_vec())
}

fn request(method: &str, path: impl AsRef<[u8]>, body: &str) -> u16 {
    answered(method, path, body).0
}

#[test]
fn test_the_documents_of_an_unwritable_entity_are_deleted_by_the_raw_name() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    let mut d = Map::from([("id".to_string(), Value::String("d1".to_string()))]);
    assert!(api::write_entity(NAME, &mut d).is_empty());
    let out = out(dir.path());
    assert!(backup::write_file(&out, Time::now()).is_err());

    assert_eq!(request("DELETE", "/api/a%FFb", ""), 204);
    assert!(api::read_entity_by_id(NAME, b"d1").is_some());
    assert_eq!(request("DELETE", b"/api/a\xffb", ""), 204);

    backup::write_file(&out, Time::now()).unwrap_or_else(|err| panic!("the backup failed: {err}"));
    let _ = storage::close();
}

#[test]
fn test_an_entity_with_an_empty_name_is_saved_and_restored() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    let mut d = Map::from([("id".to_string(), Value::String("d1".to_string()))]);
    assert!(api::write_entity(b"", &mut d).is_empty());
    let (path, _) = backup::write_file(&out(dir.path()), Time::now())
        .unwrap_or_else(|err| panic!("the backup failed: {err}"));

    start(&dir.path().join("target"));
    let file = path.to_string_lossy().into_owned();
    cmd::run_restore(&[file.as_str()], &mut &b"yes\n"[..]).unwrap_or_else(|err| panic!("{err}"));

    assert!(api::read_entity_by_id(b"", b"d1").is_some());
    let (_, manifest) = backup::write_file(&out(&dir.path().join("again")), Time::now())
        .unwrap_or_else(|err| panic!("the backup failed: {err}"));
    assert!(
        manifest
            .entities
            .iter()
            .any(|e| e.name.as_bytes().is_empty())
    );
    let _ = storage::close();
}

fn destroy_as_admin(entity: &[u8]) -> u16 {
    let session = security::create_session(b"admin", Role::admin(), Duration::from_secs(3600))
        .unwrap_or_default();
    let mut req = elysiandb::httpd::Request::new();
    req.header.set_method("DELETE");
    req.header
        .set_cookie(security::SESSION_COOKIE_NAME, &session.id);
    let mut ctx = elysiandb::httpd::RequestCtx::new();
    ctx.init(&req, None);
    ctx.set_param("entity", entity);
    api_controller::destroy_controller(&mut ctx);
    ctx.response.status_code()
}

#[test]
fn test_an_unwritable_entity_is_deleted_with_access_control() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start_with_accounts(&dir.path().join("data"));
    seed();
    assert!(acl::init_acl().is_ok());
    let out = out(dir.path());
    assert!(backup::write_file(&out, Time::now()).is_err());

    assert_eq!(destroy_as_admin(NAME), 204);

    assert!(api::read_entity_by_id(NAME, b"d1").is_none());
    backup::write_file(&out, Time::now()).unwrap_or_else(|err| panic!("the backup failed: {err}"));
    let _ = storage::close();
}

#[test]
fn test_the_access_rules_of_left_out_entities_are_not_archived() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start_with_accounts(&dir.path().join("data"));
    let fields = Map::from([("rank".to_string(), Value::String("number".to_string()))]);
    for name in [NAME, b"a\xfeb", "a\u{fffd}b".as_bytes()] {
        api::create_entity_type(name).unwrap_or_else(|err| panic!("cannot create the type: {err}"));
        api::update_entity_schema(name, &fields);
    }
    assert!(acl::init_acl().is_ok());

    let (path, _) = backup::write_file(&out(dir.path()), Time::now())
        .unwrap_or_else(|err| panic!("the backup failed: {err}"));

    start_with_accounts(&dir.path().join("target"));
    let file = path.to_string_lossy().into_owned();
    cmd::run_restore(&[file.as_str()], &mut &b"yes\n"[..]).unwrap_or_else(|err| panic!("{err}"));
    let real = "admin::a\u{fffd}b".as_bytes();
    assert!(api::read_entity_by_id(acl::ACL_ENTITY.as_bytes(), real).is_some());
    let _ = storage::close();
}

fn start_with_accounts(folder: &Path) {
    let _ = storage::close();
    let mut cfg = Config::default();
    cfg.store.folder = folder.to_string_lossy().into_owned();
    cfg.store.shards = 4;
    cfg.api.schema.enabled = true;
    cfg.security.authentication.enabled = true;
    cfg.security.authentication.mode = "user".to_string();
    globals::set_config(Some(Arc::new(cfg)));
    storage::load_db();
    storage::load_json_db();
    security::init_admin_user_if_not_exists()
        .unwrap_or_else(|err| panic!("cannot create the default admin: {err}"));
}

#[test]
fn test_the_schema_of_an_unwritable_name_is_never_listed_twice() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    let real = "a\u{fffd}b".as_bytes();
    let fields = Map::from([("rank".to_string(), Value::String("number".to_string()))]);
    api::create_entity_type(real).unwrap_or_else(|err| panic!("cannot create the type: {err}"));
    api::update_entity_schema(real, &fields);
    api::update_entity_schema(NAME, &fields);

    let (path, manifest) = backup::write_file(&out(dir.path()), Time::now())
        .unwrap_or_else(|err| panic!("the backup failed: {err}"));

    let schemas: Vec<&[u8]> = manifest.schemas.iter().map(|s| s.as_bytes()).collect();
    assert_eq!(schemas, vec![real]);
    start(&dir.path().join("target"));
    let file = path.to_string_lossy().into_owned();
    cmd::run_restore(&[file.as_str()], &mut &b"yes\n"[..]).unwrap_or_else(|err| panic!("{err}"));
    let _ = storage::close();
}

#[derive(Clone, Default)]
struct Captured(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn test_a_download_answers_an_error_before_any_data() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    seed();
    let failed = backup::current_status().failed;

    let (status, body) = answered("GET", "/api/backup", "");

    assert_eq!(status, 500);
    assert_eq!(body, br#"{"error":"unable to create the backup"}"#);
    assert_eq!(backup::current_status().failed, failed + 1);
    let _ = storage::close();
}

#[test]
fn test_the_log_gives_the_name_in_octal() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    seed();
    let captured = Captured::default();
    elysiandb::log::set_output(Some(Box::new(captured.clone())), false);

    let prepared = backup::prepare(Time::now());

    elysiandb::log::set_output(None, false);
    assert!(prepared.is_err());
    let text = String::from_utf8_lossy(&captured.0.lock().unwrap_or_else(|err| err.into_inner()))
        .into_owned();
    assert!(text.contains("copy its documents"), "{text}");
    assert!(text.contains(r"a\\377b"), "{text}");
    assert!(
        !text.contains("a%FF") && !text.contains('\u{fffd}'),
        "{text}"
    );
    let _ = storage::close();
}

#[test]
fn test_scheduled_backups_keep_the_previous_archives() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    seed();
    let out = out(dir.path());
    let old = [
        "elysiandb-backup-20000101T000000Z.tar.gz",
        "elysiandb-backup-20000102T000000Z.tar.gz",
    ];
    for name in old {
        std::fs::write(out.join(name), b"kept").unwrap_or_else(|err| panic!("cannot write: {err}"));
    }

    let failures = crate::unreadable_reads::failures_of_a_periodic_backup(&out, 3);

    assert_eq!(failures.len(), 3, "{failures:?}");
    for name in old {
        assert_eq!(std::fs::read(out.join(name)).ok(), Some(b"kept".to_vec()));
    }
    assert_eq!(std::fs::read_dir(&out).map(Iterator::count).ok(), Some(2));

    assert_eq!(request("DELETE", b"/api/a\xffb", ""), 204);
    backup::run_periodic(&out.to_string_lossy(), 1);
    assert_eq!(std::fs::read_dir(&out).map(Iterator::count).ok(), Some(1));
    let _ = storage::close();
}

#[test]
fn test_readable_names_are_always_saved() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    for name in ["d\u{e9}s", "a\u{fffd}", "a%FF", ""] {
        let mut d = Map::from([("id".to_string(), Value::String("d1".to_string()))]);
        assert!(api::write_entity(name.as_bytes(), &mut d).is_empty());
    }

    assert_eq!(answered("GET", "/api/backup", "").0, 200);
    let (_, manifest) = backup::write_file(&out(dir.path()), Time::now())
        .unwrap_or_else(|err| panic!("the backup failed: {err}"));

    assert_eq!(manifest.entities.len(), 4);
    let _ = storage::close();
}

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use elysiandb::acl;
use elysiandb::api;
use elysiandb::ariane::unlisted_entities;
use elysiandb::backup;
use elysiandb::configuration::Config;
use elysiandb::globals;
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::gocompat::time::Time;
use elysiandb::httpd;
use elysiandb::security;
use elysiandb::storage;

use crate::tempdir::TempDir;

const DRAFTS: &[u8] = b"drafts";

fn start(folder: &Path) {
    let _ = storage::close();
    let mut cfg = Config::default();
    cfg.store.folder = folder.to_string_lossy().into_owned();
    cfg.store.shards = 4;
    cfg.security.authentication.enabled = true;
    cfg.security.authentication.mode = "user".to_string();
    globals::set_config(Some(Arc::new(cfg)));
    storage::load_db();
    storage::load_json_db();
    security::init_admin_user_if_not_exists()
        .unwrap_or_else(|err| panic!("cannot create the admin: {err}"));
}

fn add(entity: &[u8], id: &str) {
    let mut d = Map::from([("id".to_string(), Value::String(id.to_string()))]);
    assert!(api::write_entity(entity, &mut d).is_empty());
}

fn unlisted(entity: &[u8], id: &str) {
    let e = storage::engine().expect("the storage engine is not open");
    let bytes = format!(r#"{{"id":"{id}"}}"#).into_bytes();
    e.update(|tx| tx.put_bytes(entity, id.as_bytes(), bytes.clone(), None))
        .unwrap_or_else(|err| panic!("the write failed: {err}"));
    assert!(!api::list_entity_types().iter().any(|t| t == entity));
}

fn folder(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::create_dir_all(&path).unwrap_or_else(|err| panic!("cannot create a folder: {err}"));
    path
}

fn state() -> BTreeMap<String, Option<Vec<u8>>> {
    let e = storage::engine().expect("the storage engine is not open");
    [
        (DRAFTS, "d1"),
        (DRAFTS, "d2"),
        (acl::ACL_ENTITY.as_bytes(), "admin::drafts"),
    ]
    .into_iter()
    .map(|(entity, id)| {
        let bytes = e
            .snapshot(entity)
            .get(id.as_bytes())
            .and_then(|d| d.bytes().ok())
            .map(|b| b.to_vec());
        (format!("{}/{id}", String::from_utf8_lossy(entity)), bytes)
    })
    .collect()
}

fn export() -> String {
    let handler = elysiandb::boot::new_http_handler(elysiandb::boot::new_router());
    let mut req = httpd::Request::new();
    req.header.set_method("GET");
    req.set_request_uri("/api/export");
    let mut ctx = httpd::RequestCtx::new();
    ctx.init(&req, None);
    handler(&mut ctx);
    assert_eq!(ctx.response.status_code(), 200);
    String::from_utf8_lossy(ctx.response.body()).into_owned()
}

#[test]
fn test_documents_of_an_unlisted_entity_are_saved_and_restored() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    add(b"items", "a");
    unlisted(DRAFTS, "d1");
    unlisted(DRAFTS, "d2");
    unlisted(acl::ACL_ENTITY.as_bytes(), "admin::drafts");
    let before = state();

    let (path, manifest) = backup::write_file(&folder(dir.path(), "out"), Time::now())
        .unwrap_or_else(|err| panic!("the backup failed: {err}"));
    let drafts = manifest
        .entities
        .iter()
        .find(|e| e.name.as_bytes() == DRAFTS)
        .expect("drafts is not in the archive");

    assert_eq!(drafts.documents, 2);

    start(&dir.path().join("target"));
    let file = std::fs::File::open(&path).unwrap_or_else(|err| panic!("{err}"));
    backup::restore(file).unwrap_or_else(|err| panic!("{err}"));

    assert_eq!(state(), before);
    assert!(api::list_entity_types().iter().any(|t| t == DRAFTS));
    let _ = storage::close();
}

#[test]
fn test_a_deleted_entity_is_not_unlisted() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    add(b"items", "a");
    add(DRAFTS, "d1");
    api::delete_all_entities(DRAFTS);
    unlisted(b"kept", "k1");
    api::delete_all_entities(b"kept");

    let (_, manifest) = backup::write_file(&folder(dir.path(), "out"), Time::now())
        .unwrap_or_else(|err| panic!("the backup failed: {err}"));

    for name in [DRAFTS, b"kept".as_slice()] {
        assert!(!manifest.entities.iter().any(|e| e.name.as_bytes() == name));
    }
    let _ = storage::close();
}

#[test]
fn test_an_unlisted_name_that_is_not_utf_8_fails_the_backup() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    unlisted(b"a\xffb", "d1");

    let err = match backup::write_file(&folder(dir.path(), "out"), Time::now()) {
        Ok(_) => panic!("the backup succeeded"),
        Err(err) => err.to_string(),
    };

    assert!(err.contains(r#""a\xffb""#), "{err}");
    let _ = storage::close();
}

#[test]
fn test_the_export_holds_unlisted_entities_but_no_accounts() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    let mut cfg = (*globals::config().expect("no configuration")).clone();
    cfg.security.authentication.enabled = false;
    globals::set_config(Some(Arc::new(cfg)));
    unlisted(DRAFTS, "d1");
    unlisted(acl::ACL_ENTITY.as_bytes(), "bob::drafts");

    let body = export();

    assert!(body.contains(r#""drafts":[{"id":"d1"}]"#), "{body}");
    assert!(!body.contains(acl::ACL_ENTITY), "{body}");
    assert!(!body.contains(security::USER_ENTITY), "{body}");
    let _ = storage::close();
}

#[test]
fn test_an_entity_deleted_while_the_types_are_read_is_never_unlisted() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    let e = storage::engine().expect("the storage engine is not open");
    let stop = std::sync::atomic::AtomicBool::new(false);

    std::thread::scope(|scope| {
        scope.spawn(|| {
            for _ in 0..200 {
                add(DRAFTS, "d1");
                api::delete_all_entities(DRAFTS);
            }
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        while !stop.load(std::sync::atomic::Ordering::SeqCst) {
            let (snapshots, types) = e.snapshot_with_types();
            assert!(unlisted_entities(&types, &snapshots).is_empty());
        }
    });
    let _ = storage::close();
}

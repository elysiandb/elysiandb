use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use elysiandb::acl::{self, Acl, Permission};
use elysiandb::api;
use elysiandb::ariane::{
    self, Engine, INDEX_FILTER, INDEX_SORT, IndexSpec, LOG_FOLDER, Options, composite_spec,
};
use elysiandb::backup;
use elysiandb::cmd;
use elysiandb::configuration::Config;
use elysiandb::globals;
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::gocompat::time::Time;
use elysiandb::httpd::{
    Request, RequestCtx, STATUS_INTERNAL_SERVER_ERROR, STATUS_NO_CONTENT, STATUS_NOT_FOUND,
};
use elysiandb::journal;
use elysiandb::log;
use elysiandb::query::{Filters, Ops};
use elysiandb::schema::SCHEMA_ENTITY;
use elysiandb::security;
use elysiandb::storage;
use elysiandb::transport::http::api as api_controller;

use crate::entity_lock::ReadGate;
use crate::restore::{free_port, run_binary, write_config};
use crate::tempdir::TempDir;
use crate::unreadable_reads::failures_of_a_periodic_backup;

#[derive(Clone, Default)]
struct Captured(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Captured {
    fn text(&self) -> String {
        let bytes = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

struct RestoreLog;

impl Drop for RestoreLog {
    fn drop(&mut self) {
        log::set_output(None, false);
    }
}

const ITEMS: &[u8] = b"items";
const ORDERS: &[u8] = b"orders";
const BROKEN: &[u8] = b"{broken";

fn item(id: &str, value: &str, rank: i64) -> Map {
    Map::from([
        ("id".to_string(), Value::String(id.to_string())),
        ("v".to_string(), Value::String(value.to_string())),
        ("rank".to_string(), Value::Int(rank)),
    ])
}

fn open(dir: &Path) -> Arc<Engine> {
    ariane::open(Options {
        folder: dir.to_path_buf(),
        shards: 4,
        durability: journal::Mode::Sync,
        ..Options::default()
    })
    .unwrap_or_else(|err| panic!("cannot open the engine: {err}"))
}

fn specs() -> [IndexSpec; 2] {
    [
        IndexSpec::new(INDEX_SORT, "rank"),
        IndexSpec::new(INDEX_FILTER, "v"),
    ]
}

fn write(e: &Engine, d: &Map, id: &str) {
    e.update(|tx| tx.put(ITEMS, id.as_bytes(), d))
        .unwrap_or_else(|err| panic!("the write failed: {err}"));
}

fn damage(e: &Engine, id: &str, indexed_as: Map) {
    e.update(|tx| {
        tx.put_bytes(
            ITEMS,
            id.as_bytes(),
            BROKEN.to_vec(),
            Some(indexed_as.clone()),
        )
    })
    .unwrap_or_else(|err| panic!("the write failed: {err}"));
}

fn remove(e: &Engine, id: &str) {
    e.update(|tx| {
        tx.delete(ITEMS, id.as_bytes());
        Ok(())
    })
    .unwrap_or_else(|err| panic!("the delete failed: {err}"));
}

fn entries(e: &Engine) -> Vec<i64> {
    specs()
        .iter()
        .map(|spec| {
            assert!(e.ensure_index(ITEMS, spec), "the index is not ready");
            match e.indexed_snapshot(ITEMS).index(spec) {
                Some(view) => view.len(),
                None => panic!("the index cannot be read"),
            }
        })
        .collect()
}

fn keys(e: &Engine) -> Vec<Vec<(Vec<u8>, u32)>> {
    specs()
        .iter()
        .map(|spec| {
            assert!(e.ensure_index(ITEMS, spec), "the index is not ready");
            let view = e.indexed_snapshot(ITEMS).index(spec);
            let mut out = Vec::new();
            view.expect("the index cannot be read")
                .ascend_at(0, |key, seq| {
                    out.push((key.to_vec(), seq));
                    true
                });
            out
        })
        .collect()
}

fn seeded(dir: &Path) -> Arc<Engine> {
    let e = open(dir);
    write(&e, &item("d1", "a", 1), "d1");
    write(&e, &item("d2", "b", 2), "d2");
    assert_eq!(entries(&e), vec![2, 6]);
    damage(&e, "d1", item("d1", "a", 1));
    assert_eq!(entries(&e), vec![2, 6]);
    e
}

fn close(e: &Engine) {
    e.close()
        .unwrap_or_else(|err| panic!("cannot close the engine: {err}"));
}

#[test]
fn test_deleting_an_unreadable_document_leaves_no_index_entry() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let e = seeded(dir.path());

    remove(&e, "d1");

    assert_eq!(entries(&e), vec![1, 3]);
    close(&e);
}

#[test]
fn test_replacing_an_unreadable_document_leaves_no_old_index_entry() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let e = seeded(dir.path());

    write(&e, &item("d1", "c", 3), "d1");

    let other = TempDir::new();
    let clean = open(other.path());
    write(&clean, &item("d1", "c", 3), "d1");
    write(&clean, &item("d2", "b", 2), "d2");
    assert_eq!(keys(&e), keys(&clean));
    close(&clean);
    close(&e);
}

#[test]
fn test_no_index_is_built_over_an_undecodable_document() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let e = open(dir.path());
    write(&e, &item("d1", "a", 1), "d1");
    write(&e, &item("d2", "b", 2), "d2");
    damage(&e, "d1", item("d1", "a", 1));
    let captured = Captured::default();
    log::set_output(Some(Box::new(captured.clone())), false);
    let restore_log = RestoreLog;

    for spec in &specs() {
        assert!(!e.ensure_index(ITEMS, spec), "the index is built");
        assert!(!e.ensure_index(ITEMS, spec), "the index is built");
    }
    drop(restore_log);

    let text = captured.text();
    assert!(
        text.lines()
            .any(|line| line.contains("indexes not built") && line.contains("id=d1")),
        "{text}"
    );

    remove(&e, "d1");
    assert_eq!(e.snapshot(ITEMS).len(), 1);
    close(&e);
    let e = open(dir.path());
    assert_eq!(entries(&e), vec![1, 3]);
    close(&e);
}

#[test]
fn test_an_index_built_in_the_background_drops_an_unreadable_document() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let e = ariane::open(Options {
        folder: dir.path().to_path_buf(),
        shards: 4,
        durability: journal::Mode::Sync,
        background: true,
        ..Options::default()
    })
    .unwrap_or_else(|err| panic!("cannot open the engine: {err}"));
    for n in 0..600 {
        let id = format!("d{n}");
        write(&e, &item(&id, "a", n), &id);
    }
    let spec = &specs()[0];
    wait_entries(&e, spec, 600);
    damage(&e, "d1", item("d1", "a", 1));
    wait_entries(&e, spec, 600);

    remove(&e, "d1");

    wait_entries(&e, spec, 599);
    close(&e);
}

fn wait_entries(e: &Engine, spec: &IndexSpec, want: i64) {
    let start = Instant::now();
    loop {
        if e.ensure_index(ITEMS, spec)
            && let Some(view) = e.indexed_snapshot(ITEMS).index(spec)
            && view.len() == want
        {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "the index never held {want} entries"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn damage_log(dir: &Path, needle: &[u8]) {
    let mut found = 0;
    let log = std::fs::read_dir(dir.join(LOG_FOLDER))
        .unwrap_or_else(|err| panic!("cannot read the log folder: {err}"));
    for entry in log.filter_map(Result::ok) {
        let mut data = std::fs::read(entry.path())
            .unwrap_or_else(|err| panic!("cannot read a segment: {err}"));
        let mut from = 0;
        while let Some(at) = data[from..].windows(needle.len()).position(|w| w == needle) {
            from += at + needle.len();
            data[from - 1] = b' ';
            found += 1;
        }
        std::fs::write(entry.path(), data)
            .unwrap_or_else(|err| panic!("cannot write a segment: {err}"));
    }
    assert!(found > 0, "the document is not in the log");
}

fn damaged_on_disk(dir: &Path) -> Arc<Engine> {
    let e = open(dir);
    write(&e, &item("d1", "needle", 1), "d1");
    write(&e, &item("d2", "b", 2), "d2");
    assert_eq!(entries(&e), vec![2, 6]);
    e.checkpoint()
        .unwrap_or_else(|err| panic!("the checkpoint failed: {err}"));
    close(&e);
    damage_log(dir, br#""v":"needle""#);
    open(dir)
}

#[test]
fn test_a_document_damaged_on_disk_leaves_no_index_entry_once_deleted() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let e = damaged_on_disk(dir.path());

    remove(&e, "d1");

    assert_eq!(entries(&e), vec![1, 3]);
    close(&e);
    let e = open(dir.path());
    assert_eq!(entries(&e), vec![1, 3]);
    close(&e);
}

#[test]
fn test_a_document_damaged_on_disk_leaves_no_old_index_entry_once_replaced() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let e = damaged_on_disk(dir.path());

    write(&e, &item("d1", "c", 3), "d1");

    let other = TempDir::new();
    let clean = open(other.path());
    write(&clean, &item("d1", "c", 3), "d1");
    write(&clean, &item("d2", "b", 2), "d2");
    assert_eq!(keys(&e), keys(&clean));
    close(&clean);
    close(&e);
}

#[test]
fn test_a_read_failure_on_the_old_document_leaves_no_index_entry() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let gate = ReadGate::new();
    let opts = || Options {
        folder: dir.path().to_path_buf(),
        shards: 4,
        durability: journal::Mode::Sync,
        fs: Some(Arc::new(gate.clone())),
        ..Options::default()
    };
    let e = ariane::open(opts()).unwrap_or_else(|err| panic!("{err}"));
    write(&e, &item("d1", "a", 1), "d1");
    write(&e, &item("d2", "b", 2), "d2");
    assert_eq!(entries(&e), vec![2, 6]);
    e.checkpoint()
        .unwrap_or_else(|err| panic!("the checkpoint failed: {err}"));
    close(&e);
    let e = ariane::open(opts()).unwrap_or_else(|err| panic!("{err}"));
    let thread = std::thread::current();
    let name = thread.name().unwrap_or_default();
    gate.fail_once(name, LOG_FOLDER);
    gate.fail_once(name, LOG_FOLDER);

    remove(&e, "d1");
    assert!(gate.disarm() < 2, "the old document was never read");

    assert_eq!(entries(&e), vec![1, 3]);
    close(&e);
}

#[test]
fn test_a_composite_index_put_to_sleep_is_built_again() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(dir.path());
    let entity: &[u8] = b"composed";
    let mut docs: Vec<Map> = (0..4200)
        .map(|n| item(&format!("d{n}"), if n % 2 == 0 { "a" } else { "b" }, n))
        .collect();
    api::write_list_of_entities(entity, &mut docs);
    let e = storage::engine().expect("the storage engine is not open");
    let filter = Filters::from([(b"v".to_vec(), Ops::from([(b"eq".to_vec(), b"a".to_vec())]))]);
    let name = composite_spec(b"v", b"rank").name();
    let wait_ready = || {
        let start = Instant::now();
        loop {
            api::plan(api::ListQuery {
                entity,
                filters: Some(&filter),
                sort_field: b"rank",
                sort_asc: true,
                limit: 10,
                ..api::ListQuery::default()
            });
            if e.index_states()
                .iter()
                .any(|s| s.entity == entity && s.index == name && s.state == "ready")
            {
                return;
            }
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "the composite index is never ready"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    wait_ready();

    e.release_indexes();

    wait_ready();
}

#[test]
fn test_a_replayed_delete_of_an_unreadable_document_leaves_no_index_entry() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let e = seeded(dir.path());
    e.checkpoint()
        .unwrap_or_else(|err| panic!("the checkpoint failed: {err}"));
    remove(&e, "d1");
    e.flush_log()
        .unwrap_or_else(|err| panic!("the log could not be flushed: {err}"));
    e.abandon();

    let e = open(dir.path());

    assert_eq!(e.snapshot(ITEMS).len(), 1);
    assert_eq!(entries(&e), vec![1, 3]);
    close(&e);
}

#[test]
fn test_a_stored_null_document_releases_no_index() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let e = open(dir.path());
    write(&e, &item("d1", "a", 1), "d1");
    assert_eq!(entries(&e), vec![1, 3]);
    e.update(|tx| tx.put_bytes(ITEMS, b"d2", b"null".to_vec(), None))
        .unwrap_or_else(|err| panic!("the write failed: {err}"));

    write(&e, &item("d2", "b", 2), "d2");
    e.update(|tx| tx.put_bytes(ITEMS, b"d2", b"null".to_vec(), None))
        .unwrap_or_else(|err| panic!("the write failed: {err}"));
    remove(&e, "d2");

    let states: Vec<&str> = e.index_states().iter().map(|s| s.state).collect();
    assert_eq!(states, vec!["ready", "ready"]);
    close(&e);
}

fn delete_as(user: &str, id: &str) -> u16 {
    let mut req = Request::new();
    req.set_request_uri(format!("/api/items/{id}"));
    req.header.set_method("DELETE");
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    ctx.set_param("entity", "items");
    ctx.set_param("id", id);
    ctx.set_user_value(security::USERNAME_KEY, user.as_bytes().to_vec());
    api_controller::delete_by_id_controller(&mut ctx);
    ctx.response.status_code()
}

fn grant(user: &str, permission: Permission) {
    let mut permissions = acl::new_permissions();
    permissions[permission as usize] = true;
    let rules = Acl {
        username: user.as_bytes().to_vec(),
        entity: ITEMS.to_vec(),
        permissions,
    };
    assert!(api::write_entity(acl::ACL_ENTITY.as_bytes(), &mut rules.to_data_map()).is_empty());
}

#[test]
fn test_only_the_delete_permission_removes_an_unreadable_document() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let data = dir.path().join("data");
    let user_mode = |cfg: &mut Config| {
        cfg.security.authentication.enabled = true;
        cfg.security.authentication.mode = "user".to_string();
    };
    start_with(&data, user_mode);
    api::index::register();
    grant("keeper", Permission::Delete);
    grant("owner", Permission::OwningDelete);
    for mut d in [item("d1", "needle", 1), item("d2", "b", 2)] {
        d.insert(
            "_elysiandb_core_username".to_string(),
            Value::String("owner".to_string()),
        );
        assert!(api::write_entity(ITEMS, &mut d).is_empty());
    }
    let Some(e) = storage::engine() else {
        panic!("the storage engine is not open");
    };
    assert_eq!(entries(&e), vec![2, 6]);
    drop(e);
    storage::close().unwrap_or_else(|err| panic!("cannot close: {err}"));
    damage_log(&data, br#""v":"needle""#);
    start_with(&data, user_mode);

    assert_eq!(delete_as("owner", "d1"), STATUS_INTERNAL_SERVER_ERROR);
    assert_eq!(delete_as("keeper", "missing"), STATUS_NOT_FOUND);
    assert_eq!(delete_as("keeper", "d1"), STATUS_NO_CONTENT);
    assert_eq!(delete_as("keeper", "d1"), STATUS_NOT_FOUND);

    let Some(e) = storage::engine() else {
        panic!("the storage engine is not open");
    };
    assert_eq!(entries(&e), vec![1, 3]);
}

fn start(folder: &Path) {
    start_with(folder, |_| {});
}

fn start_with(folder: &Path, configure: impl FnOnce(&mut Config)) {
    let _ = storage::close();
    let mut cfg = Config::default();
    cfg.store.folder = folder.to_string_lossy().into_owned();
    cfg.store.shards = 4;
    cfg.store.durability = "write".to_string();
    configure(&mut cfg);
    globals::set_config(Some(Arc::new(cfg)));
    storage::load_db();
    storage::load_json_db();
    security::init_admin_user_if_not_exists()
        .unwrap_or_else(|err| panic!("cannot create the default admin: {err}"));
}

fn add(entity: &[u8], id: &str) {
    let mut d = item(id, "a", 1);
    assert!(api::write_entity(entity, &mut d).is_empty());
}

fn store_raw(entity: &[u8], id: &str, bytes: &[u8]) {
    let e = storage::engine().expect("the storage engine is not open");
    e.update(|tx| tx.put_bytes(entity, id.as_bytes(), bytes.to_vec(), None))
        .unwrap_or_else(|err| panic!("the write failed: {err}"));
}

fn files(folder: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(folder)
        .unwrap_or_else(|err| panic!("cannot read the folder: {err}"))
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn folder(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::create_dir_all(&path).unwrap_or_else(|err| panic!("cannot create a folder: {err}"));
    path
}

fn failure(out: &Path) -> String {
    match backup::write_file(out, Time::now()) {
        Ok((path, _)) => panic!("the backup was written to {}", path.display()),
        Err(err) => err.to_string(),
    }
}

fn damaged_data() {
    for id in ["d1", "d2", "d3", "d4"] {
        add(ITEMS, id);
    }
    add(ORDERS, "o1");
    add(ORDERS, "o2");
    store_raw(ITEMS, "d1", BROKEN);
    store_raw(ITEMS, "d2", br#""text""#);
    store_raw(ITEMS, "d3", br#"{"id":"d3","n":1e400}"#);
    store_raw(ORDERS, "o1", b"[1]");
}

#[test]
fn test_a_backup_names_the_unreadable_documents_and_writes_nothing() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    damaged_data();
    let out = folder(dir.path(), "out");

    let err = failure(&out);

    assert_eq!(
        err,
        "4 documents cannot be read (\"items\": 3, \"orders\": 1), their ids are in the log"
    );
    assert!(files(&out).is_empty());
    let status = backup::current_status();
    assert!(!status.last_ok);
    assert_eq!(status.last_error, err);
    let mut buf = Vec::new();
    assert!(backup::create(&mut buf, Time::now()).is_err());
    assert!(buf.is_empty());
    assert_eq!(backup::current_status().failed, status.failed + 1);
}

#[test]
fn test_a_stored_null_is_left_out_of_a_complete_backup() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    add(ITEMS, "d1");
    add(ITEMS, "d2");
    store_raw(ITEMS, "d2", b"null");
    store_raw(SCHEMA_ENTITY.as_bytes(), "orders", b"null");
    let out = folder(dir.path(), "out");
    let captured = Captured::default();
    log::set_output(Some(Box::new(captured.clone())), false);
    let restore_log = RestoreLog;

    let (path, manifest) =
        backup::write_file(&out, Time::now()).unwrap_or_else(|err| panic!("{err}"));
    drop(restore_log);

    let text = captured.text();
    let warned: Vec<&str> = text
        .lines()
        .filter(|line| line.contains("stored documents hold null") && line.contains("items"))
        .collect();
    assert_eq!(warned.len(), 1, "{text}");
    assert!(
        warned[0].contains("d2") && warned[0].contains("count=1"),
        "{text}"
    );

    let skipping = folder(dir.path(), "skipping");
    let file = skipping.to_string_lossy().into_owned();
    cmd::run_backup(&["--skip-unreadable", "--output", file.as_str()])
        .unwrap_or_else(|err| panic!("{err}"));
    let names = files(&skipping);
    assert_eq!(names.len(), 1, "{names:?}");
    assert!(!names[0].contains("incomplete"), "{names:?}");

    assert_eq!(manifest.format_version, 1);
    assert!(manifest.skipped.is_empty());
    assert!(manifest.schemas.iter().all(|s| s.as_bytes() != b"orders"));
    let items = manifest
        .entities
        .iter()
        .find(|e| e.name.as_bytes() == ITEMS);
    assert_eq!(items.map(|e| e.documents), Some(1));
    assert_eq!(delete_as("admin", "d2"), STATUS_NOT_FOUND);
    assert!(api::entity_exists(ITEMS, b"d2"));

    start(&dir.path().join("back"));
    let data = std::fs::read(&path).unwrap_or_else(|err| panic!("cannot read: {err}"));
    if let Err(err) = backup::restore(std::io::Cursor::new(data)) {
        panic!("{err}");
    }
    assert!(api::entity_exists(ITEMS, b"d1"));
    assert!(!api::entity_exists(ITEMS, b"d2"));
}

#[test]
fn test_a_schema_without_its_name_is_saved_under_the_stored_one() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    add(ITEMS, "d1");
    store_raw(SCHEMA_ENTITY.as_bytes(), "items", br#"{"fields":{}}"#);
    let out = folder(dir.path(), "out");

    let (_, manifest) = backup::write_file(&out, Time::now()).unwrap_or_else(|err| panic!("{err}"));

    let names: Vec<&[u8]> = manifest.schemas.iter().map(|s| s.as_bytes()).collect();
    assert!(names.contains(&ITEMS), "{names:?}");
}

#[test]
fn test_iterating_documents_reports_the_one_it_cannot_decode() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    add(ITEMS, "d1");
    add(ITEMS, "d2");
    store_raw(ITEMS, "d2", b"null");
    let mut seen = 0;
    let mut count = |_: Map| {
        seen += 1;
        Ok(())
    };

    assert!(api::iterate_entities(ITEMS, &mut count).is_ok());
    store_raw(ITEMS, "d2", BROKEN);
    assert!(api::iterate_entities(ITEMS, &mut count).is_err());
    assert_eq!(seen, 2);
}

#[test]
fn test_an_unreadable_schema_fails_the_backup() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    add(ITEMS, "d1");
    store_raw(SCHEMA_ENTITY.as_bytes(), "items", BROKEN);
    let out = folder(dir.path(), "out");

    assert_eq!(
        failure(&out),
        "1 documents cannot be read (\"_elysiandb_core_schema\": 1), their ids are in the log"
    );
}

#[test]
fn test_a_schema_the_restore_would_refuse_fails_the_backup() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    add(ITEMS, "d1");
    store_raw(
        SCHEMA_ENTITY.as_bytes(),
        "items",
        br#"{"id":"items","fields":5}"#,
    );
    let out = folder(dir.path(), "out");

    assert_eq!(
        failure(&out),
        "1 documents cannot be read (\"_elysiandb_core_schema\": 1), their ids are in the log"
    );
}

#[test]
fn test_skipping_unreadable_documents_writes_an_incomplete_archive() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    add(ITEMS, "d0");
    let out = folder(dir.path(), "out");
    let (path, manifest) = backup::write_file_skipping_unreadable(&out, Time::now())
        .unwrap_or_else(|err| panic!("the backup failed: {err}"));
    assert_eq!(manifest.format_version, backup::FORMAT_VERSION);
    assert!(manifest.skipped.is_empty());
    assert!(!path.to_string_lossy().contains("-incomplete"));
    std::fs::remove_file(path).unwrap_or_else(|err| panic!("cannot remove: {err}"));
    damaged_data();

    let (path, manifest) = backup::write_file_skipping_unreadable(&out, Time::now())
        .unwrap_or_else(|err| panic!("the backup failed: {err}"));

    assert!(path.to_string_lossy().ends_with("-incomplete.tar.gz"));
    assert_eq!(manifest.format_version, backup::INCOMPLETE_FORMAT_VERSION);
    assert_eq!(
        backup::documents_per_entity(&manifest.skipped),
        "\"items\": 3, \"orders\": 1"
    );
    let archive = std::fs::read(&path).unwrap_or_else(|err| panic!("cannot read: {err}"));
    let checked = backup::verify_restore(archive.as_slice())
        .unwrap_or_else(|err| panic!("the archive is refused: {err}"));
    assert_eq!(checked.skipped, manifest.skipped);

    add(ITEMS, "later");
    let refused = match backup::restore(std::io::Cursor::new(&archive)) {
        Ok(_) => panic!("the API restored an incomplete archive"),
        Err(err) => err.to_string(),
    };
    assert_eq!(
        refused,
        "invalid backup archive: the archive is incomplete, 4 documents are missing (\"items\": 3, \"orders\": 1): restore it with `elysiandb restore` while ElysianDB is stopped"
    );
    let file = path.to_string_lossy().into_owned();
    let restore = |args: &[&str], answer: &str| {
        cmd::run_restore(args, &mut answer.as_bytes()).map_err(|err| err.to_string())
    };
    assert_eq!(
        restore(&[&file, "--force"], "").err().unwrap_or_default(),
        "the archive is incomplete, 4 documents are missing (\"items\": 3, \"orders\": 1): run the command without --force to confirm"
    );
    assert!(restore(&[&file], "yes\n").is_err());
    assert!(api::entity_exists(ITEMS, b"later"));

    let report = restore(&[&file], "incomplete\n").unwrap_or_else(|err| panic!("{err}"));

    assert_eq!(report.skipped, manifest.skipped);
    assert!(api::read_entity_by_id(ITEMS, b"later").is_none());
    assert!(api::read_entity_by_id(ITEMS, b"d4").is_some());
}

#[test]
fn test_a_wrong_id_inside_a_document_is_saved_under_the_stored_id() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    for id in ["d1", "d2", "d3", "d4"] {
        add(ITEMS, id);
    }
    store_raw(ITEMS, "d1", br#"{"id":"other","v":"one"}"#);
    store_raw(ITEMS, "d2", br#"{"id":"other","v":"two"}"#);
    store_raw(ITEMS, "d3", br#"{"v":"three"}"#);
    store_raw(ITEMS, "d4", br#"{"id":4,"v":"four"}"#);
    let out = folder(dir.path(), "out");
    let (path, manifest) = backup::write_file(&out, Time::now())
        .unwrap_or_else(|err| panic!("the backup failed: {err}"));
    assert_eq!(manifest.format_version, backup::FORMAT_VERSION);
    let archive = std::fs::read(path).unwrap_or_else(|err| panic!("cannot read: {err}"));

    backup::restore(std::io::Cursor::new(archive)).unwrap_or_else(|err| panic!("{err}"));

    for (id, v) in [
        ("d1", "one"),
        ("d2", "two"),
        ("d3", "three"),
        ("d4", "four"),
    ] {
        let Some(d) = api::read_entity_by_id(ITEMS, id.as_bytes()) else {
            panic!("{id} is missing");
        };
        assert_eq!(d.get("id"), Some(&Value::String(id.to_string())), "{id}");
        assert_eq!(d.get("v"), Some(&Value::String(v.to_string())), "{id}");
    }
}

#[test]
fn test_a_document_over_a_reference_limit_fails_the_backup_and_is_named() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    add(ITEMS, "d1");
    let long = "a".repeat(130);
    store_raw(
        ITEMS,
        "d1",
        format!(r#"{{"id":"d1","{long}":{{"@entity":"t","id":"x"}}}}"#).as_bytes(),
    );
    let out = folder(dir.path(), "out");

    let refused = match backup::write_file(&out, Time::now()) {
        Ok(_) => panic!("the backup was written"),
        Err(err) => err.to_string(),
    };

    assert!(
        refused.contains(r#"document "d1" of "items": reference path too long"#),
        "{refused}"
    );
    assert!(files(&out).is_empty());
}

#[test]
fn test_a_periodic_backup_over_a_reference_limit_keeps_the_old_archives() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    add(ITEMS, "d1");
    let long = "a".repeat(130);
    store_raw(
        ITEMS,
        "d1",
        format!(r#"{{"id":"d1","{long}":{{"@entity":"t","id":"x"}}}}"#).as_bytes(),
    );
    let out = folder(dir.path(), "out");
    let old = [
        "elysiandb-backup-20000101T000000Z.tar.gz",
        "elysiandb-backup-20000102T000000Z.tar.gz",
    ];
    for name in old {
        std::fs::write(out.join(name), b"kept").unwrap_or_else(|err| panic!("cannot write: {err}"));
    }

    let failures = failures_of_a_periodic_backup(&out, 1);

    assert_eq!(failures.len(), 1, "{failures:?}");
    assert!(
        failures[0].contains("over the reference limits"),
        "{failures:?}"
    );
    assert_eq!(files(&out), old);
}

#[test]
fn test_a_periodic_backup_keeps_the_previous_archives() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    add(ITEMS, "d1");
    let out = folder(dir.path(), "out");
    let old = "elysiandb-backup-20000101T000000Z.tar.gz";
    let incomplete = "elysiandb-backup-20000102T000000Z-incomplete.tar.gz";
    for name in [old, incomplete] {
        std::fs::write(out.join(name), b"kept").unwrap_or_else(|err| panic!("cannot write: {err}"));
    }
    store_raw(ITEMS, "d1", BROKEN);

    backup::run_periodic(&out.to_string_lossy(), 1);

    assert_eq!(files(&out), vec![old, incomplete]);
    add(ITEMS, "d1");

    backup::run_periodic(&out.to_string_lossy(), 1);

    let names = files(&out);
    assert_eq!(names.len(), 2, "{names:?}");
    assert_eq!(names[0], incomplete);
    assert_ne!(names[1], old);
}

#[test]
fn test_the_backup_command_tells_an_incomplete_archive_from_a_failure() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let data = dir.path().join("data");
    start(&data);
    damaged_data();
    storage::close().unwrap_or_else(|err| panic!("cannot close: {err}"));
    let config = write_config(dir.path(), &data, free_port());
    let out = folder(dir.path(), "out");
    let target = out.to_string_lossy().into_owned();

    let (code, text) = run_binary(&config, &["backup", "--output", &target]);
    assert_eq!(code, Some(1), "{text}");
    assert!(text.contains("No archive was written."), "{text}");
    assert!(files(&out).is_empty());

    let (code, text) = run_binary(
        &config,
        &["backup", "--skip-unreadable", "--url", "http://127.0.0.1:1"],
    );
    assert_eq!(code, Some(1), "{text}");
    assert!(text.contains("it cannot be used with --url"), "{text}");

    let (code, text) = run_binary(
        &config,
        &["backup", "--output", &target, "--skip-unreadable"],
    );
    assert_eq!(code, Some(3), "{text}");
    assert!(text.contains("Incomplete backup written to"), "{text}");
    assert!(
        text.contains("Incomplete archives in the output folder: 1, "),
        "{text}"
    );
    assert!(
        text.contains("4 documents are missing from it (\"items\": 3, \"orders\": 1)"),
        "{text}"
    );
    assert_eq!(files(&out).len(), 1);
}

#[test]
fn test_a_missing_manual_schema_is_inferred_again_after_an_incomplete_restore() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start_with(&dir.path().join("data"), |cfg| {
        cfg.api.schema.enabled = true;
        cfg.api.schema.strict = true;
    });
    let fields = Map::from([("title".to_string(), Value::String("string".to_string()))]);
    api::update_entity_schema(ITEMS, &fields);
    let typed = |id: &str, title: Value| {
        Map::from([
            ("id".to_string(), Value::String(id.to_string())),
            ("title".to_string(), title),
        ])
    };
    let mut d = typed("d1", Value::String("a".to_string()));
    assert!(api::write_entity(ITEMS, &mut d).is_empty());
    let mut d = typed("d0", Value::Int(5));
    assert!(!api::write_entity(ITEMS, &mut d).is_empty());
    store_raw(SCHEMA_ENTITY.as_bytes(), "items", BROKEN);
    let out = folder(dir.path(), "out");
    let (path, _) = backup::write_file_skipping_unreadable(&out, Time::now())
        .unwrap_or_else(|err| panic!("the backup failed: {err}"));
    let file = path.to_string_lossy().into_owned();

    cmd::run_restore(&[file.as_str()], &mut &b"incomplete\n"[..])
        .unwrap_or_else(|err| panic!("{err}"));

    let mut d = typed("d2", Value::Int(5));
    d.insert("extra".to_string(), Value::Bool(true));
    assert!(api::write_entity(ITEMS, &mut d).is_empty());
    let mut d = typed("d3", Value::String("b".to_string()));
    assert!(!api::write_entity(ITEMS, &mut d).is_empty());
}

fn deep_schema(head: &str) -> Vec<u8> {
    let open = "[".repeat(11_000);
    let close = "]".repeat(11_000);

    [head, "\"a\":", &open, &close, "}}"].concat().into_bytes()
}

#[test]
fn test_an_inferred_schema_nested_too_deep_is_left_out_of_the_archive() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    add(ITEMS, "d1");
    store_raw(
        SCHEMA_ENTITY.as_bytes(),
        "items",
        &deep_schema(r#"{"fields":{"#),
    );
    let out = folder(dir.path(), "out");

    let (path, manifest) =
        backup::write_file(&out, Time::now()).unwrap_or_else(|err| panic!("{err}"));

    assert!(!manifest.schemas.iter().any(|s| s.as_bytes() == ITEMS));

    start(&dir.path().join("target"));
    let file = path.to_string_lossy().into_owned();
    cmd::run_restore(&[file.as_str()], &mut &b"yes\n"[..]).unwrap_or_else(|err| panic!("{err}"));
    assert!(api::read_entity_by_id(ITEMS, b"d1").is_some());
    let _ = storage::close();
}

#[test]
fn test_a_manual_schema_nested_too_deep_fails_the_backup() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    add(ITEMS, "d1");
    store_raw(
        SCHEMA_ENTITY.as_bytes(),
        "items",
        &deep_schema(r#"{"_manual":true,"fields":{"#),
    );
    let out = folder(dir.path(), "out");

    assert!(backup::write_file(&out, Time::now()).is_err());
    assert!(files(&out).is_empty());
    let _ = storage::close();
}

#[test]
fn test_an_access_rule_that_holds_null_fails_the_backup_until_it_is_reset() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start_with(&dir.path().join("data"), |cfg| {
        cfg.security.authentication.enabled = true;
        cfg.security.authentication.mode = "user".to_string();
    });
    add(ITEMS, "d1");
    store_raw(acl::ACL_ENTITY.as_bytes(), "admin::items", b"null");
    let out = folder(dir.path(), "out");

    let err = failure(&out);

    assert!(err.contains("\"_elysiandb_core_acl\": 1"), "{err}");
    assert!(acl::reset_acl_entity_to_default(ITEMS, b"admin").is_ok());
    backup::write_file(&out, Time::now()).unwrap_or_else(|err| panic!("{err}"));
    let _ = storage::close();
}

#[test]
fn test_a_complete_post_replaces_a_stored_null_and_ends_its_warning() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    add(ITEMS, "d1");
    add(ITEMS, "d2");
    store_raw(ITEMS, "d2", b"null");
    let warnings = |name: &str| {
        let captured = Captured::default();
        log::set_output(Some(Box::new(captured.clone())), false);
        let restore_log = RestoreLog;
        let out = folder(dir.path(), name);
        let (_, manifest) =
            backup::write_file(&out, Time::now()).unwrap_or_else(|err| panic!("{err}"));
        drop(restore_log);
        assert!(manifest.skipped.is_empty());
        captured
            .text()
            .lines()
            .filter(|line| line.contains("stored documents hold null"))
            .count()
    };
    assert_eq!(warnings("before"), 1);

    let handler = elysiandb::boot::new_http_handler(elysiandb::boot::new_router());
    let mut req = elysiandb::httpd::Request::new();
    req.header.set_method("POST");
    req.set_request_uri("/api/items");
    req.set_body(br#"{"id":"d2","v":1}"#);
    let mut ctx = elysiandb::httpd::RequestCtx::new();
    ctx.init(&req, None);
    handler(&mut ctx);
    assert_eq!(ctx.response.status_code(), 200);

    assert!(api::read_entity_by_id(ITEMS, b"d2").is_some());
    assert_eq!(warnings("after"), 0);
}

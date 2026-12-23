use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;

use elysiandb::api;
use elysiandb::cmd;
use elysiandb::configuration::Config;
use elysiandb::globals;
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::legacy;
use elysiandb::storage;

use crate::tempdir::TempDir;

const ITEMS: &[u8] = b"items";
const DOCUMENTS_FILE: &str = "elysiandbjson.json";

fn start(folder: &Path) {
    let _ = storage::close();
    let mut cfg = Config::default();
    cfg.store.folder = folder.to_string_lossy().into_owned();
    cfg.store.shards = 4;
    globals::set_config(Some(Arc::new(cfg)));
    storage::load_db();
    storage::load_json_db();
}

fn add(id: &str) {
    let mut d = Map::from([("id".to_string(), Value::String(id.to_string()))]);
    assert!(api::write_entity(ITEMS, &mut d).is_empty());
}

fn store_raw(id: &str, bytes: &[u8]) {
    let e = storage::engine().expect("the storage engine is not open");
    e.update(|tx| tx.put_bytes(ITEMS, id.as_bytes(), bytes.to_vec(), None))
        .unwrap_or_else(|err| panic!("the write failed: {err}"));
}

fn export(folder: &Path) -> Result<(), String> {
    let folder = folder.to_string_lossy().into_owned();
    cmd::run_export_legacy(&["--output", folder.as_str()])
        .map(|_| ())
        .map_err(|err| err.to_string())
}

#[test]
fn test_the_legacy_export_leaves_out_only_a_stored_null() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    add("d1");
    add("d2");
    store_raw("d2", b"null");

    let first = dir.path().join("first");
    export(&first).unwrap_or_else(|err| panic!("{err}"));

    let documents = std::fs::read_to_string(first.join(DOCUMENTS_FILE))
        .unwrap_or_else(|err| panic!("cannot read the documents: {err}"));
    assert!(documents.contains(":id:d1"), "{documents}");
    assert!(!documents.contains(":id:d2"), "{documents}");

    store_raw("d2", b"{broken");
    let second = dir.path().join("second");
    assert!(export(&second).is_err());
    assert!(!second.join(DOCUMENTS_FILE).exists());
    let _ = storage::close();
}

fn put(key: &[u8]) {
    storage::put_key_value(key, b"v").unwrap_or_else(|err| panic!("the write failed: {err}"));
}

#[test]
fn test_the_legacy_export_refuses_two_keys_that_would_get_one_name() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let cases: [&[u8]; 2] = [b"k\xfe", b"k\xef\xbf\xbd"];

    for (n, second) in cases.into_iter().enumerate() {
        start(&dir.path().join(format!("data{n}")));
        put(b"k\xff");
        put(second);
        let folder = dir.path().join(format!("refused{n}"));

        let err = export(&folder).expect_err("the export succeeded");

        assert_eq!(
            err,
            format!(
                "nothing was exported: pairs of KV keys that would get the same name in a 0.2.4 data folder: 1. A value would be lost, see the documentation. {}",
                elysiandb::globals::SHOW_KEYS_HINT
            )
        );
        assert!(!folder.exists(), "{err}");
    }

    start(&dir.path().join("alone"));
    put(b"k\xff");
    put(b"other");
    export(&dir.path().join("written")).unwrap_or_else(|err| panic!("{err}"));
    let _ = storage::close();
}

#[test]
fn test_the_legacy_export_keeps_the_expiration_of_a_renamed_key() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    storage::put_key_value_with_ttl(b"k\xff", b"v", 3600)
        .unwrap_or_else(|err| panic!("the write failed: {err}"));
    let folder = dir.path().join("written");
    export(&folder).unwrap_or_else(|err| panic!("{err}"));
    let _ = storage::close();

    let data = legacy::read(&folder, false, SystemTime::now())
        .unwrap_or_else(|err| panic!("cannot read the export: {err}"));

    let renamed = "k\u{fffd}".as_bytes();
    assert!(data.kv.contains_key(renamed));
    assert!(data.expirations.contains_key(renamed));
}

fn store_bytes(entity: &[u8], id: &[u8], bytes: &[u8]) {
    let e = storage::engine().expect("the storage engine is not open");
    e.update(|tx| tx.put_bytes(entity, id, bytes.to_vec(), None))
        .unwrap_or_else(|err| panic!("the write failed: {err}"));
}

#[test]
fn test_the_legacy_export_refuses_two_documents_that_would_get_one_name() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    add("d1");
    store_bytes(ITEMS, b"x\xff", br#"{"id":"x"}"#);
    store_bytes(ITEMS, b"x\xfe", br#"{"id":"x"}"#);
    let folder = dir.path().join("refused");

    let err = export(&folder).expect_err("the export succeeded");

    assert!(err.contains(r#""x\xff" of "items""#), "{err}");
    assert!(err.contains(r#""x\xfe" of "items""#), "{err}");
    assert!(!folder.exists(), "{err}");
    let _ = storage::close();
}

#[test]
fn test_the_legacy_export_leaves_out_only_an_inferred_schema_nested_too_deep() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    add("d1");
    let deep = ["\"a\":", &"[".repeat(11_000), &"]".repeat(11_000), "}}"].concat();
    let schemas = b"_elysiandb_core_schema";

    store_bytes(
        schemas,
        ITEMS,
        [r#"{"fields":{"#, &deep].concat().as_bytes(),
    );
    export(&dir.path().join("first")).unwrap_or_else(|err| panic!("{err}"));

    let manual = [r#"{"_manual":true,"fields":{"#, &deep].concat();
    store_bytes(schemas, ITEMS, manual.as_bytes());
    assert!(export(&dir.path().join("second")).is_err());
    let _ = storage::close();
}

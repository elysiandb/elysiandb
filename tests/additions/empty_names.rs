use std::path::{Path, PathBuf};
use std::sync::Arc;

use elysiandb::api;
use elysiandb::ariane::{INDEX_SORT, IndexSpec};
use elysiandb::backup;
use elysiandb::cmd;
use elysiandb::configuration::Config;
use elysiandb::globals;
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::gocompat::time::Time;
use elysiandb::schema;
use elysiandb::storage;

use crate::tempdir::TempDir;

fn start(folder: &Path) {
    let _ = storage::close();
    let mut cfg = Config::default();
    cfg.store.folder = folder.to_string_lossy().into_owned();
    cfg.store.shards = 4;
    cfg.store.durability = "write".to_string();
    cfg.api.schema.enabled = true;
    globals::set_config(Some(Arc::new(cfg)));
    storage::load_db();
    storage::load_json_db();
    elysiandb::security::write_key("0123456789abcdef".repeat(64).as_bytes()).expect("users key");
}

fn seed_entity_without_name() {
    let mut documents = [("d1", 2), ("d2", 1)]
        .map(|(id, rank)| {
            let raw = format!(r#"{{"id":"{id}","rank":{rank}}}"#);
            (id.as_bytes().to_vec(), raw.into_bytes())
        })
        .into_iter();
    let (count, result) = api::restore_raw_entities(b"", &mut || Ok(documents.next()));
    result.unwrap_or_else(|err| panic!("the write failed: {err}"));
    assert_eq!(count, 2);

    let fields = Map::from([("rank".to_string(), Value::String("number".to_string()))]);
    let mut stored = Some(schema::schema_entity_to_storable_structure(
        &schema::Entity {
            id: Vec::new(),
            fields: schema::map_to_fields(&fields),
        },
    ));
    let (count, result) =
        api::restore_entities(schema::SCHEMA_ENTITY.as_bytes(), &mut || Ok(stored.take()));
    result.unwrap_or_else(|err| panic!("the write failed: {err}"));
    assert_eq!(count, 1);
}

fn back_up(dir: &Path, name: &str) -> PathBuf {
    let out = dir.join(name);
    std::fs::create_dir_all(&out).unwrap_or_else(|err| panic!("cannot create a folder: {err}"));
    backup::write_file(&out, Time::now())
        .unwrap_or_else(|err| panic!("the backup failed: {err}"))
        .0
}

fn restore(archive: &Path) {
    let file = archive.to_string_lossy().into_owned();
    cmd::run_restore(&[file.as_str()], &mut &b"yes\n"[..]).unwrap_or_else(|err| panic!("{err}"));
}

#[test]
fn test_an_empty_key_comes_back_with_its_value_and_expiry() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("source"));
    storage::put_key_value_with_ttl(b"", b"kept", 3600)
        .unwrap_or_else(|err| panic!("the write failed: {err}"));
    let expiry = storage::get_key_expiration(b"");
    assert!(expiry.is_some());
    let archive = back_up(dir.path(), "first");

    start(&dir.path().join("target"));
    restore(&archive);

    assert_eq!(storage::get_by_key(b"").ok(), Some(b"kept".to_vec()));
    assert_eq!(storage::get_key_expiration(b""), expiry);
    back_up(dir.path(), "second");
    let _ = storage::close();
}

#[test]
fn test_an_entity_with_an_empty_name_is_restored_as_it_was() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("source"));
    seed_entity_without_name();
    let spec = IndexSpec::new(INDEX_SORT, "rank");
    let e = storage::engine().expect("the storage engine is not open");
    assert!(e.ensure_index(b"", &spec));
    drop(e);
    let documents = [b"d1", b"d2"].map(|id| api::read_entity_by_id(b"", id));
    let schema = api::get_entity_schema(b"");
    assert!(schema.is_some());
    let archive = back_up(dir.path(), "first");

    start(&dir.path().join("target"));
    restore(&archive);

    assert_eq!(
        [b"d1", b"d2"].map(|id| api::read_entity_by_id(b"", id)),
        documents
    );
    assert_eq!(api::get_entity_schema(b""), schema);
    let e = storage::engine().expect("the storage engine is not open");
    assert!(e.ensure_index(b"", &spec));
    let view = e.indexed_snapshot(b"").index(&spec);
    assert_eq!(view.map(|v| v.len()), Some(2));
    drop(e);
    let second = back_up(dir.path(), "second");
    let manifest = std::fs::File::open(&second)
        .map(backup::verify)
        .unwrap_or_else(|err| panic!("cannot open the archive: {err}"))
        .unwrap_or_else(|err| panic!("the archive is refused: {err}"));
    assert_eq!(manifest.schemas.len(), 1);
    assert!(
        manifest
            .entities
            .iter()
            .any(|e| e.name.as_bytes().is_empty() && e.documents == 2)
    );
    let _ = storage::close();
}

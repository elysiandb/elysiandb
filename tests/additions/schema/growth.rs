use std::path::{Path, PathBuf};
use std::sync::Barrier;
use std::thread;
use std::time::{Duration, Instant};

use elysiandb::api;
use elysiandb::globals;
use elysiandb::gocompat::json::{self, Map, Value};
use elysiandb::journal;
use elysiandb::schema::{self, ValidationError};
use elysiandb::storage;

use super::{obj, object, s};
use crate::tempdir::TempDir;

fn setup() -> crate::hook::Setup {
    crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = false;
        cfg.api.schema.enabled = true;
    })
}

fn number(v: f64) -> Value {
    Value::Number(v)
}

fn lsn(entity: &str, id: &str) -> u64 {
    let key = format!("{}{id}", globals::api_single_entity_key(entity, ""));
    let version =
        storage::document_version(key.as_bytes()).unwrap_or_else(|| panic!("no version of {key}"));
    version
        .rsplit('.')
        .next()
        .and_then(|lsn| lsn.parse().ok())
        .unwrap_or_else(|| panic!("unexpected version {version}"))
}

fn fields_of(entity: &[u8]) -> String {
    let stored = api::get_entity_schema(entity).unwrap_or_else(|| panic!("no schema"));
    let fields = stored.get("fields").unwrap_or_else(|| panic!("no fields"));
    let encoded = json::marshal(fields).unwrap_or_else(|e| panic!("{e}"));
    String::from_utf8_lossy(&encoded).into_owned()
}

fn failed(errors: &[Vec<ValidationError>]) -> Vec<usize> {
    errors
        .iter()
        .enumerate()
        .filter(|(_, e)| !e.is_empty())
        .map(|(i, _)| i)
        .collect()
}

#[test]
fn test_a_list_writes_its_schema_once() {
    let _setup = setup();
    let mut list: Vec<Map> = (0..100)
        .map(|i| {
            let mut doc = obj(vec![("id", s(&format!("d{i}")))]);
            doc.insert(format!("f{i}"), number(1.0));
            doc
        })
        .collect();

    let errors = api::write_list_of_entities(b"grown", &mut list);

    assert!(failed(&errors).is_empty(), "{errors:?}");
    let written = lsn(schema::SCHEMA_ENTITY, "grown") - lsn("grown", "d0");
    assert!(written < 150, "{written}");
    assert_eq!(fields_of(b"grown").matches("\"name\"").count(), 100);
}

#[test]
fn test_a_list_and_single_writes_give_the_same_schema() {
    let _setup = setup();
    let document = |i: usize, sub: &str| -> Map {
        let child = |id: &str, value: Value| {
            object(obj(vec![("@entity", s(sub)), ("id", s(id)), ("v", value)]))
        };
        let mut doc = obj(vec![("id", s(&format!("d{i}")))]);
        match i {
            0 => {
                doc.insert("a".to_string(), number(1.0));
                doc.insert("child".to_string(), child("c1", number(1.0)));
            }
            1 => {
                doc.insert("b".to_string(), Value::Null);
                doc.insert("child".to_string(), child("c2", s("x")));
                doc.insert("other".to_string(), child("c3", Value::Bool(true)));
            }
            2 => {
                let mut deep = number(1.0);
                for _ in 0..6_000 {
                    deep = object(obj(vec![("d", deep)]));
                }
                doc.insert("deep".to_string(), deep);
            }
            _ => {
                doc.insert("b".to_string(), s("x"));
                doc.insert("o".to_string(), object(obj(vec![("k", number(i as f64))])));
            }
        }
        doc
    };

    let mut list: Vec<Map> = (0..6).map(|i| document(i, "subs1")).collect();
    let batched = api::write_list_of_entities(b"listed", &mut list);

    let single: Vec<Vec<ValidationError>> = (0..6)
        .map(|i| api::write_entity(b"single", &mut document(i, "subs2")))
        .collect();

    assert_eq!(failed(&batched), failed(&single));
    assert_eq!(
        fields_of(b"listed").replace("subs1", "subs"),
        fields_of(b"single").replace("subs2", "subs")
    );
    assert_eq!(fields_of(b"subs1"), fields_of(b"subs2"));
}

#[test]
fn test_a_document_is_checked_against_what_the_list_added_before_it() {
    let _setup = setup();
    let mut list = vec![
        obj(vec![("id", s("1")), ("a", number(1.0))]),
        obj(vec![("id", s("2")), ("a", s("x"))]),
    ];

    let errors = api::write_list_of_entities(b"checked", &mut list);

    assert_eq!(failed(&errors), vec![1]);
    assert!(api::get_entity_schema(b"checked").is_none());
}

#[test]
fn test_a_list_of_small_documents_does_not_rebuild_a_large_schema_each() {
    let _setup = setup();
    let mut first: Map = (0..5_000).map(|i| (format!("f{i}"), number(1.0))).collect();
    let errors = api::write_entity(b"wide", &mut first);
    assert!(errors.is_empty(), "{errors:?}");

    let mut list: Vec<Map> = (0..1_000)
        .map(|i| obj(vec![("id", s(&format!("d{i}")))]))
        .collect();

    let started = Instant::now();
    let errors = api::write_list_of_entities(b"wide", &mut list);
    let spent = started.elapsed();

    assert!(failed(&errors).is_empty(), "{errors:?}");
    assert!(spent < Duration::from_secs(10), "{spent:?}");
}

fn raw_schema(entity: &str) -> Option<Vec<u8>> {
    api::read_entity_bytes_by_id(schema::SCHEMA_ENTITY.as_bytes(), entity.as_bytes())
        .map(|b| b.to_vec())
}

#[test]
fn test_concurrent_writers_keep_every_added_field() {
    const WRITERS: usize = 8;
    const ROUNDS: usize = 25;
    let _setup = setup();
    let start = Barrier::new(WRITERS);

    thread::scope(|scope| {
        for w in 0..WRITERS {
            let start = &start;
            scope.spawn(move || {
                start.wait();
                for r in 0..ROUNDS {
                    let mut list: Vec<Map> = (0..2)
                        .map(|i| {
                            let mut doc = obj(vec![("id", s(&format!("d{w}_{r}_{i}")))]);
                            doc.insert(format!("f{w}_{r}_{i}"), number(1.0));
                            doc
                        })
                        .collect();
                    let errors = api::write_list_of_entities(b"raced", &mut list);
                    assert!(failed(&errors).is_empty(), "{errors:?}");
                }
            });
        }
    });

    assert_eq!(
        fields_of(b"raced").matches("\"name\"").count(),
        WRITERS * ROUNDS * 2
    );
}

#[test]
fn test_a_refused_request_leaves_the_schema_unchanged() {
    let _setup = setup();
    let mut first = obj(vec![("id", s("1")), ("a", number(1.0))]);
    assert!(api::write_entity(b"kept", &mut first).is_empty());
    let before = raw_schema("kept");
    assert!(before.is_some());

    let mut list = vec![
        obj(vec![("id", s("2")), ("b", number(1.0))]),
        obj(vec![("id", s("3")), ("a", s("x"))]),
    ];
    let errors = api::write_list_of_entities(b"kept", &mut list);
    assert_eq!(failed(&errors), vec![1]);
    assert_eq!(raw_schema("kept"), before);

    let write = |doc: Map| api::BatchOperation {
        kind: "write".to_string(),
        entity: b"kept".to_vec(),
        data: doc,
        ..api::BatchOperation::default()
    };
    let refused = api::commit_batch(&[
        write(obj(vec![("id", s("4")), ("c", number(1.0))])),
        write(obj(vec![("id", s("5")), ("a", s("x"))])),
    ]);
    assert!(refused.is_err());
    let missing = api::BatchOperation {
        kind: "update".to_string(),
        entity: b"kept".to_vec(),
        id: b"absent".to_vec(),
        ..api::BatchOperation::default()
    };
    let cancelled = api::commit_batch(&[
        write(obj(vec![("id", s("6")), ("d", number(1.0))])),
        missing,
    ]);
    assert!(cancelled.is_err());
    assert_eq!(raw_schema("kept"), before);
}

#[test]
fn test_a_sub_document_of_the_same_type_is_checked_against_the_grown_schema() {
    let _setup = setup();
    api::update_entity_schema(b"node", &obj(vec![("a", s("number"))]));
    let child =
        |id: &str, b: Value| object(obj(vec![("@entity", s("node")), ("id", s(id)), ("b", b)]));

    let mut list = vec![
        obj(vec![("id", s("p1")), ("b", number(1.0))]),
        obj(vec![("id", s("p2")), ("child", child("c1", s("x")))]),
        obj(vec![("id", s("p3")), ("child", child("c2", number(2.0)))]),
    ];
    let errors = api::write_list_of_entities(b"node", &mut list);

    assert!(failed(&errors).is_empty(), "{errors:?}");
    assert!(api::read_entity_by_id(b"node", b"c1").is_none());
    assert!(api::read_entity_by_id(b"node", b"c2").is_some());
}

#[test]
fn test_a_list_and_single_writes_store_the_same_schema_bytes() {
    let documents = || -> Vec<Map> {
        (0..5)
            .map(|i| {
                let mut doc = obj(vec![("id", s(&format!("d{i}")))]);
                doc.insert(format!("f{i}"), number(1.0));
                doc.insert(
                    "o".to_string(),
                    object(obj(vec![("k", Value::Array(vec![s("x")]))])),
                );
                doc
            })
            .collect()
    };

    let listed = {
        let _setup = setup();
        let errors = api::write_list_of_entities(b"format", &mut documents());
        assert!(failed(&errors).is_empty(), "{errors:?}");
        raw_schema("format")
    };
    let single = {
        let _setup = setup();
        for mut doc in documents() {
            assert!(api::write_entity(b"format", &mut doc).is_empty());
        }
        raw_schema("format")
    };

    assert!(listed.is_some());
    assert_eq!(listed, single);
}

fn log_folder(under: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(under).ok()?;
    for path in entries.flatten().map(|e| e.path()) {
        if path.is_dir() {
            if let Some(found) = log_folder(&path) {
                return Some(found);
            }
        } else if path.extension().is_some_and(|x| x == "seg") {
            return Some(under.to_path_buf());
        }
    }
    None
}

#[test]
fn test_the_documents_of_a_list_and_their_schema_share_one_log_batch() {
    let _setup = crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = false;
        cfg.api.schema.enabled = true;
        cfg.store.crash_recovery.enabled = Some(true);
        cfg.store.durability = "write".to_string();
    });
    let mut list: Vec<Map> = (0..5)
        .map(|i| {
            let mut doc = obj(vec![("id", s(&format!("d{i}")))]);
            doc.insert(format!("f{i}"), number(1.0));
            doc
        })
        .collect();
    let errors = api::write_list_of_entities(b"logged", &mut list);
    assert!(failed(&errors).is_empty(), "{errors:?}");

    let engine = storage::engine().unwrap_or_else(|| panic!("the store is not open"));
    let logs = log_folder(engine.folder()).unwrap_or_else(|| panic!("no log"));
    let copy = TempDir::new();
    for path in std::fs::read_dir(&logs)
        .unwrap_or_else(|e| panic!("{e}"))
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "seg"))
    {
        let name = path.file_name().unwrap_or_else(|| panic!("no file name"));
        std::fs::copy(&path, copy.path().join(name)).unwrap_or_else(|e| panic!("{e}"));
    }

    let j =
        journal::open(copy.path(), journal::Options::default()).unwrap_or_else(|e| panic!("{e}"));
    let mut batches: Vec<(usize, bool)> = Vec::new();
    j.replay(journal::Position::default(), |records| {
        let documents = records
            .iter()
            .filter(|r| r.entity == b"logged")
            .filter(|r| r.key.starts_with(b"d"));
        let schema = records
            .iter()
            .any(|r| r.entity == schema::SCHEMA_ENTITY.as_bytes() && r.key == b"logged");
        batches.push((documents.count(), schema));
        Ok(())
    })
    .unwrap_or_else(|e| panic!("{e}"));
    j.close().unwrap_or_else(|e| panic!("{e}"));

    batches.retain(|(documents, schema)| *documents > 0 || *schema);
    assert_eq!(batches, vec![(5, true)]);
}

#[test]
fn test_a_written_schema_document_wins_over_what_its_sub_documents_added() {
    let _setup = setup();
    let child = object(obj(vec![
        ("@entity", s("over")),
        ("id", s("1")),
        ("a", number(1.0)),
    ]));
    let mut written = obj(vec![
        ("id", s("over")),
        ("fields", object(obj(vec![("z", s("number"))]))),
        ("x", child),
    ]);

    let errors = api::write_entity(schema::SCHEMA_ENTITY.as_bytes(), &mut written);

    assert!(errors.is_empty(), "{errors:?}");
    let stored = api::get_entity_schema(b"over").unwrap_or_else(|| panic!("no schema"));
    assert_eq!(fields_of(b"over"), r#"{"z":"number"}"#, "{stored:?}");
}

#[test]
fn test_an_updated_schema_document_wins_over_what_its_sub_documents_added() {
    let _setup = setup();
    assert!(!api::update_entity_schema(b"over", &obj(vec![("z", s("number"))])).is_empty());
    let before = fields_of(b"over");
    let child = object(obj(vec![
        ("@entity", s("over")),
        ("id", s("1")),
        ("a", number(1.0)),
    ]));

    let updated = api::update_entity_by_id(
        schema::SCHEMA_ENTITY.as_bytes(),
        b"over",
        &obj(vec![("x", child)]),
    );

    assert!(updated.is_some());
    assert!(api::read_entity_by_id(b"over", b"1").is_some());
    assert_eq!(fields_of(b"over"), before);
}

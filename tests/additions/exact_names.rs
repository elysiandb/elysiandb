use std::path::Path;
use std::sync::Arc;

use elysiandb::ariane::{self, Engine, LOG_FOLDER, Options};
use elysiandb::gocompat::json::{self, Map, Value};
use elysiandb::journal;

use crate::repair_pages::{Level, copy_folder, damage, pages_of};
use crate::tempdir::TempDir;

const FF: &[u8] = b"a\xff";
const FE: &[u8] = b"a\xfe";
const REAL: &[u8] = b"a\xef\xbf\xbd";
const UNREADABLE: &[u8] = b"a\xef\xbf\xbd-unreadable-1";

fn open(dir: &Path) -> Arc<Engine> {
    open_segmented(dir, 0)
}

fn open_segmented(dir: &Path, segment_size: i64) -> Arc<Engine> {
    ariane::open(Options {
        folder: dir.to_path_buf(),
        shards: 4,
        durability: journal::Mode::Sync,
        segment_size,
        background: false,
        ..Options::default()
    })
    .expect("open")
}

fn close(e: Arc<Engine>) {
    e.close().expect("close");
}

fn put(e: &Engine, name: &[u8], id: &str, text: &str) {
    let mut doc = Map::new();
    doc.insert("id".to_string(), Value::String(id.to_string()));
    doc.insert("v".to_string(), Value::String(text.to_string()));
    e.update(|tx| {
        tx.ensure_type(name);
        tx.put(name, id.as_bytes(), &doc)
    })
    .expect("put");
}

fn put_untyped(e: &Engine, name: &[u8], id: &str, text: &str) {
    let mut doc = Map::new();
    doc.insert("id".to_string(), Value::String(id.to_string()));
    doc.insert("v".to_string(), Value::String(text.to_string()));
    e.update(|tx| tx.put(name, id.as_bytes(), &doc))
        .expect("put");
}

fn log_record(dir: &Path, record: journal::Record) {
    let log = journal::open(&dir.join(LOG_FOLDER), journal::Options::default()).expect("log");
    log.replay(journal::Position::default(), |_| Ok(()))
        .expect("replay");
    log.start();
    log.append(&mut [record])
        .expect("append")
        .wait()
        .expect("wait");
    log.flush().expect("flush");
    log.close().expect("close");
}

fn moved(dir: &Path) -> Vec<(Vec<u8>, Vec<u8>)> {
    let log = journal::open(&dir.join(LOG_FOLDER), journal::Options::default()).expect("log");
    let mut moved = Vec::new();
    log.replay(journal::Position::default(), |records| {
        for r in records.iter().filter(|r| r.kind == journal::KIND_DOC_MOVE) {
            moved.push((r.entity.clone(), r.key.clone()));
        }
        Ok(())
    })
    .expect("replay");
    log.close().expect("close");
    moved
}

fn delete(e: &Engine, name: &[u8], id: &str) {
    e.update(|tx| {
        tx.delete(name, id.as_bytes());
        Ok(())
    })
    .expect("delete");
}

fn reset(e: &Engine, name: &[u8]) {
    e.update(|tx| {
        tx.reset_entity(name);
        Ok(())
    })
    .expect("reset");
}

fn value(e: &Engine, name: &[u8], id: &str) -> Option<String> {
    let bytes = e.snapshot(name).get(id.as_bytes())?.bytes().expect("bytes");
    let mut doc = Map::new();
    json::unmarshal(&bytes, &mut doc).expect("json");
    match doc.get("v") {
        Some(Value::String(v)) => Some(v.clone()),
        _ => None,
    }
}

fn types(e: &Engine) -> Vec<Vec<u8>> {
    let mut types = e.types();
    types.sort();
    types
}

fn expect(e: &Engine, name: &[u8], docs: &[(&str, &str)]) {
    assert_eq!(e.snapshot(name).len(), docs.len(), "{name:?}");
    for (id, text) in docs {
        assert_eq!(value(e, name, id).as_deref(), Some(*text), "{name:?} {id}");
    }
}

#[test]
fn entity_names_are_read_back_exactly_after_restarts() {
    let dir = TempDir::new();
    let e = open(dir.path());
    for (name, text) in [(FF, "ff"), (FE, "fe"), (REAL, "real")] {
        put(&e, name, "1", text);
        put(&e, name, "2", text);
    }
    close(e);

    for _ in 0..3 {
        let e = open(dir.path());
        assert_eq!(types(&e), [REAL, FE, FF]);
        expect(&e, FF, &[("1", "ff"), ("2", "ff")]);
        expect(&e, FE, &[("1", "fe"), ("2", "fe")]);
        expect(&e, REAL, &[("1", "real"), ("2", "real")]);
        close(e);
    }
}

#[test]
fn logged_writes_go_to_their_own_entity() {
    let dir = TempDir::new();
    let e = open(dir.path());
    put(&e, FF, "1", "ff");
    put(&e, FF, "2", "ff");
    put(&e, FE, "1", "fe");
    close(e);

    let e = open(dir.path());
    put(&e, FF, "1", "changed");
    delete(&e, FF, "2");
    reset(&e, FE);
    put(&e, FE, "3", "after reset");
    put(&e, REAL, "1", "real");
    e.abandon();
    drop(e);

    for _ in 0..2 {
        let e = open(dir.path());
        assert_eq!(types(&e), [REAL, FE, FF]);
        expect(&e, FF, &[("1", "changed")]);
        expect(&e, FE, &[("3", "after reset")]);
        expect(&e, REAL, &[("1", "real")]);
        close(e);
    }
}

#[test]
fn writes_logged_after_an_emptying_are_kept() {
    let dir = TempDir::new();
    let e = open(dir.path());
    put(&e, FF, "1", "old");
    reset(&e, FF);
    e.checkpoint().expect("checkpoint");
    put(&e, FF, "2", "new");
    e.abandon();
    drop(e);

    let e = open(dir.path());
    assert_eq!(types(&e), [FF]);
    expect(&e, FF, &[("2", "new")]);
    close(e);
}

#[test]
fn an_emptied_entity_does_not_replace_a_full_one() {
    let dir = TempDir::new();
    let e = open(dir.path());
    put(&e, REAL, "1", "real");
    put(&e, FF, "1", "ff");
    reset(&e, FF);
    close(e);

    let e = open(dir.path());
    assert_eq!(types(&e), [REAL]);
    expect(&e, REAL, &[("1", "real")]);
    close(e);
}

fn damage_names(dir: &Path, how_many: usize) {
    let mut left = how_many;
    for entry in std::fs::read_dir(dir.join(LOG_FOLDER)).expect("log") {
        let path = entry.expect("entry").path();
        let mut data = std::fs::read(&path).expect("segment");
        for i in 0..data.len().saturating_sub(1) {
            if left > 0 && &data[i..i + 2] == FF {
                data[i] = b'b';
                left -= 1;
            }
        }
        std::fs::write(&path, data).expect("segment");
    }
}

#[test]
fn another_document_gives_the_name_when_one_cannot() {
    let dir = TempDir::new();
    let e = open(dir.path());
    put(&e, FF, "1", "one");
    put(&e, FF, "2", "two");
    close(e);

    damage_names(dir.path(), 2);

    let e = open(dir.path());
    assert_eq!(types(&e), [FF]);
    assert_eq!(e.snapshot(FF).len(), 2);
    close(e);
}

#[test]
fn an_entity_whose_name_cannot_be_read_is_still_loaded() {
    let dir = TempDir::new();
    let e = open(dir.path());
    put(&e, REAL, "1", "real");
    put(&e, FF, "1", "ff");
    close(e);

    damage_names(dir.path(), usize::MAX);

    for _ in 0..2 {
        let e = open(dir.path());
        assert_eq!(types(&e), [REAL, UNREADABLE]);
        assert_eq!(e.snapshot(UNREADABLE).len(), 1);
        expect(&e, REAL, &[("1", "real")]);
        close(e);
    }
}

#[test]
fn a_readable_replacement_character_is_left_alone() {
    let dir = TempDir::new();
    let e = open(dir.path());
    put(&e, REAL, "1", "real");
    put(&e, br"b\ufffd", "1", "text");
    close(e);
    let manifest = || {
        let text = std::fs::read_to_string(dir.path().join("MANIFEST")).expect("manifest");
        text.lines()
            .filter(|l| !l.contains("created_at") && !l.contains("lsn\"") && !l.contains("\"kv\":"))
            .map(|l| l.trim_end_matches(','))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let first = manifest();

    let e = open(dir.path());
    assert_eq!(types(&e), [REAL, br"b\ufffd".as_slice()]);
    expect(&e, br"b\ufffd", &[("1", "text")]);
    close(e);

    assert_eq!(manifest(), first);
}

#[test]
fn an_entity_filled_at_replay_is_listed() {
    let dir = TempDir::new();
    let e = open(dir.path());
    put(&e, FF, "1", "ff");
    close(e);

    let e = open(dir.path());
    put_untyped(&e, REAL, "1", "renamed");
    e.abandon();
    drop(e);

    for _ in 0..2 {
        let e = open(dir.path());
        assert_eq!(types(&e), [REAL, FF]);
        expect(&e, REAL, &[("1", "renamed")]);
        expect(&e, FF, &[("1", "ff")]);
        close(e);
    }
}

#[test]
fn an_emptying_logged_with_the_loaded_generation_is_applied() {
    let dir = TempDir::new();
    let e = open(dir.path());
    put(&e, REAL, "1", "old");
    reset(&e, REAL);
    put(&e, REAL, "2", "real");
    put(&e, FF, "1", "ff");
    close(e);

    log_record(
        dir.path(),
        journal::Record {
            kind: journal::KIND_ENTITY_RESET,
            entity: REAL.to_vec(),
            r#gen: 1,
            ..journal::Record::default()
        },
    );

    for _ in 0..2 {
        let e = open(dir.path());
        expect(&e, REAL, &[]);
        expect(&e, FF, &[("1", "ff")]);
        close(e);
    }
}

#[test]
fn compacted_entities_keep_their_own_documents() {
    let dir = TempDir::new();
    let e = open_segmented(dir.path(), 4 << 10);
    let filler = "x".repeat(200);
    let ids: Vec<String> = (0..60).map(|i| format!("d{i:02}")).collect();
    for id in &ids {
        put(&e, FF, id, &format!("ff {filler}"));
        put(&e, FE, id, &format!("fe {filler}"));
    }
    close(e);
    log_record(
        dir.path(),
        journal::Record {
            kind: journal::KIND_DOC_PUT,
            entity: FF.to_vec(),
            key: b"extra".to_vec(),
            value: format!(r#"{{"id":"extra","v":"ff {filler}"}}"#).into_bytes(),
            r#gen: 1,
            ..journal::Record::default()
        },
    );

    let kept: Vec<&String> = ids.iter().step_by(5).collect();
    let e = open_segmented(dir.path(), 4 << 10);
    for id in &ids {
        if !kept.contains(&id) {
            delete(&e, FF, id);
            delete(&e, FE, id);
        }
    }
    e.checkpoint().expect("checkpoint");
    assert!(e.compact(usize::MAX).expect("compact") > 0);
    close(e);

    let moved = moved(dir.path());
    for name in [FF, FE] {
        for id in &kept {
            assert!(
                moved.contains(&(name.to_vec(), id.as_bytes().to_vec())),
                "{name:?} {id} was not moved"
            );
        }
    }

    for _ in 0..2 {
        let e = open_segmented(dir.path(), 4 << 10);
        assert_eq!(types(&e), [FE, FF]);
        for (name, text, extra) in [(FF, "ff", 1), (FE, "fe", 0)] {
            assert_eq!(e.snapshot(name).len(), kept.len() + extra);
            for id in &kept {
                assert_eq!(value(&e, name, id), Some(format!("{text} {filler}")));
            }
        }
        close(e);
    }
}

const E9: &[u8] = b"d\xe9s";
const E8: &[u8] = b"d\xe8s";
const LOWERED: &[u8] = b"d\xef\xbf\xbds";

type Saved = Vec<(Vec<u8>, Vec<(String, String)>)>;

fn saved_folder(name: &str) -> TempDir {
    let dir = TempDir::new();
    let from = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/compat/testdata/names-0.4.0")
        .join(name);
    copy_folder(&from, dir.path());
    dir
}

fn entity(name: &[u8], mark: &str, ids: &[&str]) -> (Vec<u8>, Vec<(String, String)>) {
    let docs = ids
        .iter()
        .map(|id| (id.to_string(), format!("{mark}-{id}")))
        .collect();
    (name.to_vec(), docs)
}

fn mark(e: &Engine, name: &[u8], id: &str) -> Option<String> {
    let bytes = e.snapshot(name).get(id.as_bytes())?.bytes().expect("bytes");
    let mut doc = Map::new();
    json::unmarshal(&bytes, &mut doc).expect("json");
    match doc.get("label") {
        Some(Value::String(v)) => Some(v.clone()),
        _ => None,
    }
}

fn holds(e: &Engine, saved: &Saved, case: &str) {
    let mut names: Vec<Vec<u8>> = saved.iter().map(|(name, _)| name.clone()).collect();
    names.sort();
    let listed: Vec<Vec<u8>> = types(e)
        .into_iter()
        .filter(|name| !name.starts_with(b"_elysiandb_") && name != b"filler")
        .collect();
    assert_eq!(listed, names, "{case}");
    for (name, docs) in saved {
        assert_eq!(e.snapshot(name).len(), docs.len(), "{case} {name:?}");
        for (id, text) in docs {
            assert_eq!(
                mark(e, name, id).as_ref(),
                Some(text),
                "{case} {name:?} {id}"
            );
        }
    }
}

#[test]
fn folders_of_the_previous_version_keep_their_names() {
    let ids = || {
        vec![
            entity(E9, "value-1", &["u1", "u2", "u3"]),
            entity(E8, "value-2", &["v1", "v2"]),
        ]
    };
    let same = || {
        vec![
            entity(E9, "value-1", &["1", "2", "3"]),
            entity(E8, "value-2", &["1", "2"]),
        ]
    };
    let pair = |second: &[u8]| {
        vec![
            entity(FF, "value-1", &["x"]),
            entity(second, "value-2", &["y"]),
        ]
    };
    let cases: [(&str, Saved); 12] = [
        ("other-ids-clean", ids()),
        ("other-ids-killed", ids()),
        ("same-ids-clean", same()),
        ("same-ids-killed", same()),
        ("two-raw-names-clean", pair(FE)),
        ("two-raw-names-killed", pair(FE)),
        ("real-fffd-clean", pair(REAL)),
        ("real-fffd-killed", pair(REAL)),
        (
            "one-name",
            vec![
                entity(FF, "value-1", &["x"]),
                entity(b"book", "value-2", &["l"]),
            ],
        ),
        (
            "two-names",
            vec![
                entity(FF, "value-1", &["x"]),
                entity(FE, "value-2", &["y"]),
                entity(b"book", "value-3", &["l"]),
            ],
        ),
        (
            "control-utf8",
            vec![
                entity("d\u{e9}s".as_bytes(), "value-1", &["x"]),
                entity("d\u{e8}s".as_bytes(), "value-2", &["y"]),
            ],
        ),
        (
            "control-percent",
            vec![
                entity(b"a%FF", "value-1", &["x"]),
                entity(b"a%FE", "value-2", &["y"]),
                entity(b"d%E9s", "value-3", &["z"]),
                entity(b"d%E8s", "value-4", &["w"]),
            ],
        ),
    ];

    for (case, saved) in cases {
        let dir = saved_folder(case);
        for round in 0..3 {
            let e = open(dir.path());
            holds(&e, &saved, case);
            put(&e, b"filler", &format!("f{round}"), "filler");
            e.checkpoint().expect("checkpoint");
            close(e);
        }
        for _ in 0..2 {
            let e = open(dir.path());
            holds(&e, &saved, case);
            close(e);
        }
    }
}

#[test]
fn writes_logged_under_the_replaced_name_are_kept() {
    let dir = saved_folder("same-ids-clean");
    for (kind, id, value) in [
        (
            journal::KIND_DOC_PUT,
            "1",
            r#"{"id":"1","label":"changed"}"#,
        ),
        (journal::KIND_DOC_PUT, "9", r#"{"id":"9","label":"added"}"#),
        (journal::KIND_DOC_DELETE, "2", ""),
    ] {
        log_record(
            dir.path(),
            journal::Record {
                kind,
                entity: LOWERED.to_vec(),
                key: id.as_bytes().to_vec(),
                value: value.as_bytes().to_vec(),
                ..journal::Record::default()
            },
        );
    }
    let saved = vec![
        entity(E9, "value-1", &["1", "2", "3"]),
        entity(E8, "value-2", &["1", "2"]),
        (
            LOWERED.to_vec(),
            vec![
                ("1".to_string(), "changed".to_string()),
                ("9".to_string(), "added".to_string()),
            ],
        ),
    ];

    for _ in 0..2 {
        let e = open(dir.path());
        holds(&e, &saved, "replaced name");
        close(e);
    }
}

#[test]
fn a_name_is_found_past_an_unreadable_page() {
    for (spared, name) in [(1, FF), (0, UNREADABLE)] {
        let dir = TempDir::new();
        let e = open(dir.path());
        for batch in 0..4 {
            e.update(|tx| {
                tx.ensure_type(FF);
                for i in 0..500 {
                    let id = format!("d{batch}{i:03}");
                    let mut doc = Map::new();
                    doc.insert("id".to_string(), Value::String(id.clone()));
                    tx.put(FF, id.as_bytes(), &doc)?;
                }
                Ok(())
            })
            .expect("put");
        }
        close(e);
        let leaves = pages_of(dir.path(), "a\u{fffd}", "documents", Level::Leaf);
        assert!(leaves.len() > 1);
        for leaf in &leaves[spared..] {
            damage(dir.path(), leaf);
        }

        let e = open(dir.path());
        assert_eq!(types(&e), [name]);
        assert_eq!(e.snapshot(name).len(), 2000);
        e.abandon();
    }
}

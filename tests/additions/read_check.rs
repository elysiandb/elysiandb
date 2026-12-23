use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use elysiandb::acl;
use elysiandb::api;
use elysiandb::ariane::{self, Engine, Options, Snapshot};
use elysiandb::backup;
use elysiandb::globals;
use elysiandb::gocompat::json::{self, Map, Value};
use elysiandb::gocompat::time::Time;
use elysiandb::journal;
use elysiandb::security::{self, BasicUser, Role};
use elysiandb::storage;

use crate::tempdir::TempDir;
use crate::together::capture_log;

const ITEMS: &[u8] = b"items";
const OTHER: &[u8] = b"other";
const SEED: &[u8] = b"seed";
const MANIFEST: &str = "MANIFEST";
const LOG: &str = "log";
const SCHEMA: &str = "_elysiandb_core_schema";

fn options(dir: &Path, cache_bytes: i64) -> Options {
    Options {
        folder: dir.to_path_buf(),
        shards: 4,
        durability: journal::Mode::Sync,
        cache_bytes,
        ..Options::default()
    }
}

fn open(opts: Options) -> Arc<Engine> {
    ariane::open(opts).unwrap_or_else(|err| panic!("cannot open the engine: {err}"))
}

fn close(e: Arc<Engine>) {
    e.close()
        .unwrap_or_else(|err| panic!("cannot close the engine: {err}"));
}

fn checkpoint(e: &Engine) {
    e.checkpoint()
        .unwrap_or_else(|err| panic!("the checkpoint failed: {err}"));
}

fn put(e: &Engine, entity: &[u8], id: &str, body: &str) {
    let doc = Map::from([
        ("id".to_string(), Value::String(id.to_string())),
        ("body".to_string(), Value::String(body.to_string())),
    ]);
    e.update(|tx| tx.put(entity, id.as_bytes(), &doc))
        .unwrap_or_else(|err| panic!("cannot write {id}: {err}"));
}

fn reset(e: &Engine, entity: &[u8]) {
    e.update(|tx| {
        tx.reset_entity(entity);
        Ok(())
    })
    .unwrap_or_else(|err| panic!("cannot reset: {err}"));
}

fn body_of(view: &Snapshot, id: &str) -> Result<String, String> {
    let doc = view.get(id.as_bytes()).ok_or("absent")?;
    let found = doc.decode().map_err(|err| err.to_string())?;
    match found.get("body") {
        Some(Value::String(body)) => Ok(body.clone()),
        other => Err(format!("{other:?}")),
    }
}

fn place(view: &Snapshot, id: &str) -> (u32, u64) {
    let doc = view.get(id.as_bytes()).expect("a slot");
    (doc.seq(), doc.lsn())
}

fn assert_damaged(found: Result<String, String>) {
    let err = found.expect_err("another document was returned");
    assert!(err.contains("damaged document"), "{err}");
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("create");
    for entry in std::fs::read_dir(from).expect("list").flatten() {
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).expect("copy");
        }
    }
}

fn manifest(dir: &Path) -> Map {
    let data = std::fs::read(dir.join(MANIFEST)).expect("manifest");
    let mut found = Map::new();
    json::unmarshal(&data, &mut found).expect("a manifest");
    found
}

fn rewind(dir: &Path, log_of: &Path, position_of: &Path) {
    let mut kept = manifest(dir);
    let earlier = manifest(position_of);
    for key in ["lsn", "segment", "offset"] {
        kept.insert(key.to_string(), earlier[key].clone());
    }
    let data = json::marshal(&Value::Object(kept)).expect("encode");
    std::fs::write(dir.join(MANIFEST), data).expect("write the manifest");
    std::fs::remove_dir_all(dir.join(LOG)).expect("remove the log");
    copy_dir(&log_of.join(LOG), &dir.join(LOG));
}

fn start() -> TempDir {
    let dir = TempDir::new();
    let e = open(options(dir.path(), 0));
    put(&e, ITEMS, "x", "xxxx");
    put(&e, OTHER, "y", "yyyy");
    put(&e, SEED, "s", "ssss");
    close(e);
    dir
}

fn placed_id(other: &[u8]) -> &'static str {
    if other == ITEMS { "a" } else { "b" }
}

fn two_documents_at_one_place(other: &[u8]) -> TempDir {
    let base = start();
    let kept = TempDir::new();
    copy_dir(base.path(), kept.path());
    let e = open(options(kept.path(), 0));
    put(&e, ITEMS, "b", "bbbb");
    checkpoint(&e);
    e.abandon();

    let later = TempDir::new();
    copy_dir(base.path(), later.path());
    let e = open(options(later.path(), 0));
    put(&e, other, placed_id(other), "aaaa");
    e.abandon();

    rewind(kept.path(), later.path(), base.path());
    kept
}

#[test]
fn a_document_at_the_place_of_another_is_never_returned() {
    let _serial = crate::serial();
    for other in [ITEMS, OTHER] {
        for cache_bytes in [0, 1] {
            let dir = two_documents_at_one_place(other);
            let e = open(options(dir.path(), cache_bytes));
            let (seq_b, lsn_b) = place(&e.snapshot(ITEMS), "b");
            let id = placed_id(other);
            let (seq_a, lsn_a) = place(&e.snapshot(other), id);
            assert_eq!(lsn_a, lsn_b);
            assert_eq!(seq_a == seq_b, other == OTHER);

            assert_damaged(body_of(&e.snapshot(ITEMS), "b"));
            assert_eq!(body_of(&e.snapshot(other), id), Ok("aaaa".to_string()));
            assert_damaged(body_of(&e.snapshot(ITEMS), "b"));

            let mut refused = Vec::new();
            let mut read = 0;
            e.snapshot(ITEMS).scan_values(|d, raw| {
                match raw {
                    Ok(_) => read += 1,
                    Err(_) => refused.push(d.id().into_owned()),
                }
                true
            });
            assert_eq!(refused, vec![b"b".to_vec()]);
            assert_eq!(read, if other == ITEMS { 2 } else { 1 });
            e.abandon();
        }
    }
}

#[test]
fn a_view_taken_before_a_reset_never_reads_the_new_document() {
    let _serial = crate::serial();
    let base = TempDir::new();
    let e = open(options(base.path(), 0));
    put(&e, ITEMS, "x", "xxxx");
    reset(&e, ITEMS);
    put(&e, SEED, "s", "ssss");
    close(e);

    let dir = TempDir::new();
    copy_dir(base.path(), dir.path());
    let e = open(options(dir.path(), 0));
    put(&e, SEED, "w", "wwww");
    put(&e, ITEMS, "b", "bbbb");
    checkpoint(&e);
    e.abandon();
    rewind(dir.path(), base.path(), base.path());

    let e = open(options(dir.path(), 0));
    let before = e.snapshot(ITEMS);
    reset(&e, ITEMS);
    put(&e, ITEMS, "a", "aaaa");
    assert_eq!(place(&e.snapshot(ITEMS), "a"), place(&before, "b"));

    assert!(body_of(&before, "b").is_err());
    assert_eq!(body_of(&e.snapshot(ITEMS), "a"), Ok("aaaa".to_string()));
    assert!(body_of(&before, "b").is_err());
    e.abandon();
}

#[test]
fn a_view_taken_before_a_reset_still_reads_its_document() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let e = open(options(dir.path(), 1));
    put(&e, ITEMS, "b", "bbbb");
    let before = e.snapshot(ITEMS);
    reset(&e, ITEMS);

    assert_eq!(body_of(&before, "b"), Ok("bbbb".to_string()));
    close(e);
}

#[test]
fn a_written_document_is_read_from_the_cache() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let e = open(options(dir.path(), 0));
    put(&e, ITEMS, "b", "bbbb");
    let hits = e.stats().value_cache_hits;

    assert_eq!(body_of(&e.snapshot(ITEMS), "b"), Ok("bbbb".to_string()));

    assert_eq!(e.stats().value_cache_hits, hits + 1);
    close(e);
}

fn names() -> [Vec<u8>; 3] {
    [b"t".to_vec(), vec![0xff; 20], ITEMS.to_vec()]
}

fn listed_as(e: &Engine, entity: &[u8]) -> Vec<u8> {
    if !e.snapshot(entity).is_empty() {
        return entity.to_vec();
    }

    String::from_utf8_lossy(entity).into_owned().into_bytes()
}

fn assert_all_read(e: &Engine, expected: &[(Vec<u8>, String, String)]) {
    for (entity, id, body) in expected {
        assert_eq!(
            body_of(&e.snapshot(&listed_as(e, entity)), id),
            Ok(body.clone()),
            "{id} of {entity:?}"
        );
    }
    for entity in names() {
        e.snapshot(&listed_as(e, &entity)).scan_values(|d, raw| {
            raw.unwrap_or_else(|err| panic!("{:?} of {entity:?}: {err}", d.id()));
            true
        });
    }
}

#[test]
fn the_first_document_of_a_segment_is_read_after_a_restart() {
    let _serial = crate::serial();
    for entity in [b"t".to_vec(), vec![0xff; 20]] {
        let dir = TempDir::new();
        let e = open(options(dir.path(), 1));
        put(&e, &entity, "a", "first");
        close(e);

        let e = open(options(dir.path(), 1));
        let listed = listed_as(&e, &entity);
        assert_eq!(body_of(&e.snapshot(&listed), "a"), Ok("first".to_string()));
        close(e);
    }
}

#[test]
fn healthy_documents_are_read_after_a_restart_and_a_compaction() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let small = |cache_bytes| Options {
        segment_size: 4 << 10,
        ..options(dir.path(), cache_bytes)
    };
    let e = open(small(0));
    let mut expected = Vec::new();
    for entity in names() {
        for i in 0..120 {
            let id = format!("d{i:03}");
            let body = "v".repeat(i);
            put(&e, &entity, &id, &body);
            expected.push((entity.clone(), id, body));
        }
    }
    assert!(logs(dir.path()).len() > 6);
    close(e);

    let e = open(small(1));
    assert_all_read(&e, &expected);
    for (i, (entity, id, body)) in expected.iter_mut().enumerate() {
        if i % 4 != 0 {
            *body = format!("again {i}");
            put(&e, &listed_as(&e, entity), id, body);
        }
    }
    checkpoint(&e);
    assert!(e.compact(1000).expect("compaction") > 0);
    assert_all_read(&e, &expected);
    close(e);

    let e = open(small(1));
    assert_all_read(&e, &expected);
    close(e);
}

#[test]
fn a_document_is_read_before_it_is_written_and_above_the_scan_window() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let buffered = || Options {
        durability: journal::Mode::Background,
        flush_interval: Duration::from_secs(3600),
        ..options(dir.path(), 1)
    };
    let large = "l".repeat(5 << 20);
    let expected = [
        (b"t".to_vec(), "a".to_string(), "first".to_string()),
        (b"t".to_vec(), "b".to_string(), "alone".to_string()),
        (ITEMS.to_vec(), "big".to_string(), large),
        (ITEMS.to_vec(), "z".to_string(), "last".to_string()),
    ];
    let e = open(buffered());
    for (entity, id, body) in &expected {
        put(&e, entity, id, body);
        assert_eq!(body_of(&e.snapshot(entity), id), Ok(body.clone()), "{id}");
        e.flush_log().expect("flush");
    }
    close(e);

    let e = open(buffered());
    assert_all_read(&e, &expected);
    close(e);
}

fn logs(folder: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(folder).expect("list").flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(logs(&path));
        } else if folder.ends_with(LOG) {
            found.push(path);
        }
    }
    found.sort();
    found
}

fn record_name(entity: &[u8], id: &[u8]) -> Vec<u8> {
    let mut name = vec![entity.len() as u8];
    name.extend_from_slice(entity);
    name.push(id.len() as u8);
    name.extend_from_slice(id);
    name
}

fn misplace(entity: &[u8], id: &[u8]) {
    let mut other = id.to_vec();
    *other.last_mut().expect("an identifier") ^= 1;
    put_in_place_of(entity, id, entity, &other);
}

fn put_in_place_of(entity: &[u8], id: &[u8], other_entity: &[u8], other_id: &[u8]) {
    let name = record_name(entity, id);
    let other = record_name(other_entity, other_id);
    assert_eq!(name.len(), other.len());
    let folder = PathBuf::from(&globals::config().expect("configuration").store.folder);

    storage::close().expect("close");
    let changed = logs(&folder).iter().rev().any(|path| {
        let mut data = std::fs::read(path).expect("read");
        let Some(at) = data.windows(name.len()).rposition(|w| w == name) else {
            return false;
        };
        let end = at + name.len();
        data[at..end].copy_from_slice(&other);
        if let Some(found) = data[end..].windows(id.len()).position(|w| w == id) {
            let from = end + found;
            data[from..from + id.len()].copy_from_slice(other_id);
        }
        std::fs::write(path, data).expect("write");
        true
    });
    assert!(changed, "the record is not in the log");
    storage::load_db();
    storage::load_json_db();

    let doc = storage::engine()
        .expect("engine")
        .snapshot(entity)
        .get(id)
        .expect("a slot");
    assert!(doc.bytes().is_err(), "the record is still read");
}

fn setup() -> crate::hook::Setup {
    crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = false;
        cfg.api.schema.enabled = true;
    })
}

#[test]
fn a_misplaced_right_does_not_keep_the_account() {
    let _store = setup();
    security::create_basic_user(&BasicUser {
        username: b"bob".to_vec(),
        password: b"bob-password".to_vec(),
        role: Role::user(),
    })
    .expect("account");
    let right = acl::Acl {
        username: b"bob".to_vec(),
        entity: b"thing".to_vec(),
        permissions: acl::new_permissions(),
    };
    api::write_entity(acl::ACL_ENTITY.as_bytes(), &mut right.to_data_map());
    let mut doc = Map::from([("id".to_string(), Value::String("t1".to_string()))]);
    api::write_entity(b"thing", &mut doc);
    let id = acl::get_acl_entity_id(b"bob", b"thing");
    misplace(acl::ACL_ENTITY.as_bytes(), &id);

    security::delete_basic_user(b"bob").expect("delete");

    assert!(!security::basic_user_exists(b"bob"));
    assert!(!api::entity_exists(acl::ACL_ENTITY.as_bytes(), &id));
}

#[test]
fn a_misplaced_account_can_be_deleted() {
    let _store = setup();
    for (name, role) in [("root", Role::admin()), ("bob", Role::user())] {
        security::create_basic_user(&BasicUser {
            username: name.as_bytes().to_vec(),
            password: b"a-password".to_vec(),
            role,
        })
        .expect("account");
    }
    misplace(security::USER_ENTITY.as_bytes(), b"bob");

    security::delete_basic_user(b"bob").expect("delete");

    assert!(!security::basic_user_exists(b"bob"));
    assert!(security::basic_user_exists(b"root"));
}

#[test]
fn a_type_with_a_misplaced_schema_can_be_deleted() {
    let _store = setup();
    let mut doc = Map::from([("id".to_string(), Value::String("t1".to_string()))]);
    api::write_entity(b"thing", &mut doc);
    let fields = Map::from([("n".to_string(), Value::String("number".to_string()))]);
    api::update_entity_schema(b"thing", &fields);
    misplace(SCHEMA.as_bytes(), b"thing");
    api::take_write_failure();

    api::delete_entity_type(b"thing").expect("delete");

    assert_eq!(api::take_write_failure(), None);
    assert!(!api::entity_type_exists(b"thing"));
}

#[test]
fn a_backup_names_the_document_asked_for() {
    let _store = setup();
    let mut doc = Map::from([("id".to_string(), Value::String("wanted".to_string()))]);
    api::write_entity(b"thing", &mut doc);
    put_in_place_of(b"thing", b"wanted", b"zebra", b"strays");
    let (logs, _restore) = capture_log();

    let mut archive = Vec::new();
    let made = backup::create(&mut archive, Time::now());

    let text = logs.text();
    assert!(made.is_err(), "{text}");
    let line = text
        .lines()
        .find(|line| line.contains("documents cannot be read"))
        .unwrap_or_else(|| panic!("{text}"));
    for part in ["thing", "wanted", "the log holds a damaged document"] {
        assert!(line.contains(part), "{line}");
    }
    assert!(!text.contains("zebra"), "{text}");
    assert!(!text.contains("strays"), "{text}");
}

const OLDER: [&str; 8] = [
    "compat/testdata/v0.2.4/full",
    "compat/testdata/pr-format1/format1",
    "compat/testdata/pr-format1/format1-crash",
    "compat/testdata/v0.4.0-two-types",
    "compat/testdata/v0.4.0-three-types",
    "golden/persistence/folders/clean/before",
    "golden/persistence/folders/crash/before",
    "golden/persistence/folders/format1-upgraded/before",
];

fn assert_folder_reads(dir: &Path) -> usize {
    let e = open(Options {
        shards: 8,
        legacy_recovery: true,
        ..options(dir, 1)
    });
    let mut read = 0;
    for entity in e.types() {
        let view = e.snapshot(&entity);
        let mut ids = Vec::new();
        view.scan_values(|d, raw| {
            raw.unwrap_or_else(|err| panic!("{:?} of {entity:?}: {err}", d.id()));
            ids.push(d.id().into_owned());
            true
        });
        for id in &ids {
            view.get(id)
                .expect("a slot")
                .bytes()
                .unwrap_or_else(|err| panic!("{id:?} of {entity:?}: {err}"));
        }
        read += ids.len();
    }
    close(e);
    read
}

#[test]
fn documents_of_older_folders_are_read_from_the_log() {
    let _serial = crate::serial();
    for folder in OLDER {
        let from = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join(folder);
        let dir = TempDir::new();
        copy_dir(&from, dir.path());

        assert!(assert_folder_reads(dir.path()) > 0, "{folder}");
        assert!(assert_folder_reads(dir.path()) > 0, "{folder}");
    }
}

#[test]
fn restored_documents_are_read_from_the_log() {
    let _store = setup();
    for i in 0..40 {
        let mut doc = Map::from([("id".to_string(), Value::String(format!("d{i}")))]);
        api::write_entity(b"thing", &mut doc);
    }
    let mut archive = Vec::new();
    backup::create(&mut archive, Time::now()).expect("archive");
    backup::restore(Cursor::new(archive)).expect("restore");
    let folder = PathBuf::from(&globals::config().expect("configuration").store.folder);
    storage::close().expect("close");

    assert!(assert_folder_reads(&folder) >= 40);
}

#[test]
fn a_backup_can_skip_the_document_asked_for() {
    let _store = setup();
    for id in ["wanted", "beside"] {
        let mut doc = Map::from([("id".to_string(), Value::String(id.to_string()))]);
        api::write_entity(b"thing", &mut doc);
    }
    put_in_place_of(b"thing", b"wanted", b"zebra", b"strays");
    let out = TempDir::new();

    let (_, manifest) = backup::write_file_skipping_unreadable(out.path(), Time::now())
        .unwrap_or_else(|err| panic!("{err}"));

    assert_eq!(
        backup::documents_per_entity(&manifest.skipped),
        "\"thing\": 1"
    );
}

fn want(r: &journal::Record) -> journal::Expected<'_> {
    journal::Expected {
        entity: &r.entity,
        id: &r.key,
        lsn: r.lsn,
    }
}

#[test]
fn a_value_is_returned_only_for_the_document_asked_for() {
    let dir = TempDir::new();
    let j = journal::open(
        dir.path(),
        journal::Options {
            mode: journal::Mode::Write,
            ..journal::Options::default()
        },
    )
    .unwrap_or_else(|err| panic!("{err}"));
    j.start();
    let mut batch = vec![journal::Record {
        kind: journal::KIND_DOC_PUT,
        entity: b"books".to_vec(),
        r#gen: 300,
        key: vec![b'k'; 200],
        value: vec![b'v'; 20_000],
        ..journal::Record::default()
    }];
    match j.append(&mut batch) {
        Ok(t) => {
            if let Err(e) = t.wait() {
                panic!("{e}");
            }
        }
        Err(e) => panic!("{e}"),
    }
    let written = &batch[0];

    match j.read_value(written.loc, &want(written)) {
        Ok(v) if *v == written.value[..] => {}
        other => panic!("read back {other:?}"),
    }

    let other_key = vec![b'q'; 200];
    let shorter = journal::Location {
        length: written.loc.length - 1,
        ..written.loc
    };
    let wrong = [
        (
            written.loc,
            journal::Expected {
                entity: b"boats",
                ..want(written)
            },
        ),
        (
            written.loc,
            journal::Expected {
                id: &other_key,
                ..want(written)
            },
        ),
        (
            written.loc,
            journal::Expected {
                lsn: written.lsn + 1,
                ..want(written)
            },
        ),
        (shorter, want(written)),
    ];
    for (i, (loc, asked)) in wrong.iter().enumerate() {
        match j.read_value(*loc, asked) {
            Err(e) if e.to_string().contains("damaged document") => {}
            other => panic!("case {i}: {other:?}"),
        }
    }
    let _ = j.close();
}

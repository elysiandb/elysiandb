use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use elysiandb::api::{self, ImportItem, ImportRejection, WriteFailure};
use elysiandb::ariane::{
    BATCH_REFERENCE_KEYS, ERR_DISK_FULL, MAX_REFERENCE_PATH, MAX_REFERENCES, reference_keys,
};
use elysiandb::boot;
use elysiandb::configuration::Config;
use elysiandb::globals;
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::httpd::{Request, RequestCtx};
use elysiandb::log;
use elysiandb::storage;

use crate::page_sync::{FailingSyncFs, capture_log};

const SHELVES: &[u8] = b"shelves";
const OWNERS: &[u8] = b"owners";
const TAGS: &[u8] = b"tags";
const BOOKS: &[u8] = b"books";
const ZINES: &[u8] = b"zines";
const LAST_SEQ: u64 = u32::MAX as u64 - (1 << 16);
const FULL: &str = "entity cannot hold more documents";
const MARKER: &str = "second-batch-marker";

type Dump = BTreeMap<Vec<u8>, Vec<Map>>;

fn open_config(cfg: &mut Config) {
    cfg.api.hooks.enabled = false;
    cfg.api.schema.enabled = false;
    cfg.security.authentication.enabled = false;
}

fn text(value: &str) -> Value {
    Value::String(value.to_string())
}

fn doc(id: &str, value: &str) -> Map {
    Map::from([
        ("id".to_string(), text(id)),
        ("value".to_string(), text(value)),
    ])
}

fn shelf_id(i: usize) -> String {
    format!("s{i:04}")
}

fn shelf(i: usize) -> Map {
    let owner = Map::from([
        ("@entity".to_string(), text("owners")),
        ("name".to_string(), text("new")),
    ]);
    Map::from([
        ("id".to_string(), text(&shelf_id(i))),
        ("title".to_string(), text("shelf")),
        ("owner".to_string(), Value::Object(owner)),
    ])
}

fn tags() -> Vec<Map> {
    (0..10).map(|i| doc(&format!("t{i}"), "tag")).collect()
}

fn limit_owners_to_a_thousand_more() {
    limit_owners_to(1000);
}

fn limit_owners_to(left: u64) {
    let Some(e) = storage::engine() else {
        panic!("the storage engine is not open");
    };
    if let Err(err) = e.update(|tx| {
        tx.ensure_type(OWNERS);
        tx.put(OWNERS, b"seed", &doc("seed", "seed"))
    }) {
        panic!("cannot seed the owners: {err}");
    }
    let path = e.folder().join("MANIFEST");
    drop(e);
    if let Err(err) = storage::close() {
        panic!("cannot close the store: {err}");
    }

    let manifest = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(err) => panic!("cannot read the manifest: {err}"),
    };
    let key = "\"next_seq\": ";
    let found: Vec<usize> = manifest.match_indices(key).map(|(i, _)| i).collect();
    assert_eq!(found.len(), 1, "expected one entity in the manifest");
    let start = found[0] + key.len();
    let end = start
        + manifest[start..]
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(0);
    let edited = format!(
        "{}{}{}",
        &manifest[..start],
        LAST_SEQ - left,
        &manifest[end..]
    );
    if let Err(err) = std::fs::write(&path, edited) {
        panic!("cannot write the manifest: {err}");
    }
    storage::load_db();
}

fn enable_schemas() {
    let Some(current) = globals::config() else {
        panic!("the configuration is not set");
    };
    let mut cfg = (*current).clone();
    cfg.api.schema.enabled = true;
    globals::set_config(Some(Arc::new(cfg)));
}

fn messages(rejection: &ImportRejection) -> Vec<&str> {
    rejection
        .errors
        .iter()
        .map(|e| e.message.as_str())
        .collect()
}

struct Reply {
    status: u16,
    body: String,
    retry_after: String,
}

fn post_import(entities: Vec<(&str, Vec<Map>)>) -> Reply {
    let dump: Map = entities
        .into_iter()
        .map(|(entity, docs)| {
            let docs = docs.into_iter().map(Value::Object).collect();
            (entity.to_string(), Value::Array(docs))
        })
        .collect();
    let body = match elysiandb::gocompat::json::marshal(&dump) {
        Ok(b) => b,
        Err(err) => panic!("cannot encode the dump: {err}"),
    };
    let h = boot::new_http_handler(boot::new_router());
    let mut req = Request::new();
    req.header.set_method("POST");
    req.set_request_uri("/api/import");
    req.header.set_content_type("application/json");
    req.set_body(body.as_slice());
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    h(&mut ctx);

    Reply {
        status: ctx.response.status_code(),
        body: String::from_utf8_lossy(ctx.response.body()).into_owned(),
        retry_after: String::from_utf8_lossy(ctx.response.header.peek("Retry-After")).into_owned(),
    }
}

fn assert_rejected(rejected: &[ImportRejection], expected: &[(&[u8], usize, &str)], message: &str) {
    assert_eq!(rejected.len(), expected.len());
    for (rejection, (entity, index, id)) in rejected.iter().zip(expected) {
        assert_eq!(rejection.entity, *entity);
        assert_eq!(rejection.index, *index as i64);
        assert_eq!(rejection.id, *id);
        assert_eq!(messages(rejection), [message], "{id}");
        assert_eq!(rejection.errors[0].field, "", "{id}");
    }
}

#[test]
fn test_a_full_entity_rejects_the_documents_that_do_not_fit() {
    let _setup = crate::hook::setup_with(open_config);
    limit_owners_to_a_thousand_more();
    enable_schemas();
    let required = Map::from([
        ("type".to_string(), text("string")),
        ("required".to_string(), Value::Bool(true)),
    ]);
    api::update_entity_schema(
        SHELVES,
        &Map::from([("title".to_string(), Value::Object(required))]),
    );

    let mut shelves: Vec<Map> = (0..1500).map(shelf).collect();
    shelves[1100].remove("id");
    shelves[1200].insert("title".to_string(), Value::Number(7.0));
    let keys: usize = shelves
        .iter()
        .map(|d| {
            let mut parent = d.clone();
            let subs = api::extract_sub_entities(SHELVES, &mut parent);
            std::iter::once(parent)
                .chain(subs)
                .map(|m| reference_keys(Some(&Value::Object(m))))
                .sum::<usize>()
        })
        .sum();
    assert!(keys <= BATCH_REFERENCE_KEYS, "{keys}");
    let submitted = shelves.clone();
    let mut dump: Dump = BTreeMap::from([(SHELVES.to_vec(), shelves), (TAGS.to_vec(), tags())]);

    let (logs, _restore) = capture_log();
    if let Err(err) = log::configure(&log::Options {
        level: "debug".to_string(),
        ..log::Options::default()
    }) {
        panic!("cannot set the log level: {err}");
    }
    api::take_write_failure();
    let rejected = api::import_all(&mut dump);
    assert_eq!(api::take_write_failure(), Some(WriteFailure::EntityFull));

    assert_eq!(rejected.len(), 500);
    for (rejection, index) in rejected.iter().zip(1000..1500) {
        assert_eq!(rejection.entity, SHELVES);
        assert_eq!(rejection.index, index as i64);
        let id = if index == 1100 {
            String::new()
        } else {
            shelf_id(index)
        };
        assert_eq!(rejection.id, id);
        if index == 1200 {
            assert!(!rejection.errors.is_empty());
            assert!(!messages(rejection).contains(&FULL));
            assert_eq!(rejection.errors[0].field, "title");
        } else {
            assert_eq!(messages(rejection), [FULL], "{index}");
        }
    }

    assert_eq!(api::count_entities(SHELVES), 1000);
    for i in 0..1000 {
        assert!(
            api::read_entity_by_id(SHELVES, shelf_id(i).as_bytes()).is_some(),
            "{i}"
        );
        assert_ne!(dump[SHELVES][i], submitted[i], "{i}");
    }
    assert_eq!(&dump[SHELVES][1000..], &submitted[1000..]);
    assert_eq!(api::count_entities(TAGS), 10);
    assert_eq!(api::count_entities(OWNERS), 1001);
    assert_eq!(logs.count("entity=shelves documents=1000"), 1);
    assert_eq!(logs.count("entity=tags documents=10"), 1);
}

#[test]
fn test_the_import_audit_counts_only_the_documents_written() {
    let _setup = crate::hook::setup_with(open_config);
    limit_owners_to_a_thousand_more();
    let (logs, _restore) = capture_log();
    let reply = post_import(vec![
        ("shelves", (0..1500).map(shelf).collect()),
        ("tags", tags()),
    ]);

    assert_eq!(reply.status, 507, "{}", reply.body);
    assert_eq!(
        reply.body,
        r#"{"error":"entity cannot hold more documents","warning":"the import may be partial"}"#
    );
    assert_eq!(logs.count(r#"msg="import done""#), 1);
    assert_eq!(logs.count("entity_types=2 entities=1010 rejected=500 "), 1);
    assert_eq!(api::count_entities(SHELVES), 1000);
    assert_eq!(api::count_entities(TAGS), 10);
}

#[test]
fn test_an_import_into_a_closed_store_rejects_every_document() {
    let _setup = crate::hook::setup_with(open_config);
    let books = vec![doc("b1", "new"), doc("b2", "new")];
    let zines = vec![doc("z1", "new")];
    let mut dump: Dump = BTreeMap::from([(BOOKS.to_vec(), books.clone()), (ZINES.to_vec(), zines)]);
    if let Err(err) = storage::close() {
        panic!("cannot close the store: {err}");
    }

    let (logs, _restore) = capture_log();
    api::take_write_failure();
    let rejected = api::import_all(&mut dump);
    assert_eq!(api::take_write_failure(), Some(WriteFailure::Closed));

    assert_rejected(
        &rejected,
        &[(BOOKS, 0, "b1"), (BOOKS, 1, "b2"), (ZINES, 0, "z1")],
        "server shutting down",
    );
    assert_eq!(dump[BOOKS], books);
    assert_eq!(logs.count(r#"msg="write failed""#), 1);
}

pub(crate) struct FailingDisk {
    pub(crate) fs: FailingSyncFs,
    previous: storage::Hooks,
}

impl Drop for FailingDisk {
    fn drop(&mut self) {
        self.fs.fail_log_writes(false);
        self.fs.free_log_disk();
        storage::set_hooks(self.previous.clone());
        let _ = storage::close();
    }
}

pub(crate) fn setup_on_a_failing_disk() -> (crate::hook::Setup, FailingDisk) {
    setup_on_a_disk(None)
}

fn setup_on_a_disk(
    free_space: Option<elysiandb::ariane::FreeSpaceProbe>,
) -> (crate::hook::Setup, FailingDisk) {
    let fs = FailingSyncFs::new();
    let previous = storage::hooks();
    let setup = crate::hook::setup_with(|cfg| {
        let mut hooks = previous.clone();
        hooks.fs = Some(Arc::new(fs.clone()));
        hooks.free_space_probe = free_space;
        storage::set_hooks(hooks);
        open_config(cfg);
        cfg.store.min_free_disk_mb = 1;
        cfg.store.crash_recovery.enabled = Some(true);
        cfg.store.durability = "write".to_string();
    });
    (setup, FailingDisk { fs, previous })
}

fn seed(entity: &[u8], id: &str) {
    let mut old = doc(id, "old");
    api::write_entity(entity, &mut old);
    assert_eq!(api::take_write_failure(), None);
}

fn stored_value(entity: &[u8], id: &str) -> Option<Value> {
    api::read_entity_by_id(entity, id.as_bytes()).and_then(|d| d.get("value").cloned())
}

#[test]
fn test_an_import_keeps_the_documents_it_cannot_erase() {
    let (_setup, disk) = setup_on_a_failing_disk();
    seed(BOOKS, "old-book");
    seed(ZINES, "old-zine");
    disk.fs.fail_log_writes(true);
    assert!(storage::put_key_value(b"k", b"v").is_err());
    assert!(storage::refuses_deletes());
    let refused = storage::refused_writes();

    let mut dump: Dump = BTreeMap::from([
        (BOOKS.to_vec(), vec![doc("b1", "new"), doc("b2", "new")]),
        (ZINES.to_vec(), vec![doc("z1", "new")]),
    ]);
    let (logs, _restore) = capture_log();
    let rejected = api::import_all(&mut dump);

    assert_rejected(
        &rejected,
        &[(BOOKS, 0, "b1"), (BOOKS, 1, "b2"), (ZINES, 0, "z1")],
        "storage write failed",
    );
    assert!(storage::refused_writes() > refused);
    assert_eq!(logs.count(r#"msg="write failed""#), 0);

    disk.fs.fail_log_writes(false);
    let deadline = Instant::now() + Duration::from_secs(90);
    while storage::refuses_deletes() {
        assert!(Instant::now() < deadline, "writes never resumed");
        std::thread::sleep(Duration::from_millis(20));
    }
    if let Err(err) = storage::close() {
        panic!("cannot close the store: {err}");
    }
    storage::load_db();
    for (entity, id) in [(BOOKS, "old-book"), (ZINES, "old-zine")] {
        assert_eq!(api::count_entities(entity), 1);
        assert_eq!(stored_value(entity, id), Some(text("old")));
    }
}

#[test]
fn test_an_import_stops_at_the_batch_the_disk_refuses() {
    let (_setup, disk) = setup_on_a_failing_disk();
    seed(ZINES, "old-zine");
    let books: Vec<Map> = (0..2500)
        .map(|i| {
            let value = if (1000..2000).contains(&i) {
                MARKER
            } else {
                "new"
            };
            doc(&format!("b{i:04}"), value)
        })
        .collect();
    let mut dump: Dump = BTreeMap::from([
        (BOOKS.to_vec(), books),
        (ZINES.to_vec(), vec![doc("z1", "new")]),
    ]);
    disk.fs.fill_log_disk_at(MARKER);

    let (logs, _restore) = capture_log();
    let rejected = api::import_all(&mut dump);

    let ids: Vec<String> = (1000..2500).map(|i| format!("b{i:04}")).collect();
    let mut expected: Vec<(&[u8], usize, &str)> = ids
        .iter()
        .zip(1000..)
        .map(|(id, i)| (BOOKS, i, id.as_str()))
        .collect();
    expected.push((ZINES, 0, "z1"));
    assert_rejected(&rejected, &expected, "disk full");

    assert_eq!(logs.count(r#"msg="write failed""#), 1);
    for i in [0, 999] {
        assert_eq!(stored_value(BOOKS, &format!("b{i:04}")), Some(text("new")));
    }
    for i in [2000, 2499] {
        assert_eq!(stored_value(BOOKS, &format!("b{i:04}")), None);
    }
    assert_eq!(api::count_entities(ZINES), 1);
    assert_eq!(stored_value(ZINES, "old-zine"), Some(text("old")));
}

fn setup_on_a_disk_that_fills_at(marker: &str) -> (crate::hook::Setup, FailingDisk) {
    let (setup, disk, _) = setup_on_a_fillable_disk(marker);
    (setup, disk)
}

pub(crate) fn setup_on_a_fillable_disk(
    marker: &str,
) -> (crate::hook::Setup, FailingDisk, Arc<AtomicI64>) {
    let free = Arc::new(AtomicI64::new(1 << 40));
    let low_reads = Arc::new(AtomicUsize::new(0));
    let (space, reads) = (free.clone(), low_reads.clone());
    let remaining = free.clone();
    let (setup, disk) = setup_on_a_disk(Some(Arc::new(move || {
        let left = space.load(Ordering::SeqCst);
        if left == 0 {
            reads.fetch_add(1, Ordering::SeqCst);
        }
        Ok(left)
    })));
    if let Err(err) = storage::open(storage::MODE_SERVER) {
        panic!("cannot open the store: {err}");
    }
    disk.fs.before_log_write_of(marker, move || {
        free.store(0, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(30);
        while low_reads.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
    });
    (setup, disk, remaining)
}

fn assert_disk_full(reply: &Reply) {
    assert_eq!(storage::write_refusal(), Some(ERR_DISK_FULL));
    assert_eq!(reply.status, 507, "{}", reply.body);
    assert_eq!(
        reply.body,
        r#"{"error":"disk full","warning":"the import may be partial"}"#
    );
    assert_eq!(reply.retry_after, "30");
}

fn assert_kept(entity: &[u8], id: &str) {
    assert_eq!(api::count_entities(entity), 1, "{id}");
    assert_eq!(stored_value(entity, id), Some(text("old")), "{id}");
}

#[test]
fn test_a_disk_that_fills_during_an_entity_leaves_the_next_entities_as_they_were() {
    let (_setup, _disk) = setup_on_a_disk_that_fills_at(MARKER);
    seed(ZINES, "old-zine");
    seed(b"zones", "old-zone");
    let books = (0..2500)
        .map(|i| {
            let value = if i < 1000 { MARKER } else { "new" };
            doc(&format!("b{i:04}"), value)
        })
        .collect();

    let (logs, _restore) = capture_log();
    let reply = post_import(vec![
        ("books", books),
        ("zines", vec![doc("z1", "new")]),
        ("zones", Vec::new()),
    ]);

    assert_disk_full(&reply);
    assert_eq!(api::count_entities(BOOKS), 1000);
    assert_kept(ZINES, "old-zine");
    assert_kept(b"zones", "old-zone");
    assert_eq!(logs.count("entity_types=3 entities=1000 rejected=1501 "), 1);
}

#[test]
fn test_a_disk_that_fills_between_entities_leaves_the_next_entities_as_they_were() {
    let (_setup, _disk) = setup_on_a_disk_that_fills_at(MARKER);
    seed(ZINES, "old-zine");
    seed(b"zones", "old-zone");

    let (logs, _restore) = capture_log();
    let reply = post_import(vec![
        ("books", vec![doc("b1", MARKER), doc("b2", MARKER)]),
        ("zines", vec![doc("z1", "new")]),
        ("zones", Vec::new()),
    ]);

    assert_disk_full(&reply);
    assert_eq!(api::count_entities(BOOKS), 2);
    assert_kept(ZINES, "old-zine");
    assert_kept(b"zones", "old-zone");
    assert_eq!(logs.count("entity_types=3 entities=2 rejected=1 "), 1);
}

#[test]
fn test_a_disk_that_fills_before_empty_entities_leaves_them_as_they_were() {
    let (_setup, _disk) = setup_on_a_disk_that_fills_at(MARKER);
    seed(ZINES, "old-zine");
    seed(b"zones", "old-zone");

    let (logs, _restore) = capture_log();
    let reply = post_import(vec![
        ("books", vec![doc("b1", MARKER), doc("b2", MARKER)]),
        ("zines", Vec::new()),
        ("zones", Vec::new()),
    ]);

    assert_disk_full(&reply);
    assert_eq!(api::count_entities(BOOKS), 2);
    assert_kept(ZINES, "old-zine");
    assert_kept(b"zones", "old-zone");
    assert_eq!(logs.count("entity_types=3 entities=2 rejected=0 "), 1);
}

struct Meddling {
    doc: Map,
    accesses: Cell<usize>,
    change_inside_the_batch: bool,
}

impl Meddling {
    fn accessed(&self) {
        self.accesses.set(self.accesses.get() + 1);
        if self.change_inside_the_batch && self.accesses.get() == 3 {
            let Some(e) = storage::engine() else {
                panic!("the storage engine is not open");
            };
            let mut owner = doc("o0", "kept");
            owner.insert("name".to_string(), text("changed"));
            if let Err(err) = e.update(|tx| tx.put(OWNERS, b"o0", &owner)) {
                panic!("cannot change the owner: {err}");
            }
        }
    }
}

impl ImportItem for Meddling {
    fn document(&self) -> Option<&Map> {
        self.accessed();
        Some(&self.doc)
    }

    fn document_mut(&mut self) -> Option<&mut Map> {
        self.accessed();
        Some(&mut self.doc)
    }
}

fn conflicts() -> i64 {
    let Some(e) = storage::engine() else {
        panic!("the storage engine is not open");
    };
    e.stats().conflicts
}

#[test]
fn test_a_batch_run_again_counts_each_kept_copy_once() {
    let _setup = crate::hook::setup_with(open_config);
    let items: Vec<Meddling> = (0..4)
        .map(|i| {
            let mut item = shelf(i);
            for (field, entity) in [("owner", "owners"), ("tag", "tags")] {
                let copy = Map::from([
                    ("@entity".to_string(), text(entity)),
                    ("id".to_string(), text(&format!("o{i}"))),
                    ("name".to_string(), text("new")),
                ]);
                item.insert(field.to_string(), Value::Object(copy));
            }
            Meddling {
                doc: item,
                accesses: Cell::new(0),
                change_inside_the_batch: i == 3,
            }
        })
        .collect();
    let mut dump = BTreeMap::from([(SHELVES.to_vec(), items)]);
    let listed = api::ListedIds::of(&BTreeMap::from([(TAGS.to_vec(), Vec::<Map>::new())]));

    let before = conflicts();
    let (rejected, _, kept) =
        api::try_import_listed(&mut dump, &listed).expect("the dump is readable");

    assert_eq!(conflicts(), before + 1);
    assert!(rejected.is_empty(), "{rejected:?}");
    assert_eq!(kept.total(), 4);
    assert_eq!(kept.entries().len(), 4);
}

#[test]
fn test_a_batch_run_again_writes_every_nested_entity_and_rejects_once() {
    let _setup = crate::hook::setup_with(open_config);
    enable_schemas();
    let required = Map::from([
        ("type".to_string(), text("string")),
        ("required".to_string(), Value::Bool(true)),
    ]);
    api::update_entity_schema(
        SHELVES,
        &Map::from([("title".to_string(), Value::Object(required))]),
    );
    let items: Vec<Meddling> = (0..4)
        .map(|i| {
            let mut item = shelf(i);
            let owner = Map::from([
                ("@entity".to_string(), text("owners")),
                ("id".to_string(), text(&format!("o{i}"))),
                ("name".to_string(), text(&format!("name{i}"))),
            ]);
            item.insert("owner".to_string(), Value::Object(owner));
            if i == 1 {
                item.insert("title".to_string(), Value::Number(7.0));
            }
            Meddling {
                doc: item,
                accesses: Cell::new(0),
                change_inside_the_batch: i == 3,
            }
        })
        .collect();
    let mut dump = BTreeMap::from([(SHELVES.to_vec(), items)]);

    let (logs, _restore) = capture_log();
    if let Err(err) = log::configure(&log::Options {
        level: "debug".to_string(),
        ..log::Options::default()
    }) {
        panic!("cannot set the log level: {err}");
    }
    let before = conflicts();
    let rejected = api::import_all(&mut dump);

    assert_eq!(conflicts(), before + 1);
    let indexes: Vec<i64> = rejected.iter().map(|r| r.index).collect();
    assert_eq!(indexes, [1]);
    assert_eq!(api::count_entities(SHELVES), 3);
    assert_eq!(api::count_entities(OWNERS), 3);
    for i in [0, 2, 3] {
        let Some(owner) = api::read_entity_by_id(OWNERS, format!("o{i}").as_bytes()) else {
            panic!("o{i} is missing");
        };
        assert_eq!(owner.get("name"), Some(&text(&format!("name{i}"))), "{i}");
    }
    assert_eq!(stored_value(OWNERS, "o0"), Some(text("kept")));
    assert_eq!(logs.count("entity=shelves documents=3"), 1);
}

fn link(i: usize) -> Value {
    Value::Object(Map::from([
        ("@entity".to_string(), text("users")),
        ("id".to_string(), text(&format!("u{i}"))),
    ]))
}

#[test]
fn test_an_import_goes_on_after_a_refused_reference_limit() {
    let _setup = crate::hook::setup_with(open_config);
    let many = Map::from([
        ("id".to_string(), text("many")),
        (
            "links".to_string(),
            Value::Array((0..=MAX_REFERENCES).map(link).collect()),
        ),
    ]);
    let long = Map::from([
        ("id".to_string(), text("long")),
        ("k".repeat(MAX_REFERENCE_PATH + 1), link(0)),
    ]);
    let mut dump: Dump = BTreeMap::from([
        (BOOKS.to_vec(), vec![many]),
        (SHELVES.to_vec(), vec![long]),
        (ZINES.to_vec(), vec![doc("z1", "new")]),
    ]);

    let rejected = api::import_all(&mut dump);

    let seen: Vec<(&[u8], Vec<&str>)> = rejected
        .iter()
        .map(|r| (r.entity.as_slice(), messages(r)))
        .collect();
    assert_eq!(
        seen,
        [
            (BOOKS, vec!["too many references"]),
            (SHELVES, vec!["reference path too long"]),
        ]
    );
    assert_eq!(stored_value(ZINES, "z1"), Some(text("new")));
}

struct Repairing {
    doc: Map,
    accesses: Cell<usize>,
    repair: Option<FailingSyncFs>,
}

impl Repairing {
    fn new(doc: Map) -> Repairing {
        Repairing {
            doc,
            accesses: Cell::new(0),
            repair: None,
        }
    }
}

impl ImportItem for Repairing {
    fn document(&self) -> Option<&Map> {
        self.accesses.set(self.accesses.get() + 1);
        if self.accesses.get() == 4
            && let Some(fs) = &self.repair
        {
            fs.fail_log_writes(false);
            let deadline = Instant::now() + Duration::from_secs(90);
            while storage::write_refusal().is_some() {
                assert!(Instant::now() < deadline, "writes never resumed");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        Some(&self.doc)
    }

    fn document_mut(&mut self) -> Option<&mut Map> {
        Some(&mut self.doc)
    }
}

#[test]
fn test_an_import_stays_stopped_once_the_disk_accepts_writes_again() {
    let (_setup, disk) = setup_on_a_failing_disk();
    seed(ZINES, "old-zine");
    seed(b"zones", "old-zone");
    let mut books: Vec<Repairing> = (0..1500)
        .map(|i| {
            let value = if i < 1000 { MARKER } else { "new" };
            Repairing::new(doc(&format!("b{i:04}"), value))
        })
        .collect();
    books[0].repair = Some(disk.fs.clone());
    let mut dump = BTreeMap::from([
        (BOOKS.to_vec(), books),
        (ZINES.to_vec(), vec![Repairing::new(doc("z1", "new"))]),
        (b"zones".to_vec(), Vec::new()),
    ]);
    let fs = disk.fs.clone();
    disk.fs
        .before_log_write_of(MARKER, move || fs.fail_log_writes(true));

    let rejected = api::import_all(&mut dump);

    assert_eq!(storage::write_refusal(), None);
    let assert_nothing_else_changed = || {
        for i in [1000, 1499] {
            assert_eq!(stored_value(BOOKS, &format!("b{i:04}")), None);
        }
        assert_kept(ZINES, "old-zine");
        assert_kept(b"zones", "old-zone");
    };
    assert_nothing_else_changed();
    assert_eq!(rejected.len(), 1501);
    for rejection in &rejected {
        assert_eq!(messages(rejection), ["storage write failed"]);
    }

    if let Err(err) = storage::close() {
        panic!("cannot close the store: {err}");
    }
    storage::load_db();
    assert_nothing_else_changed();
}

#[test]
fn test_an_import_refused_for_disk_space_succeeds_once_space_comes_back() {
    let (_setup, _disk, free) = setup_on_a_fillable_disk(MARKER);
    seed(ZINES, "old-zine");
    seed(b"zones", "old-zone");
    let dump = || {
        vec![
            ("books", vec![doc("b1", MARKER), doc("b2", MARKER)]),
            ("zines", Vec::new()),
            ("zones", Vec::new()),
        ]
    };

    assert_disk_full(&post_import(dump()));
    assert_kept(ZINES, "old-zine");
    assert_kept(b"zones", "old-zone");

    free.store(1 << 40, Ordering::SeqCst);
    let deadline = Instant::now() + Duration::from_secs(30);
    while storage::write_refusal().is_some() {
        assert!(Instant::now() < deadline, "writes never resumed");
        std::thread::sleep(Duration::from_millis(20));
    }

    let reply = post_import(dump());

    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(reply.body, r#"{"status":"import completed"}"#);
    assert_eq!(api::count_entities(BOOKS), 2);
    for id in ["b1", "b2"] {
        assert_eq!(stored_value(BOOKS, id), Some(text(MARKER)), "{id}");
    }
    assert_eq!(api::count_entities(ZINES), 0);
    assert_eq!(api::count_entities(b"zones"), 0);
}

#[test]
fn test_an_import_keeps_an_entity_whose_first_batch_is_refused() {
    let _setup = crate::hook::setup_with(open_config);
    limit_owners_to(10);
    seed(SHELVES, "old-shelf");
    let shelves: Vec<Map> = (0..1500)
        .map(|i| {
            if i < 1000 {
                shelf(i)
            } else {
                doc(&shelf_id(i), "new")
            }
        })
        .collect();
    let submitted = shelves.clone();
    let mut dump: Dump = BTreeMap::from([(SHELVES.to_vec(), shelves), (TAGS.to_vec(), tags())]);

    api::take_write_failure();
    let rejected = api::import_all(&mut dump);
    assert_eq!(api::take_write_failure(), Some(WriteFailure::EntityFull));

    assert_eq!(rejected.len(), 1500);
    for (i, rejection) in rejected.iter().enumerate() {
        assert_eq!(rejection.entity, SHELVES);
        assert_eq!(rejection.index, i as i64);
        assert_eq!(messages(rejection), [FULL], "{i}");
    }
    assert_eq!(dump[SHELVES], submitted);
    let assert_nothing_replaced = || {
        assert_kept(SHELVES, "old-shelf");
        assert_eq!(api::count_entities(OWNERS), 1);
        assert_eq!(api::count_entities(TAGS), 10);
    };
    assert_nothing_replaced();

    let reply = post_import(vec![("shelves", submitted.clone())]);
    assert_eq!(reply.status, 507, "{}", reply.body);
    assert_eq!(
        reply.body,
        r#"{"error":"entity cannot hold more documents"}"#
    );
    let reply = post_import(vec![("shelves", submitted), ("tags", tags())]);
    assert_eq!(reply.status, 507, "{}", reply.body);
    assert_nothing_replaced();

    if let Err(err) = storage::close() {
        panic!("cannot close the store: {err}");
    }
    storage::load_db();
    assert_nothing_replaced();
}

#[test]
fn test_a_restart_finds_the_old_documents_or_the_first_batch() {
    let (_setup, disk) = setup_on_a_failing_disk();
    seed(BOOKS, "old-book");
    let mut dump: Dump =
        BTreeMap::from([(BOOKS.to_vec(), vec![doc("b1", "new"), doc("b2", MARKER)])]);
    disk.fs.fill_log_disk_at(MARKER);

    let rejected = api::import_all(&mut dump);

    assert_rejected(
        &rejected,
        &[(BOOKS, 0, "b1"), (BOOKS, 1, "b2")],
        "disk full",
    );
    let Some(e) = storage::engine() else {
        panic!("the storage engine is not open");
    };
    e.abandon();
    drop(e);
    let _ = storage::close();
    disk.fs.free_log_disk();
    storage::load_db();
    assert_kept(BOOKS, "old-book");
}

fn mistyped(id: &str) -> Map {
    let mut item = doc(id, "new");
    item.insert("title".to_string(), Value::Number(7.0));
    item
}

#[test]
fn test_the_old_documents_go_with_the_first_batch_that_writes() {
    let _setup = crate::hook::setup_with(open_config);
    seed(BOOKS, "old-book");
    seed(SHELVES, "old-shelf");
    seed(TAGS, "old-tag");
    enable_schemas();
    for entity in [BOOKS, SHELVES] {
        let required = Map::from([
            ("type".to_string(), text("string")),
            ("required".to_string(), Value::Bool(true)),
        ]);
        api::update_entity_schema(
            entity,
            &Map::from([("title".to_string(), Value::Object(required))]),
        );
    }
    let shelves: Vec<Map> = (0..1002)
        .map(|i| {
            let mut item = doc(&shelf_id(i), "new");
            let title = if i < 1000 {
                Value::Number(7.0)
            } else {
                text("kept")
            };
            item.insert("title".to_string(), title);
            item
        })
        .collect();
    let mut dump: Dump = BTreeMap::from([
        (BOOKS.to_vec(), vec![mistyped("b1"), mistyped("b2")]),
        (SHELVES.to_vec(), shelves),
        (TAGS.to_vec(), Vec::new()),
    ]);

    let rejected = api::import_all(&mut dump);

    assert_eq!(rejected.len(), 1002);
    assert_kept(BOOKS, "old-book");
    assert_eq!(api::count_entities(SHELVES), 2);
    assert_eq!(stored_value(SHELVES, "old-shelf"), None);
    assert_eq!(api::count_entities(TAGS), 0);
}

#[test]
fn test_a_write_to_an_entity_named_import_carries_no_warning() {
    let (_setup, disk) = setup_on_a_failing_disk();
    seed(b"import", "i1");
    disk.fs.fill_log_disk_at(MARKER);
    let h = boot::new_http_handler(boot::new_router());
    let mut req = Request::new();
    req.header.set_method("PUT");
    req.set_request_uri("/api/import");
    req.header.set_content_type("application/json");
    req.set_body(format!(r#"[{{"id":"i1","value":"{MARKER}"}}]"#).as_bytes());
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);

    h(&mut ctx);

    assert_eq!(ctx.response.status_code(), 507);
    assert_eq!(
        String::from_utf8_lossy(ctx.response.body()),
        r#"{"error":"disk full"}"#
    );
}

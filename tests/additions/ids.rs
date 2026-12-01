use std::collections::HashSet;
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use elysiandb::api;
use elysiandb::ariane::seq_key;
use elysiandb::boot;
use elysiandb::gocompat::json::{self, Map, Value};
use elysiandb::httpd::{Request, RequestCtx};
use elysiandb::pagetree::Tree;
use elysiandb::storage;
use elysiandb::uuid;

const THREADS: usize = 8;
const PER_THREAD: usize = 25_000;
const TREE_DOCS: usize = 50_000;
const TREE_ROUND: usize = 1_000;
const TREE_RATIO: usize = 10;
const IDS_PER_MS: usize = 100;
const START_MS: u64 = 1_764_547_200_000;
const ENGINE_BASE: usize = 10_000;
const ENGINE_ROUNDS: usize = 10;
const ENGINE_ROUND: usize = 500;
const ENGINE_RATIO: i64 = 3;
const ENTITY: &[u8] = b"ids";

fn now_millis() -> u64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => u64::try_from(d.as_millis()).unwrap_or(u64::MAX),
        Err(_) => 0,
    }
}

fn is_lower_hex(c: u8) -> bool {
    c.is_ascii_digit() || (b'a'..=b'f').contains(&c)
}

fn assert_v7(id: &str) {
    let b = id.as_bytes();
    assert_eq!(b.len(), 36, "{id} is not 36 characters long");
    for (i, &c) in b.iter().enumerate() {
        match i {
            8 | 13 | 18 | 23 => assert_eq!(c, b'-', "{id} has no dash at {i}"),
            _ => assert!(is_lower_hex(c), "{id} is not lowercase hex at {i}"),
        }
    }
    assert_eq!(b[14], b'7', "{id} is not version 7");
    assert!(
        matches!(b[19], b'8' | b'9' | b'a' | b'b'),
        "{id} has no RFC variant"
    );
}

fn timestamp(id: &str) -> u64 {
    let hex: String = id.chars().filter(|&c| c != '-').take(12).collect();
    match u64::from_str_radix(&hex, 16) {
        Ok(ms) => ms,
        Err(err) => panic!("{id} has no timestamp: {err}"),
    }
}

#[test]
fn test_generated_ids_are_uuid_v7() {
    for _ in 0..1000 {
        let before = now_millis();
        let id = uuid::new_v7();
        let after = now_millis();
        assert_v7(&id);
        let ms = timestamp(&id);
        assert!(
            before <= ms && ms <= after,
            "{id} carries {ms}, outside [{before}, {after}]"
        );
    }
}

#[test]
fn test_ids_generated_at_a_given_time_carry_it() {
    for ms in [0, 1, START_MS, 0xffff_ffff_ffff] {
        let id = uuid::new_v7_at(ms);
        assert_v7(&id);
        assert_eq!(timestamp(&id), ms);
    }
    assert_eq!(timestamp(&uuid::new_v7_at(1 << 48 | 5)), 5);
}

#[test]
fn test_generated_ids_are_unique_under_concurrency() {
    let handles: Vec<_> = (0..THREADS)
        .map(|_| thread::spawn(|| (0..PER_THREAD).map(|_| uuid::new_v7()).collect::<Vec<_>>()))
        .collect();
    let mut seen = HashSet::with_capacity(THREADS * PER_THREAD);
    for h in handles {
        let ids = match h.join() {
            Ok(ids) => ids,
            Err(_) => panic!("a generating thread panicked"),
        };
        for id in ids {
            assert_v7(&id);
            assert!(seen.insert(id.clone()), "duplicate id {id}");
        }
    }
    assert_eq!(seen.len(), THREADS * PER_THREAD);
}

fn doc(n: usize, id: Option<String>) -> Map {
    let mut m = Map::new();
    if let Some(id) = id {
        m.insert("id".to_string(), Value::String(id));
    }
    m.insert("n".to_string(), Value::Number(n as f64));
    m
}

fn post(path: &str, body: &str) -> (u16, Value) {
    let h = boot::new_http_handler(boot::new_router());
    let mut req = Request::new();
    req.header.set_method("POST");
    req.set_request_uri(path);
    req.header.set_content_type("application/json");
    req.set_body(body.as_bytes());
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    h(&mut ctx);

    let status = ctx.response.status_code();
    match json::unmarshal_value(ctx.response.body()) {
        Ok(v) => (status, v),
        Err(err) => panic!("the response of {path} is not JSON: {err}"),
    }
}

fn id_of(v: &Value) -> String {
    match v {
        Value::Object(m) => match m.get("id") {
            Some(Value::String(id)) => id.clone(),
            other => panic!("no id in the response: {other:?}"),
        },
        other => panic!("not a document: {other:?}"),
    }
}

fn http_config(cfg: &mut elysiandb::configuration::Config) {
    cfg.api.hooks.enabled = false;
    cfg.api.schema.enabled = false;
    cfg.security.authentication.enabled = false;
}

#[test]
fn test_a_document_created_over_http_without_id_gets_a_v7_id() {
    let _setup = crate::hook::setup_with(http_config);

    let (status, created) = post("/api/ids", r#"{"n":1}"#);
    assert_eq!(status, 200, "single create answered {created:?}");
    let id = id_of(&created);
    assert_v7(&id);
    assert!(api::read_entity_by_id(ENTITY, id.as_bytes()).is_some());

    let (status, created) = post("/api/ids", r#"[{"n":2},{"n":3}]"#);
    assert_eq!(status, 200, "list create answered {created:?}");
    let Value::Array(items) = &created else {
        panic!("the list create did not answer a list: {created:?}");
    };
    assert_eq!(items.len(), 2);
    for item in items {
        let id = id_of(item);
        assert_v7(&id);
        assert!(api::read_entity_by_id(ENTITY, id.as_bytes()).is_some());
    }
}

#[test]
fn test_a_document_created_without_id_gets_a_v7_id() {
    let _setup = crate::hook::setup(false);
    let mut created = doc(1, None);
    let errors = api::write_entity(ENTITY, &mut created);
    assert!(errors.is_empty(), "the write failed: {errors:?}");
    let id = match created.get("id") {
        Some(Value::String(id)) => id.clone(),
        other => panic!("no generated id: {other:?}"),
    };
    assert_v7(&id);
    assert!(api::read_entity_by_id(ENTITY, id.as_bytes()).is_some());

    let given = uuid::new_v4();
    let mut supplied = doc(2, Some(given.clone()));
    let errors = api::write_entity(ENTITY, &mut supplied);
    assert!(errors.is_empty(), "the write failed: {errors:?}");
    assert_eq!(
        supplied.get("id"),
        Some(&Value::String(given.clone())),
        "the client id was replaced"
    );
    assert!(api::read_entity_by_id(ENTITY, given.as_bytes()).is_some());
}

fn dirty_tree_pages(mut next_id: impl FnMut(usize) -> String) -> usize {
    let mut tree = Tree::new(None);
    let mut stored: u64 = 0;
    let mut dirty = 0;
    let mut seq: u32 = 0;
    for _ in 0..TREE_DOCS / TREE_ROUND {
        for _ in 0..TREE_ROUND {
            let id = next_id(seq as usize);
            seq += 1;
            tree = tree.put(id.as_bytes(), &seq_key(seq)).0;
        }
        let flushed = tree.for_each_dirty(|r, _| {
            stored += 1;
            dirty += 1;
            r.persisted(stored, 1);
            Ok(())
        });
        if let Err(err) = flushed {
            panic!("{err}");
        }
    }
    assert_eq!(tree.len(), TREE_DOCS);

    dirty
}

#[test]
fn test_v7_ids_dirty_far_fewer_id_tree_pages_than_v4_ids() {
    let v7 = dirty_tree_pages(|i| uuid::new_v7_at(START_MS + (i / IDS_PER_MS) as u64));
    let v4 = dirty_tree_pages(|_| uuid::new_v4());
    println!("id tree dirty pages over {TREE_DOCS} ids: v7 {v7}, v4 {v4}");
    assert!(
        v7 * TREE_RATIO <= v4,
        "v7 dirtied {v7} pages, v4 {v4}: less than {TREE_RATIO} times fewer"
    );
}

fn written_pages(server_ids: bool) -> i64 {
    let _setup = crate::hook::setup(false);
    let Some(e) = storage::engine() else {
        panic!("the storage engine is not open");
    };
    let checkpoint = || {
        if let Err(err) = e.checkpoint() {
            panic!("the checkpoint failed: {err}");
        }
    };
    let mut n = 0;
    let mut write = |count: usize| {
        let mut list: Vec<Map> = (0..count)
            .map(|_| {
                n += 1;
                doc(n, (!server_ids).then(uuid::new_v4))
            })
            .collect();
        let errors = api::write_list_of_entities(ENTITY, &mut list);
        assert!(
            errors.iter().all(Vec::is_empty),
            "a write failed: {errors:?}"
        );
    };

    write(ENGINE_BASE);
    checkpoint();

    let before = e.stats().page_writes;
    for _ in 0..ENGINE_ROUNDS {
        write(ENGINE_ROUND);
        checkpoint();
    }
    let written = e.stats().page_writes - before;
    assert_eq!(
        api::count_entities(ENTITY),
        ENGINE_BASE + ENGINE_ROUNDS * ENGINE_ROUND
    );

    written
}

#[test]
fn test_server_generated_ids_write_far_fewer_pages_than_v4_ids() {
    let v7 = written_pages(true);
    let v4 = written_pages(false);
    println!("pages written over {ENGINE_ROUNDS} checkpoints: server ids {v7}, v4 ids {v4}");
    assert!(v7 > 0, "no page was written");
    assert!(
        v7 * ENGINE_RATIO <= v4,
        "server ids wrote {v7} pages, v4 ids {v4}: less than {ENGINE_RATIO} times fewer"
    );
}

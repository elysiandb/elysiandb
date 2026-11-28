use std::path::PathBuf;

use elysiandb::api::{self, WriteFailure};
use elysiandb::boot;
use elysiandb::configuration::Config;
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::httpd::{Request, RequestCtx};
use elysiandb::storage;

const ENTITY: &[u8] = b"shelves";
const LAST_SEQ: u64 = u32::MAX as u64 - (1 << 16);

fn doc(id: &str, value: Value) -> Map {
    Map::from([
        ("id".to_string(), Value::String(id.to_string())),
        ("value".to_string(), value),
    ])
}

fn open_config(cfg: &mut Config) {
    cfg.api.hooks.enabled = false;
    cfg.api.schema.enabled = false;
    cfg.security.authentication.enabled = false;
}

struct Reply {
    status: u16,
    body: String,
    retry_after: String,
}

fn post(path: &str, body: &str) -> Reply {
    let h = boot::new_http_handler(boot::new_router());
    let mut req = Request::new();
    req.header.set_method("POST");
    req.set_request_uri(path);
    req.header.set_content_type("application/json");
    req.set_body(body.as_bytes());
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    h(&mut ctx);

    Reply {
        status: ctx.response.status_code(),
        body: String::from_utf8_lossy(ctx.response.body()).into_owned(),
        retry_after: String::from_utf8_lossy(ctx.response.header.peek("Retry-After")).into_owned(),
    }
}

#[test]
fn test_a_write_after_the_store_is_closed_asks_to_retry() {
    let _setup = crate::hook::setup_with(open_config);
    let _ = storage::close();

    let reply = post("/api/shelves", r#"{"id":"s1"}"#);
    assert_eq!(reply.status, 503, "{}", reply.body);
    assert_eq!(reply.body, r#"{"error":"server shutting down"}"#);
    assert_eq!(reply.retry_after, "1");
}

#[test]
fn test_a_document_that_cannot_be_encoded_is_never_written() {
    let _setup = crate::hook::setup_with(open_config);
    api::take_write_failure();

    let mut single = doc("s1", Value::Number(f64::NAN));
    api::write_entity(ENTITY, &mut single);
    assert_eq!(api::take_write_failure(), Some(WriteFailure::Unencodable));
    assert!(api::read_entity_by_id(ENTITY, b"s1").is_none());

    let mut list = vec![
        doc("s2", Value::String("kept".to_string())),
        doc("s3", Value::Number(f64::INFINITY)),
    ];
    api::write_list_of_entities(ENTITY, &mut list);
    assert_eq!(api::take_write_failure(), Some(WriteFailure::Unencodable));
    assert!(api::read_entity_by_id(ENTITY, b"s2").is_none());
    assert!(api::read_entity_by_id(ENTITY, b"s3").is_none());

    let mut valid = doc("s4", Value::String("first".to_string()));
    api::write_entity(ENTITY, &mut valid);
    assert_eq!(api::take_write_failure(), None);
    let change = Map::from([("value".to_string(), Value::Number(f64::NAN))]);
    api::update_entity_by_id(ENTITY, b"s4", &change);
    assert_eq!(api::take_write_failure(), Some(WriteFailure::Unencodable));
    let Some(stored) = api::read_entity_by_id(ENTITY, b"s4") else {
        panic!("the document is missing");
    };
    assert_eq!(
        stored.get("value"),
        Some(&Value::String("first".to_string()))
    );
}

fn manifest_path() -> PathBuf {
    let Some(e) = storage::engine() else {
        panic!("the storage engine is not open");
    };
    e.folder().join("MANIFEST")
}

fn set_next_seq(path: &PathBuf, next: u64) {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(err) => panic!("cannot read the manifest: {err}"),
    };
    let key = "\"next_seq\": ";
    let found: Vec<usize> = text.match_indices(key).map(|(i, _)| i).collect();
    assert_eq!(found.len(), 1, "expected one entity in the manifest");
    let start = found[0] + key.len();
    let end = start
        + text[start..]
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(0);
    let edited = format!("{}{next}{}", &text[..start], &text[end..]);
    if let Err(err) = std::fs::write(path, edited) {
        panic!("cannot write the manifest: {err}");
    }
}

#[test]
fn test_an_entity_without_sequence_numbers_left_refuses_new_documents() {
    let _setup = crate::hook::setup_with(open_config);
    let mut first = doc("s1", Value::String("first".to_string()));
    api::write_entity(ENTITY, &mut first);
    let path = manifest_path();
    if let Err(err) = storage::close() {
        panic!("cannot close the store: {err}");
    }
    set_next_seq(&path, LAST_SEQ);
    storage::load_db();
    api::take_write_failure();

    let mut fresh = doc("s2", Value::String("second".to_string()));
    api::write_entity(ENTITY, &mut fresh);
    assert_eq!(api::take_write_failure(), Some(WriteFailure::EntityFull));
    assert!(api::read_entity_by_id(ENTITY, b"s2").is_none());

    let change = Map::from([("value".to_string(), Value::String("changed".to_string()))]);
    api::update_entity_by_id(ENTITY, b"s1", &change);
    assert_eq!(api::take_write_failure(), None);
    let Some(stored) = api::read_entity_by_id(ENTITY, b"s1") else {
        panic!("the document is missing");
    };
    assert_eq!(
        stored.get("value"),
        Some(&Value::String("changed".to_string()))
    );

    let reply = post("/api/shelves", r#"{"id":"s3"}"#);
    assert_eq!(reply.status, 507, "{}", reply.body);
    assert_eq!(
        reply.body,
        r#"{"error":"entity cannot hold more documents"}"#
    );
    assert_eq!(reply.retry_after, "");
}

#[test]
fn test_a_transaction_committed_after_the_store_is_closed_asks_to_retry() {
    let _setup = crate::hook::setup_with(open_config);
    let tx = elysiandb::transaction::begin_transaction();
    let op = elysiandb::transaction::TxOperation {
        kind: "write".to_string(),
        entity: ENTITY.to_vec(),
        id: Vec::new(),
        data: doc("t1", Value::String("pending".to_string())),
        fields: api::ByteFields::new(),
    };
    if let Err(err) = elysiandb::transaction::add_operation(&tx.id, op) {
        panic!("cannot add the operation: {err}");
    }
    let _ = storage::close();

    let reply = post(&format!("/api/tx/{}/commit", tx.id), "");
    assert_eq!(reply.status, 503, "{}", reply.body);
    assert_eq!(reply.body, r#"{"error":"server shutting down"}"#);
    assert_eq!(reply.retry_after, "1");

    storage::load_db();
    assert!(api::read_entity_by_id(ENTITY, b"t1").is_none());
}

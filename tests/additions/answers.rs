use std::path::PathBuf;
use std::sync::Arc;

use elysiandb::api::{self, MigrationQuery, WriteFailure};
use elysiandb::ariane::Tx;
use elysiandb::boot;
use elysiandb::configuration::Config;
use elysiandb::gocompat::errors::{self, BoxError};
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::httpd::{Handler, Request, RequestCtx};
use elysiandb::journal;
use elysiandb::storage;

const ENTITY: &[u8] = b"shelves";
const OWNERS: &[u8] = b"owners";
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
    post_to(&boot::new_http_handler(boot::new_router()), path, body)
}

fn post_to(h: &Handler, path: &str, body: &str) -> Reply {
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
fn test_encoding_errors_follow_the_documented_form() {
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
fn test_a_migration_counts_only_the_documents_it_wrote() {
    let _setup = crate::hook::setup_with(open_config);
    let mut first = doc("o1", Value::String("first".to_string()));
    api::write_entity(OWNERS, &mut first);
    let path = manifest_path();
    if let Err(err) = storage::close() {
        panic!("cannot close the store: {err}");
    }
    set_next_seq(&path, LAST_SEQ - 1);
    storage::load_db();
    for id in ["g1", "g2", "g3"] {
        let mut plain = doc(id, Value::String("plain".to_string()));
        api::write_entity(ENTITY, &mut plain);
    }
    api::take_write_failure();

    let owner = Map::from([
        ("@entity".to_string(), Value::String("owners".to_string())),
        ("name".to_string(), Value::String("new".to_string())),
    ]);
    let query = MigrationQuery {
        entity: ENTITY.to_vec(),
        action: api::ACTION_SET.to_string(),
        properties: Some(Map::from([("owner".to_string(), Value::Object(owner))])),
    };
    let (updated, result) = api::execute_migrations_count(&[query]);
    assert_eq!((updated, result), (1, Err(api::MigrationError::Failed)));
    assert_eq!(api::take_write_failure(), Some(WriteFailure::EntityFull));

    let migrated = ["g1", "g2", "g3"]
        .iter()
        .filter(|id| {
            let Some(stored) = api::read_entity_by_id(ENTITY, id.as_bytes()) else {
                panic!("{id} is missing");
            };
            assert_eq!(
                stored.get("value"),
                Some(&Value::String("plain".to_string())),
                "{id}"
            );
            stored.contains_key("owner")
        })
        .count();
    assert_eq!(migrated, 1);
    assert_eq!(api::count_entities(OWNERS), 2);
}

#[test]
fn test_shutdown_answers_follow_the_documented_form() {
    let _setup = crate::hook::setup_with(open_config);
    let tx = elysiandb::transaction::begin_transaction(b"anonymous").expect("begin");
    let op = elysiandb::transaction::TxOperation {
        kind: "write".to_string(),
        entity: ENTITY.to_vec(),
        id: Vec::new(),
        data: doc("t1", Value::String("pending".to_string())),
        fields: api::ByteFields::new(),
    };
    if let Err(err) = elysiandb::transaction::add_operation(&tx.id, &tx.owner, op) {
        panic!("cannot add the operation: {err}");
    }
    let _ = storage::close();

    for (path, body) in [
        ("/api/shelves".to_string(), r#"{"id":"s1"}"#),
        (format!("/api/tx/{}/commit", tx.id), ""),
    ] {
        let reply = post(&path, body);
        assert_eq!(reply.status, 503, "{path}: {}", reply.body);
        assert_eq!(reply.body, r#"{"error":"server shutting down"}"#, "{path}");
        assert_eq!(reply.retry_after, "1", "{path}");
    }

    storage::load_db();
    assert!(api::read_entity_by_id(ENTITY, b"s1").is_none());
    assert!(api::read_entity_by_id(ENTITY, b"t1").is_none());
}

type Write = fn(&mut Tx<'_>) -> Result<(), BoxError>;

fn write_on_a_closed_log(write: Write) -> Reply {
    let next: Handler = Arc::new(move |_ctx: &mut RequestCtx| {
        let Some(e) = storage::engine() else {
            panic!("the storage engine is not open");
        };
        let err = e.update(|tx| {
            write(tx)?;
            e.abandon();
            Ok(())
        });
        match err {
            Ok(()) => panic!("the write went through a closed log"),
            Err(err) => assert!(api::note_write_failure(&err), "{err}"),
        }
    });

    post_to(
        &boot::refuse_writes_without_disk(next),
        "/api/shelves",
        "{}",
    )
}

fn value_of(id: &[u8]) -> Option<Value> {
    api::read_entity_by_id(ENTITY, id).and_then(|d| d.get("value").cloned())
}

#[derive(Debug, PartialEq, Eq)]
struct Seen {
    version: u64,
    len: usize,
    s1: Option<u64>,
    u1: Option<u64>,
    d1: Option<u64>,
}

fn seen() -> Seen {
    let Some(e) = storage::engine() else {
        panic!("the storage engine is not open");
    };
    let s = e.snapshot(ENTITY);
    Seen {
        version: s.version(),
        len: s.len(),
        s1: s.get(b"s1").map(|d| d.lsn()),
        u1: s.get(b"u1").map(|d| d.lsn()),
        d1: s.get(b"d1").map(|d| d.lsn()),
    }
}

fn assert_untouched_after_reload(case: &str) {
    assert!(api::read_entity_by_id(ENTITY, b"s1").is_none(), "{case}");
    assert_eq!(
        value_of(b"u1"),
        Some(Value::String("old".to_string())),
        "{case}"
    );
    assert!(api::read_entity_by_id(ENTITY, b"d1").is_some(), "{case}");
    assert_eq!(api::count_entities(ENTITY), 2, "{case}");
}

#[test]
fn test_a_write_refused_by_a_closed_log_answers_shutdown_and_stays_invisible() {
    let cases: [(&str, Write); 3] = [
        ("put", |tx| {
            tx.put(ENTITY, b"s1", &doc("s1", Value::String("new".to_string())))
        }),
        ("update", |tx| {
            tx.put(ENTITY, b"u1", &doc("u1", Value::String("new".to_string())))
        }),
        ("delete", |tx| {
            tx.delete(ENTITY, b"d1");
            Ok(())
        }),
    ];

    for (case, write) in cases {
        let _setup = crate::hook::setup_with(open_config);
        for id in ["u1", "d1"] {
            let mut seed = doc(id, Value::String("old".to_string()));
            api::write_entity(ENTITY, &mut seed);
        }
        assert_eq!(api::take_write_failure(), None, "{case}");
        if let Some(e) = storage::engine()
            && let Err(err) = e.flush_log()
        {
            panic!("the log could not be flushed: {err}");
        }
        let before = seen();
        assert!(before.s1.is_none() && before.u1.is_some() && before.d1.is_some());

        let reply = write_on_a_closed_log(write);
        assert_eq!(reply.status, 503, "{case}: {}", reply.body);
        assert_eq!(reply.body, r#"{"error":"server shutting down"}"#, "{case}");
        assert_eq!(reply.retry_after, "1", "{case}");
        assert_eq!(seen(), before, "{case}");

        storage::load_db();
        assert_untouched_after_reload(case);
    }
}

#[test]
fn test_a_closed_log_is_classified_as_a_shutdown_and_other_log_errors_are_not() {
    api::take_write_failure();

    let raw: BoxError = Box::new(journal::ERR_CLOSED);
    assert!(api::note_write_failure(&raw));
    assert_eq!(api::take_write_failure(), Some(WriteFailure::Closed));

    let wrapped = errors::wrap("commit: ", Box::new(journal::ERR_CLOSED));
    assert!(api::note_write_failure(&wrapped));
    assert_eq!(api::take_write_failure(), Some(WriteFailure::Closed));

    let corrupt: BoxError = Box::new(journal::ERR_CORRUPT);
    assert!(!api::note_write_failure(&corrupt));
    assert_eq!(api::take_write_failure(), None);
}

fn failing_write(err: fn() -> BoxError) -> Reply {
    let next: Handler = Arc::new(move |_ctx: &mut RequestCtx| {
        assert!(api::note_write_failure(&err()));
    });

    post_to(
        &boot::refuse_writes_without_disk(next),
        "/api/shelves",
        "{}",
    )
}

#[test]
fn test_a_write_too_large_answers_insufficient_storage() {
    let _setup = crate::hook::setup_with(open_config);
    api::take_write_failure();

    let raw: fn() -> BoxError = || Box::new(journal::Error::TooLarge(usize::MAX));
    let wrapped: fn() -> BoxError =
        || errors::wrap("commit: ", Box::new(journal::Error::TooLarge(usize::MAX)));

    for (case, err) in [("raw", raw), ("wrapped", wrapped)] {
        assert!(api::note_write_failure(&err()), "{case}");
        assert_eq!(
            api::take_write_failure(),
            Some(WriteFailure::TooLarge),
            "{case}"
        );

        let reply = failing_write(err);
        assert_eq!(reply.status, 507, "{case}: {}", reply.body);
        assert_eq!(reply.body, r#"{"error":"write too large"}"#, "{case}");
        assert_eq!(reply.retry_after, "", "{case}");
    }
}

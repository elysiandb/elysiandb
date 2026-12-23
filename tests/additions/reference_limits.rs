use std::collections::BTreeMap;
use std::io::{self, Cursor, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use elysiandb::api::{self, MigrationError, MigrationQuery, WriteFailure};
use elysiandb::ariane::{
    self, BATCH_REFERENCE_KEYS, Engine, INDEX_REFS, IndexSpec, MAX_REFERENCE_PATH, MAX_REFERENCES,
    Options, RefLimit, decode_map, document_refs, extract_keys, limited_document_refs,
    unique_document_refs,
};
use elysiandb::backup::{self, ArchiveError};
use elysiandb::boot;
use elysiandb::configuration::Config;
use elysiandb::globals;
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::httpd::{Request, RequestCtx};
use elysiandb::journal;
use elysiandb::legacy;
use elysiandb::log;
use elysiandb::memory;
use elysiandb::schema::SCHEMA_ENTITY;
use elysiandb::storage;

use crate::tempdir::TempDir;

const ENTITY: &[u8] = b"items";
const TOO_MANY: &str = r#"{"error":"too many references"}"#;
const TOO_LONG: &str = r#"{"error":"reference path too long"}"#;

fn reference(target: &str, id: &str) -> String {
    format!(r#"{{"@entity":"{target}","id":"{id}"}}"#)
}

fn references(count: usize) -> String {
    let items: Vec<String> = (0..count)
        .map(|i| reference("users", &format!("u{i}")))
        .collect();
    format!("[{}]", items.join(","))
}

fn body(id: &str, field: &str, value: &str) -> String {
    format!(r#"{{"id":"{id}","{field}":{value}}}"#)
}

fn many(id: &str, count: usize) -> String {
    body(id, "links", &references(count))
}

fn long(id: &str, path: usize) -> String {
    body(id, &"k".repeat(path), &reference("users", "u0"))
}

fn map(text: &str) -> Map {
    match decode_map(text.as_bytes()) {
        Ok(Some(m)) => m,
        Ok(None) => panic!("the document is empty"),
        Err(err) => panic!("the document is not valid JSON: {err}"),
    }
}

fn value(text: &str) -> Value {
    Value::Object(map(text))
}

fn limit_of(text: &str) -> Result<(), RefLimit> {
    limited_document_refs(Some(&value(text))).map(|_| ())
}

fn emitted_keys(doc: &Value) -> usize {
    extract_keys(&IndexSpec::new(INDEX_REFS, b"".as_slice()), Some(doc)).len()
}

#[test]
fn test_a_document_at_the_reference_limits_is_accepted() {
    let text = body(
        "d",
        &"k".repeat(MAX_REFERENCE_PATH),
        &references(MAX_REFERENCES),
    );
    let doc = value(&text);
    match limited_document_refs(Some(&doc)) {
        Ok(refs) => assert_eq!(refs, unique_document_refs(Some(&doc))),
        Err(limit) => panic!("the document was refused: {limit:?}"),
    }
    assert_eq!(emitted_keys(&doc), MAX_REFERENCES);
}

#[test]
fn test_a_reference_path_over_the_limit_is_refused() {
    assert_eq!(limit_of(&long("d", MAX_REFERENCE_PATH)), Ok(()));
    assert_eq!(
        limit_of(&long("d", MAX_REFERENCE_PATH + 1)),
        Err(RefLimit::PathTooLong)
    );

    let nested = |key: usize| {
        body(
            "d",
            "a",
            &format!(r#"{{"{}":{}}}"#, "k".repeat(key), reference("users", "u0")),
        )
    };
    assert_eq!(limit_of(&nested(MAX_REFERENCE_PATH - 2)), Ok(()));
    assert_eq!(
        limit_of(&nested(MAX_REFERENCE_PATH - 1)),
        Err(RefLimit::PathTooLong)
    );

    let without = body("d", &"k".repeat(4 * MAX_REFERENCE_PATH), "[1,2,3]");
    assert_eq!(limit_of(&without), Ok(()));
}

#[test]
fn test_more_references_than_the_limit_are_refused() {
    assert_eq!(limit_of(&many("d", MAX_REFERENCES)), Ok(()));
    assert_eq!(
        limit_of(&many("d", MAX_REFERENCES + 1)),
        Err(RefLimit::TooMany)
    );

    let mut items: Vec<String> = (0..MAX_REFERENCES)
        .map(|i| reference("users", &format!("u{i}")))
        .collect();
    items.extend((0..MAX_REFERENCES).map(|i| reference("users", &format!("u{i}"))));
    let doubled = body("d", "links", &format!("[{}]", items.join(",")));
    assert_eq!(limit_of(&doubled), Ok(()));
    assert_eq!(emitted_keys(&value(&doubled)), MAX_REFERENCES);

    let half = MAX_REFERENCES / 2;
    let split = format!(
        r#"{{"id":"d","a":{},"b":{}}}"#,
        references(half),
        references(MAX_REFERENCES - half + 1)
    );
    assert_eq!(emitted_keys(&value(&split)), MAX_REFERENCES + 1);
    assert_eq!(limit_of(&split), Err(RefLimit::TooMany));
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 33) % n) as usize
    }
}

const KEYS: [&str; 6] = ["a", "b", "a.b", "", "links", "été"];

fn random_field(rng: &mut Rng, depth: usize) -> String {
    match rng.below(if depth == 0 { 2 } else { 4 }) {
        0 => {
            let count = rng.below(2 * MAX_REFERENCES as u64 / 3);
            let pool = 1 + rng.below(2 * MAX_REFERENCES as u64) as u64;
            let items: Vec<String> = (0..count)
                .map(|_| {
                    let target = ["users", "teams"][rng.below(2)];
                    reference(target, &format!("u{}", rng.below(pool)))
                })
                .collect();
            format!("[{}]", items.join(","))
        }
        1 => reference("users", &format!("u{}", rng.below(4))),
        _ => {
            let mut fields = Vec::new();
            for _ in 0..1 + rng.below(3) {
                let key = if rng.below(4) == 0 {
                    "k".repeat(MAX_REFERENCE_PATH / 2 + rng.below(MAX_REFERENCE_PATH as u64))
                } else {
                    KEYS[rng.below(KEYS.len() as u64)].to_string()
                };
                fields.push(format!(r#""{key}":{}"#, random_field(rng, depth - 1)));
            }
            format!("{{{}}}", fields.join(","))
        }
    }
}

#[test]
fn test_reference_limits_count_the_keys_a_document_emits() {
    let mut rng = Rng(29);
    let mut refused = [0usize; 2];
    let mut accepted = 0usize;
    for round in 0..120 {
        let mut fields = vec![r#""id":"d""#.to_string()];
        for _ in 0..1 + rng.below(4) {
            let key = KEYS[rng.below(KEYS.len() as u64)];
            fields.push(format!(r#""{key}":{}"#, random_field(&mut rng, 3)));
        }
        let doc = value(&format!("{{{}}}", fields.join(",")));
        let longest = document_refs(Some(&doc))
            .iter()
            .map(|r| r.path.len())
            .max()
            .unwrap_or(0);
        let keys = emitted_keys(&doc);
        match limited_document_refs(Some(&doc)) {
            Ok(refs) => {
                assert!(longest <= MAX_REFERENCE_PATH, "round {round}");
                assert!(keys <= MAX_REFERENCES, "round {round}");
                assert_eq!(refs, unique_document_refs(Some(&doc)), "round {round}");
                accepted += 1;
            }
            Err(RefLimit::PathTooLong) => {
                assert!(longest > MAX_REFERENCE_PATH, "round {round}");
                refused[0] += 1;
            }
            Err(RefLimit::TooMany) => {
                assert!(keys > MAX_REFERENCES, "round {round}");
                refused[1] += 1;
            }
        }
        if longest <= MAX_REFERENCE_PATH && keys <= MAX_REFERENCES {
            assert!(
                limited_document_refs(Some(&doc)).is_ok(),
                "round {round} was refused within the limits"
            );
        }
    }
    assert!(
        accepted > 0 && refused[0] > 0 && refused[1] > 0,
        "the documents did not cover every case: {accepted} {refused:?}"
    );
}

fn engine_options(dir: &Path, limited: bool) -> Options {
    Options {
        folder: dir.to_path_buf(),
        durability: journal::Mode::Sync,
        unlimited_references: !limited,
        ..Options::default()
    }
}

fn open_engine(dir: &Path, limited: bool) -> Arc<Engine> {
    match ariane::open(engine_options(dir, limited)) {
        Ok(e) => e,
        Err(err) => panic!("cannot open the engine: {err}"),
    }
}

fn close_engine(e: Arc<Engine>) {
    if let Err(err) = e.close() {
        panic!("cannot close the engine: {err}");
    }
}

#[test]
fn test_engines_limit_references_unless_told_otherwise() {
    assert!(!Options::default().unlimited_references);
    let cfg = Config::default();
    for mode in [storage::MODE_SERVER, storage::MODE_TOOL] {
        assert!(!storage::options(&cfg, mode).unlimited_references);
    }
}

#[test]
fn test_a_limited_engine_refuses_a_document_over_the_reference_limits() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let open = TempDir::new();
    let limited = open_engine(dir.path(), true);
    let unlimited = open_engine(open.path(), false);

    for (id, text, refusal) in [
        (
            "many",
            many("many", MAX_REFERENCES + 1),
            ariane::ERR_TOO_MANY_REFERENCES,
        ),
        (
            "long",
            long("long", MAX_REFERENCE_PATH + 1),
            ariane::ERR_REFERENCE_PATH_TOO_LONG,
        ),
    ] {
        let doc = map(&text);
        match limited.update(|tx| tx.put(ENTITY, id.as_bytes(), &doc)) {
            Ok(()) => panic!("{id} was written"),
            Err(err) => assert!(ariane::is_error(err.as_ref(), refusal), "{id}: {err}"),
        }
        assert!(
            limited.snapshot(ENTITY).get(id.as_bytes()).is_none(),
            "{id}"
        );

        if let Err(err) = unlimited.update(|tx| tx.put(ENTITY, id.as_bytes(), &doc)) {
            panic!("{id} was refused without limits: {err}");
        }
        assert!(
            unlimited.snapshot(ENTITY).get(id.as_bytes()).is_some(),
            "{id}"
        );
    }

    let at = map(&many("at", MAX_REFERENCES));
    if let Err(err) = limited.update(|tx| tx.put(ENTITY, b"at", &at)) {
        panic!("a document at the limits was refused: {err}");
    }

    close_engine(limited);
    close_engine(unlimited);
}

fn write_all(
    e: &Engine,
    docs: &[(String, Map)],
) -> Result<(), elysiandb::gocompat::errors::BoxError> {
    e.update(|tx| {
        for (id, doc) in docs {
            tx.put(ENTITY, id.as_bytes(), doc)?;
        }
        Ok(())
    })
}

#[test]
fn test_a_limited_engine_accepts_a_transaction_larger_than_a_batch() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let e = open_engine(dir.path(), true);
    let count = BATCH_REFERENCE_KEYS / MAX_REFERENCES + 1;
    let docs: Vec<(String, Map)> = (0..count)
        .map(|i| {
            let id = format!("b{i}");
            let doc = map(&many(&id, MAX_REFERENCES));
            (id, doc)
        })
        .collect();

    if let Err(err) = write_all(&e, &docs) {
        panic!("the transaction was refused: {err}");
    }
    for (id, _) in &docs {
        assert!(e.snapshot(ENTITY).get(id.as_bytes()).is_some(), "{id}");
    }

    close_engine(e);
}

fn peak_during<T>(f: impl FnOnce() -> T) -> (T, i64) {
    let base = memory::allocated();
    let stop = AtomicBool::new(false);
    let peak = AtomicI64::new(base);
    let out = thread::scope(|s| {
        s.spawn(|| {
            while !stop.load(Ordering::Relaxed) {
                peak.fetch_max(memory::allocated(), Ordering::Relaxed);
            }
        });
        let out = f();
        stop.store(true, Ordering::Relaxed);
        out
    });
    (out, peak.load(Ordering::Relaxed) - base)
}

#[test]
fn test_batches_close_before_the_batch_reference_keys() {
    let fits = BATCH_REFERENCE_KEYS / MAX_REFERENCES;
    let full = |_| MAX_REFERENCES;
    assert_eq!(api::batch_end(0, 100, 1000, full), fits);
    assert_eq!(api::batch_end(fits, 100, 1000, full), 2 * fits);
    assert_eq!(api::batch_end(0, 100, 5, full), 5);
    assert_eq!(api::batch_end(0, 3, 1000, full), 3);
    assert_eq!(api::batch_end(0, 100, 1000, |_| 0), 100);
    assert_eq!(
        api::batch_end(7, 100, 1000, |_| BATCH_REFERENCE_KEYS + 1),
        8
    );
    assert_eq!(api::batch_end(4, 4, 1000, full), 4);

    let keys = [1, BATCH_REFERENCE_KEYS - 1, 1, BATCH_REFERENCE_KEYS];
    assert_eq!(api::batch_end(0, keys.len(), 1000, |i| keys[i]), 2);
    assert_eq!(api::batch_end(2, keys.len(), 1000, |i| keys[i]), 3);
    assert_eq!(api::batch_end(3, keys.len(), 1000, |i| keys[i]), 4);
}

fn targets_under(key_len: usize, count: usize) -> Vec<u8> {
    let items: Vec<String> = (0..count)
        .map(|i| reference(&format!("t{i}"), "1"))
        .collect();
    body("d", &"k".repeat(key_len), &format!("[{}]", items.join(","))).into_bytes()
}

fn refusal_peak(e: &Engine, raw: &[u8]) -> i64 {
    let doc = match decode_map(raw) {
        Ok(Some(m)) => m,
        _ => panic!("the document is not an object"),
    };
    let mut doc = Some(doc);
    let (res, peak) =
        peak_during(|| e.update(|tx| tx.put_bytes(ENTITY, b"d", Vec::new(), doc.take())));
    assert!(res.is_err(), "the document was written");
    peak
}

#[test]
fn test_a_document_stops_at_its_first_reference_over_the_limits() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let e = open_engine(dir.path(), true);
    let count = 8 * MAX_REFERENCES;

    let short = targets_under(1, count);
    let key_len = 4 * MAX_REFERENCE_PATH;
    let long = targets_under(key_len, count);
    let control = refusal_peak(&e, &short);
    let measured = refusal_peak(&e, &long);
    assert!(
        measured <= 2 * control + (1 << 20),
        "{measured} bytes against {control} bytes for a document with short paths"
    );
    assert!(
        (measured as usize) < count * key_len / 8,
        "{measured} bytes"
    );

    let started = Instant::now();
    let wide = targets_under(1, 64 * MAX_REFERENCES);
    refusal_peak(&e, &wide);
    assert!(started.elapsed() < Duration::from_secs(10));

    close_engine(e);
}

fn free_port() -> u16 {
    match std::net::TcpListener::bind("127.0.0.1:0").and_then(|ln| ln.local_addr()) {
        Ok(addr) => addr.port(),
        Err(err) => panic!("no free port: {err}"),
    }
}

fn get(port: u16, path: &str) -> Option<String> {
    let mut conn = std::net::TcpStream::connect(("127.0.0.1", port)).ok()?;
    let _ = conn.set_read_timeout(Some(Duration::from_secs(5)));
    let request = format!("GET {path} HTTP/1.1\r\nHost: h\r\nConnection: close\r\n\r\n");
    conn.write_all(request.as_bytes()).ok()?;
    let mut reply = Vec::new();
    let _ = conn.read_to_end(&mut reply);
    Some(String::from_utf8_lossy(&reply).into_owned())
}

#[test]
fn test_replays_documents_over_the_reference_limits() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let folder = dir.path().join("data");
    let mut cfg = Config::default();
    cfg.store.folder = folder.to_string_lossy().into_owned();
    cfg.store.shards = 2;

    let docs = [
        ("many", map(&many("many", MAX_REFERENCES + 1))),
        ("long", map(&long("long", MAX_REFERENCE_PATH + 1))),
    ];
    let mut opts = storage::options(&cfg, storage::MODE_TOOL);
    opts.unlimited_references = true;
    let e = match ariane::open(opts) {
        Ok(e) => e,
        Err(err) => panic!("cannot open the engine: {err}"),
    };
    let written = e.update(|tx| {
        tx.ensure_type(ENTITY);
        for (id, doc) in &docs {
            tx.put(ENTITY, id.as_bytes(), doc)?;
        }
        Ok(())
    });
    if let Err(err) = written {
        panic!("the documents were refused without limits: {err}");
    }
    if let Err(err) = e.flush_log() {
        panic!("the log could not be flushed: {err}");
    }
    e.abandon();
    drop(e);

    let e = match ariane::open(storage::options(&cfg, storage::MODE_TOOL)) {
        Ok(e) => e,
        Err(err) => panic!("the documents were not replayed: {err}"),
    };
    assert!(e.replayed_records() >= 1);
    for (id, _) in &docs {
        assert!(e.snapshot(ENTITY).get(id.as_bytes()).is_some(), "{id}");
    }
    e.abandon();
    drop(e);

    let port = free_port();
    let config = dir.path().join("elysian.yaml");
    let text = format!(
        "store:
  folder: {}
  shards: 2
server:
  http: {{ enabled: true, host: 127.0.0.1, port: {port} }}
  tcp: {{ enabled: false, host: 127.0.0.1, port: 1 }}
security:
  authentication: {{ enabled: false }}
log: {{ level: info, format: text }}
",
        folder.display()
    );
    if let Err(err) = std::fs::write(&config, text) {
        panic!("cannot write the configuration: {err}");
    }
    let mut child = match std::process::Command::new(env!("CARGO_BIN_EXE_elysiandb"))
        .arg("--config")
        .arg(&config)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(err) => panic!("cannot start the server: {err}"),
    };

    let deadline = Instant::now() + Duration::from_secs(30);
    let mut replies = Vec::new();
    while Instant::now() < deadline {
        if let Ok(Some(status)) = child.try_wait() {
            panic!("the server stopped: {status}");
        }
        replies = docs
            .iter()
            .filter_map(|(id, _)| {
                get(port, &format!("/api/items/{id}")).filter(|r| r.starts_with("HTTP/1.1 200"))
            })
            .collect();
        if replies.len() == docs.len() {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    let stopped = child.try_wait();
    let _ = child.kill();
    let _ = child.wait();
    assert!(
        matches!(stopped, Ok(None)),
        "the server stopped: {stopped:?}"
    );
    assert_eq!(replies.len(), docs.len(), "the documents were not served");
    for (reply, (id, _)) in replies.iter().zip(docs.iter()) {
        assert!(reply.contains(&format!(r#""id":"{id}""#)), "{reply}");
    }
}

fn open_config(cfg: &mut Config) {
    cfg.api.hooks.enabled = false;
    cfg.api.schema.enabled = false;
    cfg.security.authentication.enabled = false;
}

struct Reply {
    status: u16,
    body: String,
}

fn send(method: &str, path: &str, body: &str) -> Reply {
    send_bytes(method, path, "application/json", body.as_bytes())
}

fn send_bytes(method: &str, path: &str, content_type: &str, body: &[u8]) -> Reply {
    let h = boot::new_http_handler(boot::new_router());
    let mut req = Request::new();
    req.header.set_method(method);
    req.set_request_uri(path);
    req.header.set_content_type(content_type);
    req.set_body(body);
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    h(&mut ctx);

    Reply {
        status: ctx.response.status_code(),
        body: String::from_utf8_lossy(ctx.response.body()).into_owned(),
    }
}

fn stored(entity: &[u8], id: &str) -> Option<Map> {
    api::read_entity_by_id(entity, id.as_bytes())
}

fn write_plain(id: &str) {
    let mut d = map(&body(id, "name", r#""plain""#));
    assert!(api::write_entity(ENTITY, &mut d).is_empty());
    assert_eq!(api::take_write_failure(), None);
}

#[test]
fn test_refuses_a_document_over_the_reference_limits() {
    let _setup = crate::hook::setup_with(open_config);

    let reply = send("POST", "/api/items", &many("m1", MAX_REFERENCES + 1));
    assert_eq!(reply.status, 400, "{}", reply.body);
    assert_eq!(reply.body, TOO_MANY);
    assert!(stored(ENTITY, "m1").is_none());

    let reply = send("POST", "/api/items", &long("l1", MAX_REFERENCE_PATH + 1));
    assert_eq!(reply.status, 400, "{}", reply.body);
    assert_eq!(reply.body, TOO_LONG);
    assert!(stored(ENTITY, "l1").is_none());

    let list = format!(
        "[{},{}]",
        many("m2", MAX_REFERENCES),
        many("m3", MAX_REFERENCES + 1)
    );
    let reply = send("POST", "/api/items", &list);
    assert_eq!(reply.status, 400, "{}", reply.body);
    assert_eq!(reply.body, TOO_MANY);
    assert!(stored(ENTITY, "m2").is_none());
    assert!(stored(ENTITY, "m3").is_none());

    let reply = send("POST", "/api/items", &many("m4", MAX_REFERENCES));
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert!(stored(ENTITY, "m4").is_some());
}

#[test]
fn test_refuses_an_update_over_the_reference_limits() {
    let _setup = crate::hook::setup_with(open_config);
    write_plain("p1");
    write_plain("p2");

    let reply = send("PUT", "/api/items/p1", &many("p1", MAX_REFERENCES + 1));
    assert_eq!(reply.status, 400, "{}", reply.body);
    assert_eq!(reply.body, TOO_MANY);

    let list = format!(
        "[{},{}]",
        body("p1", "name", r#""changed""#),
        long("p2", MAX_REFERENCE_PATH + 1)
    );
    let reply = send("PUT", "/api/items", &list);
    assert_eq!(reply.status, 400, "{}", reply.body);
    assert_eq!(reply.body, TOO_LONG);

    for id in ["p1", "p2"] {
        let Some(doc) = stored(ENTITY, id) else {
            panic!("{id} is missing");
        };
        assert_eq!(doc, map(&body(id, "name", r#""plain""#)), "{id}");
    }
}

#[test]
fn test_refuses_a_nested_entity_over_the_reference_limits() {
    let _setup = crate::hook::setup_with(open_config);

    let owner = format!(
        r#"{{"@entity":"owners","id":"o1","friends":{}}}"#,
        references(MAX_REFERENCES + 1)
    );
    let reply = send("POST", "/api/items", &body("n1", "owner", &owner));
    assert_eq!(reply.status, 400, "{}", reply.body);
    assert_eq!(reply.body, TOO_MANY);
    assert!(stored(ENTITY, "n1").is_none());
    assert!(stored(b"owners", "o1").is_none());
}

#[test]
fn test_refuses_a_transaction_holding_a_document_over_the_reference_limits() {
    let _setup = crate::hook::setup_with(open_config);
    write_plain("t0");

    let tx = elysiandb::transaction::begin_transaction(b"anonymous").expect("begin");
    let reply = send(
        "POST",
        &format!("/api/tx/{}/entity/items", tx.id),
        &body("t1", "name", r#""kept""#),
    );
    assert_eq!(reply.status, 200, "{}", reply.body);
    let reply = send(
        "PUT",
        &format!("/api/tx/{}/entity/items/t0", tx.id),
        &body("t0", "links", &references(MAX_REFERENCES + 1)),
    );
    assert_eq!(reply.status, 200, "{}", reply.body);

    let reply = send("POST", &format!("/api/tx/{}/commit", tx.id), "");
    assert_eq!(reply.status, 400, "{}", reply.body);
    assert_eq!(reply.body, TOO_MANY);
    assert!(stored(ENTITY, "t1").is_none());
    let Some(doc) = stored(ENTITY, "t0") else {
        panic!("t0 is missing");
    };
    assert_eq!(doc, map(&body("t0", "name", r#""plain""#)));
}

#[test]
fn test_import_refuses_documents_over_the_reference_limits_and_imports_nothing() {
    let _setup = crate::hook::setup_with(open_config);
    write_plain("i0");

    let dump = format!(
        r#"{{"items":[{},{}],"others":[{}]}}"#,
        many("i1", MAX_REFERENCES),
        many("i2", MAX_REFERENCES + 1),
        long("o1", MAX_REFERENCE_PATH + 1)
    );
    let reply = send("POST", "/api/import", &dump);
    assert_eq!(reply.status, 400, "{}", reply.body);
    assert!(
        reply
            .body
            .contains("invalid documents, nothing was imported"),
        "{}",
        reply.body
    );
    assert!(
        reply.body.contains(r#""index":1,"id":"i2""#),
        "{}",
        reply.body
    );
    assert!(reply.body.contains("too many references"), "{}", reply.body);
    assert!(
        reply.body.contains("reference path too long"),
        "{}",
        reply.body
    );
    assert!(stored(ENTITY, "i0").is_some());
    assert!(stored(ENTITY, "i1").is_none());
    assert!(stored(b"others", "o1").is_none());
}

#[test]
fn test_accepts_a_list_of_documents_larger_than_a_batch() {
    let _setup = crate::hook::setup_with(open_config);
    let count = BATCH_REFERENCE_KEYS / MAX_REFERENCES + 1;
    assert!(count * MAX_REFERENCES > BATCH_REFERENCE_KEYS);
    let docs: Vec<String> = (0..count)
        .map(|i| many(&format!("q{i}"), MAX_REFERENCES))
        .collect();
    let list = format!("[{}]", docs.join(","));

    let reply = send("POST", "/api/items", &list);
    assert_eq!(reply.status, 200, "{}", reply.body);
    for i in 0..count {
        assert!(stored(ENTITY, &format!("q{i}")).is_some(), "q{i}");
    }

    let reply = send("POST", "/api/import", &format!(r#"{{"items":{list}}}"#));
    assert_eq!(reply.status, 200, "{}", reply.body);
    for i in 0..count {
        assert!(stored(ENTITY, &format!("q{i}")).is_some(), "q{i}");
    }
}

fn refused_on_write(entity: &[u8], text: &str) -> bool {
    api::take_write_failure();
    let mut doc = map(text);
    assert!(api::write_entity(entity, &mut doc).is_empty());
    matches!(
        api::take_write_failure(),
        Some(WriteFailure::ReferencePathTooLong | WriteFailure::TooManyReferences)
    )
}

#[test]
fn test_import_checks_and_writes_agree_on_the_reference_limits() {
    let _setup = crate::hook::setup_with(open_config);

    let half = MAX_REFERENCES / 2;
    let anonymous = |count: usize| {
        let items: Vec<String> = (0..count)
            .map(|_| r#"{"@entity":"users"}"#.to_string())
            .collect();
        format!("[{}]", items.join(","))
    };
    let aliased = |count: usize| {
        let items: Vec<String> = (0..count)
            .map(|i| format!(r#"{{"@entity":"users","@id":"a{}"}}"#, i % 3))
            .collect();
        format!("[{}]", items.join(","))
    };
    let sub = |id: &str, friends: &str| {
        format!(r#"{{"@entity":"owners","id":"{id}","friends":{friends}}}"#)
    };
    let cases = vec![
        many("c1", MAX_REFERENCES),
        many("c2", MAX_REFERENCES + 1),
        long("c3", MAX_REFERENCE_PATH),
        long("c4", MAX_REFERENCE_PATH + 1),
        body("c5", "links", &anonymous(MAX_REFERENCES)),
        body("c6", "links", &anonymous(MAX_REFERENCES + 1)),
        body("c7", "links", &aliased(MAX_REFERENCES + 1)),
        body("c8", "owner", &sub("s8", &references(MAX_REFERENCES))),
        body("c9", "owner", &sub("s9", &references(MAX_REFERENCES + 1))),
        body(
            "c10",
            "owner",
            &sub(
                "s10",
                &format!(
                    r#"{{"{}":{}}}"#,
                    "k".repeat(MAX_REFERENCE_PATH - "friends".len()),
                    reference("users", "u0")
                ),
            ),
        ),
        format!(
            r#"{{"id":"c11","a":{},"b":{}}}"#,
            references(half),
            references(MAX_REFERENCES - half + 1)
        ),
        format!(
            r#"{{"id":"c12","a.b":{},"a":{{"b":{}}}}}"#,
            references(half),
            references(half)
        ),
        format!(
            r#"{{"id":"c13","a":{{"{}":{}}}}}"#,
            "k".repeat(MAX_REFERENCE_PATH - 1),
            reference("users", "u0")
        ),
    ];

    let mut refused = 0;
    for text in &cases {
        let checked = api::reference_limit(ENTITY, &map(text)).is_some();
        assert_eq!(checked, refused_on_write(ENTITY, text), "{text:.80}");
        if checked {
            refused += 1;
        }
    }
    assert!(refused > 0 && refused < cases.len());
}

#[test]
fn test_migration_stops_before_a_document_over_the_reference_limits() {
    let _setup = crate::hook::setup_with(open_config);
    for id in ["g1", "g2", "g3"] {
        write_plain(id);
    }

    let query = |links: String| MigrationQuery {
        entity: ENTITY.to_vec(),
        action: api::ACTION_SET.to_string(),
        properties: Some(map(&format!(r#"{{"links":{links}}}"#))),
    };

    let (updated, result) = api::execute_migrations_count(&[query(references(MAX_REFERENCES + 1))]);
    assert_eq!(updated, 0);
    assert_eq!(
        result,
        Err(MigrationError::References(ariane::ERR_TOO_MANY_REFERENCES))
    );
    assert_eq!(api::take_write_failure(), None);
    for id in ["g1", "g2", "g3"] {
        assert_eq!(
            stored(ENTITY, id),
            Some(map(&body(id, "name", r#""plain""#))),
            "{id}"
        );
    }

    let (updated, result) = api::execute_migrations_count(&[query(references(2))]);
    assert_eq!((updated, result), (3, Ok(())));
}

fn write_unlimited(entity: &[u8], id: &str, doc: &Map) {
    let Some(cfg) = globals::config() else {
        panic!("no configuration");
    };
    if let Err(err) = storage::close() {
        panic!("cannot close the store: {err}");
    }
    let mut opts = storage::options(&cfg, storage::MODE_TOOL);
    opts.unlimited_references = true;
    let e = match ariane::open(opts) {
        Ok(e) => e,
        Err(err) => panic!("cannot open the engine: {err}"),
    };
    if let Err(err) = e.update(|tx| {
        tx.ensure_type(entity);
        tx.put(entity, id.as_bytes(), doc)
    }) {
        panic!("the document was refused without limits: {err}");
    }
    close_engine(e);
    storage::load_db();
}

fn archive_over_the_limits() -> Vec<u8> {
    write_plain("r0");
    write_unlimited(ENTITY, "r1", &map(&many("r1", MAX_REFERENCES + 1)));
    assert!(stored(ENTITY, "r1").is_some());

    let mut buf = Vec::new();
    if let Err(err) = backup::create(&mut buf, elysiandb::gocompat::time::Time::now()) {
        panic!("cannot create the archive: {err}");
    }
    buf
}

#[test]
fn test_backup_verification_accepts_documents_over_the_reference_limits() {
    let _setup = crate::hook::setup_with(open_config);
    let data = archive_over_the_limits();
    if let Err(err) = backup::verify(Cursor::new(data)) {
        panic!("the archive was refused: {err}");
    }
}

#[test]
fn test_restore_refuses_an_archive_over_the_reference_limits_and_keeps_the_data() {
    let _setup = crate::hook::setup_with(open_config);
    let data = archive_over_the_limits();
    write_plain("r2");

    let err = match backup::verify_restore(Cursor::new(data.clone())) {
        Ok(_) => panic!("the archive was accepted"),
        Err(err) => err,
    };
    assert!(err.to_string().contains("too many references"), "{err}");

    let reply = send_bytes("POST", "/api/restore", "application/gzip", &data);
    assert_eq!(reply.status, 400, "{}", reply.body);
    assert!(reply.body.contains("too many references"), "{}", reply.body);
    assert!(
        reply.body.contains("in the original database"),
        "{}",
        reply.body
    );
    assert!(
        reply.body.contains(r#"document \"r1\" of \"items\""#),
        "{}",
        reply.body
    );
    for hidden in ["users", "u0", "@entity"] {
        assert!(!reply.body.contains(hidden), "{hidden}: {}", reply.body);
    }

    let err = match backup::restore(Cursor::new(data)) {
        Ok(_) => panic!("the restore was accepted"),
        Err(err) => err,
    };
    assert!(err.downcast_ref::<ArchiveError>().is_some(), "{err}");
    assert!(!backup::restore_was_interrupted());
    for id in ["r0", "r1", "r2"] {
        assert!(stored(ENTITY, id).is_some(), "{id}");
    }
}

#[test]
fn test_restore_refuses_a_schema_over_the_reference_limits_and_keeps_the_data() {
    let _setup = crate::hook::setup_with(open_config);
    write_plain("s0");
    let schema = format!(
        r#"{{"id":"items","fields":{{}},"note":{{"{}":{}}}}}"#,
        "k".repeat(MAX_REFERENCE_PATH + 1),
        reference("users", "u0")
    );
    write_unlimited(SCHEMA_ENTITY.as_bytes(), "items", &map(&schema));
    let mut data = Vec::new();
    if let Err(err) = backup::create(&mut data, elysiandb::gocompat::time::Time::now()) {
        panic!("cannot create the archive: {err}");
    }
    if let Err(err) = backup::verify(Cursor::new(data.clone())) {
        panic!("the archive was refused: {err}");
    }
    write_plain("s1");

    let err = match backup::verify_restore(Cursor::new(data.clone())) {
        Ok(_) => panic!("the archive was accepted"),
        Err(err) => err,
    };
    assert!(err.to_string().contains("reference path too long"), "{err}");
    let err = match backup::restore(Cursor::new(data)) {
        Ok(_) => panic!("the restore was accepted"),
        Err(err) => err,
    };
    assert!(err.downcast_ref::<ArchiveError>().is_some(), "{err}");
    assert!(!backup::restore_was_interrupted());
    for id in ["s0", "s1"] {
        assert!(stored(ENTITY, id).is_some(), "{id}");
    }
}

#[test]
fn test_migration_checks_every_document_before_writing() {
    let _setup = crate::hook::setup_with(open_config);
    write_plain("g1");
    write_plain("g2");
    let mut full = map(&many("g3", MAX_REFERENCES));
    full.insert("name".to_string(), Value::String("plain".to_string()));
    write_unlimited(ENTITY, "g3", &full);

    let query = MigrationQuery {
        entity: ENTITY.to_vec(),
        action: api::ACTION_SET.to_string(),
        properties: Some(map(&format!(
            r#"{{"extra":[{}]}}"#,
            reference("users", "x")
        ))),
    };
    let (updated, result) = api::execute_migrations_count(std::slice::from_ref(&query));
    assert_eq!(updated, 0);
    assert_eq!(
        result,
        Err(MigrationError::References(ariane::ERR_TOO_MANY_REFERENCES))
    );
    for id in ["g1", "g2"] {
        assert_eq!(
            stored(ENTITY, id),
            Some(map(&body(id, "name", r#""plain""#))),
            "{id}"
        );
    }
    assert_eq!(stored(ENTITY, "g3"), Some(full));
}

#[test]
fn test_writes_imports_and_restores_accept_documents_larger_than_a_batch() {
    let _setup = crate::hook::setup_with(open_config);
    let count = BATCH_REFERENCE_KEYS / MAX_REFERENCES + 1;
    assert!(count * MAX_REFERENCES + count > BATCH_REFERENCE_KEYS);
    let owners: Vec<String> = (0..count)
        .map(|i| {
            format!(
                r#"{{"@entity":"owners","id":"o{i}","friends":{}}}"#,
                references(MAX_REFERENCES)
            )
        })
        .collect();
    let parent = body("w1", "owners", &format!("[{}]", owners.join(",")));

    let reply = send("POST", "/api/items", &parent);
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert!(stored(ENTITY, "w1").is_some());

    let reply = send("POST", "/api/import", &format!(r#"{{"items":[{parent}]}}"#));
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert!(stored(ENTITY, "w1").is_some());
    for i in 0..count {
        assert!(stored(b"owners", &format!("o{i}")).is_some(), "o{i}");
    }

    let mut data = Vec::new();
    if let Err(err) = backup::create(&mut data, elysiandb::gocompat::time::Time::now()) {
        panic!("cannot create the archive: {err}");
    }
    write_plain("after");

    let reply = send_bytes("POST", "/api/restore", "application/gzip", &data);
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert!(!backup::restore_was_interrupted());
    assert!(stored(ENTITY, "after").is_none());
    assert!(stored(ENTITY, "w1").is_some());
    for i in 0..count {
        assert!(stored(b"owners", &format!("o{i}")).is_some(), "o{i}");
    }
}

#[test]
fn test_a_reference_path_counts_each_nul_byte_twice() {
    let nuls = |count: usize| body("d", &"\\u0000".repeat(count), &reference("users", "u0"));
    assert_eq!(limit_of(&nuls(MAX_REFERENCE_PATH / 2)), Ok(()));
    assert_eq!(
        limit_of(&nuls(MAX_REFERENCE_PATH / 2 + 1)),
        Err(RefLimit::PathTooLong)
    );
}

#[test]
fn test_restored_documents_larger_than_a_batch_are_written() {
    let _setup = crate::hook::setup_with(open_config);
    let count = BATCH_REFERENCE_KEYS / MAX_REFERENCES + 1;
    let mut docs: Vec<Map> = (0..count)
        .map(|i| map(&many(&format!("p{i}"), MAX_REFERENCES)))
        .collect();
    docs.reverse();

    let (written, result) = api::restore_entities(b"plans", &mut || Ok(docs.pop()));
    if let Err(err) = result {
        panic!("the documents were refused: {err}");
    }
    assert_eq!(written, count);
    for i in 0..count {
        assert!(stored(b"plans", &format!("p{i}")).is_some(), "p{i}");
    }
}

#[test]
fn test_a_failed_restore_counts_only_the_written_documents() {
    let _setup = crate::hook::setup_with(open_config);
    let written = BATCH_REFERENCE_KEYS / MAX_REFERENCES;
    let mut docs: Vec<Map> = (0..written)
        .map(|i| map(&many(&format!("p{i}"), MAX_REFERENCES)))
        .collect();
    docs.push(map(&many("over", MAX_REFERENCES + 1)));
    docs.reverse();

    let (count, result) = api::restore_entities(b"plans", &mut || Ok(docs.pop()));
    assert!(result.is_err(), "the document over the limits was restored");
    assert_eq!(count, written);
    for i in 0..written {
        assert!(stored(b"plans", &format!("p{i}")).is_some(), "p{i}");
    }
    assert!(stored(b"plans", "over").is_none());
}

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self.0.lock() {
            Ok(mut v) => v.extend_from_slice(buf),
            Err(p) => p.into_inner().extend_from_slice(buf),
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Captured {
    fn text(&self) -> String {
        match self.0.lock() {
            Ok(v) => String::from_utf8_lossy(&v).into_owned(),
            Err(p) => String::from_utf8_lossy(&p.into_inner()).into_owned(),
        }
    }
}

struct RestoreLog;

impl Drop for RestoreLog {
    fn drop(&mut self) {
        log::set_output(None, false);
        let _ = log::configure(&log::Options::default());
    }
}

fn capture_log() -> (Captured, RestoreLog) {
    let captured = Captured::default();
    let _ = log::configure(&log::Options::default());
    log::set_output(Some(Box::new(captured.clone())), false);
    (captured, RestoreLog)
}

fn owner_link(id: &str, field: &str, value: &str) -> String {
    format!(r#"{{"@entity":"owners","id":"{id}","{field}":{value}}}"#)
}

fn write_owner(id: &str, friends: usize) -> Map {
    let mut owner = map(&body(id, "friends", &references(friends)));
    assert!(api::write_entity(b"owners", &mut owner).is_empty());
    assert_eq!(api::take_write_failure(), None);
    owner
}

#[test]
fn test_import_checks_nested_entities_merged_with_stored_documents() {
    let _setup = crate::hook::setup_with(open_config);
    write_plain("i0");
    let owner = write_owner("o1", MAX_REFERENCES);

    let item = body(
        "i1",
        "owner",
        &owner_link("o1", "extra", &format!("[{}]", reference("users", "x"))),
    );
    assert!(api::reference_limit(ENTITY, &map(&item)).is_none());

    let reply = send("POST", "/api/import", &format!(r#"{{"items":[{item}]}}"#));
    assert_eq!(reply.status, 400, "{}", reply.body);
    assert!(
        reply
            .body
            .contains("invalid documents, nothing was imported"),
        "{}",
        reply.body
    );
    assert!(
        reply.body.contains(r#""index":0,"id":"i1""#),
        "{}",
        reply.body
    );
    assert!(reply.body.contains("too many references"), "{}", reply.body);
    assert!(stored(ENTITY, "i0").is_some());
    assert!(stored(ENTITY, "i1").is_none());
    let mut kept = owner;
    kept.insert("id".to_string(), Value::String("o1".to_string()));
    assert_eq!(stored(b"owners", "o1"), Some(kept));
}

#[test]
fn test_import_checks_nested_entities_merged_within_the_import() {
    let _setup = crate::hook::setup_with(open_config);
    let half = MAX_REFERENCES / 2;
    let first = body("i1", "owner", &owner_link("o1", "a", &references(half + 1)));
    let second = body(
        "i2",
        "owner",
        &owner_link("o1", "b", &references(MAX_REFERENCES - half)),
    );
    for text in [&first, &second] {
        assert!(api::reference_limit(ENTITY, &map(text)).is_none());
    }

    let dump: BTreeMap<Vec<u8>, Vec<Map>> =
        BTreeMap::from([(ENTITY.to_vec(), vec![map(&first), map(&second)])]);
    let rejected = api::import_reference_rejections(&dump);
    assert_eq!(rejected.len(), 1, "{rejected:?}");
    assert_eq!(rejected[0].index, 1);
    assert_eq!(rejected[0].id, "i2");
}

#[test]
fn test_import_checks_nested_entities_of_an_entity_it_replaces() {
    let _setup = crate::hook::setup_with(open_config);
    write_owner("o1", MAX_REFERENCES);
    let item = |id: &str| {
        map(&body(
            id,
            "owner",
            &owner_link("o1", "extra", &format!("[{}]", reference("users", "x"))),
        ))
    };
    let fresh = map(&body("o1", "name", r#""fresh""#));

    let before: BTreeMap<Vec<u8>, Vec<Map>> = BTreeMap::from([
        (b"aaa".to_vec(), vec![item("a1")]),
        (b"owners".to_vec(), vec![fresh.clone()]),
    ]);
    assert!(api::import_reference_rejections(&before).is_empty());

    let after: BTreeMap<Vec<u8>, Vec<Map>> = BTreeMap::from([
        (b"owners".to_vec(), vec![fresh]),
        (b"zzz".to_vec(), vec![item("z1")]),
    ]);
    assert!(api::import_reference_rejections(&after).is_empty());
}

fn import_refused(dump: &mut BTreeMap<Vec<u8>, Vec<Map>>) -> bool {
    api::take_write_failure();
    let listed = api::ListedIds::of(dump);
    let (rejected, _, _) = api::try_import_listed(dump, &listed).expect("the dump is readable");
    let refused = matches!(
        api::take_write_failure(),
        Some(WriteFailure::ReferencePathTooLong | WriteFailure::TooManyReferences)
    );
    assert_eq!(!rejected.is_empty(), refused, "{rejected:?}");
    for rejection in &rejected {
        let messages: Vec<&str> = rejection
            .errors
            .iter()
            .map(|e| e.message.as_str())
            .collect();
        assert!(
            messages == ["reference path too long"] || messages == ["too many references"],
            "{rejected:?}"
        );
    }
    refused
}

#[test]
fn test_import_checks_and_imports_refuse_the_same_nested_document() {
    let _setup = crate::hook::setup_with(|cfg| {
        open_config(cfg);
        cfg.api.schema.enabled = true;
    });
    api::update_entity_schema(b"owners", &map(r#"{"name":"string"}"#));
    let item = map(&body("i1", "x", &owner_link("o1", "name", "5")));
    let mut dump: BTreeMap<Vec<u8>, Vec<Map>> = BTreeMap::from([(ENTITY.to_vec(), vec![item])]);

    let checked = api::import_reference_rejections(&dump);
    assert_eq!(checked.len(), 1, "{checked:?}");
    assert!(
        checked[0].errors.iter().any(|e| e.field == "x.name"),
        "{checked:?}"
    );

    api::take_write_failure();
    let listed = api::ListedIds::of(&dump);
    let (rejected, _, _) =
        api::try_import_listed(&mut dump, &listed).expect("the dump is readable");
    assert_eq!(rejected.len(), 1, "{rejected:?}");
    assert!(
        rejected[0].errors.iter().any(|e| e.field == "name"
            && e.message
                .starts_with(r#"nested document of entity "owners": "#)),
        "{rejected:?}"
    );
    assert_eq!(api::take_write_failure(), None);
    assert!(stored(ENTITY, "i1").is_none());
    assert!(stored(b"owners", "o1").is_none());
}

#[test]
fn test_import_checks_and_imports_agree_with_stored_documents() {
    let extra = || format!("[{}]", reference("users", "x"));
    let half = MAX_REFERENCES / 2;
    type Case = (&'static str, usize, Vec<(Vec<u8>, Vec<String>)>, bool);
    let cases: Vec<Case> = vec![
        (
            "merged with a stored document over the limits",
            MAX_REFERENCES,
            vec![(
                ENTITY.to_vec(),
                vec![body("i1", "owner", &owner_link("o1", "extra", &extra()))],
            )],
            true,
        ),
        (
            "merged with a stored document at the limits",
            MAX_REFERENCES - 1,
            vec![(
                ENTITY.to_vec(),
                vec![body("i1", "owner", &owner_link("o1", "extra", &extra()))],
            )],
            false,
        ),
        (
            "merged twice within the import",
            0,
            vec![(
                ENTITY.to_vec(),
                vec![
                    body("i1", "owner", &owner_link("o1", "a", &references(half + 1))),
                    body(
                        "i2",
                        "owner",
                        &owner_link("o1", "b", &references(MAX_REFERENCES - half)),
                    ),
                ],
            )],
            true,
        ),
        (
            "a listed document wins over its copy in an earlier entity",
            MAX_REFERENCES,
            vec![
                (
                    b"aaa".to_vec(),
                    vec![body("a1", "owner", &owner_link("o1", "extra", &extra()))],
                ),
                (b"owners".to_vec(), vec![body("o1", "name", r#""fresh""#)]),
            ],
            false,
        ),
        (
            "a listed document wins over its copy in a later entity",
            MAX_REFERENCES,
            vec![
                (b"owners".to_vec(), vec![body("o1", "name", r#""fresh""#)]),
                (
                    b"zzz".to_vec(),
                    vec![body("z1", "owner", &owner_link("o1", "extra", &extra()))],
                ),
            ],
            false,
        ),
        (
            "a listed document wins over its copy in the same entity",
            0,
            vec![(
                b"owners".to_vec(),
                vec![
                    body("o1", "friends", &references(MAX_REFERENCES)),
                    body("o2", "peer", &owner_link("o1", "extra", &extra())),
                ],
            )],
            false,
        ),
        (
            "a stored document of an entity the import empties",
            MAX_REFERENCES,
            vec![(
                b"owners".to_vec(),
                vec![body("o2", "peer", &owner_link("o1", "extra", &extra()))],
            )],
            false,
        ),
        (
            "documents written into an entity before it is replaced",
            0,
            vec![
                (
                    b"aaa".to_vec(),
                    vec![body(
                        "a1",
                        "owner",
                        &owner_link("o1", "friends", &references(MAX_REFERENCES)),
                    )],
                ),
                (
                    b"owners".to_vec(),
                    vec![body("o2", "peer", &owner_link("o1", "extra", &extra()))],
                ),
            ],
            false,
        ),
        (
            "two nested entities of one document",
            0,
            vec![(
                ENTITY.to_vec(),
                vec![format!(
                    r#"{{"id":"i1","x":{},"y":{}}}"#,
                    owner_link("o1", "a", &references(half + 1)),
                    owner_link("o1", "b", &references(MAX_REFERENCES - half))
                )],
            )],
            true,
        ),
        (
            "a nested entity without an id",
            0,
            vec![(
                ENTITY.to_vec(),
                vec![body(
                    "i1",
                    "owner",
                    &format!(
                        r#"{{"@entity":"owners","friends":{}}}"#,
                        references(MAX_REFERENCES)
                    ),
                )],
            )],
            false,
        ),
        (
            "a nested entity without an id over the limits",
            0,
            vec![(
                ENTITY.to_vec(),
                vec![body(
                    "i1",
                    "owner",
                    &format!(
                        r#"{{"@entity":"owners","friends":{}}}"#,
                        references(MAX_REFERENCES + 1)
                    ),
                )],
            )],
            true,
        ),
        (
            "a nested entity named by @id",
            MAX_REFERENCES,
            vec![(
                ENTITY.to_vec(),
                vec![body(
                    "i1",
                    "owner",
                    &format!(r#"{{"@entity":"owners","@id":"o1","extra":{}}}"#, extra()),
                )],
            )],
            true,
        ),
    ];

    for (name, stored_friends, entities, refused) in cases {
        let _setup = crate::hook::setup_with(open_config);
        if stored_friends > 0 {
            write_owner("o1", stored_friends);
        }
        let mut dump: BTreeMap<Vec<u8>, Vec<Map>> = entities
            .into_iter()
            .map(|(entity, docs)| (entity, docs.iter().map(|d| map(d)).collect()))
            .collect();

        let checked = !api::import_reference_rejections(&dump).is_empty();
        assert_eq!(checked, refused, "{name}: check");
        assert_eq!(import_refused(&mut dump), refused, "{name}: import");
    }
}

#[test]
fn test_an_import_changed_after_its_checks_logs_the_write_failure() {
    let _setup = crate::hook::setup_with(open_config);
    write_owner("o1", MAX_REFERENCES - 1);
    let item = body(
        "i1",
        "owner",
        &owner_link("o1", "extra", &format!("[{}]", reference("users", "x"))),
    );
    let mut dump: BTreeMap<Vec<u8>, Vec<Map>> =
        BTreeMap::from([(ENTITY.to_vec(), vec![map(&item)])]);
    assert!(api::import_reference_rejections(&dump).is_empty());

    write_owner("o1", MAX_REFERENCES);
    let (captured, _restore) = capture_log();
    assert!(import_refused(&mut dump));
    let text = captured.text();
    assert!(
        text.contains("write failed") && text.contains("op=import"),
        "{text}"
    );
    assert!(text.contains("too many references"), "{text}");
}

#[test]
fn test_refusals_keep_the_server_ready() {
    let _setup = crate::hook::setup_with(open_config);
    let before = send("GET", "/ready", "");
    assert_eq!(before.status, 200, "{}", before.body);

    for (path, text) in [
        ("/api/items", many("m1", MAX_REFERENCES + 1)),
        ("/api/items", long("l1", MAX_REFERENCE_PATH + 1)),
    ] {
        let reply = send("POST", path, &text);
        assert_eq!(reply.status, 400, "{}", reply.body);
    }

    let after = send("GET", "/ready", "");
    assert_eq!(after.status, 200, "{}", after.body);
    assert_eq!(after.body, before.body);
}

#[test]
fn test_migrating_an_old_folder_keeps_documents_over_the_reference_limits() {
    let _serial = crate::serial();
    let _ = storage::close();
    let dir = TempDir::new();
    let docs = [
        ("many", map(&many("many", MAX_REFERENCES + 1))),
        ("long", map(&long("long", MAX_REFERENCE_PATH + 1))),
    ];
    let data = legacy::Data {
        kv: BTreeMap::new(),
        expirations: BTreeMap::new(),
        types: vec![ENTITY.to_vec()],
        entities: BTreeMap::from([(
            ENTITY.to_vec(),
            docs.iter()
                .map(|(id, doc)| legacy::Document {
                    id: id.as_bytes().to_vec(),
                    doc: Some(doc.clone()),
                })
                .collect(),
        )]),
        replayed: 0,
    };
    if let Err(err) = legacy::write(dir.path(), &data) {
        panic!("cannot write the old folder: {err}");
    }

    let mut cfg = Config::default();
    cfg.store.folder = dir.path().to_string_lossy().into_owned();
    cfg.store.shards = 2;
    globals::set_config(Some(Arc::new(cfg)));
    storage::load_db();

    let Some(e) = storage::engine() else {
        panic!("the storage is not open");
    };
    match e.migration() {
        Some(report) if report.documents == docs.len() => {}
        other => panic!("unexpected migration report {other:?}"),
    }
    for (id, doc) in &docs {
        assert_eq!(stored(ENTITY, id).as_ref(), Some(doc), "{id}");
    }
    drop(e);
    if let Err(err) = storage::close() {
        panic!("cannot close the store: {err}");
    }
}

#[test]
fn test_a_very_long_id_is_cut_in_the_refusal() {
    let _setup = crate::hook::setup_with(open_config);
    let long = "\u{e9}".repeat(100);
    write_unlimited(ENTITY, &long, &map(&many(&long, MAX_REFERENCES + 1)));

    let mut data = Vec::new();
    if let Err(err) = backup::create(&mut data, elysiandb::gocompat::time::Time::now()) {
        panic!("cannot create the archive: {err}");
    }
    let err = match backup::verify_restore(Cursor::new(data)) {
        Ok(_) => panic!("the archive was accepted"),
        Err(err) => err.to_string(),
    };

    let cut = format!(r#"document "{}"... of "items": "#, "\u{e9}".repeat(64));
    assert!(err.contains(&cut), "{err}");
}

#[test]
fn test_the_refusal_names_ten_documents_and_counts_them_all() {
    let _setup = crate::hook::setup_with(open_config);
    for n in 0..12 {
        let id = format!("r{n:02}");
        let doc = format!(
            r#"{{"id":"{id}","{}":{}}}"#,
            "k".repeat(MAX_REFERENCE_PATH + 1),
            reference("users", "u0")
        );
        write_unlimited(ENTITY, &id, &map(&doc));
    }
    let mut data = Vec::new();
    if let Err(err) = backup::create(&mut data, elysiandb::gocompat::time::Time::now()) {
        panic!("cannot create the archive: {err}");
    }

    let err = match backup::verify_restore(Cursor::new(data)) {
        Ok(_) => panic!("the archive was accepted"),
        Err(err) => err.to_string(),
    };

    assert!(
        err.contains("12 documents are over the reference limits: "),
        "{err}"
    );
    assert!(
        err.contains(r#"document "r00" of "items": reference path too long"#),
        "{err}"
    );
    assert_eq!(err.matches(r#"document "r"#).count(), 10, "{err}");
    assert!(err.contains("; and 2 more. Remove references"), "{err}");
    assert!(err.contains("in the original database"), "{err}");
}

#[test]
fn test_a_backup_that_a_restore_would_refuse_is_not_kept() {
    let _setup = crate::hook::setup_with(open_config);
    write_plain("r0");
    write_unlimited(ENTITY, "r1", &map(&many("r1", MAX_REFERENCES + 1)));
    let out = TempDir::new();

    let err = match backup::write_file(out.path(), elysiandb::gocompat::time::Time::now()) {
        Ok(_) => panic!("the backup was written"),
        Err(err) => err.to_string(),
    };

    assert!(
        err.starts_with("invalid backup archive: 1 document is over the reference limits: "),
        "{err}"
    );
    assert!(err.contains("too many references"), "{err}");
    assert!(
        err.contains("shorten their path in these documents, then make a new backup"),
        "{err}"
    );
    assert!(err.contains(r#"document "r1" of "items": "#), "{err}");
    assert_eq!(
        std::fs::read_dir(out.path()).map(|d| d.count()).ok(),
        Some(0)
    );
}

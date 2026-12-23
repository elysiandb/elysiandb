use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use elysiandb::api;
use elysiandb::ariane::{self, INDEX_SORT, IndexSpec, LOG_FOLDER, Options};
use elysiandb::configuration::Config;
use elysiandb::globals;
use elysiandb::gocompat::json::{self, Map, Value};
use elysiandb::httpd;
use elysiandb::journal;
use elysiandb::storage;

use crate::entity_lock::ReadGate;
use crate::tempdir::TempDir;

#[test]
fn test_a_build_that_cannot_read_a_document_releases_the_index_and_waits() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let gate = ReadGate::new();
    let opts = || Options {
        folder: dir.path().to_path_buf(),
        shards: 4,
        durability: journal::Mode::Sync,
        fs: Some(Arc::new(gate.clone())),
        ..Options::default()
    };
    let e = ariane::open(opts()).unwrap_or_else(|err| panic!("{err}"));
    for (id, rank) in [("d1", 1), ("d2", 2)] {
        let d = Map::from([
            ("id".to_string(), Value::String(id.to_string())),
            ("rank".to_string(), Value::Int(rank)),
        ]);
        e.update(|tx| tx.put(b"items", id.as_bytes(), &d))
            .unwrap_or_else(|err| panic!("the write failed: {err}"));
    }
    e.checkpoint()
        .unwrap_or_else(|err| panic!("the checkpoint failed: {err}"));
    e.close()
        .unwrap_or_else(|err| panic!("cannot close the engine: {err}"));
    let e = ariane::open(opts()).unwrap_or_else(|err| panic!("{err}"));
    let thread = std::thread::current();
    gate.fail_once(thread.name().unwrap_or_default(), LOG_FOLDER);
    let spec = IndexSpec::new(INDEX_SORT, "rank");

    let ready = e.ensure_index(b"items", &spec);

    assert_eq!(gate.disarm(), 0, "the build never read the log");
    assert!(!ready, "an index missing a document is served");
    assert_eq!(state(&e), "released");
    assert!(
        !e.ensure_index(b"items", &spec),
        "built again without waiting"
    );
    assert_eq!(state(&e), "released");
    e.close()
        .unwrap_or_else(|err| panic!("cannot close the engine: {err}"));

    let e = ariane::open(opts()).unwrap_or_else(|err| panic!("{err}"));
    assert!(e.ensure_index(b"items", &spec));
    let view = e.indexed_snapshot(b"items").index(&spec);
    assert_eq!(view.map(|v| v.len()), Some(2));
    e.close()
        .unwrap_or_else(|err| panic!("cannot close the engine: {err}"));
}

const DOCUMENTS: usize = 40;

fn open(folder: &Path) {
    let _ = storage::close();
    let mut cfg = Config::default();
    cfg.store.folder = folder.to_string_lossy().into_owned();
    cfg.store.shards = 4;
    globals::set_config(Some(Arc::new(cfg)));
    storage::load_db();
    storage::load_json_db();
}

fn send(method: &str, uri: &str, body: &str) -> (u16, String) {
    let handler = elysiandb::boot::new_http_handler(elysiandb::boot::new_router());
    let mut req = httpd::Request::new();
    req.header.set_method(method);
    req.set_request_uri(uri);
    req.set_body(body.as_bytes());
    let mut ctx = httpd::RequestCtx::new();
    ctx.init(&req, None);
    handler(&mut ctx);
    (
        ctx.response.status_code(),
        String::from_utf8_lossy(ctx.response.body()).into_owned(),
    )
}

fn ids(uri: &str) -> Vec<usize> {
    let (status, body) = send("GET", uri, "");
    assert_eq!(status, 200, "{uri}: {body}");
    let mut answer = Value::Null;
    json::unmarshal(body.as_bytes(), &mut answer).unwrap_or_else(|_| panic!("{uri}: {body}"));
    let Value::Array(items) = &answer else {
        panic!("{uri}: {body}");
    };
    items
        .iter()
        .map(|item| match item {
            Value::Object(m) => match m.get("id") {
                Some(Value::String(id)) => id[1..].parse().expect("an id"),
                _ => panic!("{uri}: {body}"),
            },
            _ => panic!("{uri}: {body}"),
        })
        .collect()
}

fn rank(n: usize) -> usize {
    n % 4
}

fn check_queries(present: &[usize]) {
    let sorted = ids("/api/items?sort[rank]=asc");
    assert!(
        sorted.windows(2).all(|w| rank(w[0]) <= rank(w[1])),
        "{sorted:?}"
    );
    let mut all = sorted;
    all.sort_unstable();
    assert_eq!(all, present);

    let mut filtered = ids("/api/items?filter[rank][eq]=3");
    filtered.sort_unstable();
    let expected: Vec<usize> = present.iter().copied().filter(|&n| rank(n) == 3).collect();
    assert_eq!(filtered, expected);

    let (status, body) = send("GET", "/api/items?countOnly=true&filter[rank][eq]=3", "");
    assert_eq!(
        (status, body),
        (200, format!(r#"{{"count":{}}}"#, expected.len()))
    );
}

fn check_queries_are_refused() {
    for uri in [
        "/api/items?sort[rank]=asc",
        "/api/items?filter[rank][eq]=3",
        "/api/items?countOnly=true&filter[rank][eq]=3",
    ] {
        let (status, body) = send("GET", uri, "");
        assert_eq!(status, 500, "{uri}: {body}");
    }
}

fn states() -> Vec<&'static str> {
    let e = storage::engine().expect("the storage engine is not open");
    e.index_states()
        .iter()
        .filter(|i| i.entity == b"items")
        .map(|i| i.state)
        .collect()
}

#[test]
fn test_queries_stay_right_while_a_document_blocks_the_indexes_until_it_is_fixed() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    open(dir.path());
    for n in 0..DOCUMENTS {
        let mut d = Map::from([
            ("id".to_string(), Value::String(format!("d{n:02}"))),
            ("rank".to_string(), Value::Int(rank(n) as i64)),
        ]);
        assert!(api::write_entity(b"items", &mut d).is_empty());
    }
    let e = storage::engine().expect("the storage engine is not open");
    for id in ["d07", "d11"] {
        e.update(|tx| tx.put_bytes(b"items", id.as_bytes(), b"{broken".to_vec(), None))
            .unwrap_or_else(|err| panic!("the write failed: {err}"));
    }
    drop(e);
    open(dir.path());

    check_queries_are_refused();
    check_queries_are_refused();

    assert!(!states().is_empty(), "no index was asked for");
    assert!(states().iter().all(|s| *s == "released"), "{:?}", states());

    let (status, body) = send("DELETE", "/api/items/d07", "");
    assert_eq!(status, 204, "{body}");
    let (status, body) = send("POST", "/api/items", r#"{"id":"d11","rank":3}"#);
    assert_eq!(status, 200, "{body}");
    let present: Vec<usize> = (0..DOCUMENTS).filter(|&n| n != 7).collect();
    check_queries(&present);

    let start = Instant::now();
    while states().iter().any(|s| *s != "ready") {
        assert!(start.elapsed() < Duration::from_secs(90), "{:?}", states());
        std::thread::sleep(Duration::from_secs(1));
        check_queries(&present);
    }
    let _ = storage::close();
}

fn state(e: &ariane::Engine) -> &'static str {
    match e.index_states().as_slice() {
        [index] => index.state,
        other => panic!("{} indexes are listed", other.len()),
    }
}

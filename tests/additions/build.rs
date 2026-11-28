use std::sync::Arc;
use std::time::{Duration, Instant};

use elysiandb::api;
use elysiandb::configuration::Config;
use elysiandb::datastore::{INDEX_SORT, IndexSpec};
use elysiandb::globals;
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::memory;
use elysiandb::storage;

use crate::tempdir::TempDir;

const ENTITY: &[u8] = b"items";
const FIELD: &[u8] = b"rank";
const DOCS: usize = 100_000;
const BATCH: usize = 5_000;
const BUILD_START_WAIT: Duration = Duration::from_secs(20);

fn write_items() {
    let mut start = 0;
    while start < DOCS {
        let mut list: Vec<Map> = (start..(start + BATCH).min(DOCS))
            .map(|i| {
                Map::from([
                    ("id".to_string(), Value::String(format!("item-{i}"))),
                    (
                        "rank".to_string(),
                        Value::String(format!("{:08}", DOCS - i)),
                    ),
                ])
            })
            .collect();
        let errs = api::write_list_of_entities(ENTITY, &mut list);
        assert!(errs.iter().all(Vec::is_empty), "a batch was rejected");
        start += BATCH;
    }
}

#[test]
fn test_an_index_build_stopped_by_close_is_never_kept_as_ready() {
    let _serial = crate::serial();
    let _ = storage::close();
    let dir = TempDir::new();
    let mut cfg = Config::default();
    cfg.store.folder = dir.path().to_string_lossy().into_owned();
    cfg.api.schema.enabled = false;
    cfg.security.authentication.enabled = false;
    globals::set_config(Some(Arc::new(cfg)));

    if let Err(err) = storage::open(storage::MODE_SERVER) {
        panic!("cannot open the store: {err}");
    }
    write_items();

    let spec = IndexSpec::new(INDEX_SORT, FIELD);
    assert!(
        !api::ensure_sort_index(ENTITY, FIELD),
        "the index was built in the caller"
    );

    let deadline = Instant::now() + BUILD_START_WAIT;
    while memory::BUILDS.used() == 0 {
        assert!(Instant::now() < deadline, "the index build never started");
        std::thread::sleep(Duration::from_millis(1));
    }
    if let Err(err) = storage::close() {
        panic!("cannot close the store: {err}");
    }

    if let Err(err) = storage::open(storage::MODE_TOOL) {
        panic!("cannot reopen the store: {err}");
    }
    let Some(e) = storage::engine() else {
        panic!("the storage engine is not open");
    };
    let snap = e.snapshot(ENTITY);
    let docs = snap.len();
    let kept = snap.index(&spec).map(|view| view.len());
    drop(snap);
    let _ = storage::close();

    assert_eq!(docs, DOCS);
    if let Some(n) = kept {
        assert_eq!(n, DOCS as i64, "a ready index misses documents");
    }

    if let Err(err) = storage::open(storage::MODE_SERVER) {
        panic!("cannot reopen the store: {err}");
    }
    let Some(e) = storage::engine() else {
        panic!("the storage engine is not open");
    };
    let deadline = Instant::now() + BUILD_START_WAIT;
    let rebuilt = loop {
        api::ensure_sort_index(ENTITY, FIELD);
        if let Some(view) = e.snapshot(ENTITY).index(&spec) {
            break view.len();
        }
        assert!(Instant::now() < deadline, "the index was never rebuilt");
        std::thread::sleep(Duration::from_millis(5));
    };
    let _ = storage::close();

    assert_eq!(rebuilt, DOCS as i64);
}

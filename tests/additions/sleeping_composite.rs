use std::sync::Arc;
use std::time::{Duration, Instant};

use elysiandb::api;
use elysiandb::ariane::composite_spec;
use elysiandb::configuration::Config;
use elysiandb::globals;
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::query::{Filters, Ops};
use elysiandb::storage;

use crate::tempdir::TempDir;

const DOCS: i64 = 4200;
const ENTITY: &[u8] = b"sleeping";

#[test]
fn a_composite_index_put_to_sleep_comes_back_with_its_queries() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let _ = storage::close();
    let mut cfg = Config::default();
    cfg.store.folder = dir.path().to_string_lossy().into_owned();
    cfg.store.shards = 4;
    cfg.store.durability = "write".to_string();
    globals::set_config(Some(Arc::new(cfg)));
    storage::load_db();
    storage::load_json_db();

    let mut docs: Vec<Map> = (0..DOCS)
        .map(|n| {
            Map::from([
                ("id".to_string(), Value::String(format!("d{n}"))),
                (
                    "v".to_string(),
                    Value::String(if n % 2 == 0 { "a" } else { "b" }.to_string()),
                ),
                ("rank".to_string(), Value::Int(n)),
            ])
        })
        .collect();
    api::write_list_of_entities(ENTITY, &mut docs);

    let engine = storage::engine().expect("the storage engine is not open");
    let filter = Filters::from([(b"v".to_vec(), Ops::from([(b"eq".to_vec(), b"a".to_vec())]))]);
    let name = composite_spec(b"v", b"rank").name();
    let wait_ready = || {
        let began = Instant::now();
        loop {
            api::plan(api::ListQuery {
                entity: ENTITY,
                filters: Some(&filter),
                sort_field: b"rank",
                sort_asc: true,
                limit: 10,
                ..api::ListQuery::default()
            });
            if engine
                .index_states()
                .iter()
                .any(|s| s.entity == ENTITY && s.index == name && s.state == "ready")
            {
                return;
            }
            assert!(
                began.elapsed() < Duration::from_secs(30),
                "the composite index is never ready"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    wait_ready();

    engine.release_indexes();

    wait_ready();
    let _ = storage::close();
}

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use elysiandb::api;
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::storage;

const RUN: Duration = Duration::from_millis(1500);

fn obj(items: Vec<(&str, Value)>) -> Map {
    items.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

fn num(n: i64) -> Value {
    Value::Number(n as f64)
}

fn text(s: &str) -> Value {
    Value::String(s.to_string())
}

fn read(entity: &[u8], id: &[u8], key: &str) -> i64 {
    match api::read_entity_by_id(entity, id).and_then(|d| d.get(key).cloned()) {
        Some(Value::Number(n)) => n as i64,
        _ => -1,
    }
}

fn restart() {
    if let Err(e) = storage::close() {
        panic!("{e}");
    }
    storage::load_db();
    storage::load_json_db();
}

#[test]
fn test_concurrent_writes_to_one_document_are_never_read_out_of_order() {
    let _s = crate::hook::setup_with(|cfg| cfg.api.hooks.enabled = false);
    let mut d1 = obj(vec![("id", text("d1")), ("a", num(0)), ("b", num(0))]);
    assert!(api::write_entity(b"items", &mut d1).is_empty());
    let mut d2 = obj(vec![("id", text("d2")), ("v", num(0))]);
    assert!(api::write_entity(b"items", &mut d2).is_empty());

    let stop = Arc::new(AtomicBool::new(false));
    let confirmed: Arc<[AtomicI64; 3]> =
        Arc::new([AtomicI64::new(0), AtomicI64::new(0), AtomicI64::new(0)]);
    let stale = Arc::new(AtomicUsize::new(0));
    let reads = Arc::new(AtomicUsize::new(0));

    let mut writers = Vec::new();
    for w in 0..3usize {
        let (stop, confirmed) = (stop.clone(), confirmed.clone());
        writers.push(thread::spawn(move || {
            let mut n = 0i64;
            while !stop.load(Ordering::Acquire) {
                n += 1;
                match w {
                    0 => {
                        let changed = obj(vec![("a", num(n))]);
                        assert!(api::update_entity_by_id(b"items", b"d1", &changed).is_some());
                    }
                    1 => {
                        let changed = obj(vec![("b", num(n))]);
                        assert!(api::update_entity_by_id(b"items", b"d1", &changed).is_some());
                    }
                    _ => {
                        let mut full = obj(vec![("id", text("d2")), ("v", num(n))]);
                        assert!(api::write_entity(b"items", &mut full).is_empty());
                    }
                }
                confirmed[w].store(n, Ordering::Release);
            }
            n
        }));
    }

    let mut readers = Vec::new();
    for _ in 0..3 {
        let (stop, confirmed, stale, reads) = (
            stop.clone(),
            confirmed.clone(),
            stale.clone(),
            reads.clone(),
        );
        readers.push(thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                let before: Vec<i64> = confirmed
                    .iter()
                    .map(|c| c.load(Ordering::Acquire))
                    .collect();
                let got = [
                    read(b"items", b"d1", "a"),
                    read(b"items", b"d1", "b"),
                    read(b"items", b"d2", "v"),
                ];
                if got.iter().zip(&before).any(|(g, b)| g < b) {
                    stale.fetch_add(1, Ordering::Relaxed);
                }
                reads.fetch_add(1, Ordering::Relaxed);
            }
        }));
    }

    let started = Instant::now();
    while started.elapsed() < RUN {
        thread::sleep(Duration::from_millis(20));
    }
    stop.store(true, Ordering::Release);
    let last: Vec<i64> = writers
        .into_iter()
        .map(|w| w.join().unwrap_or_else(|_| panic!("a writer panicked")))
        .collect();
    for r in readers {
        if r.join().is_err() {
            panic!("a reader panicked");
        }
    }

    assert_eq!(
        stale.load(Ordering::Relaxed),
        0,
        "a read returned an older version"
    );
    assert!(reads.load(Ordering::Relaxed) > 0, "the readers never ran");
    let memory = [
        read(b"items", b"d1", "a"),
        read(b"items", b"d1", "b"),
        read(b"items", b"d2", "v"),
    ];
    assert_eq!(
        memory.to_vec(),
        last,
        "the last versions are not the ones read"
    );

    restart();
    let disk = [
        read(b"items", b"d1", "a"),
        read(b"items", b"d1", "b"),
        read(b"items", b"d2", "v"),
    ];
    assert_eq!(
        disk, memory,
        "the stored versions differ from the cached ones"
    );
}

fn refs_of(entity: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
    let Some(e) = storage::engine() else {
        panic!("the engine is not open");
    };
    let mut refs: Vec<(Vec<u8>, Vec<u8>)> = e
        .snapshot(entity)
        .refs()
        .iter()
        .map(|r| (r.path.clone(), r.target.clone()))
        .collect();
    refs.sort();
    refs
}

fn reference(entity: &str, id: &str) -> Value {
    Value::Object(obj(vec![("@entity", text(entity)), ("id", text(id))]))
}

#[test]
fn test_document_references_are_the_same_after_a_restart() {
    let _s = crate::hook::setup_with(|cfg| cfg.api.hooks.enabled = false);
    let mut author = obj(vec![("id", text("a1")), ("name", text("n"))]);
    assert!(api::write_entity(b"authors", &mut author).is_empty());
    let mut tag = obj(vec![("id", text("t1"))]);
    assert!(api::write_entity(b"tags", &mut tag).is_empty());

    let mut post = obj(vec![
        ("id", text("p1")),
        ("author", reference("authors", "a1")),
        ("tags", Value::Array(vec![reference("tags", "t1")])),
    ]);
    assert!(api::write_entity(b"posts", &mut post).is_empty());
    let merged = obj(vec![("editor", reference("authors", "a1"))]);
    assert!(api::update_entity_by_id(b"posts", b"p1", &merged).is_some());

    let before = refs_of(b"posts");
    let targets: Vec<&[u8]> = before.iter().map(|(_, t)| t.as_slice()).collect();
    assert!(
        targets.contains(&b"authors".as_slice()) && targets.contains(&b"tags".as_slice()),
        "references were not recorded: {before:?}"
    );
    assert!(
        before.iter().any(|(p, _)| p.as_slice() == b"editor"),
        "the reference added by a merge was not recorded: {before:?}"
    );

    restart();
    assert_eq!(
        refs_of(b"posts"),
        before,
        "references changed after a restart"
    );
}

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::thread;

use elysiandb::ariane::{
    self, Engine, INDEX_REFS, IndexSpec, Options, RefPath, decode_map, document_refs, extract_keys,
    is_reference, ref_key, ref_keys, unique_document_refs, unique_keys,
};
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::journal;
use elysiandb::memory;

use crate::tempdir::TempDir;

const ENTITY: &[u8] = b"wide";
const LONG_KEY: usize = 4096;
const ITEMS: usize = 20_000;
const REFERENCES: usize = 5_000;
const DEPTH: usize = 1_500;
const WIDTH: usize = 20;
const SLACK: i64 = 4 << 20;

type Found = (Vec<u8>, Vec<u8>, Vec<u8>);

fn plain_walk(doc: &Value) -> Vec<Found> {
    let mut out = Vec::new();
    let mut stack: Vec<(&Value, Vec<u8>)> = vec![(doc, Vec::new())];
    while let Some((v, path)) = stack.pop() {
        match v {
            Value::Object(m) => {
                if !path.is_empty()
                    && let Some((target, id)) = is_reference(m)
                {
                    out.push((path.clone(), target.to_vec(), id.to_vec()));
                    continue;
                }
                for (k, child) in m.iter().rev() {
                    let mut p = path.clone();
                    if !p.is_empty() {
                        p.push(b'.');
                    }
                    p.extend_from_slice(k.as_bytes());
                    stack.push((child, p));
                }
            }
            Value::Array(items) => {
                for item in items.iter().rev() {
                    stack.push((item, path.clone()));
                }
            }
            _ => {}
        }
    }
    out
}

fn first_occurrences(refs: &[RefPath]) -> Vec<RefPath> {
    let mut seen: BTreeSet<RefPath> = BTreeSet::new();
    refs.iter()
        .filter(|r| seen.insert((*r).clone()))
        .cloned()
        .collect()
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }

    fn below(&mut self, n: u64) -> usize {
        (self.next() % n) as usize
    }
}

const PLAIN_KEYS: [&str; 8] = ["a", "b", "items", "été", "日本", "x y", "id", "tags"];
const ODD_KEYS: [&str; 4] = ["", "a.b", ".", "a."];

fn key(rng: &mut Rng, odd: bool) -> String {
    if odd && rng.below(4) == 0 {
        return ODD_KEYS[rng.below(ODD_KEYS.len() as u64)].to_string();
    }
    PLAIN_KEYS[rng.below(PLAIN_KEYS.len() as u64)].to_string()
}

fn reference(rng: &mut Rng) -> Value {
    let mut m = Map::new();
    let target = ["users", "", "é", "teams"][rng.below(4)];
    m.insert("@entity".to_string(), Value::String(target.to_string()));
    match rng.below(3) {
        0 => {
            m.insert("id".to_string(), Value::String(format!("{}", rng.below(5))));
        }
        1 => {
            m.insert("id".to_string(), Value::Int(7));
        }
        _ => {}
    }
    if rng.below(3) == 0 {
        m.insert("name".to_string(), Value::String("n".to_string()));
    }
    Value::Object(m)
}

fn random_value(rng: &mut Rng, depth: usize, odd: bool) -> Value {
    let pick = if depth == 0 {
        3 + rng.below(3)
    } else {
        rng.below(6)
    };
    match pick {
        0 => {
            let mut m = Map::new();
            for _ in 0..rng.below(5) {
                m.insert(key(rng, odd), random_value(rng, depth - 1, odd));
            }
            Value::Object(m)
        }
        1 => Value::Array(
            (0..rng.below(5))
                .map(|_| random_value(rng, depth - 1, odd))
                .collect(),
        ),
        2 => reference(rng),
        3 => Value::Int(rng.below(10) as i64),
        4 => Value::String("s".to_string()),
        _ => Value::Null,
    }
}

fn random_document(rng: &mut Rng, odd: bool) -> Value {
    let mut m = Map::new();
    for _ in 0..1 + rng.below(5) {
        m.insert(key(rng, odd), random_value(rng, 5, odd));
    }
    Value::Object(m)
}

#[test]
fn test_reference_paths_match_a_plain_walk_on_varied_documents() {
    let mut rng = Rng(7);
    let mut found = 0usize;
    for round in 0..4000 {
        let odd = round % 2 == 1;
        let doc = random_document(&mut rng, odd);
        let plain = plain_walk(&doc);
        found += plain.len();

        let keys: Vec<Vec<u8>> = plain.iter().map(|(p, t, i)| ref_key(p, t, i)).collect();
        assert_eq!(ref_keys(Some(&doc)), keys, "round {round}");

        let expected: Vec<RefPath> = plain
            .iter()
            .map(|(p, t, _)| RefPath {
                path: p.clone(),
                target: t.clone(),
            })
            .collect();
        let all = document_refs(Some(&doc));
        assert_eq!(all, expected, "round {round}");

        let listed = unique_document_refs(Some(&doc));
        assert!(listed.len() <= all.len(), "round {round}");
        assert_eq!(
            first_occurrences(&listed),
            first_occurrences(&all),
            "round {round}"
        );
        if !odd {
            assert_eq!(listed, first_occurrences(&all), "round {round}");
        }
    }
    assert!(
        found > 1000,
        "the documents held too few references ({found})"
    );
}

#[test]
fn test_repeated_references_are_listed_once() {
    let body = format!(
        "{{\"id\":\"d\",\"{}\":[{}],\"other\":{{\"@entity\":\"teams\",\"id\":\"2\"}}}}",
        "k".repeat(16),
        vec!["{\"@entity\":\"users\",\"id\":\"1\"}"; 50].join(",")
    );
    let doc = document(&body);
    assert_eq!(document_refs(Some(&doc)).len(), 51);
    let listed = unique_document_refs(Some(&doc));
    assert_eq!(
        listed,
        vec![
            RefPath {
                path: b"k".repeat(16),
                target: b"users".to_vec(),
            },
            RefPath {
                path: b"other".to_vec(),
                target: b"teams".to_vec(),
            },
        ]
    );
    assert_eq!(ref_keys(Some(&doc)).len(), 51);
}

fn document(body: &str) -> Value {
    match decode_map(body.as_bytes()) {
        Ok(Some(m)) => Value::Object(m),
        Ok(None) => panic!("the document is empty"),
        Err(err) => panic!("the document is not valid JSON: {err}"),
    }
}

fn zeros(n: usize) -> String {
    vec!["0"; n].join(",")
}

fn wide_body(key_len: usize) -> String {
    format!(
        "{{\"id\":\"d\",\"{}\":[{}]}}",
        "k".repeat(key_len),
        zeros(ITEMS)
    )
}

fn wide_references_body(key_len: usize) -> String {
    format!(
        "{{\"id\":\"d\",\"{}\":[{}]}}",
        "k".repeat(key_len),
        vec!["{\"@entity\":\"users\",\"id\":\"1\"}"; REFERENCES].join(",")
    )
}

fn deep_body() -> String {
    let mut s = "0".to_string();
    for _ in 0..DEPTH {
        s = format!("{{\"a\":[{s},{}]}}", zeros(WIDTH));
    }
    format!("{{\"id\":\"d\",\"a\":[{s}]}}")
}

fn flat_body() -> String {
    format!("{{\"id\":\"d\",\"a\":[{}]}}", zeros(DEPTH * (WIDTH + 1)))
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

fn options(dir: &Path) -> Options {
    Options {
        folder: dir.to_path_buf(),
        durability: journal::Mode::Sync,
        unlimited_references: true,
        ..Options::default()
    }
}

fn open(dir: &Path) -> Arc<Engine> {
    match ariane::open(options(dir)) {
        Ok(e) => e,
        Err(err) => panic!("cannot open the engine: {err}"),
    }
}

fn put(e: &Engine, doc: &Value) {
    let Value::Object(m) = doc else {
        panic!("the document is not an object");
    };
    if let Err(err) = e.update(|tx| tx.put(ENTITY, b"d", m)) {
        panic!("the write failed: {err}");
    }
}

fn write_peak(body: &str) -> i64 {
    let dir = TempDir::new();
    let e = open(dir.path());
    let doc = document(body);
    let ((), peak) = peak_during(|| put(&e, &doc));
    if let Err(err) = e.close() {
        panic!("cannot close the engine: {err}");
    }
    peak
}

fn replay_peak(body: &str) -> i64 {
    let dir = TempDir::new();
    let e = open(dir.path());
    put(&e, &document(body));
    if let Err(err) = e.flush_log() {
        panic!("the log could not be flushed: {err}");
    }
    e.abandon();
    drop(e);

    let (e, peak) = peak_during(|| open(dir.path()));
    assert_eq!(e.replayed_records(), 1);
    if let Err(err) = e.close() {
        panic!("cannot close the engine: {err}");
    }
    peak
}

fn index_peak(body: &str) -> i64 {
    let dir = TempDir::new();
    let e = open(dir.path());
    put(&e, &document(body));
    let spec = IndexSpec::new(INDEX_REFS, b"".as_slice());
    let (ready, peak) = peak_during(|| e.ensure_index(ENTITY, &spec));
    assert!(ready, "the reference index was not built");
    if let Err(err) = e.close() {
        panic!("cannot close the engine: {err}");
    }
    peak
}

fn assert_in_proportion(what: &str, measured: i64, control: i64) {
    assert!(
        measured <= 2 * control + SLACK,
        "{what}: {measured} bytes against {control} bytes for a document of the same size"
    );
}

#[test]
fn test_writing_a_wide_document_uses_memory_in_proportion_to_its_size() {
    let _serial = crate::serial();
    let control = write_peak(&wide_body(1));
    assert_in_proportion("long field name", write_peak(&wide_body(LONG_KEY)), control);

    let control = write_peak(&wide_references_body(1));
    assert_in_proportion(
        "repeated references",
        write_peak(&wide_references_body(LONG_KEY)),
        control,
    );

    let control = write_peak(&flat_body());
    assert_in_proportion("deep nesting", write_peak(&deep_body()), control);
}

#[test]
fn test_replaying_a_wide_document_uses_memory_in_proportion_to_its_size() {
    let _serial = crate::serial();
    let control = replay_peak(&wide_body(1));
    assert_in_proportion(
        "long field name",
        replay_peak(&wide_body(LONG_KEY)),
        control,
    );

    let control = replay_peak(&flat_body());
    assert_in_proportion("deep nesting", replay_peak(&deep_body()), control);
}

#[test]
fn test_building_the_reference_index_uses_memory_in_proportion_to_the_documents() {
    let _serial = crate::serial();
    let control = index_peak(&wide_body(1));
    assert_in_proportion("long field name", index_peak(&wide_body(LONG_KEY)), control);

    let control = index_peak(&flat_body());
    assert_in_proportion("deep nesting", index_peak(&deep_body()), control);
}

#[test]
fn test_published_reference_paths_match_a_plain_walk() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let e = open(dir.path());
    let mut rng = Rng(11);
    let mut expected: BTreeSet<RefPath> = BTreeSet::new();
    for i in 0..300 {
        let doc = random_document(&mut rng, i % 2 == 1);
        for (path, target, _) in plain_walk(&doc) {
            expected.insert(RefPath { path, target });
        }
        let Value::Object(m) = &doc else {
            panic!("the document is not an object");
        };
        let id = format!("d{i}");
        if let Err(err) = e.update(|tx| tx.put(ENTITY, id.as_bytes(), m)) {
            panic!("the write failed: {err}");
        }
    }

    let published: Vec<RefPath> = e.snapshot(ENTITY).refs().to_vec();
    let mut sorted = published.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(published, sorted, "the published paths are not sorted once");
    assert_eq!(published, expected.into_iter().collect::<Vec<_>>());
    if let Err(err) = e.close() {
        panic!("cannot close the engine: {err}");
    }
}

#[test]
fn test_reference_index_keys_match_a_plain_walk_on_varied_documents() {
    let spec = IndexSpec::new(INDEX_REFS, b"".as_slice());
    let mut rng = Rng(13);
    let mut keys = 0usize;
    for round in 0..4000 {
        let doc = random_document(&mut rng, round % 2 == 1);
        let plain: Vec<Vec<u8>> = plain_walk(&doc)
            .iter()
            .map(|(p, t, i)| ref_key(p, t, i))
            .collect();
        let extracted = extract_keys(&spec, Some(&doc));
        assert!(extracted.len() <= plain.len(), "round {round}");
        let expected = unique_keys(plain);
        keys += expected.len();
        assert_eq!(unique_keys(extracted), expected, "round {round}");
    }
    assert!(
        keys > 1000,
        "the documents held too few references ({keys})"
    );
}

#[test]
fn test_building_the_reference_index_over_repeated_references_uses_bounded_memory() {
    let _serial = crate::serial();
    let control = index_peak(&wide_references_body(1));
    assert_in_proportion(
        "repeated references",
        index_peak(&wide_references_body(LONG_KEY)),
        control,
    );
}

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use elysiandb::ariane::{self, Engine, Options};
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::gocompat::rand::{self, Rand};
use elysiandb::journal;
use elysiandb::pagetree::{Ref, Token, Tree, encode};

use crate::tempdir::TempDir;

#[derive(Debug, PartialEq, Eq)]
enum Node {
    Leaf(Vec<u8>),
    Internal(u64, Vec<(Vec<u8>, u64, Node)>),
}

fn node(tr: &Tree, r: &Arc<Ref>) -> Node {
    let p = tr.page(r);
    if p.leaf() {
        let bytes = encode(Vec::new(), &p).unwrap_or_else(|err| panic!("leaf: {err}"));
        return Node::Leaf(bytes);
    }
    let kids = p
        .kids()
        .iter()
        .enumerate()
        .map(|(i, k)| (p.key_at(i).to_vec(), tr.page(k).total(), node(tr, k)))
        .collect();
    Node::Internal(p.total(), kids)
}

fn smallest(tr: &Tree, r: &Arc<Ref>) -> Vec<u8> {
    let p = tr.page(r);
    if p.leaf() {
        return p.key_at(0).to_vec();
    }
    smallest(tr, &p.kids()[0])
}

pub fn check_separators(label: &str, tr: &Tree) {
    fn walk(label: &str, tr: &Tree, r: &Arc<Ref>) {
        let p = tr.page(r);
        if p.leaf() {
            return;
        }
        let mut sum = 0;
        for (i, k) in p.kids().iter().enumerate() {
            assert_eq!(
                p.key_at(i),
                smallest(tr, k).as_slice(),
                "{label}: key {i} of an internal page is not the smallest key of its child"
            );
            sum += tr.page(k).total();
            walk(label, tr, k);
        }
        assert_eq!(sum, p.total(), "{label}: total of an internal page");
    }
    if let Some(r) = tr.root() {
        walk(label, tr, r);
    }
}

fn shape(tr: &Tree) -> Option<Node> {
    tr.root().map(|r| node(tr, r))
}

fn same_contents(label: &str, a: &Tree, b: &Tree, keys: &[Vec<u8>]) {
    assert_eq!(a.len(), b.len(), "{label}: len");
    let mut left = Vec::new();
    a.scan(|k, v| {
        left.push((k.to_vec(), v.to_vec()));
        true
    });
    let mut right = Vec::new();
    b.scan(|k, v| {
        right.push((k.to_vec(), v.to_vec()));
        true
    });
    assert_eq!(left, right, "{label}: pairs");
    for (i, k) in keys.iter().enumerate().step_by(37) {
        assert_eq!(a.rank(k), b.rank(k), "{label}: rank of key {i}");
        let x = a.at(i as i64).map(|(k, v)| (k.to_vec(), v.to_vec()));
        let y = b.at(i as i64).map(|(k, v)| (k.to_vec(), v.to_vec()));
        assert_eq!(x, y, "{label}: at {i}");
        assert_eq!(
            a.get(k).map(|v| v.to_vec()),
            b.get(k).map(|v| v.to_vec()),
            "{label}: get {i}"
        );
    }
    check_separators(label, a);
    check_separators(label, b);
    assert_eq!(shape(a), shape(b), "{label}: page shape");
}

fn key(n: u64) -> Vec<u8> {
    format!("{n:036x}").into_bytes()
}

fn workload(ascending: bool, seed: i64) -> Vec<Vec<u8>> {
    let mut r = Rand::new(rand::new_source(seed));
    let mut out: Vec<Vec<u8>> = Vec::new();
    for i in 0..3000u64 {
        if !out.is_empty() && r.intn(5) == 0 {
            let j = r.intn(out.len() as i64) as usize;
            out.push(out[j].clone());
            continue;
        }
        out.push(match ascending {
            true => key(i),
            false => key(r.uint64()),
        });
    }
    out
}

fn reference_insert(tr: Tree, k: &[u8], v: &[u8]) -> (Tree, Option<Vec<u8>>) {
    if let Some(found) = tr.get(k) {
        return (tr, Some(found.to_vec()));
    }
    (tr.put(k, v).0, None)
}

fn compare(label: &str, ops: &[Vec<u8>], batch: usize) {
    let mut reference = Tree::new(None);
    let mut single = Tree::new(None);
    let mut seen: Vec<Vec<u8>> = Vec::new();
    for (n, chunk) in ops.chunks(batch).enumerate() {
        let tok = Token::new();
        let mut a = reference.with_token(Some(&tok));
        let mut b = single.with_token(Some(&tok));
        for (i, k) in chunk.iter().enumerate() {
            let v = ((n * batch + i) as u32).to_be_bytes();
            let (next, want) = reference_insert(a, k, &v);
            a = next;
            let before = b.clone();
            let (next, got) = b.insert_new(k, &v);
            assert_eq!(
                got.as_ref().map(|s| s.to_vec()),
                want,
                "{label}: value found for op {}",
                n * batch + i
            );
            if got.is_some() {
                assert!(next.equal(&before), "{label}: a found key changed the tree");
            } else {
                seen.push(k.clone());
            }
            b = next;
        }
        tok.freeze();
        reference = a.with_token(None);
        single = b.with_token(None);
        seen.sort();
        same_contents(&format!("{label}, batch {n}"), &reference, &single, &seen);
    }
}

#[test]
fn a_single_descent_builds_the_same_tree_as_get_then_put() {
    let _serial = crate::serial();
    for (label, ascending, seed) in [("ascending", true, 1), ("random", false, 3)] {
        let ops = workload(ascending, seed);
        for batch in [1, 64, 500] {
            compare(&format!("{label} keys in batches of {batch}"), &ops, batch);
        }
    }
}

#[test]
fn a_single_descent_keeps_the_tree_shape_without_a_token() {
    let _serial = crate::serial();
    let ops = workload(false, 9);
    let mut reference = Tree::new(None);
    let mut single = Tree::new(None);
    let mut seen = Vec::new();
    for (i, k) in ops.iter().enumerate() {
        let v = (i as u32).to_be_bytes();
        reference = reference_insert(reference, k, &v).0;
        let (next, got) = single.insert_new(k, &v);
        if got.is_none() {
            seen.push(k.clone());
        }
        single = next;
    }
    seen.sort();
    same_contents("no token", &reference, &single, &seen);
}

const ENTITY: &[u8] = b"w";

fn options(dir: &Path) -> Options {
    Options {
        folder: dir.to_path_buf(),
        shards: 4,
        durability: journal::Mode::Sync,
        page_segment_size: 64 << 10,
        ..Options::default()
    }
}

fn doc(v: usize) -> Map {
    let mut m = Map::new();
    m.insert("v".to_string(), Value::String(v.to_string()));
    m
}

#[derive(Default)]
struct Model {
    seqs: BTreeMap<Vec<u8>, (u32, usize)>,
    next: u32,
}

fn apply_round(e: &Engine, m: &mut Model, r: &mut Rand, round: usize, size: usize) {
    let mut puts: Vec<(Vec<u8>, usize)> = Vec::new();
    let mut dels: Vec<Vec<u8>> = Vec::new();
    for i in 0..size {
        let v = round * 10_000 + i;
        let live: Vec<&Vec<u8>> = m.seqs.keys().collect();
        let pick = r.intn(10);
        if pick < 2 && !live.is_empty() {
            let k = live[r.intn(live.len() as i64) as usize].clone();
            if !dels.contains(&k) && !puts.iter().any(|(p, _)| *p == k) {
                puts.push((k, v));
            }
        } else if pick < 3 && !live.is_empty() {
            let k = live[r.intn(live.len() as i64) as usize].clone();
            if !dels.contains(&k) && !puts.iter().any(|(p, _)| *p == k) {
                dels.push(k);
            }
        } else {
            puts.push((key(r.uint64()), v));
        }
    }

    e.update(|tx| {
        tx.ensure_type(ENTITY);
        for (k, v) in &puts {
            tx.put(ENTITY, k, &doc(*v))?;
        }
        for k in &dels {
            tx.delete(ENTITY, k);
        }
        Ok(())
    })
    .unwrap_or_else(|err| panic!("round {round}: {err}"));

    for (k, v) in puts {
        match m.seqs.get_mut(&k) {
            Some(e) => e.1 = v,
            None => {
                m.seqs.insert(k, (m.next, v));
                m.next += 1;
            }
        }
    }
    for k in dels {
        m.seqs.remove(&k);
    }
}

fn check_model(label: &str, e: &Engine, m: &Model) {
    let snap = e.snapshot(ENTITY);
    assert_eq!(snap.len(), m.seqs.len(), "{label}: documents");
    assert_eq!(snap.next_seq(), m.next, "{label}: next sequence");
    for (k, (seq, v)) in &m.seqs {
        let d = snap
            .get(k)
            .unwrap_or_else(|| panic!("{label}: {} missing", String::from_utf8_lossy(k)));
        assert_eq!(
            d.seq(),
            *seq,
            "{label}: sequence of {}",
            String::from_utf8_lossy(k)
        );
        let got = d.decode().unwrap_or_else(|err| panic!("{label}: {err}"));
        assert_eq!(
            got.get("v"),
            Some(&Value::String(v.to_string())),
            "{label}: value"
        );
    }
    let mut last = None;
    let mut n = 0;
    snap.ascend(0, |d| {
        assert!(last.is_none_or(|l| d.seq() > l), "{label}: listing order");
        last = Some(d.seq());
        n += 1;
        true
    });
    assert_eq!(n, m.seqs.len(), "{label}: listing length");
}

#[test]
fn new_ids_take_the_next_sequence_and_known_ids_keep_theirs() {
    let _serial = crate::serial();
    let tmp = TempDir::new();
    let mut m = Model::default();
    let mut r = Rand::new(rand::new_source(17));

    let e = ariane::open(options(tmp.path())).unwrap_or_else(|err| panic!("{err}"));
    for round in 0..12 {
        let size = if round % 2 == 0 { 300 } else { 20 };
        apply_round(&e, &mut m, &mut r, round, size);
        if round == 5 {
            e.checkpoint().unwrap_or_else(|err| panic!("{err}"));
        }
    }
    check_model("live", &e, &m);
    e.abandon();

    let e = ariane::open(options(tmp.path())).unwrap_or_else(|err| panic!("{err}"));
    check_model("after replay", &e, &m);
    for round in 12..16 {
        apply_round(&e, &mut m, &mut r, round, 200);
    }
    e.checkpoint().unwrap_or_else(|err| panic!("{err}"));
    e.close().unwrap_or_else(|err| panic!("{err}"));

    let e = ariane::open(options(tmp.path())).unwrap_or_else(|err| panic!("{err}"));
    check_model("after a checkpoint and a restart", &e, &m);
    e.abandon();
}

use std::collections::BTreeMap;
use std::sync::Arc;

use elysiandb::gocompat::rand::{self, Rand};
use elysiandb::pagetree::{Ref, Token, Tree};

const KEYS: usize = 20000;

type Model = BTreeMap<Vec<u8>, Vec<u8>>;

fn check(step: usize, tr: &Tree, m: &Model) {
    let keys: Vec<&Vec<u8>> = m.keys().collect();
    let n = keys.len();
    assert_eq!(tr.len(), n, "step {step}: len");

    let mut i = 0;
    tr.ascend_at(0, |k, v| {
        assert!(
            i < n && k == keys[i].as_slice() && v == m[keys[i]].as_slice(),
            "step {step}: ascend at {i}"
        );
        i += 1;
        true
    });
    assert_eq!(i, n, "step {step}: ascend count");

    let mut j = n;
    tr.descend_at(n as i64 - 1, |k, _| {
        j -= 1;
        assert_eq!(k, keys[j].as_slice(), "step {step}: descend at {j}");
        true
    });
    assert_eq!(j, 0, "step {step}: descend count");

    for p in (0..n).step_by((n / 97).max(1)).chain(n.checked_sub(1)) {
        let got = tr.at(p as i64);
        assert!(
            got.as_ref()
                .is_some_and(|(k, v)| **k == **keys[p] && **v == *m[keys[p]]),
            "step {step}: at {p}"
        );
        assert_eq!(tr.rank(keys[p]), p, "step {step}: rank {p}");
        assert!(
            tr.get(keys[p]).is_some_and(|v| *v == *m[keys[p]]),
            "step {step}: get {p}"
        );
    }
    assert!(tr.at(n as i64).is_none(), "step {step}: at the end");
}

#[derive(Debug, Default)]
struct Shape {
    leaves: usize,
    internal: usize,
    entries: usize,
}

impl Shape {
    fn fill(&self) -> f64 {
        self.entries as f64 / (self.leaves * 64) as f64
    }
}

fn shape(tr: &Tree) -> Shape {
    let mut s = Shape::default();
    if let Some(root) = tr.root() {
        walk(tr, root, &mut s);
    }
    s
}

fn walk(tr: &Tree, r: &Arc<Ref>, s: &mut Shape) {
    let p = tr.page(r);
    if p.leaf() {
        s.leaves += 1;
        s.entries += p.len();
        return;
    }
    s.internal += 1;
    for kid in p.kids() {
        walk(tr, kid, s);
    }
}

fn id(n: u64) -> Vec<u8> {
    format!("{n:036x}").into_bytes()
}

fn ascending(n: usize) -> Vec<Vec<u8>> {
    (0..n as u64).map(id).collect()
}

fn random(n: usize, seed: i64) -> Vec<Vec<u8>> {
    let mut r = Rand::new(rand::new_source(seed));
    (0..n).map(|_| id(r.uint64())).collect()
}

fn groups(n: usize, size: usize, vary: bool, seed: i64) -> Vec<Vec<u8>> {
    let mut r = Rand::new(rand::new_source(seed));
    let mut out = Vec::with_capacity(n);
    let mut base = 0u64;
    while out.len() < n {
        let len = if vary {
            1 + r.intn(2 * size as i64 - 1) as usize
        } else {
            size
        };
        for p in r.perm(len) {
            out.push(id(base + p as u64));
        }
        base += len as u64;
    }
    out
}

fn build(keys: &[Vec<u8>], val: &[u8]) -> (Tree, Model) {
    let tok = Token::new();
    let mut tr = Tree::new(None).with_token(Some(&tok));
    let mut m = Model::new();
    for k in keys {
        tr = tr.put(k, val).0;
        m.insert(k.clone(), val.to_vec());
    }
    tok.freeze();
    (tr.with_token(None), m)
}

fn measured(name: &str, keys: &[Vec<u8>], val: &[u8]) -> Shape {
    let (tr, m) = build(keys, val);
    check(0, &tr, &m);
    let s = shape(&tr);
    assert_eq!(s.entries, m.len(), "{name}: entries");
    println!(
        "fill {name}: {} leaves, {} internal pages, {:.1} % of 64 entries",
        s.leaves,
        s.internal,
        100.0 * s.fill()
    );
    s
}

#[test]
fn ascending_keys_fill_three_quarters_of_each_leaf() {
    let _serial = crate::serial();
    let s = measured("ascending", &ascending(KEYS), b"");
    assert!(s.fill() >= 0.74, "ascending fill {:.3}", s.fill());
    assert!(s.leaves <= KEYS / 48 + 1, "ascending leaves {}", s.leaves);
}

#[test]
fn random_keys_share_full_leaves_with_a_neighbour() {
    let _serial = crate::serial();
    let s = measured("random", &random(KEYS, 7), b"");
    assert!(
        (340..=380).contains(&s.leaves),
        "random leaves {}, 361 with neighbours sharing, 448 without",
        s.leaves
    );
    assert!(s.fill() >= 0.8, "random fill {:.3}", s.fill());
}

#[test]
fn ascending_groups_in_random_order_stay_above_half_full() {
    let _serial = crate::serial();
    let cases = [
        (8, false, 0.74),
        (8, true, 0.70),
        (32, false, 0.55),
        (32, true, 0.55),
        (200, false, 0.55),
    ];
    let fills: Vec<(String, f64, f64)> = cases
        .into_iter()
        .map(|(size, vary, floor)| {
            let name = match vary {
                false => format!("groups of {size}"),
                true => format!("groups of 1 to {} keys", 2 * size - 1),
            };
            let s = measured(&name, &groups(KEYS, size, vary, 11), b"");
            (name, s.fill(), floor)
        })
        .collect();
    for (name, fill, floor) in fills {
        assert!(fill >= floor, "{name}: fill {fill:.3}");
    }
}

#[test]
fn large_values_split_by_bytes_on_the_right_edge() {
    let _serial = crate::serial();
    let val = vec![b'v'; 600];
    let s = measured("ascending, 600 B values", &ascending(4000), &val);
    let per_leaf = s.entries as f64 / s.leaves as f64;
    let bytes = per_leaf * (36.0 + 600.0);
    println!("fill ascending, 600 B values: {per_leaf:.2} entries per leaf, {bytes:.0} B of 8192");

    let r = measured("random, 600 B values", &random(4000, 5), &val);
    let random_per_leaf = r.entries as f64 / r.leaves as f64;
    println!("fill random, 600 B values: {random_per_leaf:.2} entries per leaf");

    assert!(bytes >= 5500.0, "600 B values: {bytes:.0} B per leaf");
}

#[test]
fn mixed_ascending_and_random_keys_read_back_in_order() {
    let _serial = crate::serial();
    let mut r = Rand::new(rand::new_source(21));
    let tok = Token::new();
    let mut tr = Tree::new(None).with_token(Some(&tok));
    let mut m = Model::new();
    let mut next = 1u64 << 60;
    for step in 0..6000usize {
        let k = match step % 10 {
            0..=5 => {
                next += 1 + r.intn(3) as u64;
                id(next)
            }
            6 | 7 => id(r.uint64() >> 4),
            _ => {
                let k = id(next - r.intn(40) as u64);
                tr = tr.delete(&k).0;
                m.remove(&k);
                continue;
            }
        };
        let v = vec![b'a' + (step % 26) as u8; step % 50];
        tr = tr.put(&k, &v).0;
        m.insert(k, v);
        if step % 500 == 499 {
            check(step, &tr, &m);
        }
    }
    tok.freeze();
    let tr = tr.with_token(None);
    check(6000, &tr, &m);
    assert_eq!(shape(&tr).entries, m.len());
}

#[derive(Debug, Default)]
struct Moves {
    ops: usize,
    splits: usize,
    joins: usize,
}

fn leaves(tr: &Tree) -> usize {
    shape(tr).leaves
}

fn queue(val: &[u8], start: usize, k: usize, cycles: usize) -> Moves {
    let tok = Token::new();
    let mut tr = Tree::new(None).with_token(Some(&tok));
    let mut m = Model::new();
    for i in 0..start as u64 {
        tr = tr.put(&id(i), val).0;
        m.insert(id(i), val.to_vec());
    }

    let mut mv = Moves::default();
    let mut top = start as u64;
    let mut before = leaves(&tr);
    for _ in 0..cycles {
        for _ in 0..k {
            top -= 1;
            tr = tr.delete(&id(top)).0;
            m.remove(&id(top));
            let now = leaves(&tr);
            mv.ops += 1;
            if now < before {
                mv.joins += 1;
            }
            before = now;
        }
        for _ in 0..k {
            tr = tr.put(&id(top), val).0;
            m.insert(id(top), val.to_vec());
            top += 1;
            let now = leaves(&tr);
            mv.ops += 1;
            if now > before {
                mv.splits += 1;
            }
            before = now;
        }
    }
    check(0, &tr, &m);
    mv
}

fn queue_totals(val: &[u8], start: usize, ks: std::ops::RangeInclusive<usize>) -> Moves {
    let mut total = Moves::default();
    for phase in 0..64 {
        for k in ks.clone() {
            let mv = queue(val, start + phase, k, 8);
            total.ops += mv.ops;
            total.splits += mv.splits;
            total.joins += mv.joins;
        }
    }
    total
}

#[test]
fn a_queue_at_the_end_does_not_split_and_merge_in_turn() {
    let _serial = crate::serial();
    let mv = queue_totals(b"", 1000, 1..=16);
    println!(
        "queue, small values: {} operations, {} splits, {} merges or removals",
        mv.ops, mv.splits, mv.joins
    );
    assert!(
        (mv.splits + mv.joins) * 1000 <= mv.ops,
        "small values: {} splits and {} merges for {} operations",
        mv.splits,
        mv.joins,
        mv.ops
    );

    let val = vec![b'v'; 600];
    let mv = queue_totals(&val, 200, 1..=4);
    println!(
        "queue, 600 B values: {} operations, {} splits, {} merges or removals",
        mv.ops, mv.splits, mv.joins
    );
    assert!(
        (mv.splits + mv.joins) * 50 <= mv.ops,
        "600 B values: {} splits and {} merges for {} operations",
        mv.splits,
        mv.joins,
        mv.ops
    );
}

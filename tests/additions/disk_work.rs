use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use elysiandb::ariane::{self, Engine, INDEX_SORT, IndexSpec, Options};
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::gocompat::rand::{self, Rand};
use elysiandb::journal;
use elysiandb::pagetree::{Ref, Token, Tree, encode};

use elysiandb::durable::Fs;

use crate::memfs::{MemFs, new_mem_fs};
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
            let n = p.len();
            let bytes = encode(Vec::new(), &p).map_or(0, |b| b.len());
            assert!(n <= 64, "{label}: a leaf holds {n} entries");
            assert!(
                n <= 2 || bytes <= 8192 + 4 + 4 * n,
                "{label}: a leaf of {n} entries takes {bytes} bytes"
            );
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

fn pending(bytes: i64, idle: bool) -> ariane::Pending {
    ariane::Pending { bytes, idle }
}

#[test]
fn every_entity_with_a_large_enough_queue_gets_a_pass() {
    let limit = 1600;
    let share = limit / ariane::BACKLOG_PASS_SHARE;
    let list = [
        pending(share, false),
        pending(share - 1, false),
        pending(1, true),
        pending(3 * share, false),
    ];
    let total: i64 = list.iter().map(|p| p.bytes).sum();
    assert_eq!(ariane::backlog_passes(&list, total, limit), vec![0, 2, 3]);
    assert!(ariane::backlog_passes(&[pending(share - 1, false)], share - 1, limit).is_empty());
}

#[test]
fn passes_continue_on_the_largest_queues_until_under_the_limit() {
    let limit = 1600;
    let share = limit / ariane::BACKLOG_PASS_SHARE;
    let list = [
        pending(share - 1, false),
        pending(share - 2, false),
        pending(share - 3, false),
    ];
    assert_eq!(ariane::backlog_passes(&list, limit, limit), vec![0]);
    assert_eq!(
        ariane::backlog_passes(&list, limit + share, limit),
        vec![0, 1]
    );
    assert!(ariane::backlog_passes(&list, limit - 1, limit).is_empty());
}

fn index_entries(snap: &ariane::Snapshot, spec: &IndexSpec) -> Vec<(Vec<u8>, u32)> {
    let view = snap
        .index(spec)
        .unwrap_or_else(|| panic!("the index is not ready"));
    let mut out = Vec::new();
    view.scan_prefix(b"", |k, seq| {
        out.push((k.to_vec(), seq));
        true
    });
    out
}

fn bulk(e: &Engine, entity: &[u8], start: usize, n: usize) {
    e.update(|tx| {
        tx.ensure_type(entity);
        for i in start..start + n {
            let mut d = Map::new();
            d.insert(
                "n".to_string(),
                Value::String(format!("{:016x}", i * 7919 % 1013)),
            );
            tx.put(
                entity,
                &key((i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)),
                &d,
            )?;
        }
        Ok(())
    })
    .unwrap_or_else(|err| panic!("{err}"));
}

#[test]
fn a_maintenance_checkpoint_writes_indexes_settled_and_ready() {
    let _serial = crate::serial();
    let tmp = TempDir::new();
    let spec = IndexSpec::new(INDEX_SORT, "n");
    let opts = Options {
        background: true,
        dirty_flush_bytes: 1 << 30,
        ..options(tmp.path())
    };
    let entities: [&[u8]; 2] = [b"x", b"y"];

    let e = ariane::open(opts.clone()).unwrap_or_else(|err| panic!("{err}"));
    for ent in entities {
        bulk(&e, ent, 0, 100);
        e.ensure_index(ent, &spec);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while e.indexed_snapshot(ent).index(&spec).is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "the index never became ready"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
    for ent in entities {
        bulk(&e, ent, 100, 400);
    }
    assert!(
        e.index_backlog_bytes() > 0,
        "bulk writes queue their index work"
    );
    e.settled_checkpoint(false)
        .unwrap_or_else(|err| panic!("{err}"));
    let want: Vec<Vec<(Vec<u8>, u32)>> = entities
        .iter()
        .map(|ent| index_entries(&e.indexed_snapshot(ent), &spec))
        .collect();
    for ent in entities {
        bulk(&e, ent, 500, 100);
    }
    let after: Vec<Vec<(Vec<u8>, u32)>> = entities
        .iter()
        .map(|ent| index_entries(&e.indexed_snapshot(ent), &spec))
        .collect();
    e.abandon();

    let e = ariane::open(opts).unwrap_or_else(|err| panic!("{err}"));
    for (i, ent) in entities.iter().enumerate() {
        let snap = e.snapshot(ent);
        assert!(
            !snap.index_dormant(&spec),
            "the index of {} is dormant after a crash",
            String::from_utf8_lossy(ent)
        );
        assert_eq!(want[i].len(), 500);
        let got = index_entries(&e.indexed_snapshot(ent), &spec);
        assert_eq!(got, after[i], "index after the crash and the replay");
    }
    e.abandon();
}

const CRASH_ROUNDS: usize = 6;
const CRASH_BATCH: usize = 70;

fn crash_options(dir: &Path, fs: &MemFs) -> Options {
    let fs: Arc<dyn Fs> = Arc::new(fs.clone());
    Options {
        folder: dir.to_path_buf(),
        shards: 4,
        durability: journal::Mode::Sync,
        segment_size: 16 << 10,
        page_cache_bytes: 16 << 10,
        page_segment_size: 32 << 10,
        cache_bytes: 8 << 10,
        dirty_flush_bytes: 1 << 30,
        background: true,
        fs: Some(fs),
        ..Options::default()
    }
}

#[derive(Clone, Default)]
struct Acked {
    docs: BTreeMap<Vec<u8>, String>,
    pending: BTreeMap<Vec<u8>, String>,
}

fn crash_workload(e: &Engine, l: &mut Acked) {
    let spec = IndexSpec::new(INDEX_SORT, "n");
    for round in 0..CRASH_ROUNDS {
        let mut batch = Vec::new();
        for i in 0..CRASH_BATCH {
            let n = round * CRASH_BATCH + i;
            let k = key((n as u64 % 300).wrapping_mul(0x9e37_79b9_7f4a_7c15));
            batch.push((k, format!("{:08x}", n * 7919 % 4093)));
        }
        batch.sort();
        batch.dedup_by(|a, b| a.0 == b.0);
        for (k, v) in &batch {
            l.pending.insert(k.clone(), v.clone());
        }
        let res = e.update(|tx| {
            tx.ensure_type(ENTITY);
            for (k, v) in &batch {
                let mut d = Map::new();
                d.insert("n".to_string(), Value::String(v.clone()));
                tx.put(ENTITY, k, &d)?;
            }
            Ok(())
        });
        if res.is_err() {
            return;
        }
        for (k, v) in batch {
            l.pending.remove(&k);
            l.docs.insert(k, v);
        }
        if round == 0 {
            e.ensure_index(ENTITY, &spec);
            let _ = e.indexed_snapshot(ENTITY);
        }
        if round % 2 == 1 && e.settled_checkpoint(false).is_err() {
            return;
        }
    }
}

fn check_acked(label: &str, e: &Engine, l: &Acked) {
    let spec = IndexSpec::new(INDEX_SORT, "n");
    let snap = e.indexed_snapshot(ENTITY);
    let mut by_seq: BTreeMap<u32, String> = BTreeMap::new();
    for (k, want) in &l.docs {
        let d = snap
            .get(k)
            .unwrap_or_else(|| panic!("{label}: acknowledged document missing"));
        let m = d.decode().unwrap_or_else(|err| panic!("{label}: {err}"));
        let got = m
            .get("n")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        assert!(
            got == *want || l.pending.get(k) == Some(&got),
            "{label}: document is {got}, acknowledged {want}"
        );
    }
    snap.ascend(0, |d| {
        let m = d.decode().unwrap_or_else(|err| panic!("{label}: {err}"));
        let n = m.get("n").and_then(Value::as_str).unwrap_or_default();
        by_seq.insert(d.seq(), n.to_string());
        true
    });
    assert!(
        !label.starts_with("clean") || snap.index(&spec).is_some(),
        "{label}: the index is not ready"
    );
    let Some(view) = snap.index(&spec) else {
        assert!(
            snap.index_dormant(&spec) || !snap.has_index(&spec),
            "{label}: the index is neither ready nor dormant"
        );
        return;
    };
    let mut seen = 0;
    view.scan_prefix(b"", |k, seq| {
        let n = by_seq
            .get(&seq)
            .unwrap_or_else(|| panic!("{label}: the index points to a missing document"));
        assert!(
            k.windows(n.len()).any(|w| w == n.as_bytes()),
            "{label}: the index key does not hold the document value"
        );
        seen += 1;
        true
    });
    assert_eq!(seen, by_seq.len(), "{label}: index entries");
}

fn crash_run(dir: &Path, crash_at: i64) -> (MemFs, Acked) {
    let fs = new_mem_fs();
    fs.set_crash_at(crash_at);
    let Ok(e) = ariane::open(crash_options(dir, &fs)) else {
        assert!(crash_at > 0, "the engine does not open");
        return (fs, Acked::default());
    };
    let mut l = Acked::default();
    let finished = AtomicBool::new(false);
    std::thread::scope(|sc| {
        let h = sc.spawn(|| {
            crash_workload(&e, &mut l);
            finished.store(true, Ordering::SeqCst);
        });
        while !finished.load(Ordering::SeqCst) {
            if fs.down().wait_timeout(std::time::Duration::from_millis(2)) {
                break;
            }
        }
        if !finished.load(Ordering::SeqCst) {
            e.abandon();
        }
        if let Err(payload) = h.join()
            && !fs.down().is_stopped()
        {
            std::panic::resume_unwind(payload);
        }
    });
    e.abandon();
    (fs, l)
}

fn reopen(label: &str, dir: &Path, image: &MemFs, l: &Acked) {
    let e = ariane::open(crash_options(dir, image))
        .unwrap_or_else(|err| panic!("{label}: cannot start after the crash: {err}"));
    check_acked(label, &e, l);
    e.abandon();
}

#[test]
fn crash_points_around_settled_checkpoints_keep_documents_and_indexes() {
    let _serial = crate::serial();
    let tmp = TempDir::new();
    let dir = tmp.path();
    let (clean, acked) = crash_run(dir, 0);
    assert_eq!(acked.docs.len(), 300);
    reopen("clean run", dir, &clean.after_process_crash(), &acked);
    let total = clean.ops();
    for crash_at in 1..=total {
        let (fs, l) = crash_run(dir, crash_at);
        reopen(
            &format!("power cut at operation {crash_at}/{total}"),
            dir,
            &fs.after_power_loss(),
            &l,
        );
        reopen(
            &format!("process crash at operation {crash_at}/{total}"),
            dir,
            &fs.after_process_crash(),
            &l,
        );
    }
}

fn count_wasteful(tr: &Tree, r: &Arc<Ref>, n: &mut (usize, usize)) {
    let p = tr.page(r);
    n.0 += 1;
    if p.wasteful() {
        n.1 += 1;
    }
    if !p.leaf() {
        for k in p.kids() {
            count_wasteful(tr, k, n);
        }
    }
}

fn wasteful(tr: &Tree) -> (usize, usize) {
    let mut n = (0, 0);
    if let Some(r) = tr.root() {
        count_wasteful(tr, r, &mut n);
    }
    n
}

#[test]
fn pages_left_by_a_batch_are_trimmed_when_it_is_frozen() {
    let _serial = crate::serial();
    let ops = workload(false, 21);
    let mut plain = Tree::new(None);
    for (i, k) in ops.iter().enumerate() {
        plain = plain.put(k, &(i as u32).to_be_bytes()).0;
    }

    let tok = Token::new();
    let mut batch = Tree::new(None).with_token(Some(&tok));
    for (i, k) in ops.iter().enumerate() {
        batch = batch.put(k, &(i as u32).to_be_bytes()).0;
    }
    let (pages, before) = wasteful(&batch);
    assert!(
        before * 4 > pages,
        "a batch grows its pages: {before} of {pages} hold spare room"
    );
    tok.freeze();
    let batch = batch.with_token(None);
    let (pages, after) = wasteful(&batch);
    assert_eq!(
        after, 0,
        "{after} of {pages} pages keep spare room after the freeze"
    );

    let mut keys: Vec<Vec<u8>> = ops.clone();
    keys.sort();
    keys.dedup();
    same_contents("trimmed", &plain, &batch, &keys);
}

#[test]
fn a_frozen_batch_keeps_pages_with_little_spare_room() {
    let _serial = crate::serial();
    let tok = Token::new();
    let mut tr = Tree::new(None).with_token(Some(&tok));
    for i in 0..33u64 {
        tr = tr.put(&key(i), b"v").0;
    }
    let root = tr.root().cloned().unwrap_or_else(|| panic!("empty tree"));
    let before = tr.page(&root).into_arc();
    let spare = before.wasteful();
    tok.freeze();
    let tr = tr.with_token(None);
    let after = tr.page(&root).into_arc();
    assert!(spare, "33 puts in one batch leave spare room");
    assert!(
        !Arc::ptr_eq(&before, &after),
        "a page with spare room is trimmed"
    );

    let tok = Token::new();
    let tr = tr.with_token(None).with_token(Some(&tok));
    let tr = tr.put(&key(1000), b"v").0;
    let root = tr.root().cloned().unwrap_or_else(|| panic!("empty tree"));
    let before = tr.page(&root).into_arc();
    assert!(!before.wasteful(), "one put leaves little spare room");
    tok.freeze();
    let after = tr.with_token(None).page(&root).into_arc();
    assert!(
        Arc::ptr_eq(&before, &after),
        "a page with little spare room is kept"
    );
}

#[derive(Default)]
struct Store {
    pages: elysiandb::sync::Mutex<(std::collections::HashMap<u64, Vec<u8>>, u64, usize)>,
    refs: elysiandb::sync::Mutex<Vec<Arc<Ref>>>,
}

impl Store {
    fn flush(&self, t: &Tree) {
        t.for_each_dirty(|r, p| {
            let b = encode(Vec::new(), p)?;
            let mut g = self.pages.lock();
            g.1 += 1;
            let id = g.1;
            let size = b.len() as u32;
            g.0.insert(id, b);
            drop(g);
            self.refs.lock().push(r.clone());
            r.persisted(id, size);
            Ok(())
        })
        .unwrap_or_else(|err| panic!("{err}"));
    }

    fn evict_leaves(&self) {
        for r in self.refs.lock().iter() {
            if r.resident().is_some_and(|p| p.leaf()) {
                r.evict();
            }
        }
    }

    fn loads(&self) -> usize {
        self.pages.lock().2
    }
}

impl elysiandb::pagetree::Loader for Store {
    fn load(
        &self,
        r: &Arc<Ref>,
    ) -> Result<Arc<elysiandb::pagetree::Page>, elysiandb::gocompat::errors::BoxError> {
        let b = {
            let mut g = self.pages.lock();
            g.2 += 1;
            g.0.get(&r.id()).cloned()
        };
        let b = b.unwrap_or_else(|| panic!("page {} is not stored", r.id()));
        let p = elysiandb::pagetree::decode(&b)
            .map_err(|e| Box::new(e) as elysiandb::gocompat::errors::BoxError)?;
        Ok(r.attach(Arc::new(p)))
    }
}

fn leaf_resident(tr: &Tree, k: &[u8]) -> bool {
    let Some(mut r) = tr.root().cloned() else {
        return true;
    };
    loop {
        let Some(p) = r.resident() else {
            return false;
        };
        if p.leaf() {
            return true;
        }
        let mut i = 0;
        while i + 1 < p.len() && p.key_at(i + 1) <= k {
            i += 1;
        }
        r = p.kids()[i].clone();
    }
}

#[test]
fn a_cold_neighbour_is_never_read_to_share_a_full_leaf() {
    let _serial = crate::serial();
    let store = Arc::new(Store::default());
    let ld: Arc<dyn elysiandb::pagetree::Loader> = store.clone();
    let mut r = Rand::new(rand::new_source(31));
    let mut tr = Tree::new(Some(ld));
    for _ in 0..4000 {
        tr = tr.put(&key(r.uint64()), b"v").0;
    }
    store.flush(&tr);

    let mut splits = 0;
    for round in 0..20 {
        store.evict_leaves();
        let tok = Token::new();
        let mut t = tr.with_token(Some(&tok));
        for _ in 0..50 {
            let k = key(r.uint64());
            let cold = !leaf_resident(&t, &k);
            let before = store.loads();
            let pages = shape_pages(&t);
            t = t.put(&k, b"v").0;
            let read = store.loads() - before;
            assert!(
                read <= usize::from(cold),
                "round {round}: {read} pages read for one put, the target leaf was cold: {cold}"
            );
            if shape_pages(&t) != pages {
                splits += 1;
            }
            check_separators(&format!("round {round}"), &t);
        }
        tok.freeze();
        tr = t.with_token(None);
        store.flush(&tr);
    }
    assert!(splits > 0, "the puts split or shared some leaves");
}

fn shape_pages(tr: &Tree) -> usize {
    fn walk(r: &Arc<Ref>) -> usize {
        let Some(p) = r.resident() else {
            return 1;
        };
        if p.leaf() {
            return 1;
        }
        1 + p.kids().iter().map(walk).sum::<usize>()
    }
    match tr.root() {
        None => 0,
        Some(r) => walk(r),
    }
}

#[test]
fn shared_leaves_keep_the_key_rule_and_the_contents() {
    let _serial = crate::serial();
    let mut r = Rand::new(rand::new_source(41));
    let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    let mut tr = Tree::new(None);
    let mut live: Vec<Vec<u8>> = Vec::new();
    for batch in 0..120 {
        let tok = Token::new();
        let mut t = tr.with_token(Some(&tok));
        for i in 0..50 {
            let label = format!("batch {batch}, op {i}");
            match r.intn(10) {
                0 if !live.is_empty() => {
                    let k = live.swap_remove(r.intn(live.len() as i64) as usize);
                    t = t.delete(&k).0;
                    model.remove(&k);
                }
                1 if !live.is_empty() => {
                    let k = live[r.intn(live.len() as i64) as usize].clone();
                    let v = vec![b'u'; 1 + r.intn(300) as usize];
                    t = t
                        .update(&k, |_| elysiandb::pagetree::UpsertOut::Replace(v.clone()))
                        .0;
                    model.insert(k, v);
                }
                2 => {
                    let k = key(r.uint64());
                    let v = vec![b'w'; 1 + r.intn(40) as usize];
                    t = t.upsert(&k, |_| elysiandb::pagetree::UpsertOut::Replace(v.clone()));
                    model.insert(k.clone(), v);
                    live.push(k);
                }
                3 => {
                    let k = key(r.uint64());
                    t = t.insert_new(&k, b"n").0;
                    model.insert(k.clone(), b"n".to_vec());
                    live.push(k);
                }
                _ => {
                    let k = key(r.uint64());
                    let v = vec![b'p'; 1 + r.intn(60) as usize];
                    t = t.put(&k, &v).0;
                    model.insert(k.clone(), v);
                    live.push(k);
                }
            }
            check_separators(&label, &t);
        }
        tok.freeze();
        tr = t.with_token(None);
        assert_eq!(tr.len(), model.len(), "batch {batch}: len");
        let mut i = 0;
        let keys: Vec<&Vec<u8>> = model.keys().collect();
        tr.scan(|k, v| {
            assert_eq!(k, keys[i].as_slice(), "batch {batch}: key {i}");
            assert_eq!(v, model[keys[i]].as_slice(), "batch {batch}: value {i}");
            i += 1;
            true
        });
        assert_eq!(i, model.len(), "batch {batch}: scanned");
        for (j, k) in keys.iter().enumerate().step_by(53) {
            assert_eq!(tr.rank(k), j, "batch {batch}: rank {j}");
        }
    }
}

#[test]
fn ascending_inserts_never_rewrite_a_written_leaf() {
    let _serial = crate::serial();
    let store = Arc::new(Store::default());
    let ld: Arc<dyn elysiandb::pagetree::Loader> = store.clone();
    let mut tr = Tree::new(Some(ld));
    let mut next = 0u64;
    for round in 0..400 {
        let tok = Token::new();
        let mut t = tr.with_token(Some(&tok));
        for _ in 0..10 {
            t = t.put(&key(next), &[b'a'; 20]).0;
            next += 1;
        }
        tok.freeze();
        tr = t.with_token(None);
        let mut leaves = 0;
        tr.for_each_dirty(|_, p| {
            if p.leaf() {
                leaves += 1;
            }
            Ok(())
        })
        .unwrap_or_else(|err| panic!("{err}"));
        assert!(
            leaves <= 2,
            "round {round}: {leaves} leaves rewritten by ascending puts"
        );
        store.flush(&tr);
    }
}

#[test]
fn shared_leaves_with_large_values_stay_within_the_page_size() {
    let _serial = crate::serial();
    let mut r = Rand::new(rand::new_source(43));
    let mut tr = Tree::new(None);
    let mut n = 0;
    for batch in 0..40 {
        let tok = Token::new();
        let mut t = tr.with_token(Some(&tok));
        for _ in 0..25 {
            let v = vec![b'l'; 150 + r.intn(150) as usize];
            t = t.put(&key(r.uint64()), &v).0;
            n += 1;
            check_separators(&format!("batch {batch}"), &t);
        }
        tok.freeze();
        tr = t.with_token(None);
    }
    assert_eq!(tr.len(), n);
}

type Dump = Vec<(Vec<u8>, u32, String)>;

fn dump(e: &Engine, ent: &[u8], spec: &IndexSpec) -> (Dump, Vec<(Vec<u8>, u32)>) {
    let snap = e.indexed_snapshot(ent);
    let mut docs = Vec::new();
    snap.ascend(0, |d| {
        let m = d.decode().unwrap_or_else(|err| panic!("{err}"));
        let n = m.get("n").and_then(Value::as_str).unwrap_or_default();
        docs.push((d.id().into_owned(), d.seq(), n.to_string()));
        true
    });
    (docs, index_entries(&snap, spec))
}

#[test]
fn files_written_by_every_change_read_back_the_same_keys_and_values() {
    let _serial = crate::serial();
    let tmp = TempDir::new();
    let spec = IndexSpec::new(INDEX_SORT, "n");
    let opts = Options {
        background: true,
        dirty_flush_bytes: 1 << 30,
        ..options(tmp.path())
    };
    let entities: [&[u8]; 2] = [b"r", b"s"];
    let e = ariane::open(opts.clone()).unwrap_or_else(|err| panic!("{err}"));
    for round in 0..12 {
        for ent in entities {
            bulk(&e, ent, round * 300, 300);
            if round == 0 {
                e.ensure_index(ent, &spec);
                let _ = e.indexed_snapshot(ent);
            }
        }
        if round % 4 == 3 {
            e.settled_checkpoint(false)
                .unwrap_or_else(|err| panic!("{err}"));
        }
    }
    let want: Vec<_> = entities.iter().map(|ent| dump(&e, ent, &spec)).collect();
    assert_eq!(want[0].0.len(), 3600);
    assert_eq!(want[0].1.len(), 3600);
    e.close().unwrap_or_else(|err| panic!("{err}"));

    let read = Options {
        background: false,
        ..opts
    };
    let e = ariane::open(read).unwrap_or_else(|err| panic!("{err}"));
    for (i, ent) in entities.iter().enumerate() {
        assert!(
            !e.snapshot(ent).index_dormant(&spec),
            "index ready after a clean close"
        );
        assert_eq!(dump(&e, ent, &spec), want[i], "contents read back");
    }
    e.abandon();
}

fn doc_bytes(v: &str) -> Vec<u8> {
    format!("{{\"n\":\"{v}\"}}").into_bytes()
}

#[test]
fn a_move_in_a_batch_that_already_wrote_leaves_the_ids_unchanged() {
    let _serial = crate::serial();
    let tmp = TempDir::new();
    let opts = options(tmp.path());
    let e = ariane::open(opts.clone()).unwrap_or_else(|err| panic!("{err}"));
    e.update(|tx| {
        tx.ensure_type(ENTITY);
        for i in 0..40u64 {
            let mut d = Map::new();
            d.insert("n".to_string(), Value::String(format!("old{i}")));
            tx.put(ENTITY, &key(i * 2), &d)?;
        }
        Ok(())
    })
    .unwrap_or_else(|err| panic!("{err}"));
    e.close().unwrap_or_else(|err| panic!("{err}"));

    let j = journal::open(
        &tmp.path().join(ariane::LOG_FOLDER),
        journal::Options {
            mode: journal::Mode::Sync,
            ..journal::Options::default()
        },
    )
    .unwrap_or_else(|err| panic!("{err}"));
    j.replay(journal::Position::default(), |_| Ok(()))
        .unwrap_or_else(|err| panic!("{err}"));
    let fresh = key(41);
    let ghost = key(43);
    let mut batch = vec![
        journal::Record {
            kind: journal::KIND_DOC_PUT,
            entity: ENTITY.to_vec(),
            key: fresh.clone(),
            value: doc_bytes("fresh"),
            ..journal::Record::default()
        },
        journal::Record {
            kind: journal::KIND_DOC_MOVE,
            entity: ENTITY.to_vec(),
            key: ghost.clone(),
            value: doc_bytes("ghost"),
            ..journal::Record::default()
        },
    ];
    j.start();
    j.append(&mut batch)
        .unwrap_or_else(|err| panic!("{err}"))
        .wait()
        .unwrap_or_else(|err| panic!("{err}"));
    j.close().unwrap_or_else(|err| panic!("{err}"));

    let e = ariane::open(opts).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(e.replayed_records(), 2, "the batch is replayed");
    let snap = e.snapshot(ENTITY);
    assert_eq!(snap.len(), 41);
    assert_eq!(snap.next_seq(), 41);
    assert!(
        snap.get(&fresh).is_some(),
        "the put of the batch is applied"
    );
    assert!(
        snap.get(&ghost).is_none(),
        "a move of an unknown id adds nothing"
    );

    e.update(|tx| {
        let mut d = Map::new();
        d.insert("n".to_string(), Value::String("later".to_string()));
        tx.put(ENTITY, &key(45), &d)
    })
    .unwrap_or_else(|err| panic!("{err}"));
    let snap = e.snapshot(ENTITY);
    assert!(
        snap.get(&ghost).is_none(),
        "no id points to a later document"
    );
    assert_eq!(snap.len(), 42);
    let mut ids = 0;
    snap.ascend(0, |d| {
        assert!(snap.get(&d.id()).is_some_and(|g| g.seq() == d.seq()));
        ids += 1;
        true
    });
    assert_eq!(ids, 42);
    e.close().unwrap_or_else(|err| panic!("{err}"));
}

#[test]
fn a_checkpoint_for_dirty_memory_does_not_wait_for_the_index_queues() {
    let _serial = crate::serial();
    let tmp = TempDir::new();
    let spec = IndexSpec::new(INDEX_SORT, "n");
    let opts = Options {
        background: true,
        dirty_flush_bytes: 1 << 30,
        ..options(tmp.path())
    };
    let e = ariane::open(opts.clone()).unwrap_or_else(|err| panic!("{err}"));
    bulk(&e, b"q", 0, 100);
    e.ensure_index(b"q", &spec);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while e.indexed_snapshot(b"q").index(&spec).is_none() {
        assert!(
            std::time::Instant::now() < deadline,
            "the index never became ready"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    bulk(&e, b"q", 100, 400);
    assert!(
        e.index_backlog_bytes() > 0,
        "bulk writes queue their index work"
    );
    e.settled_checkpoint(true)
        .unwrap_or_else(|err| panic!("{err}"));
    e.abandon();

    let read = Options {
        background: false,
        ..opts
    };
    let e = ariane::open(read).unwrap_or_else(|err| panic!("{err}"));
    assert!(
        e.snapshot(b"q").index_dormant(&spec),
        "the checkpoint for dirty memory wrote the index as lagging, without settling it"
    );
    assert_eq!(e.snapshot(b"q").len(), 500);
    e.abandon();
}

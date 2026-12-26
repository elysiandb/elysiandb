use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use elysiandb::gocompat::errors::{self, BoxError};
use elysiandb::pagetree::{self, Loader, Noted, Page, Pins, Ref, Token, Tree};
use elysiandb::sync::Mutex;

#[derive(Default)]
struct Inner {
    pages: HashMap<u64, Vec<u8>>,
    next: u64,
    refs: Vec<Arc<Ref>>,
    loads: usize,
}

#[derive(Default)]
struct Store {
    inner: Mutex<Inner>,
}

impl Store {
    fn new() -> Arc<Store> {
        let s = Store::default();
        s.inner.lock().next = 1;
        Arc::new(s)
    }

    fn flush(&self, t: &Tree) {
        let res = t.for_each_dirty(|r, p| {
            let b = pagetree::encode(Vec::new(), p)?;
            let mut g = self.inner.lock();
            let id = g.next;
            g.next += 1;
            let size = b.len() as u32;
            g.pages.insert(id, b);
            g.refs.push(r.clone());
            drop(g);
            r.persisted(id, size);
            Ok(())
        });
        if let Err(err) = res {
            panic!("{err}");
        }
    }

    fn evict_all(&self) {
        let refs = self.inner.lock().refs.clone();
        for r in refs {
            r.evict();
        }
    }

    fn loads(&self) -> usize {
        self.inner.lock().loads
    }

    fn patch(&self, id: u64, from: &[u8], to: &[u8]) {
        assert_eq!(from.len(), to.len());
        let mut g = self.inner.lock();
        let b = g
            .pages
            .get_mut(&id)
            .unwrap_or_else(|| panic!("page {id} is not stored"));
        let at = b
            .windows(from.len())
            .position(|w| w == from)
            .unwrap_or_else(|| panic!("the key is not in page {id}"));
        b[at..at + to.len()].copy_from_slice(to);
    }
}

impl Loader for Store {
    fn load(&self, r: &Arc<Ref>) -> Result<Arc<Page>, BoxError> {
        let b = {
            let mut g = self.inner.lock();
            g.loads += 1;
            g.pages.get(&r.id()).cloned()
        };
        let Some(b) = b else {
            return Err(errors::new(format!("page {} not found", r.id())));
        };
        let p = pagetree::decode(&b).map_err(|e| Box::new(e) as BoxError)?;
        self.inner.lock().refs.push(r.clone());
        Ok(r.attach(Arc::new(p)))
    }
}

fn loader(store: &Arc<Store>) -> Option<Arc<dyn Loader>> {
    let ld: Arc<dyn Loader> = store.clone();
    Some(ld)
}

fn key(i: usize) -> Vec<u8> {
    format!("k{i:07}").into_bytes()
}

fn val(i: usize, size: usize) -> Vec<u8> {
    let mut v = format!("v{i}-").into_bytes();
    v.resize(size, b'.');
    v
}

fn build(store: &Arc<Store>, keys: impl IntoIterator<Item = usize>, size: usize) -> Tree {
    let tok = Token::new();
    let mut t = Tree::new(loader(store)).with_token(Some(&tok));
    for i in keys {
        t = t.put(&key(i), &val(i, size)).0;
    }
    let t = t.with_token(None);
    store.flush(&t);
    store.evict_all();
    t
}

fn reopen(store: &Arc<Store>, t: &Tree) -> Tree {
    let root = t.root().unwrap_or_else(|| panic!("the tree is empty"));
    Tree::open(loader(store), Some(Ref::stored(root.id(), root.size())))
}

fn height(t: &Tree) -> usize {
    let Some(root) = t.root() else {
        return 0;
    };
    let mut h = 1;
    let mut p = t.page(root);
    while !p.leaf() {
        let kid = p.kids()[0].clone();
        p = t.page(&kid);
        h += 1;
    }
    h
}

fn stored(t: &Tree) -> Vec<u64> {
    let mut out = Vec::new();
    t.walk_stored(|id, _| out.push(id));
    out
}

fn contents(t: &Tree) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut out = Vec::new();
    t.scan(|k, v| {
        out.push((k.to_vec(), v.to_vec()));
        true
    });
    out
}

fn sub(t: &Tree, r: &Arc<Ref>) -> Tree {
    Tree::open(t.loader().cloned(), Some(r.clone()))
}

fn same_shape(label: &str, o: &Tree, a: &Tree, b: &Tree) {
    same_lineage(label, o, a, o, b);
}

fn same_lineage(label: &str, oa: &Tree, a: &Tree, ob: &Tree, b: &Tree) {
    match (oa.root(), a.root(), ob.root(), b.root()) {
        (Some(roa), Some(ra), Some(rob), Some(rb)) => {
            same_at(label, [oa, a, ob, b], [roa, ra, rob, rb])
        }
        (None, None, None, None) => {}
        _ => panic!("{label}: the trees do not have the same roots"),
    }
}

fn kept(x: &Arc<Ref>, y: &Arc<Ref>) -> bool {
    Arc::ptr_eq(x, y) || (x.id() != 0 && x.id() == y.id())
}

fn same_at(label: &str, t: [&Tree; 4], r: [&Arc<Ref>; 4]) {
    let kept_a = kept(r[0], r[1]);
    let kept_b = kept(r[2], r[3]);
    assert_eq!(
        kept_a,
        kept_b,
        "{label}: page {} is rewritten by one walk only (full: {}, restricted: {})",
        r[0].id(),
        !kept_a,
        !kept_b
    );
    assert_eq!(
        r[0].id(),
        r[2].id(),
        "{label}: the walks started from different pages"
    );
    if kept_a {
        return;
    }
    assert!(
        r[1].id() == 0 && r[3].id() == 0,
        "{label}: a rewritten page is not a new page"
    );

    let p: Vec<_> = (0..4).map(|i| t[i].page(r[i])).collect();
    for q in &p[1..] {
        assert_eq!(q.leaf(), p[0].leaf(), "{label}: a page kind changed");
        assert_eq!(q.total(), p[0].total(), "{label}: a count changed");
    }
    if p[0].leaf() {
        let want = contents(&sub(t[0], r[0]));
        for i in 1..4 {
            assert!(
                contents(&sub(t[i], r[i])) == want,
                "{label}: a copy differs"
            );
        }
        return;
    }
    let n = p[0].kids().len();
    for q in &p[1..] {
        assert_eq!(q.kids().len(), n, "{label}: kids differ");
    }
    let kids: Vec<[Arc<Ref>; 4]> = (0..n)
        .map(|j| std::array::from_fn(|i| p[i].kids()[j].clone()))
        .collect();
    drop(p);
    for k in &kids {
        same_at(label, t, [&k[0], &k[1], &k[2], &k[3]]);
    }
}

fn restricted(store: &Store, t: &Tree, noted: &mut Noted, limit: usize) -> (Tree, usize, usize) {
    let mut pins = Pins::default();
    t.pin_nodes(noted, &mut pins);
    let picked = t.pin_victims(noted, limit, &mut pins);
    store.evict_all();
    let before = store.loads();
    let tok = Token::new();
    let (out, moved) = t.with_token(Some(&tok)).relocate_noted(noted, &pins);
    assert_eq!(store.loads(), before, "pages were read during the walk");
    (out.with_token(None), moved, picked)
}

fn full(t: &Tree, victims: &HashSet<u64>, limit: usize) -> (Tree, usize) {
    let tok = Token::new();
    let (out, moved) = t
        .with_token(Some(&tok))
        .relocate(|id| victims.contains(&id), limit);
    (out.with_token(None), moved)
}

fn every(ids: &[u64], step: usize) -> HashSet<u64> {
    ids.iter().step_by(step).copied().collect()
}

fn equal_on_a_calm_tree(label: &str, store: &Arc<Store>, t: &Tree, victims: &HashSet<u64>) {
    for limit in [1, 7, 256, 1 << 30] {
        let label = format!("{label}, batches of {limit}");
        let mut noted = t.preload(|id| victims.contains(&id));
        let (mut a, mut b) = (t.clone(), t.clone());
        let mut batches = 0;
        loop {
            let (nb, moved_b, picked) = restricted(store, &b, &mut noted, limit);
            let (na, moved_a) = full(&a, victims, limit);
            assert_eq!(moved_a, moved_b, "{label}: moved pages differ");
            same_lineage(&label, &a, &na, &b, &nb);
            a = na;
            b = nb;
            batches += 1;
            if picked < limit {
                break;
            }
            assert!(
                batches <= victims.len() / limit + 1,
                "{label}: too many batches"
            );
        }
        assert!(contents(&b) == contents(t), "{label}: the data changed");
        for id in stored(&b) {
            assert!(
                !victims.contains(&id),
                "{label}: page {id} is still referenced"
            );
        }
    }
}

#[test]
fn a_single_leaf_tree_relocates_like_the_full_walk() {
    let store = Store::new();
    let t = build(&store, 0..10, 16);
    assert_eq!(height(&t), 1);
    let victims: HashSet<u64> = stored(&t).into_iter().collect();
    equal_on_a_calm_tree("single leaf", &store, &t, &victims);
}

#[test]
fn a_two_level_tree_relocates_like_the_full_walk() {
    let store = Store::new();
    let t = build(&store, 0..500, 16);
    assert_eq!(height(&t), 2);
    let ids = stored(&t);
    equal_on_a_calm_tree("two levels, every page", &store, &t, &every(&ids, 1));
    equal_on_a_calm_tree("two levels, one in three", &store, &t, &every(&ids, 3));
    let root: HashSet<u64> = [ids[0]].into_iter().collect();
    equal_on_a_calm_tree("two levels, the root", &store, &t, &root);
}

#[test]
fn a_four_level_tree_relocates_like_the_full_walk() {
    let store = Store::new();
    let t = build(&store, (0..24_000).map(|i| (i * 7919) % 24_000), 900);
    assert!(height(&t) >= 4, "the tree has {} levels", height(&t));
    let ids = stored(&t);
    equal_on_a_calm_tree("four levels, one in five", &store, &t, &every(&ids, 5));
    let few: HashSet<u64> = ids.iter().skip(100).step_by(997).copied().collect();
    equal_on_a_calm_tree("four levels, a few", &store, &t, &few);
}

#[test]
fn a_tree_read_back_from_the_store_relocates_like_the_full_walk() {
    let store = Store::new();
    let t = build(&store, 0..6_000, 300);
    let t = reopen(&store, &t);
    let ids = stored(&t);
    equal_on_a_calm_tree("read back", &store, &t, &every(&ids, 4));
}

#[test]
fn the_restricted_walk_reads_no_page_when_the_ancestors_are_pinned() {
    let store = Store::new();
    let t = reopen(&store, &build(&store, 0..6_000, 300));
    let ids = stored(&t);
    let victims = every(&ids, 9);
    let mut noted = t.preload(|id| victims.contains(&id));
    let mut pins = Pins::default();
    t.pin_nodes(&noted, &mut pins);
    t.pin_victims(&mut noted, 1 << 30, &mut pins);
    store.evict_all();
    let before = store.loads();
    let tok = Token::new();
    let (out, moved) = t.with_token(Some(&tok)).relocate_noted(&noted, &pins);
    assert_eq!(store.loads(), before, "pages were read during the walk");
    assert_eq!(pins.cold_reads(), 0, "a read from the store was counted");
    assert_eq!(moved, victims.len());
    drop(pins);
    let out = out.with_token(None);
    assert!(contents(&out) == contents(&t));
}

#[test]
fn a_tree_without_a_batch_victim_is_not_read() {
    let store = Store::new();
    let t = reopen(&store, &build(&store, 0..2_000, 300));
    let mut noted = t.preload(|_| false);
    let mut pins = Pins::default();
    t.pin_nodes(&noted, &mut pins);
    assert_eq!(t.pin_victims(&mut noted, 256, &mut pins), 0);
    store.evict_all();
    let before = store.loads();
    let (out, moved) = t.relocate_noted(&noted, &pins);
    assert_eq!(moved, 0);
    assert_eq!(store.loads(), before, "a tree without victims was read");
    assert!(out.equal(&t));
}

fn after_writes(
    label: &str,
    store: &Arc<Store>,
    t: &Tree,
    victims: &HashSet<u64>,
    write: impl Fn(Tree) -> Tree,
) {
    let mut noted = t.preload(|id| victims.contains(&id));
    let mut pins = Pins::default();
    t.pin_nodes(&noted, &mut pins);
    let picked = t.pin_victims(&mut noted, 1 << 30, &mut pins);
    assert_eq!(picked, victims.len());

    let tok = Token::new();
    let w = write(t.with_token(Some(&tok))).with_token(None);
    store.evict_all();

    let before = store.loads();
    let tok = Token::new();
    let (b, moved_b) = w.with_token(Some(&tok)).relocate_noted(&noted, &pins);
    let b = b.with_token(None);
    assert_eq!(
        store.loads(),
        before,
        "{label}: pages were read during the walk"
    );
    drop(pins);

    let (a, moved_a) = full(&w, victims, 1 << 30);
    assert_eq!(moved_a, moved_b, "{label}: moved pages differ");
    same_shape(label, &w, &a, &b);
    assert!(contents(&b) == contents(&w), "{label}: the data changed");
    for id in stored(&b) {
        assert!(
            !victims.contains(&id),
            "{label}: page {id} is still referenced"
        );
    }
}

type Write = Box<dyn Fn(Tree) -> Tree>;

#[test]
fn writes_after_the_preload_keep_the_same_rewritten_parents() {
    let n = 6_000;
    let size = 300;
    let cases: Vec<(&str, Write)> = vec![
        (
            "edge splits",
            Box::new(move |mut t: Tree| {
                for i in n..n + 400 {
                    t = t.put(&key(i), &val(i, size)).0;
                }
                t
            }),
        ),
        (
            "inner splits",
            Box::new(move |mut t: Tree| {
                for i in (0..n).step_by(40) {
                    let mut k = key(i);
                    k.push(b'x');
                    t = t.put(&k, &val(i, size)).0;
                }
                t
            }),
        ),
        (
            "merges on the right edge",
            Box::new(move |mut t: Tree| {
                for i in (n - 900..n).rev() {
                    t = t.delete(&key(i)).0;
                }
                t
            }),
        ),
        (
            "smallest keys deleted",
            Box::new(move |mut t: Tree| {
                for i in 0..120 {
                    t = t.delete(&key(i)).0;
                }
                t
            }),
        ),
        (
            "first key of every page deleted",
            Box::new(move |mut t: Tree| {
                for i in (0..n).step_by(13) {
                    t = t.delete(&key(i)).0;
                }
                t
            }),
        ),
        (
            "values rewritten",
            Box::new(move |mut t: Tree| {
                for i in (0..n).step_by(17) {
                    t = t.put(&key(i), &val(i + 1, size)).0;
                }
                t
            }),
        ),
    ];
    for (label, write) in cases {
        for step in [1, 3] {
            let store = Store::new();
            let t = reopen(&store, &build(&store, 0..n, size));
            let victims = every(&stored(&t), step);
            after_writes(
                &format!("{label}, one in {step}"),
                &store,
                &t,
                &victims,
                &write,
            );
        }
    }
}

#[test]
fn a_stale_separator_still_finds_the_victim() {
    let store = Store::new();
    let t = reopen(&store, &build(&store, 0..4_000, 300));
    assert!(height(&t) >= 3);

    let root = t.root().cloned().unwrap_or_else(|| panic!("empty tree"));
    let parent = t.page(&root).kids()[1].clone();
    let (target, first, second) = {
        let p = t.page(&parent);
        let target = p.kids()[2].clone();
        let mut keys = Vec::new();
        sub(&t, &target).scan(|k, _| {
            keys.push(k.to_vec());
            keys.len() < 2
        });
        (target, keys[0].clone(), keys[1].clone())
    };
    store.patch(parent.id(), &first, &second);
    store.evict_all();
    let t = reopen(&store, &t);

    let victims: HashSet<u64> = [target.id()].into_iter().collect();
    let mut noted = t.preload(|id| victims.contains(&id));
    let mut pins = Pins::default();
    t.pin_nodes(&noted, &mut pins);
    t.pin_victims(&mut noted, 256, &mut pins);
    let tok = Token::new();
    let (b, moved) = t.with_token(Some(&tok)).relocate_noted(&noted, &pins);
    assert_eq!(
        moved, 1,
        "the victim behind a stale separator was not found"
    );
    let b = b.with_token(None);
    let (a, _) = full(&t, &victims, 1 << 30);
    same_shape("stale separator", &t, &a, &b);
}

#[test]
fn batches_end_when_the_queue_is_empty() {
    let store = Store::new();
    let t = reopen(&store, &build(&store, 0..6_000, 300));
    let victims = every(&stored(&t), 2);
    let mut noted = t.preload(|id| victims.contains(&id));
    let mut counts = BTreeMap::new();
    let mut cur = t.clone();
    let mut batches = 0;
    loop {
        let (next, moved, picked) = restricted(&store, &cur, &mut noted, 50);
        counts.insert(batches, (moved, picked));
        cur = next;
        batches += 1;
        if picked < 50 {
            break;
        }
    }
    assert_eq!(batches, victims.len() / 50 + 1, "{counts:?}");
    let moved: usize = counts.values().map(|(m, _)| m).sum();
    assert_eq!(moved, victims.len());
}

#[test]
fn a_root_collapsed_to_a_page_without_victims_is_not_read() {
    let store = Store::new();
    let t = reopen(&store, &build(&store, 0..4_000, 16));
    let root = t.root().cloned().unwrap_or_else(|| panic!("empty tree"));
    let kids = t.page(&root).kids().to_vec();
    assert_eq!(kids.len(), 2, "the root has {} kids", kids.len());

    let mut gone = Vec::new();
    sub(&t, &kids[1]).scan(|k, _| {
        gone.push(k.to_vec());
        true
    });
    let mut right = Vec::new();
    sub(&t, &kids[1]).walk_stored(|id, _| right.push(id));
    let victims: HashSet<u64> = right.into_iter().collect();

    let mut noted = t.preload(|id| victims.contains(&id));
    let mut pins = Pins::default();
    t.pin_nodes(&noted, &mut pins);
    assert_eq!(t.pin_victims(&mut noted, 1 << 30, &mut pins), victims.len());

    let tok = Token::new();
    let mut w = t.with_token(Some(&tok));
    for k in gone.iter().rev() {
        w = w.delete(k).0;
    }
    let w = w.with_token(None);
    let top = w.root().cloned().unwrap_or_else(|| panic!("empty tree"));
    assert!(top.id() != 0, "the root was rewritten");
    assert!(!Arc::ptr_eq(&top, &root), "the root did not collapse");

    store.evict_all();
    let before = store.loads();
    let (out, moved) = w.relocate_noted(&noted, &pins);
    assert_eq!(moved, 0);
    assert_eq!(store.loads(), before, "a page without victims was read");
    assert!(out.equal(&w));
}

#[test]
fn a_second_batch_walks_only_its_own_targets() {
    let store = Store::new();
    let t = reopen(&store, &build(&store, 0..24_000, 300));
    let h = height(&t);
    assert!(h >= 3, "the tree has {h} levels");
    let victims = every(&stored(&t), 3);
    let batch = 50;
    assert!(victims.len() > 2 * batch);
    let mut noted = t.preload(|id| victims.contains(&id));

    let mut cur = t.clone();
    for round in 0..2 {
        let mut pins = Pins::default();
        cur.pin_nodes(&noted, &mut pins);
        assert_eq!(cur.pin_victims(&mut noted, batch, &mut pins), batch);
        let tok = Token::new();
        let (next, moved, walk) = cur
            .with_token(Some(&tok))
            .relocate_noted_walk(&noted, &pins);
        assert_eq!(moved, batch, "round {round}: moved {moved} pages");
        assert_eq!(
            walk.targets, batch,
            "round {round}: {} targets were examined for a batch of {batch}",
            walk.targets
        );
        assert!(
            walk.nodes <= batch * h,
            "round {round}: {} pages were visited for {batch} paths of at most {h} pages",
            walk.nodes
        );
        assert!(
            walk.examined <= batch * h,
            "round {round}: targets were examined {} times for {batch} paths of at most {h} pages",
            walk.examined
        );
        cur = next.with_token(None);
    }
}

#[test]
fn reads_of_unpinned_ancestors_are_counted() {
    let store = Store::new();
    let t = reopen(&store, &build(&store, 0..6_000, 300));
    let victims = every(&stored(&t), 9);
    let mut noted = t.preload(|id| victims.contains(&id));
    let mut pins = Pins::default();
    t.pin_victims(&mut noted, 1 << 30, &mut pins);
    store.evict_all();
    let before = store.loads();
    let tok = Token::new();
    let (_, moved) = t.with_token(Some(&tok)).relocate_noted(&noted, &pins);
    let loads = store.loads() - before;
    assert_eq!(moved, victims.len());
    assert!(loads > 0, "no ancestor was read");
    assert_eq!(
        pins.cold_reads(),
        loads,
        "the reads under the walk are miscounted"
    );

    let before = store.loads();
    let tok = Token::new();
    let (_, moved) = t.with_token(Some(&tok)).relocate_noted(&noted, &pins);
    assert_eq!(moved, victims.len());
    assert_eq!(store.loads(), before, "the ancestors were read again");
    assert_eq!(
        pins.cold_reads(),
        loads,
        "a page in memory was counted as read"
    );
}

#[test]
fn a_list_kept_across_a_flush_still_moves_its_pages() {
    let store = Store::new();
    let t = reopen(&store, &build(&store, (0..12_000).step_by(2), 300));
    let victims = every(&stored(&t), 3);
    let mut noted = t.preload(|id| victims.contains(&id));

    let tok = Token::new();
    let mut w = t.with_token(Some(&tok));
    for i in (0..12_000).step_by(1_000) {
        w = w.put(&key(i), &val(i, 301)).0;
    }
    for i in (2_000..3_000).step_by(2) {
        w = w.delete(&key(i)).0;
    }
    for i in (7_001..8_000).step_by(2) {
        w = w.put(&key(i), &val(i, 300)).0;
    }
    let w = w.with_token(None);
    store.flush(&w);
    let live = stored(&w)
        .into_iter()
        .filter(|id| victims.contains(id))
        .count();
    assert!(live > 0 && live < victims.len(), "{live} victims are left");

    noted.carry();
    let mut pins = Pins::default();
    assert_eq!(w.pin_victims(&mut noted, 1 << 30, &mut pins), victims.len());
    store.evict_all();
    let before = store.loads();
    let tok = Token::new();
    let (out, moved) = w.with_token(Some(&tok)).relocate_noted(&noted, &pins);
    assert_eq!(store.loads(), before, "pages were read during the walk");
    assert_eq!(pins.cold_reads(), 0, "a read from the store was counted");
    assert_eq!(moved, live);
    let out = out.with_token(None);
    assert!(contents(&out) == contents(&w), "the data changed");
    assert!(stored(&out).iter().all(|id| !victims.contains(id)));
}

use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use elysiandb::backup;
use elysiandb::configuration::Config;
use elysiandb::durable;
use elysiandb::globals;
use elysiandb::gocompat::errors::{self, BoxError};
use elysiandb::gocompat::time::Time;
use elysiandb::memory;
use elysiandb::pagetree::{self, Loader, Page, Ref, Token, Tree, UpsertOut};
use elysiandb::storage;
use elysiandb::sync::Mutex;
use elysiandb::transport::http::observe;

use crate::tempdir::TempDir;

const SETTLE_TRIES: usize = 100;
const EVICT_TIME: Duration = Duration::from_millis(1500);

fn settled() -> i64 {
    let mut last = memory::allocated();
    for _ in 0..SETTLE_TRIES {
        thread::sleep(Duration::from_millis(20));
        let now = memory::allocated();
        if now == last {
            return now;
        }
        last = now;
    }

    last
}

fn encoded(p: &Page) -> Option<Vec<u8>> {
    pagetree::encode(Vec::new(), p).ok()
}

#[test]
fn test_a_page_held_by_a_reader_is_copied_when_the_batch_changes_it() {
    let _serial = crate::serial();
    let tok = Token::new();
    let mut w = Tree::new(None).with_token(Some(&tok));
    for i in 0..20 {
        w = w.put(format!("c{i:03}").as_bytes(), b"old").0;
    }
    if let Err(err) = w.for_each_dirty(|_, _| Ok(())) {
        panic!("{err}");
    }

    let Some(root) = w.root().cloned() else {
        unreachable!()
    };
    let held = w.page(&root);
    let before = encoded(&held);

    w = w.put(b"c005", b"new").0;
    w = w.put(b"c100", b"added").0;

    assert_eq!(
        encoded(&held),
        before,
        "the batch changed a page a reader holds"
    );
    assert_eq!(w.get(b"c005").as_deref(), Some(&b"new"[..]));
    assert_eq!(w.get(b"c100").as_deref(), Some(&b"added"[..]));
    assert_eq!(w.len(), 21);
    drop(held);

    w = w.put(b"c006", b"again").0;
    tok.freeze();
    assert_eq!(w.get(b"c006").as_deref(), Some(&b"again"[..]));
    assert_eq!(w.get(b"c005").as_deref(), Some(&b"new"[..]));
}

fn value_of(i: usize) -> Vec<u8> {
    format!("value-{i:08}-").repeat(5).into_bytes()
}

#[test]
fn test_pages_read_while_they_are_evicted_and_reloaded() {
    let _serial = crate::serial();
    const KEYS: usize = 20000;
    let dir = TempDir::new();
    let store = match durable::open_page_store(None, dir.path(), 1 << 30, 0) {
        Ok(store) => store,
        Err(e) => panic!("{e}"),
    };

    let tok = Token::new();
    let ld: Arc<dyn Loader> = store.clone();
    let mut tree = Tree::new(Some(ld)).with_token(Some(&tok));
    for i in 0..KEYS {
        tree = tree.put(format!("key-{i:08}").as_bytes(), &value_of(i)).0;
    }
    tok.freeze();
    let tree = tree.with_token(None);
    if let Err(e) = store.flush_tree(&tree) {
        panic!("{e}");
    }
    if let Err(e) = store.sync() {
        panic!("{e}");
    }

    let loads = store.stats().loads;
    let stop = Arc::new(AtomicBool::new(false));
    let wrong = Arc::new(AtomicUsize::new(0));
    let mut threads = Vec::new();
    for t in 0..4usize {
        let (tree, stop, wrong) = (tree.clone(), stop.clone(), wrong.clone());
        threads.push(thread::spawn(move || {
            let mut x = 0x9e37_79b9_u64.wrapping_mul(t as u64 + 1);
            while !stop.load(Ordering::Relaxed) {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                let i = (x % KEYS as u64) as usize;
                if tree.get(format!("key-{i:08}").as_bytes()).as_deref() != Some(&value_of(i)[..]) {
                    wrong.fetch_add(1, Ordering::Relaxed);
                }
                let mut next = i;
                tree.ascend_from(format!("key-{i:08}").as_bytes(), |k, v| {
                    if k != format!("key-{next:08}").as_bytes() || v != value_of(next) {
                        wrong.fetch_add(1, Ordering::Relaxed);
                        return false;
                    }
                    next += 1;
                    next < i + 50
                });
            }
        }));
    }
    let evicting = store.clone();
    let estop = stop.clone();
    threads.push(thread::spawn(move || {
        while !estop.load(Ordering::Relaxed) {
            evicting.set_limit(1);
            evicting.set_limit(1 << 30);
            evicting.sweep();
        }
    }));

    thread::sleep(EVICT_TIME);
    stop.store(true, Ordering::Relaxed);
    for t in threads {
        if t.join().is_err() {
            panic!("a thread of the test panicked");
        }
    }

    assert_eq!(
        wrong.load(Ordering::Relaxed),
        0,
        "readers saw wrong documents"
    );
    assert!(
        store.stats().loads > loads,
        "no page was evicted and read back during the test"
    );
    for i in (0..KEYS).step_by(331) {
        assert_eq!(
            tree.get(format!("key-{i:08}").as_bytes()).as_deref(),
            Some(&value_of(i)[..]),
            "key {i} reads back wrong"
        );
    }
}

fn written_tree(store: &Arc<durable::PageStore>, prefix: &str, keys: usize) -> Tree {
    let tok = Token::new();
    let ld: Arc<dyn Loader> = store.clone();
    let mut tree = Tree::new(Some(ld)).with_token(Some(&tok));
    for i in 0..keys {
        tree = tree
            .put(format!("{prefix}-{i:08}").as_bytes(), &value_of(i))
            .0;
    }
    tok.freeze();
    let tree = tree.with_token(None);
    if let Err(e) = store.flush_tree(&tree) {
        panic!("{e}");
    }
    if let Err(e) = store.sync() {
        panic!("{e}");
    }
    tree
}

#[test]
fn test_a_sweep_of_a_large_cache_keeps_live_pages_and_lets_readers_through() {
    let _serial = crate::serial();
    const KEYS: usize = 60000;
    let dir = TempDir::new();
    let store = match durable::open_page_store(None, dir.path(), 1 << 30, 0) {
        Ok(store) => store,
        Err(e) => panic!("{e}"),
    };

    let kept = written_tree(&store, "kept", KEYS);
    let kept_bytes = store.stats().resident;
    let dropped = written_tree(&store, "dropped", KEYS);
    assert!(store.stats().resident > kept_bytes);
    drop(dropped);

    let stop = Arc::new(AtomicBool::new(false));
    let wrong = Arc::new(AtomicUsize::new(0));
    let reads = Arc::new(AtomicUsize::new(0));
    let reader = {
        let (tree, stop, wrong, reads) = (kept.clone(), stop.clone(), wrong.clone(), reads.clone());
        thread::spawn(move || {
            let mut i = 0usize;
            while !stop.load(Ordering::Relaxed) {
                if tree.get(format!("kept-{i:08}").as_bytes()).as_deref() != Some(&value_of(i)[..])
                {
                    wrong.fetch_add(1, Ordering::Relaxed);
                }
                reads.fetch_add(1, Ordering::Relaxed);
                i = (i + 7919) % KEYS;
            }
        })
    };

    store.sweep();
    while reads.load(Ordering::Relaxed) == 0 {
        thread::yield_now();
    }
    stop.store(true, Ordering::Relaxed);
    if reader.join().is_err() {
        panic!("the reader panicked");
    }

    assert_eq!(
        wrong.load(Ordering::Relaxed),
        0,
        "a reader saw a wrong value"
    );
    assert_eq!(
        store.stats().resident,
        kept_bytes,
        "the sweep did not release exactly the dropped pages"
    );
    for i in (0..KEYS).step_by(997) {
        assert_eq!(
            kept.get(format!("kept-{i:08}").as_bytes()).as_deref(),
            Some(&value_of(i)[..]),
            "key {i} reads back wrong"
        );
    }
}

#[test]
fn test_the_page_cache_counter_matches_its_entries_after_a_load() {
    let _serial = crate::serial();
    const KEYS: usize = 20000;
    let dir = TempDir::new();
    let store = match durable::open_page_store(None, dir.path(), 1 << 30, 0) {
        Ok(store) => store,
        Err(e) => panic!("{e}"),
    };
    let base = written_tree(&store, "key", KEYS);

    let stop = Arc::new(AtomicBool::new(false));
    let wrong = Arc::new(AtomicUsize::new(0));
    let mut threads = Vec::new();
    for t in 0..3usize {
        let (tree, stop, wrong) = (base.clone(), stop.clone(), wrong.clone());
        threads.push(thread::spawn(move || {
            let mut i = t * 1013;
            while !stop.load(Ordering::Relaxed) {
                i = (i + 7919) % KEYS;
                if tree.get(format!("key-{i:08}").as_bytes()).as_deref() != Some(&value_of(i)[..]) {
                    wrong.fetch_add(1, Ordering::Relaxed);
                }
            }
        }));
    }
    {
        let (store, base, stop) = (store.clone(), base.clone(), stop.clone());
        threads.push(thread::spawn(move || {
            let mut round = 0usize;
            while !stop.load(Ordering::Relaxed) {
                let tok = Token::new();
                let mut tree = base.with_token(Some(&tok));
                for i in (round % 97..KEYS).step_by(97) {
                    tree = tree.put(format!("key-{i:08}").as_bytes(), &value_of(i)).0;
                }
                tok.freeze();
                let tree = tree.with_token(None);
                if let Err(e) = store.flush_tree(&tree) {
                    panic!("{e}");
                }
                if let Err(e) = store.sync() {
                    panic!("{e}");
                }
                round += 1;
            }
        }));
    }
    {
        let (store, stop) = (store.clone(), stop.clone());
        threads.push(thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                store.set_limit(64 << 10);
                store.set_limit(1 << 30);
                store.sweep();
            }
        }));
    }

    thread::sleep(EVICT_TIME);
    stop.store(true, Ordering::Relaxed);
    for t in threads {
        if t.join().is_err() {
            panic!("a thread of the test panicked");
        }
    }

    assert_eq!(
        wrong.load(Ordering::Relaxed),
        0,
        "a reader saw a wrong value"
    );
    assert_eq!(
        store.stats().resident,
        store.ring_bytes(),
        "the cache counter differs from its entries"
    );
    store.sweep();
    assert_eq!(
        store.stats().resident,
        store.ring_bytes(),
        "the cache counter differs from its entries after a sweep"
    );
}

#[test]
fn test_a_dropped_tree_is_freed_after_a_drain() {
    let _serial = crate::serial();
    const KEYS: usize = 200_000;
    let base = settled();

    let keys: Vec<Vec<u8>> = (0..KEYS)
        .map(|i| format!("doc-{i:08}").into_bytes())
        .collect();
    let vals: Vec<Vec<u8>> = (0..KEYS).map(|i| vec![(i % 251) as u8; 200]).collect();
    let tree = Tree::from_sorted(None, &keys, Some(&vals));
    drop(keys);
    drop(vals);
    let grown = memory::allocated() - base;
    assert!(grown > 20 << 20, "the tree takes only {grown} bytes");
    assert_eq!(tree.len(), KEYS);

    drop(tree);
    let left = settled() - base;
    assert!(
        left < grown / 4,
        "{left} of {grown} bytes are still allocated after the drain"
    );
}

struct Remembered {
    store: Arc<durable::PageStore>,
    page: Mutex<Option<(u64, Arc<Page>)>>,
}

impl Loader for Remembered {
    fn load(&self, r: &Arc<Ref>) -> Result<Arc<Page>, BoxError> {
        if let Some((id, p)) = &*self.page.lock()
            && *id == r.id()
        {
            return Ok(p.clone());
        }
        Loader::load(self.store.as_ref(), r)
    }
}

fn change_a_page_written_during_the_batch(prefix: &str, evict: bool) {
    let key = |i: usize| format!("{prefix}{i:03}").into_bytes();
    let dir = TempDir::new();
    let store = match durable::open_page_store(None, dir.path(), 1 << 30, 0) {
        Ok(store) => store,
        Err(e) => panic!("{e}"),
    };
    let remembered = Arc::new(Remembered {
        store: store.clone(),
        page: Mutex::new(None),
    });
    let ld: Arc<dyn Loader> = remembered.clone();
    let tok = Token::new();
    let mut w = Tree::new(Some(ld)).with_token(Some(&tok));
    for i in 0..20 {
        w = w.put(&key(i), b"old").0;
    }
    if let Err(e) = store.flush_tree(&w) {
        panic!("{e}");
    }

    let Some(root) = w.root().cloned() else {
        unreachable!()
    };
    assert_ne!(root.id(), 0, "the page was not written");
    let Some(page) = root.resident() else {
        unreachable!()
    };
    *remembered.page.lock() = Some((root.id(), page));
    if evict {
        assert!(root.evict(), "the page did not leave memory");
    }

    w = w.put(&key(5), b"new").0;
    w = w.put(&key(100), b"added").0;
    let Some(now) = w.root().cloned() else {
        unreachable!()
    };
    assert!(
        !Arc::ptr_eq(&now, &root),
        "a page already written was changed in place"
    );
    assert_eq!(now.id(), 0, "the changed page is not marked to be written");
    assert_eq!(w.get(&key(5)).as_deref(), Some(&b"new"[..]));
    assert_eq!(w.get(&key(100)).as_deref(), Some(&b"added"[..]));
    assert_eq!(w.len(), 21);

    tok.freeze();
    let w = w.with_token(None);
    if let Err(e) = store.flush_tree(&w) {
        panic!("{e}");
    }
    if let Err(e) = store.sync() {
        panic!("{e}");
    }
    let Some(written) = w.root().cloned() else {
        unreachable!()
    };
    assert_ne!(written.id(), 0, "the changed page was not written");

    let disk: Arc<dyn Loader> = store.clone();
    let back = Tree::open(Some(disk), Some(Ref::stored(written.id(), written.size())));
    assert_eq!(back.len(), 21, "the written tree has the wrong size");
    assert_eq!(back.get(&key(5)).as_deref(), Some(&b"new"[..]));
    assert_eq!(back.get(&key(100)).as_deref(), Some(&b"added"[..]));
    for i in (0..20).filter(|&i| i != 5) {
        assert_eq!(
            back.get(&key(i)).as_deref(),
            Some(&b"old"[..]),
            "key {i} reads back wrong from disk"
        );
    }
}

#[test]
fn test_a_batch_changes_a_page_that_left_memory_after_it_was_read() {
    let _serial = crate::serial();
    change_a_page_written_during_the_batch("e", true);
}

#[test]
fn test_a_page_written_during_a_batch_is_written_again_when_the_batch_changes_it() {
    let _serial = crate::serial();
    change_a_page_written_during_the_batch("w", false);
}

struct Kept(Mutex<Option<Arc<Page>>>);

impl Loader for Kept {
    fn load(&self, r: &Arc<Ref>) -> Result<Arc<Page>, BoxError> {
        match self.0.lock().clone() {
            Some(p) => Ok(p),
            None => Err(errors::new(format!("page {} is not kept", r.id()))),
        }
    }
}

#[test]
fn test_a_missing_unwritten_batch_page_stops_the_batch() {
    let _serial = crate::serial();
    let tok = Token::new();
    let mut w = Tree::new(None).with_token(Some(&tok));
    for i in 0..20 {
        w = w.put(format!("m{i:03}").as_bytes(), b"old").0;
    }
    let Some(root) = w.root().cloned() else {
        unreachable!()
    };
    let kept = Arc::new(Kept(Mutex::new(Some(w.page(&root).into_arc()))));
    let ld: Arc<dyn Loader> = kept.clone();
    let lost = Tree::open(Some(ld), Some(Ref::stored(0, 0))).with_token(Some(&tok));

    let stopped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        lost.put(b"m005", b"new").0.len()
    }));
    let Err(payload) = stopped else {
        panic!("the batch went on without its page");
    };
    let message = payload
        .downcast_ref::<String>()
        .cloned()
        .unwrap_or_default();
    assert!(message.contains("owned by the batch"), "{message}");

    tok.freeze();
    assert_eq!(w.get(b"m005").as_deref(), Some(&b"old"[..]));
    assert_eq!(w.len(), 20);
}

#[test]
fn test_values_changed_in_place_by_a_batch_are_written_to_disk() {
    let _serial = crate::serial();
    const KEYS: usize = 300;
    let key = |i: usize| format!("u{i:05}").into_bytes();
    let dir = TempDir::new();
    let store = match durable::open_page_store(None, dir.path(), 1 << 30, 0) {
        Ok(store) => store,
        Err(e) => panic!("{e}"),
    };
    let ld: Arc<dyn Loader> = store.clone();
    let tok = Token::new();
    let mut w = Tree::new(Some(ld)).with_token(Some(&tok));
    for i in 0..KEYS {
        w = w.put(&key(i), b"v0000").0;
    }
    let Some(root) = w.root().cloned() else {
        unreachable!()
    };
    assert!(!w.page(&root).leaf(), "the tree has a single level");

    let mut want = vec![&b"v0000"[..]; KEYS];
    for i in (0..KEYS).step_by(7) {
        w = w.upsert(&key(i), |c| match c {
            Some(v) => {
                v.copy_from_slice(b"v1111");
                UpsertOut::InPlace
            }
            None => UpsertOut::Replace(b"v1111".to_vec()),
        });
        want[i] = b"v1111";
    }
    for i in (3..KEYS).step_by(11) {
        w = w
            .update(&key(i), |v| {
                v.copy_from_slice(b"v2222");
                UpsertOut::InPlace
            })
            .0;
        want[i] = b"v2222";
    }
    let Some(same) = w.root().cloned() else {
        unreachable!()
    };
    assert!(
        Arc::ptr_eq(&same, &root),
        "changes in place gave the batch a new root"
    );

    tok.freeze();
    let w = w.with_token(None);
    if let Err(e) = store.flush_tree(&w) {
        panic!("{e}");
    }
    if let Err(e) = store.sync() {
        panic!("{e}");
    }
    store.set_limit(1);
    store.sweep();
    let Some(written) = w.root().cloned() else {
        unreachable!()
    };
    assert_ne!(written.id(), 0, "the tree was not written");

    let disk: Arc<dyn Loader> = store.clone();
    let back = Tree::open(Some(disk), Some(Ref::stored(written.id(), written.size())));
    assert_eq!(back.len(), KEYS);
    for (i, v) in want.iter().enumerate() {
        assert_eq!(
            back.get(&key(i)).as_deref(),
            Some(*v),
            "key {i} reads back wrong from disk"
        );
    }
}

fn shape(p: &Page) -> (u64, usize, Vec<usize>) {
    (
        p.total(),
        p.len(),
        p.kids().iter().map(|k| Arc::as_ptr(k) as usize).collect(),
    )
}

#[test]
fn test_a_private_page_held_by_a_reader_is_copied_when_the_batch_changes_it() {
    let _serial = crate::serial();
    let tok = Token::new();
    let mut w = Tree::new(None).with_token(Some(&tok));
    for i in 0..200 {
        w = w.put(format!("p{i:04}").as_bytes(), b"old").0;
    }

    let Some(root) = w.root().cloned() else {
        unreachable!()
    };
    let held_root = w.page(&root);
    assert!(!held_root.leaf(), "200 keys fit in a single page");
    let Some(first) = held_root.kids().first().cloned() else {
        unreachable!()
    };
    let held_leaf = w.page(&first);
    let root_before = shape(&held_root);
    let leaf_before = encoded(&held_leaf);
    assert!(leaf_before.is_some(), "the first leaf cannot be encoded");

    w = w.put(b"p0000", b"new").0;
    w = w.put(b"p9999", b"added").0;

    assert_eq!(
        shape(&held_root),
        root_before,
        "the batch changed the root page a reader holds"
    );
    assert_eq!(
        encoded(&held_leaf),
        leaf_before,
        "the batch changed the leaf page a reader holds"
    );
    assert_eq!(w.get(b"p0000").as_deref(), Some(&b"new"[..]));
    assert_eq!(w.get(b"p9999").as_deref(), Some(&b"added"[..]));
    assert_eq!(w.len(), 201);
    drop(held_leaf);
    drop(held_root);

    w = w.put(b"p0001", b"again").0;
    tok.freeze();
    assert_eq!(w.get(b"p0000").as_deref(), Some(&b"new"[..]));
    assert_eq!(w.get(b"p0001").as_deref(), Some(&b"again"[..]));
    assert_eq!(w.get(b"p9999").as_deref(), Some(&b"added"[..]));
    for i in 2..200 {
        assert_eq!(
            w.get(format!("p{i:04}").as_bytes()).as_deref(),
            Some(&b"old"[..]),
            "key {i} changed"
        );
    }
    assert_eq!(w.len(), 201);
}

fn versioned(i: usize, round: usize) -> Vec<u8> {
    format!("value-{i:08}-r{round:06}-").repeat(3).into_bytes()
}

fn some_version(i: usize, v: &[u8]) -> bool {
    let len = versioned(i, 0).len();
    let part = len / 3;
    v.len() == len
        && v.starts_with(format!("value-{i:08}-r").as_bytes())
        && v[..part] == v[part..2 * part]
        && v[..part] == v[2 * part..]
}

#[test]
fn test_pages_read_while_a_checkpoint_writes_and_evicts_them() {
    let _serial = crate::serial();
    const KEYS: usize = 20000;
    const CHANGED: usize = 500;
    let key = |i: usize| format!("key-{i:08}").into_bytes();
    let dir = TempDir::new();
    let store = match durable::open_page_store(None, dir.path(), 1 << 30, 0) {
        Ok(store) => store,
        Err(e) => panic!("{e}"),
    };

    let tok = Token::new();
    let ld: Arc<dyn Loader> = store.clone();
    let mut tree = Tree::new(Some(ld)).with_token(Some(&tok));
    for i in 0..KEYS {
        tree = tree.put(&key(i), &versioned(i, 0)).0;
    }
    tok.freeze();
    let tree = tree.with_token(None);
    if let Err(e) = store.flush_tree(&tree) {
        panic!("{e}");
    }

    let current = Arc::new(Mutex::new(tree));
    let stop = Arc::new(AtomicBool::new(false));
    let wrong = Arc::new(AtomicUsize::new(0));
    let mut readers = Vec::new();
    for t in 0..4usize {
        let (current, stop, wrong) = (current.clone(), stop.clone(), wrong.clone());
        readers.push(thread::spawn(move || {
            let mut x = 0x2545_f491_u64.wrapping_mul(t as u64 + 1);
            while !stop.load(Ordering::Relaxed) {
                let tree = current.lock().clone();
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                let i = (x % KEYS as u64) as usize;
                match tree.get(&key(i)) {
                    Some(v) if some_version(i, &v) => {}
                    _ => {
                        wrong.fetch_add(1, Ordering::Relaxed);
                    }
                }
                let mut next = i;
                tree.ascend_from(&key(i), |k, v| {
                    if k != key(next) || !some_version(next, v) {
                        wrong.fetch_add(1, Ordering::Relaxed);
                        return false;
                    }
                    next += 1;
                    next < i + 50
                });
            }
        }));
    }
    let evicting = store.clone();
    let estop = stop.clone();
    readers.push(thread::spawn(move || {
        while !estop.load(Ordering::Relaxed) {
            evicting.set_limit(1);
            evicting.set_limit(1 << 30);
            evicting.sweep();
        }
    }));

    let (wcurrent, wstop, wstore) = (current.clone(), stop.clone(), store.clone());
    let writer = thread::spawn(move || {
        let mut expected = vec![0usize; KEYS];
        let mut round = 0usize;
        while !wstop.load(Ordering::Relaxed) {
            round += 1;
            let base = wcurrent.lock().clone();
            let tok = Token::new();
            let mut w = base.with_token(Some(&tok));
            for j in 0..CHANGED {
                let i = (round * 7919 + j * 31) % KEYS;
                w = w.put(&key(i), &versioned(i, round)).0;
                expected[i] = round;
            }
            tok.freeze();
            let w = w.with_token(None);
            *wcurrent.lock() = w.clone();
            if let Err(e) = wstore.flush_tree(&w) {
                panic!("{e}");
            }
        }
        (round, expected)
    });

    thread::sleep(EVICT_TIME);
    stop.store(true, Ordering::Relaxed);
    let Ok((rounds, expected)) = writer.join() else {
        panic!("the writer of the test panicked");
    };
    for t in readers {
        if t.join().is_err() {
            panic!("a thread of the test panicked");
        }
    }

    assert_eq!(
        wrong.load(Ordering::Relaxed),
        0,
        "readers saw wrong documents"
    );
    assert!(rounds > 1, "the writer wrote only {rounds} versions");
    let tree = current.lock().clone();
    for (i, &round) in expected.iter().enumerate() {
        assert_eq!(
            tree.get(&key(i)).as_deref(),
            Some(&versioned(i, round)[..]),
            "key {i} reads back wrong"
        );
    }
}

#[test]
fn test_changes_below_pages_written_during_a_batch_reach_the_disk() {
    let _serial = crate::serial();
    const KEYS: usize = 300;
    let key = |i: usize| format!("k{i:05}").into_bytes();
    let dir = TempDir::new();
    let store = match durable::open_page_store(None, dir.path(), 1 << 30, 0) {
        Ok(store) => store,
        Err(e) => panic!("{e}"),
    };
    let ld: Arc<dyn Loader> = store.clone();
    let tok = Token::new();
    let mut w = Tree::new(Some(ld)).with_token(Some(&tok));
    for i in 0..KEYS {
        w = w.put(&key(i), b"v0").0;
    }
    if let Err(e) = store.flush_tree(&w) {
        panic!("{e}");
    }
    let Some(root) = w.root().cloned() else {
        unreachable!()
    };
    assert!(!w.page(&root).leaf(), "the tree has a single level");
    assert_ne!(root.id(), 0, "the pages were not written");

    let mut want = vec![b"v0".to_vec(); KEYS];
    for i in (0..KEYS).step_by(13) {
        w = w.put(&key(i), b"v1").0;
        want[i] = b"v1".to_vec();
    }
    for i in (5..KEYS).step_by(29) {
        w = w.upsert(&key(i), |c| match c {
            Some(v) => {
                v.copy_from_slice(b"v2");
                UpsertOut::InPlace
            }
            None => UpsertOut::Replace(b"v2".to_vec()),
        });
        want[i] = b"v2".to_vec();
    }
    let Some(now) = w.root().cloned() else {
        unreachable!()
    };
    assert_eq!(
        now.id(),
        0,
        "the root above the changes is not marked to be written"
    );

    tok.freeze();
    let w = w.with_token(None);
    if let Err(e) = store.flush_tree(&w) {
        panic!("{e}");
    }
    if let Err(e) = store.sync() {
        panic!("{e}");
    }
    store.set_limit(1);
    store.sweep();
    let Some(written) = w.root().cloned() else {
        unreachable!()
    };
    assert_ne!(written.id(), 0, "the changed tree was not written");

    let disk: Arc<dyn Loader> = store.clone();
    let back = Tree::open(Some(disk), Some(Ref::stored(written.id(), written.size())));
    assert_eq!(back.len(), KEYS);
    for (i, v) in want.iter().enumerate() {
        assert_eq!(
            back.get(&key(i)).as_deref(),
            Some(&v[..]),
            "key {i} reads back wrong from disk"
        );
    }
}

const LOST: &str = "pagetree: cannot load page 7: disk gone";

struct Lost {
    leaf: Option<Arc<Page>>,
}

impl Loader for Lost {
    fn load(&self, _r: &Arc<Ref>) -> Result<Arc<Page>, BoxError> {
        match &self.leaf {
            Some(p) => Ok(p.clone()),
            None => Err(errors::new("disk gone")),
        }
    }

    fn peek(&self, _r: &Arc<Ref>) -> Option<Result<Arc<Page>, BoxError>> {
        Some(Err(errors::new("disk gone")))
    }
}

fn lost_tree(leaf: Option<Arc<Page>>) -> Tree {
    let ld: Arc<dyn Loader> = Arc::new(Lost { leaf });
    Tree::open(Some(ld), Some(Ref::stored(7, 0)))
}

fn a_leaf() -> Arc<Page> {
    let w = Tree::new(None).put(b"a", b"1").0;
    let Some(root) = w.root() else { unreachable!() };
    w.page(root).into_arc()
}

#[test]
fn test_a_page_that_cannot_be_loaded_has_its_own_type() {
    let _serial = crate::serial();
    let t = lost_tree(None);

    let err = pagetree::tolerate(|| t.get(b"a")).expect_err("the page was loaded");

    assert_eq!(err.page(), 7);
    assert_eq!(err.cause().to_string(), "disk gone");
    assert_eq!(err.to_string(), LOST);
    let source = std::error::Error::source(&err).map(ToString::to_string);
    assert_eq!(source.as_deref(), Some("disk gone"));
}

#[test]
fn test_a_page_that_cannot_be_read_in_a_scan_has_the_same_type() {
    let _serial = crate::serial();
    let t = lost_tree(Some(a_leaf()));

    let err = pagetree::tolerate(|| t.scan(|_, _| true)).expect_err("the page was read");

    assert_eq!(err.page(), 7);
    assert_eq!(err.to_string(), "pagetree: cannot read page 7: disk gone");
}

#[test]
fn test_a_task_that_reads_its_pages_keeps_its_result() {
    let _serial = crate::serial();
    let t = lost_tree(Some(a_leaf()));

    let found = pagetree::tolerate(|| t.get(b"a").map(|v| v.to_vec()));

    assert_eq!(found.expect("no page error"), Some(b"1".to_vec()));
}

#[derive(Debug)]
struct Unrelated;

fn not_tolerated(task: impl FnOnce()) -> Box<dyn std::any::Any + Send> {
    let escaped = catch_unwind(AssertUnwindSafe(|| pagetree::tolerate(task).is_err()));
    match escaped {
        Ok(tolerated) => panic!("the panic did not go on, tolerated: {tolerated}"),
        Err(payload) => payload,
    }
}

#[test]
fn test_another_panic_is_not_tolerated() {
    let _serial = crate::serial();

    let payload = not_tolerated(|| std::panic::panic_any(String::from(LOST)));
    assert_eq!(
        payload.downcast_ref::<String>().map(String::as_str),
        Some(LOST)
    );

    let payload = not_tolerated(|| std::panic::panic_any(Unrelated));
    assert!(payload.is::<Unrelated>());

    let t = Tree::open(None, Some(Ref::stored(7, 0)));
    let payload = not_tolerated(|| drop(t.get(b"a")));
    assert_eq!(
        payload.downcast_ref::<String>().map(String::as_str),
        Some("pagetree: page 7 is not in memory and the tree has no loader")
    );
}

struct ReadsALostPage(Tree);

impl io::Write for ReadsALostPage {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let _ = self.0.get(b"a");
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn test_a_page_error_shows_the_same_message_as_before() {
    let _serial = crate::serial();
    let t = lost_tree(None);
    let Err(payload) = catch_unwind(AssertUnwindSafe(|| drop(t.get(b"a")))) else {
        panic!("the page was loaded");
    };

    assert_eq!(elysiandb::sync::panic_message(payload.as_ref()), LOST);
    assert_eq!(observe::panic_message(payload.as_ref()), LOST);

    let dir = TempDir::new();
    let mut cfg = Config::default();
    cfg.store.folder = dir.path().to_string_lossy().into_owned();
    cfg.store.shards = 4;
    globals::set_config(Some(Arc::new(cfg)));
    storage::load_db();
    elysiandb::security::write_key("0123456789abcdef".repeat(64).as_bytes()).expect("users key");

    let mut src = match backup::prepare(Time::now()) {
        Ok(src) => src,
        Err(err) => panic!("cannot prepare the backup: {err}"),
    };
    let written = src.write_archive(ReadsALostPage(t), backup::Options::default());
    src.close();
    if let Err(err) = storage::close() {
        panic!("cannot close the store: {err}");
    }

    let Err(err) = written else {
        panic!("the backup was written without its page");
    };
    assert_eq!(err.to_string(), format!("the backup stopped: {LOST}"));
}

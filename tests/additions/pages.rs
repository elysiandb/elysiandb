use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use elysiandb::durable;
use elysiandb::memory;
use elysiandb::pagetree::{self, Loader, Page, Token, Tree};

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

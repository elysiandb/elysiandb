use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use elysiandb::durable;
use elysiandb::gocompat::errors::{self, BoxError};
use elysiandb::memory;
use elysiandb::pagetree::{self, Loader, Page, Ref, Token, Tree, UpsertOut};
use elysiandb::sync::Mutex;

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

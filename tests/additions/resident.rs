use std::sync::Arc;

use elysiandb::durable::{self, PageStore};
use elysiandb::pagetree::{Loader, Ref, Token, Tree};

use super::tempdir::TempDir;

fn stored_tree(store: &Arc<PageStore>, n: usize) -> Tree {
    let tok = Token::new();
    let ld: Arc<dyn Loader> = store.clone();
    let mut tree = Tree::new(Some(ld.clone())).with_token(Some(&tok));
    for i in 0..n {
        tree = tree.put(format!("key-{i:08}").as_bytes(), b"value").0;
    }
    tok.freeze();
    let tree = tree.with_token(None);
    store
        .flush_tree(&tree)
        .unwrap_or_else(|err| panic!("{err}"));

    let root = tree.root().unwrap_or_else(|| panic!("the tree has a root"));
    assert_ne!(root.id(), 0, "the root page is written");
    Tree::open(Some(ld), Some(Ref::stored(root.id(), root.size())))
}

#[test]
fn a_page_out_of_memory_stops_a_resident_lookup_without_loading_it() {
    let dir = TempDir::new();
    let store = durable::open_page_store(None, dir.path(), 1 << 30, 0)
        .unwrap_or_else(|err| panic!("{err}"));
    let tree = stored_tree(&store, 3000);
    let root = tree
        .root()
        .unwrap_or_else(|| panic!("the tree has a root"))
        .clone();

    let loads = store.stats().loads;
    assert!(
        tree.get_resident(b"key-00001234").is_none(),
        "a lookup through a page out of memory reports it"
    );
    assert_eq!(
        store.stats().loads,
        loads,
        "a resident lookup loads nothing"
    );
    assert!(
        root.resident().is_none(),
        "the root page stays out of memory"
    );
    assert!(
        !root.take_hot(),
        "a resident lookup does not mark pages as used"
    );

    let got = tree.get(b"key-00001234");
    assert_eq!(got.as_deref(), Some(b"value".as_slice()));
    assert!(store.stats().loads > loads, "a plain lookup loads its path");
    root.take_hot();

    let loads = store.stats().loads;
    let found = tree
        .get_resident(b"key-00001234")
        .unwrap_or_else(|| panic!("the path is in memory after a plain lookup"));
    assert_eq!(found.as_deref(), Some(b"value".as_slice()));
    assert!(
        matches!(tree.get_resident(b"key-00001234x"), Some(None)),
        "a missing key on a resident path is reported as absent"
    );
    assert_eq!(
        store.stats().loads,
        loads,
        "a resident lookup loads nothing"
    );
    assert!(
        !root.take_hot(),
        "a resident lookup does not mark pages as used"
    );

    assert!(
        matches!(Tree::new(None).get_resident(b"key"), Some(None)),
        "an empty tree has nothing to load"
    );
}

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::ops::Deref;
use std::panic::panic_any;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::page::{
    EDGE_BYTES, EDGE_ENTRIES, MAX_BYTES, MAX_ENTRIES, MIN_ENTRIES, Page, Ref, Token, compare_keys,
};
use crate::gocompat::errors::{self, BoxError};

pub trait Loader: Send + Sync {
    fn load(&self, r: &Arc<Ref>) -> Result<Arc<Page>, BoxError>;

    fn peek(&self, _r: &Arc<Ref>) -> Option<Result<Arc<Page>, BoxError>> {
        None
    }
}

pub struct PageRef(Arc<Page>);

#[derive(Default)]
pub struct Pins {
    nodes: HashMap<u64, Arc<Page>>,
    batch: HashMap<u64, Arc<Page>>,
    cold: AtomicUsize,
}

impl Pins {
    pub fn drop_nodes(&mut self) {
        self.nodes = HashMap::new();
    }

    pub fn clear_batch(&mut self) {
        self.batch.clear();
    }

    pub fn cold_reads(&self) -> usize {
        self.cold.load(Ordering::Relaxed)
    }

    fn get(&self, r: &Arc<Ref>) -> Option<Arc<Page>> {
        let id = r.id();
        if id == 0 {
            return None;
        }
        self.batch.get(&id).or_else(|| self.nodes.get(&id)).cloned()
    }
}

#[derive(Default)]
pub struct Noted {
    nodes: Vec<Arc<Ref>>,
    victims: VecDeque<Marked>,
    batch: Vec<Marked>,
}

struct Marked {
    r: Arc<Ref>,
    path: Vec<u64>,
}

impl Noted {
    fn note(&mut self, r: &Arc<Ref>, path: &mut [(Arc<Ref>, bool)]) {
        for (a, added) in path.iter_mut().rev() {
            if *added {
                break;
            }
            *added = true;
            self.nodes.push(a.clone());
        }
        let ids = path
            .iter()
            .map(|(a, _)| a.id())
            .filter(|&id| id != 0)
            .collect();
        self.victims.push_back(Marked {
            r: r.clone(),
            path: ids,
        });
    }
}

impl PageRef {
    pub fn into_arc(self) -> Arc<Page> {
        self.0
    }
}

impl Deref for PageRef {
    type Target = Page;

    fn deref(&self) -> &Page {
        &self.0
    }
}

#[derive(Clone)]
pub struct Slice {
    page: Arc<Page>,
    val: bool,
    start: u32,
    end: u32,
}

impl Slice {
    fn key(page: &Arc<Page>, i: usize) -> Slice {
        let (start, end) = page.key_range(i);
        Slice {
            page: page.clone(),
            val: false,
            start,
            end,
        }
    }

    fn val(page: &Arc<Page>, i: usize) -> Slice {
        let (start, end) = page.val_range(i);
        Slice {
            page: page.clone(),
            val: true,
            start,
            end,
        }
    }
}

impl Deref for Slice {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        let b = if self.val {
            &self.page.vals
        } else {
            &self.page.keys
        };
        &b[self.start as usize..self.end as usize]
    }
}

impl AsRef<[u8]> for Slice {
    fn as_ref(&self) -> &[u8] {
        self
    }
}

impl fmt::Debug for Slice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

pub enum UpsertOut {
    InPlace,
    Replace(Vec<u8>),
}

struct Owned {
    page: Option<Arc<Page>>,
    r: Option<Arc<Ref>>,
    tok: Option<Token>,
}

impl Owned {
    fn page(&mut self) -> &mut Page {
        match self.page.as_mut().and_then(Arc::get_mut) {
            Some(p) => p,
            None => panic_any(String::from(
                "pagetree: a page owned by the batch is shared",
            )),
        }
    }

    fn finish(mut self) -> Arc<Ref> {
        match (self.r.take(), self.page.take(), &self.tok) {
            (Some(r), Some(p), Some(tok)) => {
                tok.keep(&r, p);
                r
            }
            (Some(r), Some(p), None) => {
                r.set(p);
                r
            }
            (Some(r), None, _) => r,
            (None, Some(p), Some(tok)) => {
                let r = Ref::empty();
                tok.keep(&r, p);
                r
            }
            (None, Some(p), None) => Ref::new(p),
            (None, None, _) => Ref::empty(),
        }
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        if let (Some(r), Some(p)) = (&self.r, self.page.take()) {
            match &self.tok {
                Some(tok) => tok.keep(r, p),
                None => r.set(p),
            }
        }
    }
}

type Visit<'a> = dyn FnMut(&[u8], &[u8]) -> bool + 'a;

type DirtyVisit<'a> = dyn FnMut(&Arc<Ref>, &Arc<Page>) -> Result<(), BoxError> + 'a;

#[derive(Clone, Default)]
pub struct Tree {
    root: Option<Arc<Ref>>,
    ld: Option<Arc<dyn Loader>>,
    tok: Option<Token>,
}

impl Tree {
    pub fn new(ld: Option<Arc<dyn Loader>>) -> Tree {
        Tree {
            root: None,
            ld,
            tok: None,
        }
    }

    pub fn open(ld: Option<Arc<dyn Loader>>, root: Option<Arc<Ref>>) -> Tree {
        Tree {
            root,
            ld,
            tok: None,
        }
    }

    pub fn with_token(&self, tok: Option<&Token>) -> Tree {
        if let Some(old) = &self.tok
            && tok.is_none_or(|t| t.id() != old.id())
        {
            old.publish();
        }
        Tree {
            root: self.root.clone(),
            ld: self.ld.clone(),
            tok: tok.cloned(),
        }
    }

    pub fn root(&self) -> Option<&Arc<Ref>> {
        self.root.as_ref()
    }

    pub fn loader(&self) -> Option<&Arc<dyn Loader>> {
        self.ld.as_ref()
    }

    fn fetch(&self, r: &Arc<Ref>) -> PageRef {
        if !r.hot.load(Ordering::Relaxed) {
            r.hot.store(true, Ordering::Relaxed);
        }

        if let Some(p) = self.in_memory(r) {
            return p;
        }

        let Some(ld) = &self.ld else {
            panic_any(format!(
                "pagetree: page {} is not in memory and the tree has no loader",
                r.id()
            ));
        };

        match ld.load(r) {
            Ok(p) => PageRef(p),
            Err(err) => panic_any(format!("pagetree: cannot load page {}: {}", r.id(), err)),
        }
    }

    pub fn page(&self, r: &Arc<Ref>) -> PageRef {
        self.fetch(r)
    }

    fn active_token(&self) -> Option<&Token> {
        self.tok.as_ref().filter(|t| t.active())
    }

    fn in_memory(&self, r: &Arc<Ref>) -> Option<PageRef> {
        if let Some(p) = r.resident() {
            return Some(PageRef(p));
        }

        self.tok.as_ref()?.peek(r).map(PageRef)
    }

    fn owner(&self) -> u64 {
        self.tok.as_ref().map_or(0, Token::id)
    }

    fn owns(&self, p: &Page) -> bool {
        match &self.tok {
            Some(tok) => tok.active() && p.owner == tok.id(),
            None => false,
        }
    }

    fn own(&self, r: &Arc<Ref>, p: PageRef) -> Owned {
        let tok = self.active_token().cloned();
        let owner = self.owner();
        if self.owns(&p) && r.id() == 0 {
            let taken = match &tok {
                Some(t) => t.take(r).or_else(|| r.take()),
                None => r.take(),
            };
            let read = p.into_arc();
            if r.id() != 0 {
                let base = taken.unwrap_or(read);
                return Owned {
                    page: Some(Arc::new(base.clone_owned(owner))),
                    r: None,
                    tok,
                };
            }
            drop(read);
            let page = taken.map(|p| {
                if Arc::strong_count(&p) == 1 {
                    p
                } else {
                    Arc::new(p.clone_owned(owner))
                }
            });
            return Owned {
                page,
                r: Some(r.clone()),
                tok,
            };
        }

        let c = p.clone_owned(owner);
        drop(p);

        Owned {
            page: Some(Arc::new(c)),
            r: None,
            tok,
        }
    }

    fn fresh(&self, mut p: Page) -> Arc<Ref> {
        p.owner = self.owner();
        match self.active_token() {
            Some(tok) => {
                let r = Ref::empty();
                tok.keep(&r, Arc::new(p));
                r
            }
            None => Ref::new(Arc::new(p)),
        }
    }

    pub fn len(&self) -> usize {
        match &self.root {
            None => 0,
            Some(r) => self.fetch(r).total as usize,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn get(&self, key: &[u8]) -> Option<Slice> {
        let root = self.root.as_ref()?;

        let mut p = self.fetch(root);
        while !p.leaf {
            let next = self.fetch(&p.kids[p.child_index(key)]);
            p = next;
        }

        let (i, found) = p.search(key);
        if !found {
            return None;
        }

        Some(Slice::val(&p.into_arc(), i))
    }

    fn grow(&self, r: Arc<Ref>, split: Option<Arc<Ref>>) -> Arc<Ref> {
        let Some(split) = split else {
            return r;
        };

        let left = self.fetch(&r);
        let right = self.fetch(&split);
        let mut root = Page::internal(self.owner());
        root.insert_key(0, left.min_key());
        root.insert_key(1, right.min_key());
        root.sizes = vec![left.total, right.total];
        root.total = left.total + right.total;
        drop(left);
        drop(right);
        root.kids = vec![r, split];

        self.fresh(root)
    }

    fn link(&self, c: &mut Page, i: usize, split: Option<&Arc<Ref>>) {
        if let Some(split) = split {
            let sp = self.fetch(split);
            c.insert_key(i + 1, sp.min_key());
            c.kids.insert(i + 1, split.clone());
            c.sizes.insert(i + 1, sp.total);
        }
    }

    fn place(&self, c: &mut Page, i: usize, split: Option<&Arc<Ref>>, edge: bool) {
        if let Some(split) = split
            && !edge
            && ((i + 2 < c.kids.len() && self.share(c, i, split, false))
                || (i > 0 && self.share(c, i, split, true)))
        {
            return;
        }

        self.link(c, i, split);
    }

    fn share(&self, c: &mut Page, i: usize, split: &Arc<Ref>, before: bool) -> bool {
        let at = if before { i - 1 } else { i };
        let Some(other) = self.in_memory(&c.kids[if before { i - 1 } else { i + 1 }]) else {
            return false;
        };
        let (left, mid, right) = if before {
            (other, self.fetch(&c.kids[i]), self.fetch(split))
        } else {
            (self.fetch(&c.kids[i]), self.fetch(split), other)
        };
        if !left.leaf || !mid.leaf || !right.leaf {
            return false;
        }

        let n = left.len() + mid.len() + right.len();
        if n > 2 * MAX_ENTRIES {
            return false;
        }

        let mut all = Page::empty_leaf(self.owner());
        for p in [&*left, &*mid, &*right] {
            let (kbase, vbase) = (all.keys.len() as u32, all.vals.len() as u32);
            all.keys.extend_from_slice(&p.keys);
            all.vals.extend_from_slice(&p.vals);
            all.koff.extend(p.koff[1..].iter().map(|&o| o + kbase));
            all.voff.extend(p.voff[1..].iter().map(|&o| o + vbase));
        }
        all.total = n as u64;
        drop(left);
        drop(mid);
        drop(right);

        let second = all.split(self.owner(), false);
        if all.full() || second.full() {
            return false;
        }

        c.sizes[at] = all.total;
        c.set_key(at, all.min_key());
        c.kids[at] = self.fresh(all);
        c.sizes[at + 1] = second.total;
        c.set_key(at + 1, second.min_key());
        c.kids[at + 1] = self.fresh(second);

        true
    }

    fn split_if_full(
        &self,
        mut c: Owned,
        replaced: bool,
        edge: bool,
    ) -> (Arc<Ref>, Option<Arc<Ref>>, bool) {
        let cp = c.page();
        if !cp.full() {
            return (c.finish(), None, replaced);
        }

        let right = cp.split(self.owner(), edge);

        (c.finish(), Some(self.fresh(right)), replaced)
    }

    pub fn put(&self, key: &[u8], val: &[u8]) -> (Tree, bool) {
        let mut t = self.clone();
        let Some(root) = &self.root else {
            let mut p = Page::empty_leaf(self.owner());
            p.insert_key(0, key);
            p.insert_val(0, val);
            p.total = 1;
            t.root = Some(self.fresh(p));
            return (t, false);
        };

        let (r, split, replaced) = self.put_at(root, key, val, true);
        t.root = Some(self.grow(r, split));

        (t, replaced)
    }

    fn put_at(
        &self,
        r: &Arc<Ref>,
        key: &[u8],
        val: &[u8],
        edge: bool,
    ) -> (Arc<Ref>, Option<Arc<Ref>>, bool) {
        let p = self.fetch(r);
        if p.leaf {
            let (i, found) = p.search(key);
            let mut c = self.own(r, p);
            let cp = c.page();
            if found {
                cp.set_val(i, val);
                return (c.finish(), None, true);
            }

            cp.insert_key(i, key);
            cp.insert_val(i, val);
            cp.total += 1;

            return self.split_if_full(c, false, edge);
        }

        let i = p.child_index(key);
        let child = p.kids[i].clone();
        let last = edge && i + 1 == p.kids.len();
        let (kid, split, replaced) = self.put_at(&child, key, val, last);

        let mut c = self.own(r, p);
        let cp = c.page();
        {
            let kp = self.fetch(&kid);
            cp.sizes[i] = kp.total;
            cp.set_key(i, kp.min_key());
        }
        cp.kids[i] = kid.clone();
        if !replaced {
            cp.total += 1;
        }
        self.place(cp, i, split.as_ref(), last);

        self.split_if_full(c, replaced, edge)
    }

    pub fn insert_new(&self, key: &[u8], val: &[u8]) -> (Tree, Option<Slice>) {
        let Some(root) = &self.root else {
            return (self.put(key, val).0, None);
        };

        let (r, split, found) = self.insert_new_at(root, key, val, true);
        if found.is_some() {
            return (self.clone(), found);
        }

        let mut t = self.clone();
        t.root = Some(self.grow(r, split));

        (t, None)
    }

    fn insert_new_at(
        &self,
        r: &Arc<Ref>,
        key: &[u8],
        val: &[u8],
        edge: bool,
    ) -> (Arc<Ref>, Option<Arc<Ref>>, Option<Slice>) {
        let p = self.fetch(r);
        if p.leaf {
            let (i, found) = p.search(key);
            if found {
                return (r.clone(), None, Some(Slice::val(&p.into_arc(), i)));
            }

            let mut c = self.own(r, p);
            let cp = c.page();
            cp.insert_key(i, key);
            cp.insert_val(i, val);
            cp.total += 1;

            let (r, split, _) = self.split_if_full(c, false, edge);
            return (r, split, None);
        }

        let i = p.child_index(key);
        let child = p.kids[i].clone();
        let last = edge && i + 1 == p.kids.len();
        let (kid, split, found) = self.insert_new_at(&child, key, val, last);
        if found.is_some() {
            return (r.clone(), None, found);
        }

        let mut c = self.own(r, p);
        let cp = c.page();
        {
            let kp = self.fetch(&kid);
            cp.sizes[i] = kp.total;
            cp.set_key(i, kp.min_key());
        }
        cp.kids[i] = kid.clone();
        cp.total += 1;
        self.place(cp, i, split.as_ref(), last);

        let (r, split, _) = self.split_if_full(c, false, edge);
        (r, split, None)
    }

    pub fn upsert<F>(&self, key: &[u8], f: F) -> Tree
    where
        F: FnOnce(Option<&mut [u8]>) -> UpsertOut,
    {
        let mut t = self.clone();
        let Some(root) = &self.root else {
            let v = match f(None) {
                UpsertOut::Replace(v) => v,
                UpsertOut::InPlace => Vec::new(),
            };
            let mut p = Page::empty_leaf(self.owner());
            p.insert_key(0, key);
            p.insert_val(0, &v);
            p.total = 1;
            t.root = Some(self.fresh(p));
            return t;
        };

        let (r, split, _) = self.upsert_at(root, key, f, true);
        t.root = Some(self.grow(r, split));

        t
    }

    fn upsert_at<F>(
        &self,
        r: &Arc<Ref>,
        key: &[u8],
        f: F,
        edge: bool,
    ) -> (Arc<Ref>, Option<Arc<Ref>>, bool)
    where
        F: FnOnce(Option<&mut [u8]>) -> UpsertOut,
    {
        let p = self.fetch(r);
        if p.leaf {
            let (i, found) = p.search(key);
            let mut c = self.own(r, p);
            let cp = c.page();
            if found {
                if let UpsertOut::Replace(next) = f(Some(cp.val_mut(i))) {
                    cp.set_val(i, &next);
                }
            } else {
                let v = match f(None) {
                    UpsertOut::Replace(v) => v,
                    UpsertOut::InPlace => Vec::new(),
                };
                cp.insert_key(i, key);
                cp.insert_val(i, &v);
                cp.total += 1;
            }

            return self.split_if_full(c, found, edge);
        }

        let i = p.child_index(key);
        let child = p.kids[i].clone();
        let last = edge && i + 1 == p.kids.len();
        let (kid, split, found) = self.upsert_at(&child, key, f, last);

        if Arc::ptr_eq(&kid, &child) && split.is_none() && found && self.owns(&p) {
            return (r.clone(), None, true);
        }

        let mut c = self.own(r, p);
        let cp = c.page();
        {
            let kp = self.fetch(&kid);
            cp.sizes[i] = kp.total;
            cp.set_key(i, kp.min_key());
        }
        cp.kids[i] = kid.clone();
        if !found {
            cp.total += 1;
        }
        self.place(cp, i, split.as_ref(), last);

        self.split_if_full(c, found, edge)
    }

    pub fn update<F>(&self, key: &[u8], f: F) -> (Tree, bool)
    where
        F: FnOnce(&mut [u8]) -> UpsertOut,
    {
        let Some(root) = &self.root else {
            return (self.clone(), false);
        };

        let (r, split, found) = self.update_at(root, key, f, true);
        if !found {
            return (self.clone(), false);
        }

        let mut t = self.clone();
        t.root = Some(self.grow(r, split));

        (t, true)
    }

    fn update_at<F>(
        &self,
        r: &Arc<Ref>,
        key: &[u8],
        f: F,
        edge: bool,
    ) -> (Arc<Ref>, Option<Arc<Ref>>, bool)
    where
        F: FnOnce(&mut [u8]) -> UpsertOut,
    {
        let p = self.fetch(r);
        if p.leaf {
            let (i, found) = p.search(key);
            if !found {
                return (r.clone(), None, false);
            }

            let mut c = self.own(r, p);
            let cp = c.page();
            if let UpsertOut::Replace(next) = f(cp.val_mut(i)) {
                cp.set_val(i, &next);
            }

            return self.split_if_full(c, true, edge);
        }

        let i = p.child_index(key);
        let child = p.kids[i].clone();
        let last = edge && i + 1 == p.kids.len();
        let (kid, split, found) = self.update_at(&child, key, f, last);
        if !found {
            return (r.clone(), None, false);
        }

        if Arc::ptr_eq(&kid, &child) && split.is_none() && self.owns(&p) {
            return (r.clone(), None, true);
        }

        let mut c = self.own(r, p);
        let cp = c.page();
        cp.sizes[i] = self.fetch(&kid).total;
        cp.kids[i] = kid.clone();
        self.place(cp, i, split.as_ref(), last);

        self.split_if_full(c, true, edge)
    }

    pub fn delete(&self, key: &[u8]) -> (Tree, bool) {
        let Some(root) = &self.root else {
            return (self.clone(), false);
        };

        let (r, removed) = self.del_at(root, key);
        if !removed {
            return (self.clone(), false);
        }

        let mut t = self.clone();
        let Some(mut r) = r else {
            t.root = None;
            return (t, true);
        };

        let mut p = self.fetch(&r);
        if p.total == 0 {
            t.root = None;
            return (t, true);
        }

        while !p.leaf && p.kids.len() == 1 {
            let next = p.kids[0].clone();
            p = self.fetch(&next);
            r = next;
        }
        drop(p);

        t.root = Some(r);

        (t, true)
    }

    fn del_at(&self, r: &Arc<Ref>, key: &[u8]) -> (Option<Arc<Ref>>, bool) {
        let p = self.fetch(r);
        if p.leaf {
            let (i, found) = p.search(key);
            if !found {
                return (Some(r.clone()), false);
            }

            if p.len() == 1 {
                return (None, true);
            }

            let mut c = self.own(r, p);
            let cp = c.page();
            cp.remove_key(i);
            cp.remove_val(i);
            cp.total -= 1;

            return (Some(c.finish()), true);
        }

        let i = p.child_index(key);
        let child = p.kids[i].clone();
        let (kid, removed) = self.del_at(&child, key);
        if !removed {
            return (Some(r.clone()), false);
        }

        let mut c = self.own(r, p);
        let cp = c.page();
        cp.total = cp.total.wrapping_sub(1);

        let Some(kid) = kid else {
            if cp.kids.len() == 1 {
                return (None, true);
            }

            cp.remove_key(i);
            cp.kids.remove(i);
            cp.sizes.remove(i);

            return (Some(c.finish()), true);
        };

        let small = {
            let kp = self.fetch(&kid);
            cp.sizes[i] = kp.total;
            cp.set_key(i, kp.min_key());
            kp.len() < MIN_ENTRIES
        };
        cp.kids[i] = kid;

        if small {
            self.merge(cp, i);
        }

        (Some(c.finish()), true)
    }

    fn merge(&self, c: &mut Page, i: usize) {
        let mut j = i + 1;
        if j >= c.kids.len() {
            if i == 0 {
                return;
            }
            j = i - 1;
        }

        let (a, b) = if i < j { (i, j) } else { (j, i) };

        let (entries, bytes) = if b + 1 == c.kids.len() {
            (EDGE_ENTRIES, EDGE_BYTES)
        } else {
            (MAX_ENTRIES, MAX_BYTES)
        };
        let left = self.fetch(&c.kids[a]);
        let right = self.fetch(&c.kids[b]);
        if left.len() + right.len() > entries
            || left.keys.len() + left.vals.len() + right.keys.len() + right.vals.len() > bytes
        {
            return;
        }

        let mut merged = left.clone_owned(self.owner());
        let base = merged.keys.len() as u32;
        merged.keys.extend_from_slice(&right.keys);
        for &o in &right.koff[1..] {
            merged.koff.push(o + base);
        }

        if left.leaf {
            let vbase = merged.vals.len() as u32;
            merged.vals.extend_from_slice(&right.vals);
            for &o in &right.voff[1..] {
                merged.voff.push(o + vbase);
            }
        } else {
            merged.kids.extend(right.kids.iter().cloned());
            merged.sizes.extend_from_slice(&right.sizes);
        }
        merged.total = left.total + right.total;
        drop(left);
        drop(right);

        c.sizes[a] = merged.total;
        c.set_key(a, merged.min_key());
        c.kids[a] = self.fresh(merged);
        c.remove_key(b);
        c.kids.remove(b);
        c.sizes.remove(b);
    }

    pub fn rank(&self, key: &[u8]) -> usize {
        let Some(root) = &self.root else {
            return 0;
        };

        let mut rank = 0u64;
        let mut p = self.fetch(root);
        while !p.leaf {
            let i = p.child_index(key);
            for &s in &p.sizes[..i] {
                rank = rank.wrapping_add(s);
            }
            let next = self.fetch(&p.kids[i]);
            p = next;
        }

        let (i, _) = p.search(key);

        rank as usize + i
    }

    pub fn at(&self, index: i64) -> Option<(Slice, Slice)> {
        let root = self.root.as_ref()?;
        if index < 0 {
            return None;
        }

        let mut p = self.fetch(root);
        if index as u64 >= p.total {
            return None;
        }

        let mut idx = index as u64;
        while !p.leaf {
            let mut i = 0;
            while i + 1 < p.sizes.len() && idx >= p.sizes[i] {
                idx -= p.sizes[i];
                i += 1;
            }
            let next = self.fetch(&p.kids[i]);
            p = next;
        }

        let page = p.into_arc();
        let idx = idx as usize;

        Some((Slice::key(&page, idx), Slice::val(&page, idx)))
    }

    pub fn ascend_at(&self, index: i64, mut f: impl FnMut(&[u8], &[u8]) -> bool) {
        let Some(root) = &self.root else {
            return;
        };
        if index >= self.len() as i64 {
            return;
        }

        self.ascend_at_rec(root, index.max(0) as u64, &mut f);
    }

    fn ascend_at_rec(&self, r: &Arc<Ref>, mut index: u64, f: &mut Visit<'_>) -> bool {
        let p = self.fetch(r);
        if p.leaf {
            for i in index as usize..p.len() {
                if !f(p.key(i), p.val(i)) {
                    return false;
                }
            }
            return true;
        }

        for (kid, &size) in p.kids.iter().zip(&p.sizes) {
            if index >= size {
                index -= size;
                continue;
            }

            if !self.ascend_at_rec(kid, index, f) {
                return false;
            }
            index = 0;
        }

        true
    }

    pub fn ascend_from(&self, key: &[u8], mut f: impl FnMut(&[u8], &[u8]) -> bool) {
        let Some(root) = &self.root else {
            return;
        };

        self.ascend_from_rec(root, key, &mut f);
    }

    fn ascend_from_rec(&self, r: &Arc<Ref>, key: &[u8], f: &mut Visit<'_>) -> bool {
        let p = self.fetch(r);
        if p.leaf {
            let (start, _) = p.search(key);
            for i in start..p.len() {
                if !f(p.key(i), p.val(i)) {
                    return false;
                }
            }
            return true;
        }

        for kid in &p.kids[p.child_index(key)..] {
            if !self.ascend_from_rec(kid, key, f) {
                return false;
            }
        }

        true
    }

    pub fn descend_before(&self, key: &[u8], mut f: impl FnMut(&[u8], &[u8]) -> bool) {
        let Some(root) = &self.root else {
            return;
        };

        self.descend_before_rec(root, key, &mut f);
    }

    fn descend_before_rec(&self, r: &Arc<Ref>, key: &[u8], f: &mut Visit<'_>) -> bool {
        let p = self.fetch(r);
        if p.leaf {
            let (end, _) = p.search(key);
            for i in (0..end).rev() {
                if !f(p.key(i), p.val(i)) {
                    return false;
                }
            }
            return true;
        }

        for kid in p.kids[..=p.child_index(key)].iter().rev() {
            if !self.descend_before_rec(kid, key, f) {
                return false;
            }
        }

        true
    }

    pub fn descend_at(&self, index: i64, mut f: impl FnMut(&[u8], &[u8]) -> bool) {
        let Some(root) = &self.root else {
            return;
        };
        if index < 0 {
            return;
        }

        let total = self.fetch(root).total;
        let index = if index as u64 >= total {
            total.wrapping_sub(1)
        } else {
            index as u64
        };

        self.descend_at_rec(root, index, &mut f);
    }

    fn descend_at_rec(&self, r: &Arc<Ref>, mut index: u64, f: &mut Visit<'_>) -> bool {
        let p = self.fetch(r);
        if p.leaf {
            let mut i = index as i64;
            while i >= 0 {
                if !f(p.key(i as usize), p.val(i as usize)) {
                    return false;
                }
                i -= 1;
            }
            return true;
        }

        let mut i = 0;
        while i + 1 < p.sizes.len() && index >= p.sizes[i] {
            index -= p.sizes[i];
            i += 1;
        }

        loop {
            if !self.descend_at_rec(&p.kids[i], index, f) {
                return false;
            }
            if i == 0 {
                break;
            }
            index = p.sizes[i - 1].wrapping_sub(1);
            i -= 1;
        }

        true
    }

    pub fn from_sorted<K, V>(ld: Option<Arc<dyn Loader>>, keys: &[K], vals: Option<&[V]>) -> Tree
    where
        K: AsRef<[u8]>,
        V: AsRef<[u8]>,
    {
        let mut t = Tree::new(ld);
        if keys.is_empty() {
            return t;
        }

        let per = MAX_ENTRIES * 3 / 4;
        let mut level: Vec<Arc<Ref>> = Vec::new();
        let mut start = 0;
        while start < keys.len() {
            let mut p = Page::empty_leaf(0);
            let mut i = start;
            while i < keys.len() && p.len() < per && p.keys.len() + p.vals.len() < MAX_BYTES / 2 {
                p.keys.extend_from_slice(keys[i].as_ref());
                p.koff.push(p.keys.len() as u32);
                if let Some(vals) = vals {
                    p.vals.extend_from_slice(vals[i].as_ref());
                }
                p.voff.push(p.vals.len() as u32);
                i += 1;
            }
            p.total = p.len() as u64;
            start += p.len();
            level.push(Ref::new(Arc::new(p)));
        }

        while level.len() > 1 {
            let mut next = Vec::new();
            for group in level.chunks(per) {
                let mut p = Page::internal(0);
                for kid in group {
                    let Some(kp) = kid.resident() else {
                        unreachable!()
                    };
                    p.keys.extend_from_slice(kp.min_key());
                    p.koff.push(p.keys.len() as u32);
                    p.kids.push(kid.clone());
                    p.sizes.push(kp.total);
                    p.total += kp.total;
                }
                next.push(Ref::new(Arc::new(p)));
            }
            level = next;
        }

        t.root = level.pop();

        t
    }

    pub fn equal(&self, o: &Tree) -> bool {
        match (&self.root, &o.root) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }

    pub fn for_each_dirty(
        &self,
        mut f: impl FnMut(&Arc<Ref>, &Arc<Page>) -> Result<(), BoxError>,
    ) -> Result<(), BoxError> {
        if let Some(tok) = &self.tok {
            tok.publish();
        }
        match &self.root {
            None => Ok(()),
            Some(r) => for_each_dirty(r, &mut f),
        }
    }

    fn height(&self, root: &Arc<Ref>) -> usize {
        let mut h = 1;
        let mut p = self.fetch(root);
        while !p.leaf {
            let next = self.fetch(&p.kids[0]);
            p = next;
            h += 1;
        }

        h
    }

    pub fn walk_stored(&self, mut f: impl FnMut(u64, u32)) {
        let Some(root) = &self.root else {
            return;
        };

        self.walk_stored_rec(root, self.height(root), &mut f);
    }

    fn walk_stored_rec(&self, r: &Arc<Ref>, level: usize, f: &mut dyn FnMut(u64, u32)) {
        let id = r.id();
        if id != 0 {
            f(id, r.size());
        }

        if level == 1 {
            return;
        }

        let p = self.fetch(r);
        for kid in &p.kids {
            self.walk_stored_rec(kid, level - 1, f);
        }
    }

    pub fn scan(&self, mut f: impl FnMut(&[u8], &[u8]) -> bool) {
        let Some(root) = &self.root else {
            return;
        };

        self.scan_rec(root, self.height(root), &mut f);
    }

    fn scan_rec(&self, r: &Arc<Ref>, level: usize, f: &mut Visit<'_>) -> bool {
        if level > 1 {
            let p = self.fetch(r);
            for kid in &p.kids {
                if !self.scan_rec(kid, level - 1, f) {
                    return false;
                }
            }
            return true;
        }

        let p = match self.in_memory(r) {
            Some(p) => p,
            None => match self.ld.as_ref().and_then(|ld| ld.peek(r)) {
                None => self.fetch(r),
                Some(Ok(p)) => PageRef(p),
                Some(Err(err)) => {
                    panic_any(format!("pagetree: cannot read page {}: {}", r.id(), err))
                }
            },
        };

        for i in 0..p.len() {
            if !f(p.key(i), p.val(i)) {
                return false;
            }
        }

        true
    }

    pub fn preload(&self, mut victim: impl FnMut(u64) -> bool) -> Noted {
        let mut noted = Noted::default();
        let Some(root) = &self.root else {
            return noted;
        };

        let height = self.height(root);
        let mut path = Vec::new();
        self.preload_rec(root, height, &mut victim, &mut path, &mut noted);

        noted
    }

    fn preload_rec(
        &self,
        r: &Arc<Ref>,
        level: usize,
        victim: &mut dyn FnMut(u64) -> bool,
        path: &mut Vec<(Arc<Ref>, bool)>,
        noted: &mut Noted,
    ) {
        let id = r.id();
        if id != 0 && victim(id) {
            if level == 1 {
                drop(self.fetch(r));
            }
            noted.note(r, path);
        }
        if level == 1 {
            return;
        }

        let p = self.fetch(r);
        path.push((r.clone(), false));
        for kid in &p.kids {
            self.preload_rec(kid, level - 1, victim, path, noted);
        }
        path.pop();
    }

    pub fn pin_nodes(&self, noted: &Noted, pins: &mut Pins) {
        pins.nodes.reserve(noted.nodes.len());
        for r in &noted.nodes {
            let id = r.id();
            if id == 0 || pins.nodes.contains_key(&id) {
                continue;
            }
            let p = self.fetch(r).into_arc();
            pins.nodes.insert(id, p);
        }
    }

    pub fn pin_victims(&self, noted: &mut Noted, limit: usize, pins: &mut Pins) -> usize {
        noted.batch.clear();
        let mut n = 0;
        while n < limit {
            let Some(v) = noted.victims.pop_front() else {
                break;
            };
            let id = v.r.id();
            if id != 0 && !pins.batch.contains_key(&id) {
                let p = match pins.nodes.get(&id) {
                    Some(p) => p.clone(),
                    None => self.fetch(&v.r).into_arc(),
                };
                pins.batch.insert(id, p);
            }
            noted.batch.push(v);
            n += 1;
        }

        n
    }

    fn fetch_pinned(&self, r: &Arc<Ref>, pins: &Pins) -> PageRef {
        match pins.get(r) {
            Some(p) => {
                if !r.hot.load(Ordering::Relaxed) {
                    r.hot.store(true, Ordering::Relaxed);
                }
                PageRef(p)
            }
            None => {
                if self.in_memory(r).is_none() {
                    pins.cold.fetch_add(1, Ordering::Relaxed);
                }
                self.fetch(r)
            }
        }
    }

    pub fn relocate(&self, mut victim: impl FnMut(u64) -> bool, limit: usize) -> (Tree, usize) {
        let Some(root) = &self.root else {
            return (self.clone(), 0);
        };

        let mut moved = 0;
        let mut t = self.clone();
        let height = self.height(root);
        t.root = Some(self.relocate_rec(root, height, &mut victim, &mut moved, limit));

        (t, moved)
    }

    fn relocate_rec(
        &self,
        r: &Arc<Ref>,
        level: usize,
        victim: &mut dyn FnMut(u64) -> bool,
        moved: &mut usize,
        limit: usize,
    ) -> Arc<Ref> {
        let is_victim = r.id() != 0 && victim(r.id()) && *moved < limit;
        if level == 1 && !is_victim {
            return r.clone();
        }

        let p = self.fetch(r);
        let kids = if level > 1 {
            p.kids.clone()
        } else {
            Vec::new()
        };
        let mut pending = Some(p);
        let mut c = None;
        if is_victim {
            c = pending.take().map(|p| self.own(r, p));
            *moved += 1;
        }

        for (i, kid) in kids.iter().enumerate() {
            let nk = self.relocate_rec(kid, level - 1, victim, moved, limit);
            if Arc::ptr_eq(&nk, kid) {
                continue;
            }
            if c.is_none() {
                c = pending.take().map(|p| self.own(r, p));
            }
            if let Some(c) = c.as_mut() {
                c.page().kids[i] = nk;
            }
        }
        drop(pending);

        match c {
            Some(c) => c.finish(),
            None => r.clone(),
        }
    }

    pub fn relocate_noted(&self, noted: &Noted, pins: &Pins) -> (Tree, usize) {
        let (t, moved, _) = self.relocate_noted_walk(noted, pins);
        (t, moved)
    }

    #[doc(hidden)]
    pub fn relocate_noted_walk(&self, noted: &Noted, pins: &Pins) -> (Tree, usize, Walk) {
        let mut walk = Walk::default();
        let Some(root) = &self.root else {
            return (self.clone(), 0, walk);
        };

        let mut targets = Vec::with_capacity(noted.batch.len());
        for v in &noted.batch {
            walk.targets += 1;
            let Some(p) = pins.get(&v.r) else {
                continue;
            };
            let key = if p.is_empty() {
                Vec::new()
            } else {
                p.min_key().to_vec()
            };
            targets.push(Target {
                id: v.r.id(),
                key,
                path: &v.path,
            });
        }
        targets.sort_by(|a, b| compare_keys(&a.key, &b.key));
        let targets: Vec<(usize, &Target<'_>)> = targets
            .iter()
            .filter(|t| leads(root, t))
            .map(|t| (0, t))
            .collect();
        if targets.is_empty() {
            return (self.clone(), 0, walk);
        }

        let mut moved = 0;
        let mut t = self.clone();
        t.root = Some(self.restrict_rec(root, &targets, &mut moved, pins, &mut walk));

        (t, moved, walk)
    }

    fn restrict_rec(
        &self,
        r: &Arc<Ref>,
        targets: &[(usize, &Target<'_>)],
        moved: &mut usize,
        pins: &Pins,
        walk: &mut Walk,
    ) -> Arc<Ref> {
        walk.nodes += 1;
        walk.examined += targets.len();
        let id = r.id();
        let is_victim = id != 0 && targets.iter().any(|&(_, t)| t.id == id);

        let p = self.fetch_pinned(r, pins);
        let mut routes: Vec<(usize, &Target<'_>)> = Vec::new();
        if !p.leaf {
            for &(_, t) in targets {
                if let Some(i) = route(&p, t) {
                    routes.push((i, t));
                }
            }
            routes.sort_by_key(|&(i, _)| i);
        }

        let mut changed: Vec<(usize, Arc<Ref>)> = Vec::new();
        let mut start = 0;
        while start < routes.len() {
            let i = routes[start].0;
            let mut end = start + 1;
            while end < routes.len() && routes[end].0 == i {
                end += 1;
            }
            let kid = &p.kids[i];
            let nk = self.restrict_rec(kid, &routes[start..end], moved, pins, walk);
            if !Arc::ptr_eq(&nk, kid) {
                changed.push((i, nk));
            }
            start = end;
        }

        if !is_victim && changed.is_empty() {
            return r.clone();
        }
        if is_victim {
            *moved += 1;
        }
        let mut c = self.own(r, p);
        for (i, nk) in changed {
            c.page().kids[i] = nk;
        }

        c.finish()
    }
}

#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Walk {
    pub nodes: usize,
    pub examined: usize,
    pub targets: usize,
}

struct Target<'a> {
    id: u64,
    key: Vec<u8>,
    path: &'a [u64],
}

fn leads(kid: &Arc<Ref>, t: &Target<'_>) -> bool {
    let id = kid.id();
    id == 0 || id == t.id || t.path.contains(&id)
}

fn route(p: &Page, t: &Target<'_>) -> Option<usize> {
    let i = p.child_index(&t.key);
    if leads(&p.kids[i], t) {
        return Some(i);
    }

    p.kids.iter().position(|k| {
        let id = k.id();
        id != 0 && (id == t.id || t.path.contains(&id))
    })
}

fn for_each_dirty(r: &Arc<Ref>, f: &mut DirtyVisit<'_>) -> Result<(), BoxError> {
    if r.id() != 0 {
        return Ok(());
    }

    let Some(p) = r.resident() else {
        return Err(errors::new("pagetree: an unwritten page is not in memory"));
    };

    if !p.leaf {
        for kid in &p.kids {
            for_each_dirty(kid, f)?;
        }
    }

    f(r, &p)
}

use std::sync::Arc;

use crate::durable::{self, split_page_id};
use crate::gocompat::errors::{self, BoxError};
use crate::pagetree::{Page, Ref, Tree};

use super::engine::Engine;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum PageKind {
    Documents,
    Ids,
    Index,
}

pub struct PageRead<'a> {
    pub entity: &'a [u8],
    pub kind: PageKind,
    pub segment: u32,
    pub offset: i64,
    pub bytes: i64,
    pub page: Result<Arc<Page>, BoxError>,
}

struct Walk<'a, F> {
    entity: &'a [u8],
    kind: PageKind,
    visit: &'a mut F,
}

impl<F: FnMut(PageRead<'_>)> Walk<'_, F> {
    fn tree(&mut self, t: &Tree) -> bool {
        let (Some(root), Some(loader)) = (t.root(), t.loader()) else {
            return true;
        };

        let mut leaves_at: Option<usize> = None;
        let mut highest_damage: Option<usize> = None;
        let mut stack: Vec<(Arc<Ref>, usize)> = vec![(root.clone(), 0)];
        while let Some((r, depth)) = stack.pop() {
            let read = loader.peek(&r).unwrap_or_else(|| {
                Err(errors::new(
                    "pagetree: this loader cannot read a page without keeping it",
                ))
            });
            match &read {
                Ok(p) if p.leaf() => leaves_at = Some(depth),
                Ok(p) => stack.extend(p.kids().iter().rev().map(|kid| (kid.clone(), depth + 1))),
                Err(_) => {
                    highest_damage = Some(highest_damage.map_or(depth, |d| d.min(depth)));
                }
            }
            if r.id() == 0 && read.is_ok() {
                continue;
            }

            let (segment, offset) = split_page_id(r.id());
            (self.visit)(PageRead {
                entity: self.entity,
                kind: self.kind,
                segment,
                offset,
                bytes: i64::from(r.size()) + durable::PAGE_HEADER_SIZE,
                page: read,
            });
        }

        match (highest_damage, leaves_at) {
            (None, _) => true,
            (Some(damage), Some(leaves)) => damage == leaves,
            (Some(_), None) => false,
        }
    }
}

impl Engine {
    pub fn read_pages(&self, mut visit: impl FnMut(PageRead<'_>)) -> bool {
        let mut every_page_seen = true;
        for ent in self.all_entities() {
            let root = ent.root.load_full();
            let indexes = root.indexes.values().filter(|idx| idx.ready);
            let trees = [
                (PageKind::Documents, &root.slots),
                (PageKind::Ids, &root.ids),
            ]
            .into_iter()
            .chain(indexes.map(|idx| (PageKind::Index, &idx.tree)));
            for (kind, tree) in trees {
                let mut walk = Walk {
                    entity: &ent.name,
                    kind,
                    visit: &mut visit,
                };
                every_page_seen &= walk.tree(tree);
            }
        }

        every_page_seen
    }

    pub fn page_file_bytes(&self) -> i64 {
        self.pages.segment_sizes().values().sum()
    }

    pub fn preloads_documents(&self) -> bool {
        self.inline
    }
}

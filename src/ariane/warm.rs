use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::gocompat::json::Value;

use super::backlog::{SETTLE_INLINE_OPS, change_ops};
use super::engine::Engine;
use super::entity::{DocRef, Entity, Root, Slot, decode_map};
use super::indexkey::seq_key;

#[derive(Clone)]
pub(crate) struct Warm {
    pub(crate) lsn: u64,
    pub(crate) gen_: u64,
    pub(crate) doc: DocRef,
}

impl Warm {
    pub(crate) fn valid(&self, s: &Slot, gen_: u64) -> bool {
        self.lsn == s.lsn && self.gen_ == gen_
    }
}

pub(crate) fn quietly(f: impl FnOnce()) {
    let _ = catch_unwind(AssertUnwindSafe(f));
}

pub(crate) struct WarmDoc<'a> {
    pub(crate) id: &'a [u8],
    pub(crate) put: bool,
    pub(crate) new: Option<&'a Value>,
}

struct Clear<'a>(&'a AtomicBool);

impl Drop for Clear<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Engine {
    pub(crate) fn warmed_doc(&self, warm: Option<&Warm>, s: &Slot, r: &Root) -> Option<DocRef> {
        let w = warm.filter(|w| w.valid(s, r.gen_))?;
        let _ = self.cache.get(s.lsn, r.owner(s.seq));
        Some(w.doc.clone())
    }

    pub(crate) fn warm_old(&self, entity: &[u8], r: &Root, s: &Slot) -> Option<Warm> {
        let doc = match self.cache.peek(s.lsn, r.owner(s.seq)) {
            Some(b) => decode_map(&b),
            None => decode_map(&self.journal().read_value(s.loc, &s.expected(entity)).ok()?),
        };
        let doc = doc.ok()?.map(|m| Arc::new(Value::Object(m)));

        Some(Warm {
            lsn: s.lsn,
            gen_: r.gen_,
            doc,
        })
    }

    pub(crate) fn warm_slots<'a>(&self, ent: &Entity, ids: impl Iterator<Item = &'a [u8]>) {
        quietly(|| {
            let r = ent.root.load_full();
            for id in ids {
                let _ = r.slot_by_id(id);
            }
        });
    }

    pub(crate) fn warm_docs(
        &self,
        ent: &Entity,
        docs: &[WarmDoc<'_>],
        old_wanted: bool,
        out: &mut [Option<Warm>],
    ) {
        quietly(|| {
            let r: Arc<Root> = ent.root.load_full();
            let old_wanted = old_wanted && (!r.indexes.is_empty() || ent.watched.load().is_some());
            let leaves = old_wanted && !(self.opts.background && ent.backlog.active());

            let mut next = r.next_seq;
            for (i, d) in docs.iter().enumerate() {
                let slot = r.slot_by_id(d.id);
                if slot.is_none() && d.put {
                    let _ = r.slots.get(&seq_key(next));
                }
                if !old_wanted {
                    continue;
                }

                let old = match &slot {
                    Some(s) => self.warm_old(&ent.name, &r, s),
                    None => None,
                };
                let seq = match &slot {
                    Some(s) => s.seq,
                    None if d.put => {
                        let s = next;
                        next = next.wrapping_add(1);
                        s
                    }
                    None => continue,
                };

                if leaves {
                    let old_doc = old.as_ref().and_then(|w| w.doc.as_deref());
                    for idx in r.indexes.values().filter(|idx| idx.ready) {
                        for op in change_ops(&idx.spec, seq, old_doc, d.new) {
                            let _ = idx.tree.get(&op.key);
                        }
                    }
                }

                out[i] = old;
            }
        });
    }

    pub(crate) fn warm_backlog(&self, ent: &Entity) {
        let b = &ent.backlog;
        if !b.lagging.load(Ordering::SeqCst) || ent.apply.try_lock().is_some() {
            return;
        }
        if b.warming.swap(true, Ordering::AcqRel) {
            return;
        }
        let _clear = Clear(&b.warming);

        let mut keys: BTreeMap<Vec<u8>, Vec<Vec<u8>>> = BTreeMap::new();
        {
            let st = b.mu.lock();
            let mut left = SETTLE_INLINE_OPS as usize;
            for (name, ops) in st.ops.iter() {
                if left == 0 {
                    break;
                }
                let take = ops.len().min(left);
                left -= take;
                keys.entry(name.clone())
                    .or_default()
                    .extend(ops[..take].iter().map(|op| op.key.clone()));
            }
        }

        quietly(|| {
            let r = ent.root.load_full();
            for (name, mut list) in keys {
                let Some(idx) = r.indexes.get(&name) else {
                    continue;
                };
                if !idx.ready {
                    continue;
                }
                list.sort_unstable();
                list.dedup();
                for k in list {
                    let _ = idx.tree.get(&k);
                }
            }
        });
    }

    pub(crate) fn warm_pass(&self, ent: &Entity, pass: u64) -> BTreeMap<u32, Warm> {
        let seqs: Vec<u32> = {
            let st = ent.apply.lock();
            match st.passes.get(&pass) {
                Some(p) => p.before.keys().copied().collect(),
                None => Vec::new(),
            }
        };

        let mut out: BTreeMap<u32, Warm> = BTreeMap::new();
        quietly(|| {
            let r = ent.root.load_full();
            for seq in seqs {
                let Some(s) = r.slot_by_seq(seq) else {
                    continue;
                };
                if let Some(w) = self.warm_old(&ent.name, &r, &s) {
                    out.insert(seq, w);
                }
            }
        });

        out
    }
}

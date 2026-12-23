use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use crate::gocompat::binary;
use crate::gocompat::json::{self, RawMessage};
use crate::json_struct;
use crate::pagetree::Tree;

use super::checkpoint::Manifest;
use super::engine::{ENGINE_LOG, Engine, add_type_locked};
use super::entity::{decode_slot_value, seq_of};

json_struct! {
    #[derive(Default)]
    struct RawEntity {
        pub name: RawMessage => "name",
    }
}

json_struct! {
    #[derive(Default)]
    struct RawNames {
        pub types: Vec<RawMessage> => "types" [omitempty],
        pub entities: Vec<RawEntity> => "entities" [omitempty],
    }
}

pub(crate) fn inexact(name: &[u8]) -> bool {
    std::str::from_utf8(name).map_or(true, |s| s.contains('\u{fffd}'))
}

fn replaced_bytes(raw: &RawMessage, name: &[u8]) -> usize {
    json::marshal(&name.to_vec()).map_or(0, |plain| raw.0.len().saturating_sub(plain.len()) / 3)
}

impl Engine {
    pub(crate) fn exact_names(&self, m: &Arc<Manifest>) -> (Arc<Manifest>, bool) {
        let raw = self.ckpt.lock().manifests.last().map(<[u8]>::to_vec);
        let Some(raw) = raw.filter(|r| r.windows(6).any(|w| w == br"\ufffd")) else {
            return (m.clone(), false);
        };
        let mut names = RawNames::default();
        if json::unmarshal(&raw, &mut names).is_err()
            || names.types.len() != m.types.len()
            || names.entities.len() != m.entities.len()
        {
            return (m.clone(), false);
        }

        let mut out = (**m).clone();
        out.types = names
            .types
            .iter()
            .zip(&m.types)
            .filter(|(raw, name)| replaced_bytes(raw, name) == 0)
            .map(|(_, name)| name.clone())
            .collect();
        out.entities.clear();

        let mut recovered: Vec<Vec<u8>> = Vec::new();
        let mut damaged = out.types.len() != m.types.len();
        for (me, raw) in m.entities.iter().zip(&names.entities) {
            let replaced = replaced_bytes(&raw.name, &me.name);
            if replaced == 0 {
                out.entities.push(me.clone());
                continue;
            }
            damaged = true;

            let slots = self.open_tree(&me.slots);
            let documents = slots.len();
            if documents == 0 {
                continue;
            }

            let exact = me.name.len().checked_sub(2 * replaced).and_then(|len| {
                (0..documents).find_map(|i| self.name_before(&slots, i, len, &raw.name))
            });
            let mut me = me.clone();
            match exact.filter(|name| !recovered.contains(name)) {
                Some(name) => me.name = name,
                None => {
                    let free = self.free_name(m, &recovered, &me.name);
                    ENGINE_LOG.error(
                        "the exact name of an entity cannot be read from the log, the entity is loaded under another name",
                        crate::kv!["entity" => free.as_slice(), "manifest_name" => me.name.as_slice(), "documents" => documents],
                    );
                    me.name = free;
                }
            }
            recovered.push(me.name.clone());
            out.entities.push(me);
        }
        out.types.append(&mut recovered);

        (Arc::new(out), damaged)
    }

    fn name_before(
        &self,
        slots: &Tree,
        at: usize,
        len: usize,
        raw: &RawMessage,
    ) -> Option<Vec<u8>> {
        let slot = catch_unwind(AssertUnwindSafe(|| {
            slots
                .at(at as i64)
                .map(|(k, v)| decode_slot_value(seq_of(&k), &v))
        }))
        .ok()??;

        let mut head = Vec::new();
        binary::append_uvarint(&mut head, len as u64);
        let mut tail = Vec::new();
        binary::append_uvarint(&mut tail, slot.id.len() as u64);
        tail.extend_from_slice(&slot.id);
        binary::append_uvarint(&mut tail, u64::from(slot.loc.length));

        let before = self
            .journal()
            .read_before(slot.loc, head.len() + len + tail.len())?;
        let name = before
            .strip_prefix(head.as_slice())?
            .strip_suffix(tail.as_slice())?
            .to_vec();

        (json::marshal(&name).ok()? == raw.0).then_some(name)
    }

    fn free_name(&self, m: &Manifest, recovered: &[Vec<u8>], damaged: &[u8]) -> Vec<u8> {
        let mut n = 1usize;
        loop {
            let mut name = damaged.to_vec();
            name.extend_from_slice(format!("-unreadable-{n}").as_bytes());
            if !recovered.contains(&name)
                && !m.types.contains(&name)
                && !m.entities.iter().any(|e| e.name == name)
            {
                return name;
            }
            n += 1;
        }
    }

    pub(crate) fn list_hidden_names(&self, damaged: bool) {
        let names: Vec<Vec<u8>> = self
            .catalog
            .read()
            .entities
            .keys()
            .filter(|name| std::str::from_utf8(name).is_err() || (damaged && inexact(name)))
            .cloned()
            .collect();

        for name in names {
            let documents = self.snapshot(&name).len();
            if documents == 0 && !self.type_exists(&name) {
                continue;
            }
            add_type_locked(&mut self.catalog.write().types, &name);
            if std::str::from_utf8(&name).is_ok() {
                continue;
            }
            ENGINE_LOG.warn(
                "an entity name is not valid UTF-8, backups are refused until the entity is copied to a new name and deleted",
                crate::kv!["entity" => name.as_slice(), "documents" => documents],
            );
        }
    }
}

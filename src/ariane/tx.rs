use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use crate::durable::find_errno;
use crate::gocompat::errors::{self, BoxError};
use crate::gocompat::json::{self, Map, Value};
use crate::journal::{self, Kind, Record, Ticket};
use crate::log;
use crate::schema::SCHEMA_ENTITY;
use crate::sync::MutexGuard;

use super::engine::{ENGINE_LOG, Engine, Error, WRITE_FAILURES};
use super::entity::{
    DocRef, Entity, EntityState, Prepared, decode_doc, decode_map, is_too_deep_inferred_schema,
};
use super::indexkey::{RefPath, limited_document_refs, unique_document_refs};
use super::later;
use super::unreadable::Unreadable;
use super::warm::{Warm, WarmDoc};

const OPTIMISTIC_ATTEMPTS: usize = 8;
const SEQ_RESERVE: u64 = 1 << 16;
const MAX_SEQ: u64 = u32::MAX as u64 - SEQ_RESERVE;
pub const FAILED_WRITE_WAIT: Duration = Duration::from_secs(2);
pub(super) const RETRY_FIRST: Duration = Duration::from_millis(20);
pub(super) const RETRY_MAX: Duration = Duration::from_secs(1);

struct TxOp {
    kind: Kind,
    entity: Vec<u8>,
    id: Vec<u8>,
    value: Vec<u8>,
    doc: DocRef,
    refs: Option<Arc<[RefPath]>>,
    bytes: Option<Arc<[u8]>>,
}

struct Decoded {
    ptr: usize,
    len: usize,
    _keep: Option<Arc<[u8]>>,
    doc: Option<Arc<Map>>,
}

pub struct Tx<'e> {
    e: &'e Engine,
    reads: BTreeMap<Vec<u8>, u64>,
    ops: Vec<TxOp>,
    overlay: HashMap<Vec<u8>, usize>,
    resets: BTreeSet<Vec<u8>>,
    clear: bool,
    decoded: HashMap<Vec<u8>, Decoded>,
    failure: Option<BoxError>,
    ensured: BTreeSet<Vec<u8>>,
    rehearsal: bool,
}

struct Writing<'e>(&'e Engine);

impl Drop for Writing<'_> {
    fn drop(&mut self) {
        self.0.writers.done();
    }
}

fn doc_key(entity: &[u8], id: &[u8]) -> Vec<u8> {
    let mut k = Vec::with_capacity(entity.len() + 1 + id.len());
    k.extend_from_slice(entity);
    k.push(0);
    k.extend_from_slice(id);
    k
}

fn try_lock_all(ents: &[Arc<Entity>]) -> Option<Vec<MutexGuard<'_, EntityState>>> {
    let mut guards = Vec::with_capacity(ents.len());
    for ent in ents {
        guards.push(ent.try_lock_for_commit()?);
    }

    Some(guards)
}

fn split_doc_key(key: &[u8]) -> (&[u8], &[u8]) {
    match key.iter().position(|&c| c == 0) {
        Some(i) => (&key[..i], &key[i + 1..]),
        None => (key, b""),
    }
}

pub enum TxBytes<'a> {
    Overlay(&'a [u8]),
    Stored(Arc<[u8]>),
}

impl std::ops::Deref for TxBytes<'_> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            TxBytes::Overlay(b) => b,
            TxBytes::Stored(b) => b,
        }
    }
}

impl Engine {
    fn new_tx(&self) -> Tx<'_> {
        Tx {
            e: self,
            reads: BTreeMap::new(),
            ops: Vec::new(),
            overlay: HashMap::new(),
            resets: BTreeSet::new(),
            clear: false,
            decoded: HashMap::new(),
            failure: None,
            ensured: BTreeSet::new(),
            rehearsal: false,
        }
    }

    fn writing(&self) -> Writing<'_> {
        self.writers.add(1);
        Writing(self)
    }

    pub fn update<F>(&self, mut f: F) -> Result<(), BoxError>
    where
        F: FnMut(&mut Tx<'_>) -> Result<(), BoxError>,
    {
        if self.closed.load(Ordering::SeqCst) {
            return Err(Box::new(Error::Closed));
        }

        let _writing = self.writing();

        self.wait_for_dirty();
        self.wait_for_backlog();

        let mut attempt = 0usize;
        loop {
            let mut tx = self.new_tx();
            let result = f(&mut tx);
            if let Some(err) = tx.failure.take() {
                return Err(err);
            }
            result?;

            match self.commit(&mut tx) {
                Err(err) if super::engine::is_error(err.as_ref(), Error::Conflict) => {
                    self.stats.conflicts.fetch_add(1, Ordering::SeqCst);
                    if attempt + 1 >= OPTIMISTIC_ATTEMPTS {
                        let mut names = self.written_entities(&tx);
                        names.extend(tx.read_entities());
                        return self.update_locked(names, &mut f);
                    }
                    if attempt > 4 {
                        std::thread::sleep(Duration::from_micros(attempt as u64 * 50));
                    }
                    attempt += 1;
                }
                Err(err) => return Err(err),
                Ok(ticket) => return self.finish(&ticket, tx.ops.len()),
            }
        }
    }

    pub(crate) fn rehearse<F>(&self, mut f: F) -> Result<(), BoxError>
    where
        F: FnMut(&mut Tx<'_>) -> Result<(), BoxError>,
    {
        if self.closed.load(Ordering::SeqCst) {
            return Err(Box::new(Error::Closed));
        }

        let _writing = self.writing();
        let mut tx = self.new_tx();
        tx.rehearsal = true;
        let result = f(&mut tx);
        if let Some(err) = tx.failure.take() {
            return Err(err);
        }

        result
    }

    fn update_locked<F>(&self, mut names: BTreeSet<Vec<u8>>, f: &mut F) -> Result<(), BoxError>
    where
        F: FnMut(&mut Tx<'_>) -> Result<(), BoxError>,
    {
        let mut created: BTreeSet<Vec<u8>> = BTreeSet::new();
        loop {
            let ents: Vec<Arc<Entity>> = names
                .iter()
                .filter_map(|n| self.entity(n, created.contains(n)))
                .collect();
            let guards: Vec<MutexGuard<'_, EntityState>> =
                ents.iter().map(|ent| ent.lock_for_commit()).collect();

            let mut tx = self.new_tx();
            let result = f(&mut tx);
            if let Some(err) = tx.failure.take() {
                return Err(err);
            }
            result?;

            let written = self.written_entities(&tx);
            let held = |n: &Vec<u8>| ents.iter().any(|ent| ent.name == *n);
            let mut missing: Vec<Vec<u8>> = written.iter().filter(|n| !held(n)).cloned().collect();
            created.extend(missing.iter().cloned());
            for n in tx.read_entities() {
                if !held(&n) && self.entity(&n, false).is_some() {
                    missing.push(n);
                }
            }

            if !missing.is_empty() {
                drop(guards);
                names.extend(missing);
                continue;
            }

            if tx.ops.is_empty() {
                return Ok(());
            }

            if let Some(err) = self.write_refusal()
                && (tx.adds_data() || self.journal().failure().is_some() || self.refuses_deletes())
            {
                return Err(self.refuse(err));
            }

            let sorted: Vec<Vec<u8>> = written.into_iter().collect();
            match self.commit_held(&mut tx, &sorted, &ents, guards, Vec::new()) {
                Err(err) if super::engine::is_error(err.as_ref(), Error::Conflict) => {
                    self.stats.conflicts.fetch_add(1, Ordering::SeqCst);
                }
                Err(err) => return Err(err),
                Ok(ticket) => return self.finish(&ticket, tx.ops.len()),
            }
        }
    }

    fn finish(&self, ticket: &Ticket, ops: usize) -> Result<(), BoxError> {
        let until = self.brake_until(ops);
        if until.is_some() {
            self.stats.braked_writes.fetch_add(1, Ordering::SeqCst);
        }
        if self.put_off(ticket, until) {
            return Ok(());
        }
        self.wait_here(ticket)?;
        if ticket.mode().is_some() {
            later::note_stored();
        }
        if let Some(until) = until {
            self.bell.wait_until(until);
        }

        Ok(())
    }

    fn has_room(&self, tx: &Tx<'_>) -> bool {
        let mut puts: BTreeMap<&[u8], Vec<&[u8]>> = BTreeMap::new();
        for op in &tx.ops {
            if op.kind == journal::KIND_DOC_PUT {
                puts.entry(op.entity.as_slice()).or_default().push(&op.id);
            }
        }

        for (entity, ids) in puts {
            let root = match self.entity(entity, false) {
                Some(ent) if !tx.clear && !tx.resets.contains(entity) => ent.root.load_full(),
                _ => continue,
            };
            let next = u64::from(root.next_seq);
            if next + ids.len() as u64 <= MAX_SEQ {
                continue;
            }

            let fresh: BTreeSet<&[u8]> = ids
                .into_iter()
                .filter(|id| root.slot_by_id(id).is_none())
                .collect();
            if next + fresh.len() as u64 > MAX_SEQ {
                return false;
            }
        }

        true
    }

    fn written_entities(&self, tx: &Tx<'_>) -> BTreeSet<Vec<u8>> {
        let mut names: BTreeSet<Vec<u8>> = BTreeSet::new();
        for op in &tx.ops {
            if matches!(
                op.kind,
                journal::KIND_DOC_PUT | journal::KIND_DOC_DELETE | journal::KIND_ENTITY_RESET
            ) {
                names.insert(op.entity.clone());
            }
        }

        if tx.clear {
            for name in self.catalog.read().entities.keys() {
                names.insert(name.clone());
            }
        }

        names
    }

    pub(crate) fn wait_durable(&self, ticket: &Ticket) -> Result<(), BoxError> {
        if self.put_off(ticket, None) {
            return Ok(());
        }

        self.wait_here(ticket)?;
        if ticket.mode().is_some() {
            later::note_stored();
        }

        Ok(())
    }

    pub(super) fn log_write_failure(&self, err: &BoxError) {
        let occupied = matches!(
            errors::find::<journal::Error>(err.as_ref()),
            Some(journal::Error::SegmentHoldsData { .. })
        );
        if !occupied {
            let (suppressed, ok) = WRITE_FAILURES.allow("log");
            if ok {
                ENGINE_LOG.error(
                    "log write failed, writes are refused until the disk accepts them",
                    &log::with_suppressed(crate::kv!["err" => log::display(err)], suppressed),
                );
            }
        }
    }

    pub(super) fn wait_here(&self, ticket: &Ticket) -> Result<(), BoxError> {
        let Err(mut err) = ticket.wait() else {
            return Ok(());
        };

        self.log_write_failure(&err);

        let mut delay = RETRY_FIRST;
        let deadline = Instant::now() + FAILED_WRITE_WAIT;
        while !self.closed.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(delay);
            delay = (delay * 2).min(RETRY_MAX);

            match self.journal().flush() {
                Ok(()) => match ticket.wait() {
                    Ok(()) => return Ok(()),
                    Err(e) => err = e,
                },
                Err(e) => err = e,
            }
        }

        if self.closed.load(Ordering::SeqCst) {
            return Err(Box::new(Error::Closed));
        }

        if find_errno(err.as_ref(), libc::ENOSPC) {
            return Err(self.refuse(Error::DiskFull));
        }

        Err(self.refuse(Error::WriteFailed))
    }

    fn commit(&self, tx: &mut Tx<'_>) -> Result<Ticket, BoxError> {
        if tx.ops.is_empty() {
            return Ok(Ticket::default());
        }

        if let Some(err) = self.write_refusal()
            && (tx.adds_data() || self.journal().failure().is_some() || self.refuses_deletes())
        {
            return Err(self.refuse(err));
        }

        let sorted: Vec<Vec<u8>> = self.written_entities(tx).into_iter().collect();

        let ents: Vec<Arc<Entity>> = sorted.iter().map(|n| self.entity_or_create(n)).collect();
        let ahead = self.opts.background && tx.ops.len() >= super::backlog::BULK_BATCH_RECORDS;
        let free = if ahead { None } else { try_lock_all(&ents) };
        let (guards, warmed) = match free {
            Some(guards) => (guards, Vec::new()),
            None => {
                let warmed = self.warm_tx(tx);
                let guards: Vec<MutexGuard<'_, EntityState>> =
                    ents.iter().map(|ent| ent.lock_for_commit()).collect();
                (guards, warmed)
            }
        };

        self.commit_held(tx, &sorted, &ents, guards, warmed)
    }

    fn warm_tx(&self, tx: &Tx<'_>) -> Vec<Option<Warm>> {
        let mut out: Vec<Option<Warm>> = vec![None; tx.ops.len()];
        if tx.clear {
            return out;
        }

        for key in tx.reads.keys() {
            let (entity, id) = split_doc_key(key);
            if let Some(ent) = self.entity(entity, false) {
                self.warm_slots(&ent, std::iter::once(id));
            }
        }

        let bulk = tx.ops.len() >= super::backlog::BULK_BATCH_RECORDS;
        let mut by_entity: BTreeMap<&[u8], Vec<usize>> = BTreeMap::new();
        for (i, op) in tx.ops.iter().enumerate() {
            if (op.kind == journal::KIND_DOC_PUT || op.kind == journal::KIND_DOC_DELETE)
                && !tx.resets.contains(&op.entity)
            {
                by_entity.entry(op.entity.as_slice()).or_default().push(i);
            }
        }

        for (name, mut list) in by_entity {
            let Some(ent) = self.entity(name, false) else {
                continue;
            };
            if bulk {
                list.sort_by(|&a, &b| tx.ops[a].id.cmp(&tx.ops[b].id));
            }

            let docs: Vec<WarmDoc<'_>> = list
                .iter()
                .map(|&i| WarmDoc {
                    id: &tx.ops[i].id,
                    put: tx.ops[i].kind == journal::KIND_DOC_PUT,
                    new: tx.ops[i].doc.as_deref(),
                })
                .collect();
            let mut warmed: Vec<Option<Warm>> = vec![None; list.len()];
            self.warm_docs(&ent, &docs, !bulk, &mut warmed);
            for (w, &i) in warmed.into_iter().zip(list.iter()) {
                out[i] = w;
            }
        }

        out
    }

    fn commit_held(
        &self,
        tx: &mut Tx<'_>,
        sorted: &[Vec<u8>],
        ents: &[Arc<Entity>],
        mut guards: Vec<MutexGuard<'_, EntityState>>,
        mut warmed: Vec<Option<Warm>>,
    ) -> Result<Ticket, BoxError> {
        let type_ops = tx.clear
            || tx.ops.iter().any(|op| {
                op.kind == journal::KIND_ENTITY_DROP
                    || (op.kind == journal::KIND_ENTITY_CREATE && !self.type_exists(&op.entity))
            });

        let types_guard = if type_ops {
            Some(self.types_mu.lock())
        } else {
            None
        };

        let unlock = |types_guard: Option<MutexGuard<'_, ()>>,
                      guards: Vec<MutexGuard<'_, EntityState>>| {
            drop(types_guard);
            for g in guards.into_iter().rev() {
                drop(g);
            }
        };

        for (key, &lsn) in &tx.reads {
            let (entity, id) = split_doc_key(key);
            let mut current = 0u64;
            if let Some(ent) = self.entity(entity, false)
                && let Some(s) = ent.root.load().slot_by_id(id)
            {
                current = s.lsn;
            }

            if current != lsn {
                unlock(types_guard, guards);
                return Err(Box::new(Error::Conflict));
            }
        }

        if !self.has_room(tx) {
            unlock(types_guard, guards);
            return Err(Box::new(Error::EntityFull));
        }

        let mut gens: BTreeMap<Vec<u8>, u64> = BTreeMap::new();
        let gen_of = |name: &[u8], gens: &mut BTreeMap<Vec<u8>, u64>| -> u64 {
            if let Some(&g) = gens.get(name) {
                return g;
            }
            let g = self.entity_or_create(name).root.load().gen_;
            gens.insert(name.to_vec(), g);
            g
        };

        let mut recs: Vec<Record> = Vec::with_capacity(tx.ops.len());
        let mut docs: Vec<Prepared> = Vec::with_capacity(tx.ops.len());
        let mut types = if type_ops { self.types() } else { Vec::new() };

        for (i, op) in tx.ops.iter().enumerate() {
            let warm = warmed.get_mut(i).and_then(Option::take);
            match op.kind {
                journal::KIND_DOC_PUT => {
                    recs.push(Record {
                        kind: op.kind,
                        entity: op.entity.clone(),
                        key: op.id.clone(),
                        value: op.value.clone(),
                        r#gen: gen_of(&op.entity, &mut gens),
                        ..Record::default()
                    });
                    docs.push(Prepared {
                        doc: op.doc.clone(),
                        refs: op.refs.clone(),
                        bytes: op.bytes.clone(),
                        old: warm,
                    });
                }
                journal::KIND_DOC_DELETE => {
                    recs.push(Record {
                        kind: op.kind,
                        entity: op.entity.clone(),
                        key: op.id.clone(),
                        r#gen: gen_of(&op.entity, &mut gens),
                        ..Record::default()
                    });
                    docs.push(Prepared {
                        old: warm,
                        ..Prepared::default()
                    });
                }
                journal::KIND_ENTITY_RESET => {
                    let g = gen_of(&op.entity, &mut gens).wrapping_add(1);
                    gens.insert(op.entity.clone(), g);
                    recs.push(Record {
                        kind: op.kind,
                        entity: op.entity.clone(),
                        r#gen: g,
                        ..Record::default()
                    });
                    docs.push(Prepared::default());
                }
                journal::KIND_ENTITY_CREATE => {
                    if !type_ops || types.contains(&op.entity) {
                        continue;
                    }
                    types.push(op.entity.clone());
                    recs.push(Record {
                        kind: op.kind,
                        entity: op.entity.clone(),
                        ..Record::default()
                    });
                    docs.push(Prepared::default());
                }
                journal::KIND_ENTITY_DROP => {
                    if !types.contains(&op.entity) {
                        continue;
                    }
                    types.retain(|t| *t != op.entity);
                    recs.push(Record {
                        kind: op.kind,
                        entity: op.entity.clone(),
                        ..Record::default()
                    });
                    docs.push(Prepared::default());
                }
                journal::KIND_CLEAR_ALL => {
                    recs.push(Record {
                        kind: journal::KIND_KV_RESET,
                        ..Record::default()
                    });
                    docs.push(Prepared::default());
                    for name in sorted {
                        let g = gen_of(name, &mut gens).wrapping_add(1);
                        gens.insert(name.clone(), g);
                        recs.push(Record {
                            kind: journal::KIND_ENTITY_RESET,
                            entity: name.clone(),
                            r#gen: g,
                            ..Record::default()
                        });
                        docs.push(Prepared::default());
                    }
                    for t in &types {
                        recs.push(Record {
                            kind: journal::KIND_ENTITY_DROP,
                            entity: t.clone(),
                            ..Record::default()
                        });
                        docs.push(Prepared::default());
                    }
                    types.clear();
                }
                _ => {}
            }
        }

        if recs.is_empty() {
            unlock(types_guard, guards);
            return Ok(Ticket::default());
        }

        let mut kv_guards = if tx.clear {
            Some(self.kv.lock_all())
        } else {
            None
        };

        let ticket = match self.journal().append(&mut recs) {
            Ok(t) => t,
            Err(err) => {
                unlock(types_guard, guards);
                return Err(Box::new(err));
            }
        };

        let replaced = {
            let mut held: Vec<(&Arc<Entity>, &mut EntityState)> = ents
                .iter()
                .zip(guards.iter_mut())
                .map(|(ent, g)| (ent, &mut **g))
                .collect();
            let applied = catch_unwind(AssertUnwindSafe(|| {
                self.apply_batch(&recs, Some(&docs), false, &mut held, kv_guards.as_mut())
            }));
            match applied {
                Ok(replaced) => replaced,
                Err(payload) => self.stop_after_failed_batch(&recs, payload.as_ref()),
            }
        };
        unlock(types_guard, guards);
        drop(kv_guards);
        drop(replaced);

        Ok(ticket)
    }
}

impl<'e> Tx<'e> {
    pub fn read_bytes(&mut self, entity: &[u8], id: &[u8]) -> Option<TxBytes<'_>> {
        let key = doc_key(entity, id);
        if let Some(&i) = self.overlay.get(&key) {
            if self.ops[i].kind == journal::KIND_DOC_DELETE {
                return None;
            }
            return Some(TxBytes::Overlay(&self.ops[i].value));
        }

        if self.resets.contains(entity) || self.clear {
            return None;
        }

        let Some(doc) = self.e.snapshot(entity).get(id) else {
            self.reads.entry(key).or_insert(0);
            return None;
        };

        let lsn = doc.lsn();
        self.reads.entry(key).or_insert(lsn);

        match doc.bytes() {
            Ok(bytes) => Some(TxBytes::Stored(bytes)),
            Err(err) => {
                self.fail_read(entity, id, &err);
                None
            }
        }
    }

    pub fn read_shared(&mut self, entity: &[u8], id: &[u8]) -> Option<Arc<Map>> {
        let key = doc_key(entity, id);
        let (ptr, len, keep) = {
            let b = self.read_bytes(entity, id)?;
            let keep: Option<Arc<[u8]>> = match &b {
                TxBytes::Stored(a) => Some(a.clone()),
                TxBytes::Overlay(_) => None,
            };
            (b.as_ptr() as usize, b.len(), keep)
        };

        if let Some(c) = self.decoded.get(&key)
            && c.len == len
            && len > 0
            && c.ptr == ptr
        {
            return c.doc.clone();
        }

        let value: &[u8] = match &keep {
            Some(a) => a,
            None => &self.ops[self.overlay[&key]].value,
        };
        let decoded = decode_map(value);
        let is_schema = entity == SCHEMA_ENTITY.as_bytes();
        let rebuilt = decoded
            .as_ref()
            .is_err_and(|err| is_schema && is_too_deep_inferred_schema(value, err));
        let doc = match decoded {
            Ok(m) => m.map(Arc::new),
            Err(err) => {
                if !rebuilt {
                    self.fail_decode(entity, id, &err);
                }
                None
            }
        };

        self.decoded.insert(
            key,
            Decoded {
                ptr,
                len,
                _keep: keep,
                doc: doc.clone(),
            },
        );

        doc
    }

    pub fn read(&mut self, entity: &[u8], id: &[u8]) -> Option<Map> {
        let b = self.read_bytes(entity, id)?;
        let decoded = decode_map(&b);
        let is_schema = entity == SCHEMA_ENTITY.as_bytes();
        let rebuilt = decoded
            .as_ref()
            .is_err_and(|err| is_schema && is_too_deep_inferred_schema(&b, err));
        match decoded {
            Ok(m) => m,
            Err(err) => {
                if !rebuilt {
                    self.fail_decode(entity, id, &err);
                }
                None
            }
        }
    }

    pub(crate) fn try_read(&mut self, entity: &[u8], id: &[u8]) -> Result<Option<Map>, BoxError> {
        let before = self.failure.take();
        let doc = self.read(entity, id);
        match std::mem::replace(&mut self.failure, before) {
            Some(err) => Err(err),
            None => Ok(doc),
        }
    }

    pub fn exists(&mut self, entity: &[u8], id: &[u8]) -> bool {
        let key = doc_key(entity, id);
        if let Some(&i) = self.overlay.get(&key) {
            return self.ops[i].kind != journal::KIND_DOC_DELETE;
        }
        if self.resets.contains(entity) || self.clear {
            return false;
        }
        let found = self.e.snapshot(entity).get(id);
        self.reads
            .entry(key)
            .or_insert(found.as_ref().map_or(0, |doc| doc.lsn()));

        found.is_some()
    }

    pub fn put(&mut self, entity: &[u8], id: &[u8], doc: &Map) -> Result<(), BoxError> {
        self.put_opt(entity, id, Some(doc))
    }

    pub fn put_opt(&mut self, entity: &[u8], id: &[u8], doc: Option<&Map>) -> Result<(), BoxError> {
        let value = json::marshal(&doc)?;
        let decoded = decode_doc(&value);
        self.put_value(entity, id, value, decoded);
        Ok(())
    }

    pub fn put_bytes(
        &mut self,
        entity: &[u8],
        id: &[u8],
        value: Vec<u8>,
        doc: Option<Map>,
    ) -> Result<(), BoxError> {
        self.put_value(entity, id, value, doc.map(|m| Arc::new(Value::Object(m))));
        Ok(())
    }

    fn put_value(&mut self, entity: &[u8], id: &[u8], value: Vec<u8>, doc: DocRef) {
        let refs = match doc.as_deref() {
            Some(_) if !self.e.opts.unlimited_references && self.failure.is_some() => return,
            Some(d) if !self.e.opts.unlimited_references => match limited_document_refs(Some(d)) {
                Ok(refs) => Some(Arc::from(refs)),
                Err(limit) => {
                    self.fail(Box::new(Error::from(limit)));
                    return;
                }
            },
            Some(d) => Some(Arc::from(unique_document_refs(Some(d)))),
            None => None,
        };
        let bytes = Some(Arc::from(value.as_slice()));
        self.record(TxOp {
            kind: journal::KIND_DOC_PUT,
            entity: entity.to_vec(),
            id: id.to_vec(),
            value,
            doc,
            refs,
            bytes,
        });
    }

    pub fn delete(&mut self, entity: &[u8], id: &[u8]) {
        self.record(TxOp {
            kind: journal::KIND_DOC_DELETE,
            entity: entity.to_vec(),
            id: id.to_vec(),
            value: Vec::new(),
            doc: None,
            refs: None,
            bytes: None,
        });
    }

    fn record(&mut self, op: TxOp) {
        let key = doc_key(&op.entity, &op.id);
        if self.rehearsal
            && let Some(&at) = self.overlay.get(&key)
        {
            self.decoded.remove(&key);
            self.ops[at] = op;
            return;
        }
        self.ops.push(op);
        self.overlay.insert(key, self.ops.len() - 1);
    }

    pub fn reset_entity(&mut self, entity: &[u8]) {
        let ops = &self.ops;
        self.overlay.retain(|_, i| ops[*i].entity != entity);

        self.ops.push(TxOp {
            kind: journal::KIND_ENTITY_RESET,
            entity: entity.to_vec(),
            id: Vec::new(),
            value: Vec::new(),
            doc: None,
            refs: None,
            bytes: None,
        });
        self.resets.insert(entity.to_vec());
    }

    pub fn ensure_type(&mut self, entity: &[u8]) {
        if self.ensured.contains(entity) {
            return;
        }
        self.ensured.insert(entity.to_vec());
        self.ops.push(TxOp {
            kind: journal::KIND_ENTITY_CREATE,
            entity: entity.to_vec(),
            id: Vec::new(),
            value: Vec::new(),
            doc: None,
            refs: None,
            bytes: None,
        });
    }

    pub fn drop_type(&mut self, entity: &[u8]) {
        self.ensured.remove(entity);
        self.ops.push(TxOp {
            kind: journal::KIND_ENTITY_DROP,
            entity: entity.to_vec(),
            id: Vec::new(),
            value: Vec::new(),
            doc: None,
            refs: None,
            bytes: None,
        });
    }

    pub fn clear_all(&mut self) {
        self.ensured.clear();
        self.ops.push(TxOp {
            kind: journal::KIND_CLEAR_ALL,
            entity: Vec::new(),
            id: Vec::new(),
            value: Vec::new(),
            doc: None,
            refs: None,
            bytes: None,
        });
        self.overlay.clear();
        self.clear = true;
    }

    pub fn type_exists(&self, entity: &[u8]) -> bool {
        let mut exists = self.e.type_exists(entity);
        for op in &self.ops {
            if op.kind == journal::KIND_ENTITY_CREATE && op.entity == entity {
                exists = true;
            } else if (op.kind == journal::KIND_ENTITY_DROP && op.entity == entity)
                || op.kind == journal::KIND_CLEAR_ALL
            {
                exists = false;
            }
        }

        exists
    }

    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    fn fail_read(&mut self, entity: &[u8], id: &[u8], cause: &BoxError) {
        if self.e.is_closed() {
            self.fail(Box::new(Error::Closed));
            return;
        }
        let document = match errors::find::<journal::Error>(cause.as_ref()) {
            Some(journal::Error::Damaged(_)) => Unreadable::damaged(entity, id, cause),
            _ => Unreadable::new(entity, id, cause),
        };
        self.fail(Box::new(document));
    }

    pub(crate) fn has_failed(&self) -> bool {
        self.failure.is_some()
    }

    fn fail_decode(&mut self, entity: &[u8], id: &[u8], cause: &dyn fmt::Display) {
        self.fail(Box::new(Unreadable::damaged(entity, id, cause)));
    }

    pub fn fail(&mut self, err: BoxError) {
        if self.failure.is_none() {
            self.failure = Some(err);
        }
    }

    fn read_entities(&self) -> BTreeSet<Vec<u8>> {
        self.reads
            .keys()
            .map(|k| split_doc_key(k).0.to_vec())
            .collect()
    }

    fn adds_data(&self) -> bool {
        self.ops
            .iter()
            .any(|op| op.kind == journal::KIND_DOC_PUT || op.kind == journal::KIND_ENTITY_CREATE)
    }
}

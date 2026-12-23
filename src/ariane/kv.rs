use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use arc_swap::ArcSwap;

use crate::docpath;
use crate::gocompat::errors::BoxError;
use crate::gocompat::strings;
use crate::hash::xxh64;
use crate::journal::{self, Kind, Location, Record};
use crate::log::{self, Throttle};
use crate::ptree;
use crate::sync::{Mutex, RwLock, RwLockWriteGuard};

use super::engine::{ENGINE_LOG, Engine, Error, LOG_FOLDER};

const NAMED_SEGMENTS: usize = 10;

static UNREADABLE_KEYS: Throttle = Throttle::new(Duration::from_secs(60));

const LOST_KEYS: &str = "an old log segment is missing, too short or damaged, keys stored in it cannot be read: if log files were moved, put the originals back and start again, or else write these keys again or delete them, see the documentation";

pub type KvValue = Result<Option<Vec<u8>>, KvUnreadable>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KvFault {
    Missing,
    TooShort,
    Differs,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KvUnreadable {
    pub segment: u32,
    pub fault: KvFault,
}

impl fmt::Display for KvUnreadable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let what = match self.fault {
            KvFault::Missing => "is missing",
            KvFault::TooShort => "is too short",
            KvFault::Differs => "does not hold this value",
        };
        write!(
            f,
            "log segment {} {what} ({LOG_FOLDER}/{})",
            self.segment,
            journal::segment_name(self.segment)
        )
    }
}

impl std::error::Error for KvUnreadable {}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UnreadableKeys {
    count: usize,
    faults: BTreeMap<u32, KvFault>,
}

impl UnreadableKeys {
    pub fn add(&mut self, unreadable: KvUnreadable) {
        self.count += 1;
        self.faults.insert(unreadable.segment, unreadable.fault);
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn count(&self) -> usize {
        self.count
    }

    fn per_segment(&self) -> impl Iterator<Item = KvUnreadable> + '_ {
        self.faults
            .iter()
            .map(|(&segment, &fault)| KvUnreadable { segment, fault })
    }

    pub fn checked(&self) -> String {
        let mut text = format!("KV keys that cannot be read: {}.", self.count);
        if let Some(first) = self.per_segment().next() {
            text.push_str(&format!(" First cause: {first}."));
        }

        format!("{text}\n{}.", crate::globals::SHOW_KEYS_HINT)
    }

    pub fn counted(&self) -> String {
        let mut text = self.count.to_string();
        for (&segment, &fault) in self.faults.iter().take(NAMED_SEGMENTS) {
            text.push_str(&format!(", {}", KvUnreadable { segment, fault }));
        }
        if self.faults.len() > NAMED_SEGMENTS {
            text.push_str(&format!(
                " and {} more log segments",
                self.faults.len() - NAMED_SEGMENTS
            ));
        }

        text
    }
}

impl fmt::Display for UnreadableKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "KV keys that cannot be read: {}, see the documentation. {}",
            self.counted(),
            crate::globals::SHOW_KEYS_HINT
        )
    }
}

impl std::error::Error for UnreadableKeys {}

fn log_unreadable(unreadable: &KvUnreadable) {
    let (suppressed, ok) = UNREADABLE_KEYS.allow(unreadable.segment.to_string());
    if ok {
        ENGINE_LOG.error(
            "a KV key cannot be read",
            &log::with_suppressed(
                crate::kv![
                    "segment" => unreadable.segment,
                    "err" => log::display(unreadable),
                ],
                suppressed,
            ),
        );
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct KvEntry {
    pub(crate) value: KvValue,
    pub(crate) expires_at: i64,
    pub(crate) lsn: u64,
    pub(crate) loc: Location,
}

pub(crate) type Shard = HashMap<Vec<u8>, Arc<KvEntry>>;
pub(crate) type ShardGuards<'a> = Vec<RwLockWriteGuard<'a, Shard>>;

pub(crate) struct KvStore {
    pub(crate) shards: Vec<RwLock<Shard>>,
    mask: u64,
    keys_mu: Mutex<()>,
    pub(crate) keys: ArcSwap<ptree::Tree<Vec<u8>>>,
    pub(crate) count: AtomicI64,
    pub(crate) with_ttl: AtomicI64,
    wheel: Mutex<BTreeMap<i64, BTreeSet<Vec<u8>>>>,
}

#[doc(hidden)]
pub fn lower_key(key: &[u8]) -> Vec<u8> {
    let mut out = strings::to_lower(key);
    out.push(0);
    out.extend_from_slice(key);
    out
}

pub(crate) fn opt_value(v: &[u8]) -> Option<Vec<u8>> {
    if v.is_empty() { None } else { Some(v.to_vec()) }
}

pub(crate) fn unix_now() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(e) => -(e.duration().as_secs_f64().ceil() as i64),
    }
}

pub(crate) fn has_expired(expires_at: i64, now: i64) -> bool {
    expires_at > 0 && now >= expires_at
}

impl KvStore {
    pub(crate) fn new(shards: i64) -> KvStore {
        let mut n: i64 = 1;
        while n < shards {
            n <<= 1;
        }

        KvStore {
            shards: (0..n).map(|_| RwLock::new(HashMap::new())).collect(),
            mask: (n - 1) as u64,
            keys_mu: Mutex::new(()),
            keys: ArcSwap::new(Arc::new(ptree::Tree::new())),
            count: AtomicI64::new(0),
            with_ttl: AtomicI64::new(0),
            wheel: Mutex::new(BTreeMap::new()),
        }
    }

    pub(crate) fn shard_index(&self, key: &[u8]) -> usize {
        (xxh64::sum64(key) & self.mask) as usize
    }

    pub(crate) fn shard(&self, key: &[u8]) -> &RwLock<Shard> {
        &self.shards[self.shard_index(key)]
    }

    pub(crate) fn lock_all(&self) -> ShardGuards<'_> {
        self.shards.iter().map(|s| s.write()).collect()
    }

    fn index_key(&self, key: &[u8], add: bool) {
        let _g = self.keys_mu.lock();
        let t = self.keys.load_full();
        let next = if add {
            t.put(&lower_key(key), key.to_vec()).0
        } else {
            t.delete(&lower_key(key)).0
        };
        self.keys.store(Arc::new(next));
    }

    fn schedule(&self, key: &[u8], expires_at: i64) {
        if expires_at <= 0 {
            return;
        }

        self.wheel
            .lock()
            .entry(expires_at)
            .or_default()
            .insert(key.to_vec());
    }

    pub(crate) fn set_locked(&self, sh: &mut Shard, key: &[u8], entry: KvEntry) {
        let expires_at = entry.expires_at;
        let old = sh.insert(key.to_vec(), Arc::new(entry));

        if old.is_none() {
            self.count.fetch_add(1, Ordering::SeqCst);
            self.index_key(key, true);
        }

        let had_ttl = old.as_ref().is_some_and(|o| o.expires_at > 0);
        if expires_at > 0 && !had_ttl {
            self.with_ttl.fetch_add(1, Ordering::SeqCst);
        } else if expires_at <= 0 && had_ttl {
            self.with_ttl.fetch_sub(1, Ordering::SeqCst);
        }

        self.schedule(key, expires_at);
    }

    pub(crate) fn delete_locked(&self, sh: &mut Shard, key: &[u8]) -> bool {
        let Some(old) = sh.remove(key) else {
            return false;
        };

        self.count.fetch_sub(1, Ordering::SeqCst);
        if old.expires_at > 0 {
            self.with_ttl.fetch_sub(1, Ordering::SeqCst);
        }
        self.index_key(key, false);

        true
    }

    pub(crate) fn apply_put(&self, rec: &Record, replay: bool) {
        let mut sh = self.shard(&rec.key).write();

        let old = sh.get(&rec.key).cloned();
        if let Some(o) = &old
            && replay
            && o.lsn >= rec.lsn
        {
            return;
        }

        if rec.kind == journal::KIND_KV_MOVE {
            let Some(o) = old else {
                return;
            };

            let mut moved = (*o).clone();
            moved.lsn = rec.lsn;
            moved.loc = rec.loc;
            if moved.value.is_err() {
                moved.value = Ok(opt_value(&rec.value));
            }
            sh.insert(rec.key.clone(), Arc::new(moved));

            return;
        }

        if replay && rec.expires_at > 0 && rec.expires_at <= unix_now() {
            self.delete_locked(&mut sh, &rec.key);
            return;
        }

        self.set_locked(
            &mut sh,
            &rec.key,
            KvEntry {
                value: Ok(opt_value(&rec.value)),
                expires_at: rec.expires_at,
                lsn: rec.lsn,
                loc: rec.loc,
            },
        );
    }

    pub(crate) fn apply_delete(&self, key: &[u8]) {
        let mut sh = self.shard(key).write();
        self.delete_locked(&mut sh, key);
    }

    pub(crate) fn clear_locked(&self, guards: &mut ShardGuards<'_>) {
        for g in guards.iter_mut() {
            **g = HashMap::new();
        }

        self.count.store(0, Ordering::SeqCst);
        self.with_ttl.store(0, Ordering::SeqCst);
        {
            let _g = self.keys_mu.lock();
            self.keys.store(Arc::new(ptree::Tree::new()));
        }
        *self.wheel.lock() = BTreeMap::new();
    }

    pub(crate) fn take_due(&self, now: i64) -> Vec<(i64, BTreeSet<Vec<u8>>)> {
        let mut wheel = self.wheel.lock();
        let due: Vec<i64> = wheel.range(..=now).map(|(&ts, _)| ts).collect();
        due.into_iter()
            .filter_map(|ts| wheel.remove(&ts).map(|b| (ts, b)))
            .collect()
    }
}

fn literal_prefix(pattern: &[u8]) -> &[u8] {
    match pattern.iter().position(|&c| c == b'*' || c == b'\\') {
        Some(i) => &pattern[..i],
        None => pattern,
    }
}

impl Engine {
    pub fn kv_get(&self, key: &[u8]) -> Option<(KvValue, i64)> {
        let entry = self.kv.shard(key).read().get(key).cloned()?;
        if let Err(unreadable) = &entry.value {
            log_unreadable(unreadable);
        }
        Some((entry.value.clone(), entry.expires_at))
    }

    pub(crate) fn unreadable_keys(&self) -> UnreadableKeys {
        let now = unix_now();
        let mut found = UnreadableKeys::default();
        for shard in &self.kv.shards {
            for entry in shard.read().values() {
                if let Err(unreadable) = &entry.value
                    && !has_expired(entry.expires_at, now)
                {
                    found.add(*unreadable);
                }
            }
        }

        found
    }

    pub(crate) fn report_unreadable_keys(&self) {
        for unreadable in self.unreadable_keys().per_segment() {
            ENGINE_LOG.error(
                LOST_KEYS,
                crate::kv![
                    "segment" => unreadable.segment,
                    "err" => log::display(&unreadable),
                ],
            );
        }
    }

    #[doc(hidden)]
    pub fn mark_kv_unreadable(&self, key: &[u8], fault: KvFault) -> bool {
        let mut sh = self.kv.shard(key).write();
        let Some(entry) = sh.get(key) else {
            return false;
        };
        let mut marked = (**entry).clone();
        UNREADABLE_KEYS.reset(marked.loc.segment.to_string());
        marked.value = Err(KvUnreadable {
            segment: marked.loc.segment,
            fault,
        });
        sh.insert(key.to_vec(), Arc::new(marked));

        true
    }

    #[doc(hidden)]
    pub fn kv_lsn(&self, key: &[u8]) -> Option<u64> {
        self.kv.shard(key).read().get(key).map(|e| e.lsn)
    }

    pub fn kv_expiration(&self, key: &[u8]) -> Option<i64> {
        let exp = self.kv.shard(key).read().get(key)?.expires_at;
        if exp <= 0 {
            return None;
        }

        Some(exp)
    }

    pub fn kv_put(&self, key: &[u8], value: &[u8], expires_at: i64) -> Result<(), BoxError> {
        let ticket = self.kv_put_ticket(key, value, expires_at, false)?;
        self.wait_durable(&ticket)
    }

    pub(crate) fn kv_put_ticket(
        &self,
        key: &[u8],
        value: &[u8],
        mut expires_at: i64,
        keep_ttl: bool,
    ) -> Result<journal::Ticket, BoxError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(Box::new(Error::Closed));
        }

        if let Some(err) = self.write_refusal() {
            return Err(self.refuse(err));
        }

        let mut sh = self.kv.shard(key).write();
        if keep_ttl
            && let Some(old) = sh.get(key)
            && old.expires_at > 0
            && !has_expired(old.expires_at, unix_now())
        {
            expires_at = old.expires_at;
        }
        let mut recs = vec![Record {
            kind: journal::KIND_KV_PUT,
            key: key.to_vec(),
            value: value.to_vec(),
            expires_at,
            ..Record::default()
        }];
        let ticket = match self.journal().append(&mut recs) {
            Ok(t) => t,
            Err(err) => return Err(Box::new(err)),
        };

        self.kv.set_locked(
            &mut sh,
            key,
            KvEntry {
                value: Ok(opt_value(value)),
                expires_at,
                lsn: recs[0].lsn,
                loc: recs[0].loc,
            },
        );
        drop(sh);

        Ok(ticket)
    }

    pub fn kv_delete(&self, key: &[u8]) -> bool {
        self.kv_delete_kind(key, journal::KIND_KV_DELETE, 0)
            .unwrap_or(false)
    }

    pub(crate) fn kv_delete_expired(&self, key: &[u8], expires_at: i64) {
        let _ = self.kv_delete_kind(key, journal::KIND_KV_DELETE, expires_at);
    }

    fn kv_delete_kind(&self, key: &[u8], kind: Kind, only_if_expires_at: i64) -> Option<bool> {
        if self.closed.load(Ordering::SeqCst) {
            return Some(false);
        }
        if self.refuses_deletes() {
            let _ = self.refuse(self.write_refusal().unwrap_or(Error::WriteFailed));
            return None;
        }

        let mut sh = self.kv.shard(key).write();
        let Some(entry) = sh.get(key) else {
            return Some(false);
        };
        if only_if_expires_at != 0 && entry.expires_at != only_if_expires_at {
            return Some(false);
        }

        let mut recs = vec![Record {
            kind,
            key: key.to_vec(),
            ..Record::default()
        }];
        let Ok(ticket) = self.journal().append(&mut recs) else {
            return None;
        };

        self.kv.delete_locked(&mut sh, key);
        drop(sh);

        if kind == journal::KIND_KV_DELETE && self.wait_durable(&ticket).is_err() {
            return Some(false);
        }

        Some(true)
    }

    pub fn kv_reset(&self) -> Result<(), BoxError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(Box::new(Error::Closed));
        }
        if self.refuses_deletes() {
            return Err(self.refuse(self.write_refusal().unwrap_or(Error::WriteFailed)));
        }

        let mut guards = self.kv.lock_all();
        let mut recs = vec![Record {
            kind: journal::KIND_KV_RESET,
            ..Record::default()
        }];
        let ticket = match self.journal().append(&mut recs) {
            Ok(t) => t,
            Err(err) => return Err(Box::new(err)),
        };

        self.kv.clear_locked(&mut guards);
        drop(guards);

        self.wait_durable(&ticket)
    }

    pub fn kv_count(&self) -> (i64, i64) {
        (
            self.kv.count.load(Ordering::SeqCst),
            self.kv.with_ttl.load(Ordering::SeqCst),
        )
    }

    pub fn kv_keys(&self) -> Vec<Vec<u8>> {
        let t = self.kv.keys.load_full();
        let mut keys = Vec::with_capacity(t.len());
        t.ascend_at(0, |_, key| {
            keys.push(key.clone());
            true
        });
        keys.sort();

        keys
    }

    pub fn kv_match(&self, pattern: &[u8], limit: i64, mut f: impl FnMut(&[u8]) -> bool) {
        let t = self.kv.keys.load_full();
        let lower = strings::to_lower(literal_prefix(pattern));
        let mut n = 0i64;
        t.ascend_from(&lower, |k, key| {
            if !k.starts_with(&lower) {
                return false;
            }

            if !docpath::match_glob(pattern, key) {
                return true;
            }

            n += 1;

            f(key) && (limit <= 0 || n < limit)
        });
    }

    pub(crate) fn expiry_loop(&self) {
        self.every(std::time::Duration::from_secs(1), || {
            self.expire_due(unix_now());
        });
    }

    pub fn expire_due(&self, now: i64) -> usize {
        if self.refuses_deletes() {
            return 0;
        }

        let buckets = self.kv.take_due(now);

        let mut expired = 0usize;
        for (ts, keys) in buckets {
            for key in keys {
                match self.kv_delete_kind(&key, journal::KIND_KV_EXPIRE, ts) {
                    Some(true) => expired += 1,
                    Some(false) => {}
                    None => self.kv.schedule(&key, ts),
                }
            }
        }

        if expired > 0
            && let Some(cb) = &self.opts.on_kv_expired
        {
            cb(expired);
        }

        expired
    }
}

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::error::Error as StdError;
use std::fmt;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use crate::durable::{self, Fs, FsError, KvRecord, Manifests, filepath, split_page_id};
use crate::gocompat::binary;
use crate::gocompat::errors::{self, BoxError};
use crate::gocompat::json;
use crate::gocompat::strconv;
use crate::gocompat::time::{self as gotime, Time};
use crate::hash::crc32c;
use crate::journal::record::{BATCH_HEADER_SIZE, encoded_len};
use crate::journal::{self, Location, LogIncomplete, Loss, Position};
use crate::json_struct;
use crate::log;
use crate::memory::{self, Level};
use crate::pagetree::{Noted, Pins, Ref, Token, Tree};
use crate::sync::MutexGuard;

use super::compact::SegmentLive;
use super::engine::{ENGINE_LOG, Engine, MANIFEST_FILE};
use super::entity::{Entity, Index, Indexes, Root, Slot, add_live, encode_slot};
use super::indexkey::{IndexSpec, RefPath, parse_index_name, seq_key};
use super::indexmeta::ORIGIN_QUERY;
use super::kv::{KvEntry, KvFault, KvUnreadable};
use super::release::{RETURN_MEMORY_ABOVE, return_memory};

pub const CHECKPOINT_MAGIC: &[u8] = b"ELYCKPT1";
pub const CHECKPOINT_VERSION: u64 = 1;
pub const MANIFEST_FORMAT: i64 = 1;
pub const MANIFEST_FORMAT_PAGES: i64 = 2;
pub const LEGACY_CHECKPOINTS: &str = "legacy-checkpoint";
pub const PAGE_WALK_EVERY: Duration = Duration::from_secs(15);
pub const PAGE_VICTIMS_PER_CYCLE: usize = 4;
pub const RELOCATE_BATCH: usize = 256;
pub const RECLAIM_MIN_BUDGET: usize = 4096;
pub const RECLAIM_ABOVE_BYTES: i64 = 128 << 20;
pub const RECLAIM_QUIET_LOG: i64 = 16 << 20;
pub const COMPACT_PAGES_ROUNDS: usize = 6;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CheckpointCorrupt;

impl fmt::Display for CheckpointCorrupt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("checkpoint is corrupt")
    }
}

impl std::error::Error for CheckpointCorrupt {}

json_struct! {
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct PageRoot {
        pub id: u64 => "id",
        pub size: u32 => "size",
    }
}

json_struct! {
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct ManifestIndex {
        pub name: Vec<u8> => "name",
        pub root: PageRoot => "root",
        pub dormant: bool => "dormant" [omitempty],
    }
}

json_struct! {
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct ManifestEntity {
        pub name: Vec<u8> => "name",
        pub gen_: u64 => "gen",
        pub next_seq: u32 => "next_seq",
        pub version: u64 => "version",
        pub refs: Vec<RefPath> => "refs" [omitempty],
        pub slots: PageRoot => "slots",
        pub ids: PageRoot => "ids",
        pub indexes: Vec<ManifestIndex> => "indexes" [omitempty],
        pub derived: Vec<ManifestIndex> => "derived_indexes" [omitempty],
        pub origins: BTreeMap<Vec<u8>, Vec<u8>> => "index_origins" [omitempty],
    }
}

json_struct! {
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct Manifest {
        pub format: i64 => "format",
        pub checkpoint: Vec<u8> => "checkpoint" [omitempty],
        pub kv: Vec<u8> => "kv" [omitempty],
        pub lsn: u64 => "lsn",
        pub segment: u32 => "segment",
        pub offset: u32 => "offset",
        pub created_at: Vec<u8> => "created_at",
        pub version: Vec<u8> => "elysiandb_version" [omitempty],
        pub types: Vec<Vec<u8>> => "types" [omitempty],
        pub entities: Vec<ManifestEntity> => "entities" [omitempty],
        pub live: BTreeMap<Vec<u8>, i64> => "live" [omitempty],
        pub previous: u64 => "previous_lsn" [omitempty],
    }
}

impl ManifestEntity {
    fn add_index(&mut self, spec: &IndexSpec, mi: ManifestIndex) {
        if spec.derived() {
            self.derived.push(mi);
            return;
        }

        self.indexes.push(mi);
    }
}

impl Manifest {
    pub fn roots(&self) -> Vec<PageRoot> {
        let mut out = Vec::new();
        for me in &self.entities {
            out.push(me.slots.clone());
            out.push(me.ids.clone());
            for mi in me.indexes.iter().chain(me.derived.iter()) {
                if !mi.dormant {
                    out.push(mi.root.clone());
                }
            }
        }

        out
    }

    pub fn encode(&self) -> Result<Vec<u8>, json::Error> {
        let mut data = json::marshal_indent(self, "", "  ")?;
        data.push(b'\n');
        Ok(data)
    }
}

pub fn parse_manifest(data: &[u8]) -> Result<Manifest, BoxError> {
    let mut m = Manifest::default();
    match json::unmarshal(data, &mut m) {
        Ok(()) => {}
        Err(err) => {
            return Err(errors::wrap(
                &format!("cannot read {MANIFEST_FILE}: "),
                Box::new(err),
            ));
        }
    }

    if m.format != MANIFEST_FORMAT && m.format != MANIFEST_FORMAT_PAGES {
        return Err(errors::new(format!(
            "{MANIFEST_FILE} has format {}, this version reads formats {MANIFEST_FORMAT} and {MANIFEST_FORMAT_PAGES}",
            m.format
        )));
    }

    Ok(m)
}

fn json_string(b: &[u8]) -> String {
    match json::marshal(&b.to_vec()) {
        Ok(v) => String::from_utf8_lossy(&v).into_owned(),
        Err(_) => String::new(),
    }
}

pub(crate) type Chosen = (Option<Arc<Manifest>>, Option<Arc<Manifest>>);

pub(crate) struct CkptState {
    pub(crate) manifests: Manifests,
    pub(crate) current: Option<Arc<Manifest>>,
    pub(crate) previous: Option<Arc<Manifest>>,
    pub(crate) last_page_walk: Option<Instant>,
    moving: VecDeque<Moving>,
    walk_again: bool,
    writes_at_clean: i64,
    min_budget: usize,
}

impl CkptState {
    pub(crate) fn new(manifests: Manifests) -> CkptState {
        CkptState {
            manifests,
            current: None,
            previous: None,
            last_page_walk: None,
            moving: VecDeque::new(),
            walk_again: false,
            writes_at_clean: 0,
            min_budget: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct CheckpointState {
    pub(crate) pos: Position,
    pub(crate) at: Option<Instant>,
    pub(crate) logged: u64,
}

pub(crate) struct Cited {
    pub(crate) segments: BTreeSet<u32>,
    pub(crate) lsn: u64,
}

struct EntitySnapshot {
    ent: Arc<Entity>,
    name: Vec<u8>,
    r: Arc<Root>,
    lag: Option<BTreeSet<Vec<u8>>>,
}

impl EntitySnapshot {
    fn lags(&self, name: &[u8]) -> bool {
        self.lag.as_ref().is_some_and(|l| l.contains(name))
    }
}

pub(crate) fn root_of(t: &Tree) -> PageRoot {
    match t.root() {
        Some(r) => PageRoot {
            id: r.id(),
            size: r.size(),
        },
        None => PageRoot::default(),
    }
}

struct CkReader<'a> {
    data: &'a [u8],
    pos: usize,
    err: bool,
}

impl CkReader<'_> {
    fn uvarint(&mut self) -> u64 {
        if self.err {
            return 0;
        }

        let (v, n) = binary::uvarint(&self.data[self.pos..]);
        if n <= 0 {
            self.err = true;
            return 0;
        }

        self.pos += n as usize;
        v
    }

    fn varint(&mut self) -> i64 {
        if self.err {
            return 0;
        }

        let (v, n) = binary::varint(&self.data[self.pos..]);
        if n <= 0 {
            self.err = true;
            return 0;
        }

        self.pos += n as usize;
        v
    }

    fn str(&mut self) -> Vec<u8> {
        let l = self.uvarint();
        if self.err {
            return Vec::new();
        }

        if ((self.data.len() - self.pos) as u64) < l {
            self.err = true;
            return Vec::new();
        }

        let s = self.data[self.pos..self.pos + l as usize].to_vec();
        self.pos += l as usize;
        s
    }

    fn loc(&mut self) -> Location {
        let segment = self.uvarint() as u32;
        let offset = self.uvarint() as u32;
        let length = self.uvarint() as u32;
        Location {
            segment,
            offset,
            length,
        }
    }
}

#[doc(hidden)]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CkEntity {
    pub name: Vec<u8>,
    pub gen_: u64,
    pub next_seq: u32,
    pub version: u64,
    pub refs: Vec<RefPath>,
    pub slots: Vec<Slot>,
    pub indexes: Vec<CkIndex>,
}

#[doc(hidden)]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CkExtras {
    pub dormant: Vec<IndexSpec>,
    pub search: bool,
}

#[doc(hidden)]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CkIndex {
    pub spec: IndexSpec,
    pub keys: Vec<Vec<u8>>,
}

#[doc(hidden)]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CkKv {
    pub key: Vec<u8>,
    pub lsn: u64,
    pub expires_at: i64,
    pub loc: Location,
}

#[doc(hidden)]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CheckpointData {
    pub last_lsn: u64,
    pub pos: Position,
    pub types: Vec<Vec<u8>>,
    pub entities: Vec<CkEntity>,
    pub kv: Vec<CkKv>,
    pub extras: Option<BTreeMap<Vec<u8>, CkExtras>>,
}

#[derive(Debug)]
pub struct UnsupportedCheckpoint(pub u64);

impl fmt::Display for UnsupportedCheckpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "checkpoint version {} is not supported", self.0)
    }
}

impl std::error::Error for UnsupportedCheckpoint {}

fn read_os_file(path: &Path) -> Result<Vec<u8>, BoxError> {
    let mut f = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(err) => return Err(Box::new(FsError::new("open", path, err))),
    };

    let mut data = Vec::new();
    if let Err(err) = f.read_to_end(&mut data) {
        return Err(Box::new(FsError::new("read", path, err)));
    }

    Ok(data)
}

#[doc(hidden)]
pub fn read_checkpoint(path: &Path) -> Result<CheckpointData, BoxError> {
    let data = read_os_file(path)?;
    decode_checkpoint(&data)
}

#[doc(hidden)]
pub fn decode_checkpoint(data: &[u8]) -> Result<CheckpointData, BoxError> {
    if data.len() < CHECKPOINT_MAGIC.len() + 4
        || &data[..CHECKPOINT_MAGIC.len()] != CHECKPOINT_MAGIC
    {
        return Err(Box::new(CheckpointCorrupt));
    }

    let body = &data[..data.len() - 4];
    let t = &data[data.len() - 4..];
    if crc32c::checksum(body) != u32::from_le_bytes([t[0], t[1], t[2], t[3]]) {
        return Err(Box::new(CheckpointCorrupt));
    }

    let mut r = CkReader {
        data: body,
        pos: CHECKPOINT_MAGIC.len(),
        err: false,
    };
    let v = r.uvarint();
    if v != CHECKPOINT_VERSION {
        return Err(Box::new(UnsupportedCheckpoint(v)));
    }

    let mut ck = CheckpointData {
        last_lsn: r.uvarint(),
        ..CheckpointData::default()
    };
    let segment = r.uvarint() as u32;
    let offset = r.uvarint() as u32;
    ck.pos = Position { segment, offset };

    let mut n = r.uvarint();
    while n > 0 && !r.err {
        let t = r.str();
        ck.types.push(t);
        n -= 1;
    }

    let mut n = r.uvarint();
    while n > 0 && !r.err {
        let name = r.str();
        let gen_ = r.uvarint();
        let next_seq = r.uvarint() as u32;
        let version = r.uvarint();
        let mut ent = CkEntity {
            name,
            gen_,
            next_seq,
            version,
            ..CkEntity::default()
        };

        let mut m = r.uvarint();
        while m > 0 && !r.err {
            let path = r.str();
            let target = r.str();
            ent.refs.push(RefPath { path, target });
            m -= 1;
        }

        let count = r.uvarint();
        ent.slots.reserve(count.min(1 << 20) as usize);
        let mut m = count;
        while m > 0 && !r.err {
            let seq = r.uvarint() as u32;
            let id = r.str();
            let lsn = r.uvarint();
            let loc = r.loc();
            ent.slots.push(Slot { seq, id, lsn, loc });
            m -= 1;
        }

        let mut m = r.uvarint();
        while m > 0 && !r.err {
            let name = r.str();
            let spec = parse_index_name(&name);
            if spec.is_none() && !r.err {
                r.err = true;
            }

            let mut idx = CkIndex {
                spec: spec.unwrap_or_default(),
                keys: Vec::new(),
            };
            let entries = r.uvarint();
            idx.keys.reserve(entries.min(1 << 20) as usize);
            let mut k = entries;
            while k > 0 && !r.err {
                let key = r.str();
                idx.keys.push(key);
                k -= 1;
            }
            ent.indexes.push(idx);
            m -= 1;
        }

        ck.entities.push(ent);
        n -= 1;
    }

    let mut n = r.uvarint();
    while n > 0 && !r.err {
        let key = r.str();
        let lsn = r.uvarint();
        let expires_at = r.varint();
        let loc = r.loc();
        ck.kv.push(CkKv {
            key,
            lsn,
            expires_at,
            loc,
        });
        n -= 1;
    }

    if !r.err && r.pos < r.data.len() && r.uvarint() == 1 {
        let mut extras = BTreeMap::new();
        let mut n = r.uvarint();
        while n > 0 && !r.err {
            let name = r.str();
            let mut x = CkExtras::default();
            let mut m = r.uvarint();
            while m > 0 && !r.err {
                if let Some(spec) = parse_index_name(&r.str()) {
                    x.dormant.push(spec);
                }
                m -= 1;
            }
            x.search = r.uvarint() == 1;
            extras.insert(name, x);
            n -= 1;
        }
        ck.extras = Some(extras);
    }

    if r.err {
        return Err(Box::new(CheckpointCorrupt));
    }

    Ok(ck)
}

#[derive(Debug)]
pub struct ShortSegment(pub u32);

impl fmt::Display for ShortSegment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "segment {} is shorter than a value it holds", self.0)
    }
}

impl std::error::Error for ShortSegment {}

struct SegmentCache {
    dir: std::path::PathBuf,
    fs: Arc<dyn Fs>,
    id: u32,
    data: Option<Vec<u8>>,
    head: Vec<u8>,
}

impl SegmentCache {
    fn follows_record(&mut self, loc: Location, lsn: u64, expires_at: i64, key: &[u8]) -> bool {
        journal::holds_key_value(
            self.data.as_deref().unwrap_or_default(),
            loc,
            lsn,
            expires_at,
            key,
            &mut self.head,
        )
    }

    fn value(&mut self, loc: Location) -> Result<Vec<u8>, BoxError> {
        if loc.length == 0 {
            return Ok(Vec::new());
        }

        if self.data.is_none() || self.id != loc.segment {
            let path = filepath::join(&self.dir, crate::journal::segment_name(loc.segment));
            let data = durable::read_file(&*self.fs, &path)?;
            self.id = loc.segment;
            self.data = Some(data);
        }

        let data = self.data.as_deref().unwrap_or_default();
        let end = loc.offset as usize + loc.length as usize;
        if end > data.len() {
            return Err(Box::new(ShortSegment(loc.segment)));
        }

        Ok(data[loc.offset as usize..end].to_vec())
    }
}

fn reason(name: &str, err: &dyn fmt::Display) -> String {
    format!("{}: {}", name, err)
}

const RESTORE_BACKUP: &str = "Start again first. If the error stays, restore a backup.";
const MOVE_MANIFEST: &str = "Start again first. If the error stays, make sure the server is not restarted, copy the data folder, then move MANIFEST out of it: the start will use MANIFEST.prev and replay the log. Writes can be missing if the log is damaged too.";
const PREVIOUS_UNREADABLE: &str =
    "MANIFEST.prev cannot be read, the next checkpoint will replace it";

#[derive(Debug)]
struct Unopened {
    what: String,
    cause: Box<dyn StdError + Send + Sync>,
    way_out: &'static str,
    changed_at_start: bool,
}

impl fmt::Display for Unopened {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let unchanged = if self.changed_at_start {
            ""
        } else {
            journal::UNCHANGED
        };
        write!(
            f,
            "cannot read {}: {}. {unchanged}{}",
            self.what, self.cause, self.way_out
        )
    }
}

impl StdError for Unopened {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        Some(&*self.cause)
    }
}

struct NotLoaded {
    file: String,
    cause: durable::Error,
    reason: BoxError,
}

impl NotLoaded {
    fn is_disk_fault(&self) -> bool {
        self.cause.fs_error().is_some_and(FsError::is_disk_fault)
    }
}

impl Engine {
    fn check_manifest(&self, m: &Manifest) -> Result<(), NotLoaded> {
        if m.format != MANIFEST_FORMAT_PAGES {
            return Ok(());
        }

        if !m.kv.is_empty() {
            let path = filepath::join(&self.dir_path(), os_name(&m.kv));
            if let Err(err) = durable::read_kv_file(&*self.files(), &path) {
                let file = String::from_utf8_lossy(&m.kv).into_owned();
                return Err(NotLoaded {
                    reason: errors::wrap(&format!("cannot read {file}: "), Box::new(err.clone())),
                    file,
                    cause: err,
                });
            }
        }

        let roots: Vec<PageRoot> = if m.version.is_empty() {
            m.entities
                .iter()
                .flat_map(|me| [me.slots.clone(), me.ids.clone()])
                .collect()
        } else {
            m.roots()
        };

        for r in roots {
            if r.id == 0 {
                continue;
            }
            if let Err(err) = self.pages.load(&Ref::stored(r.id, r.size)) {
                let (segment, _) = split_page_id(r.id);
                return Err(NotLoaded {
                    file: format!(
                        "{}/{}",
                        durable::PAGES_FOLDER,
                        durable::page_segment_name(segment)
                    ),
                    reason: Box::new(err.clone()),
                    cause: err,
                });
            }
        }

        Ok(())
    }

    fn way_out(&self, previous: Option<&[u8]>) -> &'static str {
        let usable = previous.is_some_and(|data| {
            parse_manifest(data)
                .is_ok_and(|m| m.format == MANIFEST_FORMAT_PAGES && self.check_manifest(&m).is_ok())
        });

        if usable {
            MOVE_MANIFEST
        } else {
            RESTORE_BACKUP
        }
    }

    fn unopened(
        &self,
        what: String,
        cause: Box<dyn StdError + Send + Sync>,
        way_out: &'static str,
    ) -> BoxError {
        Box::new(Unopened {
            what,
            cause,
            way_out,
            changed_at_start: self.changed_at_start,
        })
    }

    pub(crate) fn choose_manifest(&self) -> Result<Chosen, BoxError> {
        let scanned = match self.first_scan.lock().take() {
            Some(scanned) => scanned,
            None => self.ckpt.lock().manifests.scan(),
        };
        let scanned = match scanned {
            Ok(s) => s,
            Err(u) => {
                let way_out = self.way_out(u.previous.as_deref());
                return Err(self.unopened(u.name.to_string(), Box::new(u.err), way_out));
            }
        };
        let stored = scanned.stored;

        let mut chosen: Option<Arc<Manifest>> = None;
        let mut previous: Option<Arc<Manifest>> = None;
        let mut reasons: Vec<String> = Vec::new();
        for sm in &stored {
            let mut parsed = parse_manifest(&sm.data);
            if chosen.is_none()
                && let Ok(m) = &parsed
                && let Err(failed) = self.check_manifest(m)
            {
                if failed.is_disk_fault() {
                    let way_out = if sm.name == durable::MANIFEST_FILE {
                        self.way_out(
                            stored
                                .iter()
                                .find(|s| s.name == durable::PREVIOUS_MANIFEST)
                                .map(|s| s.data.as_slice()),
                        )
                    } else {
                        RESTORE_BACKUP
                    };
                    return Err(self.unopened(
                        format!("{}, which {} needs", failed.file, sm.name),
                        Box::new(failed.cause),
                        way_out,
                    ));
                }
                parsed = Err(failed.reason);
            }

            let m = match parsed {
                Ok(m) => m,
                Err(err) => {
                    reasons.push(reason(sm.name, &err));
                    continue;
                }
            };

            match &chosen {
                None => {
                    chosen = Some(Arc::new(m));
                    self.ckpt.lock().manifests.adopt(&sm.data);
                    if sm.name == durable::PREVIOUS_MANIFEST {
                        self.journal().set_named_lsns(self.checkpoint_lsns()?);
                    }
                    if sm.name == durable::PREVIOUS_MANIFEST
                        && let Some(why) = scanned
                            .skipped
                            .iter()
                            .find(|(name, _)| *name == durable::MANIFEST_FILE)
                            .map(|(name, err)| reason(name, err))
                            .or_else(|| reasons.first().cloned())
                    {
                        ENGINE_LOG.warn(
                            "the last checkpoint is unreadable, the previous one is used",
                            crate::kv!["reason" => why.as_str()],
                        );
                    }
                    if sm.name == durable::PREVIOUS_MANIFEST
                        && let Some(h) = &self.opts.on_replay_batch
                    {
                        h(super::engine::ReplayEvent::PreviousCheckpoint);
                    }
                }
                Some(c) => {
                    if c.previous != 0 && c.previous == m.lsn && m.format == MANIFEST_FORMAT_PAGES {
                        previous = Some(Arc::new(m));
                    }
                }
            }
        }

        match scanned
            .skipped
            .iter()
            .find(|(name, err)| *name == durable::PREVIOUS_MANIFEST && !err.is_not_exist())
        {
            Some((name, err)) if chosen.is_none() && err.is_disk_fault() => {
                return Err(self.unopened(name.to_string(), Box::new(err.clone()), RESTORE_BACKUP));
            }
            Some((_, err)) if chosen.is_some() => {
                let why = err.to_string();
                ENGINE_LOG.warn(PREVIOUS_UNREADABLE, crate::kv!["err" => why.as_str()]);
            }
            _ => {}
        }

        if chosen.is_none() && !stored.is_empty() {
            return Err(errors::new(format!(
                "no readable checkpoint: {}",
                reasons.join("; ")
            )));
        }

        Ok((chosen, previous))
    }

    pub(crate) fn open_tree(&self, r: &PageRoot) -> Tree {
        if r.id == 0 {
            return self.new_tree();
        }

        Tree::open(Some(self.loader.clone()), Some(Ref::stored(r.id, r.size)))
    }

    pub(crate) fn cited(&self) -> Cited {
        let mut segments: BTreeSet<u32> = self.live.snapshot().into_keys().collect();
        let mut lsn = 0;
        for shard in &self.kv.shards {
            for entry in shard.read().values() {
                segments.insert(entry.loc.segment);
                lsn = lsn.max(entry.lsn);
            }
        }
        for ent in self.all_entities() {
            lsn = lsn.max(ent.root.load().version);
        }

        Cited { segments, lsn }
    }

    pub(crate) fn restore(&self, ck: &CheckpointData) -> Result<Option<BoxError>, BoxError> {
        self.catalog.write().types = ck.types.clone();

        let mut live: BTreeMap<u32, i64> = BTreeMap::new();
        for ce in &ck.entities {
            let ent = self.entity_or_create(&ce.name);
            let _g = ent.apply.lock();

            let mut by_seq: Vec<&Slot> = ce.slots.iter().collect();
            crate::gocompat::sort::slice(&mut by_seq, |a, b| a.seq < b.seq);
            let mut seq_keys: Vec<[u8; 4]> = Vec::with_capacity(by_seq.len());
            let mut seq_vals: Vec<Vec<u8>> = Vec::with_capacity(by_seq.len());
            for sl in &by_seq {
                seq_keys.push(seq_key(sl.seq));
                let mut v = Vec::new();
                encode_slot(&mut v, sl);
                seq_vals.push(v);
                *live.entry(sl.loc.segment).or_default() += i64::from(sl.loc.length);
            }

            let mut by_id: Vec<&Slot> = ce.slots.iter().collect();
            crate::gocompat::sort::slice(&mut by_id, |a, b| a.id < b.id);
            let id_keys: Vec<&[u8]> = by_id.iter().map(|s| s.id.as_slice()).collect();
            let id_vals: Vec<[u8; 4]> = by_id.iter().map(|s| seq_key(s.seq)).collect();

            let mut indexes: Indexes = BTreeMap::new();
            for ci in &ce.indexes {
                indexes.insert(ci.spec.name(), Index::dormant(ci.spec.clone()));
            }

            if let Some(extras) = &ck.extras
                && let Some(x) = extras.get(&ce.name)
            {
                for spec in &x.dormant {
                    indexes
                        .entry(spec.name())
                        .or_insert_with(|| Index::dormant(spec.clone()));
                }
            }

            let r = Root {
                reading: self.pages.reading(),
                number: super::entity::next_root_number(),
                gen_: ce.gen_,
                next_seq: ce.next_seq,
                slots: Tree::from_sorted(Some(self.loader.clone()), &seq_keys, Some(&seq_vals)),
                ids: Tree::from_sorted(Some(self.loader.clone()), &id_keys, Some(&id_vals)),
                indexes: Arc::new(indexes),
                version: ce.version,
                refs: Arc::new(ce.refs.clone()),
                lagging: false,
            };

            ent.root.store(Arc::new(r));
        }

        self.live.reset(&live);
        self.older_folder.store(true, Ordering::SeqCst);

        self.restore_kv(
            ck.kv
                .iter()
                .map(|k| (k.key.clone(), k.lsn, k.expires_at, k.loc))
                .collect(),
            ck.pos.segment,
        )
    }

    fn restore_kv(
        &self,
        entries: Vec<(Vec<u8>, u64, i64, Location)>,
        from: u32,
    ) -> Result<Option<BoxError>, BoxError> {
        let mut loads = entries;
        crate::gocompat::sort::slice(&mut loads, |a, b| {
            if a.3.segment != b.3.segment {
                return a.3.segment < b.3.segment;
            }
            a.3.offset < b.3.offset
        });

        let mut sc = SegmentCache {
            dir: self.journal().dir().to_path_buf(),
            fs: self.files(),
            id: 0,
            data: None,
            head: Vec::new(),
        };
        let mut unread = Vec::new();
        let mut absent = None;
        for (key, lsn, expires_at, loc) in loads {
            let value = if loc.length > 0 && absent == Some(loc.segment) {
                Err(KvFault::Missing)
            } else {
                match sc.value(loc) {
                    Ok(v) if loc.length == 0 || sc.follows_record(loc, lsn, expires_at, &key) => {
                        Ok(Some(v))
                    }
                    Ok(_) => Err(KvFault::Differs),
                    Err(err) => {
                        let gone = err
                            .downcast_ref::<FsError>()
                            .is_some_and(FsError::is_not_exist);
                        if !(gone || err.is::<ShortSegment>()) {
                            return Err(err);
                        }
                        let folder_gone =
                            gone && sc.fs.read_dir(&sc.dir).is_err_and(|e| e.is_not_exist());
                        if loc.segment >= from || folder_gone {
                            let segment = loc.segment;
                            let loss = if gone {
                                Loss::Missing {
                                    segment,
                                    checkpoint: true,
                                }
                            } else {
                                Loss::Short { segment }
                            };
                            if !unread.contains(&loss) {
                                unread.push(loss);
                            }
                        }
                        if gone {
                            absent = Some(loc.segment);
                            Err(KvFault::Missing)
                        } else {
                            Err(KvFault::TooShort)
                        }
                    }
                }
            };
            let value = value.map_err(|fault| KvUnreadable {
                segment: loc.segment,
                fault,
            });
            let mut sh = self.kv.shard(&key).write();
            self.kv.set_locked(
                &mut sh,
                &key,
                KvEntry {
                    value,
                    expires_at,
                    lsn,
                    loc,
                },
            );
        }

        if self.opts.accept_loss.is_none() {
            unread.truncate(1);
        }
        Ok((!unread.is_empty()).then(|| {
            let missing = unread
                .iter()
                .filter_map(|loss| match *loss {
                    Loss::Missing { segment, .. } => Some((segment, segment)),
                    _ => None,
                })
                .collect();
            Box::new(LogIncomplete {
                losses: unread,
                missing,
                dir: sc.dir,
                changed_at_start: self.changed_at_start,
                copies: self.journal().copy_exists(),
            }) as BoxError
        }))
    }

    pub(crate) fn restore_pages(&self, m: &Manifest) -> Result<Option<BoxError>, BoxError> {
        self.catalog.write().types = m.types.clone();
        let older = m.version.is_empty();
        self.older_folder.store(older, Ordering::SeqCst);

        for me in &m.entities {
            let ent = self.entity_or_create(&me.name);
            let _g = ent.apply.lock();

            let mut indexes: Indexes = BTreeMap::new();
            for (name, origin) in &me.origins {
                ent.meta(name).set_origin(origin);
            }

            for mi in me.indexes.iter().chain(me.derived.iter()) {
                let Some(spec) = parse_index_name(&mi.name) else {
                    return Err(errors::new(format!(
                        "{MANIFEST_FILE} names an unknown index {}",
                        json_string(&mi.name)
                    )));
                };

                if mi.dormant || older {
                    indexes.insert(mi.name.clone(), Index::dormant(spec));
                    continue;
                }

                indexes.insert(
                    mi.name.clone(),
                    Index::ready(spec, self.open_tree(&mi.root)),
                );
            }

            let r = Root {
                reading: self.pages.reading(),
                number: super::entity::next_root_number(),
                gen_: me.gen_,
                next_seq: me.next_seq,
                slots: self.open_tree(&me.slots),
                ids: self.open_tree(&me.ids),
                indexes: Arc::new(indexes),
                version: me.version,
                refs: Arc::new(me.refs.clone()),
                lagging: false,
            };

            ent.root.store(Arc::new(r));
        }

        let mut live: BTreeMap<u32, i64> = BTreeMap::new();
        for (seg, &n) in &m.live {
            let Ok(id) = strconv::parse_uint(seg, 10, 32) else {
                return Err(errors::new(format!(
                    "{MANIFEST_FILE} has an invalid segment {}",
                    json_string(seg)
                )));
            };
            live.insert(id as u32, n);
        }
        self.live.reset(&live);
        self.plan_recount(m);

        if m.kv.is_empty() {
            return Ok(None);
        }

        let path = filepath::join(&self.dir_path(), os_name(&m.kv));
        let records = match durable::read_kv_file(&*self.files(), &path) {
            Ok(r) => r,
            Err(err) => {
                return Err(errors::wrap(
                    &format!(
                        "cannot read the checkpoint {}: ",
                        String::from_utf8_lossy(&m.kv)
                    ),
                    Box::new(err),
                ));
            }
        };

        self.restore_kv(
            records
                .into_iter()
                .map(|r| {
                    (
                        r.key,
                        r.lsn,
                        r.expires_at,
                        Location {
                            segment: r.segment,
                            offset: r.offset,
                            length: r.length,
                        },
                    )
                })
                .collect(),
            m.segment,
        )
    }

    pub(crate) fn finish_upgrade(&self) -> Result<(), BoxError> {
        if let Err(err) = self.checkpoint_patiently() {
            return Err(errors::wrap("cannot write the upgraded checkpoint: ", err));
        }

        let files = self.files();
        let entries = files.read_dir(&self.dir_path())?;

        let legacy = filepath::join(&self.dir_path(), LEGACY_CHECKPOINTS);
        let mut moved = 0usize;
        for entry in entries {
            let name = entry.name().as_encoded_bytes();
            if !name.starts_with(b"checkpoint-") || !name.ends_with(b".ckpt") {
                continue;
            }

            files.mkdir_all(&legacy, 0o755)?;
            files.rename(
                &filepath::join(&self.dir_path(), entry.name()),
                &filepath::join(&legacy, entry.name()),
            )?;
            moved += 1;
        }

        let _ = files.sync_dir(&self.dir_path());
        ENGINE_LOG.info(
            "storage format upgraded",
            crate::kv![
                "from" => self.upgrade_from.load(Ordering::SeqCst),
                "to" => MANIFEST_FORMAT_PAGES,
                "kept_in" => LEGACY_CHECKPOINTS,
                "files" => moved,
            ],
        );
        self.upgrade_from.store(0, Ordering::SeqCst);

        Ok(())
    }

    pub(crate) fn last_checkpoint(&self) -> CheckpointState {
        match self.ck_state.load_full() {
            Some(st) => *st,
            None => CheckpointState::default(),
        }
    }

    pub fn checkpoint(&self) -> Result<(), BoxError> {
        self.checkpoint_with(false)
    }

    pub(crate) fn checkpoint_with(&self, force: bool) -> Result<(), BoxError> {
        if let Some(err) = self.page_sync_gate() {
            return Err(err);
        }

        self.checkpoint_try(force)
    }

    pub(crate) fn checkpoint_once(&self, force: bool) -> Result<(), BoxError> {
        let mut ck = self.ckpt.lock();

        let start = Instant::now();
        let current = self.pages.current_segment();
        let no_moves = self.moves.lock_first();
        let (pos, lsn, logged) = self.journal().mark();
        let last = self.last_checkpoint();
        if !force && pos == last.pos && last.at.is_some() {
            return Ok(());
        }

        let ents = self.all_entities();
        let mut snaps: Vec<EntitySnapshot> = Vec::with_capacity(ents.len());
        let mut doc_live = self.live.snapshot();
        let exact = self.recount.exact();
        for ent in ents {
            let g = ent.lock_first();
            let r = ent.root.load_full();
            let lag = ent.backlog.lag_names();
            for (&seg, &n) in &g.live {
                add_live(&mut doc_live, seg, n);
            }
            drop(g);
            snaps.push(EntitySnapshot {
                name: ent.name.clone(),
                ent,
                r,
                lag,
            });
        }
        drop(no_moves);

        let types = {
            let _g = self.types_mu.lock();
            self.types()
        };

        let mut kv: Vec<(Vec<u8>, Arc<KvEntry>)> = Vec::new();
        for sh in &self.kv.shards {
            let g = sh.read();
            for (k, entry) in g.iter() {
                kv.push((k.clone(), entry.clone()));
            }
        }
        kv.sort_by(|a, b| a.0.cmp(&b.0));

        doc_live.retain(|_, n| *n > 0);

        if let Err(err) = self.journal().flush() {
            return Err(errors::wrap(
                "cannot flush the log before a checkpoint: ",
                err,
            ));
        }

        if let Err(err) = self.journal().keep_unloaded_before(pos.segment) {
            return Err(errors::wrap("cannot write the checkpoint: ", err));
        }

        let mut m = Manifest {
            format: MANIFEST_FORMAT_PAGES,
            lsn,
            segment: pos.segment,
            offset: pos.offset,
            types,
            ..Manifest::default()
        };
        for snap in &snaps {
            let mut trees: Vec<Tree> = vec![snap.r.slots.clone(), snap.r.ids.clone()];
            let mut me = ManifestEntity {
                name: snap.name.clone(),
                gen_: snap.r.gen_,
                next_seq: snap.r.next_seq,
                version: snap.r.version,
                refs: (*snap.r.refs).clone(),
                ..ManifestEntity::default()
            };

            for (name, idx) in snap.r.indexes.iter() {
                let origin = snap.ent.meta(name).origin();
                if origin != ORIGIN_QUERY.as_bytes() {
                    me.origins.insert(name.clone(), origin);
                }
                if idx.dormant || !idx.ready {
                    me.add_index(
                        &idx.spec,
                        ManifestIndex {
                            name: name.clone(),
                            dormant: true,
                            ..ManifestIndex::default()
                        },
                    );
                } else if idx.ready && snap.lags(name) {
                    me.add_index(
                        &idx.spec,
                        ManifestIndex {
                            name: name.clone(),
                            dormant: true,
                            ..ManifestIndex::default()
                        },
                    );
                    trees.push(idx.tree.clone());
                } else if idx.ready {
                    trees.push(idx.tree.clone());
                }
            }

            let mut flush_err: Option<BoxError> = None;
            durable::run_gently(|| {
                for t in &trees {
                    if let Err(err) = self.pages.flush_tree(t) {
                        flush_err = Some(err);
                        return;
                    }
                }
            });
            if let Some(err) = flush_err {
                return Err(errors::wrap(
                    &format!(
                        "cannot write the pages of {}: ",
                        String::from_utf8_lossy(&snap.name)
                    ),
                    err,
                ));
            }

            me.slots = root_of(&snap.r.slots);
            me.ids = root_of(&snap.r.ids);
            for (name, idx) in snap.r.indexes.iter() {
                if idx.ready && !snap.lags(name) {
                    me.add_index(
                        &idx.spec,
                        ManifestIndex {
                            name: name.clone(),
                            root: root_of(&idx.tree),
                            dormant: false,
                        },
                    );
                }
            }
            me.indexes.sort_by(|a, b| a.name.cmp(&b.name));
            me.derived.sort_by(|a, b| a.name.cmp(&b.name));

            m.entities.push(me);
        }

        let write_ms = log::since(start);
        let step = Instant::now();
        let mut sync_err: Option<FsError> = None;
        durable::run_gently(|| {
            if let Err(err) = self.pages.sync() {
                sync_err = Some(err);
            }
        });
        if let Some(err) = sync_err {
            return Err(errors::wrap("cannot sync the pages: ", Box::new(err)));
        }

        let mut live: BTreeMap<u32, i64> = doc_live.clone();
        let mut weight: BTreeMap<u32, i64> = doc_live.clone();

        m.kv = format!("kv-{lsn:016}.ckpt").into_bytes();
        let mut records: Vec<KvRecord> = Vec::with_capacity(kv.len());
        for (key, entry) in &kv {
            let loc = entry.loc;
            records.push(KvRecord {
                key: key.clone(),
                lsn: entry.lsn,
                expires_at: entry.expires_at,
                segment: loc.segment,
                offset: loc.offset,
                length: loc.length,
            });
            *live.entry(loc.segment).or_default() += i64::from(loc.length);
            let written = BATCH_HEADER_SIZE
                + encoded_len(0, entry.expires_at, 0, key.len(), loc.length as usize);
            *weight.entry(loc.segment).or_default() += written as i64;
        }

        let sync_ms = log::since(step);
        let admit_ms = self.pages.last_admit().as_secs_f64() * 1000.0;
        let step = Instant::now();
        let kv_path = filepath::join(&self.dir_path(), os_name(&m.kv));
        if let Err(err) = durable::write_kv_file(&*self.files(), &kv_path, &records) {
            return Err(errors::wrap("cannot write the checkpoint: ", Box::new(err)));
        }

        for (seg, n) in &doc_live {
            m.live
                .insert(strconv::format_uint(u64::from(*seg), 10).into_bytes(), *n);
        }

        m.created_at = Time::now().utc().format(gotime::RFC3339).into_bytes();
        if exact {
            m.version = crate::globals::version().into_bytes();
        }
        if let Some(cur) = &ck.current {
            m.previous = cur.lsn;
        }
        let kv_ms = log::since(step);
        let step = Instant::now();
        let data = m.encode()?;

        if self.checkpoints_stopped()
            && let Some(err) = self.page_sync_gate()
        {
            return Err(err);
        }

        if let Err(err) = ck.manifests.commit(&data) {
            return Err(errors::wrap("cannot write the manifest: ", Box::new(err)));
        }

        ck.previous = ck.current.take();
        ck.current = Some(Arc::new(m));
        self.remove_old_checkpoints(&ck);
        if exact {
            self.segment_live.store(Some(Arc::new(SegmentLive {
                bytes: live.clone(),
                weight,
            })));
        }
        self.ck_state.store(Some(Arc::new(CheckpointState {
            pos,
            at: Some(Instant::now()),
            logged,
        })));
        self.stats.checkpoints.fetch_add(1, Ordering::SeqCst);
        self.ahead_stopped.store(false, Ordering::SeqCst);
        self.stats
            .checkpoint_nanos
            .store(start.elapsed().as_nanos() as i64, Ordering::SeqCst);

        let mut retain = pos;
        if let Some(prev) = &ck.previous
            && prev.format == MANIFEST_FORMAT_PAGES
        {
            retain = Position {
                segment: prev.segment,
                offset: prev.offset,
            };
        }
        let manifest_ms = log::since(step);
        let step = Instant::now();
        if exact && self.opts.accept_loss.is_none() {
            self.retire_dead_segments(retain, &live);
        }
        let mut cleaning = Cleaning::default();
        self.guarded("page cleaning", || {
            cleaning = self.clean_pages(&snaps, current, &mut ck);
        });
        let relocated = cleaning.relocated;
        let clean_ms = log::since(step);
        let step = Instant::now();
        self.pages.sweep();
        let sweep_ms = log::since(step);

        ENGINE_LOG.debug(
            "checkpoint written",
            crate::kv![
                "lsn" => lsn,
                "entities" => snaps.len(),
                "kv_keys" => kv.len(),
                "relocated" => relocated,
                "duration_ms" => log::since(start),
                "write_ms" => write_ms,
                "sync_ms" => sync_ms,
                "admit_ms" => admit_ms,
                "kv_ms" => kv_ms,
                "manifest_ms" => manifest_ms,
                "clean_ms" => clean_ms,
                "choose_ms" => cleaning.choose_ms,
                "preload_ms" => cleaning.preload_ms,
                "copy_ms" => cleaning.copy_ms,
                "locked_ms" => cleaning.locked_ms,
                "locked_max_ms" => cleaning.locked_max_ms,
                "locked_reads" => cleaning.locked_reads,
                "sweep_ms" => sweep_ms,
            ],
        );

        Ok(())
    }

    fn remove_old_checkpoints(&self, ck: &CkptState) {
        let mut keep: BTreeSet<Vec<u8>> = BTreeSet::new();
        for m in [&ck.current, &ck.previous].into_iter().flatten() {
            if !m.kv.is_empty() {
                keep.insert(m.kv.clone());
            }
        }

        let files = self.files();
        let Ok(entries) = files.read_dir(&self.dir_path()) else {
            return;
        };

        for entry in entries {
            let name = entry.name().as_encoded_bytes();
            if !keep.contains(name)
                && name.starts_with(b"kv-")
                && (name.ends_with(b".ckpt") || name.ends_with(b".ckpt.tmp"))
            {
                let _ = files.remove(&filepath::join(&self.dir_path(), entry.name()));
            }
        }
    }

    pub(crate) fn reclaim_due(&self) -> bool {
        if self.reclaim.load(Ordering::SeqCst) <= 0
            || self.page_sync_waiting()
            || self.dirty.load(Ordering::SeqCst) >= self.dirty_flush_bytes() / 8
            || self.log_since_checkpoint() >= RECLAIM_QUIET_LOG
        {
            return false;
        }

        match *self.last_reclaim.lock() {
            None => true,
            Some(t) => t.elapsed() >= super::compact::RECLAIM_SPACING,
        }
    }

    pub(crate) fn reclaim_round(&self) -> Result<(), BoxError> {
        *self.last_reclaim.lock() = Some(Instant::now());
        let least = if self.log_since_checkpoint() == 0 {
            usize::MAX
        } else {
            RECLAIM_MIN_BUDGET
        };
        self.walk_pages_next(least);

        let left = self.reclaim.fetch_sub(1, Ordering::SeqCst) - 1;
        self.pages.rotate()?;

        self.checkpoint_with(true)?;

        if left <= 0 && self.reclaim.load(Ordering::SeqCst) <= 0 {
            return_memory(RETURN_MEMORY_ABOVE);
        }

        Ok(())
    }

    pub fn compact_pages(&self) -> Result<usize, BoxError> {
        let before = self.pages.segment_sizes().len();
        for _ in 0..COMPACT_PAGES_ROUNDS {
            self.walk_pages_next(usize::MAX);

            self.checkpoint_with(true)?;
        }

        Ok(before.saturating_sub(self.pages.segment_sizes().len()))
    }

    fn walk_pages_next(&self, least: usize) {
        let mut ck = self.ckpt.lock();
        ck.last_page_walk = None;
        ck.min_budget = ck.min_budget.max(least);
    }

    pub fn page_stats(&self) -> durable::PageStats {
        self.pages.stats()
    }

    fn clean_pages(
        &self,
        snaps: &[EntitySnapshot],
        current: u32,
        ck: &mut MutexGuard<'_, CkptState>,
    ) -> Cleaning {
        let mut cleaning = Cleaning::default();
        let writes = self.pages.stats().writes;
        let written = (writes - std::mem::replace(&mut ck.writes_at_clean, writes)).max(0) as usize;
        let budget = (written / 3)
            .max(RELOCATE_BATCH)
            .max(std::mem::take(&mut ck.min_budget));
        let emptied = ck.moving.is_empty() && ck.walk_again;
        if !emptied
            && ck
                .last_page_walk
                .is_some_and(|t| t.elapsed() < PAGE_WALK_EVERY)
        {
            for listed in ck.moving.iter_mut() {
                listed.noted.carry();
            }
            ck.walk_again |= self.relocate_pages(&mut ck.moving, budget, &mut cleaning);
            return cleaning;
        }
        let start = Instant::now();
        ck.last_page_walk = Some(Instant::now());
        ck.walk_again = false;
        ck.moving.clear();

        let mut before: BTreeMap<u32, i64> = BTreeMap::new();
        if let Some(prev) = &ck.previous
            && prev.format == MANIFEST_FORMAT_PAGES
        {
            for r in prev.roots() {
                self.open_tree(&r).walk_stored(|id, size| {
                    let (seg, _) = split_page_id(id);
                    *before.entry(seg).or_default() += i64::from(size) + durable::PAGE_HEADER_SIZE;
                });
            }
        }

        let mut now: BTreeMap<u32, i64> = BTreeMap::new();
        for snap in snaps {
            let mut trees: Vec<&Tree> = vec![&snap.r.slots, &snap.r.ids];
            for idx in snap.r.indexes.values() {
                if idx.ready {
                    trees.push(&idx.tree);
                }
            }

            for t in trees {
                t.walk_stored(|id, size| {
                    let (seg, _) = split_page_id(id);
                    *now.entry(seg).or_default() += i64::from(size) + durable::PAGE_HEADER_SIZE;
                });
            }
        }

        let mut dead: Vec<u32> = Vec::new();
        let mut candidates: Vec<(u32, f64)> = Vec::new();
        let (mut total, mut held) = (0i64, 0i64);
        let mut leaving = 0usize;
        for (seg, size) in self.pages.segment_sizes() {
            let n = now.get(&seg).copied().unwrap_or(0);
            let b = before.get(&seg).copied().unwrap_or(0);
            total += size;
            held += n;
            if seg >= current {
                continue;
            }

            if n == 0 && b == 0 {
                dead.push(seg);
            } else if n == 0 {
                leaving += 1;
            } else if n * 2 < size {
                candidates.push((seg, n as f64 / size as f64));
            }
        }

        candidates.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
        let victims: Vec<u32> = candidates
            .iter()
            .take(PAGE_VICTIMS_PER_CYCLE)
            .map(|c| c.0)
            .collect();

        let dead_count = dead.len();
        self.pages.remove(&mut dead);
        if dead_count > 0 {
            self.renew_readings();
        }
        self.stats.live_pages.store(held, Ordering::SeqCst);

        let garbage = total - held;
        if garbage >= RECLAIM_ABOVE_BYTES
            && garbage * 4 >= total
            && dead_count + victims.len() + leaving > 0
        {
            let cur = self.reclaim.load(Ordering::SeqCst);
            self.reclaim.store(cur.max(1), Ordering::SeqCst);
        }

        cleaning.choose_ms = log::since(start);
        if victims.is_empty() {
            return cleaning;
        }

        let set: BTreeSet<u32> = victims.into_iter().collect();
        self.list_victims(
            &|id| set.contains(&split_page_id(id).0),
            &mut ck.moving,
            &mut cleaning,
        );
        ck.walk_again = self.relocate_pages(&mut ck.moving, budget, &mut cleaning);
        cleaning
    }

    fn list_victims(
        &self,
        victim: &dyn Fn(u64) -> bool,
        moving: &mut VecDeque<Moving>,
        cleaning: &mut Cleaning,
    ) {
        let start = Instant::now();
        for ent in self.all_entities() {
            let cur = ent.root.load_full();
            let mut noted = EntityNotes {
                slots: cur.slots.preload(victim),
                ids: cur.ids.preload(victim),
                indexes: BTreeMap::new(),
            };
            for (name, idx) in cur.indexes.iter() {
                if idx.ready {
                    noted.indexes.insert(name.clone(), idx.tree.preload(victim));
                }
            }
            moving.push_back(Moving {
                ent: Arc::downgrade(&ent),
                noted,
            });
        }
        cleaning.preload_ms += log::since(start);
    }

    fn renew_readings(&self) {
        let reading = self.pages.reading();
        for ent in self.all_entities() {
            let _g = ent.apply.lock();
            let cur = ent.root.load_full();
            if !Arc::ptr_eq(&cur.reading, &reading) {
                let mut nr = (*cur).clone();
                nr.reading = reading.clone();
                ent.root.store(Arc::new(nr));
            }
        }
    }

    fn relocate_pages(
        &self,
        moving: &mut VecDeque<Moving>,
        budget: usize,
        cleaning: &mut Cleaning,
    ) -> bool {
        let mut left = budget;
        while left > 0 && !self.closed.load(Ordering::SeqCst) {
            let Some(next) = moving.front_mut() else {
                break;
            };
            let Some(ent) = next.ent.upgrade() else {
                moving.pop_front();
                continue;
            };

            let start = Instant::now();
            let mut pins = Pins::default();
            let mut nodes = memory::current() == Level::Normal;
            if nodes {
                self.pin_nodes(&ent, &next.noted, &mut pins);
            }
            let exhausted = loop {
                if nodes && memory::current() != Level::Normal {
                    pins.drop_nodes();
                    nodes = false;
                }
                let limit = left.min(RELOCATE_BATCH);
                let picked = self.pin_victims(&ent, &mut next.noted, limit, &mut pins);
                let (moved, locked) = self.relocate_batch(&ent, &next.noted, &pins);
                cleaning.locked_ms += locked;
                cleaning.locked_max_ms = cleaning.locked_max_ms.max(locked);
                pins.clear_batch();
                self.stats.relocation_batches.fetch_add(1, Ordering::SeqCst);
                cleaning.relocated += moved;
                left -= picked;
                if picked < limit {
                    break true;
                }
                if left == 0 || self.closed.load(Ordering::SeqCst) {
                    break false;
                }
            };
            cleaning.locked_reads += pins.cold_reads();
            drop(pins);
            cleaning.copy_ms += log::since(start);
            if exhausted {
                moving.pop_front();
            }
        }

        left < budget
    }

    fn pin_nodes(&self, ent: &Arc<Entity>, noted: &EntityNotes, pins: &mut Pins) {
        let cur = ent.root.load_full();
        cur.slots.pin_nodes(&noted.slots, pins);
        cur.ids.pin_nodes(&noted.ids, pins);
        for (name, n) in noted.indexes.iter() {
            if cur.indexes.contains_key(name) {
                cur.slots.pin_nodes(n, pins);
            }
        }
        self.stats
            .relocation_pin_builds
            .fetch_add(1, Ordering::SeqCst);
    }

    fn pin_victims(
        &self,
        ent: &Arc<Entity>,
        noted: &mut EntityNotes,
        limit: usize,
        pins: &mut Pins,
    ) -> usize {
        let cur = ent.root.load_full();
        let mut left = limit;
        left -= cur.slots.pin_victims(&mut noted.slots, left, pins);
        left -= cur.ids.pin_victims(&mut noted.ids, left, pins);
        for (name, idx) in cur.indexes.iter() {
            if !idx.ready || ent.backlog.is_running(name) {
                continue;
            }
            if let Some(n) = noted.indexes.get_mut(name) {
                left -= idx.tree.pin_victims(n, left, pins);
            }
        }

        limit - left
    }

    fn relocate_batch(&self, ent: &Arc<Entity>, noted: &EntityNotes, pins: &Pins) -> (usize, f64) {
        let _g = ent.apply.lock();
        let held = Instant::now();

        let cur = ent.root.load_full();
        let tok = Token::new();

        let mut nr = (*cur).clone();
        let mut moved = 0usize;
        let mut relocate = |t: &Tree, n: &Noted| -> Tree {
            let (out, k) = t.with_token(Some(&tok)).relocate_noted(n, pins);
            moved += k;
            out.with_token(None)
        };

        nr.slots = relocate(&cur.slots, &noted.slots);
        nr.ids = relocate(&cur.ids, &noted.ids);
        let mut indexes = (*cur.indexes).clone();
        for (name, idx) in cur.indexes.iter() {
            if !idx.ready || ent.backlog.is_running(name) {
                continue;
            }
            if let Some(n) = noted.indexes.get(name) {
                indexes.insert(
                    name.clone(),
                    Index::ready(idx.spec.clone(), relocate(&idx.tree, n)),
                );
            }
        }
        nr.indexes = Arc::new(indexes);
        tok.freeze();

        if moved > 0 {
            ent.root.store(Arc::new(nr));
        }

        (moved, log::since(held))
    }

    fn retire_dead_segments(&self, pos: Position, live: &BTreeMap<u32, i64>) {
        let Ok(segments) = self.journal().segments() else {
            return;
        };

        for seg in segments {
            if seg.id >= pos.segment {
                break;
            }

            if live.get(&seg.id).copied().unwrap_or(0) == 0
                && let Err(err) = self.journal().retire(seg.id)
            {
                ENGINE_LOG.warn(
                    "cannot remove a log segment",
                    crate::kv!["segment" => seg.id, "err" => log::display(&err)],
                );
            }
        }
    }

    pub(crate) fn dir_path(&self) -> std::path::PathBuf {
        self.folder().to_path_buf()
    }
}

struct Moving {
    ent: Weak<Entity>,
    noted: EntityNotes,
}

struct EntityNotes {
    slots: Noted,
    ids: Noted,
    indexes: BTreeMap<Vec<u8>, Noted>,
}

impl EntityNotes {
    fn carry(&mut self) {
        self.slots.carry();
        self.ids.carry();
        for n in self.indexes.values_mut() {
            n.carry();
        }
    }
}

#[derive(Default)]
struct Cleaning {
    relocated: usize,
    choose_ms: f64,
    preload_ms: f64,
    copy_ms: f64,
    locked_ms: f64,
    locked_max_ms: f64,
    locked_reads: usize,
}

pub(crate) fn os_name(b: &[u8]) -> &std::ffi::OsStr {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::OsStr::from_bytes(b)
}

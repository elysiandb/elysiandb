use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use crate::gocompat::errors::BoxError;
use crate::journal::record::{BATCH_HEADER_SIZE, encoded_len};
use crate::journal::{self, Position, Record, Scan, SegmentInfo};
use crate::log;
use crate::sync::{Mutex, MutexGuard};

use super::build::{IDLE_SWEEP_INTERVAL, INDEX_IDLE_AFTER};
use super::engine::{ENGINE_LOG, Engine, WRITE_FAILURES, Wake};
use super::entity::{Draft, Prepared};
use super::kv::KvEntry;
use super::names::inexact;

pub const COMPACTION_INTERVAL: Duration = Duration::from_secs(10);
pub const COMPACTION_RATIO: f64 = 0.5;
pub const COMPACTION_BATCH: usize = 512;
pub const CHECKPOINT_SPACING: i64 = 10;
pub const CHECKPOINT_MAX_GAP: Duration = Duration::from_secs(5 * 60);
pub const FORCED_CHECKPOINT_BYTES: i64 = 256 << 20;
pub const RECLAIM_ROUNDS: i32 = 3;
pub const RECLAIM_SPACING: Duration = Duration::from_secs(2);
pub const MAX_FLUSH_PAUSE: Duration = Duration::from_millis(250);
pub const MAX_COMPACTION_BATCH: usize = 8;
const EXAMINE_AGAIN_AFTER: Duration = Duration::from_secs(10 * 60);

#[derive(Default)]
pub(crate) struct MoveLock {
    held: Mutex<()>,
    gate: Mutex<()>,
    waiting: AtomicU32,
}

impl MoveLock {
    fn lock_for_move(&self) -> MutexGuard<'_, ()> {
        if self.waiting.load(Ordering::Acquire) > 0 {
            drop(self.gate.lock());
        }

        self.held.lock()
    }

    pub(crate) fn lock_first(&self) -> MutexGuard<'_, ()> {
        let gate = self.gate.lock();
        self.waiting.fetch_add(1, Ordering::AcqRel);
        let held = self.held.lock();
        self.waiting.fetch_sub(1, Ordering::AcqRel);
        drop(gate);

        held
    }
}

pub(crate) struct SegmentLive {
    pub(crate) bytes: BTreeMap<u32, i64>,
    pub(crate) weight: BTreeMap<u32, i64>,
}

#[derive(Default)]
pub(crate) struct CompactionState {
    examined: BTreeMap<u32, Examined>,
    last: u32,
}

#[derive(Clone, Copy)]
struct Examined {
    weight: Option<i64>,
    again_at: Option<Instant>,
}

impl Examined {
    fn is_due(&self, weight: i64, size: i64, now: Instant) -> bool {
        self.again_at.is_some_and(|at| now >= at)
            || self
                .weight
                .is_some_and(|seen| seen - weight >= (seen / 4).min(size / 16).max(1))
    }
}

#[derive(Default)]
struct Copied {
    moved: usize,
    postponed: bool,
}

enum CopyError {
    Read(BoxError),
    Write(BoxError),
}

enum CheckpointDue {
    Blocked,
    Nothing,
    PageRetry,
    Reclaim,
    Regular { volume: bool, urgent: bool },
}

fn written_len(rec: &Record) -> usize {
    encoded_len(
        rec.r#gen,
        rec.expires_at,
        rec.entity.len(),
        rec.key.len(),
        rec.value.len(),
    )
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct EngineStats {
    pub checkpoints: i64,
    pub last_checkpoint_ms: f64,
    pub log_since_checkpoint: i64,
    pub compacted_segments: i64,
    pub compacted_bytes: i64,
    pub conflicts: i64,
    pub value_cache_bytes: i64,
    pub value_cache_hits: i64,
    pub value_cache_misses: i64,
    pub segments: usize,
    pub log_bytes: i64,
    pub live_bytes: i64,
    pub pending_bytes: usize,
    pub dirty_page_bytes: i64,
    pub index_count: usize,
    pub index_bytes: i64,
    pub inline: bool,
    pub documents: i64,
    pub resident_struct_bytes: i64,
    pub page_cache_limit: i64,
    pub page_loads: i64,
    pub page_writes: i64,
    pub live_page_bytes: i64,
    pub checkpoints_stopped: bool,
}

#[doc(hidden)]
pub fn flush_pause_at(synced: Duration, dirty: i64, backlog: i64, flush: i64) -> Duration {
    if dirty >= flush || backlog >= flush / 2 {
        return Duration::ZERO;
    }

    synced.min(MAX_FLUSH_PAUSE)
}

fn report_left_segment(seg: &SegmentInfo, damaged_at: Option<u32>) {
    match damaged_at {
        Some(offset) => ENGINE_LOG.warn(
            "a damaged log segment is left out of compaction",
            crate::kv!["segment" => seg.id, "offset" => offset, "bytes" => seg.size],
        ),
        None => ENGINE_LOG.info(
            "a log segment is left out of compaction",
            crate::kv!["segment" => seg.id, "bytes" => seg.size],
        ),
    }
}

impl Engine {
    pub(crate) fn maintenance_loop(&self) {
        let mut ticker = crate::sync::Ticker::new(Duration::from_secs(1));
        let mut last_compaction = Instant::now();
        let mut last_sweep = Instant::now();
        let mut compacted = false;
        let mut sliced = false;
        loop {
            let deadline = if sliced {
                Instant::now()
            } else {
                ticker.deadline()
            };
            let volume = match self.bell.wait_flush_or(deadline) {
                Wake::Stop => return,
                Wake::Flush => true,
                Wake::Tick => {
                    if ticker.take(Instant::now()).is_none() && !sliced {
                        continue;
                    }
                    false
                }
            };

            self.guarded("maintenance", || {
                if last_sweep.elapsed() >= IDLE_SWEEP_INTERVAL {
                    last_sweep = Instant::now();
                    self.drop_idle_indexes(INDEX_IDLE_AFTER);
                    self.advise();
                    self.journal().close_retired();
                }

                if last_compaction.elapsed() >= COMPACTION_INTERVAL
                    && self.journal().failure().is_none()
                    && !self.checkpoints_stopped()
                {
                    last_compaction = Instant::now();
                    let budget = self.compaction_budget();
                    match self.compact_until_due(budget, volume, compacted) {
                        Err(err) => ENGINE_LOG
                            .error("compaction failed", crate::kv!["err" => log::display(&err)]),
                        Ok(n) if n > 0 => compacted = true,
                        Ok(_) => {}
                    }
                }
            });

            sliced = false;
            self.guarded("checkpoint", || {
                sliced = self.maintain(volume, &mut compacted);
            });
        }
    }

    fn compaction_budget(&self) -> usize {
        let Ok(segments) = self.journal().segments() else {
            return 1;
        };

        let Some(live) = self.segment_live.load_full() else {
            return 1;
        };

        let ckpt = self.last_checkpoint().pos;
        let now = self.compaction_now();
        let reclaimable = segments
            .iter()
            .filter(|seg| self.due_weight(&live, seg, ckpt, now).is_some())
            .count();

        (reclaimable / 2).clamp(1, MAX_COMPACTION_BATCH)
    }

    fn compaction_now(&self) -> Instant {
        match &self.opts.compaction_clock {
            Some(clock) => clock(),
            None => Instant::now(),
        }
    }

    fn postponed(&self, key: &[u8]) -> bool {
        self.opts
            .compaction_postpone
            .as_ref()
            .is_some_and(|postpone| postpone(key))
    }

    fn due_checkpoint(&self, signalled: bool, compacted: bool) -> CheckpointDue {
        if self.checkpoints_stopped() {
            return CheckpointDue::Blocked;
        }

        if let Some(due) = self.page_sync_retry_due() {
            if due && !self.patient.load(Ordering::SeqCst) {
                return CheckpointDue::PageRetry;
            }
            return CheckpointDue::Blocked;
        }

        if self.recount.counted() && self.segment_live.load().is_none() {
            return CheckpointDue::Regular {
                volume: true,
                urgent: true,
            };
        }

        if !signalled
            && self.dirty.load(Ordering::SeqCst) < self.dirty_flush_bytes()
            && self.reclaim_due()
        {
            return CheckpointDue::Reclaim;
        }

        let volume = signalled || self.dirty.load(Ordering::SeqCst) >= self.dirty_flush_bytes();
        let forced = self.log_since_checkpoint() >= self.forced_checkpoint_log();
        if volume || ((compacted || self.checkpoint_due()) && (self.checkpoint_spaced() || forced))
        {
            return CheckpointDue::Regular {
                volume,
                urgent: volume || forced,
            };
        }

        CheckpointDue::Nothing
    }

    fn checkpoint_waits(&self, signalled: bool, compacted: bool) -> bool {
        let signalled = signalled || self.bell.flush_requested();

        matches!(
            self.due_checkpoint(signalled, compacted),
            CheckpointDue::PageRetry | CheckpointDue::Regular { urgent: true, .. }
        )
    }

    fn due_weight(
        &self,
        live: &SegmentLive,
        seg: &SegmentInfo,
        ckpt: Position,
        now: Instant,
    ) -> Option<i64> {
        if seg.id >= ckpt.segment
            || seg.size <= 0
            || live.bytes.get(&seg.id).copied().unwrap_or(0) == 0
            || self.left_segments.lock().contains(&seg.id)
        {
            return None;
        }

        let weight = live.weight.get(&seg.id).copied().unwrap_or(0);
        if weight as f64 / seg.size as f64 >= COMPACTION_RATIO {
            return None;
        }

        match self.compaction.lock().examined.get(&seg.id) {
            Some(seen) if !seen.is_due(weight, seg.size, now) => None,
            _ => Some(weight),
        }
    }

    fn record_examined(&self, id: u32, weight: Option<i64>, again_at: Option<Instant>) {
        self.compaction
            .lock()
            .examined
            .insert(id, Examined { weight, again_at });
    }

    fn segment_exists(&self, id: u32) -> bool {
        match self.journal().segments() {
            Ok(segments) => segments.iter().any(|seg| seg.id == id),
            Err(_) => true,
        }
    }

    #[doc(hidden)]
    pub fn examined_segments(&self) -> Vec<u32> {
        self.compaction.lock().examined.keys().copied().collect()
    }

    #[doc(hidden)]
    pub fn compact_then_maintain(&self, max_segments: usize) -> Result<usize, BoxError> {
        let done = self.compact_until_due(max_segments, false, false)?;
        let mut compacted = done > 0;
        self.maintain(false, &mut compacted);

        Ok(done)
    }

    #[doc(hidden)]
    pub fn measure_dirty_now(&self) -> i64 {
        self.measure_dirty()
    }

    fn maintain(&self, volume: bool, compacted: &mut bool) -> bool {
        match self.due_checkpoint(volume, *compacted) {
            CheckpointDue::Blocked => false,
            CheckpointDue::PageRetry => {
                *compacted = false;
                let res = self.checkpoint_try(true);
                self.report_checkpoint(&res);
                if let Err(err) = res
                    && !self.page_sync_waiting()
                {
                    self.log_checkpoint_failure(&err);
                }
                self.measure_dirty();
                self.signal_flushed();
                false
            }
            CheckpointDue::Reclaim => {
                *compacted = false;
                let res = self.reclaim_round();
                self.report_checkpoint(&res);
                if let Err(err) = res {
                    self.log_checkpoint_failure(&err);
                }
                self.measure_dirty();
                self.signal_flushed();
                false
            }
            CheckpointDue::Regular { volume, .. } => {
                *compacted = false;
                let res = self.checkpoint_with(volume);
                self.report_checkpoint(&res);
                if let Err(err) = res
                    && !self.page_sync_waiting()
                {
                    self.log_checkpoint_failure(&err);
                }
                if self.measure_dirty() < self.dirty_flush_bytes() {
                    self.bell.withdraw_flush();
                }
                self.signal_flushed();
                false
            }
            CheckpointDue::Nothing => self.write_ahead_if_due(),
        }
    }

    pub(crate) fn report_checkpoint(&self, res: &Result<(), BoxError>) {
        if let Some(hook) = &self.opts.on_checkpoint {
            hook(res.as_ref().err());
        }
    }

    pub(crate) fn log_checkpoint_failure(&self, err: &BoxError) {
        let (suppressed, ok) = WRITE_FAILURES.allow("checkpoint");
        if ok {
            ENGINE_LOG.error(
                "checkpoint failed",
                &log::with_suppressed(crate::kv!["err" => log::display(err)], suppressed),
            );
        }
    }

    pub fn log_since_checkpoint(&self) -> i64 {
        let since = self
            .journal()
            .logged()
            .saturating_sub(self.last_checkpoint().logged);

        i64::try_from(since).unwrap_or(i64::MAX)
    }

    fn forced_checkpoint_log(&self) -> i64 {
        (2 * self.opts.max_log_bytes).max(FORCED_CHECKPOINT_BYTES)
    }

    pub(crate) fn flush_pause(&self, synced: Duration) -> Duration {
        if self.closed.load(Ordering::SeqCst) {
            return Duration::ZERO;
        }

        let pause = flush_pause_at(
            synced,
            self.dirty.load(Ordering::SeqCst),
            self.backlog_bytes.load(Ordering::SeqCst),
            self.dirty_flush_bytes(),
        );
        if pause > Duration::ZERO && self.slice_pause(pause) {
            return Duration::ZERO;
        }

        pause
    }

    fn checkpoint_spaced(&self) -> bool {
        let Some(at) = self.last_checkpoint().at else {
            return true;
        };

        let nanos = self.stats.checkpoint_nanos.load(Ordering::SeqCst);
        let spacing = Duration::from_nanos(nanos.saturating_mul(CHECKPOINT_SPACING).max(0) as u64);
        let gap = CHECKPOINT_MAX_GAP.min(spacing);

        at.elapsed() >= gap
    }

    fn checkpoint_due(&self) -> bool {
        let since = self.log_since_checkpoint();
        if since <= 0 {
            let last = self.last_checkpoint();
            return last.at.is_none()
                && self.journal().position().segment != last.pos.segment.max(1);
        }

        if self.opts.max_log_bytes > 0 && since >= self.opts.max_log_bytes {
            return true;
        }

        if self.opts.checkpoint_every.is_zero() {
            return false;
        }

        match self.last_checkpoint().at {
            None => true,
            Some(at) => at.elapsed() >= self.opts.checkpoint_every,
        }
    }

    pub fn compact(&self, max_segments: usize) -> Result<usize, BoxError> {
        self.compact_until_due(max_segments, false, false)
    }

    fn compact_until_due(
        &self,
        max_segments: usize,
        signalled: bool,
        compacted: bool,
    ) -> Result<usize, BoxError> {
        if self.segment_live.load().is_none() {
            return Ok(0);
        }

        let segments = self.journal().segments()?;

        let ckpt = self.last_checkpoint().pos;

        let first = {
            let mut state = self.compaction.lock();
            state
                .examined
                .retain(|id, _| segments.binary_search_by_key(id, |seg| seg.id).is_ok());
            segments.partition_point(|seg| seg.id <= state.last)
        };
        let (before, after) = segments.split_at(first);

        let limit = max_segments.max(MAX_COMPACTION_BATCH);
        let mut done = 0usize;
        let mut examined = 0usize;
        for seg in after.iter().chain(before) {
            if done >= max_segments
                || examined >= limit
                || self.closed.load(Ordering::SeqCst)
                || (examined > 0 && self.checkpoint_waits(signalled, compacted))
            {
                break;
            }

            let Some(live) = self.segment_live.load_full() else {
                break;
            };
            let Some(weight) = self.due_weight(&live, seg, ckpt, self.compaction_now()) else {
                continue;
            };

            examined += 1;
            self.compaction.lock().last = seg.id;
            if self.examine_segment(seg, weight)? {
                done += 1;
            }
        }

        Ok(done)
    }

    fn examine_segment(&self, seg: &SegmentInfo, weight: i64) -> Result<bool, BoxError> {
        let start = Instant::now();
        let measured = self.measure_segment(seg.id);
        if self.closed.load(Ordering::SeqCst) {
            return Ok(false);
        }

        match measured {
            Ok((_, Scan::Left { damaged_at })) => {
                self.leave_segment(seg, damaged_at);
                return Ok(false);
            }
            Ok((bytes, Scan::Done)) if bytes as f64 / seg.size as f64 >= COMPACTION_RATIO => {
                self.record_examined(seg.id, Some(weight), None);
                return Ok(false);
            }
            _ => {}
        }

        let mut copied = Copied::default();
        match self.compact_segment(seg.id, &mut copied) {
            Ok(Scan::Left { damaged_at }) => {
                self.leave_segment(seg, damaged_at);
                return Ok(false);
            }
            Ok(Scan::Done) => {
                let again_at = copied
                    .postponed
                    .then(|| self.compaction_now() + EXAMINE_AGAIN_AFTER);
                self.record_examined(seg.id, Some(weight), again_at);
            }
            Err(_) if self.closed.load(Ordering::SeqCst) => return Ok(false),
            Err(CopyError::Read(err)) => {
                if !self.segment_exists(seg.id) {
                    self.compaction.lock().examined.remove(&seg.id);
                    return Ok(false);
                }
                self.record_examined(
                    seg.id,
                    None,
                    Some(self.compaction_now() + EXAMINE_AGAIN_AFTER),
                );
                return Err(err);
            }
            Err(CopyError::Write(err)) => return Err(err),
        }

        if copied.moved == 0 {
            return Ok(false);
        }

        self.stats.compacted_segments.fetch_add(1, Ordering::SeqCst);
        self.stats
            .compacted_bytes
            .fetch_add(seg.size, Ordering::SeqCst);
        ENGINE_LOG.debug(
            "log segment compacted",
            crate::kv![
                "segment" => seg.id,
                "moved" => copied.moved,
                "bytes" => seg.size,
                "duration_ms" => log::since(start),
            ],
        );

        Ok(true)
    }

    fn leave_segment(&self, seg: &SegmentInfo, damaged_at: Option<u32>) {
        self.left_segments.lock().insert(seg.id);
        report_left_segment(seg, damaged_at);
    }

    fn measure_segment(&self, id: u32) -> Result<(i64, Scan), BoxError> {
        let mut bytes = 0usize;
        let scan = self.journal().scan_segment(id, |recs| {
            let mut docs: BTreeMap<&[u8], Vec<&Record>> = BTreeMap::new();
            for rec in recs.iter() {
                match rec.kind {
                    journal::KIND_DOC_PUT | journal::KIND_DOC_MOVE => {
                        docs.entry(rec.entity.as_slice()).or_default().push(rec);
                    }
                    journal::KIND_KV_PUT | journal::KIND_KV_MOVE => {
                        let live = self
                            .kv
                            .shard(&rec.key)
                            .read()
                            .get(&rec.key)
                            .is_some_and(|entry| entry.lsn == rec.lsn);
                        if live {
                            bytes += BATCH_HEADER_SIZE + written_len(rec);
                        }
                    }
                    _ => {}
                }
            }

            for (name, list) in docs {
                bytes += self.measure_docs(name, &list);
            }

            Ok(())
        })?;

        Ok((bytes as i64, scan))
    }

    fn measure_docs(&self, name: &[u8], recs: &[&Record]) -> usize {
        let Some(ent) = self.entity(name, false) else {
            return 0;
        };

        let mut bytes = 0usize;
        for chunk in recs.chunks(COMPACTION_BATCH) {
            let r = ent.root.load_full();
            let live: usize = chunk
                .iter()
                .filter(|rec| {
                    r.slot_by_id(&rec.key).is_some_and(|s| {
                        s.lsn == rec.lsn
                            && (rec.r#gen == r.gen_ || inexact(name))
                            && s.loc == rec.loc
                    })
                })
                .map(|rec| written_len(rec))
                .sum();
            if live > 0 {
                bytes += BATCH_HEADER_SIZE + live;
            }
        }

        bytes
    }

    fn compact_segment(&self, id: u32, copied: &mut Copied) -> Result<Scan, CopyError> {
        let mut refused = false;
        let scanned = self.journal().scan_segment(id, |recs| {
            let res = self.move_records(recs, copied);
            refused = res.is_err();
            res
        });

        scanned.map_err(|err| {
            if refused {
                CopyError::Write(err)
            } else {
                CopyError::Read(err)
            }
        })
    }

    fn move_records(&self, recs: &[Record], copied: &mut Copied) -> Result<(), BoxError> {
        let mut docs: BTreeMap<Vec<u8>, Vec<&Record>> = BTreeMap::new();
        let mut kvs: Vec<&Record> = Vec::new();
        for rec in recs.iter() {
            match rec.kind {
                journal::KIND_DOC_PUT | journal::KIND_DOC_MOVE => {
                    docs.entry(rec.entity.clone()).or_default().push(rec);
                }
                journal::KIND_KV_PUT | journal::KIND_KV_MOVE => kvs.push(rec),
                _ => {}
            }
        }

        for (name, list) in &docs {
            copied.moved += self.move_docs(name, list, &mut copied.postponed)?;
        }

        for rec in kvs {
            if self.move_kv(rec, &mut copied.postponed)? {
                copied.moved += 1;
            }
        }

        Ok(())
    }

    fn move_docs(
        &self,
        name: &[u8],
        recs: &[&Record],
        postponed: &mut bool,
    ) -> Result<usize, BoxError> {
        let Some(ent) = self.entity(name, false) else {
            return Ok(0);
        };

        let mut moved = 0usize;
        let mut start = 0usize;
        while start < recs.len() {
            let end = (start + COMPACTION_BATCH).min(recs.len());

            self.warm_slots(&ent, recs[start..end].iter().map(|rec| rec.key.as_slice()));
            let _moving = self.moves.lock_for_move();
            let mut guard = ent.apply.lock();
            let r = ent.root.load_full();
            let mut batch: Vec<Record> = Vec::new();
            for rec in &recs[start..end] {
                let Some(s) = r.slot_by_id(&rec.key) else {
                    continue;
                };
                if s.lsn != rec.lsn || s.loc != rec.loc || (rec.r#gen != r.gen_ && !inexact(name)) {
                    continue;
                }
                if self.postponed(&rec.key) {
                    *postponed = true;
                    continue;
                }

                batch.push(Record {
                    kind: journal::KIND_DOC_MOVE,
                    entity: name.to_vec(),
                    key: rec.key.clone(),
                    r#gen: r.gen_,
                    value: rec.value.clone(),
                    ..Record::default()
                });
            }

            if batch.is_empty() {
                drop(guard);
                start += COMPACTION_BATCH;
                continue;
            }

            if let Err(err) = self.journal().append(&mut batch) {
                drop(guard);
                return Err(Box::new(err));
            }

            {
                let mut d = Draft::new(self, &ent, &mut guard);
                for rec in &batch {
                    d.put(rec, Prepared::default(), false);
                }
                d.publish();
            }
            drop(guard);

            moved += batch.len();
            start += COMPACTION_BATCH;
        }

        Ok(moved)
    }

    fn move_kv(&self, rec: &Record, postponed: &mut bool) -> Result<bool, BoxError> {
        let mut sh = self.kv.shard(&rec.key).write();

        let Some(entry) = sh.get(&rec.key).cloned() else {
            return Ok(false);
        };
        if entry.lsn != rec.lsn {
            return Ok(false);
        }
        if self.postponed(&rec.key) {
            *postponed = true;
            return Ok(false);
        }
        let Ok(value) = entry.value.clone() else {
            return Ok(false);
        };

        let mut recs = vec![Record {
            kind: journal::KIND_KV_MOVE,
            key: rec.key.clone(),
            value: value.unwrap_or_default(),
            expires_at: entry.expires_at,
            ..Record::default()
        }];
        if let Err(err) = self.journal().append(&mut recs) {
            return Err(Box::new(err));
        }

        let mut moved: KvEntry = (*entry).clone();
        moved.lsn = recs[0].lsn;
        moved.loc = recs[0].loc;
        sh.insert(rec.key.clone(), Arc::new(moved));

        Ok(true)
    }

    pub fn stats(&self) -> EngineStats {
        let mut s = EngineStats {
            checkpoints: self.stats.checkpoints.load(Ordering::SeqCst),
            last_checkpoint_ms: self.stats.checkpoint_nanos.load(Ordering::SeqCst) as f64 / 1e6,
            log_since_checkpoint: self.log_since_checkpoint(),
            compacted_segments: self.stats.compacted_segments.load(Ordering::SeqCst),
            compacted_bytes: self.stats.compacted_bytes.load(Ordering::SeqCst),
            conflicts: self.stats.conflicts.load(Ordering::SeqCst),
            value_cache_hits: self.cache.hits.load(Ordering::SeqCst),
            value_cache_misses: self.cache.misses.load(Ordering::SeqCst),
            pending_bytes: self.journal().pending_bytes(),
            dirty_page_bytes: self.dirty.load(Ordering::SeqCst),
            inline: self.inline,
            live_page_bytes: self.stats.live_pages.load(Ordering::SeqCst),
            checkpoints_stopped: self.checkpoints_stopped(),
            ..EngineStats::default()
        };

        if !self.inline {
            s.value_cache_bytes = self.cache.size();
        }

        if let Ok(segs) = self.journal().segments() {
            s.segments = segs.len();
            for seg in segs {
                s.log_bytes += seg.size;
            }
        }

        if let Some(live) = self.segment_live.load_full() {
            for b in live.bytes.values() {
                s.live_bytes += b;
            }
        }

        {
            let c = self.catalog.read();
            for ent in c.entities.values() {
                let r = ent.root.load_full();
                s.documents += r.slots.len() as i64;
                for (name, idx) in r.indexes.iter() {
                    if idx.ready && !idx.dormant {
                        s.index_count += 1;
                        s.index_bytes += ent.meta(name).bytes.load(Ordering::SeqCst);
                    }
                }
            }
        }

        let pages = self.pages.stats();
        s.resident_struct_bytes = pages.resident;
        s.page_cache_limit = pages.limit;
        s.page_loads = pages.loads;
        s.page_writes = pages.writes;

        s
    }
}

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::error::Error as StdError;
use std::fmt;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::check::{Document, Expected};
use super::fs::{File, Fs};
use super::header::{self, HeaderRepair, Start, follows};
use super::loss::{Accept, Found, LogIncomplete, Loss, LossChanged};
use super::record::{
    BATCH_HEADER_SIZE, BATCH_MAGIC, Batch, Error, Location, Position, Record, SEGMENT_HEADER_SIZE,
    append_batch, batch_fits, batch_payload, batch_size, check_batches, check_segment_header,
    decode_batch, is_empty_batch, read_batch, recover_batch, segment_header, whole_batch,
};
use super::watch::{Notices, Outbox, Verdict, Watch};
use crate::durable::{self, DirEntry, FsError, OpenFlags, filepath, find_errno};
use crate::gocompat::errors::{self as goerrors, BoxError};
use crate::gocompat::time as gotime;
use crate::gocompat::{sort, strconv};
use crate::log::{self, Throttle};
use crate::sync::{Condvar, Mutex, RwLock, Signal, Stop, Ticker, spawn};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Mode {
    #[default]
    Background,
    Write,
    Sync,
}

pub const DEFAULT_SEGMENT_SIZE: i64 = 64 << 20;
const DEFAULT_MAX_PENDING: usize = 16 << 20;
const RETIRE_GRACE: Duration = Duration::from_secs(2 * 60);
const SEGMENT_SUFFIX: &str = ".seg";
const DAMAGED_SUFFIX: &str = ".damaged";
const CHUNK_BUFFER_SIZE: usize = 64 << 10;
const LOST_START: usize = 512;
const FILE_JUMP: u32 = 1_000_000;
pub(super) const LSN_JUMP: u64 = 1 << 32;
const EARLIER_DAMAGE: &str = "the previous checkpoint is used and the log ends before write <n>: recorded writes are missing, so documents, keys, accounts and access rights may be missing or back to an earlier state. A damaged part of the log was set aside by an earlier start. Check your recent data, or restore a backup";
const UNSIZED_AT_START: &str = "cannot read the size of a log segment";
const UNSIZED_LEFT_ASIDE: &str = "cannot read the size of a log segment, it is left aside";
static UNSIZED_WARNINGS: Throttle = Throttle::new(Duration::from_secs(60));
pub(crate) const UNCHANGED: &str = "Nothing was changed. ";
pub(crate) const REFUSAL_END: &str =
    "Start again first. If the error stays, check the disk and the permissions of the data folder.";

pub type WriteErrorHook = Arc<dyn Fn(&(dyn StdError + Send + Sync + 'static)) + Send + Sync>;

#[derive(Clone, Default)]
pub struct Options {
    pub mode: Mode,
    pub segment_size: i64,
    pub retire_grace: Duration,
    pub flush_interval: Duration,
    pub max_pending: usize,
    pub fs: Option<Arc<dyn Fs>>,
    pub on_write_error: Option<WriteErrorHook>,
    pub sync_bytes: i64,
    pub changed_at_start: bool,
}

#[derive(Clone)]
struct Chunk {
    segment: u32,
    offset: u32,
    data: Vec<u8>,
    cap: usize,
    fresh: bool,
}

struct RetiredFile {
    id: u32,
    file: Arc<dyn File>,
    since: Instant,
}

struct Cut {
    id: u32,
    file: Arc<dyn File>,
    at: u64,
    header: Option<Vec<u8>>,
    tail: Option<Vec<u8>>,
}

enum Content {
    Blank,
    Partial,
    Header,
    Data,
}

struct State {
    next_lsn: u64,
    active: u32,
    active_size: u32,
    pending: Vec<Arc<Chunk>>,
    inflight: Vec<Arc<Chunk>>,
    appended: u64,
    written: u64,
    wrote: u64,
    pending_len: usize,
    write_err: Option<Arc<dyn StdError + Send + Sync>>,
    attempts: u64,
    closed: bool,
    held: Vec<Arc<Chunk>>,
    held_len: usize,
    rewrite: bool,
    failures: u64,
    fresh: Option<u32>,
    unloaded: Vec<u32>,
    cited_lsn: u64,
    named_lsns: Vec<u64>,
    checkpointed_at: Option<String>,
    accept: Option<(Accept, Vec<Loss>)>,
    replayed: u64,
    watches: BTreeMap<(u64, u64), Watch>,
}

#[derive(Default)]
struct Files {
    files: HashMap<u32, Arc<dyn File>>,
    created: HashSet<u32>,
    dirty: HashSet<u32>,
    dir_unsynced: bool,
    retired: Vec<RetiredFile>,
}

pub struct Journal {
    dir: PathBuf,
    opts: Options,
    fs: Arc<dyn Fs>,

    mu: Mutex<State>,
    done: Condvar,
    room: Condvar,
    started: AtomicBool,
    flushed: AtomicU64,
    degraded: AtomicBool,

    kick: Signal,
    stop: Stop,
    threads: Mutex<Vec<JoinHandle<()>>>,

    holds: AtomicI32,
    sync_mu: Mutex<()>,
    names_mu: Mutex<()>,
    sync_kick: Signal,
    unsynced: AtomicU64,
    syncing_len: AtomicUsize,
    room_wanted: AtomicBool,
    draining: AtomicBool,

    files: RwLock<Files>,
}

#[derive(Clone, Default)]
pub struct Ticket {
    j: Option<Arc<Journal>>,
    at: u64,
}

struct SharedError(Arc<dyn StdError + Send + Sync>);

impl fmt::Display for SharedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&*self.0, f)
    }
}

impl fmt::Debug for SharedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&*self.0, f)
    }
}

impl StdError for SharedError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        Some(&*self.0)
    }
}

fn shared(err: &Arc<dyn StdError + Send + Sync>) -> BoxError {
    Box::new(SharedError(err.clone()))
}

const HELD_LIMIT: u64 = 8 << 20;
pub const HELD_HARD_LIMIT: usize = 64 << 20;
const HELD_WAIT: Duration = Duration::from_millis(100);

fn bytes_of(chunks: &[Arc<Chunk>]) -> usize {
    chunks.iter().map(|c| c.data.len()).sum()
}

pub fn segment_name(id: u32) -> String {
    format!("{id:06}{SEGMENT_SUFFIX}")
}

#[derive(Debug)]
struct Refused {
    cause: Box<dyn StdError + Send + Sync>,
    changed_at_start: bool,
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let unchanged = if self.changed_at_start { "" } else { UNCHANGED };
        write!(f, "{}. {unchanged}{REFUSAL_END}", self.cause)
    }
}

impl StdError for Refused {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        Some(&*self.cause)
    }
}

#[derive(Debug)]
struct UnreadableSize {
    id: u32,
    path: PathBuf,
    cause: FsError,
}

impl fmt::Display for UnreadableSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "cannot read the size of {}: {}",
            self.path.display(),
            self.cause.io_error()
        )
    }
}

impl StdError for UnreadableSize {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        Some(&self.cause)
    }
}

struct Listed {
    sized: Vec<SegmentInfo>,
    unsized_: Vec<UnreadableSize>,
    taken: u32,
    aside: BTreeSet<u32>,
}

fn entry_size(fs: &dyn Fs, path: &Path, entry: &DirEntry) -> Result<u64, FsError> {
    if let Some(size) = entry.size() {
        return Ok(size);
    }

    if let Some(errno) = entry.size_errno() {
        return Err(FsError::new(
            "stat",
            path,
            io::Error::from_raw_os_error(errno),
        ));
    }

    let f = fs.open_file(path, OpenFlags::RDONLY, 0o600)?;
    let size = f.size();
    let _ = f.close();
    size
}

pub fn open(dir: &Path, opts: Options) -> Result<Arc<Journal>, FsError> {
    let journal = open_without_folder(dir, opts);
    journal.fs.mkdir_all(dir, 0o700)?;

    Ok(journal)
}

pub(crate) fn open_without_folder(dir: &Path, mut opts: Options) -> Arc<Journal> {
    let fs = durable::or(opts.fs.take());
    opts.fs = Some(fs.clone());

    if opts.segment_size <= 0 {
        opts.segment_size = DEFAULT_SEGMENT_SIZE;
    }
    if opts.retire_grace.is_zero() {
        opts.retire_grace = RETIRE_GRACE;
    }

    if opts.max_pending == 0 {
        opts.max_pending = DEFAULT_MAX_PENDING;
    }

    Arc::new(Journal {
        dir: dir.to_path_buf(),
        opts,
        fs,
        mu: Mutex::new(State {
            next_lsn: 1,
            active: 0,
            active_size: 0,
            pending: Vec::new(),
            inflight: Vec::new(),
            appended: 0,
            written: 0,
            wrote: 0,
            pending_len: 0,
            write_err: None,
            held: Vec::new(),
            held_len: 0,
            rewrite: false,
            failures: 0,
            fresh: None,
            unloaded: Vec::new(),
            cited_lsn: 0,
            named_lsns: Vec::new(),
            checkpointed_at: None,
            accept: None,
            replayed: 0,
            attempts: 0,
            closed: false,
            watches: BTreeMap::new(),
        }),
        done: Condvar::new(),
        room: Condvar::new(),
        started: AtomicBool::new(false),
        flushed: AtomicU64::new(0),
        degraded: AtomicBool::new(false),
        kick: Signal::new(),
        stop: Stop::new(),
        threads: Mutex::new(Vec::new()),
        holds: AtomicI32::new(0),
        sync_mu: Mutex::new(()),
        names_mu: Mutex::new(()),
        sync_kick: Signal::new(),
        unsynced: AtomicU64::new(0),
        syncing_len: AtomicUsize::new(0),
        room_wanted: AtomicBool::new(false),
        draining: AtomicBool::new(false),
        files: RwLock::new(Files::default()),
    })
}

fn new_chunk_cap(size: usize) -> usize {
    if size > CHUNK_BUFFER_SIZE {
        return size;
    }

    CHUNK_BUFFER_SIZE
}

fn copy_from_chunks(out: &mut [u8], loc: Location, chunks: &[Arc<Chunk>]) -> bool {
    for c in chunks {
        if c.segment != loc.segment
            || loc.offset < c.offset
            || loc.offset.wrapping_add(loc.length) > c.offset.wrapping_add(c.data.len() as u32)
        {
            continue;
        }

        let src = &c.data[(loc.offset - c.offset) as usize..];
        let n = out.len().min(src.len());
        out[..n].copy_from_slice(&src[..n]);

        return true;
    }

    false
}

pub struct ReadWindow {
    buf: Vec<u8>,
    segment: u32,
    start: u32,
    size: u32,
    pace: Option<Box<dyn FnMut(Duration) + Send>>,
}

pub fn new_read_window(size: usize, pace: Option<Box<dyn FnMut(Duration) + Send>>) -> ReadWindow {
    ReadWindow {
        buf: vec![0u8; size],
        segment: 0,
        start: 0,
        size: 0,
        pace,
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SegmentInfo {
    pub id: u32,
    pub size: i64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct BatchAt {
    pub segment: u32,
    pub offset: u32,
    pub size: u32,
    pub crc: u32,
}

impl BatchAt {
    fn of(data: &[u8], segment: u32, pos: usize, size: usize) -> BatchAt {
        BatchAt {
            segment,
            offset: pos as u32,
            size: size as u32,
            crc: u32::from_le_bytes([data[pos + 8], data[pos + 9], data[pos + 10], data[pos + 11]]),
        }
    }
}

pub enum Replayed<'a> {
    Recovering {
        at: &'a BatchAt,
        lsns: (u64, u64),
    },
    Batch {
        recs: &'a mut [Record],
        at: &'a BatchAt,
    },
    SettingAside {
        stats: &'a ReplayStats,
    },
    Unrecognised {
        segment: u32,
        last_lsn: u64,
        cited: &'a mut bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scan {
    Done,
    Left { damaged_at: Option<u32> },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReplayStats {
    pub set_aside: Vec<u32>,
    pub damaged: Vec<u32>,
    pub batches: usize,
    pub records: usize,
    pub truncated: i64,
    pub last_lsn: u64,
    pub repaired: bool,
    pub empty_last: Option<u32>,
    pub headers: Vec<HeaderRepair>,
    pub unloaded: Vec<u32>,
    pub reached: u64,
    pub listed: Vec<SegmentInfo>,
    pub aside: BTreeSet<u32>,
    pub taken: u32,
    pub missing_before: Option<String>,
    pub found: Option<Found>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Beyond {
    Follows,
    CutShort,
    Apart,
}

struct Pass<F> {
    apply: F,
    failure: Option<BoxError>,
    losses: Vec<Loss>,
    lost: bool,
    accepting: bool,
    gap: bool,
    keeps: bool,
    absent: Vec<Loss>,
    hole: Option<(u32, u32)>,
    later_holes: Vec<(u32, u32)>,
    ranges: Vec<(u32, u32)>,
}

impl<F> Pass<F>
where
    F: FnMut(Replayed<'_>) -> Result<(), BoxError>,
{
    fn cites(&mut self, segment: u32, last_lsn: u64) -> Result<bool, BoxError> {
        let mut cited = false;
        let asked = (self.apply)(Replayed::Unrecognised {
            segment,
            last_lsn,
            cited: &mut cited,
        });
        if let Err(err) = asked
            && self.failure.is_none()
        {
            return Err(err);
        }

        Ok(cited)
    }

    fn check_behind(
        &mut self,
        unloaded: u32,
        behind: &[SegmentInfo],
        last_lsn: u64,
    ) -> Result<(), BoxError> {
        for seg in behind {
            if self.cites(seg.id, last_lsn)? {
                self.losses.push(Loss::Header {
                    segment: unloaded,
                    carried: None,
                });
                break;
            }
        }

        Ok(())
    }

    fn step(&mut self, step: Replayed<'_>) {
        if self.losses.is_empty() && (self.accepting || !self.lost) && self.failure.is_none() {
            self.failure = (self.apply)(step).err();
        }
    }

    fn reach(&mut self, recs: &[Record], last: u64, reached: &mut u64) {
        let Some(first) = recs.first().map(|r| r.lsn) else {
            return;
        };
        if let Some(hole) = self.hole.take() {
            let later = std::mem::take(&mut self.later_holes);
            if !follows(first, last.saturating_add(LSN_JUMP + 1)) {
                note_missing(&mut self.absent, hole.0);
                self.ranges
                    .extend(std::iter::once(hole).chain(later).map(numbers));
                self.lost = true;
            }
        }
        let next = reached.wrapping_add(1);
        self.gap |= first > next && !follows(first, next);
        if !self.gap {
            *reached = recs.iter().map(|r| r.lsn).fold(*reached, u64::max);
        }
    }
}

fn note_missing(losses: &mut Vec<Loss>, segment: u32) {
    let named = |loss: &Loss| matches!(*loss, Loss::Missing { segment: id, .. } if id == segment);
    if !losses.iter().any(named) {
        losses.push(Loss::Missing {
            segment,
            checkpoint: false,
        });
    }
}

fn holes(from: u32, listed: &[SegmentInfo], aside: &BTreeSet<u32>) -> Vec<(u32, u32)> {
    let mut found = Vec::new();
    let mut next = from.max(1);
    for seg in listed.iter().filter(|s| s.id >= from) {
        for &id in aside.range(next.min(seg.id)..seg.id) {
            if id != next {
                break;
            }
            next += 1;
        }
        if next < seg.id {
            found.push((next, seg.id));
        }
        next = next.max(seg.id.saturating_add(1));
    }

    found
}

fn jumped((first, next): (u32, u32)) -> bool {
    next - first >= FILE_JUMP - 1
}

fn numbers((first, next): (u32, u32)) -> (u32, u32) {
    (first, next - 1)
}

pub(crate) fn missing_ranges(mut found: Vec<(u32, u32)>, aside: &BTreeSet<u32>) -> Vec<(u32, u32)> {
    found.sort_unstable();
    let mut joined: Vec<(u32, u32)> = Vec::new();
    for (first, last) in found {
        match joined.last_mut() {
            Some(prev) if first <= prev.1.saturating_add(1) => prev.1 = prev.1.max(last),
            _ => joined.push((first, last)),
        }
    }

    let mut ranges = Vec::new();
    for (first, last) in joined {
        let mut next = Some(first);
        for &kept in aside.range(first..=last) {
            ranges.extend(next.filter(|&n| n < kept).map(|n| (n, kept - 1)));
            next = kept.checked_add(1);
        }
        ranges.extend(next.filter(|&n| n <= last).map(|n| (n, last)));
    }

    ranges
}

fn lost_at_checkpoint(
    segments: &[SegmentInfo],
    from: Position,
    aside: &BTreeSet<u32>,
    copied: bool,
) -> Option<Loss> {
    let segment = from.segment;
    let recorded = from.offset as usize > SEGMENT_HEADER_SIZE;
    match segments.iter().find(|s| s.id == segment) {
        Some(found) => {
            (recorded && found.size < i64::from(from.offset)).then_some(Loss::Short { segment })
        }
        None if aside.contains(&segment) => None,
        None => {
            let first = from.offset == 0 && segment == 1 && (copied || !segments.is_empty());
            let ends = segment > 1 && segments.iter().all(|s| s.id < segment);
            (recorded || first || ends).then_some(Loss::Missing {
                segment,
                checkpoint: recorded,
            })
        }
    }
}

pub(super) const SEARCHED_BYTES: usize = 128 << 20;

fn note_damage<F>(
    read_only: bool,
    later: &[SegmentInfo],
    apply: &mut F,
    stats: &mut ReplayStats,
) -> Result<(), BoxError>
where
    F: FnMut(Replayed<'_>) -> Result<(), BoxError>,
{
    stats.set_aside.extend(later.iter().map(|s| s.id));
    if !read_only && (!stats.set_aside.is_empty() || !stats.damaged.is_empty()) {
        apply(Replayed::SettingAside { stats })?;
    }

    Ok(())
}

fn valid_batch_after(data: &[u8], mut from: usize, budget: &mut usize) -> bool {
    let magic = BATCH_MAGIC.to_le_bytes();

    while from < data.len() {
        let Some(i) = data[from..].windows(magic.len()).position(|w| w == magic) else {
            return false;
        };

        from += i;
        let at = &data[from..];
        let cost = BATCH_HEADER_SIZE + batch_payload(at).map_or(0, <[u8]>::len);
        if cost > *budget {
            return true;
        }
        *budget -= cost;

        if whole_batch(at).is_some() || is_empty_batch(at) {
            return true;
        }
        from += 1;
    }

    false
}

fn lost_start(data: &[u8]) -> bool {
    data.first_chunk::<LOST_START>()
        .is_some_and(|start| start.iter().all(|&b| b == 0))
}

fn read_segment(f: &dyn File, id: u32) -> Result<Vec<u8>, BoxError> {
    let mut data = vec![0u8; f.size()? as usize];
    let (n, err) = f.read_at(&mut data, 0);
    match err {
        Some(e) if !e.is_eof() => Err(Box::new(e)),
        _ if n != data.len() => Err(Box::new(Error::ShortRead(id))),
        _ => Ok(data),
    }
}

fn holds_data(f: &dyn File, id: u32, size: u64) -> Result<bool, BoxError> {
    let mut block = vec![0u8; CHUNK_BUFFER_SIZE];
    let mut at = 0;
    while at < size {
        let len = (size - at).min(CHUNK_BUFFER_SIZE as u64) as usize;
        let (n, err) = f.read_at(&mut block[..len], at);
        match err {
            Some(e) if !e.is_eof() => return Err(Box::new(e)),
            _ if n != len => return Err(Box::new(Error::ShortRead(id))),
            _ => {}
        }
        if block[..len].iter().any(|&b| b != 0) {
            return Ok(true);
        }
        at += len as u64;
    }
    Ok(false)
}

fn content_in(f: &dyn File, id: u32) -> Result<Content, BoxError> {
    let size = f.size()?;
    if size == SEGMENT_HEADER_SIZE as u64 && check_segment_header(&read_segment(f, id)?, id).is_ok()
    {
        return Ok(Content::Header);
    }
    if !holds_data(f, id, size)? {
        return Ok(Content::Blank);
    }
    if size < SEGMENT_HEADER_SIZE as u64 {
        return Ok(Content::Partial);
    }

    Ok(Content::Data)
}

fn empty_unused_segment(f: &dyn File, id: u32, path: &Path) -> Result<(), BoxError> {
    let size = f.size()?;
    if size <= SEGMENT_HEADER_SIZE as u64 {
        return Ok(());
    }
    if holds_data(f, id, size)? {
        return Err(Box::new(Error::SegmentHoldsData {
            segment: id,
            path: std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()),
        }));
    }
    f.truncate(0)?;

    Ok(())
}

#[derive(Debug)]
struct TailNotKept {
    segment: u32,
    path: PathBuf,
    dir: PathBuf,
    needed: usize,
    cause: FsError,
}

impl fmt::Display for TailNotKept {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "cannot write a copy of the damaged end of segment {} to {} ({} bytes needed): {}; the log was not changed, free {} bytes in {} and start again",
            self.segment,
            self.path.display(),
            self.needed,
            self.cause,
            self.needed,
            self.dir.display()
        )
    }
}

impl StdError for TailNotKept {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        Some(&self.cause)
    }
}

#[derive(Debug)]
struct FreshNotCreated {
    segment: u32,
    path: PathBuf,
    dir: PathBuf,
    cause: BoxError,
}

impl fmt::Display for FreshNotCreated {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "cannot create log segment {} at {} ({SEGMENT_HEADER_SIZE} bytes needed): {}; the log was not changed, free some disk space in {} or check its permissions, then start again",
            self.segment,
            self.path.display(),
            self.cause,
            self.dir.display()
        )
    }
}

impl StdError for FreshNotCreated {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        Some(&*self.cause)
    }
}

impl fmt::Debug for Ticket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Ticket")
            .field("journal", &self.j.as_ref().map(|j| j.dir.clone()))
            .field("at", &self.at)
            .finish()
    }
}

impl Ticket {
    pub fn wait(&self) -> Result<(), BoxError> {
        match &self.j {
            None => Ok(()),
            Some(j) if j.opts.mode == Mode::Background => Ok(()),
            Some(j) => j.wait_written(self.at),
        }
    }

    pub(crate) fn mode(&self) -> Option<Mode> {
        self.j.as_ref().map(|j| j.opts.mode)
    }

    pub(crate) fn same_journal(&self, other: &Ticket) -> bool {
        match (&self.j, &other.j) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }

    pub(crate) fn raise(&mut self, other: &Ticket) {
        self.at = self.at.max(other.at);
    }

    pub(crate) fn pending(&self) -> Option<(u64, u64)> {
        let st = self.j.as_ref()?.mu.lock();
        if st.written >= self.at || st.closed {
            return None;
        }

        Some((st.appended.saturating_sub(st.written), st.attempts))
    }

    pub(crate) fn durable(&self) -> bool {
        self.j
            .as_ref()
            .is_none_or(|j| j.mu.lock().written >= self.at)
    }

    pub(crate) fn settled(&self, start: u64) -> bool {
        match &self.j {
            None => true,
            Some(j) => verdict(&j.mu.lock(), self.at, start).is_some(),
        }
    }

    pub(crate) fn watch(&self, start: u64, id: u64, to: Arc<dyn Outbox>) -> Option<Verdict> {
        let Some(j) = &self.j else {
            return Some(Ok(()));
        };
        let mut st = j.mu.lock();
        let now = verdict(&st, self.at, start);
        if now.is_none() {
            st.watches.insert((self.at, id), Watch { start, to });
        }

        now
    }
}

fn verdict(st: &State, at: u64, start: u64) -> Option<Verdict> {
    if st.written >= at {
        return Some(Ok(()));
    }

    match &st.write_err {
        Some(e) if st.attempts > start || st.closed => Some(Err(shared(e))),
        None if st.closed => Some(Err(Box::new(Error::Closed))),
        _ => None,
    }
}

impl Journal {
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn start(self: &Arc<Self>) {
        if self
            .started
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            let writer = self.clone();
            let syncer = self.clone();
            let mut threads = self.threads.lock();
            threads.push(spawn("journal-writer", move || writer.writer()));
            threads.push(spawn("journal-syncer", move || syncer.syncer()));
        }
    }

    pub fn set_next_lsn(&self, lsn: u64) {
        let mut st = self.mu.lock();
        if lsn > st.next_lsn {
            st.next_lsn = lsn;
        }
    }

    pub fn next_lsn(&self) -> u64 {
        self.mu.lock().next_lsn
    }

    pub(crate) fn set_accept(&self, accept: Accept, unread: Vec<Loss>) {
        self.mu.lock().accept = Some((accept, unread));
    }

    pub(crate) fn copy_exists(&self) -> bool {
        self.list_segments()
            .is_ok_and(|listed| !listed.aside.is_empty())
    }

    pub(crate) fn set_cited_lsn(&self, lsn: u64) {
        self.mu.lock().cited_lsn = lsn;
    }

    pub(crate) fn set_named_lsns(&self, lsns: Vec<u64>) {
        self.mu.lock().named_lsns = lsns;
    }

    fn unreached(&self, origin: &Start, stats: &mut ReplayStats, file: u32) -> Option<Loss> {
        let last = origin.lsn.max(stats.last_lsn);
        let cited = (origin.cited > stats.reached).then_some(origin.cited);
        let named = self
            .mu
            .lock()
            .named_lsns
            .iter()
            .copied()
            .filter(|&n| n > last && !follows(n, last))
            .max();
        if cited.is_none()
            && let Some(n) = named.filter(|&n| n - last < LSN_JUMP)
            && stats.taken >= origin.from.segment.max(file)
        {
            stats.missing_before = Some(EARLIER_DAMAGE.replace("<n>", &n.to_string()));
            return None;
        }

        cited.max(named).map(|recorded| Loss::Unreached {
            read: stats.reached,
            recorded,
        })
    }

    pub(crate) fn set_checkpointed_at(&self, created_at: &[u8]) {
        let at = gotime::parse(gotime::RFC3339, created_at)
            .ok()
            .map(|_| String::from_utf8_lossy(created_at).into_owned());
        self.mu.lock().checkpointed_at = at;
    }

    pub fn position(&self) -> Position {
        let st = self.mu.lock();
        Journal::position_locked(&st)
    }

    pub fn logged(&self) -> u64 {
        let st = self.mu.lock();
        st.replayed.saturating_add(st.appended)
    }

    pub fn mark(&self) -> (Position, u64, u64) {
        let st = self.mu.lock();
        (
            Journal::position_locked(&st),
            st.next_lsn.wrapping_sub(1),
            st.replayed.saturating_add(st.appended),
        )
    }

    fn position_locked(st: &State) -> Position {
        if st.active == 0 {
            return Position {
                segment: 1,
                offset: SEGMENT_HEADER_SIZE as u32,
            };
        }

        Position {
            segment: st.active,
            offset: st.active_size,
        }
    }

    pub fn append(self: &Arc<Self>, recs: &mut [Record]) -> Result<Ticket, Error> {
        if recs.is_empty() {
            return Ok(Ticket::default());
        }

        let size = batch_size(recs);
        if !batch_fits(recs.len()) || size as i64 > i64::from(u32::MAX) - SEGMENT_HEADER_SIZE as i64
        {
            return Err(Error::TooLarge(size));
        }

        let mut st = self.mu.lock();
        if st.closed {
            return Err(Error::Closed);
        }

        if st.active == 0
            || st.fresh.is_some()
            || (i64::from(st.active_size) + size as i64 > self.opts.segment_size
                && st.active_size as usize > SEGMENT_HEADER_SIZE)
        {
            if st.fresh.is_none() && st.active == u32::MAX {
                return Err(Error::SegmentHoldsData {
                    segment: st.active,
                    path: self.segment_path(st.active),
                });
            }
            Journal::rotate_locked(&mut st);
        }

        let (active, active_size, next_lsn) = (st.active, st.active_size, st.next_lsn);
        let idx = Journal::tail_chunk_locked(&mut st, size);
        let c = Arc::make_mut(&mut st.pending[idx]);
        let before = c.data.len();
        append_batch(&mut c.data, recs, next_lsn, active_size, active);
        let written = c.data.len() - before;
        st.next_lsn = st.next_lsn.wrapping_add(recs.len() as u64);
        st.active_size = st.active_size.wrapping_add(written as u32);
        st.appended += written as u64;
        st.pending_len += written;
        let t = Ticket {
            j: Some(self.clone()),
            at: st.appended,
        };
        let urgent = self.opts.mode != Mode::Background || st.pending_len >= self.opts.max_pending;
        drop(st);

        if urgent {
            self.signal();
        }

        Ok(t)
    }

    fn rotate_locked(st: &mut State) {
        st.active = st.fresh.take().unwrap_or(st.active.saturating_add(1));
        st.active_size = 0;
        let header = segment_header(st.active);
        Journal::append_bytes_locked(st, &header, true);
    }

    pub fn jump_lsn(&self, recorded: u64) {
        let mut st = self.mu.lock();
        let recorded = st.named_lsns.iter().copied().fold(recorded, u64::max);
        let jumps = (recorded.saturating_sub(st.next_lsn) >> 32) + 1;
        st.next_lsn = st.next_lsn.saturating_add(jumps.saturating_mul(LSN_JUMP));
    }

    fn tail_chunk_locked(st: &mut State, size: usize) -> usize {
        if let Some(c) = st.pending.last()
            && c.segment == st.active
            && c.offset.wrapping_add(c.data.len() as u32) == st.active_size
            && c.cap.saturating_sub(c.data.len()) >= size
        {
            return st.pending.len() - 1;
        }

        st.pending.push(Arc::new(Chunk {
            segment: st.active,
            offset: st.active_size,
            data: Vec::with_capacity(size),
            cap: new_chunk_cap(size),
            fresh: false,
        }));

        st.pending.len() - 1
    }

    fn append_bytes_locked(st: &mut State, data: &[u8], fresh: bool) {
        let (active, active_size) = (st.active, st.active_size);
        match st.pending.last_mut() {
            Some(last)
                if !fresh
                    && last.segment == active
                    && last.offset.wrapping_add(last.data.len() as u32) == active_size =>
            {
                let c = Arc::make_mut(last);
                c.data.extend_from_slice(data);
                c.cap = c.cap.max(c.data.len());
            }
            _ => {
                let mut buf = Vec::with_capacity(data.len());
                buf.extend_from_slice(data);
                st.pending.push(Arc::new(Chunk {
                    segment: active,
                    offset: active_size,
                    fresh,
                    data: buf,
                    cap: new_chunk_cap(data.len()),
                }));
            }
        }

        st.active_size = st.active_size.wrapping_add(data.len() as u32);
        st.appended += data.len() as u64;
        st.pending_len += data.len();
    }

    fn signal(&self) {
        self.kick.kick();
    }

    fn wait_written(&self, at: u64) -> Result<(), BoxError> {
        let mut st = self.mu.lock();

        let start = st.attempts;
        loop {
            if let Some(verdict) = verdict(&st, at, start) {
                return verdict;
            }
            st = self.done.wait(st);
        }
    }

    fn announce(&self, st: &mut State) -> Notices {
        self.done.notify_all();
        let mut notices = Notices::default();
        if st.write_err.is_none() && !st.closed {
            while let Some(entry) = st.watches.first_entry() {
                if entry.key().0 > st.written {
                    break;
                }
                let ((_, id), watch) = entry.remove_entry();
                notices.add(watch.to, id, Ok(()));
            }
            return notices;
        }

        for ((at, id), watch) in std::mem::take(&mut st.watches) {
            match verdict(st, at, watch.start) {
                Some(verdict) => notices.add(watch.to, id, verdict),
                None => {
                    st.watches.insert((at, id), watch);
                }
            }
        }

        notices
    }

    pub fn mode(&self) -> Mode {
        self.opts.mode
    }

    pub fn write_pending(&self) -> Result<(), BoxError> {
        self.draining.store(true, Ordering::SeqCst);
        let (target, start) = {
            let st = self.mu.lock();
            (st.appended, st.attempts)
        };

        self.signal();
        let mut st = self.mu.lock();
        while st.wrote < target && !(st.write_err.is_some() && st.attempts > start) && !st.closed {
            st = self.done.wait_until(st, Instant::now() + HELD_WAIT).0;
        }

        if st.wrote >= target {
            return Ok(());
        }

        if let Some(e) = &st.write_err {
            return Err(shared(e));
        }

        Err(Box::new(Error::Closed))
    }

    pub fn flush(&self) -> Result<(), BoxError> {
        let target = self.mu.lock().appended;

        self.signal();
        self.wait_written(target)?;
        let seen = self.wait_recovered()?;

        self.sync_dirty()?;

        let st = self.mu.lock();
        if st.failures != seen
            && let Some(e) = &st.write_err
        {
            return Err(shared(e));
        }

        Ok(())
    }

    fn wait_recovered(&self) -> Result<u64, BoxError> {
        let mut st = self.mu.lock();
        let start = st.attempts;
        while st.rewrite && !st.closed {
            if st.attempts > start
                && let Some(e) = &st.write_err
            {
                return Err(shared(e));
            }
            drop(st);
            self.signal();
            st = self.mu.lock();
            if !st.rewrite || st.closed {
                break;
            }
            st = self.done.wait_until(st, Instant::now() + HELD_WAIT).0;
        }

        match (&st.write_err, st.rewrite) {
            (Some(e), true) => Err(shared(e)),
            _ => Ok(st.failures),
        }
    }

    fn sync_dirty(&self) -> Result<(), BoxError> {
        let _sync = self.sync_mu.lock();

        let kept = {
            let mut st = self.mu.lock();
            self.syncing_len.store(st.held_len, Ordering::SeqCst);
            st.held_len = 0;
            std::mem::take(&mut st.held)
        };
        match self.flush_files() {
            Ok(()) => {
                self.syncing_len.store(0, Ordering::SeqCst);
                if self.room_wanted.load(Ordering::SeqCst) {
                    let _st = self.mu.lock();
                    self.room.notify_all();
                }
                Ok(())
            }
            Err(e) => {
                if let Some(hook) = &self.opts.on_write_error {
                    hook(&*e);
                }
                let err: Arc<dyn StdError + Send + Sync> = Arc::from(e);
                let mut st = self.mu.lock();
                self.syncing_len.store(0, Ordering::SeqCst);
                let mut again = kept;
                again.append(&mut st.held);
                st.held_len = 0;
                let len = bytes_of(&again);
                if len > 0 {
                    st.wrote = 0;
                }
                again.append(&mut st.pending);
                st.pending = again;
                st.pending_len += len;
                st.write_err = Some(err.clone());
                st.rewrite = true;
                st.failures = st.failures.wrapping_add(1);
                self.degraded.store(true, Ordering::SeqCst);
                let notices = self.announce(&mut st);
                self.room.notify_all();
                drop(st);
                notices.deliver();
                self.signal();

                Err(Box::new(SharedError(err)))
            }
        }
    }

    fn sync_new_names(&self) -> Result<(), FsError> {
        let _names = self.names_mu.lock();
        let unsynced = std::mem::take(&mut self.files.write().dir_unsynced);
        if unsynced && let Err(e) = self.fs.sync_dir(&self.dir) {
            self.files.write().dir_unsynced = true;
            return Err(e);
        }
        Ok(())
    }

    fn flush_files(&self) -> Result<(), BoxError> {
        let (mut ids, files) = {
            let mut f = self.files.write();
            let mut ids = Vec::with_capacity(f.dirty.len());
            let mut files = HashMap::with_capacity(f.dirty.len());
            for &id in &f.dirty {
                if let Some(file) = f.files.get(&id) {
                    ids.push(id);
                    files.insert(id, file.clone());
                }
            }
            f.dirty = HashSet::new();
            (ids, files)
        };

        sort::slice(&mut ids, |a, b| a < b);

        let mut errs: Vec<Option<BoxError>> = Vec::new();
        if let Err(e) = self.sync_new_names() {
            errs.push(Some(Box::new(e)));
        }
        for id in ids {
            if let Err(e) = files[&id].sync() {
                errs.push(Some(Box::new(e)));
                self.files.write().dirty.insert(id);
            }
        }

        match goerrors::join(errs) {
            Some(joined) => Err(Box::new(joined)),
            None => Ok(()),
        }
    }

    #[doc(hidden)]
    pub fn flush_written(&self) -> Result<(), BoxError> {
        self.sync_dirty()
    }

    #[doc(hidden)]
    pub fn held_bytes(&self) -> (usize, usize) {
        let st = self.mu.lock();
        (st.held_len, bytes_of(&st.held))
    }

    pub fn failure(&self) -> Option<BoxError> {
        self.mu.lock().write_err.as_ref().map(shared)
    }

    fn syncer(&self) {
        loop {
            self.sync_kick.wait();
            if self.stop.is_stopped() {
                return;
            }
            let _ = self.sync_dirty();
        }
    }

    fn note_written(&self, n: u64) {
        if self.opts.mode == Mode::Sync {
            return;
        }

        let every = if self.opts.sync_bytes > 0 {
            self.opts.sync_bytes as u64
        } else {
            HELD_LIMIT
        };
        let unsynced = self.unsynced.load(Ordering::Relaxed) + n;
        if unsynced < every {
            self.unsynced.store(unsynced, Ordering::Relaxed);
            return;
        }

        self.unsynced.store(0, Ordering::Relaxed);
        self.sync_kick.kick();
    }

    fn writer(&self) {
        let mut ticker =
            if self.opts.mode == Mode::Background && !self.opts.flush_interval.is_zero() {
                Some(Ticker::new(self.opts.flush_interval))
            } else {
                None
            };

        let mut backoff = Duration::ZERO;
        loop {
            match ticker.as_mut() {
                Some(t) => {
                    t.wait_signal(&self.kick);
                }
                None => self.kick.wait(),
            }

            if self.stop.is_stopped() {
                self.write_last();
                return;
            }

            if self.write_once().is_err() {
                backoff = (backoff * 2).clamp(Duration::from_millis(50), Duration::from_secs(2));
                if self.stop.wait_timeout(backoff) {
                    self.write_last();
                    return;
                }
                self.signal();
                continue;
            }

            backoff = Duration::ZERO;
            self.close_retired_all(false);
        }
    }

    fn write_last(&self) {
        if let Err(err) = self.write_once() {
            crate::log::error(
                "cannot flush the log at shutdown",
                crate::kv!["component" => "storage", "err" => crate::log::display(&err)],
            );
        }
    }

    fn fail_attempt(&self, err: Option<BoxError>) -> BoxError {
        let mut st = self.mu.lock();
        st.attempts += 1;
        st.inflight.clear();
        let notices = self.announce(&mut st);
        let err = match err {
            Some(err) => err,
            None => match &st.write_err {
                Some(e) => shared(e),
                None => Box::new(Error::Closed),
            },
        };
        drop(st);
        notices.deliver();
        err
    }

    fn recover_empty(&self) -> Result<(), BoxError> {
        let seen = self.mu.lock().failures;
        if let Err(err) = self.sync_dirty() {
            return Err(self.fail_attempt(Some(err)));
        }

        let mut st = self.mu.lock();
        st.attempts += 1;
        let recovered = st.failures == seen && st.pending.is_empty();
        if recovered {
            st.rewrite = false;
            st.write_err = None;
            self.degraded.store(false, Ordering::SeqCst);
        }
        let notices = self.announce(&mut st);
        drop(st);
        notices.deliver();
        if !recovered {
            self.signal();
        }
        Ok(())
    }

    fn write_once(&self) -> Result<(), BoxError> {
        let (chunks, target, pending_len, again, seen) = {
            let mut st = self.mu.lock();
            while st.held_len + self.syncing_len.load(Ordering::SeqCst) > HELD_HARD_LIMIT
                && !st.closed
                && !self.stop.is_stopped()
                && !self.draining.load(Ordering::SeqCst)
            {
                self.room_wanted.store(true, Ordering::SeqCst);
                if st.held_len + self.syncing_len.load(Ordering::SeqCst) <= HELD_HARD_LIMIT {
                    break;
                }
                self.sync_kick.kick();
                st = self.room.wait_until(st, Instant::now() + HELD_WAIT).0;
            }
            if self.room_wanted.load(Ordering::SeqCst) {
                self.room_wanted.store(false, Ordering::SeqCst);
            }
            if st.pending.is_empty() {
                let again = st.rewrite;
                drop(st);
                if again {
                    return self.recover_empty();
                }
                return Ok(());
            }

            let chunks = std::mem::take(&mut st.pending);
            st.inflight = chunks.clone();
            let target = st.appended;
            let pending_len = st.pending_len;
            st.pending_len = 0;
            (chunks, target, pending_len, st.rewrite, st.failures)
        };

        if let Err(e) = self.write_chunks(&chunks) {
            if let Some(hook) = &self.opts.on_write_error {
                hook(&*e);
            }
            let mut st = self.mu.lock();
            st.attempts += 1;
            st.inflight.clear();
            let mut pending = chunks;
            pending.append(&mut st.pending);
            st.pending = pending;
            st.pending_len += pending_len;
            let err: Arc<dyn StdError + Send + Sync> = Arc::from(e);
            st.write_err = Some(err.clone());
            let notices = self.announce(&mut st);
            drop(st);
            notices.deliver();

            return Err(Box::new(SharedError(err)));
        }

        {
            let mut st = self.mu.lock();
            if st.failures != seen {
                let len = bytes_of(&chunks);
                let mut pending = chunks;
                pending.append(&mut st.pending);
                st.pending = pending;
                st.pending_len += len;
                drop(st);
                return Err(self.fail_attempt(None));
            }
            st.wrote = target;
            st.held_len += bytes_of(&chunks);
            st.held.extend(chunks.iter().cloned());
        }

        let synced = self.opts.mode == Mode::Sync || again;
        if synced && let Err(err) = self.sync_dirty() {
            return Err(self.fail_attempt(Some(err)));
        }

        if !synced {
            self.note_written(pending_len as u64);
        }

        let mut st = self.mu.lock();
        st.attempts += 1;
        st.inflight.clear();
        if synced && st.failures != seen {
            let notices = self.announce(&mut st);
            let err = match &st.write_err {
                Some(e) => shared(e),
                None => Box::new(Error::Closed),
            };
            drop(st);
            notices.deliver();
            return Err(err);
        }
        st.written = target;
        if synced && again && st.failures == seen {
            st.rewrite = false;
        }
        if !st.rewrite {
            st.write_err = None;
            self.degraded.store(false, Ordering::SeqCst);
        }
        if let Some(last) = chunks.last() {
            self.flushed.store(
                (u64::from(last.segment) << 32)
                    | u64::from(last.offset.wrapping_add(last.data.len() as u32)),
                Ordering::SeqCst,
            );
        }
        let notices = self.announce(&mut st);
        drop(st);
        notices.deliver();

        if synced {
            self.note_written(pending_len as u64);
        }

        Ok(())
    }

    fn write_chunks(&self, chunks: &[Arc<Chunk>]) -> Result<(), BoxError> {
        for c in chunks {
            let f = self.file_for(c.segment, c.fresh && c.offset == 0)?;

            let (n, err) = f.write_at(&c.data, u64::from(c.offset));
            if let Some(e) = err {
                return Err(Box::new(e));
            }

            if n != c.data.len() {
                return Err(Box::new(Error::ShortWrite {
                    segment: c.segment,
                    n,
                    len: c.data.len(),
                }));
            }

            self.files.write().dirty.insert(c.segment);
        }

        Ok(())
    }

    fn segment_path(&self, id: u32) -> PathBuf {
        filepath::join(&self.dir, segment_name(id))
    }

    fn file_for(&self, segment: u32, create: bool) -> Result<Arc<dyn File>, BoxError> {
        let new = create && !self.files.read().created.contains(&segment);
        if !new {
            let files = self.files.read();
            let mut found = files.files.get(&segment).cloned();
            if found.is_none() && !create {
                found = files
                    .retired
                    .iter()
                    .find(|r| r.id == segment)
                    .map(|r| r.file.clone());
            }
            if let Some(f) = found {
                return Ok(f);
            }
        }

        let mut flags = OpenFlags::RDWR;
        if create {
            flags = flags | OpenFlags::CREATE;
        }

        let path = self.segment_path(segment);
        let f = if new {
            self.sync_new_names()?;
            self.create_segment(&path, segment)?
        } else {
            self.fs.open_file(&path, flags, 0o600)?
        };

        {
            let mut files = self.files.write();
            if create {
                files.created.insert(segment);
                files.dir_unsynced = true;
            }
            if !new && let Some(existing) = files.files.get(&segment).cloned() {
                drop(files);
                let _ = f.close();
                return Ok(existing);
            }
            files.files.insert(segment, f.clone());
        }

        if create {
            durable::preallocate(&*f, &self.dir, self.opts.segment_size);

            let previous = self
                .files
                .read()
                .files
                .get(&segment.wrapping_sub(1))
                .cloned();
            if let Some(previous) = previous {
                durable::trim_preallocated(&*previous);
            }
        }

        Ok(f)
    }

    pub(crate) fn read_before(&self, loc: Location, len: usize) -> Option<Vec<u8>> {
        let from = u64::from(loc.offset).checked_sub(len as u64)?;
        let path = self.segment_path(loc.segment);
        let f = self.fs.open_file(&path, OpenFlags::RDONLY, 0o600).ok()?;
        let mut out = vec![0u8; len];
        let (read, _) = f.read_at(&mut out, from);
        let _ = f.close();

        (read == len).then_some(out)
    }

    fn create_segment(&self, path: &Path, id: u32) -> Result<Arc<dyn File>, BoxError> {
        let flags = OpenFlags::RDWR | OpenFlags::CREATE;
        match self.fs.open_file(path, flags | OpenFlags::EXCL, 0o600) {
            Ok(f) => return Ok(f),
            Err(e) if !e.is_exist() => return Err(Box::new(e)),
            Err(_) => {}
        }

        let f = self.fs.open_file(path, flags, 0o600)?;
        if let Err(e) = empty_unused_segment(&*f, id, path) {
            let _ = f.close();
            return Err(e);
        }

        Ok(f)
    }

    pub fn read_value(
        &self,
        loc: Location,
        want: &Expected,
    ) -> Result<Document<'static>, BoxError> {
        let (wide, head) = want.widen(loc)?;

        Ok(want.check(Cow::Owned(self.read_raw(wide)?), head, loc)?)
    }

    fn read_raw(&self, loc: Location) -> Result<Vec<u8>, BoxError> {
        let mut out = vec![0u8; loc.length as usize];
        if loc.length == 0 {
            return Ok(out);
        }

        let end = (u64::from(loc.segment) << 32) | u64::from(loc.offset.wrapping_add(loc.length));
        let degraded = self.degraded.load(Ordering::SeqCst);
        if end > self.flushed.load(Ordering::SeqCst) || degraded {
            let st = self.mu.lock();
            let found = copy_from_chunks(&mut out, loc, &st.pending)
                || copy_from_chunks(&mut out, loc, &st.inflight)
                || (degraded && copy_from_chunks(&mut out, loc, &st.held));
            drop(st);
            if found {
                return Ok(out);
            }
        }

        let f = self.file_for(loc.segment, false)?;

        let (n, err) = f.read_at(&mut out, u64::from(loc.offset));
        if n == out.len() {
            return Ok(out);
        }

        match err {
            Some(e) => Err(Box::new(e)),
            None => Err(Box::new(Error::ShortRead(loc.segment))),
        }
    }

    pub fn read_through<'w>(
        &self,
        loc: Location,
        w: &'w mut ReadWindow,
        want: &Expected,
    ) -> Result<Document<'w>, BoxError> {
        let (wide, head) = want.widen(loc)?;

        Ok(want.check(self.read_window(wide, w)?, head, loc)?)
    }

    fn read_window<'w>(
        &self,
        loc: Location,
        w: &'w mut ReadWindow,
    ) -> Result<Cow<'w, [u8]>, BoxError> {
        let end = (u64::from(loc.segment) << 32) | u64::from(loc.offset.wrapping_add(loc.length));
        if loc.length == 0
            || loc.length as usize > w.buf.len()
            || end > self.flushed.load(Ordering::SeqCst)
            || self.degraded.load(Ordering::SeqCst)
        {
            return self.read_raw(loc).map(Cow::Owned);
        }

        if w.size == 0
            || w.segment != loc.segment
            || loc.offset < w.start
            || loc.offset.wrapping_add(loc.length) > w.start.wrapping_add(w.size)
        {
            let f = self.file_for(loc.segment, false)?;

            let start = Instant::now();
            let (n, err) = f.read_at(&mut w.buf, u64::from(loc.offset));
            if let Some(pace) = w.pace.as_mut() {
                pace(start.elapsed());
            }
            if n < loc.length as usize {
                w.size = 0;
                return Err(match err {
                    Some(e) => Box::new(e),
                    None => Box::new(Error::ShortRead(loc.segment)),
                });
            }

            w.segment = loc.segment;
            w.start = loc.offset;
            w.size = n as u32;
        }

        let from = (loc.offset - w.start) as usize;
        Ok(Cow::Borrowed(&w.buf[from..from + loc.length as usize]))
    }

    pub fn bytes_from(&self, from: Position) -> Result<i64, BoxError> {
        let segments = self.replay_listing(from.segment)?.sized;

        let mut n: i64 = 0;
        for seg in segments {
            if seg.id < from.segment {
                continue;
            }

            n += seg.size;
            if seg.id == from.segment {
                n -= i64::from(from.offset);
            }
        }

        Ok(n.max(0))
    }

    pub fn segments(&self) -> Result<Vec<SegmentInfo>, FsError> {
        let listed = self.list_segments()?;
        for seg in listed.unsized_ {
            if seg.cause.is_not_exist() {
                continue;
            }

            let (suppressed, ok) = UNSIZED_WARNINGS.allow(seg.path.as_os_str().as_bytes());
            if ok {
                log::warn(
                    UNSIZED_LEFT_ASIDE,
                    &log::with_suppressed(
                        crate::kv![
                            "component" => "storage",
                            "segment" => seg.id,
                            "err" => log::display(&seg.cause),
                        ],
                        suppressed,
                    ),
                );
            }
        }

        Ok(listed.sized)
    }

    fn replay_listing(&self, from: u32) -> Result<Listed, BoxError> {
        let mut listed = self.list_segments()?;
        if let Some(i) = listed.unsized_.iter().position(|s| s.id >= from) {
            return Err(self.refused(listed.unsized_.swap_remove(i)));
        }

        Ok(listed)
    }

    fn list_segments(&self) -> Result<Listed, FsError> {
        let mut listed = Listed {
            sized: Vec::new(),
            unsized_: Vec::new(),
            taken: 0,
            aside: BTreeSet::new(),
        };
        let entries = match self.fs.read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.is_not_exist() => return Ok(listed),
            Err(e) => return Err(e),
        };

        let suffix = SEGMENT_SUFFIX.as_bytes();
        for e in entries {
            let name = e.name().as_bytes();
            let Some(at) = name.windows(suffix.len()).position(|w| w == suffix) else {
                continue;
            };

            let Ok(id) = strconv::parse_uint(&name[..at], 10, 32) else {
                continue;
            };

            let id = id as u32;
            let rest = &name[at + suffix.len()..];
            if !rest.is_empty() {
                if !rest.ends_with(b".tmp")
                    && rest
                        .windows(DAMAGED_SUFFIX.len())
                        .any(|w| w == DAMAGED_SUFFIX.as_bytes())
                {
                    listed.taken = listed.taken.max(id);
                    if rest
                        .strip_prefix(DAMAGED_SUFFIX.as_bytes())
                        .is_some_and(|copy| copy.is_empty() || copy.starts_with(b"."))
                    {
                        listed.aside.insert(id);
                    }
                }
                continue;
            }

            let path = filepath::join(&self.dir, e.name());
            match entry_size(&*self.fs, &path, &e) {
                Ok(size) => listed.sized.push(SegmentInfo {
                    id,
                    size: size as i64,
                }),
                Err(cause) => {
                    listed.taken = listed.taken.max(id);
                    listed.unsized_.push(UnreadableSize { id, path, cause });
                }
            }
        }

        sort::slice(&mut listed.sized, |a, b| a.id < b.id);
        sort::slice(&mut listed.unsized_, |a, b| a.id < b.id);

        Ok(listed)
    }

    pub fn active_segment(&self) -> u32 {
        self.mu.lock().active
    }

    pub fn replay<F>(&self, from: Position, mut apply: F) -> Result<ReplayStats, BoxError>
    where
        F: FnMut(&mut [Record]) -> Result<(), BoxError>,
    {
        self.replay_batches(from, false, None, |step| match step {
            Replayed::Recovering { .. }
            | Replayed::SettingAside { .. }
            | Replayed::Unrecognised { .. } => Ok(()),
            Replayed::Batch { recs, .. } => apply(recs),
        })
    }

    pub fn replay_batches<F>(
        &self,
        from: Position,
        read_only: bool,
        cited: Option<&BTreeSet<u32>>,
        apply: F,
    ) -> Result<ReplayStats, BoxError>
    where
        F: FnMut(Replayed<'_>) -> Result<(), BoxError>,
    {
        let mut stats = ReplayStats::default();
        let listed = self.replay_listing(from.segment)?;
        let taken = listed.taken;
        let mut segments = listed.sized;
        let present = segments.iter().any(|s| s.id == from.segment);
        if !present {
            self.check_not_left_out(from.segment)?;
        }
        if let Some(last) = segments.last().filter(|s| s.id >= from.segment)
            && let Some(next) = last.id.checked_add(1)
        {
            self.check_not_left_out(next)?;
        }
        for seg in listed.unsized_ {
            log::error(
                UNSIZED_AT_START,
                crate::kv![
                    "component" => "storage",
                    "segment" => seg.id,
                    "err" => log::display(&seg.cause),
                ],
            );
        }

        let lsn = self.next_lsn().wrapping_sub(1);
        let origin = Start {
            from,
            lsn,
            cited: self.mu.lock().cited_lsn,
        };
        stats.reached = origin.lsn;
        stats.listed = segments.clone();
        stats.aside = listed.aside;
        stats.taken = taken;
        let accept = self.mu.lock().accept.clone();
        let accepting = accept.is_some();
        let lost = cited.and_then(|_| lost_at_checkpoint(&segments, from, &stats.aside, taken > 0));
        let mut pass = Pass {
            apply,
            failure: None,
            losses: Vec::new(),
            lost: false,
            accepting,
            gap: false,
            keeps: cited.is_some(),
            absent: lost.into_iter().collect(),
            hole: None,
            later_holes: Vec::new(),
            ranges: Vec::new(),
        };
        if let Some(Loss::Missing { segment, .. }) = lost {
            pass.ranges.push((segment, segment));
        }
        let highest = stats.listed.last().map_or(0, |s| s.id);
        for &id in cited.iter().flat_map(|c| c.range(from.segment..)) {
            let listed = stats.listed.binary_search_by_key(&id, |s| s.id).is_ok();
            if !listed && !stats.aside.contains(&id) {
                note_missing(&mut pass.absent, id);
                let first = if id > highest {
                    from.segment.max(highest + 1)
                } else {
                    id
                };
                pass.ranges.push((first, id));
            }
        }
        pass.lost = !pass.absent.is_empty();
        let found = cited.map(|_| holes(from.segment, &stats.listed, &stats.aside));
        let mut holes = found.into_iter().flatten().peekable();
        let mut blank = Vec::new();
        let mut fresh = None;
        if let Some(cited) = cited {
            let taken = cited.last().map_or(taken, |&id| id.max(taken));
            let dropped =
                self.drop_blank_end(&mut segments, from, taken, &mut stats, &mut blank)?;
            let present = accepting.then_some(&stats.listed[..]);
            fresh = Some(self.fresh_number(dropped, present, &segments, from, taken)?);
        }

        let mut end = Position::default();
        let mut replayed = 0u64;
        let mut torn = None;
        let mut behind: &[SegmentInfo] = &[];
        for (idx, seg) in segments.iter().enumerate() {
            if seg.id < from.segment || lost == Some(Loss::Short { segment: seg.id }) {
                continue;
            }

            let before = if seg.id == from.segment {
                from.offset
            } else {
                0
            };

            while let Some(found) = holes.next_if(|hole| hole.1 <= seg.id) {
                if pass.hole.is_none_or(jumped) {
                    pass.hole = Some(found);
                } else if !jumped(found) {
                    pass.later_holes.push(found);
                }
            }

            let later = &segments[idx + 1..];
            let (stop, truncated, cut) = match self
                .replay_segment(seg.id, &origin, read_only, later, &mut pass, &mut stats)
            {
                Ok(found) => found,
                Err(err) => return Err(pass.failure.take().unwrap_or(err)),
            };
            if !pass.losses.is_empty() {
                if accepting {
                    continue;
                }
                break;
            }
            if stats.unloaded.last() == Some(&seg.id) {
                let beyond = match self.goes_on(later, origin.lsn.max(stats.last_lsn)) {
                    Ok(found) => found,
                    Err(err) => return Err(pass.failure.take().unwrap_or(err)),
                };
                let idle: Vec<SegmentInfo> = stats
                    .listed
                    .iter()
                    .copied()
                    .filter(|s| s.id > seg.id)
                    .filter(|s| beyond != Beyond::Follows || !self.used(s.id, true))
                    .collect();
                if let Err(err) = pass.check_behind(seg.id, &idle, stats.last_lsn) {
                    return Err(pass.failure.take().unwrap_or(err));
                }
                if beyond == Beyond::Apart {
                    behind = later;
                    break;
                }
                if !accepting && !pass.losses.is_empty() {
                    break;
                }
                continue;
            }

            stats.truncated += truncated;
            end = Position {
                segment: seg.id,
                offset: stop,
            };
            replayed = replayed.saturating_add(u64::from(stop.saturating_sub(before)));

            if let Some(cut) = cut {
                torn = Some((cut, later));
                break;
            }
        }

        if accepting || pass.losses.is_empty() {
            for id in blank {
                if let Err(err) = self.check_uncited(id, stats.last_lsn, &mut pass) {
                    return Err(pass.failure.take().unwrap_or(err));
                }
            }
        }

        let other_damage = match (cited, fresh) {
            (Some(cited), Some(fresh)) => {
                torn.as_ref().is_some_and(|(cut, later)| {
                    cut.header.is_some()
                        || cut.tail.is_some()
                        || later
                            .iter()
                            .any(|s| cited.contains(&s.id) || self.used(s.id, false))
                }) || !stats.headers.is_empty()
                    || !behind.is_empty()
                    || (!present && fresh != 1 && !stats.aside.contains(&from.segment))
                    || segments
                        .iter()
                        .any(|s| s.id == from.segment && s.size < i64::from(from.offset))
                    || cited.range(from.segment..).any(|&id| {
                        segments.iter().find(|s| s.id == id).is_none_or(|s| {
                            let size = match &torn {
                                Some((cut, _)) if cut.id == id => cut.at as i64,
                                _ => s.size,
                            };
                            size <= SEGMENT_HEADER_SIZE as i64
                        })
                    })
            }
            _ => false,
        };
        let damaged = other_damage
            || !stats.unloaded.is_empty()
            || (fresh.is_some() && !present && stats.aside.contains(&from.segment));

        pass.ranges.extend(pass.later_holes.drain(..).map(numbers));
        for hole in pass.hole.take().into_iter().chain(holes) {
            if !jumped(hole) {
                note_missing(&mut pass.absent, hole.0);
                pass.ranges.push(numbers(hole));
            }
        }
        let mut unread = Vec::new();
        for &loss in accept.iter().flat_map(|(_, unread)| unread) {
            if let Loss::Missing { segment, .. } = loss {
                note_missing(&mut pass.absent, segment);
                unread.push((segment, segment));
            } else if !pass.absent.contains(&loss) {
                pass.absent.push(loss);
            }
        }
        pass.absent.append(&mut pass.losses);
        pass.losses = pass.absent;
        if pass.losses.is_empty() && cited.is_some() {
            let file = segments.last().map_or(0, |s| s.id);
            pass.losses
                .extend(self.unreached(&origin, &mut stats, file));
        }
        if !pass.losses.is_empty() {
            for loss in &pass.losses {
                if let Loss::Missing { segment, .. } = *loss {
                    self.check_not_left_out(segment)?;
                }
            }
            let mut missing = missing_ranges(pass.ranges, &stats.aside);
            missing.append(&mut unread);
            let missing = missing_ranges(missing, &BTreeSet::new());
            let unrecognised = pass
                .losses
                .iter()
                .any(|loss| matches!(loss, Loss::Header { .. }));
            if !accepting || unrecognised {
                return Err(Box::new(LogIncomplete {
                    losses: pass.losses,
                    missing,
                    dir: self.dir.clone(),
                    changed_at_start: self.opts.changed_at_start,
                    copies: !stats.aside.is_empty(),
                }));
            }
            let damaged_at = torn
                .as_ref()
                .filter(|(cut, later)| {
                    cut.tail.is_some() || cut.header.is_some() || !later.is_empty()
                })
                .map(|(cut, _)| (cut.id, cut.at));
            let skipped = torn.as_ref().map_or(behind, |(_, later)| *later);
            stats.found = Some(Found {
                losses: pass.losses,
                missing,
                from,
                written: self.mu.lock().checkpointed_at.clone(),
                base: origin.lsn,
                recorded: origin.cited,
                reached: stats.reached,
                last_lsn: stats.last_lsn,
                damaged_at,
                not_read: skipped
                    .iter()
                    .map(|s| s.id)
                    .chain(stats.unloaded.iter().copied())
                    .collect(),
                listed: stats.listed.clone(),
            });
        }
        if let Some((Accept::Confirm(expected), _)) = &accept
            && stats.found.as_ref() != Some(&**expected)
        {
            return Err(Box::new(LossChanged));
        }
        let accepted = stats.found.is_some();
        if accepted {
            torn = None;
            behind = &[];
            stats.headers.clear();
            stats.unloaded.clear();
            stats.truncated = 0;
        }
        if let Some(failure) = pass.failure {
            return Err(failure);
        }
        if !read_only {
            self.fs.mkdir_all(&self.dir, 0o700)?;
        }

        if damaged || accepted || torn.is_some() {
            stats.empty_last = None;
        }

        let after = torn.as_ref().map_or(behind, |(_, later)| *later);
        if torn.is_some() || !after.is_empty() {
            note_damage(read_only, after, &mut pass.apply, &mut stats)?;
        }

        let mut repaired = fresh.filter(|_| (damaged || accepted) && !read_only);
        if !read_only {
            if let Some((cut, _)) = &torn
                && let Some(tail) = &cut.tail
                && let Err(e) = self.keep_damaged_tail(cut.id, tail)
            {
                return Err(e);
            }
            if let Some(id) = repaired {
                let path = self.segment_path(id);
                let unused = !behind.is_empty()
                    && self
                        .fs
                        .open_file(&path, OpenFlags::RDONLY, 0o600)
                        .is_err_and(|e| e.is_not_exist());
                if let Err(e) = self.create_fresh(id) {
                    if unused {
                        let _ = self.fs.remove(&path);
                    }
                    let full = find_errno(e.as_ref(), libc::ENOSPC);
                    if full && !behind.is_empty() {
                        return Err(Box::new(Error::SetAsideOnFullDisk));
                    }
                    if other_damage || accepted || !full {
                        return Err(e);
                    }
                    repaired = None;
                }
            }
            self.rewrite_headers(&stats.headers)?;
            if !behind.is_empty()
                && let Err(e) = behind
                    .iter()
                    .try_for_each(|seg| {
                        let to = self.free_name(seg.id)?;
                        self.fs.rename(&self.segment_path(seg.id), &to)
                    })
                    .and_then(|()| self.fs.sync_dir(&self.dir))
            {
                if find_errno(&e, libc::ENOSPC) {
                    return Err(Box::new(Error::SetAsideOnFullDisk));
                }
                return Err(Box::new(e));
            }
            if let Some((cut, later)) = &torn {
                for seg in *later {
                    self.set_aside(seg.id)?;
                }
                self.fs.sync_dir(&self.dir)?;
                cut.file.truncate(cut.at)?;
                if let Some(header) = &cut.header
                    && let (_, Some(e)) = cut.file.write_at(header, 0)
                {
                    return Err(Box::new(e));
                }
                cut.file.sync()?;
            }
        }

        if !read_only && end.segment != 0 {
            for seg in &segments {
                if (from.segment..=end.segment).contains(&seg.id)
                    && !stats.unloaded.contains(&seg.id)
                {
                    self.file_for(seg.id, false)?.sync()?;
                }
            }
            self.fs.sync_dir(&self.dir)?;
        }

        if !read_only {
            for &id in &stats.unloaded {
                if repaired.is_some() {
                    match self.keep_unloaded(id) {
                        Ok(()) => continue,
                        Err(e) if !find_errno(e.as_ref(), libc::ENOSPC) => return Err(e),
                        Err(_) => {}
                    }
                }
                self.report_in_place(id);
                self.mu.lock().unloaded.push(id);
            }
        }

        if let Some(id) = repaired {
            end = Position {
                segment: id,
                offset: SEGMENT_HEADER_SIZE as u32,
            };
            stats.repaired = true;
        } else if end.segment == 0 && fresh.is_some() && from.offset != 0 {
            end = Position {
                segment: from.segment,
                offset: from.offset.max(SEGMENT_HEADER_SIZE as u32),
            };
        }

        let mut st = self.mu.lock();
        if end.segment != 0 {
            st.active = end.segment;
            st.active_size = end.offset;
            st.written = 0;
            st.appended = 0;
            self.flushed.store(
                (u64::from(end.segment) << 32) | u64::from(end.offset),
                Ordering::SeqCst,
            );
        }
        st.replayed = replayed;
        if repaired.is_none() && !read_only {
            st.fresh = fresh;
        }
        if stats.last_lsn.wrapping_add(1) > st.next_lsn {
            st.next_lsn = stats.last_lsn.wrapping_add(1);
        }
        drop(st);

        Ok(stats)
    }

    fn content_of(&self, id: u32) -> Result<Content, BoxError> {
        let f = self
            .fs
            .open_file(&self.segment_path(id), OpenFlags::RDONLY, 0o600)?;
        let content = content_in(&*f, id);
        let _ = f.close();

        content
    }

    fn drop_blank_end(
        &self,
        segments: &mut Vec<SegmentInfo>,
        from: Position,
        taken: u32,
        stats: &mut ReplayStats,
        blank: &mut Vec<u32>,
    ) -> Result<Option<u32>, BoxError> {
        let mut dropped = None;
        while let Some(&last) = segments.last() {
            let held = last.id == from.segment && from.offset as usize > SEGMENT_HEADER_SIZE;
            if held || last.id < from.segment || last.id <= taken {
                break;
            }
            let content = self.content_of(last.id)?;
            if matches!(content, Content::Data) {
                break;
            }
            if !matches!(content, Content::Header) {
                blank.push(last.id);
            }
            segments.pop();
            if let Some((_, above, size)) = dropped.replace((last.id, content, last.size))
                && !matches!(above, Content::Header)
            {
                stats.truncated += size;
            }
        }

        match dropped {
            Some((id, Content::Blank, _)) => stats.empty_last = Some(id),
            Some((_, Content::Partial, size)) => stats.truncated += size,
            _ => {}
        }

        Ok(dropped.map(|(id, _, _)| id))
    }

    fn fresh_number(
        &self,
        dropped: Option<u32>,
        present: Option<&[SegmentInfo]>,
        kept: &[SegmentInfo],
        from: Position,
        taken: u32,
    ) -> Result<u32, Error> {
        match (present, dropped) {
            (Some(present), _) => self.number_after(present, from, taken),
            (None, Some(id)) => Ok(id),
            (None, None) => self.number_after(kept, from, taken),
        }
    }

    fn number_after(
        &self,
        segments: &[SegmentInfo],
        from: Position,
        taken: u32,
    ) -> Result<u32, Error> {
        let unused = from.segment == 1 && from.offset as usize <= SEGMENT_HEADER_SIZE;
        let recorded = if unused { 0 } else { from.segment };
        let highest = segments.last().map_or(0, |s| s.id).max(taken).max(recorded);

        highest
            .checked_add(1)
            .ok_or_else(|| Error::SegmentHoldsData {
                segment: highest,
                path: self.segment_path(highest),
            })
    }

    fn create_fresh(&self, id: u32) -> Result<(), BoxError> {
        self.write_fresh(id).map_err(|cause| {
            Box::new(FreshNotCreated {
                segment: id,
                path: self.segment_path(id),
                dir: self.dir.clone(),
                cause,
            }) as BoxError
        })
    }

    fn write_fresh(&self, id: u32) -> Result<(), BoxError> {
        let header = segment_header(id).to_vec();
        self.write_chunks(&[Arc::new(Chunk {
            segment: id,
            offset: 0,
            cap: header.len(),
            data: header,
            fresh: true,
        })])?;
        self.file_for(id, false)?.sync()?;
        self.sync_new_names()?;

        Ok(())
    }

    fn refused(&self, cause: impl StdError + Send + Sync + 'static) -> BoxError {
        Box::new(Refused {
            cause: Box::new(cause),
            changed_at_start: self.opts.changed_at_start,
        })
    }

    fn check_not_left_out(&self, id: u32) -> Result<(), BoxError> {
        match self
            .fs
            .open_file(&self.segment_path(id), OpenFlags::RDONLY, 0o600)
        {
            Ok(f) => {
                let _ = f.close();
                Err(self.refused(Error::UnlistedSegment(id)))
            }
            Err(e) if e.is_not_exist() => Ok(()),
            Err(e) => Err(self.refused(e)),
        }
    }

    fn keep_damaged_tail(&self, id: u32, tail: &[u8]) -> Result<(), Box<TailNotKept>> {
        let path = filepath::join(
            &self.dir,
            format!("{}.tail{DAMAGED_SUFFIX}", segment_name(id)),
        );

        durable::write_file_atomic(&*self.fs, &path, |w| w.write(tail)).map_err(|cause| {
            Box::new(TailNotKept {
                segment: id,
                path,
                dir: self.dir.clone(),
                needed: tail.len(),
                cause,
            })
        })
    }

    fn set_aside(&self, id: u32) -> Result<(), FsError> {
        let path = self.segment_path(id);
        let mut to = path.clone().into_os_string();
        to.push(DAMAGED_SUFFIX);

        self.fs.rename(&path, Path::new(&to))
    }

    fn keep_unloaded(&self, id: u32) -> Result<(), BoxError> {
        let path = self.segment_path(id);
        let f = match self.fs.open_file(&path, OpenFlags::RDWR, 0o600) {
            Ok(f) => f,
            Err(e) if e.is_not_exist() => return Ok(self.fs.sync_dir(&self.dir)?),
            Err(e) => return Err(Box::new(e)),
        };
        let synced = f.sync();
        let _ = f.close();
        synced?;

        let to = self.free_name(id)?;
        self.fs.rename(&path, &to)?;
        self.report_unloaded(id, &to, true);
        self.fs.sync_dir(&self.dir)?;

        Ok(())
    }

    fn free_name(&self, id: u32) -> Result<PathBuf, FsError> {
        let entries = self.fs.read_dir(&self.dir)?;
        let first = format!("{}{DAMAGED_SUFFIX}", segment_name(id));
        let mut name = first.clone();
        let mut copy = 1u32;
        while entries
            .iter()
            .any(|e| e.name().as_bytes() == name.as_bytes())
        {
            copy = copy.saturating_add(1);
            name = format!("{first}.{copy}");
        }
        Ok(filepath::join(&self.dir, name))
    }

    fn report_in_place(&self, id: u32) {
        let path = self.segment_path(id);
        match self.fs.open_file(&path, OpenFlags::RDONLY, 0o600) {
            Ok(f) => {
                let _ = f.close();
            }
            Err(e) if e.is_not_exist() => return,
            Err(_) => {}
        }
        self.report_unloaded(id, &path, false);
    }

    fn report_unloaded(&self, id: u32, path: &Path, renamed: bool) {
        let at = self.mu.lock().checkpointed_at.clone();
        header::report_unloaded(id, path, at.as_deref(), renamed);
    }

    fn used(&self, id: u32, loaded: bool) -> bool {
        let path = self.segment_path(id);
        let f = self.fs.open_file(&path, OpenFlags::RDONLY, 0o600);
        let data = f.ok().and_then(|f| read_segment(&*f, id).ok());
        data.is_none_or(|data| {
            !(loaded && lost_start(&data)) && data.iter().skip(SEGMENT_HEADER_SIZE).any(|&b| b != 0)
        })
    }

    fn goes_on(&self, later: &[SegmentInfo], base: u64) -> Result<Beyond, BoxError> {
        let mut beyond = Beyond::Follows;
        let mut budget = SEARCHED_BYTES;
        for seg in later {
            let path = self.segment_path(seg.id);
            let f = match self.fs.open_file(&path, OpenFlags::RDONLY, 0o600) {
                Ok(f) => f,
                Err(e) if e.is_not_exist() => continue,
                Err(e) => return Err(Box::new(e)),
            };

            let data = read_segment(&*f, seg.id);
            let _ = f.close();
            let data = data?;
            let used = data
                .get(SEGMENT_HEADER_SIZE..)
                .is_some_and(|rest| rest.iter().any(|&b| b != 0));
            if !used {
                continue;
            }
            if beyond == Beyond::Follows {
                if lost_start(&data) {
                    continue;
                }
                if header::opens(&data, seg.id, base)? {
                    return Ok(Beyond::Follows);
                }
                if check_segment_header(&data, seg.id).is_err() {
                    return Ok(Beyond::Apart);
                }
                beyond = Beyond::CutShort;
            }
            if valid_batch_after(&data, SEGMENT_HEADER_SIZE, &mut budget) {
                return Ok(Beyond::Apart);
            }
        }

        Ok(beyond)
    }

    pub(crate) fn keep_unloaded_before(&self, segment: u32) -> Result<(), BoxError> {
        let due: Vec<u32> = self
            .mu
            .lock()
            .unloaded
            .iter()
            .copied()
            .filter(|&id| id < segment)
            .collect();
        for id in due {
            self.keep_unloaded(id)?;
            self.mu.lock().unloaded.retain(|&other| other != id);
        }

        Ok(())
    }

    fn check_uncited<F>(&self, id: u32, last_lsn: u64, pass: &mut Pass<F>) -> Result<(), BoxError>
    where
        F: FnMut(Replayed<'_>) -> Result<(), BoxError>,
    {
        if pass.cites(id, last_lsn)? {
            pass.losses.push(Loss::Header {
                segment: id,
                carried: None,
            });
        }

        Ok(())
    }

    fn rewrite_headers(&self, headers: &[HeaderRepair]) -> Result<(), BoxError> {
        for repair in headers {
            let f = self.file_for(repair.segment, false)?;
            if let (_, Some(e)) = f.write_at(&segment_header(repair.segment), 0) {
                return Err(Box::new(e));
            }
            f.sync()?;
            header::report(repair, &self.segment_path(repair.segment));
        }

        Ok(())
    }

    fn check_later_segments(&self, later: &[SegmentInfo]) -> Result<(), BoxError> {
        for seg in later {
            let path = self.segment_path(seg.id);
            let f = match self.fs.open_file(&path, OpenFlags::RDONLY, 0o600) {
                Ok(f) => f,
                Err(e) if e.is_not_exist() => continue,
                Err(e) => return Err(Box::new(e)),
            };

            let data = read_segment(&*f, seg.id);
            let _ = f.close();

            check_batches(&data?, seg.id)?;
        }

        Ok(())
    }

    fn replay_segment<F>(
        &self,
        id: u32,
        origin: &Start,
        read_only: bool,
        later: &[SegmentInfo],
        pass: &mut Pass<F>,
        stats: &mut ReplayStats,
    ) -> Result<(u32, i64, Option<Cut>), BoxError>
    where
        F: FnMut(Replayed<'_>) -> Result<(), BoxError>,
    {
        let path = self.segment_path(id);
        let flags = if read_only {
            OpenFlags::RDONLY
        } else {
            OpenFlags::RDWR
        };
        let f = self.fs.open_file(&path, flags, 0o600)?;

        let data = match read_segment(&*f, id) {
            Ok(data) => data,
            Err(e) => {
                let _ = f.close();
                return Err(e);
            }
        };

        if let Err(flaw) = check_segment_header(&data, id) {
            let proof = check_batches(&data, id).and_then(|_| match flaw {
                Error::SegmentMismatch { .. } => Ok(None),
                _ => header::prove(&data, id, origin, stats.last_lsn),
            });
            match proof {
                Err(e) => {
                    let _ = f.close();
                    return Err(Box::new(e));
                }
                Ok(Some(repair)) => stats.headers.push(repair),
                Ok(None) => {
                    let carried = match flaw {
                        Error::SegmentMismatch { header, .. } => Some(header),
                        _ => None,
                    };
                    let used = data
                        .get(SEGMENT_HEADER_SIZE..)
                        .is_some_and(|rest| rest.iter().any(|&b| b != 0));
                    let unloaded = pass.keeps && used && lost_start(&data);
                    let refused = pass.losses.len();
                    let checked = self.check_later_segments(later).and_then(|()| {
                        if carried.is_some() || (used && !unloaded) || origin.cites(id) {
                            pass.losses.push(Loss::Header {
                                segment: id,
                                carried,
                            });
                            return Ok(());
                        }
                        self.check_uncited(id, stats.last_lsn, pass)
                    });
                    if let Err(e) = checked {
                        let _ = f.close();
                        return Err(e);
                    }
                    if pass.losses.len() > refused {
                        let _ = f.close();
                        return Ok((0, 0, None));
                    }
                    if unloaded {
                        let _ = f.close();
                        stats.unloaded.push(id);
                        return Ok((0, 0, None));
                    }

                    let cut = Cut {
                        id,
                        file: f.clone(),
                        at: 0,
                        header: Some(segment_header(id).to_vec()),
                        tail: None,
                    };

                    self.adopt_file(id, f);

                    return Ok((SEGMENT_HEADER_SIZE as u32, data.len() as i64, Some(cut)));
                }
            }
        }

        let mut pos = origin.offset_in(id);
        while pos < data.len() {
            let batch = match read_batch(&data[pos..], id, pos as u32) {
                Ok(batch) => batch,
                Err(e) => {
                    let _ = f.close();
                    return Err(Box::new(e));
                }
            };
            let (mut recs, at, n) = match batch {
                Batch::Read(recs, n) => (recs, BatchAt::of(&data, id, pos, n), n),
                Batch::Recoverable(found) => {
                    let at = BatchAt::of(&data, id, pos, found.size);
                    pass.step(Replayed::Recovering {
                        at: &at,
                        lsns: found.lsns,
                    });
                    match recover_batch(&data[pos..], id, pos as u32, &found) {
                        Ok(recs) => (recs, at, found.size),
                        Err(e) => {
                            let _ = f.close();
                            return Err(Box::new(e));
                        }
                    }
                }
                Batch::Damaged(_) => {
                    if let Err(e) = self.check_later_segments(later) {
                        let _ = f.close();
                        return Err(e);
                    }

                    let mut budget = SEARCHED_BYTES;
                    let keep = valid_batch_after(&data, pos + 1, &mut budget);
                    if keep {
                        stats.damaged.push(id);
                    }

                    let truncated = (data.len() - pos) as i64;
                    let cut = Cut {
                        id,
                        file: f.clone(),
                        at: pos as u64,
                        header: None,
                        tail: keep.then(|| data[pos..].to_vec()),
                    };

                    self.adopt_file(id, f);

                    return Ok((pos as u32, truncated, Some(cut)));
                }
            };

            let last = origin.lsn.max(stats.last_lsn);
            for r in &recs {
                if r.lsn > stats.last_lsn {
                    stats.last_lsn = r.lsn;
                }
            }

            pass.reach(&recs, last, &mut stats.reached);
            pass.step(Replayed::Batch {
                recs: &mut recs,
                at: &at,
            });

            stats.batches += 1;
            stats.records += recs.len();
            pos += n;
        }

        self.adopt_file(id, f);

        Ok((data.len() as u32, 0, None))
    }

    fn adopt_file(&self, id: u32, f: Arc<dyn File>) {
        let mut files = self.files.write();
        if let Some(existing) = files.files.remove(&id) {
            let _ = existing.close();
        }
        files.files.insert(id, f);
    }

    pub fn scan_segment<F>(&self, id: u32, mut func: F) -> Result<Scan, BoxError>
    where
        F: FnMut(&mut [Record]) -> Result<(), BoxError>,
    {
        let f = self.file_for(id, false)?;

        let data = read_segment(&*f, id)?;

        check_segment_header(&data, id)?;
        let checked = check_batches(&data, id)?;
        if checked.recoverable {
            return Ok(Scan::Left {
                damaged_at: checked.damaged_at,
            });
        }

        let mut pos = SEGMENT_HEADER_SIZE;
        while pos < data.len() {
            let (mut recs, n) = decode_batch(&data[pos..], id, pos as u32).map_err(|e| {
                goerrors::wrap(&format!("segment {id} offset {pos}: "), Box::new(e))
            })?;

            func(&mut recs)?;

            pos += n;
        }

        Ok(Scan::Done)
    }

    pub fn retire(&self, id: u32) -> Result<(), BoxError> {
        let active = self.mu.lock().active;
        if id >= active {
            return Err(Box::new(Error::StillActive(id)));
        }

        let path = self.segment_path(id);

        {
            let mut files = self.files.write();
            let mut f = files.files.get(&id).cloned();
            if f.is_none()
                && let Ok(opened) = self.fs.open_file(&path, OpenFlags::RDONLY, 0o600)
            {
                f = Some(opened);
            }
            files.files.remove(&id);
            files.dirty.remove(&id);
            if let Some(file) = f {
                files.retired.push(RetiredFile {
                    id,
                    file,
                    since: Instant::now(),
                });
            }
        }

        self.fs.remove(&path).map_err(|e| Box::new(e) as BoxError)
    }

    pub fn hold(&self) {
        self.holds.fetch_add(1, Ordering::SeqCst);
    }

    pub fn release(&self) {
        if self.holds.fetch_sub(1, Ordering::SeqCst) - 1 == 0 {
            self.close_retired_all(false);
        }
    }

    pub fn close_retired(&self) {
        self.close_retired_all(false);
    }

    fn close_retired_all(&self, all: bool) {
        if !all && self.holds.load(Ordering::SeqCst) > 0 {
            return;
        }

        let grace = self.opts.retire_grace;
        let mut files = self.files.write();
        files.retired.retain(|r| {
            if all || r.since.elapsed() > grace {
                let _ = r.file.close();
                return false;
            }

            true
        });
    }

    pub fn pending_bytes(&self) -> usize {
        self.mu.lock().pending_len
    }

    pub fn close(&self) -> Result<(), BoxError> {
        if self.mu.lock().closed {
            return Ok(());
        }

        self.stop_writer();

        let (mut err, active, notices) = {
            let mut st = self.mu.lock();
            st.closed = true;
            let mut err = st.write_err.as_ref().map(shared);
            if !st.pending.is_empty() && err.is_none() {
                err = Some(Box::new(Error::UnwrittenAtClose) as BoxError);
            }
            let notices = self.announce(&mut st);
            self.room.notify_all();
            (err, st.active, notices)
        };
        notices.deliver();

        if let Err(sync_err) = self.sync_dirty()
            && err.is_none()
        {
            err = Some(sync_err);
        }

        {
            let mut files = self.files.write();
            if let Some(last) = files.files.get(&active) {
                durable::trim_preallocated(&**last);
            }
            for (_, f) in files.files.drain() {
                let _ = f.close();
            }
        }
        self.close_retired_all(true);

        match err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn stop_writer(&self) {
        if self.started.load(Ordering::SeqCst) {
            self.stop.stop();
            self.kick.kick();
            self.sync_kick.kick();
            let threads = std::mem::take(&mut *self.threads.lock());
            for t in threads {
                let _ = t.join();
            }
        }
    }

    pub fn abandon(&self) {
        let notices = {
            let mut st = self.mu.lock();
            if st.closed {
                return;
            }

            st.closed = true;
            st.pending.clear();
            st.pending_len = 0;
            let notices = self.announce(&mut st);
            self.room.notify_all();
            notices
        };
        notices.deliver();

        self.stop_writer();

        {
            let mut files = self.files.write();
            for (_, f) in files.files.drain() {
                let _ = f.close();
            }
        }
        self.close_retired_all(true);
    }
}

use std::collections::{BTreeMap, VecDeque};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;

use super::disk::{preallocate, trim_preallocated};
use super::fs::{File, Fs, FsError, OpenFlags, filepath, or};
use super::kvfile::Error;
use crate::gocompat::errors::BoxError;
use crate::gocompat::strconv;
use crate::hash::crc32c;
use crate::pagetree::{self, Loader, Page, Ref, Tree};
use crate::sync::{Mutex, RwLock, spawn};

pub const PAGES_FOLDER: &str = "pages";
const PAGE_SEGMENT_SUFFIX: &str = ".pgs";
const PAGE_SEGMENT_SIZE: i64 = 64 << 20;
pub const PAGE_HEADER_SIZE: i64 = 8;
const PAGE_CLOSE_DELAY: Duration = Duration::from_secs(10);
const PAGE_FLUSH_BYTES: usize = 4 << 20;
const SWEEP_CHUNK: usize = 1024;
const EVICT_CHUNK: usize = 4096;

type PaceFn = Box<dyn Fn(Duration) -> Duration + Send + Sync>;

struct CachedPage {
    r: Weak<Ref>,
    bytes: i64,
    swept: bool,
}

struct WriteState {
    cur: Option<Arc<dyn File>>,
    cur_id: u32,
    tried: u32,
    cur_off: i64,
    buf: Vec<u8>,
    buf_start: i64,
    spare: Option<Vec<u8>>,
    pending: Written,
}

type Written = Vec<(Arc<Ref>, Arc<Page>, bool)>;

struct IoState {
    unsynced: BTreeMap<u32, Arc<dyn File>>,
    pace: Option<PaceFn>,
    written: Written,
    sync_failed: bool,
}

struct Failure {
    err: FsError,
    sync: bool,
}

impl Failure {
    fn write(err: FsError) -> Failure {
        Failure { err, sync: false }
    }

    fn sync(err: FsError) -> Failure {
        Failure { err, sync: true }
    }
}

#[derive(Default)]
struct Files {
    files: BTreeMap<u32, Arc<dyn File>>,
    retired: BTreeMap<u32, Arc<dyn File>>,
    waiting: VecDeque<Retired>,
    closer: Weak<()>,
}

pub struct Reading;

struct Retired {
    reading: Weak<Reading>,
    at: Instant,
    ids: Vec<u32>,
}

struct Shared {
    files: RwLock<Files>,
    reading: ArcSwap<Reading>,
    holds: AtomicI32,
    close_delay: AtomicU64,
}

impl Shared {
    fn close_unread(&self) -> bool {
        let delay = Duration::from_nanos(self.close_delay.load(Ordering::SeqCst));
        let mut closing: Vec<Arc<dyn File>> = Vec::new();
        let waiting = {
            let mut files = self.files.write();
            while self.holds.load(Ordering::SeqCst) == 0
                && let Some(first) = files.waiting.front()
                && first.reading.strong_count() == 0
                && first.at.elapsed() >= delay
                && let Some(first) = files.waiting.pop_front()
            {
                closing.extend(first.ids.iter().filter_map(|id| files.retired.remove(id)));
            }
            let waiting = !files.waiting.is_empty();
            if !waiting {
                files.closer = Weak::new();
            }
            waiting
        };

        for f in closing {
            let _ = f.close();
        }

        waiting
    }
}

struct Ring {
    ring: Vec<CachedPage>,
    hand: usize,
}

pub struct PageStore {
    fs: Arc<dyn Fs>,
    dir: PathBuf,
    seg_size: i64,
    write: Mutex<WriteState>,
    io: Mutex<IoState>,
    sizes: Mutex<BTreeMap<u32, i64>>,
    shared: Arc<Shared>,
    cache: Mutex<Ring>,
    resident: AtomicI64,
    limit: AtomicI64,
    loads: AtomicI64,
    admit_nanos: AtomicI64,
    writes: AtomicI64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PageStats {
    pub resident: i64,
    pub limit: i64,
    pub loads: i64,
    pub writes: i64,
}

pub fn page_segment_name(id: u32) -> String {
    format!("{id:06}{PAGE_SEGMENT_SUFFIX}")
}

fn page_id(seg: u32, off: i64) -> u64 {
    (u64::from(seg) << 32) | off as u64
}

pub fn split_page_id(id: u64) -> (u32, i64) {
    ((id >> 32) as u32, i64::from(id as u32))
}

fn duration_nanos(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

pub fn open_page_store(
    fs: Option<Arc<dyn Fs>>,
    dir: &Path,
    limit: i64,
    seg_size: i64,
) -> Result<Arc<PageStore>, FsError> {
    open_page_store_with(fs, dir, limit, seg_size, true)
}

pub(crate) fn open_page_store_with(
    fs: Option<Arc<dyn Fs>>,
    dir: &Path,
    limit: i64,
    seg_size: i64,
    make_folder: bool,
) -> Result<Arc<PageStore>, FsError> {
    let fs = or(fs);
    if make_folder {
        fs.mkdir_all(dir, 0o755)?;
    }

    let seg_size = if seg_size <= 0 {
        PAGE_SEGMENT_SIZE
    } else {
        seg_size
    };

    let s = PageStore {
        fs,
        dir: dir.to_path_buf(),
        seg_size,
        write: Mutex::new(WriteState {
            cur: None,
            cur_id: 0,
            tried: 0,
            cur_off: 0,
            buf: Vec::new(),
            buf_start: 0,
            spare: None,
            pending: Vec::new(),
        }),
        io: Mutex::new(IoState {
            unsynced: BTreeMap::new(),
            pace: None,
            written: Vec::new(),
            sync_failed: false,
        }),
        sizes: Mutex::new(BTreeMap::new()),
        shared: Arc::new(Shared {
            files: RwLock::new(Files::default()),
            reading: ArcSwap::new(Arc::new(Reading)),
            holds: AtomicI32::new(0),
            close_delay: AtomicU64::new(duration_nanos(PAGE_CLOSE_DELAY)),
        }),
        cache: Mutex::new(Ring {
            ring: Vec::new(),
            hand: 0,
        }),
        resident: AtomicI64::new(0),
        limit: AtomicI64::new(0),
        loads: AtomicI64::new(0),
        admit_nanos: AtomicI64::new(0),
        writes: AtomicI64::new(0),
    };
    s.limit.store(limit, Ordering::SeqCst);

    let entries = match s.fs.read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if !make_folder && err.is_not_exist() => Vec::new(),
        Err(err) => return Err(err),
    };

    for e in entries {
        let name = e.name().as_bytes();
        let Some(stem) = name.strip_suffix(PAGE_SEGMENT_SUFFIX.as_bytes()) else {
            continue;
        };

        let Ok(id) = strconv::parse_uint(stem, 10, 32) else {
            continue;
        };
        let id = id as u32;

        let f = match s
            .fs
            .open_file(&filepath::join(dir, e.name()), OpenFlags::RDWR, 0o600)
        {
            Ok(f) => f,
            Err(err) => {
                let _ = s.close();
                return Err(err);
            }
        };

        let size = match f.size() {
            Ok(size) => size,
            Err(err) => {
                let _ = f.close();
                let _ = s.close();
                return Err(err);
            }
        };

        s.shared.files.write().files.insert(id, f);
        s.sizes.lock().insert(id, size as i64);
        let mut w = s.write.lock();
        w.cur_id = w.cur_id.max(id);
    }

    Ok(Arc::new(s))
}

impl PageStore {
    pub fn close_retired_after(&self, d: Duration) {
        if d > Duration::ZERO {
            self.shared
                .close_delay
                .store(duration_nanos(d), Ordering::SeqCst);
        }
    }

    pub fn pace<F>(&self, f: F)
    where
        F: Fn(Duration) -> Duration + Send + Sync + 'static,
    {
        let mut io = self.io.lock();
        io.pace = Some(Box::new(f));
    }

    pub fn set_limit(&self, limit: i64) {
        self.limit.store(limit, Ordering::SeqCst);
        self.evict();
    }

    pub fn reading(&self) -> Arc<Reading> {
        self.shared.reading.load_full()
    }

    pub fn hold(&self) {
        self.shared.holds.fetch_add(1, Ordering::SeqCst);
    }

    pub fn release(&self) {
        self.shared.holds.fetch_sub(1, Ordering::SeqCst);
    }

    pub fn peek(&self, r: &Arc<Ref>) -> Result<Arc<Page>, Error> {
        if let Some(p) = r.resident() {
            return Ok(p);
        }

        let b = self.read(r.id(), r.size())?;

        match pagetree::decode(&b) {
            Ok(p) => Ok(Arc::new(p)),
            Err(err) => Err(Error::Page(r.id(), Box::new(Error::CorruptPage(err)))),
        }
    }

    pub fn load(&self, r: &Arc<Ref>) -> Result<Arc<Page>, Error> {
        if let Some(p) = r.resident() {
            return Ok(p);
        }

        let b = self.read(r.id(), r.size())?;

        let p = match pagetree::decode(&b) {
            Ok(p) => Arc::new(p),
            Err(err) => return Err(Error::Page(r.id(), Box::new(Error::CorruptPage(err)))),
        };

        self.loads.fetch_add(1, Ordering::SeqCst);
        let got = r.attach(p.clone());
        if Arc::ptr_eq(&got, &p) {
            self.remember(r, &p);
        }

        Ok(got)
    }

    fn read(&self, id: u64, size: u32) -> Result<Vec<u8>, Error> {
        let (seg, off) = split_page_id(id);
        let need = PAGE_HEADER_SIZE + i64::from(size);

        let f = {
            let files = self.shared.files.read();
            files
                .files
                .get(&seg)
                .or_else(|| files.retired.get(&seg))
                .cloned()
        };
        let Some(f) = f else {
            return Err(Error::PageSegmentMissing(seg));
        };

        let mut b = vec![0u8; need as usize];
        let (_, err) = f.read_at(&mut b, off as u64);
        if let Some(err) = err {
            return Err(Error::Page(id, Box::new(Error::Fs(err))));
        }

        let stored = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        let sum = u32::from_le_bytes([b[4], b[5], b[6], b[7]]);
        if stored != size || crc32c::checksum(&b[PAGE_HEADER_SIZE as usize..]) != sum {
            return Err(Error::Page(id, Box::new(Error::PageChecksum)));
        }

        b.drain(..PAGE_HEADER_SIZE as usize);
        Ok(b)
    }

    fn remember(&self, r: &Arc<Ref>, p: &Arc<Page>) {
        let size = p.bytes();

        self.cache.lock().ring.push(CachedPage {
            r: Arc::downgrade(r),
            bytes: size,
            swept: false,
        });

        if self.resident.fetch_add(size, Ordering::SeqCst) + size
            > self.limit.load(Ordering::SeqCst)
            && self.limit.load(Ordering::SeqCst) > 0
        {
            self.evict();
        }
    }

    fn evict(&self) {
        let limit = self.limit.load(Ordering::SeqCst);
        if limit <= 0 {
            return;
        }

        let mut spins = 0usize;
        loop {
            let mut c = self.cache.lock();
            let mut seen = 0usize;
            while self.resident.load(Ordering::SeqCst) > limit
                && !c.ring.is_empty()
                && spins < 2 * c.ring.len() + 2
            {
                if seen == EVICT_CHUNK {
                    break;
                }
                seen += 1;
                spins += 1;

                if c.hand >= c.ring.len() {
                    c.hand = 0;
                }

                let hand = c.hand;
                let r = c.ring[hand].r.upgrade();
                if let Some(r) = &r
                    && r.take_hot()
                {
                    c.hand += 1;
                    continue;
                }

                if let Some(r) = &r {
                    r.evict();
                }

                self.resident
                    .fetch_sub(c.ring[hand].bytes, Ordering::SeqCst);
                c.ring.swap_remove(hand);
            }
            if seen < EVICT_CHUNK {
                return;
            }
        }
    }

    pub fn sweep(&self) {
        let mut left = self.cache.lock().ring.len();
        let mut at = 0usize;
        let mut marked = false;
        loop {
            let mut c = self.cache.lock();
            let mut seen = 0usize;
            while at < c.ring.len() && seen < SWEEP_CHUNK && left > 0 {
                seen += 1;
                left -= 1;
                let e = &mut c.ring[at];
                at += 1;
                if e.swept
                    || (e.r.strong_count() > 0
                        && e.r.upgrade().is_some_and(|r| r.resident().is_some()))
                {
                    continue;
                }
                self.resident.fetch_sub(e.bytes, Ordering::SeqCst);
                e.r = Weak::new();
                e.bytes = 0;
                e.swept = true;
                marked = true;
            }
            if left == 0 || at >= c.ring.len() {
                if marked {
                    c.ring.retain(|e| !e.swept);
                }
                c.hand = 0;
                return;
            }
        }
    }

    #[doc(hidden)]
    pub fn ring_bytes(&self) -> i64 {
        self.cache.lock().ring.iter().map(|e| e.bytes).sum()
    }

    pub fn write(&self, r: &Arc<Ref>, p: &Arc<Page>) -> Result<(), BoxError> {
        self.write_page(r, p, false)
    }

    pub fn write_ahead(&self, r: &Arc<Ref>, p: &Arc<Page>) -> Result<(), BoxError> {
        self.write_page(r, p, true)
    }

    fn write_page(&self, r: &Arc<Ref>, p: &Arc<Page>, ahead: bool) -> Result<(), BoxError> {
        let payload = pagetree::encode(Vec::new(), p)?;

        let mut io = self.io.lock();

        let rotate = {
            let w = self.write.lock();
            w.cur.is_none() || w.cur_off + payload.len() as i64 + PAGE_HEADER_SIZE > self.seg_size
        };

        if rotate && let Err(f) = self.rotate_locked(&mut io) {
            return Err(Box::new(self.abandon_locked(&mut io, f)));
        }

        let mut header = [0u8; PAGE_HEADER_SIZE as usize];
        header[..4].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        header[4..].copy_from_slice(&crc32c::checksum(&payload).to_le_bytes());

        let (id, full) = {
            let mut w = self.write.lock();
            let off = w.cur_off;
            w.buf.extend_from_slice(&header);
            w.buf.extend_from_slice(&payload);
            w.cur_off += payload.len() as i64 + PAGE_HEADER_SIZE;
            (page_id(w.cur_id, off), w.buf.len() >= PAGE_FLUSH_BYTES)
        };

        r.persisted(id, payload.len() as u32);
        self.writes.fetch_add(1, Ordering::SeqCst);

        let c = Arc::new(p.compact());
        let p = if r.replace(p, c.clone()) {
            c
        } else {
            p.clone()
        };
        self.write.lock().pending.push((r.clone(), p, ahead));

        if full
            && let Err(f) = self
                .flush_locked(&mut io)
                .and_then(|()| self.settle(&mut io))
        {
            return Err(Box::new(self.abandon_locked(&mut io, f)));
        }

        Ok(())
    }

    pub fn take_sync_failure(&self) -> bool {
        std::mem::take(&mut self.io.lock().sync_failed)
    }

    fn admit(&self, io: &mut IoState) {
        for (r, p, ahead) in std::mem::take(&mut io.written) {
            if ahead && !r.hot() {
                r.evict();
            } else {
                self.remember(&r, &p);
            }
        }
    }

    fn abandon_locked(&self, io: &mut IoState, f: Failure) -> FsError {
        let mut pages = std::mem::take(&mut io.written);
        {
            let mut w = self.write.lock();
            pages.append(&mut w.pending);
            w.buf.clear();
            if w.cur.take().is_some() {
                let id = w.cur_id;
                io.unsynced.remove(&id);
            }
            w.cur_off = 0;
            w.buf_start = 0;
        }

        for (r, _, _) in &pages {
            r.unwritten();
        }

        if f.sync {
            io.sync_failed = true;
        }

        f.err
    }

    fn settle(&self, io: &mut IoState) -> Result<(), Failure> {
        let (id, f) = {
            let w = self.write.lock();
            (w.cur_id, w.cur.clone())
        };
        let Some(f) = f else {
            return Ok(());
        };

        let start = Instant::now();
        f.sync().map_err(Failure::sync)?;
        let took = start.elapsed();
        io.unsynced.remove(&id);
        self.admit(io);

        if let Some(pace) = &io.pace {
            let pause = pace(took);
            if pause > Duration::ZERO {
                std::thread::sleep(pause);
            }
        }

        Ok(())
    }

    fn rotate_locked(&self, io: &mut IoState) -> Result<(), Failure> {
        self.flush_locked(io)?;

        let (id, previous) = {
            let w = self.write.lock();
            (
                w.cur_id.max(w.tried).wrapping_add(1),
                w.cur.clone().map(|f| (w.cur_id, f)),
            )
        };

        if let Some((prev_id, prev)) = &previous {
            prev.sync().map_err(Failure::sync)?;
            io.unsynced.remove(prev_id);
            self.admit(io);
        }

        let path = filepath::join(&self.dir, page_segment_name(id));
        let f = self
            .fs
            .open_file(
                &path,
                OpenFlags::CREATE | OpenFlags::EXCL | OpenFlags::RDWR,
                0o600,
            )
            .map_err(Failure::write)?;

        if let Err(err) = self.fs.sync_dir(&self.dir) {
            let _ = f.close();
            if self.fs.remove(&path).is_err() {
                self.write.lock().tried = id;
            }
            return Err(Failure::write(err));
        }

        if let Some((_, previous)) = &previous {
            trim_preallocated(&**previous);
        }
        preallocate(&*f, &self.dir, self.seg_size);

        self.shared.files.write().files.insert(id, f.clone());
        self.sizes.lock().insert(id, 0);

        {
            let mut w = self.write.lock();
            w.cur = Some(f.clone());
            w.cur_id = id;
            w.cur_off = 0;
            w.buf_start = 0;
        }
        io.unsynced.insert(id, f);

        Ok(())
    }

    fn flush_locked(&self, io: &mut IoState) -> Result<(), Failure> {
        let (data, start, seg, f, pages) = {
            let mut w = self.write.lock();
            let Some(f) = w.cur.clone() else {
                return Ok(());
            };
            if w.buf.is_empty() {
                return Ok(());
            }

            let next = w.spare.take().unwrap_or_default();
            let data = std::mem::replace(&mut w.buf, next);
            let start = w.buf_start;
            w.buf_start = start + data.len() as i64;
            let pages = std::mem::take(&mut w.pending);
            (data, start, w.cur_id, f, pages)
        };

        let (_, err) = f.write_at(&data, start as u64);

        let len = data.len() as i64;
        {
            let mut w = self.write.lock();
            let mut data = data;
            if let Some(err) = err {
                data.extend_from_slice(&w.buf);
                w.buf = data;
                w.buf_start = start;
                let later = std::mem::replace(&mut w.pending, pages);
                w.pending.extend(later);
                return Err(Failure::write(err));
            }
            data.clear();
            w.spare = Some(data);
        }

        io.unsynced.insert(seg, f);

        self.sizes.lock().insert(seg, start + len);

        io.written.extend(pages);

        Ok(())
    }

    pub fn rotate(&self) -> Result<(), FsError> {
        let mut io = self.io.lock();

        let empty = {
            let w = self.write.lock();
            w.cur.is_none() || w.cur_off == 0
        };
        if empty {
            return Ok(());
        }

        self.rotate_locked(&mut io)
            .map_err(|f| self.abandon_locked(&mut io, f))
    }

    pub fn flush_tree(&self, t: &Tree) -> Result<(), BoxError> {
        t.for_each_dirty(|r, p| self.write(r, p))
    }

    pub fn sync(&self) -> Result<(), FsError> {
        let mut io = self.io.lock();
        self.sync_locked(&mut io)
            .map_err(|f| self.abandon_locked(&mut io, f))
    }

    fn sync_locked(&self, io: &mut IoState) -> Result<(), Failure> {
        self.flush_locked(io)?;

        let ids: Vec<u32> = io.unsynced.keys().copied().collect();
        for id in ids {
            let Some(f) = io.unsynced.get(&id).cloned() else {
                continue;
            };
            f.sync().map_err(Failure::sync)?;
            io.unsynced.remove(&id);
        }
        let start = Instant::now();
        self.admit(io);
        self.admit_nanos.store(
            i64::try_from(start.elapsed().as_nanos()).unwrap_or(i64::MAX),
            Ordering::SeqCst,
        );

        Ok(())
    }

    pub fn last_admit(&self) -> Duration {
        Duration::from_nanos(self.admit_nanos.load(Ordering::SeqCst).max(0) as u64)
    }

    pub fn current_segment(&self) -> u32 {
        self.write.lock().cur_id
    }

    pub fn segment_sizes(&self) -> BTreeMap<u32, i64> {
        self.sizes.lock().clone()
    }

    pub fn remove(&self, ids: &mut [u32]) {
        if ids.is_empty() {
            return;
        }

        ids.sort_unstable();

        let closer = self.retire(ids);

        {
            let mut sizes = self.sizes.lock();
            for id in ids.iter() {
                sizes.remove(id);
            }
        }

        for &id in ids.iter() {
            let _ = self
                .fs
                .remove(&filepath::join(&self.dir, page_segment_name(id)));
        }

        let _ = self.fs.sync_dir(&self.dir);

        if let Some(alive) = closer {
            self.close_later(alive);
        }
    }

    fn retire(&self, ids: &[u32]) -> Option<Arc<()>> {
        let mut files = self.shared.files.write();
        let mut retired = Vec::new();
        for &id in ids {
            if let Some(f) = files.files.remove(&id) {
                files.retired.insert(id, f);
                retired.push(id);
            }
        }
        if retired.is_empty() {
            return None;
        }

        let before = self.shared.reading.swap(Arc::new(Reading));
        files.waiting.push_back(Retired {
            reading: Arc::downgrade(&before),
            at: Instant::now(),
            ids: retired,
        });
        if files.closer.strong_count() > 0 {
            return None;
        }

        let alive = Arc::new(());
        files.closer = Arc::downgrade(&alive);
        Some(alive)
    }

    fn close_later(&self, alive: Arc<()>) {
        let shared = self.shared.clone();
        spawn("pages-close", move || {
            let _alive = alive;
            loop {
                let delay = Duration::from_nanos(shared.close_delay.load(Ordering::SeqCst));
                std::thread::sleep(delay);
                if !shared.close_unread() {
                    return;
                }
            }
        });
    }

    pub fn close(&self) -> Result<(), FsError> {
        let err = {
            let mut io = self.io.lock();
            let err = self
                .sync_locked(&mut io)
                .err()
                .map(|f| self.abandon_locked(&mut io, f));

            let mut w = self.write.lock();
            if let Some(cur) = &w.cur {
                trim_preallocated(&**cur);
            }
            w.cur = None;
            err
        };

        let (open, retired) = {
            let mut files = self.shared.files.write();
            files.waiting.clear();
            (
                std::mem::take(&mut files.files),
                std::mem::take(&mut files.retired),
            )
        };
        for (_, f) in open.into_iter().chain(retired) {
            let _ = f.close();
        }

        match err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    pub fn stats(&self) -> PageStats {
        PageStats {
            resident: self.resident.load(Ordering::SeqCst),
            limit: self.limit.load(Ordering::SeqCst),
            loads: self.loads.load(Ordering::SeqCst),
            writes: self.writes.load(Ordering::SeqCst),
        }
    }
}

impl Loader for PageStore {
    fn load(&self, r: &Arc<Ref>) -> Result<Arc<Page>, BoxError> {
        PageStore::load(self, r).map_err(|e| Box::new(e) as BoxError)
    }

    fn peek(&self, r: &Arc<Ref>) -> Option<Result<Arc<Page>, BoxError>> {
        Some(PageStore::peek(self, r).map_err(|e| Box::new(e) as BoxError))
    }
}

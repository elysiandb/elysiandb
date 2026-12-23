use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use elysiandb::ariane::{self, Engine, Options};
use elysiandb::cmd;
use elysiandb::durable::{DirEntry, File, Fs, FsError, OpenFlags, OsFs};
use elysiandb::legacy;
use elysiandb::log;

use crate::tempdir::TempDir;
use crate::unknown_records::{
    BATCH_HEADER, Captured, KEPT_FIRST, batches, body_of, checkpoint, close, damage, flush,
    folder_state, id_of, logged_batches, open, options, put, read, seed, seed_for_compaction,
    segment, segments, write,
};

const LOGGED: usize = 220;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Fault {
    Absent,
    Open,
    Size,
    Read,
    ReadOnce,
    PartialRead,
    ShortAtEnd,
    ShortRead,
    Unlisted,
    UnlistedSize,
    Listing(i32),
    ListingOnce(i32),
    Added(i32),
    Omitted,
    Unopened,
}

const FAULTS: [Fault; 6] = [
    Fault::Open,
    Fault::Size,
    Fault::Read,
    Fault::PartialRead,
    Fault::ShortAtEnd,
    Fault::ShortRead,
];

const REFUSAL_END: &str = "Nothing was changed. Start again first. If the error stays, check the disk and the permissions of the data folder.";

fn failed(op: &'static str, path: &Path, errno: i32) -> FsError {
    FsError::new(op, path, io::Error::from_raw_os_error(errno))
}

impl Fault {
    fn message(self, path: &Path, id: u32) -> String {
        match self {
            Fault::Absent => failed("open", path, libc::ENOENT).to_string(),
            Fault::Open => failed("open", path, libc::EIO).to_string(),
            Fault::Size => failed("stat", path, libc::EIO).to_string(),
            Fault::UnlistedSize => unreadable(failed("stat", path, libc::EIO)),
            Fault::Listing(errno) | Fault::ListingOnce(errno) | Fault::Added(errno) => {
                unreadable(failed("stat", path, errno))
            }
            Fault::Omitted => {
                format!("segment {id} exists but the log folder does not list it. {REFUSAL_END}")
            }
            Fault::Unopened => format!("{}. {REFUSAL_END}", failed("open", path, libc::EIO)),
            Fault::Read | Fault::ReadOnce | Fault::PartialRead => {
                failed("read", path, libc::EIO).to_string()
            }
            Fault::ShortAtEnd | Fault::ShortRead => {
                format!("journal: short read on segment {id}")
            }
            Fault::Unlisted => String::new(),
        }
    }
}

fn unreadable(err: FsError) -> String {
    let path = err.path().unwrap_or(Path::new(""));
    format!(
        "cannot read the size of {}: {}. {REFUSAL_END}",
        path.display(),
        err.io_error()
    )
}

struct FaultyLog {
    target: PathBuf,
    fault: Fault,
    armed: Arc<AtomicBool>,
}

impl Fs for FaultyLog {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        if path != self.target {
            return OsFs.open_file(path, flags, mode);
        }
        match self.fault {
            Fault::Absent => Err(failed("open", path, libc::ENOENT)),
            Fault::Open | Fault::Unopened => Err(failed("open", path, libc::EIO)),
            fault => Ok(Arc::new(FaultyFile {
                file: OsFs.open_file(path, flags, mode)?,
                path: path.to_path_buf(),
                fault,
                armed: self.armed.clone(),
            })),
        }
    }

    fn remove(&self, path: &Path) -> Result<(), FsError> {
        OsFs.remove(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<(), FsError> {
        OsFs.rename(from, to)
    }

    fn read_dir(&self, path: &Path) -> Result<Vec<DirEntry>, FsError> {
        let mut entries = OsFs.read_dir(path)?;
        if !self.armed.load(Ordering::SeqCst) || self.target.parent() != Some(path) {
            return Ok(entries);
        }
        let name = self.target.file_name().unwrap_or_default();
        if let Fault::ListingOnce(_) = self.fault {
            self.armed.store(false, Ordering::SeqCst);
        }
        if matches!(self.fault, Fault::Omitted | Fault::Unopened) {
            entries.retain(|e| e.name() != name);
        }
        if let Fault::Added(errno) = self.fault {
            entries.push(DirEntry::new(name, false, None).with_size_errno(errno));
        }
        Ok(entries
            .into_iter()
            .map(|e| match self.fault {
                Fault::Unlisted | Fault::UnlistedSize if e.name() == name => {
                    DirEntry::new(e.name(), e.is_dir(), None)
                }
                Fault::Listing(errno) | Fault::ListingOnce(errno) if e.name() == name => {
                    e.with_size_errno(errno)
                }
                _ => e,
            })
            .collect())
    }

    fn mkdir_all(&self, path: &Path, mode: u32) -> Result<(), FsError> {
        OsFs.mkdir_all(path, mode)
    }

    fn sync_dir(&self, path: &Path) -> Result<(), FsError> {
        OsFs.sync_dir(path)
    }
}

struct FaultyFile {
    file: Arc<dyn File>,
    path: PathBuf,
    fault: Fault,
    armed: Arc<AtomicBool>,
}

impl File for FaultyFile {
    fn read_at(&self, buf: &mut [u8], off: u64) -> (usize, Option<FsError>) {
        if !self.armed.load(Ordering::SeqCst) {
            return self.file.read_at(buf, off);
        }
        let half = buf.len() / 2;
        match self.fault {
            Fault::Read => (0, Some(failed("read", &self.path, libc::EIO))),
            Fault::ReadOnce => {
                self.armed.store(false, Ordering::SeqCst);
                (0, Some(failed("read", &self.path, libc::EIO)))
            }
            Fault::PartialRead => {
                let (n, _) = self.file.read_at(&mut buf[..half], off);
                (n, Some(failed("read", &self.path, libc::EIO)))
            }
            Fault::ShortAtEnd => {
                let (n, _) = self.file.read_at(&mut buf[..half], off);
                (n, Some(FsError::eof()))
            }
            Fault::ShortRead => self.file.read_at(&mut buf[..half], off),
            _ => self.file.read_at(buf, off),
        }
    }

    fn write_at(&self, buf: &[u8], off: u64) -> (usize, Option<FsError>) {
        self.file.write_at(buf, off)
    }

    fn sync(&self) -> Result<(), FsError> {
        self.file.sync()
    }

    fn truncate(&self, size: u64) -> Result<(), FsError> {
        self.file.truncate(size)
    }

    fn close(&self) -> Result<(), FsError> {
        self.file.close()
    }

    fn size(&self) -> Result<u64, FsError> {
        if matches!(self.fault, Fault::Size | Fault::UnlistedSize)
            && self.armed.load(Ordering::SeqCst)
        {
            return Err(failed("stat", &self.path, libc::EIO));
        }
        self.file.size()
    }
}

pub(crate) fn faulty(dir: &Path, id: u32, fault: Fault) -> Options {
    let mut opts = options(dir);
    opts.fs = Some(Arc::new(FaultyLog {
        target: segment(dir, id),
        fault,
        armed: Arc::new(AtomicBool::new(true)),
    }));
    opts
}

fn assert_refused(dir: &Path, id: u32, fault: Fault, when: &str) {
    let before = folder_state(dir);
    let message = format!(
        "cannot replay the log: {}",
        fault.message(&segment(dir, id), id)
    );
    let when = format!("{when}, {fault:?} on segment {id}");

    match ariane::open(faulty(dir, id, fault)) {
        Ok(e) => {
            e.abandon();
            panic!("the folder opened: {when}");
        }
        Err(err) => assert_eq!(err.to_string(), message, "{when}"),
    }
    assert!(
        folder_state(dir) == before,
        "the start changed the folder: {when}"
    );

    let out = Captured::default();
    let code = cmd::check_worker(faulty(dir, id, fault), out.sink());
    let text = out.text();
    assert_eq!(code, cmd::EXIT_ERROR, "{when}: {text}");
    assert!(
        text.contains(&format!("The check failed: {message}")),
        "{when}: {text}"
    );
    assert!(
        folder_state(dir) == before,
        "the check changed the folder: {when}"
    );
}

fn assert_logged(e: &Engine, ids: std::ops::Range<usize>, when: &str) {
    for i in ids {
        assert_eq!(
            body_of(e, &id_of(i)).as_deref(),
            Some("logged"),
            "{when}: {i}"
        );
    }
}

#[test]
fn test_a_segment_that_cannot_be_read_stops_the_start_and_changes_nothing() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    seed(dir.path(), LOGGED);
    let ids = segments(dir.path());
    assert!(ids.len() >= 4, "too few segments {ids:?}");

    for id in [ids[0], ids[2], ids[ids.len() - 1]] {
        for fault in FAULTS {
            assert_refused(dir.path(), id, fault, "whole log");
        }
    }

    let e = open(dir.path());
    assert_logged(&e, 0..LOGGED, "after the faults");
    close(e);
}

#[test]
fn test_a_later_segment_that_cannot_be_read_stops_the_start_after_damage() {
    let _serial = crate::serial();
    for (name, broken_header) in [("damaged batch", false), ("damaged header", true)] {
        let dir = TempDir::new();
        seed(dir.path(), LOGGED);
        let ids = segments(dir.path());
        assert!(ids.len() >= 4, "{name}: too few segments {ids:?}");
        let first = batches(dir.path(), ids[0]).len();
        let hit = batches(dir.path(), ids[1]);
        let at = if broken_header {
            0
        } else {
            hit[2].offset + BATCH_HEADER + 3
        };
        damage(&hit[0].path, at);
        let kept = if broken_header {
            LOGGED
        } else {
            first + 2 - 10
        };

        for fault in FAULTS {
            assert_refused(dir.path(), ids[2], fault, name);
        }

        let e = open(dir.path());
        assert_logged(&e, 0..kept, name);
        let last = body_of(&e, &id_of(LOGGED - 1));
        assert_eq!(last.is_some(), broken_header, "{name}");
        close(e);
    }
}

#[test]
fn test_a_later_segment_that_is_absent_does_not_stop_the_start_after_damage() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    seed(dir.path(), LOGGED);
    let ids = segments(dir.path());
    assert!(ids.len() >= 4, "too few segments {ids:?}");
    let hit = batches(dir.path(), ids[1])[2].clone();
    damage(&hit.path, hit.offset + BATCH_HEADER + 3);

    let e = ariane::open(faulty(dir.path(), ids[2], Fault::Absent))
        .unwrap_or_else(|err| panic!("cannot open the engine: {err}"));
    assert_eq!(body_of(&e, &id_of(LOGGED - 1)), None);
    close(e);
}

#[test]
fn test_compaction_fails_on_a_segment_that_cannot_be_read_and_keeps_it() {
    let _serial = crate::serial();
    for fault in [
        Fault::Read,
        Fault::PartialRead,
        Fault::ShortAtEnd,
        Fault::ShortRead,
    ] {
        let dir = TempDir::new();
        seed_for_compaction(dir.path());
        let path = segment(dir.path(), 1);
        let armed = Arc::new(AtomicBool::new(false));
        let mut opts = options(dir.path());
        opts.fs = Some(Arc::new(FaultyLog {
            target: path.clone(),
            fault,
            armed: armed.clone(),
        }));
        let ahead = Arc::new(AtomicU64::new(0));
        let seen = ahead.clone();
        opts.compaction_clock = Some(Arc::new(move || {
            Instant::now() + Duration::from_secs(seen.load(Ordering::SeqCst))
        }));
        let e = ariane::open(opts).unwrap_or_else(|err| panic!("cannot open the engine: {err}"));
        put(&e, "other", "before");
        checkpoint(&e);
        let content = read(&path);
        let logged = logged_batches(dir.path());

        armed.store(true, Ordering::SeqCst);
        match e.compact(1000) {
            Ok(n) => panic!("{fault:?}: {n} segments were compacted"),
            Err(err) => assert_eq!(err.to_string(), fault.message(&path, 1), "{fault:?}"),
        }
        assert!(
            matches!(e.compact(1000), Ok(0)),
            "{fault:?}: the second pass read the segment again"
        );
        ahead.store(600, Ordering::SeqCst);
        match e.compact(1000) {
            Ok(n) => panic!("{fault:?}: {n} segments were compacted after the delay"),
            Err(err) => assert_eq!(err.to_string(), fault.message(&path, 1), "{fault:?}"),
        }
        armed.store(false, Ordering::SeqCst);

        flush(&e);
        assert_eq!(
            logged_batches(dir.path()),
            logged,
            "{fault:?}: a batch moved"
        );
        assert!(read(&path) == content, "{fault:?}: the segment changed");

        ahead.store(1200, Ordering::SeqCst);
        let compacted = e
            .compact(1000)
            .unwrap_or_else(|err| panic!("{fault:?}: {err}"));
        assert!(compacted > 0, "{fault:?}: nothing was compacted");
        checkpoint(&e);
        assert!(!path.exists(), "{fault:?}: the segment was left out");
        assert_eq!(
            body_of(&e, KEPT_FIRST).as_deref(),
            Some("kept"),
            "{fault:?}"
        );
        close(e);
    }
}

#[test]
fn test_a_short_read_of_a_key_value_stops_the_start_and_changes_nothing() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let e = open(dir.path());
    let value = vec![b'v'; 3000];
    e.kv_put(b"key", &value, 0)
        .unwrap_or_else(|err| panic!("the write of the key failed: {err}"));
    for i in 0..LOGGED {
        put(&e, &id_of(i), "logged");
    }
    checkpoint(&e);
    e.abandon();
    assert!(segments(dir.path()).len() >= 3);
    let path = segment(dir.path(), 1);
    let before = folder_state(dir.path());

    for fault in [Fault::ShortAtEnd, Fault::ShortRead] {
        match ariane::open(faulty(dir.path(), 1, fault)) {
            Ok(e) => {
                e.abandon();
                panic!("the folder opened: {fault:?}");
            }
            Err(err) => assert_eq!(
                err.to_string(),
                format!("read {}: unexpected end of file", path.display()),
                "{fault:?}"
            ),
        }
        assert!(
            folder_state(dir.path()) == before,
            "the start changed the folder: {fault:?}"
        );
    }

    let e = open(dir.path());
    assert_eq!(
        e.kv_get(b"key").and_then(|(v, _)| v.ok().flatten()),
        Some(value)
    );
    close(e);
}

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl io::Write for Logs {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Logs {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap_or_else(|e| e.into_inner())).into_owned()
    }

    fn count(&self, path: &Path, needle: &str) -> usize {
        let path = path.display().to_string();
        self.text()
            .lines()
            .filter(|line| line.contains(needle) && line.contains(&path))
            .count()
    }
}

struct RestoreLog;

impl Drop for RestoreLog {
    fn drop(&mut self) {
        log::set_output(None, false);
        let _ = log::configure(&log::Options::default());
    }
}

fn capture_log() -> (Logs, RestoreLog) {
    let captured = Logs::default();
    let _ = log::configure(&log::Options::default());
    log::set_output(Some(Box::new(captured.clone())), false);
    (captured, RestoreLog)
}

fn faults(dir: &Path, id: u32, fault: Fault) -> (Options, Arc<AtomicBool>) {
    let armed = Arc::new(AtomicBool::new(false));
    let mut opts = options(dir);
    opts.fs = Some(Arc::new(FaultyLog {
        target: segment(dir, id),
        fault,
        armed: armed.clone(),
    }));
    (opts, armed)
}

#[test]
fn test_a_segment_size_that_fails_once_stops_the_start_and_nothing_is_lost() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    seed(dir.path(), LOGGED);
    let ids = segments(dir.path());
    assert!(ids.len() >= 4, "too few segments {ids:?}");

    let mut confirmed = LOGGED;
    for id in [ids[ids.len() - 1], ids[2]] {
        let before = folder_state(dir.path());
        let (opts, armed) = faults(dir.path(), id, Fault::ListingOnce(libc::EIO));
        armed.store(true, Ordering::SeqCst);
        let refused = match ariane::open(opts) {
            Ok(e) => {
                for i in confirmed..confirmed + 80 {
                    put(&e, &id_of(i), "logged");
                }
                confirmed += 80;
                flush(&e);
                e.abandon();
                None
            }
            Err(err) => Some(err.to_string()),
        };
        let unchanged = folder_state(dir.path()) == before;

        let e = open(dir.path());
        assert_logged(&e, 0..confirmed, "after the fault");
        e.abandon();
        assert_eq!(
            refused,
            Some(format!(
                "cannot replay the log: {}",
                Fault::ListingOnce(libc::EIO).message(&segment(dir.path(), id), id)
            )),
            "segment {id}"
        );
        assert!(unchanged, "the refused start changed the folder: {id}");
    }
}

#[test]
fn test_a_segment_whose_size_cannot_be_read_stops_the_start_and_changes_nothing() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    seed(dir.path(), LOGGED);
    let ids = segments(dir.path());

    for id in [ids[0], ids[2], ids[ids.len() - 1]] {
        for fault in [
            Fault::Listing(libc::EIO),
            Fault::Listing(libc::ENOENT),
            Fault::UnlistedSize,
        ] {
            assert_refused(dir.path(), id, fault, "listing");
        }
    }
}

#[test]
fn test_an_older_segment_whose_size_cannot_be_read_is_reported_and_the_start_goes_on() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let e = open(dir.path());
    for i in 0..LOGGED {
        put(&e, &id_of(i), "logged");
    }
    checkpoint(&e);
    e.abandon();
    let path = segment(dir.path(), 1);
    assert!(segments(dir.path()).len() >= 3);

    for errno in [libc::EIO, libc::ENOENT] {
        let (logs, _restore) = capture_log();
        let (opts, armed) = faults(dir.path(), 1, Fault::Listing(errno));
        armed.store(true, Ordering::SeqCst);
        let e = ariane::open(opts).unwrap_or_else(|err| panic!("{errno}: cannot open: {err}"));
        assert_logged(&e, 0..LOGGED, "an older segment");
        let error = "level=ERROR msg=\"cannot read the size of a log segment\"";
        assert_eq!(logs.count(&path, error), 1, "{errno}: {}", logs.text());
        e.abandon();
    }
}

#[test]
fn test_a_last_segment_left_empty_by_a_stop_is_used() {
    let _serial = crate::serial();
    for (name, content) in [
        ("empty", Vec::new()),
        ("16 bytes", vec![0; 16]),
        ("zeros", vec![0; 8 << 10]),
    ] {
        let dir = TempDir::new();
        seed(dir.path(), LOGGED);
        let next = segments(dir.path()).pop().unwrap_or_default() + 1;
        write(&segment(dir.path(), next), &content);

        let e = open(dir.path());
        assert_logged(&e, 0..LOGGED, name);
        for i in LOGGED..LOGGED + 80 {
            put(&e, &id_of(i), "logged");
        }
        flush(&e);
        e.abandon();

        let e = open(dir.path());
        assert_logged(&e, 0..LOGGED + 80, name);
        close(e);
    }
}

#[test]
fn test_a_segment_that_follows_the_last_listed_one_stops_the_start() {
    let _serial = crate::serial();
    for damaged in [false, true] {
        let dir = TempDir::new();
        seed(dir.path(), LOGGED);
        let ids = segments(dir.path());
        if damaged {
            let hit = batches(dir.path(), ids[ids.len() - 2])[2].clone();
            damage(&hit.path, hit.offset + BATCH_HEADER + 3);
        }

        for fault in [Fault::Omitted, Fault::Unopened] {
            assert_refused(
                dir.path(),
                ids[ids.len() - 1],
                fault,
                &format!("damaged {damaged}"),
            );
        }
    }
}

#[test]
fn test_a_checkpointed_segment_the_listing_leaves_out_stops_the_start() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    seed(dir.path(), LOGGED);
    let e = open(dir.path());
    checkpoint(&e);
    put(&e, &id_of(LOGGED), "logged");
    flush(&e);
    e.abandon();
    let manifest = read(&dir.path().join(ariane::MANIFEST_FILE));
    let id: u32 = String::from_utf8_lossy(&manifest)
        .split_once("\"segment\":")
        .and_then(|(_, rest)| rest.split(',').next())
        .and_then(|number| number.trim().parse().ok())
        .unwrap_or_else(|| panic!("the checkpoint names no segment"));
    let e = open(dir.path());
    let mut logged = LOGGED + 1;
    while segments(dir.path()).last() == Some(&id) {
        put(&e, &id_of(logged), "logged");
        logged += 1;
    }
    flush(&e);
    e.abandon();

    for fault in [Fault::Omitted, Fault::Unopened] {
        assert_refused(dir.path(), id, fault, "after a checkpoint");
    }
    let e = open(dir.path());
    assert_logged(&e, 0..logged, "after the fault");
    close(e);
}

#[test]
fn test_a_segment_listed_without_a_size_is_replayed_and_not_written_over() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    seed(dir.path(), LOGGED);
    let id = segments(dir.path()).pop().unwrap_or_default();
    let content = read(&segment(dir.path(), id));

    let e = ariane::open(faulty(dir.path(), id, Fault::Unlisted))
        .unwrap_or_else(|err| panic!("cannot open the engine: {err}"));
    for i in LOGGED..LOGGED + 80 {
        put(&e, &id_of(i), "logged");
    }
    flush(&e);
    e.abandon();
    assert!(
        read(&segment(dir.path(), id)).starts_with(&content),
        "segment {id} was written over"
    );

    let e = open(dir.path());
    assert_logged(&e, 0..LOGGED + 80, "after the restart");
    close(e);
}

#[test]
fn test_a_segment_removed_while_compacting_is_ignored() {
    let _serial = crate::serial();
    for (id, fault) in [
        (999, Fault::Added(libc::ENOENT)),
        (1, Fault::Listing(libc::ENOENT)),
    ] {
        let dir = TempDir::new();
        seed_for_compaction(dir.path());
        let (opts, armed) = faults(dir.path(), id, fault);
        let (logs, _restore) = capture_log();
        let e = ariane::open(opts).unwrap_or_else(|err| panic!("cannot open the engine: {err}"));
        for i in (0..120).filter(|i| i % 5 != 0) {
            put(&e, &id_of(i), "third");
        }
        put(&e, "other", "before");
        checkpoint(&e);

        armed.store(true, Ordering::SeqCst);
        let compacted = e
            .compact(1000)
            .unwrap_or_else(|err| panic!("{fault:?}: {err}"));
        assert!(compacted > 0, "{fault:?}: nothing was compacted");
        checkpoint(&e);
        assert_eq!(
            logs.count(&segment(dir.path(), id), "size of a log segment"),
            0,
            "{fault:?}: {}",
            logs.text()
        );
        close(e);
    }
}

#[test]
fn test_compaction_goes_on_past_a_segment_whose_size_cannot_be_read() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    seed_for_compaction(dir.path());
    let path = segment(dir.path(), 1);
    let (opts, armed) = faults(dir.path(), 1, Fault::Listing(libc::EIO));
    let (logs, _restore) = capture_log();
    let e = ariane::open(opts).unwrap_or_else(|err| panic!("cannot open the engine: {err}"));
    for i in (0..120).filter(|i| i % 5 != 0) {
        put(&e, &id_of(i), "third");
    }
    put(&e, "other", "before");
    checkpoint(&e);
    let content = read(&path);
    let listed = segments(dir.path());

    armed.store(true, Ordering::SeqCst);
    let compacted = e.compact(1000).unwrap_or_else(|err| panic!("{err}"));
    assert!(compacted > 0, "nothing was compacted");
    put(&e, "other", "during");
    checkpoint(&e);
    put(&e, "other", "after");
    checkpoint(&e);
    assert!(
        path.exists() && read(&path) == content,
        "the segment changed"
    );
    assert!(
        listed
            .iter()
            .any(|&id| id != 1 && !segment(dir.path(), id).exists()),
        "no other segment was removed: {listed:?} {:?}",
        segments(dir.path())
    );
    let warn = "level=WARN msg=\"cannot read the size of a log segment, it is left aside\"";
    assert_eq!(logs.count(&path, warn), 1, "{}", logs.text());
    armed.store(false, Ordering::SeqCst);

    e.compact(1000).unwrap_or_else(|err| panic!("{err}"));
    put(&e, "other", "later");
    checkpoint(&e);
    put(&e, "other", "last");
    checkpoint(&e);
    assert!(
        !path.exists(),
        "the segment was not compacted afterwards: {:?}",
        segments(dir.path())
    );
    close(e);
}

fn copy_files(from: &Path, to: &Path) {
    let entries = std::fs::read_dir(from).unwrap_or_else(|err| panic!("{err}"));
    for entry in entries {
        let entry = entry.unwrap_or_else(|err| panic!("{err}"));
        std::fs::copy(entry.path(), to.join(entry.file_name()))
            .unwrap_or_else(|err| panic!("{err}"));
    }
}

fn contents(e: &Engine) -> Vec<String> {
    let mut out = Vec::new();
    for t in e.types() {
        e.snapshot(&t).ascend(0, |d| {
            let doc = d.decode().map_err(|err| err.to_string());
            out.push(format!("{t:?} {doc:?}"));
            true
        });
    }
    for key in e.kv_keys() {
        out.push(format!("{key:?} {:?}", e.kv_get(&key)));
    }
    out.sort();
    out
}

#[test]
fn test_a_refusal_right_after_a_migration_does_not_say_that_nothing_was_changed() {
    let _serial = crate::serial();
    let fixture =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/compat/testdata/v0.2.4/full");
    let reference = TempDir::new();
    copy_files(&fixture, reference.path());
    let e = open(reference.path());
    let want = contents(&e);
    assert!(!want.is_empty(), "the fixture holds nothing");
    close(e);

    let dir = TempDir::new();
    copy_files(&fixture, dir.path());
    let fault = Fault::Listing(libc::EIO);
    let message = format!(
        "cannot replay the log: {}",
        fault.message(&segment(dir.path(), 1), 1)
    )
    .replace("Nothing was changed. ", "");
    match ariane::open(faulty(dir.path(), 1, fault)) {
        Ok(e) => {
            e.abandon();
            panic!("the migrated folder opened");
        }
        Err(err) => assert_eq!(err.to_string(), message),
    }
    assert!(
        segment(dir.path(), 1).exists(),
        "no log after the migration"
    );

    let e = open(dir.path());
    assert_eq!(contents(&e), want, "the data differs after the next start");
    close(e);
}

#[test]
fn test_a_refusal_with_old_files_to_keep_aside_does_not_say_that_nothing_was_changed() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    seed(dir.path(), LOGGED);
    let id = segments(dir.path()).pop().unwrap_or_default();
    let old = dir.path().join(legacy::FILES[0]);
    write(&old, b"{}");
    let fault = Fault::Listing(libc::EIO);
    let message = format!(
        "cannot replay the log: {}",
        fault.message(&segment(dir.path(), id), id)
    )
    .replace("Nothing was changed. ", "");

    match ariane::open(faulty(dir.path(), id, fault)) {
        Ok(e) => {
            e.abandon();
            panic!("the folder opened");
        }
        Err(err) => assert_eq!(err.to_string(), message),
    }

    let e = open(dir.path());
    assert_logged(&e, 0..LOGGED, "after the fault");
    assert!(!old.exists(), "the old file was not kept aside");
    close(e);
}

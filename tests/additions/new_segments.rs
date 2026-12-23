use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use elysiandb::ariane::{self, ERR_WRITE_FAILED, Engine};
use elysiandb::durable::{DirEntry, File, Fs, FsError, OpenFlags, OsFs, dir_sync_result};
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::journal::{self, Journal, Location, Position, Record};
use elysiandb::log;

use crate::tempdir::TempDir;
use crate::unknown_records::{
    SEGMENT_HEADER, body_of, close, flush, id_of, options, put, read, segment, segments, write,
};

const SEGMENT: i64 = 4 << 10;
const WRITES: usize = 6;
const ITEMS: &[u8] = b"items";

fn open(dir: &Path, fs: Option<Arc<dyn Fs>>) -> Arc<Journal> {
    let j = journal::open(
        dir,
        journal::Options {
            mode: journal::Mode::Sync,
            segment_size: SEGMENT,
            fs,
            ..journal::Options::default()
        },
    )
    .unwrap_or_else(|err| panic!("cannot open the log: {err}"));
    j.start();
    j
}

fn append(j: &Arc<Journal>, i: usize) -> Result<(), String> {
    let mut batch = [Record {
        kind: journal::KIND_KV_PUT,
        key: format!("key{i}").into_bytes(),
        value: vec![b'v'; 1500],
        ..Record::default()
    }];
    let ticket = j.append(&mut batch).map_err(|err| err.to_string())?;
    ticket.wait().map_err(|err| err.to_string())
}

fn replayed(dir: &Path) -> Vec<String> {
    let j = open(dir, None);
    let mut keys = Vec::new();
    let stats = j
        .replay(
            Position {
                segment: 1,
                offset: 0,
            },
            |recs| {
                keys.extend(
                    recs.iter()
                        .map(|r| String::from_utf8_lossy(&r.key).into_owned()),
                );
                Ok(())
            },
        )
        .unwrap_or_else(|err| panic!("cannot replay: {err}"));
    j.abandon();
    assert_eq!(stats.truncated, 0, "{stats:?}");
    assert!(stats.set_aside.is_empty(), "{stats:?}");
    keys
}

fn keys(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("key{i}")).collect()
}

fn second(dir: &Path) -> PathBuf {
    dir.join(journal::segment_name(2))
}

fn accepted(name: &str, content: &[u8]) {
    let dir = TempDir::new();
    write(&second(dir.path()), content);
    let j = open(dir.path(), None);
    for i in 0..WRITES {
        append(&j, i).unwrap_or_else(|err| panic!("{name}: {err}"));
    }
    assert!(j.active_segment() >= 3, "{name}: too few segments");
    j.close().unwrap_or_else(|err| panic!("{name}: {err}"));
    assert_eq!(replayed(dir.path()), keys(WRITES), "{name}");
}

fn refused(name: &str, content: &[u8]) {
    let dir = TempDir::new();
    write(&second(dir.path()), content);
    let j = open(dir.path(), None);
    for i in 0..2 {
        append(&j, i).unwrap_or_else(|err| panic!("{name}: {err}"));
    }
    for i in 2..4 {
        assert_eq!(
            append(&j, i),
            Err("log segment 2 already holds data".to_string()),
            "{name}: write {i}"
        );
    }
    assert!(j.flush().is_err(), "{name}");
    j.abandon();
    assert!(
        read(&second(dir.path())) == content,
        "{name}: the file changed"
    );
}

#[test]
fn test_a_new_segment_may_take_the_place_of_an_empty_file() {
    accepted("empty", &[]);
}

#[test]
fn test_a_new_segment_may_take_the_place_of_a_header_alone() {
    let dir = TempDir::new();
    let j = open(dir.path(), None);
    append(&j, 0).unwrap_or_else(|err| panic!("{err}"));
    j.close().unwrap_or_else(|err| panic!("{err}"));
    let header = read(&dir.path().join(journal::segment_name(1)))[..SEGMENT_HEADER].to_vec();

    accepted("header", &header);
    accepted("part of a header", &header[..5]);
}

#[test]
fn test_a_new_segment_may_take_the_place_of_a_file_of_zeros() {
    for size in [SEGMENT_HEADER + 1, 4 << 10, 100_000, 200_000] {
        accepted(&format!("{size} zeros"), &vec![0; size]);
    }
}

#[test]
fn test_a_new_segment_is_not_written_over_one_byte_of_data() {
    for (size, at) in [
        (SEGMENT_HEADER + 1, SEGMENT_HEADER),
        (4 << 10, 4095),
        (100_000, 50_000),
    ] {
        let mut content = vec![0; size];
        content[at] = 1;
        refused(&format!("byte {at} of {size}"), &content);
    }
    let mut header = vec![0; 8 << 10];
    header[..SEGMENT_HEADER].fill(7);
    refused("zeros after a header", &header);
}

#[test]
fn test_a_new_segment_is_not_written_over_data_far_into_a_file() {
    let mut content = vec![0; 200_000];
    content[199_999] = 1;
    refused("one byte at the end", &content);
}

#[test]
fn test_a_file_whose_read_fails_part_way_is_not_written_over() {
    let dir = TempDir::new();
    let content = vec![0; 200_000];
    write(&second(dir.path()), &content);
    let j = open(
        dir.path(),
        Some(Arc::new(FailsOnce {
            target: second(dir.path()),
            failing: Failing::ReadFurther,
            armed: Arc::new(AtomicBool::new(true)),
        })),
    );
    for i in 0..2 {
        append(&j, i).unwrap_or_else(|err| panic!("{err}"));
    }
    let got = append(&j, 2);
    assert!(
        matches!(&got, Err(err) if !err.contains("already holds data")),
        "{got:?}"
    );
    j.abandon();
    assert!(read(&second(dir.path())) == content, "the file changed");
}

#[test]
fn test_a_file_already_opened_for_a_read_is_not_written_over() {
    let dir = TempDir::new();
    let content = vec![b'x'; 200];
    write(&second(dir.path()), &content);
    let j = open(dir.path(), None);
    let got = j.read_value(
        Location {
            segment: 2,
            offset: 100,
            length: 4,
        },
        &journal::Expected {
            entity: b"boats",
            id: b"1",
            lsn: 1,
        },
    );
    assert_eq!(
        got.map(|doc| doc.to_vec()).map_err(|err| err.to_string()),
        Err("journal: damaged document on segment 2".to_string())
    );
    for i in 0..2 {
        append(&j, i).unwrap_or_else(|err| panic!("{err}"));
    }
    assert_eq!(
        append(&j, 2),
        Err("log segment 2 already holds data".to_string())
    );
    j.abandon();
    assert!(read(&second(dir.path())) == content, "the file changed");
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Failing {
    Write,
    Sync,
    Size,
    Read,
    ShortRead,
    ReadFurther,
}

struct FailsOnce {
    target: PathBuf,
    failing: Failing,
    armed: Arc<AtomicBool>,
}

impl Fs for FailsOnce {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        let file = OsFs.open_file(path, flags, mode)?;
        if path != self.target {
            return Ok(file);
        }
        Ok(Arc::new(FileFailsOnce {
            file,
            failing: self.failing,
            armed: self.armed.clone(),
        }))
    }

    fn remove(&self, path: &Path) -> Result<(), FsError> {
        OsFs.remove(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<(), FsError> {
        OsFs.rename(from, to)
    }

    fn read_dir(&self, path: &Path) -> Result<Vec<DirEntry>, FsError> {
        OsFs.read_dir(path)
    }

    fn mkdir_all(&self, path: &Path, mode: u32) -> Result<(), FsError> {
        OsFs.mkdir_all(path, mode)
    }

    fn sync_dir(&self, path: &Path) -> Result<(), FsError> {
        OsFs.sync_dir(path)
    }
}

struct FileFailsOnce {
    file: Arc<dyn File>,
    failing: Failing,
    armed: Arc<AtomicBool>,
}

impl FileFailsOnce {
    fn fails(&self, failing: Failing) -> bool {
        self.failing == failing && self.armed.load(Ordering::SeqCst)
    }
}

fn eio() -> FsError {
    FsError::bare(io::Error::from_raw_os_error(libc::EIO))
}

impl File for FileFailsOnce {
    fn read_at(&self, buf: &mut [u8], off: u64) -> (usize, Option<FsError>) {
        if self.fails(Failing::Read) || off > 0 && self.fails(Failing::ReadFurther) {
            return (0, Some(eio()));
        }
        if self.fails(Failing::ShortRead) {
            let half = buf.len() / 2;
            let (n, _) = self.file.read_at(&mut buf[..half], off);
            let end = io::Error::from(io::ErrorKind::UnexpectedEof);
            return (n, Some(FsError::bare(end)));
        }
        self.file.read_at(buf, off)
    }

    fn write_at(&self, buf: &[u8], off: u64) -> (usize, Option<FsError>) {
        if self.fails(Failing::Write) {
            let (n, _) = self.file.write_at(&buf[..buf.len() / 2], off);
            return (n, Some(eio()));
        }
        self.file.write_at(buf, off)
    }

    fn sync(&self) -> Result<(), FsError> {
        if self.fails(Failing::Sync) {
            return Err(eio());
        }
        self.file.sync()
    }

    fn truncate(&self, size: u64) -> Result<(), FsError> {
        self.file.truncate(size)
    }

    fn close(&self) -> Result<(), FsError> {
        self.file.close()
    }

    fn size(&self) -> Result<u64, FsError> {
        if self.fails(Failing::Size) {
            return Err(eio());
        }
        self.file.size()
    }
}

#[test]
fn test_a_new_segment_is_written_again_after_a_failure() {
    for failing in [Failing::Write, Failing::Sync] {
        let dir = TempDir::new();
        let armed = Arc::new(AtomicBool::new(true));
        let j = open(
            dir.path(),
            Some(Arc::new(FailsOnce {
                target: second(dir.path()),
                failing,
                armed: armed.clone(),
            })),
        );
        for i in 0..2 {
            append(&j, i).unwrap_or_else(|err| panic!("{failing:?}: {err}"));
        }
        assert!(append(&j, 2).is_err(), "{failing:?}: no failure");
        armed.store(false, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(60);
        while j.failure().is_some() {
            assert!(Instant::now() < deadline, "{failing:?}: no recovery");
            std::thread::sleep(Duration::from_millis(10));
        }
        for i in 3..WRITES {
            append(&j, i).unwrap_or_else(|err| panic!("{failing:?}: {err}"));
        }
        j.close().unwrap_or_else(|err| panic!("{failing:?}: {err}"));
        assert_eq!(replayed(dir.path()), keys(WRITES), "{failing:?}");
    }
}

#[test]
fn test_a_file_that_cannot_be_checked_is_not_written_over() {
    for failing in [Failing::Size, Failing::Read, Failing::ShortRead] {
        let dir = TempDir::new();
        let content = [vec![0; 100], vec![b'x'; 100]].concat();
        write(&second(dir.path()), &content);
        let j = open(
            dir.path(),
            Some(Arc::new(FailsOnce {
                target: second(dir.path()),
                failing,
                armed: Arc::new(AtomicBool::new(true)),
            })),
        );
        for i in 0..2 {
            append(&j, i).unwrap_or_else(|err| panic!("{failing:?}: {err}"));
        }
        for i in 2..4 {
            let got = append(&j, i);
            assert!(
                matches!(&got, Err(err) if !err.contains("already holds data")),
                "{failing:?}: write {i} returned {got:?}"
            );
        }
        j.abandon();
        assert!(
            read(&second(dir.path())) == content,
            "{failing:?}: the file changed"
        );
    }
}

struct Unsized(PathBuf);

impl Fs for Unsized {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        OsFs.open_file(path, flags, mode)
    }

    fn remove(&self, path: &Path) -> Result<(), FsError> {
        OsFs.remove(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<(), FsError> {
        OsFs.rename(from, to)
    }

    fn read_dir(&self, path: &Path) -> Result<Vec<DirEntry>, FsError> {
        Ok(OsFs
            .read_dir(path)?
            .into_iter()
            .map(|e| {
                if path.join(e.name()) == self.0 {
                    e.with_size_errno(libc::EIO)
                } else {
                    e
                }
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

#[test]
fn test_the_replay_itself_stops_on_a_size_it_cannot_read() {
    let dir = TempDir::new();
    let j = open(dir.path(), None);
    for i in 0..WRITES {
        append(&j, i).unwrap_or_else(|err| panic!("{err}"));
    }
    j.close().unwrap_or_else(|err| panic!("{err}"));
    let target = second(dir.path());
    assert!(
        dir.path().join(journal::segment_name(3)).exists(),
        "too few segments"
    );

    let replay_from = |segment: u32| {
        let j = journal::open(
            dir.path(),
            journal::Options {
                segment_size: SEGMENT,
                fs: Some(Arc::new(Unsized(target.clone()))),
                ..journal::Options::default()
            },
        )
        .unwrap_or_else(|err| panic!("cannot open the log: {err}"));
        let got = j
            .replay(Position { segment, offset: 0 }, |_| Ok(()))
            .map_err(|err| err.to_string());
        j.abandon();
        got
    };

    let expected = format!("cannot read the size of {}: ", target.display());
    for segment in [1, 2] {
        match replay_from(segment) {
            Ok(stats) => panic!("replayed from {segment}: {stats:?}"),
            Err(err) => assert!(err.starts_with(&expected), "{segment}: {err}"),
        }
    }
    assert!(replay_from(3).is_ok(), "an older segment stops the replay");
}

fn engine_on(dir: &Path, mode: journal::Mode, fs: Arc<dyn Fs>) -> Arc<Engine> {
    let mut opts = options(dir);
    opts.durability = mode;
    opts.fs = Some(fs);
    ariane::open(opts).unwrap_or_else(|err| panic!("{mode:?}: cannot open the engine: {err}"))
}

#[derive(Clone, Default)]
struct Warnings(Arc<Mutex<Vec<u8>>>);

impl Warnings {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap_or_else(|e| e.into_inner())).into_owned()
    }
}

impl io::Write for Warnings {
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

struct RestoreOutput;

impl Drop for RestoreOutput {
    fn drop(&mut self) {
        log::set_output(None, false);
        let _ = log::configure(&log::Options::default());
    }
}

fn engine(dir: &Path, mode: journal::Mode) -> Arc<Engine> {
    let mut opts = options(dir);
    opts.durability = mode;
    ariane::open(opts).unwrap_or_else(|err| panic!("{mode:?}: cannot open the engine: {err}"))
}

fn write_document(e: &Engine, id: &str) -> Result<(), String> {
    let doc = Map::from([
        ("id".to_string(), Value::String(id.to_string())),
        ("body".to_string(), Value::String("b".repeat(1500))),
    ]);
    e.update(|tx| tx.put(ITEMS, id.as_bytes(), &doc))
        .map_err(|err| err.to_string())
}

#[test]
fn test_a_write_refused_by_a_segment_that_holds_data_is_never_confirmed() {
    let _serial = crate::serial();
    for mode in [journal::Mode::Sync, journal::Mode::Write] {
        let dir = TempDir::new();
        let e = engine(dir.path(), mode);
        put(&e, &id_of(0), "first");
        flush(&e);
        let next = segments(dir.path()).pop().unwrap_or_default() + 1;
        let content = vec![b'x'; 200];
        write(&segment(dir.path(), next), &content);

        let mut confirmed = 1;
        let refused = loop {
            assert!(confirmed < 10, "{mode:?}: no write was refused");
            match write_document(&e, &id_of(confirmed)) {
                Ok(()) => confirmed += 1,
                Err(err) => break err,
            }
        };
        assert_eq!(refused, ERR_WRITE_FAILED.to_string(), "{mode:?}");
        for i in confirmed..confirmed + 3 {
            assert_eq!(
                write_document(&e, &id_of(i)),
                Err(ERR_WRITE_FAILED.to_string()),
                "{mode:?}: write {i}"
            );
        }
        assert!(e.kv_put(b"key", b"value", 0).is_err(), "{mode:?}");
        assert!(e.flush_log().is_err(), "{mode:?}");
        e.abandon();
        assert!(
            read(&segment(dir.path(), next)) == content,
            "{mode:?}: the file changed"
        );

        std::fs::remove_file(segment(dir.path(), next))
            .unwrap_or_else(|err| panic!("{mode:?}: {err}"));
        let e = engine(dir.path(), mode);
        for i in 0..confirmed {
            assert!(
                body_of(&e, &id_of(i)).is_some(),
                "{mode:?}: write {i} is lost"
            );
        }
        close(e);
    }
}

fn writes_resume_once_the_file_in_the_way_is_moved(mode: journal::Mode) {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let e = engine(dir.path(), mode);
    put(&e, &id_of(0), "first");
    flush(&e);
    let next = segments(dir.path()).pop().unwrap_or_default() + 1;
    write(&segment(dir.path(), next), &[b'x'; 200]);

    let mut confirmed = vec![0];
    for i in 1..6 {
        match write_document(&e, &id_of(i)) {
            Ok(()) => confirmed.push(i),
            Err(err) => assert_eq!(err, ERR_WRITE_FAILED.to_string(), "write {i}"),
        }
    }
    if mode == journal::Mode::Background {
        assert_eq!(confirmed.len(), 6);
        assert!(e.flush_log().is_err(), "the file was written over");
    }
    assert_eq!(
        write_document(&e, &id_of(6)),
        Err(ERR_WRITE_FAILED.to_string())
    );

    std::fs::remove_file(segment(dir.path(), next)).unwrap_or_else(|err| panic!("{err}"));
    let deadline = Instant::now() + Duration::from_secs(60);
    while write_document(&e, &id_of(7)).is_err() {
        assert!(Instant::now() < deadline, "no recovery");
        std::thread::sleep(Duration::from_millis(10));
    }
    confirmed.push(7);
    e.flush_log()
        .unwrap_or_else(|err| panic!("cannot flush the log: {err}"));
    e.abandon();

    let e = engine(dir.path(), mode);
    for &i in &confirmed {
        assert!(body_of(&e, &id_of(i)).is_some(), "write {i} is lost");
    }
    write_document(&e, &id_of(8)).unwrap_or_else(|err| panic!("after the restart: {err}"));
    confirmed.push(8);
    close(e);

    let e = engine(dir.path(), mode);
    for &i in &confirmed {
        assert!(body_of(&e, &id_of(i)).is_some(), "write {i} is lost");
    }
    close(e);
}

#[test]
fn test_confirmed_writes_reach_the_log_once_the_file_in_the_way_is_moved() {
    writes_resume_once_the_file_in_the_way_is_moved(journal::Mode::Background);
}

#[test]
fn test_writes_resume_once_the_file_in_the_way_is_moved_with_synced_writes() {
    writes_resume_once_the_file_in_the_way_is_moved(journal::Mode::Sync);
}

#[derive(Clone, Debug, PartialEq)]
enum Step {
    Create(PathBuf),
    SyncFolder,
}

#[derive(Clone, Default)]
struct Steps {
    seen: Arc<Mutex<Vec<Step>>>,
    failing: Arc<AtomicBool>,
}

impl Steps {
    fn push(&self, step: Step) {
        self.seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(step);
    }

    fn seen(&self) -> Vec<Step> {
        self.seen.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl Fs for Steps {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        let new = !path.exists();
        let file = OsFs.open_file(path, flags, mode)?;
        if new && path.exists() {
            self.push(Step::Create(path.to_path_buf()));
        }
        Ok(file)
    }

    fn remove(&self, path: &Path) -> Result<(), FsError> {
        OsFs.remove(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<(), FsError> {
        OsFs.rename(from, to)
    }

    fn read_dir(&self, path: &Path) -> Result<Vec<DirEntry>, FsError> {
        OsFs.read_dir(path)
    }

    fn mkdir_all(&self, path: &Path, mode: u32) -> Result<(), FsError> {
        OsFs.mkdir_all(path, mode)
    }

    fn sync_dir(&self, path: &Path) -> Result<(), FsError> {
        if self.failing.load(Ordering::SeqCst) {
            return Err(eio());
        }
        self.push(Step::SyncFolder);
        OsFs.sync_dir(path)
    }
}

fn unsynced_writer(dir: &Path, steps: &Steps) -> Arc<Journal> {
    let j = journal::open(
        dir,
        journal::Options {
            mode: journal::Mode::Write,
            segment_size: SEGMENT,
            fs: Some(Arc::new(steps.clone())),
            ..journal::Options::default()
        },
    )
    .unwrap_or_else(|err| panic!("cannot open the log: {err}"));
    j.start();
    j
}

#[test]
fn test_the_folder_is_synced_between_two_new_segments() {
    let dir = TempDir::new();
    let steps = Steps::default();
    let j = unsynced_writer(dir.path(), &steps);
    for i in 0..WRITES {
        append(&j, i).unwrap_or_else(|err| panic!("{err}"));
    }
    let seen = steps.seen();
    j.close().unwrap_or_else(|err| panic!("{err}"));

    let created: Vec<usize> = (0..seen.len())
        .filter(|&i| seen[i] != Step::SyncFolder)
        .collect();
    assert!(created.len() >= 3, "too few segments: {seen:?}");
    for pair in created.windows(2) {
        assert!(
            seen[pair[0]..pair[1]].contains(&Step::SyncFolder),
            "a segment follows another without a folder sync: {seen:?}"
        );
    }
}

#[test]
fn test_no_new_segment_is_created_while_the_folder_cannot_be_synced() {
    let dir = TempDir::new();
    let steps = Steps::default();
    steps.failing.store(true, Ordering::SeqCst);
    let j = unsynced_writer(dir.path(), &steps);
    for i in 0..2 {
        append(&j, i).unwrap_or_else(|err| panic!("{err}"));
    }
    assert!(append(&j, 2).is_err(), "written past an unsynced folder");
    assert!(!second(dir.path()).exists(), "a second segment was created");

    steps.failing.store(false, Ordering::SeqCst);
    let deadline = Instant::now() + Duration::from_secs(60);
    while j.failure().is_some() {
        assert!(Instant::now() < deadline, "no recovery");
        std::thread::sleep(Duration::from_millis(10));
    }
    for i in 3..WRITES {
        append(&j, i).unwrap_or_else(|err| panic!("{err}"));
    }
    j.close().unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(replayed(dir.path()), keys(WRITES));
}

#[derive(Clone, Default)]
struct Unsupported {
    failing: Arc<AtomicBool>,
}

impl Fs for Unsupported {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        OsFs.open_file(path, flags, mode)
    }

    fn remove(&self, path: &Path) -> Result<(), FsError> {
        OsFs.remove(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<(), FsError> {
        OsFs.rename(from, to)
    }

    fn read_dir(&self, path: &Path) -> Result<Vec<DirEntry>, FsError> {
        OsFs.read_dir(path)
    }

    fn mkdir_all(&self, path: &Path, mode: u32) -> Result<(), FsError> {
        OsFs.mkdir_all(path, mode)
    }

    fn sync_dir(&self, path: &Path) -> Result<(), FsError> {
        let code = if self.failing.load(Ordering::SeqCst) {
            libc::EIO
        } else {
            libc::EINVAL
        };
        dir_sync_result(path, Err(std::io::Error::from_raw_os_error(code)))
    }

    fn syncs_folder(&self, _path: &Path) -> bool {
        false
    }
}

#[test]
fn test_writes_pass_and_one_warning_is_logged_when_folders_cannot_be_synced() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let logs = Warnings::default();
    let _ = log::configure(&log::Options::default());
    log::set_output(Some(Box::new(logs.clone())), false);
    let restore = RestoreOutput;

    let fs = Unsupported::default();
    let e = engine_on(dir.path(), journal::Mode::Sync, Arc::new(fs.clone()));
    let mut written = 0;
    while segments(dir.path()).len() < 3 {
        write_document(&e, &id_of(written)).unwrap_or_else(|err| panic!("{written}: {err}"));
        written += 1;
        assert!(written < 1000, "no third segment");
    }
    let warnings = logs.text().matches("cannot sync folders").count();
    assert_eq!(warnings, 1, "{}", logs.text());
    assert!(
        logs.text().contains(&dir.path().display().to_string()),
        "{}",
        logs.text()
    );

    fs.failing.store(true, Ordering::SeqCst);
    let before = segments(dir.path()).len();
    let first = written;
    let mut refused = None;
    for i in first..first + 1000 {
        match write_document(&e, &id_of(i)) {
            Ok(()) => written = i + 1,
            Err(err) => {
                refused = Some(err);
                break;
            }
        }
    }
    assert_eq!(refused, Some(ERR_WRITE_FAILED.to_string()));
    let stopped = segments(dir.path()).len();
    assert!(stopped <= before + 1, "{before} then {stopped}");
    for _ in 0..20 {
        assert!(write_document(&e, &id_of(written)).is_err());
    }
    assert_eq!(segments(dir.path()).len(), stopped);

    fs.failing.store(false, Ordering::SeqCst);
    let deadline = Instant::now() + Duration::from_secs(60);
    while write_document(&e, &id_of(written)).is_err() {
        assert!(Instant::now() < deadline, "no recovery");
        std::thread::sleep(Duration::from_millis(10));
    }
    written += 1;
    close(e);

    let e = engine_on(dir.path(), journal::Mode::Sync, Arc::new(fs.clone()));
    for i in 0..written {
        assert!(body_of(&e, &id_of(i)).is_some(), "write {i} is lost");
    }
    close(e);
    drop(restore);
}

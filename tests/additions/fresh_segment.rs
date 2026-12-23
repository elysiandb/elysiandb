use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use elysiandb::ariane::{
    self, Engine, LOG_FOLDER, MANIFEST_FILE, Manifest, Options, ReplayEvent, ReplayHook, ReplayStep,
};
use elysiandb::cmd;
use elysiandb::durable::{DirEntry, File, Fs, FsError, OpenFlags, OsFs, PREVIOUS_MANIFEST};
use elysiandb::gocompat::json::{self, Map, Value};
use elysiandb::journal;
use elysiandb::log;

use crate::interrupted_start::Watched;
use crate::memfs::{MemFs, new_mem_fs};
use crate::tempdir::TempDir;
use crate::unknown_records::{
    BATCH_HEADER, assert_incomplete, assert_refused, batches, body_of, check, checkpoint, close,
    damage, flush, folder_state, id_of, missing, open, options, put, read, segment, shortened,
    unreached, write,
};

const LSN_JUMP: u64 = 1 << 32;
const ITEMS: &[u8] = b"items";
const DAMAGE: &str = "the log is damaged before its end";
const TORN: &str = "torn batch dropped at the end of the log";
const EMPTY: &str = "the last log file is empty; no recorded write is known to be missing";

pub(crate) fn long(tag: &str) -> String {
    format!("{tag}-{}", "x".repeat(400))
}

pub(crate) fn listed(dir: &Path) -> Vec<u32> {
    let mut out: Vec<u32> = std::fs::read_dir(dir.join(LOG_FOLDER))
        .unwrap_or_else(|err| panic!("cannot list the log: {err}"))
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.strip_suffix(".seg")?.parse().ok())
        .collect();
    out.sort_unstable();
    out
}

fn kept_aside(dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(dir.join(LOG_FOLDER))
        .unwrap_or_else(|err| panic!("cannot list the log: {err}"))
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| name.contains(".damaged"))
        .collect();
    out.sort();
    out
}

fn named(dir: &Path, name: &str) -> PathBuf {
    dir.join(LOG_FOLDER).join(name)
}

fn never_checkpointed() -> String {
    missing(1).replace(" and the last checkpoint needs it", "")
}

pub(crate) fn lacking(id: u32) -> String {
    missing(id).replace(" and the last checkpoint needs it", "")
}

fn only_a_copy(dir: &Path, name: &str) {
    open(dir).abandon();
    assert!(!dir.join(MANIFEST_FILE).exists(), "{name}");
    std::fs::create_dir_all(dir.join(LOG_FOLDER)).unwrap_or_else(|err| panic!("{err}"));
    write(&named(dir, name), b"kept");
}

pub(crate) fn marked(dir: &Path, id: u32) {
    write(&named(dir, &format!("{id:06}.seg.damaged")), b"kept");
}

fn base(dir: &Path) {
    let e = open(dir);
    put(&e, "a", "first");
    put(&e, "b", "first");
    checkpoint(&e);
    put(&e, "c", "logged");
    flush(&e);
    e.abandon();
}

fn torn(dir: &Path) {
    base(dir);
    let n = segment(dir, 1);
    let data = read(&n);
    write(&n, &data[..data.len() - 3]);
}

pub(crate) fn filled(dir: &Path, followers: bool) -> u32 {
    let e = open(dir);
    for i in 0..12 {
        put(&e, &format!("o{i}"), &long("old"));
    }
    checkpoint(&e);
    let hit = *listed(dir).last().unwrap_or(&0);
    assert!(hit >= 2, "one segment only");
    let mut i = 0;
    while followers && *listed(dir).last().unwrap_or(&0) < hit + 2 {
        put(&e, &format!("n{i}"), &long("new"));
        i += 1;
    }
    flush(&e);
    e.abandon();
    hit
}

fn damaged_in_the_middle(dir: &Path) -> (u32, u32) {
    let hit = filled(dir, true) + 1;
    let top = *listed(dir).last().unwrap_or(&0);
    let at = batches(dir, hit)[1].offset;
    damage(&segment(dir, hit), at + BATCH_HEADER + 4);
    (hit, top)
}

fn write_then_restart(dir: &Path, id: &str) {
    let e = open(dir);
    put(&e, id, "changed");
    e.abandon();
    let e = open(dir);
    assert_eq!(body_of(&e, id).as_deref(), Some("changed"), "{id}");
    e.abandon();
}

fn abandoned(dir: &Path) {
    open(dir).abandon();
}

fn delete(e: &Engine, id: &str) {
    e.update(|tx| {
        tx.delete(ITEMS, id.as_bytes());
        Ok(())
    })
    .unwrap_or_else(|err| panic!("the delete of {id} failed: {err}"));
}

pub(crate) fn docs(e: &Engine) -> BTreeMap<Vec<u8>, Map> {
    let mut out = BTreeMap::new();
    e.snapshot(ITEMS).ascend(0, |d| {
        let map = d
            .decode()
            .unwrap_or_else(|err| panic!("a document cannot be read: {err}"));
        out.insert(d.id().into_owned(), map);
        true
    });
    out
}

fn unreadable(e: &Engine, id: &str) -> bool {
    let d = e
        .snapshot(ITEMS)
        .get(id.as_bytes())
        .unwrap_or_else(|| panic!("document {id} is not listed"));
    d.decode().is_err()
}

pub(crate) fn manifest(dir: &Path) -> Manifest {
    ariane::parse_manifest(&read(&dir.join(MANIFEST_FILE))).unwrap_or_else(|err| panic!("{err}"))
}

pub(crate) fn rewrite_manifest(dir: &Path, m: &Manifest) {
    let data = json::marshal(m).unwrap_or_else(|err| panic!("{err}"));
    write(&dir.join(MANIFEST_FILE), &data);
}

pub(crate) fn point_at(dir: &Path, segment_id: u32, offset: usize) {
    let mut m = manifest(dir);
    m.segment = segment_id;
    m.offset = offset as u32;
    rewrite_manifest(dir, &m);
}

fn with_fs(dir: &Path, fs: Arc<dyn Fs>) -> Options {
    Options {
        fs: Some(fs),
        durability: journal::Mode::Sync,
        ..options(dir)
    }
}

fn open_with(dir: &Path, fs: Arc<dyn Fs>) -> Arc<Engine> {
    ariane::open(with_fs(dir, fs)).unwrap_or_else(|err| panic!("cannot open the engine: {err}"))
}

pub(crate) fn open_in(dir: &Path, mem: &MemFs) -> Arc<Engine> {
    open_with(dir, Arc::new(mem.clone()))
}

pub(crate) fn loaded(dir: &Path) -> MemFs {
    let mem = new_mem_fs();
    for (path, (_, data)) in folder_state(dir) {
        let parent = path
            .parent()
            .unwrap_or_else(|| panic!("no parent: {path:?}"));
        mem.mkdir_all(parent, 0o700)
            .unwrap_or_else(|err| panic!("cannot create {parent:?}: {err}"));
        let f = mem
            .open_file(&path, OpenFlags::RDWR | OpenFlags::CREATE, 0o600)
            .unwrap_or_else(|err| panic!("cannot create {path:?}: {err}"));
        let (_, failed) = f.write_at(&data, 0);
        assert!(failed.is_none(), "cannot fill {path:?}");
        f.sync()
            .unwrap_or_else(|err| panic!("cannot sync {path:?}: {err}"));
        mem.sync_dir(parent)
            .unwrap_or_else(|err| panic!("cannot sync {parent:?}: {err}"));
    }
    mem
}

fn size(mem: &MemFs, path: &Path) -> u64 {
    mem.open_file(path, OpenFlags::RDONLY, 0)
        .and_then(|f| f.size())
        .unwrap_or_else(|err| panic!("cannot read the size of {path:?}: {err}"))
}

fn exists(mem: &MemFs, path: &Path) -> bool {
    mem.open_file(path, OpenFlags::RDONLY, 0)
        .and_then(|f| f.size())
        .is_ok()
}

pub(crate) fn stopped(dir: &Path, mem: &MemFs, at: usize) {
    let fs = Watched::new(mem, at);
    if let Ok(e) = ariane::open(with_fs(dir, Arc::new(fs))) {
        e.abandon();
    }
}

pub(crate) fn steps_of_a_start(dir: &Path, mem: &MemFs) -> Vec<String> {
    let fs = Watched::new(mem, 0);
    open_with(dir, Arc::new(fs.clone())).abandon();
    fs.done()
}

struct Refusing {
    inner: Arc<dyn Fs>,
    name: String,
    errno: i32,
    healed: Arc<AtomicBool>,
}

impl Fs for Refusing {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        let refused = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with(&self.name));
        if flags.contains(OpenFlags::CREATE) && refused && !self.healed.load(Ordering::SeqCst) {
            return Err(FsError::new(
                "open",
                path,
                io::Error::from_raw_os_error(self.errno),
            ));
        }
        self.inner.open_file(path, flags, mode)
    }

    fn remove(&self, path: &Path) -> Result<(), FsError> {
        self.inner.remove(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<(), FsError> {
        self.inner.rename(from, to)
    }

    fn read_dir(&self, path: &Path) -> Result<Vec<DirEntry>, FsError> {
        self.inner.read_dir(path)
    }

    fn mkdir_all(&self, path: &Path, mode: u32) -> Result<(), FsError> {
        self.inner.mkdir_all(path, mode)
    }

    fn sync_dir(&self, path: &Path) -> Result<(), FsError> {
        self.inner.sync_dir(path)
    }
}

pub(crate) fn refusing(inner: Arc<dyn Fs>, name: &str, errno: i32) -> Arc<dyn Fs> {
    Arc::new(Refusing {
        inner,
        name: name.to_string(),
        errno,
        healed: Arc::new(AtomicBool::new(false)),
    })
}

struct Lines(Arc<Mutex<Vec<u8>>>);

impl Write for Lines {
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

struct RestoreLog;

impl Drop for RestoreLog {
    fn drop(&mut self) {
        log::set_output(None, false);
        let _ = log::configure(&log::Options::default());
    }
}

pub(crate) fn logged_by_a_start(dir: &Path) -> String {
    logged_by(|| abandoned(dir))
}

pub(crate) fn logged_by(run: impl FnOnce()) -> String {
    let lines = Arc::new(Mutex::new(Vec::new()));
    let restore = RestoreLog;
    let _ = log::configure(&log::Options::default());
    log::set_output(Some(Box::new(Lines(lines.clone()))), false);
    run();
    drop(restore);
    let out = lines.lock().unwrap_or_else(|e| e.into_inner());
    String::from_utf8_lossy(&out).into_owned()
}

fn unrecognised(path: &Path, id: u32) -> String {
    format!(
        "the header of {} is damaged and the file cannot be recognised as segment {id}. Nothing was changed. If this file was moved or replaced, put the original back. Otherwise copy the whole data folder first, then restore a backup into an empty folder, or run `elysiandb repair-log --accept-loss`: it names the files to move out of the log folder before the loss can be accepted",
        path.display()
    )
}

fn move_aside(dir: &Path, to: &Path) -> usize {
    let names = kept_aside(dir);
    for name in &names {
        std::fs::rename(named(dir, name), to.join(name)).unwrap_or_else(|err| panic!("{err}"));
    }
    names.len()
}

#[test]
fn every_stop_during_a_repair_keeps_every_write() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (hit, _) = damaged_in_the_middle(dir.path());
    let base = loaded(dir.path());
    let path = segment(dir.path(), hit);
    let whole = size(&base, &path);

    let copy = base.after_process_crash();
    let e = open_in(dir.path(), &copy);
    let expected = docs(&e);
    e.abandon();
    let total = steps_of_a_start(dir.path(), &base.after_process_crash()).len();

    for first in 1..=total {
        for power in [false, true] {
            let what = format!("step {first}, power loss {power}");
            let mut mem = base.after_process_crash();
            stopped(dir.path(), &mem, first);
            if power {
                mem = mem.after_power_loss();
            }

            let e = open_in(dir.path(), &mem);
            assert!(docs(&e) == expected, "{what}");
            let cut = size(&mem, &path);
            assert!(cut < whole, "{what}: the segment was not cut");
            put(&e, "w1", "changed");
            e.abandon();
            let e = open_in(dir.path(), &mem);
            put(&e, "w2", "changed");
            e.abandon();

            let e = open_in(dir.path(), &mem);
            for id in ["w1", "w2"] {
                assert_eq!(body_of(&e, id).as_deref(), Some("changed"), "{what} {id}");
            }
            assert_eq!(docs(&e).len(), expected.len() + 2, "{what}");
            e.abandon();
            assert_eq!(size(&mem, &path), cut, "{what}: the segment grew");
        }
    }
}

#[test]
fn moved_copies_do_not_change_the_result() {
    let _serial = crate::serial();
    {
        let dir = TempDir::new();
        damaged_in_the_middle(dir.path());
        let e = open(dir.path());
        let expected = docs(&e);
        e.abandon();
        let away = TempDir::new();
        assert!(move_aside(dir.path(), away.path()) > 0);
        let e = open(dir.path());
        assert!(docs(&e) == expected);
        e.abandon();
    }

    let dir = TempDir::new();
    let (hit, _) = damaged_in_the_middle(dir.path());
    let base = loaded(dir.path());

    let e = open(dir.path());
    let expected = docs(&e);
    put(&e, "w0", "changed");
    let written = docs(&e);
    e.abandon();
    let away = TempDir::new();
    assert!(move_aside(dir.path(), away.path()) > 0);
    let e = open(dir.path());
    assert!(docs(&e) == written);
    put(&e, "w1", "changed");
    checkpoint(&e);
    e.abandon();
    let e = open(dir.path());
    assert_eq!(body_of(&e, "w1").as_deref(), Some("changed"));
    assert_eq!(body_of(&e, "o0"), Some(long("old")));
    assert_eq!(docs(&e).len(), written.len() + 1);
    e.abandon();

    let name = journal::segment_name(hit);
    let steps = steps_of_a_start(dir.path(), &base.after_process_crash());
    let cut = steps.iter().position(|s| *s == format!("truncate {name}"));
    let cut = cut.unwrap_or_else(|| panic!("{steps:?}"));
    let synced = steps[cut..]
        .iter()
        .position(|s| *s == format!("sync {name}"));
    let synced = cut + synced.unwrap_or_else(|| panic!("{steps:?}"));

    let mem = base.after_process_crash();
    stopped(dir.path(), &mem, synced + 2);
    let log = dir.path().join(LOG_FOLDER);
    let other = dir.path().join("aside");
    mem.mkdir_all(&other, 0o700)
        .unwrap_or_else(|err| panic!("{err}"));
    let mut moved = 0;
    for path in mem.list(&log).into_iter().map(PathBuf::from) {
        let Some(file) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if file.contains(".damaged") {
            mem.rename(&path, &other.join(file))
                .unwrap_or_else(|err| panic!("{err}"));
            moved += 1;
        }
    }
    assert!(moved > 0, "{steps:?}");
    mem.sync_dir(&log).unwrap_or_else(|err| panic!("{err}"));
    mem.sync_dir(&other).unwrap_or_else(|err| panic!("{err}"));
    let mem = mem.after_power_loss();
    let left = size(&mem, &segment(dir.path(), hit));
    let listing = mem.list(&log);
    match ariane::open(with_fs(dir.path(), Arc::new(mem.clone()))) {
        Ok(e) => {
            e.abandon();
            panic!("the folder opened without the copies");
        }
        Err(err) => assert_eq!(
            err.to_string(),
            format!("cannot replay the log: {}", lacking(hit + 1))
        ),
    }
    assert_eq!(mem.list(&log), listing);
    assert_eq!(size(&mem, &segment(dir.path(), hit)), left);
    for path in mem.list(&other).into_iter().map(PathBuf::from) {
        let Some(file) = path.file_name() else {
            continue;
        };
        mem.rename(&path, &log.join(file))
            .unwrap_or_else(|err| panic!("{err}"));
    }
    mem.sync_dir(&log).unwrap_or_else(|err| panic!("{err}"));
    mem.sync_dir(&other).unwrap_or_else(|err| panic!("{err}"));

    let e = open_in(dir.path(), &mem);
    assert!(docs(&e) == expected);
    put(&e, "w1", "changed");
    e.abandon();
    let e = open_in(dir.path(), &mem);
    assert_eq!(body_of(&e, "w1").as_deref(), Some("changed"));
    assert_eq!(docs(&e).len(), expected.len() + 1);
    e.abandon();
    assert_eq!(size(&mem, &segment(dir.path(), hit)), left);

    let dir = TempDir::new();
    let (hit, _) = damaged_in_the_middle(dir.path());
    let fs = refusing(Arc::new(OsFs), MANIFEST_FILE, libc::ENOSPC);
    let e = open_with(dir.path(), fs);
    put(&e, "w0", "changed");
    e.abandon();
    let fresh = listed(dir.path()).pop().unwrap_or_default();
    let n = segment(dir.path(), fresh);
    let data = read(&n);
    write(&n, &data[..data.len() - 3]);
    let away = TempDir::new();
    assert!(move_aside(dir.path(), away.path()) > 0);
    assert_incomplete(
        dir.path(),
        &lacking(hit + 1),
        "the first write after the repair is cut",
    );
}

fn recorded_behind_a_document(dir: &Path) {
    let e = open(dir);
    put(&e, "a", "one");
    put(&e, "a", "two");
    put(&e, "c", "other");
    checkpoint(&e);
    e.abandon();
    let logged = batches(dir, 1);
    assert_eq!(logged.len(), 3);
    let mut m = manifest(dir);
    let recorded = m.lsn;
    m.lsn = logged[0].lsn;
    m.segment = 1;
    m.offset = logged[2].offset as u32;
    rewrite_manifest(dir, &m);
    let n = segment(dir, 1);
    write(&n, &read(&n)[..logged[2].offset + 5]);
    assert_incomplete(
        dir,
        &unreached(logged[0].lsn, logged[2].lsn),
        "a change behind a document",
    );
    m.lsn = recorded;
    rewrite_manifest(dir, &m);
}

#[test]
fn a_confirmed_change_after_a_repair_is_replayed() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    recorded_behind_a_document(dir.path());

    let e = open(dir.path());
    assert_eq!(body_of(&e, "a").as_deref(), Some("two"));
    put(&e, "a", "three");
    e.abandon();
    let e = open(dir.path());
    assert_eq!(body_of(&e, "a").as_deref(), Some("three"));
    e.abandon();
}

#[test]
fn two_starts_without_a_write_raise_the_recorded_number() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    base(dir.path());
    let mut last = manifest(dir.path()).lsn;
    for round in 0..2 {
        close(open(dir.path()));
        let lsn = manifest(dir.path()).lsn;
        assert!(lsn >= last + LSN_JUMP, "{round}: {last} then {lsn}");
        last = lsn;
    }
}

#[test]
fn a_recorded_place_past_the_end_gives_an_error() {
    let _serial = crate::serial();
    for (case, lost) in [("cut", &["b"][..]), ("emptied", &["a", "b"][..])] {
        let dir = TempDir::new();
        let e = open(dir.path());
        put(&e, "a", "first");
        put(&e, "b", "first");
        checkpoint(&e);
        e.abandon();
        let at = batches(dir.path(), 1)[1].offset;
        let n = segment(dir.path(), 1);
        if case == "cut" {
            point_at(dir.path(), 1, at);
            write(&n, &read(&n)[..at + 5]);
        } else {
            point_at(dir.path(), 1, 16);
            write(&n, &read(&n)[..16]);
        }

        let damaged = read(&n).len();
        let mut left = None;
        for round in 0..2 {
            let e = open(dir.path());
            let size = *left.get_or_insert_with(|| read(&n).len());
            assert!(size <= damaged, "{case}: segment 1 grew");
            for id in lost {
                assert!(unreadable(&e, id), "{case} {round} {id}");
            }
            put(&e, &format!("later{round}"), &long("later"));
            for id in lost {
                assert!(unreadable(&e, id), "{case} {round} {id}");
            }
            e.abandon();
            assert_eq!(read(&n).len(), size, "{case} {round}");
        }
    }
}

#[test]
fn a_number_cited_by_a_key_is_not_reused() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let e = open(dir.path());
    put(&e, "a", "first");
    let mut i = 0;
    while listed(dir.path()).len() < 2 {
        put(&e, &id_of(i), &long("fill"));
        i += 1;
    }
    delete(&e, &id_of(i - 1));
    e.kv_put(b"k", b"", 0).unwrap_or_else(|err| panic!("{err}"));
    checkpoint(&e);
    e.abandon();
    assert_eq!(listed(dir.path()), [1, 2]);
    let m = manifest(dir.path());
    assert!(
        m.live.get(&b"2"[..]).is_none_or(|n| *n <= 0),
        "{:?}",
        m.live
    );
    std::fs::remove_file(segment(dir.path(), 2)).unwrap_or_else(|err| panic!("{err}"));
    let end = read(&segment(dir.path(), 1)).len();
    point_at(dir.path(), 1, end);
    assert_incomplete(dir.path(), &lacking(2), "cited by a key");
    marked(dir.path(), 2);

    let e = open(dir.path());
    assert!(e.kv_get(b"k").is_some());
    put(&e, "later", "changed");
    e.abandon();
    assert_eq!(listed(dir.path()), [1, 3]);
    let e = open(dir.path());
    assert!(e.kv_get(b"k").is_some());
    assert_eq!(body_of(&e, "later").as_deref(), Some("changed"));
    e.abandon();
}

#[test]
fn a_full_disk_at_each_step() {
    let _serial = crate::serial();
    for case in ["inside", "header"] {
        let dir = TempDir::new();
        if case == "inside" {
            damaged_in_the_middle(dir.path());
        } else {
            let hit = filled(dir.path(), true) + 1;
            damage(&segment(dir.path(), hit), 0);
        }
        let base = loaded(dir.path());
        let e = open_in(dir.path(), &base.after_process_crash());
        let expected = docs(&e);
        e.abandon();

        let mut refused = 0;
        let mut opened = 0;
        for room in [0, 8, 15, 16, 32, 128, 512, 1024, 2048, 4096, 1 << 20] {
            let mem = base.after_power_loss();
            mem.set_quota(room);
            match ariane::open(with_fs(dir.path(), Arc::new(mem.clone()))) {
                Ok(e) => {
                    assert!(docs(&e) == expected, "{case} {room}");
                    e.abandon();
                    opened += 1;
                }
                Err(err) => {
                    let err = err.to_string();
                    assert!(
                        err.starts_with("cannot replay the log: "),
                        "{case} {room}: {err}"
                    );
                    refused += 1;
                }
            }
            let mem = mem.after_power_loss();
            let e = open_in(dir.path(), &mem);
            assert!(docs(&e) == expected, "{case} {room}, then with room");
            e.abandon();
        }
        assert!(refused > 0 && opened > 0, "{case}: {refused} {opened}");
    }
}

#[test]
fn a_full_disk_does_not_stop_a_start_without_a_repair() {
    let _serial = crate::serial();
    for case in ["healthy", "unfinished", "empty last file"] {
        let dir = TempDir::new();
        match case {
            "unfinished" => torn(dir.path()),
            _ => base(dir.path()),
        }
        if case == "empty last file" {
            write(&segment(dir.path(), 2), &[]);
        }
        let mem = loaded(dir.path()).after_power_loss();
        mem.set_quota(0);

        let e = open_in(dir.path(), &mem);
        for id in ["a", "b"] {
            assert_eq!(body_of(&e, id).as_deref(), Some("first"), "{case} {id}");
        }
        e.abandon();
    }
}

#[test]
fn a_healthy_folder_starts_after_a_power_loss() {
    let _serial = crate::serial();
    for aside in [None, Some("4294967294.seg.damaged")] {
        for refused in ["000002.seg", "000001.seg.tail.damaged", "4294967295.seg"] {
            let dir = TempDir::new();
            base(dir.path());
            if let Some(name) = aside {
                write(&named(dir.path(), name), b"kept");
            }
            let mem = loaded(dir.path()).after_power_loss();
            let steps = steps_of_a_start(dir.path(), &mem.after_process_crash());
            assert!(
                steps
                    .iter()
                    .all(|s| s.starts_with("sync ") || s.starts_with("sync_dir ")),
                "{steps:?}"
            );
            let fs = refusing(Arc::new(mem.clone()), refused, libc::ENOSPC);

            let e = open_with(dir.path(), fs);
            for id in ["a", "b"] {
                assert_eq!(body_of(&e, id).as_deref(), Some("first"), "{refused} {id}");
            }
            assert_eq!(body_of(&e, "c").as_deref(), Some("logged"), "{refused}");
            e.abandon();
        }
    }
}

#[test]
fn a_failed_checkpoint_after_a_repair() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    damaged_in_the_middle(dir.path());
    let before = read(&dir.path().join(MANIFEST_FILE));

    let e = open_with(
        dir.path(),
        refusing(Arc::new(OsFs), MANIFEST_FILE, libc::ENOSPC),
    );
    let expected = docs(&e);
    put(&e, "later", "changed");
    e.abandon();
    assert!(read(&dir.path().join(MANIFEST_FILE)) == before);
    let aside = kept_aside(dir.path());
    assert!(!aside.is_empty());

    let e = open(dir.path());
    assert_eq!(body_of(&e, "later").as_deref(), Some("changed"));
    assert_eq!(docs(&e).len(), expected.len() + 1);
    e.abandon();
    assert_eq!(kept_aside(dir.path()), aside);
}

#[test]
fn two_repairs_in_a_row_use_new_numbers() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (_, top) = damaged_in_the_middle(dir.path());
    let e = open(dir.path());
    put(&e, "x0", "changed");
    put(&e, "x1", "changed");
    e.abandon();
    let away = TempDir::new();
    move_aside(dir.path(), away.path());
    let second = top + 1;
    let logged = batches(dir.path(), second);
    assert_eq!(logged.len(), 2);
    damage(
        &segment(dir.path(), second),
        logged[0].offset + BATCH_HEADER + 4,
    );

    let e = open(dir.path());
    assert!(body_of(&e, "x0").is_none());
    put(&e, "later", "changed");
    e.abandon();
    assert_eq!(listed(dir.path()).last(), Some(&(second + 1)));
    let copy = format!("{}.tail.damaged", journal::segment_name(second));
    assert!(named(dir.path(), &copy).exists());
    let e = open(dir.path());
    assert_eq!(body_of(&e, "later").as_deref(), Some("changed"));
    e.abandon();
}

#[test]
fn an_empty_last_segment_is_never_renamed() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (_, top) = damaged_in_the_middle(dir.path());
    abandoned(dir.path());
    let ids = listed(dir.path());
    assert_eq!(ids.last(), Some(&(top + 1)));
    let aside = kept_aside(dir.path());

    let text = logged_by_a_start(dir.path());
    assert!(!text.contains(DAMAGE), "{text}");
    assert!(!text.contains(EMPTY), "{text}");
    assert!(!text.contains(TORN), "{text}");
    assert_eq!(listed(dir.path()), ids);
    assert_eq!(kept_aside(dir.path()), aside);

    let dir = TempDir::new();
    let (_, top) = damaged_in_the_middle(dir.path());
    write(&segment(dir.path(), top + 1), &[]);
    let text = logged_by_a_start(dir.path());
    assert!(!text.contains(EMPTY), "{text}");
    assert_eq!(listed(dir.path()).last(), Some(&(top + 1)));
    assert!(read(&segment(dir.path(), top + 1)).len() >= 16);
    let name = format!("{}.damaged", journal::segment_name(top + 1));
    assert!(!named(dir.path(), &name).exists());
}

#[test]
fn an_empty_last_file_is_reported() {
    let _serial = crate::serial();
    for (case, tail, empty, torn_line) in [
        ("no bytes", &[][..], true, false),
        ("short zeros", &[0; 5][..], true, false),
        ("long zeros", &[0; 64][..], true, false),
        ("part of a header", &b"ELSEG"[..], false, true),
    ] {
        let dir = TempDir::new();
        base(dir.path());
        write(&segment(dir.path(), 2), tail);

        let text = logged_by_a_start(dir.path());
        assert_eq!(text.contains(EMPTY), empty, "{case}: {text}");
        assert_eq!(text.contains("segment=2"), empty, "{case}: {text}");
        assert_eq!(text.contains(TORN), torn_line, "{case}: {text}");
        write_then_restart(dir.path(), "later");
        assert_eq!(listed(dir.path()), [1, 2], "{case}");
    }
}

#[test]
fn a_recorded_segment_is_not_reused_after_it_is_shortened() {
    let _serial = crate::serial();
    for case in ["no bytes", "header", "short zeros", "zeros"] {
        let dir = TempDir::new();
        let e = open(dir.path());
        put(&e, "a", "first");
        delete(&e, "a");
        checkpoint(&e);
        e.abandon();
        let m = manifest(dir.path());
        assert_eq!(m.segment, 1);
        assert!(m.offset > 16, "{}", m.offset);
        assert!(
            m.live.get(&b"1"[..]).is_none_or(|n| *n <= 0),
            "{:?}",
            m.live
        );
        let n = segment(dir.path(), 1);
        let data = read(&n);
        let header = data[..16].to_vec();
        let left = match case {
            "no bytes" => Vec::new(),
            "header" => header,
            "short zeros" => vec![0; 16],
            _ => vec![0; data.len()],
        };
        write(&n, &left);
        if case == "zeros" {
            assert_incomplete(dir.path(), &unrecognised(&n, 1), case);
            continue;
        }
        assert_incomplete(dir.path(), &shortened(1), case);
        marked(dir.path(), 1);
        assert_incomplete(dir.path(), &shortened(1), case);
        if case != "header" {
            continue;
        }
        std::fs::remove_file(&n).unwrap_or_else(|err| panic!("{err}"));

        for (round, id) in [(0u32, "w1"), (1, "w2")] {
            let fs = refusing(Arc::new(OsFs), MANIFEST_FILE, libc::ENOSPC);
            let lines = Arc::new(Mutex::new(Vec::new()));
            let restore = RestoreLog;
            let _ = log::configure(&log::Options::default());
            log::set_output(Some(Box::new(Lines(lines.clone()))), false);
            let e = open_with(dir.path(), fs);
            drop(restore);
            let text = lines.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let text = String::from_utf8_lossy(&text).into_owned();
            assert!(!text.contains(EMPTY), "{case} {round}: {text}");
            if round > 0 {
                assert_eq!(body_of(&e, "w1").as_deref(), Some("changed"), "{case}");
            }
            put(&e, id, "changed");
            e.abandon();
            assert!(!n.exists(), "{case} {round}");
            assert_eq!(manifest(dir.path()).segment, 1, "{case} {round}");
            assert!(listed(dir.path()).contains(&(2 + round)), "{case} {round}");
        }

        let e = open(dir.path());
        for id in ["w1", "w2"] {
            assert_eq!(body_of(&e, id).as_deref(), Some("changed"), "{case} {id}");
        }
        e.abandon();
    }
}

#[test]
fn a_failed_checkpoint_is_tried_again_without_a_write() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let e = open(dir.path());
    put(&e, "a", "first");
    delete(&e, "a");
    checkpoint(&e);
    e.abandon();
    let n = segment(dir.path(), 1);
    write(&n, &read(&n)[..16]);
    assert_incomplete(dir.path(), &shortened(1), "cut to its header");
    marked(dir.path(), 1);
    assert_incomplete(dir.path(), &shortened(1), "cut to its header, with a copy");
    std::fs::remove_file(&n).unwrap_or_else(|err| panic!("{err}"));

    let healed = Arc::new(AtomicBool::new(false));
    let fs = Arc::new(Refusing {
        inner: Arc::new(OsFs),
        name: MANIFEST_FILE.to_string(),
        errno: libc::ENOSPC,
        healed: healed.clone(),
    });
    let e = ariane::open(Options {
        background: true,
        ..with_fs(dir.path(), fs)
    })
    .unwrap_or_else(|err| panic!("cannot open the engine: {err}"));
    assert_eq!(manifest(dir.path()).segment, 1);
    assert_eq!(e.log_since_checkpoint(), 0);
    assert!(!e.checkpoints_stopped());

    healed.store(true, Ordering::SeqCst);
    let deadline = Instant::now() + Duration::from_secs(30);
    while manifest(dir.path()).segment != 2 {
        assert!(Instant::now() < deadline, "no checkpoint was tried again");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(e.log_since_checkpoint(), 0);
    e.abandon();
}

#[test]
fn an_unfinished_first_batch_keeps_every_later_write() {
    let _serial = crate::serial();
    for cited in [false, true] {
        let dir = TempDir::new();
        let e = open(dir.path());
        put(&e, "a", "first");
        if cited {
            checkpoint(&e);
        }
        flush(&e);
        e.abandon();
        if cited {
            point_at(dir.path(), 1, 16);
        }
        let n = segment(dir.path(), 1);
        write(&n, &read(&n)[..26]);

        let e = open(dir.path());
        if cited {
            assert_eq!(manifest(dir.path()).segment, 2);
        }
        put(&e, "b", "changed");
        e.abandon();
        assert_eq!(read(&n).len(), 16, "{cited}");

        let e = open(dir.path());
        assert_eq!(body_of(&e, "b").as_deref(), Some("changed"), "{cited}");
        e.abandon();
        assert!(kept_aside(dir.path()).is_empty(), "{cited}");
        assert_eq!(listed(dir.path()), [1, 2], "{cited}");
        if cited {
            assert_eq!(manifest(dir.path()).segment, 2);
        }
        write_then_restart(dir.path(), "later");
        assert_eq!(read(&n).len(), 16, "{cited}");
    }
}

#[test]
fn ten_stops_leave_one_new_segment() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (_, top) = damaged_in_the_middle(dir.path());
    abandoned(dir.path());
    let ids = listed(dir.path());
    assert_eq!(ids.last(), Some(&(top + 1)));

    for i in 0..10 {
        abandoned(dir.path());
        assert_eq!(listed(dir.path()), ids, "{i}");
    }
}

#[test]
fn a_large_gap_in_the_numbers_does_not_block_writes() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    base(dir.path());
    write(&named(dir.path(), "1000001.seg.damaged"), b"kept");

    let opts = Options {
        max_log_bytes: 512 << 20,
        ..options(dir.path())
    };
    let e = ariane::open(opts).unwrap_or_else(|err| panic!("cannot open the engine: {err}"));
    for i in 0..30 {
        put(&e, &id_of(i), &long("after"));
    }
    let since = e.log_since_checkpoint();
    assert!(since > 0 && since < 1 << 20, "{since}");
    e.abandon();
    assert!(listed(dir.path()).contains(&1_000_002));
}

#[test]
fn an_unfinished_last_batch_forces_no_checkpoint() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    torn(dir.path());
    let before = read(&dir.path().join(MANIFEST_FILE));

    abandoned(dir.path());
    assert!(read(&dir.path().join(MANIFEST_FILE)) == before);
}

#[test]
fn an_unused_folder_starts_at_segment_one() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    close(open(dir.path()));
    close(open(dir.path()));

    write_then_restart(dir.path(), "a");
    assert_eq!(listed(dir.path()), [1]);
}

#[test]
fn a_check_accepts_an_empty_last_segment() {
    let _serial = crate::serial();
    for tail in [&[][..], &[0; 64], &b"ELSEG"[..]] {
        let dir = TempDir::new();
        torn(dir.path());
        write(&segment(dir.path(), 2), tail);
        let before = folder_state(dir.path());

        let (code, text) = check(dir.path());
        assert_eq!(code, cmd::EXIT_DONE, "{tail:?}: {text}");
        assert!(folder_state(dir.path()) == before, "{tail:?}");
    }
}

#[test]
fn a_new_segment_is_used_after_each_start() {
    let _serial = crate::serial();
    for mode in [
        journal::Mode::Background,
        journal::Mode::Write,
        journal::Mode::Sync,
    ] {
        let dir = TempDir::new();
        for round in 1..=4u32 {
            let opts = Options {
                durability: mode,
                ..options(dir.path())
            };
            let e = ariane::open(opts).unwrap_or_else(|err| panic!("{err}"));
            for earlier in 1..round {
                assert!(body_of(&e, &format!("h{earlier}")).is_some(), "{mode:?}");
            }
            put(&e, &format!("h{round}"), "healthy");
            flush(&e);
            e.abandon();
            assert_eq!(
                listed(dir.path()),
                (1..=round).collect::<Vec<_>>(),
                "{mode:?}"
            );
        }
    }
}

#[test]
fn an_empty_segment_does_not_hide_later_writes() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let hit = filled(dir.path(), true) + 1;
    let top = *listed(dir.path()).last().unwrap_or(&0);
    write(&segment(dir.path(), hit), &[]);

    write_then_restart(dir.path(), "later");
    write_then_restart(dir.path(), "again");
    let e = open(dir.path());
    assert_eq!(body_of(&e, "later").as_deref(), Some("changed"));
    e.abandon();
    assert_eq!(read(&segment(dir.path(), hit)).len(), 16);
    assert!(listed(dir.path()).contains(&(top + 1)));
}

#[test]
fn changes_after_a_short_segment_are_kept() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    base(dir.path());
    let n = segment(dir.path(), 1);
    write(&n, &read(&n)[..40]);
    assert_incomplete(dir.path(), &shortened(1), "cut to 40 bytes");
    point_at(dir.path(), 1, 16);

    write_then_restart(dir.path(), "a");
    assert_eq!(listed(dir.path()), [1, 2]);
}

#[test]
fn a_short_recorded_segment() {
    let _serial = crate::serial();
    for size in [0usize, 5, 40] {
        for followers in [false, true] {
            let what = format!("{size} bytes, followers {followers}");
            let dir = TempDir::new();
            let hit = filled(dir.path(), followers);
            let top = *listed(dir.path()).last().unwrap_or(&0);
            let n = segment(dir.path(), hit);
            let header = read(&n)[..16].to_vec();
            write(&n, &read(&n)[..size]);
            assert_incomplete(dir.path(), &shortened(hit), &what);
            marked(dir.path(), hit);
            assert_incomplete(dir.path(), &shortened(hit), &what);
            if size < 16 {
                point_at(dir.path(), hit, 16);
                assert_incomplete(dir.path(), &unrecognised(&n, hit), &what);
                continue;
            }
            write(&n, &header);
            let left = read(&n);
            point_at(dir.path(), hit, 16);

            let e = open(dir.path());
            assert_eq!(listed(dir.path()).last(), Some(&(top + 1)), "{what}");
            put(&e, "later", "changed");
            e.abandon();
            let e = open(dir.path());
            assert_eq!(body_of(&e, "later").as_deref(), Some("changed"), "{what}");
            if followers {
                assert!(body_of(&e, "n10").is_some(), "{what}");
            }
            e.abandon();
            assert!(read(&n) == left, "{what}: the short segment changed");
            assert_eq!(listed(dir.path()).last(), Some(&(top + 1)), "{what}");
        }
    }
}

#[test]
fn changes_after_a_missing_segment_are_kept() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let hit = filled(dir.path(), false);
    let first = read(&segment(dir.path(), 1));
    std::fs::remove_file(segment(dir.path(), hit)).unwrap_or_else(|err| panic!("{err}"));
    assert_incomplete(dir.path(), &missing(hit), "the checkpoint segment");
    point_at(dir.path(), hit, 16);
    assert_incomplete(dir.path(), &lacking(hit), "cited at its first place");
    marked(dir.path(), hit);

    write_then_restart(dir.path(), "later");
    write_then_restart(dir.path(), "again");
    assert!(read(&segment(dir.path(), 1)) == first, "segment 1 changed");
    assert!(listed(dir.path()).contains(&(hit + 1)));
}

#[test]
fn an_empty_log_folder_starts_a_new_segment() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    base(dir.path());
    std::fs::remove_file(segment(dir.path(), 1)).unwrap_or_else(|err| panic!("{err}"));
    assert_incomplete(dir.path(), &missing(1), "an empty log folder");
    point_at(dir.path(), 1, 16);
    assert_incomplete(dir.path(), &lacking(1), "cited at its first place");
    marked(dir.path(), 1);

    let e = open(dir.path());
    assert_eq!(listed(dir.path()), [2]);
    put(&e, "later", "changed");
    e.abandon();
    let e = open(dir.path());
    assert_eq!(body_of(&e, "later").as_deref(), Some("changed"));
    e.abandon();
}

#[test]
fn a_missing_segment_followed_by_others() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let hit = filled(dir.path(), true);
    let top = *listed(dir.path()).last().unwrap_or(&0);
    let last = read(&segment(dir.path(), top));
    std::fs::remove_file(segment(dir.path(), hit)).unwrap_or_else(|err| panic!("{err}"));
    assert_incomplete(dir.path(), &missing(hit), "followers");
    point_at(dir.path(), hit, 16);
    assert_incomplete(dir.path(), &lacking(hit), "cited before the followers");
    marked(dir.path(), hit);

    let e = open(dir.path());
    assert!(
        body_of(&e, "n10").is_some(),
        "the followers were not replayed"
    );
    put(&e, "later", "changed");
    e.abandon();
    assert!(
        read(&segment(dir.path(), top)) == last,
        "segment {top} grew"
    );
    assert!(listed(dir.path()).contains(&(top + 1)));
}

#[test]
fn the_new_segment_is_above_every_known_one() {
    let _serial = crate::serial();
    for (name, lost, wanted) in [
        ("000040.seg.damaged", true, 41),
        ("2000000.seg.damaged", true, 2_000_001),
        ("3000000.seg.tail.damaged", true, 3_000_001),
        ("000001.seg.tail.damaged", true, 2),
        ("000001.seg.damaged", true, 2),
        ("000040.seg.damaged.2", false, 41),
        ("000040.seg.tail.damaged.2", false, 41),
        ("000040.seg.damaged.tmp", false, 2),
    ] {
        let dir = TempDir::new();
        base(dir.path());
        if lost {
            std::fs::remove_file(segment(dir.path(), 1)).unwrap_or_else(|err| panic!("{err}"));
        }
        write(&named(dir.path(), name), b"kept");
        if lost && name != "000001.seg.damaged" {
            assert_incomplete(dir.path(), &missing(1), name);
            point_at(dir.path(), 1, 16);
            assert_incomplete(dir.path(), &lacking(1), name);
            marked(dir.path(), 1);
        }

        write_then_restart(dir.path(), "later");
        assert_eq!(listed(dir.path()).last(), Some(&wanted), "{name}");
        if !name.ends_with(".tmp") {
            assert_eq!(read(&named(dir.path(), name)), b"kept", "{name}");
        }
    }
}

#[test]
fn a_set_aside_segment_between_older_ones_is_not_reused() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let hit = filled(dir.path(), false);
    let n = segment(dir.path(), hit);
    let aside = named(dir.path(), &format!("{hit:06}.seg.damaged"));
    std::fs::rename(&n, &aside).unwrap_or_else(|err| panic!("{err}"));

    write_then_restart(dir.path(), "later");
    assert!(listed(dir.path()).contains(&(hit + 1)));
    assert!(!n.exists());
}

#[test]
fn a_number_past_the_limit_refuses_the_start() {
    let _serial = crate::serial();
    for name in ["4294967295.seg.damaged", "4294967295.seg.tail.damaged"] {
        let dir = TempDir::new();
        base(dir.path());
        std::fs::remove_file(segment(dir.path(), 1)).unwrap_or_else(|err| panic!("{err}"));
        write(&named(dir.path(), name), b"kept");

        assert_refused(
            dir.path(),
            "log segment 4294967295 already holds data",
            name,
        );
        assert_eq!(listed(dir.path()), Vec::<u32>::new(), "{name}");
    }
}

#[test]
fn the_last_number_is_not_wrapped_by_a_rotation() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    base(dir.path());
    write(&named(dir.path(), "4294967294.seg.damaged"), b"kept");

    let e = open(dir.path());
    let mut refused = false;
    for i in 0..100 {
        let id = format!("m{i}");
        let doc = Map::from([
            ("id".to_string(), Value::String(id.clone())),
            ("body".to_string(), Value::String(long("last"))),
        ]);
        if e.update(|tx| tx.put(ITEMS, id.as_bytes(), &doc)).is_err() {
            refused = true;
            break;
        }
    }
    e.abandon();
    assert!(refused, "the log went on past the last number");
    assert_eq!(listed(dir.path()), [1, u32::MAX]);
    assert_refused(
        dir.path(),
        "log segment 4294967295 already holds data",
        "the last number holds data",
    );
}

#[test]
fn a_cut_end_starts_a_new_segment_at_the_first_write() {
    let _serial = crate::serial();
    for (aside, wanted) in [(false, 2), (true, 3)] {
        let dir = TempDir::new();
        torn(dir.path());
        if aside {
            write(&named(dir.path(), "000002.seg.damaged"), b"kept");
        }
        let lsn = batches(dir.path(), 1).iter().map(|b| b.lsn).max();

        let e = open(dir.path());
        assert_eq!(listed(dir.path()), [1], "{aside}");
        let cut = read(&segment(dir.path(), 1));
        put(&e, "later", "changed");
        e.abandon();
        assert_eq!(listed(dir.path()), [1, wanted]);
        assert!(read(&segment(dir.path(), 1)) == cut, "segment 1 grew");
        assert!(batches(dir.path(), wanted)[0].lsn >= lsn.unwrap_or(0) + LSN_JUMP);

        let e = open(dir.path());
        assert_eq!(body_of(&e, "later").as_deref(), Some("changed"));
        e.abandon();
    }
}

#[test]
fn a_cut_end_then_a_checkpoint_and_two_stops_keep_every_write() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    torn(dir.path());

    let e = open(dir.path());
    checkpoint(&e);
    e.abandon();
    write_then_restart(dir.path(), "later");
    let e = open(dir.path());
    for id in ["a", "b"] {
        assert_eq!(body_of(&e, id).as_deref(), Some("first"), "{id}");
    }
    assert_eq!(body_of(&e, "later").as_deref(), Some("changed"));
    e.abandon();
}

#[test]
fn damage_before_the_end_starts_a_new_segment_at_once() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (_, top) = damaged_in_the_middle(dir.path());

    let e = open(dir.path());
    assert_eq!(listed(dir.path()).last(), Some(&(top + 1)));
    put(&e, "later", "changed");
    e.abandon();
    let e = open(dir.path());
    assert_eq!(body_of(&e, "later").as_deref(), Some("changed"));
    e.abandon();
}

#[test]
fn several_stops_before_a_checkpoint() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    base(dir.path());
    std::fs::remove_file(segment(dir.path(), 1)).unwrap_or_else(|err| panic!("{err}"));
    assert_incomplete(dir.path(), &missing(1), "before the first stop");
    point_at(dir.path(), 1, 16);
    assert_incomplete(dir.path(), &lacking(1), "cited at its first place");
    marked(dir.path(), 1);

    for i in 0..3 {
        write_then_restart(dir.path(), &format!("s{i}"));
    }
    let e = open(dir.path());
    for i in 0..3 {
        assert_eq!(body_of(&e, &format!("s{i}")).as_deref(), Some("changed"));
    }
    e.abandon();
    assert_eq!(listed(dir.path()), [2, 3, 4]);
}

#[test]
fn a_check_creates_nothing() {
    let _serial = crate::serial();
    for case in ["missing", "short", "cut"] {
        let dir = TempDir::new();
        torn(dir.path());
        let n = segment(dir.path(), 1);
        match case {
            "missing" => std::fs::remove_file(&n).unwrap_or_else(|err| panic!("{err}")),
            "short" => write(&n, &read(&n)[..40]),
            _ => {}
        }
        let before = folder_state(dir.path());

        check(dir.path());
        assert!(folder_state(dir.path()) == before, "{case}");
    }
}

#[test]
fn an_unused_folder_is_unchanged() {
    let _serial = crate::serial();
    for content in [None, Some(0), Some(5), Some(16)] {
        let dir = TempDir::new();
        close(open(dir.path()));
        if let Some(size) = content {
            write(&segment(dir.path(), 1), &vec![0; size]);
        }

        write_then_restart(dir.path(), "a");
        assert_eq!(listed(dir.path()), [1], "{content:?}");
    }
}

#[test]
fn an_unfinished_last_segment_is_unchanged() {
    let _serial = crate::serial();
    for tail in [&[][..], &[0; 16], &[0; 64], &b"ELSEG"[..]] {
        let dir = TempDir::new();
        base(dir.path());
        write(&segment(dir.path(), 2), tail);

        write_then_restart(dir.path(), "later");
        assert_eq!(listed(dir.path()), [1, 2], "{tail:?}");
    }
}

#[test]
fn a_folder_without_a_checkpoint_never_goes_back_to_segment_one() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    only_a_copy(dir.path(), "000003.seg.damaged");
    assert_incomplete(dir.path(), &never_checkpointed(), "a copy of segment 3");

    let dir = TempDir::new();
    only_a_copy(dir.path(), "000001.seg.damaged");
    write_then_restart(dir.path(), "a");
    assert_eq!(listed(dir.path()), [2]);
}

#[test]
fn a_copy_of_another_segment_does_not_explain_a_missing_segment_one() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let e = open(dir.path());
    let mut i = 0;
    while !listed(dir.path()).contains(&3) {
        put(&e, &id_of(i), &long("logged"));
        i += 1;
    }
    flush(&e);
    e.abandon();
    assert!(!dir.path().join(MANIFEST_FILE).exists());
    for id in [1, 2] {
        std::fs::remove_file(segment(dir.path(), id)).unwrap_or_else(|err| panic!("{err}"));
    }
    write(&named(dir.path(), "000002.seg.damaged"), b"kept");

    assert_incomplete(
        dir.path(),
        &never_checkpointed(),
        "segment 3 and a copy of 2",
    );
}

#[test]
fn a_folder_of_copies_starts_again_after_a_failed_checkpoint() {
    let _serial = crate::serial();
    for name in ["000003.seg.damaged", "000003.seg.tail.damaged"] {
        let dir = TempDir::new();
        only_a_copy(dir.path(), name);
        assert_incomplete(dir.path(), &never_checkpointed(), name);
    }

    let name = "000001.seg.damaged";
    let dir = TempDir::new();
    only_a_copy(dir.path(), name);

    let base = loaded(dir.path());
    let steps = steps_of_a_start(dir.path(), &base.after_process_crash()).len();
    assert!(steps > 0, "{name}");
    for at in 1..=steps {
        for power in [false, true] {
            let mut mem = base.after_process_crash();
            stopped(dir.path(), &mem, at);
            if power {
                mem = mem.after_power_loss();
            }
            still_kept(dir.path(), &mem, &format!("{name} {at} {power}"));
        }
    }

    for id in ["w1", "w2"] {
        let fs = refusing(Arc::new(OsFs), MANIFEST_FILE, libc::ENOSPC);
        let e = open_with(dir.path(), fs);
        put(&e, id, "changed");
        e.abandon();
        assert!(!dir.path().join(MANIFEST_FILE).exists(), "{name} {id}");
    }
    assert!(!segment(dir.path(), 1).exists(), "{name}");

    let e = open(dir.path());
    for id in ["w1", "w2"] {
        assert_eq!(body_of(&e, id).as_deref(), Some("changed"), "{name} {id}");
    }
    e.abandon();
}

fn lost_in_memory(dir: &Path) -> MemFs {
    let mem = new_mem_fs();
    mem.mkdir_all(&dir.join(LOG_FOLDER), 0o700)
        .unwrap_or_else(|err| panic!("{err}"));
    let e = open_in(dir, &mem);
    put(&e, "a", "first");
    checkpoint(&e);
    e.abandon();
    mem.remove(&segment(dir, 1))
        .unwrap_or_else(|err| panic!("{err}"));
    let kept = mem
        .open_file(
            &named(dir, "000001.seg.damaged"),
            OpenFlags::RDWR | OpenFlags::CREATE,
            0o600,
        )
        .unwrap_or_else(|err| panic!("{err}"));
    assert!(kept.write_at(b"kept", 0).1.is_none());
    kept.sync().unwrap_or_else(|err| panic!("{err}"));
    mem.sync_dir(&dir.join(LOG_FOLDER))
        .unwrap_or_else(|err| panic!("{err}"));
    mem.after_process_crash()
}

fn still_kept(dir: &Path, mem: &MemFs, what: &str) {
    let e = open_in(dir, mem);
    put(&e, "later", "changed");
    e.abandon();
    let mem = mem.after_power_loss();
    let e = open_in(dir, &mem);
    assert_eq!(body_of(&e, "later").as_deref(), Some("changed"), "{what}");
    e.abandon();
    assert!(!exists(&mem, &segment(dir, 1)), "{what}: segment 1 is back");
}

#[test]
fn every_stop_while_the_segment_is_created() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let base = lost_in_memory(dir.path());
    let steps = steps_of_a_start(dir.path(), &base.after_process_crash());
    let created = format!("create {}", journal::segment_name(2));
    assert!(steps.contains(&created), "{steps:?}");

    for first in 1..=steps.len() {
        for second in [0, first] {
            for power in [false, true] {
                let mut mem = base.after_process_crash();
                for at in [first, second] {
                    if at == 0 {
                        continue;
                    }
                    stopped(dir.path(), &mem, at);
                    if power {
                        mem = mem.after_power_loss();
                    }
                }
                still_kept(dir.path(), &mem, &format!("{first} {second} {power}"));
            }
        }
    }
}

#[test]
fn a_failed_creation_refuses_the_start() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let base = lost_in_memory(dir.path());
    let steps = steps_of_a_start(dir.path(), &base.after_process_crash());
    let created = format!("create {}", journal::segment_name(2));
    let from = steps.iter().position(|s| *s == created);
    let from = from.unwrap_or_else(|| panic!("{steps:?}"));
    let to = steps[from..]
        .iter()
        .position(|s| *s == format!("sync_dir {LOG_FOLDER}"));
    let to = from + to.unwrap_or_else(|| panic!("{steps:?}"));

    for at in from + 1..=to + 1 {
        let mem = base.after_process_crash();
        let fs = Watched::failing(&mem, at);
        let what = &steps[at - 1];
        let refused = match ariane::open(with_fs(dir.path(), Arc::new(fs))) {
            Ok(e) => {
                e.abandon();
                panic!("{what}: the folder opened");
            }
            Err(err) => err.to_string(),
        };
        assert!(
            refused.starts_with("cannot replay the log: cannot create log segment 2 at "),
            "{what}: {refused}"
        );
        still_kept(dir.path(), &mem, what);
    }
}

#[test]
fn a_refused_new_segment_leaves_the_log_unchanged() {
    let _serial = crate::serial();
    for (errno, cause) in [
        (libc::ENOSPC, "No space left on device (os error 28)"),
        (libc::EACCES, "Permission denied (os error 13)"),
    ] {
        let dir = TempDir::new();
        let (hit, top) = damaged_in_the_middle(dir.path());
        let next = top + 1;
        let log_folder = dir.path().join(LOG_FOLDER);
        let new = segment(dir.path(), next);
        let advice = format!(
            "free some disk space in {} or check its permissions, then start again",
            log_folder.display()
        );
        let before = read(&segment(dir.path(), hit));
        let ids = listed(dir.path());

        let fs = refusing(Arc::new(OsFs), &journal::segment_name(next), errno);
        let refused = match ariane::open(with_fs(dir.path(), fs)) {
            Ok(e) => {
                e.abandon();
                panic!("the folder opened without its new segment");
            }
            Err(err) => err.to_string(),
        };

        assert_eq!(
            refused,
            format!(
                "cannot replay the log: cannot create log segment {next} at {} (16 bytes needed): open {}: {cause}; the log was not changed, {advice}",
                new.display(),
                new.display()
            )
        );
        assert!(read(&segment(dir.path(), hit)) == before);
        assert_eq!(listed(dir.path()), ids);
        write_then_restart(dir.path(), "later");
        assert_eq!(listed(dir.path()).last(), Some(&next));
    }
}

#[test]
fn the_lsn_jump_survives_a_stop_without_a_write() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (_, top) = damaged_in_the_middle(dir.path());

    abandoned(dir.path());
    let e = open(dir.path());
    put(&e, "later", "changed");
    e.abandon();
    assert_eq!(listed(dir.path()).last(), Some(&(top + 1)));
    assert!(batches(dir.path(), top + 1)[0].lsn >= LSN_JUMP);
    let e = open(dir.path());
    assert_eq!(body_of(&e, "later").as_deref(), Some("changed"));
    e.abandon();
}

#[test]
fn two_starts_without_a_write_end_the_same() {
    let _serial = crate::serial();
    for case in ["missing", "set aside"] {
        let dir = TempDir::new();
        let hit = filled(dir.path(), true);
        let n = segment(dir.path(), hit);
        match case {
            "missing" => {
                std::fs::remove_file(&n).unwrap_or_else(|err| panic!("{err}"));
                assert_incomplete(dir.path(), &missing(hit), case);
                point_at(dir.path(), hit, 16);
                assert_incomplete(dir.path(), &lacking(hit), case);
                marked(dir.path(), hit);
            }
            _ => std::fs::rename(&n, named(dir.path(), &format!("{hit:06}.seg.damaged")))
                .unwrap_or_else(|err| panic!("{err}")),
        }

        abandoned(dir.path());
        let ids = listed(dir.path());
        for _ in 0..2 {
            abandoned(dir.path());
            assert_eq!(listed(dir.path()), ids, "{case}");
        }
        let top = *ids.last().unwrap_or(&0);
        let e = open(dir.path());
        put(&e, "later", "changed");
        e.abandon();
        assert_eq!(listed(dir.path()), ids, "{case}");
        assert!(batches(dir.path(), top)[0].lsn >= LSN_JUMP, "{case}");
    }
}

#[test]
fn an_emptied_checkpoint_segment_that_is_still_cited_is_not_written_again() {
    let _serial = crate::serial();
    for size in [0usize, 16] {
        let dir = TempDir::new();
        base(dir.path());
        let n = segment(dir.path(), 1);
        point_at(dir.path(), 1, 16);
        write(&n, &vec![0; size]);

        assert_incomplete(dir.path(), &unrecognised(&n, 1), &format!("{size} bytes"));
    }
}

#[test]
fn a_zeroed_last_segment_that_is_cited_is_not_written_again() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let hit = filled(dir.path(), false);
    let before = read(&segment(dir.path(), hit - 1)).len();
    point_at(dir.path(), hit - 1, before);
    let n = segment(dir.path(), hit);
    let size = read(&n).len();
    write(&n, &vec![0; size]);

    assert_incomplete(dir.path(), &unrecognised(&n, hit), "zeros");
}

#[test]
fn a_change_after_each_stopped_start_is_replayed() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    recorded_behind_a_document(dir.path());
    let base = loaded(dir.path());
    let total = steps_of_a_start(dir.path(), &base.after_process_crash()).len();
    assert!(total > 0);

    for at in 1..=total + 1 {
        for power in [false, true] {
            let what = format!("step {at}, power loss {power}");
            let mut mem = base.after_process_crash();
            stopped(dir.path(), &mem, at);
            if power {
                mem = mem.after_power_loss();
            }

            let e = open_in(dir.path(), &mem);
            assert_eq!(body_of(&e, "a").as_deref(), Some("two"), "{what}");
            put(&e, "a", "three");
            e.abandon();
            if power {
                mem = mem.after_power_loss();
            }

            let e = open_in(dir.path(), &mem);
            assert_eq!(body_of(&e, "a").as_deref(), Some("three"), "{what}");
            e.abandon();
        }
    }
}

fn seen(e: &Engine) -> BTreeMap<Vec<u8>, Option<Map>> {
    let mut out = BTreeMap::new();
    e.snapshot(ITEMS).ascend(0, |d| {
        out.insert(d.id().into_owned(), d.decode().ok());
        true
    });
    out
}

fn open_and_tell_the_checkpoint(dir: &Path) -> (Arc<Engine>, bool) {
    let previous = Arc::new(AtomicBool::new(false));
    let flag = previous.clone();
    let hook: ReplayHook = Arc::new(move |event: ReplayEvent<'_>| {
        if matches!(event, ReplayEvent::PreviousCheckpoint) {
            flag.store(true, Ordering::SeqCst);
        }
        ReplayStep::Apply
    });
    let opts = Options {
        on_replay_batch: Some(hook),
        ..options(dir)
    };
    let e = ariane::open(opts).unwrap_or_else(|err| panic!("cannot open the engine: {err}"));
    (e, previous.load(Ordering::SeqCst))
}

#[test]
fn a_fallback_after_a_repair_keeps_every_write() {
    let _serial = crate::serial();
    for (case, followers) in [
        ("middle", true),
        ("unfinished", false),
        ("set aside", false),
        ("set aside", true),
    ] {
        let what = format!("{case}, followers {followers}");
        let dir = TempDir::new();
        let path = dir.path();
        let mut set_aside = None;
        match case {
            "middle" => {
                damaged_in_the_middle(path);
            }
            "unfinished" => torn(path),
            _ => {
                let hit = filled(path, followers);
                let n = segment(path, hit);
                let size = batches(path, hit)[1].offset + 5;
                write(&n, &read(&n)[..size]);
                assert_incomplete(path, &shortened(hit), &what);
                std::fs::rename(&n, named(path, &format!("{hit:06}.seg.damaged")))
                    .unwrap_or_else(|err| panic!("{err}"));
                set_aside = Some(hit);
            }
        }
        let (changed, gone, kept, text) = match case {
            "unfinished" => ("a", "b", 2, "first".to_string()),
            "middle" => ("o0", "o1", 12, long("old")),
            _ => ("o0", "o1", 6, long("old")),
        };
        let before = read(&path.join(MANIFEST_FILE));

        let e = open(path);
        for i in 0..kept {
            let id = match case {
                "unfinished" => ["a", "b"][i].to_string(),
                _ => format!("o{i}"),
            };
            assert_eq!(body_of(&e, &id).as_ref(), Some(&text), "{what} {id}");
        }
        match (case, followers) {
            ("unfinished", _) => assert!(body_of(&e, "c").is_none(), "{what}"),
            ("middle", _) => assert_eq!(body_of(&e, "n0"), Some(long("new")), "{what}"),
            ("set aside", true) => assert_eq!(body_of(&e, "n10"), Some(long("new")), "{what}"),
            _ => {}
        }
        let repaired = seen(&e).len();

        put(&e, "w1", "changed");
        put(&e, changed, "changed");
        delete(&e, gone);
        if case == "unfinished" {
            checkpoint(&e);
        }
        put(&e, "w2", "changed");
        flush(&e);
        let mut expected = seen(&e);
        e.abandon();
        assert_eq!(expected.len(), repaired + 1, "{what}");

        assert!(read(&path.join(PREVIOUS_MANIFEST)) == before, "{what}");
        assert!(read(&path.join(MANIFEST_FILE)) != before, "{what}");
        if let Some(hit) = set_aside {
            let previous = ariane::parse_manifest(&before).unwrap_or_else(|err| panic!("{err}"));
            assert_eq!(previous.segment, hit, "{what}");
            assert!(previous.offset > 16, "{what}: {}", previous.offset);
            assert!(!segment(path, hit).exists(), "{what}");
        }
        write(&path.join(MANIFEST_FILE), b"unreadable");

        let (e, fell_back) = open_and_tell_the_checkpoint(path);
        assert!(fell_back, "{what}: MANIFEST.prev was not used");
        assert!(seen(&e) == expected, "{what}");
        put(&e, "w3", "changed");
        expected = seen(&e);
        e.abandon();

        let e = open(path);
        assert_eq!(body_of(&e, "w3").as_deref(), Some("changed"), "{what}");
        assert!(seen(&e) == expected, "{what}, after one more start");
        e.abandon();
    }
}

type Setup = (journal::Mode, bool);

type Bodies = Vec<(String, String)>;

fn configured(dir: &Path, fs: Arc<dyn Fs>, (mode, recovery): Setup) -> Options {
    Options {
        durability: mode,
        legacy_recovery: recovery,
        ..with_fs(dir, fs)
    }
}

fn started(dir: &Path, fs: Arc<dyn Fs>, setup: Setup, what: &str) -> Arc<Engine> {
    ariane::open(configured(dir, fs, setup))
        .unwrap_or_else(|err| panic!("{what}: cannot open the engine: {err}"))
}

fn pair(id: &str, text: &str) -> (String, String) {
    (id.to_string(), text.to_string())
}

fn healthy(dir: &Path, state: &str, setup: Setup) -> (MemFs, Bodies, Bodies) {
    let mut sure = vec![pair("a", "first")];
    let mut maybe = Vec::new();
    match state {
        "stopped" => {
            let mem = new_mem_fs();
            mem.mkdir_all(&dir.join(LOG_FOLDER), 0o700)
                .unwrap_or_else(|err| panic!("{err}"));
            let e = started(dir, Arc::new(mem.clone()), setup, state);
            put(&e, "a", "first");
            checkpoint(&e);
            for i in 0..10 {
                let id = format!("n{i}");
                put(&e, &id, &long("new"));
                sure.push(pair(&id, &long("new")));
            }
            flush(&e);
            let synced_at_once = setup.0 == journal::Mode::Sync;
            let after = if synced_at_once {
                &mut sure
            } else {
                &mut maybe
            };
            for i in 0..16 {
                let id = format!("u{i}");
                put(&e, &id, &long("unsynced"));
                after.push(pair(&id, &long("unsynced")));
            }
            e.abandon();
            return (mem.after_process_crash(), sure, maybe);
        }
        "unfinished" => {
            torn(dir);
            sure.push(pair("b", "first"));
        }
        _ => {
            let e = open(dir);
            put(&e, "a", "first");
            put(&e, "b", "first");
            checkpoint(&e);
            put(&e, "c", "logged");
            close(e);
            sure.push(pair("b", "first"));
            sure.push(pair("c", "logged"));
        }
    }
    (loaded(dir), sure, maybe)
}

fn kept_after_a_power_loss(
    dir: &Path,
    mem: &MemFs,
    setup: Setup,
    sure: &Bodies,
    maybe: &Bodies,
    what: &str,
) {
    let mut mem = mem.after_power_loss();
    for round in 0..2 {
        let e = started(dir, Arc::new(mem.clone()), setup, what);
        for (id, text) in sure {
            assert_eq!(body_of(&e, id).as_ref(), Some(text), "{what} {round} {id}");
        }
        for (id, text) in maybe {
            assert!(
                body_of(&e, id).is_none_or(|found| found == *text),
                "{what} {round} {id}"
            );
        }
        e.abandon();
        let aside: Vec<String> = mem
            .list(&dir.join(LOG_FOLDER))
            .into_iter()
            .filter(|name| name.contains(".damaged"))
            .collect();
        assert!(aside.is_empty(), "{what} {round}: {aside:?}");
        mem = mem.after_power_loss();
    }
}

#[test]
fn a_healthy_folder_starts_after_a_power_loss_at_every_step() {
    let _serial = crate::serial();
    for setup in [
        (journal::Mode::Sync, true),
        (journal::Mode::Sync, false),
        (journal::Mode::Write, true),
        (journal::Mode::Write, false),
        (journal::Mode::Background, true),
        (journal::Mode::Background, false),
    ] {
        for state in ["closed", "stopped", "unfinished"] {
            let dir = TempDir::new();
            let path = dir.path();
            let (image, sure, maybe) = healthy(path, state, setup);

            let fs = Watched::new(&image.after_process_crash(), 0);
            started(path, Arc::new(fs.clone()), setup, state).abandon();
            for at in 1..=fs.done().len() + 1 {
                let what = format!("{setup:?} {state}, start step {at}");
                let mem = image.after_process_crash();
                let fs = Watched::new(&mem, at);
                let opened = match ariane::open(configured(path, Arc::new(fs), setup)) {
                    Ok(e) => {
                        e.abandon();
                        true
                    }
                    Err(_) => false,
                };
                let mut sure = sure.clone();
                if opened && setup.0 == journal::Mode::Write {
                    sure.extend(maybe.clone());
                }
                kept_after_a_power_loss(path, &mem, setup, &sure, &maybe, &what);
            }

            let checkpointed = |at: usize| {
                let mem = image.after_process_crash();
                let fs = Watched::new(&mem, 0);
                let e = started(path, Arc::new(fs.clone()), setup, state);
                put(&e, "w", "changed");
                let before = fs.done().len();
                if at > 0 {
                    fs.stop_after(at);
                }
                let done = e.checkpoint().is_ok();
                let steps = fs.done().split_off(before);
                e.abandon();
                (mem, done, steps)
            };
            let (_, done, steps) = checkpointed(0);
            assert!(done, "{setup:?} {state}");
            assert!(
                steps
                    .iter()
                    .any(|s| *s == format!("rename {MANIFEST_FILE}")),
                "{setup:?} {state}: {steps:?}"
            );
            for at in 1..=steps.len() + 1 {
                let what = format!("{setup:?} {state}, checkpoint step {at}");
                let (mem, done, steps) = checkpointed(at);
                let (mut sure, mut maybe) = (sure.clone(), maybe.clone());
                if setup.0 == journal::Mode::Write {
                    sure.extend(maybe.clone());
                }
                let synced = steps
                    .iter()
                    .any(|s| s.starts_with("sync ") && s.ends_with(".seg"));
                if done || synced || setup.0 == journal::Mode::Sync {
                    sure.push(pair("w", "changed"));
                } else {
                    maybe.push(pair("w", "changed"));
                }
                kept_after_a_power_loss(path, &mem, setup, &sure, &maybe, &what);
            }
        }
    }
}

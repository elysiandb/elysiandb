use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use elysiandb::ariane::{self, Engine, KvValue, LOG_FOLDER, Options, ReplayEvent, ReplayStep};
use elysiandb::cmd;
use elysiandb::durable::{DirEntry, File, Fs, FsError, OpenFlags};
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::log;
use elysiandb::sync::Mutex;

use crate::memfs::{MemFs, new_mem_fs};
use crate::tempdir::TempDir;
use crate::unknown_records::{
    self, BATCH_HEADER, Captured, batches, checkpoint, damage, flush, folder_state, put, read,
    segment, segments, write,
};

const SEGMENT_BYTES: i64 = 1 << 10;
const ENTITIES: [&[u8]; 3] = [b"items", b"notes", b"fresh"];
const KEYS: usize = 12;
const MESSAGE: &str =
    "the log is damaged before its end, what follows the damage will be set aside and not replayed";

#[derive(Default)]
struct Steps {
    done: Vec<String>,
    stop_at: usize,
    stopped: bool,
    fail_at: usize,
}

impl Steps {
    fn take(&mut self, what: String) -> Result<(), FsError> {
        if self.stopped || (self.stop_at > 0 && self.done.len() + 1 >= self.stop_at) {
            self.stopped = true;
            return Err(FsError::other("stopped"));
        }
        if self.done.len() + 1 == self.fail_at {
            self.fail_at = 0;
            return Err(FsError::other("refused"));
        }
        self.done.push(what);
        Ok(())
    }
}

#[derive(Clone)]
pub struct Watched {
    mem: MemFs,
    steps: Arc<Mutex<Steps>>,
}

struct WatchedFile {
    file: Arc<dyn File>,
    name: String,
    steps: Arc<Mutex<Steps>>,
}

fn name_of(path: &Path) -> String {
    path.file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
}

impl Watched {
    pub fn new(mem: &MemFs, stop_at: usize) -> Watched {
        Watched {
            mem: mem.clone(),
            steps: Arc::new(Mutex::new(Steps {
                stop_at,
                ..Steps::default()
            })),
        }
    }

    pub fn failing(mem: &MemFs, fail_at: usize) -> Watched {
        let fs = Watched::new(mem, 0);
        fs.steps.lock().fail_at = fail_at;
        fs
    }

    pub fn stop_after(&self, n: usize) {
        let mut steps = self.steps.lock();
        steps.stop_at = steps.done.len() + n;
    }

    pub fn done(&self) -> Vec<String> {
        self.steps.lock().done.clone()
    }

    fn take(&self, verb: &str, path: &Path) -> Result<(), FsError> {
        self.steps.lock().take(format!("{verb} {}", name_of(path)))
    }
}

impl Fs for Watched {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        if flags.contains(OpenFlags::CREATE) || flags.contains(OpenFlags::TRUNC) {
            self.take("create", path)?;
        }
        Ok(Arc::new(WatchedFile {
            file: self.mem.open_file(path, flags, mode)?,
            name: name_of(path),
            steps: self.steps.clone(),
        }))
    }

    fn remove(&self, path: &Path) -> Result<(), FsError> {
        self.take("remove", path)?;
        self.mem.remove(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<(), FsError> {
        self.take("rename", to)?;
        self.mem.rename(from, to)
    }

    fn read_dir(&self, path: &Path) -> Result<Vec<DirEntry>, FsError> {
        self.mem.read_dir(path)
    }

    fn mkdir_all(&self, path: &Path, mode: u32) -> Result<(), FsError> {
        self.mem.mkdir_all(path, mode)
    }

    fn sync_dir(&self, path: &Path) -> Result<(), FsError> {
        self.take("sync_dir", path)?;
        self.mem.sync_dir(path)
    }
}

impl File for WatchedFile {
    fn read_at(&self, buf: &mut [u8], off: u64) -> (usize, Option<FsError>) {
        self.file.read_at(buf, off)
    }

    fn write_at(&self, buf: &[u8], off: u64) -> (usize, Option<FsError>) {
        if let Err(e) = self.steps.lock().take(format!("write {}", self.name)) {
            return (0, Some(e));
        }
        self.file.write_at(buf, off)
    }

    fn sync(&self) -> Result<(), FsError> {
        self.steps.lock().take(format!("sync {}", self.name))?;
        self.file.sync()
    }

    fn truncate(&self, size: u64) -> Result<(), FsError> {
        self.steps.lock().take(format!("truncate {}", self.name))?;
        self.file.truncate(size)
    }

    fn close(&self) -> Result<(), FsError> {
        self.file.close()
    }

    fn size(&self) -> Result<u64, FsError> {
        self.file.size()
    }
}

fn options(dir: &Path, fs: &Watched) -> Options {
    let fs: Arc<dyn Fs> = Arc::new(fs.clone());
    Options {
        folder: dir.to_path_buf(),
        shards: 4,
        durability: elysiandb::journal::Mode::Sync,
        segment_size: SEGMENT_BYTES,
        fs: Some(fs),
        ..Options::default()
    }
}

fn write_doc(e: &Engine, entity: &[u8], id: &str, body: &str) {
    let doc = Map::from([
        ("id".to_string(), Value::String(id.to_string())),
        ("body".to_string(), Value::String(body.to_string())),
    ]);
    e.update(|tx| {
        tx.ensure_type(entity);
        tx.put(entity, id.as_bytes(), &doc)
    })
    .unwrap_or_else(|err| panic!("the write of {id} failed: {err}"));
}

fn put_key(e: &Engine, i: usize, value: &str) {
    e.kv_put(format!("k{i:02}").as_bytes(), value.as_bytes(), 0)
        .unwrap_or_else(|err| panic!("the write of key {i} failed: {err}"));
}

fn last_segment(dir: &Path) -> u32 {
    let ids = segments(dir);
    *ids.last().unwrap_or_else(|| panic!("no segment"))
}

fn seed(dir: &Path, followed: bool) -> u32 {
    let opts = Options {
        segment_size: SEGMENT_BYTES,
        ..unknown_records::options(dir)
    };
    let e = ariane::open(opts).unwrap_or_else(|err| panic!("cannot open the engine: {err}"));
    for i in 0..4 {
        write_doc(&e, b"items", &format!("d{i}"), "first");
        write_doc(&e, b"notes", &format!("n{i}"), "first");
        put_key(&e, i, "first");
    }
    checkpoint(&e);

    let start = last_segment(dir);
    let mut filled = 0;
    while last_segment(dir) == start {
        write_doc(&e, b"items", &format!("f{filled}"), "before");
        filled += 1;
    }
    let hit = last_segment(dir);
    write_doc(&e, b"items", "victim", "before");
    e.update(|tx| {
        tx.delete(b"items", b"d0");
        Ok(())
    })
    .unwrap_or_else(|err| panic!("the delete failed: {err}"));
    e.update(|tx| {
        tx.reset_entity(b"notes");
        Ok(())
    })
    .unwrap_or_else(|err| panic!("the reset failed: {err}"));
    write_doc(&e, b"fresh", "x", "gap");
    put_key(&e, 0, "gap");
    assert!(e.kv_delete(b"k01"));
    flush(&e);
    assert_eq!(last_segment(dir), hit, "the changes left the segment");

    let mut i = 0;
    while followed && last_segment(dir) < hit + 3 {
        write_doc(&e, b"items", &format!("a{i}"), "after");
        write_doc(&e, b"notes", &format!("m{i}"), "after");
        write_doc(&e, b"fresh", &format!("y{i}"), "after");
        put_key(&e, 4 + i % (KEYS - 4), "after");
        i += 1;
    }
    flush(&e);
    e.abandon();
    hit
}

fn start(dir: &Path, mem: &MemFs, stop_at: usize) -> Vec<String> {
    let fs = Watched::new(mem, stop_at);
    let opened = ariane::open(options(dir, &fs));
    let done = fs.done();
    match opened {
        Ok(e) => e.abandon(),
        Err(err) => assert!(stop_at > 0, "cannot open the engine: {err}"),
    }
    done
}

#[derive(Debug, PartialEq)]
struct Seen {
    types: Vec<Vec<u8>>,
    docs: Vec<(Vec<u8>, Vec<u8>, Map)>,
    keys: Vec<(Vec<u8>, KvValue, i64)>,
}

impl Seen {
    fn of(e: &Engine) -> Seen {
        let mut names: Vec<Vec<u8>> = ENTITIES.iter().map(|n| n.to_vec()).collect();
        names.extend(e.types());
        names.sort();
        names.dedup();
        let mut docs = Vec::new();
        for name in &names {
            let snap = e.snapshot(name);
            let listed = docs.len();
            snap.ascend(0, |d| {
                let map = d
                    .decode()
                    .unwrap_or_else(|err| panic!("a document cannot be read: {err}"));
                docs.push((name.clone(), d.id().into_owned(), map));
                true
            });
            assert_eq!(docs.len() - listed, snap.len(), "listing length");
        }
        let keys = e
            .kv_keys()
            .into_iter()
            .map(|key| {
                let (value, expires) = e
                    .kv_get(&key)
                    .unwrap_or_else(|| panic!("a listed key is missing"));
                (key, value, expires)
            })
            .collect();
        Seen {
            types: e.types(),
            docs,
            keys,
        }
    }

    fn has(&self, entity: &[u8], id: &str) -> bool {
        self.docs
            .iter()
            .any(|(e, i, _)| e == entity && i == id.as_bytes())
    }

    fn key(&self, name: &str) -> Option<&[u8]> {
        self.keys
            .iter()
            .find(|(k, _, _)| k == name.as_bytes())
            .and_then(|(_, v, _)| v.as_ref().ok()?.as_deref())
    }
}

fn seen(dir: &Path, mem: &MemFs) -> Seen {
    let e = ariane::open(options(dir, &Watched::new(mem, 0)))
        .unwrap_or_else(|err| panic!("cannot open the engine: {err}"));
    let out = Seen::of(&e);
    e.abandon();
    out
}

fn content(mem: &MemFs, path: &Path) -> Option<Vec<u8>> {
    let f = mem.open_file(path, OpenFlags::RDONLY, 0).ok()?;
    let mut data = vec![0; f.size().unwrap_or(0) as usize];
    let _ = f.read_at(&mut data, 0);
    Some(data)
}

fn all_content(mem: &MemFs, dir: &Path) -> BTreeMap<String, Option<Vec<u8>>> {
    mem.list(dir)
        .into_iter()
        .map(|name| {
            let data = content(mem, Path::new(&name));
            (name, data)
        })
        .collect()
}

fn set_aside_name(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".damaged");
    PathBuf::from(name)
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum End {
    Kill,
    PowerLoss,
}

const ENDS: [End; 2] = [End::Kill, End::PowerLoss];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Place {
    Followed,
    FollowedAtEnd,
    Last,
    LastAtEnd,
    StartFollowed,
    StartLast,
    ShortLast,
    EmptyFollowed,
}

const PLACES: [Place; 8] = [
    Place::Followed,
    Place::FollowedAtEnd,
    Place::Last,
    Place::LastAtEnd,
    Place::StartFollowed,
    Place::StartLast,
    Place::ShortLast,
    Place::EmptyFollowed,
];

impl Place {
    fn followed(self) -> bool {
        matches!(
            self,
            Place::Followed | Place::FollowedAtEnd | Place::StartFollowed | Place::EmptyFollowed
        )
    }

    fn proven(self) -> bool {
        matches!(self, Place::StartFollowed | Place::StartLast)
    }

    fn cuts(self) -> bool {
        self != Place::ShortLast && !self.proven()
    }

    fn repairs(self) -> bool {
        !matches!(self, Place::LastAtEnd | Place::ShortLast)
    }
}

struct Case {
    dir: TempDir,
    base: MemFs,
    hit: u32,
    followers: Vec<u32>,
    healthy: Vec<u8>,
    damaged: Vec<u8>,
    set_aside: Vec<Vec<u8>>,
    tail: Option<Vec<u8>>,
    expected: Seen,
}

impl Case {
    fn new(place: Place) -> Case {
        let dir = TempDir::new();
        let hit = seed(dir.path(), place.followed());
        let followers: Vec<u32> = segments(dir.path())
            .into_iter()
            .filter(|id| *id > hit)
            .collect();
        let wanted = if place.followed() { 3 } else { 0 };
        assert_eq!(followers.len(), wanted, "{followers:?}");
        let logged = batches(dir.path(), hit);
        assert!(logged.len() >= 7, "not enough batches: {}", logged.len());
        let path = segment(dir.path(), hit);
        let healthy = read(&path);
        let target = match place {
            Place::FollowedAtEnd | Place::LastAtEnd => &logged[logged.len() - 1],
            _ => &logged[1],
        };
        match place {
            Place::Followed | Place::FollowedAtEnd | Place::Last | Place::LastAtEnd => {
                damage(&path, target.offset + BATCH_HEADER + 4)
            }
            Place::StartFollowed | Place::StartLast => damage(&path, 0),
            Place::ShortLast => write(&path, &read(&path)[..5]),
            Place::EmptyFollowed => write(&path, &[]),
        }
        let damaged = read(&path);
        let set_aside = followers
            .iter()
            .filter(|_| !place.proven())
            .map(|id| read(&segment(dir.path(), *id)))
            .collect();
        let tail = matches!(place, Place::Followed | Place::Last)
            .then(|| damaged[target.offset..].to_vec());

        let loaded = new_mem_fs();
        for (path, (_, data)) in folder_state(dir.path()) {
            let parent = path
                .parent()
                .unwrap_or_else(|| panic!("no parent: {path:?}"));
            loaded
                .mkdir_all(parent, 0o700)
                .unwrap_or_else(|err| panic!("cannot create {parent:?}: {err}"));
            let f = loaded
                .open_file(&path, OpenFlags::RDWR | OpenFlags::CREATE, 0o600)
                .unwrap_or_else(|err| panic!("cannot create {path:?}: {err}"));
            let (_, failed) = f.write_at(&data, 0);
            assert!(failed.is_none(), "cannot fill {path:?}");
            f.sync()
                .unwrap_or_else(|err| panic!("cannot sync {path:?}: {err}"));
            loaded
                .sync_dir(parent)
                .unwrap_or_else(|err| panic!("cannot sync {parent:?}: {err}"));
        }
        let base = loaded.after_process_crash();

        let expected = seen(dir.path(), &base.after_process_crash());
        assert!(expected.has(b"items", "f0"));
        let lost = !matches!(place, Place::FollowedAtEnd | Place::LastAtEnd) && !place.proven();
        assert_eq!(expected.has(b"items", "victim"), !lost);
        assert_eq!(expected.has(b"items", "d0"), lost);
        assert_eq!(expected.has(b"notes", "n0"), lost);
        assert_eq!(expected.has(b"fresh", "x"), !lost);
        assert_eq!(expected.types.iter().any(|t| t == b"fresh"), !lost);
        assert_eq!(expected.key("k00") == Some(b"first"), lost);
        let followed_on = matches!(place, Place::FollowedAtEnd | Place::StartFollowed);
        assert_eq!(expected.has(b"items", "a0"), followed_on);
        assert_eq!(expected.has(b"items", "a3"), place == Place::StartFollowed);

        Case {
            followers,
            dir,
            base,
            hit,
            healthy: if place.proven() { healthy } else { Vec::new() },
            damaged,
            set_aside,
            tail,
            expected,
        }
    }

    fn log(&self) -> PathBuf {
        self.dir.path().join(LOG_FOLDER)
    }

    fn hit_path(&self) -> PathBuf {
        segment(self.dir.path(), self.hit)
    }

    fn copy_path(&self) -> PathBuf {
        let mut name = self.hit_path().into_os_string();
        name.push(".tail.damaged");
        PathBuf::from(name)
    }

    fn new_name(&self) -> String {
        let last = self.followers.last().copied().unwrap_or(self.hit);
        name_of(&segment(self.dir.path(), last + 1))
    }

    fn first_change(&self) -> usize {
        let hit = name_of(&self.hit_path());
        if self.tail.is_some() {
            return self.step_of(&format!("create {hit}.tail.damaged.tmp"));
        }
        let made = format!("create {}", self.new_name());
        match self.steps().iter().position(|s| *s == made) {
            Some(at) => at + 1,
            None => self.step_of(&format!("truncate {hit}")) - 1,
        }
    }

    fn steps(&self) -> Vec<String> {
        start(self.dir.path(), &self.base.after_process_crash(), 0)
    }

    fn step_of(&self, what: &str) -> usize {
        let steps = self.steps();
        let found = steps.iter().position(|s| s == what);
        found.unwrap_or_else(|| panic!("no step {what:?} in {steps:?}")) + 1
    }

    fn stopped(&self, stops: &[(usize, End)]) -> MemFs {
        let mut mem = self.base.after_process_crash();
        for &(at, end) in stops {
            start(self.dir.path(), &mem, at);
            if end == End::PowerLoss {
                mem = mem.after_power_loss();
            }
        }
        mem
    }

    fn verify(&self, mem: &MemFs, what: &str) {
        assert_eq!(seen(self.dir.path(), mem), self.expected, "{what}");
        if let Some(tail) = &self.tail {
            assert!(
                content(mem, &self.copy_path()).as_ref() == Some(tail),
                "{what}: the copy is not complete"
            );
        }
        let after = mem.after_power_loss();
        assert_eq!(
            seen(self.dir.path(), &after),
            self.expected,
            "{what}, then a power loss"
        );
        for image in [mem, &after] {
            if !self.healthy.is_empty() {
                assert!(
                    content(image, &self.hit_path()).as_ref() == Some(&self.healthy),
                    "{what}: the header was not written again"
                );
            }
            for (id, bytes) in self.followers.iter().zip(&self.set_aside) {
                let path = set_aside_name(&segment(self.dir.path(), *id));
                assert!(
                    content(image, &path).as_ref() == Some(bytes),
                    "{what}: segment {id} is not whole"
                );
            }
        }
    }
}

#[test]
fn every_stopped_start_ends_in_the_same_state() {
    let _serial = crate::serial();
    for place in PLACES {
        let case = Case::new(place);
        let total = case.steps().len();
        for first in 1..=total {
            for first_end in ENDS {
                let one = (first, first_end);
                case.verify(&case.stopped(&[one]), &format!("{place:?} {one:?}"));
                let again = start(case.dir.path(), &case.stopped(&[one]), 0).len();
                for second in 1..=again {
                    for second_end in ENDS {
                        let two = (second, second_end);
                        case.verify(
                            &case.stopped(&[one, two]),
                            &format!("{place:?} {one:?} {two:?}"),
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn steps_of_a_start_run_in_order() {
    let _serial = crate::serial();
    for place in PLACES {
        let case = Case::new(place);
        let steps = case.steps();
        let hit = name_of(&case.hit_path());
        let new = case.new_name();
        assert_eq!(
            steps.contains(&format!("create {new}")),
            place.repairs(),
            "{place:?}: {steps:?}"
        );
        assert_eq!(
            steps.iter().any(|s| s == "rename MANIFEST"),
            place.repairs(),
            "{place:?}: {steps:?}"
        );
        if place.proven() {
            let mut expected: Vec<String> = ["create", "write", "sync"]
                .iter()
                .map(|verb| format!("{verb} {new}"))
                .collect();
            expected.push(format!("sync_dir {LOG_FOLDER}"));
            expected.push(format!("write {hit}"));
            expected.push(format!("sync {hit}"));
            let from = case.step_of(&format!("create {new}")) - 1;
            let end = from + expected.len();
            assert_eq!(steps[from..end], expected, "{place:?}: {steps:?}");
            assert!(
                !steps.contains(&format!("truncate {hit}")),
                "{place:?}: {steps:?}"
            );
            continue;
        }
        if !place.cuts() {
            assert!(
                !steps.iter().any(|s| s.starts_with("truncate ")),
                "{place:?}: {steps:?}"
            );
            continue;
        }
        let cut = case.step_of(&format!("truncate {hit}")) - 1;

        let mut expected: Vec<String> = Vec::new();
        if case.tail.is_some() {
            expected.push(format!("rename {hit}.tail.damaged"));
            expected.push(format!("sync_dir {LOG_FOLDER}"));
        }
        if place.repairs() {
            for verb in ["create", "write", "sync"] {
                expected.push(format!("{verb} {new}"));
            }
            expected.push(format!("sync_dir {LOG_FOLDER}"));
        }
        for id in &case.followers {
            expected.push(format!(
                "rename {}",
                name_of(&set_aside_name(&segment(case.dir.path(), *id)))
            ));
        }
        expected.push(format!("sync_dir {LOG_FOLDER}"));
        expected.push(format!("truncate {hit}"));
        if place == Place::EmptyFollowed {
            expected.push(format!("write {hit}"));
        }
        expected.push(format!("sync {hit}"));

        let end = cut + if place == Place::EmptyFollowed { 3 } else { 2 };
        let from = end.saturating_sub(expected.len());
        assert_eq!(steps[from..end], expected, "{place:?}: {steps:?}");
    }
}

#[test]
fn a_stop_after_the_folder_sync_ends_in_the_same_state() {
    let _serial = crate::serial();
    for place in PLACES.into_iter().filter(|p| p.cuts()) {
        let case = Case::new(place);
        let at = case.step_of(&format!("truncate {}", name_of(&case.hit_path())));
        for end in ENDS {
            let mem = case.stopped(&[(at, end)]);
            assert!(content(&mem, &case.hit_path()).as_ref() == Some(&case.damaged));
            for id in &case.followers {
                let path = segment(case.dir.path(), *id);
                assert!(content(&mem, &path).is_none(), "{end:?} {id}");
                assert!(content(&mem, &set_aside_name(&path)).is_some());
            }
            case.verify(&mem, &format!("{place:?} {end:?}"));
        }
    }
}

#[test]
fn a_stop_before_the_segment_sync_ends_in_the_same_state() {
    let _serial = crate::serial();
    for place in PLACES.into_iter().filter(|p| p.cuts()) {
        let case = Case::new(place);
        let at = case.step_of(&format!("sync {}", name_of(&case.hit_path())));
        for end in ENDS {
            let mem = case.stopped(&[(at, end)]);
            let same = content(&mem, &case.hit_path()).as_ref() == Some(&case.damaged);
            assert_eq!(same, end == End::PowerLoss, "{place:?} {end:?}");
            case.verify(&mem, &format!("{place:?} {end:?}"));
        }
    }
}

#[test]
fn any_part_of_the_renames_may_reach_the_disk() {
    let _serial = crate::serial();
    for place in [Place::Followed, Place::FollowedAtEnd, Place::EmptyFollowed] {
        let case = Case::new(place);
        assert_eq!(case.followers.len(), 3);
        let first = name_of(&set_aside_name(&segment(
            case.dir.path(),
            case.followers[0],
        )));
        let at = case.step_of(&format!("rename {first}"));
        let image = case.stopped(&[(at, End::PowerLoss)]);

        for chosen in 0..1u32 << case.followers.len() {
            let mem = image.after_process_crash();
            for (bit, id) in case.followers.iter().enumerate() {
                if chosen & (1 << bit) == 0 {
                    continue;
                }
                let path = segment(case.dir.path(), *id);
                mem.rename(&path, &set_aside_name(&path))
                    .unwrap_or_else(|err| panic!("cannot rename {path:?}: {err}"));
            }
            mem.sync_dir(&case.log())
                .unwrap_or_else(|err| panic!("cannot sync the folder: {err}"));
            let mem = mem.after_power_loss();
            assert!(content(&mem, &case.hit_path()).as_ref() == Some(&case.damaged));

            case.verify(&mem, &format!("{place:?}, renames {chosen:03b}"));
        }
    }
}

#[test]
fn the_copy_stays_complete_after_two_stopped_starts() {
    let _serial = crate::serial();
    for place in [Place::Followed, Place::Last] {
        let case = Case::new(place);
        let hit = name_of(&case.hit_path());
        let cut = case.step_of(&format!("truncate {hit}"));
        for end in ENDS {
            let mem = case.stopped(&[(cut, end)]);
            let again = start(case.dir.path(), &mem.after_process_crash(), 0);
            let at = again.iter().position(|s| *s == format!("truncate {hit}"));
            let at = at.unwrap_or_else(|| panic!("{again:?}")) + 1;
            let mem = case.stopped(&[(cut, end), (at, end)]);

            case.verify(&mem, &format!("{place:?} {end:?}"));
        }
    }
}

#[test]
fn writes_after_a_start_survive_a_power_loss() {
    let _serial = crate::serial();
    for place in PLACES {
        let case = Case::new(place);
        for size in [8, 2 * SEGMENT_BYTES as usize] {
            let mem = case.base.after_process_crash();
            let body = "x".repeat(size);
            let e = ariane::open(options(case.dir.path(), &Watched::new(&mem, 0)))
                .unwrap_or_else(|err| panic!("cannot open the engine: {err}"));
            put(&e, "later", &body);
            put(&e, "f0", "rewritten");
            let written = Seen::of(&e);
            e.abandon();

            let mem = mem.after_power_loss();
            let what = format!("{place:?}, {size} bytes");
            assert_eq!(seen(case.dir.path(), &mem), written, "{what}");
            assert!(written.has(b"items", "later"), "{what}");
            assert_eq!(written.docs.len(), case.expected.docs.len() + 1, "{what}");
        }
    }
}

#[test]
fn a_kill_before_the_folder_sync_then_a_power_loss_ends_in_the_same_state() {
    let _serial = crate::serial();
    for place in PLACES.into_iter().filter(|p| p.cuts()) {
        let case = Case::new(place);
        let steps = case.steps();
        let at = case.step_of(&format!("truncate {}", name_of(&case.hit_path()))) - 1;
        assert_eq!(steps[at - 1], format!("sync_dir {LOG_FOLDER}"));

        let mem = case.stopped(&[(at, End::Kill)]);
        start(case.dir.path(), &mem, 0);
        let mem = mem.after_power_loss();
        for id in &case.followers {
            let path = segment(case.dir.path(), *id);
            assert!(content(&mem, &path).is_none(), "{id}");
            assert!(content(&mem, &set_aside_name(&path)).is_some(), "{id}");
        }
        case.verify(&mem, &format!("{place:?}"));
    }
}

#[test]
fn a_failed_step_refuses_the_start_and_runs_nothing_after_it() {
    let _serial = crate::serial();
    for place in PLACES.into_iter().filter(|p| p.cuts() || p.proven()) {
        let case = Case::new(place);
        let steps = case.steps();
        let hit = name_of(&case.hit_path());
        let change = if place.proven() { "write" } else { "truncate" };
        let cut = case.step_of(&format!("{change} {hit}"));
        let last = case.step_of(&format!("sync {hit}"));
        assert_eq!(
            last,
            cut + if place == Place::EmptyFollowed { 2 } else { 1 }
        );

        for at in case.first_change()..=last {
            let mem = case.base.after_process_crash();
            let fs = Watched::failing(&mem, at);
            let what = format!("{place:?}, failed {}", steps[at - 1]);
            let refused = match ariane::open(options(case.dir.path(), &fs)) {
                Ok(e) => {
                    e.abandon();
                    panic!("{what}: the folder opened");
                }
                Err(err) => err.to_string(),
            };

            assert!(
                refused.starts_with("cannot replay the log: "),
                "{what}: {refused}"
            );
            let done = fs.done();
            assert_eq!(done[..at - 1], steps[..at - 1], "{what}");
            assert!(
                done[at - 1..].iter().all(|s| s.starts_with("remove ")),
                "{what}: {done:?}"
            );
            if at <= cut {
                assert!(
                    content(&mem, &case.hit_path()).as_ref() == Some(&case.damaged),
                    "{what}"
                );
            }
            case.verify(&mem, &what);
        }
    }
}

struct Timeline(Arc<Mutex<Steps>>);

impl Write for Timeline {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let line = String::from_utf8_lossy(buf);
        if line.contains(MESSAGE) {
            self.0.lock().done.push(line.into_owned());
        }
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

#[test]
fn the_report_is_written_once_before_the_first_change() {
    let _serial = crate::serial();
    for place in PLACES {
        let case = Case::new(place);
        let quiet = place.proven() || case.followers.is_empty() && case.tail.is_none();
        let first = (!quiet).then(|| case.steps()[case.first_change() - 1].clone());
        let fs = Watched::new(&case.base.after_process_crash(), 0);
        let restore = RestoreLog;
        let _ = log::configure(&log::Options::default());
        log::set_output(Some(Box::new(Timeline(fs.steps.clone()))), false);
        ariane::open(options(case.dir.path(), &fs))
            .unwrap_or_else(|err| panic!("cannot open the engine: {err}"))
            .abandon();
        drop(restore);

        let done = fs.done();
        let lines: Vec<usize> = (0..done.len())
            .filter(|i| done[*i].contains(MESSAGE))
            .collect();
        if quiet {
            assert_eq!(lines, Vec::<usize>::new(), "{place:?}: {done:?}");
            continue;
        }
        assert_eq!(lines.len(), 1, "{place:?}: {done:?}");
        assert_eq!(
            done.get(lines[0] + 1),
            first.as_ref(),
            "{place:?}: {done:?}"
        );

        let followers: Vec<String> = case.followers.iter().map(u32::to_string).collect();
        let tails = case
            .tail
            .as_ref()
            .map_or_else(String::new, |_| case.hit.to_string());
        let line = &done[lines[0]];
        for part in [
            "level=ERROR".to_string(),
            format!("segments=[{}]", followers.join(",")),
            format!("damaged_tails=[{tails}]"),
            "suffix=.damaged".to_string(),
            "advice=\"stop the server and copy the data folder before you start it again, and keep the .damaged files until two checkpoints have succeeded after new writes\"".to_string(),
        ] {
            assert!(line.contains(&part), "{place:?}: {part} is not in {line}");
        }
    }
}

fn reported(dir: &Path, mem: &MemFs) -> (String, i32) {
    let report = Arc::new(Mutex::new(None));
    let found = report.clone();
    let mut opts = options(dir, &Watched::new(mem, 0));
    opts.on_replay_batch = Some(Arc::new(move |event| {
        if let ReplayEvent::Done { stats } = event {
            let (batches, records, lsn) = (stats.batches, stats.records, stats.last_lsn);
            *found.lock() = Some(if stats.set_aside.is_empty() && stats.damaged.is_empty() {
                (
                    format!(
                        "The log replays cleanly: {batches} batches, {records} records, last lsn {lsn}.\n"
                    ),
                    cmd::EXIT_DONE,
                )
            } else {
                (
                    format!(
                        "The log is damaged: {batches} batches, {records} records can be replayed, up to lsn {lsn}, and the writes after the damage cannot. Nothing was changed, see the documentation.\n"
                    ),
                    cmd::EXIT_ERROR,
                )
            });
        }
        ReplayStep::Apply
    }));
    ariane::open(opts)
        .unwrap_or_else(|err| panic!("cannot open the engine: {err}"))
        .abandon();
    let report = report.lock().take();
    report.unwrap_or_else(|| panic!("the replay did not end"))
}

#[test]
fn a_check_writes_nothing() {
    let _serial = crate::serial();
    for place in PLACES {
        let case = Case::new(place);

        let cut = place
            .cuts()
            .then(|| case.step_of(&format!("truncate {}", name_of(&case.hit_path()))));
        let restore = RestoreLog;
        let _ = log::configure(&log::Options::default());
        for killed in [false, true] {
            if killed && cut.is_none() {
                continue;
            }
            let state = || match cut {
                Some(cut) if killed => case.stopped(&[(cut, End::Kill)]),
                _ => case.base.after_process_crash(),
            };
            let (line, wanted) = reported(case.dir.path(), &state());
            let mem = state();
            let before = all_content(&mem, case.dir.path());
            let fs = Watched::new(&mem, 0);
            let out = Captured::default();
            log::set_output(Some(Box::new(Timeline(fs.steps.clone()))), false);
            let code = cmd::check_worker(options(case.dir.path(), &fs), out.sink());
            log::set_output(None, false);

            assert_eq!(code, wanted, "{place:?} {killed}: {}", out.text());
            assert!(out.text().contains(&line), "{}", out.text());
            let header = format!("The header of segment {} is damaged", case.hit);
            assert_eq!(
                out.text().contains(&header),
                place.proven(),
                "{}",
                out.text()
            );
            assert_eq!(fs.done(), Vec::<String>::new(), "{place:?}");

            let fs = Watched::new(&mem, 0);
            let e = ariane::open(Options {
                check_only: true,
                ..options(case.dir.path(), &fs)
            })
            .unwrap_or_else(|err| panic!("cannot open the engine: {err}"));
            e.abandon();
            assert_eq!(fs.done(), Vec::<String>::new(), "{place:?}");
            assert!(all_content(&mem, case.dir.path()) == before, "{place:?}");
        }
        drop(restore);
    }
}

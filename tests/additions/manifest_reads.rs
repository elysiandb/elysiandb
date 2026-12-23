use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use elysiandb::ariane::{self, Engine, MANIFEST_FILE, Manifest, Options};
use elysiandb::cmd;
use elysiandb::durable::{self, DirEntry, File, Fs, FsError, OpenFlags, OsFs};
use elysiandb::legacy;
use elysiandb::log;

use crate::tempdir::TempDir;
use crate::unknown_records::{
    Captured, body_of, checkpoint, close, flush, folder_state, open, options, put, read, write,
};

const PREVIOUS: &str = durable::PREVIOUS_MANIFEST;
const DISK: &str = "Input/output error (os error 5)";
const RESTORE: &str = "Start again first. If the error stays, restore a backup.";
const MOVE: &str = "Start again first. If the error stays, make sure the server is not restarted, copy the data folder, then move MANIFEST out of it: the start will use MANIFEST.prev and replay the log. Writes can be missing if the log is damaged too.";
const PREVIOUS_WARNING: &str = "MANIFEST.prev cannot be read, the next checkpoint will replace it";

#[derive(Clone)]
struct Broken {
    path: PathBuf,
    at: Option<u64>,
}

struct BrokenFs {
    broken: Vec<Broken>,
}

impl Fs for BrokenFs {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        let inner = OsFs.open_file(path, flags, mode)?;
        let broken = self
            .broken
            .iter()
            .filter(|b| path.ends_with(&b.path))
            .map(|b| b.at)
            .collect();
        Ok(Arc::new(BrokenFile { inner, broken }))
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

struct BrokenFile {
    inner: Arc<dyn File>,
    broken: Vec<Option<u64>>,
}

impl File for BrokenFile {
    fn read_at(&self, buf: &mut [u8], off: u64) -> (usize, Option<FsError>) {
        if self.broken.iter().any(|at| at.is_none_or(|at| at == off)) {
            return (0, Some(FsError::errno(libc::EIO)));
        }
        self.inner.read_at(buf, off)
    }

    fn write_at(&self, buf: &[u8], off: u64) -> (usize, Option<FsError>) {
        self.inner.write_at(buf, off)
    }

    fn sync(&self) -> Result<(), FsError> {
        self.inner.sync()
    }

    fn truncate(&self, size: u64) -> Result<(), FsError> {
        self.inner.truncate(size)
    }

    fn close(&self) -> Result<(), FsError> {
        self.inner.close()
    }

    fn size(&self) -> Result<u64, FsError> {
        self.inner.size()
    }
}

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl Write for Logs {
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

struct Root {
    id: u64,
    size: u32,
    file: String,
    at: u64,
}

fn file(name: impl Into<PathBuf>) -> Broken {
    Broken {
        path: name.into(),
        at: None,
    }
}

fn page(root: &Root) -> Broken {
    Broken {
        path: PathBuf::from(&root.file),
        at: Some(root.at),
    }
}

fn faulty(dir: &Path, broken: &[Broken]) -> Options {
    Options {
        fs: Some(Arc::new(BrokenFs {
            broken: broken.to_vec(),
        })),
        ..options(dir)
    }
}

fn seed(dir: &Path) {
    let e = open(dir);
    for (id, value) in [("d0000", "first"), ("d0001", "second")] {
        put(&e, id, value);
        e.kv_put(b"key", value.as_bytes(), 0)
            .unwrap_or_else(|err| panic!("cannot write the key: {err}"));
        checkpoint(&e);
    }
    put(&e, "d0002", "logged");
    flush(&e);
    e.abandon();
    for name in [MANIFEST_FILE, PREVIOUS] {
        assert!(dir.join(name).is_file(), "{name} is missing");
    }
}

fn assert_all_there(e: &Engine, when: &str) {
    for (id, value) in [("d0000", "first"), ("d0001", "second"), ("d0002", "logged")] {
        assert_eq!(body_of(e, id).as_deref(), Some(value), "{when}: {id}");
    }
    let kv = e.kv_get(b"key").and_then(|(value, _)| value.ok().flatten());
    assert_eq!(kv.as_deref(), Some(b"second".as_slice()), "{when}");
}

fn manifest(dir: &Path, name: &str) -> Manifest {
    ariane::parse_manifest(&read(&dir.join(name))).unwrap_or_else(|err| panic!("{name}: {err}"))
}

fn kv_file(dir: &Path, name: &str) -> String {
    String::from_utf8_lossy(&manifest(dir, name).kv).into_owned()
}

fn roots(dir: &Path, name: &str) -> Vec<Root> {
    manifest(dir, name)
        .roots()
        .into_iter()
        .filter(|r| r.id != 0)
        .map(|r| {
            let (segment, at) = durable::split_page_id(r.id);
            Root {
                id: r.id,
                size: r.size,
                file: format!("{}/{segment:06}.pgs", durable::PAGES_FOLDER),
                at: at as u64,
            }
        })
        .collect()
}

fn root_of_one(dir: &Path, name: &str, other: &str) -> Root {
    let others = roots(dir, other);
    roots(dir, name)
        .into_iter()
        .find(|r| others.iter().all(|o| o.id != r.id))
        .unwrap_or_else(|| panic!("no root that only {name} uses"))
}

fn refusal(dir: &Path, broken: &[Broken]) -> String {
    match ariane::open(faulty(dir, broken)) {
        Ok(e) => {
            e.abandon();
            panic!("the folder opened");
        }
        Err(err) => err.to_string(),
    }
}

fn assert_stops(dir: &Path, broken: &[Broken], message: &str) {
    let before = folder_state(dir);

    assert_eq!(refusal(dir, broken), message);
    assert!(folder_state(dir) == before, "the start changed the folder");

    let out = Captured::default();
    let code = cmd::check_worker(faulty(dir, broken), out.sink());
    let text = out.text();
    assert_eq!(code, cmd::EXIT_ERROR, "{text}");
    assert!(
        text.contains(&format!("The check failed: {message}")),
        "{text}"
    );
    assert!(folder_state(dir) == before, "the check changed the folder");
}

fn opened_with_logs(dir: &Path, broken: &[Broken]) -> String {
    let logs = Logs::default();
    let _ = log::configure(&log::Options::default());
    log::set_output(Some(Box::new(logs.clone())), false);
    let _restore = RestoreLog;

    let e = ariane::open(faulty(dir, broken))
        .unwrap_or_else(|err| panic!("cannot open the engine: {err}"));
    assert_all_there(&e, "from the previous checkpoint");
    e.abandon();

    String::from_utf8_lossy(&logs.0.lock().unwrap_or_else(|e| e.into_inner())).into_owned()
}

fn cannot_read(what: &str, err: &str, way_out: &str) -> String {
    format!("cannot read {what}: {err}. Nothing was changed. {way_out}")
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap_or_else(|err| panic!("{err}"));
    for entry in std::fs::read_dir(from)
        .unwrap_or_else(|err| panic!("{err}"))
        .flatten()
    {
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap_or_else(|err| panic!("{err}"));
        }
    }
}

#[test]
fn test_a_manifest_that_cannot_be_read_stops_the_start_and_the_advice_works() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    seed(dir.path());

    assert_stops(
        dir.path(),
        &[file(MANIFEST_FILE)],
        &cannot_read(MANIFEST_FILE, DISK, MOVE),
    );

    std::fs::remove_file(dir.path().join(MANIFEST_FILE)).unwrap_or_else(|err| panic!("{err}"));
    let e = open(dir.path());
    assert_all_there(&e, "without MANIFEST");
    close(e);
}

#[test]
fn test_moving_the_manifest_is_not_advised_when_the_previous_one_cannot_be_used() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    seed(dir.path());
    let previous_kv = kv_file(dir.path(), PREVIOUS);
    assert_ne!(previous_kv, kv_file(dir.path(), MANIFEST_FILE));
    let previous_page = page(&root_of_one(dir.path(), PREVIOUS, MANIFEST_FILE));
    let message = cannot_read(MANIFEST_FILE, DISK, RESTORE);

    for other in [file(PREVIOUS), file(previous_kv), previous_page] {
        assert_stops(dir.path(), &[file(MANIFEST_FILE), other], &message);
    }

    std::fs::remove_file(dir.path().join(PREVIOUS)).unwrap_or_else(|err| panic!("{err}"));
    assert_stops(dir.path(), &[file(MANIFEST_FILE)], &message);
}

#[test]
fn test_a_key_file_or_a_root_page_that_cannot_be_read_stops_the_start() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    seed(dir.path());

    let kv = kv_file(dir.path(), MANIFEST_FILE);
    assert_stops(
        dir.path(),
        &[file(&kv)],
        &cannot_read(&format!("{kv}, which MANIFEST needs"), DISK, MOVE),
    );

    let root = root_of_one(dir.path(), MANIFEST_FILE, PREVIOUS);
    assert_stops(
        dir.path(),
        &[page(&root)],
        &cannot_read(
            &format!("{}, which MANIFEST needs", root.file),
            &format!("page {:x}: {DISK}", root.id),
            MOVE,
        ),
    );
}

#[test]
fn test_a_previous_manifest_that_cannot_be_read_is_only_warned_about() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    seed(dir.path());

    let text = opened_with_logs(dir.path(), &[file(PREVIOUS)]);

    let line = format!("level=WARN msg=\"{PREVIOUS_WARNING}\" component=storage err=\"{DISK}\"");
    assert!(text.contains(&line), "{text}");
}

#[test]
fn test_a_previous_manifest_that_cannot_be_read_stops_the_start_when_it_is_needed() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    seed(dir.path());
    let message = cannot_read(PREVIOUS, DISK, RESTORE);

    write(&dir.path().join(MANIFEST_FILE), b"garbage");
    assert_stops(dir.path(), &[file(PREVIOUS)], &message);

    std::fs::remove_file(dir.path().join(MANIFEST_FILE)).unwrap_or_else(|err| panic!("{err}"));
    assert_stops(dir.path(), &[file(PREVIOUS)], &message);
}

#[test]
fn test_a_key_file_needed_by_the_previous_manifest_alone_stops_the_start() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    seed(dir.path());
    let kv = kv_file(dir.path(), PREVIOUS);

    std::fs::remove_file(dir.path().join(MANIFEST_FILE)).unwrap_or_else(|err| panic!("{err}"));

    assert_stops(
        dir.path(),
        &[file(&kv)],
        &cannot_read(&format!("{kv}, which MANIFEST.prev needs"), DISK, RESTORE),
    );
}

#[test]
fn test_a_missing_or_damaged_manifest_still_opens_from_the_previous_one() {
    let _serial = crate::serial();

    for damaged in [true, false] {
        let dir = TempDir::new();
        seed(dir.path());
        let path = dir.path().join(MANIFEST_FILE);
        if damaged {
            write(&path, b"garbage");
        } else {
            std::fs::remove_file(&path).unwrap_or_else(|err| panic!("{err}"));
        }

        opened_with_logs(dir.path(), &[]);
    }
}

#[test]
fn test_a_page_file_that_is_too_short_still_opens_from_the_previous_checkpoint() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    seed(dir.path());

    let current = roots(dir.path(), MANIFEST_FILE);
    let cut = current
        .iter()
        .map(|r| r.at)
        .min()
        .unwrap_or_else(|| panic!("MANIFEST has no root"));
    for r in roots(dir.path(), PREVIOUS) {
        assert_eq!(r.file, current[0].file);
        assert!(r.at + durable::PAGE_HEADER_SIZE as u64 + u64::from(r.size) <= cut);
    }
    std::fs::OpenOptions::new()
        .write(true)
        .open(dir.path().join(&current[0].file))
        .and_then(|f| f.set_len(cut))
        .unwrap_or_else(|err| panic!("{err}"));

    opened_with_logs(dir.path(), &[]);
}

#[test]
fn test_a_key_file_that_is_too_short_still_opens_from_the_previous_checkpoint() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    seed(dir.path());

    let path = dir.path().join(kv_file(dir.path(), MANIFEST_FILE));
    let data = read(&path);
    write(&path, &data[..data.len() / 2]);

    opened_with_logs(dir.path(), &[]);
}

#[test]
fn test_a_manifest_alone_that_cannot_be_read_beside_old_files_removes_nothing() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    seed(dir.path());
    std::fs::remove_file(dir.path().join(PREVIOUS)).unwrap_or_else(|err| panic!("{err}"));
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/compat/testdata/v0.2.4/full/elysiandb.json"),
        dir.path().join("elysiandb.json"),
    )
    .unwrap_or_else(|err| panic!("{err}"));
    let before = folder_state(dir.path());

    let message = refusal(dir.path(), &[file(MANIFEST_FILE)]);

    assert_eq!(message, cannot_read(MANIFEST_FILE, DISK, RESTORE));
    assert!(
        folder_state(dir.path()) == before,
        "the start changed the folder"
    );
}

#[test]
fn test_a_refusal_after_a_migration_does_not_say_that_nothing_was_changed() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let folder = dir.path().join("data");
    copy_dir(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/compat/testdata/v0.2.4/full"),
        &folder,
    );

    let message = refusal(&folder, &[file(Path::new("data").join(MANIFEST_FILE))]);

    assert!(folder.join(MANIFEST_FILE).is_file(), "{message}");
    assert!(
        message.starts_with(&format!(
            "cannot read {MANIFEST_FILE}: {DISK}. Start again first."
        )),
        "{message}"
    );
}

struct FailsOneOpen {
    name: &'static str,
    failing: usize,
    opened: AtomicUsize,
}

impl Fs for FailsOneOpen {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        if path.ends_with(self.name)
            && self.opened.fetch_add(1, Ordering::SeqCst) + 1 == self.failing
        {
            return Err(FsError::errno(libc::EIO));
        }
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
        OsFs.sync_dir(path)
    }
}

#[test]
fn test_an_old_folder_is_never_opened_empty_after_one_failed_read() {
    let _serial = crate::serial();
    for failing in 1..=3 {
        let dir = TempDir::new();
        let data = legacy::Data {
            kv: BTreeMap::from([(b"key".to_vec(), Some(b"value".to_vec()))]),
            expirations: BTreeMap::new(),
            types: Vec::new(),
            entities: BTreeMap::new(),
            replayed: 0,
        };
        legacy::write(dir.path(), &data)
            .unwrap_or_else(|err| panic!("cannot write the old folder: {err}"));
        let fs = FailsOneOpen {
            name: MANIFEST_FILE,
            failing,
            opened: AtomicUsize::new(0),
        };
        let opened = ariane::open(Options {
            fs: Some(Arc::new(fs)),
            ..options(dir.path())
        });
        match opened {
            Ok(e) => {
                let got = e.kv_get(b"key").and_then(|(value, _)| value.ok().flatten());
                assert_eq!(got.as_deref(), Some(b"value".as_slice()), "{failing}");
                e.abandon();
            }
            Err(err) => {
                assert!(
                    legacy::present(dir.path()).is_ok_and(|found| found),
                    "{failing}: {err}"
                );
                assert!(!dir.path().join(MANIFEST_FILE).exists(), "{failing}: {err}");
            }
        }
    }
}

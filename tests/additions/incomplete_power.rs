use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;

use elysiandb::ariane::{self, Engine, LOG_FOLDER, Options};
use elysiandb::durable::{DirEntry, File, Fs, FsError, OpenFlags};
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::journal::Mode;
use elysiandb::sync::Mutex;

use crate::fresh_segment::{loaded, long};
use crate::memfs::MemFs;
use crate::process::{binary, free_port, write_private};
use crate::tempdir::TempDir;
use crate::unknown_records::{
    KEPT_FIRST, body_of, checkpoint, close, flush, id_of, open, options, put, seed_for_compaction,
};

const ITEMS: &[u8] = b"items";
const KEPT_LATER: &str = "kept-later";
const SMALL_SEGMENT: i64 = 1 << 10;
const SEGMENT: i64 = 4 << 10;
const ROTATED: usize = 6;
const SETUPS: [(Mode, bool); 6] = [
    (Mode::Sync, true),
    (Mode::Sync, false),
    (Mode::Write, true),
    (Mode::Write, false),
    (Mode::Background, true),
    (Mode::Background, false),
];

type Setup = (Mode, bool);

type Bodies = Vec<(String, String)>;

fn pair(id: &str, text: &str) -> (String, String) {
    (id.to_string(), text.to_string())
}

fn configured(dir: &Path, mem: Arc<dyn Fs>, (mode, recovery): Setup, segment: i64) -> Options {
    Options {
        durability: mode,
        legacy_recovery: recovery,
        segment_size: segment,
        fs: Some(mem),
        ..options(dir)
    }
}

fn started(dir: &Path, mem: &MemFs, setup: Setup, segment: i64, what: &str) -> Arc<Engine> {
    ariane::open(configured(dir, Arc::new(mem.clone()), setup, segment))
        .unwrap_or_else(|err| panic!("{what}: cannot open the engine: {err}"))
}

fn document(id: &str, body: &str) -> Map {
    Map::from([
        ("id".to_string(), Value::String(id.to_string())),
        ("body".to_string(), Value::String(body.to_string())),
    ])
}

fn log_files(dir: &Path, mem: &MemFs) -> Vec<String> {
    mem.list(&dir.join(LOG_FOLDER))
}

#[derive(Default)]
struct Taken {
    confirmed: usize,
    images: Vec<(usize, MemFs)>,
}

#[derive(Clone)]
struct Recording {
    mem: MemFs,
    taken: Arc<Mutex<Taken>>,
}

impl Recording {
    fn of(mem: &MemFs) -> Recording {
        Recording {
            mem: mem.after_process_crash(),
            taken: Arc::default(),
        }
    }

    fn take(&self) {
        let mut taken = self.taken.lock();
        let image = self.mem.after_power_loss();
        let confirmed = taken.confirmed;
        taken.images.push((confirmed, image));
    }

    fn write(&self, e: &Engine, (mode, _): Setup, (id, text): &(String, String)) {
        put(e, id, text);
        if mode != Mode::Sync {
            flush(e);
        }
        self.taken.lock().confirmed += 1;
    }
}

struct RecordingFile {
    file: Arc<dyn File>,
    fs: Recording,
}

impl File for RecordingFile {
    fn read_at(&self, buf: &mut [u8], off: u64) -> (usize, Option<FsError>) {
        self.file.read_at(buf, off)
    }

    fn write_at(&self, buf: &[u8], off: u64) -> (usize, Option<FsError>) {
        self.file.write_at(buf, off)
    }

    fn sync(&self) -> Result<(), FsError> {
        self.file.sync()?;
        self.fs.take();
        Ok(())
    }

    fn truncate(&self, size: u64) -> Result<(), FsError> {
        self.file.truncate(size)
    }

    fn close(&self) -> Result<(), FsError> {
        self.file.close()
    }

    fn size(&self) -> Result<u64, FsError> {
        self.file.size()
    }
}

impl Fs for Recording {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        Ok(Arc::new(RecordingFile {
            file: self.mem.open_file(path, flags, mode)?,
            fs: self.clone(),
        }))
    }

    fn remove(&self, path: &Path) -> Result<(), FsError> {
        self.mem.remove(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<(), FsError> {
        self.mem.rename(from, to)
    }

    fn read_dir(&self, path: &Path) -> Result<Vec<DirEntry>, FsError> {
        self.mem.read_dir(path)
    }

    fn mkdir_all(&self, path: &Path, mode: u32) -> Result<(), FsError> {
        self.mem.mkdir_all(path, mode)
    }

    fn sync_dir(&self, path: &Path) -> Result<(), FsError> {
        self.mem.sync_dir(path)?;
        self.take();
        Ok(())
    }
}

fn kept_after_a_power_loss(
    dir: &Path,
    mem: &MemFs,
    setup: Setup,
    segment: i64,
    (sure, maybe): (&Bodies, &Bodies),
    what: &str,
) {
    let mut mem = mem.after_power_loss();
    for round in 0..2 {
        let e = started(dir, &mem, setup, segment, what);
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
        let aside: Vec<String> = log_files(dir, &mem)
            .into_iter()
            .filter(|name| name.contains(".damaged"))
            .collect();
        assert!(aside.is_empty(), "{what} {round}: {aside:?}");
        mem = mem.after_power_loss();
    }
}

fn base(dir: &Path) -> (MemFs, Bodies) {
    let e = open(dir);
    put(&e, "a", "first");
    put(&e, "b", "first");
    checkpoint(&e);
    close(e);
    (loaded(dir), vec![pair("a", "first"), pair("b", "first")])
}

fn assert_every_image_starts(
    dir: &Path,
    recording: &Recording,
    setup: Setup,
    segment: i64,
    (stored, written): (&Bodies, &Bodies),
    what: &str,
) {
    let images = std::mem::take(&mut recording.taken.lock().images);
    assert!(images.len() > 3, "{what}: {} images", images.len());
    for (at, (confirmed, mem)) in images.iter().enumerate() {
        let mut sure = stored.clone();
        sure.extend_from_slice(&written[..*confirmed]);
        let maybe = written[*confirmed..].to_vec();
        let what = format!("{what} image {at}");
        kept_after_a_power_loss(dir, mem, setup, segment, (&sure, &maybe), &what);
    }
}

#[test]
fn a_healthy_folder_starts_after_a_power_loss_while_segments_are_added() {
    let _serial = crate::serial();
    for setup in SETUPS {
        let dir = TempDir::new();
        let path = dir.path();
        let (image, stored) = base(path);
        let written: Bodies = (0..ROTATED)
            .map(|i| (format!("r{i}"), long("rotated")))
            .collect();
        let recording = Recording::of(&image);
        let what = format!("{setup:?} rotation");
        let e = ariane::open(configured(
            path,
            Arc::new(recording.clone()),
            setup,
            SMALL_SEGMENT,
        ))
        .unwrap_or_else(|err| panic!("{what}: cannot open the engine: {err}"));
        for (i, (id, text)) in written.iter().enumerate() {
            put(&e, id, text);
            if setup.0 == Mode::Sync {
                recording.taken.lock().confirmed = i + 1;
            }
            if (i + 1) % 3 == 0 {
                flush(&e);
                recording.taken.lock().confirmed = i + 1;
                checkpoint(&e);
            }
        }
        recording.take();
        e.abandon();

        let (before, after) = (log_files(path, &image), log_files(path, &recording.mem));
        let added = after.iter().filter(|name| !before.contains(name)).count();
        assert!(added >= 2, "{before:?} {after:?}");
        assert_every_image_starts(
            path,
            &recording,
            setup,
            SMALL_SEGMENT,
            (&stored, &written),
            &what,
        );
    }
}

#[test]
fn a_healthy_folder_starts_after_a_power_loss_during_a_compaction() {
    let _serial = crate::serial();
    for setup in SETUPS {
        let dir = TempDir::new();
        let path = dir.path();
        seed_for_compaction(path);
        let image = loaded(path);
        let mut stored = vec![pair(KEPT_FIRST, "kept"), pair(KEPT_LATER, "kept")];
        stored.extend((0..120).map(|i| pair(&id_of(i), "second")));
        let written = vec![pair("w0", "changed"), pair("w1", "changed")];
        let recording = Recording::of(&image);
        let what = format!("{setup:?} compaction");
        let e = ariane::open(configured(
            path,
            Arc::new(recording.clone()),
            setup,
            SEGMENT,
        ))
        .unwrap_or_else(|err| panic!("{what}: cannot open the engine: {err}"));
        recording.write(&e, setup, &written[0]);
        checkpoint(&e);
        let moved = e
            .compact(1000)
            .unwrap_or_else(|err| panic!("{what}: {err}"));
        checkpoint(&e);
        recording.write(&e, setup, &written[1]);
        checkpoint(&e);
        recording.take();
        e.abandon();

        assert!(moved > 0, "{what}: nothing was compacted");
        let (before, after) = (log_files(path, &image), log_files(path, &recording.mem));
        assert!(
            before.iter().any(|name| !after.contains(name)),
            "{what}: no log file was removed: {before:?} {after:?}"
        );
        assert_every_image_starts(path, &recording, setup, SEGMENT, (&stored, &written), &what);
    }
}

#[test]
fn a_healthy_folder_starts_after_power_losses_without_a_write() {
    let _serial = crate::serial();
    for setup in SETUPS {
        let dir = TempDir::new();
        let path = dir.path();
        let (mut mem, stored) = base(path);
        for round in 0..4 {
            let what = format!("{setup:?} restart {round}");
            let e = started(path, &mem, setup, SEGMENT, &what);
            for (id, text) in &stored {
                assert_eq!(body_of(&e, id).as_ref(), Some(text), "{what} {id}");
            }
            checkpoint(&e);
            if round % 2 == 0 {
                e.abandon();
            } else {
                close(e);
            }
            mem = mem.after_power_loss();
        }
        let what = format!("{setup:?} after the restarts");
        kept_after_a_power_loss(path, &mem, setup, SEGMENT, (&stored, &Bodies::new()), &what);
    }
}

fn run(config: &Path, args: &[&str]) {
    let out = Command::new(binary())
        .arg("--config")
        .arg(config)
        .args(args)
        .env("ELYSIANDB_ADMIN_PASSWORD", "power-loss-password")
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|err| panic!("cannot run the binary: {err}"));
    assert_eq!(
        out.status.code(),
        Some(0),
        "{args:?}: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn config_for(dir: &Path, name: &str, folder: &Path) -> std::path::PathBuf {
    let path = dir.join(format!("{name}.yaml"));
    write_private(
        &path,
        format!(
            "store:
  folder: {}
  shards: 4
server:
  http: {{ enabled: true, host: 127.0.0.1, port: {} }}
  tcp: {{ enabled: false, host: 127.0.0.1, port: 1 }}
security:
  authentication: {{ enabled: true, mode: user }}
log: {{ level: info, format: text }}
",
            folder.display(),
            free_port()
        )
        .as_bytes(),
    );
    path
}

#[test]
fn a_restored_folder_starts_after_a_power_loss() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let source = dir.path().join("source");
    let restored = dir.path().join("restored");
    let archives = dir.path().join("archives");
    for folder in [&source, &archives] {
        std::fs::create_dir_all(folder).unwrap_or_else(|err| panic!("{err}"));
    }

    let e = open(&source);
    let mut stored = Bodies::new();
    for i in 0..20 {
        let (id, text) = (id_of(i), long("saved"));
        let doc = document(&id, &text);
        e.update(|tx| {
            tx.ensure_type(ITEMS);
            tx.put(ITEMS, id.as_bytes(), &doc)
        })
        .unwrap_or_else(|err| panic!("the write of {id} failed: {err}"));
        stored.push((id, text));
    }
    checkpoint(&e);
    close(e);

    let output = archives.to_string_lossy().into_owned();
    run(
        &config_for(dir.path(), "source", &source),
        &["backup", "--output", &output],
    );
    let archive = std::fs::read_dir(&archives)
        .unwrap_or_else(|err| panic!("{err}"))
        .next()
        .unwrap_or_else(|| panic!("the backup wrote no archive"))
        .unwrap_or_else(|err| panic!("{err}"))
        .path();
    run(
        &config_for(dir.path(), "restored", &restored),
        &["restore", &archive.to_string_lossy(), "--force"],
    );

    let image = loaded(&restored);
    for setup in SETUPS {
        let what = format!("{setup:?} restored");
        let mem = image.after_process_crash();
        let e = started(&restored, &mem, setup, SEGMENT, &what);
        put(&e, "later", "changed");
        flush(&e);
        e.abandon();
        let mut sure = stored.clone();
        sure.push(pair("later", "changed"));
        kept_after_a_power_loss(
            &restored,
            &mem,
            setup,
            SEGMENT,
            (&sure, &Bodies::new()),
            &what,
        );
    }
}

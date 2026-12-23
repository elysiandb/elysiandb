use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use elysiandb::ariane::{self, Engine, LOG_FOLDER, Options};
use elysiandb::durable::{Fs, OpenFlags};
use elysiandb::journal::{self, Mode};

use crate::interrupted_start::Watched;
use crate::memfs::{MemFs, new_mem_fs};
use crate::tempdir::TempDir;

const SEGMENT_BYTES: usize = 1 << 10;
const SMALL: usize = 8;
const LARGE: usize = 2 * SEGMENT_BYTES;

type Written = BTreeMap<String, usize>;

fn open(dir: &Path, fs: impl Fs + 'static, mode: Mode) -> Result<Arc<Engine>, String> {
    let fs: Arc<dyn Fs> = Arc::new(fs);
    ariane::open(Options {
        folder: dir.to_path_buf(),
        shards: 4,
        durability: mode,
        segment_size: SEGMENT_BYTES as i64,
        fs: Some(fs),
        ..Options::default()
    })
    .map_err(|e| e.to_string())
}

fn run(dir: &Path, mem: &MemFs, mode: Mode, writes: &[(&str, usize)]) -> Written {
    let e =
        open(dir, mem.clone(), mode).unwrap_or_else(|err| panic!("cannot open the engine: {err}"));
    for &(key, size) in writes {
        e.kv_put(key.as_bytes(), &vec![b'x'; size], 0)
            .unwrap_or_else(|err| panic!("the write of {key} failed: {err}"));
    }
    let found = e
        .kv_keys()
        .into_iter()
        .map(|key| {
            let (value, _) = e
                .kv_get(&key)
                .unwrap_or_else(|| panic!("a listed key is missing"));
            (
                String::from_utf8_lossy(&key).into_owned(),
                value.ok().flatten().map_or(0, |v| v.len()),
            )
        })
        .collect();
    e.abandon();
    found
}

fn segment(dir: &Path, id: u32) -> PathBuf {
    dir.join(LOG_FOLDER).join(journal::segment_name(id))
}

fn content(mem: &MemFs, path: &Path) -> Option<Vec<u8>> {
    let f = mem.open_file(path, OpenFlags::RDONLY, 0).ok()?;
    let mut data = vec![0; f.size().unwrap_or(0) as usize];
    let _ = f.read_at(&mut data, 0);
    Some(data)
}

fn keys(written: &Written) -> Vec<&str> {
    written.keys().map(String::as_str).collect()
}

fn assert_kept_after_power_loss(dir: &Path, mem: &MemFs, written: &Written) {
    let after = mem.after_power_loss();
    assert_eq!(&run(dir, &after, Mode::Sync, &[]), written);
}

#[test]
fn writes_in_a_new_segment_after_a_restart_then_a_power_loss() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let mem = new_mem_fs();
    run(dir.path(), &mem, Mode::Sync, &[("first", SMALL)]);
    run(dir.path(), &mem, Mode::Write, &[("second", SMALL)]);
    let path = segment(dir.path(), 2);
    assert_ne!(
        content(&mem, &path),
        content(&mem.after_power_loss(), &path)
    );

    let written = run(dir.path(), &mem, Mode::Sync, &[("third", LARGE)]);
    assert_eq!(keys(&written), ["first", "second", "third"]);
    assert!(content(&mem, &segment(dir.path(), 3)).is_some());
    assert_kept_after_power_loss(dir.path(), &mem, &written);
}

#[test]
fn writes_after_an_unsynced_segment_and_a_restart_then_a_power_loss() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let mem = new_mem_fs();
    run(dir.path(), &mem, Mode::Write, &[("first", SMALL)]);
    let path = segment(dir.path(), 1);
    assert!(content(&mem.after_power_loss(), &path).is_none());

    let written = run(dir.path(), &mem, Mode::Sync, &[("second", SMALL)]);
    assert_eq!(keys(&written), ["first", "second"]);
    assert!(content(&mem, &segment(dir.path(), 2)).is_some());
    assert_kept_after_power_loss(dir.path(), &mem, &written);
}

#[test]
fn a_restart_with_a_segment_not_yet_in_the_folder_then_a_power_loss() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let mem = new_mem_fs();
    run(dir.path(), &mem, Mode::Sync, &[("first", SMALL)]);
    run(
        dir.path(),
        &mem,
        Mode::Write,
        &[("second", SMALL), ("third", LARGE)],
    );
    let path = segment(dir.path(), 3);
    assert!(content(&mem, &path).is_some());
    assert!(content(&mem.after_power_loss(), &path).is_none());

    let written = run(dir.path(), &mem, Mode::Sync, &[("fourth", LARGE)]);
    assert_eq!(keys(&written), ["first", "fourth", "second", "third"]);
    assert!(content(&mem, &segment(dir.path(), 4)).is_some());
    assert_kept_after_power_loss(dir.path(), &mem, &written);
}

#[test]
fn a_restart_with_a_short_last_segment_then_a_power_loss() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let mem = new_mem_fs();
    run(dir.path(), &mem, Mode::Sync, &[("first", SMALL)]);
    run(
        dir.path(),
        &mem,
        Mode::Write,
        &[("second", SMALL), ("third", LARGE)],
    );
    mem.mutate(&segment(dir.path(), 3), |n| {
        n.data.pop();
    });

    let written = run(dir.path(), &mem, Mode::Sync, &[("fourth", LARGE)]);
    assert_eq!(keys(&written), ["first", "fourth", "second"]);
    assert_kept_after_power_loss(dir.path(), &mem, &written);
}

#[test]
fn a_stop_between_a_cut_and_its_sync_then_writes_and_a_power_loss() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let mem = new_mem_fs();
    run(
        dir.path(),
        &mem,
        Mode::Sync,
        &[("first", SMALL), ("second", SMALL)],
    );
    let path = segment(dir.path(), 1);
    mem.mutate(&path, |n| {
        n.data.pop();
        n.synced = n.data.clone();
    });
    let short = content(&mem, &path);

    let mut stopped = None;
    for at in 1.. {
        let image = mem.after_process_crash();
        image.set_crash_at(at);
        if let Ok(e) = open(dir.path(), image.clone(), Mode::Sync) {
            e.abandon();
            break;
        }
        let left = image.after_process_crash();
        if content(&left, &path) != short && content(&left.after_power_loss(), &path) == short {
            stopped = Some(left);
        }
    }
    let mem = stopped.unwrap_or_else(|| panic!("no stop left the cut unsynced"));

    let written = run(dir.path(), &mem, Mode::Sync, &[("third", LARGE)]);
    assert_eq!(keys(&written), ["first", "third"]);
    assert!(content(&mem, &segment(dir.path(), 2)).is_some());
    assert_kept_after_power_loss(dir.path(), &mem, &written);
}

#[test]
fn what_a_restart_reads_back_is_kept_after_an_immediate_power_loss() {
    let _serial = crate::serial();
    for mode in [Mode::Sync, Mode::Write, Mode::Background] {
        let dir = TempDir::new();
        let mem = new_mem_fs();
        run(dir.path(), &mem, Mode::Sync, &[("first", SMALL)]);
        run(
            dir.path(),
            &mem,
            Mode::Write,
            &[("second", SMALL), ("third", LARGE)],
        );
        let path = segment(dir.path(), 3);
        assert!(content(&mem.after_power_loss(), &path).is_none());

        let found = run(dir.path(), &mem, mode, &[]);
        assert_eq!(keys(&found), ["first", "second", "third"]);
        assert_kept_after_power_loss(dir.path(), &mem, &found);
    }
}

#[test]
fn a_refused_sync_at_a_restart_refuses_the_start() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let mem = new_mem_fs();
    run(
        dir.path(),
        &mem,
        Mode::Write,
        &[("first", SMALL), ("second", LARGE)],
    );

    let data = dir
        .path()
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let folder_sync = format!("sync_dir {data}");

    for mode in [Mode::Sync, Mode::Write, Mode::Background] {
        let clean = Watched::new(&mem.after_process_crash(), 0);
        open(dir.path(), clean.clone(), mode)
            .unwrap_or_else(|err| panic!("cannot open the engine: {err}"))
            .abandon();
        let steps = clean.done();
        assert_eq!(
            steps,
            [
                "sync 000001.seg",
                "sync 000002.seg",
                "sync_dir log",
                folder_sync.as_str()
            ]
        );

        for at in 1..=steps.len() {
            let fs = Watched::failing(&mem.after_process_crash(), at);
            let refused = open(dir.path(), fs.clone(), mode)
                .err()
                .unwrap_or_else(|| panic!("{mode:?}, step {at}: the folder opened"));
            let start = if at == steps.len() {
                "refused"
            } else {
                "cannot replay the log: "
            };
            assert!(refused.starts_with(start), "{mode:?}, step {at}: {refused}");
            assert_eq!(fs.done(), steps[..at - 1], "{mode:?}, step {at}");
        }
    }
}

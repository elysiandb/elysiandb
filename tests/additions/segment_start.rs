use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

use elysiandb::ariane::{self, Engine, LOG_FOLDER, MANIFEST_FILE, Options};
use elysiandb::cmd;
use elysiandb::durable::{DirEntry, File, Fs, FsError, OpenFlags, OsFs};
use elysiandb::hash::crc32c;
use elysiandb::journal;

use crate::fresh_segment::{
    docs, filled, listed, loaded, logged_by, logged_by_a_start, long, manifest, marked, open_in,
    point_at, refusing, rewrite_manifest, steps_of_a_start, stopped,
};
use crate::interrupted_start::Watched;
use crate::memfs::{MemFs, new_mem_fs};
use crate::page_sync::{copy_tree, documents};
use crate::tempdir::TempDir;
use crate::unknown_records::{
    BATCH_HEADER, Logged, SEGMENT_HEADER, assert_incomplete, batches, body_of, check, checkpoint,
    close, damage, flush, folder_state, id_of, open, options, put, read, seed, segment, segments,
    shortened, write,
};

pub(crate) const REWRITTEN: &str =
    "has been written again from its file number, since its content matches this segment";
pub(crate) const BEYOND: &str = "has been written again, but the file is also damaged further on";
const CHECKED: &str = "is damaged: the next start writes it again, since the content of the file matches this segment.";
const FURTHER: &str = "The file is also damaged further on";
const UNPROVEN: &str = "Nothing was changed. If this file was moved or replaced, put the original back. Otherwise copy the whole data folder first, then restore a backup into an empty folder, or run `elysiandb repair-log --accept-loss`: it names the files to move out of the log folder before the loss can be accepted";
pub(crate) const EMPTY: &str =
    "the last log file is empty; no recorded write is known to be missing";
const TORN: &str = "The next start drops a torn batch of";
const LSN_JUMP: u64 = 1 << 32;
pub(crate) const UNLOADED: &str = "the start of a log segment is empty while data follows";
const UNLOADED_REPORT: &str = "the start of a log segment is empty while data follows: the file is kept but not loaded, and new writes go to a new segment. Confirmed writes may be missing: documents, keys, accounts and access rights may be missing or back to an earlier state. Keep a copy of the data folder and check what was written last";
const UNLOADED_CHECKED: &str = "the start of this file is empty while data follows. The next start keeps the file but does not load it, and new writes go to a new segment. Confirmed writes may be missing: documents, keys, accounts and access rights may be missing or back to an earlier state. Keep a copy of the data folder before you start.";
pub(crate) const SET_ASIDE: &str = "the log is damaged before its end";
const LISTED_ASIDE: &str = "Log files the next start sets aside and does not replay: 000003.seg\n";
pub(crate) const FULL_DISK: &str = "cannot start: the disk is full. The start of a log segment is empty, and the log files after it must be set aside before new writes are accepted. No data was deleted: free some disk space, then start again";
const DATED: &str = "2026-12-01T08:09:10Z";
const MODES: [journal::Mode; 3] = [
    journal::Mode::Sync,
    journal::Mode::Write,
    journal::Mode::Background,
];
pub(crate) const LOST_START: usize = 512;

pub(crate) fn header_of(id: u32) -> Vec<u8> {
    let mut header = b"ELYSLOG1".to_vec();
    header.extend_from_slice(&id.to_le_bytes());
    header.extend_from_slice(&1u32.to_le_bytes());
    header
}

fn hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}

fn refused(dir: &Path, id: u32, carried: Option<u32>, when: &str) {
    let state = match carried {
        Some(other) => format!("carries segment number {other} instead of {id}"),
        None => format!("is damaged and the file cannot be recognised as segment {id}"),
    };
    let message = format!(
        "the header of {} {state}. {UNPROVEN}",
        segment(dir, id).display()
    );
    assert_incomplete(dir, &message, when);
}

fn value_of(e: &Engine, key: &[u8]) -> Option<Vec<u8>> {
    e.kv_get(key).and_then(|(value, _)| value.ok().flatten())
}

fn content(mem: &MemFs, path: &Path) -> Vec<u8> {
    let f = mem
        .open_file(path, OpenFlags::RDONLY, 0)
        .unwrap_or_else(|err| panic!("cannot open {path:?}: {err}"));
    let size = f
        .size()
        .unwrap_or_else(|err| panic!("cannot read the size of {path:?}: {err}"));
    let mut data = vec![0; size as usize];
    assert_eq!(f.read_at(&mut data, 0).0, data.len(), "{path:?}");
    data
}

fn starts_healthy_before_the_damage(dir: &Path, when: &str) {
    let mem = loaded(dir);
    let e = open_in(dir, &mem);
    let expected = docs(&e);
    e.abandon();
    let e = open_in(dir, &mem.after_power_loss());
    assert!(docs(&e) == expected, "{when}");
    e.abandon();
}

struct Images {
    mem: MemFs,
    kept: Vec<String>,
    taken: Vec<(MemFs, Vec<String>)>,
}

impl Images {
    fn take(&mut self) {
        self.taken
            .push((self.mem.after_power_loss(), self.kept.clone()));
    }

    fn write(&mut self, e: &Engine, prefix: &str, count: usize) -> Vec<String> {
        (0..count)
            .map(|i| {
                let id = format!("{prefix}{i}");
                put(e, &id, &long(prefix));
                self.take();
                id
            })
            .collect()
    }

    fn checkpoint(&mut self, e: &Engine, written: Vec<String>) {
        checkpoint(e);
        self.kept.extend(written);
        self.take();
    }
}

fn in_write_mode(dir: &Path, mem: &MemFs) -> Arc<Engine> {
    let opts = Options {
        fs: Some(Arc::new(mem.clone())),
        durability: journal::Mode::Write,
        ..options(dir)
    };
    ariane::open(opts).unwrap_or_else(|err| panic!("cannot open the engine: {err}"))
}

#[test]
fn test_checkpointed_documents_survive_dropping_unsynced_data_in_write_mode() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let mem = new_mem_fs();
    mem.mkdir_all(&dir.path().join(LOG_FOLDER), 0o700)
        .unwrap_or_else(|err| panic!("{err}"));
    let mut images = Images {
        mem: mem.clone(),
        kept: Vec::new(),
        taken: Vec::new(),
    };

    let e = in_write_mode(dir.path(), &mem);
    images.take();
    let mut written = images.write(&e, "a", 12);
    e.kv_put(b"key", b"kept", 0)
        .unwrap_or_else(|err| panic!("{err}"));
    images.take();
    flush(&e);
    images.take();
    images.checkpoint(&e, std::mem::take(&mut written));
    let mut written = images.write(&e, "b", 12);
    images.checkpoint(&e, std::mem::take(&mut written));
    let mut written = images.write(&e, "c", 12);
    e.abandon();
    images.take();

    let e = in_write_mode(dir.path(), &mem);
    images.take();
    written.extend(images.write(&e, "d", 3));
    images.checkpoint(&e, written);
    images.write(&e, "f", 12);
    e.abandon();
    images.take();

    for (step, (image, kept)) in images.taken.iter().enumerate() {
        let e = in_write_mode(dir.path(), image);
        for id in kept {
            assert!(body_of(&e, id).is_some(), "image {step}: {id} is lost");
        }
        e.abandon();
    }
}

fn unfinished_checkpoint(dir: &Path) -> u64 {
    let e = open(dir);
    for i in 0..3 {
        put(&e, &id_of(i), "logged");
    }
    flush(&e);
    e.abandon();
    assert!(!dir.join(MANIFEST_FILE).exists());
    assert_eq!(segments(dir), [1]);
    let (code, text) = check(dir);
    assert_eq!(code, cmd::EXIT_DONE, "{text}");
    let last = text
        .split_once("last lsn ")
        .and_then(|(_, rest)| rest.split('.').next())
        .and_then(|number| number.parse().ok())
        .unwrap_or_else(|| panic!("no last lsn in {text}"));
    write(&segment(dir, 2), &[]);
    last
}

#[test]
fn test_what_was_written_before_the_checkpoint_is_still_read_after_a_start() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let e = open(dir.path());
    for i in 0..10 {
        put(&e, &id_of(i), "first");
    }
    e.kv_put(b"key", b"kept", 0)
        .unwrap_or_else(|err| panic!("{err}"));
    checkpoint(&e);
    for i in 0..3 {
        put(&e, &id_of(i), "logged");
    }
    flush(&e);
    e.abandon();
    assert_eq!(segments(dir.path()), [1]);
    let hit = segment(dir.path(), 1);
    let healthy = read(&hit);
    damage(&hit, 0);
    let damaged = read(&hit);

    let (code, text) = check(dir.path());
    assert_eq!(code, cmd::EXIT_DONE, "{text}");
    assert!(
        text.contains(&format!("The header of segment 1 {CHECKED}")),
        "{text}"
    );
    assert!(read(&hit) == damaged);

    let text = logged_by_a_start(dir.path());
    assert_eq!(text.matches(REWRITTEN).count(), 1, "{text}");
    assert!(!text.contains(BEYOND), "{text}");
    assert!(text.contains(&hex(&damaged[..16])), "{text}");
    assert!(read(&hit) == healthy);

    for start in 1..=2 {
        let e = open(dir.path());
        assert_eq!(value_of(&e, b"key").as_deref(), Some(&b"kept"[..]));
        for i in 0..3 {
            assert_eq!(body_of(&e, &id_of(i)).as_deref(), Some("logged"), "{start}");
        }
        for i in 3..10 {
            assert_eq!(body_of(&e, &id_of(i)).as_deref(), Some("first"), "{start}");
        }
        e.abandon();
    }
    let text = logged_by_a_start(dir.path());
    assert!(!text.contains("the header of a log segment"), "{text}");
    assert!(read(&hit) == healthy);
}

#[test]
fn test_a_header_is_written_again_wherever_the_checkpoint_stands() {
    let _serial = crate::serial();
    for logged in [0, 5] {
        let dir = TempDir::new();
        seed(dir.path(), logged);
        let hit = segment(dir.path(), 1);
        let healthy = read(&hit);
        damage(&hit, 0);

        let e = open(dir.path());
        for i in 0..10 {
            let wanted = if i < logged { "logged" } else { "first" };
            assert_eq!(body_of(&e, &id_of(i)).as_deref(), Some(wanted), "{logged}");
        }
        put(&e, "later", "changed");
        e.abandon();
        assert!(read(&hit) == healthy, "{logged}");

        let e = open(dir.path());
        assert_eq!(body_of(&e, "later").as_deref(), Some("changed"), "{logged}");
        e.abandon();
    }
}

#[test]
fn test_a_checkpoint_taken_during_a_write_still_recognises_the_segment() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    seed(dir.path(), 0);
    let logged = batches(dir.path(), 1);
    let at = logged[logged.len() - 2].offset;
    point_at(dir.path(), 1, at);
    let hit = segment(dir.path(), 1);
    let healthy = read(&hit);
    damage(&hit, 0);

    let e = open(dir.path());
    for i in 0..10 {
        assert_eq!(body_of(&e, &id_of(i)).as_deref(), Some("first"), "{i}");
    }
    e.abandon();
    assert!(read(&hit) == healthy);
}

#[test]
fn test_a_first_block_that_is_lost_is_reported() {
    let _serial = crate::serial();
    for later in [0, 2] {
        let dir = TempDir::new();
        let large = Options {
            segment_size: 64 << 10,
            ..options(dir.path())
        };
        let e = ariane::open(large).unwrap_or_else(|err| panic!("{err}"));
        for i in 0..30 {
            put(&e, &format!("o{i}"), &long("old"));
        }
        checkpoint(&e);
        for i in 0..later {
            put(&e, &format!("n{i}"), &long("new"));
        }
        flush(&e);
        e.abandon();
        assert_eq!(segments(dir.path()), [1]);
        let hit = segment(dir.path(), 1);
        let mut data = read(&hit);
        data[..4 << 10].fill(0);
        write(&hit, &data);

        let before = folder_state(dir.path());
        let (code, text) = check(dir.path());
        assert_eq!(code, cmd::EXIT_ERROR, "{later}: {text}");
        assert!(text.contains(FURTHER), "{later}: {text}");
        assert!(folder_state(dir.path()) == before, "{later}");

        let text = logged_by_a_start(dir.path());
        assert_eq!(text.matches(BEYOND).count(), 1, "{later}: {text}");
        assert!(!text.contains(REWRITTEN), "{later}: {text}");
        assert!(read(&hit)[..16] == header_of(1)[..], "{later}");
        assert!(read(&hit)[16..] == data[16..], "{later}");

        let e = open(dir.path());
        assert_eq!(body_of(&e, "o29"), Some(long("old")), "{later}");
        for i in 0..later {
            assert_eq!(body_of(&e, &format!("n{i}")), Some(long("new")));
        }
        e.abandon();
    }
}

#[test]
fn test_a_segment_written_after_the_checkpoint_is_recognised() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let next = filled(dir.path(), true) + 1;
    let mem = loaded(dir.path());
    let e = open_in(dir.path(), &mem);
    let expected = docs(&e);
    e.abandon();
    let hit = segment(dir.path(), next);
    let healthy = read(&hit);
    damage(&hit, 0);

    let e = open(dir.path());
    assert!(docs(&e) == expected);
    e.abandon();
    assert!(read(&hit) == healthy);
}

#[test]
fn test_a_segment_written_after_a_restart_is_recognised_by_its_numbers() {
    let _serial = crate::serial();
    for behind in [0, 1] {
        let dir = TempDir::new();
        let next = filled(dir.path(), false) + 1;
        let e = open(dir.path());
        put(&e, "x", "changed");
        e.abandon();
        assert_eq!(listed(dir.path()).last(), Some(&next));
        let first = batches(dir.path(), next)[0].lsn;
        let mut m = manifest(dir.path());
        assert!(first > m.lsn + LSN_JUMP, "{first} {}", m.lsn);
        m.lsn -= behind;
        rewrite_manifest(dir.path(), &m);
        let hit = segment(dir.path(), next);
        let healthy = read(&hit);
        damage(&hit, 0);

        if behind == 0 {
            let e = open(dir.path());
            assert_eq!(body_of(&e, "x").as_deref(), Some("changed"));
            e.abandon();
            assert!(read(&hit) == healthy);
        } else {
            refused(dir.path(), next, None, "a gap that is not a jump");
        }
    }
}

#[test]
fn test_another_number_in_the_header_of_the_right_file_is_refused() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let hit = filled(dir.path(), true);
    damage(&segment(dir.path(), hit), 8);

    refused(dir.path(), hit, Some(hit ^ 0xff), "one byte of the number");
}

#[test]
fn test_the_file_of_another_segment_is_refused() {
    let _serial = crate::serial();
    for (offset_of_hit, step) in [(0i32, -1i32), (0, 1), (1, -2), (1, 1)] {
        let dir = TempDir::new();
        let cited = filled(dir.path(), true);
        let hit = cited.saturating_add_signed(offset_of_hit);
        let other = hit.saturating_add_signed(step);
        write(
            &segment(dir.path(), hit),
            &read(&segment(dir.path(), other)),
        );

        refused(dir.path(), hit, Some(other), &format!("{other} as {hit}"));
    }
}

#[test]
fn test_the_file_before_a_new_segment_is_refused_in_its_place() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let e = open(dir.path());
    for i in 0..6 {
        put(&e, &id_of(i), "logged");
    }
    flush(&e);
    e.abandon();
    assert!(!dir.path().join(MANIFEST_FILE).exists());
    assert_eq!(segments(dir.path()), [1]);
    let logged = batches(dir.path(), 1);
    assert_eq!(logged.len(), 6);
    damage(
        &segment(dir.path(), 1),
        logged[3].offset + logged[3].size - 1,
    );

    let e = open(dir.path());
    assert_eq!(segments(dir.path()), [1, 2]);
    for i in 6..9 {
        put(&e, &id_of(i), "changed");
    }
    flush(&e);
    e.abandon();
    let m = manifest(dir.path());
    assert_eq!(
        (m.segment, m.offset, m.lsn),
        (2, 16, logged[2].lsn + LSN_JUMP)
    );
    assert_eq!(batches(dir.path(), 2)[0].lsn, m.lsn + 1);
    starts_healthy_before_the_damage(dir.path(), "healthy");

    let path = segment(dir.path(), 2);
    let healthy = read(&path);
    damage(&path, 0);
    let mem = loaded(dir.path());
    let e = open_in(dir.path(), &mem);
    for i in 6..9 {
        assert_eq!(body_of(&e, &id_of(i)).as_deref(), Some("changed"), "{i}");
    }
    e.abandon();
    assert!(content(&mem, &path)[..16] == healthy[..16]);

    let mut data = read(&segment(dir.path(), 1));
    write(&path, &data);
    refused(dir.path(), 2, Some(1), "1 as 2");

    data[0] ^= 0xff;
    write(&path, &data);
    refused(dir.path(), 2, None, "1 as 2, damaged");

    let mut m = m;
    m.lsn = logged[2].lsn;
    rewrite_manifest(dir.path(), &m);
    data[0] ^= 0xff;
    write(&path, &data);
    refused(dir.path(), 2, Some(1), "1 as 2, the number not raised");

    data[0] ^= 0xff;
    write(&path, &data);
    refused(
        dir.path(),
        2,
        None,
        "1 as 2, damaged, the number not raised",
    );
}

fn copy_of_a_set_aside_segment(dir: &Path, parts: usize) -> (Vec<u8>, Vec<Logged>) {
    let small = "y".repeat(200);
    let e = open(dir);
    put(&e, &id_of(0), &small);
    put(&e, &id_of(1), &small);
    flush(&e);
    let around = batches(dir, 1)[1].size - small.len();
    let large = "x".repeat(parts * small.len() + (parts - 1) * around);
    let mut written = 2;
    while listed(dir).len() < 2 {
        put(&e, &id_of(written), &large);
        written += 1;
    }
    for i in written..written + 2 {
        put(&e, &id_of(i), &large);
    }
    flush(&e);
    e.abandon();
    assert!(!dir.join(MANIFEST_FILE).exists());
    assert_eq!(listed(dir), [1, 2]);
    let first = batches(dir, 1);
    let before = first[first.len() - 2].lsn;
    let lost = &first[first.len() - 1];
    damage(&segment(dir, 1), lost.offset + lost.size - 1);
    let data = read(&segment(dir, 2));
    let copy = batches(dir, 2);
    assert_eq!(copy.len(), 3);
    assert_eq!(copy[0].lsn, before + 2);
    assert_eq!(copy[0].size, parts * (around + small.len()));

    let e = open(dir);
    assert_eq!(listed(dir), [1, 3]);
    for i in 0..parts {
        put(&e, &id_of(100 + i), &small);
    }
    checkpoint(&e);
    e.abandon();
    let m = manifest(dir);
    assert_eq!((m.segment, m.offset as usize), (3, copy[1].offset));
    assert_eq!(m.lsn, before + LSN_JUMP + parts as u64);
    starts_healthy_before_the_damage(dir, "before the copy");

    (data, copy)
}

#[test]
fn test_a_set_aside_copy_is_refused_in_place_of_the_new_segment() {
    let _serial = crate::serial();
    for (case, parts, starts_only) in [
        ("a batch of the copy ends at the place", 2, false),
        ("a batch of the copy starts at the place", 2, true),
        ("batches of the copy lead to the number", 3, false),
    ] {
        let dir = TempDir::new();
        let (mut data, copy) = copy_of_a_set_aside_segment(dir.path(), parts);
        if starts_only {
            data[copy[0].offset + copy[0].size - 1] ^= 0xff;
        }
        let path = segment(dir.path(), 3);
        write(&path, &data);
        refused(dir.path(), 3, Some(2), case);

        data[0] ^= 0xff;
        write(&path, &data);
        refused(dir.path(), 3, None, case);
    }
}

pub(crate) const SETUPS: [(journal::Mode, bool); 6] = [
    (journal::Mode::Sync, true),
    (journal::Mode::Sync, false),
    (journal::Mode::Write, true),
    (journal::Mode::Write, false),
    (journal::Mode::Background, true),
    (journal::Mode::Background, false),
];

fn started_in(dir: &Path, fs: Arc<dyn Fs>, (mode, recovery): (journal::Mode, bool)) -> Arc<Engine> {
    let opts = Options {
        fs: Some(fs),
        durability: mode,
        legacy_recovery: recovery,
        ..options(dir)
    };
    ariane::open(opts)
        .unwrap_or_else(|err| panic!("{mode:?} {recovery}: cannot open the engine: {err}"))
}

fn empty_folder(dir: &Path) -> MemFs {
    let mem = new_mem_fs();
    mem.mkdir_all(&dir.join(LOG_FOLDER), 0o700)
        .unwrap_or_else(|err| panic!("{err}"));
    mem
}

pub(crate) fn confirmed(e: &Engine, tag: &str, kept: &mut Vec<(String, String)>) {
    for i in 0..3 {
        let id = format!("{tag}-{i}");
        put(e, &id, &long(tag));
        kept.push((id, long(tag)));
    }
    flush(e);
}

fn holds_all(e: &Engine, kept: &[(String, String)], when: &str) {
    for (id, body) in kept {
        assert_eq!(body_of(e, id).as_ref(), Some(body), "{when}: {id}");
    }
}

fn has_file(mem: &MemFs, dir: &Path, ending: &str) -> bool {
    mem.list(dir).iter().any(|name| name.ends_with(ending))
}

#[test]
fn test_writes_between_power_cuts_without_a_checkpoint_are_all_kept() {
    let _serial = crate::serial();
    for setup in SETUPS {
        let dir = TempDir::new();
        let mut mem = empty_folder(dir.path());
        let mut kept = Vec::new();
        for cuts in 0..3 {
            let when = format!("{setup:?}, after {cuts} power cuts");
            let e = started_in(dir.path(), Arc::new(mem.clone()), setup);
            assert_eq!(e.replayed_records() > 0, cuts > 0, "{when}");
            holds_all(&e, &kept, &when);
            confirmed(&e, &format!("cut{cuts}"), &mut kept);
            e.abandon();
            assert!(!has_file(&mem, dir.path(), MANIFEST_FILE), "{when}");
            mem = mem.after_power_loss();
        }
        let e = started_in(dir.path(), Arc::new(mem.clone()), setup);
        holds_all(&e, &kept, &format!("{setup:?}, after 3 power cuts"));
        e.abandon();
    }
}

#[test]
fn test_a_power_cut_during_the_first_checkpoint_keeps_every_write() {
    let _serial = crate::serial();
    for setup in SETUPS {
        for (restarted, written) in [(false, true), (true, false), (true, true)] {
            let dir = TempDir::new();
            let mut base = empty_folder(dir.path());
            let mut before = Vec::new();
            if restarted {
                let e = started_in(dir.path(), Arc::new(base.clone()), setup);
                confirmed(&e, "before", &mut before);
                e.abandon();
                base = base.after_power_loss();
            }

            let mut cut_short = 0;
            for at in 1..500 {
                let what = format!("{setup:?}, {restarted} {written}, step {at}");
                let mem = base.after_process_crash();
                let fs = Watched::new(&mem, 0);
                let e = started_in(dir.path(), Arc::new(fs.clone()), setup);
                let mut kept = before.clone();
                if written {
                    confirmed(&e, "during", &mut kept);
                }
                fs.stop_after(at);
                let done = e.checkpoint().is_ok();
                e.abandon();
                if done {
                    break;
                }
                let mut mem = mem.after_power_loss();
                if has_file(&mem, dir.path(), MANIFEST_FILE) || !has_file(&mem, dir.path(), ".ckpt")
                {
                    continue;
                }
                cut_short += 1;

                for round in 0..2 {
                    let e = started_in(dir.path(), Arc::new(mem.clone()), setup);
                    holds_all(&e, &kept, &what);
                    confirmed(&e, &format!("after{round}"), &mut kept);
                    e.abandon();
                    mem = mem.after_power_loss();
                }
                let e = started_in(dir.path(), Arc::new(mem.clone()), setup);
                holds_all(&e, &kept, &what);
                e.abandon();
            }
            assert!(cut_short > 0, "{setup:?}, {restarted} {written}");
        }
    }
}

#[test]
fn test_a_header_with_another_number_and_nothing_after_it_is_refused() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    seed(dir.path(), 3);
    starts_healthy_before_the_damage(dir.path(), "healthy");
    let next = segments(dir.path()).pop().unwrap_or_default() + 1;
    write(&segment(dir.path(), next), &header_of(next + 5));

    refused(dir.path(), next, Some(next + 5), "nothing after the header");
}

#[test]
fn test_an_unused_last_segment_does_not_stop_the_start() {
    let _serial = crate::serial();
    for (checkpointed, size) in [(true, 0), (true, 10), (true, 16), (false, 0), (false, 16)] {
        let dir = TempDir::new();
        let e = open(dir.path());
        put(&e, "a", "first");
        if checkpointed {
            checkpoint(&e);
        }
        flush(&e);
        e.abandon();
        let next = segments(dir.path()).pop().unwrap_or_default() + 1;
        write(&segment(dir.path(), next), &vec![0; size]);
        starts_healthy_before_the_damage(dir.path(), &format!("{checkpointed} {size}"));

        let e = open(dir.path());
        assert_eq!(body_of(&e, "a").as_deref(), Some("first"), "{size}");
        e.abandon();
    }
}

#[test]
fn test_an_empty_segment_that_is_still_used_is_refused() {
    let _serial = crate::serial();
    for case in ["by a document", "by a key", "by the checkpoint place"] {
        let dir = TempDir::new();
        let e = open(dir.path());
        if case == "by a key" {
            e.kv_put(b"key", b"", 0)
                .unwrap_or_else(|err| panic!("{err}"));
        } else {
            put(&e, "a", "first");
        }
        checkpoint(&e);
        e.abandon();
        starts_healthy_before_the_damage(dir.path(), case);
        if case != "by the checkpoint place" {
            point_at(dir.path(), 1, 16);
        }
        write(&segment(dir.path(), 1), &[]);
        if case == "by the checkpoint place" {
            assert_incomplete(dir.path(), &shortened(1), case);
            marked(dir.path(), 1);
            assert_incomplete(dir.path(), &shortened(1), case);
            continue;
        }

        refused(dir.path(), 1, None, case);
    }
}

#[test]
fn test_a_segment_shorter_than_the_checkpoint_is_refused_when_not_recognised() {
    let _serial = crate::serial();
    for case in [
        "no bytes",
        "10 zeros",
        "16 zeros",
        "short and damaged",
        "other number",
    ] {
        let dir = TempDir::new();
        seed(dir.path(), 0);
        starts_healthy_before_the_damage(dir.path(), case);
        let at = manifest(dir.path()).offset as usize;
        let path = segment(dir.path(), 1);
        let mut data = read(&path);
        let carried = match case {
            "no bytes" => {
                data.clear();
                None
            }
            "10 zeros" => {
                data = vec![0; 10];
                None
            }
            "16 zeros" => {
                data = vec![0; 16];
                None
            }
            "short and damaged" => {
                data.truncate(at - 1);
                data[0] ^= 0xff;
                None
            }
            _ => {
                data = header_of(7);
                Some(7)
            }
        };
        write(&path, &data);
        assert_incomplete(dir.path(), &shortened(1), case);
        marked(dir.path(), 1);
        assert_incomplete(dir.path(), &shortened(1), case);
        point_at(dir.path(), 1, 16);

        refused(dir.path(), 1, carried, case);
    }
}

#[test]
fn test_the_first_write_after_an_empty_checkpoint_can_be_lost() {
    let _serial = crate::serial();
    for size in [0, 10] {
        let dir = TempDir::new();
        let e = open(dir.path());
        checkpoint(&e);
        put(&e, "a", "first");
        flush(&e);
        e.abandon();
        point_at(dir.path(), 1, 16);
        write(&segment(dir.path(), 1), &header_of(1)[..size]);

        let e = open(dir.path());
        assert!(body_of(&e, "a").is_none(), "{size}");
        put(&e, "b", "changed");
        e.abandon();
        let e = open(dir.path());
        assert_eq!(body_of(&e, "b").as_deref(), Some("changed"), "{size}");
        e.abandon();
    }
}

#[test]
fn test_a_new_folder_starts_again_after_a_stop() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    open(dir.path()).abandon();
    starts_healthy_before_the_damage(dir.path(), "new");

    close(open(dir.path()));
}

#[test]
fn test_a_first_checkpoint_that_was_not_finished_cites_only_later_numbers() {
    let _serial = crate::serial();
    for (ahead, used) in [(0, false), (1, true), (LSN_JUMP, false)] {
        let dir = TempDir::new();
        let last = unfinished_checkpoint(dir.path());
        starts_healthy_before_the_damage(dir.path(), "healthy");
        let name = format!("kv-{:016}.ckpt", last + ahead);
        write(&dir.path().join(name), &[]);

        if used {
            refused(dir.path(), 2, None, "a later number");
        } else {
            let e = open(dir.path());
            assert_eq!(body_of(&e, &id_of(2)).as_deref(), Some("logged"), "{ahead}");
            e.abandon();
        }
    }
}

#[test]
fn test_a_checkpoint_of_an_earlier_format_cites_every_segment() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    unfinished_checkpoint(dir.path());
    write(
        &dir.path().join("checkpoint-0000000000000192.ckpt"),
        b"kept",
    );

    refused(dir.path(), 2, None, "an earlier checkpoint");

    std::fs::remove_file(segment(dir.path(), 2)).unwrap_or_else(|err| panic!("{err}"));
    starts_healthy_before_the_damage(dir.path(), "without the empty segment");
}

#[test]
fn test_a_refusal_on_a_later_segment_changes_nothing() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let hit = filled(dir.path(), false);
    let e = open(dir.path());
    put(&e, "x", "changed");
    e.abandon();
    starts_healthy_before_the_damage(dir.path(), "healthy");
    damage(&segment(dir.path(), hit), 0);
    write(&segment(dir.path(), hit + 1), &header_of(hit + 7));

    refused(
        dir.path(),
        hit + 1,
        Some(hit + 7),
        "after a header to repair",
    );
}

#[test]
fn test_every_stop_while_a_header_is_written_again_ends_the_same() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    seed(dir.path(), 5);
    let base = loaded(dir.path());
    let e = open_in(dir.path(), &base.after_process_crash());
    let expected = docs(&e);
    e.abandon();
    let path = segment(dir.path(), 1);
    let healthy = read(&path);
    damage(&path, 0);
    let base = loaded(dir.path());

    let steps = steps_of_a_start(dir.path(), &base.after_process_crash());
    let place = |what: &str| {
        let found = steps.iter().position(|s| s == what);
        found.unwrap_or_else(|| panic!("no step {what:?} in {steps:?}"))
    };
    let made = place(&format!("sync {}", journal::segment_name(2)));
    let written = place(&format!("write {}", journal::segment_name(1)));
    let synced = place(&format!("sync {}", journal::segment_name(1)));
    assert!(made < written && written < synced, "{steps:?}");

    for first in 1..=steps.len() {
        for power in [false, true] {
            let what = format!("step {first}, power loss {power}");
            let mut mem = base.after_process_crash();
            stopped(dir.path(), &mem, first);
            if power {
                mem = mem.after_power_loss();
            }

            let e = open_in(dir.path(), &mem);
            assert!(docs(&e) == expected, "{what}");
            put(&e, "w1", "changed");
            e.abandon();
            let e = open_in(dir.path(), &mem);
            assert_eq!(body_of(&e, "w1").as_deref(), Some("changed"), "{what}");
            e.abandon();
            assert!(content(&mem, &path)[..16] == healthy[..16], "{what}");
        }
    }
}

#[test]
fn test_compaction_runs_after_a_header_was_written_again() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let hit = filled(dir.path(), true);
    let mem = loaded(dir.path());
    let e = open_in(dir.path(), &mem);
    let expected = docs(&e);
    e.abandon();
    damage(&segment(dir.path(), hit), 0);

    let e = open(dir.path());
    e.compact(1000).unwrap_or_else(|err| panic!("{err}"));
    checkpoint(&e);
    assert!(docs(&e) == expected);
    close(e);

    let e = open(dir.path());
    assert!(docs(&e) == expected);
    close(e);
}

#[test]
fn test_a_check_still_names_the_unfinished_last_batch_of_a_file_damaged_further_on() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let large = Options {
        segment_size: 64 << 10,
        ..options(dir.path())
    };
    let e = ariane::open(large).unwrap_or_else(|err| panic!("{err}"));
    for i in 0..30 {
        put(&e, &format!("o{i}"), &long("old"));
    }
    checkpoint(&e);
    put(&e, "n", &long("new"));
    flush(&e);
    e.abandon();
    assert_eq!(segments(dir.path()), [1]);
    let hit = segment(dir.path(), 1);
    let mut data = read(&hit);
    data[..4 << 10].fill(0);
    data.truncate(data.len() - 3);
    write(&hit, &data);

    let (code, text) = check(dir.path());
    assert_eq!(code, cmd::EXIT_ERROR, "{text}");
    assert!(text.contains(FURTHER), "{text}");
    assert!(text.contains(TORN), "{text}");
}

#[test]
fn test_a_file_whose_batch_ends_at_the_checkpoint_place_is_not_taken_for_another() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let e = open(dir.path());
    let mut written = 0;
    while !segment(dir.path(), 5).exists() {
        assert!(written < 120, "{:?}", segments(dir.path()));
        put(&e, &id_of(written), &long("same"));
        written += 1;
    }
    checkpoint(&e);
    e.abandon();
    let third = |id: u32| {
        let batch = batches(dir.path(), id)[2].clone();
        (batch.offset + batch.size, batch.lsn)
    };
    let (at, lsn) = third(3);
    assert_eq!(third(2).0, at);
    assert_eq!(third(4).0, at);
    let mut m = manifest(dir.path());
    m.segment = 3;
    m.offset = at as u32;
    m.lsn = lsn;
    rewrite_manifest(dir.path(), &m);
    let path = segment(dir.path(), 3);
    let healthy = read(&path);

    damage(&path, 0);
    let mem = loaded(dir.path());
    open_in(dir.path(), &mem).abandon();
    assert!(content(&mem, &path)[..16] == healthy[..16]);

    for other in [2, 4] {
        let mut data = read(&segment(dir.path(), other));
        write(&path, &data);
        refused(dir.path(), 3, Some(other), &format!("{other} as 3"));

        data[0] ^= 0xff;
        write(&path, &data);
        refused(dir.path(), 3, None, &format!("{other} as 3, damaged"));
    }
}

fn append_uvarint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn earlier_format(dir: &Path, last: u64, at: (u32, usize), keyed: Option<u32>) {
    let mut data = b"ELYCKPT1".to_vec();
    let keys = u64::from(keyed.is_some());
    for v in [1, last, u64::from(at.0), at.1 as u64, 0, 0, keys] {
        append_uvarint(&mut data, v);
    }
    if let Some(segment) = keyed {
        append_uvarint(&mut data, 3);
        data.extend_from_slice(b"key");
        for v in [last, 0, u64::from(segment), 0, 0] {
            append_uvarint(&mut data, v);
        }
    }
    let sum = crc32c::checksum(&data);
    data.extend_from_slice(&sum.to_le_bytes());
    let name = "checkpoint-0000000000000001.ckpt";
    write(&dir.join(name), &data);
    let manifest = format!(
        r#"{{"format": 1, "checkpoint": "{name}", "lsn": {last}, "segment": {}, "offset": {}, "created_at": "2026-11-04T13:07:24Z"}}"#,
        at.0, at.1
    );
    write(&dir.join(MANIFEST_FILE), manifest.as_bytes());
}

#[test]
fn test_an_earlier_format_refuses_an_empty_last_segment_only_when_it_is_used() {
    let _serial = crate::serial();
    for case in ["not used", "by the checkpoint place", "by a key"] {
        let dir = TempDir::new();
        let last = unfinished_checkpoint(dir.path());
        let end = read(&segment(dir.path(), 1)).len();
        let at = if case == "by the checkpoint place" {
            (2, 100)
        } else {
            (1, end)
        };
        let keyed = (case == "by a key").then_some(2);
        earlier_format(dir.path(), last, at, keyed);

        if case == "by the checkpoint place" {
            assert_incomplete(dir.path(), &shortened(2), case);
            marked(dir.path(), 2);
            assert_incomplete(dir.path(), &shortened(2), case);
            continue;
        }

        if case == "not used" {
            let text = logged_by_a_start(dir.path());
            assert_eq!(text.matches(EMPTY).count(), 1, "{text}");
        } else {
            refused(dir.path(), 2, None, case);
        }
    }
}

#[test]
fn test_a_folder_of_the_earlier_format_starts_with_an_unused_empty_last_segment() {
    let _serial = crate::serial();
    let fixture =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/compat/testdata/pr-format1/format1");
    let tmp = TempDir::new();
    let reference = tmp.path().join("reference");
    copy_tree(&fixture, &reference);
    let e = open(&reference);
    let wanted = documents(&e);
    assert!(wanted > 0, "the fixture holds nothing");
    e.abandon();

    for size in [0, 10, 16] {
        let dir = tmp.path().join(format!("empty-{size}"));
        copy_tree(&fixture, &dir);
        write(&segment(&dir, 2), &vec![0; size]);

        let text = logged_by_a_start(&dir);
        assert_eq!(text.matches(EMPTY).count(), 1, "{size}: {text}");

        let e = open(&dir);
        assert_eq!(documents(&e), wanted, "{size}");
        e.abandon();
    }
}

pub(crate) fn lose_the_start(path: &Path) -> Vec<u8> {
    let mut data = read(path);
    assert!(data[LOST_START..].iter().any(|&b| b != 0), "{path:?}");
    data[..LOST_START].fill(0);
    write(path, &data);
    data
}

fn emptied_start(dir: &Path) -> Vec<u8> {
    let e = open(dir);
    put(&e, "a", "first");
    checkpoint(&e);
    let mut i = 0;
    while !listed(dir).contains(&2) {
        put(&e, &format!("k{i}"), &long("kept"));
        i += 1;
    }
    for i in 0..3 {
        put(&e, &format!("u{i}"), &long("unconfirmed"));
    }
    flush(&e);
    e.abandon();
    lose_the_start(&segment(dir, 2))
}

fn kept_as(dir: &Path, name: &str) -> PathBuf {
    dir.join(LOG_FOLDER).join(name)
}

fn holds_what_came_before(e: &Engine, when: &str) {
    assert_eq!(body_of(e, "a").as_deref(), Some("first"), "{when}");
    assert_eq!(body_of(e, "k0"), Some(long("kept")), "{when}");
    assert_eq!(body_of(e, "u0"), None, "{when}");
    assert_eq!(body_of(e, "u2"), None, "{when}");
}

fn copies(dir: &Path, mem: &MemFs) -> Vec<PathBuf> {
    mem.list(&dir.join(LOG_FOLDER))
        .into_iter()
        .filter(|name| name.contains(".damaged"))
        .map(PathBuf::from)
        .collect()
}

#[test]
fn test_a_segment_with_an_empty_start_is_kept_and_not_loaded() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let data = emptied_start(dir.path());
    let kept = kept_as(dir.path(), "000002.seg.damaged");

    let before = folder_state(dir.path());
    let (code, text) = check(dir.path());
    assert_eq!(code, cmd::EXIT_ERROR, "{text}");
    assert!(
        text.contains(&format!("Segment 2: {UNLOADED_CHECKED}\n")),
        "{text}"
    );
    assert!(!text.contains(UNLOADED), "{text}");
    assert!(!text.contains("The log replays cleanly"), "{text}");
    assert!(folder_state(dir.path()) == before);

    let text = logged_by_a_start(dir.path());
    assert_eq!(text.matches(UNLOADED).count(), 1, "{text}");
    assert!(text.contains("000002.seg.damaged"), "{text}");
    assert!(!segment(dir.path(), 2).exists());
    assert!(read(&kept) == data);

    for round in 0..2 {
        let text = logged_by_a_start(dir.path());
        assert!(!text.contains(UNLOADED), "{round}: {text}");
        let e = open(dir.path());
        holds_what_came_before(&e, "restart");
        put(&e, &format!("later{round}"), &long("later"));
        e.abandon();
    }
    for round in 0..2 {
        let e = open(dir.path());
        put(&e, &format!("checked{round}"), &long("checked"));
        checkpoint(&e);
        close(e);
        assert!(read(&kept) == data, "{round}");
    }

    let e = open(dir.path());
    holds_what_came_before(&e, "after two checkpoints");
    for round in 0..2 {
        assert_eq!(body_of(&e, &format!("later{round}")), Some(long("later")));
    }
    e.abandon();
}

#[test]
fn test_a_copy_of_the_same_name_is_not_written_over() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let data = emptied_start(dir.path());
    let older = kept_as(dir.path(), "000002.seg.damaged");
    write(&older, b"older");
    let numbered = kept_as(dir.path(), "000002.seg.damaged.2");

    let text = logged_by_a_start(dir.path());
    assert!(text.contains("000002.seg.damaged.2"), "{text}");
    for _ in 0..2 {
        let e = open(dir.path());
        holds_what_came_before(&e, "restart");
        checkpoint(&e);
        close(e);
    }
    assert_eq!(read(&older), b"older");
    assert!(read(&numbered) == data);
}

#[test]
fn test_a_numbered_copy_stands_for_its_segment() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    open(dir.path()).abandon();
    std::fs::create_dir_all(dir.path().join(LOG_FOLDER)).unwrap_or_else(|err| panic!("{err}"));
    write(&kept_as(dir.path(), "000001.seg.damaged.2"), b"kept");

    let e = open(dir.path());
    put(&e, "a", "first");
    e.abandon();
    assert_eq!(listed(dir.path()), [2]);
}

#[test]
fn test_a_kept_segment_at_the_checkpoint_place_is_not_reported_missing() {
    let _serial = crate::serial();
    for older in [false, true] {
        let dir = TempDir::new();
        emptied_start(dir.path());
        point_at(dir.path(), 2, 16);
        let manifest_file = dir.path().join(MANIFEST_FILE);
        let before = read(&manifest_file);
        let first = kept_as(dir.path(), "000002.seg.damaged");
        if older {
            write(&first, b"older");
        }
        open(dir.path()).abandon();
        assert!(!segment(dir.path(), 2).exists(), "{older}");
        if older {
            std::fs::remove_file(&first).unwrap_or_else(|err| panic!("{err}"));
        }
        write(&manifest_file, &before);

        let e = open(dir.path());
        assert_eq!(body_of(&e, "a").as_deref(), Some("first"), "{older}");
        e.abandon();
    }
}

#[test]
fn test_a_first_segment_with_an_empty_start_is_not_reported_missing_later() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let e = open(dir.path());
    for i in 0..3 {
        put(&e, &format!("u{i}"), &long("unconfirmed"));
    }
    flush(&e);
    e.abandon();
    let data = lose_the_start(&segment(dir.path(), 1));

    open(dir.path()).abandon();
    std::fs::remove_file(dir.path().join(MANIFEST_FILE)).unwrap_or_else(|err| panic!("{err}"));

    let e = open(dir.path());
    assert_eq!(body_of(&e, "u0"), None);
    e.abandon();
    assert!(read(&kept_as(dir.path(), "000001.seg.damaged")) == data);
}

#[test]
fn test_every_stop_while_an_emptied_segment_is_kept_leaves_one_copy() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let data = emptied_start(dir.path());
    let base = loaded(dir.path());
    let path = segment(dir.path(), 2);

    let steps = steps_of_a_start(dir.path(), &base.after_process_crash());
    for first in 1..=steps.len() {
        for power in [false, true] {
            let what = format!("step {first}, power loss {power}");
            let mut mem = base.after_process_crash();
            stopped(dir.path(), &mem, first);
            if power {
                mem = mem.after_power_loss();
            }

            let e = open_in(dir.path(), &mem);
            holds_what_came_before(&e, &what);
            put(&e, "w1", "changed");
            e.abandon();
            for _ in 0..2 {
                let e = open_in(dir.path(), &mem);
                assert_eq!(body_of(&e, "w1").as_deref(), Some("changed"), "{what}");
                checkpoint(&e);
                e.abandon();
            }

            let kept = copies(dir.path(), &mem);
            assert_eq!(kept.len(), 1, "{what}: {kept:?}");
            assert!(content(&mem, &kept[0]) == data, "{what}");
            assert!(
                !mem.list(&dir.path().join(LOG_FOLDER))
                    .contains(&path.display().to_string()),
                "{what}"
            );
        }
    }
}

#[test]
fn test_a_full_disk_does_not_refuse_an_emptied_segment() {
    let _serial = crate::serial();
    for written_only in [false, true] {
        let dir = TempDir::new();
        let data = emptied_start(dir.path());
        let mem = loaded(dir.path()).after_power_loss();
        let path = segment(dir.path(), 2);
        mem.set_quota(0);

        for round in 0..2 {
            let e = open_in(dir.path(), &mem);
            holds_what_came_before(&e, &format!("full disk {round}"));
            e.abandon();
            assert!(content(&mem, &path) == data, "{round}");
            assert!(copies(dir.path(), &mem).is_empty(), "{round}");
        }

        let e = open_in(dir.path(), &mem);
        mem.set_quota(-1);
        put(&e, "w1", "changed");
        if !written_only {
            checkpoint(&e);
            let kept = copies(dir.path(), &mem);
            assert_eq!(kept.len(), 1, "{kept:?}");
            assert!(content(&mem, &kept[0]) == data);
        }
        e.abandon();

        for _ in 0..2 {
            let e = open_in(dir.path(), &mem);
            holds_what_came_before(&e, "with room");
            assert_eq!(body_of(&e, "w1").as_deref(), Some("changed"));
            checkpoint(&e);
            e.abandon();
        }
        let kept = copies(dir.path(), &mem);
        assert_eq!(kept.len(), 1, "{written_only}: {kept:?}");
        assert!(content(&mem, &kept[0]) == data, "{written_only}");
    }
}

struct NoRoomToRename {
    mem: MemFs,
    refused: AtomicBool,
}

impl Fs for NoRoomToRename {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        self.mem.open_file(path, flags, mode)
    }

    fn remove(&self, path: &Path) -> Result<(), FsError> {
        self.mem.remove(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<(), FsError> {
        let kept = to.extension().is_some_and(|e| e == "damaged");
        if kept && !self.refused.swap(true, Ordering::SeqCst) {
            return Err(FsError::errno(libc::ENOSPC));
        }
        self.mem.rename(from, to)
    }

    fn read_dir(&self, path: &Path) -> Result<Vec<DirEntry>, FsError> {
        self.mem.read_dir(path)
    }

    fn mkdir_all(&self, path: &Path, mode: u32) -> Result<(), FsError> {
        self.mem.mkdir_all(path, mode)
    }

    fn sync_dir(&self, path: &Path) -> Result<(), FsError> {
        self.mem.sync_dir(path)
    }
}

#[test]
fn test_a_full_disk_at_the_rename_does_not_refuse_the_start() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let data = emptied_start(dir.path());
    let mem = loaded(dir.path()).after_power_loss();
    let fs = NoRoomToRename {
        mem: mem.clone(),
        refused: AtomicBool::new(false),
    };
    let opts = Options {
        fs: Some(Arc::new(fs)),
        durability: journal::Mode::Sync,
        ..options(dir.path())
    };

    let e = ariane::open(opts).unwrap_or_else(|err| panic!("cannot open the engine: {err}"));
    holds_what_came_before(&e, "no room to rename");
    e.abandon();

    let kept = copies(dir.path(), &mem);
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert!(content(&mem, &kept[0]) == data);
}

#[test]
fn test_an_emptied_segment_that_is_used_is_refused() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let e = open(dir.path());
    for i in 0..3 {
        put(&e, &format!("o{i}"), &long("old"));
    }
    checkpoint(&e);
    e.abandon();
    point_at(dir.path(), 1, 16);
    lose_the_start(&segment(dir.path(), 1));

    refused(dir.path(), 1, None, "used by documents");
}

#[test]
fn test_one_byte_left_in_the_first_block_is_refused() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let mut data = emptied_start(dir.path());
    data[LOST_START - 1] = 1;
    write(&segment(dir.path(), 2), &data);

    refused(dir.path(), 2, None, "not an empty first block");
}

struct Faults {
    mem: MemFs,
    no_room_to_keep: AtomicBool,
    no_room_to_sync_once: AtomicBool,
    kept: AtomicBool,
    refused: AtomicUsize,
    no_room_for: AtomicU32,
}

impl Faults {
    fn over(mem: &MemFs) -> Arc<Faults> {
        Arc::new(Faults {
            mem: mem.clone(),
            no_room_to_keep: AtomicBool::new(false),
            no_room_to_sync_once: AtomicBool::new(false),
            kept: AtomicBool::new(false),
            refused: AtomicUsize::new(0),
            no_room_for: AtomicU32::new(0),
        })
    }

    fn refuse(&self) -> FsError {
        self.refused.fetch_add(1, Ordering::SeqCst);
        FsError::errno(libc::ENOSPC)
    }
}

impl Fs for Faults {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        self.mem.open_file(path, flags, mode)
    }

    fn remove(&self, path: &Path) -> Result<(), FsError> {
        self.mem.remove(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<(), FsError> {
        let keeping = to.display().to_string().contains(".damaged");
        let held = self.no_room_for.load(Ordering::SeqCst);
        let named = held != 0
            && from
                .display()
                .to_string()
                .ends_with(&journal::segment_name(held));
        if keeping && (named || self.no_room_to_keep.load(Ordering::SeqCst)) {
            return Err(self.refuse());
        }
        self.mem.rename(from, to)?;
        if keeping {
            self.kept.store(true, Ordering::SeqCst);
        }
        Ok(())
    }

    fn read_dir(&self, path: &Path) -> Result<Vec<DirEntry>, FsError> {
        self.mem.read_dir(path)
    }

    fn mkdir_all(&self, path: &Path, mode: u32) -> Result<(), FsError> {
        self.mem.mkdir_all(path, mode)
    }

    fn sync_dir(&self, path: &Path) -> Result<(), FsError> {
        if self.kept.load(Ordering::SeqCst)
            && self.no_room_to_sync_once.swap(false, Ordering::SeqCst)
        {
            return Err(self.refuse());
        }
        self.mem.sync_dir(path)
    }
}

fn synced_on(dir: &Path, fs: Arc<dyn Fs>) -> Options {
    Options {
        fs: Some(fs),
        durability: journal::Mode::Sync,
        ..options(dir)
    }
}

fn open_on(dir: &Path, fs: Arc<dyn Fs>) -> Arc<Engine> {
    ariane::open(synced_on(dir, fs)).unwrap_or_else(|err| panic!("cannot open the engine: {err}"))
}

fn open_as(dir: &Path, mode: journal::Mode) -> Arc<Engine> {
    let opts = Options {
        durability: mode,
        ..options(dir)
    };
    ariane::open(opts).unwrap_or_else(|err| panic!("{mode:?}: cannot open the engine: {err}"))
}

pub(crate) fn files_of(mem: &MemFs, dir: &Path) -> Vec<(String, Vec<u8>)> {
    mem.list(dir)
        .into_iter()
        .map(|name| {
            let data = content(mem, Path::new(&name));
            (name, data)
        })
        .collect()
}

fn lost_first_segment(dir: &Path) -> Vec<u8> {
    let e = open(dir);
    for i in 0..3 {
        put(&e, &format!("u{i}"), &long("unconfirmed"));
    }
    flush(&e);
    e.abandon();
    lose_the_start(&segment(dir, 1))
}

#[test]
fn test_the_report_of_an_emptied_segment_names_the_file_and_the_last_checkpoint() {
    let _serial = crate::serial();
    for (case, created_at) in [
        ("dated", Some(DATED)),
        ("no date", Some("")),
        ("a date that cannot be read", Some("yesterday")),
        ("no checkpoint", None),
    ] {
        let dir = TempDir::new();
        let file = match created_at {
            Some(at) => {
                emptied_start(dir.path());
                let mut m = manifest(dir.path());
                m.created_at = at.as_bytes().to_vec();
                rewrite_manifest(dir.path(), &m);
                "000002.seg.damaged"
            }
            None => {
                lost_first_segment(dir.path());
                "000001.seg.damaged"
            }
        };

        let text = logged_by_a_start(dir.path());
        assert_eq!(text.matches(UNLOADED_REPORT).count(), 1, "{case}: {text}");
        assert!(text.contains(file), "{case}: {text}");
        if created_at == Some(DATED) {
            assert!(text.contains("last_checkpoint="), "{case}: {text}");
            assert!(text.contains(DATED), "{case}: {text}");
        } else {
            assert!(!text.contains("last_checkpoint"), "{case}: {text}");
        }
    }
}

#[test]
fn test_a_full_disk_that_defers_the_rename_keeps_the_file_until_the_next_start() {
    let _serial = crate::serial();
    for all_full in [false, true] {
        let dir = TempDir::new();
        let data = emptied_start(dir.path());
        let mem = loaded(dir.path()).after_power_loss();
        let path = segment(dir.path(), 2);
        let fs = Faults::over(&mem);
        if all_full {
            mem.set_quota(0);
        } else {
            fs.no_room_to_keep.store(true, Ordering::SeqCst);
        }
        let mut kept = Vec::new();

        let mut opened = None;
        let text = logged_by(|| opened = Some(open_on(dir.path(), fs.clone())));
        let e = opened.unwrap_or_else(|| panic!("the engine did not open"));
        assert_eq!(text.matches(UNLOADED_REPORT).count(), 1, "{text}");
        assert!(text.contains("000002.seg"), "{text}");
        assert!(!text.contains("000002.seg.damaged"), "{text}");
        holds_what_came_before(&e, "full disk");
        if !all_full {
            confirmed(&e, "full", &mut kept);
        }

        let refused = fs.refused.load(Ordering::SeqCst);
        assert!(e.checkpoint().is_err(), "{all_full}");
        if !all_full {
            assert!(refused > 0, "no rename was refused");
            assert!(fs.refused.load(Ordering::SeqCst) > refused);
        }
        assert!(content(&mem, &path) == data, "{all_full}");
        assert!(copies(dir.path(), &mem).is_empty(), "{all_full}");

        mem.set_quota(-1);
        fs.no_room_to_keep.store(false, Ordering::SeqCst);
        confirmed(&e, "back", &mut kept);
        assert!(content(&mem, &path) == data, "{all_full}");
        assert!(copies(dir.path(), &mem).is_empty(), "{all_full}");
        e.abandon();

        if all_full {
            mem.set_quota(0);
            let e = open_in(dir.path(), &mem);
            mem.set_quota(-1);
            holds_all(&e, &kept, "full disk again");
            assert!(content(&mem, &path) == data);
            confirmed(&e, "again", &mut kept);
            e.abandon();
        }

        for round in 0..2 {
            let e = open_in(dir.path(), &mem);
            holds_what_came_before(&e, "with room");
            holds_all(&e, &kept, "with room");
            confirmed(&e, &format!("after{round}"), &mut kept);
            e.abandon();
        }
        let copied = copies(dir.path(), &mem);
        assert_eq!(copied.len(), 1, "{all_full}: {copied:?}");
        assert!(content(&mem, &copied[0]) == data, "{all_full}");
        assert!(!has_file(&mem, dir.path(), "000002.seg"), "{all_full}");
    }
}

#[test]
fn test_a_failed_folder_sync_after_the_rename_reports_the_new_name() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let data = emptied_start(dir.path());
    let mem = loaded(dir.path()).after_power_loss();
    let fs = Faults::over(&mem);
    fs.no_room_to_sync_once.store(true, Ordering::SeqCst);

    let text = logged_by(|| open_on(dir.path(), fs.clone()).abandon());
    assert_eq!(fs.refused.load(Ordering::SeqCst), 1, "{text}");
    assert_eq!(text.matches(UNLOADED_REPORT).count(), 1, "{text}");
    assert!(text.contains("000002.seg.damaged"), "{text}");
    let copied = copies(dir.path(), &mem);
    assert_eq!(copied.len(), 1, "{copied:?}");
    assert!(content(&mem, &copied[0]) == data);
}

#[test]
fn test_every_stop_at_the_checkpoint_that_renames_keeps_every_write() {
    let _serial = crate::serial();
    for held in [1u32, 2] {
        let dir = TempDir::new();
        let e = open(dir.path());
        let mut written = 0;
        while !listed(dir.path()).contains(&held) {
            put(&e, &id_of(written), &long("logged"));
            written += 1;
        }
        for i in 0..3 {
            put(&e, &format!("u{i}"), &long("unconfirmed"));
        }
        flush(&e);
        e.abandon();
        let before: Vec<(String, String)> = if held == 2 {
            (0..written - 1)
                .map(|i| (id_of(i), long("logged")))
                .collect()
        } else {
            Vec::new()
        };
        let data = lose_the_start(&segment(dir.path(), held));
        let base = loaded(dir.path());
        let name = journal::segment_name(held);

        let mut between = 0;
        for at in 1..500 {
            let mem = base.after_process_crash();
            mem.set_quota(0);
            let fs = Watched::new(&mem, 0);
            let e = open_on(dir.path(), Arc::new(fs.clone()));
            mem.set_quota(-1);
            let mut kept = before.clone();
            confirmed(&e, "during", &mut kept);
            fs.stop_after(at);
            let done = e.checkpoint().is_ok();
            e.abandon();
            if done {
                break;
            }

            for power in [false, true] {
                let what = format!("segment {held}, step {at}, power loss {power}");
                let mem = if power {
                    mem.after_power_loss()
                } else {
                    mem.after_process_crash()
                };
                if has_file(&mem, dir.path(), ".ckpt") && !has_file(&mem, dir.path(), MANIFEST_FILE)
                {
                    between += 1;
                    assert!(!has_file(&mem, dir.path(), &name), "{what}");
                }

                let mut kept = kept.clone();
                for round in 0..2 {
                    let e = open_in(dir.path(), &mem);
                    holds_all(&e, &kept, &what);
                    confirmed(&e, &format!("after{round}"), &mut kept);
                    e.abandon();
                }
                let e = open_in(dir.path(), &mem);
                holds_all(&e, &kept, &what);
                checkpoint(&e);
                e.abandon();
                let copied = copies(dir.path(), &mem);
                assert_eq!(copied.len(), 1, "{what}: {copied:?}");
                assert!(content(&mem, &copied[0]) == data, "{what}");
            }
        }
        assert!(between > 0, "segment {held}");
    }
}

struct Followed {
    emptied: Vec<u8>,
    next: Vec<u8>,
    last: Vec<u8>,
    later: Vec<String>,
    kept: Vec<(String, String)>,
}

fn delete_of(e: &Engine, id: &str) {
    e.update(|tx| {
        tx.delete(b"items", id.as_bytes());
        Ok(())
    })
    .unwrap_or_else(|err| panic!("the delete of {id} failed: {err}"));
}

fn followed(dir: &Path, mode: journal::Mode, reset: bool, until: u32) -> Followed {
    let e = open_as(dir, mode);
    put(&e, "a", "first");
    put(&e, "gone", "there");
    checkpoint(&e);
    let mut written = 0;
    while !listed(dir).contains(&2) {
        put(&e, &id_of(written), &long("logged"));
        written += 1;
        flush(&e);
    }
    if reset {
        e.update(|tx| {
            tx.reset_entity(b"items");
            Ok(())
        })
        .unwrap_or_else(|err| panic!("the reset failed: {err}"));
    } else {
        delete_of(&e, "gone");
    }
    put(&e, "u", "lost with its segment");
    let mut late = 0;
    while !listed(dir).contains(&until) {
        put(&e, &format!("late{late}"), &long("late"));
        late += 1;
        flush(&e);
    }
    flush(&e);
    e.abandon();
    let mut kept = vec![
        ("a".to_string(), "first".to_string()),
        ("gone".to_string(), "there".to_string()),
    ];
    kept.extend((0..written - 1).map(|i| (id_of(i), long("logged"))));
    Followed {
        emptied: lose_the_start(&segment(dir, 2)),
        next: read(&segment(dir, 3)),
        last: read(&segment(dir, until)),
        later: (0..late).map(|i| format!("late{i}")).collect(),
        kept,
    }
}

fn holds_the_state_before(e: &Engine, state: &Followed, when: &str) {
    holds_all(e, &state.kept, when);
    assert_eq!(body_of(e, "u"), None, "{when}");
    for id in &state.later {
        assert_eq!(body_of(e, id), None, "{when}: {id}");
    }
}

#[test]
fn test_a_file_that_does_not_follow_an_emptied_segment_is_set_aside() {
    let _serial = crate::serial();
    for mode in MODES {
        for reset in [false, true] {
            let when = format!("{mode:?}, reset {reset}");
            let dir = TempDir::new();
            let state = followed(dir.path(), mode, reset, 3);

            let before = folder_state(dir.path());
            let (code, text) = check(dir.path());
            assert_eq!(code, cmd::EXIT_ERROR, "{when}: {text}");
            assert!(text.contains("The log is damaged"), "{when}: {text}");
            assert!(text.contains(UNLOADED_CHECKED), "{when}: {text}");
            assert!(text.contains(LISTED_ASIDE), "{when}: {text}");
            assert!(folder_state(dir.path()) == before, "{when}");

            let text = logged_by(|| open_as(dir.path(), mode).abandon());
            assert_eq!(text.matches(UNLOADED_REPORT).count(), 1, "{when}: {text}");
            assert!(text.contains(SET_ASIDE), "{when}: {text}");
            assert!(
                read(&kept_as(dir.path(), "000002.seg.damaged")) == state.emptied,
                "{when}"
            );
            assert!(
                read(&kept_as(dir.path(), "000003.seg.damaged")) == state.next,
                "{when}"
            );
            assert!(!segment(dir.path(), 3).exists(), "{when}");

            let e = open_as(dir.path(), mode);
            holds_the_state_before(&e, &state, &when);
            put(&e, "w1", "changed");
            flush(&e);
            e.abandon();
            let e = open_as(dir.path(), mode);
            holds_the_state_before(&e, &state, &when);
            assert_eq!(body_of(&e, "w1").as_deref(), Some("changed"), "{when}");
            e.abandon();
        }
    }
}

#[test]
fn test_every_stop_while_a_file_is_set_aside_ends_the_same() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let state = followed(dir.path(), journal::Mode::Sync, false, 4);
    let base = loaded(dir.path());

    let steps = steps_of_a_start(dir.path(), &base.after_process_crash());
    for first in 1..=steps.len() {
        for power in [false, true] {
            let what = format!("step {first}, power loss {power}");
            let mut mem = base.after_process_crash();
            stopped(dir.path(), &mem, first);
            if power {
                mem = mem.after_power_loss();
            }

            let e = open_in(dir.path(), &mem);
            holds_the_state_before(&e, &state, &what);
            put(&e, "w1", "changed");
            e.abandon();
            for _ in 0..2 {
                let e = open_in(dir.path(), &mem);
                holds_the_state_before(&e, &state, &what);
                assert_eq!(body_of(&e, "w1").as_deref(), Some("changed"), "{what}");
                checkpoint(&e);
                e.abandon();
            }

            let copied = copies(dir.path(), &mem);
            assert_eq!(copied.len(), 3, "{what}: {copied:?}");
            assert!(content(&mem, &copied[0]) == state.emptied, "{what}");
            assert!(content(&mem, &copied[1]) == state.next, "{what}");
            assert!(content(&mem, &copied[2]) == state.last, "{what}");
        }
    }
}

#[test]
fn test_a_full_disk_stops_a_start_that_has_a_file_to_set_aside() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let state = followed(dir.path(), journal::Mode::Sync, false, 3);
    let mem = loaded(dir.path());
    mem.set_quota(0);
    let before = files_of(&mem, dir.path());

    match ariane::open(synced_on(dir.path(), Arc::new(mem.clone()))) {
        Ok(e) => {
            e.abandon();
            panic!("the engine opened");
        }
        Err(err) => assert_eq!(err.to_string(), FULL_DISK),
    }
    assert!(files_of(&mem, dir.path()) == before);
    let (code, text) = check(dir.path());
    assert_eq!(code, cmd::EXIT_ERROR, "{text}");
    assert!(text.contains(LISTED_ASIDE), "{text}");
    assert!(!text.contains("disk is full"), "{text}");

    mem.set_quota(-1);
    let e = open_in(dir.path(), &mem);
    holds_the_state_before(&e, &state, "with room");
    e.abandon();
    assert_eq!(copies(dir.path(), &mem).len(), 2);

    for held in [3, 4] {
        let dir = TempDir::new();
        let state = followed(dir.path(), journal::Mode::Sync, false, 4);
        let mem = loaded(dir.path());
        let log = dir.path().join(LOG_FOLDER);
        let original = files_of(&mem, &log);
        let never_full = mem.after_process_crash();
        let e = open_in(dir.path(), &never_full);
        let expected = docs(&e);
        e.abandon();

        let fs = Faults::over(&mem);
        fs.no_room_for.store(held, Ordering::SeqCst);
        for stop in 0..2 {
            let what = format!("segment {held}, stop {stop}");
            match ariane::open(synced_on(dir.path(), fs.clone())) {
                Ok(e) => {
                    e.abandon();
                    panic!("{what}: the engine opened");
                }
                Err(err) => assert_eq!(err.to_string(), FULL_DISK, "{what}"),
            }
            assert_eq!(fs.refused.load(Ordering::SeqCst), stop + 1, "{what}");
            let now = files_of(&mem, &log);
            for (name, data) in &original {
                assert!(
                    now.iter()
                        .any(|(found, bytes)| found.starts_with(name) && bytes == data),
                    "{what}: the content of {name} is gone"
                );
            }
        }

        let e = open_in(dir.path(), &mem);
        assert!(docs(&e) == expected, "segment {held}");
        holds_the_state_before(&e, &state, "after the full disk");
        e.abandon();
        let set_aside = |m: &MemFs| -> Vec<(PathBuf, Vec<u8>)> {
            copies(dir.path(), m)
                .into_iter()
                .map(|path| {
                    let data = content(m, &path);
                    (path, data)
                })
                .collect()
        };
        assert_eq!(set_aside(&mem).len(), 3, "segment {held}");
        assert!(set_aside(&mem) == set_aside(&never_full), "segment {held}");
    }
}

#[test]
fn test_a_file_to_set_aside_that_the_checkpoint_uses_refuses_the_start() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let value = long("value");
    let e = open(dir.path());
    let set = || {
        e.kv_put(b"key", value.as_bytes(), 0)
            .unwrap_or_else(|err| panic!("the write of the key failed: {err}"));
    };
    while !listed(dir.path()).contains(&3) {
        set();
    }
    set();
    set();
    flush(&e);
    let dead: Vec<(u32, Vec<u8>)> = [1, 2]
        .into_iter()
        .map(|id| (id, read(&segment(dir.path(), id))))
        .collect();
    checkpoint(&e);
    e.abandon();
    for (id, data) in &dead {
        write(&segment(dir.path(), *id), data);
    }
    let last = batches(dir.path(), 1)
        .last()
        .map_or(0, |b| b.offset + b.size);
    point_at(dir.path(), 1, last);
    lose_the_start(&segment(dir.path(), 2));

    refused(dir.path(), 2, None, "a later file is used");
}

#[test]
fn test_an_emptied_segment_that_a_key_uses_is_refused() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let value = long("value");
    let e = open(dir.path());
    let set = || {
        e.kv_put(b"key", value.as_bytes(), 0)
            .unwrap_or_else(|err| panic!("the write of the key failed: {err}"));
    };
    while !listed(dir.path()).contains(&2) {
        set();
    }
    set();
    set();
    checkpoint(&e);
    e.abandon();
    point_at(dir.path(), 2, 16);
    lose_the_start(&segment(dir.path(), 2));

    refused(dir.path(), 2, None, "used by a key");
}

#[test]
fn test_an_emptied_segment_is_kept_in_every_durability_mode() {
    let _serial = crate::serial();
    for mode in MODES {
        let dir = TempDir::new();
        let e = open_as(dir.path(), mode);
        put(&e, "a", "first");
        checkpoint(&e);
        let mut i = 0;
        while !listed(dir.path()).contains(&2) {
            put(&e, &format!("k{i}"), &long("kept"));
            i += 1;
            flush(&e);
        }
        for i in 0..3 {
            put(&e, &format!("u{i}"), &long("unconfirmed"));
        }
        flush(&e);
        e.abandon();
        let data = lose_the_start(&segment(dir.path(), 2));

        let text = logged_by(|| open_as(dir.path(), mode).abandon());
        assert_eq!(text.matches(UNLOADED_REPORT).count(), 1, "{mode:?}: {text}");
        assert!(
            read(&kept_as(dir.path(), "000002.seg.damaged")) == data,
            "{mode:?}"
        );
        let e = open_as(dir.path(), mode);
        holds_what_came_before(&e, &format!("{mode:?}"));
        put(&e, "w1", "changed");
        flush(&e);
        e.abandon();
        let e = open_as(dir.path(), mode);
        holds_what_came_before(&e, &format!("{mode:?}"));
        assert_eq!(body_of(&e, "w1").as_deref(), Some("changed"), "{mode:?}");
        e.abandon();
    }
}

#[test]
fn test_an_emptied_segment_with_a_checkpoint_of_an_earlier_format() {
    let _serial = crate::serial();
    for case in [
        "not used",
        "by a key",
        "by the checkpoint place",
        "no MANIFEST",
    ] {
        let dir = TempDir::new();
        let e = open(dir.path());
        let mut written = 0;
        while !listed(dir.path()).contains(&2) {
            put(&e, &id_of(written), &long("logged"));
            written += 1;
        }
        for i in 0..3 {
            put(&e, &format!("u{i}"), &long("unconfirmed"));
        }
        flush(&e);
        e.abandon();
        let (last, end) = batches(dir.path(), 1)
            .last()
            .map_or((0, 0), |b| (b.lsn, b.offset + b.size));
        match case {
            "no MANIFEST" => write(
                &dir.path().join("checkpoint-0000000000000001.ckpt"),
                b"kept",
            ),
            "by the checkpoint place" => earlier_format(dir.path(), last, (2, 100), None),
            "by a key" => earlier_format(dir.path(), last, (1, end), Some(2)),
            _ => earlier_format(dir.path(), last, (1, end), None),
        }
        let data = lose_the_start(&segment(dir.path(), 2));

        if case != "not used" {
            refused(dir.path(), 2, None, case);
            continue;
        }
        let text = logged_by_a_start(dir.path());
        assert_eq!(text.matches(UNLOADED_REPORT).count(), 1, "{text}");
        assert!(text.contains("2026-11-04T13:07:24Z"), "{text}");
        assert!(read(&kept_as(dir.path(), "000002.seg.damaged")) == data);
        open(dir.path()).abandon();
    }
}

#[test]
fn test_a_full_disk_after_a_segment_was_kept_does_not_refuse_the_start() {
    let _serial = crate::serial();
    for placed in [false, true] {
        let dir = TempDir::new();
        let id = if placed {
            emptied_start(dir.path());
            point_at(dir.path(), 2, 16);
            2
        } else {
            lost_first_segment(dir.path());
            1
        };
        let mem = loaded(dir.path());
        let manifest_file = dir.path().join(MANIFEST_FILE);
        let manifest_before = placed.then(|| content(&mem, &manifest_file));
        let mut kept = Vec::new();

        let fs = refusing(Arc::new(mem.clone()), MANIFEST_FILE, libc::ENOSPC);
        let e = open_on(dir.path(), fs);
        confirmed(&e, "kept", &mut kept);
        e.abandon();
        assert!(!has_file(&mem, dir.path(), &journal::segment_name(id)));
        assert_eq!(copies(dir.path(), &mem).len(), 1, "{placed}");
        match &manifest_before {
            Some(data) => assert!(content(&mem, &manifest_file) == *data),
            None => assert!(!has_file(&mem, dir.path(), MANIFEST_FILE)),
        }

        mem.set_quota(0);
        let e = open_in(dir.path(), &mem);
        holds_all(&e, &kept, "full disk");
        e.abandon();
        mem.set_quota(-1);
        for round in 0..2 {
            let e = open_in(dir.path(), &mem);
            holds_all(&e, &kept, "with room");
            confirmed(&e, &format!("after{round}"), &mut kept);
            e.abandon();
        }
    }
}

fn lsns_in(dir: &Path, id: u32) -> Vec<u64> {
    batches(dir, id).iter().map(|b| b.lsn).collect()
}

fn highest_lsn(dir: &Path) -> u64 {
    segments(dir)
        .into_iter()
        .flat_map(|id| lsns_in(dir, id))
        .max()
        .unwrap_or_else(|| panic!("no batch in {:?}", dir.join(LOG_FOLDER)))
}

fn cut_at_the_manifest(e: &Engine, dir: &Path) {
    assert!(!dir.join(MANIFEST_FILE).exists());
    let kv = std::fs::read_dir(dir)
        .unwrap_or_else(|err| panic!("{err}"))
        .flatten()
        .any(|entry| entry.path().extension().is_some_and(|x| x == "ckpt"));
    assert!(kv, "no checkpoint was cut");
    assert!(e.checkpoint().is_err(), "the MANIFEST was written");
}

#[test]
fn test_numbers_stay_apart_after_a_checkpoint_cut_before_the_manifest() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let e = open(dir.path());
    for i in 0..15 {
        put(&e, &id_of(i), &long("first"));
    }
    flush(&e);
    e.abandon();
    assert!(segments(dir.path()).len() > 1);
    let former = highest_lsn(dir.path());
    let first = batches(dir.path(), 1)[0].offset;
    damage(&segment(dir.path(), 1), first + BATCH_HEADER + 2);

    let fs = refusing(Arc::new(OsFs), MANIFEST_FILE, libc::ENOSPC);
    let e = open_on(dir.path(), fs);
    cut_at_the_manifest(&e, dir.path());
    e.abandon();
    assert!(kept_as(dir.path(), "000001.seg.tail.damaged").exists());

    let mut kept = Vec::new();
    let e = open(dir.path());
    confirmed(&e, "second", &mut kept);
    e.abandon();
    let ids = segments(dir.path());
    let logged: Vec<u64> = ids.iter().flat_map(|&id| lsns_in(dir.path(), id)).collect();
    assert!(!logged.is_empty() && logged.iter().all(|&lsn| lsn > former));
    let last = ids.last().copied().unwrap_or_else(|| panic!("no segment"));
    write(&segment(dir.path(), last + 1), &[]);

    for start in 3..5 {
        let e = open(dir.path());
        holds_all(&e, &kept, &format!("start {start}"));
        confirmed(&e, &format!("start{start}"), &mut kept);
        e.abandon();
    }
}

#[test]
fn test_numbers_stay_apart_when_the_header_was_damaged_and_nothing_follows() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let e = open(dir.path());
    put(&e, "a", "first");
    flush(&e);
    e.abandon();
    let path = segment(dir.path(), 1);
    let mut data = read(&path);
    data[SEGMENT_HEADER..].fill(0);
    data[0] ^= 0xff;
    write(&path, &data);

    let fs = refusing(Arc::new(OsFs), MANIFEST_FILE, libc::ENOSPC);
    let e = open_on(dir.path(), fs);
    cut_at_the_manifest(&e, dir.path());
    e.abandon();
    assert!(kept_as_none(dir.path()));

    let mut kept = Vec::new();
    let e = open(dir.path());
    confirmed(&e, "second", &mut kept);
    e.abandon();
    let last = segments(dir.path())
        .last()
        .copied()
        .unwrap_or_else(|| panic!("no segment"));
    write(&segment(dir.path(), last + 1), &[]);

    let e = open(dir.path());
    holds_all(&e, &kept, "third start");
    e.abandon();
}

fn kept_as_none(dir: &Path) -> bool {
    std::fs::read_dir(dir.join(LOG_FOLDER))
        .unwrap_or_else(|err| panic!("{err}"))
        .flatten()
        .all(|entry| !entry.file_name().to_string_lossy().contains(".damaged"))
}

#[test]
fn test_numbers_stay_apart_when_a_full_disk_leaves_an_emptied_segment_in_place() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let data = lost_first_segment(dir.path());
    let mem = loaded(dir.path());

    mem.set_quota(0);
    let e = open_on(
        dir.path(),
        refusing(Arc::new(mem.clone()), MANIFEST_FILE, libc::ENOSPC),
    );
    mem.set_quota(-1);
    assert!(e.checkpoint().is_err());
    e.abandon();
    assert!(has_file(&mem, dir.path(), ".ckpt"));
    assert!(!has_file(&mem, dir.path(), MANIFEST_FILE));
    assert!(content(&mem, &segment(dir.path(), 1)) == data);

    let mut kept = Vec::new();
    mem.set_quota(0);
    let e = open_in(dir.path(), &mem);
    mem.set_quota(-1);
    confirmed(&e, "second", &mut kept);
    e.abandon();
    assert!(copies(dir.path(), &mem).is_empty());

    let last = mem
        .list(&dir.path().join(LOG_FOLDER))
        .iter()
        .filter(|name| name.ends_with(".seg"))
        .count() as u32;
    let blank = segment(dir.path(), last + 1);
    mem.open_file(&blank, OpenFlags::RDWR | OpenFlags::CREATE, 0o600)
        .unwrap_or_else(|err| panic!("cannot create {blank:?}: {err}"));
    mem.sync_dir(&dir.path().join(LOG_FOLDER))
        .unwrap_or_else(|err| panic!("{err}"));

    let e = open_in(dir.path(), &mem);
    holds_all(&e, &kept, "third start");
    e.abandon();
}

#[test]
fn test_numbers_start_at_one_only_in_a_folder_that_holds_no_log_file() {
    let _serial = crate::serial();
    for copied in [false, true] {
        let dir = TempDir::new();
        open(dir.path()).abandon();
        std::fs::create_dir_all(dir.path().join(LOG_FOLDER)).unwrap_or_else(|err| panic!("{err}"));
        if copied {
            write(&kept_as(dir.path(), "000001.seg.damaged"), b"kept");
        }
        let mem = loaded(dir.path());
        if copied {
            mem.set_quota(0);
        }

        let e = open_in(dir.path(), &mem);
        mem.set_quota(-1);
        put(&e, "a", "first");
        flush(&e);
        e.abandon();

        let path = segment(dir.path(), if copied { 2 } else { 1 });
        write(&path, &content(&mem, &path));
        let first = highest_lsn(dir.path());
        if copied {
            assert!(first > LSN_JUMP, "{first}");
        } else {
            assert_eq!(first, 1);
        }
    }
}

struct Unsynced {
    mem: MemFs,
    off: Arc<AtomicBool>,
}

struct UnsyncedFile {
    file: Arc<dyn File>,
    off: Arc<AtomicBool>,
}

impl Fs for Unsynced {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        Ok(Arc::new(UnsyncedFile {
            file: self.mem.open_file(path, flags, mode)?,
            off: self.off.clone(),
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
        self.mem.sync_dir(path)
    }
}

impl File for UnsyncedFile {
    fn read_at(&self, buf: &mut [u8], off: u64) -> (usize, Option<FsError>) {
        self.file.read_at(buf, off)
    }

    fn write_at(&self, buf: &[u8], off: u64) -> (usize, Option<FsError>) {
        self.file.write_at(buf, off)
    }

    fn sync(&self) -> Result<(), FsError> {
        if self.off.load(Ordering::SeqCst) {
            return Ok(());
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
        self.file.size()
    }
}

#[test]
fn test_a_header_damaged_after_power_cuts_without_a_checkpoint_keeps_every_write() {
    let _serial = crate::serial();
    for mode in MODES {
        let dir = TempDir::new();
        let mut mem = empty_folder(dir.path());
        let mut kept = Vec::new();
        let mut unsynced = Vec::new();
        for cut in 0..3 {
            let when = format!("{mode:?}, after {cut} power cuts");
            let off = Arc::new(AtomicBool::new(false));
            let fs = Unsynced {
                mem: mem.clone(),
                off: off.clone(),
            };
            let e = started_in(dir.path(), Arc::new(fs), (mode, true));
            holds_all(&e, &kept, &when);
            confirmed(&e, &format!("cut{cut}"), &mut kept);
            if mode != journal::Mode::Sync {
                off.store(true, Ordering::SeqCst);
                let id = format!("unsynced{cut}");
                put(&e, &id, "never synced");
                unsynced.push(id);
            }
            e.abandon();
            assert!(!has_file(&mem, dir.path(), MANIFEST_FILE), "{when}");
            mem = mem.after_power_loss();
        }
        mem.mutate(&segment(dir.path(), 1), |node| {
            node.data[0] ^= 0xff;
            node.synced[0] ^= 0xff;
        });

        for start in 0..2 {
            let when = format!("{mode:?}, start {start} after the damage");
            let e = started_in(dir.path(), Arc::new(mem.clone()), (mode, true));
            holds_all(&e, &kept, &when);
            for id in &unsynced {
                assert_eq!(body_of(&e, id), None, "{when}: {id}");
            }
            confirmed(&e, &format!("damage{start}"), &mut kept);
            e.abandon();
            mem = mem.after_power_loss();
        }
    }
}

pub(crate) const TORN_AT_START: &str = "torn batch dropped at the end of the log";
pub(crate) const CUTS: [usize; 2] = [SEGMENT_HEADER + 1, SEGMENT_HEADER + BATCH_HEADER + 4];

fn on_a_full_disk(dir: &Path, mem: &MemFs, setup: (journal::Mode, bool)) -> Arc<Engine> {
    mem.set_quota(0);
    let e = started_in(dir, Arc::new(mem.clone()), setup);
    mem.set_quota(-1);
    e
}

fn written_behind(dir: &Path, mem: &MemFs) -> u32 {
    let found: Vec<u32> = (3..16)
        .filter(|&id| {
            has_file(mem, dir, &journal::segment_name(id)) && {
                let data = content(mem, &segment(dir, id));
                data.len() > SEGMENT_HEADER && data.starts_with(&header_of(id))
            }
        })
        .collect();
    assert_eq!(found.len(), 1, "{found:?}");
    found[0]
}

fn cut_the_first_write(dir: &Path, mem: &MemFs, e: Arc<Engine>, keep: usize) -> u32 {
    put(&e, "cut", &long("never confirmed"));
    flush(&e);
    e.abandon();
    let id = written_behind(dir, mem);
    mem.mutate(&segment(dir, id), |node| {
        assert!(node.data.starts_with(&header_of(id)));
        assert!(node.data.len() > keep);
        node.data.truncate(keep);
        node.synced = node.data.clone();
        node.shared = None;
    });
    id
}

#[test]
fn test_a_cut_first_write_after_an_emptied_segment_does_not_refuse_the_start() {
    let _serial = crate::serial();
    for setup in SETUPS {
        let dir = TempDir::new();
        emptied_start(dir.path());
        let mem = loaded(dir.path());
        let mut e = on_a_full_disk(dir.path(), &mem, setup);
        holds_what_came_before(&e, "first start");
        let expected = docs(&e);

        for (round, keep) in CUTS.into_iter().enumerate() {
            let when = format!("{setup:?}, cut {round}");
            let cut = cut_the_first_write(dir.path(), &mem, e, keep);
            let mut opened = None;
            let text = logged_by(|| opened = Some(on_a_full_disk(dir.path(), &mem, setup)));
            e = opened.unwrap_or_else(|| panic!("{when}: the engine did not open"));
            assert_eq!(text.matches(TORN_AT_START).count(), 1, "{when}: {text}");
            assert!(!text.contains(SET_ASIDE), "{when}: {text}");
            assert!(docs(&e) == expected, "{when}");
            assert_eq!(content(&mem, &segment(dir.path(), cut)), header_of(cut));
            assert!(copies(dir.path(), &mem).is_empty(), "{when}");
        }
        e.abandon();

        let mut kept = Vec::new();
        let e = started_in(dir.path(), Arc::new(mem.clone()), setup);
        assert!(docs(&e) == expected, "{setup:?}");
        confirmed(&e, "after", &mut kept);
        e.abandon();
        let e = started_in(dir.path(), Arc::new(mem.clone()), setup);
        holds_all(&e, &kept, "after the full disk");
        holds_what_came_before(&e, "after the full disk");
        assert_eq!(body_of(&e, "cut"), None, "{setup:?}");
        e.abandon();
        assert_eq!(
            copies(dir.path(), &mem),
            vec![kept_as(dir.path(), "000002.seg.damaged")],
            "{setup:?}"
        );
    }
}

#[test]
fn test_a_cut_first_write_after_an_emptied_segment_is_not_set_aside_when_there_is_room() {
    let _serial = crate::serial();
    for setup in SETUPS {
        for keep in CUTS {
            let when = format!("{setup:?}, {keep} bytes");
            let dir = TempDir::new();
            emptied_start(dir.path());
            let mem = loaded(dir.path());
            let e = on_a_full_disk(dir.path(), &mem, setup);
            let expected = docs(&e);
            cut_the_first_write(dir.path(), &mem, e, keep);

            let mut kept = Vec::new();
            let e = started_in(dir.path(), Arc::new(mem.clone()), setup);
            assert!(docs(&e) == expected, "{when}");
            confirmed(&e, "after", &mut kept);
            e.abandon();
            let e = started_in(dir.path(), Arc::new(mem.clone()), setup);
            holds_all(&e, &kept, &when);
            holds_what_came_before(&e, &when);
            e.abandon();
            assert_eq!(
                copies(dir.path(), &mem),
                vec![kept_as(dir.path(), "000002.seg.damaged")],
                "{when}"
            );
        }
    }
}

#[test]
fn test_a_whole_batch_after_a_damaged_first_one_is_still_reported() {
    let _serial = crate::serial();
    for setup in SETUPS {
        let dir = TempDir::new();
        emptied_start(dir.path());
        let mem = loaded(dir.path());
        let e = on_a_full_disk(dir.path(), &mem, setup);
        put(&e, "first", &long("damaged"));
        put(&e, "second", &long("whole"));
        flush(&e);
        e.abandon();
        let id = written_behind(dir.path(), &mem);
        mem.mutate(&segment(dir.path(), id), |node| {
            node.data[SEGMENT_HEADER + BATCH_HEADER + 4] ^= 0xff;
            node.synced = node.data.clone();
            node.shared = None;
        });
        let damaged = content(&mem, &segment(dir.path(), id));

        mem.set_quota(0);
        let opts = Options {
            fs: Some(Arc::new(mem.clone())),
            durability: setup.0,
            legacy_recovery: setup.1,
            ..options(dir.path())
        };
        match ariane::open(opts) {
            Ok(e) => {
                e.abandon();
                panic!("{setup:?}: the engine opened");
            }
            Err(err) => assert_eq!(err.to_string(), FULL_DISK, "{setup:?}"),
        }
        assert!(content(&mem, &segment(dir.path(), id)) == damaged);
        mem.set_quota(-1);

        let text = logged_by(|| started_in(dir.path(), Arc::new(mem.clone()), setup).abandon());
        assert!(text.contains(SET_ASIDE), "{setup:?}: {text}");
        let name = format!("{}.damaged", journal::segment_name(id));
        assert!(
            content(&mem, &kept_as(dir.path(), &name)) == damaged,
            "{setup:?}"
        );
    }
}

#[test]
fn test_a_cut_file_that_a_key_uses_behind_an_emptied_segment_refuses_the_start() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let value = long("value");
    let e = open(dir.path());
    let set = || {
        e.kv_put(b"key", value.as_bytes(), 0)
            .unwrap_or_else(|err| panic!("the write of the key failed: {err}"));
    };
    while !listed(dir.path()).contains(&3) {
        set();
    }
    set();
    set();
    flush(&e);
    let dead: Vec<(u32, Vec<u8>)> = [1, 2]
        .into_iter()
        .map(|id| (id, read(&segment(dir.path(), id))))
        .collect();
    checkpoint(&e);
    e.abandon();
    for (id, data) in &dead {
        write(&segment(dir.path(), *id), data);
    }
    let last = batches(dir.path(), 1)
        .last()
        .map_or(0, |b| b.offset + b.size);
    point_at(dir.path(), 1, last);
    lose_the_start(&segment(dir.path(), 2));
    let cut = segment(dir.path(), 3);
    let mut data = read(&cut);
    data[SEGMENT_HEADER + BATCH_HEADER + 4..].fill(0);
    write(&cut, &data);

    refused(dir.path(), 2, None, "a cut file is used");
}

#[test]
fn test_a_document_deleted_before_an_emptied_segment_stays_deleted() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let e = open(dir.path());
    put(&e, "a", "first");
    put(&e, "gone", "there");
    checkpoint(&e);
    delete_of(&e, "gone");
    assert!(!listed(dir.path()).contains(&2));
    let mut written = 0;
    while !listed(dir.path()).contains(&2) {
        put(&e, &format!("k{written}"), &long("kept"));
        written += 1;
    }
    for i in 0..3 {
        put(&e, &format!("u{i}"), &long("unconfirmed"));
    }
    flush(&e);
    e.abandon();
    lose_the_start(&segment(dir.path(), 2));

    for start in 0..3 {
        let e = open(dir.path());
        assert_eq!(body_of(&e, "gone"), None, "start {start}");
        assert_eq!(body_of(&e, "a").as_deref(), Some("first"), "start {start}");
        assert_eq!(body_of(&e, "k0"), Some(long("kept")), "start {start}");
        checkpoint(&e);
        e.abandon();
    }
}

fn lose_the_first_write(dir: &Path, mem: &MemFs, e: Arc<Engine>) -> (u32, Vec<u8>) {
    for i in 0..3 {
        put(&e, &format!("cut{i}"), &long("never confirmed"));
    }
    flush(&e);
    e.abandon();
    let id = written_behind(dir, mem);
    mem.mutate(&segment(dir, id), |node| {
        assert!(node.data[LOST_START..].iter().any(|&b| b != 0));
        node.data[..LOST_START].fill(0);
        node.synced = node.data.clone();
        node.shared = None;
    });
    (id, content(mem, &segment(dir, id)))
}

fn starts_with_room_and_loses_nothing(
    dir: &Path,
    mem: &MemFs,
    setup: (journal::Mode, bool),
    expected: &impl Fn(&Engine),
) {
    let mut kept = Vec::new();
    let e = started_in(dir, Arc::new(mem.clone()), setup);
    expected(&e);
    confirmed(&e, "after", &mut kept);
    e.abandon();
    let e = started_in(dir, Arc::new(mem.clone()), setup);
    holds_all(&e, &kept, &format!("{setup:?}: after the full disk"));
    holds_what_came_before(&e, &format!("{setup:?}: after the full disk"));
    for id in ["cut", "cut0", "cut2"] {
        assert_eq!(body_of(&e, id), None, "{setup:?}: {id}");
    }
    e.abandon();
}

#[test]
fn test_a_first_write_that_lost_its_start_does_not_refuse_the_start() {
    let _serial = crate::serial();
    for setup in SETUPS {
        let dir = TempDir::new();
        emptied_start(dir.path());
        let mem = loaded(dir.path());
        let e = on_a_full_disk(dir.path(), &mem, setup);
        let before = docs(&e);
        let (id, lost) = lose_the_first_write(dir.path(), &mem, e);

        let mut opened = None;
        let text = logged_by(|| opened = Some(on_a_full_disk(dir.path(), &mem, setup)));
        let e = opened.unwrap_or_else(|| panic!("{setup:?}: the engine did not open"));
        assert_eq!(
            text.matches(UNLOADED_REPORT).count(),
            2,
            "{setup:?}: {text}"
        );
        assert!(!text.contains(SET_ASIDE), "{setup:?}: {text}");
        assert!(docs(&e) == before, "{setup:?}");
        assert!(content(&mem, &segment(dir.path(), id)) == lost);
        e.abandon();

        starts_with_room_and_loses_nothing(dir.path(), &mem, setup, &|e: &Engine| {
            assert!(docs(e) == before, "{setup:?}");
        });
        let name = format!("{}.damaged", journal::segment_name(id));
        assert_eq!(
            copies(dir.path(), &mem),
            vec![
                kept_as(dir.path(), "000002.seg.damaged"),
                kept_as(dir.path(), &name)
            ],
            "{setup:?}"
        );
        assert!(content(&mem, &kept_as(dir.path(), &name)) == lost);
    }
}

#[test]
fn test_a_cut_write_after_two_emptied_segments_does_not_refuse_the_start() {
    let _serial = crate::serial();
    for setup in SETUPS {
        for keep in CUTS {
            let when = format!("{setup:?}, {keep} bytes");
            let dir = TempDir::new();
            emptied_start(dir.path());
            let mem = loaded(dir.path());
            let e = on_a_full_disk(dir.path(), &mem, setup);
            let before = docs(&e);
            lose_the_first_write(dir.path(), &mem, e);
            let e = on_a_full_disk(dir.path(), &mem, setup);
            let cut = cut_the_first_write(dir.path(), &mem, e, keep);

            let mut opened = None;
            let text = logged_by(|| opened = Some(on_a_full_disk(dir.path(), &mem, setup)));
            let e = opened.unwrap_or_else(|| panic!("{when}: the engine did not open"));
            assert_eq!(text.matches(TORN_AT_START).count(), 1, "{when}: {text}");
            assert!(!text.contains(SET_ASIDE), "{when}: {text}");
            assert!(docs(&e) == before, "{when}");
            assert_eq!(content(&mem, &segment(dir.path(), cut)), header_of(cut));
            e.abandon();

            starts_with_room_and_loses_nothing(dir.path(), &mem, setup, &|e: &Engine| {
                assert!(docs(e) == before, "{when}");
            });
            assert_eq!(copies(dir.path(), &mem).len(), 2, "{when}");
        }
    }
}

#[test]
fn test_a_cut_write_before_a_file_without_data_does_not_refuse_the_start() {
    let _serial = crate::serial();
    for setup in SETUPS {
        for size in [0, SEGMENT_HEADER] {
            let when = format!("{setup:?}, {size} bytes after");
            let dir = TempDir::new();
            emptied_start(dir.path());
            let mem = loaded(dir.path());
            let e = on_a_full_disk(dir.path(), &mem, setup);
            let before = docs(&e);
            let cut = cut_the_first_write(dir.path(), &mem, e, CUTS[1]);
            let after = segment(dir.path(), cut + 1);
            let f = mem
                .open_file(&after, OpenFlags::RDWR | OpenFlags::CREATE, 0o600)
                .unwrap_or_else(|err| panic!("cannot create {after:?}: {err}"));
            let (_, failed) = f.write_at(&header_of(cut + 1)[..size], 0);
            assert!(failed.is_none(), "cannot fill {after:?}");
            f.sync().unwrap_or_else(|err| panic!("{err}"));
            mem.sync_dir(&dir.path().join(LOG_FOLDER))
                .unwrap_or_else(|err| panic!("{err}"));

            let e = on_a_full_disk(dir.path(), &mem, setup);
            assert!(docs(&e) == before, "{when}");
            e.abandon();

            starts_with_room_and_loses_nothing(dir.path(), &mem, setup, &|e: &Engine| {
                assert!(docs(e) == before, "{when}");
            });
        }
    }
}

#[test]
fn test_a_file_with_an_empty_start_that_a_key_uses_behind_another_refuses_the_start() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let value = long("value");
    let e = open(dir.path());
    let set = || {
        e.kv_put(b"key", value.as_bytes(), 0)
            .unwrap_or_else(|err| panic!("the write of the key failed: {err}"));
    };
    while !listed(dir.path()).contains(&3) {
        set();
    }
    set();
    set();
    flush(&e);
    let dead: Vec<(u32, Vec<u8>)> = [1, 2]
        .into_iter()
        .map(|id| (id, read(&segment(dir.path(), id))))
        .collect();
    checkpoint(&e);
    e.abandon();
    for (id, data) in &dead {
        write(&segment(dir.path(), *id), data);
    }
    let last = batches(dir.path(), 1)
        .last()
        .map_or(0, |b| b.offset + b.size);
    point_at(dir.path(), 1, last);
    lose_the_start(&segment(dir.path(), 2));
    lose_the_start(&segment(dir.path(), 3));

    refused(dir.path(), 2, None, "a file with an empty start is used");
}

#[test]
fn test_a_file_set_aside_behind_an_emptied_segment_does_not_write_over_a_copy() {
    let _serial = crate::serial();
    for full in [false, true] {
        let when = format!("full disk first: {full}");
        let dir = TempDir::new();
        let state = followed(dir.path(), journal::Mode::Sync, false, 3);
        let older = kept_as(dir.path(), "000003.seg.damaged");
        write(&older, b"an older copy");
        let mem = loaded(dir.path());

        if full {
            mem.set_quota(0);
            let Err(err) = ariane::open(synced_on(dir.path(), Arc::new(mem.clone()))) else {
                panic!("{when}: the engine opened");
            };
            assert_eq!(err.to_string(), FULL_DISK, "{when}");
            assert!(content(&mem, &older) == b"an older copy", "{when}");
            assert!(
                content(&mem, &segment(dir.path(), 3)) == state.next,
                "{when}"
            );
            mem.set_quota(-1);
        }

        let e = open_in(dir.path(), &mem);
        holds_the_state_before(&e, &state, &when);
        e.abandon();
        assert!(content(&mem, &older) == b"an older copy", "{when}");
        let newer = kept_as(dir.path(), "000003.seg.damaged.2");
        assert!(content(&mem, &newer) == state.next, "{when}");
    }
}

#[test]
fn test_a_folder_that_only_holds_a_damaged_tail_is_refused() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    open(dir.path()).abandon();
    std::fs::create_dir_all(dir.path().join(LOG_FOLDER)).unwrap_or_else(|err| panic!("{err}"));
    write(&kept_as(dir.path(), "000001.seg.tail.damaged"), b"kept");

    assert_incomplete(
        dir.path(),
        "the log is incomplete: log segment 1 is missing (log/000001.seg). Recorded writes are missing, and documents or keys may come back with older content. Nothing was changed. If log files were moved, put the originals back. Otherwise restore a backup into an empty folder, or run `elysiandb repair-log --accept-loss` to start without the missing writes",
        "only a damaged tail",
    );
}

#[test]
fn test_writes_confirmed_on_a_full_disk_after_two_cut_writes_are_read_at_the_next_start() {
    let _serial = crate::serial();
    for setup in SETUPS {
        let dir = TempDir::new();
        emptied_start(dir.path());
        let mem = loaded(dir.path());
        let mut e = on_a_full_disk(dir.path(), &mem, setup);
        for keep in CUTS {
            cut_the_first_write(dir.path(), &mem, e, keep);
            e = on_a_full_disk(dir.path(), &mem, setup);
        }
        let mut kept = Vec::new();
        confirmed(&e, "full", &mut kept);
        e.abandon();

        let e = on_a_full_disk(dir.path(), &mem, setup);
        holds_all(&e, &kept, &format!("{setup:?}: full disk"));
        holds_what_came_before(&e, &format!("{setup:?}: full disk"));
        e.abandon();
        assert!(copies(dir.path(), &mem).is_empty(), "{setup:?}");

        let e = started_in(dir.path(), Arc::new(mem.clone()), setup);
        holds_all(&e, &kept, &format!("{setup:?}: with room"));
        holds_what_came_before(&e, &format!("{setup:?}: with room"));
        e.abandon();
    }
}

pub(crate) fn add_segment(dir: &Path, mem: &MemFs, id: u32, data: &[u8]) {
    let path = segment(dir, id);
    let f = mem
        .open_file(&path, OpenFlags::RDWR | OpenFlags::CREATE, 0o600)
        .unwrap_or_else(|err| panic!("cannot create {path:?}: {err}"));
    let (_, failed) = f.write_at(data, 0);
    assert!(failed.is_none(), "cannot fill {path:?}");
    f.sync().unwrap_or_else(|err| panic!("{err}"));
    mem.sync_dir(&dir.join(LOG_FOLDER))
        .unwrap_or_else(|err| panic!("{err}"));
}

#[test]
fn test_a_cut_write_before_a_header_followed_by_zeros_does_not_refuse_the_start() {
    let _serial = crate::serial();
    for setup in SETUPS {
        let dir = TempDir::new();
        emptied_start(dir.path());
        let mem = loaded(dir.path());
        let e = on_a_full_disk(dir.path(), &mem, setup);
        let before = docs(&e);
        let cut = cut_the_first_write(dir.path(), &mem, e, CUTS[1]);
        let mut idle = header_of(cut + 1);
        idle.resize(4 << 10, 0);
        add_segment(dir.path(), &mem, cut + 1, &idle);

        let e = on_a_full_disk(dir.path(), &mem, setup);
        assert!(docs(&e) == before, "{setup:?}");
        assert_eq!(content(&mem, &segment(dir.path(), cut)), header_of(cut));
        e.abandon();

        starts_with_room_and_loses_nothing(dir.path(), &mem, setup, &|e: &Engine| {
            assert!(docs(e) == before, "{setup:?}");
        });
    }
}

#[test]
fn test_a_cut_write_before_a_file_that_holds_data_is_still_damage() {
    let _serial = crate::serial();
    for setup in SETUPS {
        let dir = TempDir::new();
        emptied_start(dir.path());
        let mem = loaded(dir.path());
        let e = on_a_full_disk(dir.path(), &mem, setup);
        let before = docs(&e);
        let cut = cut_the_first_write(dir.path(), &mem, e, CUTS[1]);
        let mut held = header_of(cut + 1);
        held.resize(SEGMENT_HEADER + BATCH_HEADER + 4, 0xab);
        add_segment(dir.path(), &mem, cut + 1, &held);
        let torn = content(&mem, &segment(dir.path(), cut));

        mem.set_quota(0);
        let opts = Options {
            fs: Some(Arc::new(mem.clone())),
            durability: setup.0,
            legacy_recovery: setup.1,
            ..options(dir.path())
        };
        if let Ok(e) = ariane::open(opts) {
            e.abandon();
            panic!("{setup:?}: the engine opened");
        }
        assert!(
            content(&mem, &segment(dir.path(), cut)) == torn,
            "{setup:?}"
        );
        assert!(
            content(&mem, &segment(dir.path(), cut + 1)) == held,
            "{setup:?}"
        );
        mem.set_quota(-1);

        let text = logged_by(|| started_in(dir.path(), Arc::new(mem.clone()), setup).abandon());
        assert!(text.contains(SET_ASIDE), "{setup:?}: {text}");
        let name = format!("{}.damaged", journal::segment_name(cut + 1));
        assert!(
            content(&mem, &kept_as(dir.path(), &name)) == held,
            "{setup:?}"
        );
        let e = started_in(dir.path(), Arc::new(mem.clone()), setup);
        assert!(docs(&e) == before, "{setup:?}");
        e.abandon();
    }
}

fn kept_behind(dir: &Path, moved: bool, followed: bool) {
    let e = open(dir);
    put(&e, "kept", "in the first file");
    let value = long("filler");
    let filler = |i: usize| format!("filler{i}");
    let set = |i: usize| {
        e.kv_put(filler(i).as_bytes(), value.as_bytes(), 0)
            .unwrap_or_else(|err| panic!("the write of the key failed: {err}"));
    };
    let mut keys = 0;
    while !listed(dir).contains(&3) {
        set(keys);
        keys += 1;
    }
    flush(&e);
    let dead: Vec<(u32, Vec<u8>)> = [1, 2]
        .into_iter()
        .map(|id| (id, read(&segment(dir, id))))
        .collect();
    for i in 0..keys {
        assert!(e.kv_delete(filler(i).as_bytes()), "{i}");
    }
    checkpoint(&e);
    if moved {
        let done = e.compact(1000).unwrap_or_else(|err| panic!("{err}"));
        assert!(done > 0, "nothing was moved");
        checkpoint(&e);
    }
    if followed {
        while !listed(dir).contains(&4) {
            set(keys);
            keys += 1;
        }
    }
    flush(&e);
    e.abandon();
    for (id, data) in &dead {
        write(&segment(dir, *id), data);
    }
    let last = batches(dir, 1).last().map_or(0, |b| b.offset + b.size);
    point_at(dir, 1, last);
    if followed {
        let mut m = manifest(dir);
        m.lsn = batches(dir, 4)[0].lsn - 1;
        rewrite_manifest(dir, &m);
    } else {
        assert_eq!(listed(dir), [1, 2, 3]);
    }
}

fn leave_no_data(path: &Path, zeros: bool) {
    let mut data = read(path);
    if zeros {
        data[SEGMENT_HEADER..].fill(0);
    } else {
        data.truncate(SEGMENT_HEADER);
    }
    write(path, &data);
}

const SHAPES: [&str; 3] = ["last", "zeros", "followed"];

#[test]
fn test_a_file_without_data_that_a_moved_document_uses_refuses_the_start() {
    let _serial = crate::serial();
    for shape in SHAPES {
        let dir = TempDir::new();
        kept_behind(dir.path(), true, shape == "followed");
        starts_healthy_before_the_damage(dir.path(), shape);
        lose_the_start(&segment(dir.path(), 2));
        leave_no_data(&segment(dir.path(), 3), shape == "zeros");

        refused(dir.path(), 2, None, shape);
    }
}

#[test]
fn test_a_file_without_data_that_nothing_uses_does_not_stop_the_start() {
    let _serial = crate::serial();
    for shape in SHAPES {
        let dir = TempDir::new();
        kept_behind(dir.path(), false, shape == "followed");
        lose_the_start(&segment(dir.path(), 2));
        leave_no_data(&segment(dir.path(), 3), shape == "zeros");
        let mem = loaded(dir.path());

        for quota in [0, -1, -1] {
            mem.set_quota(quota);
            let e = open_on(dir.path(), Arc::new(mem.clone()));
            mem.set_quota(-1);
            assert_eq!(
                body_of(&e, "kept").as_deref(),
                Some("in the first file"),
                "{shape}"
            );
            e.abandon();
        }
    }
}

fn used_last(dir: &Path, by_key: bool) {
    let e = open(dir);
    put(&e, "kept", "in the first file");
    while !listed(dir).contains(&4) {
        put(&e, "fill", &long("fill"));
    }
    if by_key {
        e.kv_put(b"key", b"in the last file", 0)
            .unwrap_or_else(|err| panic!("the write of the key failed: {err}"));
    }
    flush(&e);
    let dead: Vec<(u32, Vec<u8>)> = [1, 2, 3]
        .into_iter()
        .map(|id| (id, read(&segment(dir, id))))
        .collect();
    checkpoint(&e);
    e.abandon();
    for (id, data) in &dead {
        write(&segment(dir, *id), data);
    }
    let last = batches(dir, 1).last().map_or(0, |b| b.offset + b.size);
    point_at(dir, 1, last);
    if by_key {
        let mut m = manifest(dir);
        m.lsn = batches(dir, 1)
            .last()
            .map_or_else(|| panic!("no batch in the first file"), |b| b.lsn);
        rewrite_manifest(dir, &m);
    }
}

fn refused_keeping_every_file(dir: &Path, mem: &MemFs, when: &str) -> String {
    let log = dir.join(LOG_FOLDER);
    let before = files_of(mem, &log);
    let Err(err) = ariane::open(synced_on(dir, Arc::new(mem.clone()))) else {
        panic!("{when}: the engine opened");
    };
    let after = files_of(mem, &log);
    for file in &before {
        assert!(after.contains(file), "{when}: {} changed", file.0);
    }
    let added: Vec<&(String, Vec<u8>)> = after.iter().filter(|f| !before.contains(f)).collect();
    assert!(
        added.len() <= 1 && added.iter().all(|(_, data)| data.is_empty()),
        "{when}"
    );
    err.to_string()
}

#[test]
fn test_a_used_file_without_data_behind_a_cut_file_is_not_passed_over() {
    let _serial = crate::serial();
    for emptied in [true, false] {
        for by_key in [false, true] {
            for further in [false, true] {
                let when = format!("emptied {emptied}, key {by_key}, further {further}");
                let dir = TempDir::new();
                used_last(dir.path(), by_key);
                starts_healthy_before_the_damage(dir.path(), &when);
                let from = if further {
                    batches(dir.path(), 3)[2].offset
                } else {
                    SEGMENT_HEADER
                };
                if emptied {
                    lose_the_start(&segment(dir.path(), 2));
                }
                let cut = segment(dir.path(), 3);
                let mut data = read(&cut);
                data[from + BATCH_HEADER + 4..].fill(0);
                write(&cut, &data);
                leave_no_data(&segment(dir.path(), 4), true);
                let mem = loaded(dir.path());

                if emptied || by_key {
                    let expected = if emptied {
                        format!(
                            "the header of {} is damaged and the file cannot be recognised as segment 2. {UNPROVEN}",
                            segment(dir.path(), 2).display()
                        )
                    } else {
                        "but the last checkpoint reached write".to_string()
                    };
                    for quota in [0, -1] {
                        mem.set_quota(quota);
                        let message = refused_keeping_every_file(dir.path(), &mem, &when);
                        assert!(message.contains(&expected), "{when}: {message}");
                    }
                    continue;
                }

                mem.set_quota(0);
                refused_keeping_every_file(dir.path(), &mem, &when);
                mem.set_quota(-1);
                let text = logged_by(|| open_on(dir.path(), Arc::new(mem.clone())).abandon());
                assert!(text.contains(SET_ASIDE), "{when}: {text}");
                let kept = kept_as(dir.path(), "000004.seg.damaged");
                assert_eq!(
                    content(&mem, &kept).len(),
                    read(&segment(dir.path(), 4)).len()
                );
            }
        }
    }
}

#[test]
fn test_writes_after_a_file_of_zeros_was_set_aside_are_read_at_the_next_start() {
    let _serial = crate::serial();
    for setup in SETUPS {
        let dir = TempDir::new();
        emptied_start(dir.path());
        let mem = loaded(dir.path());
        let e = on_a_full_disk(dir.path(), &mem, setup);
        let cut = cut_the_first_write(dir.path(), &mem, e, CUTS[1]);
        let mut idle = header_of(cut + 1);
        idle.resize(4 << 10, 0);
        add_segment(dir.path(), &mem, cut + 1, &idle);

        let e = on_a_full_disk(dir.path(), &mem, setup);
        let name = format!("{}.damaged", journal::segment_name(cut + 1));
        assert!(
            content(&mem, &kept_as(dir.path(), &name)) == idle,
            "{setup:?}"
        );
        let mut kept = Vec::new();
        let next = journal::segment_name(cut + 3);
        let mut round = 0;
        while !has_file(&mem, dir.path(), &next) {
            confirmed(&e, &format!("after{round}"), &mut kept);
            round += 1;
        }
        e.abandon();

        for start in 0..2 {
            let e = started_in(dir.path(), Arc::new(mem.clone()), setup);
            let when = format!("{setup:?}: start {start}");
            holds_all(&e, &kept, &when);
            holds_what_came_before(&e, &when);
            e.abandon();
        }
    }
}

#[test]
fn test_the_advice_on_copies_is_given_only_when_the_emptied_file_is_renamed() {
    let _serial = crate::serial();
    let advice =
        "advice=\"keep the .damaged files until two checkpoints have succeeded after new writes\"";
    let line = "Keep the .damaged files until two checkpoints have succeeded after new writes.\n";

    let dir = TempDir::new();
    emptied_start(dir.path());
    let (_, text) = check(dir.path());
    assert_eq!(text.matches(line).count(), 1, "{text}");
    let text = logged_by_a_start(dir.path());
    assert_eq!(text.matches(advice).count(), 1, "{text}");

    let dir = TempDir::new();
    emptied_start(dir.path());
    let mem = loaded(dir.path()).after_power_loss();
    let fs = Faults::over(&mem);
    fs.no_room_to_keep.store(true, Ordering::SeqCst);
    let mut opened = None;
    let text = logged_by(|| opened = Some(open_on(dir.path(), fs.clone())));
    if let Some(e) = opened {
        e.abandon();
    }
    assert_eq!(text.matches(UNLOADED_REPORT).count(), 1, "{text}");
    assert!(!text.contains(advice), "{text}");
}

fn written_over_three_files(dir: &Path) -> Vec<(String, String)> {
    let e = open(dir);
    put(&e, "a", "first");
    checkpoint(&e);
    let mut written = vec![("a".to_string(), "first".to_string())];
    let mut add = || {
        let id = id_of(written.len());
        put(&e, &id, &long("logged"));
        written.push((id, long("logged")));
    };
    while !listed(dir).contains(&3) {
        add();
    }
    add();
    add();
    flush(&e);
    e.abandon();
    written
}

#[test]
fn test_a_file_with_another_number_after_a_damaged_part_is_set_aside() {
    let _serial = crate::serial();
    for in_the_middle in [true, false] {
        let when = format!("damage in the middle: {in_the_middle}");
        let dir = TempDir::new();
        let written = written_over_three_files(dir.path());
        let second = batches(dir.path(), 2);
        let third = batches(dir.path(), 3).len();
        assert!(second.len() >= 4 && third >= 2, "{when}");
        let before = written.len() - second.len() - third;

        let mem = loaded(dir.path());
        let e = open_in(dir.path(), &mem);
        holds_all(&e, &written, &when);
        e.abandon();

        let path = segment(dir.path(), 3);
        damage(&path, 8);
        let other = read(&path);
        refused(dir.path(), 3, Some(3 ^ 0xff), &when);

        let read_up_to = if in_the_middle {
            let at = second[2].offset + BATCH_HEADER + 4;
            damage(&segment(dir.path(), 2), at);
            before + 2
        } else {
            lose_the_start(&segment(dir.path(), 2));
            before
        };
        let (kept, lost) = written.split_at(read_up_to);
        let holds_only_what_comes_before = |e: &Engine| {
            holds_all(e, kept, &when);
            for (id, _) in lost {
                assert_eq!(body_of(e, id), None, "{when}: {id}");
            }
        };

        let mut opened = None;
        let text = logged_by(|| opened = Some(open(dir.path())));
        assert!(
            text.lines()
                .any(|line| line.contains("level=ERROR") && line.contains(SET_ASIDE)),
            "{when}: {text}"
        );
        let copy = kept_as(dir.path(), "000003.seg.damaged");
        assert!(read(&copy) == other, "{when}");
        assert!(!path.exists(), "{when}");
        let Some(e) = opened else {
            panic!("{when}: the engine did not open");
        };
        holds_only_what_comes_before(&e);
        put(&e, "w", "changed");
        flush(&e);
        e.abandon();

        let e = open(dir.path());
        holds_only_what_comes_before(&e);
        assert_eq!(body_of(&e, "w").as_deref(), Some("changed"), "{when}");
        e.abandon();
        assert!(read(&copy) == other, "{when}");
    }
}

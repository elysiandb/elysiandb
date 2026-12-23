use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use elysiandb::ariane::{self, Engine, LOG_FOLDER, MANIFEST_FILE, Options};
use elysiandb::cmd;
use elysiandb::durable::{DirEntry, File, Fs, FsError, OpenFlags, OsFs};
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::journal;

use crate::fresh_segment::{filled, loaded, manifest, point_at, refusing, rewrite_manifest};
use crate::memfs::MemFs;
use crate::page_sync::copy_tree;
use crate::tempdir::TempDir;
use crate::unknown_records::{
    BATCH_HEADER, Captured, State, batches, body_of, check, checkpoint, damage, flush,
    folder_state, open, options, put, read, refusal, segment, segments, write,
};

const NOTHING: &str = "Nothing to accept: no loss in the log stops the start.";
const UNTOUCHED: &str = "Nothing was accepted, the data folder was not changed.";
const ACCEPTED: &str = "Loss accepted. A new checkpoint was made without the missing writes.";
const NOT_ACCEPTED: &str = "The loss is not accepted: the new checkpoint could not be written: ";
const SECOND_FAILED: &str = "The loss is accepted, but a second checkpoint could not be written: ";
const DEFAULT_ADMIN: &str = "If no account is left, the next start creates `admin`. Set ELYSIANDB_ADMIN_PASSWORD to at least 8 characters before that start. Otherwise its password is `admin`, accepted only from this machine.";
const ITEMS: &[u8] = b"items";
const OTHER: &[u8] = b"other";

fn run_with(opts: Options, answer: &str) -> (i32, String) {
    let captured = Captured::default();
    let mut input = io::Cursor::new(answer.as_bytes().to_vec());
    let code = cmd::accept_loss(opts, &mut input, captured.sink());
    (code, captured.text())
}

fn run(dir: &Path, answer: &str) -> (i32, String) {
    run_with(options(dir), answer)
}

fn asked(text: &str) -> String {
    text.lines()
        .find_map(|line| {
            line.strip_prefix("Type ")?
                .strip_suffix(" to accept this loss:")
        })
        .unwrap_or_else(|| panic!("nothing asked: {text}"))
        .to_string()
}

fn offered(dir: &Path) -> String {
    let before = folder_state(dir);
    let (code, text) = run(dir, "");
    assert_eq!(code, cmd::EXIT_REFUSED, "{text}");
    assert!(text.contains(UNTOUCHED), "{text}");
    assert!(folder_state(dir) == before, "the folder changed: {text}");
    asked(&text)
}

fn accept(dir: &Path) -> String {
    let numbers = offered(dir);
    let (code, text) = run(dir, &format!("{numbers}\n"));
    assert_eq!(code, cmd::EXIT_DONE, "{text}");
    assert!(text.contains(ACCEPTED), "{text}");
    numbers
}

fn starts_twice(dir: &Path) {
    open(dir).abandon();
    open(dir).abandon();
    let (code, text) = run(dir, "");
    assert_eq!(code, cmd::EXIT_DONE, "{text}");
    assert!(text.contains(NOTHING), "{text}");
}

fn long(tag: &str) -> String {
    format!("{tag}-{}", "x".repeat(900))
}

fn grown(dir: &Path, top: u32) {
    let e = open(dir);
    let mut i = 0;
    while segments(dir).last().copied().unwrap_or(0) < top {
        put(&e, &format!("g{i}"), &long("grown"));
        i += 1;
    }
    flush(&e);
    e.abandon();
}

fn drop_segment(dir: &Path, id: u32) {
    std::fs::remove_file(segment(dir, id)).unwrap_or_else(|err| panic!("{err}"));
}

fn missing_middle(dir: &Path) {
    let hit = filled(dir, true);
    drop_segment(dir, hit + 1);
}

fn short_checkpoint_segment(dir: &Path) {
    let hit = filled(dir, false);
    let n = segment(dir, hit);
    let data = read(&n);
    write(&n, &data[..16]);
}

fn cited_past_the_log(dir: &Path, partial: bool) -> PathBuf {
    let e = open(dir);
    for id in ["a", "b", "c"] {
        put(&e, id, "first");
    }
    checkpoint(&e);
    e.abandon();
    let logged = batches(dir, 1);
    let last = logged[2].offset;
    let mut m = manifest(dir);
    m.segment = 1;
    m.offset = 16;
    m.lsn = logged[1].lsn - 1;
    rewrite_manifest(dir, &m);
    let n = segment(dir, 1);
    let kept = if partial { last + BATCH_HEADER + 4 } else { 16 };
    write(&n, &read(&n)[..kept]);
    n
}

fn newer_name(dir: &Path) {
    let e = open(dir);
    put(&e, "a", "first");
    checkpoint(&e);
    put(&e, "b", "first");
    checkpoint(&e);
    e.abandon();
    let lsn = manifest(dir).lsn + 5;
    write(&dir.join(format!("kv-{lsn:016}.ckpt")), &[]);
    write(&dir.join(MANIFEST_FILE), b"garbage");
}

fn checkpoint_file_missing_at_its_start(dir: &Path) {
    let e = open(dir);
    put(&e, "a", "first");
    put(&e, "b", "first");
    checkpoint(&e);
    e.abandon();
    let next = segments(dir).last().copied().unwrap_or(0) + 1;
    point_at(dir, next, 16);
}

fn checkpoint_file_missing_further_in(dir: &Path) {
    let hit = filled(dir, true);
    drop_segment(dir, hit);
}

fn cited_file_missing(dir: &Path) {
    let e = open(dir);
    let mut i = 0;
    while segments(dir).len() < 3 {
        put(&e, &format!("d{i}"), &long("logged"));
        i += 1;
    }
    checkpoint(&e);
    e.abandon();
    let last = segments(dir).last().copied().unwrap_or(0);
    let first = batches(dir, 1);
    let end = first.last().unwrap_or_else(|| panic!("no batch"));
    let mut m = manifest(dir);
    m.segment = 1;
    m.offset = (end.offset + end.size) as u32;
    m.lsn = end.lsn;
    rewrite_manifest(dir, &m);
    drop_segment(dir, last);
}

type Lose = (&'static str, fn(&Path));

const LOSSES: [Lose; 7] = [
    (
        "the checkpoint file is missing, at its start",
        checkpoint_file_missing_at_its_start,
    ),
    (
        "the checkpoint file is missing, further in",
        checkpoint_file_missing_further_in,
    ),
    ("a cited file is missing", cited_file_missing),
    ("a missing segment", missing_middle),
    ("a short checkpoint segment", short_checkpoint_segment),
    ("a recorded write past the log", |dir| {
        cited_past_the_log(dir, true);
    }),
    ("a newer checkpoint name alone", newer_name),
];

#[test]
fn each_accepted_loss_then_two_starts() {
    let _serial = crate::serial();
    for (name, lose) in LOSSES {
        let dir = TempDir::new();
        lose(dir.path());
        let refused = refusal(dir.path());
        assert!(refused.contains("--accept-loss"), "{name}: {refused}");
        accept(dir.path());
        starts_twice(dir.path());
    }
}

#[test]
fn writes_after_an_accepted_loss_survive_a_damaged_manifest() {
    let _serial = crate::serial();
    for (name, lose) in LOSSES {
        let dir = TempDir::new();
        lose(dir.path());
        accept(dir.path());
        let e = open(dir.path());
        for i in 0..5 {
            put(&e, &format!("after{i}"), &long("after"));
        }
        flush(&e);
        e.abandon();
        write(&dir.path().join(MANIFEST_FILE), b"garbage");
        let e = open(dir.path());
        for i in 0..5 {
            assert_eq!(
                body_of(&e, &format!("after{i}")),
                Some(long("after")),
                "{name}"
            );
        }
        e.abandon();
    }
}

#[test]
fn check_changes_nothing_on_a_folder_with_a_loss() {
    let _serial = crate::serial();
    for (name, lose) in LOSSES {
        let dir = TempDir::new();
        lose(dir.path());
        let before = folder_state(dir.path());
        let (code, text) = check(dir.path());
        assert_eq!(code, cmd::EXIT_ERROR, "{name}: {text}");
        assert!(folder_state(dir.path()) == before, "{name}: {text}");
    }
}

#[test]
fn twenty_missing_segments_are_accepted_at_once() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    grown(dir.path(), 22);
    for id in 1..=20 {
        drop_segment(dir.path(), id);
    }
    let (code, text) = run(dir.path(), "");
    assert_eq!(code, cmd::EXIT_REFUSED, "{text}");
    assert!(
        text.contains("  segments 1 to 20 are missing (log/000001.seg to log/000020.seg)"),
        "{text}"
    );
    assert_eq!(asked(&text), "1-20");
    accept(dir.path());
    starts_twice(dir.path());
}

#[test]
fn two_missing_numbers_in_a_row_are_typed_as_a_range() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let hit = filled(dir.path(), true);
    grown(dir.path(), hit + 4);
    drop_segment(dir.path(), hit + 1);
    drop_segment(dir.path(), hit + 2);
    let wanted = format!("{}-{}", hit + 1, hit + 2);
    assert_eq!(offered(dir.path()), wanted);
    let before = folder_state(dir.path());
    let (code, text) = run(dir.path(), &format!("{},{}\n", hit + 1, hit + 2));
    assert_eq!(code, cmd::EXIT_REFUSED, "{text}");
    assert!(folder_state(dir.path()) == before, "{text}");
    assert_eq!(accept(dir.path()), wanted);
    starts_twice(dir.path());
}

#[test]
fn a_lost_end_of_the_last_file_is_accepted_without_touching_it() {
    let _serial = crate::serial();
    for partial in [false, true] {
        let dir = TempDir::new();
        let lost = cited_past_the_log(dir.path(), partial);
        let before = read(&lost);
        assert_eq!(offered(dir.path()), offered(dir.path()), "{partial}");
        accept(dir.path());
        assert!(read(&lost) == before, "{partial}");
        starts_twice(dir.path());
        assert!(read(&lost) == before, "{partial}");
    }
}

#[test]
fn a_key_in_a_missing_file_is_accepted_and_reads_as_an_error() {
    let _serial = crate::serial();
    for copy in [false, true] {
        let dir = TempDir::new();
        let e = open(dir.path());
        e.kv_put(b"key", b"value", 0)
            .unwrap_or_else(|err| panic!("{err}"));
        checkpoint(&e);
        e.abandon();
        grown(dir.path(), 3);
        drop_segment(dir.path(), 1);
        if copy {
            write(
                &dir.path().join(LOG_FOLDER).join("000001.seg.damaged"),
                b"kept",
            );
        }
        refusal(dir.path());
        assert_eq!(accept(dir.path()), "1", "{copy}");
        for round in 0..2 {
            let e = open(dir.path());
            assert!(
                matches!(e.kv_get(b"key"), Some((Err(_), _))),
                "{copy} {round}"
            );
            e.abandon();
        }
    }
}

#[test]
fn a_folder_of_an_older_format_can_be_accepted() {
    let _serial = crate::serial();
    let tmp = TempDir::new();
    let dir = tmp.path().join("data");
    copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/compat/testdata/pr-format1/format1-crash"),
        &dir,
    );
    write(&dir.join(ariane::LOCK_FILE), b"");
    let n = segment(&dir, 1);
    let data = read(&n);
    write(&n, &data[..16]);
    assert_eq!(accept(&dir), "1");
    starts_twice(&dir);
}

struct FullAt {
    from: usize,
    seen: AtomicUsize,
}

impl Fs for FullAt {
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
        if to.file_name().is_some_and(|n| n == MANIFEST_FILE)
            && self.seen.fetch_add(1, Ordering::SeqCst) + 1 >= self.from
        {
            return Err(FsError::new(
                "rename",
                to,
                io::Error::from_raw_os_error(libc::ENOSPC),
            ));
        }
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

fn full_at(dir: &Path, from: usize) -> Options {
    let fs: Arc<dyn Fs> = Arc::new(FullAt {
        from,
        seen: AtomicUsize::new(0),
    });
    Options {
        fs: Some(fs),
        ..options(dir)
    }
}

#[test]
fn a_full_disk_at_the_first_checkpoint_leaves_the_loss_to_accept() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    missing_middle(dir.path());
    let numbers = offered(dir.path());
    let (code, text) = run_with(full_at(dir.path(), 1), &format!("{numbers}\n"));
    assert_eq!(code, cmd::EXIT_ERROR, "{text}");
    assert!(text.contains(NOT_ACCEPTED), "{text}");
    assert!(ariane::open(options(dir.path())).is_err());
    assert_eq!(accept(dir.path()), numbers);
    starts_twice(dir.path());
}

#[test]
fn a_stop_after_the_first_checkpoint_leaves_the_loss_accepted() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    missing_middle(dir.path());
    let numbers = offered(dir.path());
    let (code, text) = run_with(full_at(dir.path(), 2), &format!("{numbers}\n"));
    assert_eq!(code, cmd::EXIT_ERROR, "{text}");
    assert!(text.contains(SECOND_FAILED), "{text}");
    assert!(text.contains("If no account is left"), "{text}");
    starts_twice(dir.path());
}

struct Meanwhile<F: FnMut()> {
    act: F,
    acted: bool,
    answer: io::Cursor<Vec<u8>>,
}

impl<F: FnMut()> io::Read for Meanwhile<F> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if !self.acted {
            self.acted = true;
            (self.act)();
        }
        self.answer.read(buf)
    }
}

#[test]
fn a_folder_that_changes_during_the_question_is_left_as_it_is() {
    let _serial = crate::serial();
    for back in [false, true] {
        let dir = TempDir::new();
        let hit = filled(dir.path(), true);
        let gone = segment(dir.path(), hit + 1);
        let data = read(&gone);
        drop_segment(dir.path(), hit + 1);
        let numbers = offered(dir.path());

        let mut changed = State::new();
        let captured = Captured::default();
        let code = {
            let mut input = Meanwhile {
                act: || {
                    if back {
                        write(&gone, &data);
                    } else {
                        drop_segment(dir.path(), hit + 2);
                    }
                    changed = folder_state(dir.path());
                },
                acted: false,
                answer: io::Cursor::new(format!("{numbers}\n").into_bytes()),
            };
            cmd::accept_loss(options(dir.path()), &mut input, captured.sink())
        };
        let text = captured.text();
        assert_eq!(code, cmd::EXIT_ERROR, "{back}: {text}");
        assert!(
            text.contains("The data folder changed while the command was waiting for the answer."),
            "{back}: {text}"
        );
        assert!(folder_state(dir.path()) == changed, "{back}: {text}");
    }
}

fn on(dir: &Path, mem: &MemFs) -> Options {
    Options {
        fs: Some(Arc::new(mem.clone())),
        background: false,
        ..options(dir)
    }
}

fn held(mem: &MemFs, path: &Path) -> Option<Vec<u8>> {
    let f = mem.open_file(path, OpenFlags::RDONLY, 0).ok()?;
    let mut data = vec![0; f.size().ok()? as usize];
    let _ = f.read_at(&mut data, 0);
    Some(data)
}

fn accept_cut_at(dir: &Path, mem: &MemFs, at: i64, answer: &str) -> i32 {
    mem.set_ops(0);
    mem.set_crash_at(at);
    run_with(on(dir, mem), answer).0
}

#[test]
fn an_accepted_loss_cut_at_any_step_is_refused_again_or_done() {
    let _serial = crate::serial();
    for (name, lose) in LOSSES {
        let dir = TempDir::new();
        lose(dir.path());
        let answer = format!("{}\n", offered(dir.path()));
        let path = dir.path().join(MANIFEST_FILE);
        let manifest_before = std::fs::read(&path).ok();
        let base = loaded(dir.path());

        let full = base.after_process_crash();
        let code = accept_cut_at(dir.path(), &full, 0, &answer);
        assert_eq!(code, cmd::EXIT_DONE, "{name}");

        for at in 1..=full.ops() {
            for power in [false, true] {
                let cut = base.after_process_crash();
                accept_cut_at(dir.path(), &cut, at, &answer);
                let after = if power {
                    cut.after_power_loss()
                } else {
                    cut.after_process_crash()
                };
                let case = format!("{name}, step {at}, power loss {power}");
                let manifest_after = held(&after, &path);
                match ariane::open(on(dir.path(), &after)) {
                    Ok(e) => {
                        e.abandon();
                        assert!(manifest_after != manifest_before, "{case}");
                        let (code, text) = run_with(on(dir.path(), &after), "");
                        assert_eq!(code, cmd::EXIT_DONE, "{case}: {text}");
                        assert!(text.contains(NOTHING), "{case}: {text}");
                    }
                    Err(err) => {
                        let now = err.to_string();
                        assert!(now.contains("the log is incomplete: "), "{case}: {now}");
                        let (code, text) = run_with(on(dir.path(), &after), "");
                        assert_eq!(code, cmd::EXIT_REFUSED, "{case}: {text}");
                        assert_eq!(format!("{}\n", asked(&text)), answer, "{case}");
                        let (code, text) = run_with(on(dir.path(), &after), &answer);
                        assert_eq!(code, cmd::EXIT_DONE, "{case}: {text}");
                        assert!(text.contains(ACCEPTED), "{case}: {text}");
                    }
                }
            }
        }
    }
}

fn put_other(e: &Engine, i: usize) {
    let id = format!("f{i}");
    let doc = Map::from([
        ("id".to_string(), Value::String(id.clone())),
        ("body".to_string(), Value::String(long("other"))),
    ]);
    e.update(|tx| tx.put(OTHER, id.as_bytes(), &doc))
        .unwrap_or_else(|err| panic!("{err}"));
}

fn next_segment(e: &Engine, dir: &Path, written: &mut usize) -> u32 {
    let start = segments(dir).last().copied().unwrap_or(0);
    loop {
        put_other(e, *written);
        *written += 1;
        let top = segments(dir).last().copied().unwrap_or(0);
        if top > start {
            return top;
        }
    }
}

fn reset_in_a_lost_file(dir: &Path, deleting: bool) -> (u32, String) {
    let e = open(dir);
    for id in ["old0", "old1", "old2"] {
        put(&e, id, "old");
    }
    checkpoint(&e);
    let mut written = 0;
    let lost = next_segment(&e, dir, &mut written);
    e.update(|tx| {
        tx.reset_entity(ITEMS);
        Ok(())
    })
    .unwrap_or_else(|err| panic!("{err}"));
    put(&e, "gone", "lost");
    next_segment(&e, dir, &mut written);
    let after = format!("f{}", written - 1);
    if deleting {
        e.update(|tx| {
            tx.delete(ITEMS, b"gone");
            Ok(())
        })
        .unwrap_or_else(|err| panic!("{err}"));
    } else {
        put(&e, "kept", "written");
    }
    flush(&e);
    e.abandon();
    drop_segment(dir, lost);
    (lost, after)
}

fn reset_stays_after_the_loss(deleting: bool) {
    let dir = TempDir::new();
    let (lost, after) = reset_in_a_lost_file(dir.path(), deleting);
    assert_eq!(accept(dir.path()), lost.to_string());
    for round in 0..2 {
        let e = open(dir.path());
        for id in ["old0", "old1", "old2", "gone"] {
            assert_eq!(body_of(&e, id), None, "{id} {round}");
        }
        let kept = (!deleting).then_some("written");
        assert_eq!(body_of(&e, "kept").as_deref(), kept, "{round}");
        assert_eq!(e.snapshot(ITEMS).len(), usize::from(!deleting), "{round}");
        assert!(
            e.snapshot(OTHER).get(after.as_bytes()).is_some(),
            "{after} {round}"
        );
        e.abandon();
    }
}

#[test]
fn a_type_reset_in_a_lost_file_is_applied_by_a_later_put() {
    let _serial = crate::serial();
    reset_stays_after_the_loss(false);
}

#[test]
fn a_type_reset_in_a_lost_file_is_applied_by_a_later_delete() {
    let _serial = crate::serial();
    reset_stays_after_the_loss(true);
}

#[test]
fn a_full_disk_when_the_new_file_is_created_leaves_the_loss_to_accept() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    missing_middle(dir.path());
    let refused = refusal(dir.path());
    let numbers = offered(dir.path());
    let next = segments(dir.path()).last().copied().unwrap_or(0) + 1;
    let fs = refusing(Arc::new(OsFs), &journal::segment_name(next), libc::ENOSPC);
    let opts = Options {
        fs: Some(fs),
        ..options(dir.path())
    };
    let (code, text) = run_with(opts, &format!("{numbers}\n"));
    assert_eq!(code, cmd::EXIT_ERROR, "{text}");
    assert!(text.contains(NOT_ACCEPTED), "{text}");
    assert!(!segment(dir.path(), next).exists(), "{text}");
    assert_eq!(refusal(dir.path()), refused);
    assert_eq!(accept(dir.path()), numbers);
    starts_twice(dir.path());
}

#[test]
fn a_new_file_never_takes_the_number_of_a_lost_empty_file() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let e = open(dir.path());
    put(&e, "a", "first");
    checkpoint(&e);
    put(&e, "b", "first");
    checkpoint(&e);
    e.abandon();
    let lsn = manifest(dir.path()).lsn + 1000;
    grown(dir.path(), 2);
    let lost = segment(dir.path(), 2);
    write(&lost, &read(&lost)[..16]);
    write(&dir.path().join(format!("kv-{lsn:016}.ckpt")), &[]);
    write(&dir.path().join(MANIFEST_FILE), b"garbage");
    let before = read(&lost);

    accept(dir.path());
    assert!(read(&lost) == before);
    assert!(
        segments(dir.path()).contains(&3),
        "{:?}",
        segments(dir.path())
    );
    starts_twice(dir.path());
}

#[test]
fn files_after_a_damaged_part_are_named_and_kept() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let hit = filled(dir.path(), true);
    grown(dir.path(), hit + 5);
    drop_segment(dir.path(), hit + 1);
    let bad = hit + 3;
    let lots = batches(dir.path(), bad);
    assert!(lots.len() >= 3, "{} batches", lots.len());
    let at = lots[1].offset;
    damage(&segment(dir.path(), bad), at + BATCH_HEADER + 4);
    let later: Vec<u32> = segments(dir.path())
        .into_iter()
        .filter(|&id| id > bad)
        .collect();
    assert!(!later.is_empty(), "no file after the damaged one");
    let contents = || -> Vec<Vec<u8>> {
        std::iter::once(bad)
            .chain(later.iter().copied())
            .map(|id| read(&segment(dir.path(), id)))
            .collect()
    };
    let kept = contents();

    let (code, text) = run(dir.path(), "");
    assert_eq!(code, cmd::EXIT_REFUSED, "{text}");
    let names: Vec<String> = later.iter().map(|&id| journal::segment_name(id)).collect();
    for wanted in [
        format!("Nothing after the damaged part of log segment {bad} will be read"),
        format!("Log files that will not be read: {}", names.join(", ")),
    ] {
        assert!(text.contains(&wanted), "{wanted}: {text}");
    }

    accept(dir.path());
    assert!(contents() == kept);
    starts_twice(dir.path());
}

#[test]
fn the_whole_sentence_about_admin_is_shown_after_an_acceptance() {
    let _serial = crate::serial();
    for full in [false, true] {
        let dir = TempDir::new();
        missing_middle(dir.path());
        let answer = format!("{}\n", offered(dir.path()));
        let opts = if full {
            full_at(dir.path(), 2)
        } else {
            options(dir.path())
        };
        let (_, text) = run_with(opts, &answer);
        assert!(
            text.lines().any(|line| line == DEFAULT_ADMIN),
            "{full}: {text}"
        );
    }
}

fn quiet(dir: &Path) -> Arc<Engine> {
    let opts = Options {
        background: false,
        ..options(dir)
    };
    ariane::open(opts).unwrap_or_else(|err| panic!("cannot open the engine: {err}"))
}

fn opened_file(e: &Engine, dir: &Path, fillers: &mut Vec<String>) -> u32 {
    let start = segments(dir).last().copied().unwrap_or(0);
    loop {
        let id = format!("fill{}", fillers.len());
        put(e, &id, &long("filler"));
        fillers.push(id);
        let top = segments(dir).last().copied().unwrap_or(0);
        if top > start {
            return top;
        }
    }
}

fn kept_around_a_filler(e: &Engine, dir: &Path, tag: &str, fillers: &mut Vec<String>) -> u32 {
    let file = opened_file(e, dir, fillers);
    put(e, &format!("{tag}-head"), "kept");
    let id = format!("fill{}", fillers.len());
    put(e, &id, &long("filler"));
    fillers.push(id);
    put(e, &format!("{tag}-tail"), "kept");
    file
}

fn delete_all(e: &Engine, ids: &[String]) {
    for id in ids {
        e.update(|tx| {
            tx.delete(ITEMS, id.as_bytes());
            Ok(())
        })
        .unwrap_or_else(|err| panic!("{err}"));
    }
}

#[test]
fn compaction_goes_past_damaged_files_in_use_after_an_accepted_loss() {
    let _serial = crate::serial();
    let tmp = TempDir::new();
    let dir = tmp.path();
    let e = quiet(dir);
    let mut fillers = Vec::new();
    let cut = kept_around_a_filler(&e, dir, "cut", &mut fillers);
    let after_cut = kept_around_a_filler(&e, dir, "after-cut", &mut fillers);
    let middle = kept_around_a_filler(&e, dir, "middle", &mut fillers);
    let after_middle = kept_around_a_filler(&e, dir, "after-middle", &mut fillers);
    delete_all(&e, &fillers);
    let deleted = fillers.len();
    opened_file(&e, dir, &mut fillers);
    checkpoint(&e);
    let header = kept_around_a_filler(&e, dir, "header", &mut fillers);
    let after_header = kept_around_a_filler(&e, dir, "after-header", &mut fillers);
    opened_file(&e, dir, &mut fillers);
    delete_all(&e, &fillers[deleted..]);
    let lost = opened_file(&e, dir, &mut fillers);
    opened_file(&e, dir, &mut fillers);
    delete_all(&e, &fillers[fillers.len() - 1..]);
    flush(&e);
    e.abandon();
    drop(e);

    let damaged = [cut, middle, header];
    let followers = [after_cut, after_middle, after_header];
    assert_eq!(followers, damaged.map(|id| id + 1));
    let tail = batches(dir, cut)[3].offset;
    let whole = read(&segment(dir, cut));
    write(&segment(dir, cut), &whole[..tail + BATCH_HEADER + 4]);
    let filler = batches(dir, middle)[2].offset;
    damage(&segment(dir, middle), filler + BATCH_HEADER + 4);
    damage(&segment(dir, header), 0);
    drop_segment(dir, lost);
    let kept = damaged.map(|id| read(&segment(dir, id)));

    assert_eq!(accept(dir), lost.to_string());
    assert!(damaged.map(|id| read(&segment(dir, id))) == kept);

    let e = quiet(dir);
    put(&e, "later", "first");
    checkpoint(&e);
    for id in damaged.into_iter().chain(followers) {
        assert!(segment(dir, id).exists(), "{id} is gone before compaction");
    }
    let errors: Vec<String> = (0..12)
        .filter_map(|_| e.compact(usize::MAX).err())
        .map(|err| err.to_string())
        .collect();
    assert_eq!(errors.len(), damaged.len(), "{errors:?}");
    for body in ["second", "third"] {
        put(&e, "later", body);
        checkpoint(&e);
    }
    let again = e.compact(usize::MAX);
    assert!(again.is_ok(), "{:?}", again.map_err(|err| err.to_string()));
    for id in followers {
        assert!(!segment(dir, id).exists(), "{id} was not cleaned");
    }
    assert!(damaged.map(|id| read(&segment(dir, id))) == kept);
    for tag in ["cut", "middle"] {
        assert_eq!(body_of(&e, &format!("{tag}-head")).as_deref(), Some("kept"));
    }
    for tag in ["header", "after-cut", "after-middle", "after-header"] {
        for end in ["head", "tail"] {
            let id = format!("{tag}-{end}");
            assert_eq!(body_of(&e, &id).as_deref(), Some("kept"), "{id}");
        }
    }
    e.abandon();
}

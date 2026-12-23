use std::collections::BTreeMap;
use std::fs::Permissions;
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use elysiandb::ariane::{self, Engine, LOG_FOLDER, Options};
use elysiandb::cmd;
use elysiandb::durable::OsFs;
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::hash::crc32c;
use elysiandb::journal::{self, Kind, Position, Record};

use crate::fresh_segment::logged_by;
use crate::tempdir::TempDir;

const ITEMS: &[u8] = b"items";
const UNKNOWN: u8 = 200;
pub(crate) const SEGMENT_HEADER: usize = 16;
pub(crate) const BATCH_HEADER: usize = 16;
const PROCESS_LIMIT: Duration = Duration::from_secs(30);

pub(crate) fn options(dir: &Path) -> Options {
    Options {
        folder: dir.to_path_buf(),
        shards: 4,
        durability: journal::Mode::Sync,
        segment_size: 4 << 10,
        ..Options::default()
    }
}

pub(crate) fn open(dir: &Path) -> Arc<Engine> {
    ariane::open(options(dir)).unwrap_or_else(|err| panic!("cannot open the engine: {err}"))
}

pub(crate) fn refusal(dir: &Path) -> String {
    match ariane::open(options(dir)) {
        Ok(e) => {
            e.abandon();
            panic!("the folder opened");
        }
        Err(err) => err.to_string(),
    }
}

pub(crate) fn close(e: Arc<Engine>) {
    e.close()
        .unwrap_or_else(|err| panic!("cannot close the engine: {err}"));
}

pub(crate) fn checkpoint(e: &Engine) {
    e.checkpoint()
        .unwrap_or_else(|err| panic!("the checkpoint failed: {err}"));
}

pub(crate) fn flush(e: &Engine) {
    e.flush_log()
        .unwrap_or_else(|err| panic!("the log could not be flushed: {err}"));
}

pub(crate) fn put(e: &Engine, id: &str, body: &str) {
    let doc = Map::from([
        ("id".to_string(), Value::String(id.to_string())),
        ("body".to_string(), Value::String(body.to_string())),
    ]);
    e.update(|tx| tx.put(ITEMS, id.as_bytes(), &doc))
        .unwrap_or_else(|err| panic!("the write of {id} failed: {err}"));
}

pub(crate) fn body_of(e: &Engine, id: &str) -> Option<String> {
    let d = e.snapshot(ITEMS).get(id.as_bytes())?;
    let m = d
        .decode()
        .unwrap_or_else(|err| panic!("document {id} cannot be read: {err}"));
    match m.get("body") {
        Some(Value::String(s)) => Some(s.clone()),
        _ => None,
    }
}

pub(crate) fn id_of(i: usize) -> String {
    format!("d{i:04}")
}

pub(crate) fn seed(dir: &Path, logged: usize) {
    let e = open(dir);
    for i in 0..10 {
        put(&e, &id_of(i), "first");
    }
    checkpoint(&e);
    for i in 0..logged {
        put(&e, &id_of(i), "logged");
    }
    flush(&e);
    e.abandon();
}

pub(crate) type State = BTreeMap<PathBuf, (u32, Vec<u8>)>;

pub(crate) fn folder_state(dir: &Path) -> State {
    let mut out = State::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        let entries =
            std::fs::read_dir(&d).unwrap_or_else(|err| panic!("cannot list {d:?}: {err}"));
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                todo.push(path);
                continue;
            }
            let mode = std::fs::metadata(&path)
                .unwrap_or_else(|err| panic!("cannot stat {path:?}: {err}"))
                .permissions()
                .mode();
            let data = if mode & 0o400 == 0 {
                Vec::new()
            } else {
                read(&path)
            };
            out.insert(path, (mode, data));
        }
    }
    out
}

pub(crate) fn read(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap_or_else(|err| panic!("cannot read {path:?}: {err}"))
}

pub(crate) fn write(path: &Path, data: &[u8]) {
    std::fs::write(path, data).unwrap_or_else(|err| panic!("cannot write {path:?}: {err}"));
}

fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, Permissions::from_mode(mode))
        .unwrap_or_else(|err| panic!("cannot change {path:?}: {err}"));
}

fn denied(path: &Path) -> String {
    format!("open {}: Permission denied (os error 13)", path.display())
}

fn renamed(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

pub(crate) fn segment(dir: &Path, id: u32) -> PathBuf {
    dir.join(LOG_FOLDER).join(journal::segment_name(id))
}

#[derive(Clone, Debug)]
pub(crate) struct Logged {
    pub(crate) path: PathBuf,
    pub(crate) segment: u32,
    pub(crate) offset: usize,
    pub(crate) size: usize,
    pub(crate) lsn: u64,
}

impl Logged {
    fn message(&self) -> String {
        format!(
            "journal: unknown record type {UNKNOWN} at lsn {} (segment {}, offset {}): this version cannot read this log, start the version that wrote it",
            self.lsn, self.segment, self.offset
        )
    }
}

fn le32(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

pub(crate) fn batches(dir: &Path, id: u32) -> Vec<Logged> {
    let path = segment(dir, id);
    let data = read(&path);
    let mut out = Vec::new();
    let mut pos = SEGMENT_HEADER;
    while pos + BATCH_HEADER <= data.len() && &data[pos..pos + 4] == b"ELB1" {
        let size = BATCH_HEADER + le32(&data[pos + 4..]) as usize;
        let mut lsn = [0u8; 8];
        lsn.copy_from_slice(&data[pos + BATCH_HEADER + 1..pos + BATCH_HEADER + 9]);
        out.push(Logged {
            path: path.clone(),
            segment: id,
            offset: pos,
            size,
            lsn: u64::from_le_bytes(lsn),
        });
        pos += size;
    }
    out
}

pub(crate) fn segments(dir: &Path) -> Vec<u32> {
    let mut out: Vec<u32> = (1..1000).filter(|id| segment(dir, *id).exists()).collect();
    out.sort_unstable();
    out
}

fn set_unknown_type(b: &Logged) {
    let mut data = read(&b.path);
    let payload = b.offset + BATCH_HEADER;
    let end = b.offset + b.size;
    let record = data[payload + 1..end]
        .windows(8)
        .position(|w| w == b.lsn.to_le_bytes())
        .unwrap_or_else(|| panic!("no record of lsn {}", b.lsn));
    data[payload + record] = UNKNOWN;
    let sum = crc32c::checksum(&data[payload..end]);
    data[b.offset + 8..b.offset + 12].copy_from_slice(&sum.to_le_bytes());
    write(&b.path, &data);
}

pub(crate) fn damage(path: &Path, offset: usize) {
    let mut data = read(path);
    data[offset] ^= 0xff;
    write(path, &data);
}

#[derive(Clone, Default)]
pub(crate) struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    pub(crate) fn sink(&self) -> cmd::Sink {
        let buf = self.0.clone();
        Arc::new(move |b: &[u8]| {
            buf.lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend_from_slice(b)
        })
    }

    pub(crate) fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap_or_else(|e| e.into_inner())).into_owned()
    }
}

pub(crate) fn check(dir: &Path) -> (i32, String) {
    let out = Captured::default();
    let code = cmd::check_worker(options(dir), out.sink());
    (code, out.text())
}

fn assert_refused_without_change(dir: &Path, b: &Logged, when: &str) {
    assert_refused(dir, &b.message(), when);
}

pub(crate) fn assert_refused(dir: &Path, message: &str, when: &str) {
    let before = folder_state(dir);

    assert_eq!(
        refusal(dir),
        format!("cannot replay the log: {message}"),
        "{when}"
    );
    assert!(
        folder_state(dir) == before,
        "the start changed the folder: {when}"
    );

    let (code, text) = check(dir);
    assert_eq!(code, cmd::EXIT_ERROR, "{when}: {text}");
    assert!(
        text.contains(&format!(
            "The check failed: cannot replay the log: {message}"
        )),
        "{when}: {text}"
    );
    assert!(
        folder_state(dir) == before,
        "the check changed the folder: {when}"
    );
}

const LOST_END: &str = ". Recorded writes are missing, and documents or keys may come back with older content. Nothing was changed. If log files were moved, put the originals back. Otherwise restore a backup into an empty folder, or run `elysiandb repair-log --accept-loss` to start without the missing writes";

pub(crate) fn missing(id: u32) -> String {
    format!(
        "the log is incomplete: log segment {id} is missing (log/{id:06}.seg) and the last checkpoint needs it{LOST_END}"
    )
}

pub(crate) fn shortened(id: u32) -> String {
    format!(
        "the log is incomplete: log segment {id} (log/{id:06}.seg) ends before the last checkpoint{LOST_END}"
    )
}

pub(crate) fn unreached(read: u64, recorded: u64) -> String {
    format!(
        "the log is incomplete: it can be read without a gap up to write {read}, but the last checkpoint reached write {recorded}{LOST_END}"
    )
}

fn kept_advice(dir: &Path, message: &str) -> &'static str {
    let copies = std::fs::read_dir(dir.join(ariane::LOG_FOLDER)).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|e| e.file_name().to_string_lossy().contains(".seg.damaged"))
    });
    if copies
        && message.starts_with("the log is incomplete")
        && !message.contains("; the header of")
    {
        ". Keep the .damaged files in the log folder under their current names."
    } else {
        ""
    }
}

pub(crate) fn assert_incomplete(dir: &Path, message: &str, when: &str) {
    let before = folder_state(dir);
    let message = format!(
        "cannot replay the log: {message}{}",
        kept_advice(dir, message)
    );

    assert_eq!(refusal(dir), message, "{when}");
    assert!(
        folder_state(dir) == before,
        "the start changed the folder: {when}"
    );

    let (code, text) = check(dir);
    assert_eq!(code, cmd::EXIT_ERROR, "{when}: {text}");
    assert!(text.contains(&message), "{when}: {text}");
    assert!(!text.contains("The check failed"), "{when}: {text}");
    assert!(
        folder_state(dir) == before,
        "the check changed the folder: {when}"
    );
}

#[test]
fn test_known_record_types_are_the_named_ones() {
    for n in 0..=u8::MAX {
        let kind = Kind(n);
        assert_eq!(
            kind.is_known(),
            kind.to_string() != format!("kind_{n}"),
            "type {n}"
        );
    }
}

#[test]
fn test_every_known_record_type_still_replays() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let log = dir.path().join(LOG_FOLDER);
    let journal_options = || journal::Options {
        mode: journal::Mode::Sync,
        ..journal::Options::default()
    };

    let j = journal::open(&log, journal_options()).unwrap_or_else(|err| panic!("{err}"));
    j.start();
    for n in 1..=12u8 {
        let mut recs = vec![Record {
            kind: Kind(n),
            entity: ITEMS.to_vec(),
            key: b"k".to_vec(),
            value: b"{\"id\":\"k\"}".to_vec(),
            ..Record::default()
        }];
        j.append(&mut recs)
            .unwrap_or_else(|err| panic!("{err}"))
            .wait()
            .unwrap_or_else(|err| panic!("{err}"));
    }
    j.close().unwrap_or_else(|err| panic!("{err}"));

    let j = journal::open(&log, journal_options()).unwrap_or_else(|err| panic!("{err}"));
    let mut seen = Vec::new();
    j.replay(
        Position {
            segment: 1,
            offset: 0,
        },
        |recs| {
            seen.extend(recs.iter().map(|r| r.kind.0));
            Ok(())
        },
    )
    .unwrap_or_else(|err| panic!("{err}"));
    j.abandon();
    assert_eq!(seen, (1..=12).collect::<Vec<u8>>());

    let e = open(dir.path());
    assert_eq!(e.replayed_records(), 12);
    close(e);
}

#[test]
fn test_an_unknown_record_type_refuses_the_start() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    seed(dir.path(), 5);
    let last = batches(dir.path(), 1)
        .pop()
        .unwrap_or_else(|| panic!("the log has no batch"));
    set_unknown_type(&last);

    assert_refused_without_change(dir.path(), &last, "at the end of the log");
}

#[test]
fn test_an_unknown_record_type_inside_a_batch_refuses_the_start() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    seed(dir.path(), 5);
    let e = open(dir.path());
    e.update(|tx| {
        for id in ["a", "b", "c"] {
            let doc = Map::from([("id".to_string(), Value::String(id.to_string()))]);
            tx.put(ITEMS, id.as_bytes(), &doc)?;
        }
        Ok(())
    })
    .unwrap_or_else(|err| panic!("the write failed: {err}"));
    flush(&e);
    e.abandon();

    let last = batches(dir.path(), 2)
        .pop()
        .unwrap_or_else(|| panic!("the log has no batch"));
    let second = Logged {
        lsn: last.lsn + 1,
        ..last
    };
    set_unknown_type(&second);

    assert_refused_without_change(dir.path(), &second, "second record of a batch");
}

#[test]
fn test_an_unknown_record_type_far_after_damage_refuses_before_any_change() {
    let _serial = crate::serial();
    for between in ["whole segment", "empty segment", "unreadable segment"] {
        let dir = TempDir::new();
        seed(dir.path(), 220);
        let ids = segments(dir.path());
        assert!(ids.len() >= 4, "too few segments {ids:?}");
        let damaged = batches(dir.path(), ids[1])[2].clone();
        let target = batches(dir.path(), ids[3])[3].clone();
        set_unknown_type(&target);
        damage(&damaged.path, damaged.offset + BATCH_HEADER + 3);
        let next = segment(dir.path(), ids[2]);
        match between {
            "empty segment" => write(&next, b""),
            "unreadable segment" => set_mode(&next, 0o000),
            _ => {}
        }

        if between == "unreadable segment" {
            assert_refused(dir.path(), &denied(&next), between);
        } else {
            assert_refused_without_change(dir.path(), &target, between);
        }
    }
}

#[test]
fn test_an_unknown_record_type_after_damage_refuses_before_any_change() {
    let _serial = crate::serial();
    for (name, broken_header, broken_later_header, in_damaged_segment) in [
        ("damaged batch", false, false, false),
        ("damaged batch, then damaged header", false, true, false),
        ("damaged header", true, false, false),
        ("same segment as a damaged header", true, false, true),
    ] {
        let dir = TempDir::new();
        seed(dir.path(), 220);
        let ids = segments(dir.path());
        assert!(ids.len() >= 4, "{name}: too few segments {ids:?}");

        let damaged = batches(dir.path(), ids[1]);
        let later = batches(dir.path(), ids[2]);
        let target = if in_damaged_segment {
            damaged[3].clone()
        } else {
            later[3].clone()
        };
        set_unknown_type(&target);
        if broken_header {
            damage(&damaged[0].path, 0);
        } else {
            damage(&damaged[0].path, damaged[2].offset + BATCH_HEADER + 3);
        }
        if broken_later_header {
            damage(&later[0].path, 0);
        }

        assert_refused_without_change(dir.path(), &target, name);
    }
}

#[test]
fn test_a_damaged_log_is_handled_as_before() {
    let _serial = crate::serial();
    for name in ["whole segments after", "unreadable after", "short after"] {
        let unreadable = name == "unreadable after";
        let dir = TempDir::new();
        seed(dir.path(), 220);
        let ids = segments(dir.path());
        assert!(ids.len() >= 4, "too few segments {ids:?}");

        let all = batches(dir.path(), ids[1]);
        let at = all[2].offset;
        damage(&all[0].path, at + BATCH_HEADER + 3);
        let kept = batches(dir.path(), ids[0]).len() + 2;
        if name == "short after" {
            write(&segment(dir.path(), ids[2]), b"");
            let path = segment(dir.path(), ids[3]);
            write(&path, &read(&path)[..8]);
        }

        let log = dir.path().join(LOG_FOLDER);
        let trailing = name == "short after" && ids.len() == 4;
        let fresh = if trailing {
            ids[2]
        } else {
            ids[ids.len() - 1] + 1
        };
        let mut expected = folder_state(&log);
        let (mode, data) = expected[&all[0].path].clone();
        expected.insert(all[0].path.clone(), (mode, data[..at].to_vec()));
        if !trailing {
            for id in &ids[2..] {
                let path = segment(dir.path(), *id);
                if let Some(found) = expected.remove(&path) {
                    expected.insert(renamed(&path, ".damaged"), found);
                }
            }
        }

        if unreadable {
            let later = segment(dir.path(), ids[2]);
            let later_mode = expected[&renamed(&later, ".damaged")].0;
            set_mode(&later, 0o000);
            assert_refused(dir.path(), &denied(&later), name);
            set_mode(&later, later_mode);
        }

        let e = open(dir.path());
        for i in 0..kept.saturating_sub(10) {
            assert_eq!(
                body_of(&e, &id_of(i)).as_deref(),
                Some("logged"),
                "{name}: {i}"
            );
        }
        assert_eq!(body_of(&e, &id_of(219)), None, "{name}");
        e.abandon();

        let mut state = folder_state(&log);
        let tail = state
            .remove(&renamed(&all[0].path, ".tail.damaged"))
            .unwrap_or_else(|| panic!("{name}: the end of the segment was not kept"));
        assert!(tail.1 == data[at..], "{name}: the kept end is not the same");
        let new = state
            .remove(&segment(dir.path(), fresh))
            .unwrap_or_else(|| panic!("{name}: no new segment"));
        assert_eq!(new.1.len(), SEGMENT_HEADER, "{name}");
        expected.remove(&segment(dir.path(), fresh));
        assert!(state == expected, "{name}: the folder is not as expected");
    }
}

#[test]
fn test_writes_after_damage_are_kept_across_segments() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    seed(dir.path(), 220);
    let ids = segments(dir.path());
    assert!(ids.len() >= 4, "too few segments {ids:?}");
    let all = batches(dir.path(), ids[1]);
    damage(&all[0].path, all[2].offset + BATCH_HEADER + 3);

    let e = open(dir.path());
    for i in 0..300 {
        put(&e, &id_of(i), "after");
    }
    flush(&e);
    let fresh = ids[ids.len() - 1] + 1;
    assert!(
        segment(dir.path(), fresh + 1).exists(),
        "the next segment was not created"
    );
    assert!(!segment(dir.path(), ids[2]).exists(), "a number was reused");
    e.abandon();

    let e = open(dir.path());
    for i in 0..300 {
        assert_eq!(body_of(&e, &id_of(i)).as_deref(), Some("after"), "{i}");
    }
    close(e);
}

#[test]
fn test_repair_does_not_skip_an_unknown_record_type() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    seed(dir.path(), 5);
    let last = batches(dir.path(), 1)
        .pop()
        .unwrap_or_else(|| panic!("the log has no batch"));
    set_unknown_type(&last);
    let before = folder_state(dir.path());

    let out = Captured::default();
    let range = (last.lsn, last.lsn);
    let mut answer = io::Cursor::new(format!("{0}-{0}\n", last.lsn).into_bytes());
    let code = cmd::skip_batches(options(dir.path()), &[range], &mut answer, out.sink());
    let text = out.text();

    assert_eq!(code, cmd::EXIT_ERROR, "{text}");
    assert!(
        text.contains(&format!(
            "The repair failed: cannot replay the log: {}",
            last.message()
        )),
        "{text}"
    );
    assert!(!text.contains("to skip this batch"), "{text}");
    assert!(
        folder_state(dir.path()) == before,
        "the command changed the folder"
    );
}

#[test]
fn test_a_kept_copy_is_never_replayed() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    seed(dir.path(), 5);
    let last = batches(dir.path(), 1)
        .pop()
        .unwrap_or_else(|| panic!("the log has no batch"));
    let log = read(&last.path);
    set_unknown_type(&last);
    let copy = dir
        .path()
        .join(LOG_FOLDER)
        .join(journal::copy_name(last.lsn, last.lsn));
    write(
        &copy,
        &read(&last.path)[last.offset..last.offset + last.size],
    );
    write(&last.path, &log);

    let recs = journal::read_batch_file(&OsFs, &copy).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(recs[0].kind, Kind(UNKNOWN));

    let e = open(dir.path());
    assert_eq!(body_of(&e, &id_of(4)).as_deref(), Some("logged"));
    close(e);
}

pub(crate) const KEPT_FIRST: &str = "kept-first";
const KEPT_LATER: &str = "kept-later";

pub(crate) fn seed_for_compaction(dir: &Path) {
    let e = open(dir);
    put(&e, KEPT_FIRST, "kept");
    for i in 0..10 {
        put(&e, &id_of(i), "first");
    }
    put(&e, KEPT_LATER, "kept");
    for i in 10..120 {
        put(&e, &id_of(i), "first");
    }
    for i in 0..120 {
        put(&e, &id_of(i), "second");
    }
    checkpoint(&e);
    close(e);
}

pub(crate) fn logged_batches(dir: &Path) -> usize {
    segments(dir)
        .into_iter()
        .map(|id| batches(dir, id).len())
        .sum()
}

fn last_lsn(dir: &Path) -> u64 {
    segments(dir)
        .into_iter()
        .flat_map(|id| batches(dir, id))
        .map(|b| b.lsn)
        .max()
        .unwrap_or_default()
}

#[test]
fn test_compaction_leaves_a_segment_with_a_recoverable_batch_and_cleans_the_next() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let e = open(dir.path());
    for i in 0..200 {
        put(&e, &id_of(i), "first");
    }
    for i in (0..200).filter(|i| i % 20 != 0) {
        put(&e, &id_of(i), "second");
    }
    checkpoint(&e);
    close(e);
    let target = batches(dir.path(), 1)[3].clone();
    let mut data = read(&target.path);
    let at = target.offset + 12;
    let count = le32(&data[at..]) + 1;
    data[at..at + 4].copy_from_slice(&count.to_le_bytes());
    write(&target.path, &data);
    let content = read(&target.path);
    assert!(segment(dir.path(), 2).exists(), "one segment only");

    let ahead = Arc::new(AtomicU64::new(0));
    let seen = ahead.clone();
    let mut opts = options(dir.path());
    opts.background = false;
    opts.compaction_clock = Some(Arc::new(move || {
        Instant::now() + Duration::from_secs(seen.load(Ordering::SeqCst))
    }));
    let logged = logged_by(|| {
        let e = ariane::open(opts).unwrap_or_else(|err| panic!("cannot open the engine: {err}"));
        for round in 0..3 {
            ahead.store(600 * round, Ordering::SeqCst);
            e.compact(1000)
                .unwrap_or_else(|err| panic!("round {round}: {err}"));
            checkpoint(&e);
            put(&e, "other", "more");
            checkpoint(&e);
        }
        close(e);
    });

    assert!(read(&target.path) == content, "the segment changed");
    assert!(
        !segment(dir.path(), 2).exists(),
        "the next segment was not cleaned"
    );
    assert_eq!(
        logged.matches("left out of compaction").count(),
        1,
        "{logged}"
    );
}

#[test]
fn test_compaction_moves_nothing_from_a_segment_with_an_unknown_record_type() {
    let _serial = crate::serial();
    for (name, pick) in [("last batch", usize::MAX), ("before a kept document", 5)] {
        let dir = TempDir::new();
        seed_for_compaction(dir.path());
        let first = batches(dir.path(), 1);
        let target = first[pick.min(first.len() - 1)].clone();
        set_unknown_type(&target);
        let content = read(&target.path);

        let ahead = Arc::new(AtomicU64::new(0));
        let seen = ahead.clone();
        let mut opts = options(dir.path());
        opts.compaction_clock = Some(Arc::new(move || {
            Instant::now() + Duration::from_secs(seen.load(Ordering::SeqCst))
        }));
        let e = ariane::open(opts).unwrap_or_else(|err| panic!("cannot open the engine: {err}"));
        put(&e, "other", "before");
        checkpoint(&e);
        let count = logged_batches(dir.path());
        let lsn = last_lsn(dir.path());
        match e.compact(1000) {
            Ok(n) => panic!("{name}: {n} segments were compacted"),
            Err(err) => assert_eq!(err.to_string(), target.message(), "{name}"),
        }
        assert!(
            matches!(e.compact(1000), Ok(0)),
            "{name}: the second pass read the segment again"
        );
        ahead.store(600, Ordering::SeqCst);
        match e.compact(1000) {
            Ok(n) => panic!("{name}: {n} segments were compacted after the delay"),
            Err(err) => assert_eq!(err.to_string(), target.message(), "{name}"),
        }
        flush(&e);
        assert_eq!(logged_batches(dir.path()), count, "{name}: a batch moved");

        put(&e, "other", "one");
        flush(&e);
        assert_eq!(last_lsn(dir.path()), lsn + 1, "{name}: a record was added");
        checkpoint(&e);
        put(&e, "other", "two");
        checkpoint(&e);
        assert!(
            target.path.exists() && read(&target.path) == content,
            "{name}: the segment changed"
        );
        for id in [KEPT_FIRST, KEPT_LATER] {
            assert_eq!(body_of(&e, id).as_deref(), Some("kept"), "{name}");
        }
        close(e);

        let e = open(dir.path());
        for id in [KEPT_FIRST, KEPT_LATER] {
            assert_eq!(body_of(&e, id).as_deref(), Some("kept"), "{name}");
        }
        close(e);
    }
}

#[test]
fn test_compaction_of_a_damaged_segment_fails_as_before() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    seed_for_compaction(dir.path());
    let target = batches(dir.path(), 1)[5].clone();
    damage(&target.path, target.offset + BATCH_HEADER + 3);

    let e = open(dir.path());
    put(&e, "other", "before");
    checkpoint(&e);
    let count = logged_batches(dir.path());
    match e.compact(1000) {
        Ok(n) => panic!("{n} segments were compacted"),
        Err(err) => assert_eq!(
            err.to_string(),
            format!("segment 1 offset {}: journal: corrupt batch", target.offset)
        ),
    }
    flush(&e);
    assert_eq!(
        logged_batches(dir.path()),
        count + 1,
        "the document before the damage was not moved"
    );
    assert_eq!(body_of(&e, KEPT_FIRST).as_deref(), Some("kept"));
    close(e);
}

pub(crate) fn write_config(dir: &Path, folder: &Path) -> PathBuf {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|ln| ln.local_addr())
        .unwrap_or_else(|err| panic!("no free port: {err}"))
        .port();
    let path = dir.join("elysian.yaml");
    write(
        &path,
        format!(
            "store:
  folder: {}
  shards: 4
server:
  http: {{ enabled: true, host: 127.0.0.1, port: {port} }}
  tcp: {{ enabled: false, host: 127.0.0.1, port: 1 }}
log: {{ level: info, format: text }}
",
            folder.display()
        )
        .as_bytes(),
    );
    path
}

pub(crate) fn run_binary(config: &Path, args: &[&str]) -> (Option<i32>, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_elysiandb"))
        .arg("--config")
        .arg(config)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap_or_else(|err| panic!("cannot run the binary: {err}"));
    let out = child.stdout.take();
    let reader = thread::spawn(move || {
        let mut b = Vec::new();
        if let Some(mut out) = out {
            let _ = out.read_to_end(&mut b);
        }
        b
    });

    let deadline = Instant::now() + PROCESS_LIMIT;
    let code = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code(),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("the binary did not stop with {args:?}");
            }
        }
    };
    let text = reader.join().unwrap_or_default();
    (code, String::from_utf8_lossy(&text).into_owned())
}

#[test]
fn test_check_and_the_start_refuse_an_unknown_record_type_alike() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let folder = dir.path().join("data");
    seed(&folder, 5);
    let last = batches(&folder, 1)
        .pop()
        .unwrap_or_else(|| panic!("the log has no batch"));
    set_unknown_type(&last);
    let config = write_config(dir.path(), &folder);
    let before = folder_state(&folder);

    let (code, text) = run_binary(&config, &["server"]);
    assert_eq!(code, Some(1), "{text}");
    let line = text
        .lines()
        .find(|l| l.contains("level=ERROR"))
        .unwrap_or_else(|| panic!("no error: {text}"));
    assert!(
        line.contains("msg=\"cannot open the data folder\" component=storage"),
        "{text}"
    );
    assert!(
        line.contains(&format!(
            "err=\"cannot replay the log: {}\"",
            last.message()
        )),
        "{text}"
    );
    assert!(
        folder_state(&folder) == before,
        "the server changed the folder"
    );

    let (code, text) = run_binary(&config, &["repair-log", "--check"]);
    assert_eq!(code, Some(cmd::EXIT_ERROR), "{text}");
    assert!(
        text.contains(&format!(
            "The check failed: cannot replay the log: {}",
            last.message()
        )),
        "{text}"
    );
    assert!(
        folder_state(&folder) == before,
        "the check changed the folder"
    );
}

use std::io;
use std::path::Path;

use elysiandb::cmd;
use elysiandb::hash::crc32c;

use crate::tempdir::TempDir;
use crate::unknown_records::{
    BATCH_HEADER, Captured, KEPT_FIRST, Logged, SEGMENT_HEADER, assert_refused, batches, body_of,
    checkpoint, close, damage, flush, folder_state, id_of, logged_batches, open, options, put,
    read, run_binary, seed, seed_for_compaction, segment, segments, write, write_config,
};

const ADVICE: &str = "nothing was changed, restore a backup into an empty folder";
const ENTITY_LENGTH: usize = BATCH_HEADER + 11;
const OTHER_TYPE: u8 = 13;

fn change(b: &Logged, f: impl Fn(&mut [u8])) {
    let mut data = read(&b.path);
    let batch = &mut data[b.offset..b.offset + b.size];
    f(batch);
    let sum = crc32c::checksum(&batch[BATCH_HEADER..]);
    batch[8..12].copy_from_slice(&sum.to_le_bytes());
    write(&b.path, &data);
}

fn set_unreadable(b: &Logged) {
    change(b, |batch| batch[ENTITY_LENGTH] = 0x7f);
}

fn message(b: &Logged) -> String {
    format!(
        "journal: unreadable batch (segment {}, offset {})",
        b.segment, b.offset
    )
}

fn start_message(b: &Logged) -> String {
    format!("{}: {ADVICE}", message(b))
}

fn last_batch(dir: &Path) -> Logged {
    let last = segments(dir).pop().unwrap_or_default();
    batches(dir, last)
        .pop()
        .unwrap_or_else(|| panic!("the log has no batch"))
}

#[test]
fn test_an_unreadable_batch_refuses_the_start() {
    let _serial = crate::serial();
    for (name, logged) in [("at the end", 5), ("before other segments", 220)] {
        let dir = TempDir::new();
        seed(dir.path(), logged);
        let target = if logged == 5 {
            last_batch(dir.path())
        } else {
            batches(dir.path(), 2)[3].clone()
        };
        set_unreadable(&target);

        assert_refused(dir.path(), &start_message(&target), name);
    }
}

#[test]
fn test_an_unknown_record_of_another_shape_refuses_the_start() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    seed(dir.path(), 5);
    let last = last_batch(dir.path());
    change(&last, |batch| {
        batch[BATCH_HEADER] = OTHER_TYPE;
        batch[BATCH_HEADER + 9..].fill(0xff);
    });

    let message = format!(
        "journal: unknown record type {OTHER_TYPE} at lsn {} (segment {}, offset {}): this version cannot read this log, start the version that wrote it",
        last.lsn, last.segment, last.offset
    );
    assert_refused(dir.path(), &message, "another shape");
}

#[test]
fn test_an_unreadable_batch_after_damage_refuses_before_any_change() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    seed(dir.path(), 220);
    let ids = segments(dir.path());
    assert!(ids.len() >= 4, "too few segments {ids:?}");
    let damaged = batches(dir.path(), ids[1])[2].clone();
    let target = batches(dir.path(), ids[3])[3].clone();
    set_unreadable(&target);
    damage(&damaged.path, damaged.offset + BATCH_HEADER + 3);

    assert_refused(dir.path(), &start_message(&target), "after damage");
}

#[test]
fn test_compaction_moves_nothing_from_a_segment_with_an_unreadable_batch() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    seed_for_compaction(dir.path());
    let target = batches(dir.path(), 1)[20].clone();
    set_unreadable(&target);
    let content = read(&target.path);

    let e = open(dir.path());
    put(&e, "other", "before");
    checkpoint(&e);
    let logged = logged_batches(dir.path());
    match e.compact(1000) {
        Ok(n) => panic!("{n} segments were compacted"),
        Err(err) => assert_eq!(err.to_string(), message(&target)),
    }
    flush(&e);
    assert_eq!(logged_batches(dir.path()), logged, "a batch moved");
    assert!(read(&target.path) == content, "the segment changed");
    assert_eq!(body_of(&e, KEPT_FIRST).as_deref(), Some("kept"));
    close(e);
}

#[test]
fn test_repair_does_not_skip_an_unreadable_batch() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    seed(dir.path(), 5);
    let last = last_batch(dir.path());
    set_unreadable(&last);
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
            start_message(&last)
        )),
        "{text}"
    );
    assert!(
        folder_state(dir.path()) == before,
        "the command changed the folder"
    );
}

#[test]
fn test_check_and_the_start_refuse_an_unreadable_batch_alike() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let folder = dir.path().join("data");
    seed(&folder, 5);
    let last = last_batch(&folder);
    set_unreadable(&last);
    let config = write_config(dir.path(), &folder);
    let before = folder_state(&folder);

    let (code, text) = run_binary(&config, &["server"]);
    assert_eq!(code, Some(1), "{text}");
    assert!(
        text.contains(&format!(
            "err=\"cannot replay the log: {}\"",
            start_message(&last)
        )),
        "{text}"
    );
    let (code, text) = run_binary(&config, &["repair-log", "--check"]);
    assert_eq!(code, Some(cmd::EXIT_ERROR), "{text}");
    assert!(
        text.contains(&format!(
            "The check failed: cannot replay the log: {}",
            start_message(&last)
        )),
        "{text}"
    );
    assert!(folder_state(&folder) == before, "the folder changed");
}

#[test]
fn test_a_torn_end_always_starts() {
    let _serial = crate::serial();
    for shift in 0..32 {
        let dir = TempDir::new();
        let e = open(dir.path());
        put(&e, "kept", &"k".repeat(400 + shift));
        put(&e, "last", &"l".repeat(1100));
        flush(&e);
        e.abandon();
        let last = last_batch(dir.path());
        let whole = read(&last.path);

        let mut ends = Vec::new();
        if shift == 0 {
            ends.extend((0..last.size).map(|n| whole[..last.offset + n].to_vec()));
        }
        for size in [512, 16] {
            let first = last.offset / size;
            let sectors = (last.offset + last.size - 1) / size - first + 1;
            let lost: Vec<u64> = if sectors <= 6 {
                (1..1 << sectors).collect()
            } else {
                (1..16u64)
                    .map(|i| i.wrapping_mul(0x9e37_79b9_7f4a_7c15))
                    .chain([1, 2, 3])
                    .collect()
            };
            for lost in lost {
                let mut end = whole.clone();
                for s in (0..sectors.min(64)).filter(|s| lost >> s & 1 == 1) {
                    let from = ((first + s) * size).max(last.offset);
                    let to = ((first + s + 1) * size).min(end.len());
                    end[from..to].fill(0);
                }
                ends.push(end);
            }
        }

        for end in ends {
            write(&last.path, &end);
            let e = open(dir.path());
            assert!(body_of(&e, "kept").is_some(), "shift {shift}");
            assert_eq!(body_of(&e, "last").is_some(), end == whole, "shift {shift}");
            e.abandon();
        }
    }
}

#[test]
fn test_a_segment_cut_at_its_start_is_dropped() {
    let _serial = crate::serial();
    for kept in [0, 8, SEGMENT_HEADER] {
        let dir = TempDir::new();
        seed(dir.path(), 220);
        let id = segments(dir.path()).pop().unwrap_or_default();
        let path = segment(dir.path(), id);
        write(&path, &read(&path)[..kept]);

        let e = open(dir.path());
        assert_eq!(body_of(&e, &id_of(0)).as_deref(), Some("logged"), "{kept}");
        close(e);
    }
}

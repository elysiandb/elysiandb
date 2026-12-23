use std::collections::BTreeSet;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use elysiandb::ariane;
use elysiandb::cmd;
use elysiandb::durable::{Fs, FsError, OsFs, PREVIOUS_MANIFEST};
use elysiandb::gocompat::errors::{self, BoxError};
use elysiandb::hash::crc32c;
use elysiandb::journal::{self, Loss, Position, Record};

use crate::fresh_segment::{
    docs, filled, lacking, listed, logged_by, logged_by_a_start, manifest, marked, point_at,
    refusing, rewrite_manifest,
};
use crate::log_reads::{Fault, faulty};
use crate::memfs::{MemFs, new_mem_fs};
use crate::page_sync::copy_tree;
use crate::tempdir::TempDir;
use crate::unknown_records::{
    BATCH_HEADER, Logged, assert_incomplete, batches, body_of, check, checkpoint, damage, flush,
    folder_state, id_of, missing, open, options, put, read, segment, segments, shortened,
    unreached, write,
};

const KEPT: usize = 30;
const LSN_JUMP: u64 = 1 << 32;
const FAILED: &str = "the batch is refused by the test";

fn small() -> journal::Options {
    journal::Options {
        mode: journal::Mode::Sync,
        segment_size: 256,
        ..journal::Options::default()
    }
}

fn written(log: &Path, count: usize) {
    let j = journal::open(log, small()).unwrap_or_else(|err| panic!("{err}"));
    j.start();
    for _ in 0..count {
        let mut recs = [Record {
            kind: journal::KIND_KV_PUT,
            key: b"key".to_vec(),
            value: vec![b'v'; 100],
            ..Record::default()
        }];
        j.append(&mut recs)
            .unwrap_or_else(|err| panic!("{err}"))
            .wait()
            .unwrap_or_else(|err| panic!("{err}"));
    }
    j.close().unwrap_or_else(|err| panic!("{err}"));
}

fn renumber(dir: &Path, id: u32, lsn: u64) {
    let found = batches(dir, id);
    assert_eq!(found.len(), 1, "segment {id}");
    let batch = &found[0];
    let payload = batch.offset + BATCH_HEADER;
    let mut data = read(&batch.path);
    data[payload + 1..payload + 9].copy_from_slice(&lsn.to_le_bytes());
    let sum = crc32c::checksum(&data[payload..batch.offset + batch.size]);
    data[batch.offset + 8..batch.offset + 12].copy_from_slice(&sum.to_le_bytes());
    write(&batch.path, &data);
}

fn replayed(
    log: &Path,
    cited: Option<&BTreeSet<u32>>,
    failing: bool,
) -> (Result<journal::ReplayStats, BoxError>, usize) {
    let j = journal::open(log, small()).unwrap_or_else(|err| panic!("{err}"));
    let from = Position {
        segment: 1,
        offset: 0,
    };
    let mut applied = 0;
    let result = j.replay_batches(from, true, cited, |step| {
        if let journal::Replayed::Batch { .. } = step {
            applied += 1;
            if failing {
                return Err(errors::new(FAILED));
            }
        }
        Ok(())
    });
    j.abandon();
    (result, applied)
}

fn losses(result: Result<journal::ReplayStats, BoxError>) -> Vec<Loss> {
    let err = match result {
        Ok(stats) => panic!("the log was accepted: {stats:?}"),
        Err(err) => err,
    };
    match err.downcast_ref::<journal::LogIncomplete>() {
        Some(incomplete) => incomplete.losses.clone(),
        None => panic!("another error: {err}"),
    }
}

fn body(tag: &str) -> String {
    format!("{tag}-{}", "x".repeat(400))
}

fn keyed(dir: &Path) {
    let e = open(dir);
    e.kv_put(b"key", b"value", 0)
        .unwrap_or_else(|err| panic!("the write of the key failed: {err}"));
    put(&e, "a", "first");
    checkpoint(&e);
    for i in 0..KEPT {
        put(&e, &id_of(i), &body("logged"));
    }
    flush(&e);
    e.abandon();
    assert!(segments(dir).len() >= 3, "{:?}", segments(dir));
}

fn unrecognised(dir: &Path, id: u32) -> String {
    format!(
        "the header of {} is damaged and the file cannot be recognised as segment {id}. Nothing was changed. If this file was moved or replaced, put the original back. Otherwise copy the whole data folder first, then restore a backup into an empty folder, or run `elysiandb repair-log --accept-loss`: it names the files to move out of the log folder before the loss can be accepted",
        segment(dir, id).display()
    )
}

#[test]
fn a_key_in_a_missing_segment_is_reported_with_the_log() {
    let _serial = crate::serial();
    for case in ["missing", "missing, torn end", "short"] {
        let dir = TempDir::new();
        keyed(dir.path());
        let first = segment(dir.path(), 1);
        if case == "missing, torn end" {
            let last = *segments(dir.path()).last().unwrap_or(&0);
            let n = segment(dir.path(), last);
            let data = read(&n);
            write(&n, &data[..data.len() - 3]);
        }
        let message = if case == "short" {
            write(&first, &read(&first)[..16]);
            assert_incomplete(dir.path(), &shortened(1), case);
            point_at(dir.path(), 1, 16);
            shortened(1)
        } else {
            std::fs::remove_file(&first).unwrap_or_else(|err| panic!("{err}"));
            assert_incomplete(dir.path(), &missing(1), case);
            point_at(dir.path(), 1, 16);
            assert_incomplete(dir.path(), &lacking(1), case);
            marked(dir.path(), 1);
            missing(1)
        };

        assert_incomplete(dir.path(), &message, case);
    }

    let dir = TempDir::new();
    keyed(dir.path());
    std::fs::remove_file(segment(dir.path(), 1)).unwrap_or_else(|err| panic!("{err}"));
    damage(&segment(dir.path(), 2), 0);
    assert_incomplete(
        dir.path(),
        &format!(
            "the log is incomplete: log segment 1 is missing (log/000001.seg) and the last checkpoint needs it; the header of {} is damaged and the file cannot be recognised as segment 2. Recorded writes are missing, and documents or keys may come back with older content. Nothing was changed. If log files were moved, put the originals back. Otherwise restore a backup into an empty folder, or run `elysiandb repair-log --accept-loss` to start without the missing writes",
            segment(dir.path(), 2).display()
        ),
        "a missing segment then a refused header",
    );
    point_at(dir.path(), 1, 16);
    assert_incomplete(
        dir.path(),
        &format!(
            "the log is incomplete: log segment 1 is missing (log/000001.seg); the header of {} is damaged and the file cannot be recognised as segment 2. Recorded writes are missing, and documents or keys may come back with older content. Nothing was changed. If log files were moved, put the originals back. Otherwise restore a backup into an empty folder, or run `elysiandb repair-log --accept-loss` to start without the missing writes",
            segment(dir.path(), 2).display()
        ),
        "a cited segment then a refused header",
    );
    marked(dir.path(), 1);
    assert_incomplete(
        dir.path(),
        &unrecognised(dir.path(), 2),
        "a refused header after the missing segment",
    );
}

#[test]
fn a_missing_checkpoint_segment_is_refused() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    keyed(dir.path());
    let first = segment(dir.path(), 1);
    let data = read(&first);
    std::fs::remove_file(&first).unwrap_or_else(|err| panic!("{err}"));

    assert_incomplete(
        dir.path(),
        "the log is incomplete: log segment 1 is missing (log/000001.seg) and the last checkpoint needs it. Recorded writes are missing, and documents or keys may come back with older content. Nothing was changed. If log files were moved, put the originals back. Otherwise restore a backup into an empty folder, or run `elysiandb repair-log --accept-loss` to start without the missing writes",
        "with a checkpoint",
    );
    write(&first, &data);
    open(dir.path()).abandon();

    let dir = TempDir::new();
    let e = open(dir.path());
    for i in 0..KEPT {
        put(&e, &id_of(i), &body("logged"));
    }
    flush(&e);
    e.abandon();
    assert!(!dir.path().join(ariane::MANIFEST_FILE).exists());
    assert!(
        segments(dir.path()).len() >= 3,
        "{:?}",
        segments(dir.path())
    );
    std::fs::remove_file(segment(dir.path(), 1)).unwrap_or_else(|err| panic!("{err}"));

    assert_incomplete(
        dir.path(),
        "the log is incomplete: log segment 1 is missing (log/000001.seg). Recorded writes are missing, and documents or keys may come back with older content. Nothing was changed. If log files were moved, put the originals back. Otherwise restore a backup into an empty folder, or run `elysiandb repair-log --accept-loss` to start without the missing writes",
        "without a checkpoint",
    );
}

#[test]
fn a_short_checkpoint_segment_is_refused() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    keyed(dir.path());
    let first = segment(dir.path(), 1);
    let data = read(&first);
    let at = manifest(dir.path()).offset as usize;
    assert!(at > 16 && at <= data.len(), "{at}");

    for copy in [false, true] {
        if copy {
            marked(dir.path(), 1);
        }
        for size in [0, 10, 16, at - 1] {
            write(&first, &data[..size]);
            assert_incomplete(
                dir.path(),
                &shortened(1),
                &format!("{size} bytes, copy {copy}"),
            );
        }
    }

    write(&first, &data);
    open(dir.path()).abandon();
}

#[test]
fn a_missing_log_folder_is_refused() {
    let _serial = crate::serial();
    for later in [false, true] {
        let dir = TempDir::new();
        if later {
            let e = open(dir.path());
            e.kv_put(b"key", b"value", 0)
                .unwrap_or_else(|err| panic!("the write of the key failed: {err}"));
            for i in 0..KEPT {
                put(&e, &id_of(i), &body("logged"));
            }
            checkpoint(&e);
            e.abandon();
        } else {
            keyed(dir.path());
        }
        let needed = manifest(dir.path()).segment;
        assert_eq!(needed > 1, later, "{needed}");
        let log = dir.path().join(ariane::LOG_FOLDER);
        std::fs::remove_dir_all(&log).unwrap_or_else(|err| panic!("{err}"));

        assert_incomplete(dir.path(), &missing(needed), &format!("later {later}"));
        assert!(!log.exists(), "later {later}: the log folder was created");
    }

    let tmp = TempDir::new();
    let dir = tmp.path().join("earlier");
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/compat/testdata/pr-format1/format1");
    copy_tree(&fixture, &dir);
    write(&dir.join(ariane::LOCK_FILE), b"");
    let log = dir.join(ariane::LOG_FOLDER);
    std::fs::remove_dir_all(&log).unwrap_or_else(|err| panic!("{err}"));

    assert_incomplete(&dir, &missing(1), "an earlier format");
    assert!(!log.exists(), "the log folder was created");
    assert!(
        !dir.join(elysiandb::durable::PAGES_FOLDER).exists(),
        "the page folder was created"
    );
}

#[test]
fn a_healthy_folder_starts_in_every_mode() {
    let _serial = crate::serial();
    for mode in [
        journal::Mode::Background,
        journal::Mode::Write,
        journal::Mode::Sync,
    ] {
        let dir = TempDir::new();
        let start = || {
            ariane::open(ariane::Options {
                durability: mode,
                ..options(dir.path())
            })
            .unwrap_or_else(|err| panic!("{mode:?}: {err}"))
        };

        let e = start();
        checkpoint(&e);
        e.abandon();
        let e = start();
        put(&e, "a", "first");
        checkpoint(&e);
        put(&e, "b", "second");
        flush(&e);
        e.abandon();
        let e = start();
        assert_eq!(body_of(&e, "a").as_deref(), Some("first"), "{mode:?}");
        assert_eq!(body_of(&e, "b").as_deref(), Some("second"), "{mode:?}");
        e.close().unwrap_or_else(|err| panic!("{mode:?}: {err}"));

        point_at(dir.path(), 1, 16);
        let log = dir.path().join(ariane::LOG_FOLDER);
        std::fs::remove_dir_all(&log).unwrap_or_else(|err| panic!("{err}"));
        assert_incomplete(dir.path(), &lacking(1), &format!("{mode:?}"));

        let dir = TempDir::new();
        let e = open(dir.path());
        checkpoint(&e);
        e.abandon();
        point_at(dir.path(), 1, 16);
        let log = dir.path().join(ariane::LOG_FOLDER);
        std::fs::remove_dir_all(&log).unwrap_or_else(|err| panic!("{err}"));
        started_on(dir.path(), mode, Arc::new(OsFs)).abandon();
        assert!(log.exists(), "{mode:?}: the log folder was not created");
    }
}

#[test]
fn a_read_error_is_never_a_missing_segment() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    keyed(dir.path());
    let second = segment(dir.path(), 2);
    let batch = batches(dir.path(), 2)[0].offset;
    damage(&second, 0);
    damage(&second, batch + BATCH_HEADER + 4);
    let first = segment(dir.path(), 1);
    let before = folder_state(dir.path());

    for (fault, message) in [
        (
            Fault::Open,
            FsError::new("open", &first, io::Error::from_raw_os_error(libc::EIO)).to_string(),
        ),
        (
            Fault::Read,
            FsError::new("read", &first, io::Error::from_raw_os_error(libc::EIO)).to_string(),
        ),
        (
            Fault::ReadOnce,
            FsError::new("read", &first, io::Error::from_raw_os_error(libc::EIO)).to_string(),
        ),
        (
            Fault::ShortAtEnd,
            format!("read {}: unexpected end of file", first.display()),
        ),
    ] {
        match ariane::open(faulty(dir.path(), 1, fault)) {
            Ok(e) => {
                e.abandon();
                panic!("the folder opened: {fault:?}");
            }
            Err(err) => assert_eq!(err.to_string(), message, "{fault:?}"),
        }
        assert!(
            folder_state(dir.path()) == before,
            "the start changed the folder: {fault:?}"
        );
    }
}

#[test]
fn a_key_error_comes_before_a_listing_error() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    keyed(dir.path());
    let first = segment(dir.path(), 1);
    std::fs::remove_file(&first).unwrap_or_else(|err| panic!("{err}"));
    point_at(dir.path(), 1, 16);
    let before = folder_state(dir.path());

    match ariane::open(faulty(dir.path(), 2, Fault::UnlistedSize)) {
        Ok(e) => {
            e.abandon();
            panic!("the folder opened");
        }
        Err(err) => assert_eq!(
            err.to_string(),
            format!("cannot replay the log: {}", missing(1))
        ),
    }
    assert!(
        folder_state(dir.path()) == before,
        "the start changed the folder"
    );
}

#[test]
fn a_key_before_the_checkpoint_does_not_hide_a_refused_header() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let e = open(dir.path());
    e.kv_put(b"key", b"value", 0)
        .unwrap_or_else(|err| panic!("the write of the key failed: {err}"));
    for i in 0..KEPT {
        put(&e, &id_of(i), &body("logged"));
    }
    checkpoint(&e);
    e.abandon();
    assert!(manifest(dir.path()).segment > 1);
    let next = segments(dir.path()).pop().unwrap_or_default() + 1;
    write(&segment(dir.path(), next), &[0xaa; 64]);
    let first = segment(dir.path(), 1);
    let data = read(&first);
    std::fs::remove_file(&first).unwrap_or_else(|err| panic!("{err}"));

    assert_incomplete(
        dir.path(),
        &unrecognised(dir.path(), next),
        "a key before the checkpoint",
    );

    write(&first, &data);
    assert_incomplete(
        dir.path(),
        &unrecognised(dir.path(), next),
        "the header alone",
    );
}

#[test]
fn a_failing_batch_stops_the_applying_but_not_the_reading() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let log = dir.path().join(ariane::LOG_FOLDER);
    written(&log, 12);
    assert!(
        segments(dir.path()).len() >= 3,
        "{:?}",
        segments(dir.path())
    );

    let (result, applied) = replayed(&log, None, true);
    match result {
        Ok(stats) => panic!("the failure was lost: {stats:?}"),
        Err(err) => assert_eq!(err.to_string(), FAILED),
    }
    assert_eq!(applied, 1);

    let unread = segment(dir.path(), 3);
    let mode = |bits| {
        std::fs::set_permissions(&unread, std::fs::Permissions::from_mode(bits))
            .unwrap_or_else(|err| panic!("{err}"));
    };
    mode(0o000);
    let (result, _) = replayed(&log, None, false);
    assert!(result.is_err(), "the segment was read");
    let (result, _) = replayed(&log, None, true);
    match result {
        Ok(stats) => panic!("the failure was lost: {stats:?}"),
        Err(err) => assert_eq!(err.to_string(), FAILED),
    }
    mode(0o600);

    std::fs::remove_file(segment(dir.path(), 2)).unwrap_or_else(|err| panic!("{err}"));
    let third = segment(dir.path(), 3);
    damage(&third, 0);
    let damaged = vec![Loss::Header {
        segment: 3,
        carried: None,
    }];
    for failing in [false, true] {
        let (result, applied) = replayed(&log, None, failing);
        assert_eq!(losses(result), damaged, "failing {failing}");
        assert_eq!(applied, 1, "failing {failing}");
    }

    damage(&third, 0);
    let mut data = read(&third);
    data[8..12].copy_from_slice(&9u32.to_le_bytes());
    write(&third, &data);
    let (result, _) = replayed(&log, None, true);
    assert_eq!(
        losses(result),
        [Loss::Header {
            segment: 3,
            carried: Some(9),
        }]
    );
}

#[test]
fn nothing_is_applied_once_a_loss_is_found() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let log = dir.path().join(ariane::LOG_FOLDER);
    written(&log, 12);
    for id in [1, 3] {
        std::fs::remove_file(segment(dir.path(), id)).unwrap_or_else(|err| panic!("{err}"));
    }
    damage(&segment(dir.path(), 4), 0);

    let (result, applied) = replayed(&log, Some(&BTreeSet::new()), false);
    assert_eq!(
        losses(result),
        [
            Loss::Missing {
                segment: 1,
                checkpoint: false,
            },
            Loss::Missing {
                segment: 3,
                checkpoint: false,
            },
            Loss::Header {
                segment: 4,
                carried: None,
            },
        ]
    );
    assert_eq!(applied, 0);
}

#[test]
fn the_log_is_read_without_a_gap_up_to_a_number() {
    let _serial = crate::serial();
    for (lsns, reached) in [
        (vec![1, 2, 3, 4], 4),
        (vec![2, 3], 0),
        (vec![1, 2, 7, 8], 2),
        (vec![1, 2, 7, 3], 2),
        (vec![1, 2, 3, 2, 4], 4),
        (vec![1, 2, 3 + LSN_JUMP, 4 + LSN_JUMP], 4 + LSN_JUMP),
    ] {
        let dir = TempDir::new();
        let log = dir.path().join(ariane::LOG_FOLDER);
        written(&log, lsns.len());
        for (id, &lsn) in (1..).zip(&lsns) {
            renumber(dir.path(), id, lsn);
        }

        let (result, _) = replayed(&log, None, false);
        let stats = result.unwrap_or_else(|err| panic!("{lsns:?}: {err}"));
        assert_eq!(stats.reached, reached, "{lsns:?}");
        assert_eq!(stats.batches, lsns.len(), "{lsns:?}");
    }
}

#[test]
fn the_segments_are_listed_before_the_empty_end_is_left_out() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let log = dir.path().join(ariane::LOG_FOLDER);
    written(&log, 2);
    write(&segment(dir.path(), 5), &[]);
    for name in [
        "000003.seg.damaged",
        "000004.seg.damaged.2",
        "000002.seg.tail.damaged",
        "000001.seg.damaged.tmp",
        "000001.seg.tail.damaged.2",
    ] {
        write(&log.join(name), b"kept");
    }

    let (result, _) = replayed(&log, Some(&BTreeSet::new()), false);
    let stats = result.unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(stats.aside, BTreeSet::from([3, 4]));
    assert!(
        stats.listed.iter().any(|s| s.id == 5 && s.size == 0),
        "{:?}",
        stats.listed
    );
}

const MODES: [journal::Mode; 3] = [
    journal::Mode::Background,
    journal::Mode::Write,
    journal::Mode::Sync,
];

fn remove(e: &ariane::Engine, id: &str) {
    e.update(|tx| {
        tx.delete(b"items", id.as_bytes());
        Ok(())
    })
    .unwrap_or_else(|err| panic!("the delete of {id} failed: {err}"));
}

fn three_writes(dir: &Path, delete_last: bool) -> Vec<Logged> {
    let e = open(dir);
    put(&e, "a", "first");
    put(&e, "b", "first");
    if delete_last {
        remove(&e, "a");
    } else {
        put(&e, "c", "first");
    }
    checkpoint(&e);
    e.abandon();
    let logged = batches(dir, 1);
    assert_eq!(logged.len(), 3);
    assert_eq!(manifest(dir).lsn, logged[2].lsn);
    logged
}

fn checkpoint_taken_at(dir: &Path, batch: &Logged) {
    let mut m = manifest(dir);
    m.segment = batch.segment;
    m.lsn = batch.lsn - 1;
    m.offset = batch.offset as u32;
    rewrite_manifest(dir, &m);
}

#[test]
fn a_log_that_ends_before_a_recorded_write_is_refused() {
    let _serial = crate::serial();
    for case in ["cut", "cut before a delete", "damaged", "zeroed", "emptied"] {
        let dir = TempDir::new();
        let logged = three_writes(dir.path(), case == "cut before a delete");
        checkpoint_taken_at(dir.path(), &logged[1]);
        let n = segment(dir.path(), 1);
        let mut data = read(&n);
        let mut reached = logged[1].lsn - 1;
        match case {
            "damaged" => {
                damage(&n, logged[2].offset + BATCH_HEADER + 4);
                reached = logged[2].lsn - 1;
            }
            "zeroed" => {
                data[logged[1].offset..].fill(0);
                write(&n, &data);
            }
            "emptied" => {
                point_at(dir.path(), 1, 16);
                write(&n, &data[..16]);
            }
            _ => write(&n, &data[..logged[1].offset]),
        }

        assert_incomplete(dir.path(), &unreached(reached, logged[2].lsn), case);
    }
}

#[test]
fn an_emptied_checkpoint_segment_that_is_cited_is_refused() {
    let _serial = crate::serial();
    for (at_the_end, size) in [(true, 0), (true, 16), (false, 0), (false, 16)] {
        let case = format!("at the end {at_the_end}, {size} bytes");
        let dir = TempDir::new();
        let logged = three_writes(dir.path(), false);
        if !at_the_end {
            checkpoint_taken_at(dir.path(), &logged[1]);
            point_at(dir.path(), 1, 16);
        }
        let n = segment(dir.path(), 1);
        write(&n, &read(&n)[..size]);
        let message = match (at_the_end, size) {
            (true, _) => shortened(1),
            (false, 0) => unrecognised(dir.path(), 1),
            (false, _) => unreached(logged[1].lsn - 1, logged[2].lsn),
        };

        assert_incomplete(dir.path(), &message, &case);
    }
}

#[test]
fn a_write_recorded_by_a_key_alone_is_missing() {
    let _serial = crate::serial();
    for (case, value) in [("value", &b"value"[..]), ("empty value", &b""[..])] {
        let dir = TempDir::new();
        let e = open(dir.path());
        put(&e, "a", "first");
        e.kv_put(b"key", value, 0)
            .unwrap_or_else(|err| panic!("the write of the key failed: {err}"));
        checkpoint(&e);
        e.abandon();
        let logged = batches(dir.path(), 1);
        assert_eq!(logged.len(), 2);
        let n = segment(dir.path(), 1);
        write(&n, &read(&n)[..logged[1].offset]);
        checkpoint_taken_at(dir.path(), &logged[1]);

        assert_incomplete(
            dir.path(),
            &unreached(logged[1].lsn - 1, logged[1].lsn),
            case,
        );
    }
}

#[test]
fn a_hole_before_a_whole_segment_is_not_read_past() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let e = open(dir.path());
    let mut written = 0;
    while segments(dir.path()).len() < 3 {
        put(&e, &id_of(written), "first");
        written += 1;
    }
    checkpoint(&e);
    e.abandon();
    let recorded = manifest(dir.path()).lsn;
    let logged = batches(dir.path(), 1);
    let last = &logged[logged.len() - 1];
    checkpoint_taken_at(dir.path(), &logged[1]);
    let n = segment(dir.path(), 1);
    write(&n, &read(&n)[..last.offset]);

    assert_incomplete(
        dir.path(),
        &unreached(last.lsn - 1, recorded),
        "a batch is gone before whole segments",
    );
}

#[test]
fn a_hole_after_the_recorded_writes_does_not_stop_the_start() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let hit = filled(dir.path(), true);
    let logged = batches(dir.path(), hit + 1);
    assert!(!batches(dir.path(), hit + 2).is_empty());
    let n = segment(dir.path(), hit + 1);
    write(&n, &read(&n)[..logged[logged.len() - 1].offset]);

    for round in 0..2 {
        let e = open(dir.path());
        for i in 0..12 {
            assert!(body_of(&e, &format!("o{i}")).is_some(), "{round} {i}");
        }
        e.abandon();
    }
}

#[test]
fn a_last_segment_that_only_a_delete_recorded_is_refused_when_lost() {
    let _serial = crate::serial();
    for case in ["no bytes", "header", "zeros", "removed", "whole"] {
        let dir = TempDir::new();
        let e = open(dir.path());
        put(&e, "a", "first");
        put(&e, "b", "first");
        flush(&e);
        e.abandon();
        let e = open(dir.path());
        remove(&e, "b");
        checkpoint(&e);
        e.abandon();
        assert_eq!(segments(dir.path()), [1, 2], "{case}");
        let first = read(&segment(dir.path(), 1));
        let before = batches(dir.path(), 1).last().map_or(0, |batch| batch.lsn);
        let mut m = manifest(dir.path());
        let recorded = m.lsn;
        assert!(recorded > before + LSN_JUMP, "{case}: {before} {recorded}");
        m.segment = 1;
        m.offset = first.len() as u32;
        m.lsn = before;
        rewrite_manifest(dir.path(), &m);
        let n = segment(dir.path(), 2);
        let data = read(&n);
        match case {
            "no bytes" => write(&n, &[]),
            "header" => write(&n, &data[..16]),
            "zeros" => write(&n, &vec![0; data.len()]),
            "removed" => std::fs::remove_file(&n).unwrap_or_else(|err| panic!("{err}")),
            _ => {}
        }

        if case == "whole" {
            let e = open(dir.path());
            all_there(&e, &["a"], case);
            assert!(body_of(&e, "b").is_none(), "{case}");
            e.abandon();
        } else {
            assert_incomplete(dir.path(), &unreached(before, recorded), case);
        }
    }
}

#[test]
fn a_damaged_copy_of_another_segment_is_refused() {
    let _serial = crate::serial();
    for after in [false, true] {
        let dir = TempDir::new();
        let hit = filled(dir.path(), true);
        let target = if after { hit + 1 } else { hit };
        let mut data = read(&segment(dir.path(), hit - 1));
        data[0] ^= 0xff;
        write(&segment(dir.path(), target), &data);

        assert_incomplete(
            dir.path(),
            &unrecognised(dir.path(), target),
            &format!("after the checkpoint segment {after}"),
        );
    }
}

fn all_there<S: AsRef<str>>(e: &ariane::Engine, ids: &[S], when: &str) {
    for id in ids {
        let id = id.as_ref();
        assert_eq!(body_of(e, id).as_deref(), Some("first"), "{when} {id}");
    }
}

#[test]
fn a_checkpoint_position_behind_an_intact_log_starts() {
    let _serial = crate::serial();
    for mode in MODES {
        let dir = TempDir::new();
        let logged = three_writes(dir.path(), false);
        checkpoint_taken_at(dir.path(), &logged[1]);

        for round in 0..3 {
            let e = ariane::open(ariane::Options {
                durability: mode,
                ..options(dir.path())
            })
            .unwrap_or_else(|err| panic!("{mode:?} {round}: {err}"));
            all_there(&e, &["a", "b", "c"], &format!("{mode:?} {round}"));
            e.abandon();
        }
    }
}

#[test]
fn a_write_skipped_by_a_repair_still_counts() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let logged = three_writes(dir.path(), false);
    checkpoint_taken_at(dir.path(), &logged[1]);
    let lsn = logged[2].lsn;

    let mut input = io::Cursor::new(format!("{lsn}-{lsn}\n").into_bytes());
    let sink: cmd::Sink = Arc::new(|_: &[u8]| {});
    let code = cmd::skip_batches(options(dir.path()), &[(lsn, lsn)], &mut input, sink);
    assert_eq!(code, cmd::EXIT_DONE);

    for round in 0..2 {
        let e = open(dir.path());
        all_there(&e, &["a", "b", "c"], &format!("start {round}"));
        e.abandon();
    }
}

fn settings() -> impl Iterator<Item = (journal::Mode, bool)> {
    MODES
        .into_iter()
        .flat_map(|mode| [(mode, true), (mode, false)])
}

fn started_in(dir: &Path, mem: &MemFs, setup: (journal::Mode, bool)) -> Arc<ariane::Engine> {
    let fs: Arc<dyn Fs> = Arc::new(mem.clone());
    let (mode, recovery) = setup;
    ariane::open(ariane::Options {
        fs: Some(fs),
        durability: mode,
        legacy_recovery: recovery,
        ..options(dir)
    })
    .unwrap_or_else(|err| panic!("{setup:?}: {err}"))
}

fn memory_folder(dir: &Path) -> MemFs {
    let mem = new_mem_fs();
    mem.mkdir_all(&dir.join(ariane::LOG_FOLDER), 0o700)
        .unwrap_or_else(|err| panic!("{err}"));
    mem
}

#[test]
fn a_healthy_folder_starts_after_repeated_stops() {
    let _serial = crate::serial();
    for setup in settings() {
        let (mode, _) = setup;
        for checkpointed in [false, true] {
            let dir = TempDir::new();
            let mut mem = memory_folder(dir.path());
            let mut sure: Vec<String> = Vec::new();
            for round in 0..6 {
                let when = format!("{setup:?} checkpointed {checkpointed} round {round}");
                let e = started_in(dir.path(), &mem, setup);
                all_there(&e, &sure, &when);
                let kept = format!("k{round}");
                put(&e, &kept, "first");
                let saved = checkpointed && round % 2 == 0;
                if saved {
                    checkpoint(&e);
                }
                if saved || mode == journal::Mode::Sync {
                    sure.push(kept);
                }
                put(&e, &format!("u{round}"), "first");
                e.abandon();
                mem = if round % 3 == 0 {
                    mem.after_process_crash()
                } else {
                    mem.after_power_loss()
                };
            }

            if checkpointed {
                mem.remove(&dir.path().join(ariane::MANIFEST_FILE))
                    .unwrap_or_else(|err| panic!("{err}"));
                mem.sync_dir(dir.path())
                    .unwrap_or_else(|err| panic!("{err}"));
                for round in 0..2 {
                    let when = format!("{setup:?} previous checkpoint {round}");
                    let e = started_in(dir.path(), &mem, setup);
                    all_there(&e, &sure, &when);
                    e.abandon();
                }
            }
        }
    }
}

#[test]
fn writes_during_checkpoints_do_not_stop_the_next_start() {
    let _serial = crate::serial();
    for setup in settings() {
        let dir = TempDir::new();
        let mem = memory_folder(dir.path());
        let e = started_in(dir.path(), &mem, setup);
        put(&e, "a", "first");
        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                for i in 0..2000 {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    put(&e, &id_of(i % 50), "first");
                }
            });
            for _ in 0..10 {
                if e.checkpoint().is_err() {
                    break;
                }
            }
            stop.store(true, Ordering::SeqCst);
        });
        e.abandon();

        let mem = mem.after_power_loss();
        for round in 0..2 {
            let e = started_in(dir.path(), &mem, setup);
            all_there(&e, &["a"], &format!("{setup:?} {round}"));
            e.abandon();
        }
    }
}

fn two_checkpoints(dir: &Path) -> (ariane::Manifest, ariane::Manifest) {
    let e = open(dir);
    put(&e, "a", "first");
    checkpoint(&e);
    put(&e, "b", "first");
    checkpoint(&e);
    e.abandon();
    let previous = ariane::parse_manifest(&read(&dir.join(PREVIOUS_MANIFEST)))
        .unwrap_or_else(|err| panic!("{err}"));
    let current = manifest(dir);
    assert!(previous.lsn < current.lsn);
    (previous, current)
}

fn named_checkpoint(dir: &Path, lsn: u64, suffix: &str) {
    write(&dir.join(format!("kv-{lsn:016}.{suffix}")), &[]);
}

#[test]
fn a_newer_checkpoint_name_is_refused_on_the_previous_checkpoint() {
    let _serial = crate::serial();
    for removed in [false, true] {
        let dir = TempDir::new();
        let (previous, current) = two_checkpoints(dir.path());
        let n = segment(dir.path(), 1);
        write(&n, &read(&n)[..previous.offset as usize]);
        let path = dir.path().join(ariane::MANIFEST_FILE);
        if removed {
            std::fs::remove_file(&path).unwrap_or_else(|err| panic!("{err}"));
        } else {
            write(&path, b"garbage");
        }

        assert_incomplete(
            dir.path(),
            &unreached(previous.lsn, current.lsn),
            &format!("removed {removed}"),
        );
    }

    let dir = TempDir::new();
    let (_, current) = two_checkpoints(dir.path());
    named_checkpoint(dir.path(), current.lsn + 5, "ckpt");
    write(&dir.path().join(ariane::MANIFEST_FILE), b"garbage");
    assert_incomplete(
        dir.path(),
        &unreached(current.lsn, current.lsn + 5),
        "a name past a whole log",
    );
}

#[test]
fn names_that_prove_nothing_do_not_stop_a_start() {
    let _serial = crate::serial();
    for case in ["previous", "jump", "unfinished", "other", "last checkpoint"] {
        let dir = TempDir::new();
        let (_, current) = two_checkpoints(dir.path());
        match case {
            "jump" => named_checkpoint(dir.path(), current.lsn + LSN_JUMP, "ckpt"),
            "unfinished" => named_checkpoint(dir.path(), current.lsn + 5, "ckpt.tmp"),
            "other" => write(&dir.path().join("kv-other.ckpt"), &[]),
            "last checkpoint" => named_checkpoint(dir.path(), current.lsn + 5, "ckpt"),
            _ => {}
        }
        if case != "last checkpoint" {
            write(&dir.path().join(ariane::MANIFEST_FILE), b"garbage");
        }

        for round in 0..2 {
            let e = open(dir.path());
            all_there(&e, &["a", "b"], &format!("{case} {round}"));
            e.abandon();
        }
    }
}

#[test]
fn a_name_within_the_numbers_read_does_not_stop_the_previous_checkpoint() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let e = open(dir.path());
    put(&e, "a", "first");
    checkpoint(&e);
    put(&e, "b", "first");
    checkpoint(&e);
    let mut written = 0;
    while segments(dir.path()).len() < 3 {
        put(&e, &id_of(written), &body("logged"));
        written += 1;
    }
    flush(&e);
    e.abandon();
    let all = segments(dir.path());
    let cut = all[all.len() - 2];
    let logged = batches(dir.path(), cut);
    let gone = &logged[logged.len() - 1];
    let n = segment(dir.path(), cut);
    write(&n, &read(&n)[..gone.offset]);
    assert!(manifest(dir.path()).lsn < gone.lsn);
    let after = batches(dir.path(), all[all.len() - 1]);
    assert!(after.iter().any(|batch| batch.lsn > gone.lsn));
    named_checkpoint(dir.path(), gone.lsn, "ckpt");
    write(&dir.path().join(ariane::MANIFEST_FILE), b"garbage");

    for round in 0..2 {
        let e = open(dir.path());
        all_there(&e, &["a", "b"], &format!("{round}"));
        e.abandon();
    }
}

#[test]
fn the_numbers_jump_past_a_known_number_beyond_the_last_read() {
    let _serial = crate::serial();
    for (ahead, jumps) in [
        (1, 1),
        (5, 1),
        (LSN_JUMP, 1),
        (LSN_JUMP + 1, 2),
        (3 * LSN_JUMP + 7, 4),
    ] {
        let dir = TempDir::new();
        let log = dir.path().join(ariane::LOG_FOLDER);
        written(&log, 2);
        let j = journal::open(&log, small()).unwrap_or_else(|err| panic!("{err}"));
        let from = Position {
            segment: 1,
            offset: 0,
        };
        let stats = j
            .replay(from, |_| Ok(()))
            .unwrap_or_else(|err| panic!("{ahead}: {err}"));
        let last = stats.last_lsn;
        assert_eq!(j.next_lsn(), last + 1, "{ahead}");

        j.jump_lsn(last + ahead);

        assert_eq!(j.next_lsn(), last + 1 + jumps * LSN_JUMP, "{ahead}");
        assert!(j.next_lsn() > last + ahead, "{ahead}");
        j.abandon();
    }
}

#[test]
fn the_previous_checkpoint_starts_after_a_jump_of_the_numbers() {
    let _serial = crate::serial();
    for torn in [false, true] {
        let dir = TempDir::new();
        two_checkpoints(dir.path());
        if torn {
            let e = open(dir.path());
            put(&e, "c", "logged");
            flush(&e);
            e.abandon();
            let last = *segments(dir.path()).last().unwrap_or(&0);
            let n = segment(dir.path(), last);
            let data = read(&n);
            write(&n, &data[..data.len() - 3]);
        }
        let before = manifest(dir.path()).lsn;
        let e = open(dir.path());
        checkpoint(&e);
        e.abandon();
        assert!(manifest(dir.path()).lsn >= before + LSN_JUMP, "torn {torn}");
        write(&dir.path().join(ariane::MANIFEST_FILE), b"garbage");

        for round in 0..2 {
            let e = open(dir.path());
            all_there(&e, &["a", "b"], &format!("torn {torn} {round}"));
            put(&e, &format!("later{round}"), "first");
            e.abandon();
        }
    }
}

#[test]
fn folders_of_the_earlier_release_start_with_their_documents() {
    let _serial = crate::serial();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/compat/testdata/v0.4.0");
    for (kind, books) in [("clean", 400), ("killed", 455)] {
        let tmp = TempDir::new();
        let dir = tmp.path().join("data");
        copy_tree(&fixtures.join(kind), &dir);

        for start in 0..2 {
            let e = open(&dir);
            assert_eq!(e.snapshot(b"books").len(), books, "{kind} {start}");
            assert_eq!(e.snapshot(b"notes").len(), 3, "{kind} {start}");
            e.abandon();
        }
    }
}

fn started_on(dir: &Path, mode: journal::Mode, fs: Arc<dyn Fs>) -> Arc<ariane::Engine> {
    ariane::open(ariane::Options {
        fs: Some(fs),
        durability: mode,
        ..options(dir)
    })
    .unwrap_or_else(|err| panic!("{mode:?}: {err}"))
}

fn without_manifest_writes() -> Arc<dyn Fs> {
    refusing(Arc::new(OsFs), ariane::MANIFEST_FILE, libc::ENOSPC)
}

fn repaired_once(dir: &Path) -> (u64, u64) {
    two_checkpoints(dir);
    let e = started_on(dir, journal::Mode::Sync, without_manifest_writes());
    for id in ["c", "d", "e"] {
        put(&e, id, "first");
    }
    assert!(e.checkpoint().is_err());
    e.abandon();
    let logged = batches(dir, 2);
    assert_eq!(logged.len(), 3);
    assert!(dir.join(format!("kv-{:016}.ckpt", logged[2].lsn)).exists());
    damage(&segment(dir, 2), logged[1].offset + BATCH_HEADER + 4);
    started_on(dir, journal::Mode::Sync, without_manifest_writes()).abandon();
    assert!(
        dir.join(ariane::LOG_FOLDER)
            .join("000002.seg.tail.damaged")
            .exists()
    );
    (logged[0].lsn, logged[2].lsn)
}

fn set_aside_earlier(n: u64) -> String {
    format!(
        "the previous checkpoint is used and the log ends before write {n}: recorded writes are missing, so documents, keys, accounts and access rights may be missing or back to an earlier state. A damaged part of the log was set aside by an earlier start. Check your recent data, or restore a backup"
    )
}

#[test]
fn a_log_cut_by_an_earlier_repair_starts_on_the_previous_checkpoint() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (_, recorded) = repaired_once(dir.path());
    write(&dir.path().join(ariane::MANIFEST_FILE), b"garbage");

    let text = logged_by(|| {
        let e = open(dir.path());
        all_there(&e, &["a", "b", "c"], "after the repair");
        assert!(body_of(&e, "d").is_none());
        assert!(body_of(&e, "e").is_none());
        e.abandon();
    });

    assert_eq!(
        text.matches(&set_aside_earlier(recorded)).count(),
        1,
        "{text}"
    );
}

#[test]
fn a_log_cut_without_a_trace_of_the_repair_is_refused() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (read_up_to, recorded) = repaired_once(dir.path());
    let kept = dir.path().join(ariane::LOG_FOLDER);
    std::fs::remove_file(kept.join("000002.seg.tail.damaged"))
        .unwrap_or_else(|err| panic!("{err}"));
    write(&dir.path().join(ariane::MANIFEST_FILE), b"garbage");

    assert_incomplete(
        dir.path(),
        &unreached(read_up_to, recorded),
        "no file was set aside",
    );
}

#[test]
fn writes_lost_after_a_repair_are_refused() {
    let _serial = crate::serial();
    for checkpoints in [1, 2] {
        let when = format!("{checkpoints} checkpoints after the repair");
        let dir = TempDir::new();
        let (read_up_to, _) = repaired_once(dir.path());
        let e = open(dir.path());
        for id in ["f", "g"].into_iter().take(checkpoints) {
            put(&e, id, "first");
            checkpoint(&e);
        }
        e.abandon();
        let written = batches(dir.path(), 3)[0].lsn;
        let n = segment(dir.path(), 3);
        write(&n, &read(&n)[..16]);
        write(&dir.path().join(ariane::MANIFEST_FILE), b"garbage");

        let message = if checkpoints == 1 {
            unreached(read_up_to, written)
        } else {
            shortened(3)
        };
        assert_incomplete(dir.path(), &message, &when);
    }
}

#[test]
fn numbers_after_the_previous_checkpoint_pass_the_recorded_ones() {
    let _serial = crate::serial();
    for mode in MODES {
        let dir = TempDir::new();
        two_checkpoints(dir.path());
        let e = started_on(dir.path(), mode, Arc::new(OsFs));
        checkpoint(&e);
        e.abandon();
        let e = started_on(dir.path(), mode, without_manifest_writes());
        assert!(e.checkpoint().is_err(), "{mode:?}");
        e.abandon();
        write(&dir.path().join(ariane::MANIFEST_FILE), b"garbage");

        let e = started_on(dir.path(), mode, Arc::new(OsFs));
        for id in ["c", "d", "e"] {
            put(&e, id, "first");
        }
        flush(&e);
        e.abandon();

        let e = started_on(dir.path(), mode, Arc::new(OsFs));
        all_there(&e, &["a", "b", "c", "d", "e"], &format!("{mode:?}"));
        e.abandon();
    }
}

#[test]
fn the_check_says_what_the_start_says_about_missing_writes() {
    let _serial = crate::serial();
    for repaired in [true, false] {
        let dir = TempDir::new();
        let recorded = if repaired {
            let (_, recorded) = repaired_once(dir.path());
            write(&dir.path().join(ariane::MANIFEST_FILE), b"garbage");
            recorded
        } else {
            two_checkpoints(dir.path()).1.lsn
        };
        let message = set_aside_earlier(recorded);
        let before = folder_state(dir.path());

        let (code, report) = check(dir.path());

        assert!(folder_state(dir.path()) == before, "{repaired}");
        let expected = if repaired {
            cmd::EXIT_ERROR
        } else {
            cmd::EXIT_DONE
        };
        assert_eq!(code, expected, "{report}");
        assert_eq!(report.contains(&message), repaired, "{report}");
        assert_eq!(
            report.contains("The log replays cleanly"),
            !repaired,
            "{report}"
        );
        let text = logged_by(|| open(dir.path()).abandon());
        assert_eq!(text.contains(&message), repaired, "{text}");
    }
}

#[test]
fn writes_lost_from_the_file_of_the_previous_checkpoint_are_refused() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    two_checkpoints(dir.path());
    let e = open(dir.path());
    for id in ["c", "d", "e"] {
        put(&e, id, "first");
    }
    e.abandon();
    let logged = batches(dir.path(), 2);
    assert_eq!(logged.len(), 3);
    damage(&segment(dir.path(), 2), logged[1].offset + BATCH_HEADER + 4);
    let e = open(dir.path());
    put(&e, "f", "first");
    checkpoint(&e);
    e.abandon();
    let previous = ariane::parse_manifest(&read(&dir.path().join(PREVIOUS_MANIFEST)))
        .unwrap_or_else(|err| panic!("{err}"));
    let current = manifest(dir.path());
    assert_eq!((previous.segment, previous.offset), (3, 16));
    assert!(current.lsn > previous.lsn && current.lsn - previous.lsn < LSN_JUMP);
    assert_eq!(segments(dir.path()), [1, 2, 3]);
    assert!(
        dir.path()
            .join(ariane::LOG_FOLDER)
            .join("000002.seg.tail.damaged")
            .exists()
    );
    let n = segment(dir.path(), 3);
    write(&n, &read(&n)[..16]);
    write(&dir.path().join(ariane::MANIFEST_FILE), b"garbage");

    assert_incomplete(
        dir.path(),
        &unreached(previous.lsn, current.lsn),
        "the file of the previous checkpoint holds its header alone",
    );
}

const KEEP_CHECKED: &str =
    "Keep the .damaged files until two checkpoints have succeeded after new writes.\n";
const KEEP_LOGGED: &str =
    "keep the .damaged files until two checkpoints have succeeded after new writes";

fn drop_file(path: &Path) {
    std::fs::remove_file(path).unwrap_or_else(|err| panic!("cannot remove {path:?}: {err}"));
}

fn last_of(dir: &Path) -> u32 {
    segments(dir).pop().unwrap_or_default()
}

fn starts(dir: &Path, when: &str) {
    match ariane::open(options(dir)) {
        Ok(e) => e.abandon(),
        Err(err) => panic!("{when}: {err}"),
    }
}

fn write_up_to(dir: &Path, last: u32, tag: &str) {
    let e = started_on(dir, journal::Mode::Sync, without_manifest_writes());
    let mut i = 0;
    while last_of(dir) < last {
        put(&e, &format!("{tag}{i}"), &body(tag));
        i += 1;
    }
    flush(&e);
    e.abandon();
}

fn damaged_before_others(dir: &Path) -> u32 {
    let hit = filled(dir, true);
    write_up_to(dir, hit + 4, "m");
    let at = batches(dir, hit + 1)[1].offset;
    damage(&segment(dir, hit + 1), at + BATCH_HEADER + 4);
    hit + 1
}

fn repaired_before_its_checkpoint(dir: &Path) -> (u32, usize) {
    let cut = damaged_before_others(dir);
    let e = started_on(dir, journal::Mode::Sync, without_manifest_writes());
    let count = docs(&e).len();
    e.abandon();
    (cut, count)
}

fn take_out(dir: &Path, suffix: &str) -> Vec<(PathBuf, Vec<u8>)> {
    let mut taken: Vec<(PathBuf, Vec<u8>)> = std::fs::read_dir(dir.join(ariane::LOG_FOLDER))
        .unwrap_or_else(|err| panic!("cannot list the log: {err}"))
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.to_string_lossy().ends_with(suffix))
        .map(|path| {
            let data = read(&path);
            (path, data)
        })
        .collect();
    taken.sort();
    for (path, _) in &taken {
        drop_file(path);
    }
    taken
}

fn put_back(files: &[(PathBuf, Vec<u8>)]) {
    for (path, data) in files {
        write(path, data);
    }
}

fn kept_name(dir: &Path, id: u32, suffix: &str) -> PathBuf {
    let name = format!("{}.{suffix}", journal::segment_name(id));
    dir.join(ariane::LOG_FOLDER).join(name)
}

fn lost_two() -> Loss {
    Loss::Missing {
        segment: 2,
        checkpoint: false,
    }
}

#[test]
fn a_missing_middle_segment_is_refused() {
    let _serial = crate::serial();
    for tail_copy in [false, true] {
        let dir = TempDir::new();
        let hit = filled(dir.path(), true);
        let n = segment(dir.path(), hit + 1);
        let data = read(&n);
        drop_file(&n);
        if tail_copy {
            write(&kept_name(dir.path(), hit + 1, "tail.damaged"), &data);
        }

        assert_incomplete(
            dir.path(),
            &lacking(hit + 1),
            &format!("tail copy {tail_copy}"),
        );
        write(&n, &data);
        starts(dir.path(), "the file is back");
    }
}

#[test]
fn a_missing_segment_before_an_empty_one_is_refused() {
    let _serial = crate::serial();
    for case in ["no bytes", "header", "zeros"] {
        let dir = TempDir::new();
        let hit = filled(dir.path(), true);
        let last = segment(dir.path(), hit + 2);
        let data = read(&last);
        match case {
            "no bytes" => write(&last, &[]),
            "header" => write(&last, &data[..16]),
            _ => write(&last, &vec![0; data.len()]),
        }
        drop_file(&segment(dir.path(), hit + 1));

        assert_incomplete(dir.path(), &lacking(hit + 1), case);
    }
}

#[test]
fn a_missing_cited_last_segment_is_refused() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let e = open(dir.path());
    let mut i = 0;
    while segments(dir.path()).len() < 3 {
        put(&e, &id_of(i), &body("logged"));
        i += 1;
    }
    checkpoint(&e);
    e.abandon();
    let last = last_of(dir.path());
    let first = batches(dir.path(), 1);
    let mut m = manifest(dir.path());
    m.segment = 1;
    m.offset = first
        .last()
        .map_or(0, |batch| (batch.offset + batch.size) as u32);
    m.lsn = first.last().map_or(0, |batch| batch.lsn);
    rewrite_manifest(dir.path(), &m);
    drop_file(&segment(dir.path(), last));

    assert_incomplete(dir.path(), &lacking(last), "cited after the place");
}

#[test]
fn a_hole_behind_a_damage_is_refused() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let cut = damaged_before_others(dir.path());
    drop_file(&segment(dir.path(), cut + 2));

    assert_incomplete(dir.path(), &lacking(cut + 2), "behind the damage");
}

#[test]
fn a_kept_copy_explains_a_missing_segment() {
    let _serial = crate::serial();
    for suffix in ["damaged", "damaged.2"] {
        let dir = TempDir::new();
        let hit = filled(dir.path(), true);
        let n = segment(dir.path(), hit + 1);
        let copy = kept_name(dir.path(), hit + 1, suffix);
        std::fs::rename(&n, &copy).unwrap_or_else(|err| panic!("{err}"));
        starts(dir.path(), suffix);
        starts(dir.path(), suffix);

        let data = read(&copy);
        drop_file(&copy);
        assert_incomplete(dir.path(), &lacking(hit + 1), suffix);
        write(&copy, &data);
        starts(dir.path(), "the copy is back");
    }
}

#[test]
fn the_copy_of_the_checkpoint_segment_stays_needed() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let hit = filled(dir.path(), true);
    assert!(manifest(dir.path()).offset > 16);
    let n = segment(dir.path(), hit);
    let data = read(&n);
    drop_file(&n);

    assert_incomplete(dir.path(), &missing(hit), "without the copy");
    write(&kept_name(dir.path(), hit, "damaged"), &data);
    starts(dir.path(), "with the copy");
}

#[test]
fn a_repaired_log_needs_its_copies_while_nothing_follows() {
    let _serial = crate::serial();
    for case in ["as repaired", "no bytes", "header"] {
        let dir = TempDir::new();
        let (cut, count) = repaired_before_its_checkpoint(dir.path());
        let fresh = segment(dir.path(), last_of(dir.path()));
        match case {
            "no bytes" => write(&fresh, &[]),
            "header" => write(&fresh, &read(&fresh)[..16]),
            _ => {}
        }
        let copies = take_out(dir.path(), ".damaged");

        assert_incomplete(dir.path(), &lacking(cut + 1), case);
        put_back(&copies);
        let e = started_on(dir.path(), journal::Mode::Sync, without_manifest_writes());
        assert_eq!(docs(&e).len(), count, "{case}");
        e.abandon();
    }
}

#[test]
fn checkpoints_without_a_write_after_a_restart_still_need_the_copies() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (cut, _) = repaired_before_its_checkpoint(dir.path());
    let e = open(dir.path());
    checkpoint(&e);
    checkpoint(&e);
    let wanted = docs(&e);
    e.abandon();
    let copies = take_out(dir.path(), ".damaged");

    assert_incomplete(dir.path(), &lacking(cut + 1), "copies removed");
    put_back(&copies);
    let e = open(dir.path());
    assert!(docs(&e) == wanted);
    e.abandon();
}

#[test]
fn every_copy_of_a_segment_set_aside_is_needed() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (cut, _) = repaired_before_its_checkpoint(dir.path());
    let copies = take_out(dir.path(), ".seg.damaged");
    assert!(copies.len() >= 2, "{}", copies.len());
    assert!(kept_name(dir.path(), cut, "tail.damaged").exists());

    assert_incomplete(dir.path(), &lacking(cut + 1), "the damaged end alone");
    put_back(&copies[..1]);
    assert_incomplete(dir.path(), &lacking(cut + 2), "one copy of several");
    put_back(&copies);
    starts(dir.path(), "every copy is back");
}

#[test]
fn writes_after_a_repair_explain_removed_copies_only_when_none_is_missing() {
    let _serial = crate::serial();
    for lost in [false, true] {
        let dir = TempDir::new();
        let (cut, _) = repaired_before_its_checkpoint(dir.path());
        let e = started_on(dir.path(), journal::Mode::Sync, without_manifest_writes());
        put(&e, "w", "first");
        flush(&e);
        let wanted = docs(&e);
        e.abandon();
        take_out(dir.path(), ".damaged");
        if lost {
            let logged = batches(dir.path(), cut);
            assert_eq!(logged.len(), 1);
            let n = segment(dir.path(), cut);
            write(&n, &read(&n)[..logged[0].offset]);
        }

        if !lost {
            let e = open(dir.path());
            assert!(docs(&e) == wanted);
            e.abandon();
        } else {
            assert_incomplete(dir.path(), &lacking(cut + 1), &format!("lost {lost}"));
        }
    }
}

#[test]
fn a_file_written_after_a_repair_and_removed_is_refused() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (cut, _) = repaired_before_its_checkpoint(dir.path());
    let fresh = last_of(dir.path());
    assert!(fresh > cut + 1, "{cut} {fresh}");
    write_up_to(dir.path(), fresh + 1, "w");
    drop_file(&segment(dir.path(), fresh));

    assert_incomplete(dir.path(), &lacking(fresh), "written after the repair");
}

#[test]
fn a_write_number_explains_a_missing_segment_only_after_a_jump() {
    let _serial = crate::serial();
    for (lsn, accepted) in [
        (1, false),
        (2, false),
        (3, false),
        (2 + LSN_JUMP, true),
        (3 + LSN_JUMP, false),
        (2 + 2 * LSN_JUMP, true),
    ] {
        let dir = TempDir::new();
        let log = dir.path().join(ariane::LOG_FOLDER);
        written(&log, 3);
        renumber(dir.path(), 3, lsn);
        drop_file(&segment(dir.path(), 2));

        let (result, _) = replayed(&log, Some(&BTreeSet::new()), false);
        if accepted {
            assert!(result.is_ok(), "{lsn}: {result:?}");
        } else {
            assert_eq!(losses(result), [lost_two()], "{lsn}");
        }
    }
}

#[test]
fn a_missing_segment_is_explained_only_by_the_number_of_a_later_start() {
    let _serial = crate::serial();
    for (ahead, accepted) in [(1, false), (1 + LSN_JUMP, true), (2 + LSN_JUMP, false)] {
        let dir = TempDir::new();
        let e = open(dir.path());
        put(&e, "a", "first");
        flush(&e);
        e.abandon();
        marked(dir.path(), 2);
        let e = open(dir.path());
        put(&e, "b", "first");
        flush(&e);
        e.abandon();
        assert_eq!(segments(dir.path()), [1, 3]);
        let after = batches(dir.path(), 3)[0].lsn;
        renumber(dir.path(), 3, after - LSN_JUMP - 1 + ahead);
        drop_file(&kept_name(dir.path(), 2, "damaged"));

        if accepted {
            starts(dir.path(), "the number of the later start");
        } else {
            assert_incomplete(dir.path(), &lacking(2), &format!("{ahead}"));
        }
    }
}

#[test]
fn numbers_that_go_back_are_not_a_hole() {
    let _serial = crate::serial();
    for lsns in [[1, 5, 3], [3, 2, 1]] {
        let dir = TempDir::new();
        let log = dir.path().join(ariane::LOG_FOLDER);
        written(&log, 3);
        for (id, &lsn) in (1..).zip(&lsns) {
            renumber(dir.path(), id, lsn);
        }

        let (result, _) = replayed(&log, Some(&BTreeSet::new()), false);
        assert!(result.is_ok(), "{lsns:?}: {result:?}");
    }
}

#[test]
fn a_large_gap_is_quick() {
    let _serial = crate::serial();
    for (far, accepted) in [(4_000_000_000, true), (1_000_001, true), (1_000_000, false)] {
        let dir = TempDir::new();
        let log = dir.path().join(ariane::LOG_FOLDER);
        written(&log, 1);
        write(&segment(dir.path(), far), &[]);
        let began = Instant::now();

        let (result, _) = replayed(&log, Some(&BTreeSet::new()), false);
        assert!(began.elapsed() < Duration::from_secs(10), "{far}");
        if accepted {
            assert!(result.is_ok(), "{far}: {result:?}");
        } else {
            assert_eq!(losses(result), [lost_two()], "{far}");
        }
    }
}

#[test]
fn a_cited_segment_is_never_explained_by_a_large_gap() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let log = dir.path().join(ariane::LOG_FOLDER);
    written(&log, 1);
    write(&segment(dir.path(), 1_000_001), &[]);

    let (result, _) = replayed(&log, Some(&BTreeSet::from([500])), false);
    let missing = Loss::Missing {
        segment: 500,
        checkpoint: false,
    };
    assert_eq!(losses(result), [missing]);
}

#[test]
fn a_gap_made_by_a_repair_does_not_stop_the_next_start() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let e = open(dir.path());
    put(&e, "a", "first");
    flush(&e);
    e.abandon();
    marked(dir.path(), 2_000_000);
    let kept = kept_name(dir.path(), 1, "damaged");
    std::fs::rename(segment(dir.path(), 1), &kept).unwrap_or_else(|err| panic!("{err}"));

    started_on(dir.path(), journal::Mode::Sync, without_manifest_writes()).abandon();
    assert_eq!(listed(dir.path()), [2_000_001]);
    let e = started_on(dir.path(), journal::Mode::Sync, without_manifest_writes());
    put(&e, "b", "first");
    flush(&e);
    e.abandon();
    starts(dir.path(), "a write after the repair");
}

#[test]
fn the_first_batch_after_a_large_gap_decides() {
    let _serial = crate::serial();
    for removed in [false, true] {
        let dir = TempDir::new();
        let e = open(dir.path());
        let mut i = 0;
        while segments(dir.path()).len() < 2 {
            put(&e, &id_of(i), &body("logged"));
            i += 1;
        }
        flush(&e);
        e.abandon();
        let before = last_of(dir.path());
        marked(dir.path(), 2_000_000);
        let e = open(dir.path());
        put(&e, "after", "first");
        flush(&e);
        e.abandon();
        assert_eq!(listed(dir.path()).pop(), Some(2_000_001));

        if removed {
            drop_file(&segment(dir.path(), before));
            assert_incomplete(dir.path(), &lacking(before), "removed before the gap");
        } else {
            starts(dir.path(), "a large gap");
        }
    }
}

#[test]
fn a_checkpoint_place_in_an_absent_segment_with_nothing_after_is_refused() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let e = open(dir.path());
    put(&e, "a", "first");
    checkpoint(&e);
    e.abandon();
    point_at(dir.path(), 2, 16);

    assert_incomplete(dir.path(), &lacking(2), "nothing after the place");
    marked(dir.path(), 2);
    starts(dir.path(), "with a copy");
}

#[test]
fn a_hole_between_new_and_old_segments_is_refused() {
    let _serial = crate::serial();
    for case in ["the first place", "inside the first segment"] {
        let dir = TempDir::new();
        let e = open(dir.path());
        checkpoint(&e);
        let mut i = 0;
        while segments(dir.path()).len() < 3 {
            put(&e, "a", &body(&format!("v{i}")));
            i += 1;
        }
        flush(&e);
        e.abandon();
        let first = batches(dir.path(), 1);
        let last = batches(dir.path(), last_of(dir.path()));
        let mut m = manifest(dir.path());
        m.segment = 1;
        let gone = if case == "the first place" {
            m.offset = 16;
            m.lsn = last.last().map_or(0, |batch| batch.lsn);
            1
        } else {
            m.offset = first
                .last()
                .map_or(0, |batch| (batch.offset + batch.size) as u32);
            m.lsn = first.last().map_or(0, |batch| batch.lsn);
            2
        };
        rewrite_manifest(dir.path(), &m);
        drop_file(&segment(dir.path(), gone));

        assert_incomplete(dir.path(), &lacking(gone), case);
    }
}

#[test]
fn a_listed_out_segment_is_not_called_missing() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let hit = filled(dir.path(), true);

    match ariane::open(faulty(dir.path(), hit + 1, Fault::Omitted)) {
        Ok(e) => {
            e.abandon();
            panic!("the folder opened");
        }
        Err(err) => {
            let text = err.to_string();
            assert!(text.contains("does not list it"), "{text}");
        }
    }
}

#[test]
fn the_advice_on_copies_is_given_only_when_copies_are_made() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    filled(dir.path(), true);
    let (code, text) = check(dir.path());
    assert_eq!(code, cmd::EXIT_DONE, "{text}");
    assert!(!text.contains(KEEP_CHECKED), "{text}");
    let text = logged_by_a_start(dir.path());
    assert!(!text.contains(KEEP_LOGGED), "{text}");

    let dir = TempDir::new();
    damaged_before_others(dir.path());
    let (code, text) = check(dir.path());
    assert_eq!(code, cmd::EXIT_ERROR, "{text}");
    assert_eq!(text.matches(KEEP_CHECKED).count(), 1, "{text}");
    let text = logged_by_a_start(dir.path());
    assert!(text.contains(KEEP_LOGGED), "{text}");
}

fn ranged(log: &Path, cited: &[u32]) -> (Vec<Loss>, Vec<(u32, u32)>) {
    let cited = BTreeSet::from_iter(cited.iter().copied());
    let (result, _) = replayed(log, Some(&cited), false);
    let err = match result {
        Ok(stats) => panic!("the log was accepted: {stats:?}"),
        Err(err) => err,
    };
    match err.downcast_ref::<journal::LogIncomplete>() {
        Some(found) => (found.losses.clone(), found.missing.clone()),
        None => panic!("another error: {err}"),
    }
}

fn logged_without(count: usize, dropped: &[u32]) -> (TempDir, PathBuf) {
    let dir = TempDir::new();
    let log = dir.path().join(ariane::LOG_FOLDER);
    written(&log, count);
    for &id in dropped {
        drop_file(&segment(dir.path(), id));
    }
    (dir, log)
}

fn absent(segment: u32) -> Loss {
    Loss::Missing {
        segment,
        checkpoint: false,
    }
}

#[test]
fn a_whole_hole_is_one_range_and_the_text_names_its_first_number() {
    let _serial = crate::serial();
    let dropped: Vec<u32> = (2..=21).collect();
    let (_dir, log) = logged_without(22, &dropped);

    assert_eq!(ranged(&log, &[]), (vec![absent(2)], vec![(2, 21)]));
    let (result, _) = replayed(&log, Some(&BTreeSet::new()), false);
    let text = result.err().map(|err| err.to_string()).unwrap_or_default();
    assert_eq!(
        text,
        "the log is incomplete: log segment 2 is missing (log/000002.seg). Recorded writes are missing, and documents or keys may come back with older content. Nothing was changed. If log files were moved, put the originals back. Otherwise restore a backup into an empty folder, or run `elysiandb repair-log --accept-loss` to start without the missing writes"
    );
}

#[test]
fn the_ranges_leave_out_the_numbers_that_have_a_copy() {
    let _serial = crate::serial();
    let (dir, log) = logged_without(8, &[2, 3, 4, 5, 6]);
    write(&kept_name(dir.path(), 4, "damaged"), b"kept");
    write(&kept_name(dir.path(), 6, "tail.damaged"), b"kept");

    assert_eq!(ranged(&log, &[]), (vec![absent(2)], vec![(2, 3), (5, 6)]));
}

#[test]
fn a_second_hole_before_the_next_batch_is_in_the_ranges() {
    let _serial = crate::serial();
    let (dir, log) = logged_without(5, &[2, 4]);
    let third = segment(dir.path(), 3);
    write(&third, &read(&third)[..16]);

    assert_eq!(ranged(&log, &[]), (vec![absent(2)], vec![(2, 2), (4, 4)]));
}

#[test]
fn holes_explained_by_the_numbers_stay_out_of_the_ranges() {
    let _serial = crate::serial();
    let (dir, log) = logged_without(5, &[2, 4]);
    let third = segment(dir.path(), 3);
    write(&third, &read(&third)[..16]);
    renumber(dir.path(), 5, LSN_JUMP + 2);

    assert_eq!(ranged(&log, &[7]), (vec![absent(7)], vec![(6, 7)]));
}

#[test]
fn the_numbers_up_to_the_last_cited_segment_are_in_the_ranges() {
    let _serial = crate::serial();
    let (dir, log) = logged_without(3, &[]);
    assert_eq!(ranged(&log, &[9]), (vec![absent(9)], vec![(4, 9)]));
    assert_eq!(
        ranged(&log, &[5, 9]),
        (vec![absent(5), absent(9)], vec![(4, 9)])
    );
    assert_eq!(
        ranged(&log, &[2_000_000]),
        (vec![absent(2_000_000)], vec![(4, 2_000_000)])
    );

    write(&kept_name(dir.path(), 6, "damaged"), b"kept");
    assert_eq!(ranged(&log, &[9]), (vec![absent(9)], vec![(4, 5), (7, 9)]));
}

#[test]
fn a_cited_number_inside_a_large_gap_is_the_only_one_named() {
    let _serial = crate::serial();
    let (dir, log) = logged_without(1, &[]);
    write(&segment(dir.path(), 1_000_001), &[]);

    assert_eq!(ranged(&log, &[500]), (vec![absent(500)], vec![(500, 500)]));
}

#[test]
fn the_first_segment_is_named_once_when_it_is_missing() {
    let _serial = crate::serial();
    let (_dir, log) = logged_without(3, &[1]);

    assert_eq!(ranged(&log, &[]), (vec![absent(1)], vec![(1, 1)]));
}

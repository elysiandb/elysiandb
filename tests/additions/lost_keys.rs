use std::path::Path;

use elysiandb::ariane::{Engine, KvFault, KvUnreadable, KvValue, MANIFEST_FILE};
use elysiandb::cmd;

use crate::fresh_segment::{logged_by_a_start, manifest, point_at, rewrite_manifest};
use crate::page_sync::copy_tree;
use crate::tempdir::TempDir;
use crate::unknown_records::{
    BATCH_HEADER, assert_incomplete, batches, check, checkpoint, flush, folder_state, id_of,
    missing, open, put, read, segment, segments, shortened, unreached, write,
};

const SECRET: &str = "very-secret-key-name";
const LOST: &str = "keys stored in it cannot be read";
const KIND_KV_MOVE: u8 = 10;
const FAR: i64 = 4_102_444_800;

fn put_key(e: &Engine, key: &str, value: &[u8], expires_at: i64) {
    e.kv_put(key.as_bytes(), value, expires_at)
        .unwrap_or_else(|err| panic!("the write of {key} failed: {err}"));
}

fn value_of(e: &Engine, key: &str) -> Option<KvValue> {
    e.kv_get(key.as_bytes()).map(|(value, _)| value)
}

fn held(value: &str) -> Option<KvValue> {
    Some(Ok(Some(value.as_bytes().to_vec())))
}

fn keyed(dir: &Path) {
    let e = open(dir);
    put_key(&e, "other", b"kept", 0);
    put_key(&e, SECRET, b"value", 0);
    put_key(&e, "empty", b"", 0);
    for i in 0..200 {
        put(&e, &id_of(i), "logged");
    }
    checkpoint(&e);
    e.abandon();
    assert!(segments(dir).len() >= 3, "{:?}", segments(dir));
}

#[test]
fn the_keys_of_earlier_folders_stay_readable() {
    let _serial = crate::serial();
    let testdata = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/compat/testdata");
    for folder in [
        "pr-format1/format1",
        "pr-format1/format1-crash",
        "pr-format2/format2",
        "pr-format2/format2-crash",
        "pr-format2/c104f4a",
        "pr-format2/c104f4a-crash",
        "pr-format2/deb5d46",
        "pr-format2/deb5d46-crash",
        "pr-format2/e68e64f",
        "pr-format2/e68e64f-crash",
    ] {
        let tmp = TempDir::new();
        let dir = tmp.path().join("data");
        copy_tree(&testdata.join(folder), &dir);
        let mut expected = vec![
            ("derived:total", "42"),
            ("long", "kept for years"),
            ("session:1", "alpha"),
        ];
        if folder.ends_with("-crash") {
            expected.push(("extra:key", "after the checkpoint"));
        }

        for round in 0..2 {
            let e = open(&dir);
            assert_eq!(e.kv_keys().len(), expected.len(), "{folder} {round}");
            for (key, value) in &expected {
                assert_eq!(value_of(&e, key), held(value), "{folder} {round} {key}");
            }
            checkpoint(&e);
            e.abandon();
        }
    }
}

#[test]
fn a_moved_key_and_a_key_with_a_new_expiry_stay_readable() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let e = open(dir.path());
    put_key(&e, "plain", b"value", 0);
    put_key(&e, "dated", b"first", FAR);
    put_key(&e, "dated", b"second", FAR + 1);
    for body in ["first", "second"] {
        for i in 0..200 {
            put(&e, &id_of(i), body);
        }
    }
    checkpoint(&e);
    e.compact(1000).unwrap_or_else(|err| panic!("{err}"));
    flush(&e);
    let moved = segments(dir.path())
        .into_iter()
        .flat_map(|id| batches(dir.path(), id))
        .filter(|b| read(&b.path)[b.offset + BATCH_HEADER] == KIND_KV_MOVE)
        .count();
    assert!(moved >= 2, "{moved} keys moved");
    checkpoint(&e);
    e.abandon();

    let e = open(dir.path());
    assert_eq!(value_of(&e, "plain"), held("value"));
    assert_eq!(
        e.kv_get(b"dated"),
        Some((Ok(Some(b"second".to_vec())), FAR + 1))
    );
    e.abandon();
}

#[test]
fn keys_of_a_lost_old_segment_are_marked_and_reported_once() {
    let _serial = crate::serial();
    for (fault, what, count) in [
        (KvFault::Missing, "is missing", 2),
        (KvFault::TooShort, "is too short", 2),
        (KvFault::Differs, "does not hold this value", 1),
    ] {
        let dir = TempDir::new();
        keyed(dir.path());
        let first = segment(dir.path(), 1);
        let healthy = read(&first);
        match fault {
            KvFault::Missing => {
                std::fs::remove_file(&first).unwrap_or_else(|err| panic!("{err}"));
            }
            KvFault::TooShort => write(&first, &healthy[..16]),
            KvFault::Differs => {
                let at = healthy
                    .windows(SECRET.len())
                    .position(|w| w == SECRET.as_bytes())
                    .unwrap_or_else(|| panic!("the key is not in the segment"));
                let mut data = healthy.clone();
                data[at] ^= 0x01;
                write(&first, &data);
            }
        }
        let lost = Some(Err(KvUnreadable { segment: 1, fault }));

        let before = folder_state(dir.path());
        let (code, text) = check(dir.path());
        assert_eq!(code, cmd::EXIT_ERROR, "{what}: {text}");
        assert!(
            text.contains(&format!(
                "KV keys that cannot be read: {count}. First cause: log segment 1 {what} (log/000001.seg).\nTo print their names, stop ElysianDB, then run `elysiandb backup --show-keys` with the same configuration."
            )),
            "{what}: {text}"
        );
        assert!(!text.contains("replays cleanly"), "{what}: {text}");
        assert!(!text.contains(SECRET), "{what}: {text}");
        assert!(folder_state(dir.path()) == before, "{what}");

        let text = logged_by_a_start(dir.path());
        assert_eq!(text.matches(LOST).count(), 1, "{what}: {text}");
        assert!(!text.contains(SECRET), "{what}: {text}");

        for round in 0..2 {
            let e = open(dir.path());
            assert_eq!(value_of(&e, SECRET), lost, "{what} {round}");
            assert!(matches!(value_of(&e, "empty"), Some(Ok(_))), "{what}");
            checkpoint(&e);
            e.abandon();
        }

        write(&first, &healthy);
        let e = open(dir.path());
        assert_eq!(value_of(&e, SECRET), held("value"), "{what}");
        assert_eq!(value_of(&e, "other"), held("kept"), "{what}");
        e.abandon();
    }
}

#[test]
fn a_damaged_batch_of_a_key_is_refused_after_the_position_and_reported_before_it() {
    let _serial = crate::serial();
    for followed in [false, true] {
        let dir = TempDir::new();
        let e = open(dir.path());
        put_key(&e, "other", b"kept", 0);
        flush(&e);
        put_key(&e, SECRET, b"value", 0);
        flush(&e);
        let lsn = e
            .kv_lsn(SECRET.as_bytes())
            .unwrap_or_else(|| panic!("the key has no number"));
        if followed {
            put_key(&e, "later", b"after", 0);
            flush(&e);
        }
        checkpoint(&e);
        e.abandon();

        let first = segment(dir.path(), 1);
        let batch = batches(dir.path(), 1)
            .into_iter()
            .find(|b| b.lsn == lsn)
            .unwrap_or_else(|| panic!("the batch of the key is not in the first segment"));
        let named = dir.path().join(MANIFEST_FILE);
        let taken = read(&named);
        let mut behind = manifest(dir.path());
        assert_eq!(behind.segment, 1, "{followed}");
        assert!(
            behind.offset as usize >= batch.offset + batch.size,
            "{followed}"
        );
        let recorded = behind.lsn;
        behind.offset = batch.offset as u32;
        behind.lsn = lsn - 1;
        rewrite_manifest(dir.path(), &behind);
        let (code, text) = check(dir.path());
        assert_eq!(code, cmd::EXIT_DONE, "{followed}: {text}");

        let mut data = read(&first);
        let at = data[batch.offset..batch.offset + batch.size]
            .windows(SECRET.len())
            .position(|w| w == SECRET.as_bytes())
            .unwrap_or_else(|| panic!("the key is not in its batch"));
        data[batch.offset + at] ^= 0x01;
        write(&first, &data);
        assert_incomplete(
            dir.path(),
            &unreached(lsn - 1, recorded),
            &format!("after the position, followed {followed}"),
        );

        write(&named, &taken);
        let before = folder_state(dir.path());
        let (code, text) = check(dir.path());
        assert_eq!(code, cmd::EXIT_ERROR, "{followed}: {text}");
        assert!(
            text.contains(
                "KV keys that cannot be read: 1. First cause: log segment 1 does not hold this value"
            ),
            "{followed}: {text}"
        );
        assert!(folder_state(dir.path()) == before, "{followed}");

        let text = logged_by_a_start(dir.path());
        assert_eq!(text.matches(LOST).count(), 1, "{followed}: {text}");

        let e = open(dir.path());
        assert_eq!(
            value_of(&e, SECRET),
            Some(Err(KvUnreadable {
                segment: 1,
                fault: KvFault::Differs
            })),
            "{followed}"
        );
        assert_eq!(value_of(&e, "other"), held("kept"), "{followed}");
        e.abandon();
    }
}

#[test]
fn a_log_file_a_key_needs_is_refused_with_the_usual_message() {
    let _serial = crate::serial();
    for short in [false, true] {
        let dir = TempDir::new();
        let e = open(dir.path());
        put_key(&e, "other", b"kept", 0);
        flush(&e);
        put_key(&e, SECRET, b"value", 0);
        flush(&e);
        let lsn = e
            .kv_lsn(SECRET.as_bytes())
            .unwrap_or_else(|| panic!("the key has no number"));
        checkpoint(&e);
        e.abandon();

        let first = segment(dir.path(), 1);
        let data = read(&first);
        let copy = first.with_extension("seg.damaged");
        let wanted = if short {
            let batch = batches(dir.path(), 1)
                .into_iter()
                .find(|b| b.lsn == lsn)
                .unwrap_or_else(|| panic!("the batch of the key is not in the first segment"));
            point_at(dir.path(), 1, batch.offset);
            write(&first, &data[..batch.offset + BATCH_HEADER]);
            shortened(1)
        } else {
            std::fs::rename(&first, &copy).unwrap_or_else(|err| panic!("{err}"));
            missing(1)
        };
        assert_incomplete(dir.path(), &wanted, &format!("short {short}"));

        if !short {
            std::fs::remove_file(&copy).unwrap_or_else(|err| panic!("{err}"));
        }
        write(&first, &data);
        let e = open(dir.path());
        assert_eq!(value_of(&e, SECRET), held("value"), "short {short}");
        e.abandon();
    }
}

#[test]
fn a_key_written_again_after_the_checkpoint_is_not_reported() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    keyed(dir.path());
    let e = open(dir.path());
    put_key(&e, "other", b"newer", 0);
    put_key(&e, SECRET, b"newer", 0);
    flush(&e);
    e.abandon();
    std::fs::remove_file(segment(dir.path(), 1)).unwrap_or_else(|err| panic!("{err}"));

    let (_, text) = check(dir.path());
    assert!(text.contains("replays cleanly"), "{text}");
    assert!(!text.contains("KV keys that cannot be read"), "{text}");

    let text = logged_by_a_start(dir.path());
    assert!(!text.contains(LOST), "{text}");

    let e = open(dir.path());
    assert_eq!(value_of(&e, "other"), held("newer"));
    assert_eq!(value_of(&e, SECRET), held("newer"));
    e.abandon();
}

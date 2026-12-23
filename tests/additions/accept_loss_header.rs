use std::io;
use std::path::Path;

use elysiandb::ariane::LOG_FOLDER;
use elysiandb::cmd;

use crate::fresh_segment::{logged_by, point_at};
use crate::tempdir::TempDir;
use crate::unknown_records::{
    Captured, SEGMENT_HEADER, checkpoint, flush, folder_state, open, options, put, read, refusal,
    segment, segments, write,
};

const ACCOUNTS: &str =
    "Accounts, passwords, roles and access rights may be missing or back to an earlier state.";
const DEFAULT_ADMIN: &str = "If no account is left, the next start creates `admin`.";
const NOTHING: &str = "Nothing to accept: no loss in the log stops the start.";

fn run(dir: &Path, answer: &str) -> (i32, String) {
    let captured = Captured::default();
    let mut input = io::Cursor::new(answer.as_bytes().to_vec());
    let code = cmd::accept_loss(options(dir), &mut input, captured.sink());
    (code, captured.text())
}

fn grown(dir: &Path, top: u32) {
    let e = open(dir);
    let mut i = 0;
    while segments(dir).last().copied().unwrap_or(0) < top {
        put(&e, &format!("g{i}"), &format!("grown-{}", "x".repeat(900)));
        i += 1;
    }
    flush(&e);
    e.abandon();
}

fn stamped_with_the_first_number(dir: &Path, id: u32) {
    let header = read(&segment(dir, 1))[..SEGMENT_HEADER].to_vec();
    let n = segment(dir, id);
    let mut data = read(&n);
    data[..SEGMENT_HEADER].copy_from_slice(&header);
    write(&n, &data);
}

fn accept_what_remains(dir: &Path) {
    let (code, text) = run(dir, "");
    if code != cmd::EXIT_DONE {
        let numbers = text
            .lines()
            .find_map(|line| {
                line.strip_prefix("Type ")?
                    .strip_suffix(" to accept this loss:")
            })
            .unwrap_or_else(|| panic!("nothing asked: {text}"));
        let (code, text) = run(dir, &format!("{numbers}\n"));
        assert_eq!(code, cmd::EXIT_DONE, "{text}");
    }
    open(dir).abandon();
    let (code, text) = run(dir, "");
    assert_eq!(code, cmd::EXIT_DONE, "{text}");
    assert!(text.contains(NOTHING), "{text}");
}

#[test]
fn every_unrecognised_file_and_old_copy_is_named_at_once() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    grown(dir.path(), 5);
    stamped_with_the_first_number(dir.path(), 2);
    stamped_with_the_first_number(dir.path(), 4);
    let log = dir.path().join(LOG_FOLDER);
    for name in [
        "000002.seg.damaged",
        "000002.seg.damaged.2",
        "000002.seg.tail.damaged",
    ] {
        write(&log.join(name), b"old");
    }
    let refused = refusal(dir.path());
    assert!(refused.contains("--accept-loss"), "{refused}");
    let before = folder_state(dir.path());

    let (code, text) = run(dir.path(), "");
    assert_eq!(code, cmd::EXIT_REFUSED, "{text}");
    assert!(folder_state(dir.path()) == before, "{text}");
    for wanted in [
        "  log/000002.seg, its header carries segment number 1",
        "  log/000004.seg, its header carries segment number 1",
        "keep them: 000002.seg, 000002.seg.damaged, 000002.seg.damaged.2, 000004.seg. Then run",
    ] {
        assert!(text.contains(wanted), "{wanted}: {text}");
    }

    for name in [
        "000002.seg",
        "000002.seg.damaged",
        "000002.seg.damaged.2",
        "000004.seg",
    ] {
        std::fs::remove_file(log.join(name)).unwrap_or_else(|err| panic!("{err}"));
    }
    accept_what_remains(dir.path());
}

#[test]
fn an_unrecognised_last_file_warns_on_the_screen_and_in_the_log() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    grown(dir.path(), 3);
    let last = segments(dir.path()).last().copied().unwrap_or(0);
    stamped_with_the_first_number(dir.path(), last);

    let mut found = (0, String::new());
    let logged = logged_by(|| found = run(dir.path(), ""));
    let (code, text) = found;
    assert_eq!(code, cmd::EXIT_REFUSED, "{text}");
    for wanted in [ACCOUNTS, DEFAULT_ADMIN] {
        assert!(text.contains(wanted), "{text}");
        assert!(logged.contains("Accounts, passwords, roles"), "{logged}");
        assert!(logged.contains("If no account is left"), "{logged}");
    }

    std::fs::remove_file(segment(dir.path(), last)).unwrap_or_else(|err| panic!("{err}"));
    accept_what_remains(dir.path());
}

#[test]
fn an_emptied_file_that_is_cited_is_left_as_it_is() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let e = open(dir.path());
    put(&e, "a", "first");
    checkpoint(&e);
    e.abandon();
    point_at(dir.path(), 1, 16);
    write(&segment(dir.path(), 1), &[]);
    let before = folder_state(dir.path());

    let (code, text) = run(dir.path(), "1\n");
    assert_eq!(code, cmd::EXIT_REFUSED, "{text}");
    assert!(
        text.contains("  log/000001.seg, its header is damaged"),
        "{text}"
    );
    assert!(folder_state(dir.path()) == before, "{text}");
}

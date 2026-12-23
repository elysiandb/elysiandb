use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use elysiandb::backup;
use elysiandb::configuration::Config;
use elysiandb::globals;
use elysiandb::gocompat::time::{Duration as GoDuration, Time};
use elysiandb::log;
use elysiandb::security;
use elysiandb::storage;

use crate::missing_admin::Captured;
use crate::tempdir::TempDir;

const FUTURE: [&str; 3] = [
    "elysiandb-backup-20990101T000000Z.tar.gz",
    "elysiandb-backup-20990102T000000Z.tar.gz",
    "elysiandb-backup-20990103T000000Z.tar.gz",
];
const PAST: [&str; 2] = [
    "elysiandb-backup-20000101T000000Z.tar.gz",
    "elysiandb-backup-20000102T000000Z.tar.gz",
];
const INCOMPLETE: &str = "elysiandb-backup-20000103T000000Z-incomplete.tar.gz";
const WARNING: &str = "backups dated in the future are kept";

fn start(folder: &Path) {
    let _ = storage::close();
    let mut cfg = Config::default();
    cfg.store.folder = folder.to_string_lossy().into_owned();
    cfg.store.shards = 4;
    cfg.store.durability = "write".to_string();
    globals::set_config(Some(Arc::new(cfg)));
    storage::load_db();
    storage::load_json_db();
    security::init_admin_user_if_not_exists()
        .unwrap_or_else(|err| panic!("cannot create the default admin: {err}"));
}

fn seed(dir: &Path, names: &[&str]) -> PathBuf {
    let out = dir.join("out");
    std::fs::create_dir_all(&out).unwrap_or_else(|err| panic!("cannot create a folder: {err}"));
    for name in names.iter().chain(&[INCOMPLETE]) {
        std::fs::write(out.join(name), b"kept").unwrap_or_else(|err| panic!("cannot write: {err}"));
    }
    out
}

fn files(folder: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(folder)
        .unwrap_or_else(|err| panic!("cannot read the folder: {err}"))
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn run(out: &Path, keep: i64) -> String {
    let before = files(out);
    backup::run_periodic(&out.to_string_lossy(), keep);
    let mut written: Vec<String> = files(out)
        .into_iter()
        .filter(|name| !before.contains(name))
        .collect();
    assert_eq!(written.len(), 1, "{:?}", files(out));
    written.remove(0)
}

#[test]
fn test_the_archives_dated_in_the_future_are_neither_counted_nor_removed() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    let future: Vec<String> = (1..=7)
        .map(|day| format!("elysiandb-backup-2099010{day}T000000Z.tar.gz"))
        .collect();
    let out = seed(
        dir.path(),
        &future.iter().map(String::as_str).collect::<Vec<_>>(),
    );

    let mut written = Vec::new();
    for _ in 0..3 {
        written.push(run(&out, 7));
        std::thread::sleep(Duration::from_millis(1100));
    }

    let mut expected = vec![INCOMPLETE.to_string()];
    expected.extend(written);
    expected.extend(future);
    assert_eq!(files(&out), expected);
    let _ = storage::close();
}

#[test]
fn test_one_archive_to_keep_is_the_one_just_written() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    let out = seed(dir.path(), &FUTURE);

    run(&out, 1);
    std::thread::sleep(Duration::from_millis(1100));
    let captured = Captured::default();
    log::set_output(Some(Box::new(captured.clone())), false);
    let written = run(&out, 1);
    log::set_output(None, false);

    let [first, second, third] = FUTURE;
    assert_eq!(files(&out), [INCOMPLETE, &written, first, second, third]);
    let text = captured.text();
    assert_eq!(text.matches(WARNING).count(), 1, "{text}");
    assert!(text.contains("count=3") && text.contains(third), "{text}");
    let _ = storage::close();
}

#[test]
fn test_the_archives_are_counted_again_once_the_clock_has_passed_their_date() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    let soon: Vec<String> = (3..=5)
        .map(|seconds| backup::file_name(&Time::now().add(GoDuration::SECOND * seconds)))
        .collect();
    let out = seed(
        dir.path(),
        &soon.iter().map(String::as_str).collect::<Vec<_>>(),
    );

    let first = run(&out, 2);
    let mut expected = vec![INCOMPLETE.to_string(), first];
    expected.extend(soon.clone());
    assert_eq!(files(&out), expected);
    std::thread::sleep(Duration::from_secs(6));
    let second = run(&out, 2);

    assert_eq!(files(&out), [INCOMPLETE, &soon[2], &second]);
    let _ = storage::close();
}

#[test]
fn test_the_oldest_archives_are_still_the_ones_removed() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    let out = seed(dir.path(), &PAST);

    let written = run(&out, 2);

    assert_eq!(files(&out), [PAST[1], INCOMPLETE, &written]);
    let _ = storage::close();
}

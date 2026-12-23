use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use elysiandb::ariane::{
    self, Engine, LEGACY_FOLDER, LOCK_FILE, LOG_FOLDER, MANIFEST_FILE, Options,
};
use elysiandb::durable::{PAGES_FOLDER, PREVIOUS_MANIFEST};
use elysiandb::legacy;

use crate::tempdir::TempDir;
use crate::unknown_records::{body_of, checkpoint, close, open, options, put, refusal};

type Files = BTreeMap<PathBuf, Vec<u8>>;

fn files(dir: &Path) -> Files {
    let mut out = Files::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(folder) = todo.pop() {
        for entry in fs::read_dir(&folder).unwrap_or_else(|err| panic!("{err}")) {
            let path = entry.unwrap_or_else(|err| panic!("{err}")).path();
            if path.file_name().is_some_and(|n| n == LOCK_FILE) {
                continue;
            }
            if let Ok(target) = fs::read_link(&path) {
                out.insert(path, target.into_os_string().into_encoded_bytes());
            } else if path.is_dir() {
                out.insert(path.clone(), Vec::new());
                todo.push(path);
            } else {
                let data = fs::read(&path).unwrap_or_else(|err| panic!("{err}"));
                out.insert(path, data);
            }
        }
    }
    out
}

fn old_folder() -> TempDir {
    let fixture =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/compat/testdata/v0.2.4/full");
    let tmp = TempDir::new();
    for entry in fs::read_dir(fixture).unwrap_or_else(|err| panic!("{err}")) {
        let path = entry.unwrap_or_else(|err| panic!("{err}")).path();
        let name = path.file_name().unwrap_or_else(|| panic!("no file name"));
        fs::copy(&path, tmp.path().join(name)).unwrap_or_else(|err| panic!("{err}"));
    }
    tmp
}

fn loop_at(dir: &Path, name: &str) {
    let path = dir.join(name);
    let _ = fs::remove_file(&path);
    symlink(name, &path).unwrap_or_else(|err| panic!("{err}"));
}

fn refused(path: &Path, errno: i32) -> String {
    format!(
        "cannot read {}: {}. Nothing was changed. Start again first. If the error stays, check the disk and the permissions of the data folder. This file may hold ElysianDB 0.2.4 data: do not delete it.",
        path.display(),
        io::Error::from_raw_os_error(errno)
    )
}

fn documents(e: &Engine) -> usize {
    let mut n = 0usize;
    for t in e.types() {
        e.snapshot(&t).ascend(0, |_| {
            n += 1;
            true
        });
    }
    n
}

#[test]
fn test_a_file_that_cannot_be_checked_refuses_the_start() {
    let _serial = crate::serial();
    for name in legacy::FILES {
        let tmp = TempDir::new();
        loop_at(tmp.path(), name);
        let before = files(tmp.path());

        let want = refused(&tmp.path().join(name), libc::ELOOP);
        assert_eq!(refusal(tmp.path()), want, "{name}");
        assert_eq!(refusal(tmp.path()), want, "{name}");
        assert_eq!(files(tmp.path()), before, "{name}");
    }
}

#[test]
fn test_one_file_that_cannot_be_checked_is_enough() {
    let _serial = crate::serial();
    for name in legacy::FILES {
        let tmp = old_folder();
        loop_at(tmp.path(), name);
        let before = files(tmp.path());

        let want = refused(&tmp.path().join(name), libc::ELOOP);
        assert_eq!(refusal(tmp.path()), want, "{name}");
        assert_eq!(files(tmp.path()), before, "{name}");
    }
}

#[test]
fn test_a_file_that_cannot_be_read_removes_nothing() {
    let _serial = crate::serial();
    for name in [
        legacy::DATA_FILE,
        legacy::JSON_DATA_FILE,
        legacy::EXPIRATION_FILE,
        legacy::JSON_RECOVERY_FILE,
        legacy::STORE_RECOVERY_FILE,
    ] {
        let tmp = old_folder();
        let path = tmp.path().join(name);
        let _ = fs::remove_file(&path);
        fs::create_dir(&path).unwrap_or_else(|err| panic!("{err}"));
        for folder in [LOG_FOLDER, PAGES_FOLDER] {
            fs::create_dir(tmp.path().join(folder)).unwrap_or_else(|err| panic!("{err}"));
            fs::write(tmp.path().join(folder).join("kept"), b"kept")
                .unwrap_or_else(|err| panic!("{err}"));
        }
        let before = files(tmp.path());

        let opened = ariane::open(Options {
            legacy_recovery: true,
            ..options(tmp.path())
        });
        let Err(err) = opened else {
            panic!("{name}: the folder opened");
        };
        assert_eq!(err.to_string(), refused(&path, libc::EISDIR), "{name}");
        assert_eq!(files(tmp.path()), before, "{name}");
    }
}

#[test]
fn test_a_check_refuses_a_file_that_cannot_be_checked() {
    let _serial = crate::serial();
    let tmp = TempDir::new();
    fs::write(tmp.path().join(LOCK_FILE), b"").unwrap_or_else(|err| panic!("{err}"));
    loop_at(tmp.path(), legacy::DATA_FILE);
    let before = files(tmp.path());

    let opened = ariane::open(Options {
        check_only: true,
        ..options(tmp.path())
    });
    let Err(err) = opened else {
        panic!("the folder opened");
    };
    let want = refused(&tmp.path().join(legacy::DATA_FILE), libc::ELOOP);
    assert_eq!(err.to_string(), want);
    assert_eq!(files(tmp.path()), before);
}

#[test]
fn test_a_folder_with_a_manifest_still_starts() {
    let _serial = crate::serial();
    for kept in [MANIFEST_FILE, PREVIOUS_MANIFEST] {
        let tmp = TempDir::new();
        let e = open(tmp.path());
        put(&e, "one", "kept");
        checkpoint(&e);
        close(e);
        if kept == PREVIOUS_MANIFEST {
            fs::rename(tmp.path().join(MANIFEST_FILE), tmp.path().join(kept))
                .unwrap_or_else(|err| panic!("{err}"));
        }
        loop_at(tmp.path(), legacy::DATA_FILE);

        let e = open(tmp.path());
        assert_eq!(body_of(&e, "one").as_deref(), Some("kept"), "{kept}");
        close(e);
    }
}

#[test]
fn test_an_unreadable_manifest_leaves_the_old_files() {
    let _serial = crate::serial();
    let tmp = old_folder();
    loop_at(tmp.path(), MANIFEST_FILE);
    loop_at(tmp.path(), legacy::EXPIRATION_FILE);
    let before = files(tmp.path());

    let message = refusal(tmp.path());
    assert!(message.contains(MANIFEST_FILE), "{message}");
    assert!(!message.contains("0.2.4 data"), "{message}");
    let after = files(tmp.path());
    for (path, data) in &before {
        assert_eq!(after.get(path), Some(data), "{path:?}");
    }
}

#[test]
fn test_an_old_folder_migrates_once_the_file_is_repaired() {
    let _serial = crate::serial();
    let reference = old_folder();
    let e = open(reference.path());
    let want = documents(&e);
    assert!(want > 0, "the fixture holds nothing");
    close(e);

    let tmp = old_folder();
    let path = tmp.path().join(legacy::JSON_DATA_FILE);
    let aside = tmp.path().join("aside");
    fs::rename(&path, &aside).unwrap_or_else(|err| panic!("{err}"));
    loop_at(tmp.path(), legacy::JSON_DATA_FILE);
    assert_eq!(refusal(tmp.path()), refused(&path, libc::ELOOP));

    fs::remove_file(&path).unwrap_or_else(|err| panic!("{err}"));
    fs::rename(&aside, &path).unwrap_or_else(|err| panic!("{err}"));
    let e = open(tmp.path());
    assert_eq!(documents(&e), want);
    close(e);
    assert!(
        tmp.path()
            .join(LEGACY_FOLDER)
            .join(legacy::JSON_DATA_FILE)
            .exists()
    );
}

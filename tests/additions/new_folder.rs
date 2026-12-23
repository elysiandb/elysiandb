use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use elysiandb::ariane::{self, Options};
use elysiandb::durable::{DirEntry, File, Fs, FsError, OpenFlags, OsFs};

use crate::tempdir::TempDir;
use crate::unknown_records::{close, open, options};

#[derive(Default)]
struct Watched {
    synced: Mutex<Vec<PathBuf>>,
    failing: Option<(PathBuf, i32)>,
}

impl Watched {
    fn synced(&self, path: &Path) -> bool {
        let synced = self.synced.lock().unwrap_or_else(|e| e.into_inner());
        synced.iter().any(|p| p == path)
    }
}

struct WatchedFs(Arc<Watched>);

impl Fs for WatchedFs {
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
        OsFs.rename(from, to)
    }

    fn read_dir(&self, path: &Path) -> Result<Vec<DirEntry>, FsError> {
        OsFs.read_dir(path)
    }

    fn mkdir_all(&self, path: &Path, mode: u32) -> Result<(), FsError> {
        OsFs.mkdir_all(path, mode)
    }

    fn sync_dir(&self, path: &Path) -> Result<(), FsError> {
        self.0
            .synced
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(path.to_path_buf());
        match &self.0.failing {
            Some((failing, errno)) if failing == path => Err(FsError::new(
                "sync",
                path,
                io::Error::from_raw_os_error(*errno),
            )),
            _ => OsFs.sync_dir(path),
        }
    }
}

fn watched(dir: &Path, watched: &Arc<Watched>) -> Options {
    Options {
        fs: Some(Arc::new(WatchedFs(watched.clone()))),
        ..options(dir)
    }
}

#[test]
fn test_a_new_data_folder_is_synced_with_its_parents() {
    let _serial = crate::serial();
    let tmp = TempDir::new();
    let folder = tmp.path().join("a").join("b");
    let seen = Arc::new(Watched::default());

    let e = ariane::open(watched(&folder, &seen)).unwrap_or_else(|err| panic!("{err}"));
    close(e);

    for path in [folder.as_path(), &tmp.path().join("a"), tmp.path()] {
        assert!(seen.synced(path), "{path:?}");
    }
}

#[test]
fn test_an_existing_data_folder_leaves_its_parent_alone() {
    let _serial = crate::serial();
    let tmp = TempDir::new();
    let folder = tmp.path().join("data");
    std::fs::create_dir(&folder).unwrap_or_else(|err| panic!("{err}"));
    let seen = Arc::new(Watched::default());

    let e = ariane::open(watched(&folder, &seen)).unwrap_or_else(|err| panic!("{err}"));
    close(e);

    assert!(!seen.synced(tmp.path()));
}

#[test]
fn test_a_start_with_an_existing_log_folder_syncs_the_data_folder() {
    let _serial = crate::serial();
    let tmp = TempDir::new();
    let folder = tmp.path().join("data");
    close(open(&folder));
    assert!(folder.join("log").is_dir());
    let seen = Arc::new(Watched::default());

    let e = ariane::open(watched(&folder, &seen)).unwrap_or_else(|err| panic!("{err}"));
    let synced = seen.synced(&folder);
    close(e);

    assert!(synced);
}

#[test]
fn test_a_parent_that_cannot_be_opened_does_not_stop_the_start() {
    let _serial = crate::serial();
    let tmp = TempDir::new();
    let seen = Arc::new(Watched {
        failing: Some((tmp.path().to_path_buf(), libc::EACCES)),
        ..Watched::default()
    });

    let folder = tmp.path().join("data");
    let e = ariane::open(watched(&folder, &seen)).unwrap_or_else(|err| panic!("{err}"));
    close(e);

    assert!(seen.synced(tmp.path()));
}

#[test]
fn test_a_folder_sync_error_stops_the_first_start() {
    let _serial = crate::serial();
    let tmp = TempDir::new();
    let seen = Arc::new(Watched {
        failing: Some((tmp.path().to_path_buf(), libc::EIO)),
        ..Watched::default()
    });

    let folder = tmp.path().join("data");
    let Err(err) = ariane::open(watched(&folder, &seen)) else {
        panic!("the folder opened");
    };

    assert!(err.to_string().starts_with("sync "), "{err}");
}

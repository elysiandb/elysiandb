use std::io;
use std::path::Path;
use std::sync::Arc;

use elysiandb::ariane::{self, LOG_FOLDER};
use elysiandb::durable::{DirEntry, File, Fs, FsError, OpenFlags, OsFs};

use crate::tempdir::TempDir;
use crate::unknown_records::{
    BATCH_HEADER, batches, damage, folder_state, open, options, read, seed, segments,
};

struct NoRoomForCopies(OsFs);

impl NoRoomForCopies {
    fn refuses(path: &Path) -> bool {
        path.to_string_lossy().ends_with(".tail.damaged.tmp")
    }
}

impl Fs for NoRoomForCopies {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        if Self::refuses(path) {
            return Err(FsError::new(
                "open",
                path,
                io::Error::from_raw_os_error(libc::ENOSPC),
            ));
        }
        self.0.open_file(path, flags, mode)
    }

    fn remove(&self, path: &Path) -> Result<(), FsError> {
        self.0.remove(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<(), FsError> {
        self.0.rename(from, to)
    }

    fn read_dir(&self, path: &Path) -> Result<Vec<DirEntry>, FsError> {
        self.0.read_dir(path)
    }

    fn mkdir_all(&self, path: &Path, mode: u32) -> Result<(), FsError> {
        self.0.mkdir_all(path, mode)
    }

    fn sync_dir(&self, path: &Path) -> Result<(), FsError> {
        self.0.sync_dir(path)
    }
}

#[test]
fn test_a_copy_that_cannot_be_written_stops_the_start_and_changes_nothing() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    seed(dir.path(), 220);
    let id = segments(dir.path())[1];
    let logged = batches(dir.path(), id);
    let hit = &logged[1];
    damage(&hit.path, hit.offset + BATCH_HEADER + 4);
    let tail = read(&hit.path)[hit.offset..].to_vec();
    let needed = tail.len();
    let log = dir.path().join(LOG_FOLDER);
    let copy = log.join(format!("{id:06}.seg.tail.damaged"));
    let before = folder_state(dir.path());

    let mut opts = options(dir.path());
    opts.fs = Some(Arc::new(NoRoomForCopies(OsFs)));
    let refused = match ariane::open(opts) {
        Ok(e) => {
            e.abandon();
            panic!("the folder opened without its copy");
        }
        Err(err) => err.to_string(),
    };

    assert_eq!(
        refused,
        format!(
            "cannot replay the log: cannot write a copy of the damaged end of segment {id} to {} ({needed} bytes needed): open {}.tmp: No space left on device (os error 28); the log was not changed, free {needed} bytes in {} and start again",
            copy.display(),
            copy.display(),
            log.display()
        )
    );
    assert!(
        folder_state(dir.path()) == before,
        "the refused start changed the folder"
    );

    let e = open(dir.path());
    e.abandon();
    assert!(read(&copy) == tail, "the copy is not the damaged end");
}

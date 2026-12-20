use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::durable::{DirEntry, File, Fs, FsError, OpenFlags};
use crate::sync::Mutex;

#[derive(Clone)]
pub struct ReadOnlyFs {
    inner: Arc<dyn Fs>,
    refused: Arc<Mutex<Option<String>>>,
}

impl ReadOnlyFs {
    pub fn new(inner: Arc<dyn Fs>) -> ReadOnlyFs {
        ReadOnlyFs {
            inner,
            refused: Arc::new(Mutex::new(None)),
        }
    }

    pub fn refused(&self) -> Option<String> {
        self.refused.lock().clone()
    }

    fn refuse(&self, op: &'static str, path: &Path) -> FsError {
        refuse(&self.refused, op, path)
    }

    fn exists(&self, path: &Path) -> bool {
        if self.inner.read_dir(path).is_ok() {
            return true;
        }

        match self.inner.open_file(path, OpenFlags::RDONLY, 0) {
            Ok(f) => {
                let _ = f.close();
                true
            }
            Err(_) => false,
        }
    }
}

fn refuse(refused: &Mutex<Option<String>>, op: &'static str, path: &Path) -> FsError {
    let mut first = refused.lock();
    if first.is_none() {
        *first = Some(format!("{op} {}", path.display()));
    }

    FsError::new(
        op,
        path,
        io::Error::new(io::ErrorKind::PermissionDenied, "read-only check"),
    )
}

impl Fs for ReadOnlyFs {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        if flags.contains(OpenFlags::TRUNC) {
            return Err(self.refuse("open", path));
        }

        if flags.contains(OpenFlags::CREATE) && !self.exists(path) {
            return Err(self.refuse("create", path));
        }

        let file = self.inner.open_file(path, OpenFlags::RDONLY, mode)?;

        Ok(Arc::new(ReadOnlyFile {
            file,
            path: path.to_path_buf(),
            refused: self.refused.clone(),
        }))
    }

    fn remove(&self, path: &Path) -> Result<(), FsError> {
        Err(self.refuse("remove", path))
    }

    fn rename(&self, from: &Path, _to: &Path) -> Result<(), FsError> {
        Err(self.refuse("rename", from))
    }

    fn read_dir(&self, path: &Path) -> Result<Vec<DirEntry>, FsError> {
        self.inner.read_dir(path)
    }

    fn mkdir_all(&self, path: &Path, _mode: u32) -> Result<(), FsError> {
        if self.inner.read_dir(path).is_ok() {
            return Ok(());
        }

        Err(self.refuse("mkdir", path))
    }

    fn sync_dir(&self, _path: &Path) -> Result<(), FsError> {
        Ok(())
    }
}

struct ReadOnlyFile {
    file: Arc<dyn File>,
    path: PathBuf,
    refused: Arc<Mutex<Option<String>>>,
}

impl File for ReadOnlyFile {
    fn read_at(&self, buf: &mut [u8], off: u64) -> (usize, Option<FsError>) {
        self.file.read_at(buf, off)
    }

    fn write_at(&self, _buf: &[u8], _off: u64) -> (usize, Option<FsError>) {
        (0, Some(refuse(&self.refused, "write", &self.path)))
    }

    fn sync(&self) -> Result<(), FsError> {
        Ok(())
    }

    fn truncate(&self, _size: u64) -> Result<(), FsError> {
        Err(refuse(&self.refused, "truncate", &self.path))
    }

    fn close(&self) -> Result<(), FsError> {
        self.file.close()
    }

    fn size(&self) -> Result<u64, FsError> {
        self.file.size()
    }
}

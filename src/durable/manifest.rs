use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::fs::{Fs, FsError, filepath, or, read_file, write_file_atomic};

pub const MANIFEST_FILE: &str = "MANIFEST";
pub const PREVIOUS_MANIFEST: &str = "MANIFEST.prev";

pub struct Manifests {
    fs: Arc<dyn Fs>,
    dir: PathBuf,
    last: Option<Vec<u8>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredManifest {
    pub name: &'static str,
    pub data: Vec<u8>,
}

pub fn open_manifests(f: Option<Arc<dyn Fs>>, dir: &Path) -> Manifests {
    Manifests {
        fs: or(f),
        dir: dir.to_path_buf(),
        last: None,
    }
}

pub(crate) struct Scanned {
    pub(crate) stored: Vec<StoredManifest>,
    pub(crate) skipped: Vec<(&'static str, FsError)>,
}

pub(crate) struct Unscanned {
    pub(crate) name: &'static str,
    pub(crate) err: FsError,
    pub(crate) previous: Option<Vec<u8>>,
}

impl Manifests {
    pub fn stored(&self) -> Result<Vec<StoredManifest>, FsError> {
        self.scan().map(|s| s.stored).map_err(|u| u.err)
    }

    pub(crate) fn scan(&self) -> Result<Scanned, Unscanned> {
        let mut out = Vec::new();
        let mut skipped: Vec<(&'static str, FsError)> = Vec::new();
        for name in [MANIFEST_FILE, PREVIOUS_MANIFEST] {
            match read_file(&*self.fs, &filepath::join(&self.dir, name)) {
                Ok(data) => out.push(StoredManifest { name, data }),
                Err(e) => skipped.push((name, e)),
            }
        }

        let stops = skipped
            .iter()
            .find(|(name, e)| *name == MANIFEST_FILE && e.is_disk_fault())
            .or_else(|| {
                skipped
                    .iter()
                    .find(|(_, e)| out.is_empty() && !e.is_not_exist())
            });
        if let Some(&(name, ref err)) = stops {
            return Err(Unscanned {
                name,
                err: err.clone(),
                previous: out
                    .into_iter()
                    .find(|s| s.name == PREVIOUS_MANIFEST)
                    .map(|s| s.data),
            });
        }

        Ok(Scanned {
            stored: out,
            skipped,
        })
    }

    pub(crate) fn last(&self) -> Option<&[u8]> {
        self.last.as_deref()
    }

    pub fn adopt(&mut self, data: &[u8]) {
        self.last = if data.is_empty() {
            None
        } else {
            Some(data.to_vec())
        };
    }

    pub fn commit(&mut self, data: &[u8]) -> Result<(), FsError> {
        if let Some(last) = &self.last {
            write_bytes(
                &*self.fs,
                &filepath::join(&self.dir, PREVIOUS_MANIFEST),
                last,
            )?;
        }

        write_bytes(&*self.fs, &filepath::join(&self.dir, MANIFEST_FILE), data)?;

        self.adopt(data);

        Ok(())
    }
}

fn write_bytes(f: &dyn Fs, path: &Path, data: &[u8]) -> Result<(), FsError> {
    write_file_atomic(f, path, |w| w.write(data))
}

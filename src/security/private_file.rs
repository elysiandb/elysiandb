use std::path::Path;

use crate::durable::{self, FsError, filepath};
use crate::storage;

pub(super) fn write_private_file(path: &str, data: &[u8]) -> Result<(), FsError> {
    let files = durable::or(storage::hooks().fs);
    match files.remove(Path::new(&format!("{path}.tmp"))) {
        Err(e) if !e.is_not_exist() => return Err(e),
        _ => {}
    }

    durable::write_file_atomic(&*files, Path::new(path), |w| w.write(data))
}

pub(super) fn remove_private_file(path: &str) -> Result<(), FsError> {
    let files = durable::or(storage::hooks().fs);
    let path = Path::new(path);
    match files.remove(path) {
        Err(e) if !e.is_not_exist() => return Err(e),
        _ => {}
    }

    match files.sync_dir(&filepath::dir(path)) {
        Err(e) if !e.is_not_exist() => Err(e),
        _ => Ok(()),
    }
}

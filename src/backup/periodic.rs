use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::durable::{self, Fs, FsError, filepath};
use crate::globals;
use crate::gocompat::errors::BoxError;
use crate::gocompat::time::Time;
use crate::log::Value;
use crate::sync::{Stop, Ticker, spawn};

use super::archive::{FILE_NAME_EXTENSION, FILE_NAME_PREFIX, INCOMPLETE_SUFFIX};
use super::create::{Options, write_file_with};
use super::restore::backup_pass;
use super::status::{BACKUP_LOG, note_failure};

const DEFAULT_KEPT_BACKUPS: i64 = 7;
const MINUTE_NANOS: i64 = 60_000_000_000;

pub fn start_periodic() -> Box<dyn FnOnce() + Send> {
    let Some(cfg) = globals::config() else {
        panic!("the configuration is not set");
    };
    let backup = cfg.store.backup.clone();
    if backup.every_minutes <= 0 || backup.folder.is_empty() {
        return Box::new(|| {});
    }

    let nanos = backup.every_minutes.wrapping_mul(MINUTE_NANOS);
    let period = if nanos > 0 {
        Duration::from_nanos(nanos as u64)
    } else {
        Duration::ZERO
    };

    let stop = Arc::new(Stop::new());
    let signal = stop.clone();
    spawn("backup-periodic", move || {
        let mut ticker = Ticker::new(period);
        while ticker.wait(&signal).is_some() {
            run_periodic(&backup.folder, backup.keep);
        }
    });

    Box::new(move || stop.stop())
}

pub fn run_periodic(folder: &str, keep: i64) {
    let path = Path::new(folder);
    if let Err(err) = durable::OS.mkdir_all(path, 0o700) {
        let err: BoxError = Box::new(err);
        note_failure(&err);
        let text = err.to_string();
        BACKUP_LOG.error(
            "cannot create the backup folder",
            &[
                ("folder", Value::Str(folder.as_bytes())),
                ("err", Value::Str(text.as_bytes())),
            ],
        );
        return;
    }

    durable::run_gently(|| {
        let opts = Options {
            pace: true,
            ..Options::default()
        };
        match write_file_with(path, Time::now().utc(), opts) {
            Ok((written, _)) => {
                let Ok(_pass) = backup_pass() else {
                    return;
                };
                prune_backups(path, keep, &written);
            }
            Err(err) => {
                let text = err.to_string();
                BACKUP_LOG.error(
                    "periodic backup failed",
                    &[
                        ("folder", Value::Str(folder.as_bytes())),
                        ("err", Value::Str(text.as_bytes())),
                    ],
                );
            }
        }
    });
}

fn prune_backups(folder: &Path, keep: i64, written: &Path) {
    let keep = if keep <= 0 {
        DEFAULT_KEPT_BACKUPS
    } else {
        keep
    };

    let Ok(entries) = fs::read_dir(folder) else {
        return;
    };

    let incomplete = format!("{INCOMPLETE_SUFFIX}{FILE_NAME_EXTENSION}");
    let mut names: Vec<Vec<u8>> = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else {
            return;
        };

        let name = entry.file_name().as_bytes().to_vec();
        if name.starts_with(FILE_NAME_PREFIX.as_bytes())
            && name.ends_with(FILE_NAME_EXTENSION.as_bytes())
            && !name.ends_with(incomplete.as_bytes())
        {
            names.push(name);
        }
    }

    names.sort();
    let written = written.file_name().map_or(&[][..], |name| name.as_bytes());
    let (later, mut names): (Vec<_>, Vec<_>) = names
        .into_iter()
        .partition(|name| name.len() == written.len() && name.as_slice() > written);
    if let Some(newest) = later.last() {
        BACKUP_LOG.warn(
            "backups dated in the future are kept",
            &[
                ("folder", Value::Str(folder.as_os_str().as_bytes())),
                ("count", Value::Int(later.len() as i64)),
                ("newest", Value::Str(newest)),
            ],
        );
    }

    let excess = names.len() as i64 - keep;
    names.retain(|name| name != written);
    for name in names.iter().take(excess.max(0) as usize) {
        let path = filepath::join(folder, std::ffi::OsStr::from_bytes(name));
        if let Err(e) = fs::remove_file(&path) {
            let text = FsError::new("remove", &path, e).to_string();
            BACKUP_LOG.warn(
                "cannot remove an old backup",
                &[
                    ("file", Value::Str(name)),
                    ("err", Value::Str(text.as_bytes())),
                ],
            );
        }
    }
}

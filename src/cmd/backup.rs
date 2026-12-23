use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::ariane::UnreadableKeys;
use crate::backup::{
    self as archive, Manifest, Progress, ReadStoppedError, UnreadableDocumentsError,
};
use crate::durable::FsError;
use crate::globals::{self, GOLD, GRAY, RED, RESET};
use crate::gocompat::errors::{self, BoxError};
use crate::gocompat::json::quote_text;
use crate::gocompat::strconv::quote;
use crate::gocompat::time::Time;
use crate::gocompat::utf8;
use crate::storage;
use crate::wildcard::key_contains_wildcard;

use super::backup_remote::{parse_remote_args, runs_without_storage};
use super::cmd::{BACKUP_COMMAND, command_args, exit, printf};
use super::export_legacy::close_storage;

const INCOMPLETE_EXIT_CODE: i32 = 3;
const PROGRESS_EVERY: Duration = Duration::from_secs(5);

const NOTHING_WRITTEN: &str = "No archive was written. Delete each document with `DELETE /api/<entity>/<id>`, or replace it with a complete `POST /api/<entity>` with the same id, then run the backup again. For `_elysiandb_core_*` entities, see \"Documents that cannot be read\" in the documentation. `elysiandb backup --skip-unreadable` writes an incomplete archive without these documents.";

const DISK_ERRORS: &str = "No archive was written. The disk returns read errors. Copy the data folder to a healthy disk with a recovery tool, then run the command on the copy. `elysiandb backup --skip-unreadable --output <folder on another disk>` leaves out the documents that cannot be read.";

const READ_STOPPED: &str = "No archive was written. This error does not mean that the document is lost: check the permissions of the data folder and the limit of open files, then run the backup again.";

const NAMES_NOT_WRITTEN: &str = "No archive was written. An archive cannot hold these entity names. First copy the whole data folder while the server is stopped. Then start the server and stop the writes to these entities. Use an account that may read them, with an admin session if the server asks for one. For each one: read all its pages (add 1000 to `offset` until the answer is `[]`; if a page is too large to be sent, lower `limit` and `offset` steps alike), send each page to a new name with `POST /api/<new name>` (a nested document that is more than a link also changes the linked document: see the documentation first), check that `/count` gives the same number for both, and that it is the number of documents in the `WARN` of the start. The manual schema, the access rules and the hooks are not copied: create them again for the new name. Then delete the old entity: this deletes all its documents. Then run the backup again. `elysiandb backup --skip-unreadable` writes an incomplete archive without them.";

const SHOWN_COMMANDS: usize = 10;

fn way_out(name: &[u8]) -> Option<String> {
    if name
        .iter()
        .any(|&b| b == b'/' || b == b'?' || b == b'#' || b.is_ascii_control())
    {
        return None;
    }
    let path = format!("/api/$(printf '{}')", archive::octal_name(name));

    Some(format!(
        "read:   curl --request-target \"{path}?limit=1000&offset=0\" \"http://<server>\"\n    count:  curl --request-target \"{path}/count\" \"http://<server>\"\n    delete: curl -X DELETE --request-target \"{path}\" \"http://<server>\""
    ))
}

fn show_keys() {
    if command_args().len() > 1 {
        printf(format!(
            "{RED}--show-keys writes no archive, it cannot be used with --skip-unreadable or other arguments{RESET}\n"
        ));
        return exit(1);
    }
    let mut count = 0;
    for key in storage::list_keys() {
        if globals::is_api_key(&key) || storage::key_has_expired(&key) {
            continue;
        }
        let cause = storage::engine().and_then(|e| e.kv_get(&key)?.0.err());
        if cause.is_none() && utf8::valid(&key) {
            continue;
        }
        let name = if key.is_empty() || key_contains_wildcard(&key) {
            format!("{}  no safe address, see the documentation", quote(&key))
        } else {
            key.iter()
                .map(|&c| {
                    if c.is_ascii_alphanumeric() {
                        char::from(c).to_string()
                    } else {
                        format!("%{c:02X}")
                    }
                })
                .collect()
        };
        let cause = cause.map_or(String::new(), |cause| format!("  ({cause})"));
        printf(format!("{name}{cause}\n"));
        count += 1;
    }
    if count == 0 {
        return printf("No KV key blocks a backup. No archive was written.\n");
    }
    printf(format!(
        "{RED}KV keys listed: {count}. No archive was written.{RESET}\n"
    ));
    exit(1);
}

pub fn backup() {
    if command_args().iter().any(|a| a == b"--show-keys") {
        return show_keys();
    }
    let (path, manifest, warning) = match write_backup(&command_args()) {
        Ok(written) => written,
        Err(err) => {
            let message = match err.downcast_ref::<UnreadableKeys>() {
                Some(keys) => format!(
                    "KV keys that cannot be read: {}. If log files were moved, put the originals back. Otherwise write these keys again or delete them, or use --skip-unreadable to leave them out, see the documentation. {}",
                    keys.counted(),
                    globals::SHOW_KEYS_HINT
                ),
                None => err.to_string(),
            };
            printf(format!("{RED}Backup failed: {message}{RESET}\n"));
            if let Some(stopped) = err.downcast_ref::<ReadStoppedError>() {
                let advice = if stopped.disk {
                    DISK_ERRORS
                } else {
                    READ_STOPPED
                };
                printf(format!("{advice}\n"));
            }
            if let Some(unreadable) = err.downcast_ref::<UnreadableDocumentsError>() {
                if !unreadable.entities.is_empty() {
                    printf(format!("{NOTHING_WRITTEN}\n"));
                }
                if !unreadable.entity_names.is_empty() {
                    printf(format!("{NAMES_NOT_WRITTEN}\n"));
                    let names = &unreadable.raw_entity_names;
                    for name in names.iter().take(SHOWN_COMMANDS) {
                        let commands = way_out(name).unwrap_or_else(|| {
                            "no command is given: a request cannot carry the /, ?, # or control character of this name".to_string()
                        });
                        let octal = archive::octal_name(name);
                        printf(format!(
                            "  {}, in octal {octal}\n    {commands}\n",
                            quote(name)
                        ));
                    }
                    if names.len() > SHOWN_COMMANDS {
                        printf(format!("  and {} more\n", names.len() - SHOWN_COMMANDS));
                    }
                }
            }
            exit(1);
            return;
        }
    };

    let written: &[u8] = if !manifest.is_incomplete() {
        b"Backup written to "
    } else {
        b"Incomplete backup written to "
    };
    let mut out = GOLD.as_bytes().to_vec();
    out.extend_from_slice(written);
    out.extend_from_slice(path.as_os_str().as_bytes());
    out.extend_from_slice(RESET.as_bytes());
    out.push(b'\n');
    printf(out);
    if !manifest.skipped.is_empty() {
        printf(format!(
            "{RED}{} documents are missing from it ({}), their ids are in the log and in manifest.json. Keep the data folder and the previous backups. If many documents are lost, restore this archive into a new data folder.{RESET}\n",
            archive::documents_total(&manifest.skipped),
            archive::documents_per_entity(&manifest.skipped)
        ));
    }
    if manifest.skipped_kv_keys > 0 {
        printf(format!(
            "{RED}KV keys that could not be read are missing from it: {}, their log segments are in the log. Keep the data folder and the previous backups.{RESET}\n",
            manifest.skipped_kv_keys
        ));
    }
    printf(format!(
        "{GRAY}The archive holds the users key and the password hashes: store it as safely as the data folder.{RESET}\n"
    ));
    if let Some(warning) = warning {
        printf(format!("{RED}{warning}{RESET}\n"));
    }
    if manifest.is_incomplete() {
        print_incomplete_archives(&path);
        close_storage();
        exit(INCOMPLETE_EXIT_CODE);
    }
}

fn print_incomplete_archives(written: &Path) {
    let folder = written.parent().filter(|p| !p.as_os_str().is_empty());
    let Ok(entries) = fs::read_dir(folder.unwrap_or(Path::new("."))) else {
        return;
    };
    let (count, bytes) = entries
        .flatten()
        .filter(|e| e.file_name().as_bytes().ends_with(b"-incomplete.tar.gz"))
        .fold((0, 0), |(n, all), e| {
            (n + 1, all + e.metadata().map_or(0, |m| m.len()))
        });
    printf(format!(
        "Incomplete archives in the output folder: {count}, {bytes} bytes in all. They are never removed automatically.\n"
    ));
}

pub fn run_backup<S: AsRef<[u8]>>(args: &[S]) -> Result<PathBuf, BoxError> {
    write_backup(args).map(|(path, ..)| path)
}

type Written = (PathBuf, Manifest, Option<String>);

fn write_backup<S: AsRef<[u8]>>(args: &[S]) -> Result<Written, BoxError> {
    let mut all: Vec<&[u8]> = vec![BACKUP_COMMAND.as_bytes()];
    all.extend(args.iter().map(AsRef::as_ref));
    if runs_without_storage(&all) {
        let remote = parse_remote_args(args)?;
        check_folder(&remote.output)?;
        return remote
            .run()
            .map(|(path, warning)| (path, Manifest::default(), warning));
    }

    let mut skip_unreadable = false;
    let mut output: &[u8] = b".";
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_ref();
        if arg == b"--output" || arg == b"-output" || arg == b"-o" {
            if i + 1 >= args.len() {
                return Err(errors::new("--output needs a folder"));
            }

            i += 1;
            output = args[i].as_ref();
        } else if let Some(rest) = arg.strip_prefix(b"--output=") {
            output = rest;
        } else if arg == b"--skip-unreadable" || arg == b"-skip-unreadable" {
            skip_unreadable = true;
        } else {
            return Err(errors::new(format!(
                "unknown argument {}, usage: elysiandb backup [--output <folder>] [--skip-unreadable] [--url <address>]",
                quote_text(arg)
            )));
        }
        i += 1;
    }

    check_folder(output)?;

    let folder = Path::new(OsStr::from_bytes(output));
    let now = Time::now().utc();
    let (path, manifest) = if skip_unreadable {
        archive::write_file_skipping_unreadable_watched(folder, now, progress_printer())?
    } else {
        archive::write_file(folder, now)?
    };

    Ok((path, manifest, None))
}

fn progress_printer() -> Box<dyn FnMut(Progress) + Send> {
    let mut printed = Instant::now();
    Box::new(move |progress| {
        if printed.elapsed() < PROGRESS_EVERY {
            return;
        }
        printed = Instant::now();
        printf(format!(
            "Reading: {} documents read, {} skipped, {} disk errors\n",
            progress.read, progress.skipped, progress.disk_errors
        ));
    })
}

pub(crate) fn check_folder(folder: &[u8]) -> Result<(), BoxError> {
    let path = Path::new(OsStr::from_bytes(folder));
    let meta = fs::metadata(path).map_err(|e| FsError::new("stat", path, e))?;
    if !meta.is_dir() {
        return Err(errors::new(format!(
            "{} is not a folder",
            String::from_utf8_lossy(folder)
        )));
    }

    Ok(())
}

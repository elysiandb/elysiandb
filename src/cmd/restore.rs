use crate::gocompat::strconv::quote;
use std::error::Error as StdError;
use std::ffi::OsStr;
use std::fmt;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use crate::acl::ACL_ENTITY;
use crate::backup::{self, EntityManifest, Report};
use crate::durable::FsError;
use crate::globals::{GOLD, RED, RESET};
use crate::gocompat::errors::{self, BoxError};
use crate::gocompat::json::quote_text;
use crate::gocompat::strings::trim_space;
use crate::hook::HOOK_ENTITY;
use crate::security::USER_ENTITY;

use super::cmd::{command_args, exit, printf, read_line_from, with_stdin};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RestoreAborted;

impl fmt::Display for RestoreAborted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("restore aborted")
    }
}

impl StdError for RestoreAborted {}

pub const ERR_RESTORE_ABORTED: RestoreAborted = RestoreAborted;

const SHOWN_ENTITIES: usize = 10;
const SHOWN_IDS: usize = 5;
const RESTORE_USAGE: &str = "usage: elysiandb restore <file> [--force]";

pub fn restore() {
    let args = command_args();
    let result = with_stdin(|input| run_restore(&args, input));

    let report = match result {
        Ok(report) => report,
        Err(err) if errors::is(err.as_ref(), &ERR_RESTORE_ABORTED) => {
            printf("Restore aborted.\n");
            return;
        }
        Err(err) => {
            printf(format!("{RED}Restore failed: {err}{RESET}\n"));
            exit(1);
            return;
        }
    };

    printf(format!("{GOLD}Restore completed.{RESET}\n"));
    for (entity, count) in &report.entities {
        let mut line = b"  ".to_vec();
        line.extend_from_slice(entity);
        line.extend_from_slice(format!(": {count} documents\n").as_bytes());
        printf(line);
    }

    printf(format!("  schemas: {}\n", report.schemas));
    printf(format!(
        "  KV keys: {} ({} expired and skipped)\n",
        report.kv_keys, report.expired_kv_keys
    ));
    if !report.skipped.is_empty() {
        printf(format!(
            "  missing from the archive: {} documents ({})\n",
            backup::documents_total(&report.skipped),
            backup::documents_per_entity(&report.skipped)
        ));
    }
}

pub fn run_restore<S: AsRef<[u8]>>(args: &[S], input: &mut dyn Read) -> Result<Report, BoxError> {
    let mut file: &[u8] = b"";
    let mut force = false;
    for arg in args {
        let arg = arg.as_ref();
        if arg == b"--force" || arg == b"-force" {
            force = true;
        } else if arg.starts_with(b"-") {
            return Err(errors::new(format!(
                "unknown argument {}, usage: elysiandb restore <file> [--force]",
                quote_text(arg)
            )));
        } else if file.is_empty() {
            file = arg;
        } else {
            return Err(errors::new(RESTORE_USAGE));
        }
    }

    if file.is_empty() {
        return Err(errors::new(RESTORE_USAGE));
    }

    let path = Path::new(OsStr::from_bytes(file));
    let mut f = File::open(path).map_err(|e| FsError::new("open", path, e))?;

    let manifest = backup::verify_restore(&mut f)?;

    let incomplete = manifest.is_incomplete();
    if force && incomplete {
        return Err(errors::new(format!(
            "the archive is incomplete, {}: run the command without --force to confirm",
            manifest.missing_summary()
        )));
    }

    let create_admin = backup::admin_account_to_create(&mut f, &manifest)?;
    if !manifest.skipped.is_empty() {
        printf(format!(
            "This archive is incomplete: {} documents could not be read by the backup and are missing ({}).\n",
            backup::documents_total(&manifest.skipped),
            backup::documents_per_entity(&manifest.skipped)
        ));
        print_missing_ids(&manifest.skipped);
    }
    if manifest.skipped_kv_keys > 0 {
        printf(format!(
            "This archive is incomplete: KV keys that could not be read are missing: {}.\n",
            manifest.skipped_kv_keys
        ));
    }
    let admin_stays_missing = backup::admin_account_stays_missing(&mut f, &manifest)?;
    print_missing(&manifest.skipped, create_admin, admin_stays_missing);

    if !force && !confirm_restore(input, if incomplete { "incomplete" } else { "yes" }) {
        return Err(Box::new(ERR_RESTORE_ABORTED));
    }

    f.seek(SeekFrom::Start(0))
        .map_err(|e| FsError::new("seek", path, e))?;

    let report = backup::apply(f, &manifest)?;
    for (user, entity) in &report.no_access {
        printf(format!(
            "no access until an admin sets the ACL: {user} on {}\n",
            backup::shown_entity(entity.as_bytes())
        ));
    }

    Ok(report)
}

fn print_missing_ids(skipped: &[EntityManifest]) {
    for entry in skipped.iter().take(SHOWN_ENTITIES) {
        let shown: Vec<String> = entry
            .ids
            .iter()
            .map(|id| id.as_bytes())
            .chain(entry.ids_percent_encoded.iter().map(String::as_bytes))
            .take(SHOWN_IDS)
            .map(quote)
            .collect();
        if shown.is_empty() {
            continue;
        }

        let more = entry.documents - shown.len() as i64;
        let tail = if more > 0 {
            format!(" and {more} more")
        } else {
            String::new()
        };
        printf(format!(
            "  {}: {}{tail}\n",
            backup::shown_entity(entry.name.as_bytes()),
            shown.join(", ")
        ));
    }
}

fn print_missing(skipped: &[EntityManifest], create_admin: bool, admin_stays_missing: bool) {
    if create_admin {
        printf(
            "The admin account is missing: it will be created with the password in ELYSIANDB_ADMIN_PASSWORD.\n",
        );
    }
    if admin_stays_missing {
        printf(
            "The admin account is missing: none was created. Switch to basic or user mode and start once with ELYSIANDB_ADMIN_PASSWORD set to at least 8 characters.\n",
        );
    }
    if backup::skips(skipped, ACL_ENTITY) {
        printf(
            "Some ACLs are missing: users with the `user` role will have no access to the entities concerned until an admin sets their permissions again. Users with the `admin` role keep every permission.\n",
        );
    }
    if backup::skips(skipped, HOOK_ENTITY) {
        printf(
            "Some hooks are missing: data that they hid or filtered can become visible. Create them again before you open the instance.\n",
        );
    }
    let admin_only = i64::from(create_admin);
    if skipped
        .iter()
        .any(|e| e.name.as_bytes() == USER_ENTITY.as_bytes() && e.documents > admin_only)
    {
        printf(
            "Some accounts are missing. An account created again with the same name owns the documents stored under that name and gets the default permissions of its role, even if its previous permissions were restored. Set its permissions before you give out its password.\n",
        );
    }
}

fn confirm_restore(input: &mut dyn Read, expected: &str) -> bool {
    printf(
        "The restore replaces all the data, users and KV keys with the content of the archive. This action cannot be undone.\n",
    );
    printf("Make sure ElysianDB is down before proceeding.\n");
    printf(format!("Type {expected} to continue:\n"));

    let response = read_line_from(input);

    trim_space(&response) == expected.as_bytes()
}

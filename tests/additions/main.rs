#[path = "../support/http.rs"]
mod http;
#[path = "../internal/durable_test/memfs_test.rs"]
mod memfs;
#[path = "../support/process.rs"]
mod process;
#[allow(dead_code)]
#[path = "../golden_ops/pty.rs"]
mod pty;
#[path = "../internal/tempdir.rs"]
mod tempdir;

mod account_answers;
mod account_commands;
mod account_names;
mod account_removal;
mod account_rights;
mod accounts_together;
mod adminui;
mod admission;
mod allocation;
mod answers;
mod batch;
mod batch_updates;
mod binary_keys;
mod boot;
mod boot_durability;
mod build;
mod cache;
mod cached;
mod checkpoint;
mod checks;
mod clients;
mod closed_store;
mod commit;
mod crash_recovery_limits;
mod damaged_admin;
mod default_password_host;
mod delete_requests;
mod dir_sync;
mod earlier_indexes;
mod empty_names;
mod empty_settings;
mod entity_lock;
mod expiring_keys;
mod export_reads;
mod fill;
mod hook;
mod hook_pages;
mod http_hook;
mod identifiers;
mod ids;
mod import_failures;
mod import_kept_copies;
mod import_refusals;
mod index_build_errors;
mod journal;
mod legacy_export;
mod limits;
mod logins;
mod long_transfers;
mod migration_rules;
mod migrations;
mod missing_accounts;
mod missing_admin;
mod nested_writes;
mod old_accounts;
mod overload;
mod overload_process;
mod page_sync;
mod pages;
mod read_check;
mod read_failures;
mod ready;
mod recount;
mod redirections;
mod reference_limits;
mod references;
mod relocation;
mod remote_backup_types;
mod repair_log;
mod repair_pages;
mod replaced_documents;
mod request_bodies;
mod requested_host;
mod restore;
mod restricted_walk;
mod rotation;
mod schema;
mod segment_upkeep;
mod segments;
mod sessions;
mod sleeping_composite;
mod smooth_writes;
mod split_recovery;
mod stopped_checkpoints;
mod storage;
mod stored_copies;
mod streams;
mod tcp_routing;
mod together;
mod transactions;
mod type_creation;
mod type_removal;
mod unknown_records;
mod unlisted_entities;
mod unreadable_accounts;
mod unreadable_documents;
mod unreadable_keys;
mod unreadable_reads;
mod unreadable_records;
mod unreadable_rights;
mod unsaved_logout;
mod unsaved_sessions;
mod unwritable_names;
mod users_key;
mod verified_sessions;
mod version_header;
mod whole_addresses;
mod workers;
mod write_checks;
mod write_requests;
mod writes;

use elysiandb::sync::{Mutex, MutexGuard};

static SERIAL: Mutex<()> = Mutex::new(());

pub fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock()
}

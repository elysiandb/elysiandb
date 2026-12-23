#[path = "../support/http.rs"]
mod http;
#[path = "../internal/durable_test/memfs_test.rs"]
mod memfs;
#[path = "../support/process.rs"]
mod process;
#[path = "../internal/tempdir.rs"]
mod tempdir;

mod adminui;
mod admission;
mod allocation;
mod answers;
mod batch;
mod boot;
mod boot_durability;
mod build;
mod cache;
mod cached;
mod checkpoint;
mod checks;
mod clients;
mod commit;
mod crash_recovery_limits;
mod dir_sync;
mod entity_lock;
mod expiring_keys;
mod fill;
mod hook;
mod http_hook;
mod ids;
mod import_failures;
mod import_kept_copies;
mod import_refusals;
mod journal;
mod limits;
mod migration_rules;
mod migrations;
mod nested_writes;
mod overload;
mod overload_process;
mod page_sync;
mod pages;
mod ready;
mod reference_limits;
mod references;
mod relocation;
mod repair_log;
mod repair_pages;
mod replaced_documents;
mod request_bodies;
mod restore;
mod restricted_walk;
mod schema;
mod segments;
mod smooth_writes;
mod split_recovery;
mod stopped_checkpoints;
mod storage;
mod stored_copies;
mod streams;
mod tcp_routing;
mod transactions;
mod type_creation;
mod unknown_records;
mod unreadable_records;
mod version_header;
mod workers;
mod writes;

use elysiandb::sync::{Mutex, MutexGuard};

static SERIAL: Mutex<()> = Mutex::new(());

pub fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock()
}

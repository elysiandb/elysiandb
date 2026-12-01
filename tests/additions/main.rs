#[path = "../internal/tempdir.rs"]
mod tempdir;

mod adminui;
mod admission;
mod allocation;
mod answers;
mod batch;
mod boot;
mod build;
mod cache;
mod cached;
mod checkpoint;
mod checks;
mod clients;
mod commit;
mod crash_recovery_limits;
mod entity_lock;
mod hook;
mod http_hook;
mod limits;
mod page_sync;
mod pages;
mod ready;
mod restore;
mod schema;
mod segments;
mod smooth_writes;
mod stopped_checkpoints;
mod storage;
mod streams;
mod tcp_routing;
mod workers;
mod writes;

use elysiandb::sync::{Mutex, MutexGuard};

static SERIAL: Mutex<()> = Mutex::new(());

pub fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock()
}

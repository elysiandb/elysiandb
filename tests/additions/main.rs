#[path = "../internal/durable_test/memfs_test.rs"]
mod memfs;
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
mod entity_lock;
mod fill;
mod hook;
mod http_hook;
mod ids;
mod journal;
mod limits;
mod pages;
mod ready;
mod restore;
mod schema;
mod segments;
mod smooth_writes;
mod split_recovery;
mod storage;
mod streams;
mod tcp_routing;
mod version_header;
mod workers;
mod writes;

use elysiandb::sync::{Mutex, MutexGuard};

static SERIAL: Mutex<()> = Mutex::new(());

pub fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock()
}

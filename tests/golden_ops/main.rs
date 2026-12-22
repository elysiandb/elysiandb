#[path = "../common/mod.rs"]
mod common;
#[path = "../internal/tempdir.rs"]
mod tempdir;

mod archives;
mod backup_archives;
mod backup_ops;
mod cli;
mod config;
mod fmt;
mod lifecycle;
mod logs;
mod metrics;
mod pty;
mod remote_client;
mod request_path;
mod tar_archives;
mod tcp;
mod tcp_listener;
mod yaml;

use elysiandb::log::{self, Options};
use elysiandb::sync::{Mutex, MutexGuard};
use std::io::{self, Write};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static LOG_STATE: Mutex<()> = Mutex::new(());

fn log_state() -> MutexGuard<'static, ()> {
    LOG_STATE.lock()
}

fn wait_for_the_next_second() {
    let second = || {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_secs()
    };
    let start = second();
    while second() == start {
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl Write for Capture {
    fn write(&mut self, p: &[u8]) -> io::Result<usize> {
        self.0.lock().extend_from_slice(p);
        Ok(p.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Capture {
    fn peek(&self) -> String {
        String::from_utf8(self.0.lock().clone()).expect("log output is UTF-8")
    }

    fn take(&self) -> String {
        let bytes = std::mem::take(&mut *self.0.lock());
        String::from_utf8(bytes).expect("log output is UTF-8")
    }
}

struct Restore;

impl Drop for Restore {
    fn drop(&mut self) {
        log::set_output(None, false);
        let _ = log::configure(&Options::default());
    }
}

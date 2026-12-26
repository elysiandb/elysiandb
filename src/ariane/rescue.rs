use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use crate::durable::find_errno;
use crate::gocompat::errors::BoxError;
use crate::journal::Outbox;
use crate::sync::{Mutex, spawn_with_stack};

use super::engine::{Engine, Error};
use super::later::Unsynced;
use super::tx::{FAILED_WRITE_WAIT, RETRY_FIRST, RETRY_MAX};

const RESCUE_STACK_SIZE: usize = 1 << 20;

struct Stranded {
    write: Unsynced,
    deadline: Instant,
    tried: bool,
    full: bool,
    to: Arc<dyn Outbox>,
    id: u64,
}

struct Rescue {
    running: bool,
    stranded: Vec<Stranded>,
}

static RESCUE: Mutex<Rescue> = Mutex::new(Rescue {
    running: false,
    stranded: Vec::new(),
});

impl Unsynced {
    pub(crate) fn rescue(&self, id: u64, to: Arc<dyn Outbox>, err: &BoxError) {
        self.engine.log_write_failure(err);
        let mut rescue = RESCUE.lock();
        rescue.stranded.push(Stranded {
            write: self.share(),
            deadline: Instant::now() + FAILED_WRITE_WAIT,
            tried: false,
            full: find_errno(err.as_ref(), libc::ENOSPC),
            to,
            id,
        });
        if std::mem::replace(&mut rescue.running, true) {
            return;
        }
        drop(rescue);
        if spawn_with_stack("write-rescue", RESCUE_STACK_SIZE, run).is_err() {
            run();
        }
    }
}

fn run() {
    let mut delay = RETRY_FIRST;
    loop {
        std::thread::sleep(delay);
        delay = (delay * 2).min(RETRY_MAX);

        let stranded = std::mem::take(&mut RESCUE.lock().stranded);
        if stranded.iter().any(|entry| !entry.tried) {
            delay = RETRY_FIRST;
        }
        let kept = retry(stranded);

        let mut rescue = RESCUE.lock();
        rescue.stranded.extend(kept);
        if rescue.stranded.is_empty() {
            rescue.running = false;
            return;
        }
    }
}

fn retry(stranded: Vec<Stranded>) -> Vec<Stranded> {
    let mut flushed: Vec<(Arc<Engine>, Option<bool>)> = Vec::new();
    let mut kept = Vec::new();
    for mut entry in stranded {
        let engine = entry.write.engine.clone();
        let closed = engine.closed.load(Ordering::SeqCst);
        if !closed {
            let full = match flushed
                .iter()
                .find(|(known, _)| Arc::ptr_eq(known, &engine))
            {
                Some((_, full)) => *full,
                None => {
                    let full = engine
                        .journal()
                        .flush()
                        .err()
                        .map(|err| find_errno(err.as_ref(), libc::ENOSPC));
                    flushed.push((engine.clone(), full));
                    full
                }
            };
            entry.full = full.unwrap_or(entry.full);
        }

        let verdict = if entry.write.ticket.durable() {
            Ok(())
        } else if closed {
            Err(Box::new(Error::Closed) as BoxError)
        } else if entry.tried && Instant::now() >= entry.deadline {
            Err(engine.refuse(if entry.full {
                Error::DiskFull
            } else {
                Error::WriteFailed
            }))
        } else {
            entry.tried = true;
            kept.push(entry);
            continue;
        };
        entry.to.conclude(entry.id, verdict);
    }

    kept
}

use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use crate::journal::{Mode, Outbox, Ticket, Verdict};

use super::engine::Engine;

pub(crate) const PARK_IN_WRITE_MODE: bool = false;
const UNWRITTEN_LIMIT: u64 = 16 << 20;
const BRAKE_PARK_LIMIT: Duration = Duration::from_millis(10);

pub(crate) struct Unsynced {
    pub(super) engine: Arc<Engine>,
    pub(super) ticket: Ticket,
    start: u64,
    until: Option<Instant>,
}

struct Scope {
    engine: Arc<Engine>,
    unsynced: Option<Unsynced>,
}

thread_local! {
    static SCOPE: RefCell<Option<Scope>> = const { RefCell::new(None) };
}

struct Leave;

impl Drop for Leave {
    fn drop(&mut self) {
        SCOPE.set(None);
    }
}

pub(crate) fn collect<T>(engine: Arc<Engine>, f: impl FnOnce() -> T) -> (T, Option<Unsynced>) {
    SCOPE.set(Some(Scope {
        engine,
        unsynced: None,
    }));
    let _leave = Leave;
    let out = f();
    (out, SCOPE.take().and_then(|scope| scope.unsynced))
}

pub(crate) fn has_unsynced() -> bool {
    SCOPE.with_borrow(|scope| scope.as_ref().is_some_and(|s| s.unsynced.is_some()))
}

fn parks(mode: Mode) -> bool {
    match mode {
        Mode::Sync => true,
        Mode::Write => PARK_IN_WRITE_MODE,
        Mode::Background => false,
    }
}

impl Engine {
    pub(super) fn put_off(&self, ticket: &Ticket, until: Option<Instant>) -> bool {
        if !ticket.mode().is_some_and(parks) || self.closed.load(Ordering::SeqCst) {
            return false;
        }

        SCOPE.with_borrow_mut(|scope| {
            let Some(scope) = scope else {
                return false;
            };
            let long_brake = until.is_some_and(|until| {
                until.saturating_duration_since(Instant::now()) > BRAKE_PARK_LIMIT
            });
            if long_brake || !std::ptr::eq(self, Arc::as_ptr(&scope.engine)) {
                return false;
            }
            let Some((unwritten, start)) = ticket.pending() else {
                return false;
            };
            if unwritten > UNWRITTEN_LIMIT {
                return false;
            }

            let engine = scope.engine.clone();
            match &mut scope.unsynced {
                Some(known) if known.ticket.same_journal(ticket) => {
                    known.ticket.raise(ticket);
                    known.until = known.until.max(until);
                }
                Some(_) => return false,
                slot => {
                    *slot = Some(Unsynced {
                        engine,
                        ticket: ticket.clone(),
                        start,
                        until,
                    });
                }
            }

            true
        })
    }
}

impl Unsynced {
    pub(crate) fn share(&self) -> Unsynced {
        Unsynced {
            engine: self.engine.clone(),
            ticket: self.ticket.clone(),
            start: self.start,
            until: self.until,
        }
    }

    pub(crate) fn settled(&self) -> bool {
        self.ticket.settled(self.start)
    }

    pub(crate) fn watch(&self, id: u64, to: Arc<dyn Outbox>) -> Option<Verdict> {
        self.ticket.watch(self.start, id, to)
    }

    pub(crate) fn until(&self) -> Option<Instant> {
        self.until
    }

    pub(crate) fn wait(&self) -> Verdict {
        self.engine.wait_here(&self.ticket)?;
        if let Some(until) = self.until {
            self.engine.bell.wait_until(until);
        }

        Ok(())
    }
}

use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use crate::journal::{Mode, Outbox, Ticket, Verdict};

use super::engine::Engine;

const UNWRITTEN_LIMIT: u64 = 16 << 20;
const BRAKE_PARK_LIMIT: Duration = Duration::from_millis(10);
const BRAKE_WAIT_LIMIT: Duration = Duration::from_secs(1);

pub(crate) struct Unsynced {
    pub(super) engine: Arc<Engine>,
    pub(super) ticket: Ticket,
    first: Ticket,
    after_stored: bool,
    start: u64,
    until: Option<Instant>,
    own: Option<Instant>,
}

struct Scope {
    engine: Arc<Engine>,
    unsynced: Option<Unsynced>,
    stored: bool,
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
        stored: false,
    }));
    let _leave = Leave;
    let out = f();
    let unsynced = SCOPE.take().and_then(|scope| {
        let after_stored = scope.stored;
        scope.unsynced.map(|write| Unsynced {
            after_stored,
            ..write
        })
    });
    (out, unsynced)
}

pub(super) fn note_stored() {
    SCOPE.with_borrow_mut(|scope| {
        if let Some(scope) = scope {
            scope.stored = true;
        }
    });
}

pub(crate) fn has_unsynced() -> bool {
    SCOPE.with_borrow(|scope| scope.as_ref().is_some_and(|s| s.unsynced.is_some()))
}

fn next_turn(turn: Option<Instant>, now: Instant, pause: Duration) -> (Instant, Instant) {
    let next = turn.map_or(now, |turn| turn.max(now)) + pause / 4;
    (next, next.max(now + pause))
}

impl Engine {
    fn take_brake_turn(&self, pause: Duration) -> Option<Instant> {
        let mut turn = self.brake_turn.lock();
        let now = Instant::now();
        let (next, release) = next_turn(*turn, now, pause);
        if release.saturating_duration_since(now) > BRAKE_WAIT_LIMIT {
            return None;
        }
        *turn = Some(next);
        Some(release)
    }

    pub(super) fn put_off(&self, ticket: &Ticket, until: Option<Instant>) -> bool {
        let waits = ticket.mode().is_some_and(|mode| mode != Mode::Background);
        if !waits || self.closed.load(Ordering::SeqCst) {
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
            let own = until;
            let until = match until {
                Some(until) => {
                    let pause = until.saturating_duration_since(Instant::now());
                    let Some(turn) = self.take_brake_turn(pause) else {
                        return false;
                    };
                    Some(turn)
                }
                None => None,
            };

            let engine = scope.engine.clone();
            match &mut scope.unsynced {
                Some(known) if known.ticket.same_journal(ticket) => {
                    known.ticket.raise(ticket);
                    known.until = known.until.max(until);
                    known.own = known.own.max(own);
                }
                Some(_) => return false,
                slot => {
                    *slot = Some(Unsynced {
                        engine,
                        ticket: ticket.clone(),
                        first: ticket.clone(),
                        after_stored: false,
                        start,
                        until,
                        own,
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
            first: self.first.clone(),
            after_stored: self.after_stored,
            start: self.start,
            until: self.until,
            own: self.own,
        }
    }

    pub(crate) fn first_is_durable(&self) -> bool {
        self.after_stored || self.first.durable()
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
        if let Some(own) = self.own {
            self.engine.bell.wait_until(own);
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_braked_writes_wait_their_own_pause_then_take_turns() {
        let start = Instant::now();
        let pause = Duration::from_millis(2);
        let mut turn = None;
        for write in 1..=200u32 {
            let (next, release) = next_turn(turn, start, pause);
            let expected = start + pause.max(pause / 4 * write);
            assert_eq!(
                release, expected,
                "write {write} of one, four or more writers"
            );
            turn = Some(next);
        }
        assert_eq!(turn, Some(start + Duration::from_millis(100)));

        let later = start + Duration::from_secs(10);
        assert_eq!(
            next_turn(turn, later, pause),
            (later + pause / 4, later + pause)
        );

        let slight = Duration::from_micros(1);
        let mut turn = None;
        let mut released = later;
        for _ in 0..200 {
            let (next, release) = next_turn(turn, later, slight);
            (turn, released) = (Some(next), release);
        }
        assert_eq!(released, later + Duration::from_micros(50));
    }
}

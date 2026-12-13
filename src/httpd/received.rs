use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

pub(crate) const MAX_RECEIVED_BYTES: usize = 256 << 20;

#[derive(Default)]
pub(crate) struct Received {
    bytes: AtomicUsize,
    led: AtomicBool,
}

impl Received {
    pub(crate) fn bytes(&self) -> usize {
        self.bytes.load(Ordering::Relaxed)
    }

    pub(crate) fn led(&self) -> bool {
        self.led.load(Ordering::Acquire)
    }

    fn change(&self, before: usize, after: usize) {
        if before == after {
            return;
        }
        let _ = self
            .bytes
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |bytes| {
                Some(if after > before {
                    bytes.saturating_add(after - before)
                } else {
                    bytes.saturating_sub(before - after)
                })
            });
    }
}

pub(crate) struct ReceivedHold {
    total: Arc<Received>,
    n: usize,
    leads: bool,
}

impl ReceivedHold {
    pub(crate) fn new(total: Arc<Received>) -> ReceivedHold {
        ReceivedHold {
            total,
            n: 0,
            leads: false,
        }
    }

    pub(crate) fn resize(&mut self, n: usize) {
        let before = std::mem::replace(&mut self.n, n);
        if !self.leads {
            self.total.change(before, n);
        }
    }

    pub(crate) fn lead(&mut self) {
        if !self.leads && !self.total.led.swap(true, Ordering::AcqRel) {
            self.leads = true;
            self.total.change(self.n, 0);
        }
    }

    pub(crate) fn leads(&self) -> bool {
        self.leads
    }
}

impl Drop for ReceivedHold {
    fn drop(&mut self) {
        if self.leads {
            self.total.led.store(false, Ordering::Release);
        } else {
            self.total.change(self.n, 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_the_limit_is_256_mib() {
        assert_eq!(MAX_RECEIVED_BYTES, 268_435_456);
    }

    #[test]
    fn test_the_total_follows_every_hold_and_returns_to_zero() {
        let total = Arc::new(Received::default());
        let mut a = ReceivedHold::new(total.clone());
        let mut b = ReceivedHold::new(total.clone());

        a.resize(100);
        b.resize(30);
        assert_eq!(total.bytes(), 130);
        a.resize(40);
        assert_eq!(total.bytes(), 70);
        drop(a);
        assert_eq!(total.bytes(), 30);
        drop(b);
        assert_eq!(total.bytes(), 0);
    }

    #[test]
    fn test_the_leading_hold_is_left_out_of_the_total() {
        let total = Arc::new(Received::default());
        let mut a = ReceivedHold::new(total.clone());
        let mut b = ReceivedHold::new(total.clone());
        a.resize(100);
        b.resize(30);

        a.lead();
        assert_eq!(total.bytes(), 30);
        a.resize(500);
        b.lead();
        assert_eq!(total.bytes(), 30);
        a.resize(10);
        assert_eq!(total.bytes(), 30);
        drop(a);
        assert_eq!(total.bytes(), 30);
        drop(b);
        assert_eq!(total.bytes(), 0);
    }

    #[test]
    fn test_the_total_never_wraps() {
        let total = Arc::new(Received::default());
        let mut hold = ReceivedHold::new(total.clone());
        hold.resize(100);
        total.bytes.store(10, Ordering::Relaxed);
        drop(hold);
        assert_eq!(total.bytes(), 0);

        total.bytes.store(usize::MAX - 1, Ordering::Relaxed);
        let mut hold = ReceivedHold::new(total.clone());
        hold.resize(100);
        assert_eq!(total.bytes(), usize::MAX);
    }

    #[test]
    fn test_one_hold_leads_at_a_time_until_it_is_dropped() {
        let total = Arc::new(Received::default());
        let mut a = ReceivedHold::new(total.clone());
        let mut b = ReceivedHold::new(total.clone());

        a.lead();
        a.lead();
        b.lead();
        assert!(a.leads());
        assert!(!b.leads());

        drop(b);
        assert!(total.led());
        drop(a);
        assert!(!total.led());

        let mut c = ReceivedHold::new(total.clone());
        c.lead();
        assert!(c.leads());
    }
}

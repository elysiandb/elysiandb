use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use crate::ariane::{Unreadable, shown_name};
use crate::crypto::sha256;
use crate::kv;
use crate::log;
use crate::sync::Mutex;

use super::storage::API_LOG;

const WINDOW: Duration = Duration::from_secs(60);
const TRACKED: usize = 1000;

#[derive(Debug, PartialEq, Eq)]
pub enum Report {
    Document { suppressed: u64 },
    Crowded { count: u64 },
    Silent,
}

#[derive(Default)]
pub struct UnreadableReports {
    seen: BTreeMap<[u8; 32], (Instant, u64)>,
    crowded: Option<(Instant, u64)>,
}

impl UnreadableReports {
    pub const fn new() -> UnreadableReports {
        UnreadableReports {
            seen: BTreeMap::new(),
            crowded: None,
        }
    }

    pub fn note(&mut self, now: Instant, entity: &[u8], id: &[u8]) -> Report {
        let mut name = Vec::with_capacity(entity.len() + 1 + id.len());
        name.extend_from_slice(entity);
        name.push(0);
        name.extend_from_slice(id);
        let key = sha256::sum256(&name);

        if let Some((last, suppressed)) = self.seen.get_mut(&key) {
            if now.duration_since(*last) < WINDOW {
                *suppressed += 1;
                return Report::Silent;
            }
            let held = *suppressed;
            *last = now;
            *suppressed = 0;
            return Report::Document { suppressed: held };
        }

        if self.seen.len() >= TRACKED {
            self.seen
                .retain(|_, (last, _)| now.duration_since(*last) < WINDOW);
        }
        if self.seen.len() < TRACKED {
            self.seen.insert(key, (now, 0));
            return Report::Document { suppressed: 0 };
        }

        match &mut self.crowded {
            Some((last, count)) if now.duration_since(*last) < WINDOW => {
                *count += 1;
                Report::Silent
            }
            Some((last, count)) => {
                let held = *count + 1;
                *last = now;
                *count = 0;
                Report::Crowded { count: held }
            }
            None => {
                self.crowded = Some((now, 0));
                Report::Crowded { count: 1 }
            }
        }
    }
}

static REPORTS: Mutex<UnreadableReports> = Mutex::new(UnreadableReports::new());

#[doc(hidden)]
pub fn forget_unreadable_reports() {
    *REPORTS.lock() = UnreadableReports::new();
}

pub fn report_unreadable(document: &Unreadable) {
    let report = REPORTS
        .lock()
        .note(Instant::now(), document.entity(), document.id());
    match report {
        Report::Silent => {}
        Report::Crowded { count } => API_LOG.error(
            "more stored documents cannot be read",
            kv!["count" => count],
        ),
        Report::Document { suppressed: 0 } => API_LOG.error(
            "a stored document cannot be read",
            kv![
                "entity" => shown_name(document.entity()),
                "id" => shown_name(document.id()),
                "err" => log::display(&document.cause()),
            ],
        ),
        Report::Document { suppressed } => API_LOG.error(
            "a stored document cannot be read",
            kv![
                "entity" => shown_name(document.entity()),
                "id" => shown_name(document.id()),
                "err" => log::display(&document.cause()),
                "suppressed" => suppressed,
            ],
        ),
    }
}

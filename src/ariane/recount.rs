use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::thread::JoinHandle;
use std::time::Instant;

use crate::durable::PageStore;
use crate::gocompat::errors::BoxError;
use crate::log;
use crate::pagetree::Ref;
use crate::sync::{Mutex, spawn};

use super::checkpoint::{Manifest, PageRoot};
use super::engine::{ENGINE_LOG, Engine, panic_text};
use super::entity::{add_live, decode_slot_value};

const EXACT: u8 = 0;
const COUNTING: u8 = 1;
const COUNTED: u8 = 2;
const UNCOUNTED: u8 = 3;

#[derive(Default)]
pub(crate) struct Recount {
    state: AtomicU8,
    plan: Mutex<Option<Plan>>,
}

impl Recount {
    pub(crate) fn exact(&self) -> bool {
        matches!(self.state.load(Ordering::SeqCst), EXACT | COUNTED)
    }

    pub(crate) fn counted(&self) -> bool {
        self.state.load(Ordering::SeqCst) == COUNTED
    }

    fn set(&self, state: u8) {
        self.state.store(state, Ordering::SeqCst);
    }
}

struct Plan {
    roots: Vec<PageRoot>,
    _hold: Hold,
}

struct Hold(Arc<PageStore>);

impl Drop for Hold {
    fn drop(&mut self) {
        self.0.release();
    }
}

impl Engine {
    pub(crate) fn plan_recount(&self, m: &Manifest) {
        if !m.version.is_empty() {
            return;
        }

        if !self.opts.background {
            self.recount.set(UNCOUNTED);
            return;
        }

        self.pages.hold();
        *self.recount.plan.lock() = Some(Plan {
            roots: m.entities.iter().map(|me| me.slots.clone()).collect(),
            _hold: Hold(self.pages.clone()),
        });
        self.recount.set(COUNTING);
    }

    pub(crate) fn start_recount(&self) -> Option<JoinHandle<()>> {
        let plan = self.recount.plan.lock().take()?;
        let e = self.arc();

        Some(spawn("recount", move || e.recount_live(plan)))
    }

    fn recount_live(&self, plan: Plan) {
        let began = Instant::now();
        ENGINE_LOG.info(
            "counting the data held by the log, no log segment is removed until it is done",
            crate::kv!["entities" => plan.roots.len()],
        );

        let outcome = catch_unwind(AssertUnwindSafe(|| self.count_slots(&plan.roots)));
        let failure = match outcome {
            Ok(Ok(Some(live))) => {
                let ck = self.ckpt.lock();
                self.live.reset(&live);
                self.recount.set(COUNTED);
                drop(ck);
                ENGINE_LOG.info(
                    "the data held by the log is counted",
                    crate::kv!["duration_ms" => log::since(began)],
                );
                return;
            }
            Ok(Ok(None)) => return,
            Ok(Err(err)) => err.to_string(),
            Err(payload) => panic_text(payload.as_ref()),
        };

        self.recount.set(UNCOUNTED);
        ENGINE_LOG.error(
            "cannot count the data held by the log: no log segment is removed or compacted, so the log keeps growing, and the indexes are built again at each start. Before you stop or restart the server, make a backup with `elysiandb backup --url <address of this server>` (see Backup and Restore for the login options): it keeps the archive only if it is complete. Then stop the server, keep a copy of the data folder, and run `elysiandb repair-log --check`. If it finds no damage, start the server again. Otherwise, restore the backup you just made if it succeeded, or else the most recent backup that completed successfully, into an empty folder.",
            crate::kv!["err" => failure],
        );
    }

    fn count_slots(&self, roots: &[PageRoot]) -> Result<Option<BTreeMap<u32, i64>>, BoxError> {
        let mut live: BTreeMap<u32, i64> = BTreeMap::new();
        let mut pages: Vec<Arc<Ref>> = roots
            .iter()
            .filter(|r| r.id != 0)
            .map(|r| Ref::stored(r.id, r.size))
            .collect();

        while let Some(r) = pages.pop() {
            if self.closed.load(Ordering::SeqCst) {
                return Ok(None);
            }

            let page = self.pages.peek(&r)?;
            if !page.leaf() {
                pages.extend(page.kids().iter().cloned());
                continue;
            }
            for i in 0..page.len() {
                let loc = decode_slot_value(0, page.val(i)).loc;
                add_live(&mut live, loc.segment, i64::from(loc.length));
            }
        }

        Ok(Some(live))
    }
}

use std::sync::Arc;

use crate::gocompat::errors::BoxError;

pub(crate) type Verdict = Result<(), BoxError>;

type Settled = (u64, Verdict);

pub(crate) trait Outbox: Send + Sync {
    fn deliver(&self, news: Vec<(u64, Verdict)>);
    fn conclude(&self, id: u64, verdict: Verdict);
}

pub(super) struct Watch {
    pub(super) start: u64,
    pub(super) to: Arc<dyn Outbox>,
}

#[derive(Default)]
#[must_use]
pub(super) struct Notices(Vec<(Arc<dyn Outbox>, Vec<Settled>)>);

impl Notices {
    pub(super) fn add(&mut self, to: Arc<dyn Outbox>, id: u64, verdict: Verdict) {
        match self.0.iter_mut().find(|(known, _)| Arc::ptr_eq(known, &to)) {
            Some((_, news)) => news.push((id, verdict)),
            None => self.0.push((to, vec![(id, verdict)])),
        }
    }

    pub(super) fn deliver(self) {
        for (to, news) in self.0 {
            to.deliver(news);
        }
    }
}

use std::time::Instant;

use crate::ariane::{Engine, PageKind, PageRead};
use crate::durable::{PAGES_FOLDER, page_segment_name};
use crate::engine;
use crate::globals::{RED, RESET};

use super::repair_log::{PROGRESS_EVERY, Sink, printable};

const NAMED_PAGES: usize = 20;
const OLD_BACKUP: &str =
    "Keep a copy of the data folder first. Restore a backup made before the damage.";

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Start {
    Served,
    AtRisk,
    Stopped,
}

struct Damage {
    start: Start,
    documents: usize,
    ids: usize,
    index: usize,
}

impl Damage {
    fn pages(&self) -> usize {
        self.documents + self.ids + self.index
    }

    fn add(&mut self, read: &PageRead<'_>, preloads: bool) {
        let count = match read.kind {
            PageKind::Documents => &mut self.documents,
            PageKind::Ids => &mut self.ids,
            PageKind::Index => &mut self.index,
        };
        *count += 1;

        let start = match read.kind {
            PageKind::Documents if preloads => Start::Stopped,
            _ if engine::is_core_entity_type(read.entity) => Start::AtRisk,
            _ => Start::Served,
        };
        self.start = self.start.max(start);
    }

    fn summary(&self, every_page_seen: bool) -> String {
        let kinds: Vec<String> = [
            (self.documents, PageKind::Documents),
            (self.ids, PageKind::Ids),
            (self.index, PageKind::Index),
        ]
        .into_iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, kind)| format!("{n} of {}", kind_name(kind)))
        .collect();
        format!(
            "{}{} cannot be read: {}.\n",
            if every_page_seen { "" } else { "At least " },
            pages(self.pages()),
            kinds.join(", ")
        )
    }

    fn rebuilt_by_a_backup(&self) -> bool {
        self.start == Start::Served && self.documents == 0
    }
}

fn kind_name(kind: PageKind) -> &'static str {
    match kind {
        PageKind::Documents => "documents",
        PageKind::Ids => "ids",
        PageKind::Index => "index",
    }
}

fn pages(n: usize) -> String {
    format!("{n} page{}", if n == 1 { "" } else { "s" })
}

fn megabytes(bytes: i64) -> i64 {
    (bytes + (1 << 20) - 1) >> 20
}

fn damaged_line(read: &PageRead<'_>, cause: &str) -> String {
    let id = (u64::from(read.segment) << 32) | read.offset as u64;
    let cause = cause
        .strip_prefix(&format!("page {id:x}: "))
        .unwrap_or(cause);
    format!(
        "Page of entity {} ({}) cannot be read: {PAGES_FOLDER}/{}, offset {}: {}.\n",
        printable(read.entity),
        kind_name(read.kind),
        page_segment_name(read.segment),
        read.offset,
        printable(cause.as_bytes())
    )
}

fn read_every_page(e: &Engine, out: &Sink) -> Option<Damage> {
    out(format!(
        "Reading the data pages, at most {} MB.\n",
        megabytes(e.page_file_bytes())
    )
    .as_bytes());

    let preloads = e.preloads_documents();
    let mut damage = Damage {
        start: Start::Served,
        documents: 0,
        ids: 0,
        index: 0,
    };
    let (mut read_pages, mut read_bytes) = (0usize, 0i64);
    let mut noted = Instant::now();
    let every_page_seen = e.read_pages(|read| {
        match &read.page {
            Ok(_) => {
                read_pages += 1;
                read_bytes += read.bytes;
            }
            Err(err) => {
                damage.add(&read, preloads);
                if damage.pages() <= NAMED_PAGES {
                    out(damaged_line(&read, &err.to_string()).as_bytes());
                }
            }
        }
        if noted.elapsed() >= PROGRESS_EVERY {
            noted = Instant::now();
            out(format!(
                "  {} read, {} MB\n",
                pages(read_pages),
                megabytes(read_bytes)
            )
            .as_bytes());
        }
    });

    if damage.pages() == 0 {
        out(format!(
            "Every data page can be read: {}, {} MB.\n",
            pages(read_pages),
            megabytes(read_bytes)
        )
        .as_bytes());
        return None;
    }

    if damage.pages() > NAMED_PAGES {
        let more = damage.pages() - NAMED_PAGES;
        let plural = if more == 1 { "" } else { "s" };
        out(format!("… and {more} more page{plural}.\n").as_bytes());
    }
    out(damage.summary(every_page_seen).as_bytes());
    Some(damage)
}

pub(super) fn check_pages(e: &Engine, out: &Sink) -> bool {
    let Some(damage) = read_every_page(e, out) else {
        return true;
    };

    out(match damage.start {
        Start::Stopped => b"The server stops at the start because of these pages.\n".as_slice(),
        Start::AtRisk => b"The server can stop at the start because of these pages.\n",
        Start::Served => {
            b"The server starts, but requests that read these pages are answered `500`.\n"
        }
    });
    if damage.rebuilt_by_a_backup() {
        out(b"Every document page can be read. Keep a copy of the data folder first. Make a backup with `elysiandb backup`. Before restoring it, check that each entity has as many documents in the backup as in the database. Restoring it rebuilds the damaged pages.\n");
    } else {
        out(format!("{OLD_BACKUP}\n").as_bytes());
    }

    false
}

pub(super) fn pages_let_the_server_start(e: &Engine, out: &Sink) -> bool {
    let Some(damage) = read_every_page(e, out) else {
        return true;
    };

    let refusal = match damage.start {
        Start::Served => {
            out(b"Skipping the batch does not repair these pages. The server starts, but requests that read them are answered `500`.\n");
            return true;
        }
        Start::AtRisk => {
            "Skipping the batch may not let the server start: these pages can stop it."
        }
        Start::Stopped => "Skipping the batch would not let the server start: these pages stop it.",
    };
    out(format!("{RED}{refusal} Nothing was changed. {OLD_BACKUP}{RESET}\n").as_bytes());

    false
}

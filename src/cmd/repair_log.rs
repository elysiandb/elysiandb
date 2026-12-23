use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::io::{BufRead, BufReader, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::ariane::{self, Engine, LOG_FOLDER, ReplayEvent, ReplayStep};
use crate::backup;
use crate::boot;
use crate::durable::{self, Fs, filepath};
use crate::globals::{self, RED, RESET};
use crate::gocompat::errors::BoxError;
use crate::gocompat::strings::trim_space;
use crate::journal::{self, BatchAt, ReadOnlyFs, Record, ReplayStats, SkippedBatch, lsn_range};
use crate::storage;
use crate::sync::Mutex;

use super::cmd::{
    REPAIR_LOG_COMMAND, command_args, exit, os_args, print, printf, with_stdin, write_fd,
};
use super::repair_pages::{check_pages, pages_let_the_server_start};

mod accept_loss;

pub use accept_loss::accept_loss;

pub type Sink = Arc<dyn Fn(&[u8]) + Send + Sync>;

const CHECK_WORKER_ENV: &str = "ELYSIANDB_REPAIR_LOG_CHECK";
const MARK: &[u8] = b"\x1erepair-log ";
const MARK_BATCH: &[u8] = b"batch ";
const MARK_END: &[u8] = b"end";
pub(super) const PROGRESS_EVERY: Duration = Duration::from_secs(5);

pub const EXIT_DONE: i32 = 0;
pub const EXIT_ERROR: i32 = 1;
pub const EXIT_LOCKED: i32 = 2;
pub const EXIT_FAILING_BATCH: i32 = 3;
pub const EXIT_REFUSED: i32 = 4;

fn usage() -> String {
    format!(
        "usage: elysiandb {REPAIR_LOG_COMMAND} --check | --lsn <first>-<last> [--lsn <first>-<last> ...] | --accept-loss\n"
    )
}

enum Request {
    Check,
    Skip(Vec<(u64, u64)>),
    Accept,
}

fn parse_range(text: &[u8]) -> Option<(u64, u64)> {
    let text = std::str::from_utf8(text).ok()?;
    let (first, last) = text.split_once('-')?;
    let all_digits = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
    if !all_digits(first) || !all_digits(last) {
        return None;
    }
    let first: u64 = first.parse().ok()?;
    let last: u64 = last.parse().ok()?;
    (first <= last).then_some((first, last))
}

fn parse_request<S: AsRef<[u8]>>(args: &[S]) -> Option<Request> {
    if args.len() == 1 && args[0].as_ref() == b"--check" {
        return Some(Request::Check);
    }
    if args.len() == 1 && args[0].as_ref() == b"--accept-loss" {
        return Some(Request::Accept);
    }

    let mut ranges = BTreeSet::new();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if arg.as_ref() != b"--lsn" {
            return None;
        }
        ranges.insert(parse_range(it.next()?.as_ref())?);
    }

    (!ranges.is_empty()).then(|| Request::Skip(ranges.into_iter().collect()))
}

pub fn is_check_worker() -> bool {
    std::env::var_os(CHECK_WORKER_ENV).is_some()
}

pub fn repair_log() {
    if is_check_worker() {
        exit(run_check_worker());
        return;
    }

    let args = command_args();
    exit(run_repair_log(&args));
}

pub fn run_repair_log<S: AsRef<[u8]>>(args: &[S]) -> i32 {
    let Some(request) = parse_request(args) else {
        printf(usage());
        return EXIT_ERROR;
    };

    match backup::restore_mark() {
        Ok(false) => {}
        Ok(true) => {
            printf(
                "A restore was interrupted, run `elysiandb restore` again before repairing the data folder.\n",
            );
            return EXIT_ERROR;
        }
        Err(err) => {
            printf(format!("{err}\n"));
            return EXIT_ERROR;
        }
    }

    match request {
        Request::Check => start_check(),
        request => {
            let Some(cfg) = globals::config() else {
                printf("The configuration is not set.\n");
                return EXIT_ERROR;
            };
            boot::apply_memory_limit();
            let opts = storage::options(&cfg, storage::MODE_SERVER);
            let out: Sink = Arc::new(|b: &[u8]| printf(b));
            with_stdin(|input| match request {
                Request::Skip(ranges) => skip_batches(opts, &ranges, input, out),
                _ => accept_loss(opts, input, out),
            })
        }
    }
}

fn start_check() -> i32 {
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(err) => {
            printf(format!("{RED}Cannot start the check: {err}{RESET}\n"));
            return EXIT_ERROR;
        }
    };

    let mut cmd = Command::new(exe);
    for arg in os_args().iter().skip(1) {
        cmd.arg(OsStr::from_bytes(arg));
    }
    cmd.env(CHECK_WORKER_ENV, "1");

    supervise(cmd)
}

#[derive(Clone, Copy)]
struct Announced {
    first: u64,
    last: u64,
    segment: u64,
    offset: u64,
    records: u64,
    bytes: u64,
}

fn parse_announce(text: &[u8]) -> Option<Announced> {
    let text = std::str::from_utf8(text).ok()?;
    let mut fields = text.split_ascii_whitespace().map(str::parse::<u64>);
    let mut next = || fields.next()?.ok();
    Some(Announced {
        first: next()?,
        last: next()?,
        segment: next()?,
        offset: next()?,
        records: next()?,
        bytes: next()?,
    })
}

#[doc(hidden)]
pub fn supervise(mut cmd: Command) -> i32 {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            printf(format!("{RED}Cannot start the check: {err}{RESET}\n"));
            return EXIT_ERROR;
        }
    };

    let mut current: Option<Announced> = None;
    if let Some(out) = child.stdout.take() {
        let mut reader = BufReader::new(out);
        let mut line = Vec::new();
        loop {
            line.clear();
            match reader.read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }

            let Some(rest) = line.strip_prefix(MARK) else {
                print(&line);
                continue;
            };
            let rest = rest.strip_suffix(b"\n").unwrap_or(rest);
            if let Some(batch) = rest.strip_prefix(MARK_BATCH) {
                current = parse_announce(batch);
            } else if rest == MARK_END {
                current = None;
            }
        }
    }

    let status = match child.wait() {
        Ok(status) => status,
        Err(err) => {
            printf(format!("{RED}Cannot follow the check: {err}{RESET}\n"));
            return EXIT_ERROR;
        }
    };

    if let Some(code) = status.code() {
        return code;
    }

    let signal = status.signal().unwrap_or_default();
    match current {
        Some(b) => {
            printf(format!(
                "The check stopped (signal {signal}) while applying batch lsn {} to {} (segment {}, offset {}, {} records, {} bytes).\n",
                b.first, b.last, b.segment, b.offset, b.records, b.bytes
            ));
            printf(skip_hint(b.first, b.last));
            EXIT_FAILING_BATCH
        }
        None => {
            printf(format!(
                "{RED}The check stopped (signal {signal}) outside the replay of a batch, for example while reading the log: no batch is named, because the check cannot tell which one is the cause. Run the check again; if memory ran out, give it more memory.{RESET}\n"
            ));
            EXIT_ERROR
        }
    }
}

fn skip_hint(first: u64, last: u64) -> String {
    format!("To skip it: elysiandb {REPAIR_LOG_COMMAND} --lsn {first}-{last}\n")
}

fn run_check_worker() -> i32 {
    let out: Sink = Arc::new(|b: &[u8]| write_fd(libc::STDOUT_FILENO, b));
    let Some(cfg) = globals::config() else {
        out(b"The configuration is not set.\n");
        return EXIT_ERROR;
    };

    boot::apply_memory_limit();
    check_worker(storage::options(&cfg, storage::MODE_SERVER), out)
}

struct Failure {
    first: u64,
    last: u64,
    segment: u32,
    offset: u32,
    records: usize,
    entities: String,
    cause: String,
}

struct Target {
    batch: SkippedBatch,
    records: usize,
    entities: String,
}

struct Watch {
    range: (u64, u64),
    action: &'static str,
    reset_open: bool,
    catalog_open: bool,
}

struct Conflict {
    entity: String,
    range: (u64, u64),
    action: &'static str,
}

#[derive(Default)]
struct Seen {
    failure: Option<Failure>,
    stats: Option<ReplayStats>,
    targets: Vec<Target>,
    partial: Option<((u64, u64), (u64, u64))>,
    kept: Vec<SkippedBatch>,
    recovered: Vec<(BatchAt, (u64, u64))>,
    previous_checkpoint: bool,
    watches: BTreeMap<Vec<u8>, Watch>,
    conflict: Option<Conflict>,
}

impl Seen {
    fn watch_target(&mut self, recs: &[Record], range: (u64, u64)) {
        for r in recs {
            let (reset, action) = match r.kind {
                journal::KIND_ENTITY_RESET => (true, "resets"),
                journal::KIND_ENTITY_CREATE => (false, "creates"),
                journal::KIND_ENTITY_DROP => (false, "drops"),
                _ => continue,
            };
            let w = self.watches.entry(r.entity.clone()).or_insert(Watch {
                range,
                action,
                reset_open: false,
                catalog_open: false,
            });
            if reset {
                w.reset_open = true;
            } else {
                w.catalog_open = true;
            }
        }
    }

    fn check_later(&mut self, recs: &[Record]) {
        for r in recs {
            match r.kind {
                journal::KIND_ENTITY_RESET => {
                    if let Some(w) = self.watches.get_mut(&r.entity) {
                        w.reset_open = false;
                    }
                }
                journal::KIND_ENTITY_CREATE | journal::KIND_ENTITY_DROP => {
                    if let Some(w) = self.watches.get_mut(&r.entity) {
                        w.catalog_open = false;
                    }
                }
                journal::KIND_DOC_PUT | journal::KIND_DOC_DELETE | journal::KIND_DOC_MOVE => {
                    if self.conflict.is_some() {
                        continue;
                    }
                    if let Some(w) = self.watches.get(&r.entity)
                        && (w.reset_open || w.catalog_open)
                    {
                        self.conflict = Some(Conflict {
                            entity: printable(&r.entity),
                            range: w.range,
                            action: w.action,
                        });
                    }
                }
                _ => {}
            }
        }
    }
}

struct DryReplay {
    opened: Result<Arc<Engine>, BoxError>,
    files: ReadOnlyFs,
    seen: Seen,
    folder: PathBuf,
}

impl DryReplay {
    fn close(&self) {
        if let Ok(e) = &self.opened {
            e.abandon();
        }
    }
}

pub(super) fn printable(text: &[u8]) -> String {
    String::from_utf8_lossy(text)
        .chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

fn entity_names(recs: &[Record]) -> String {
    let mut names: Vec<&[u8]> = Vec::new();
    for r in recs {
        if !r.entity.is_empty() && !names.contains(&r.entity.as_slice()) {
            names.push(&r.entity);
        }
    }

    names
        .iter()
        .map(|n| printable(n))
        .collect::<Vec<String>>()
        .join(",")
}

fn with_entities(entities: &str) -> String {
    if entities.is_empty() {
        return String::new();
    }

    format!(", entities {entities}")
}

fn announce(at: &BatchAt, recs: &[Record]) -> Vec<u8> {
    let (first, last) = lsn_range(recs);
    let mut line = MARK.to_vec();
    line.extend_from_slice(MARK_BATCH);
    line.extend_from_slice(
        format!(
            "{first} {last} {} {} {} {}\n",
            at.segment,
            at.offset,
            recs.len(),
            at.size
        )
        .as_bytes(),
    );
    line
}

fn end_mark() -> Vec<u8> {
    let mut line = MARK.to_vec();
    line.extend_from_slice(MARK_END);
    line.push(b'\n');
    line
}

fn dry_replay(
    mut opts: ariane::Options,
    out: &Sink,
    ranges: &[(u64, u64)],
    announcing: bool,
) -> DryReplay {
    let files = ReadOnlyFs::new(durable::or(opts.fs.take()));
    opts.fs = Some(Arc::new(files.clone()));
    opts.check_only = true;
    let folder = opts.folder.clone();

    let seen: Arc<Mutex<Seen>> = Arc::new(Mutex::new(Seen::default()));
    let progress = Mutex::new((Instant::now(), 0usize));
    let hook_out = out.clone();
    let hook_seen = seen.clone();
    let ranges = ranges.to_vec();
    opts.on_replay_batch = Some(Arc::new(move |event: ReplayEvent<'_>| {
        match event {
            ReplayEvent::Recovering { at, lsns } => {
                if ranges.contains(&lsns) {
                    return ReplayStep::Skip;
                }
                hook_seen.lock().recovered.push((*at, lsns));
            }
            ReplayEvent::Batch { at, recs } => {
                let range = lsn_range(recs);
                if ranges.contains(&range) {
                    let mut seen = hook_seen.lock();
                    seen.targets.push(Target {
                        batch: SkippedBatch::of(at, recs),
                        records: recs.len(),
                        entities: entity_names(recs),
                    });
                    seen.watch_target(recs, range);
                    return ReplayStep::Skip;
                }
                if let Some(wanted) = ranges
                    .iter()
                    .find(|(first, last)| *first <= range.1 && *last >= range.0)
                {
                    let mut seen = hook_seen.lock();
                    if seen.partial.is_none() {
                        seen.partial = Some((*wanted, range));
                    }
                    return ReplayStep::Skip;
                }
                if !ranges.is_empty() {
                    hook_seen.lock().check_later(recs);
                }
                if announcing {
                    hook_out(&announce(at, recs));
                    let mut p = progress.lock();
                    p.1 += 1;
                    if p.0.elapsed() >= PROGRESS_EVERY {
                        p.0 = Instant::now();
                        hook_out(
                            format!("  {} batches replayed, lsn {}\n", p.1, range.1).as_bytes(),
                        );
                    }
                }
            }
            ReplayEvent::Applied => {
                if announcing {
                    hook_out(&end_mark());
                }
            }
            ReplayEvent::Failed { at, recs, cause } => {
                if announcing {
                    hook_out(&end_mark());
                }
                let (first, last) = lsn_range(recs);
                hook_seen.lock().failure = Some(Failure {
                    first,
                    last,
                    segment: at.segment,
                    offset: at.offset,
                    records: recs.len(),
                    entities: entity_names(recs),
                    cause: printable(cause.as_bytes()),
                });
            }
            ReplayEvent::Skipped { at, recs } => {
                hook_seen.lock().kept.push(SkippedBatch::of(at, recs));
            }
            ReplayEvent::PreviousCheckpoint => {
                hook_seen.lock().previous_checkpoint = true;
            }
            ReplayEvent::Done { stats } => {
                hook_seen.lock().stats = Some(stats.clone());
            }
        }
        ReplayStep::Apply
    }));

    let opened = ariane::open(opts);
    let seen = std::mem::take(&mut *seen.lock());
    DryReplay {
        opened,
        files,
        seen,
        folder,
    }
}

fn refusal(r: &DryReplay, out: &Sink) -> Option<i32> {
    if let Err(err) = &r.opened
        && ariane::is_error(err.as_ref(), ariane::Error::Locked)
    {
        out(format!("{}\n", locked_line(&r.folder)).as_bytes());
        return Some(EXIT_LOCKED);
    }

    if let Some(op) = r.files.refused() {
        out(format!(
            "{RED}The replay cannot go on without writing to the data folder ({op}).{RESET}\n"
        )
        .as_bytes());
        return Some(EXIT_ERROR);
    }

    None
}

fn locked_line(folder: &Path) -> String {
    format!(
        "{RED}The data folder is used by another ElysianDB process ({}); stop it first.{RESET}",
        folder.display()
    )
}

fn caused_by<T: std::error::Error + 'static>(err: &BoxError) -> Option<&T> {
    let mut next: Option<&(dyn std::error::Error + 'static)> = Some(err.as_ref());
    while let Some(cause) = next {
        if let Some(found) = cause.downcast_ref::<T>() {
            return Some(found);
        }
        next = cause.source();
    }

    None
}

fn log_incomplete(opened: &Result<Arc<Engine>, BoxError>) -> bool {
    opened
        .as_ref()
        .is_err_and(|err| caused_by::<journal::LogIncomplete>(err).is_some())
}

fn failure_line(f: &Failure) -> String {
    format!(
        "lsn {} to {} (segment {}, offset {}, {} records{}) could not be applied: {}.\n",
        f.first,
        f.last,
        f.segment,
        f.offset,
        f.records,
        with_entities(&f.entities),
        f.cause
    )
}

#[doc(hidden)]
pub fn check_worker(opts: ariane::Options, out: Sink) -> i32 {
    out(b"Replaying the log, then reading every data page, without writing to the data folder. This can take time on a large folder.\n");
    let r = dry_replay(opts, &out, &[], true);
    let code = report_check(&r, &out);
    r.close();
    code
}

fn report_check(r: &DryReplay, out: &Sink) -> i32 {
    if let Some(code) = refusal(r, out) {
        return code;
    }

    if let Err(err) = &r.opened
        && log_incomplete(&r.opened)
    {
        out(format!("{RED}{err}{RESET}\n").as_bytes());
        return EXIT_ERROR;
    }

    if let Some(f) = &r.seen.failure {
        out(format!("Batch {}", failure_line(f)).as_bytes());
        out(skip_hint(f.first, f.last).as_bytes());
        return EXIT_FAILING_BATCH;
    }

    if let Err(err) = &r.opened {
        out(format!("{RED}The check failed: {err}{RESET}\n").as_bytes());
        return EXIT_ERROR;
    }

    let Some(stats) = &r.seen.stats else {
        out(format!("{RED}The check failed: the log was not replayed.{RESET}\n").as_bytes());
        return EXIT_ERROR;
    };

    if r.seen.previous_checkpoint {
        out(b"The last checkpoint is missing or damaged: the start replays the log from the previous one.\n");
    }
    let unreadable = r
        .opened
        .as_ref()
        .map(|e| e.unreadable_keys())
        .unwrap_or_default();
    let damaged = !stats.set_aside.is_empty() || !stats.damaged.is_empty();
    if damaged {
        out(format!(
            "The log is damaged: {} batches, {} records can be replayed, up to lsn {}, and the writes after the damage cannot. Nothing was changed, see the documentation.\n",
            stats.batches, stats.records, stats.last_lsn
        )
        .as_bytes());
    } else if stats.unloaded.is_empty() && stats.missing_before.is_none() && unreadable.is_empty() {
        out(format!(
            "The log replays cleanly: {} batches, {} records, last lsn {}.\n",
            stats.batches, stats.records, stats.last_lsn
        )
        .as_bytes());
    }
    if let Some(text) = &stats.missing_before {
        out(format!("{text}\n").as_bytes());
    }
    if !unreadable.is_empty() {
        out(format!("{}\n", unreadable.checked()).as_bytes());
    }
    for (at, (first, last)) in &r.seen.recovered {
        out(format!(
            "Batch lsn {first} to {last} (segment {}, offset {}) will be recovered at each start until a checkpoint passes it.\n",
            at.segment, at.offset
        )
        .as_bytes());
    }
    if !r.seen.kept.is_empty() {
        out(format!(
            "{} batches of the log are skipped as recorded by an earlier repair.\n",
            r.seen.kept.len()
        )
        .as_bytes());
    }
    for repair in &stats.headers {
        let beyond = if repair.damaged {
            " The file is also damaged further on: some documents or keys stored in it may be unreadable."
        } else {
            ""
        };
        out(format!(
            "The header of segment {} is damaged: the next start writes it again, since the content of the file matches this segment.{beyond}\n",
            repair.segment
        )
        .as_bytes());
    }
    for segment in &stats.unloaded {
        out(format!(
            "Segment {segment}: the start of this file is empty while data follows. The next start keeps the file but does not load it, and new writes go to a new segment. Confirmed writes may be missing: documents, keys, accounts and access rights may be missing or back to an earlier state. Keep a copy of the data folder before you start.\n"
        )
        .as_bytes());
    }
    if !stats.unloaded.is_empty() && !stats.set_aside.is_empty() {
        let names: Vec<String> = stats
            .set_aside
            .iter()
            .map(|&id| journal::segment_name(id))
            .collect();
        out(format!(
            "Log files the next start sets aside and does not replay: {}\n",
            names.join(", ")
        )
        .as_bytes());
    }
    if damaged || !stats.unloaded.is_empty() {
        out(b"Keep the .damaged files until two checkpoints have succeeded after new writes.\n");
    }
    if damaged {
        return EXIT_ERROR;
    }
    if stats.truncated > 0 {
        out(format!(
            "The next start drops a torn batch of {} bytes at the end of the log.\n",
            stats.truncated
        )
        .as_bytes());
    }

    let lost = !stats.unloaded.is_empty() || stats.missing_before.is_some();
    if lost || stats.headers.iter().any(|repair| repair.damaged) {
        return EXIT_ERROR;
    }

    let readable = match &r.opened {
        Ok(e) => check_pages(e, out),
        Err(_) => true,
    };
    if wrote_while_reading_pages(r, out) {
        return EXIT_ERROR;
    }
    if readable && unreadable.is_empty() {
        EXIT_DONE
    } else {
        EXIT_ERROR
    }
}

fn wrote_while_reading_pages(r: &DryReplay, out: &Sink) -> bool {
    let Some(op) = r.files.refused() else {
        return false;
    };
    out(format!(
        "{RED}The page check cannot go on without writing to the data folder ({op}). Nothing was changed.{RESET}\n"
    )
    .as_bytes());
    true
}

#[doc(hidden)]
pub fn skip_batches(
    opts: ariane::Options,
    ranges: &[(u64, u64)],
    input: &mut dyn Read,
    out: Sink,
) -> i32 {
    let base: Arc<dyn Fs> = durable::or(opts.fs.clone());
    let log_dir = filepath::join(&opts.folder, LOG_FOLDER);
    let mut opts = opts;
    opts.accept_loss = Some(journal::Accept::Find);

    out(b"Replaying the log without the batches to skip, then reading every data page, without writing to the data folder. This can take time on a large folder.\n");
    let r = dry_replay(opts, &out, ranges, false);
    let code = decide_and_write(&r, ranges, input, &out, &*base, &log_dir);
    r.close();
    code
}

fn decide_and_write(
    r: &DryReplay,
    ranges: &[(u64, u64)],
    input: &mut dyn Read,
    out: &Sink,
    base: &dyn Fs,
    log_dir: &Path,
) -> i32 {
    if let Some(code) = refusal(r, out) {
        return code;
    }

    if r.seen.previous_checkpoint {
        out(format!(
            "{RED}The last checkpoint is missing or damaged and the replay starts from the previous one; batches are not skipped in this state. Restore a backup instead.{RESET}\n"
        )
        .as_bytes());
        return EXIT_REFUSED;
    }

    if let Some(((first, last), (batch_first, batch_last))) = r.seen.partial {
        out(format!(
            "{RED}No batch spans exactly lsn {first} to {last}: it overlaps the batch lsn {batch_first} to {batch_last}.{RESET}\n"
        )
        .as_bytes());
        return EXIT_REFUSED;
    }

    if let Some(f) = &r.seen.failure
        && !log_incomplete(&r.opened)
    {
        out(format!(
            "{RED}Even without the batches to skip, batch {}",
            failure_line(f)
        )
        .as_bytes());
        out(format!("Add --lsn {}-{} to skip it too.{RESET}\n", f.first, f.last).as_bytes());
        return EXIT_REFUSED;
    }

    if let Err(err) = &r.opened {
        out(format!("{RED}The repair failed: {err}{RESET}\n").as_bytes());
        return EXIT_ERROR;
    }

    if let Some(c) = &r.seen.conflict {
        out(format!(
            "{RED}Later records write to entity {} after batch lsn {} to {} {} it; skipping the batch would drop or change them. Restore a backup instead.{RESET}\n",
            c.entity, c.range.0, c.range.1, c.action
        )
        .as_bytes());
        return EXIT_REFUSED;
    }

    if r.seen.stats.is_none() {
        out(format!("{RED}The repair failed: the log was not replayed.{RESET}\n").as_bytes());
        return EXIT_ERROR;
    }

    let mut targets: Vec<&Target> = Vec::new();
    let mut missing = false;
    for &(first, last) in ranges {
        if let Some(t) = r
            .seen
            .targets
            .iter()
            .find(|t| (t.batch.first_lsn, t.batch.last_lsn) == (first, last))
        {
            targets.push(t);
        } else if r
            .seen
            .kept
            .iter()
            .any(|k| (k.first_lsn, k.last_lsn) == (first, last))
        {
            out(format!("Batch lsn {first} to {last} is already skipped.\n").as_bytes());
        } else {
            out(format!(
                "{RED}No batch of lsn {first} to {last} is replayed: it is before the last checkpoint, or not in the log.{RESET}\n"
            )
            .as_bytes());
            missing = true;
        }
    }
    if missing {
        return EXIT_REFUSED;
    }
    if targets.is_empty() {
        if let Err(err) = base.sync_dir(log_dir) {
            out(format!("{RED}The repair failed: {err}{RESET}\n").as_bytes());
            return EXIT_ERROR;
        }
        return EXIT_DONE;
    }

    out(b"The rest of the log replays without these batches.\n");
    let start = match &r.opened {
        Ok(e) => pages_let_the_server_start(e, out),
        Err(_) => true,
    };
    if wrote_while_reading_pages(r, out) {
        return EXIT_ERROR;
    }
    if !start {
        return EXIT_REFUSED;
    }

    let lost = r.seen.stats.as_ref().is_some_and(|s| s.found.is_some());
    if lost {
        out(b"The log is also incomplete: even without these batches, the server will refuse to start.\n");
    }
    let mut answers = BufReader::new(input);
    for t in &targets {
        let b = &t.batch;
        out(format!(
            "Batch lsn {} to {}: segment {}, offset {}, {} bytes, {} records{}.\n",
            b.first_lsn,
            b.last_lsn,
            b.segment,
            b.offset,
            b.size,
            t.records,
            with_entities(&t.entities)
        )
        .as_bytes());
        out(b"Skipping a batch drops all its writes. The log cannot tell whether this batch was confirmed to a client; if it was, these writes are lost.\n");
        out(format!(
            "A copy of the batch will be kept in {}.\n",
            filepath::join(log_dir, b.copy_name()).display()
        )
        .as_bytes());
        out(format!("Type {}-{} to skip this batch:\n", b.first_lsn, b.last_lsn).as_bytes());
        let mut answer = Vec::new();
        let _ = answers.read_until(b'\n', &mut answer);
        if trim_space(&answer) != format!("{}-{}", b.first_lsn, b.last_lsn).as_bytes() {
            out(b"Skip aborted.\n");
            return EXIT_REFUSED;
        }
    }

    let mut entries: BTreeSet<SkippedBatch> = r.seen.kept.iter().copied().collect();
    for t in &targets {
        let b = &t.batch;
        let written = journal::read_batch_at(base, log_dir, b).and_then(|data| {
            durable::write_file_atomic(base, &filepath::join(log_dir, b.copy_name()), |w| {
                w.write(&data)
            })
            .map_err(|e| Box::new(e) as BoxError)
        });
        if let Err(err) = written {
            out(format!("{RED}The repair failed: {err}{RESET}\n").as_bytes());
            return EXIT_ERROR;
        }
        entries.insert(*b);
    }

    let entries: Vec<SkippedBatch> = entries.into_iter().collect();
    if let Err(err) = journal::write_skipped(base, log_dir, &entries) {
        out(format!("{RED}The repair failed: {err}{RESET}\n").as_bytes());
        return EXIT_ERROR;
    }

    for t in &targets {
        let b = &t.batch;
        out(format!(
            "Batch lsn {} to {} skipped, copy kept in {}.\n",
            b.first_lsn,
            b.last_lsn,
            filepath::join(log_dir, b.copy_name()).display()
        )
        .as_bytes());
    }
    if lost {
        out(b"The log is still incomplete, and the server will refuse to start. Next, run `elysiandb repair-log --accept-loss`.\n");
    } else {
        out(b"The next start replays the rest of the log.\n");
    }

    EXIT_DONE
}

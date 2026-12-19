use std::ffi::OsStr;
use std::io::{BufRead, BufReader};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::ariane::{self, ReplayEvent, ReplayStep};
use crate::backup;
use crate::boot;
use crate::durable;
use crate::globals::{self, RED, RESET};
use crate::journal::{BatchAt, ReadOnlyFs, Record, ReplayStats};
use crate::storage;
use crate::sync::Mutex;

use super::cmd::{SKIP_BATCH_COMMAND, command_args, exit, os_args, print, printf, write_fd};

pub type Sink = Arc<dyn Fn(&[u8]) + Send + Sync>;

const CHECK_WORKER_ENV: &str = "ELYSIANDB_SKIP_BATCH_CHECK";
const MARK: &[u8] = b"\x1eskip-batch ";
const MARK_BATCH: &[u8] = b"batch ";
const MARK_END: &[u8] = b"end";
const PROGRESS_EVERY: Duration = Duration::from_secs(5);

pub const EXIT_DONE: i32 = 0;
pub const EXIT_ERROR: i32 = 1;
pub const EXIT_LOCKED: i32 = 2;
pub const EXIT_FAILING_BATCH: i32 = 3;

fn usage() -> String {
    format!("usage: elysiandb {SKIP_BATCH_COMMAND} --check\n")
}

pub fn skip_batch() {
    if std::env::var_os(CHECK_WORKER_ENV).is_some() {
        exit(run_check_worker());
        return;
    }

    let args = command_args();
    exit(run_skip_batch(&args));
}

pub fn run_skip_batch<S: AsRef<[u8]>>(args: &[S]) -> i32 {
    if args.len() != 1 || args[0].as_ref() != b"--check" {
        printf(usage());
        return EXIT_ERROR;
    }

    if backup::restore_was_interrupted() {
        printf(
            "A restore was interrupted, run `elysiandb restore` again before checking the data folder.\n",
        );
        return EXIT_ERROR;
    }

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
                "{RED}The check stopped (signal {signal}) outside the replay of a batch.{RESET}\n"
            ));
            EXIT_ERROR
        }
    }
}

fn skip_hint(first: u64, last: u64) -> String {
    format!("To skip it: elysiandb {SKIP_BATCH_COMMAND} --lsn {first}-{last}\n")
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

fn lsn_range(recs: &[Record]) -> (u64, u64) {
    let first = recs.iter().map(|r| r.lsn).min().unwrap_or_default();
    let last = recs.iter().map(|r| r.lsn).max().unwrap_or_default();
    (first, last)
}

fn printable(text: &[u8]) -> String {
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

#[doc(hidden)]
pub fn check_worker(mut opts: ariane::Options, out: Sink) -> i32 {
    let files = ReadOnlyFs::new(durable::or(opts.fs.take()));
    opts.fs = Some(Arc::new(files.clone()));
    opts.check_only = true;
    let folder = opts.folder.clone();

    let failure: Arc<Mutex<Option<Failure>>> = Arc::new(Mutex::new(None));
    let replayed: Arc<Mutex<Option<ReplayStats>>> = Arc::new(Mutex::new(None));
    let progress = Mutex::new((Instant::now(), 0usize));

    let hook_out = out.clone();
    let hook_failure = failure.clone();
    let hook_replayed = replayed.clone();
    opts.on_replay_batch = Some(Arc::new(move |event: ReplayEvent<'_>| {
        match event {
            ReplayEvent::Batch { at, recs } => {
                hook_out(&announce(at, recs));
                let mut p = progress.lock();
                p.1 += 1;
                if p.0.elapsed() >= PROGRESS_EVERY {
                    p.0 = Instant::now();
                    let (_, last) = lsn_range(recs);
                    hook_out(format!("  {} batches replayed, lsn {last}\n", p.1).as_bytes());
                }
            }
            ReplayEvent::Failed { at, recs, cause } => {
                hook_out(&end_mark());
                let (first, last) = lsn_range(recs);
                *hook_failure.lock() = Some(Failure {
                    first,
                    last,
                    segment: at.segment,
                    offset: at.offset,
                    records: recs.len(),
                    entities: entity_names(recs),
                    cause: printable(cause.as_bytes()),
                });
            }
            ReplayEvent::Done { stats } => {
                hook_out(&end_mark());
                *hook_replayed.lock() = Some(stats.clone());
            }
        }
        ReplayStep::Apply
    }));

    out(b"Replaying the log without writing to the data folder.\n");
    let opened = ariane::open(opts);
    if let Ok(e) = &opened {
        e.abandon();
    }

    if let Err(err) = &opened
        && ariane::is_error(err.as_ref(), ariane::Error::Locked)
    {
        out(format!(
            "{RED}The data folder is used by another ElysianDB process ({}); stop it first.{RESET}\n",
            folder.display()
        )
        .as_bytes());
        return EXIT_LOCKED;
    }

    if let Some(op) = files.refused() {
        out(format!(
            "{RED}The check cannot go on without writing to the data folder ({op}).{RESET}\n"
        )
        .as_bytes());
        return EXIT_ERROR;
    }

    if let Some(f) = failure.lock().take() {
        let entities = if f.entities.is_empty() {
            String::new()
        } else {
            format!(", entities {}", f.entities)
        };
        out(format!(
            "Batch lsn {} to {} (segment {}, offset {}, {} records{entities}) could not be applied: {}.\n",
            f.first, f.last, f.segment, f.offset, f.records, f.cause
        )
        .as_bytes());
        out(skip_hint(f.first, f.last).as_bytes());
        return EXIT_FAILING_BATCH;
    }

    if let Err(err) = &opened {
        out(format!("{RED}The check failed: {err}{RESET}\n").as_bytes());
        return EXIT_ERROR;
    }

    let Some(stats) = replayed.lock().take() else {
        out(format!("{RED}The check failed: the log was not replayed.{RESET}\n").as_bytes());
        return EXIT_ERROR;
    };

    out(format!(
        "The log replays cleanly: {} batches, {} records, last lsn {}.\n",
        stats.batches, stats.records, stats.last_lsn
    )
    .as_bytes());
    if stats.truncated > 0 {
        out(format!(
            "The next start drops a torn batch of {} bytes at the end of the log.\n",
            stats.truncated
        )
        .as_bytes());
    }
    if !stats.set_aside.is_empty() || !stats.damaged.is_empty() {
        out(b"The log is damaged before its end: the next start replays nothing after the damage and sets the rest aside.\n");
    }

    EXIT_DONE
}

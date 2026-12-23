use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read};
use std::sync::Arc;

use super::{
    DryReplay, EXIT_DONE, EXIT_ERROR, EXIT_FAILING_BATCH, EXIT_LOCKED, EXIT_REFUSED, Sink,
    caused_by, dry_replay, failure_line, locked_line, refusal,
};
use crate::ariane::{self, LOG_FOLDER};
use crate::durable::{Fs, filepath};
use crate::gocompat::errors::BoxError;
use crate::gocompat::strings::trim_space;
use crate::journal::{
    self, Accept, Found, LogIncomplete, Loss, LossChanged, missing_ranges, segment_name,
};
use crate::log;

const REPLAYING: &str = "Replaying the log to find what is missing, without writing to the data folder. This can take time on a large folder.";
const MAY_BE_MISSING: &str = "Documents and keys may be missing, unreadable or back to an earlier state, and deleted ones may come back.";
const CONFIRMED_MAY_BE_LOST: &str =
    "Confirmed writes may be lost, including those made after an earlier --accept-loss.";
const ACCOUNTS: &str = "Accounts, passwords, roles and access rights may be missing or back to an earlier state. If the access rights of an administrator are missing, the next start gives this administrator full access. Check every account and its rights, and change again any password changed recently, before you give access.";
const DEFAULT_ADMIN: &str = "If no account is left, the next start creates `admin`. Set ELYSIANDB_ADMIN_PASSWORD to at least 8 characters before that start. Otherwise its password is `admin`, accepted only from this machine.";
const NOT_ACCEPTED: &str = "Nothing was accepted, the data folder was not changed.";

#[doc(hidden)]
pub fn accept_loss(mut opts: ariane::Options, input: &mut dyn Read, out: Sink) -> i32 {
    let say = |line: &str| out(format!("{line}\n").as_bytes());
    opts.background = false;
    say(REPLAYING);
    let mut dry = opts.clone();
    dry.accept_loss = Some(Accept::Find);
    let r = dry_replay(dry, &out, &[], false);
    let found = match found_loss(&r, &say, &out) {
        Ok(found) => found,
        Err(code) => {
            r.close();
            return code;
        }
    };
    let numbers = show(&found, &say);
    say(&format!("Type {numbers} to accept this loss:"));
    let mut answer = Vec::new();
    let _ = BufReader::new(input).read_until(b'\n', &mut answer);
    r.close();
    drop(r);
    if trim_space(&answer) != numbers.as_bytes() {
        say(NOT_ACCEPTED);
        return EXIT_REFUSED;
    }

    opts.accept_loss = Some(Accept::Confirm(Arc::new(found)));
    apply(opts, &say)
}

fn found_loss(r: &DryReplay, say: &impl Fn(&str), out: &Sink) -> Result<Found, i32> {
    if let Some(code) = refusal(r, out) {
        return Err(code);
    }
    if let Err(err) = &r.opened
        && let Some(lost) = caused_by::<LogIncomplete>(err)
    {
        let unrecognised: BTreeMap<u32, Option<u32>> = lost
            .losses
            .iter()
            .filter_map(|loss| match *loss {
                Loss::Header { segment, carried } => Some((segment, carried)),
                _ => None,
            })
            .collect();
        if !unrecognised.is_empty() {
            return Err(show_unrecognised(r, &unrecognised, say));
        }
    }
    if let Some(f) = &r.seen.failure {
        out(format!("Batch {}", failure_line(f)).as_bytes());
        if r.seen.previous_checkpoint {
            say(&format!(
                "{NOT_ACCEPTED} This batch cannot be skipped, because the start uses the previous checkpoint. Restore a backup into an empty folder."
            ));
            return Err(EXIT_REFUSED);
        }
        say(&format!(
            "{NOT_ACCEPTED} Skip this batch first: `elysiandb repair-log --lsn {}-{}`, then run `elysiandb repair-log --accept-loss` again.",
            f.first, f.last
        ));
        return Err(EXIT_FAILING_BATCH);
    }
    if let Err(err) = &r.opened {
        say(&format!("Cannot check the log: {err}"));
        return Err(EXIT_ERROR);
    }

    r.seen
        .stats
        .as_ref()
        .and_then(|stats| stats.found.clone())
        .ok_or_else(|| {
            say("Nothing to accept: no loss in the log stops the start.");
            EXIT_DONE
        })
}

fn show_unrecognised(
    r: &DryReplay,
    unrecognised: &BTreeMap<u32, Option<u32>>,
    say: &impl Fn(&str),
) -> i32 {
    let entries = match r.files.read_dir(&filepath::join(&r.folder, LOG_FOLDER)) {
        Ok(entries) => entries,
        Err(err) => {
            say(&format!("Cannot check the log: {err}"));
            return EXIT_ERROR;
        }
    };
    let mut present: Vec<String> = entries
        .iter()
        .filter_map(|entry| entry.name().to_str().map(str::to_string))
        .collect();
    present.sort();

    say("These log files cannot be recognised:");
    let mut names = Vec::new();
    for (&segment, &carried) in unrecognised {
        let name = segment_name(segment);
        match carried {
            Some(other) => say(&format!(
                "  log/{name}, its header carries segment number {other}"
            )),
            None => say(&format!("  log/{name}, its header is damaged")),
        }
        let copy = format!("{name}.damaged");
        names.push(name);
        names.extend(present.iter().filter(|n| n.starts_with(&copy)).cloned());
    }
    for text in [
        MAY_BE_MISSING,
        CONFIRMED_MAY_BE_LOST,
        ACCOUNTS,
        DEFAULT_ADMIN,
    ] {
        say(text);
        log::warn(text, &[]);
    }
    say(
        "If you have the original files, put them back and start again. This is the best way out when a header carries another segment number.",
    );
    say(&format!(
        "Otherwise copy the whole data folder, then move these files out of the log folder and keep them: {}. Then run `elysiandb repair-log --accept-loss` again. Documents and keys stored in these files can no longer be read after that. Once the loss is accepted, never put these files back into the log folder. Nothing was changed.",
        names.join(", ")
    ));

    EXIT_REFUSED
}

fn span((first, last): (u32, u32)) -> String {
    if first == last {
        return first.to_string();
    }

    format!("{first}-{last}")
}

fn show(found: &Found, say: &impl Fn(&str)) -> String {
    let checkpoint = match &found.written {
        Some(date) => format!(
            "The start uses the checkpoint written {date} (log segment {}, offset {})",
            found.from.segment, found.from.offset
        ),
        None => "There is no checkpoint".to_string(),
    };
    let unreached = found.losses.iter().find_map(|loss| match *loss {
        Loss::Unreached { read, recorded } => Some((read, recorded)),
        _ => None,
    });

    let (numbers, advice, effect, keep) = if let Some((read, recorded)) = unreached {
        say(&format!(
            "The log is incomplete. {checkpoint}, and recorded writes are missing: the log can be read without a gap up to write {read}, but write {recorded} was recorded."
        ));
        (
            recorded.to_string(),
            "If log files were moved, put the originals back instead of accepting the loss.",
            "Starting now loses the missing writes.",
            "do not put log files back",
        )
    } else {
        say(&format!(
            "The log is incomplete. {checkpoint}, and these log files are missing or cannot be used:"
        ));
        let short: Vec<u32> = found
            .losses
            .iter()
            .filter_map(|loss| match *loss {
                Loss::Short { segment } => Some(segment),
                _ => None,
            })
            .collect();
        let mut lines: Vec<(u32, String)> = found
            .missing
            .iter()
            .map(|&(first, last)| {
                let line = if first == last {
                    format!("  segment {first} is missing (log/{})", segment_name(first))
                } else {
                    format!(
                        "  segments {first} to {last} are missing (log/{} to log/{})",
                        segment_name(first),
                        segment_name(last)
                    )
                };
                (first, line)
            })
            .collect();
        lines.extend(short.iter().map(|&id| {
            let line = format!("  segment {id} is too short (log/{})", segment_name(id));
            (id, line)
        }));
        lines.sort();
        for (_, line) in &lines {
            say(line);
        }
        let first = lines.first().map(|&(id, _)| id);
        if found
            .listed
            .iter()
            .any(|s| Some(s.id) > first && !found.not_read.contains(&s.id))
        {
            say("The log files after the missing part will still be read.");
        }
        let mut numbers = found.missing.clone();
        numbers.extend(short.iter().map(|&id| (id, id)));
        let numbers: Vec<String> = missing_ranges(numbers, &BTreeSet::new())
            .into_iter()
            .map(span)
            .collect();
        (
            numbers.join(","),
            "If you can find these files as ElysianDB last wrote them, put them back instead of accepting the loss.",
            "Starting without them loses the writes they held.",
            "do not put these files back into the log folder",
        )
    };

    if let Some((segment, _)) = found.damaged_at {
        say(&format!(
            "Nothing after the damaged part of log segment {segment} will be read, including any later log file. The server may delete these files later."
        ));
    }
    if !found.not_read.is_empty() {
        let names: Vec<String> = found
            .not_read
            .iter()
            .map(|&id| journal::segment_name(id))
            .collect();
        say(&format!(
            "Log files that will not be read: {}",
            names.join(", ")
        ));
    }
    say(advice);
    say(effect);
    say(MAY_BE_MISSING);
    say(CONFIRMED_MAY_BE_LOST);
    say(ACCOUNTS);
    say(&format!(
        "Copy the whole data folder before going on, and keep the output of this command. Once the loss is accepted, {keep}: this does not bring the writes back, and it can replace newer ones."
    ));

    numbers
}

fn not_accepted(cause: &BoxError) -> String {
    format!(
        "The loss is not accepted: the new checkpoint could not be written: {cause}. Fix the cause, then run the command again."
    )
}

fn apply(opts: ariane::Options, say: &impl Fn(&str)) -> i32 {
    let folder = opts.folder.clone();
    let e = match ariane::open(opts) {
        Ok(e) => e,
        Err(err) if ariane::is_error(err.as_ref(), ariane::Error::Locked) => {
            say(&locked_line(&folder));
            return EXIT_LOCKED;
        }
        Err(err)
            if caused_by::<LossChanged>(&err).is_some()
                || caused_by::<LogIncomplete>(&err).is_some() =>
        {
            say(&LossChanged.to_string());
            return EXIT_ERROR;
        }
        Err(err) => {
            say(&not_accepted(&err));
            return EXIT_ERROR;
        }
    };

    let code = match e.settle_loss() {
        Err(err) => {
            say(&not_accepted(&err));
            EXIT_ERROR
        }
        Ok(second) => {
            match &second {
                Some(err) => say(&format!(
                    "The loss is accepted, but a second checkpoint could not be written: {err}. Fix the cause and copy the whole data folder before you start the server."
                )),
                None => say(
                    "Loss accepted. A new checkpoint was made without the missing writes. Start the server. A new loss will be refused again.",
                ),
            }
            say(ACCOUNTS);
            say(DEFAULT_ADMIN);
            if second.is_some() {
                EXIT_ERROR
            } else {
                EXIT_DONE
            }
        }
    };
    e.abandon();

    code
}

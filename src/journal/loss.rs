use std::error::Error as StdError;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use super::journal::{SegmentInfo, UNCHANGED, segment_name};
use super::record::Position;
use crate::durable::filepath;

const MISSING_WRITES: &str =
    "Recorded writes are missing, and documents or keys may come back with older content. ";
const WAY_OUT: &str = "If log files were moved, put the originals back. Otherwise restore a backup into an empty folder, or run `elysiandb repair-log --accept-loss` to start without the missing writes";
const KEEP_COPIES: &str = ". Keep the .damaged files in the log folder under their current names.";
const HEADER_WAY_OUT: &str = "If this file was moved or replaced, put the original back. Otherwise copy the whole data folder first, then restore a backup into an empty folder, or run `elysiandb repair-log --accept-loss`: it names the files to move out of the log folder before the loss can be accepted";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Loss {
    Missing { segment: u32, checkpoint: bool },
    Short { segment: u32 },
    Header { segment: u32, carried: Option<u32> },
    Unreached { read: u64, recorded: u64 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub losses: Vec<Loss>,
    pub missing: Vec<(u32, u32)>,
    pub from: Position,
    pub written: Option<String>,
    pub base: u64,
    pub recorded: u64,
    pub reached: u64,
    pub last_lsn: u64,
    pub damaged_at: Option<(u32, u64)>,
    pub not_read: Vec<u32>,
    pub listed: Vec<SegmentInfo>,
}

#[derive(Clone, Debug)]
pub enum Accept {
    Find,
    Confirm(Arc<Found>),
}

#[derive(Debug)]
pub struct LossChanged;

impl fmt::Display for LossChanged {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("The data folder changed while the command was waiting for the answer. Nothing was accepted: run the command again.")
    }
}

impl StdError for LossChanged {}

#[derive(Debug)]
pub struct LogIncomplete {
    pub losses: Vec<Loss>,
    pub missing: Vec<(u32, u32)>,
    pub dir: PathBuf,
    pub changed_at_start: bool,
    pub copies: bool,
}

impl LogIncomplete {
    fn cause(&self, f: &mut fmt::Formatter<'_>, loss: Loss) -> fmt::Result {
        match loss {
            Loss::Missing {
                segment,
                checkpoint,
            } => {
                let name = segment_name(segment);
                write!(f, "log segment {segment} is missing (log/{name})")?;
                if checkpoint {
                    f.write_str(" and the last checkpoint needs it")?;
                }
                Ok(())
            }
            Loss::Short { segment } => {
                let name = segment_name(segment);
                write!(
                    f,
                    "log segment {segment} (log/{name}) ends before the last checkpoint"
                )
            }
            Loss::Header { segment, carried } => {
                let path = filepath::join(&self.dir, segment_name(segment));
                write!(f, "the header of {} ", path.display())?;
                match carried {
                    Some(other) => write!(f, "carries segment number {other} instead of {segment}"),
                    None => write!(
                        f,
                        "is damaged and the file cannot be recognised as segment {segment}"
                    ),
                }
            }
            Loss::Unreached { read, recorded } => write!(
                f,
                "it can be read without a gap up to write {read}, but the last checkpoint reached write {recorded}"
            ),
        }
    }
}

impl fmt::Display for LogIncomplete {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let unchanged = if self.changed_at_start { "" } else { UNCHANGED };
        if let [header @ Loss::Header { .. }] = self.losses[..] {
            self.cause(f, header)?;
            return write!(f, ". {unchanged}{HEADER_WAY_OUT}");
        }

        f.write_str("the log is incomplete: ")?;
        for (i, &loss) in self.losses.iter().enumerate() {
            if i > 0 {
                f.write_str("; ")?;
            }
            self.cause(f, loss)?;
        }
        write!(f, ". {MISSING_WRITES}{unchanged}{WAY_OUT}")?;
        let header = |loss: &Loss| matches!(loss, Loss::Header { .. });
        if self.copies && !self.losses.iter().any(header) {
            f.write_str(KEEP_COPIES)?;
        }
        Ok(())
    }
}

impl StdError for LogIncomplete {}

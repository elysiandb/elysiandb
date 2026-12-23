use std::fmt;
use std::path::{Path, PathBuf};

use super::journal::{BatchAt, segment_name};
use super::record::{BATCH_HEADER_SIZE, Batch, Record, decode_batch, read_batch, recover_batch};
use crate::durable::{self, Fs, FsError, filepath};
use crate::gocompat::errors::{self, BoxError};
use crate::hash::crc32c;

pub const SKIPPED_FILE: &str = "skipped-batches";
const SKIPPED_HEADER: &str = "elysiandb skipped batches 1";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SkippedBatch {
    pub segment: u32,
    pub offset: u32,
    pub size: u32,
    pub first_lsn: u64,
    pub last_lsn: u64,
    pub crc: u32,
}

impl SkippedBatch {
    pub fn of(at: &BatchAt, recs: &[Record]) -> SkippedBatch {
        SkippedBatch::spanning(at, lsn_range(recs))
    }

    pub fn spanning(at: &BatchAt, (first_lsn, last_lsn): (u64, u64)) -> SkippedBatch {
        SkippedBatch {
            segment: at.segment,
            offset: at.offset,
            size: at.size,
            first_lsn,
            last_lsn,
            crc: at.crc,
        }
    }

    pub fn copy_name(&self) -> String {
        copy_name(self.first_lsn, self.last_lsn)
    }
}

impl fmt::Display for SkippedBatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {} {} {} {} {}",
            self.segment, self.offset, self.size, self.first_lsn, self.last_lsn, self.crc
        )
    }
}

pub fn lsn_range(recs: &[Record]) -> (u64, u64) {
    let first = recs.iter().map(|r| r.lsn).min().unwrap_or_default();
    let last = recs.iter().map(|r| r.lsn).max().unwrap_or_default();
    (first, last)
}

pub fn copy_name(first: u64, last: u64) -> String {
    format!("skipped-{first}-{last}.batch")
}

pub fn skipped_path(dir: &Path) -> PathBuf {
    filepath::join(dir, SKIPPED_FILE)
}

fn parse_line(line: &str) -> Option<SkippedBatch> {
    let mut fields = line.split(' ');
    let mut next = || fields.next().filter(|f| !f.is_empty());
    let b = SkippedBatch {
        segment: next()?.parse().ok()?,
        offset: next()?.parse().ok()?,
        size: next()?.parse().ok()?,
        first_lsn: next()?.parse().ok()?,
        last_lsn: next()?.parse().ok()?,
        crc: next()?.parse().ok()?,
    };
    if fields.next().is_some() || b.first_lsn > b.last_lsn || (b.size as usize) < BATCH_HEADER_SIZE
    {
        return None;
    }

    Some(b)
}

pub fn read_skipped(fs: &dyn Fs, dir: &Path) -> Result<Vec<SkippedBatch>, BoxError> {
    let path = skipped_path(dir);
    let data = match durable::read_file(fs, &path) {
        Ok(data) => data,
        Err(e) if e.is_not_exist() => return Ok(Vec::new()),
        Err(e) => return Err(Box::new(e)),
    };

    let malformed = || {
        errors::new(format!(
            "{} is malformed, it lists the batches of the log to skip",
            path.display()
        ))
    };
    let text = std::str::from_utf8(&data).map_err(|_| malformed())?;
    let Some(body) = text.strip_suffix('\n') else {
        return Err(malformed());
    };
    let mut lines = body.split('\n');
    if lines.next() != Some(SKIPPED_HEADER) {
        return Err(malformed());
    }

    let mut out = Vec::new();
    for line in lines {
        out.push(parse_line(line).ok_or_else(malformed)?);
    }

    Ok(out)
}

pub fn write_skipped(fs: &dyn Fs, dir: &Path, batches: &[SkippedBatch]) -> Result<(), FsError> {
    let mut text = format!("{SKIPPED_HEADER}\n");
    for b in batches {
        text.push_str(&format!("{b}\n"));
    }

    durable::write_file_atomic(fs, &skipped_path(dir), |w| w.write(text.as_bytes()))
}

pub fn read_batch_at(fs: &dyn Fs, dir: &Path, b: &SkippedBatch) -> Result<Vec<u8>, BoxError> {
    let path = filepath::join(dir, segment_name(b.segment));
    let f = fs.open_file(&path, durable::OpenFlags::RDONLY, 0)?;
    let mut data = vec![0u8; b.size as usize];
    let (n, err) = f.read_at(&mut data, u64::from(b.offset));
    let _ = f.close();
    if n != data.len() {
        return Err(match err {
            Some(e) => Box::new(e),
            None => errors::new(format!("{}: short read", path.display())),
        });
    }

    let recs = check_batch(&data, b.segment, b.offset)?;
    if SkippedBatch::of(
        &BatchAt {
            segment: b.segment,
            offset: b.offset,
            size: b.size,
            crc: header_crc(&data),
        },
        &recs,
    ) != *b
    {
        return Err(errors::new(format!(
            "the batch at segment {} offset {} changed",
            b.segment, b.offset
        )));
    }

    Ok(data)
}

fn header_crc(data: &[u8]) -> u32 {
    u32::from_le_bytes([data[8], data[9], data[10], data[11]])
}

fn check_batch(data: &[u8], segment: u32, offset: u32) -> Result<Vec<Record>, BoxError> {
    let (recs, n) = match decode_batch(data, segment, offset) {
        Ok(decoded) => decoded,
        Err(_) => match read_batch(data, segment, offset)? {
            Batch::Read(recs, n) => (recs, n),
            Batch::Recoverable(found) => {
                (recover_batch(data, segment, offset, &found)?, found.size)
            }
            Batch::Damaged(err) => return Err(Box::new(err)),
        },
    };
    if n != data.len() || crc32c::checksum(&data[BATCH_HEADER_SIZE..]) != header_crc(data) {
        return Err(errors::new("not a whole batch of the log"));
    }

    Ok(recs)
}

pub fn read_batch_file(fs: &dyn Fs, path: &Path) -> Result<Vec<Record>, BoxError> {
    let data = durable::read_file(fs, path)?;
    if data.len() < BATCH_HEADER_SIZE {
        return Err(errors::new("not a whole batch of the log"));
    }

    check_batch(&data, 0, 0)
}

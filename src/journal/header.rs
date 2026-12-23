use std::path::Path;

use super::journal::{LSN_JUMP, SEARCHED_BYTES};
use super::record::{
    BATCH_HEADER_SIZE, BATCH_MAGIC, Batch, Error, Position, SEGMENT_HEADER_SIZE, batch_payload,
    read_batch, whole_batch,
};
use crate::log;

const REWRITTEN: &str = "the header of a log segment was damaged and has been written again from its file number, since its content matches this segment. Check the disk";
const REWRITTEN_DAMAGED: &str = "the header of a log segment was damaged and has been written again, but the file is also damaged further on: some documents or keys stored in it may be unreadable. Keep a copy of the data folder, check the disk, and restore a backup into an empty folder if data is missing";

const UNLOADED_START: &str = "the start of a log segment is empty while data follows: the file is kept but not loaded, and new writes go to a new segment. Confirmed writes may be missing: documents, keys, accounts and access rights may be missing or back to an earlier state. Keep a copy of the data folder and check what was written last";

const KEEP_COPIES: &str =
    "keep the .damaged files until two checkpoints have succeeded after new writes";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeaderRepair {
    pub segment: u32,
    pub former: [u8; SEGMENT_HEADER_SIZE],
    pub damaged: bool,
}

pub(super) struct Start {
    pub(super) from: Position,
    pub(super) lsn: u64,
    pub(super) cited: u64,
}

impl Start {
    pub(super) fn offset_in(&self, id: u32) -> usize {
        if id == self.from.segment {
            SEGMENT_HEADER_SIZE.max(self.from.offset as usize)
        } else {
            SEGMENT_HEADER_SIZE
        }
    }

    pub(super) fn cites(&self, id: u32) -> bool {
        id == self.from.segment && self.from.offset as usize > SEGMENT_HEADER_SIZE
    }

    fn is_in(&self, id: u32) -> bool {
        id == self.from.segment && self.from.offset as usize >= SEGMENT_HEADER_SIZE
    }
}

pub(crate) fn follows(number: u64, base: u64) -> bool {
    number
        .checked_sub(base)
        .is_some_and(|gap| gap.is_multiple_of(LSN_JUMP))
}

pub(super) fn prove(
    data: &[u8],
    id: u32,
    start: &Start,
    last: u64,
) -> Result<Option<HeaderRepair>, Error> {
    let Some(former) = data.first_chunk::<SEGMENT_HEADER_SIZE>() else {
        return Ok(None);
    };
    let (found, damaged) = if start.is_in(id) {
        let at = start.from.offset as usize;
        if at > data.len() {
            return Ok(None);
        }
        let (ending, damaged) = walk_to(data, id, at);
        let found = ending
            .is_some_and(|lsn| follows(start.lsn, lsn) && (lsn == start.lsn || start.cited <= lsn))
            || reaches(data, id, at, start)?;
        (found, damaged)
    } else {
        (opens(data, id, start.lsn.max(last))?, false)
    };

    Ok(found.then_some(HeaderRepair {
        segment: id,
        former: *former,
        damaged,
    }))
}

pub(super) fn report(repair: &HeaderRepair, path: &Path) {
    let message = if repair.damaged {
        REWRITTEN_DAMAGED
    } else {
        REWRITTEN
    };
    let former: String = repair.former.iter().map(|b| format!("{b:02x}")).collect();
    let file = path.display();
    log::error(
        message,
        crate::kv![
            "component" => "storage",
            "segment" => repair.segment,
            "file" => log::display(&file),
            "former_header" => former,
        ],
    );
}

pub(super) fn report_unloaded(
    segment: u32,
    path: &Path,
    checkpointed_at: Option<&str>,
    renamed: bool,
) {
    let file = path.display();
    let shown = log::display(&file);
    let mut attrs = crate::kv![
        "component" => "storage",
        "segment" => segment,
        "file" => shown,
    ]
    .to_vec();
    if let Some(at) = &checkpointed_at {
        attrs.extend_from_slice(crate::kv!["last_checkpoint" => *at]);
    }
    if renamed {
        attrs.extend_from_slice(crate::kv!["advice" => KEEP_COPIES]);
    }
    log::error(UNLOADED_START, &attrs);
}

type Span = (usize, Option<(u64, u64)>);

fn batch_at(data: &[u8], id: u32, pos: usize) -> Result<Option<Span>, Error> {
    Ok(match read_batch(&data[pos..], id, pos as u32)? {
        Batch::Read(recs, size) => {
            let lsns = recs.first().zip(recs.last()).map(|(a, b)| (a.lsn, b.lsn));
            Some((size, lsns))
        }
        Batch::Recoverable(found) => Some((found.size, Some(found.lsns))),
        Batch::Damaged(_) => None,
    })
}

fn next_batch(data: &[u8], mut from: usize, budget: &mut usize) -> Option<usize> {
    let magic = BATCH_MAGIC.to_le_bytes();

    while from < data.len() {
        from += data[from..].windows(magic.len()).position(|w| w == magic)?;
        let at = &data[from..];
        let cost = BATCH_HEADER_SIZE + batch_payload(at).map_or(0, <[u8]>::len);
        *budget = budget.checked_sub(cost)?;
        if whole_batch(at).is_some() {
            return Some(from);
        }
        from += 1;
    }

    None
}

fn walk_to(data: &[u8], id: u32, at: usize) -> (Option<u64>, bool) {
    let mut pos = SEGMENT_HEADER_SIZE;
    let mut ending = None;
    let mut damaged = false;
    let mut budget = SEARCHED_BYTES;
    while pos < at {
        match batch_at(data, id, pos) {
            Ok(Some((size, lsns))) if size <= at - pos => {
                ending = lsns.map(|(_, last)| last).or(ending);
                pos += size;
            }
            _ => {
                damaged = true;
                ending = None;
                let Some(next) = next_batch(data, pos + 1, &mut budget) else {
                    break;
                };
                pos = next;
            }
        }
    }

    (ending.filter(|_| pos == at), damaged)
}

fn reaches(data: &[u8], id: u32, at: usize, start: &Start) -> Result<bool, Error> {
    let lsn = start.lsn;
    let next = lsn.wrapping_add(1);
    let mut pos = at;
    let mut previous: Option<u64> = None;
    while pos < data.len() {
        let Some((size, lsns)) = batch_at(data, id, pos)? else {
            break;
        };
        if let Some((first, last)) = lsns {
            match previous {
                None if follows(first, next) && (first == next || start.cited <= first) => {
                    return Ok(true);
                }
                Some(before) if first != before.wrapping_add(1) => break,
                _ => {}
            }
            if last >= lsn {
                return Ok(last == lsn && at > SEGMENT_HEADER_SIZE);
            }
            previous = Some(last);
        }
        pos += size;
    }

    Ok(false)
}

pub(super) fn opens(data: &[u8], id: u32, base: u64) -> Result<bool, Error> {
    Ok(batch_at(data, id, SEGMENT_HEADER_SIZE)?
        .and_then(|(_, lsns)| lsns)
        .is_some_and(|(first, _)| follows(first, base.wrapping_add(1))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::record::{KIND_KV_PUT, Record, append_batch, segment_header};

    const SEGMENT: u32 = 3;
    const JUMP: u64 = LSN_JUMP;

    fn segment(firsts: &[u64]) -> (Vec<u8>, Vec<usize>) {
        let mut data = segment_header(SEGMENT).to_vec();
        let mut ends = vec![data.len()];
        for &first in firsts {
            let mut recs = [Record {
                kind: KIND_KV_PUT,
                key: b"key".to_vec(),
                value: vec![b'v'; 40],
                ..Record::default()
            }];
            let base = data.len() as u32;
            append_batch(&mut data, &mut recs, first, base, SEGMENT);
            ends.push(data.len());
        }
        data[0] ^= 0xff;
        (data, ends)
    }

    fn found(data: &[u8], at: usize, lsn: u64, last: u64) -> Option<bool> {
        found_citing(data, at, lsn, last, 0)
    }

    fn found_citing(data: &[u8], at: usize, lsn: u64, last: u64, cited: u64) -> Option<bool> {
        let start = Start {
            from: Position {
                segment: SEGMENT,
                offset: at as u32,
            },
            lsn,
            cited,
        };
        match prove(data, SEGMENT, &start, last) {
            Ok(repair) => repair.map(|r| r.damaged),
            Err(err) => panic!("the proof failed: {err}"),
        }
    }

    fn found_after(data: &[u8], lsn: u64, last: u64) -> bool {
        let start = Start {
            from: Position {
                segment: SEGMENT - 1,
                offset: 16,
            },
            lsn,
            cited: 0,
        };
        match prove(data, SEGMENT, &start, last) {
            Ok(repair) => repair.is_some(),
            Err(err) => panic!("the proof failed: {err}"),
        }
    }

    #[test]
    fn test_a_number_follows_another_by_whole_jumps_only() {
        assert!(follows(7, 7));
        assert!(follows(7 + JUMP, 7));
        assert!(follows(7 + 3 * JUMP, 7));
        assert!(!follows(8, 7));
        assert!(!follows(7 + JUMP + 1, 7));
        assert!(!follows(7, 8));
    }

    #[test]
    fn test_the_batch_that_ends_at_the_point_proves_the_file() {
        let (data, ends) = segment(&[5, 6, 7]);
        let end = ends[3];

        assert_eq!(found(&data, end, 7, 0), Some(false));
        assert_eq!(found(&data, end, 7 + JUMP, 0), Some(false));
        assert_eq!(found(&data, end, 8, 0), None);
        assert_eq!(found(&data, end, 6, 0), None);
        assert_eq!(found(&data, end - 1, 7, 0), None);
        assert_eq!(found(&data, end + 1, 7, 0), None);
    }

    #[test]
    fn test_the_batch_that_starts_at_the_point_proves_the_file() {
        let (data, ends) = segment(&[5, 6, 7]);
        assert_eq!(found(&data, ends[0], 4, 0), Some(false));
        assert_eq!(found(&data, ends[0], 3, 0), None);

        let (data, ends) = segment(&[5 + JUMP]);
        assert_eq!(found(&data, ends[0], 4, 0), Some(false));
        assert_eq!(found(&data, ends[0], 3, 0), None);
    }

    #[test]
    fn test_batches_that_lead_to_the_last_number_prove_the_file() {
        let (data, ends) = segment(&[5, 6, 7]);
        assert_eq!(found(&data, ends[1], 7, 0), Some(false));
        assert_eq!(found(&data, ends[1], 8, 0), None);

        let (data, ends) = segment(&[2, 3, 9]);
        assert_eq!(found(&data, ends[1], 9, 0), None);
    }

    #[test]
    fn test_a_number_a_jump_away_needs_every_cited_number_below_it() {
        let (data, ends) = segment(&[5, 6, 7]);
        assert_eq!(found_citing(&data, ends[3], 7 + JUMP, 0, 7), Some(false));
        assert_eq!(found_citing(&data, ends[3], 7 + JUMP, 0, 8), None);
        assert_eq!(found_citing(&data, ends[3], 7, 0, 7 + JUMP), Some(false));

        let (data, ends) = segment(&[5 + JUMP]);
        assert_eq!(found_citing(&data, ends[0], 4, 0, 5 + JUMP), Some(false));
        assert_eq!(found_citing(&data, ends[0], 4, 0, 6 + JUMP), None);

        let (data, ends) = segment(&[5]);
        assert_eq!(found_citing(&data, ends[0], 4, 0, JUMP), Some(false));
    }

    #[test]
    fn test_damage_before_the_point_is_noted() {
        let (mut data, ends) = segment(&[5, 6, 7]);
        data[ends[0] + BATCH_HEADER_SIZE + 4] ^= 0xff;
        assert_eq!(found(&data, ends[3], 7, 0), Some(true));

        let (mut data, ends) = segment(&[5, 6, 7]);
        data[ends[2] + BATCH_HEADER_SIZE + 4] ^= 0xff;
        assert_eq!(found(&data, ends[3], 7, 0), None);
    }

    #[test]
    fn test_a_later_segment_is_proved_by_its_first_batch() {
        let (data, _) = segment(&[8, 9]);

        assert!(found_after(&data, 7, 0));
        assert!(found_after(&data, 3, 7));
        assert!(!found_after(&data, 6, 6));
        assert!(!found_after(&data, 8, 8));
        let (data, _) = segment(&[8 + JUMP]);
        assert!(found_after(&data, 7, 7));
    }

    #[test]
    fn test_a_file_too_short_proves_nothing() {
        let (data, _) = segment(&[5]);

        for size in [0, 10, 16, 30] {
            assert_eq!(found(&data[..size], 16, 4, 0), None, "{size}");
            assert!(!found_after(&data[..size], 4, 4), "{size}");
        }
    }
}

use std::fmt;
use std::path::PathBuf;

use crate::gocompat::binary;
use crate::hash::crc32c;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Kind(pub u8);

pub const KIND_DOC_PUT: Kind = Kind(1);
pub const KIND_DOC_DELETE: Kind = Kind(2);
pub const KIND_DOC_MOVE: Kind = Kind(3);
pub const KIND_ENTITY_RESET: Kind = Kind(4);
pub const KIND_ENTITY_CREATE: Kind = Kind(5);
pub const KIND_ENTITY_DROP: Kind = Kind(6);
pub const KIND_KV_PUT: Kind = Kind(7);
pub const KIND_KV_DELETE: Kind = Kind(8);
pub const KIND_KV_EXPIRE: Kind = Kind(9);
pub const KIND_KV_MOVE: Kind = Kind(10);
pub const KIND_KV_RESET: Kind = Kind(11);
pub const KIND_CLEAR_ALL: Kind = Kind(12);

impl Kind {
    pub fn is_known(&self) -> bool {
        (KIND_DOC_PUT..=KIND_CLEAR_ALL).contains(self)
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match *self {
            KIND_DOC_PUT => "doc_put",
            KIND_DOC_DELETE => "doc_delete",
            KIND_DOC_MOVE => "doc_move",
            KIND_ENTITY_RESET => "entity_reset",
            KIND_ENTITY_CREATE => "entity_create",
            KIND_ENTITY_DROP => "entity_drop",
            KIND_KV_PUT => "kv_put",
            KIND_KV_DELETE => "kv_delete",
            KIND_KV_EXPIRE => "kv_expire",
            KIND_KV_MOVE => "kv_move",
            KIND_KV_RESET => "kv_reset",
            KIND_CLEAR_ALL => "clear_all",
            Kind(n) => return write!(f, "kind_{n}"),
        };
        f.write_str(name)
    }
}

pub(crate) fn check_kinds(recs: &[Record], segment: u32, offset: u32) -> Result<(), Error> {
    match recs.iter().find(|r| !r.kind.is_known()) {
        Some(r) => Err(Error::UnknownKind {
            kind: r.kind,
            lsn: r.lsn,
            segment,
            offset,
        }),
        None => Ok(()),
    }
}

pub(crate) struct Recovery {
    pub(crate) size: usize,
    pub(crate) lsns: (u64, u64),
    records: usize,
}

pub(crate) enum Batch {
    Read(Vec<Record>, usize),
    Recoverable(Recovery),
    Damaged(Error),
}

pub(crate) fn read_batch(data: &[u8], segment: u32, offset: u32) -> Result<Batch, Error> {
    match decode_batch(data, segment, offset) {
        Ok((recs, n)) => {
            check_kinds(&recs, segment, offset)?;
            Ok(Batch::Read(recs, n))
        }
        Err(err) => match whole_batch(data) {
            Some(payload) => {
                check_records(payload, Position { segment, offset }).map(Batch::Recoverable)
            }
            None => Ok(Batch::Damaged(err)),
        },
    }
}

pub(crate) fn batch_payload(data: &[u8]) -> Option<&[u8]> {
    if data.len() < BATCH_HEADER_SIZE || le32(data) != BATCH_MAGIC {
        return None;
    }

    let end = BATCH_HEADER_SIZE + le32(&data[4..]) as usize;
    data.get(BATCH_HEADER_SIZE..end)
}

pub(crate) fn whole_batch(data: &[u8]) -> Option<&[u8]> {
    let payload = batch_payload(data)?;

    (!payload.is_empty() && crc32c::checksum(payload) == le32(&data[8..])).then_some(payload)
}

pub(crate) fn is_empty_batch(data: &[u8]) -> bool {
    data.len() >= BATCH_HEADER_SIZE
        && le32(data) == BATCH_MAGIC
        && data[4..BATCH_HEADER_SIZE].iter().all(|b| *b == 0)
}

#[cold]
fn check_records(payload: &[u8], at: Position) -> Result<Recovery, Error> {
    let mut found = Recovery {
        size: BATCH_HEADER_SIZE + payload.len(),
        lsns: (0, 0),
        records: 0,
    };
    let mut in_order = true;
    let mut pos = 0;
    while pos < payload.len() {
        let rest = &payload[pos..];
        let kind = Kind(rest[0]);
        if !kind.is_known() {
            let lsn = rest
                .get(1..9)
                .map_or([0; 8], |b| [b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
            return Err(Error::UnknownKind {
                kind,
                lsn: u64::from_le_bytes(lsn),
                segment: at.segment,
                offset: at.offset,
            });
        }

        let Ok((r, n)) = decode_record(rest) else {
            return Err(Error::UnreadableBatch(at));
        };
        if found.records == 0 {
            found.lsns.0 = r.lsn;
        } else if r.lsn != found.lsns.1.wrapping_add(1) {
            in_order = false;
        }
        found.lsns.1 = r.lsn;
        found.records += 1;
        pos += n;
    }

    if !in_order {
        return Err(Error::UnreadableBatch(at));
    }

    Ok(found)
}

pub(crate) fn recover_batch(
    data: &[u8],
    segment: u32,
    offset: u32,
    found: &Recovery,
) -> Result<Vec<Record>, Error> {
    let mut recs = Vec::with_capacity(found.records);
    let mut pos = BATCH_HEADER_SIZE;
    while pos < found.size {
        let (mut r, n) = decode_record(&data[pos..found.size])?;
        pos += n;
        r.loc = Location {
            segment,
            offset: offset.wrapping_add((pos - r.value.len()) as u32),
            length: r.value.len() as u32,
        };
        recs.push(r);
    }

    Ok(recs)
}

#[derive(Default)]
pub(crate) struct Checked {
    pub(crate) recoverable: bool,
    pub(crate) damaged_at: Option<u32>,
}

pub(crate) fn check_batches(data: &[u8], segment: u32) -> Result<Checked, Error> {
    let mut checked = Checked::default();
    let mut pos = SEGMENT_HEADER_SIZE;
    while pos < data.len() {
        pos += match read_batch(&data[pos..], segment, pos as u32)? {
            Batch::Read(_, n) => n,
            Batch::Recoverable(found) => {
                checked.recoverable = true;
                found.size
            }
            Batch::Damaged(_) => {
                checked.damaged_at = Some(pos as u32);
                break;
            }
        };
    }

    Ok(checked)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Location {
    pub segment: u32,
    pub offset: u32,
    pub length: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Position {
    pub segment: u32,
    pub offset: u32,
}

impl Position {
    pub fn less(&self, o: &Position) -> bool {
        if self.segment != o.segment {
            return self.segment < o.segment;
        }

        self.offset < o.offset
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Record {
    pub kind: Kind,
    pub lsn: u64,
    pub r#gen: u64,
    pub expires_at: i64,
    pub entity: Vec<u8>,
    pub key: Vec<u8>,
    pub value: Vec<u8>,
    pub loc: Location,
}

pub(crate) const SEGMENT_MAGIC: &[u8; 8] = b"ELYSLOG1";
pub(crate) const SEGMENT_HEADER_SIZE: usize = 16;
pub(crate) const SEGMENT_VERSION: u32 = 1;
pub(crate) const BATCH_MAGIC: u32 = 0x3142_4c45;
pub(crate) const BATCH_HEADER_SIZE: usize = 16;
pub(crate) const MAX_RECORDS_IN_BATCH: usize = 1 << 24;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    Closed,
    Corrupt,
    TornBatch,
    BadSegment,
    SegmentMismatch {
        header: u32,
        file: u32,
    },
    TooLarge(usize),
    ShortWrite {
        segment: u32,
        n: usize,
        len: usize,
    },
    ShortRead(u32),
    Damaged(u32),
    StillActive(u32),
    SegmentHoldsData {
        segment: u32,
        path: PathBuf,
    },
    UnlistedSegment(u32),
    UnwrittenAtClose,
    UnknownKind {
        kind: Kind,
        lsn: u64,
        segment: u32,
        offset: u32,
    },
    UnreadableBatch(Position),
    SetAsideOnFullDisk,
}

pub const ERR_CLOSED: Error = Error::Closed;
pub const ERR_CORRUPT: Error = Error::Corrupt;
pub const ERR_TORN_BATCH: Error = Error::TornBatch;
pub const ERR_BAD_SEGMENT: Error = Error::BadSegment;

static BAD_SEGMENT: Error = Error::BadSegment;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Closed => f.write_str("journal: closed"),
            Error::Corrupt => f.write_str("journal: corrupt batch"),
            Error::TornBatch => f.write_str("journal: torn batch"),
            Error::BadSegment => f.write_str("journal: not a segment file"),
            Error::SegmentMismatch { header, file } => write!(
                f,
                "journal: not a segment file: header names segment {header}, file is {file}"
            ),
            Error::TooLarge(n) => write!(f, "journal: batch of {n} bytes is too large"),
            Error::ShortWrite { segment, n, len } => write!(
                f,
                "journal: short write on segment {segment} ({n} of {len} bytes)"
            ),
            Error::ShortRead(segment) => write!(f, "journal: short read on segment {segment}"),
            Error::Damaged(segment) => {
                write!(f, "journal: damaged document on segment {segment}")
            }
            Error::StillActive(segment) => {
                write!(f, "journal: segment {segment} is still active")
            }
            Error::SegmentHoldsData { segment, .. } => {
                write!(f, "log segment {segment} already holds data")
            }
            Error::UnlistedSegment(segment) => {
                write!(
                    f,
                    "segment {segment} exists but the log folder does not list it"
                )
            }
            Error::UnwrittenAtClose => f.write_str("journal: unwritten data at close"),
            Error::UnknownKind {
                kind,
                lsn,
                segment,
                offset,
            } => write!(
                f,
                "journal: unknown record type {} at lsn {lsn} (segment {segment}, offset {offset}): this version cannot read this log, start the version that wrote it",
                kind.0
            ),
            Error::UnreadableBatch(at) => write!(
                f,
                "journal: unreadable batch (segment {}, offset {})",
                at.segment, at.offset
            ),
            Error::SetAsideOnFullDisk => f.write_str(
                "cannot start: the disk is full. The start of a log segment is empty, and the log files after it must be set aside before new writes are accepted. No data was deleted: free some disk space, then start again",
            ),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::SegmentMismatch { .. } => Some(&BAD_SEGMENT),
            _ => None,
        }
    }
}

pub(crate) fn batch_fits(count: usize) -> bool {
    count <= MAX_RECORDS_IN_BATCH
}

pub(crate) fn batch_size(recs: &[Record]) -> usize {
    let mut size = BATCH_HEADER_SIZE;
    for r in recs {
        size += record_size(r);
    }

    size
}

pub(crate) fn append_batch(
    dst: &mut Vec<u8>,
    recs: &mut [Record],
    first_lsn: u64,
    base: u32,
    segment: u32,
) {
    let start = dst.len();
    dst.resize(start + BATCH_HEADER_SIZE, 0);
    for (i, r) in recs.iter_mut().enumerate() {
        r.lsn = first_lsn.wrapping_add(i as u64);
        dst.push(r.kind.0);
        dst.extend_from_slice(&r.lsn.to_le_bytes());
        binary::append_uvarint(dst, r.r#gen);
        binary::append_varint(dst, r.expires_at);
        binary::append_uvarint(dst, r.entity.len() as u64);
        dst.extend_from_slice(&r.entity);
        binary::append_uvarint(dst, r.key.len() as u64);
        dst.extend_from_slice(&r.key);
        binary::append_uvarint(dst, r.value.len() as u64);
        r.loc = Location {
            segment,
            offset: base.wrapping_add((dst.len() - start) as u32),
            length: r.value.len() as u32,
        };
        dst.extend_from_slice(&r.value);
    }

    let payload_len = dst.len() - start - BATCH_HEADER_SIZE;
    let crc = crc32c::checksum(&dst[start + BATCH_HEADER_SIZE..]);
    dst[start..start + 4].copy_from_slice(&BATCH_MAGIC.to_le_bytes());
    dst[start + 4..start + 8].copy_from_slice(&(payload_len as u32).to_le_bytes());
    dst[start + 8..start + 12].copy_from_slice(&crc.to_le_bytes());
    dst[start + 12..start + 16].copy_from_slice(&(recs.len() as u32).to_le_bytes());
}

pub(crate) fn holds_key_value(
    data: &[u8],
    loc: Location,
    lsn: u64,
    expires_at: i64,
    key: &[u8],
    head: &mut Vec<u8>,
) -> bool {
    head.clear();
    head.extend_from_slice(&lsn.to_le_bytes());
    binary::append_uvarint(head, 0);
    binary::append_varint(head, expires_at);
    binary::append_uvarint(head, 0);
    binary::append_uvarint(head, key.len() as u64);
    head.extend_from_slice(key);
    binary::append_uvarint(head, u64::from(loc.length));

    let end = loc.offset as usize;
    let Some(before) = end
        .checked_sub(head.len() + 1)
        .and_then(|start| data.get(start..end))
    else {
        return false;
    };

    (before[0] == KIND_KV_PUT.0 || before[0] == KIND_KV_MOVE.0) && before[1..] == head[..]
}

pub(crate) fn record_size(r: &Record) -> usize {
    1 + 8
        + 3 * binary::MAX_VARINT_LEN64
        + r.entity.len()
        + r.key.len()
        + r.value.len()
        + binary::MAX_VARINT_LEN64
}

fn uvarint_len(x: u64) -> usize {
    (u64::BITS - (x | 1).leading_zeros()).div_ceil(7) as usize
}

#[doc(hidden)]
pub fn encoded_len(
    generation: u64,
    expires_at: i64,
    entity: usize,
    key: usize,
    value: usize,
) -> usize {
    let zigzag = ((expires_at << 1) ^ (expires_at >> 63)) as u64;

    1 + 8
        + uvarint_len(generation)
        + uvarint_len(zigzag)
        + uvarint_len(entity as u64)
        + entity
        + uvarint_len(key as u64)
        + key
        + uvarint_len(value as u64)
        + value
}

pub(crate) fn segment_header(id: u32) -> [u8; SEGMENT_HEADER_SIZE] {
    let mut h = [0u8; SEGMENT_HEADER_SIZE];
    h[..8].copy_from_slice(SEGMENT_MAGIC);
    h[8..12].copy_from_slice(&id.to_le_bytes());
    h[12..16].copy_from_slice(&SEGMENT_VERSION.to_le_bytes());

    h
}

fn le32(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

pub(crate) fn check_segment_header(h: &[u8], id: u32) -> Result<(), Error> {
    if h.len() < SEGMENT_HEADER_SIZE || &h[..8] != SEGMENT_MAGIC {
        return Err(Error::BadSegment);
    }

    let got = le32(&h[8..]);
    if got != id {
        return Err(Error::SegmentMismatch {
            header: got,
            file: id,
        });
    }

    Ok(())
}

pub(crate) fn decode_batch(
    data: &[u8],
    segment: u32,
    base: u32,
) -> Result<(Vec<Record>, usize), Error> {
    if data.len() < BATCH_HEADER_SIZE {
        return Err(Error::TornBatch);
    }

    if le32(&data[0..]) != BATCH_MAGIC {
        return Err(Error::Corrupt);
    }

    let payload_len = le32(&data[4..]) as usize;
    if BATCH_HEADER_SIZE + payload_len > data.len() {
        return Err(Error::TornBatch);
    }

    let payload = &data[BATCH_HEADER_SIZE..BATCH_HEADER_SIZE + payload_len];
    if crc32c::checksum(payload) != le32(&data[8..]) {
        return Err(Error::Corrupt);
    }

    let count = le32(&data[12..]) as usize;
    if count > MAX_RECORDS_IN_BATCH {
        return Err(Error::Corrupt);
    }

    let mut recs = Vec::with_capacity(count.min(payload_len / 14 + 1));
    let mut pos = 0;
    for _ in 0..count {
        let (mut r, n) = decode_record(&payload[pos..])?;

        let value_start = base.wrapping_add((BATCH_HEADER_SIZE + pos + n - r.value.len()) as u32);
        r.loc = Location {
            segment,
            offset: value_start,
            length: r.value.len() as u32,
        };
        recs.push(r);
        pos += n;
    }

    if pos != payload.len() {
        return Err(Error::Corrupt);
    }

    Ok((recs, BATCH_HEADER_SIZE + payload_len))
}

fn decode_record(b: &[u8]) -> Result<(Record, usize), Error> {
    let mut r = Record::default();
    if b.len() < 9 {
        return Err(Error::Corrupt);
    }

    r.kind = Kind(b[0]);
    r.lsn = u64::from_le_bytes([b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8]]);
    let mut pos = 9;

    let (generation, n) = binary::uvarint(&b[pos..]);
    if n <= 0 {
        return Err(Error::Corrupt);
    }
    r.r#gen = generation;
    pos += n as usize;

    let (exp, n) = binary::varint(&b[pos..]);
    if n <= 0 {
        return Err(Error::Corrupt);
    }
    r.expires_at = exp;
    pos += n as usize;

    let (entity, n) = read_bytes(&b[pos..]).ok_or(Error::Corrupt)?;
    r.entity = entity.to_vec();
    pos += n;

    let (key, n) = read_bytes(&b[pos..]).ok_or(Error::Corrupt)?;
    r.key = key.to_vec();
    pos += n;

    let (value, n) = read_bytes(&b[pos..]).ok_or(Error::Corrupt)?;
    r.value = value.to_vec();
    pos += n;

    Ok((r, pos))
}

fn read_bytes(b: &[u8]) -> Option<(&[u8], usize)> {
    let (l, n) = binary::uvarint(b);
    if n <= 0 || ((b.len() - n as usize) as u64) < l {
        return None;
    }

    let n = n as usize;
    let l = l as usize;
    Some((&b[n..n + l], n + l))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_a_batch_is_read_the_same_way_twice() {
        let record = |n: u8| Record {
            kind: Kind(n),
            r#gen: u64::from(n) * 100,
            expires_at: -i64::from(n),
            entity: vec![b'e'; usize::from(n)],
            key: vec![b'k'; usize::from(n) * 20],
            value: vec![n; usize::from(n) * 30],
            ..Record::default()
        };
        let mut recs: Vec<Record> = (1..=12).map(record).collect();
        let mut data = Vec::new();
        append_batch(&mut data, &mut recs, 41, 700, 3);

        let Ok((decoded, n)) = decode_batch(&data, 3, 700) else {
            panic!("the batch cannot be decoded");
        };
        let at = Position {
            segment: 3,
            offset: 700,
        };
        let Some(Ok(found)) = whole_batch(&data).map(|payload| check_records(payload, at)) else {
            panic!("the batch cannot be checked");
        };

        assert_eq!((found.size, found.lsns), (n, (41, 52)));
        assert_eq!(recover_batch(&data, 3, 700, &found).as_ref(), Ok(&decoded));
        assert_eq!(decoded, recs);
    }

    #[test]
    fn test_a_key_value_is_recognised_only_behind_its_own_record() {
        let mut recs: Vec<Record> = [(KIND_KV_PUT, 0), (KIND_KV_MOVE, 2_693_739_021)]
            .into_iter()
            .map(|(kind, expires_at)| Record {
                kind,
                expires_at,
                key: vec![b'k'; 200],
                value: vec![b'v'; 300],
                ..Record::default()
            })
            .collect();
        let mut data = vec![0; 700];
        append_batch(&mut data, &mut recs, 41, 700, 3);

        let mut head = Vec::new();
        for r in &recs {
            let mut holds = |loc, lsn, expires_at, key: &[u8]| {
                holds_key_value(&data, loc, lsn, expires_at, key, &mut head)
            };
            assert!(holds(r.loc, r.lsn, r.expires_at, &r.key));
            assert!(!holds(r.loc, r.lsn + 1, r.expires_at, &r.key));
            assert!(!holds(r.loc, r.lsn, r.expires_at + 1, &r.key));
            assert!(!holds(r.loc, r.lsn, r.expires_at, b"other"));
            for loc in [
                Location {
                    length: r.loc.length - 1,
                    ..r.loc
                },
                Location {
                    offset: r.loc.offset + 1,
                    ..r.loc
                },
                Location { offset: 3, ..r.loc },
            ] {
                assert!(!holds(loc, r.lsn, r.expires_at, &r.key), "{loc:?}");
            }
        }
    }

    #[test]
    fn test_a_batch_over_the_limit_does_not_fit() {
        assert!(batch_fits(MAX_RECORDS_IN_BATCH));
        assert!(!batch_fits(MAX_RECORDS_IN_BATCH + 1));
    }
}

use std::borrow::Cow;
use std::ops::Deref;

use crate::gocompat::binary;

use super::record::{Error, Location};

const RENAMED: &[u8] = "\u{FFFD}".as_bytes();
const BEFORE_NAME: usize = 8 + binary::MAX_VARINT_LEN64 + 1;

pub struct Expected<'a> {
    pub entity: &'a [u8],
    pub id: &'a [u8],
    pub lsn: u64,
}

#[derive(Debug)]
pub struct Document<'a> {
    bytes: Cow<'a, [u8]>,
    start: usize,
}

impl Deref for Document<'_> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.bytes[self.start..]
    }
}

impl Expected<'_> {
    pub(super) fn widen(&self, loc: Location) -> Result<(Location, usize), Error> {
        let mut head =
            uvarint_len(self.id.len()) + self.id.len() + uvarint_len(loc.length as usize);
        if !self.renamed() {
            head += BEFORE_NAME + uvarint_len(self.entity.len()) + self.entity.len();
        }

        let wide = u32::try_from(head).ok().and_then(|h| {
            Some(Location {
                segment: loc.segment,
                offset: loc.offset.checked_sub(h)?,
                length: loc.length.checked_add(h)?,
            })
        });

        wide.map(|wide| (wide, head))
            .ok_or(Error::Damaged(loc.segment))
    }

    pub(super) fn check<'a>(
        &self,
        bytes: Cow<'a, [u8]>,
        head: usize,
        loc: Location,
    ) -> Result<Document<'a>, Error> {
        if !bytes.get(..head).is_some_and(|h| self.holds(h, loc.length)) {
            return Err(Error::Damaged(loc.segment));
        }

        Ok(Document { bytes, start: head })
    }

    fn renamed(&self) -> bool {
        self.entity.windows(RENAMED.len()).any(|w| w == RENAMED)
    }

    fn holds(&self, head: &[u8], length: u32) -> bool {
        let Some(rest) = strip_uvarint(head, length as usize)
            .and_then(|rest| rest.strip_suffix(self.id))
            .and_then(|rest| strip_uvarint(rest, self.id.len()))
        else {
            return false;
        };

        rest.is_empty()
            || rest
                .strip_suffix(self.entity)
                .and_then(|rest| strip_uvarint(rest, self.entity.len()))
                .and_then(|rest| rest.strip_suffix(&[0]))
                .and_then(strip_generation)
                .is_some_and(|rest| rest.ends_with(&self.lsn.to_le_bytes()))
    }
}

fn uvarint_len(value: usize) -> usize {
    (usize::BITS - (value | 1).leading_zeros()).div_ceil(7) as usize
}

fn strip_uvarint(bytes: &[u8], mut value: usize) -> Option<&[u8]> {
    let mut encoded = [0u8; binary::MAX_VARINT_LEN64];
    let mut n = 0;
    while value >= 0x80 {
        encoded[n] = value as u8 | 0x80;
        value >>= 7;
        n += 1;
    }
    encoded[n] = value as u8;

    bytes.strip_suffix(&encoded[..=n])
}

fn strip_generation(bytes: &[u8]) -> Option<&[u8]> {
    let (&last, mut rest) = bytes.split_last()?;
    for _ in 1..binary::MAX_VARINT_LEN64 {
        match rest.split_last() {
            Some((&byte, before)) if byte >= 0x80 => rest = before,
            _ => break,
        }
    }

    (last < 0x80).then_some(rest)
}

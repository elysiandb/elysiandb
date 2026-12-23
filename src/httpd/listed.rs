use std::io::{self, Write};
use std::sync::Arc;

use super::conn::SEND_BLOCK;

const FRAMING_ROOM: usize = 16;
const BLOCK_DATA: usize = SEND_BLOCK - FRAMING_ROOM;

pub(crate) enum Listed {
    Parts(Vec<Arc<[u8]>>),
    Whole(Vec<u8>),
}

fn segment(parts: &[Arc<[u8]>], index: usize) -> Option<&[u8]> {
    let count = if parts.is_empty() {
        2
    } else {
        parts.len() * 2 + 1
    };
    if index >= count {
        return None;
    }
    if index == 0 {
        return Some(b"[");
    }
    if index == count - 1 {
        return Some(b"]");
    }
    if (index - 1) % 2 == 1 {
        return Some(b",");
    }
    parts.get((index - 1) / 2).map(|p| &**p)
}

impl Listed {
    pub(crate) fn len(&self) -> usize {
        match self {
            Listed::Whole(body) => body.len(),
            Listed::Parts(parts) => {
                let data: usize = parts.iter().map(|p| p.len()).sum();
                data + parts.len().saturating_sub(1) + 2
            }
        }
    }

    pub(crate) fn write_to(&self, w: &mut dyn Write) -> io::Result<u64> {
        match self {
            Listed::Whole(body) => {
                w.write_all(body)?;
                Ok(body.len() as u64)
            }
            Listed::Parts(parts) => {
                let mut written = 0;
                let mut index = 0;
                while let Some(piece) = segment(parts, index) {
                    w.write_all(piece)?;
                    written += piece.len() as u64;
                    index += 1;
                }
                Ok(written)
            }
        }
    }
}

pub(crate) struct Feed {
    listed: Listed,
    index: usize,
    offset: usize,
    tail: Vec<u8>,
    done: bool,
}

impl Feed {
    pub(crate) fn new(listed: Listed, tail: Vec<u8>) -> Feed {
        Feed {
            listed,
            index: 0,
            offset: 0,
            tail,
            done: false,
        }
    }

    pub(crate) fn fill(&mut self, out: &mut Vec<u8>) -> bool {
        if self.done {
            return false;
        }
        match &mut self.listed {
            Listed::Whole(body) => {
                *out = std::mem::take(body);
                self.done = true;
            }
            Listed::Parts(parts) => {
                let mut data = Vec::with_capacity(BLOCK_DATA);
                while data.len() < BLOCK_DATA {
                    let Some(piece) = segment(parts, self.index) else {
                        self.done = true;
                        break;
                    };
                    let rest = piece.get(self.offset..).unwrap_or_default();
                    let n = rest.len().min(BLOCK_DATA - data.len());
                    data.extend_from_slice(rest.get(..n).unwrap_or_default());
                    self.offset += n;
                    if self.offset >= piece.len() {
                        self.index += 1;
                        self.offset = 0;
                    }
                }
                out.clear();
                if !data.is_empty() {
                    out.extend_from_slice(format!("{:x}\r\n", data.len()).as_bytes());
                    out.extend_from_slice(&data);
                    out.extend_from_slice(b"\r\n");
                }
                if segment(parts, self.index).is_none() {
                    self.done = true;
                }
                if self.done {
                    out.extend_from_slice(&self.tail);
                }
            }
        }
        !out.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unchunked(mut body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let end = body.windows(2).position(|w| w == b"\r\n").expect("size");
            let size = std::str::from_utf8(&body[..end]).expect("size");
            let size = usize::from_str_radix(size, 16).expect("a number");
            body = &body[end + 2..];
            if size == 0 {
                assert_eq!(body, b"\r\n");
                return out;
            }
            out.extend_from_slice(&body[..size]);
            assert_eq!(&body[size..size + 2], b"\r\n");
            body = &body[size + 2..];
        }
    }

    fn sizes() -> Vec<Vec<usize>> {
        vec![
            vec![],
            vec![1],
            vec![3, 0, 5],
            vec![BLOCK_DATA - 1],
            vec![BLOCK_DATA - 2],
            vec![BLOCK_DATA * 3 + 7, 1],
            vec![1000; 200],
        ]
    }

    #[test]
    fn test_blocks_carry_the_same_list_as_the_pieces_written_at_once() {
        for sizes in sizes() {
            let parts: Vec<Arc<[u8]>> = sizes
                .iter()
                .enumerate()
                .map(|(i, &n)| Arc::from(vec![b'a' + (i % 26) as u8; n]))
                .collect();
            let mut want = Vec::new();
            let listed = Listed::Parts(parts.clone());
            listed.write_to(&mut want).expect("write the list");
            assert_eq!(listed.len(), want.len(), "{sizes:?}");

            let mut feed = Feed::new(Listed::Parts(parts), b"0\r\n\r\n".to_vec());
            let mut block = Vec::new();
            let mut all = Vec::new();
            while feed.fill(&mut block) {
                assert!(block.len() <= SEND_BLOCK + 5, "{}", block.len());
                all.extend_from_slice(&block);
            }

            assert_eq!(unchunked(&all), want, "{sizes:?}");
        }
    }
}

use std::cell::RefCell;

use super::bytesconv::{MAX_HEX_INT_CHARS, hex2int};
use super::header::{RequestHeader, TrailerError};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    More,
    Go,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stage {
    Idle,
    Head,
    Fixed { total: usize },
    Chunked(Chunks),
    Ready,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Chunks {
    pub(crate) pos: usize,
    pub(crate) body: usize,
    pub(crate) max: usize,
    pub(crate) limit: usize,
    pub(crate) last: bool,
}

thread_local! {
    static SCRATCH: RefCell<RequestHeader> = RefCell::new(RequestHeader::new());
}

pub(crate) fn with_scratch<T>(f: impl FnOnce(&mut RequestHeader) -> T) -> T {
    SCRATCH.with(|h| {
        let mut h = h.borrow_mut();
        h.reset();
        f(&mut h)
    })
}

impl Chunks {
    pub(crate) fn scan(&mut self, buf: &[u8], window: usize) -> Verdict {
        if buf.len() >= self.limit {
            return Verdict::Go;
        }
        loop {
            if self.last {
                return trailer(&buf[self.pos.min(buf.len())..], window);
            }
            let mut i = self.pos;
            let mut digits = 0;
            let mut size: usize = 0;
            loop {
                let Some(&c) = buf.get(i) else {
                    return Verdict::More;
                };
                let k = hex2int(c);
                if k == 16 {
                    if digits == 0 {
                        return Verdict::Go;
                    }
                    break;
                }
                if digits >= MAX_HEX_INT_CHARS {
                    return Verdict::Go;
                }
                size = (size << 4) | usize::from(k);
                digits += 1;
                i += 1;
            }
            loop {
                match buf.get(i) {
                    None => return Verdict::More,
                    Some(b'\r') => break,
                    Some(b'\n') => return Verdict::Go,
                    Some(_) => i += 1,
                }
            }
            i += 1;
            match buf.get(i) {
                None => return Verdict::More,
                Some(b'\n') => i += 1,
                Some(_) => return Verdict::Go,
            }
            if size == 0 {
                self.pos = i;
                self.last = true;
                continue;
            }
            if size > self.max || self.body + size > self.max {
                return Verdict::Go;
            }
            let end = i + size + 2;
            if buf.len() < end {
                return Verdict::More;
            }
            if &buf[end - 2..end] != b"\r\n" {
                return Verdict::Go;
            }
            self.pos = end;
            self.body += size;
        }
    }
}

fn trailer(rest: &[u8], window: usize) -> Verdict {
    if rest.is_empty() {
        return Verdict::More;
    }
    let seen = &rest[..rest.len().min(window)];
    match with_scratch(|h| h.parse_trailer_section(seen)) {
        Err(TrailerError::NeedMore) if seen.len() < window => Verdict::More,
        _ => Verdict::Go,
    }
}

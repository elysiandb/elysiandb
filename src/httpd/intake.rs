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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum SizeLine {
    #[default]
    Digits,
    Extension,
    Feed,
    Data {
        end: usize,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Chunks {
    pub(crate) pos: usize,
    pub(crate) body: usize,
    pub(crate) max: usize,
    pub(crate) limit: usize,
    pub(crate) last: bool,
    pub(crate) at: usize,
    pub(crate) digits: usize,
    pub(crate) size: usize,
    pub(crate) line: SizeLine,
    #[cfg(test)]
    pub(crate) examined: usize,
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
        let mut i = self.at.max(self.pos);
        loop {
            if self.last {
                return trailer(&buf[self.pos.min(buf.len())..], window);
            }
            match self.line {
                SizeLine::Digits => {
                    let Some(c) = self.byte(buf, i) else {
                        return Verdict::More;
                    };
                    let k = hex2int(c);
                    if k == 16 {
                        if self.digits == 0 {
                            return Verdict::Go;
                        }
                        self.line = SizeLine::Extension;
                        continue;
                    }
                    if self.digits >= MAX_HEX_INT_CHARS {
                        return Verdict::Go;
                    }
                    self.size = (self.size << 4) | usize::from(k);
                    self.digits += 1;
                    i += 1;
                    self.at = i;
                }
                SizeLine::Extension => match self.byte(buf, i) {
                    None => return Verdict::More,
                    Some(b'\r') => {
                        i += 1;
                        self.at = i;
                        self.line = SizeLine::Feed;
                    }
                    Some(b'\n') => return Verdict::Go,
                    Some(_) => {
                        i += 1;
                        self.at = i;
                    }
                },
                SizeLine::Feed => match self.byte(buf, i) {
                    None => return Verdict::More,
                    Some(b'\n') => {
                        i += 1;
                        self.at = i;
                        if self.size == 0 {
                            self.pos = i;
                            self.last = true;
                            continue;
                        }
                        if self.size > self.max || self.body + self.size > self.max {
                            return Verdict::Go;
                        }
                        self.line = SizeLine::Data {
                            end: i + self.size + 2,
                        };
                    }
                    Some(_) => return Verdict::Go,
                },
                SizeLine::Data { end } => {
                    if buf.len() < end {
                        return Verdict::More;
                    }
                    if &buf[end - 2..end] != b"\r\n" {
                        return Verdict::Go;
                    }
                    self.pos = end;
                    self.at = end;
                    self.body += self.size;
                    self.size = 0;
                    self.digits = 0;
                    self.line = SizeLine::Digits;
                    i = end;
                }
            }
        }
    }

    pub(crate) fn reach(&self, len: usize, beyond: usize) -> usize {
        match self.line {
            SizeLine::Data { end } => end.saturating_sub(len).saturating_add(beyond),
            _ => beyond,
        }
    }

    fn byte(&mut self, buf: &[u8], i: usize) -> Option<u8> {
        let c = buf.get(i).copied();
        #[cfg(test)]
        if c.is_some() {
            self.examined += 1;
        }
        c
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

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &[u8] = b"POST /c HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n";
    const WINDOW: usize = 64 << 10;

    fn start(max: usize) -> Chunks {
        Chunks {
            pos: HEAD.len(),
            max,
            limit: limit(max),
            ..Chunks::default()
        }
    }

    fn limit(max: usize) -> usize {
        HEAD.len() + max * 2 + 4096
    }

    fn reference(buf: &[u8], max: usize) -> Verdict {
        if buf.len() >= limit(max) {
            return Verdict::Go;
        }
        let mut pos = HEAD.len();
        let mut body = 0usize;
        let mut last = false;
        loop {
            if last {
                return trailer(&buf[pos.min(buf.len())..], WINDOW);
            }
            let mut i = pos;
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
                pos = i;
                last = true;
                continue;
            }
            if size > max || body + size > max {
                return Verdict::Go;
            }
            let end = i + size + 2;
            if buf.len() < end {
                return Verdict::More;
            }
            if &buf[end - 2..end] != b"\r\n" {
                return Verdict::Go;
            }
            pos = end;
            body += size;
        }
    }

    fn message(body: &[u8]) -> Vec<u8> {
        [HEAD, body].concat()
    }

    fn cuts(len: usize, steps: &[usize]) -> Vec<usize> {
        let mut out = vec![HEAD.len()];
        let mut p = HEAD.len();
        let mut k = 0;
        while p < len {
            p = (p + steps[k % steps.len()]).min(len);
            out.push(p);
            k += 1;
        }
        out
    }

    fn mixed_steps(seed: u64) -> Vec<usize> {
        let mut x = seed;
        (0..64)
            .map(|_| {
                x = x
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                1 + ((x >> 33) % 40) as usize
            })
            .collect()
    }

    fn cases() -> Vec<(Vec<u8>, usize, Verdict)> {
        let big = 1 << 20;
        vec![
            (message(b"5\r\nhello\r\n0\r\n\r\n"), big, Verdict::Go),
            (
                message(
                    b"5;ext=1;q=\"x\"\r\nhello\r\n3 ; a\r\nabc\r\n0;z\r\nX-T: 1\r\nX-U: 2\r\n\r\n",
                ),
                big,
                Verdict::Go,
            ),
            (
                message(b"A\r\n0123456789\r\na\r\n0123456789\r\n0\r\n\r\n"),
                big,
                Verdict::Go,
            ),
            (
                message(
                    format!(
                        "10;{}\r\n0123456789abcdef\r\n0;{}\r\nX-T: 1\r\n\r\n",
                        "e".repeat(3000),
                        "f".repeat(500)
                    )
                    .as_bytes(),
                ),
                big,
                Verdict::Go,
            ),
            (message(b"000005\r\nhello\r\n0\r\n\r\n"), big, Verdict::Go),
            (
                message(b"1\r\nx\r\n0\r\n\r\nGET / HTTP/1.1\r\nHost: h\r\n\r\n"),
                big,
                Verdict::Go,
            ),
            (message(b"5\r\nhello\r\n3\r\nab"), big, Verdict::More),
            (message(b"5;a=b"), big, Verdict::More),
            (message(b"5\r\nhelloXX0\r\n\r\n"), big, Verdict::Go),
            (message(b"5;a\nhello\r\n0\r\n\r\n"), big, Verdict::Go),
            (message(b"\r\n"), big, Verdict::Go),
            (message(b"1111111111111111\r\n"), big, Verdict::Go),
            (message(b"5\rXhello\r\n0\r\n\r\n"), big, Verdict::Go),
            (message(b"zz\r\n"), big, Verdict::Go),
            (message(b"100001\r\nabc"), big, Verdict::Go),
            (
                message(b"5\r\nhello\r\n4\r\nabcd\r\n0\r\n\r\n"),
                8,
                Verdict::Go,
            ),
        ]
    }

    #[test]
    fn scan_same_for_any_split() {
        let mut patterns: Vec<Vec<usize>> = vec![
            vec![1],
            vec![2],
            vec![3],
            vec![5],
            vec![7],
            vec![13],
            vec![64],
            vec![1000],
            vec![1, 2, 3, 5, 8, 13, 21, 34],
            vec![17, 1, 1, 4, 250, 2],
        ];
        patterns.extend((1..=6).map(mixed_steps));
        for (n, (buf, max, want)) in cases().into_iter().enumerate() {
            let mut whole = start(max);
            assert_eq!(whole.scan(&buf, WINDOW), want, "case {n}");
            assert_eq!(reference(&buf, max), want, "case {n}");
            for steps in &patterns {
                let mut c = start(max);
                let mut got = Verdict::More;
                for p in cuts(buf.len(), steps) {
                    got = c.scan(&buf[..p], WINDOW);
                    assert_eq!(got, reference(&buf[..p], max), "case {n} {steps:?} at {p}");
                    if got == Verdict::Go {
                        break;
                    }
                }
                assert_eq!(got, want, "case {n} {steps:?}");
                if want == Verdict::More {
                    assert_eq!(
                        (c.pos, c.body, c.last, c.at, c.digits, c.size, c.line),
                        (
                            whole.pos,
                            whole.body,
                            whole.last,
                            whole.at,
                            whole.digits,
                            whole.size,
                            whole.line
                        ),
                        "case {n} {steps:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn scan_resumes_where_it_stopped() {
        let mut body = b"1;".to_vec();
        body.extend(std::iter::repeat_n(b'e', 16 << 10));
        body.extend_from_slice(b"\r\nx\r\n0\r\n\r\n");
        let buf = message(&body);
        let mut c = start(1 << 20);
        let mut got = Verdict::More;
        for p in cuts(buf.len(), &[7]) {
            got = c.scan(&buf[..p], WINDOW);
        }
        assert_eq!(got, Verdict::Go);
        let received = buf.len() - HEAD.len();
        assert!(c.examined >= 16 << 10, "{}", c.examined);
        assert!(c.examined <= received + 8, "{} {received}", c.examined);

        let mut line = b"4000;".to_vec();
        line.extend(std::iter::repeat_n(b'e', 4 << 10));
        line.extend_from_slice(b"\r\n");
        let mut body = line.clone();
        body.extend(std::iter::repeat_n(b'd', 0x4000));
        body.extend_from_slice(b"\r\n0\r\n\r\n");
        let buf = message(&body);
        let mut c = start(1 << 20);
        let after_line = HEAD.len() + line.len();
        assert_eq!(c.scan(&buf[..after_line], WINDOW), Verdict::More);
        let seen = c.examined;
        assert!(seen >= line.len() - 2, "{seen}");
        assert_eq!(c.line, SizeLine::Data { end: buf.len() - 5 });
        let mut got = Verdict::More;
        let mut p = after_line;
        while p < buf.len() {
            p = (p + 5).min(buf.len());
            got = c.scan(&buf[..p], WINDOW);
        }
        assert_eq!(got, Verdict::Go);
        assert!(c.examined - seen <= 8, "{} {seen}", c.examined);
        let received = buf.len() - HEAD.len();
        assert!(c.examined <= received + 8, "{} {received}", c.examined);
    }

    #[test]
    fn reach_stops_a_little_past_the_current_chunk() {
        let body = [b"10\r\n".as_slice(), &[b'd'; 16], b"\r\n0\r\n\r\n"].concat();
        let buf = message(&body);
        let mut c = start(1 << 20);
        let in_line = HEAD.len() + 1;
        assert_eq!(c.scan(&buf[..in_line], WINDOW), Verdict::More);
        assert_eq!(c.reach(in_line, 100), 100);

        let in_data = HEAD.len() + 7;
        assert_eq!(c.scan(&buf[..in_data], WINDOW), Verdict::More);
        let end = HEAD.len() + 22;
        assert_eq!(c.line, SizeLine::Data { end });
        assert_eq!(c.reach(in_data, 100), end - in_data + 100);

        let in_trailer = end + 3;
        assert_eq!(c.scan(&buf[..in_trailer], WINDOW), Verdict::More);
        assert!(c.last);
        assert_eq!(c.reach(in_trailer, 100), 100);
    }
}

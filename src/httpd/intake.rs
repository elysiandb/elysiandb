use std::cell::RefCell;

use super::bytesconv::{MAX_HEX_INT_CHARS, hex2int, index_byte, index_of};
use super::header::{RequestHeader, TrailerError};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    More,
    Go,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stage {
    Idle,
    Head(Heading),
    Fixed { total: usize },
    Chunked(Chunks),
    Ready,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum SizeLine {
    #[default]
    Digits,
    Space,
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
    pub(crate) trail: usize,
    #[cfg(test)]
    pub(crate) examined: usize,
    #[cfg(test)]
    pub(crate) parsed: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Heading {
    pub(crate) line: usize,
    pub(crate) first: Option<usize>,
    pub(crate) searched: usize,
    #[cfg(test)]
    pub(crate) examined: usize,
    #[cfg(test)]
    pub(crate) parsed: usize,
}

impl Heading {
    pub(crate) fn may_end(&mut self, seen: &[u8]) -> bool {
        let Some(first) = self.first else {
            return self.first_line(seen);
        };
        if seen[first..].starts_with(b"\r\n") {
            return true;
        }
        let from = first.max(self.searched.saturating_sub(3));
        self.searched = seen.len();
        self.count(seen.len() - from);
        index_of(&seen[from..], b"\r\n\r\n").is_some()
    }

    fn first_line(&mut self, seen: &[u8]) -> bool {
        let mut i = self.searched;
        while let Some(k) = index_byte(&seen[i..], b'\n') {
            self.count(k + 1);
            let nl = i + k;
            let mut end = nl;
            if end > self.line && seen[end - 1] == b'\r' {
                end -= 1;
            }
            i = nl + 1;
            if end > self.line {
                self.first = Some(i);
                self.searched = i;
                return true;
            }
            self.line = i;
        }
        self.count(seen.len() - i);
        self.searched = seen.len();
        false
    }

    #[cfg(test)]
    fn count(&mut self, n: usize) {
        self.examined += n;
    }

    #[cfg(not(test))]
    fn count(&mut self, _: usize) {}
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
                return self.trailer(buf, window);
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
                        self.line = SizeLine::Space;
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
                SizeLine::Space => match self.byte(buf, i) {
                    None => return Verdict::More,
                    Some(b' ' | b'\t') => {
                        i += 1;
                        self.at = i;
                    }
                    Some(b';') => {
                        i += 1;
                        self.at = i;
                        self.line = SizeLine::Extension;
                    }
                    Some(b'\r') => {
                        i += 1;
                        self.at = i;
                        self.line = SizeLine::Feed;
                    }
                    Some(_) => return Verdict::Go,
                },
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

    fn trailer(&mut self, buf: &[u8], window: usize) -> Verdict {
        let rest = &buf[self.pos.min(buf.len())..];
        if rest.is_empty() {
            return Verdict::More;
        }
        let seen = &rest[..rest.len().min(window)];
        if seen.len() < window && !self.trailer_may_end(seen) {
            return Verdict::More;
        }
        #[cfg(test)]
        {
            self.parsed += 1;
        }
        match with_scratch(|h| h.parse_trailer_section(seen)) {
            Err(TrailerError::NeedMore) if seen.len() < window => Verdict::More,
            _ => Verdict::Go,
        }
    }

    fn trailer_may_end(&mut self, seen: &[u8]) -> bool {
        if seen.starts_with(b"\r\n") {
            return true;
        }
        let from = self.trail.saturating_sub(3);
        self.trail = seen.len();
        #[cfg(test)]
        {
            self.examined += seen.len() - from;
        }
        index_of(&seen[from..], b"\r\n\r\n").is_some()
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

#[cfg(test)]
mod tests {
    use super::*;

    use super::super::header::ParseError;

    fn reference_trailer(rest: &[u8], window: usize) -> Verdict {
        if rest.is_empty() {
            return Verdict::More;
        }
        let seen = &rest[..rest.len().min(window)];
        match with_scratch(|h| h.parse_trailer_section(seen)) {
            Err(TrailerError::NeedMore) if seen.len() < window => Verdict::More,
            _ => Verdict::Go,
        }
    }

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

    fn reference(buf: &[u8], max: usize, window: usize) -> Verdict {
        if buf.len() >= limit(max) {
            return Verdict::Go;
        }
        let mut pos = HEAD.len();
        let mut body = 0usize;
        let mut last = false;
        loop {
            if last {
                return reference_trailer(&buf[pos.min(buf.len())..], window);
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
            let mut extension = false;
            loop {
                match buf.get(i) {
                    None => return Verdict::More,
                    Some(b'\r') => break,
                    Some(b'\n') => return Verdict::Go,
                    Some(&c) if extension || c == b' ' || c == b'\t' => i += 1,
                    Some(b';') => {
                        extension = true;
                        i += 1;
                    }
                    Some(_) => return Verdict::Go,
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
            (message(b"5 \t"), big, Verdict::More),
            (message(b"5 ;a"), big, Verdict::More),
            (
                message(b"5 \r\nhello\r\n5\t;a=\"x y\"\r\nhello\r\n0 ;z\r\n\r\n"),
                big,
                Verdict::Go,
            ),
            (message(b"5xyz"), big, Verdict::Go),
            (message(b"5-1"), big, Verdict::Go),
            (message(b"5\0"), big, Verdict::Go),
            (message(b"5 x"), big, Verdict::Go),
            (message(b"0x5"), big, Verdict::Go),
            (message(b"5\r\nhello\r\n0xyz"), big, Verdict::Go),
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
            assert_eq!(reference(&buf, max, WINDOW), want, "case {n}");
            for steps in &patterns {
                let mut c = start(max);
                let mut got = Verdict::More;
                for p in cuts(buf.len(), steps) {
                    got = c.scan(&buf[..p], WINDOW);
                    assert_eq!(
                        got,
                        reference(&buf[..p], max, WINDOW),
                        "case {n} {steps:?} at {p}"
                    );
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

    fn words(alphabet: &[&[u8]], len: usize) -> Vec<Vec<u8>> {
        let mut out: Vec<Vec<u8>> = vec![Vec::new()];
        let mut level: Vec<Vec<u8>> = vec![Vec::new()];
        for _ in 0..len {
            let mut next = Vec::new();
            for w in &level {
                for a in alphabet {
                    next.push([w.as_slice(), a].concat());
                }
            }
            out.extend(next.iter().cloned());
            level = next;
        }
        out
    }

    fn random_words(alphabet: &[&[u8]], count: usize, max_len: u64, seed: u64) -> Vec<Vec<u8>> {
        let mut x = seed;
        let mut next = move || {
            x = x
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            x >> 33
        };
        (0..count)
            .map(|_| {
                let len = next() % (max_len + 1);
                (0..len)
                    .flat_map(|_| alphabet[(next() % alphabet.len() as u64) as usize].to_vec())
                    .collect()
            })
            .collect()
    }

    fn split_patterns() -> Vec<Vec<usize>> {
        let mut patterns = vec![vec![1], vec![2], vec![3], vec![1, 2, 1, 4], vec![1000]];
        patterns.extend((1..=3).map(mixed_steps));
        patterns
    }

    fn trailer_sections() -> Vec<Vec<u8>> {
        let alphabet: &[&[u8]] = &[b"0", b"a", b":", b" ", b"\t", b"\r", b"\n", b"\r\n"];
        let mut out = words(alphabet, 4);
        out.extend(random_words(alphabet, 3000, 24, 7));
        out.extend(
            [
                b"\r\n".as_slice(),
                b"X-T: 1\r\n\r\n",
                b"X-T: 1\r\nX-U: 2\r\n\r\n",
                b"0x-a: 1\r\n\r\n",
                b"0ab: 1\r\n\r\n",
                b"0\r\n\r\n",
                b"0ab: 1\r\nX-U: 2\r\n\r\n",
                b"0X\n\r\n\r\n",
                b" X: 1\r\n\r\n",
                b"Content-Length: 1\r\n\r\n",
                b"X: 1\nY: 2\n\n",
                b"X-T: 1\r\n\r\nX",
            ]
            .map(<[u8]>::to_vec),
        );
        out
    }

    #[test]
    fn trailer_scan_same_for_any_split_and_window() {
        let prefix = message(b"1\r\nx\r\n0\r\n");
        for (n, section) in trailer_sections().into_iter().enumerate() {
            let buf = [prefix.as_slice(), &section].concat();
            for window in [WINDOW, 4, 9, 16] {
                for steps in split_patterns() {
                    let mut c = start(1 << 20);
                    for p in cuts(buf.len(), &steps) {
                        let got = c.scan(&buf[..p], window);
                        let want = reference(&buf[..p], 1 << 20, window);
                        assert_eq!(got, want, "case {n} {section:?} w{window} {steps:?} at {p}");
                        if got == Verdict::Go {
                            break;
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn trailer_names_are_read_as_sent() {
        let read = |section: &[u8], name: &str| {
            with_scratch(|h| {
                h.parse_trailer_section(section)
                    .map(|n| (n, h.peek(name).to_vec()))
            })
        };
        assert_eq!(read(b"0x-a: 1\r\n\r\n", "0x-a"), Ok((11, b"1".to_vec())));
        assert_eq!(
            read(b"0ab: 2\r\nX-U: 3\r\n\r\n", "0ab"),
            Ok((18, b"2".to_vec()))
        );
        assert_eq!(read(b"0", "0"), Err(TrailerError::NeedMore));
        assert_eq!(read(b"0\r\n\r\n", "0"), Err(TrailerError::Invalid));
    }

    #[test]
    fn trailer_scan_resumes_where_it_stopped() {
        let mut section = Vec::new();
        while section.len() < 16 << 10 {
            section.extend_from_slice(b"X-T: 1\r\n");
        }
        section.extend_from_slice(b"\r\n");
        let buf = [message(b"1\r\nx\r\n0\r\n").as_slice(), &section].concat();
        for steps in [vec![1], vec![2], vec![7]] {
            let mut c = start(1 << 20);
            let mut got = Verdict::More;
            for p in cuts(buf.len(), &steps) {
                got = c.scan(&buf[..p], WINDOW);
            }
            assert_eq!(got, Verdict::Go);
            assert_eq!(c.parsed, 1, "{steps:?}");
            let received = buf.len() - HEAD.len();
            assert!(c.examined <= 4 * received, "{} {received}", c.examined);
        }
    }

    fn reference_head(buf: &[u8], size: usize) -> Verdict {
        let seen = &buf[..buf.len().min(size)];
        match with_scratch(|h| h.parse(seen)) {
            Err(ParseError::NeedMore) if seen.len() < size => Verdict::More,
            _ => Verdict::Go,
        }
    }

    fn head_scan(h: &mut Heading, buf: &[u8], size: usize, parsed: &mut usize) -> Verdict {
        let seen = &buf[..buf.len().min(size)];
        if seen.len() < size && !h.may_end(seen) {
            return Verdict::More;
        }
        *parsed += 1;
        match with_scratch(|r| r.parse(seen)) {
            Err(ParseError::NeedMore) if seen.len() < size => Verdict::More,
            _ => Verdict::Go,
        }
    }

    fn heads() -> Vec<Vec<u8>> {
        let alphabet: &[&[u8]] = &[
            b"GET / HTTP/1.1",
            b"a: b",
            b"a",
            b":",
            b" ",
            b"\r",
            b"\n",
            b"\r\n",
        ];
        let mut out = words(alphabet, 4);
        out.extend(random_words(alphabet, 3000, 12, 11));
        out.extend(
            [
                b"GET / HTTP/1.1\r\nHost: h\r\n\r\n".as_slice(),
                b"GET / HTTP/1.1\r\n\r\n",
                b"\r\n\r\nGET / HTTP/1.1\r\nHost: h\r\n\r\n",
                b"\n\nGET / HTTP/1.1\nHost: h\n\n",
                b"GET / HTTP/1.1\nHost: h\r\n\r\n",
                b"GET / HTTP/1.1\n\r\n",
                b"BAD\r\nHost: h\r\n\r\n",
                b"GET / HTTP/2.0\r\n",
                b"GET / HTTP/1.1\r\n Host: h\r\n\r\n",
                b"GET / HTTP/1.1\r\nBad Header\r\n\r\n",
                b"POST / HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\n",
                b"GET / HTTP/1.1\r\nHost: h\r\n\r\nGET / HTTP/1.1\r\n\r\n",
                b"\r\r\nGET / HTTP/1.1\r\n\r\n",
            ]
            .map(<[u8]>::to_vec),
        );
        out
    }

    #[test]
    fn head_scan_same_for_any_split_and_window() {
        for (n, buf) in heads().into_iter().enumerate() {
            for size in [WINDOW, 5, 16, 24] {
                for steps in split_patterns() {
                    let mut h = Heading::default();
                    let mut parsed = 0;
                    let mut p = 0;
                    let mut k = 0;
                    while p < buf.len() {
                        p = (p + steps[k % steps.len()]).min(buf.len());
                        k += 1;
                        let got = head_scan(&mut h, &buf[..p], size, &mut parsed);
                        let want = reference_head(&buf[..p], size);
                        assert_eq!(got, want, "case {n} {buf:?} s{size} {steps:?} at {p}");
                        if got == Verdict::Go {
                            break;
                        }
                    }
                    assert!(parsed <= 3, "case {n} {buf:?} s{size} {steps:?} {parsed}");
                }
            }
        }
    }

    #[test]
    fn head_scan_resumes_where_it_stopped() {
        let mut lines = b"GET / HTTP/1.1\r\n".to_vec();
        while lines.len() < 16 << 10 {
            lines.extend_from_slice(b"a: b\r\n");
        }
        lines.extend_from_slice(b"\r\n");
        let mut blank = b"\r\n".repeat(4 << 10);
        blank.extend_from_slice(b"GET / HTTP/1.1\r\nHost: h\r\n\r\n");
        let mut long = b"GET /".to_vec();
        long.extend(std::iter::repeat_n(b'p', 16 << 10));
        long.extend_from_slice(b" HTTP/1.1\r\nHost: h\r\n\r\n");
        for buf in [lines, blank, long] {
            for step in [1, 2, 7] {
                let mut h = Heading::default();
                let mut parsed = 0;
                let mut got = Verdict::More;
                for p in (step..buf.len() + step).step_by(step) {
                    got = head_scan(&mut h, &buf[..p.min(buf.len())], WINDOW, &mut parsed);
                }
                assert_eq!(got, Verdict::Go);
                assert_eq!(parsed, 2, "{step}");
                assert!(h.examined <= 4 * buf.len(), "{} {}", h.examined, buf.len());
            }
        }
    }
}

const MAX_DEPTH: usize = 64;
const EXACT_DIGITS: usize = 15;
const MAX_LEADING_ZEROS: usize = 5;

pub fn is_canonical_object(data: &[u8]) -> bool {
    if data.first() != Some(&b'{') || std::str::from_utf8(data).is_err() {
        return false;
    }
    let mut cursor = Cursor { data, pos: 0 };
    cursor.value(0) && cursor.pos == data.len()
}

struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn peek(&self) -> Option<u8> {
        self.data.get(self.pos).copied()
    }

    fn eat(&mut self, wanted: u8) -> bool {
        let found = self.peek() == Some(wanted);
        if found {
            self.pos += 1;
        }
        found
    }

    fn word(&mut self, wanted: &[u8]) -> bool {
        let found = self.data[self.pos..].starts_with(wanted);
        if found {
            self.pos += wanted.len();
        }
        found
    }

    fn value(&mut self, depth: usize) -> bool {
        match self.peek() {
            Some(b'{') if depth < MAX_DEPTH => self.object(depth + 1),
            Some(b'[') if depth < MAX_DEPTH => self.array(depth + 1),
            Some(b'"') => self.string().is_some(),
            Some(b'-' | b'0'..=b'9') => self.number(),
            Some(b't') => self.word(b"true"),
            Some(b'f') => self.word(b"false"),
            Some(b'n') => self.word(b"null"),
            _ => false,
        }
    }

    fn object(&mut self, depth: usize) -> bool {
        self.pos += 1;
        if self.eat(b'}') {
            return true;
        }
        let mut last: Option<&[u8]> = None;
        loop {
            let Some(key) = self.string() else {
                return false;
            };
            if key.contains(&b'\\') || last.is_some_and(|last| last >= key) {
                return false;
            }
            last = Some(key);
            if !self.eat(b':') || !self.value(depth) {
                return false;
            }
            if !self.eat(b',') {
                return self.eat(b'}');
            }
        }
    }

    fn array(&mut self, depth: usize) -> bool {
        self.pos += 1;
        if self.eat(b']') {
            return true;
        }
        loop {
            if !self.value(depth) {
                return false;
            }
            if !self.eat(b',') {
                return self.eat(b']');
            }
        }
    }

    fn string(&mut self) -> Option<&'a [u8]> {
        if !self.eat(b'"') {
            return None;
        }
        let start = self.pos;
        loop {
            match self.peek()? {
                b'"' => break,
                b'\\' => self.pos += self.escape_len()?,
                0..0x20 | b'<' | b'>' | b'&' => return None,
                0xE2 if matches!(
                    self.data.get(self.pos + 1..self.pos + 3),
                    Some([0x80, 0xA8 | 0xA9])
                ) =>
                {
                    return None;
                }
                _ => self.pos += 1,
            }
        }
        let text = &self.data[start..self.pos];
        self.pos += 1;
        Some(text)
    }

    fn escape_len(&self) -> Option<usize> {
        match self.data.get(self.pos + 1)? {
            b'"' | b'\\' | b'b' | b'f' | b'n' | b'r' | b't' => Some(2),
            b'u' => matches!(
                self.data.get(self.pos + 2..self.pos + 6)?,
                b"003c" | b"003e" | b"0026" | b"2028" | b"2029"
            )
            .then_some(6),
            _ => None,
        }
    }

    fn digits(&mut self) -> usize {
        let start = self.pos;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.pos += 1;
        }
        self.pos - start
    }

    fn number(&mut self) -> bool {
        self.eat(b'-');
        let below_one = self.peek() == Some(b'0');
        let whole = self.digits();
        if whole == 0 || (below_one && whole > 1) {
            return false;
        }
        if !self.eat(b'.') {
            return whole <= EXACT_DIGITS;
        }
        let start = self.pos;
        self.digits() > 0 && is_shortest_fraction(below_one, whole, &self.data[start..self.pos])
    }
}

fn is_shortest_fraction(below_one: bool, whole: usize, fraction: &[u8]) -> bool {
    if fraction.ends_with(b"0") {
        return false;
    }
    if !below_one {
        return whole + fraction.len() <= EXACT_DIGITS;
    }
    let zeros = fraction.iter().take_while(|&&digit| digit == b'0').count();
    zeros <= MAX_LEADING_ZEROS && fraction.len() - zeros <= EXACT_DIGITS
}

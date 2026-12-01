const HEX: &[u8; 16] = b"0123456789abcdef";

pub fn random_bytes() -> [u8; 16] {
    let mut b = [0u8; 16];
    if let Err(e) = crate::crypto::rand::os_random(&mut b) {
        panic!("cannot read random bytes: {e}");
    }

    b
}

pub fn format(b: &[u8; 16]) -> String {
    let mut out = String::with_capacity(36);
    for (i, &c) in b.iter().enumerate() {
        if i == 4 || i == 6 || i == 8 || i == 10 {
            out.push('-');
        }
        out.push(HEX[(c >> 4) as usize] as char);
        out.push(HEX[(c & 0x0f) as usize] as char);
    }

    out
}

pub fn new_v4() -> String {
    let mut b = random_bytes();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;

    format(&b)
}

fn unix_millis() -> u64 {
    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => u64::try_from(d.as_millis()).unwrap_or(u64::MAX),
        Err(_) => 0,
    }
}

pub fn new_v7() -> String {
    new_v7_at(unix_millis())
}

pub fn new_v7_at(unix_ms: u64) -> String {
    let mut b = random_bytes();
    let ms = unix_ms & 0xffff_ffff_ffff;
    b[..6].copy_from_slice(&ms.to_be_bytes()[2..]);
    b[6] = (b[6] & 0x0f) | 0x70;
    b[8] = (b[8] & 0x3f) | 0x80;

    format(&b)
}

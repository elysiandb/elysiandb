use std::fmt;

const SHOWN_NAME: usize = 1024;

pub(crate) fn shown_name(name: &[u8]) -> &[u8] {
    if name.len() <= SHOWN_NAME {
        return name;
    }
    let mut end = SHOWN_NAME;
    while end > SHOWN_NAME - 3 && name[end] & 0xC0 == 0x80 {
        end -= 1;
    }

    &name[..end]
}

#[derive(Debug)]
pub struct Unreadable {
    entity: Vec<u8>,
    id: Vec<u8>,
    cause: String,
    damaged: bool,
}

impl Unreadable {
    pub fn new(entity: &[u8], id: &[u8], cause: &dyn fmt::Display) -> Unreadable {
        Unreadable {
            entity: entity.to_vec(),
            id: id.to_vec(),
            cause: cause.to_string(),
            damaged: false,
        }
    }

    pub(crate) fn damaged(entity: &[u8], id: &[u8], cause: &dyn fmt::Display) -> Unreadable {
        Unreadable {
            damaged: true,
            ..Unreadable::new(entity, id, cause)
        }
    }

    pub fn is_damaged(&self) -> bool {
        self.damaged
    }

    pub fn entity(&self) -> &[u8] {
        &self.entity
    }

    pub fn id(&self) -> &[u8] {
        &self.id
    }

    pub fn cause(&self) -> &str {
        &self.cause
    }
}

impl fmt::Display for Unreadable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "cannot read the document {} of {}: {}",
            String::from_utf8_lossy(shown_name(&self.id)),
            String::from_utf8_lossy(shown_name(&self.entity)),
            self.cause
        )
    }
}

impl std::error::Error for Unreadable {}

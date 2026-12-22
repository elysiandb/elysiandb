use std::fmt;

#[derive(Debug)]
pub struct Unreadable {
    entity: Vec<u8>,
    id: Vec<u8>,
    cause: String,
}

impl Unreadable {
    pub fn new(entity: &[u8], id: &[u8], cause: &dyn fmt::Display) -> Unreadable {
        Unreadable {
            entity: entity.to_vec(),
            id: id.to_vec(),
            cause: cause.to_string(),
        }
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
            String::from_utf8_lossy(&self.id),
            String::from_utf8_lossy(&self.entity),
            self.cause
        )
    }
}

impl std::error::Error for Unreadable {}

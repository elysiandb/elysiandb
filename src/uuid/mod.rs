#[allow(clippy::module_inception)]
mod uuid;

pub use uuid::{format, new_v4, new_v7, new_v7_at, random_bytes};

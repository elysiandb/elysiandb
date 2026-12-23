use std::error::Error as StdError;

use crate::durable::{self, FsError};
use crate::gocompat::errors;

use super::record::Error;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadFailure {
    Short,
    MissingSegment,
    Disk,
    Damaged,
    Other,
}

pub fn read_failure(err: &(dyn StdError + 'static)) -> ReadFailure {
    let short = errors::any(err, &mut |e| {
        e.downcast_ref::<FsError>().is_some_and(FsError::is_eof)
            || matches!(e.downcast_ref::<Error>(), Some(Error::ShortRead(_)))
    });
    if short {
        return ReadFailure::Short;
    }

    if errors::any(err, &mut |e| {
        matches!(e.downcast_ref::<Error>(), Some(Error::Damaged(_)))
    }) {
        return ReadFailure::Damaged;
    }

    if errors::any(err, &mut |e| {
        e.downcast_ref::<FsError>()
            .is_some_and(FsError::is_not_exist)
    }) {
        return ReadFailure::MissingSegment;
    }

    if disk_errnos()
        .iter()
        .any(|&errno| durable::find_errno(err, errno))
    {
        return ReadFailure::Disk;
    }

    ReadFailure::Other
}

fn disk_errnos() -> &'static [i32] {
    #[cfg(target_os = "linux")]
    {
        &[libc::EIO, libc::EBADMSG, libc::EUCLEAN]
    }
    #[cfg(not(target_os = "linux"))]
    {
        &[libc::EIO, libc::EBADMSG]
    }
}

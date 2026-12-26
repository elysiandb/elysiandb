mod check;
pub mod failure;
pub mod fs;
mod header;
#[allow(clippy::module_inception)]
pub mod journal;
mod loss;
pub mod readonly;
pub mod record;
pub mod skipped;
mod watch;

pub use check::{Document, Expected};
pub use failure::{ReadFailure, read_failure};
pub use fs::{File, Fs, OSFS};
pub use header::HeaderRepair;
pub(crate) use header::follows;
pub(crate) use journal::UNCHANGED;
pub(crate) use journal::missing_ranges;
pub(crate) use journal::open_without_folder;
pub use journal::{
    BatchAt, DEFAULT_SEGMENT_SIZE, Journal, Mode, Options, ReadWindow, ReplayStats, Replayed, Scan,
    SegmentInfo, Ticket, WriteErrorHook, new_read_window, open, segment_name,
};
pub use loss::{Accept, Found, LogIncomplete, Loss, LossChanged};
pub use readonly::ReadOnlyFs;
pub(crate) use record::holds_key_value;
pub use record::{
    ERR_BAD_SEGMENT, ERR_CLOSED, ERR_CORRUPT, ERR_TORN_BATCH, Error, KIND_CLEAR_ALL,
    KIND_DOC_DELETE, KIND_DOC_MOVE, KIND_DOC_PUT, KIND_ENTITY_CREATE, KIND_ENTITY_DROP,
    KIND_ENTITY_RESET, KIND_KV_DELETE, KIND_KV_EXPIRE, KIND_KV_MOVE, KIND_KV_PUT, KIND_KV_RESET,
    Kind, Location, Position, Record,
};
pub use skipped::{
    SKIPPED_FILE, SkippedBatch, copy_name, lsn_range, read_batch_at, read_batch_file, read_skipped,
    skipped_path, write_skipped,
};
pub(crate) use watch::{Outbox, Verdict};

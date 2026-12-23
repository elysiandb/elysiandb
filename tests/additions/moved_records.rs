use elysiandb::hash::crc32c;

use crate::tempdir::TempDir;
use crate::unknown_records::{
    BATCH_HEADER, KEPT_FIRST, Logged, batches, body_of, checkpoint, close, flush, id_of, open, put,
    read, seed_for_compaction, segments, write,
};

fn holds(data: &[u8], text: &str) -> bool {
    data.windows(text.len()).any(|w| w == text.as_bytes())
}

fn batch_of(dir: &std::path::Path, id: &str, body: &str) -> Logged {
    segments(dir)
        .into_iter()
        .flat_map(|segment| batches(dir, segment))
        .find(|b| {
            let data = &read(&b.path)[b.offset..b.offset + b.size];
            holds(data, id) && holds(data, body)
        })
        .unwrap_or_else(|| panic!("no batch holds {id} with {body}"))
}

fn give_lsn(b: &Logged, lsn: u64) {
    let mut data = read(&b.path);
    let batch = &mut data[b.offset..b.offset + b.size];
    batch[BATCH_HEADER + 1..BATCH_HEADER + 9].copy_from_slice(&lsn.to_le_bytes());
    let sum = crc32c::checksum(&batch[BATCH_HEADER..]);
    batch[8..12].copy_from_slice(&sum.to_le_bytes());
    write(&b.path, &data);
}

#[test]
fn test_compaction_moves_a_document_only_from_the_place_it_is_read_from() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    seed_for_compaction(dir.path());
    let id = id_of(0);
    let old = batch_of(dir.path(), &id, "first");
    let current = batch_of(dir.path(), &id, "second");
    assert!(
        old.segment < current.segment,
        "both versions are in segment {}",
        old.segment
    );
    give_lsn(&old, current.lsn);

    let e = open(dir.path());
    put(&e, "other", "before");
    checkpoint(&e);
    assert_eq!(body_of(&e, &id).as_deref(), Some("second"));
    let compacted = e.compact(1000).unwrap_or_else(|err| panic!("{err}"));
    assert!(compacted > 0, "nothing was compacted");
    assert_eq!(body_of(&e, &id).as_deref(), Some("second"));
    assert_eq!(body_of(&e, KEPT_FIRST).as_deref(), Some("kept"));
    flush(&e);
    close(e);

    let e = open(dir.path());
    assert_eq!(body_of(&e, &id).as_deref(), Some("second"));
    assert_eq!(body_of(&e, KEPT_FIRST).as_deref(), Some("kept"));
    close(e);
}

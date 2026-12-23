use std::collections::BTreeSet;
use std::panic::{AssertUnwindSafe, catch_unwind};

use crate::durable::PREVIOUS_MANIFEST;
use crate::gocompat::errors::{self, BoxError};
use crate::gocompat::strconv;
use crate::journal;

use super::engine::{Engine, MANIFEST_FILE, panic_text};
use super::entity::decode_slot_value;
use super::indexkey::key_seq;

impl Engine {
    pub(crate) fn cites(
        &self,
        segment: u32,
        last_lsn: u64,
        restored: &BTreeSet<u32>,
        placed: &mut Option<BTreeSet<u32>>,
    ) -> Result<bool, BoxError> {
        if self.ckpt.lock().current.is_none() {
            return self.holds_a_checkpoint_file(last_lsn);
        }
        if restored.contains(&segment) {
            return Ok(true);
        }
        if placed.is_none() {
            *placed = Some(self.document_segments()?);
        }

        Ok(placed.as_ref().is_some_and(|p| p.contains(&segment)))
    }

    fn document_segments(&self) -> Result<BTreeSet<u32>, BoxError> {
        catch_unwind(AssertUnwindSafe(|| {
            let mut found = BTreeSet::new();
            for ent in self.all_entities() {
                ent.root.load().slots.ascend_at(0, |k, v| {
                    found.insert(decode_slot_value(key_seq(k), v).loc.segment);
                    true
                });
            }
            found
        }))
        .map_err(|payload| errors::new(panic_text(payload.as_ref())))
    }

    fn holds_a_checkpoint_file(&self, last_lsn: u64) -> Result<bool, BoxError> {
        let entries = self.files().read_dir(&self.dir_path())?;

        Ok(entries.iter().any(|entry| {
            let name = entry.name().as_encoded_bytes();
            if name == MANIFEST_FILE.as_bytes() || name == PREVIOUS_MANIFEST.as_bytes() {
                return true;
            }
            let Some(stem) = name.strip_suffix(b".ckpt") else {
                return false;
            };
            if stem.starts_with(b"checkpoint-") {
                return true;
            }
            let Some(number) = stem.strip_prefix(b"kv-") else {
                return false;
            };
            match strconv::parse_uint(number, 10, 64) {
                Ok(lsn) => lsn > last_lsn && !journal::follows(lsn, last_lsn),
                Err(_) => true,
            }
        }))
    }

    pub(crate) fn checkpoint_lsns(&self) -> Result<Vec<u64>, BoxError> {
        let entries = self.files().read_dir(&self.dir_path())?;

        Ok(entries
            .iter()
            .filter_map(|entry| {
                let name = entry.name().as_encoded_bytes();
                let number = name.strip_prefix(b"kv-")?.strip_suffix(b".ckpt")?;
                strconv::parse_uint(number, 10, 64).ok()
            })
            .collect())
    }
}

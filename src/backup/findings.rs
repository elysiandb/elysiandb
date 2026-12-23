use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use crate::ariane::{
    Doc, KvUnreadable, UnreadableKeys, decode_map, is_stored_null, is_too_deep_inferred_schema,
};
use crate::gocompat::errors::BoxError;
use crate::gocompat::json::{Map, Value as Json};
use crate::gocompat::strconv::quote;
use crate::gocompat::utf8;
use crate::journal::{ReadFailure, read_failure};
use crate::log::Value;

use super::archive::{
    EntityManifest, NonTextKeysError, ReadStoppedError, escape_name, octal_name,
    quote as json_quote,
};
use super::create::{Line, document_line, shifted_id};
use super::status::BACKUP_LOG;
use crate::acl::ACL_ENTITY;
use crate::schema::SCHEMA_ENTITY;
use crate::security::ByteString;

const IDS_PER_LINE: usize = 20;
const ID_BYTES: usize = 64;
const LISTED_IDS: i64 = 1000;
const LISTED_BYTES_PER_ENTITY: usize = 64 << 10;
const LISTED_BYTES: usize = 8 << 20;
const BYTES_PER_LISTED_ID: usize = 12;
const DISK_ERRORS_WITH_RETRIES: i64 = 20;
const READ_RETRIES: usize = 1;
const RETRY_PAUSE: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Progress {
    pub read: i64,
    pub skipped: i64,
    pub disk_errors: i64,
}

pub(super) type Watcher = Box<dyn FnMut(Progress) + Send>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Cause {
    #[default]
    NotAnObject,
    Short,
    MissingSegment,
    Disk,
    Damaged,
}

impl Cause {
    fn reason(self) -> &'static str {
        match self {
            Cause::NotAnObject => "not a JSON object",
            Cause::Short => "the log is cut before its end",
            Cause::MissingSegment => "a log segment is missing",
            Cause::Disk => "disk error",
            Cause::Damaged => "the log holds a damaged document",
        }
    }
}

#[derive(Default)]
pub(super) struct Findings {
    pub(super) skip_unreadable: bool,
    pub(super) keys: UnreadableKeys,
    pub(super) non_text_keys: NonTextKeysError,
    unreadable: Vec<EntityManifest>,
    listed_per_entity: HashMap<Vec<u8>, usize>,
    listed_bytes: usize,
    cause: Cause,
    detail: String,
    progress: Progress,
    pub(super) watcher: Option<Watcher>,
    entity: Vec<u8>,
    unreadable_ids: Vec<Vec<u8>>,
    shifted_ids: Vec<Vec<u8>>,
    null_ids: Vec<Vec<u8>>,
    left_out_names: Vec<Vec<u8>>,
    nulls: i64,
    entity_names: Vec<String>,
    raw_entity_names: Vec<Vec<u8>>,
}

impl Findings {
    pub(super) fn new(skip_unreadable: bool) -> Findings {
        Findings {
            skip_unreadable,
            ..Findings::default()
        }
    }

    pub(super) fn unreadable(&self) -> Vec<EntityManifest> {
        let mut entries = self.unreadable.clone();
        for entry in &mut entries {
            entry.ids_truncated = entry.listed_ids() < entry.documents;
        }
        entries
    }

    pub(super) fn unreadable_key(&mut self, unreadable: KvUnreadable) {
        self.keys.add(unreadable);
    }

    pub(super) fn entity_names(&self) -> &[String] {
        &self.entity_names
    }

    pub(super) fn raw_entity_names(&self) -> &[Vec<u8>] {
        &self.raw_entity_names
    }

    pub(super) fn leave_out_empty_entity(&mut self, name: &[u8]) {
        BACKUP_LOG.warn(
            "a schema has an entity name that is not valid UTF-8 and the entity has no documents, it is left out of the archive",
            &[("entity", Value::Str(quote(name).as_bytes()))],
        );
        self.left_out_names.push(name.to_vec());
    }

    pub(super) fn is_left_out(&self, name: &[u8]) -> bool {
        self.left_out_names.iter().any(|left| left == name)
    }

    pub(super) fn entity_name(&mut self, name: &[u8], documents: i64) {
        let quoted = quote(name);
        if !self.entity_names.contains(&quoted) {
            let octal = octal_name(name);
            BACKUP_LOG.error(
                "an entity name is not valid UTF-8 and cannot be written to an archive: copy its documents to an entity with a new name, compare the counts, delete the old entity, then make the backup again. The octal attribute is the name to give to printf, see the documentation",
                &[
                    ("entity", Value::Str(quoted.as_bytes())),
                    ("octal", Value::Str(octal.as_bytes())),
                ],
            );
            self.entity_names.push(quoted.clone());
            self.raw_entity_names.push(name.to_vec());
        }

        if self.skip_unreadable && documents > 0 {
            self.unreadable.push(EntityManifest {
                name: ByteString(quoted.into_bytes()),
                documents,
                ..EntityManifest::default()
            });
        }
    }

    pub(super) fn schema_of_unwritable_entity(&mut self, name: &[u8]) {
        self.entity_name(name, 0);
        if !self.skip_unreadable {
            return;
        }

        let at = self
            .unreadable
            .iter()
            .position(|e| e.name.as_bytes() == SCHEMA_ENTITY.as_bytes());
        let at = match at {
            Some(at) => at,
            None => {
                self.unreadable.push(EntityManifest {
                    name: ByteString::from(SCHEMA_ENTITY),
                    ..EntityManifest::default()
                });
                self.unreadable.len() - 1
            }
        };
        self.unreadable[at].documents += 1;
        self.list_id(at, name);
    }

    pub(super) fn id_of_unwritable_entity(&mut self, name: &[u8], id: &[u8]) -> bool {
        let quoted = quote(name);
        let Some(at) = self
            .unreadable
            .iter()
            .position(|e| e.name.as_bytes() == quoted.as_bytes())
        else {
            return false;
        };

        self.list_id(at, id);
        self.unreadable[at].listed_ids() < LISTED_IDS
    }

    fn list_id(&mut self, at: usize, id: &[u8]) {
        let entry = &mut self.unreadable[at];
        if entry.listed_ids() >= LISTED_IDS {
            return;
        }

        let text = utf8::valid(id);
        let cost = BYTES_PER_LISTED_ID
            + if text {
                json_quote(id).len()
            } else {
                escape_name(id).len() + 2
            };
        let used = self
            .listed_per_entity
            .entry(entry.name.as_bytes().to_vec())
            .or_default();
        if *used + cost > LISTED_BYTES_PER_ENTITY || self.listed_bytes + cost > LISTED_BYTES {
            *used = LISTED_BYTES_PER_ENTITY;
            return;
        }
        *used += cost;
        self.listed_bytes += cost;

        if text {
            entry.ids.push(ByteString(id.to_vec()));
        } else {
            entry.ids_percent_encoded.push(escape_name(id));
        }
    }

    pub(super) fn read_again(&mut self, doc: &Doc, err: BoxError) -> Result<Arc<[u8]>, BoxError> {
        let failure = read_failure(err.as_ref());
        if failure == ReadFailure::Other {
            return Err(err);
        }
        if failure == ReadFailure::Disk {
            self.count_disk_error();
            if self.skip_unreadable && self.progress.disk_errors >= DISK_ERRORS_WITH_RETRIES {
                return Err(err);
            }
        }

        let mut retries = if self.skip_unreadable {
            READ_RETRIES
        } else {
            0
        };
        loop {
            let err = match doc.bytes() {
                Ok(raw) => return Ok(raw),
                Err(err) => err,
            };
            if read_failure(err.as_ref()) != ReadFailure::Disk {
                return Err(err);
            }

            self.count_disk_error();
            if retries == 0 || self.progress.disk_errors >= DISK_ERRORS_WITH_RETRIES {
                return Err(err);
            }

            retries -= 1;
            std::thread::sleep(RETRY_PAUSE);
        }
    }

    fn count_disk_error(&mut self) {
        self.progress.disk_errors += 1;
        if self.progress.disk_errors == DISK_ERRORS_WITH_RETRIES {
            BACKUP_LOG.warn(
                "the disk returned many read errors, each document is now read only once",
                &[("errors", Value::Int(self.progress.disk_errors))],
            );
        }
    }

    pub(super) fn unread(
        &mut self,
        entity: &[u8],
        stored_id: &[u8],
        err: BoxError,
        first_pass: bool,
    ) -> Result<(), BoxError> {
        let failure = read_failure(err.as_ref());
        let cause = match failure {
            ReadFailure::Short => Some(Cause::Short),
            ReadFailure::MissingSegment => Some(Cause::MissingSegment),
            ReadFailure::Disk => Some(Cause::Disk),
            ReadFailure::Damaged => Some(Cause::Damaged),
            ReadFailure::Other => None,
        };
        let detail = err.to_string();
        let goes_on = |cause: Cause| self.skip_unreadable || (first_pass && cause != Cause::Disk);

        match cause {
            Some(cause) if goes_on(cause) => {
                self.enter(entity);
                self.add_unreadable(stored_id, cause, detail);
                self.tick();
                Ok(())
            }
            _ => {
                self.flush();
                BACKUP_LOG.error(
                    "a document cannot be read, the backup stops",
                    &[
                        ("entity", Value::Str(entity)),
                        ("id", Value::Str(stored_id)),
                        ("err", Value::Str(detail.as_bytes())),
                    ],
                );
                Err(Box::new(ReadStoppedError {
                    entity: json_quote(entity),
                    id: json_quote(stored_id),
                    cause: detail,
                    disk: failure == ReadFailure::Disk,
                }))
            }
        }
    }

    fn tick(&mut self) {
        self.progress.read += 1;
        if let Some(watcher) = &mut self.watcher {
            let skipped = self.unreadable.iter().map(|e| e.documents).sum();
            self.progress.skipped = skipped;
            watcher(self.progress);
        }
    }

    pub(super) fn document(&mut self, entity: &[u8], stored_id: &[u8], raw: &[u8]) -> Option<Line> {
        self.enter(entity);
        if is_stored_null(raw) {
            if entity == ACL_ENTITY.as_bytes() {
                self.add_unreadable(stored_id, Cause::NotAnObject, String::new());
            } else {
                self.add_null(stored_id);
            }
            self.tick();
            return None;
        }
        let line = match stored_object(raw) {
            Some(data) => {
                let line = document_line(stored_id, raw);
                if line.is_some() {
                    self.check(stored_id, &data);
                }
                line
            }
            None => None,
        };

        if line.is_none() {
            self.add_unreadable(stored_id, Cause::NotAnObject, String::new());
        }
        self.tick();

        line
    }

    pub(super) fn schema(&mut self, entity: &[u8], stored_id: &[u8], raw: &[u8]) -> Option<Map> {
        self.enter(entity);
        if is_stored_null(raw) {
            self.add_null(stored_id);
            return None;
        }
        let Some(mut data) = stored_object(raw) else {
            if decode_map(raw).is_err_and(|err| is_too_deep_inferred_schema(raw, &err)) {
                BACKUP_LOG.warn(
                    "an inferred schema is nested too deep to be read, it is left out of the archive and a later write builds it again",
                    &[("entity", Value::Str(quote(stored_id).as_bytes()))],
                );
                return None;
            }
            self.add_unreadable(stored_id, Cause::NotAnObject, String::new());
            return None;
        };

        if data
            .get("fields")
            .is_some_and(|fields| !matches!(fields, Json::Object(_)))
        {
            self.add_unreadable(stored_id, Cause::NotAnObject, String::new());
            return None;
        }

        if stored_id.is_empty() && !matches!(data.get("id"), Some(Json::String(_))) {
            self.add_unreadable(stored_id, Cause::NotAnObject, String::new());
            return None;
        }

        self.check(stored_id, &data);

        if shifted_id(stored_id, &data) {
            data.insert(
                "id".to_string(),
                Json::String(utf8::decode_string(stored_id)),
            );
        }

        Some(data)
    }

    pub(super) fn flush(&mut self) {
        self.flush_lines();
        if self.nulls > 0 {
            let ids = std::mem::take(&mut self.null_ids);
            BACKUP_LOG.warn(
                "stored documents hold null, they are left out of the archive",
                &[
                    ("entity", Value::Str(&self.entity)),
                    ("ids", strings(&ids)),
                    ("count", Value::Int(std::mem::take(&mut self.nulls))),
                ],
            );
        }
    }

    fn add_null(&mut self, stored_id: &[u8]) {
        self.nulls += 1;
        if self.null_ids.len() < IDS_PER_LINE {
            self.null_ids.push(shortened(stored_id));
        }
    }

    fn flush_lines(&mut self) {
        if !self.unreadable_ids.is_empty() {
            let ids = std::mem::take(&mut self.unreadable_ids);
            let mut attrs = vec![
                ("entity", Value::Str(&self.entity)),
                ("ids", strings(&ids)),
                ("count", Value::Int(ids.len() as i64)),
                ("reason", Value::Str(self.cause.reason().as_bytes())),
            ];
            if !self.detail.is_empty() {
                attrs.push(("err", Value::Str(self.detail.as_bytes())));
            }
            BACKUP_LOG.error("documents cannot be read", &attrs);
        }

        if !self.shifted_ids.is_empty() {
            let ids = std::mem::take(&mut self.shifted_ids);
            BACKUP_LOG.warn(
                "the id inside these documents is missing or different, the stored id is saved",
                &[
                    ("entity", Value::Str(&self.entity)),
                    ("ids", strings(&ids)),
                    ("count", Value::Int(ids.len() as i64)),
                ],
            );
        }
    }

    fn enter(&mut self, entity: &[u8]) {
        if self.entity != entity {
            self.flush();
            self.entity = entity.to_vec();
        }
    }

    fn add_unreadable(&mut self, stored_id: &[u8], cause: Cause, detail: String) {
        if cause != self.cause {
            self.flush_lines();
        }
        if self.unreadable_ids.is_empty() {
            self.cause = cause;
            self.detail = detail;
        }

        match self.unreadable.last_mut() {
            Some(last) if last.name.as_bytes() == self.entity.as_slice() => last.documents += 1,
            _ => self.unreadable.push(EntityManifest {
                name: ByteString(self.entity.clone()),
                documents: 1,
                ..EntityManifest::default()
            }),
        }
        self.list_id(self.unreadable.len() - 1, stored_id);

        self.unreadable_ids.push(shortened(stored_id));
        if self.unreadable_ids.len() >= IDS_PER_LINE {
            self.flush_lines();
        }
    }

    fn check(&mut self, stored_id: &[u8], data: &Map) {
        if shifted_id(stored_id, data) {
            self.shifted_ids.push(shortened(stored_id));
            if self.shifted_ids.len() >= IDS_PER_LINE {
                self.flush_lines();
            }
        }
    }
}

fn strings(ids: &[Vec<u8>]) -> Value<'_> {
    Value::Strings(ids.iter().map(Vec::as_slice).collect())
}

fn shortened(id: &[u8]) -> Vec<u8> {
    if id.len() <= ID_BYTES {
        return id.to_vec();
    }

    let mut out = id[..ID_BYTES].to_vec();
    out.extend_from_slice("…".as_bytes());
    out
}

fn stored_object(raw: &[u8]) -> Option<Map> {
    decode_map(raw).ok().flatten()
}

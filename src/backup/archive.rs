use std::collections::BTreeMap;
use std::error::Error as StdError;
use std::fmt;
use std::io::Write;

use crate::globals;
use crate::gocompat::errors::BoxError;
use crate::gocompat::json::{self, Encode, Encoder, Value};
use crate::gocompat::time::Time;
use crate::json_struct;
use crate::security::ByteString;
use crate::wildcard::key_contains_wildcard;

pub const FORMAT: &str = "elysiandb-backup";
pub const FORMAT_VERSION: i64 = 1;
pub const INCOMPLETE_FORMAT_VERSION: i64 = 2;
pub const SUPPORTED_FORMAT_VERSION: i64 = 2;

pub const MANIFEST_PATH: &str = "manifest.json";
pub const KEY_PATH: &str = "security/users.key";
pub const KV_PATH: &str = "kv/keys.jsonl";

pub const KV_ENCODING_BASE64: &str = "base64";

const SCHEMAS_FOLDER: &str = "schemas/";
const ENTITIES_FOLDER: &str = "entities/";

pub(super) const FILE_NAME_PREFIX: &str = "elysiandb-backup-";
const FILE_NAME_LAYOUT: &str = "20060102T150405Z";
pub const FILE_NAME_EXTENSION: &str = ".tar.gz";
pub(super) const INCOMPLETE_SUFFIX: &str = "-incomplete";
const NAMED_ENTITIES: usize = 10;

json_struct! {
    #[derive(Clone, Debug, Default, PartialEq)]
    pub struct Manifest {
        pub format: String => "format",
        pub format_version: i64 => "format_version",
        pub elysiandb_version: String => "elysiandb_version",
        pub created_at: String => "created_at",
        pub engine: String => "engine",
        pub entities: Vec<EntityManifest> => "entities",
        pub schemas: Vec<ByteString> => "schemas",
        pub kv_keys: i64 => "kv_keys",
        pub skipped: Vec<EntityManifest> => "skipped" [omitempty],
        pub skipped_kv_keys: i64 => "skipped_kv_keys" [omitempty],
        pub files: BTreeMap<String, String> => "files",
    }
}

json_struct! {
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct EntityManifest {
        pub name: ByteString => "name",
        pub documents: i64 => "documents",
        pub ids: Vec<ByteString> => "ids" [omitempty],
        pub ids_percent_encoded: Vec<String> => "ids_percent_encoded" [omitempty],
        pub ids_truncated: bool => "ids_truncated" [omitempty],
    }
}

json_struct! {
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct KvEntry {
        pub key: ByteString => "key",
        pub value: ByteString => "value",
        pub encoding: String => "encoding" [omitempty],
        pub expires_at: i64 => "expires_at" [omitempty],
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveError {
    pub reason: String,
    pub over_reference_limits: bool,
}

impl fmt::Display for ArchiveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid backup archive: {}", self.reason)
    }
}

impl StdError for ArchiveError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnreadableDocumentsError {
    pub entities: Vec<EntityManifest>,
    pub entity_names: Vec<String>,
    pub raw_entity_names: Vec<Vec<u8>>,
}

impl fmt::Display for UnreadableDocumentsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts = Vec::new();
        if !self.entities.is_empty() {
            parts.push(format!(
                "{}, their ids are in the log",
                counted_documents(&self.entities, "cannot be read")
            ));
        }
        if !self.entity_names.is_empty() {
            parts.push(format!(
                "entity names that are not valid UTF-8: {} ({})",
                self.entity_names.len(),
                named(&self.entity_names)
            ));
        }

        f.write_str(&parts.join("; "))
    }
}

pub(crate) fn octal_name(name: &[u8]) -> String {
    name.iter()
        .map(|&b| {
            if b.is_ascii_alphanumeric() {
                char::from(b).to_string()
            } else {
                format!("\\{b:03o}")
            }
        })
        .collect()
}

fn named(names: &[String]) -> String {
    let mut text = names
        .iter()
        .take(NAMED_ENTITIES)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");

    if names.len() > NAMED_ENTITIES {
        text.push_str(&format!(" and {} more", names.len() - NAMED_ENTITIES));
    }

    text
}

impl StdError for UnreadableDocumentsError {}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NonTextKeysError {
    pub count: usize,
    pub wildcard: bool,
}

impl NonTextKeysError {
    pub(super) fn add(&mut self, key: &[u8]) {
        self.count += 1;
        self.wildcard |= key_contains_wildcard(key);
    }
}

impl fmt::Display for NonTextKeysError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (subject, them) = if self.count == 1 {
            ("KV key is", "it")
        } else {
            ("KV keys are", "them")
        };
        write!(
            f,
            "{} {subject} not valid UTF-8 and cannot be saved: delete {them}, then make a new backup, see the documentation",
            self.count
        )?;
        if self.wildcard {
            f.write_str(". Deleting a key whose name holds * or ? can also delete other keys")?;
        }

        write!(f, ". {}", globals::SHOW_KEYS_HINT)
    }
}

impl StdError for NonTextKeysError {}

impl EntityManifest {
    pub fn listed_ids(&self) -> i64 {
        (self.ids.len() + self.ids_percent_encoded.len()) as i64
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadStoppedError {
    pub entity: String,
    pub id: String,
    pub cause: String,
    pub disk: bool,
}

impl fmt::Display for ReadStoppedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "document {} of {} cannot be read: {}",
            self.id, self.entity, self.cause
        )
    }
}

impl StdError for ReadStoppedError {}

pub fn documents_total(entities: &[EntityManifest]) -> i64 {
    entities.iter().map(|e| e.documents).sum()
}

pub fn shown_entity(name: &[u8]) -> String {
    let quoted = crate::gocompat::strconv::quote(name);
    let text = String::from_utf8_lossy(name);
    let plain = format!("\"{}\"", text.replace('\\', r"\\").replace('"', r#"\""#));
    if text.len() >= 2 && text.starts_with('"') && text.ends_with('"') && quoted == plain {
        return text.into_owned();
    }

    quoted
}

pub fn documents_per_entity(entities: &[EntityManifest]) -> String {
    let mut text = entities
        .iter()
        .take(NAMED_ENTITIES)
        .map(|e| format!("{}: {}", shown_entity(e.name.as_bytes()), e.documents))
        .collect::<Vec<_>>()
        .join(", ");

    if entities.len() > NAMED_ENTITIES {
        text.push_str(&format!(
            " and {} more entities",
            entities.len() - NAMED_ENTITIES
        ));
    }

    text
}

pub(crate) fn counted_documents(entities: &[EntityManifest], what: &str) -> String {
    format!(
        "{} documents {what} ({})",
        documents_total(entities),
        documents_per_entity(entities)
    )
}

#[derive(Debug)]
pub struct IncompleteRestoreError {
    pub err: BoxError,
}

impl fmt::Display for IncompleteRestoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the restore failed after the data was replaced, run it again: {}",
            self.err
        )
    }
}

impl StdError for IncompleteRestoreError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        Some(self.err.as_ref())
    }
}

#[derive(Debug)]
pub struct AdminMissingError;

impl fmt::Display for AdminMissingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            "the admin account is missing from this archive. Set ELYSIANDB_ADMIN_PASSWORD to a new password of at least 8 characters, then restore it again. The data was not changed.",
        )
    }
}

impl StdError for AdminMissingError {}

#[derive(Debug)]
pub struct UnfinishedRestoreError {
    pub err: BoxError,
}

impl fmt::Display for UnfinishedRestoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the restore did not finish, run it again: {}", self.err)
    }
}

impl StdError for UnfinishedRestoreError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        Some(self.err.as_ref())
    }
}

#[derive(Debug)]
pub struct RestoreRunningError;

impl fmt::Display for RestoreRunningError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a restore is already running")
    }
}

impl StdError for RestoreRunningError {}

#[derive(Debug)]
pub struct WritesRunningError;

impl fmt::Display for WritesRunningError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("writes are still running, the data was not changed, run the restore again")
    }
}

impl StdError for WritesRunningError {}

#[derive(Debug)]
pub struct UnreadableMarkError {
    pub err: BoxError,
}

impl fmt::Display for UnreadableMarkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "cannot read RESTORING: {}. Nothing was changed. Start again first. If the error stays, check the disk and the permissions of the data folder.",
            self.err
        )
    }
}

impl StdError for UnreadableMarkError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        Some(self.err.as_ref())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackupRefusedError {
    RestoreRunning,
    RestoreUnfinished,
}

impl fmt::Display for BackupRefusedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            BackupRefusedError::RestoreRunning => "a restore is running",
            BackupRefusedError::RestoreUnfinished => {
                "the last restore did not finish, no backup is made until a restore succeeds"
            }
        })
    }
}

impl StdError for BackupRefusedError {}

pub(super) fn invalid_archive(reason: String) -> BoxError {
    Box::new(ArchiveError {
        reason,
        over_reference_limits: false,
    })
}

pub fn file_name(t: &Time) -> String {
    format!(
        "{FILE_NAME_PREFIX}{}{FILE_NAME_EXTENSION}",
        t.utc().format(FILE_NAME_LAYOUT)
    )
}

pub fn incomplete_file_name(t: &Time) -> String {
    format!(
        "{FILE_NAME_PREFIX}{}{INCOMPLETE_SUFFIX}{FILE_NAME_EXTENSION}",
        t.utc().format(FILE_NAME_LAYOUT)
    )
}

pub fn schema_path(entity: &[u8]) -> String {
    format!("{SCHEMAS_FOLDER}{}.json", escape_name(entity))
}

pub fn entity_path(entity: &[u8]) -> String {
    format!("{ENTITIES_FOLDER}{}.jsonl", escape_name(entity))
}

impl Manifest {
    pub fn is_incomplete(&self) -> bool {
        !self.skipped.is_empty() || self.skipped_kv_keys > 0
    }

    pub fn missing_summary(&self) -> String {
        let mut parts = Vec::new();
        if !self.skipped.is_empty() {
            parts.push(counted_documents(&self.skipped, "are missing"));
        }
        if self.skipped_kv_keys > 0 {
            parts.push(format!(
                "KV keys that could not be read are missing: {}",
                self.skipped_kv_keys
            ));
        }

        parts.join("; ")
    }

    pub(super) fn paths(&self) -> Vec<String> {
        let mut paths = Vec::with_capacity(self.schemas.len() + self.entities.len() + 2);
        paths.push(KEY_PATH.to_string());

        for entity in &self.schemas {
            paths.push(schema_path(entity.as_bytes()));
        }

        for entity in &self.entities {
            paths.push(entity_path(entity.name.as_bytes()));
        }

        paths.push(KV_PATH.to_string());
        paths
    }
}

pub(super) fn escape_name(name: &[u8]) -> String {
    let mut b = String::with_capacity(name.len());
    for &c in name {
        if is_safe_name_byte(c) {
            b.push(c as char);
            continue;
        }

        b.push_str(&format!("%{c:02X}"));
    }

    b
}

fn is_safe_name_byte(c: u8) -> bool {
    c.is_ascii_lowercase()
        || c.is_ascii_uppercase()
        || c.is_ascii_digit()
        || c == b'_'
        || c == b'-'
        || c == b'.'
}

pub(super) fn encode_line<T: Encode + ?Sized>(w: &mut dyn Write, v: &T) -> Result<(), BoxError> {
    let mut encoder = Encoder::new(w);
    encoder.set_escape_html(false);
    encoder.encode(v)?;

    Ok(())
}

pub(super) fn quote(s: &[u8]) -> String {
    json_text(&ByteString(s.to_vec()))
}

pub(super) fn json_text<T: Encode + ?Sized>(v: &T) -> String {
    match json::marshal(v) {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(err) => err.to_string(),
    }
}

pub(super) fn value_text(v: Option<&Value>) -> String {
    match v {
        Some(v) => json_text(v),
        None => json_text(&Value::Null),
    }
}

pub(super) fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

pub(super) fn hex(b: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(b.len() * 2);
    for &x in b {
        out.push(DIGITS[usize::from(x >> 4)] as char);
        out.push(DIGITS[usize::from(x & 0x0f)] as char);
    }
    out
}

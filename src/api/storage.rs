use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use crate::acl::USERNAME_FIELD;
use crate::ariane::{self, Engine, NotAnObject, Tx, decode_map};
use crate::configuration::Config;
use crate::durable::FsError;
use crate::globals;
use crate::gocompat::errors::{self, BoxError};
use crate::gocompat::json::{self, Encode, EncodeState, Map, Value};
use crate::gocompat::utf8;
use crate::journal;
use crate::json_struct;
use crate::kv;
use crate::log::{self, Logger};
use crate::query::Filters;
use crate::schema::{self, GrowingSchema, ValidationError};
use crate::storage::{self, deep_copy_document};
use crate::sync::panic_message;
use crate::uuid;

use super::filter::filters_match_entity;
use super::guard::{self, Guard, GuardError};
use super::include::{apply_includes_with, extract_auto_includes, merge_includes};
use super::kept::KeptCopies;
use super::listing::ListedIds;
use super::plan::{ListQuery, plan};
use super::references::{batch_end, nested_errors, reference_count};
use super::relationship::{
    extract_sub_entities, extract_sub_entities_keeping, merge_with_existing, relink_copies,
};
use super::unreadable::report_unreadable;

pub const CORE_ENTITY_TYPE_PREFIX: &str = "_elysiandb_core_";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ByteFields(BTreeMap<String, Vec<u8>>);

impl ByteFields {
    pub fn new() -> ByteFields {
        ByteFields::default()
    }

    pub fn id(id: &[u8]) -> ByteFields {
        ByteFields::new().with("id", id)
    }

    pub fn with(mut self, key: &str, value: &[u8]) -> ByteFields {
        self.0.insert(key.to_string(), value.to_vec());
        self
    }

    pub fn get(&self, key: &str) -> Option<&[u8]> {
        self.0.get(key).map(Vec::as_slice)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn holds_invalid_utf8(&self) -> bool {
        self.0.values().any(|v| std::str::from_utf8(v).is_err())
    }

    pub fn apply(&self, data: &mut Map) {
        for (key, value) in &self.0 {
            data.insert(key.clone(), Value::String(utf8::decode_string(value)));
        }
    }

    fn value_in<'a>(&'a self, data: &Map, key: &str) -> Option<&'a [u8]> {
        let raw = self.get(key)?;
        match data.get(key) {
            Some(Value::String(text)) if *text == utf8::decode_string(raw) => Some(raw),
            _ => None,
        }
    }
}

struct Document<'a> {
    data: &'a Map,
    fields: &'a ByteFields,
}

impl Encode for Document<'_> {
    fn encode(&self, e: &mut EncodeState) -> Result<(), json::Error> {
        e.write_byte(b'{');
        for (i, (k, v)) in self.data.iter().enumerate() {
            if i > 0 {
                e.write_byte(b',');
            }
            e.write_string(k.as_bytes());
            e.write_byte(b':');
            match self.fields.value_in(self.data, k) {
                Some(raw) => e.write_string(raw),
                None => v.encode(e)?,
            }
        }
        e.write_byte(b'}');
        Ok(())
    }
}

pub fn encode_document(data: &Map, fields: &ByteFields) -> Result<Vec<u8>, json::Error> {
    if !fields.holds_invalid_utf8() {
        return json::marshal(data);
    }

    json::marshal(&Document { data, fields })
}

pub(crate) const API_LOG: Logger = log::for_component("api");

#[derive(Debug)]
struct NotOpen;

impl fmt::Display for NotOpen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("storage is not open")
    }
}

impl std::error::Error for NotOpen {}

pub(crate) fn db() -> Option<Arc<Engine>> {
    storage::engine()
}

pub(crate) fn update<F>(f: F) -> Result<(), BoxError>
where
    F: FnMut(&mut Tx<'_>) -> Result<(), BoxError>,
{
    let Some(e) = db() else {
        return Err(Box::new(NotOpen));
    };

    e.update(f)
}

pub(super) fn rehearse<F>(f: F) -> Result<(), BoxError>
where
    F: FnMut(&mut Tx<'_>) -> Result<(), BoxError>,
{
    let Some(e) = db() else {
        return Err(Box::new(NotOpen));
    };

    e.rehearse(f)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteFailure {
    Closed,
    EntityFull,
    Unencodable,
    ReferencePathTooLong,
    TooManyReferences,
    TooLarge,
    Unreadable,
}

thread_local! {
    static WRITE_FAILURE: Cell<Option<WriteFailure>> = const { Cell::new(None) };
}

pub fn take_write_failure() -> Option<WriteFailure> {
    WRITE_FAILURE.with(Cell::take)
}

#[derive(Debug)]
struct Unencodable;

impl fmt::Display for Unencodable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("cannot encode a document")
    }
}

impl std::error::Error for Unencodable {}

fn failure_of(err: &BoxError) -> Option<WriteFailure> {
    if err.downcast_ref::<Unencodable>().is_some() {
        return Some(WriteFailure::Unencodable);
    }

    if errors::find::<ariane::Unreadable>(err.as_ref()).is_some() {
        return Some(WriteFailure::Unreadable);
    }

    if err.downcast_ref::<NotOpen>().is_some()
        || ariane::is_error(err.as_ref(), ariane::ERR_CLOSED)
        || errors::is(err.as_ref(), &journal::ERR_CLOSED)
    {
        return Some(WriteFailure::Closed);
    }

    if ariane::is_error(err.as_ref(), ariane::ERR_ENTITY_FULL) {
        return Some(WriteFailure::EntityFull);
    }

    if ariane::is_error(err.as_ref(), ariane::ERR_REFERENCE_PATH_TOO_LONG) {
        return Some(WriteFailure::ReferencePathTooLong);
    }

    if ariane::is_error(err.as_ref(), ariane::ERR_TOO_MANY_REFERENCES) {
        return Some(WriteFailure::TooManyReferences);
    }

    if matches!(
        errors::find::<journal::Error>(err.as_ref()),
        Some(journal::Error::TooLarge(_))
    ) {
        return Some(WriteFailure::TooLarge);
    }

    None
}

fn refuses_references(err: &BoxError) -> bool {
    matches!(
        failure_of(err),
        Some(WriteFailure::ReferencePathTooLong | WriteFailure::TooManyReferences)
    )
}

pub fn note_write_failure(err: &BoxError) -> bool {
    let Some(failure) = failure_of(err) else {
        return false;
    };
    if let Some(document) = errors::find::<ariane::Unreadable>(err.as_ref()) {
        report_unreadable(document);
    }

    WRITE_FAILURE.with(|f| {
        if f.get().is_none() {
            f.set(Some(failure));
        }
    });

    true
}

fn failure_message(err: &BoxError) -> String {
    let message = match failure_of(err) {
        Some(WriteFailure::Closed) => "server shutting down",
        Some(WriteFailure::EntityFull) => "entity cannot hold more documents",
        Some(WriteFailure::Unencodable) => "cannot encode the document",
        Some(WriteFailure::ReferencePathTooLong) => "reference path too long",
        Some(WriteFailure::TooManyReferences) => "too many references",
        Some(WriteFailure::TooLarge) => "write too large",
        Some(WriteFailure::Unreadable) => "Error processing request",
        None if stops_import(err) => return err.to_string(),
        None => "Error processing request",
    };

    message.to_string()
}

fn stops_import(err: &BoxError) -> bool {
    failure_of(err) == Some(WriteFailure::Closed)
        || ariane::is_error(err.as_ref(), ariane::ERR_DISK_FULL)
        || ariane::is_error(err.as_ref(), ariane::ERR_WRITE_FAILED)
}

pub(crate) fn log_write_error(op: &str, entity: &[u8], err: Result<(), BoxError>) {
    let Err(err) = err else {
        return;
    };

    if err.downcast_ref::<ValidationFailed>().is_some() {
        return;
    }

    note_write_failure(&err);
    if failure_of(&err) == Some(WriteFailure::Unreadable) {
        return;
    }
    if refuses_references(&err) && op != "import" {
        return;
    }

    API_LOG.error(
        "write failed",
        kv!["op" => op, "entity" => entity, "err" => log::display(&err)],
    );
}

pub fn add_entity_type(entity: &[u8]) {
    if entity_type_exists(entity) {
        return;
    }

    log_write_error(
        "add_type",
        entity,
        update(|tx| {
            tx.ensure_type(entity);
            Ok(())
        }),
    );
}

pub fn entity_type_exists(entity: &[u8]) -> bool {
    db().is_some_and(|e| e.type_exists(entity))
}

pub fn list_entity_types() -> Vec<Vec<u8>> {
    db().map(|e| e.types()).unwrap_or_default()
}

pub fn is_core_entity_type(entity: &[u8]) -> bool {
    entity.starts_with(CORE_ENTITY_TYPE_PREFIX.as_bytes())
}

pub fn list_public_entity_types() -> Vec<Vec<u8>> {
    list_entity_types()
        .into_iter()
        .filter(|t| !is_core_entity_type(t))
        .collect()
}

pub fn read_entity_by_id(entity: &[u8], id: &[u8]) -> Option<Map> {
    let e = db()?;
    let doc = e.snapshot(entity).get(id)?;
    doc.decode().ok()
}

pub fn read_entity_bytes_by_id(entity: &[u8], id: &[u8]) -> Option<Arc<[u8]>> {
    let e = db()?;
    let doc = e.snapshot(entity).get(id)?;
    doc.bytes().ok()
}

pub enum StoredDocument {
    Absent,
    Null,
    Readable(Map),
    Damaged(String),
    ReadFailed(String),
}

pub fn read_document_pages(entity: &[u8]) -> Result<(), String> {
    let walked = catch_unwind(AssertUnwindSafe(|| {
        if let Some(e) = db() {
            e.snapshot(entity).ascend(0, |_| true);
        }
    }));

    walked.map_err(|panic| panic_message(panic.as_ref()))
}

pub fn read_stored_document(entity: &[u8], id: &[u8]) -> StoredDocument {
    let Some(e) = db() else {
        return StoredDocument::ReadFailed("the storage is not open".to_string());
    };
    let read = catch_unwind(AssertUnwindSafe(|| {
        let doc = e.snapshot(entity).get(id)?;
        Some(doc.bytes().map(|bytes| (bytes, doc.decode())))
    }));

    match read {
        Err(payload) => StoredDocument::ReadFailed(panic_message(payload.as_ref())),
        Ok(None) => StoredDocument::Absent,
        Ok(Some(Ok((bytes, _)))) if *bytes == *b"null" => StoredDocument::Null,
        Ok(Some(Ok((_, Ok(document))))) => StoredDocument::Readable(document),
        Ok(Some(Ok((_, Err(err))) | Err(err))) => failed_read(err),
    }
}

fn failed_read(err: BoxError) -> StoredDocument {
    let damaged = err.downcast_ref::<NotAnObject>().is_some()
        || matches!(
            errors::find::<journal::Error>(err.as_ref()),
            Some(journal::Error::ShortRead(_) | journal::Error::Damaged(_))
        )
        || errors::find::<FsError>(err.as_ref()).is_some_and(FsError::is_eof);
    if damaged {
        return StoredDocument::Damaged(err.to_string());
    }

    StoredDocument::ReadFailed(err.to_string())
}

#[allow(clippy::too_many_arguments)]
pub fn list_entities(
    entity: &[u8],
    limit: i64,
    offset: i64,
    sort_field: &[u8],
    sort_ascending: bool,
    filters: Option<&Filters>,
    search: &[u8],
    includes_param: &[u8],
) -> Vec<Map> {
    list_entities_guarded(
        entity,
        limit,
        offset,
        sort_field,
        sort_ascending,
        filters,
        search,
        includes_param,
        None,
    )
    .0
}

#[allow(clippy::too_many_arguments)]
pub fn list_entities_guarded(
    entity: &[u8],
    limit: i64,
    offset: i64,
    sort_field: &[u8],
    sort_ascending: bool,
    filters: Option<&Filters>,
    search: &[u8],
    includes_param: &[u8],
    guard: Option<&Guard>,
) -> (Vec<Map>, Option<GuardError>) {
    let auto = filters.map(extract_auto_includes).unwrap_or_default();
    let includes = merge_includes(includes_param, &auto);
    let res = plan(ListQuery {
        entity,
        limit,
        offset,
        sort_field,
        sort_asc: sort_ascending,
        filters,
        search,
        includes: &includes,
        guard,
        ..ListQuery::default()
    });

    if let Some(err) = res.err {
        return (Vec::new(), Some(err));
    }

    let mut out = res.decode();
    if !includes.is_empty() && !out.is_empty() {
        let mut reader = res.reader();
        apply_includes_with(&mut out, &includes, &mut reader);
    }

    (out, guard::err(guard))
}

pub fn apply_filters_to_list(entities: Vec<Map>, filters: Option<&Filters>) -> Vec<Map> {
    let Some(filters) = filters.filter(|f| !f.is_empty()) else {
        return entities;
    };

    entities
        .into_iter()
        .filter(|e| filters_match_entity(e, filters))
        .collect()
}

pub fn paginate<T: Clone>(entities: &[T], offset: i64, limit: i64) -> Vec<T> {
    apply_offset_limit(entities, offset, limit).to_vec()
}

pub(crate) fn apply_offset_limit<T>(input: &[T], offset: i64, limit: i64) -> &[T] {
    let len = input.len() as i64;
    let start = offset.clamp(0, len);

    let mut end = len;
    if limit > 0 && limit < end - start {
        end = start + limit;
    }

    &input[start as usize..end as usize]
}

pub fn get_list_of_ids(
    entity: &[u8],
    sort_field: &[u8],
    sort_ascending: bool,
) -> Result<Vec<u8>, BoxError> {
    let res = plan(ListQuery {
        entity,
        sort_field,
        sort_asc: sort_ascending,
        ..ListQuery::default()
    });
    let ids = res.ids();
    if ids.is_empty() {
        if sort_field.is_empty() {
            return Err(errors::new(format!(
                "key not found: {}",
                globals::api_entity_index_id_key(&text_of(entity))
            )));
        }

        return Ok(Vec::new());
    }

    Ok(ids.join(b"\n".as_slice()))
}

pub fn delete_entity_by_id(entity: &[u8], id: &[u8]) {
    let _ = delete_entity_reporting(entity, id);
}

pub(crate) fn delete_entity_reporting(entity: &[u8], id: &[u8]) -> Result<(), String> {
    let written = update(|tx| {
        tx.delete(entity, id);
        Ok(())
    });
    let Err(err) = written else {
        return Ok(());
    };
    let cause = err.to_string();
    log_write_error("delete", entity, Err(err));

    Err(cause)
}

#[derive(Debug)]
pub(crate) struct EntityExists;

impl fmt::Display for EntityExists {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("entity already exists")
    }
}

impl std::error::Error for EntityExists {}

#[derive(Debug)]
pub(crate) struct InvalidDocument(pub(crate) Vec<ValidationError>);

impl fmt::Display for InvalidDocument {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("validation failed")
    }
}

impl std::error::Error for InvalidDocument {}

fn put_validated(
    tx: &mut Tx<'_>,
    entity: &[u8],
    data: &mut Map,
    fields: &ByteFields,
) -> Result<(), BoxError> {
    fields.apply(data);
    let mut schemas = Schemas::new();
    let errors = write_entity_tx(tx, &mut schemas, entity, data, true, fields);
    if errors.is_empty() {
        save_schemas(tx, &mut schemas);
        Ok(())
    } else {
        Err(Box::new(InvalidDocument(errors)))
    }
}

pub(crate) fn create_entity_checked<F>(
    entity: &[u8],
    id: &[u8],
    data: &Map,
    fields: &ByteFields,
    mut prepare: F,
) -> Result<(), BoxError>
where
    F: FnMut(&mut Tx<'_>) -> Result<(), BoxError>,
{
    update(|tx| {
        tx.exists(entity, id);
        if entity_exists(entity, id) {
            return Err(Box::new(EntityExists));
        }

        prepare(tx)?;
        put_validated(tx, entity, &mut deep_copy_document(data), fields)
    })
}

pub(crate) fn edit_entity<F>(entity: &[u8], id: &[u8], mut edit: F) -> Result<(), BoxError>
where
    F: FnMut(&mut Tx<'_>, Option<Map>) -> Result<(Map, ByteFields), BoxError>,
{
    update(|tx| {
        let current = tx.read(entity, id);
        let (mut data, fields) = edit(tx, current)?;
        put_validated(tx, entity, &mut data, &fields)
    })
}

pub(crate) fn delete_entity_checked<F>(
    entity: &[u8],
    id: &[u8],
    mut check: F,
) -> Result<(), BoxError>
where
    F: FnMut(&mut Tx<'_>) -> Result<(), BoxError>,
{
    update(|tx| {
        check(tx)?;
        tx.delete(entity, id);
        Ok(())
    })
}

pub fn entity_ids(entity: &[u8]) -> Vec<Vec<u8>> {
    let mut ids = Vec::new();
    if let Some(engine) = db() {
        engine.snapshot(entity).ascend(0, |doc| {
            ids.push(doc.id().into_owned());
            true
        });
    }

    ids
}

pub fn entity_exists(entity: &[u8], id: &[u8]) -> bool {
    db().is_some_and(|e| e.snapshot(entity).get(id).is_some())
}

pub fn count_entities(entity: &[u8]) -> usize {
    db().map_or(0, |e| e.snapshot(entity).len())
}

pub fn count_entities_per_type() -> BTreeMap<Vec<u8>, usize> {
    let mut counts = BTreeMap::new();
    for entity in list_public_entity_types() {
        let n = count_entities(&entity);
        counts.insert(entity, n);
    }

    counts
}

fn reset_documents(entity: &[u8]) -> Result<(), BoxError> {
    update(|tx| {
        tx.reset_entity(entity);
        Ok(())
    })
}

pub fn delete_entity_documents(entity: &[u8]) {
    log_write_error("delete_documents", entity, reset_documents(entity));
}

fn read_schema_for_import(tx: &mut Tx<'_>, entity: &[u8]) {
    if schema_enabled() && entity != schema_entity() {
        tx.read_shared(schema_entity(), entity);
    }
}

fn check_import_reads<T: ImportItem>(data: &BTreeMap<Vec<u8>, Vec<T>>, listed: &ListedIds) -> bool {
    let mut entities: BTreeSet<Vec<u8>> = data.keys().cloned().collect();
    let mut kept: BTreeSet<(Vec<u8>, Vec<u8>)> = BTreeSet::new();
    for (entity, items) in data {
        for item in items.iter().filter_map(ImportItem::document) {
            let mut copy = deep_copy_document(item);
            for sub in extract_sub_entities_keeping(entity, &mut copy, |sub| listed.keeps(sub)) {
                if listed.covers(&sub) {
                    continue;
                }
                let name = string_field(&sub, "@entity").to_vec();
                if !data.contains_key(&name) || name > *entity {
                    kept.insert((name.clone(), string_field(&sub, "id").to_vec()));
                }
                entities.insert(name);
            }
        }
    }
    let result = update(|tx| {
        for entity in &entities {
            read_schema_for_import(tx, entity);
        }
        for (entity, id) in &kept {
            tx.read(entity, id);
        }
        Ok(())
    });
    let Err(err) = result else {
        return true;
    };
    if failure_of(&err) != Some(WriteFailure::Unreadable) {
        return true;
    }
    log_write_error("import", b"*", Err(err));

    false
}

fn empty_for_import(entity: &[u8]) -> Result<(), BoxError> {
    update(|tx| {
        read_schema_for_import(tx, entity);
        tx.reset_entity(entity);
        Ok(())
    })
}

#[derive(Debug)]
struct ValidationFailed;

impl fmt::Display for ValidationFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("validation failed")
    }
}

impl std::error::Error for ValidationFailed {}

pub(crate) fn current_config() -> Arc<Config> {
    match globals::config() {
        Some(cfg) => cfg,
        None => panic!("the configuration is not set"),
    }
}

pub(crate) fn schema_enabled() -> bool {
    current_config().api.schema.enabled
}

pub(crate) fn schema_strict() -> bool {
    current_config().api.schema.strict
}

pub(super) fn schema_entity() -> &'static [u8] {
    schema::SCHEMA_ENTITY.as_bytes()
}

fn text_of(b: &[u8]) -> String {
    utf8::decode_string(b)
}

fn string_field<'a>(data: &'a Map, key: &str) -> &'a [u8] {
    match data.get(key) {
        Some(Value::String(s)) => s.as_bytes(),
        _ => b"",
    }
}

fn replace_contents(dst: &mut Map, src: Map) {
    *dst = src;
}

type Schemas = BTreeMap<Vec<u8>, GrowingSchema>;

fn open_schema<'s>(
    tx: &mut Tx<'_>,
    schemas: &'s mut Schemas,
    entity: &[u8],
) -> &'s mut GrowingSchema {
    schemas
        .entry(entity.to_vec())
        .or_insert_with(|| GrowingSchema::open(entity, tx.read_shared(schema_entity(), entity)))
}

fn save_schemas(tx: &mut Tx<'_>, schemas: &mut Schemas) {
    for (entity, current) in std::mem::take(schemas) {
        save_schema(tx, &entity, &current);
    }
}

fn save_schema(tx: &mut Tx<'_>, entity: &[u8], current: &GrowingSchema) {
    let Some(mut grown) = current.grown_map() else {
        return;
    };
    let schema_fields = ByteFields::id(entity);
    if let Some(stored) = current.stored() {
        if grown == *stored {
            return;
        }

        if let Ok(encoded) = encode_document(&grown, &schema_fields)
            && let Some(bytes) = tx.read_bytes(schema_entity(), entity)
            && encoded.as_slice() == &*bytes
        {
            return;
        }
    }

    write_entity_tx(
        tx,
        &mut Schemas::new(),
        schema_entity(),
        &mut grown,
        true,
        &schema_fields,
    );
}

pub fn write_entity(entity: &[u8], data: &mut Map) -> Vec<ValidationError> {
    write_entity_bytes(entity, data, &ByteFields::new())
}

pub fn write_entity_bytes(
    entity: &[u8],
    data: &mut Map,
    fields: &ByteFields,
) -> Vec<ValidationError> {
    write_entity_bytes_as(entity, data, fields, None)
}

pub fn write_entity_bytes_as(
    entity: &[u8],
    data: &mut Map,
    fields: &ByteFields,
    owner: Option<&[u8]>,
) -> Vec<ValidationError> {
    let mut errs: Vec<ValidationError> = Vec::new();
    let mut result: Option<Map> = None;

    fields.apply(data);
    let source: &Map = data;
    let err = update(|tx| {
        let mut schemas = Schemas::new();
        let mut attempt = deep_copy_document(source);
        errs = write_entity_tx_as(tx, &mut schemas, entity, &mut attempt, true, fields, owner);
        if !errs.is_empty() {
            return Err(Box::new(ValidationFailed));
        }
        save_schemas(tx, &mut schemas);

        result = Some(attempt);

        Ok(())
    });

    if let Err(e) = &err
        && e.downcast_ref::<ValidationFailed>().is_some()
    {
        return errs;
    }

    log_write_error("write", entity, err);
    if let Some(result) = result {
        replace_contents(data, result);
    }

    Vec::new()
}

pub(crate) fn write_missing_entities(
    entity: &[u8],
    ids: &[Vec<u8>],
    document: impl Fn(usize) -> (Map, ByteFields),
) -> (Vec<(usize, Vec<ValidationError>)>, bool) {
    let mut refused = Vec::new();
    let result = update(|tx| {
        refused.clear();
        let mut schemas = Schemas::new();
        for (at, id) in ids.iter().enumerate() {
            if tx.exists(entity, id) {
                continue;
            }
            let (mut data, fields) = document(at);
            fields.apply(&mut data);
            let errors =
                write_entity_tx_as(tx, &mut schemas, entity, &mut data, true, &fields, None);
            if !errors.is_empty() {
                refused.push((at, errors));
            }
        }
        save_schemas(tx, &mut schemas);

        Ok(())
    });
    let stored = result.is_ok();
    log_write_error("write", entity, result);

    (refused, stored)
}

fn validate_write(
    tx: &mut Tx<'_>,
    schemas: &mut Schemas,
    entity: &[u8],
    data: &Map,
    check_inferred_schema: bool,
) -> Vec<ValidationError> {
    if schema_enabled() && entity != schema_entity() {
        let current = open_schema(tx, schemas, entity);
        if current.exists() && (check_inferred_schema || current.is_manual()) {
            return current.validate(data);
        }
    }

    Vec::new()
}

fn write_entity_tx(
    tx: &mut Tx<'_>,
    schemas: &mut Schemas,
    entity: &[u8],
    data: &mut Map,
    check_inferred_schema: bool,
    fields: &ByteFields,
) -> Vec<ValidationError> {
    write_entity_tx_as(
        tx,
        schemas,
        entity,
        data,
        check_inferred_schema,
        fields,
        None,
    )
}

fn write_entity_tx_as(
    tx: &mut Tx<'_>,
    schemas: &mut Schemas,
    entity: &[u8],
    data: &mut Map,
    check_inferred_schema: bool,
    fields: &ByteFields,
    owner: Option<&[u8]>,
) -> Vec<ValidationError> {
    if entity == schema_entity() {
        save_schemas(tx, schemas);
    }

    let errors = validate_write(tx, schemas, entity, data, check_inferred_schema);
    if !errors.is_empty() {
        return errors;
    }

    ensure_document_id(data);
    write_sub_entities(tx, schemas, entity, data, owner);
    if entity == schema_entity() {
        save_schemas(tx, schemas);
    }

    persist_entity(tx, entity, data, fields);
    update_schema_in(tx, schemas, entity, data);

    Vec::new()
}

fn write_imported_document(
    tx: &mut Tx<'_>,
    schemas: &mut Schemas,
    entity: &[u8],
    data: &mut Map,
    listed: &ListedIds,
    kept: &mut KeptCopies,
) -> Vec<ValidationError> {
    if entity == schema_entity() {
        save_schemas(tx, schemas);
    }

    let errors = validate_write(tx, schemas, entity, data, false);
    if !errors.is_empty() {
        return errors;
    }

    ensure_document_id(data);
    for sub in extract_sub_entities_keeping(entity, data, |copy| listed.keeps(copy)) {
        if !listed.covers(&sub) {
            let name = string_field(&sub, "@entity").to_vec();
            kept.record(&name, &sub);
            let errors = write_sub_entity(tx, schemas, sub, None, listed);
            if !errors.is_empty() {
                return nested_errors(&name, "", errors);
            }
        }
    }

    if entity == schema_entity() {
        save_schemas(tx, schemas);
    }

    kept.record(entity, data);
    persist_entity(tx, entity, data, &ByteFields::new());
    update_schema_in(tx, schemas, entity, data);

    Vec::new()
}

fn ensure_document_id(data: &mut Map) {
    let has_id = matches!(data.get("id"), Some(Value::String(s)) if !s.is_empty());
    if !has_id {
        data.insert("id".to_string(), Value::String(uuid::new_v7()));
    }
}

fn write_sub_entities(
    tx: &mut Tx<'_>,
    schemas: &mut Schemas,
    entity: &[u8],
    data: &mut Map,
    owner: Option<&[u8]>,
) {
    for sub in extract_sub_entities(entity, data) {
        write_sub_entity(tx, schemas, sub, owner, &ListedIds::default());
    }
}

pub(super) struct SubEntity {
    pub(super) entity: String,
    pub(super) doc: Map,
    fields: ByteFields,
}

fn is_readable(tx: &mut Tx<'_>, entity: &[u8], id: &[u8]) -> bool {
    match tx.try_read(entity, id) {
        Ok(found) => found.is_some(),
        Err(err) => {
            if let Some(document) = errors::find::<ariane::Unreadable>(err.as_ref()) {
                report_unreadable(document);
            }
            false
        }
    }
}

pub(super) fn relink_readable_copies(tx: &mut Tx<'_>, data: &mut Map) {
    relink_copies(data, |entity, id| is_readable(tx, entity, id));
}

pub(super) fn load_sub_entity(
    tx: &mut Tx<'_>,
    mut sub: Map,
    owner: Option<&[u8]>,
    listed: &ListedIds,
) -> SubEntity {
    let entity = match sub.remove("@entity").as_ref() {
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    };
    let id = string_field(&sub, "id").to_vec();
    let mut existing = tx.read(entity.as_bytes(), &id);
    if let Some(existing) = &mut existing {
        relink_copies(existing, |entity, id| {
            !listed.drops(entity, id) && is_readable(tx, entity, id)
        });
    }
    let fields = sub_entity_owner_fields(&mut sub, existing.is_some(), owner);

    SubEntity {
        entity,
        doc: merge_with_existing(sub, existing),
        fields,
    }
}

pub(super) fn check_sub_entity(tx: &mut Tx<'_>, sub: &SubEntity) -> Vec<ValidationError> {
    check_sub_entity_in(tx, &mut Schemas::new(), sub)
}

fn check_sub_entity_in(
    tx: &mut Tx<'_>,
    schemas: &mut Schemas,
    sub: &SubEntity,
) -> Vec<ValidationError> {
    validate_write(tx, schemas, sub.entity.as_bytes(), &sub.doc, false)
}

pub(super) fn store_sub_entity(tx: &mut Tx<'_>, sub: &SubEntity) {
    let mut schemas = Schemas::new();
    store_sub_entity_in(tx, &mut schemas, sub);
    save_schemas(tx, &mut schemas);
}

fn store_sub_entity_in(tx: &mut Tx<'_>, schemas: &mut Schemas, sub: &SubEntity) {
    persist_entity(tx, sub.entity.as_bytes(), &sub.doc, &sub.fields);
    update_schema_in(tx, schemas, sub.entity.as_bytes(), &sub.doc);
}

fn write_sub_entity(
    tx: &mut Tx<'_>,
    schemas: &mut Schemas,
    sub: Map,
    owner: Option<&[u8]>,
    listed: &ListedIds,
) -> Vec<ValidationError> {
    if matches!(sub.get("@entity"), Some(Value::String(s)) if s.as_bytes() == schema_entity()) {
        save_schemas(tx, schemas);
    }

    let sub = load_sub_entity(tx, sub, owner, listed);
    let errors = check_sub_entity_in(tx, schemas, &sub);
    if errors.is_empty() {
        store_sub_entity_in(tx, schemas, &sub);
    }

    errors
}

fn sub_entity_owner_fields(sub: &mut Map, exists: bool, owner: Option<&[u8]>) -> ByteFields {
    let Some(owner) = owner else {
        return ByteFields::new();
    };

    sub.remove(USERNAME_FIELD);
    if exists {
        return ByteFields::new();
    }

    let fields = ByteFields::new().with(USERNAME_FIELD, owner);
    fields.apply(sub);
    fields
}

pub const SCHEMA_TOO_DEEP_MESSAGE: &str = "schema is too deep: at most 10000 levels";

pub fn update_entity_schema(entity: &[u8], fields_raw: &Map) -> Map {
    try_update_entity_schema(entity, fields_raw).unwrap_or_default()
}

fn manual_schema(entity: &[u8], fields_raw: &Map) -> Option<Map> {
    let entity_schema = schema::Entity {
        id: entity.to_vec(),
        fields: schema::map_to_fields(fields_raw),
    };

    let mut storable = schema::storable_within_limit(&entity_schema)?;
    storable.insert("_manual".to_string(), Value::Bool(true));

    Some(storable)
}

pub fn schema_too_deep(entity: &[u8], fields_raw: &Map) -> bool {
    manual_schema(entity, fields_raw).is_none()
}

pub fn try_update_entity_schema(entity: &[u8], fields_raw: &Map) -> Option<Map> {
    save_manual_schema(entity, fields_raw, false).ok().flatten()
}

pub fn try_create_entity_type_with_schema(
    entity: &[u8],
    fields_raw: &Map,
) -> Result<Option<Map>, BoxError> {
    save_manual_schema(entity, fields_raw, true)
}

fn save_manual_schema(
    entity: &[u8],
    fields_raw: &Map,
    new_type: bool,
) -> Result<Option<Map>, BoxError> {
    let Some(mut storable) = manual_schema(entity, fields_raw) else {
        return Ok(None);
    };
    let fields = ByteFields::id(entity);
    fields.apply(&mut storable);
    let mut written = None;
    let mut taken = false;
    let result = update(|tx| {
        if new_type {
            tx.exists(schema_entity(), entity);
            taken = tx.type_exists(entity);
            if taken {
                return Ok(());
            }
            tx.ensure_type(entity);
        }
        let mut attempt = deep_copy_document(&storable);
        write_entity_tx(
            tx,
            &mut Schemas::new(),
            schema_entity(),
            &mut attempt,
            true,
            &fields,
        );
        written = Some(attempt);

        Ok(())
    });
    let saved = result.is_ok();
    log_write_error("write", entity, result);
    if taken {
        return Err(type_taken(entity));
    }

    Ok(written.filter(|_| saved))
}

fn entity_type_message(entity: &[u8], suffix: &[u8]) -> Vec<u8> {
    let mut msg = b"entity type '".to_vec();
    msg.extend_from_slice(entity);
    msg.extend_from_slice(suffix);
    msg
}

pub fn check_new_entity_type(entity: &[u8]) -> Result<(), BoxError> {
    if entity_type_exists(entity) {
        return Err(type_taken(entity));
    }

    Ok(())
}

fn type_taken(entity: &[u8]) -> BoxError {
    errors::new_bytes(entity_type_message(entity, b"' already exists"))
}

pub fn create_entity_type(entity: &[u8]) -> Result<(), BoxError> {
    check_new_entity_type(entity)?;
    add_entity_type(entity);

    Ok(())
}

pub fn delete_entity_type(entity: &[u8]) -> Result<(), BoxError> {
    if !entity_type_exists(entity) {
        return Err(errors::new_bytes(entity_type_message(
            entity,
            b"' does not exist",
        )));
    }

    delete_all_entities(entity);

    Ok(())
}

fn put_document(
    tx: &mut Tx<'_>,
    entity: &[u8],
    id: &[u8],
    data: &Map,
    fields: &ByteFields,
) -> Result<(), BoxError> {
    if !fields.holds_invalid_utf8() {
        return tx.put(entity, id, data);
    }

    let value = encode_document(data, fields)?;
    let decoded = decode_map(&value).ok().flatten();
    tx.put_bytes(entity, id, value, decoded)
}

pub(super) fn persist_entity(tx: &mut Tx<'_>, entity: &[u8], data: &Map, fields: &ByteFields) {
    let id = fields
        .value_in(data, "id")
        .unwrap_or_else(|| string_field(data, "id"));
    if let Err(err) = put_document(tx, entity, id, data, fields) {
        API_LOG.error(
            "cannot encode a document",
            kv!["entity" => entity, "id" => id, "err" => log::display(&err)],
        );
        tx.fail(Box::new(Unencodable));
        return;
    }

    tx.ensure_type(entity);
}

pub(super) fn update_schema_if_needed(tx: &mut Tx<'_>, entity: &[u8], data: &Map) {
    let mut schemas = Schemas::new();
    update_schema_in(tx, &mut schemas, entity, data);
    save_schemas(tx, &mut schemas);
}

fn update_schema_in(tx: &mut Tx<'_>, schemas: &mut Schemas, entity: &[u8], data: &Map) {
    if !schema_enabled() || entity == schema_entity() {
        return;
    }

    let current = open_schema(tx, schemas, entity);
    if schema_strict() && current.is_manual() {
        return;
    }

    current.grow(data);
}

pub fn write_list_of_entities(entity: &[u8], list: &mut [Map]) -> Vec<Vec<ValidationError>> {
    write_list_of_entities_bytes(entity, list, &ByteFields::new())
}

pub fn write_list_of_entities_bytes(
    entity: &[u8],
    list: &mut [Map],
    fields: &ByteFields,
) -> Vec<Vec<ValidationError>> {
    write_list_of_entities_bytes_as(entity, list, fields, None)
}

pub fn write_list_of_entities_bytes_as(
    entity: &[u8],
    list: &mut [Map],
    fields: &ByteFields,
    owner: Option<&[u8]>,
) -> Vec<Vec<ValidationError>> {
    let mut errors: Vec<Vec<ValidationError>> = Vec::new();
    let mut results: Vec<Option<Map>> = Vec::new();

    for data in list.iter_mut() {
        fields.apply(data);
    }

    let source: &[Map] = list;
    let err = update(|tx| {
        errors = Vec::with_capacity(source.len());
        results = vec![None; source.len()];
        let mut invalid = false;
        let mut schemas = Schemas::new();
        for (i, data) in source.iter().enumerate() {
            let mut attempt = deep_copy_document(data);
            let errs =
                write_entity_tx_as(tx, &mut schemas, entity, &mut attempt, true, fields, owner);
            if errs.is_empty() {
                results[i] = Some(attempt);
            } else {
                invalid = true;
            }
            errors.push(errs);
        }

        if invalid {
            return Err(Box::new(ValidationFailed));
        }
        save_schemas(tx, &mut schemas);

        Ok(())
    });

    let applied = err.is_ok();
    log_write_error("write_list", entity, err);
    if applied {
        for (i, result) in results.into_iter().enumerate() {
            if let Some(result) = result {
                replace_contents(&mut list[i], result);
            }
        }
    }

    errors
}

pub fn get_entity_schema(entity: &[u8]) -> Option<Map> {
    read_entity_by_id(schema_entity(), entity)
}

fn delete_all_entities_tx(tx: &mut Tx<'_>, entity: &[u8]) -> Result<Option<BoxError>, BoxError> {
    let damaged = match tx.try_read(schema_entity(), entity) {
        Ok(current) => {
            if !current
                .as_ref()
                .is_some_and(|current| schema::is_manual_schema(entity, Some(current)))
            {
                tx.delete(schema_entity(), entity);
            }
            None
        }
        Err(err) => {
            if !errors::find::<ariane::Unreadable>(err.as_ref())
                .is_some_and(ariane::Unreadable::is_damaged)
            {
                return Err(err);
            }
            tx.delete(schema_entity(), entity);
            Some(err)
        }
    };

    tx.reset_entity(entity);
    tx.drop_type(entity);

    Ok(damaged)
}

fn log_removed_schema(entity: &[u8], err: &BoxError) {
    API_LOG.error(
        "removing an unreadable schema with its entity type",
        kv!["entity" => entity, "err" => log::display(err)],
    );
}

pub fn delete_all_entities(entity: &[u8]) {
    try_delete_all_entities(entity);
}

pub fn try_delete_all_entities(entity: &[u8]) -> bool {
    try_delete_all_entities_with(entity, |_| {})
}

pub(crate) fn try_delete_all_entities_with(
    entity: &[u8],
    mut also: impl FnMut(&mut Tx<'_>),
) -> bool {
    let mut damaged = None;
    let result = update(|tx| {
        damaged = delete_all_entities_tx(tx, entity)?;
        also(tx);
        Ok(())
    });
    let deleted = result.is_ok();
    if let Some(err) = damaged.filter(|_| deleted) {
        log_removed_schema(entity, &err);
    }
    log_write_error("delete_all", entity, result);

    deleted
}

pub fn delete_all() {
    let mut damaged = Vec::new();
    let result = update(|tx| {
        damaged.clear();
        for entity in list_entity_types() {
            if let Some(err) = delete_all_entities_tx(tx, &entity)? {
                damaged.push((entity, err));
            }
        }
        Ok(())
    });
    if result.is_ok() {
        for (entity, err) in &damaged {
            log_removed_schema(entity, err);
        }
    }
    log_write_error("delete_all", b"*", result);
}

pub fn update_entity_by_id(entity: &[u8], id: &[u8], updated: &Map) -> Option<Map> {
    update_entity_by_id_as(entity, id, updated, None)
}

pub fn update_entity_by_id_as(
    entity: &[u8],
    id: &[u8],
    updated: &Map,
    owner: Option<&[u8]>,
) -> Option<Map> {
    let mut result = None;
    let err = update(|tx| {
        result = update_entity_by_id_tx(tx, entity, id, updated, owner);
        Ok(())
    });

    log_write_error("update", entity, err);

    result
}

fn update_entity_by_id_tx(
    tx: &mut Tx<'_>,
    entity: &[u8],
    id: &[u8],
    updated: &Map,
    owner: Option<&[u8]>,
) -> Option<Map> {
    let mut schemas = Schemas::new();
    let result = update_with_schemas(tx, &mut schemas, entity, id, updated, owner);
    save_schemas(tx, &mut schemas);

    result
}

fn update_with_schemas(
    tx: &mut Tx<'_>,
    schemas: &mut Schemas,
    entity: &[u8],
    id: &[u8],
    updated: &Map,
    owner: Option<&[u8]>,
) -> Option<Map> {
    if entity == schema_entity() {
        save_schemas(tx, schemas);
    }

    let mut existing = tx.read(entity, id)?;

    let mut sent = deep_copy_document(updated);
    sent.retain(|key, value| existing.get(key) != Some(value));
    write_sub_entities(tx, schemas, entity, &mut sent, owner);
    if entity == schema_entity() {
        save_schemas(tx, schemas);
    }
    existing.extend(sent);
    relink_readable_copies(tx, &mut existing);
    existing.insert("id".to_string(), Value::String(text_of(id)));

    persist_entity(tx, entity, &existing, &ByteFields::id(id));
    update_schema_in(tx, schemas, entity, &existing);

    Some(existing)
}

pub fn update_list_of_entities(entity: &[u8], updates: &[Map]) -> Option<Vec<Map>> {
    update_list_of_entities_as(entity, updates, None)
}

pub fn update_list_of_entities_as(
    entity: &[u8],
    updates: &[Map],
    owner: Option<&[u8]>,
) -> Option<Vec<Map>> {
    let mut results: Option<Vec<Map>> = None;
    let err = update(|tx| {
        let mut out = Vec::with_capacity(updates.len());
        let mut schemas = Schemas::new();
        for upd in updates {
            let id = string_field(upd, "id");
            if id.is_empty() {
                continue;
            }

            if let Some(res) = update_with_schemas(tx, &mut schemas, entity, id, upd, owner) {
                out.push(res);
            }
        }
        save_schemas(tx, &mut schemas);
        results = Some(out);

        Ok(())
    });

    log_write_error("update_list", entity, err);

    results
}

pub fn dump_all() -> BTreeMap<Vec<u8>, Vec<Map>> {
    let mut result = BTreeMap::new();
    for entity in list_entity_types() {
        if entity == schema_entity() {
            continue;
        }

        let docs = list_entities(&entity, 0, 0, b"", true, None, b"", b"");
        result.insert(entity, docs);
    }

    result
}

pub fn count_all_entities() -> usize {
    let mut counter = 0;
    for entity in list_entity_types() {
        if entity == schema_entity() {
            continue;
        }

        counter += count_entities(&entity);
    }

    counter
}

json_struct! {
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct ImportRejection {
        pub entity: Vec<u8> => "entity",
        pub index: i64 => "index",
        pub id: String => "id" [omitempty],
        pub errors: Vec<ValidationError> => "errors",
    }
}

pub type ImportData = BTreeMap<Vec<u8>, Vec<Map>>;

pub const NULL_DOCUMENT_PANIC: &str = "cannot write a null document";

pub trait ImportItem {
    fn document(&self) -> Option<&Map>;
    fn document_mut(&mut self) -> Option<&mut Map>;
}

impl ImportItem for Map {
    fn document(&self) -> Option<&Map> {
        Some(self)
    }

    fn document_mut(&mut self) -> Option<&mut Map> {
        Some(self)
    }
}

impl ImportItem for Option<Map> {
    fn document(&self) -> Option<&Map> {
        self.as_ref()
    }

    fn document_mut(&mut self) -> Option<&mut Map> {
        self.as_mut()
    }
}

pub fn validate_import<T: ImportItem>(
    data: &BTreeMap<Vec<u8>, Vec<T>>,
    schema_for: &dyn Fn(&[u8]) -> Option<Map>,
) -> Vec<ImportRejection> {
    let mut rejections = Vec::new();
    if !schema_enabled() {
        return rejections;
    }

    let empty = Map::new();
    for (entity, items) in data {
        if entity.as_slice() == schema_entity() {
            continue;
        }

        let schema_data = schema_for(entity);
        if !schema::is_manual_schema(entity, schema_data.as_ref()) {
            continue;
        }

        for (index, item) in items.iter().enumerate() {
            let item = item.document().unwrap_or(&empty);
            let errs = schema::validate_entity(entity, item, schema_data.as_ref());
            if !errs.is_empty() {
                rejections.push(new_import_rejection(entity, index, item, errs));
            }
        }
    }

    rejections
}

pub fn new_import_rejection(
    entity: &[u8],
    index: usize,
    item: &Map,
    errs: Vec<ValidationError>,
) -> ImportRejection {
    ImportRejection {
        entity: entity.to_vec(),
        index: index as i64,
        id: text_of(string_field(item, "id")),
        errors: errs,
    }
}

const IMPORT_BATCH: usize = 1000;

fn unwritten_rejection<T: ImportItem>(
    entity: &[u8],
    index: usize,
    item: &T,
    message: &str,
) -> ImportRejection {
    let empty = Map::new();
    let errs = vec![ValidationError::new("", message.to_string())];
    new_import_rejection(entity, index, item.document().unwrap_or(&empty), errs)
}

pub fn import_all<T: ImportItem>(data: &mut BTreeMap<Vec<u8>, Vec<T>>) -> Vec<ImportRejection> {
    if let Some(rejections) = try_import_all(data) {
        return rejections;
    }

    let mut rejections = Vec::new();
    for (entity, items) in data.iter() {
        for (index, item) in items.iter().enumerate() {
            let message = "Error processing request";
            rejections.push(unwritten_rejection(entity, index, item, message));
        }
    }

    rejections
}

pub fn try_import_all<T: ImportItem>(
    data: &mut BTreeMap<Vec<u8>, Vec<T>>,
) -> Option<Vec<ImportRejection>> {
    try_import_listed(data, &ListedIds::default()).map(|(rejections, _, _)| rejections)
}

pub fn try_import_listed<T: ImportItem>(
    data: &mut BTreeMap<Vec<u8>, Vec<T>>,
    listed: &ListedIds,
) -> Option<(Vec<ImportRejection>, bool, KeptCopies)> {
    if !check_import_reads(data, listed) {
        return None;
    }

    let mut rejections = Vec::new();
    let mut stopped: Option<String> = None;
    let mut may_have_written = false;
    let mut kept = KeptCopies::default();
    for (entity, items) in data.iter_mut() {
        if stopped.is_none()
            && let Some(err) = storage::write_refusal()
        {
            storage::note_refused_write();
            stopped = Some(err.to_string());
        }
        let mut abandoned = stopped.clone();
        if abandoned.is_none() && items.is_empty() {
            match empty_for_import(entity) {
                Ok(()) => may_have_written = true,
                Err(err) => {
                    abandoned = Some(failure_message(&err));
                    if stops_import(&err) {
                        may_have_written = true;
                        stopped.clone_from(&abandoned);
                    }
                    log_write_error("delete_documents", entity, Err(err));
                }
            }
        }

        let mut emptied = items.is_empty();
        let mut written = 0;
        let mut start = 0;
        while abandoned.is_none() && start < items.len() {
            let end = batch_end(start, items.len(), IMPORT_BATCH, |i| {
                items[i]
                    .document()
                    .map_or(0, |doc| reference_count(entity, doc))
            });
            let mut invalid: Vec<ImportRejection> = Vec::new();
            let mut attempts: Vec<(usize, Map)> = Vec::new();
            let mut batch_kept = KeptCopies::default();
            let result = update(|tx| {
                invalid = Vec::new();
                attempts = Vec::new();
                batch_kept = KeptCopies::default();
                if !emptied {
                    read_schema_for_import(tx, entity);
                    tx.reset_entity(entity);
                }
                let mut schemas = Schemas::new();
                for (index, item) in items.iter().enumerate().take(end).skip(start) {
                    let Some(item) = item.document() else {
                        let empty = Map::new();
                        let errs = validate_write(tx, &mut schemas, entity, &empty, false);
                        if !errs.is_empty() {
                            invalid.push(new_import_rejection(entity, index, &empty, errs));
                            continue;
                        }
                        std::panic::panic_any(NULL_DOCUMENT_PANIC.to_string());
                    };
                    let mut attempt = deep_copy_document(item);
                    let mark = batch_kept.mark();
                    let errs = write_imported_document(
                        tx,
                        &mut schemas,
                        entity,
                        &mut attempt,
                        listed,
                        &mut batch_kept,
                    );
                    if !errs.is_empty() {
                        batch_kept.rewind(mark);
                        invalid.push(new_import_rejection(entity, index, item, errs));
                        continue;
                    }
                    attempts.push((index, attempt));
                }
                if !emptied && attempts.is_empty() {
                    return Err(Box::new(ValidationFailed));
                }
                save_schemas(tx, &mut schemas);
                Ok(())
            });

            match result {
                Ok(()) => {
                    emptied = true;
                    may_have_written = true;
                    written += attempts.len();
                    kept.merge(batch_kept);
                    for (index, attempt) in attempts {
                        if let Some(item) = items[index].document_mut() {
                            replace_contents(item, attempt);
                        }
                    }
                    rejections.append(&mut invalid);
                }
                Err(err) if err.downcast_ref::<ValidationFailed>().is_some() => {
                    rejections.append(&mut invalid);
                }
                Err(err) => {
                    let message = failure_message(&err);
                    if stops_import(&err) {
                        may_have_written = true;
                        stopped = Some(message.clone());
                    }
                    if stopped.is_some() || !emptied {
                        abandoned = Some(message.clone());
                    }
                    log_write_error("import", entity, Err(err));
                    let mut invalid = invalid.into_iter().peekable();
                    for (index, item) in items.iter().enumerate().take(end).skip(start) {
                        rejections.push(
                            invalid
                                .next_if(|r| r.index == index as i64)
                                .unwrap_or_else(|| {
                                    unwritten_rejection(entity, index, item, &message)
                                }),
                        );
                    }
                }
            }
            start = end;
        }

        if let Some(message) = &abandoned {
            for (index, item) in items.iter().enumerate().skip(start) {
                rejections.push(unwritten_rejection(entity, index, item, message));
            }
        }

        log::debug(
            "entity type imported",
            kv!["component" => "api", "entity" => entity.as_slice(), "documents" => written as i64],
        );
    }

    Some((rejections, may_have_written, kept))
}

#[derive(Clone, Debug, Default)]
pub struct BatchOperation {
    pub kind: String,
    pub entity: Vec<u8>,
    pub id: Vec<u8>,
    pub data: Map,
    pub fields: ByteFields,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchError {
    Validation,
    Update,
}

impl fmt::Display for BatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            BatchError::Validation => "validation error",
            BatchError::Update => "update failed",
        })
    }
}

impl std::error::Error for BatchError {}

pub const ERR_BATCH_VALIDATION: BatchError = BatchError::Validation;
pub const ERR_BATCH_UPDATE: BatchError = BatchError::Update;

pub fn commit_batch(ops: &[BatchOperation]) -> Result<(), BoxError> {
    update(|tx| {
        let mut schemas = Schemas::new();
        for op in ops {
            match op.kind.as_str() {
                "write" => {
                    let mut data = deep_copy_document(&op.data);
                    op.fields.apply(&mut data);
                    let owner = op.fields.get(USERNAME_FIELD);
                    let errs = write_entity_tx_as(
                        tx,
                        &mut schemas,
                        &op.entity,
                        &mut data,
                        true,
                        &op.fields,
                        owner,
                    );
                    if !errs.is_empty() {
                        return Err(Box::new(BatchError::Validation));
                    }
                }
                "update" => {
                    let owner = op.fields.get(USERNAME_FIELD);
                    let updated =
                        update_with_schemas(tx, &mut schemas, &op.entity, &op.id, &op.data, owner);
                    if updated.is_none() {
                        return Err(Box::new(BatchError::Update));
                    }
                }
                "delete" => {
                    if op.entity == schema_entity() {
                        save_schemas(tx, &mut schemas);
                    }
                    tx.delete(&op.entity, &op.id);
                }
                _ => {}
            }
        }
        save_schemas(tx, &mut schemas);

        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_only_known_failures_are_described() {
        let message = |err: BoxError| failure_message(&err);
        assert_eq!(
            message(errors::new("open /srv/data/log/000001.seg: broken")),
            "Error processing request"
        );
        assert_eq!(message(Box::new(ariane::ERR_DISK_FULL)), "disk full");
        assert_eq!(
            message(Box::new(ariane::ERR_WRITE_FAILED)),
            "storage write failed"
        );
        assert_eq!(message(Box::new(NotOpen)), "server shutting down");
    }
}

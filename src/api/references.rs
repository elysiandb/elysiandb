use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use crate::ariane::{
    self, BATCH_REFERENCE_KEYS, decode_map, limited_document_refs, reference_keys,
};
use crate::gocompat::json::{self, Map, Value};
use crate::gocompat::strconv;
use crate::schema::{self, ValidationError};
use crate::uuid;

use super::listing::{CopyPaths, ListedIds};
use super::relationship::{extract_sub_entities_keeping, merge_with_existing, relink_copies};
use super::storage::{
    ImportItem, ImportRejection, new_import_rejection, read_entity_by_id, read_entity_bytes_by_id,
    schema_enabled, schema_strict,
};

fn as_stored(doc: &Map) -> Option<Value> {
    let bytes = json::marshal(doc).ok()?;
    decode_map(&bytes).ok().flatten().map(Value::Object)
}

fn stored_documents(entity: &[u8], doc: &Map, listed: &ListedIds) -> Vec<Value> {
    let mut parent = doc.clone();
    let subs = extract_sub_entities_keeping(entity, &mut parent, |copy| listed.keeps(copy));
    let mut docs = Vec::with_capacity(subs.len() + 1);
    docs.extend(as_stored(&parent));
    for mut sub in subs {
        sub.remove("@entity");
        docs.extend(as_stored(&sub));
    }
    docs
}

pub fn reference_limit(entity: &[u8], doc: &Map) -> Option<ariane::Error> {
    first_limit(entity, doc, &ListedIds::default())
}

pub(super) fn stored_reference_limit(doc: &Map) -> Option<ariane::Error> {
    limited_document_refs(as_stored(doc).as_ref())
        .err()
        .map(ariane::Error::from)
}

pub fn map_reference_keys(doc: &mut Map) -> usize {
    let mut value = Value::Object(std::mem::take(doc));
    let keys = reference_keys(Some(&value));
    if let Value::Object(m) = &mut value {
        *doc = std::mem::take(m);
    }
    keys
}

pub fn stored_reference_keys(doc: &Map) -> usize {
    as_stored(doc).map_or(0, |d| reference_keys(Some(&d)))
}

pub fn reference_count(entity: &[u8], doc: &Map) -> usize {
    stored_documents(entity, doc, &ListedIds::default())
        .iter()
        .map(|d| reference_keys(Some(d)))
        .sum()
}

#[doc(hidden)]
pub fn batch_end(
    start: usize,
    len: usize,
    max_docs: usize,
    mut keys_of: impl FnMut(usize) -> usize,
) -> usize {
    let mut total = 0usize;
    let mut end = start;
    while end < len && end - start < max_docs {
        let keys = keys_of(end);
        if end > start && total + keys > BATCH_REFERENCE_KEYS {
            break;
        }
        total += keys;
        end += 1;
    }
    end
}

type DocKey = (Vec<u8>, Vec<u8>);

type Docs = HashMap<DocKey, Arc<Map>>;

type DecodedSchema = (Arc<[u8]>, Option<Arc<Map>>);

const SCHEMAS: &[u8] = schema::SCHEMA_ENTITY.as_bytes();

fn first_limit(entity: &[u8], doc: &Map, listed: &ListedIds) -> Option<ariane::Error> {
    stored_documents(entity, doc, listed).iter().find_map(|d| {
        limited_document_refs(Some(d))
            .err()
            .map(ariane::Error::from)
    })
}

fn string_bytes(doc: &Map, key: &str) -> Vec<u8> {
    match doc.get(key) {
        Some(Value::String(s)) => s.as_bytes().to_vec(),
        _ => Vec::new(),
    }
}

pub(super) fn collect_targets(doc: &Map, out: &mut HashSet<DocKey>) {
    let mut stack: Vec<&Value> = doc.values().collect();
    while let Some(v) = stack.pop() {
        match v {
            Value::Object(m) => {
                if let Some(Value::String(name)) = m.get("@entity")
                    && !name.is_empty()
                {
                    for key in ["id", "@id"] {
                        let id = string_bytes(m, key);
                        if !id.is_empty() {
                            out.insert((name.as_bytes().to_vec(), id));
                        }
                    }
                }
                stack.extend(m.values());
            }
            Value::Array(items) => stack.extend(items.iter()),
            Value::DocList(maps) => {
                for m in maps {
                    stack.extend(m.values());
                }
            }
            _ => {}
        }
    }
}

enum Refusal {
    Limit(ariane::Error),
    Nested {
        entity: Vec<u8>,
        rank: usize,
        errors: Vec<ValidationError>,
    },
}

fn refusal_errors(doc: &Map, refusal: Refusal, listed: &ListedIds) -> Vec<ValidationError> {
    match refusal {
        Refusal::Limit(err) => vec![ValidationError::new("", err.to_string())],
        Refusal::Nested {
            entity,
            rank,
            errors,
        } => {
            let mut written = doc.clone();
            if !matches!(written.get("id"), Some(Value::String(s)) if !s.is_empty()) {
                written.remove("id");
            }
            let path = CopyPaths::of(&written, listed).path(rank);
            nested_errors(&entity, &path, errors)
        }
    }
}

pub(super) fn nested_errors(
    entity: &[u8],
    path: &str,
    errors: Vec<ValidationError>,
) -> Vec<ValidationError> {
    let entity = strconv::quote(entity);
    errors
        .into_iter()
        .map(|e| {
            let field = match (path.is_empty(), e.field.is_empty()) {
                (true, _) => e.field,
                (false, true) => path.to_string(),
                (false, false) => format!("{path}.{}", e.field),
            };
            let message = format!("nested document of entity {entity}: {}", e.message);
            ValidationError::new(field, message)
        })
        .collect()
}

struct ImportCheck {
    listed: ListedIds,
    targets: HashSet<DocKey>,
    overlay: Docs,
    reset: HashSet<Vec<u8>>,
    written: HashSet<DocKey>,
    schemas_read: RefCell<HashMap<Vec<u8>, DecodedSchema>>,
}

impl ImportCheck {
    fn in_import(&self, pending: &Docs, key: &DocKey) -> Option<Arc<Map>> {
        pending
            .get(key)
            .or_else(|| self.overlay.get(key))
            .map(Arc::clone)
    }

    fn stored(&self, pending: &Docs, key: &DocKey) -> Option<Arc<Map>> {
        if let Some(doc) = self.in_import(pending, key) {
            return Some(doc);
        }
        if self.reset.contains(&key.0) {
            return None;
        }
        read_entity_by_id(&key.0, &key.1).map(Arc::new)
    }

    fn holds(&self, pending: &Docs, key: &DocKey) -> bool {
        self.written.contains(key) || self.stored(pending, key).is_some()
    }

    fn schema_of(&self, pending: &Docs, entity: &[u8]) -> Option<Arc<Map>> {
        let key = (SCHEMAS.to_vec(), entity.to_vec());
        if let Some(doc) = self.in_import(pending, &key) {
            return Some(doc);
        }
        if self.reset.contains(SCHEMAS) {
            return None;
        }
        self.stored_schema(entity)
    }

    fn stored_schema(&self, entity: &[u8]) -> Option<Arc<Map>> {
        let bytes = read_entity_bytes_by_id(SCHEMAS, entity)?;
        if let Some((read, schema)) = self.schemas_read.borrow().get(entity)
            && *read == bytes
        {
            return schema.clone();
        }

        let schema = decode_map(&bytes).ok().flatten().map(Arc::new);
        self.schemas_read
            .borrow_mut()
            .insert(entity.to_vec(), (bytes, schema.clone()));

        schema
    }

    fn breaks_schema(&self, pending: &Docs, entity: &[u8], doc: &Map) -> bool {
        !schema_errors(|| self.schema_of(pending, entity), entity, doc).is_empty()
    }

    fn errors_of_a_schema_changed_by_the_import(
        &self,
        entity: &[u8],
        doc: &Map,
    ) -> Vec<ValidationError> {
        let errors = schema_errors(|| self.schema_of(&Docs::new(), entity), entity, doc);
        if errors.is_empty()
            || !schema_errors(|| self.stored_schema(entity), entity, doc).is_empty()
        {
            return Vec::new();
        }

        errors
    }

    fn update_schema(&self, entity: &[u8], doc: &Map, pending: &mut Docs) -> Option<Refusal> {
        if !schema_enabled() || entity == SCHEMAS {
            return None;
        }
        let current = self.schema_of(pending, entity);
        if schema_strict()
            && current
                .as_ref()
                .is_some_and(|c| schema::is_manual_schema(entity, Some(c)))
        {
            return None;
        }
        let merged = schema::merge_analyzed_schema(entity, current.as_deref(), doc)?;
        if current.as_deref() == Some(&merged) {
            return None;
        }
        self.write(SCHEMAS, merged, pending)
    }

    fn write_sub(&self, mut sub: Map, rank: usize, pending: &mut Docs) -> Option<Refusal> {
        let name = match sub.remove("@entity").as_ref() {
            Some(Value::String(s)) => s.as_bytes().to_vec(),
            _ => Vec::new(),
        };
        let key = (name, string_bytes(&sub, "id"));
        let mut stored = self.stored(pending, &key).map(Arc::unwrap_or_clone);
        if let Some(stored) = &mut stored {
            relink_copies(stored, |entity, id| {
                !self.listed.drops(entity, id)
                    && self.holds(pending, &(entity.to_vec(), id.to_vec()))
            });
        }
        let merged = merge_with_existing(sub, stored);
        let errors = schema_errors(|| self.schema_of(pending, &key.0), &key.0, &merged);
        if !errors.is_empty() {
            return Some(match stored_reference_limit(&merged) {
                Some(err) => Refusal::Limit(err),
                None => Refusal::Nested {
                    entity: key.0,
                    rank,
                    errors,
                },
            });
        }

        self.store(&key.0, merged, pending)
    }

    fn write(&self, entity: &[u8], mut doc: Map, pending: &mut Docs) -> Option<Refusal> {
        if self.breaks_schema(pending, entity, &doc) {
            return first_limit(entity, &doc, &self.listed).map(Refusal::Limit);
        }

        let has_id = matches!(doc.get("id"), Some(Value::String(s)) if !s.is_empty());
        if !has_id {
            doc.insert("id".to_string(), Value::String(uuid::new_v7()));
        }

        let subs = extract_sub_entities_keeping(entity, &mut doc, |copy| self.listed.keeps(copy));
        for (rank, sub) in subs.into_iter().enumerate() {
            if self.listed.covers(&sub) {
                continue;
            }
            if let Some(err) = self.write_sub(sub, rank, pending) {
                return Some(err);
            }
        }

        self.store(entity, doc, pending)
    }

    fn store(&self, entity: &[u8], doc: Map, pending: &mut Docs) -> Option<Refusal> {
        let stored = as_stored(&doc)?;
        if let Err(limit) = limited_document_refs(Some(&stored)) {
            return Some(Refusal::Limit(ariane::Error::from(limit)));
        }

        let key = (entity.to_vec(), string_bytes(&doc, "id"));
        let err = self.update_schema(entity, &doc, pending);
        pending.insert(key, Arc::new(doc));
        err
    }

    fn keep(&mut self, pending: Docs) {
        for (key, doc) in pending {
            self.written.insert(key.clone());
            if key.0 == SCHEMAS || self.targets.contains(&key) {
                self.overlay.insert(key, doc);
            }
        }
    }
}

fn schema_errors(
    current: impl FnOnce() -> Option<Arc<Map>>,
    entity: &[u8],
    doc: &Map,
) -> Vec<ValidationError> {
    if !schema_enabled() || entity == SCHEMAS {
        return Vec::new();
    }
    let Some(current) = current() else {
        return Vec::new();
    };
    if !schema::is_manual_schema(entity, Some(&current)) {
        return Vec::new();
    }
    schema::validate_entity_shared(entity, doc, &current)
}

pub fn import_reference_rejections<T: ImportItem>(
    data: &BTreeMap<Vec<u8>, Vec<T>>,
) -> Vec<ImportRejection> {
    let mut check = ImportCheck {
        listed: ListedIds::of(data),
        targets: HashSet::new(),
        overlay: HashMap::new(),
        reset: HashSet::new(),
        written: HashSet::new(),
        schemas_read: RefCell::default(),
    };
    for items in data.values() {
        for item in items.iter().filter_map(ImportItem::document) {
            collect_targets(item, &mut check.targets);
        }
    }

    let mut rejections = Vec::new();
    for (entity, items) in data {
        check.reset.insert(entity.clone());
        check.overlay.retain(|(name, _), _| name != entity);
        for (index, item) in items.iter().enumerate() {
            let Some(item) = item.document() else {
                continue;
            };
            let errs = check.errors_of_a_schema_changed_by_the_import(entity, item);
            if !errs.is_empty() {
                rejections.push(new_import_rejection(entity, index, item, errs));
                continue;
            }
            let mut pending = Docs::new();
            match check.write(entity, item.clone(), &mut pending) {
                None => check.keep(pending),
                Some(refusal) => {
                    let errs = refusal_errors(item, refusal, &check.listed);
                    rejections.push(new_import_rejection(entity, index, item, errs));
                }
            }
        }
    }

    rejections
}

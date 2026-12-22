use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use crate::ariane::{
    self, BATCH_REFERENCE_KEYS, decode_map, limited_document_refs, reference_keys,
};
use crate::gocompat::json::{self, Map, Value};
use crate::schema::{self, ValidationError};
use crate::uuid;

use super::relationship::{extract_sub_entities, merge_with_existing, relink_copies};
use super::storage::{
    ImportItem, ImportRejection, new_import_rejection, read_entity_by_id, schema_enabled,
    schema_strict,
};

fn as_stored(doc: &Map) -> Option<Value> {
    let bytes = json::marshal(doc).ok()?;
    decode_map(&bytes).ok().flatten().map(Value::Object)
}

fn stored_documents(entity: &[u8], doc: &Map) -> Vec<Value> {
    let mut parent = doc.clone();
    let subs = extract_sub_entities(entity, &mut parent);
    let mut docs = Vec::with_capacity(subs.len() + 1);
    docs.extend(as_stored(&parent));
    for mut sub in subs {
        sub.remove("@entity");
        docs.extend(as_stored(&sub));
    }
    docs
}

pub fn reference_limit(entity: &[u8], doc: &Map) -> Option<ariane::Error> {
    first_limit(entity, doc)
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
    stored_documents(entity, doc)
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

const SCHEMAS: &[u8] = schema::SCHEMA_ENTITY.as_bytes();

fn first_limit(entity: &[u8], doc: &Map) -> Option<ariane::Error> {
    stored_documents(entity, doc).iter().find_map(|d| {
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

fn collect_targets(doc: &Map, out: &mut HashSet<DocKey>) {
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

struct ImportCheck {
    targets: HashSet<DocKey>,
    overlay: HashMap<DocKey, Map>,
    reset: HashSet<Vec<u8>>,
}

impl ImportCheck {
    fn stored(&self, pending: &HashMap<DocKey, Map>, key: &DocKey) -> Option<Map> {
        if let Some(doc) = pending.get(key) {
            return Some(doc.clone());
        }
        if let Some(doc) = self.overlay.get(key) {
            return Some(doc.clone());
        }
        if self.reset.contains(&key.0) {
            return None;
        }
        read_entity_by_id(&key.0, &key.1)
    }

    fn schema_of(&self, pending: &HashMap<DocKey, Map>, entity: &[u8]) -> Option<Map> {
        self.stored(pending, &(SCHEMAS.to_vec(), entity.to_vec()))
    }

    fn breaks_schema(&self, pending: &HashMap<DocKey, Map>, entity: &[u8], doc: &Map) -> bool {
        if !schema_enabled() || entity == SCHEMAS {
            return false;
        }
        let Some(current) = self.schema_of(pending, entity) else {
            return false;
        };
        if !schema::is_manual_schema(entity, Some(&current)) {
            return false;
        }
        !schema::validate_entity_shared(entity, doc, &Arc::new(current)).is_empty()
    }

    fn update_schema(
        &self,
        entity: &[u8],
        doc: &Map,
        pending: &mut HashMap<DocKey, Map>,
    ) -> Option<ariane::Error> {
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
        let merged = schema::merge_analyzed_schema(entity, current.as_ref(), doc)?;
        if current.as_ref() == Some(&merged) {
            return None;
        }
        self.write(SCHEMAS, merged, pending)
    }

    fn write_sub(&self, mut sub: Map, pending: &mut HashMap<DocKey, Map>) -> Option<ariane::Error> {
        let name = match sub.remove("@entity").as_ref() {
            Some(Value::String(s)) => s.as_bytes().to_vec(),
            _ => Vec::new(),
        };
        let key = (name, string_bytes(&sub, "id"));
        let mut stored = self.stored(pending, &key);
        if let Some(stored) = &mut stored {
            relink_copies(stored, |_, _| true);
        }
        let merged = merge_with_existing(sub, stored);
        if self.breaks_schema(pending, &key.0, &merged) {
            return first_limit(&key.0, &merged);
        }

        self.store(&key.0, merged, pending)
    }

    fn write(
        &self,
        entity: &[u8],
        mut doc: Map,
        pending: &mut HashMap<DocKey, Map>,
    ) -> Option<ariane::Error> {
        if self.breaks_schema(pending, entity, &doc) {
            return first_limit(entity, &doc);
        }

        let has_id = matches!(doc.get("id"), Some(Value::String(s)) if !s.is_empty());
        if !has_id {
            doc.insert("id".to_string(), Value::String(uuid::new_v7()));
        }

        for sub in extract_sub_entities(entity, &mut doc) {
            if let Some(err) = self.write_sub(sub, pending) {
                return Some(err);
            }
        }

        self.store(entity, doc, pending)
    }

    fn store(
        &self,
        entity: &[u8],
        doc: Map,
        pending: &mut HashMap<DocKey, Map>,
    ) -> Option<ariane::Error> {
        let stored = as_stored(&doc)?;
        if let Err(limit) = limited_document_refs(Some(&stored)) {
            return Some(ariane::Error::from(limit));
        }

        let key = (entity.to_vec(), string_bytes(&doc, "id"));
        let err = self.update_schema(entity, &doc, pending);
        pending.insert(key, doc);
        err
    }

    fn keep(&mut self, pending: HashMap<DocKey, Map>) {
        for (key, doc) in pending {
            if key.0 == SCHEMAS || self.targets.contains(&key) {
                self.overlay.insert(key, doc);
            }
        }
    }
}

pub fn import_reference_rejections<T: ImportItem>(
    data: &BTreeMap<Vec<u8>, Vec<T>>,
) -> Vec<ImportRejection> {
    let mut check = ImportCheck {
        targets: HashSet::new(),
        overlay: HashMap::new(),
        reset: HashSet::new(),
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
            let mut pending = HashMap::new();
            match check.write(entity, item.clone(), &mut pending) {
                None => check.keep(pending),
                Some(err) => {
                    let errs = vec![ValidationError::new("", err.to_string())];
                    rejections.push(new_import_rejection(entity, index, item, errs));
                }
            }
        }
    }

    rejections
}

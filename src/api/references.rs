use crate::ariane::{
    self, BATCH_REFERENCE_KEYS, decode_map, limited_document_refs, reference_keys,
};
use crate::gocompat::json::{self, Map, Value};

use super::relationship::extract_sub_entities;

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
    stored_documents(entity, doc).iter().find_map(|d| {
        limited_document_refs(Some(d))
            .err()
            .map(ariane::Error::from)
    })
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

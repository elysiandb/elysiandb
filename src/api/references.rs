use crate::ariane::{self, MAX_TX_REFERENCES, limited_document_refs, reference_keys};
use crate::gocompat::json::{Map, Value};

use super::relationship::extract_sub_entities;

fn stored_limit(doc: Map) -> Option<ariane::Error> {
    let doc = Value::Object(doc);
    limited_document_refs(Some(&doc))
        .err()
        .map(ariane::Error::from)
}

fn stored_documents(entity: &[u8], doc: &Map) -> Vec<Map> {
    let mut parent = doc.clone();
    let subs = extract_sub_entities(entity, &mut parent);
    let mut docs = vec![parent];
    for mut sub in subs {
        sub.remove("@entity");
        docs.push(sub);
    }
    docs
}

pub fn reference_limit(entity: &[u8], doc: &Map) -> Option<ariane::Error> {
    stored_documents(entity, doc)
        .into_iter()
        .find_map(stored_limit)
}

pub fn map_reference_keys(doc: &mut Map) -> usize {
    let mut value = Value::Object(std::mem::take(doc));
    let keys = reference_keys(Some(&value));
    if let Value::Object(m) = &mut value {
        *doc = std::mem::take(m);
    }
    keys
}

pub fn reference_count(entity: &[u8], doc: &Map) -> usize {
    stored_documents(entity, doc)
        .iter_mut()
        .map(map_reference_keys)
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
        if end > start && total + keys > MAX_TX_REFERENCES {
            break;
        }
        total += keys;
        end += 1;
    }
    end
}

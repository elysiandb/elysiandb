use std::collections::{BTreeMap, HashMap, HashSet};

use crate::gocompat::json::{Map, Value};
use crate::schema::ValidationError;

use super::relationship::{explicit_id, sub_entity_name};
use super::storage::{ImportItem, ImportRejection, new_import_rejection};

fn text_field<'a>(doc: &'a Map, key: &str) -> Option<&'a str> {
    match doc.get(key) {
        Some(Value::String(s)) if !s.is_empty() => Some(s),
        _ => None,
    }
}

const MAX_LINKED_COPIES: usize = 32;

#[derive(Clone, Debug, Default)]
pub struct ListedIds(HashMap<Vec<u8>, HashSet<Vec<u8>>>);

impl ListedIds {
    pub fn of<T: ImportItem>(data: &BTreeMap<Vec<u8>, Vec<T>>) -> ListedIds {
        let mut listed = HashMap::new();
        for (entity, items) in data {
            let ids = items
                .iter()
                .filter_map(ImportItem::document)
                .filter_map(|doc| text_field(doc, "id"))
                .map(|id| id.as_bytes().to_vec())
                .collect();
            listed.insert(entity.clone(), ids);
        }

        ListedIds(listed)
    }

    fn of_the_entity_of(&self, copy: &Map) -> Option<&HashSet<Vec<u8>>> {
        self.0.get(text_field(copy, "@entity")?.as_bytes())
    }

    pub(super) fn covers(&self, copy: &Map) -> bool {
        let Some(id) = explicit_id(copy) else {
            return false;
        };
        self.of_the_entity_of(copy)
            .is_some_and(|ids| ids.contains(id.as_bytes()))
    }

    pub(super) fn drops(&self, entity: &[u8], id: &[u8]) -> bool {
        self.0.get(entity).is_some_and(|ids| !ids.contains(id))
    }

    pub(super) fn keeps(&self, copy: &Map) -> bool {
        self.of_the_entity_of(copy).is_some() && (!self.covers(copy) || self.loses_inside(copy))
    }

    fn loses_inside(&self, copy: &Map) -> bool {
        let mut stack: Vec<(&Value, bool, usize)> = copy.values().map(|v| (v, false, 0)).collect();
        while let Some((value, buried, above)) = stack.pop() {
            match value {
                Value::Object(m) => {
                    let full =
                        sub_entity_name(m).is_some() && !m.keys().all(|key| is_identity(key));
                    let depth = above + usize::from(full);
                    let gone = buried || self.of_the_entity_of(m).is_some();
                    if depth > MAX_LINKED_COPIES || (full && gone && !self.covers(m)) {
                        return true;
                    }
                    stack.extend(m.values().map(|v| (v, buried, depth)));
                }
                Value::Array(items) => stack.extend(
                    items
                        .iter()
                        .map(|v| (v, buried || matches!(v, Value::Array(_)), above)),
                ),
                _ => {}
            }
        }

        false
    }
}

const MAX_PATH_BYTES: usize = 256;

struct Node<'a> {
    parent: Option<usize>,
    key: &'a str,
    index: Option<usize>,
}

enum Step<'a> {
    Enter(usize, &'a Map),
    Leave(usize),
}

fn is_identity(key: &str) -> bool {
    matches!(key, "@entity" | "id" | "@id")
}

pub(super) struct CopyPaths<'a> {
    nodes: Vec<Node<'a>>,
    copies: Vec<usize>,
}

impl<'a> CopyPaths<'a> {
    pub(super) fn of(doc: &'a Map, listed: &ListedIds) -> CopyPaths<'a> {
        let mut found = CopyPaths {
            nodes: Vec::new(),
            copies: Vec::new(),
        };
        let mut stack = Vec::new();
        found.push_objects(&mut stack, None, doc, false);
        while let Some(step) = stack.pop() {
            match step {
                Step::Leave(node) => found.copies.push(node),
                Step::Enter(node, m) => {
                    let copy = sub_entity_name(m).is_some();
                    if copy {
                        if m.keys().all(|key| is_identity(key)) || listed.keeps(m) {
                            continue;
                        }
                        stack.push(Step::Leave(node));
                    }
                    found.push_objects(&mut stack, Some(node), m, copy);
                }
            }
        }

        found
    }

    fn push_objects(
        &mut self,
        stack: &mut Vec<Step<'a>>,
        parent: Option<usize>,
        map: &'a Map,
        copy: bool,
    ) {
        for (key, value) in map.iter().rev() {
            if copy && is_identity(key) {
                continue;
            }
            match value {
                Value::Object(m) => stack.push(self.enter(parent, key, None, m)),
                Value::Array(items) => {
                    for (i, item) in items.iter().enumerate().rev() {
                        if let Value::Object(m) = item {
                            stack.push(self.enter(parent, key, Some(i), m));
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn enter(
        &mut self,
        parent: Option<usize>,
        key: &'a str,
        index: Option<usize>,
        map: &'a Map,
    ) -> Step<'a> {
        self.nodes.push(Node { parent, key, index });
        Step::Enter(self.nodes.len() - 1, map)
    }

    pub(super) fn path(&self, rank: usize) -> String {
        let mut segments = Vec::new();
        let mut length = 0;
        let mut next = self.copies.get(rank).copied();
        while let Some(node) = next.and_then(|n| self.nodes.get(n)) {
            let index = node.index.map(|i| format!("[{i}]")).unwrap_or_default();
            length += node.key.len() + index.len() + 1;
            if length > MAX_PATH_BYTES {
                return String::new();
            }
            segments.push(format!("{}{index}", node.key));
            next = node.parent;
        }
        segments.reverse();

        segments.join(".")
    }
}

pub fn import_listing_rejections<T: ImportItem>(
    data: &BTreeMap<Vec<u8>, Vec<T>>,
) -> Vec<ImportRejection> {
    let mut rejections = Vec::new();
    for (entity, items) in data {
        let mut seen = HashSet::new();
        for (index, item) in items.iter().enumerate() {
            let Some(item) = item.document() else {
                continue;
            };
            if text_field(item, "id").is_some_and(|id| !seen.insert(id)) {
                let error =
                    ValidationError::new("id", "this id is listed more than once".to_string());
                rejections.push(new_import_rejection(entity, index, item, vec![error]));
            }
        }
    }

    rejections
}

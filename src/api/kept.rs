use crate::gocompat::json::{Map, Value};

use super::relationship::{explicit_id, sub_entity_name};

const MAX_ENTRIES: usize = 100;
const MAX_TEXT_CHARS: usize = 200;

struct Node<'a> {
    parent: Option<usize>,
    key: &'a str,
    index: Option<usize>,
}

#[derive(Default)]
pub struct KeptCopies {
    total: usize,
    entries: Vec<Value>,
}

impl KeptCopies {
    pub fn total(&self) -> usize {
        self.total
    }

    pub fn entries(&self) -> &[Value] {
        &self.entries
    }

    pub(super) fn mark(&self) -> (usize, usize) {
        (self.total, self.entries.len())
    }

    pub(super) fn rewind(&mut self, (total, entries): (usize, usize)) {
        self.total = total;
        self.entries.truncate(entries);
    }

    pub(super) fn merge(&mut self, other: KeptCopies) {
        self.total += other.total;
        let room = MAX_ENTRIES.saturating_sub(self.entries.len());
        self.entries.extend(other.entries.into_iter().take(room));
    }

    pub(super) fn record(&mut self, entity: &[u8], doc: &Map) {
        let mut nodes = Vec::new();
        let mut stack = Vec::new();
        push_objects(&mut nodes, &mut stack, None, doc);
        while let Some((node, map)) = stack.pop() {
            let Some(name) = sub_entity_name(map) else {
                push_objects(&mut nodes, &mut stack, Some(node), map);
                continue;
            };
            if map
                .keys()
                .all(|key| matches!(key.as_str(), "@entity" | "id" | "@id"))
            {
                continue;
            }

            self.total += 1;
            if self.entries.len() < MAX_ENTRIES {
                let mut target = Map::new();
                target.insert("entity".to_string(), text(&name));
                if let Some(id) = explicit_id(map) {
                    target.insert("id".to_string(), text(id));
                }

                let mut entry = Map::new();
                entry.insert("entity".to_string(), text(&String::from_utf8_lossy(entity)));
                if let Some(Value::String(id)) = doc.get("id") {
                    entry.insert("id".to_string(), text(id));
                }
                entry.insert("field".to_string(), text(&field(&nodes, node)));
                entry.insert("target".to_string(), Value::Object(target));
                self.entries.push(Value::Object(entry));
            }
        }
    }
}

fn push_objects<'a>(
    nodes: &mut Vec<Node<'a>>,
    stack: &mut Vec<(usize, &'a Map)>,
    parent: Option<usize>,
    map: &'a Map,
) {
    for (key, value) in map.iter().rev() {
        match value {
            Value::Object(m) => enter(
                nodes,
                stack,
                Node {
                    parent,
                    key,
                    index: None,
                },
                m,
            ),
            Value::Array(items) => {
                for (i, item) in items.iter().enumerate().rev() {
                    if let Value::Object(m) = item {
                        let node = Node {
                            parent,
                            key,
                            index: Some(i),
                        };
                        enter(nodes, stack, node, m);
                    }
                }
            }
            _ => {}
        }
    }
}

fn enter<'a>(
    nodes: &mut Vec<Node<'a>>,
    stack: &mut Vec<(usize, &'a Map)>,
    node: Node<'a>,
    map: &'a Map,
) {
    nodes.push(node);
    stack.push((nodes.len() - 1, map));
}

fn field(nodes: &[Node<'_>], node: usize) -> String {
    let mut segments = Vec::new();
    let mut next = Some(node);
    while let Some(node) = next.and_then(|n| nodes.get(n)) {
        segments.push(node);
        next = node.parent;
    }

    let mut path = String::new();
    let mut chars = 0;
    for node in segments.iter().rev() {
        if chars >= MAX_TEXT_CHARS {
            break;
        }
        let mut segment = String::new();
        if chars > 0 {
            segment.push('.');
        }
        segment.extend(node.key.chars().take(MAX_TEXT_CHARS));
        if let Some(index) = node.index {
            segment.push_str(&format!(".{index}"));
        }
        chars += segment.chars().count();
        path.push_str(&segment);
    }

    path
}

fn text(value: &str) -> Value {
    Value::String(value.chars().take(MAX_TEXT_CHARS).collect())
}

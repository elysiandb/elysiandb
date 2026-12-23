use crate::gocompat::json::{Map, Value};
use crate::uuid;

enum Slot {
    Field(String),
    Item,
    Sub,
}

enum Frame {
    Map {
        map: Map,
        keys: std::vec::IntoIter<String>,
        slot: Option<Slot>,
    },
    Array {
        items: std::vec::IntoIter<Value>,
        out: Vec<Value>,
        key: String,
    },
}

fn map_frame(map: Map, slot: Option<Slot>) -> Frame {
    let keys: Vec<String> = map.keys().cloned().collect();
    Frame::Map {
        map,
        keys: keys.into_iter(),
        slot,
    }
}

pub(super) fn sub_entity_name(m: &Map) -> Option<String> {
    match m.get("@entity") {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        _ => None,
    }
}

fn link(name: &str, id: &str) -> Value {
    let mut m = Map::new();
    m.insert("@entity".to_string(), Value::String(name.to_string()));
    m.insert("id".to_string(), Value::String(id.to_string()));
    Value::Object(m)
}

pub fn extract_sub_entities(entity: &[u8], data: &mut Map) -> Vec<Map> {
    extract_sub_entities_keeping(entity, data, |_| false)
}

pub(super) fn extract_sub_entities_keeping(
    _entity: &[u8],
    data: &mut Map,
    mut keeps: impl FnMut(&Map) -> bool,
) -> Vec<Map> {
    let mut subs: Vec<Map> = Vec::new();
    let mut stack = vec![map_frame(std::mem::take(data), None)];

    loop {
        let Some(top) = stack.last_mut() else {
            return subs;
        };

        let mut push: Option<Frame> = None;
        let mut finished = false;
        match top {
            Frame::Map { map, keys, .. } => match keys.next() {
                Some(k) => {
                    let Some(v) = map.get_mut(&k) else {
                        continue;
                    };
                    match v {
                        Value::Object(val) => {
                            if let Some(name) = sub_entity_name(val) {
                                if is_plain_link(val) || !keeps(val) {
                                    let (id, real_fields) = extract_id_and_check_fields(val);
                                    let val = std::mem::take(val);
                                    *v = link(&name, &id);
                                    if real_fields {
                                        let sub = build_sub_entity(&name, &id, val);
                                        push = Some(map_frame(sub, Some(Slot::Sub)));
                                    }
                                }
                            } else {
                                let val = std::mem::take(val);
                                push = Some(map_frame(val, Some(Slot::Field(k))));
                            }
                        }
                        Value::Array(arr) => {
                            let arr = std::mem::take(arr);
                            let len = arr.len();
                            push = Some(Frame::Array {
                                items: arr.into_iter(),
                                out: Vec::with_capacity(len),
                                key: k,
                            });
                        }
                        _ => {}
                    }
                }
                None => finished = true,
            },
            Frame::Array { items, out, .. } => match items.next() {
                Some(mut item) if matches!(item, Value::Object(_)) => {
                    let Value::Object(m) = &mut item else {
                        continue;
                    };
                    let m = std::mem::take(m);
                    if let Some(name) = sub_entity_name(&m) {
                        if !is_plain_link(&m) && keeps(&m) {
                            out.push(Value::Object(m));
                        } else {
                            let (id, real_fields) = extract_id_and_check_fields(&m);
                            out.push(link(&name, &id));
                            if real_fields {
                                let sub = build_sub_entity(&name, &id, m);
                                push = Some(map_frame(sub, Some(Slot::Sub)));
                            }
                        }
                    } else {
                        push = Some(map_frame(m, Some(Slot::Item)));
                    }
                }
                Some(item) => out.push(item),
                None => finished = true,
            },
        }

        if let Some(frame) = push {
            stack.push(frame);
            continue;
        }

        if !finished {
            continue;
        }

        match stack.pop() {
            None => return subs,
            Some(Frame::Map { map, slot, .. }) => match slot {
                None => {
                    *data = map;
                    return subs;
                }
                Some(Slot::Sub) => subs.push(map),
                Some(Slot::Field(k)) => {
                    if let Some(Frame::Map { map: parent, .. }) = stack.last_mut() {
                        parent.insert(k, Value::Object(map));
                    }
                }
                Some(Slot::Item) => {
                    if let Some(Frame::Array { out, .. }) = stack.last_mut() {
                        out.push(Value::Object(map));
                    }
                }
            },
            Some(Frame::Array { out, key, .. }) => {
                if let Some(Frame::Map { map: parent, .. }) = stack.last_mut() {
                    parent.insert(key, Value::Array(out));
                }
            }
        }
    }
}

pub(super) fn explicit_id(val: &Map) -> Option<&str> {
    ["id", "@id"]
        .into_iter()
        .find_map(|key| match val.get(key) {
            Some(Value::String(s)) if !s.is_empty() => Some(s.as_str()),
            _ => None,
        })
}

pub fn relink_copies(data: &mut Map, mut becomes_link: impl FnMut(&[u8], &[u8]) -> bool) {
    let mut stack: Vec<&mut Value> = data.values_mut().collect();
    while let Some(value) = stack.pop() {
        if let Some(replacement) = as_link(value, &mut becomes_link) {
            if let Some(replacement) = replacement {
                *value = replacement;
            }
            continue;
        }

        match value {
            Value::Object(map) => stack.extend(map.values_mut()),
            Value::Array(items) => stack.extend(
                items
                    .iter_mut()
                    .filter(|item| matches!(item, Value::Object(_))),
            ),
            _ => {}
        }
    }
}

fn as_link(
    value: &Value,
    becomes_link: &mut impl FnMut(&[u8], &[u8]) -> bool,
) -> Option<Option<Value>> {
    let Value::Object(map) = value else {
        return None;
    };
    let name = sub_entity_name(map)?;

    Some(
        explicit_id(map)
            .filter(|id| is_plain_link(map) || copy_becomes_link(map, &name, id, becomes_link))
            .map(|id| link(&name, id)),
    )
}

fn copy_becomes_link(
    map: &Map,
    name: &str,
    id: &str,
    becomes_link: &mut impl FnMut(&[u8], &[u8]) -> bool,
) -> bool {
    becomes_link(name.as_bytes(), id.as_bytes()) && nested_documents_are_readable(map, becomes_link)
}

fn is_plain_link(map: &Map) -> bool {
    map.keys()
        .all(|key| key == "@entity" || key == "id" || key == "@id")
}

fn nested_documents_are_readable(
    map: &Map,
    becomes_link: &mut impl FnMut(&[u8], &[u8]) -> bool,
) -> bool {
    let mut stack: Vec<&Value> = map.values().collect();
    while let Some(value) = stack.pop() {
        match value {
            Value::Object(nested) => {
                if let Some(name) = sub_entity_name(nested)
                    && !is_plain_link(nested)
                    && !explicit_id(nested)
                        .is_some_and(|id| becomes_link(name.as_bytes(), id.as_bytes()))
                {
                    return false;
                }
                stack.extend(nested.values());
            }
            Value::Array(items) => stack.extend(items),
            _ => {}
        }
    }
    true
}

fn extract_id_and_check_fields(val: &Map) -> (String, bool) {
    let mut cur_id = explicit_id(val).unwrap_or_default().to_string();

    if cur_id.is_empty() {
        cur_id = uuid::new_v7();
    }

    (cur_id, !is_plain_link(val))
}

fn build_sub_entity(name: &str, id: &str, val: Map) -> Map {
    let mut sub = Map::new();
    sub.insert("id".to_string(), Value::String(id.to_string()));
    sub.insert("@entity".to_string(), Value::String(name.to_string()));
    for (k, v) in val {
        if k != "@entity" && k != "id" && k != "@id" {
            sub.insert(k, v);
        }
    }

    sub
}

pub fn merge_with_existing(sub: Map, existing: Option<Map>) -> Map {
    let Some(mut merged) = existing else {
        return sub;
    };

    merged.extend(sub);
    merged
}

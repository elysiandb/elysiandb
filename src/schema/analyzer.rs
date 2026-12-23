use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, btree_map};
use std::iter::Peekable;
use std::sync::{Arc, OnceLock};

use crate::globals::{self, CORE_FIELDS_PREFIX};
use crate::gocompat::errors::{self, BoxError};
use crate::gocompat::json::{MAX_NESTING_DEPTH, Map, Value};
use crate::gocompat::utf8;
use crate::json_struct;
use crate::storage;
use crate::sync::RwLock;

pub const SCHEMA_ENTITY: &str = "_elysiandb_core_schema";

pub const MESSAGE_REQUIRED_FIELD_MISSING: &str = "required field missing";
pub const MESSAGE_REQUIRED_FIELD_NULL: &str = "required field cannot be null";

const MESSAGE_FIELD_NOT_ALLOWED: &str = "field not allowed by strict schema";
const MESSAGE_EXPECTED_OBJECT: &str = "expected object";
const MESSAGE_EXPECTED_ARRAY: &str = "expected array";
const MESSAGE_ERRORS_LIMIT: &str =
    "the list of errors stops at 1 MiB: at least one error is not listed";

const ERRORS_LIMIT: usize = 1 << 20;
const ERROR_JSON_FRAME: usize = r#",{"Field":"","Message":""}"#.len();

pub const INCLUDED_DOCUMENTS_TYPE: &str = "[]map[string]interface {}";
pub const INCLUDED_DOCUMENTS_DISPLAY: &str = "array of included documents";

pub type Fields = BTreeMap<String, Field>;

#[derive(Default)]
pub struct Field {
    pub name: String,
    pub ty: String,
    pub required: bool,
    pub fields: Fields,
}

impl Field {
    pub fn new(name: impl Into<String>, ty: impl Into<String>, required: bool) -> Field {
        Field {
            name: name.into(),
            ty: ty.into(),
            required,
            fields: Fields::new(),
        }
    }

    pub fn with_fields(mut self, fields: Fields) -> Field {
        self.fields = fields;
        self
    }

    fn shallow(&self) -> Field {
        Field::new(self.name.clone(), self.ty.clone(), self.required)
    }
}

impl Drop for Field {
    fn drop(&mut self) {
        if self.fields.is_empty() {
            return;
        }
        let mut stack: Vec<Field> = std::mem::take(&mut self.fields).into_values().collect();
        while let Some(mut f) = stack.pop() {
            stack.extend(std::mem::take(&mut f.fields).into_values());
        }
    }
}

struct CloneFrame<'a> {
    iter: btree_map::Iter<'a, String, Field>,
    out: Fields,
    pending: Option<(String, Field)>,
}

fn clone_fields(src: &Fields) -> Fields {
    let mut stack = vec![CloneFrame {
        iter: src.iter(),
        out: Fields::new(),
        pending: None,
    }];
    loop {
        let Some(top) = stack.last_mut() else {
            return Fields::new();
        };
        match top.iter.next() {
            Some((k, f)) => {
                if f.fields.is_empty() {
                    top.out.insert(k.clone(), f.shallow());
                } else {
                    let pending = Some((k.clone(), f.shallow()));
                    stack.push(CloneFrame {
                        iter: f.fields.iter(),
                        out: Fields::new(),
                        pending,
                    });
                }
            }
            None => {
                let Some(done) = stack.pop() else {
                    return Fields::new();
                };
                let Some((k, mut f)) = done.pending else {
                    return done.out;
                };
                f.fields = done.out;
                if let Some(parent) = stack.last_mut() {
                    parent.out.insert(k, f);
                }
            }
        }
    }
}

impl Clone for Field {
    fn clone(&self) -> Field {
        self.shallow().with_fields(clone_fields(&self.fields))
    }
}

#[derive(Clone, Default)]
pub struct Entity {
    pub id: Vec<u8>,
    pub fields: Fields,
}

json_struct! {
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct ValidationError {
        pub field: String => "Field",
        pub message: String => "Message",
    }
}

impl ValidationError {
    pub fn new(field: impl Into<String>, message: impl Into<String>) -> ValidationError {
        ValidationError {
            field: field.into(),
            message: message.into(),
        }
    }

    pub fn to_error(&self) -> BoxError {
        errors::new(format!("Field '{}': {}", self.field, self.message))
    }
}

pub type LoadSchemaForEntity =
    Arc<dyn Fn(&[u8], Option<&Map>) -> Option<Arc<Entity>> + Send + Sync>;

static LOAD_SCHEMA_FOR_ENTITY: RwLock<Option<LoadSchemaForEntity>> = RwLock::new(None);

thread_local! {
    static SCHEMA_CONVERSIONS: Cell<u64> = const { Cell::new(0) };
}

#[doc(hidden)]
pub fn schema_conversions() -> u64 {
    SCHEMA_CONVERSIONS.get()
}

fn count_schema_conversion() {
    SCHEMA_CONVERSIONS.set(SCHEMA_CONVERSIONS.get() + 1);
}

pub fn set_load_schema_for_entity(f: Option<LoadSchemaForEntity>) -> Option<LoadSchemaForEntity> {
    std::mem::replace(&mut *LOAD_SCHEMA_FOR_ENTITY.write(), f)
}

pub fn load_schema_for_entity(entity: &[u8], schema_data: Option<&Map>) -> Option<Arc<Entity>> {
    load_prepared(entity, schema_data).map(|p| p.entity.clone())
}

fn load_prepared(entity: &[u8], schema_data: Option<&Map>) -> Option<Arc<Prepared>> {
    let hook = LOAD_SCHEMA_FOR_ENTITY.read().clone();
    match hook {
        Some(f) => f(entity, schema_data).map(Prepared::new),
        None => default_load_prepared(entity, schema_data),
    }
}

fn strict_setting() -> bool {
    match globals::config() {
        Some(cfg) => cfg.api.schema.strict,
        None => panic!("the configuration is not set"),
    }
}

fn text(b: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(b) {
        return s.to_string();
    }
    let mut out = String::with_capacity(b.len() + 8);
    let mut i = 0;
    while i < b.len() {
        let (r, n) = utf8::decode_rune(&b[i..]);
        out.push(char::from_u32(r as u32).unwrap_or(char::REPLACEMENT_CHARACTER));
        i += n.max(1);
    }
    out
}

fn schema_key(entity: &[u8]) -> Vec<u8> {
    let mut key = globals::api_single_entity_key(SCHEMA_ENTITY, "").into_bytes();
    key.extend_from_slice(entity);
    key
}

pub fn analyze_entity_schema(entity: &[u8], data: &Map) -> Map {
    let required = strict_setting();
    let schema = Entity {
        id: entity.to_vec(),
        fields: analyze_fields(data, required),
    };

    schema_entity_to_storable_structure(&schema)
}

pub fn merge_analyzed_schema(entity: &[u8], existing: Option<&Map>, data: &Map) -> Option<Map> {
    let required = strict_setting();
    let analyzed = analyze_fields(data, required);
    let Some(existing) = existing else {
        return storable_within_limit(&Entity {
            id: entity.to_vec(),
            fields: analyzed,
        });
    };

    let existing_fields = match existing.get("fields") {
        Some(Value::Object(m)) => map_to_fields(m),
        _ => Fields::new(),
    };

    let mut merged = storable_within_limit(&Entity {
        id: entity.to_vec(),
        fields: merge_fields(existing_fields, analyzed),
    })?;

    if let Some(manual) = existing.get("_manual") {
        merged.insert("_manual".to_string(), manual.clone());
    }

    Some(merged)
}

struct MergeFrame {
    merged: Fields,
    incoming: btree_map::IntoIter<String, Field>,
    pending: Option<(String, Field)>,
}

fn merge_fields(existing: Fields, incoming: Fields) -> Fields {
    let mut stack = vec![MergeFrame {
        merged: existing,
        incoming: incoming.into_iter(),
        pending: None,
    }];
    loop {
        let Some(top) = stack.last_mut() else {
            return Fields::new();
        };
        match top.incoming.next() {
            Some((name, mut field)) => match top.merged.remove(&name) {
                None => {
                    top.merged.insert(name, field);
                }
                Some(current) if field.ty == "unknown" => {
                    top.merged.insert(name, current);
                }
                Some(mut current)
                    if current.ty == field.ty && (field.ty == "object" || field.ty == "array") =>
                {
                    let merged = std::mem::take(&mut current.fields);
                    let incoming = std::mem::take(&mut field.fields).into_iter();
                    stack.push(MergeFrame {
                        merged,
                        incoming,
                        pending: Some((name, current)),
                    });
                }
                Some(current) => {
                    field.required = current.required;
                    top.merged.insert(name, field);
                }
            },
            None => {
                let Some(done) = stack.pop() else {
                    return Fields::new();
                };
                let Some((name, mut current)) = done.pending else {
                    return done.merged;
                };
                current.fields = done.merged;
                if let Some(parent) = stack.last_mut() {
                    parent.merged.insert(name, current);
                }
            }
        }
    }
}

struct AnalyzeFrame<'a> {
    iter: btree_map::Iter<'a, String, Value>,
    out: Fields,
    pending: Option<Field>,
    root: bool,
}

fn analyze_fields(data: &Map, required: bool) -> Fields {
    let mut stack = vec![AnalyzeFrame {
        iter: data.iter(),
        out: Fields::new(),
        pending: None,
        root: true,
    }];
    loop {
        let Some(top) = stack.last_mut() else {
            return Fields::new();
        };
        match top.iter.next() {
            Some((k, v)) => {
                if top.root && k == "id" || k.starts_with(CORE_FIELDS_PREFIX) {
                    continue;
                }

                let f = Field::new(k.clone(), detect_json_type(v), required);
                let sub = match v {
                    Value::Object(m) => Some(m),
                    Value::Array(arr) => match arr.first() {
                        Some(Value::Object(m)) => Some(m),
                        _ => None,
                    },
                    _ => None,
                };

                match sub {
                    Some(m) => stack.push(AnalyzeFrame {
                        iter: m.iter(),
                        out: Fields::new(),
                        pending: Some(f),
                        root: false,
                    }),
                    None => {
                        top.out.insert(k.clone(), f);
                    }
                }
            }
            None => {
                let Some(done) = stack.pop() else {
                    return Fields::new();
                };
                let Some(mut f) = done.pending else {
                    return done.out;
                };
                f.fields = done.out;
                if let Some(parent) = stack.last_mut() {
                    parent.out.insert(f.name.clone(), f);
                }
            }
        }
    }
}

pub fn detect_json_type(v: &Value) -> &'static str {
    match v {
        Value::String(_) => "string",
        Value::Number(_) | Value::Int(_) => "number",
        Value::Bool(_) => "boolean",
        Value::Object(_) => "object",
        Value::Array(_) => "array",
        Value::DocList(_) => INCLUDED_DOCUMENTS_TYPE,
        Value::Null => "unknown",
    }
}

fn display_type(t: &str) -> &str {
    if t == INCLUDED_DOCUMENTS_TYPE {
        return INCLUDED_DOCUMENTS_DISPLAY;
    }
    t
}

type Required = HashMap<usize, Vec<String>>;

struct Prepared {
    entity: Arc<Entity>,
    required: OnceLock<Required>,
}

impl Prepared {
    fn new(entity: Arc<Entity>) -> Arc<Prepared> {
        Arc::new(Prepared {
            entity,
            required: OnceLock::new(),
        })
    }

    fn required(&self) -> &Required {
        self.required
            .get_or_init(|| required_names(&self.entity.fields))
    }
}

fn level_key(fields: &Fields) -> usize {
    std::ptr::from_ref(fields).addr()
}

fn required_names(fields: &Fields) -> Required {
    let mut out = Required::new();
    let mut stack = vec![fields];
    while let Some(level) = stack.pop() {
        let mut names = Vec::new();
        for (name, def) in level {
            if def.required && name != "id" {
                names.push(name.clone());
            }
            if !def.fields.is_empty() {
                stack.push(&def.fields);
            }
        }
        if !names.is_empty() {
            out.insert(level_key(level), names);
        }
    }
    out
}

struct SharedSchema {
    entity: Vec<u8>,
    data: Arc<Map>,
    parsed: Arc<Prepared>,
}

thread_local! {
    static SHARED_SCHEMA: std::cell::RefCell<Option<SharedSchema>> = const { std::cell::RefCell::new(None) };
}

fn shared_schema(entity: &[u8], schema_data: &Arc<Map>) -> Arc<Prepared> {
    let hit = SHARED_SCHEMA.with(|c| {
        c.borrow().as_ref().and_then(|s| {
            (s.entity == entity && Arc::ptr_eq(&s.data, schema_data)).then(|| s.parsed.clone())
        })
    });
    if let Some(parsed) = hit {
        return parsed;
    }

    let parsed = Prepared::new(Arc::new(parse_schema(entity, schema_data)));
    SHARED_SCHEMA.with(|c| {
        *c.borrow_mut() = Some(SharedSchema {
            entity: entity.to_vec(),
            data: schema_data.clone(),
            parsed: parsed.clone(),
        });
    });

    parsed
}

pub fn validate_entity_shared(
    entity: &[u8],
    data: &Map,
    schema_data: &Arc<Map>,
) -> Vec<ValidationError> {
    if LOAD_SCHEMA_FOR_ENTITY.read().is_some() {
        return validate_entity(entity, data, Some(schema_data));
    }

    let s = shared_schema(entity, schema_data);
    let is_strict = strict_setting() && is_manual_schema(entity, Some(schema_data));
    validate_with(data, is_strict, &s, None)
}

pub fn validate_entity(
    entity: &[u8],
    data: &Map,
    schema_data: Option<&Map>,
) -> Vec<ValidationError> {
    let Some(s) = load_prepared(entity, schema_data) else {
        return Vec::new();
    };

    let is_strict = strict_setting() && is_manual_schema(entity, schema_data);
    validate_with(data, is_strict, &s, None)
}

fn validate_with(
    data: &Map,
    is_strict: bool,
    s: &Prepared,
    updates: Option<&Map>,
) -> Vec<ValidationError> {
    let mut errors = Errors::new(updates);
    let fields = &s.entity.fields;

    if is_strict {
        validate_no_extra_fields(fields, data, &mut errors);
    }

    validate_fields(fields, data, &mut errors, is_strict.then(|| s.required()));

    errors.list
}

pub fn validate_entity_update(
    entity: &[u8],
    existing: Option<&Map>,
    updates: &Map,
    schema_data: Option<&Map>,
) -> Vec<ValidationError> {
    let Some(existing) = existing else {
        return validate_entity(entity, updates, schema_data);
    };

    let mut merged = existing.clone();
    for (k, v) in updates {
        merged.insert(k.clone(), v.clone());
    }

    let Some(s) = load_prepared(entity, schema_data) else {
        return Vec::new();
    };

    let is_strict = strict_setting() && is_manual_schema(entity, schema_data);
    validate_with(&merged, is_strict, &s, Some(updates))
}

pub struct GrowingSchema {
    current: Prepared,
    stored: Option<Arc<Map>>,
    grown: bool,
}

impl GrowingSchema {
    pub fn open(entity: &[u8], stored: Option<Arc<Map>>) -> GrowingSchema {
        let parsed = match &stored {
            Some(data) => parse_schema(entity, data),
            None => Entity {
                id: entity.to_vec(),
                fields: Fields::new(),
            },
        };

        GrowingSchema {
            current: Prepared {
                entity: Arc::new(parsed),
                required: OnceLock::new(),
            },
            stored,
            grown: false,
        }
    }

    pub fn exists(&self) -> bool {
        self.stored.is_some() || self.grown
    }

    pub fn is_manual(&self) -> bool {
        self.stored
            .as_ref()
            .is_some_and(|data| data.contains_key("_manual"))
    }

    pub fn stored(&self) -> Option<&Map> {
        self.stored.as_deref()
    }

    pub fn validate(&self, data: &Map) -> Vec<ValidationError> {
        if LOAD_SCHEMA_FOR_ENTITY.read().is_some() {
            let grown = self.grown_map();
            let current = grown.as_ref().or(self.stored());
            return validate_entity(&self.current.entity.id, data, current);
        }

        let is_strict = strict_setting() && self.is_manual();
        validate_with(data, is_strict, &self.current, None)
    }

    pub fn grow(&mut self, data: &Map) {
        let incoming = analyze_fields(data, strict_setting());
        let (_, depth) = fields_to_map_and_depth(&incoming);
        if 2 * depth >= MAX_NESTING_DEPTH {
            return;
        }

        let entity = Arc::make_mut(&mut self.current.entity);
        entity.fields = merge_fields(std::mem::take(&mut entity.fields), incoming);
        self.current.required = OnceLock::new();
        self.grown = true;
    }

    pub fn grown_map(&self) -> Option<Map> {
        if !self.grown {
            return None;
        }

        let mut out = storable_within_limit(&self.current.entity)?;
        if let Some(manual) = self.stored().and_then(|data| data.get("_manual")) {
            out.insert("_manual".to_string(), manual.clone());
        }

        Some(out)
    }
}

fn root_field_name(field: &str) -> &str {
    match field.find(['.', '[']) {
        Some(i) => &field[..i],
        None => field,
    }
}

struct Errors<'a> {
    list: Vec<ValidationError>,
    size: usize,
    full: bool,
    updates: Option<&'a Map>,
}

impl<'a> Errors<'a> {
    fn new(updates: Option<&'a Map>) -> Errors<'a> {
        Errors {
            list: Vec::new(),
            size: 1,
            full: false,
            updates,
        }
    }

    fn leaves_out(&self, root_key: &str) -> bool {
        self.updates
            .is_some_and(|u| !u.contains_key(root_field_name(root_key)))
    }

    fn push(&mut self, path: &str, message: &[&str]) {
        if self.full {
            return;
        }
        let Some(size) = error_size(path, message, ERRORS_LIMIT - self.size) else {
            self.close();
            return;
        };
        self.size += size;
        self.list.push(ValidationError::new(path, message.concat()));
    }

    fn close(&mut self) {
        self.full = true;
        let closing = error_json_size("", &[MESSAGE_ERRORS_LIMIT]);
        while self.size + closing > ERRORS_LIMIT {
            let Some(last) = self.list.pop() else {
                break;
            };
            self.size -= error_json_size(&last.field, &[&last.message]);
        }
        self.list
            .push(ValidationError::new("", MESSAGE_ERRORS_LIMIT));
    }
}

fn error_size(path: &str, message: &[&str], room: usize) -> Option<usize> {
    let raw: usize = message.iter().map(|part| part.len()).sum();
    if path.len().saturating_add(raw) > room {
        return None;
    }

    Some(error_json_size(path, message)).filter(|size| *size <= room)
}

fn error_json_size(path: &str, message: &[&str]) -> usize {
    let text: usize = message.iter().map(|part| json_text_len(part)).sum();

    ERROR_JSON_FRAME + json_text_len(path) + text
}

fn json_text_len(text: &str) -> usize {
    text.chars()
        .map(|c| match c {
            '"' | '\\' | '\u{8}' | '\u{c}' | '\n' | '\r' | '\t' => 2,
            '\0'..='\u{1f}' | '<' | '>' | '&' | '\u{2028}' | '\u{2029}' => 6,
            _ => c.len_utf8(),
        })
        .sum()
}

fn enter_key(path: &mut String, prefix_len: usize, key: &str) {
    path.truncate(prefix_len);
    if prefix_len > 0 {
        path.push('.');
    }
    path.push_str(key);
}

fn enter_item(path: &mut String, full_len: usize, i: usize) {
    path.truncate(full_len);
    path.push('[');
    path.push_str(&i.to_string());
    path.push(']');
}

enum ExtraFrame<'a> {
    Keys {
        iter: btree_map::Iter<'a, String, Value>,
        fields: &'a Fields,
        prefix_len: usize,
    },
    Items {
        iter: std::iter::Enumerate<std::slice::Iter<'a, Value>>,
        fields: &'a Fields,
        full_len: usize,
    },
}

fn validate_no_extra_fields(fields: &Fields, data: &Map, errors: &mut Errors<'_>) {
    let mut path = String::new();
    let mut stack = vec![ExtraFrame::Keys {
        iter: data.iter(),
        fields,
        prefix_len: 0,
    }];
    while let Some(top) = stack.last_mut() {
        if errors.full {
            break;
        }
        let next = match top {
            ExtraFrame::Keys {
                iter,
                fields,
                prefix_len,
            } => {
                let (fields, prefix_len) = (*fields, *prefix_len);
                let Some((key, val)) = iter.next() else {
                    stack.pop();
                    continue;
                };
                if key == "id" || key.starts_with(CORE_FIELDS_PREFIX) {
                    continue;
                }

                if prefix_len == 0
                    && errors.leaves_out(key)
                    && !(key.is_empty()
                        && matches!(val, Value::Object(_))
                        && fields.get(key).is_some_and(|f| f.ty == "object"))
                {
                    continue;
                }

                enter_key(&mut path, prefix_len, key);
                let Some(field_def) = fields.get(key) else {
                    errors.push(&path, &[MESSAGE_FIELD_NOT_ALLOWED]);
                    continue;
                };

                match val {
                    Value::Object(sub) if field_def.ty == "object" => ExtraFrame::Keys {
                        iter: sub.iter(),
                        fields: &field_def.fields,
                        prefix_len: path.len(),
                    },
                    Value::Array(arr)
                        if field_def.ty == "array" && !field_def.fields.is_empty() =>
                    {
                        ExtraFrame::Items {
                            iter: arr.iter().enumerate(),
                            fields: &field_def.fields,
                            full_len: path.len(),
                        }
                    }
                    _ => continue,
                }
            }
            ExtraFrame::Items {
                iter,
                fields,
                full_len,
            } => {
                let (fields, full_len) = (*fields, *full_len);
                let Some((i, item)) = iter.next() else {
                    stack.pop();
                    continue;
                };
                let Value::Object(obj) = item else {
                    continue;
                };
                enter_item(&mut path, full_len, i);
                ExtraFrame::Keys {
                    iter: obj.iter(),
                    fields,
                    prefix_len: path.len(),
                }
            }
        };
        stack.push(next);
    }
}

struct Walk<'a> {
    data: Peekable<btree_map::Iter<'a, String, Value>>,
    required: Peekable<std::slice::Iter<'a, String>>,
}

impl<'a> Walk<'a> {
    fn new(fields: &Fields, data: &'a Map, required: Option<&'a Required>) -> Walk<'a> {
        let names = required
            .and_then(|r| r.get(&level_key(fields)))
            .map_or(&[][..], Vec::as_slice);
        Walk {
            data: data.iter().peekable(),
            required: names.iter().peekable(),
        }
    }

    fn next(&mut self) -> Option<(&'a String, Option<&'a Value>)> {
        if let Some(&name) = self.required.peek()
            && self.data.peek().is_none_or(|(key, _)| name < *key)
        {
            self.required.next();
            return Some((name, None));
        }

        let (key, value) = self.data.next()?;
        self.required.next_if(|name| *name == key);

        Some((key, Some(value)))
    }
}

enum FieldFrame<'a> {
    Fields {
        walk: Walk<'a>,
        fields: &'a Fields,
        prefix_len: usize,
    },
    Items {
        iter: std::iter::Enumerate<std::slice::Iter<'a, Value>>,
        fields: &'a Fields,
        full_len: usize,
    },
}

fn validate_fields<'a>(
    fields: &'a Fields,
    data: &'a Map,
    errors: &mut Errors<'_>,
    required: Option<&'a Required>,
) {
    let mut path = String::new();
    let mut stack = vec![FieldFrame::Fields {
        walk: Walk::new(fields, data, required),
        fields,
        prefix_len: 0,
    }];
    while let Some(top) = stack.last_mut() {
        if errors.full {
            break;
        }
        let next = match top {
            FieldFrame::Fields {
                walk,
                fields,
                prefix_len,
            } => {
                let (fields, prefix_len) = (*fields, *prefix_len);
                let Some((field_name, value)) = walk.next() else {
                    stack.pop();
                    continue;
                };
                if field_name == "id" {
                    continue;
                }
                let Some(field_def) = fields.get(field_name) else {
                    continue;
                };
                let must_be_set = required.is_some() && field_def.required;
                let left_out = prefix_len == 0 && errors.leaves_out(field_name);

                let Some(value) = value else {
                    if must_be_set && !(left_out && field_name.contains(['.', '['])) {
                        enter_key(&mut path, prefix_len, field_name);
                        errors.push(&path, &[MESSAGE_REQUIRED_FIELD_MISSING]);
                    }
                    continue;
                };

                if left_out
                    && !(field_name.is_empty()
                        && matches!(value, Value::Object(_))
                        && field_def.ty == "object")
                {
                    continue;
                }

                enter_key(&mut path, prefix_len, field_name);

                if value.is_null() {
                    if must_be_set {
                        errors.push(&path, &[MESSAGE_REQUIRED_FIELD_NULL]);
                    }
                    continue;
                }

                let expected = field_def.ty.as_str();
                if expected == "unknown" {
                    continue;
                }

                let actual = detect_json_type(value);
                if actual != expected {
                    errors.push(
                        &path,
                        &[
                            "expected type ",
                            display_type(expected),
                            " but got ",
                            display_type(actual),
                        ],
                    );
                    continue;
                }

                if expected == "object" {
                    let Value::Object(sub) = value else {
                        errors.push(&path, &[MESSAGE_EXPECTED_OBJECT]);
                        continue;
                    };
                    FieldFrame::Fields {
                        walk: Walk::new(&field_def.fields, sub, required),
                        fields: &field_def.fields,
                        prefix_len: path.len(),
                    }
                } else if expected == "array" {
                    let Value::Array(arr) = value else {
                        errors.push(&path, &[MESSAGE_EXPECTED_ARRAY]);
                        continue;
                    };
                    if field_def.fields.is_empty() {
                        continue;
                    }
                    FieldFrame::Items {
                        iter: arr.iter().enumerate(),
                        fields: &field_def.fields,
                        full_len: path.len(),
                    }
                } else {
                    continue;
                }
            }
            FieldFrame::Items {
                iter,
                fields,
                full_len,
            } => {
                let (fields, full_len) = (*fields, *full_len);
                let Some((i, item)) = iter.next() else {
                    stack.pop();
                    continue;
                };
                let Value::Object(obj) = item else {
                    continue;
                };
                enter_item(&mut path, full_len, i);
                FieldFrame::Fields {
                    walk: Walk::new(fields, obj, required),
                    fields,
                    prefix_len: path.len(),
                }
            }
        };
        stack.push(next);
    }
}

pub fn is_manual_schema(entity: &[u8], schema_data: Option<&Map>) -> bool {
    match schema_data {
        Some(data) => data.contains_key("_manual"),
        None => {
            if let Some(p) = stored_schema(entity) {
                return p.manual;
            }

            match storage::get_json_by_key(&schema_key(entity)) {
                Ok(data) => data.contains_key("_manual"),
                Err(_) => false,
            }
        }
    }
}

pub fn schema_entity_to_storable_structure(entity: &Entity) -> Map {
    storable_structure(&entity.id, fields_to_map(&entity.fields))
}

fn storable_structure(id: &[u8], fields: Map) -> Map {
    Map::from([
        ("id".to_string(), Value::String(text(id))),
        ("fields".to_string(), Value::Object(fields)),
    ])
}

pub fn storable_within_limit(entity: &Entity) -> Option<Map> {
    count_schema_conversion();
    let (fields, depth) = fields_to_map_and_depth(&entity.fields);

    (2 * depth < MAX_NESTING_DEPTH).then(|| storable_structure(&entity.id, fields))
}

fn field_map(v: &Field) -> Map {
    Map::from([
        ("name".to_string(), Value::String(v.name.clone())),
        ("type".to_string(), Value::String(v.ty.clone())),
        ("required".to_string(), Value::Bool(v.required)),
    ])
}

struct ToMapFrame<'a> {
    iter: btree_map::Iter<'a, String, Field>,
    out: Map,
    pending: Option<(String, Map)>,
}

pub fn fields_to_map(fields: &Fields) -> Map {
    fields_to_map_and_depth(fields).0
}

fn fields_to_map_and_depth(fields: &Fields) -> (Map, usize) {
    let mut depth = 0;
    let mut stack = vec![ToMapFrame {
        iter: fields.iter(),
        out: Map::new(),
        pending: None,
    }];
    loop {
        let level = stack.len();
        let Some(top) = stack.last_mut() else {
            return (Map::new(), depth);
        };
        match top.iter.next() {
            Some((_, v)) => {
                depth = depth.max(level);
                let m = field_map(v);
                if v.fields.is_empty() {
                    top.out.insert(v.name.clone(), Value::Object(m));
                } else {
                    let pending = Some((v.name.clone(), m));
                    stack.push(ToMapFrame {
                        iter: v.fields.iter(),
                        out: Map::new(),
                        pending,
                    });
                }
            }
            None => {
                let Some(done) = stack.pop() else {
                    return (Map::new(), depth);
                };
                let Some((name, mut m)) = done.pending else {
                    return (done.out, depth);
                };
                m.insert("fields".to_string(), Value::Object(done.out));
                if let Some(parent) = stack.last_mut() {
                    parent.out.insert(name, Value::Object(m));
                }
            }
        }
    }
}

struct ToFieldsFrame<'a> {
    iter: btree_map::Iter<'a, String, Value>,
    out: Fields,
    pending: Option<(String, Field)>,
}

pub fn map_to_fields(m: &Map) -> Fields {
    count_schema_conversion();
    let mut stack = vec![ToFieldsFrame {
        iter: m.iter(),
        out: Fields::new(),
        pending: None,
    }];
    loop {
        let Some(top) = stack.last_mut() else {
            return Fields::new();
        };
        match top.iter.next() {
            Some((k, v)) => match v {
                Value::String(type_name) => {
                    top.out
                        .insert(k.clone(), Field::new(k.clone(), type_name.clone(), false));
                }
                Value::Object(field_map) => {
                    let mut f = Field::new(k.clone(), String::new(), false);
                    if let Some(Value::String(type_name)) = field_map.get("type") {
                        f.ty = type_name.clone();
                    }

                    if let Some(Value::Bool(req)) = field_map.get("required") {
                        f.required = *req;
                    }

                    let key = match field_map.get("name") {
                        Some(Value::String(name)) => {
                            f.name = name.clone();
                            name.clone()
                        }
                        _ => k.clone(),
                    };

                    match field_map.get("fields") {
                        Some(Value::Object(sub_fields)) => stack.push(ToFieldsFrame {
                            iter: sub_fields.iter(),
                            out: Fields::new(),
                            pending: Some((key, f)),
                        }),
                        _ => {
                            top.out.insert(key, f);
                        }
                    }
                }
                _ => {}
            },
            None => {
                let Some(done) = stack.pop() else {
                    return Fields::new();
                };
                let Some((key, mut f)) = done.pending else {
                    return done.out;
                };
                f.fields = done.out;
                if let Some(parent) = stack.last_mut() {
                    parent.out.insert(key, f);
                }
            }
        }
    }
}

struct ParsedSchema {
    version: String,
    prepared: Arc<Prepared>,
    manual: bool,
}

static PARSED_SCHEMAS: RwLock<BTreeMap<Vec<u8>, Arc<ParsedSchema>>> = RwLock::new(BTreeMap::new());

fn stored_schema(entity: &[u8]) -> Option<Arc<ParsedSchema>> {
    let key = schema_key(entity);
    let version = storage::document_version(&key)?;

    if let Some(p) = PARSED_SCHEMAS.read().get(entity)
        && p.version == version
    {
        return Some(p.clone());
    }

    let raw = storage::get_json_by_key(&key).ok()?;
    let p = Arc::new(ParsedSchema {
        version,
        prepared: Prepared::new(Arc::new(parse_schema(entity, &raw))),
        manual: raw.contains_key("_manual"),
    });
    let previous = PARSED_SCHEMAS.write().insert(entity.to_vec(), p.clone());
    drop(previous);

    Some(p)
}

fn default_load_prepared(entity: &[u8], schema_data: Option<&Map>) -> Option<Arc<Prepared>> {
    if let Some(data) = schema_data {
        return Some(Prepared::new(Arc::new(parse_schema(entity, data))));
    }

    if let Some(p) = stored_schema(entity) {
        return Some(p.prepared.clone());
    }

    let raw = storage::get_json_by_key(&schema_key(entity)).ok()?;

    Some(Prepared::new(Arc::new(parse_schema(entity, &raw))))
}

fn parse_schema(entity: &[u8], schema_data: &Map) -> Entity {
    let fields = match schema_data.get("fields") {
        Some(Value::Object(fields)) => map_to_fields(fields),
        _ => Fields::new(),
    };

    Entity {
        id: entity.to_vec(),
        fields,
    }
}

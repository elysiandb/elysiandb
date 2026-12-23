use std::time::{Duration, Instant};

use elysiandb::gocompat::json::{Map, Value};
use elysiandb::schema::{self, ValidationError};

use super::{obj, object, s, serial, set_schema_config};

const NAMES: [&str; 9] = [
    "",
    "a",
    "b",
    "a.b",
    "a[",
    "a-b",
    "id",
    "_elysiandb_core_x",
    "z",
];
const TYPES: [&str; 6] = ["string", "number", "boolean", "object", "array", "unknown"];

struct Draw(u64);

impl Draw {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

struct Rule {
    ty: &'static str,
    required: bool,
    fields: Rules,
}

type Rules = std::collections::BTreeMap<String, Rule>;

fn rules(draw: &mut Draw, depth: usize) -> Rules {
    let mut out = Rules::new();
    for _ in 0..draw.below(5) {
        let name = NAMES[draw.below(NAMES.len())];
        let ty = TYPES[draw.below(TYPES.len())];
        let fields = if depth < 3 && (ty == "object" || ty == "array") {
            rules(draw, depth + 1)
        } else {
            Rules::new()
        };
        let required = draw.below(2) == 0;
        out.insert(
            name.to_string(),
            Rule {
                ty,
                required,
                fields,
            },
        );
    }
    out
}

fn stored(rules: &Rules) -> Map {
    rules
        .iter()
        .map(|(name, rule)| {
            let mut field = obj(vec![
                ("type", s(rule.ty)),
                ("required", Value::Bool(rule.required)),
            ]);
            if !rule.fields.is_empty() {
                field.insert("fields".to_string(), object(stored(&rule.fields)));
            }
            (name.clone(), object(field))
        })
        .collect()
}

fn value(draw: &mut Draw, depth: usize) -> Value {
    let kinds = if depth < 3 { 7 } else { 4 };
    match draw.below(kinds) {
        0 => Value::Null,
        1 => s("x"),
        2 => Value::Number(1.0),
        3 => Value::Bool(true),
        4 => object(document(draw, depth + 1)),
        _ => Value::Array((0..draw.below(3)).map(|_| value(draw, depth + 1)).collect()),
    }
}

fn document(draw: &mut Draw, depth: usize) -> Map {
    let mut out = Map::new();
    for _ in 0..draw.below(5) {
        let name = NAMES[draw.below(NAMES.len())];
        out.insert(name.to_string(), value(draw, depth));
    }
    out
}

fn kind(v: &Value) -> &'static str {
    schema::detect_json_type(v)
}

fn join(path: &str, name: &str) -> String {
    if path.is_empty() {
        name.to_string()
    } else {
        format!("{path}.{name}")
    }
}

fn unknown_names(rules: &Rules, data: &Map, path: &str, errs: &mut Vec<ValidationError>) {
    for (name, v) in data {
        if name == "id" || name.starts_with("_elysiandb_core_") {
            continue;
        }
        let path = join(path, name);
        let Some(rule) = rules.get(name) else {
            errs.push(ValidationError::new(
                path,
                "field not allowed by strict schema",
            ));
            continue;
        };
        match v {
            Value::Object(sub) if rule.ty == "object" => {
                unknown_names(&rule.fields, sub, &path, errs);
            }
            Value::Array(list) if rule.ty == "array" && !rule.fields.is_empty() => {
                for (i, item) in list.iter().enumerate() {
                    if let Value::Object(sub) = item {
                        unknown_names(&rule.fields, sub, &format!("{path}[{i}]"), errs);
                    }
                }
            }
            _ => {}
        }
    }
}

fn every_rule(
    rules: &Rules,
    data: &Map,
    path: &str,
    strict: bool,
    errs: &mut Vec<ValidationError>,
) {
    for (name, rule) in rules {
        if name == "id" {
            continue;
        }
        let path = join(path, name);
        let Some(v) = data.get(name) else {
            if strict && rule.required {
                errs.push(ValidationError::new(path, "required field missing"));
            }
            continue;
        };
        if v.is_null() {
            if strict && rule.required {
                errs.push(ValidationError::new(path, "required field cannot be null"));
            }
            continue;
        }
        if rule.ty == "unknown" {
            continue;
        }
        if kind(v) != rule.ty {
            errs.push(ValidationError::new(
                path,
                format!("expected type {} but got {}", rule.ty, kind(v)),
            ));
            continue;
        }
        match v {
            Value::Object(sub) => every_rule(&rule.fields, sub, &path, strict, errs),
            Value::Array(list) if !rule.fields.is_empty() => {
                for (i, item) in list.iter().enumerate() {
                    if let Value::Object(sub) = item {
                        every_rule(&rule.fields, sub, &format!("{path}[{i}]"), strict, errs);
                    }
                }
            }
            _ => {}
        }
    }
}

fn reference(rules: &Rules, data: &Map, strict: bool) -> Vec<ValidationError> {
    let mut errs = Vec::new();
    if strict {
        unknown_names(rules, data, "", &mut errs);
    }
    every_rule(rules, data, "", strict, &mut errs);
    errs
}

fn reference_update(
    rules: &Rules,
    existing: &Map,
    updates: &Map,
    strict: bool,
) -> Vec<ValidationError> {
    let mut merged = existing.clone();
    merged.extend(updates.clone());
    reference(rules, &merged, strict)
        .into_iter()
        .filter(|e| {
            let root = e.field.split(['.', '[']).next().unwrap_or_default();
            updates.contains_key(root) || (root == e.field && e.message == "required field missing")
        })
        .collect()
}

#[test]
fn test_validation_matches_a_walk_of_every_rule() {
    let _serial = serial();
    let mut draw = Draw(0x9e37_79b9_7f4a_7c15);
    let mut listed = 0;
    let mut listed_updates = 0;

    for strict in [false, true] {
        set_schema_config(strict);
        for round in 0..20_000 {
            let rules = rules(&mut draw, 0);
            let schema = obj(vec![
                ("id", s("o")),
                ("_manual", Value::Bool(true)),
                ("fields", object(stored(&rules))),
            ]);
            let data = document(&mut draw, 0);
            let updates = document(&mut draw, 0);

            let got = schema::validate_entity(b"o", &data, Some(&schema));
            let want = reference(&rules, &data, strict);
            assert_eq!(got, want, "round {round}: {data:?} against {schema:?}");
            listed += want.len();

            let got = schema::validate_entity_update(b"o", Some(&data), &updates, Some(&schema));
            let want = reference_update(&rules, &data, &updates, strict);
            assert_eq!(
                got, want,
                "round {round}: {data:?} then {updates:?} against {schema:?}"
            );
            listed_updates += want.len();
        }
    }

    assert!(listed > 10_000, "{listed}");
    assert!(listed_updates > 5_000, "{listed_updates}");
}

#[test]
fn test_many_objects_do_not_walk_a_large_schema_each() {
    let _serial = serial();
    const COUNT: usize = 60_000;

    for strict in [false, true] {
        set_schema_config(strict);
        let mut names: Map = (0..COUNT)
            .map(|i| (format!("f{i}"), object(obj(vec![("type", s("number"))]))))
            .collect();
        names.insert(
            "r".to_string(),
            object(obj(vec![
                ("type", s("number")),
                ("required", Value::Bool(true)),
            ])),
        );
        let schema = std::sync::Arc::new(obj(vec![
            ("id", s("o")),
            ("_manual", Value::Bool(true)),
            (
                "fields",
                object(obj(vec![(
                    "list",
                    object(obj(vec![("type", s("array")), ("fields", object(names))])),
                )])),
            ),
        ]));
        let item = object(obj(vec![("r", Value::Number(1.0))]));
        let data = obj(vec![("list", Value::Array(vec![item; COUNT]))]);

        let started = Instant::now();
        let errs = schema::validate_entity_shared(b"o", &data, &schema);
        let spent = started.elapsed();

        assert!(errs.is_empty(), "{} errors", errs.len());
        assert!(
            spent < Duration::from_secs(10),
            "strict {strict}: {spent:?}"
        );
    }
}

use std::sync::Arc;

use elysiandb::gocompat::json::{self, Map, Value};
use elysiandb::schema::{self, ValidationError};

use super::{obj, object, s, serial, set_schema_config};

const SIZE: usize = 1 << 20;
const CLOSING: &str = "the list of errors stops at 1 MiB: at least one error is not listed";

fn field(ty: &str) -> Value {
    object(obj(vec![("type", s(ty))]))
}

fn holding(ty: &str, fields: Vec<(&str, Value)>) -> Value {
    object(obj(vec![("type", s(ty)), ("fields", object(obj(fields)))]))
}

fn manual(fields: Vec<(&str, Value)>) -> Map {
    obj(vec![
        ("id", s("o")),
        ("_manual", Value::Bool(true)),
        ("fields", object(obj(fields))),
    ])
}

fn items(count: usize, item: Vec<(&str, Value)>) -> Value {
    Value::Array(vec![object(obj(item)); count])
}

fn size(errs: &[ValidationError]) -> usize {
    json::marshal(errs).unwrap_or_else(|e| panic!("{e}")).len()
}

fn closed(errs: &[ValidationError]) -> bool {
    errs.last()
        .is_some_and(|e| e.field.is_empty() && e.message == CLOSING)
}

fn check(data: &Map, schema: &Map) -> Vec<ValidationError> {
    schema::validate_entity(b"o", data, Some(schema))
}

fn assert_closed(errs: &[ValidationError]) {
    assert!(size(errs) <= SIZE, "size {}", size(errs));
    assert!(
        closed(errs),
        "{} errors without the closing one",
        errs.len()
    );
}

#[test]
fn test_type_errors_under_a_long_name_stop_at_the_size() {
    let _serial = serial();
    set_schema_config(false);

    let name = "n".repeat(200_000);
    let schema = manual(vec![(
        name.as_str(),
        holding("array", vec![("a", field("number"))]),
    )]);
    let data = obj(vec![(name.as_str(), items(40, vec![("a", s("x"))]))]);

    let errs = check(&data, &schema);

    assert_closed(&errs);
    let listed = errs.len() - 1;
    let expected: Vec<ValidationError> = (0..=listed)
        .map(|i| {
            ValidationError::new(
                format!("{name}[{i}].a"),
                "expected type number but got string",
            )
        })
        .collect();
    assert!(listed > 0);
    assert_eq!(errs[..listed], expected[..listed]);
    let mut one_more = expected;
    one_more.push(ValidationError::new("", CLOSING));
    assert!(size(&one_more) > SIZE);
}

#[test]
fn test_unknown_fields_under_a_long_name_stop_at_the_size() {
    let _serial = serial();
    set_schema_config(true);

    let name = "n".repeat(200_000);
    let schema = manual(vec![(
        name.as_str(),
        holding("array", vec![("a", field("number"))]),
    )]);
    let data = obj(vec![(name.as_str(), items(40, vec![("b", s("x"))]))]);

    assert_closed(&check(&data, &schema));
}

#[test]
fn test_both_passes_share_the_size() {
    let _serial = serial();
    set_schema_config(true);

    let name = "n".repeat(100_000);
    let schema = manual(vec![(
        name.as_str(),
        holding("array", vec![("a", field("number"))]),
    )]);
    let data = obj(vec![(
        name.as_str(),
        items(6, vec![("a", s("x")), ("b", s("x"))]),
    )]);

    let errs = check(&data, &schema);

    assert_closed(&errs);
    assert!(errs.iter().any(|e| e.field.ends_with(".b")));
    assert!(errs.iter().any(|e| e.field.ends_with(".a")));
}

#[test]
fn test_a_name_longer_than_the_size_leaves_only_the_closing_error() {
    let _serial = serial();
    set_schema_config(false);

    let name = "n".repeat(SIZE + 1);
    let schema = manual(vec![(name.as_str(), field("number"))]);

    let errs = check(&obj(vec![(name.as_str(), s("x"))]), &schema);

    assert_eq!(errs.len(), 1);
    assert_closed(&errs);
}

#[test]
fn test_a_long_type_of_the_schema_is_not_copied_past_the_size() {
    let _serial = serial();
    set_schema_config(false);

    let ty = "t".repeat(2 * SIZE);
    let schema = manual(vec![("a", field(&ty))]);

    let errs = check(&obj(vec![("a", Value::Number(1.0))]), &schema);

    assert_eq!(errs.len(), 1);
    assert_closed(&errs);
}

#[test]
fn test_the_size_is_the_one_of_the_encoded_answer() {
    let _serial = serial();
    set_schema_config(false);

    for unit in ["<", "\u{2028}", "\u{1}", "\"", "\n", "é"] {
        let name = unit.repeat(60_000 / unit.len());
        let schema = manual(vec![(
            name.as_str(),
            holding("array", vec![("a", field("number"))]),
        )]);
        let data = obj(vec![(name.as_str(), items(40, vec![("a", s("x"))]))]);

        assert_closed(&check(&data, &schema));
    }
}

#[test]
fn test_a_list_of_exactly_the_size_is_unchanged() {
    let _serial = serial();
    set_schema_config(false);

    let message = "expected type number but got string";
    let empty = size(&[ValidationError::new("", message)]);

    for (escaped, extra, whole) in [
        ("", 0, true),
        ("", 1, false),
        ("<\u{2028}\n\"\u{1}é", 0, true),
        ("<\u{2028}\n\"\u{1}é", 1, false),
    ] {
        let unit = size(&[ValidationError::new(escaped, message)]) - empty;
        let name = format!("{escaped}{}", "n".repeat(SIZE - empty - unit + extra));
        let schema = manual(vec![(name.as_str(), field("number"))]);

        let errs = check(&obj(vec![(name.as_str(), s("x"))]), &schema);

        if whole {
            assert_eq!(errs, vec![ValidationError::new(name, message)]);
            assert_eq!(size(&errs), SIZE);
        } else {
            assert_eq!(errs, vec![ValidationError::new("", CLOSING)]);
        }
    }
}

#[test]
fn test_an_update_lists_the_errors_of_what_it_changes_past_the_size() {
    let _serial = serial();
    set_schema_config(true);

    let schema = Arc::new(manual(vec![
        ("a", holding("array", vec![("n", field("number"))])),
        ("z", field("number")),
    ]));
    let stored = obj(vec![("a", items(40_000, vec![("n", s("x"))]))]);

    let errs = schema::validate_entity_update(
        b"o",
        Some(&stored),
        &obj(vec![("z", s("x"))]),
        Some(&schema),
    );
    assert_eq!(
        errs,
        vec![ValidationError::new(
            "z",
            "expected type number but got string"
        )]
    );

    let errs = schema::validate_entity_update(
        b"o",
        Some(&stored),
        &obj(vec![("z", Value::Number(1.0))]),
        Some(&schema),
    );
    assert!(errs.is_empty(), "{} errors", errs.len());

    let changed = obj(vec![("a", items(40_000, vec![("n", s("x"))]))]);
    let errs = schema::validate_entity_update(b"o", Some(&stored), &changed, Some(&schema));
    assert_closed(&errs);
}

use elysiandb::api::WriteSimulation;
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::schema::{self, ValidationError};

use super::{obj, object, s, serial, set_schema_config};

const ENTITY: &[u8] = b"checked";

fn number(v: f64) -> Value {
    Value::Number(v)
}

fn field(name: &str, ty: &str, required: bool) -> (String, Value) {
    let definition = obj(vec![
        ("name", s(name)),
        ("type", s(ty)),
        ("required", Value::Bool(required)),
    ]);
    (name.to_string(), object(definition))
}

fn stored(fields: Map, manual: bool) -> Map {
    let mut schema = obj(vec![("id", s("checked")), ("fields", object(fields))]);
    if manual {
        schema.insert("_manual".to_string(), Value::Bool(true));
    }
    schema
}

fn simulation(schema: Option<Map>) -> WriteSimulation<'static> {
    WriteSimulation::new(
        Box::new(move |entity| schema.clone().filter(|_| entity == ENTITY)),
        Box::new(|_, _| None),
    )
}

fn conversions_for(children: usize, schema: &Map) -> u64 {
    let items = (0..children)
        .map(|i| {
            let mut child = obj(vec![("@entity", s("checked")), ("id", s(&format!("c{i}")))]);
            child.insert(format!("x{i}"), number(1.0));
            object(child)
        })
        .collect();
    let doc = obj(vec![("id", s("top")), ("items", Value::Array(items))]);
    let mut sim = simulation(Some(schema.clone()));

    let before = schema::schema_conversions();
    let errors = sim.write(b"holder", &doc);
    assert!(errors.is_empty(), "{errors:?}");
    schema::schema_conversions() - before
}

#[test]
fn test_a_commit_check_does_not_rebuild_a_schema_for_each_nested_document() {
    let _serial = serial();
    set_schema_config(false);
    let fields = (0..2000)
        .map(|i| field(&format!("f{i:04}"), "string", false))
        .collect();
    let schema = stored(fields, false);

    let few = conversions_for(10, &schema);
    let many = conversions_for(1000, &schema);
    assert!(few > 0);
    assert_eq!(many, few);
}

struct Reference {
    schema: Option<Map>,
    strict: bool,
}

impl Reference {
    fn write(&mut self, doc: &Map, check_inferred: bool) -> Vec<ValidationError> {
        let manual = self
            .schema
            .as_ref()
            .is_some_and(|schema| schema.contains_key("_manual"));
        if self.schema.is_some() && (check_inferred || manual) {
            let errors = schema::validate_entity(ENTITY, doc, self.schema.as_ref());
            if !errors.is_empty() {
                return errors;
            }
        }

        if !(self.strict && manual)
            && let Some(merged) = schema::merge_analyzed_schema(ENTITY, self.schema.as_ref(), doc)
        {
            self.schema = Some(merged);
        }

        Vec::new()
    }
}

fn documents() -> Vec<Map> {
    let nested = |key: &str, value: Value| object(obj(vec![(key, value)]));
    vec![
        obj(vec![
            ("a", s("x")),
            ("n", Value::Null),
            ("o", nested("k", number(1.0))),
        ]),
        obj(vec![("a", number(5.0))]),
        obj(vec![("a", s("x")), ("n", number(3.0))]),
        obj(vec![("n", s("late")), ("a", Value::Null)]),
        obj(vec![("a", s("x")), ("o", nested("k", s("bad")))]),
        obj(vec![("a", s("x")), ("o", nested("z", Value::Bool(true)))]),
        obj(vec![("list", Value::Array(vec![nested("p", number(1.0))]))]),
        obj(vec![
            ("a", s("x")),
            ("list", Value::Array(vec![nested("p", s("bad"))])),
        ]),
        obj(vec![("o", s("bad")), ("extra", number(1.0))]),
        obj(Vec::new()),
    ]
}

#[test]
fn test_a_commit_check_answers_as_before() {
    let _serial = serial();
    let manual = || {
        let fields = [field("a", "string", true), field("n", "number", false)];
        stored(fields.into_iter().collect(), true)
    };
    let cases = [
        (false, None),
        (true, None),
        (false, Some(manual())),
        (true, Some(manual())),
    ];

    for (case, (strict, schema)) in cases.into_iter().enumerate() {
        set_schema_config(strict);
        let mut sim = simulation(schema.clone());
        let mut reference = Reference { schema, strict };

        for (i, mut doc) in documents().into_iter().enumerate() {
            doc.insert("id".to_string(), s(&format!("d{i}")));
            let want = reference.write(&doc, true);
            let got = sim.write(ENTITY, &doc);
            assert_eq!(format!("{got:?}"), format!("{want:?}"), "case {case}, {i}");
        }

        for (i, mut child) in documents().into_iter().enumerate() {
            child.insert("id".to_string(), s(&format!("c{i}")));
            child.insert(format!("new{i}"), number(1.0));
            reference.write(&child, false);

            child.insert("@entity".to_string(), s("checked"));
            let holder = obj(vec![("id", s("top")), ("child", object(child))]);
            let errors = sim.write(b"holder", &holder);
            assert!(errors.is_empty(), "case {case}, {i}: {errors:?}");

            let probe = obj(vec![
                ("id", s("probe")),
                (format!("new{i}").as_str(), s("bad")),
            ]);
            let want = reference.write(&probe, true);
            let got = sim.write(ENTITY, &probe);
            assert_eq!(
                format!("{got:?}"),
                format!("{want:?}"),
                "case {case}, child {i}"
            );
        }
    }
}

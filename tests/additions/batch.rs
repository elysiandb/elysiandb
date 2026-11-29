use elysiandb::api;
use elysiandb::gocompat::json::{Map, Value};

const ENTITY: &[u8] = b"books";

fn book(id: &str, title: Value) -> Map {
    Map::from([
        ("id".to_string(), Value::String(id.to_string())),
        ("title".to_string(), title),
    ])
}

#[test]
fn test_a_batch_with_an_invalid_document_writes_nothing() {
    let _setup = crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = false;
        cfg.api.schema.enabled = true;
        cfg.api.schema.strict = true;
    });
    let fields = Map::from([("title".to_string(), Value::String("string".to_string()))]);
    api::update_entity_schema(ENTITY, &fields);

    let mut list = vec![
        book("b1", Value::String("first".to_string())),
        book("b2", Value::Number(5.0)),
        book("b3", Value::String("third".to_string())),
    ];
    let errs = api::write_list_of_entities(ENTITY, &mut list);

    assert_eq!(errs.len(), 3);
    assert!(errs[0].is_empty(), "{:?}", errs[0]);
    assert!(!errs[1].is_empty(), "the invalid document was accepted");
    assert!(errs[2].is_empty(), "{:?}", errs[2]);
    for id in ["b1", "b2", "b3"] {
        assert!(
            api::read_entity_by_id(ENTITY, id.as_bytes()).is_none(),
            "{id} was written"
        );
    }

    let mut valid = vec![book("b1", Value::String("first".to_string()))];
    let errs = api::write_list_of_entities(ENTITY, &mut valid);
    assert!(errs.iter().all(Vec::is_empty), "{errs:?}");
    assert!(api::read_entity_by_id(ENTITY, b"b1").is_some());
}

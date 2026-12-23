use std::thread;

use elysiandb::api::{self, BatchOperation, ByteFields};
use elysiandb::gocompat::json::{self, Map, Value};
use elysiandb::schema::SCHEMA_ENTITY;
use elysiandb::storage;

fn map(text: &str) -> Map {
    let mut m = Map::new();
    json::unmarshal(text.as_bytes(), &mut m).unwrap_or_else(|e| panic!("{text}: {e}"));
    m
}

fn setup() -> crate::hook::Setup {
    crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = false;
        cfg.api.schema.enabled = true;
    })
}

fn write(entity: &str, text: &str) {
    assert!(api::write_entity(entity.as_bytes(), &mut map(text)).is_empty());
}

fn seed(entity: &str, id: &str, text: &str) {
    let doc = map(text);
    storage::engine()
        .expect("the store is open")
        .update(|tx| tx.put(entity.as_bytes(), id.as_bytes(), &doc))
        .unwrap_or_else(|err| panic!("cannot seed {entity}/{id}: {err}"));
}

fn stored(entity: &str, id: &str) -> Option<Map> {
    api::read_entity_by_id(entity.as_bytes(), id.as_bytes())
}

fn assert_stored(entity: &str, id: &str, expected: &str) {
    assert_eq!(stored(entity, id), Some(map(expected)), "{entity}/{id}");
}

fn field(entity: &str, id: &str, key: &str) -> Option<Value> {
    stored(entity, id).and_then(|m| m.get(key).cloned())
}

fn migrate(entity: &str, body: &str) {
    let queries = api::parse_migration_query(body.as_bytes(), entity.as_bytes());
    assert!(!queries.is_empty(), "{body}");
    assert_eq!(api::execute_migrations(&queries), Ok(()));
}

fn update(entity: &str, id: &str, text: &str) -> Option<Map> {
    api::update_entity_by_id(entity.as_bytes(), id.as_bytes(), &map(text))
}

fn link(entity: &str, id: &str) -> String {
    format!(r#"{{"@entity":"{entity}","id":"{id}"}}"#)
}

fn during_a_migration(
    entity: &'static str,
    documents: usize,
    body: &'static str,
    first: &str,
    value: &Value,
    change: impl FnOnce(),
) -> bool {
    let migration = thread::spawn(move || migrate(entity, body));
    let key = if body.contains("published") {
        "published"
    } else {
        "touched"
    };
    while field(entity, first, key).as_ref() != Some(value) {
        assert!(
            !migration.is_finished(),
            "{documents} documents were too few"
        );
        thread::yield_now();
    }
    change();
    let raced = !migration.is_finished();
    migration.join().expect("the migration panicked");
    raced
}

#[test]
fn a_migration_keeps_the_links_of_a_list() {
    let _s = setup();
    write("person", r#"{"id":"p1","name":"Ann"}"#);
    write("person", r#"{"id":"p2","name":"Bob"}"#);
    write(
        "team",
        &format!(
            r#"{{"id":"t1","name":"Core","members":[{},{}]}}"#,
            link("person", "p1"),
            link("person", "p2")
        ),
    );

    migrate("team", r#"[{"set":[{"touched":true}]}]"#);
    update("person", "p1", r#"{"name":"Anna"}"#);
    api::delete_entity_by_id(b"person", b"p2");
    update("team", "t1", r#"{"name":"X"}"#);

    assert_stored("person", "p1", r#"{"id":"p1","name":"Anna"}"#);
    assert_eq!(stored("person", "p2"), None);
    assert_stored(
        "team",
        "t1",
        &format!(
            r#"{{"id":"t1","name":"X","touched":true,"members":[{},{}]}}"#,
            link("person", "p1"),
            link("person", "p2")
        ),
    );
}

#[test]
fn a_migration_and_a_concurrent_update_both_apply() {
    for documents in [2000, 8000, 32000] {
        let _s = setup();
        for i in 0..documents {
            write(
                "item",
                &format!(r#"{{"id":"i{i:05}","title":"old","published":true}}"#),
            );
        }
        let last = format!("i{:05}", documents - 1);
        let raced = during_a_migration(
            "item",
            documents,
            r#"[{"set":[{"published":false}]}]"#,
            "i00000",
            &Value::Bool(false),
            || {
                update("item", &last, r#"{"title":"new"}"#);
            },
        );
        if !raced {
            continue;
        }
        assert_stored(
            "item",
            &last,
            &format!(r#"{{"id":"{last}","title":"new","published":false}}"#),
        );
        return;
    }
    panic!("the migration always finished before the update");
}

#[test]
fn a_migration_and_changes_to_linked_documents_both_apply() {
    for documents in [2000, 8000] {
        let _s = setup();
        for i in 0..documents {
            write("author", &format!(r#"{{"id":"a{i:05}","name":"old"}}"#));
            write(
                "book",
                &format!(
                    r#"{{"id":"b{i:05}","author":{}}}"#,
                    link("author", &format!("a{i:05}"))
                ),
            );
        }
        let deleted = format!("a{:05}", documents - 1);
        let renamed = format!("a{:05}", documents - 2);
        let raced = during_a_migration(
            "book",
            documents,
            r#"[{"set":[{"touched":true}]}]"#,
            "b00000",
            &Value::Bool(true),
            || {
                api::delete_entity_by_id(b"author", deleted.as_bytes());
                update("author", &renamed, r#"{"name":"new"}"#);
            },
        );
        if !raced {
            continue;
        }
        assert_eq!(stored("author", &deleted), None);
        assert_stored(
            "author",
            &renamed,
            &format!(r#"{{"id":"{renamed}","name":"new"}}"#),
        );
        return;
    }
    panic!("the migration always finished before the changes");
}

#[test]
fn a_migration_applies_to_a_tree() {
    let _s = setup();
    write("category", r#"{"id":"c1","color":"blue"}"#);
    write(
        "category",
        &format!(
            r#"{{"id":"c2","color":"blue","parent":{}}}"#,
            link("category", "c1")
        ),
    );

    migrate("category", r#"[{"set":[{"color":"red"}]}]"#);

    assert_stored("category", "c1", r#"{"id":"c1","color":"red"}"#);
    assert_stored(
        "category",
        "c2",
        &format!(
            r#"{{"id":"c2","color":"red","parent":{}}}"#,
            link("category", "c1")
        ),
    );
}

#[test]
fn a_migration_keeps_a_mixed_list() {
    let _s = setup();
    write("article", r#"{"id":"a1","title":"one"}"#);
    let links = format!(r#"["https://example.org",7,{}]"#, link("article", "a1"));
    write("page", &format!(r#"{{"id":"g1","links":{links}}}"#));

    migrate("page", r#"[{"set":[{"touched":true}]}]"#);

    assert_stored(
        "page",
        "g1",
        &format!(r#"{{"id":"g1","links":{links},"touched":true}}"#),
    );
}

fn seed_copies() {
    write("person", r#"{"id":"p1","name":"New"}"#);
    seed(
        "team",
        "t1",
        r#"{"id":"t1","name":"Core","members":[{"@entity":"person","id":"p1","name":"Old"},{"@entity":"person","id":"p2","name":"Gone"}]}"#,
    );
}

#[test]
fn an_update_writes_the_documents_it_contains() {
    let _s = setup();
    seed_copies();

    update("team", "t1", r#"{"name":"X"}"#);

    assert_stored("person", "p1", r#"{"id":"p1","name":"New"}"#);
    assert_eq!(stored("person", "p2"), None);
    assert_stored(
        "team",
        "t1",
        &format!(
            r#"{{"id":"t1","name":"X","members":[{},{{"@entity":"person","id":"p2","name":"Gone"}}]}}"#,
            link("person", "p1")
        ),
    );
}

#[test]
fn a_commit_checks_documents_against_the_store() {
    let _s = setup();
    seed_copies();
    let op = |id: &str, entity: &str, data: &str| BatchOperation {
        kind: "update".to_string(),
        entity: entity.as_bytes().to_vec(),
        id: id.as_bytes().to_vec(),
        data: map(data),
        fields: ByteFields::new(),
    };

    let result = api::commit_batch(&[
        op("t1", "team", r#"{"name":"X"}"#),
        op("p2", "person", r#"{"name":"Back"}"#),
    ]);

    assert_eq!(
        result.map_err(|e| e.to_string()),
        Err("update failed".to_string())
    );
    assert_eq!(stored("person", "p2"), None);
    assert_stored("person", "p1", r#"{"id":"p1","name":"New"}"#);
}

#[test]
fn an_empty_set_rewrites_documents_with_links() {
    let _s = setup();
    write("person", r#"{"id":"p1","name":"New"}"#);
    seed(
        "team",
        "t1",
        r#"{"id":"t1","members":[{"@entity":"person","id":"p1","name":"Old"}]}"#,
    );

    migrate("team", r#"[{"set":[{}]}]"#);

    assert_stored("person", "p1", r#"{"id":"p1","name":"New"}"#);
    assert_stored(
        "team",
        "t1",
        &format!(r#"{{"id":"t1","members":[{}]}}"#, link("person", "p1")),
    );
}

#[test]
fn an_empty_set_repairs_the_type_of_a_list_of_links() {
    let _s = setup();
    write("person", r#"{"id":"p1"}"#);
    seed(
        "team",
        "t1",
        r#"{"id":"t1","members":[{"@entity":"person","id":"p1","name":"Old"}]}"#,
    );
    seed(
        SCHEMA_ENTITY,
        "team",
        r#"{"id":"team","fields":{"members":{"name":"members","required":false,"type":"[]map[string]interface {}"}}}"#,
    );
    let added = format!(r#"{{"id":"t2","members":[{}]}}"#, link("person", "p1"));
    assert!(!api::write_entity(b"team", &mut map(&added)).is_empty());

    migrate("team", r#"[{"set":[{}]}]"#);

    let schema = stored(SCHEMA_ENTITY, "team").expect("the schema");
    let Some(Value::Object(fields)) = schema.get("fields") else {
        panic!("{schema:?}");
    };
    assert_eq!(
        fields.get("members"),
        Some(&Value::Object(map(
            r#"{"name":"members","required":false,"type":"array","fields":{"@entity":{"name":"@entity","required":false,"type":"string"},"id":{"name":"id","required":false,"type":"string"}}}"#
        )))
    );
    assert!(api::write_entity(b"team", &mut map(&added)).is_empty());
    assert!(stored("team", "t2").is_some());
}

#[test]
fn copies_are_turned_back_into_links() {
    let mut doc = map(
        r#"{"@entity":"team","name":"T","lead":{"@entity":"person","id":"p1","name":"A"},"members":[{"@entity":"person","@id":"p2","job":{"@entity":"job","id":"j1"}}],"meta":{"owner":{"@entity":"person","id":"p3","name":"C"}},"draft":{"@entity":"person","name":"no id","job":{"@entity":"job","id":"j2","t":1}},"grid":[[{"@entity":"person","id":"p4","name":"D"}]],"plain":{"@entity":"","id":"x","n":1}}"#,
    );

    api::relink_copies(&mut doc, |_, _| true);

    assert_eq!(
        doc,
        map(
            r#"{"@entity":"team","name":"T","lead":{"@entity":"person","id":"p1"},"members":[{"@entity":"person","id":"p2"}],"meta":{"owner":{"@entity":"person","id":"p3"}},"draft":{"@entity":"person","name":"no id","job":{"@entity":"job","id":"j2","t":1}},"grid":[[{"@entity":"person","id":"p4","name":"D"}]],"plain":{"@entity":"","id":"x","n":1}}"#
        )
    );
}

#[test]
fn a_document_deleted_during_a_migration_stays_deleted() {
    for documents in [2000, 8000] {
        let _s = setup();
        for i in 0..documents {
            write("item", &format!(r#"{{"id":"i{i:05}","title":"old"}}"#));
        }
        let gone = format!("i{:05}", documents - 1);
        let remade = format!("i{:05}", documents - 2);
        let raced = during_a_migration(
            "item",
            documents,
            r#"[{"set":[{"touched":true}]}]"#,
            "i00000",
            &Value::Bool(true),
            || {
                api::delete_entity_by_id(b"item", gone.as_bytes());
                api::delete_entity_by_id(b"item", remade.as_bytes());
                write("item", &format!(r#"{{"id":"{remade}","title":"new"}}"#));
            },
        );
        if !raced {
            continue;
        }
        assert_eq!(stored("item", &gone), None);
        assert_stored(
            "item",
            &remade,
            &format!(r#"{{"id":"{remade}","title":"new","touched":true}}"#),
        );
        return;
    }
    panic!("the migration always finished before the changes");
}

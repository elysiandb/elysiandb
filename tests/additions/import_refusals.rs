use std::collections::BTreeMap;
use std::sync::Arc;

use elysiandb::api;
use elysiandb::boot;
use elysiandb::configuration::Config;
use elysiandb::globals;
use elysiandb::gocompat::json::{self, Map, Value};
use elysiandb::httpd::{Request, RequestCtx};
use elysiandb::schema::SCHEMA_ENTITY;
use elysiandb::storage;

const BOOKS: &[u8] = b"books";
const ZINES: &[u8] = b"zines";
const AUTHORS: &[u8] = b"authors";

fn open_config(cfg: &mut Config) {
    cfg.api.hooks.enabled = false;
    cfg.api.schema.enabled = false;
    cfg.security.authentication.enabled = false;
}

fn enable_schemas() {
    let Some(current) = globals::config() else {
        panic!("the configuration is not set");
    };
    let mut cfg = (*current).clone();
    cfg.api.schema.enabled = true;
    cfg.api.schema.strict = false;
    globals::set_config(Some(Arc::new(cfg)));
}

fn refuse_missing_fields() {
    let Some(current) = globals::config() else {
        panic!("the configuration is not set");
    };
    let mut cfg = (*current).clone();
    cfg.api.schema.strict = true;
    globals::set_config(Some(Arc::new(cfg)));
}

fn text(value: &str) -> Value {
    Value::String(value.to_string())
}

fn call(method: &str, uri: &str, body: &[u8]) -> (u16, Vec<u8>) {
    let h = boot::new_http_handler(boot::new_router());
    let mut req = Request::new();
    req.header.set_method(method);
    req.set_request_uri(uri);
    req.header.set_content_type("application/json");
    req.set_body(body);
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    h(&mut ctx);

    (ctx.response.status_code(), ctx.response.body().to_vec())
}

fn import(body: &[u8]) -> (u16, String) {
    let (status, reply) = call("POST", "/api/import", body);
    (status, String::from_utf8_lossy(&reply).into_owned())
}

fn seed(entity: &[u8], id: &str) {
    let mut old = Map::from([
        ("id".to_string(), text(id)),
        ("name".to_string(), text("old")),
    ]);
    assert!(api::write_entity(entity, &mut old).is_empty());
}

fn field(entity: &[u8], id: &str, name: &str) -> Option<Value> {
    api::read_entity_by_id(entity, id.as_bytes()).and_then(|d| d.get(name).cloned())
}

fn assert_untouched() {
    for (entity, id) in [
        (AUTHORS, "old-author"),
        (BOOKS, "old-book"),
        (ZINES, "old-zine"),
    ] {
        assert_eq!(api::count_entities(entity), 1, "{id}");
        assert_eq!(field(entity, id, "name"), Some(text("old")), "{id}");
    }
}

fn seed_all() {
    seed(AUTHORS, "old-author");
    seed(BOOKS, "old-book");
    seed(ZINES, "old-zine");
}

fn reopen() {
    if let Err(err) = storage::close() {
        panic!("cannot close the store: {err}");
    }
    storage::load_db();
}

fn assert_refused(body: &[u8], expected: &[&str]) {
    let (status, reply) = import(body);
    assert_eq!(status, 400, "{reply}");
    for part in expected {
        assert!(reply.contains(part), "{part}: {reply}");
    }
    assert!(!reply.contains("warning"), "{reply}");
    assert_untouched();
}

#[test]
fn test_a_dump_with_a_refused_entity_name_changes_nothing() {
    let _setup = crate::hook::setup_with(open_config);
    seed_all();

    assert_refused(
        br#"{"authors":[{"id":"a1"}],"books":[{"id":"b1"}],"":[{"id":"e1"}],"zines":[]}"#,
        &[r#"{"error":"an entity name is empty, nothing was imported"}"#],
    );
    assert_refused(
        br#"{"authors":[],"books":[{"id":"b1"}],"books":[{"id":"b2"}],"zines":[]}"#,
        &[
            r#"{"error":"entity \"books\" appears more than once in the dump, nothing was imported"}"#,
        ],
    );
    assert_refused(
        br#"{"authors":[],"books":[{"id":"b1"}],"zines":[],"zz\ud800":[{"id":"z1"}]}"#,
        &["is not valid Unicode, nothing was imported"],
    );
    assert_refused(
        b"{\"authors\":[],\"books\":[{\"id\":\"b1\"}],\"zines\":[],\"zz\xff\":[{\"id\":\"z1\"}]}",
        &["is not valid Unicode, nothing was imported"],
    );

    reopen();
    assert_untouched();
}

#[test]
fn test_a_dump_that_lists_an_id_twice_changes_nothing() {
    let _setup = crate::hook::setup_with(open_config);
    seed_all();

    assert_refused(
        br#"{"authors":[{"id":"a1"}],"books":[{"id":"b1"},{"id":"b1"}],"zines":[]}"#,
        &[
            r#""error":"invalid documents, nothing was imported""#,
            r#""index":1"#,
            "this id is listed more than once",
        ],
    );

    reopen();
    assert_untouched();
}

#[test]
fn test_a_listed_document_wins_over_a_nested_one() {
    let _setup = crate::hook::setup_with(open_config);

    for parent in ["aaa", "zzz"] {
        let body = format!(
            r#"{{"authors":[{{"id":"x1","name":"listed"}}],"{parent}":[{{"id":"p1","author":{{"@entity":"authors","id":"x1","name":"nested","bio":"b"}}}}]}}"#
        );
        let (status, reply) = import(body.as_bytes());

        assert_eq!(status, 200, "{parent}: {reply}");
        assert_eq!(
            field(AUTHORS, "x1", "name"),
            Some(text("listed")),
            "{parent}"
        );
        assert_eq!(field(AUTHORS, "x1", "bio"), None, "{parent}");
        assert!(
            field(parent.as_bytes(), "p1", "author").is_some(),
            "{parent}"
        );
    }
}

#[test]
fn test_documents_that_disagree_on_a_new_field_change_nothing() {
    let _setup = crate::hook::setup_with(open_config);
    enable_schemas();
    seed_all();
    api::update_entity_schema(
        BOOKS,
        &Map::from([(
            "name".to_string(),
            Value::Object(Map::from([("type".to_string(), text("string"))])),
        )]),
    );

    assert_refused(
        br#"{"authors":[{"id":"a1"}],"books":[{"id":"b1","pages":3},{"id":"b2","pages":"three"}],"zines":[]}"#,
        &[r#""index":1"#, r#""Field":"pages""#],
    );

    reopen();
    assert_untouched();
}

#[test]
fn test_a_nested_copy_of_a_listed_document_is_not_judged() {
    let _setup = crate::hook::setup_with(open_config);
    enable_schemas();
    api::update_entity_schema(
        b"people",
        &Map::from([(
            "name".to_string(),
            Value::Object(Map::from([("type".to_string(), text("string"))])),
        )]),
    );

    let (status, reply) = import(
        br#"{"books":[{"id":"b1","by":{"@entity":"people","id":"p1","name":7}}],"people":[{"id":"p1","name":"Ann"}]}"#,
    );

    assert_eq!(status, 200, "{reply}");
    assert_eq!(field(b"people", "p1", "name"), Some(text("Ann")));
    assert_eq!(api::count_entities(BOOKS), 1);
}

fn store_copies(entity: &[u8], id: &str, doc: &str) {
    let mut decoded = Map::new();
    assert!(json::unmarshal(doc.as_bytes(), &mut decoded).is_ok());
    storage::engine()
        .expect("the store is open")
        .update(|tx| {
            tx.ensure_type(entity);
            tx.put(entity, id.as_bytes(), &decoded)
        })
        .unwrap_or_else(|err| panic!("cannot store {id}: {err}"));
}

#[test]
fn test_a_refused_copy_is_located_after_kept_ones() {
    let _setup = crate::hook::setup_with(open_config);
    enable_schemas();
    seed_all();
    api::update_entity_schema(
        b"people",
        &Map::from([(
            "name".to_string(),
            Value::Object(Map::from([("type".to_string(), text("string"))])),
        )]),
    );

    assert_refused(
        br#"{"authors":[],"books":[{"id":"b1","a":{"@entity":"authors","id":"x1","d":{"@entity":"people","name":7}},"b":[{"@entity":"authors","n":1},{"@entity":"people","name":7}],"c":{"@entity":"people","name":7}}],"zines":[]}"#,
        &[r#""Field":"b[1].name""#],
    );
}

#[test]
fn test_an_export_holding_a_copy_of_a_listed_document_is_imported_back() {
    let _setup = crate::hook::setup_with(open_config);
    seed(b"people", "p1");
    store_copies(
        BOOKS,
        "b1",
        r#"{"id":"b1","by":{"@entity":"people","id":"p1","name":"copy"}}"#,
    );
    let (status, dump) = call("GET", "/api/export", b"");
    assert_eq!(status, 200);
    assert!(String::from_utf8_lossy(&dump).contains(r#""books":["#));

    let (status, reply) = import(&dump);

    assert_eq!(status, 200, "{reply}");
    assert_eq!(field(b"people", "p1", "name"), Some(text("old")));
    assert_eq!(api::count_entities(BOOKS), 1);
}

#[test]
fn test_an_export_holding_a_copy_of_a_deleted_document_is_imported_back() {
    let _setup = crate::hook::setup_with(open_config);
    seed(b"people", "p1");
    store_copies(
        BOOKS,
        "b1",
        r#"{"id":"b1","by":[{"@entity":"people","id":"p1"},{"@entity":"people","id":"p2","name":"copy"}]}"#,
    );
    let before = field(BOOKS, "b1", "by");
    let (status, dump) = call("GET", "/api/export", b"");
    assert_eq!(status, 200);
    assert!(String::from_utf8_lossy(&dump).contains(r#""books":["#));

    let (status, reply) = import(&dump);

    assert_eq!(status, 200, "{reply}");
    assert!(reply.contains(r#""field":"by.1""#), "{reply}");
    assert!(reply.contains(r#""kept_copies_total":1"#), "{reply}");
    assert_eq!(field(BOOKS, "b1", "by"), before);
    assert_eq!(api::count_entities(b"people"), 1);
}

#[test]
fn test_an_export_is_imported_back_after_the_schema_of_a_linked_entity_was_hardened() {
    let _setup = crate::hook::setup_with(open_config);
    enable_schemas();
    refuse_missing_fields();
    seed(b"people", "p1");
    store_copies(
        BOOKS,
        "b1",
        r#"{"id":"b1","by":[{"@entity":"people","id":"p1"},{"@entity":"people","id":"gone"}]}"#,
    );
    api::update_entity_schema(
        b"people",
        &Map::from([(
            "name".to_string(),
            Value::Object(Map::from([
                ("type".to_string(), text("string")),
                ("required".to_string(), Value::Bool(true)),
            ])),
        )]),
    );
    let (status, dump) = call("GET", "/api/export", b"");
    assert_eq!(status, 200);
    assert!(String::from_utf8_lossy(&dump).contains(r#""books":["#));

    let (status, reply) = import(&dump);

    assert_eq!(status, 200, "{reply}");
    assert_eq!(api::count_entities(BOOKS), 1);
}

#[test]
fn test_an_export_is_refused_when_a_document_no_longer_follows_its_schema() {
    let _setup = crate::hook::setup_with(open_config);
    enable_schemas();
    seed_all();
    api::update_entity_schema(
        BOOKS,
        &Map::from([(
            "name".to_string(),
            Value::Object(Map::from([("type".to_string(), text("number"))])),
        )]),
    );
    let (status, dump) = call("GET", "/api/export", b"");
    assert_eq!(status, 200);

    assert_refused(&dump, &[r#""id":"old-book""#, r#""Field":"name""#]);
}

#[test]
fn test_a_nested_document_refused_by_its_schema_changes_nothing() {
    let _setup = crate::hook::setup_with(open_config);
    enable_schemas();
    seed_all();
    api::update_entity_schema(
        b"people",
        &Map::from([(
            "name".to_string(),
            Value::Object(Map::from([("type".to_string(), text("string"))])),
        )]),
    );

    assert_refused(
        br#"{"authors":[{"id":"a1"}],"books":[{"id":"b1","by":{"@entity":"people","id":"p1","name":7}}],"zines":[]}"#,
        &[
            r#""id":"b1""#,
            r#""Field":"by.name""#,
            r#"nested document of entity \"people\": "#,
        ],
    );
    assert_refused(
        br#"{"authors":[{"id":"a1"}],"books":[{"id":"b1","by":[{"@entity":"people","name":7}]}],"zines":[]}"#,
        &[r#""id":"b1""#, r#""Field":"by[0].name""#],
    );
    assert_eq!(api::count_entities(b"people"), 0);
    assert_refused(
        br#"{"authors":[],"books":[{"id":{"@entity":"people","n":1},"name2":{"@entity":"people","name":7}}],"zines":[]}"#,
        &[r#""Field":"name2.name""#],
    );

    reopen();
    assert_untouched();
}

#[test]
fn test_an_export_holding_a_copy_of_a_deleted_type_is_checked_by_its_kept_schema() {
    let _setup = crate::hook::setup_with(open_config);
    enable_schemas();
    seed(b"people", "p1");
    api::update_entity_schema(
        b"people",
        &Map::from([(
            "name".to_string(),
            Value::Object(Map::from([("type".to_string(), text("string"))])),
        )]),
    );
    api::delete_all_entities(b"people");
    store_copies(
        BOOKS,
        "b1",
        r#"{"id":"b1","by":{"@entity":"people","id":"p1","name":7}}"#,
    );
    let (status, dump) = call("GET", "/api/export", b"");
    assert_eq!(status, 200);
    assert!(String::from_utf8_lossy(&dump).contains(r#""books":["#));
    assert!(!String::from_utf8_lossy(&dump).contains(r#""people":["#));

    let (status, reply) = import(&dump);

    assert_eq!(status, 400, "{reply}");
    assert!(reply.contains(r#""Field":"by.name""#), "{reply}");
    assert_eq!(api::count_entities(BOOKS), 1);
    assert_eq!(api::count_entities(b"people"), 0);
}

#[test]
fn test_a_dump_with_null_instead_of_a_list_changes_nothing() {
    let _setup = crate::hook::setup_with(open_config);
    seed_all();

    assert_refused(
        br#"{"authors":[],"books":null,"zines":[{"id":"z1"}]}"#,
        &[r#"entity \"books\" is null: send [] to empty it"#],
    );

    reopen();
    assert_untouched();
}

#[test]
fn test_an_empty_list_still_empties_an_entity() {
    let _setup = crate::hook::setup_with(open_config);
    seed_all();

    let (status, reply) = import(br#"{"books":[]}"#);

    assert_eq!(status, 200, "{reply}");
    reopen();
    assert_eq!(api::count_entities(BOOKS), 0);
    assert_eq!(api::count_entities(AUTHORS), 1);
}

#[test]
fn test_a_null_skipped_entity_does_not_refuse_an_import() {
    let _setup = crate::hook::setup_with(open_config);
    seed_all();

    let (status, reply) =
        import(br#"{"_elysiandb_core_user":null,"_elysiandb_core_schema":null,"zines":[]}"#);

    assert_eq!(status, 200, "{reply}");
    assert_eq!(api::count_entities(ZINES), 0);
    assert_eq!(api::count_entities(BOOKS), 1);
}

#[test]
fn test_an_export_with_a_dead_link_is_imported_back() {
    let _setup = crate::hook::setup_with(open_config);
    seed(AUTHORS, "a1");
    let mut book = Map::from([
        ("id".to_string(), text("b1")),
        (
            "author".to_string(),
            Value::Object(Map::from([
                ("@entity".to_string(), text("authors")),
                ("id".to_string(), text("gone")),
            ])),
        ),
    ]);
    assert!(api::write_entity(BOOKS, &mut book).is_empty());
    let (status, dump) = call("GET", "/api/export", b"");
    assert_eq!(status, 200);

    let (status, reply) = import(&dump);

    assert_eq!(status, 200, "{reply}");
    assert_eq!(api::count_entities(AUTHORS), 1);
    assert_eq!(api::count_entities(BOOKS), 1);
    assert!(field(BOOKS, "b1", "author").is_some());
}

fn declare(entity: &[u8], name: &str, kind: &str) {
    api::update_entity_schema(
        entity,
        &Map::from([(
            name.to_string(),
            Value::Object(Map::from([("type".to_string(), text(kind))])),
        )]),
    );
}

fn refused(reply: &str) -> Vec<(String, String)> {
    let reply = json::unmarshal_value(reply.as_bytes()).expect("a JSON reply");
    let Some(Value::Array(rejected)) = reply.get("rejected") else {
        panic!("nothing is listed as rejected");
    };

    rejected
        .iter()
        .map(|r| {
            let id = r.get("id").and_then(Value::as_str).unwrap_or_default();
            let field = r
                .get("errors")
                .and_then(|errors| errors.index(0))
                .and_then(|error| error.get("Field"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            (id.to_string(), field.to_string())
        })
        .collect()
}

#[test]
fn test_each_document_is_checked_against_what_earlier_ones_taught_its_schema() {
    let _setup = crate::hook::setup_with(open_config);
    enable_schemas();
    seed_all();
    declare(BOOKS, "name", "string");
    declare(ZINES, "name", "string");

    let (status, reply) = import(
        br#"{"books":[{"id":"b1","pages":3},{"id":"b2","pages":"three"},{"id":"b3","pages":4,"year":"old"},{"id":"b4","name":9},{"id":"b5","year":1}],"zines":[{"id":"z1","pages":"x"},{"id":"z2","pages":2},{"id":"z3","pages":"y"}]}"#,
    );

    assert_eq!(status, 400, "{reply}");
    let expected = [
        ("b4", "name"),
        ("b2", "pages"),
        ("b5", "year"),
        ("z2", "pages"),
    ];
    assert_eq!(
        refused(&reply),
        expected.map(|(id, field)| (id.to_string(), field.to_string())),
        "{reply}"
    );
    assert_untouched();
}

#[test]
fn test_a_schema_listed_in_the_dump_replaces_the_stored_one_for_the_documents_after_it() {
    let _setup = crate::hook::setup_with(open_config);
    enable_schemas();
    declare(BOOKS, "pages", "number");
    let listed = api::get_entity_schema(BOOKS).expect("the schema to list");
    declare(BOOKS, "name", "string");
    let document = |id: &str, name: &str, value: Value| {
        Map::from([("id".to_string(), text(id)), (name.to_string(), value)])
    };
    let dump = BTreeMap::from([
        (SCHEMA_ENTITY.as_bytes().to_vec(), vec![listed]),
        (
            BOOKS.to_vec(),
            vec![
                document("b1", "pages", text("many")),
                document("b2", "pages", Value::Number(2.0)),
                document("b3", "name", Value::Number(5.0)),
            ],
        ),
    ]);

    let rejected: Vec<(i64, String)> = api::import_reference_rejections(&dump)
        .into_iter()
        .map(|r| (r.index, r.errors[0].field.clone()))
        .collect();

    assert_eq!(rejected, [(0, "pages".to_string())]);
}

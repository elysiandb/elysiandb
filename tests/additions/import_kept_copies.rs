use std::collections::BTreeMap;
use std::sync::Arc;

use elysiandb::api;
use elysiandb::ariane::MAX_REFERENCES;
use elysiandb::boot;
use elysiandb::configuration::Config;
use elysiandb::globals;
use elysiandb::gocompat::json::{self, Map, Value};
use elysiandb::httpd::{Request, RequestCtx};
use elysiandb::storage;

const COPY: &str = r#"{"@entity":"person","id":"p2","name":"Gone"}"#;
const PEOPLE: &str = r#""person":[{"id":"p1","name":"Ann"}]"#;

fn config(cfg: &mut Config) {
    cfg.api.hooks.enabled = false;
    cfg.api.schema.enabled = false;
    cfg.security.authentication.enabled = false;
}

fn call(method: &str, uri: &str, body: &[u8]) -> (u16, String) {
    let h = boot::new_http_handler(boot::new_router());
    let mut req = Request::new();
    req.header.set_method(method);
    req.set_request_uri(uri);
    req.header.set_content_type("application/json");
    req.set_body(body);
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    h(&mut ctx);

    (
        ctx.response.status_code(),
        String::from_utf8_lossy(ctx.response.body()).into_owned(),
    )
}

fn map(text: &str) -> Map {
    let mut m = Map::new();
    assert!(json::unmarshal(text.as_bytes(), &mut m).is_ok(), "{text}");
    m
}

fn import(dump: &str) -> Map {
    let (status, reply) = call("POST", "/api/import", dump.as_bytes());
    assert_eq!(status, 200, "{reply}");
    map(&reply)
}

fn stored(entity: &str, id: &str) -> Option<Map> {
    api::read_entity_by_id(entity.as_bytes(), id.as_bytes())
}

fn kept(entries: &[(&str, &str, &str, &str, Option<&str>)]) -> Value {
    let entries: Vec<String> = entries
        .iter()
        .map(|(entity, id, field, target, target_id)| {
            let target_id = target_id
                .map(|target_id| format!(r#","id":"{target_id}""#))
                .unwrap_or_default();
            format!(
                r#"{{"entity":"{entity}","id":"{id}","field":"{field}","target":{{"entity":"{target}"{target_id}}}}}"#
            )
        })
        .collect();

    map(&format!(r#"{{"kept_copies":[{}]}}"#, entries.join(",")))
        .remove("kept_copies")
        .expect("the list")
}

fn assert_kept(reply: &Map, total: usize, entries: &[(&str, &str, &str, &str, Option<&str>)]) {
    let total = map(&format!(r#"{{"n":{total}}}"#)).remove("n");
    assert_eq!(reply.get("kept_copies_total").cloned(), total, "{reply:?}");
    assert_eq!(reply.get("kept_copies"), Some(&kept(entries)), "{reply:?}");
}

fn assert_holds(entity: &str, id: &str, expected: &str) {
    assert_eq!(stored(entity, id), Some(map(expected)), "{entity}/{id}");
}

#[test]
fn test_a_copy_of_a_document_missing_from_its_type_is_kept() {
    for holder in ["book", "team"] {
        let _setup = crate::hook::setup_with(config);
        let doc = format!(r#"{{"id":"h1","lead":{COPY}}}"#);

        let reply = import(&format!(r#"{{"{holder}":[{doc}],{PEOPLE}}}"#));

        assert_holds(holder, "h1", &doc);
        assert_eq!(stored("person", "p2"), None, "{holder}");
        assert_kept(&reply, 1, &[(holder, "h1", "lead", "person", Some("p2"))]);
    }
}

#[test]
fn test_a_listed_document_is_linked_and_left_as_listed_in_every_batch() {
    for holder in ["book", "team"] {
        let _setup = crate::hook::setup_with(config);
        let docs: Vec<String> = (0..1001)
            .map(|i| {
                format!(r#"{{"id":"h{i}","lead":{{"@entity":"person","id":"p1","name":"Old"}}}}"#)
            })
            .collect();

        let reply = import(&format!(r#"{{"{holder}":[{}],{PEOPLE}}}"#, docs.join(",")));

        assert_eq!(reply, map(r#"{"status":"import completed"}"#), "{holder}");
        assert_holds("person", "p1", r#"{"id":"p1","name":"Ann"}"#);
        for i in 0..1001 {
            assert_holds(
                holder,
                &format!("h{i}"),
                &format!(r#"{{"id":"h{i}","lead":{{"@entity":"person","id":"p1"}}}}"#),
            );
        }
    }
}

#[test]
fn test_a_copy_of_its_own_type_is_kept() {
    let _setup = crate::hook::setup_with(config);
    let doc = format!(r#"{{"id":"p1","boss":{COPY}}}"#);

    let reply = import(&format!(r#"{{"person":[{doc}]}}"#));

    assert_holds("person", "p1", &doc);
    assert_eq!(api::count_entities(b"person"), 1);
    assert_kept(&reply, 1, &[("person", "p1", "boss", "person", Some("p2"))]);
}

#[test]
fn test_the_field_of_a_kept_copy_is_given_through_lists_and_objects() {
    let _setup = crate::hook::setup_with(config);
    let doc = format!(
        r#"{{"id":"h1","members":[{{"@entity":"person","id":"p1"}},{COPY}],"meta":{{"owner":{COPY}}}}}"#
    );

    let reply = import(&format!(r#"{{{PEOPLE},"team":[{doc}]}}"#));

    assert_holds("team", "h1", &doc);
    assert_eq!(stored("person", "p2"), None);
    assert_kept(
        &reply,
        2,
        &[
            ("team", "h1", "members.1", "person", Some("p2")),
            ("team", "h1", "meta.owner", "person", Some("p2")),
        ],
    );
}

#[test]
fn test_a_copy_without_id_is_kept_when_its_type_is_in_the_dump() {
    let _setup = crate::hook::setup_with(config);
    let doc = r#"{"id":"h1","lead":{"@entity":"person","name":"New"}}"#;

    let reply = import(&format!(r#"{{{PEOPLE},"team":[{doc}]}}"#));

    assert_holds("team", "h1", doc);
    assert_eq!(api::count_entities(b"person"), 1);
    assert_kept(&reply, 1, &[("team", "h1", "lead", "person", None)]);
}

#[test]
fn test_nothing_inside_a_kept_copy_is_created() {
    let _setup = crate::hook::setup_with(config);
    let doc = r#"{"id":"h1","lead":{"@entity":"person","id":"p2","pet":{"@entity":"pet","id":"x1","name":"Rex"}}}"#;

    let reply = import(&format!(r#"{{{PEOPLE},"team":[{doc}]}}"#));

    assert_holds("team", "h1", doc);
    assert_eq!(stored("person", "p2"), None);
    assert_eq!(stored("pet", "x1"), None);
    assert_kept(&reply, 1, &[("team", "h1", "lead", "person", Some("p2"))]);
}

#[test]
fn test_a_nested_document_of_an_absent_type_is_written_and_not_reported() {
    let _setup = crate::hook::setup_with(config);

    let reply = import(&format!(r#"{{"team":[{{"id":"h1","lead":{COPY}}}]}}"#));

    assert_holds("person", "p2", r#"{"id":"p2","name":"Gone"}"#);
    assert_holds(
        "team",
        "h1",
        r#"{"id":"h1","lead":{"@entity":"person","id":"p2"}}"#,
    );
    assert_eq!(reply, map(r#"{"status":"import completed"}"#));
}

#[test]
fn test_an_import_without_copies_answers_as_before() {
    let _setup = crate::hook::setup_with(config);

    let (status, reply) = call(
        "POST",
        "/api/import",
        format!(r#"{{{PEOPLE},"team":[{{"id":"h1","lead":{{"@entity":"person","id":"p1"}}}}]}}"#)
            .as_bytes(),
    );

    assert_eq!(status, 200);
    assert_eq!(reply, r#"{"status":"import completed"}"#);
}

#[test]
fn test_at_most_a_hundred_kept_copies_are_listed_and_all_are_counted() {
    let _setup = crate::hook::setup_with(config);
    let members = vec![COPY; 101].join(",");

    let reply = import(&format!(
        r#"{{{PEOPLE},"team":[{{"id":"h1","members":[{members}]}}]}}"#
    ));

    let total = map(r#"{"n":101}"#).remove("n");
    assert_eq!(reply.get("kept_copies_total").cloned(), total);
    let Some(Value::Array(entries)) = reply.get("kept_copies") else {
        panic!("{reply:?}");
    };
    assert_eq!(entries.len(), 100);
}

#[test]
fn test_long_texts_of_a_kept_copy_are_cut() {
    let _setup = crate::hook::setup_with(config);
    let long = "é".repeat(300);
    let cut = "é".repeat(200);

    let reply = import(&format!(
        r#"{{{PEOPLE},"team":[{{"id":"h1","lead":{{"@entity":"person","id":"{long}"}}, "other":{{"@entity":"person","id":"{long}","n":1}}}}]}}"#
    ));

    assert_kept(&reply, 1, &[("team", "h1", "other", "person", Some(&cut))]);
}

#[test]
fn test_an_export_with_a_kept_copy_is_imported_back_unchanged() {
    let _setup = crate::hook::setup_with(config);
    import(&format!(
        r#"{{{PEOPLE},"team":[{{"id":"h1","lead":{COPY}}}]}}"#
    ));
    let (status, first) = call("GET", "/api/export", b"");
    assert_eq!(status, 200);

    let reply = import(&first);

    assert_kept(&reply, 1, &[("team", "h1", "lead", "person", Some("p2"))]);
    let (status, second) = call("GET", "/api/export", b"");
    assert_eq!(status, 200);
    assert_eq!(second, first);
}

#[test]
fn test_a_refused_import_reports_no_kept_copy() {
    let _setup = crate::hook::setup_with(config);

    let (status, reply) = call(
        "POST",
        "/api/import",
        format!(
            r#"{{"person":[{{"id":"p1"}},{{"id":"p1"}}],"team":[{{"id":"h1","lead":{COPY}}}]}}"#
        )
        .as_bytes(),
    );

    assert_eq!(status, 400, "{reply}");
    assert!(!reply.contains("kept_copies"), "{reply}");
}

#[test]
fn test_a_document_named_by_at_id_follows_the_same_rule() {
    let _setup = crate::hook::setup_with(config);
    let kept_copy = r#"{"@entity":"person","@id":"p2","n":1}"#;

    let reply = import(&format!(
        r#"{{{PEOPLE},"team":[{{"id":"h1","lead":{{"@entity":"person","@id":"p1","name":"Old"}},"other":{kept_copy}}}]}}"#
    ));

    assert_holds(
        "team",
        "h1",
        &format!(r#"{{"id":"h1","lead":{{"@entity":"person","id":"p1"}},"other":{kept_copy}}}"#),
    );
    assert_holds("person", "p1", r#"{"id":"p1","name":"Ann"}"#);
    assert_kept(&reply, 1, &[("team", "h1", "other", "person", Some("p2"))]);
}

#[test]
fn test_a_copy_inside_a_created_document_is_reported_on_that_document() {
    let _setup = crate::hook::setup_with(config);
    let owner = r#"{"@entity":"person","id":"p2","name":"Gone"}"#;

    let reply = import(&format!(
        r#"{{{PEOPLE},"team":[{{"id":"h1","pet":{{"@entity":"pet","id":"x1","owner":{owner}}}}}]}}"#
    ));

    assert_holds("pet", "x1", &format!(r#"{{"id":"x1","owner":{owner}}}"#));
    assert_holds(
        "team",
        "h1",
        r#"{"id":"h1","pet":{"@entity":"pet","id":"x1"}}"#,
    );
    assert_kept(&reply, 1, &[("pet", "x1", "owner", "person", Some("p2"))]);
}

const TWO_PEOPLE: &str = r#""person":[{"id":"p1","name":"Ann"},{"id":"p3","name":"Cyd"}]"#;

fn holding(inner: &str) -> String {
    format!(r#"{{"id":"h1","lead":{{"@entity":"person","id":"p1",{inner}}}}}"#)
}

fn assert_copy_kept(inner: &str) {
    let _setup = crate::hook::setup_with(config);
    let doc = holding(inner);

    let reply = import(&format!(r#"{{{TWO_PEOPLE},"team":[{doc}]}}"#));

    assert_holds("team", "h1", &doc);
    assert_holds("person", "p1", r#"{"id":"p1","name":"Ann"}"#);
    assert_eq!(api::count_entities(b"person"), 2, "{inner}");
    assert_eq!(stored("pet", "x1"), None, "{inner}");
    assert_kept(&reply, 1, &[("team", "h1", "lead", "person", Some("p1"))]);
}

fn assert_copy_linked(inner: &str) {
    let _setup = crate::hook::setup_with(config);
    let doc = holding(inner);

    let reply = import(&format!(r#"{{{TWO_PEOPLE},"team":[{doc}]}}"#));

    assert_eq!(reply, map(r#"{"status":"import completed"}"#), "{inner}");
    assert_holds(
        "team",
        "h1",
        r#"{"id":"h1","lead":{"@entity":"person","id":"p1"}}"#,
    );
    assert_eq!(api::count_entities(b"person"), 2, "{inner}");
}

#[test]
fn test_the_copy_of_a_listed_document_is_kept_when_it_holds_a_missing_one() {
    for holder in ["book", "team"] {
        let _setup = crate::hook::setup_with(config);
        let doc = holding(&format!(r#""friend":{COPY}"#));

        let reply = import(&format!(r#"{{"{holder}":[{doc}],{PEOPLE}}}"#));

        assert_holds(holder, "h1", &doc);
        assert_holds("person", "p1", r#"{"id":"p1","name":"Ann"}"#);
        assert_eq!(stored("person", "p2"), None, "{holder}");
        assert_kept(&reply, 1, &[(holder, "h1", "lead", "person", Some("p1"))]);
    }
}

#[test]
fn test_a_missing_document_is_found_at_any_place_of_a_listed_copy() {
    let third = |inner: &str| format!(r#"{{"@entity":"person","id":"p3","friend":{inner}}}"#);
    let back = format!(r#"{{"@entity":"person","id":"p1","friend":{COPY}}}"#);

    for inner in [
        format!(r#""friend":{}"#, third(COPY)),
        format!(r#""friend":{}"#, third(&back)),
        r#""friend":{"@entity":"person","name":"New"}"#.to_string(),
        format!(r#""meta":{{"owners":[{COPY}]}}"#),
        format!(r#""friends":[[{COPY}]]"#),
        r#""pets":[[{"@entity":"pet","id":"x1","name":"Rex"}]]"#.to_string(),
        format!(r#""pet":{{"@entity":"pet","id":"x1","owner":{COPY}}}"#),
        format!(r#""friend":{COPY},"pet":{{"@entity":"pet","id":"x1","name":"Rex"}}"#),
    ] {
        assert_copy_kept(&inner);
    }
}

#[test]
fn test_a_listed_copy_is_linked_when_nothing_in_it_would_be_lost() {
    let listed = r#"{"@entity":"person","id":"p3","name":"Old"}"#;
    let back = format!(r#"{{"@entity":"person","id":"p1","friend":{listed}}}"#);

    for inner in [
        r#""friend":{"@entity":"person","id":"p9"}"#.to_string(),
        format!(r#""friend":{listed}"#),
        format!(r#""friend":{{"@entity":"person","id":"p3","friend":{back}}}"#),
        format!(r#""friends":[[{listed}]]"#),
    ] {
        assert_copy_linked(&inner);
    }
}

#[test]
fn test_a_listed_copy_nesting_more_than_32_documents_is_kept() {
    let chain = |above: usize| {
        (0..above).fold(
            r#"{"@entity":"person","id":"p3","n":1}"#.to_string(),
            |copy, _| format!(r#"{{"@entity":"person","id":"p3","friend":{copy}}}"#),
        )
    };

    assert_copy_linked(&format!(r#""friend":{}"#, chain(31)));
    assert_copy_kept(&format!(r#""friend":{}"#, chain(32)));
}

#[test]
fn test_a_document_of_an_absent_type_in_a_linked_copy_is_created() {
    let _setup = crate::hook::setup_with(config);
    let doc = holding(r#""pet":{"@entity":"pet","id":"x1","name":"Rex"}"#);

    let reply = import(&format!(r#"{{{PEOPLE},"team":[{doc}]}}"#));

    assert_eq!(reply, map(r#"{"status":"import completed"}"#));
    assert_holds("pet", "x1", r#"{"id":"x1","name":"Rex"}"#);
    assert_holds(
        "team",
        "h1",
        r#"{"id":"h1","lead":{"@entity":"person","id":"p1"}}"#,
    );
}

#[test]
fn test_a_kept_copy_counts_as_one_reference() {
    let _setup = crate::hook::setup_with(config);
    let links: Vec<String> = (0..=MAX_REFERENCES)
        .map(|i| format!(r#"{{"@entity":"users","id":"u{i}"}}"#))
        .collect();

    let reply = import(&format!(
        r#"{{{PEOPLE},"team":[{{"id":"h1","lead":{{"@entity":"person","id":"p2","friends":[{}]}}}}]}}"#,
        links.join(",")
    ));

    assert_kept(&reply, 1, &[("team", "h1", "lead", "person", Some("p2"))]);
}

fn put(entity: &str, id: &str, doc: &str) {
    let decoded = map(doc);
    storage::engine()
        .expect("the store is open")
        .update(|tx| {
            tx.ensure_type(entity.as_bytes());
            tx.put(entity.as_bytes(), id.as_bytes(), &decoded)
        })
        .unwrap_or_else(|err| panic!("cannot store {id}: {err}"));
}

fn type_the_name_under(entity: &str, field: &str, kind: &str) {
    let Some(current) = globals::config() else {
        panic!("the configuration is not set");
    };
    let mut cfg = (*current).clone();
    cfg.api.schema.enabled = true;
    cfg.api.schema.strict = false;
    globals::set_config(Some(Arc::new(cfg)));
    api::update_entity_schema(
        entity.as_bytes(),
        &map(&format!(
            r#"{{"{field}":{{"type":"object","fields":{{"name":{{"type":"{kind}"}}}}}}}}"#
        )),
    );
}

#[test]
fn test_the_check_keeps_the_copy_of_a_missing_document_as_the_write_does() {
    let _setup = crate::hook::setup_with(config);
    let stored_person = r#"{"id":"p2","pet":{"@entity":"dog","id":"gone","name":"Rex"}}"#;
    put("person", "p2", stored_person);
    type_the_name_under("person", "pet", "number");

    let (status, reply) = call(
        "POST",
        "/api/import",
        br#"{"team":[{"id":"h1","lead":{"@entity":"person","id":"p2","n":1}}]}"#,
    );

    assert_eq!(status, 400, "{reply}");
    assert!(reply.contains(r#""Field":"lead.pet.name""#), "{reply}");
    assert_holds("person", "p2", stored_person);
    assert_eq!(api::count_entities(b"team"), 0);
}

#[test]
fn test_the_check_links_the_copy_of_a_document_the_import_wrote() {
    let _setup = crate::hook::setup_with(config);
    put(
        "zoo",
        "z1",
        r#"{"id":"z1","friend":{"@entity":"person","id":"p1","name":"Old"}}"#,
    );
    type_the_name_under("zoo", "friend", "number");

    let reply = import(&format!(
        r#"{{{PEOPLE},"team":[{{"id":"h1","z":{{"@entity":"zoo","id":"z1","n":1}}}}]}}"#
    ));

    assert_eq!(reply, map(r#"{"status":"import completed"}"#));
    assert_holds(
        "zoo",
        "z1",
        r#"{"id":"z1","n":1,"friend":{"@entity":"person","id":"p1"}}"#,
    );
}

#[test]
fn test_only_written_documents_report_their_kept_copies() {
    let _setup = crate::hook::setup_with(config);
    type_the_name_under("pet", "tag", "string");
    let doc = |id: &str, pet: &str| {
        map(&format!(
            r#"{{"id":"{id}","lead":{COPY},"pet":{{"@entity":"pet","id":"x{id}","owner":{COPY},"tag":{pet}}}}}"#
        ))
    };
    let mut dump: BTreeMap<Vec<u8>, Vec<Map>> = BTreeMap::from([
        (b"person".to_vec(), vec![map(r#"{"id":"p1"}"#)]),
        (
            b"team".to_vec(),
            vec![doc("h1", r#"{"name":"a"}"#), doc("h2", r#"{"name":1}"#)],
        ),
    ]);
    let listed = api::ListedIds::of(&dump);

    let (rejected, _, kept) =
        api::try_import_listed(&mut dump, &listed).expect("the dump is readable");

    assert_eq!(rejected.len(), 1, "{rejected:?}");
    assert_eq!(rejected[0].id, "h2");
    assert_eq!(kept.total(), 2);
    assert_eq!(kept.entries().len(), 2);
}

#[test]
fn test_what_a_kept_listed_copy_holds_is_not_checked() {
    let _setup = crate::hook::setup_with(config);
    type_the_name_under("pet", "tag", "string");
    let doc = holding(&format!(
        r#""friend":{COPY},"pet":{{"@entity":"pet","id":"x1","tag":{{"name":1}}}}"#
    ));

    let reply = import(&format!(r#"{{{PEOPLE},"team":[{doc}]}}"#));

    assert_holds("team", "h1", &doc);
    assert_eq!(stored("pet", "x1"), None);
    assert_kept(&reply, 1, &[("team", "h1", "lead", "person", Some("p1"))]);
}

#[test]
fn test_a_refused_copy_is_located_after_a_kept_listed_one() {
    let _setup = crate::hook::setup_with(config);
    type_the_name_under("pet", "tag", "string");
    let doc = format!(
        r#"{{"id":"h1","a":{{"@entity":"person","id":"p1","friend":{COPY}}},"b":{{"@entity":"pet","id":"x1","tag":{{"name":1}}}}}}"#
    );

    let (status, reply) = call(
        "POST",
        "/api/import",
        format!(r#"{{{PEOPLE},"team":[{doc}]}}"#).as_bytes(),
    );

    assert_eq!(status, 400, "{reply}");
    assert!(reply.contains(r#""Field":"b.tag.name""#), "{reply}");
}

#[test]
fn test_an_export_keeps_a_listed_copy_holding_a_missing_document() {
    let _setup = crate::hook::setup_with(config);
    put("person", "p1", r#"{"id":"p1","name":"Ann"}"#);
    let doc = holding(&format!(r#""friend":{COPY}"#));
    put("team", "h1", &doc);
    let (status, first) = call("GET", "/api/export", b"");
    assert_eq!(status, 200);
    assert!(first.contains(r#""person":["#) && first.contains(r#""team":["#));

    let reply = import(&first);

    assert_holds("team", "h1", &doc);
    assert_kept(&reply, 1, &[("team", "h1", "lead", "person", Some("p1"))]);
    let (status, second) = call("GET", "/api/export", b"");
    assert_eq!(status, 200);
    assert_eq!(second, first);
}

fn held_owners() -> [String; 2] {
    [
        COPY.to_string(),
        format!(r#"{{"@entity":"person","id":"p1","name":"Old","friend":{COPY}}}"#),
    ]
}

#[test]
fn test_a_written_copy_is_not_linked_to_a_document_the_import_removes() {
    let pet = r#"{"@entity":"pet","id":"x1","name":"Rex"}"#;
    for owner in held_owners() {
        for already_stored in [false, true] {
            let _setup = crate::hook::setup_with(config);
            put("person", "p1", r#"{"id":"p1","name":"Ann"}"#);
            put("person", "p2", r#"{"id":"p2","name":"Gone"}"#);
            let first = if already_stored {
                put("pet", "x1", &format!(r#"{{"id":"x1","owner":{owner}}}"#));
                String::new()
            } else {
                format!(r#"{{"id":"h1","pet":{{"@entity":"pet","id":"x1","owner":{owner}}}}},"#)
            };

            import(&format!(
                r#"{{"book":[{first}{{"id":"h2","pet":{pet}}}],{PEOPLE}}}"#
            ));

            assert_holds(
                "pet",
                "x1",
                &format!(r#"{{"id":"x1","name":"Rex","owner":{owner}}}"#),
            );
            assert_eq!(stored("person", "p2"), None, "{already_stored} {owner}");
        }
    }
}

#[test]
fn test_the_check_does_not_link_a_written_copy_the_import_would_remove() {
    for owner in held_owners() {
        let _setup = crate::hook::setup_with(config);
        let person = r#"{"id":"p2","name":"Gone"}"#;
        let pet = format!(r#"{{"id":"x1","owner":{owner}}}"#);
        put("person", "p1", r#"{"id":"p1","name":"Ann"}"#);
        put("person", "p2", person);
        put("pet", "x1", &pet);
        type_the_name_under("pet", "owner", "number");

        let (status, reply) = call(
            "POST",
            "/api/import",
            format!(r#"{{"book":[{{"id":"h2","pet":{{"@entity":"pet","id":"x1","name":"Rex"}}}}],{PEOPLE}}}"#)
                .as_bytes(),
        );

        assert_eq!(status, 400, "{owner}: {reply}");
        assert!(reply.contains(r#""Field":"pet.owner.name""#), "{reply}");
        assert_holds("pet", "x1", &pet);
        assert_holds("person", "p2", person);
    }
}

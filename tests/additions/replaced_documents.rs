use elysiandb::api;
use elysiandb::boot;
use elysiandb::gocompat::json::{self, Map};
use elysiandb::httpd::{Request, RequestCtx};

fn post(body: &str) -> u16 {
    let h = boot::new_http_handler(boot::new_router());
    let mut req = Request::new();
    req.header.set_method("POST");
    req.set_request_uri("/api/book");
    req.header.set_content_type("application/json");
    req.set_body_string(body);
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    h(&mut ctx);

    ctx.response.status_code()
}

fn assert_stored(entity: &str, id: &str, expected: &str) {
    let mut wanted = Map::new();
    json::unmarshal(expected.as_bytes(), &mut wanted).expect("json");
    assert_eq!(
        api::read_entity_by_id(entity.as_bytes(), id.as_bytes()),
        Some(wanted),
        "{id}"
    );
}

#[test]
fn creating_a_document_with_a_used_id_replaces_it() {
    let _s = crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = false;
        cfg.api.schema.enabled = true;
    });
    assert_eq!(post(r#"{"id":"b1","title":"Dune","year":1965}"#), 200);
    assert_eq!(
        post(r#"[{"id":"b2","title":"Ubik","year":1969},{"id":"b3","year":1}]"#),
        200
    );

    assert_eq!(post(r#"{"id":"b1","year":1966}"#), 200);
    assert_stored("book", "b1", r#"{"id":"b1","year":1966}"#);

    assert_eq!(
        post(r#"[{"id":"b2","title":"Valis"},{"id":"b3","title":"Emma"}]"#),
        200
    );
    assert_stored("book", "b2", r#"{"id":"b2","title":"Valis"}"#);
    assert_stored("book", "b3", r#"{"id":"b3","title":"Emma"}"#);
    assert_eq!(api::count_entities(b"book"), 3);

    let first = r#"{"id":"b1","by":{"@entity":"person","id":"p1","name":"Ann","city":"Oslo"}}"#;
    assert_eq!(post(first), 200);
    let second = r#"{"id":"b1","by":{"@entity":"person","id":"p1","name":"Bob"}}"#;
    assert_eq!(post(second), 200);

    assert_stored(
        "book",
        "b1",
        r#"{"id":"b1","by":{"@entity":"person","id":"p1"}}"#,
    );
    assert_stored("person", "p1", r#"{"id":"p1","name":"Bob","city":"Oslo"}"#);
}

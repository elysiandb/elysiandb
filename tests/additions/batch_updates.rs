use elysiandb::acl::{self, Acl, Permission};
use elysiandb::api;
use elysiandb::boot;
use elysiandb::gocompat::json::{self, Map, Value};
use elysiandb::httpd::{Request, RequestCtx};
use elysiandb::security;
use elysiandb::transport::http::api::update_list_controller;

fn setup() -> crate::hook::Setup {
    crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = false;
        cfg.api.schema.enabled = false;
    })
}

fn send(method: &str, body: &str) -> (u16, String) {
    let h = boot::new_http_handler(boot::new_router());
    let mut req = Request::new();
    req.header.set_method(method);
    req.set_request_uri("/api/book");
    req.set_body_string(body);
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    h(&mut ctx);

    (
        ctx.response.status_code(),
        String::from_utf8_lossy(ctx.response.body()).into_owned(),
    )
}

fn put(body: &str) -> (u16, String) {
    send("PUT", body)
}

fn write(text: &str) {
    let mut data: Map = Map::new();
    json::unmarshal(text.as_bytes(), &mut data).expect("json");
    api::write_entity(b"book", &mut data);
}

fn number(id: &str) -> Option<Value> {
    api::read_entity_by_id(b"book", id.as_bytes()).and_then(|d| d.get("n").cloned())
}

#[test]
fn a_batch_update_checks_every_element() {
    let _s = setup();
    write(r#"{"id":"b1","n":0}"#);
    write(r#"{"id":"b2","n":0}"#);

    for (body, index) in [
        (r#"[{"id":"b1","n":1},{"n":2},{"id":42,"n":3}]"#, 1),
        (
            r#"[{"id":"b1","n":1},{"id":"b2","n":1},{"id":42,"n":3}]"#,
            2,
        ),
        (r#"[{"id":"b1","n":1},null]"#, 1),
        (r#"[{"id":"b1","n":1},{"id":null,"n":2}]"#, 1),
        (r#"[{"id":"","n":1},{"id":"b1","n":1}]"#, 0),
    ] {
        let reply = put(body);
        let expected = format!(r#"{{"error":"missing id","index":{index}}}"#);
        assert_eq!(reply, (400, expected), "{body}");
        assert_eq!(number("b1"), Some(Value::Number(0.0)), "{body}");
        assert_eq!(number("b2"), Some(Value::Number(0.0)), "{body}");
    }

    assert_eq!(put(r#"[{"id":"nope","n":1},{"n":1}]"#).0, 404);
    assert_eq!(put(r#"[{"id":"b1","n":1},{"id":"b2","n":2}]"#).0, 200);
    assert_eq!(number("b1"), Some(Value::Number(1.0)));
    assert_eq!(number("b2"), Some(Value::Number(2.0)));
}

#[test]
fn a_document_can_be_created_without_an_id() {
    let _s = setup();

    assert_eq!(send("POST", r#"{"n":1}"#).0, 200);
    assert_eq!(send("POST", r#"[{"n":2},{"n":3}]"#).0, 200);
    assert_eq!(api::count_entities(b"book"), 3);
}

fn put_as(username: &str, body: &str) -> (u16, String) {
    let mut req = Request::new();
    req.header.set_method("PUT");
    req.set_request_uri("/api/book");
    req.set_body_string(body);
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    ctx.set_param("entity", "book");
    ctx.set_user_value(security::USERNAME_KEY, username.as_bytes().to_vec());
    update_list_controller(&mut ctx);

    (
        ctx.response.status_code(),
        String::from_utf8_lossy(ctx.response.body()).into_owned(),
    )
}

fn allow_update(username: &str) {
    let mut permissions = acl::new_permissions();
    permissions[Permission::Update as usize] = true;
    let writer = Acl {
        username: username.as_bytes().to_vec(),
        entity: b"book".to_vec(),
        permissions,
    };
    api::write_entity(acl::ACL_ENTITY.as_bytes(), &mut writer.to_data_map());
}

#[test]
fn a_batch_update_checks_the_rights_before_the_ids() {
    let _s = crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = false;
        cfg.api.schema.enabled = false;
        cfg.security.authentication.enabled = true;
        cfg.security.authentication.mode = "user".to_string();
    });
    write(r#"{"id":"b1","n":0}"#);
    allow_update("alice");

    assert_eq!(put_as("carol", r#"[{"id":"b1","n":1}]"#).0, 403);
    for id in [r#""""#, "null", "42"] {
        let body = format!(r#"[{{"id":"b1","n":1}},{{"id":{id},"n":2}}]"#);
        assert_eq!(put_as("carol", &body).0, 403, "{id}");
        assert_eq!(put_as("alice", &body).0, 400, "{id}");
    }
    assert_eq!(number("b1"), Some(Value::Number(0.0)));
    assert_eq!(put_as("alice", r#"[{"id":"b1","n":1}]"#).0, 200);
    assert_eq!(number("b1"), Some(Value::Number(1.0)));
}

#[test]
fn a_batch_update_reports_a_missing_id_before_a_missing_field() {
    let _s = crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = false;
        cfg.api.schema.enabled = true;
        cfg.api.schema.strict = true;
        cfg.security.authentication.enabled = true;
        cfg.security.authentication.mode = "user".to_string();
    });
    let mut fields = Map::new();
    json::unmarshal(
        br#"{"title":{"type":"string","required":true},"price":{"type":"number"}}"#,
        &mut fields,
    )
    .expect("json");
    api::update_entity_schema(b"book", &fields);
    write(r#"{"id":"b1","title":"Dune","price":0}"#);
    allow_update("alice");

    let body = r#"[{"id":"b1","price":1},{"price":2}]"#;
    assert_eq!(put_as("carol", body).0, 403);
    assert_eq!(
        put_as("alice", body),
        (400, r#"{"error":"missing id","index":1}"#.to_string())
    );
    assert_eq!(
        api::read_entity_by_id(b"book", b"b1").and_then(|d| d.get("price").cloned()),
        Some(Value::Number(0.0))
    );
}

use elysiandb::api;
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::httpd::{Request, RequestCtx};
use elysiandb::storage;
use elysiandb::transport::http::api as api_controller;

const INVALID: &str = "Invalid JSON";
const PROTECTED: &str =
    r#"{"error":"core entities cannot be accessed through the generic entity routes"}"#;

type Controller = fn(&mut RequestCtx);

fn setup(strict: bool) -> crate::hook::Setup {
    let setup = crate::hook::setup_with(|cfg| {
        cfg.api.schema.enabled = strict;
        cfg.api.schema.strict = strict;
    });
    let seeded: &[&str] = if strict { &[] } else { &["a", "u"] };
    for id in seeded {
        let mut d = Map::from([
            ("id".to_string(), Value::String((*id).to_string())),
            ("name".to_string(), Value::String("old".to_string())),
        ]);
        assert!(api::write_entity(b"items", &mut d).is_empty());
    }
    if !strict {
        let e = storage::engine().expect("the storage engine is not open");
        e.update(|tx| tx.put_bytes(b"items", b"u", b"{broken".to_vec(), None))
            .unwrap_or_else(|err| panic!("the write failed: {err}"));
    }
    setup
}

fn send(controller: Controller, id: Option<&str>, body: &str) -> (u16, String) {
    let mut req = Request::new();
    req.header.set_method("POST");
    req.set_request_uri("/api/items");
    req.set_body(body);
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    ctx.set_param("entity", "items");
    if let Some(id) = id {
        ctx.set_param("id", id);
    }
    controller(&mut ctx);
    let status = ctx.response.status_code();
    (
        status,
        String::from_utf8_lossy(ctx.response.body()).into_owned(),
    )
}

fn expect(controller: Controller, id: Option<&str>, body: &str, status: u16, answer: &str) {
    assert_eq!(
        send(controller, id, body),
        (status, answer.to_string()),
        "{body}"
    );
}

#[test]
fn a_creation_takes_one_object_or_a_list_of_objects() {
    let _setup = setup(false);
    let create = api_controller::create_controller;

    expect(create, None, r#"{"id":"c"}"#, 200, r#"{"id":"c"}"#);
    expect(
        create,
        None,
        r#"[{"id":"d","k":1,"k":2},{"id":"e"}]"#,
        200,
        r#"[{"id":"d","k":2},{"id":"e"}]"#,
    );
    let (status, answer) = send(create, None, "[{}]");
    assert_eq!(status, 200, "{answer}");

    for body in [
        "",
        "{}",
        "null",
        "1",
        "true",
        r#""s""#,
        "[]",
        "[null]",
        r#"[{"id":"f"},null]"#,
        r#"[{"id":"f"},1]"#,
        r#"[[{"id":"f"}]]"#,
        r#"{"id":"f"}x"#,
        r#"{"id":"f","n":1e999}"#,
        r#"[{"id":"f","o":{"n":1e999}}]"#,
    ] {
        expect(create, None, body, 400, INVALID);
    }
}

#[test]
fn a_protected_type_is_refused_before_the_shape_of_the_body() {
    let _setup = setup(false);
    let body = r#"[{"@entity":"_elysiandb_core_user"},1]"#;

    for (controller, id) in [
        (api_controller::create_controller as Controller, None),
        (api_controller::update_by_id_controller, Some("zz")),
        (api_controller::update_list_controller, None),
    ] {
        expect(controller, id, body, 403, PROTECTED);
    }
}

#[test]
fn a_schema_is_checked_before_the_shape_of_a_creation() {
    let _setup = setup(true);
    let (status, answer) = send(
        api_controller::create_type_controller,
        None,
        r#"{"fields":{"title":{"type":"string","required":true}}}"#,
    );
    assert_eq!(status, 200, "{answer}");

    let (status, answer) = send(api_controller::create_controller, None, r#"[{"x":1},1]"#);

    assert_eq!(status, 400);
    assert!(answer.contains("title"), "{answer}");
}

#[test]
fn an_update_looks_for_the_document_before_the_shape_of_the_body() {
    let _setup = setup(false);
    let update = api_controller::update_by_id_controller;

    for body in ["", "null", "[]", r#"{"name":"new"}"#] {
        expect(
            update,
            Some("zz"),
            body,
            404,
            r#"{"error":"entity not found"}"#,
        );
    }
    for body in ["", "null", "{}", "[]", "1", r#"{"n":1e999}"#] {
        expect(update, Some("a"), body, 400, INVALID);
    }
    expect(
        update,
        Some("a"),
        r#"{"name":"new"}"#,
        200,
        r#"{"id":"a","name":"new"}"#,
    );
}

#[test]
fn an_update_of_an_unreadable_document_takes_an_object_or_null() {
    let _setup = setup(false);
    let update = api_controller::update_by_id_controller;

    for body in ["", "[]", "1", r#"{"n":1e999}"#] {
        expect(update, Some("u"), body, 400, INVALID);
    }
    for body in ["null", "{}", r#"{"name":"new"}"#] {
        let (status, answer) = send(update, Some("u"), body);
        assert_eq!(status, 500, "{body}: {answer}");
    }
}

#[test]
fn a_list_update_reads_a_null_element_as_an_empty_document() {
    let _setup = setup(false);
    let update = api_controller::update_list_controller;

    expect(
        update,
        None,
        r#"[{"id":"a","name":"new"},null]"#,
        400,
        r#"{"error":"missing id","index":1}"#,
    );
    for body in [
        "",
        "null",
        "[]",
        "{}",
        "1",
        r#"[{"id":"a"},1]"#,
        r#"[{"id":"a","n":1e999}]"#,
    ] {
        expect(update, None, body, 400, INVALID);
    }
}

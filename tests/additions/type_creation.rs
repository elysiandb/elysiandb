use std::time::Duration;

use elysiandb::acl;
use elysiandb::api;
use elysiandb::boot;
use elysiandb::gocompat::base64::STD_ENCODING;
use elysiandb::gocompat::json::{self, Map};
use elysiandb::hook;
use elysiandb::httpd::{Request, RequestCtx};
use elysiandb::security::{self, BasicUser, Role};
use elysiandb::storage;

const SCHEMA: &str = r#"{"fields":{"title":{"type":"string"}}}"#;

const INVALID_BODIES: [&str; 8] = [
    "",
    "{",
    "{}",
    "null",
    "[]",
    r#"{"fields":null}"#,
    r#"{"fields":[]}"#,
    r#"{"fields":"title"}"#,
];

fn setup(mode: &str) -> crate::hook::Setup {
    crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = true;
        cfg.api.schema.enabled = true;
        cfg.security.authentication.enabled = !mode.is_empty();
        cfg.security.authentication.mode = mode.to_string();
    })
}

fn dispatch(mut req: Request, method: &str, path: &str, body: &str) -> (u16, String) {
    let h = boot::new_http_handler(boot::new_router());
    req.header.set_method(method);
    req.set_request_uri(path);
    req.header.set_content_type("application/json");
    req.set_body(body.as_bytes());
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    h(&mut ctx);

    (
        ctx.response.status_code(),
        String::from_utf8_lossy(ctx.response.body()).into_owned(),
    )
}

fn send(method: &str, path: &str, body: &str) -> (u16, String) {
    dispatch(Request::new(), method, path, body)
}

fn create_user(name: &str, role: Role) {
    let _ = security::create_basic_user(&BasicUser {
        username: name.as_bytes().to_vec(),
        password: format!("{name}-password").into_bytes(),
        role,
    });
}

fn send_as(role: Role, name: &str, method: &str, path: &str, body: &str) -> (u16, String) {
    create_user(name, role.clone());

    send_signed(role, name, method, path, body)
}

fn send_signed(role: Role, name: &str, method: &str, path: &str, body: &str) -> (u16, String) {
    let session = security::create_session(name.as_bytes(), role, Duration::from_secs(3600))
        .unwrap_or_default();
    let mut req = Request::new();
    req.header
        .set_cookie(security::SESSION_COOKIE_NAME, &session.id);

    dispatch(req, method, path, body)
}

fn send_basic(name: &str, method: &str, path: &str, body: &str) -> (u16, String) {
    let mut req = Request::new();
    let credentials = format!("{name}:{name}-password");
    req.header.set(
        "Authorization",
        format!(
            "Basic {}",
            STD_ENCODING.encode_to_string(credentials.as_bytes())
        ),
    );

    dispatch(req, method, path, body)
}

fn seed(entity: &str, id: &str, text: &str) {
    let mut doc = Map::new();
    json::unmarshal(text.as_bytes(), &mut doc).expect("json");
    storage::engine()
        .expect("the store is open")
        .update(|tx| tx.put(entity.as_bytes(), id.as_bytes(), &doc))
        .expect("seed");
}

fn bytes(entity: &str, id: &str) -> Option<Vec<u8>> {
    api::read_entity_bytes_by_id(entity.as_bytes(), id.as_bytes()).map(|b| b.to_vec())
}

#[test]
fn type_creation_checks_the_body() {
    let _s = setup("");
    seed("thing", "t1", r#"{"id":"t1"}"#);
    assert!(!api::entity_type_exists(b"thing"));
    let before = bytes("thing", "t1");

    for body in INVALID_BODIES {
        assert_eq!(send("POST", "/api/thing/create", body).0, 400, "{body}");
        assert_eq!(bytes("thing", "t1"), before, "{body}");
        assert_eq!(send("POST", "/api/fresh/create", body).0, 400, "{body}");
        assert!(!api::entity_type_exists(b"fresh"), "{body}");
    }
}

#[test]
fn type_creation_reports_an_existing_type() {
    let _s = setup("");
    assert_eq!(send("POST", "/api/thing/create", SCHEMA).0, 200);

    let again = send("POST", "/api/thing/create", "{");

    assert_eq!(again.0, 400);
    assert!(again.1.contains("already exists"), "{}", again.1);
}

#[test]
fn type_creation_alongside_document_writes() {
    let _s = setup("");

    for i in 0..200 {
        let writer =
            std::thread::spawn(move || send("POST", &format!("/api/race{i}"), r#"{"id":"w1"}"#).0);
        let refused = send("POST", &format!("/api/race{i}/create"), "{}");
        assert_eq!(refused.0, 400);
        assert_eq!(writer.join().expect("writer"), 200);
        assert!(bytes(&format!("race{i}"), "w1").is_some(), "race{i}");
    }
}

fn created_by_an_admin() {
    seed(
        "thing",
        "c1",
        r#"{"id":"c1","_elysiandb_core_username":"carol"}"#,
    );
    seed(
        "thing",
        "d1",
        r#"{"id":"d1","_elysiandb_core_username":"dave"}"#,
    );

    let created = send_as(Role::admin(), "root", "POST", "/api/thing/create", SCHEMA);
    assert_eq!(created.0, 200, "{created:?}");

    let all = send_as(Role::admin(), "root", "GET", "/api/thing", "");
    assert!(all.1.contains("c1") && all.1.contains("d1"), "{all:?}");
    let own = send_as(Role::user(), "carol", "GET", "/api/thing", "");
    assert!(own.1.contains("c1") && !own.1.contains("d1"), "{own:?}");
}

#[test]
fn type_creation_access_in_user_mode() {
    let _s = setup("user");
    create_user("carol", Role::user());

    created_by_an_admin();
}

#[test]
fn type_creation_access_with_existing_rights() {
    let _s = setup("user");
    create_user("carol", Role::user());
    assert_eq!(
        send_as(Role::admin(), "root", "POST", "/api/thing/create", SCHEMA).0,
        200
    );
    storage::engine()
        .expect("the store is open")
        .update(|tx| {
            tx.drop_type(b"thing");
            tx.delete(b"_elysiandb_core_schema", b"thing");
            Ok(())
        })
        .expect("drop the type only");

    created_by_an_admin();
}

#[test]
fn type_creation_access_in_basic_mode() {
    let _s = setup("basic");
    create_user("erin", Role::user());
    seed("thing", "t1", r#"{"id":"t1"}"#);
    let before = send_basic("erin", "GET", "/api/thing", "");

    assert_eq!(send_basic("erin", "POST", "/api/thing/create", "{}").0, 400);
    assert_eq!(send_basic("erin", "GET", "/api/thing", ""), before);
    assert_eq!(
        send_basic("erin", "POST", "/api/thing/create", SCHEMA).0,
        200
    );

    assert_eq!(send_basic("erin", "GET", "/api/thing", ""), before);
    assert_eq!(before.0, 200);
}

fn state() -> Vec<String> {
    let mut out: Vec<String> = api::list_entity_types()
        .iter()
        .map(|name| String::from_utf8_lossy(name).into_owned())
        .collect();
    for entity in [
        "thing",
        "_elysiandb_core_schema",
        security::USER_ENTITY,
        acl::ACL_ENTITY,
        hook::HOOK_ENTITY,
    ] {
        let documents = storage::engine()
            .expect("the store is open")
            .snapshot(entity.as_bytes());
        documents.scan_values(|_, value| {
            let value = value.expect("a stored document");
            out.push(format!("{entity} {}", String::from_utf8_lossy(value)));
            true
        });
    }
    out.sort();

    out
}

#[test]
fn type_creation_for_an_existing_type() {
    let _s = setup("user");
    hook::init_hooks();
    create_user("carol", Role::user());
    let created = send_as(Role::admin(), "root", "POST", "/api/thing/create", SCHEMA);
    assert_eq!(created.0, 200, "{created:?}");
    seed("thing", "t1", r#"{"id":"t1","title":"T"}"#);
    let mut kept = hook::Hook {
        name: "kept".to_string(),
        entity: "thing".to_string(),
        event: "post_read".to_string(),
        language: "javascript".to_string(),
        script: hook::get_default_hook_script_js_for_post_read(),
        enabled: true,
        ..hook::Hook::default()
    };
    hook::create_hook(&mut kept).expect("create the hook");
    let before = state();

    for body in INVALID_BODIES.into_iter().chain([SCHEMA]) {
        let refused = send_signed(Role::admin(), "root", "POST", "/api/thing/create", body);
        assert_eq!(refused.0, 400, "{body}: {refused:?}");
        assert!(refused.1.contains("already exists"), "{body}: {refused:?}");
        assert_eq!(state(), before, "{body}");
    }
}

#[test]
fn type_creation_messages_for_invalid_bodies() {
    let _s = setup("user");
    create_user("root", Role::admin());
    create_user("carol", Role::user());
    seed("thing", "t1", r#"{"id":"t1","title":"T"}"#);
    let before = state();

    for (body, message) in INVALID_BODIES.into_iter().zip([
        "invalid json",
        "invalid json",
        "schema.fields must be an object",
        "schema.fields must be an object",
        "invalid json",
        "schema.fields must be an object",
        "schema.fields must be an object",
        "schema.fields must be an object",
    ]) {
        let refused = send_signed(Role::admin(), "root", "POST", "/api/thing/create", body);
        assert_eq!(
            refused,
            (400, format!(r#"{{"error":"{message}"}}"#)),
            "{body}"
        );
        assert_eq!(state(), before, "{body}");
    }
}

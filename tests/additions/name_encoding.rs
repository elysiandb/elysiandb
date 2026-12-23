use std::time::Duration;

use elysiandb::acl;
use elysiandb::api;
use elysiandb::boot;
use elysiandb::gocompat::json::{self, Map, Value};
use elysiandb::httpd::{Request, RequestCtx};
use elysiandb::security::{self, BasicUser, Role};
use elysiandb::storage;

const NAME_REFUSED: &str = r#"{"error":"invalid entity name: it must be valid UTF-8"}"#;
const KEY_REFUSED: &str = r#"{"error":"invalid key: it must be valid UTF-8"}"#;
const SCHEMA: &str = r#"{"fields":{"title":{"type":"string"}}}"#;
const DOCUMENT: &str = r#"{"id":"d1","title":"a"}"#;
const ACTIONS: &str = r#"[{"set":{"title":"migrated"}}]"#;

fn setup(mode: &str) -> crate::hook::Setup {
    crate::hook::setup_with(|cfg| {
        cfg.api.schema.enabled = true;
        cfg.security.authentication.enabled = !mode.is_empty();
        cfg.security.authentication.mode = mode.to_string();
    })
}

fn send(method: &str, path: &[u8], body: &str) -> (u16, String) {
    dispatch(Request::new(), method, path, body)
}

fn send_as_admin(method: &str, path: &[u8], body: &str) -> (u16, String) {
    let session = security::create_session(b"admin", Role::admin(), Duration::from_secs(3600))
        .expect("session");
    let mut req = Request::new();
    req.header
        .set_cookie(security::SESSION_COOKIE_NAME, &session.id);

    dispatch(req, method, path, body)
}

fn dispatch(mut req: Request, method: &str, path: &[u8], body: &str) -> (u16, String) {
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

fn path(parts: &[&[u8]]) -> Vec<u8> {
    parts.concat()
}

fn begin() -> Vec<u8> {
    let (status, body) = send("POST", b"/api/tx/begin", "");
    assert_eq!(status, 200, "{body}");

    body.split('"')
        .nth(3)
        .unwrap_or_default()
        .as_bytes()
        .to_vec()
}

fn document() -> Map {
    let mut doc = Map::new();
    json::unmarshal(DOCUMENT.as_bytes(), &mut doc).expect("json");
    doc
}

fn title(entity: &[u8]) -> Option<String> {
    match api::read_entity_by_id(entity, b"d1")?.get("title") {
        Some(Value::String(title)) => Some(title.clone()),
        _ => None,
    }
}

fn requests_on(entity: &[u8], tx: &[u8]) -> Vec<(&'static str, Vec<u8>, &'static str)> {
    let base = path(&[b"/api/", entity]);
    let in_tx = path(&[b"/api/tx/", tx, b"/entity/", entity]);

    vec![
        ("PUT", path(&[&base, b"/d1"]), r#"{"title":"b"}"#),
        ("PUT", base.clone(), r#"[{"id":"d1","title":"c"}]"#),
        ("PUT", path(&[&base, b"/schema"]), SCHEMA),
        ("POST", path(&[&base, b"/migrate"]), ACTIONS),
        ("PUT", path(&[&in_tx, b"/d1"]), r#"{"title":"d"}"#),
        ("DELETE", path(&[&in_tx, b"/d1"]), ""),
        ("DELETE", path(&[&base, b"/d1"]), ""),
        ("DELETE", base, ""),
    ]
}

fn creations_on(entity: &[u8], tx: &[u8]) -> [(Vec<u8>, &'static str); 4] {
    let base = path(&[b"/api/", entity]);

    [
        (base.clone(), DOCUMENT),
        (base.clone(), r#"[{"id":"d2"}]"#),
        (path(&[&base, b"/create"]), SCHEMA),
        (path(&[b"/api/tx/", tx, b"/entity/", entity]), DOCUMENT),
    ]
}

#[test]
fn an_unreadable_new_entity_name_is_refused() {
    let _s = setup("");
    let tx = begin();

    for entity in [b"a\xff".as_slice(), b"d\xe9s", b"a\xfe"] {
        for (target, body) in creations_on(entity, &tx) {
            let got = send("POST", &target, body);
            assert_eq!(got, (400, NAME_REFUSED.to_string()), "{target:?}");
        }
        for (method, target, body) in requests_on(entity, &tx) {
            let got = send(method, &target, body);
            assert_eq!(got, (400, NAME_REFUSED.to_string()), "{method} {target:?}");
        }
        assert!(!api::entity_type_exists(entity));
        assert_eq!(api::count_entities(entity), 0);
    }

    assert!(api::list_public_entity_types().is_empty());
}

#[test]
fn an_existing_unreadable_entity_name_stays_usable_but_takes_no_new_document() {
    let _s = setup("");
    let entity: &[u8] = b"a\xff";
    assert!(api::write_entity(entity, &mut document()).is_empty());
    let tx = begin();

    for (target, body) in creations_on(entity, &tx) {
        let got = send("POST", &target, body);
        assert_eq!(got, (400, NAME_REFUSED.to_string()), "{target:?}");
    }
    assert_eq!(api::count_entities(entity), 1);

    let target = path(&[b"/api/", entity, b"/d1"]);
    assert_eq!(send("PUT", &target, r#"{"title":"put"}"#).0, 200);
    assert_eq!(title(entity).as_deref(), Some("put"));
    let in_tx = path(&[b"/api/tx/", &tx, b"/entity/", entity, b"/d1"]);
    assert_eq!(send("PUT", &in_tx, r#"{"title":"committed"}"#).0, 200);
    let commit = path(&[b"/api/tx/", &tx, b"/commit"]);
    assert_eq!(send("POST", &commit, "").0, 200);
    assert_eq!(title(entity).as_deref(), Some("committed"));

    let get = send("GET", &target, "");
    assert_eq!(get.0, 200, "{}", get.1);
    let tx = begin();
    for (method, target, body) in requests_on(entity, &tx) {
        let got = send(method, &target, body);
        assert!(got.0 < 300, "{method} {target:?}: {got:?}");
    }
    assert!(!api::entity_type_exists(entity));
}

#[test]
fn documents_of_an_unlisted_unreadable_name_can_be_removed() {
    let _s = setup("");
    let entity: &[u8] = b"a\xff";
    let doc = document();
    storage::engine()
        .expect("the store is open")
        .update(|tx| tx.put(entity, b"d1", &doc))
        .expect("seed");
    assert!(!api::entity_type_exists(entity));

    let got = send("DELETE", &path(&[b"/api/", entity, b"/d1"]), "");

    assert!(got.0 < 300, "{got:?}");
    assert_eq!(api::count_entities(entity), 0);
}

#[test]
fn readable_entity_names_are_accepted() {
    let _s = setup("");

    for entity in ["dés", "a\u{fffd}", "d%E9s"] {
        let target = format!("/api/{entity}");
        let got = send("POST", target.as_bytes(), DOCUMENT);
        assert_eq!(got.0, 200, "{entity}: {}", got.1);
        assert!(api::entity_type_exists(entity.as_bytes()), "{entity}");
    }
}

#[test]
fn an_unreadable_new_key_is_refused() {
    let _s = setup("");

    for target in [b"/kv/k\xff".as_slice(), b"/kv/k\xff?ttl=60"] {
        let got = send("PUT", target, "v");
        assert_eq!(got, (400, KEY_REFUSED.to_string()), "{target:?}");
    }
    assert!(storage::get_by_key(b"k\xff").is_err());

    for target in [b"/kv/cl\xc3\xa9".as_slice(), b"/kv/a\xef\xbf\xbd"] {
        assert_eq!(send("PUT", target, "v").0, 204, "{target:?}");
    }
}

#[test]
fn an_existing_unreadable_key_stays_usable() {
    let _s = setup("");
    storage::put_key_value(b"k\xfe", b"old").expect("seed");

    assert_eq!(send("PUT", b"/kv/k\xfe", "new").0, 204);
    assert_eq!(storage::get_by_key(b"k\xfe").expect("stored"), b"new");
    assert_eq!(send("DELETE", b"/kv/k\xfe", "").0, 204);
    assert!(storage::get_by_key(b"k\xfe").is_err());
}

#[test]
fn a_stored_key_is_not_new_even_when_it_cannot_be_read() {
    let _s = setup("");
    let key: &[u8] = b"api:entity:k\xfe";
    storage::engine()
        .expect("the store is open")
        .kv_put(key, b"v", 0)
        .expect("seed");
    assert!(storage::get_by_key(key).is_err());

    assert_eq!(send("PUT", b"/kv/api:entity:k\xfe", "new").0, 204);
}

#[test]
fn credentials_are_checked_before_the_name() {
    let _s = setup("basic");

    assert_eq!(send("POST", b"/api/a\xff", DOCUMENT).0, 401);
    assert_eq!(send("PUT", b"/kv/k\xff", "v").0, 401);
}

#[test]
fn permissions_and_hooks_take_no_unreadable_name_but_stay_readable() {
    let _s = crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = true;
        cfg.security.authentication.enabled = true;
        cfg.security.authentication.mode = "user".to_string();
    });
    let _ = security::create_basic_user(&BasicUser {
        username: b"admin".to_vec(),
        password: b"admin-password".to_vec(),
        role: Role::admin(),
    });
    let entity: &[u8] = b"a\xff";
    assert!(api::write_entity(entity, &mut document()).is_empty());
    acl::init_acl().expect("init acl");
    let rights = acl::get_acl_entity_for_username(entity, b"admin")
        .expect("readable permissions")
        .map(|a| a.permissions);
    assert!(rights.is_some());

    let acl_path = path(&[b"/api/acl/admin/", entity]);
    let refused = [
        ("PUT", acl_path.clone(), r#"{"permissions":{"read":false}}"#),
        ("PUT", path(&[&acl_path, b"/default"]), ""),
        ("POST", path(&[b"/api/hook/", entity]), r#"{"name":"h"}"#),
    ];
    for (method, target, body) in refused {
        let got = send_as_admin(method, &target, body);
        assert_eq!(got, (400, NAME_REFUSED.to_string()), "{method} {target:?}");
    }
    assert_eq!(
        acl::get_acl_entity_for_username(entity, b"admin")
            .expect("readable permissions")
            .map(|a| a.permissions),
        rights
    );
    assert!(
        acl::get_acl_entity_for_username("a\u{fffd}".as_bytes(), b"admin")
            .expect("readable permissions")
            .is_none()
    );

    for target in [
        acl_path,
        path(&[b"/api/hook/", entity]),
        path(&[b"/api/", entity]),
        path(&[b"/api/", entity, b"/d1"]),
    ] {
        let got = send_as_admin("GET", &target, "");
        assert_eq!(got.0, 200, "{target:?}: {}", got.1);
    }
    for (target, status) in [
        (path(&[b"/api/hook/", entity, b"/unknown"]), 404),
        (path(&[b"/api/", entity, b"/d1"]), 204),
        (path(&[b"/api/", entity]), 204),
    ] {
        let got = send_as_admin("DELETE", &target, "");
        assert_eq!(got.0, status, "{target:?}: {}", got.1);
    }
    assert_eq!(api::count_entities(entity), 0);
}

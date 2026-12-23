use std::time::Duration;

use elysiandb::acl::{self, Permission};
use elysiandb::api;
use elysiandb::boot;
use elysiandb::hook::{self, Hook};
use elysiandb::httpd::{Request, RequestCtx};
use elysiandb::security::{self, BasicUser, Role};
use elysiandb::storage;

use crate::hook::{Setup, obj, s, setup_with, write};

const UNREADABLE: &str = "Error processing request";
const UNWRITTEN: &str = r#"{"error":"Error processing request"}"#;
const FORBIDDEN: &str = r#"{"error":"forbidden"}"#;
const TEXT: &str = "text/plain; charset=utf-8";
const JSON: &str = "application/json";

const READS: [(&str, &str, &str); 7] = [
    ("GET", "/api/note", ""),
    ("GET", "/api/note/n1", ""),
    ("GET", "/api/note/n1/exists", ""),
    ("GET", "/api/note/count", ""),
    ("GET", "/api/note?countOnly=true", ""),
    ("POST", "/api/query", r#"{"entity":"note"}"#),
    (
        "POST",
        "/api/query",
        r#"{"entity":"note","countOnly":true}"#,
    ),
];

fn store() -> Setup {
    let setup = setup_with(|cfg| {
        cfg.security.authentication.enabled = true;
        cfg.security.authentication.mode = "user".to_string();
        cfg.api.cache.enabled = false;
    });
    hook::init_hooks();

    setup
}

struct Answer {
    status: u16,
    kind: String,
    cache: String,
    body: String,
}

struct Client(String);

impl Client {
    fn call(&self, method: &str, path: &str, body: &str) -> Answer {
        let mut req = Request::new();
        req.header
            .set_cookie(security::SESSION_COOKIE_NAME, &self.0);
        req.header.set_method(method);
        req.set_request_uri(path);
        if !body.is_empty() {
            req.header.set_content_type(JSON);
            req.set_body(body.as_bytes());
        }
        let mut ctx = RequestCtx::new();
        ctx.init(&req, None);
        boot::new_http_handler(boot::new_router())(&mut ctx);

        Answer {
            status: ctx.response.status_code(),
            kind: String::from_utf8_lossy(ctx.response.header.content_type()).into_owned(),
            cache: String::from_utf8_lossy(ctx.response.header.peek("X-Elysian-Cache"))
                .into_owned(),
            body: String::from_utf8_lossy(ctx.response.body()).into_owned(),
        }
    }

    fn begin(&self) -> String {
        let answer = self.call("POST", "/api/tx/begin", "");
        assert_eq!(answer.status, 200, "{}", answer.body);
        let id = answer.body.split('"').nth(3).unwrap_or_default();

        format!("/api/tx/{id}/entity/note")
    }

    fn is_refused_a_read(&self, method: &str, path: &str, body: &str) {
        let answer = self.call(method, path, body);
        assert_eq!(
            answer.status, 500,
            "{method} {path} {body}: {}",
            answer.body
        );
        assert_eq!(answer.body, UNREADABLE, "{method} {path} {body}");
        assert_eq!(answer.kind, TEXT, "{method} {path} {body}");
    }

    fn is_refused_a_write(&self, method: &str, path: &str, body: &str) {
        let answer = self.call(method, path, body);
        assert_eq!(
            answer.status, 500,
            "{method} {path} {body}: {}",
            answer.body
        );
        assert_eq!(answer.body, UNWRITTEN, "{method} {path} {body}");
        assert_eq!(answer.kind, JSON, "{method} {path} {body}");
    }

    fn gets(&self, status: u16, method: &str, path: &str, body: &str) -> String {
        let answer = self.call(method, path, body);
        assert_eq!(
            answer.status, status,
            "{method} {path} {body}: {}",
            answer.body
        );

        answer.body
    }
}

fn user(name: &str, role: Role) -> Client {
    security::create_basic_user(&BasicUser {
        username: name.as_bytes().to_vec(),
        password: format!("{name}-password").into_bytes(),
        role: role.clone(),
    })
    .unwrap_or_else(|_| panic!("the user {name} was not created"));
    let session = security::create_session(name.as_bytes(), role, Duration::from_secs(3600))
        .unwrap_or_else(|_| panic!("no session for {name}"));

    Client(session.id)
}

fn rights(name: &str, entity: &str, granted: &[Permission]) {
    let mut rights = acl::Acl {
        username: name.as_bytes().to_vec(),
        entity: entity.as_bytes().to_vec(),
        permissions: acl::new_permissions(),
    };
    for &right in granted {
        rights.grant(right);
    }
    api::write_entity(acl::ACL_ENTITY.as_bytes(), &mut rights.to_data_map());
}

fn put(entity: &str, id: &str, bytes: &[u8], indexed: bool) {
    let engine = storage::engine().expect("the storage engine is not open");
    let doc = indexed.then(|| obj(vec![("id", s(id))]));
    engine
        .update(|tx| {
            tx.put_bytes(
                entity.as_bytes(),
                id.as_bytes(),
                bytes.to_vec(),
                doc.clone(),
            )
        })
        .unwrap_or_else(|err| panic!("cannot write raw bytes: {err}"));
}

fn right_id(name: &str, entity: &str) -> String {
    format!("{name}::{entity}")
}

fn damage_right(name: &str, entity: &str) {
    put(acl::ACL_ENTITY, &right_id(name, entity), b"{broken", false);
}

fn null_right(name: &str, entity: &str) {
    put(acl::ACL_ENTITY, &right_id(name, entity), b"null", false);
}

fn damage_note(id: &str) {
    put("note", id, b"{broken", true);
}

fn stored(entity: &str, id: &str) -> Option<Vec<u8>> {
    api::read_entity_bytes_by_id(entity.as_bytes(), id.as_bytes()).map(|b| b.to_vec())
}

fn note(id: &str, owner: &str) {
    write(
        "note",
        obj(vec![
            ("id", s(id)),
            ("title", s("kept")),
            (acl::USERNAME_FIELD, s(owner)),
        ]),
    );
}

#[test]
fn a_new_type_needs_a_readable_right() {
    let _setup = store();
    let boss = user("boss", Role::admin());
    rights("boss", "fresh", &Permission::ALL);
    damage_right("boss", "fresh");

    boss.is_refused_a_write("POST", "/api/fresh", r#"{"title":"x"}"#);
    boss.is_refused_a_write("POST", "/api/fresh", r#"[{"title":"x"}]"#);
    assert!(!api::entity_type_exists(b"fresh"));
}

#[test]
fn every_route_needs_a_readable_right() {
    let _setup = store();
    let bob = user("bob", Role::user());
    rights("bob", "note", &Permission::ALL);
    note("n1", "bob");
    let tx = bob.begin();
    damage_right("bob", "note");
    let before = stored("note", "n1");

    for (method, path, body) in READS {
        bob.is_refused_a_read(method, path, body);
    }
    for (method, path, body) in [
        ("POST", "/api/note".to_string(), r#"{"title":"x"}"#),
        ("POST", "/api/note".to_string(), r#"[{"title":"x"}]"#),
        ("PUT", "/api/note/n1".to_string(), r#"{"title":"x"}"#),
        (
            "PUT",
            "/api/note".to_string(),
            r#"[{"id":"n1","title":"x"}]"#,
        ),
        ("DELETE", "/api/note/n1".to_string(), ""),
        ("POST", tx.clone(), r#"{"title":"x"}"#),
        ("PUT", format!("{tx}/n1"), r#"{"title":"x"}"#),
        ("DELETE", format!("{tx}/n1"), ""),
    ] {
        bob.is_refused_a_write(method, &path, body);
    }
    assert_eq!(stored("note", "n1"), before);
    assert_eq!(api::entity_ids(b"note"), [b"n1".to_vec()]);
}

#[test]
fn a_damaged_right_is_replaced() {
    let _setup = store();
    let boss = user("boss", Role::admin());
    let bob = user("bob", Role::user());
    rights("bob", "note", &Permission::ALL);
    note("n1", "bob");
    damage_right("bob", "note");

    boss.is_refused_a_read("GET", "/api/acl/bob/note", "");
    boss.is_refused_a_read("GET", "/api/acl/bob", "");
    boss.gets(
        200,
        "PUT",
        "/api/acl/bob/note",
        r#"{"permissions":{"read":true}}"#,
    );

    let replaced = acl::get_acl_entity_for_username(b"note", b"bob")
        .unwrap()
        .expect("the right was not written");
    let mut only_read = acl::new_permissions();
    only_read[Permission::Read as usize] = true;
    assert_eq!(replaced.permissions, only_read);
    bob.gets(200, "GET", "/api/note/n1", "");
    bob.gets(403, "POST", "/api/note", r#"{"title":"x"}"#);
}

#[test]
fn a_damaged_right_is_replaced_for_an_encoded_name() {
    let _setup = store();
    let boss = user("boss", Role::admin());
    user("a@b", Role::user());
    rights("a@b", "note", &Permission::ALL);
    note("n1", "a@b");
    damage_right("a@b", "note");

    boss.gets(
        200,
        "PUT",
        "/api/acl/a%40b/note",
        r#"{"permissions":{"read":true}}"#,
    );

    let replaced = acl::get_acl_entity_for_username(b"note", b"a@b")
        .unwrap()
        .expect("the right was not written");
    let mut only_read = acl::new_permissions();
    only_read[Permission::Read as usize] = true;
    assert_eq!(replaced.permissions, only_read);

    damage_right("a@b", "note");
    boss.gets(200, "PUT", "/api/acl/a%40b/note/default", "");
    let restored = acl::get_acl_entity_for_username(b"note", b"a@b")
        .unwrap()
        .expect("the default right was not written");
    assert_eq!(
        restored.permissions,
        acl::default_permissions_for_role(&Role::user())
    );
}

#[test]
fn defaults_do_not_replace_a_damaged_right() {
    let _setup = store();
    let boss = user("boss", Role::admin());
    let bob = user("bob", Role::user());
    rights("bob", "note", &Permission::ALL);
    note("n1", "bob");
    damage_right("bob", "note");

    acl::init_acl().unwrap_or_else(|err| panic!("the rights were not completed: {err}"));
    assert_eq!(
        stored(acl::ACL_ENTITY, "bob::note"),
        Some(b"{broken".to_vec())
    );

    boss.gets(200, "PUT", "/api/acl/bob/note/default", "");
    bob.gets(200, "GET", "/api/note/n1", "");
    bob.gets(403, "POST", "/api/note", r#"{"title":"x"}"#);
}

#[test]
fn a_stored_null_right_grants_nothing() {
    let _setup = store();
    let boss = user("boss", Role::admin());
    let bob = user("bob", Role::user());
    rights("bob", "note", &Permission::ALL);
    note("n1", "bob");
    null_right("bob", "note");
    null_right("boss", "fresh");

    assert_eq!(bob.gets(200, "GET", "/api/note", ""), "[]");
    bob.gets(403, "GET", "/api/note/n1", "");
    bob.gets(403, "POST", "/api/note", r#"{"title":"x"}"#);
    boss.gets(403, "POST", "/api/fresh", r#"{"title":"x"}"#);
    assert!(!api::entity_type_exists(b"fresh"));

    acl::init_acl().unwrap_or_else(|err| panic!("the rights were not completed: {err}"));
    assert_eq!(stored(acl::ACL_ENTITY, "bob::note"), Some(b"null".to_vec()));
    let shown = boss.gets(200, "GET", "/api/acl/bob/note", "");
    assert!(shown.contains(r#""read":false"#), "{shown}");

    boss.gets(
        200,
        "PUT",
        "/api/acl/bob/note",
        r#"{"permissions":{"read":true}}"#,
    );
    bob.gets(200, "GET", "/api/note/n1", "");
}

#[test]
fn owned_documents_are_read() {
    let _setup = store();
    let owner = user("owner", Role::user());
    rights("owner", "note", &[Permission::OwningRead]);
    note("n1", "owner");
    note("n2", "owner");
    damage_note("n1");

    for (method, path, body) in READS {
        owner.is_refused_a_read(method, path, body);
    }
}

#[test]
fn without_permission_nothing_is_read() {
    let _setup = store();
    let stranger = user("stranger", Role::user());
    rights("stranger", "note", &[]);
    note("n1", "owner");
    note("n2", "owner");
    let mut filtering = Hook {
        name: "on note".to_string(),
        script: "function preRead(ctx) {}".to_string(),
        entity: "note".to_string(),
        event: "pre_read".to_string(),
        language: "javascript".to_string(),
        enabled: true,
        ..Hook::default()
    };
    let calls = [
        ("GET", "/api/note", ""),
        ("GET", "/api/note?filter[title][eq]=kept", ""),
        ("GET", "/api/note?search=kept", ""),
        ("GET", "/api/note?fields=title", ""),
        ("GET", "/api/note?countOnly=true&filter[title][eq]=kept", ""),
        ("GET", "/api/note/count", ""),
        (
            "POST",
            "/api/query",
            r#"{"entity":"note","filters":{"and":[{"title":{"eq":"kept"}}]}}"#,
        ),
    ];
    let answers = || {
        calls.map(|(method, path, body)| {
            let answer = stranger.call(method, path, body);
            (answer.status, answer.kind, answer.cache, answer.body)
        })
    };

    for hooked in [false, true] {
        if hooked {
            hook::create_hook(&mut filtering)
                .unwrap_or_else(|err| panic!("the hook was not created: {err:?}"));
        }
        note("n2", "owner");
        let healthy = answers();
        assert!(healthy.iter().all(|a| a.0 == 200), "{healthy:?}");

        damage_note("n2");
        assert_eq!(answers(), healthy);
    }
}

#[test]
fn a_refusal_does_not_depend_on_the_document() {
    let _setup = store();
    let stranger = user("stranger", Role::user());
    let owner = user("owner", Role::user());
    rights("stranger", "note", &[]);
    rights(
        "owner",
        "note",
        &[
            Permission::Create,
            Permission::OwningRead,
            Permission::OwningUpdate,
            Permission::OwningDelete,
        ],
    );
    note("n1", "owner");
    let strangers = stranger.begin();
    let owners = owner.begin();
    let refused = || {
        [
            ("GET", "/api/note/n1".to_string(), ""),
            ("GET", "/api/note/n1/exists".to_string(), ""),
            ("PUT", "/api/note/n1".to_string(), r#"{"title":"x"}"#),
            (
                "PUT",
                "/api/note".to_string(),
                r#"[{"id":"n1","title":"x"}]"#,
            ),
            ("DELETE", "/api/note/n1".to_string(), ""),
            ("PUT", format!("{strangers}/n1"), r#"{"title":"x"}"#),
            ("DELETE", format!("{strangers}/n1"), ""),
        ]
        .map(|(method, path, body)| {
            let answer = stranger.call(method, &path, body);
            assert_eq!(answer.status, 403, "{method} {path}: {}", answer.body);
            answer.body
        })
    };
    let healthy = refused();

    damage_note("n1");
    let before = stored("note", "n1");
    assert_eq!(refused(), healthy);

    owner.is_refused_a_read("GET", "/api/note/n1", "");
    owner.is_refused_a_read("GET", "/api/note/n1/exists", "");
    for (method, path, body) in [
        (
            "POST",
            "/api/note".to_string(),
            r#"{"id":"n1","title":"x"}"#,
        ),
        ("PUT", "/api/note/n1".to_string(), r#"{"title":"x"}"#),
        (
            "PUT",
            "/api/note".to_string(),
            r#"[{"id":"n1","title":"x"}]"#,
        ),
        ("DELETE", "/api/note/n1".to_string(), ""),
        ("PUT", format!("{owners}/n1"), r#"{"title":"x"}"#),
        ("DELETE", format!("{owners}/n1"), ""),
    ] {
        owner.is_refused_a_write(method, &path, body);
    }
    let given_away = format!(r#"{{"{}":"stranger"}}"#, acl::USERNAME_FIELD);
    assert_eq!(
        owner.gets(403, "PUT", "/api/note/n1", &given_away),
        FORBIDDEN
    );
    assert_eq!(stored("note", "n1"), before);
}

#[test]
fn a_nested_document_keeps_its_own_refusal() {
    let _setup = store();
    let writer = user("writer", Role::user());
    rights("writer", "note", &Permission::ALL);
    note("n1", "writer");
    let linking = writer.begin();
    let link = r#"{"author":{"@entity":"author","id":"a1"}}"#;
    let linked = r#"[{"id":"n1","author":{"@entity":"author","id":"a1"}}]"#;
    for (path, body) in [
        ("/api/note/n1".to_string(), link),
        ("/api/note".to_string(), linked),
        (format!("{linking}/n1"), link),
    ] {
        writer.gets(200, "PUT", &path, body);
    }
    let writers = writer.begin();
    let single = r#"{"author":{"@entity":"author","id":"a1","name":"x"}}"#;
    let list = r#"[{"id":"n1","author":{"@entity":"author","id":"a1","name":"x"}}]"#;
    let refused = || {
        [
            ("/api/note/n1".to_string(), single),
            ("/api/note".to_string(), list),
            (format!("{writers}/n1"), single),
        ]
        .map(|(path, body)| writer.gets(403, "PUT", &path, body))
    };
    let healthy = refused();

    damage_note("n1");
    let before = stored("note", "n1");
    assert_eq!(refused(), healthy);
    assert_eq!(stored("note", "n1"), before);
}

#[test]
fn a_damaged_account_does_not_empty_the_account_list() {
    let _setup = store();
    let boss = user("boss", Role::admin());
    user("lost", Role::user());
    put(security::USER_ENTITY, "lost", b"{broken", false);

    let body = boss.gets(200, "GET", "/api/security/user", "");

    assert!(body.contains(r#""username":"boss""#), "{body}");
    assert!(!body.contains("lost"), "{body}");
}

#[test]
fn a_full_right_repairs_a_damaged_document() {
    let _setup = store();
    let bob = user("bob", Role::user());
    rights("bob", "note", &Permission::ALL);
    note("n1", "bob");
    note("n2", "bob");
    damage_note("n1");
    damage_note("n2");

    bob.is_refused_a_write("PUT", "/api/note/n1", r#"{"title":"x"}"#);
    bob.is_refused_a_write(
        "PUT",
        "/api/note",
        r#"[{"id":"absent","title":"x"},{"id":"n1","title":"x"}]"#,
    );
    bob.gets(200, "POST", "/api/note", r#"{"id":"n1","title":"x"}"#);
    bob.gets(200, "GET", "/api/note/n1", "");
    bob.gets(204, "DELETE", "/api/note/n2", "");
    bob.gets(404, "GET", "/api/note/n2", "");
}

#[test]
fn a_script_query_needs_a_readable_right() {
    let _setup = store();
    let bob = user("bob", Role::user());
    rights("bob", "note", &Permission::ALL);
    rights("bob", "purchase", &Permission::ALL);
    note("n1", "bob");
    write("purchase", obj(vec![("id", s("p1"))]));
    let mut counting = Hook {
        name: "on note".to_string(),
        script:
            r#"function postRead(ctx) { ctx.entity.bought = ctx.query("purchase", {}).length }"#
                .to_string(),
        entity: "note".to_string(),
        event: "post_read".to_string(),
        language: "javascript".to_string(),
        enabled: true,
        ..Hook::default()
    };
    hook::create_hook(&mut counting)
        .unwrap_or_else(|err| panic!("the hook was not created: {err:?}"));
    damage_right("bob", "purchase");

    bob.is_refused_a_read("GET", "/api/note/n1", "");
    bob.is_refused_a_read("GET", "/api/note", "");
}

use std::time::Duration;

use elysiandb::acl::{self, Acl, Permission};
use elysiandb::api;
use elysiandb::boot;
use elysiandb::cache;
use elysiandb::configuration::Config;
use elysiandb::gocompat::base64::STD_ENCODING;
use elysiandb::gocompat::json::{self, Map, Value};
use elysiandb::gocompat::time::Duration as GoDuration;
use elysiandb::httpd::{Handler, Request, RequestCtx};
use elysiandb::security::{self, BasicUser, Role};

const HOUR: Duration = Duration::from_secs(3600);
const TOKEN: &str = "transactions-test-token";
const UNKNOWN_TX: &str = "0123456789abcdef0123456789abcdef";
const NOT_FOUND: &str = r#"{"error":"transaction not found"}"#;

#[derive(Clone, Copy)]
enum Who {
    Session(&'static str),
    Admin,
    Basic(&'static str),
    Bearer,
    Nobody,
}

struct Reply {
    status: u16,
    body: String,
    cache: String,
}

impl Reply {
    fn answer(&self) -> (u16, String) {
        (self.status, self.body.clone())
    }
}

fn configure(mode: &str) -> impl FnOnce(&mut Config) {
    let mode = mode.to_string();
    move |cfg: &mut Config| {
        cfg.api.hooks.enabled = false;
        cfg.api.schema.enabled = false;
        cfg.api.cache.enabled = false;
        cfg.security.authentication.enabled = !mode.is_empty();
        cfg.security.authentication.mode = mode;
        cfg.security.authentication.token = TOKEN.to_string();
    }
}

fn ensure_user(username: &str, role: Role) {
    if !security::basic_user_exists(username.as_bytes()) {
        let _ = security::create_basic_user(&BasicUser {
            username: username.as_bytes().to_vec(),
            password: format!("{username}-password").into_bytes(),
            role,
        });
    }
}

fn grant(username: &str, permissions: &[Permission]) {
    let role = if username == security::DEFAULT_ADMIN_USERNAME {
        Role::admin()
    } else {
        Role::user()
    };
    ensure_user(username, role);

    let mut perms = acl::new_permissions();
    for p in permissions {
        perms[*p as usize] = true;
    }
    let a = Acl {
        username: username.as_bytes().to_vec(),
        entity: b"notes".to_vec(),
        permissions: perms,
    };
    api::write_entity(acl::ACL_ENTITY.as_bytes(), &mut a.to_data_map());
}

fn store_note(id: &str, title: &str, owner: &str) {
    let mut doc = Map::from([
        ("id".to_string(), Value::String(id.to_string())),
        ("title".to_string(), Value::String(title.to_string())),
    ]);
    if !owner.is_empty() {
        doc.insert(
            acl::USERNAME_FIELD.to_string(),
            Value::String(owner.to_string()),
        );
    }
    api::write_entity(b"notes", &mut doc);
}

fn title_of(id: &str) -> Option<String> {
    let doc = api::read_entity_by_id(b"notes", id.as_bytes())?;
    match doc.get("title") {
        Some(Value::String(s)) => Some(s.clone()),
        _ => None,
    }
}

fn send(h: &Handler, who: Who, method: &str, path: &str, body: &str) -> Reply {
    let mut req = Request::new();
    req.header.set_method(method);
    req.set_request_uri(path);
    req.header.set_content_type("application/json");
    if !body.is_empty() {
        req.set_body(body.as_bytes());
    }
    match who {
        Who::Session(name) => {
            ensure_user(name, Role::user());
            let s =
                security::create_session(name.as_bytes(), Role::user(), HOUR).unwrap_or_default();
            req.header.set_cookie(security::SESSION_COOKIE_NAME, &s.id);
        }
        Who::Admin => {
            let name = security::DEFAULT_ADMIN_USERNAME;
            ensure_user(name, Role::admin());
            let s =
                security::create_session(name.as_bytes(), Role::admin(), HOUR).unwrap_or_default();
            req.header.set_cookie(security::SESSION_COOKIE_NAME, &s.id);
        }
        Who::Basic(name) => {
            ensure_user(name, Role::user());
            let credentials = format!("{name}:{name}-password");
            req.header.set(
                "Authorization",
                format!(
                    "Basic {}",
                    STD_ENCODING.encode_to_string(credentials.as_bytes())
                ),
            );
        }
        Who::Bearer => req.header.set("Authorization", format!("Bearer {TOKEN}")),
        Who::Nobody => {}
    }

    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    h(&mut ctx);

    Reply {
        status: ctx.response.status_code(),
        body: String::from_utf8_lossy(ctx.response.body()).into_owned(),
        cache: String::from_utf8_lossy(ctx.response.header.peek("X-Elysian-Cache")).into_owned(),
    }
}

fn begin(h: &Handler, who: Who) -> String {
    let reply = send(h, who, "POST", "/api/tx/begin", "");
    assert_eq!(reply.status, 200, "{}", reply.body);

    let id = reply
        .body
        .strip_prefix(r#"{"transaction_id":""#)
        .and_then(|rest| rest.strip_suffix(r#""}"#))
        .unwrap_or_default()
        .to_string();
    assert!(
        id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "unexpected begin answer {}",
        reply.body
    );
    let decoded = json::unmarshal_value(reply.body.as_bytes()).unwrap_or(Value::Null);
    assert!(matches!(decoded, Value::Object(_)), "{}", reply.body);

    id
}

fn routes(tx: &str) -> [(&'static str, String, &'static str); 5] {
    [
        (
            "POST",
            format!("/api/tx/{tx}/entity/notes"),
            r#"{"id":"n9","title":"other"}"#,
        ),
        (
            "PUT",
            format!("/api/tx/{tx}/entity/notes/nb"),
            r#"{"title":"other"}"#,
        ),
        ("DELETE", format!("/api/tx/{tx}/entity/notes/nb"), ""),
        ("POST", format!("/api/tx/{tx}/commit"), ""),
        ("POST", format!("/api/tx/{tx}/rollback"), ""),
    ]
}

fn expect_unknown_answers(h: &Handler, other: Who, tx: &str) {
    let mine = routes(tx);
    let unknown = routes(UNKNOWN_TX);
    for (i, ((method, path, body), (_, unknown_path, _))) in
        mine.iter().zip(unknown.iter()).enumerate()
    {
        let got = send(h, other, method, path, body).answer();
        let want = send(h, other, method, unknown_path, body).answer();
        assert_eq!(got, want, "{method} {path}");
        let expected = if i == 4 {
            (200, String::new())
        } else {
            (400, NOT_FOUND.to_string())
        };
        assert_eq!(got, expected, "{method} {path}");
    }
}

fn expect_opener_commit(h: &Handler, opener: Who, tx: &str) {
    let reply = send(h, opener, "POST", &format!("/api/tx/{tx}/commit"), "");
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(title_of("n1").as_deref(), Some("opener"));
    assert_eq!(title_of("n9"), None);
    assert_eq!(title_of("nb").as_deref(), Some("bob"));
}

fn opener_writes(h: &Handler, opener: Who) -> String {
    let tx = begin(h, opener);
    let reply = send(
        h,
        opener,
        "POST",
        &format!("/api/tx/{tx}/entity/notes"),
        r#"{"id":"n1","title":"opener"}"#,
    );
    assert_eq!(reply.status, 200, "{}", reply.body);

    tx
}

#[test]
fn test_a_transaction_belongs_to_the_user_who_opened_it() {
    let _setup = crate::hook::setup_with(configure("user"));
    let h = boot::new_http_handler(boot::new_router());
    let all = [
        Permission::Create,
        Permission::OwningUpdate,
        Permission::OwningDelete,
    ];
    grant("alice", &all);
    grant("bob", &all);
    store_note("nb", "bob", "bob");

    let tx = opener_writes(&h, Who::Session("alice"));
    expect_unknown_answers(&h, Who::Session("bob"), &tx);
    expect_opener_commit(&h, Who::Session("alice"), &tx);
}

#[test]
fn test_an_admin_gets_the_unknown_answer_on_another_users_transaction() {
    let _setup = crate::hook::setup_with(configure("user"));
    let h = boot::new_http_handler(boot::new_router());
    grant("alice", &[Permission::Create]);
    grant(
        security::DEFAULT_ADMIN_USERNAME,
        &[Permission::Create, Permission::Update, Permission::Delete],
    );
    store_note("nb", "bob", "bob");

    let tx = opener_writes(&h, Who::Session("alice"));
    expect_unknown_answers(&h, Who::Admin, &tx);
    expect_opener_commit(&h, Who::Session("alice"), &tx);
}

#[test]
fn test_a_basic_transaction_belongs_to_the_basic_user_who_opened_it() {
    let _setup = crate::hook::setup_with(configure("basic"));
    let h = boot::new_http_handler(boot::new_router());
    store_note("nb", "bob", "");

    let tx = opener_writes(&h, Who::Basic("alice"));
    expect_unknown_answers(&h, Who::Basic("bob"), &tx);
    expect_opener_commit(&h, Who::Basic("alice"), &tx);
}

#[test]
fn test_a_refused_commit_keeps_the_cache() {
    let _setup = crate::hook::setup_with(|cfg| {
        configure("basic")(cfg);
        cfg.api.cache.enabled = true;
    });
    cache::init_cache(GoDuration(30 * GoDuration::SECOND.0));
    let h = boot::new_http_handler(boot::new_router());
    store_note("n1", "v1", "");

    let read = || send(&h, Who::Basic("alice"), "GET", "/api/notes/n1", "");
    assert_eq!(read().cache, "MISS");
    assert_eq!(read().cache, "HIT");

    let tx = begin(&h, Who::Basic("alice"));
    let reply = send(
        &h,
        Who::Basic("alice"),
        "PUT",
        &format!("/api/tx/{tx}/entity/notes/n1"),
        r#"{"title":"v2"}"#,
    );
    assert_eq!(reply.status, 200, "{}", reply.body);

    let refused = send(
        &h,
        Who::Basic("bob"),
        "POST",
        &format!("/api/tx/{tx}/commit"),
        "",
    );
    assert_eq!(refused.answer(), (400, NOT_FOUND.to_string()));
    assert_eq!(read().cache, "HIT");

    let reply = send(
        &h,
        Who::Basic("alice"),
        "POST",
        &format!("/api/tx/{tx}/commit"),
        "",
    );
    assert_eq!(reply.status, 200, "{}", reply.body);
    let after = read();
    assert_eq!(after.cache, "MISS");
    assert!(after.body.contains(r#""title":"v2""#), "{}", after.body);
}

#[test]
fn test_the_transaction_flow_works_in_every_authentication_mode() {
    for (mode, who) in [
        ("user", Who::Session("alice")),
        ("user", Who::Admin),
        ("basic", Who::Basic("alice")),
        ("token", Who::Bearer),
        ("", Who::Nobody),
    ] {
        let _setup = crate::hook::setup_with(configure(mode));
        let h = boot::new_http_handler(boot::new_router());
        grant("alice", &[Permission::Create]);
        grant(security::DEFAULT_ADMIN_USERNAME, &[Permission::Create]);

        let tx = opener_writes(&h, who);
        let reply = send(&h, who, "POST", &format!("/api/tx/{tx}/commit"), "");
        assert_eq!(reply.status, 200, "{mode}: {}", reply.body);
        assert_eq!(title_of("n1").as_deref(), Some("opener"), "{mode}");

        let tx = begin(&h, who);
        let reply = send(
            &h,
            who,
            "POST",
            &format!("/api/tx/{tx}/entity/notes"),
            r#"{"id":"n2","title":"rolled back"}"#,
        );
        assert_eq!(reply.status, 200, "{mode}: {}", reply.body);
        let reply = send(&h, who, "POST", &format!("/api/tx/{tx}/rollback"), "");
        assert_eq!(reply.status, 200, "{mode}: {}", reply.body);
        let reply = send(&h, who, "POST", &format!("/api/tx/{tx}/commit"), "");
        assert_eq!(reply.answer(), (400, NOT_FOUND.to_string()), "{mode}");
        assert_eq!(title_of("n2"), None, "{mode}");

        if matches!(who, Who::Session(_)) {
            let tx = begin(&h, who);
            let reply = send(
                &h,
                Who::Session("alice"),
                "POST",
                &format!("/api/tx/{tx}/entity/notes"),
                r#"{"id":"n3","title":"another session"}"#,
            );
            assert_eq!(reply.status, 200, "{}", reply.body);
            let reply = send(
                &h,
                Who::Session("alice"),
                "POST",
                &format!("/api/tx/{tx}/commit"),
                "",
            );
            assert_eq!(reply.status, 200, "{}", reply.body);
            assert_eq!(title_of("n3").as_deref(), Some("another session"));
        }
    }
}

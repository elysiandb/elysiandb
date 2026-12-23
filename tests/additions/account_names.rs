use std::io;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use elysiandb::acl::{self, Permission};
use elysiandb::boot;
use elysiandb::httpd::{Request, RequestCtx};
use elysiandb::log;
use elysiandb::security::{self, Role, SecurityError};
use elysiandb::sync::Mutex;

use crate::together::{
    Store, accepts, add_account, answer, interleave, request, role_of, session_is_accepted, setup,
    store_document, stored_document,
};

const PASSWORD: &str = "password-one";
const NEXT_PASSWORD: &str = "password-two";
const HOUR: Duration = Duration::from_secs(3600);
const AT: &str = "a\x40b";
const PERCENT_AT: &str = "a%40b";
const CONFLICT: &str =
    r#"{"error":"an account is named exactly \"a%40b\": write % as %25 in the path to select it"}"#;

fn session(name: &str, role: Role) -> String {
    security::create_session(name.as_bytes(), role, HOUR)
        .expect("session")
        .id
}

fn served(method: &str, uri: &str, body: &str, id: &str) -> RequestCtx {
    let handler = boot::new_http_handler(boot::new_router());
    let mut ctx = request(method, uri, body, id);
    handler(&mut ctx);
    ctx
}

fn answered(method: &str, uri: &str, body: &str, id: &str) -> (u16, String) {
    let got = answer(served(method, uri, body, id));
    (got.status, got.body)
}

fn account_routes(name: &str) -> [(&'static str, String, &'static str); 8] {
    let user = format!("/api/security/user/{name}");
    let rights = format!("/api/acl/{name}");
    [
        ("GET", user.clone(), ""),
        (
            "PUT",
            format!("{user}/password"),
            r#"{"password":"password-two"}"#,
        ),
        ("PUT", format!("{user}/role"), r#"{"role":"admin"}"#),
        ("GET", rights.clone(), ""),
        ("GET", format!("{rights}/book"), ""),
        (
            "PUT",
            format!("{rights}/book"),
            r#"{"permissions":{"read":true}}"#,
        ),
        ("PUT", format!("{rights}/book/default"), ""),
        ("DELETE", user, ""),
    ]
}

fn encoded(name: &str) -> String {
    name.bytes()
        .map(|b| match b {
            b'-' | b'.' | b'_' | b'~' => char::from(b).to_string(),
            b if b.is_ascii_alphanumeric() => char::from(b).to_string(),
            b => format!("%{b:02X}"),
        })
        .collect()
}

fn with_books(names: &[&str]) -> (Store, String) {
    let store = setup();
    let admin = session("admin", Role::admin());
    let (status, body) = answered("POST", "/api/book", r#"{"id":"b1"}"#, &admin);
    assert_eq!(status, 200, "{body}");
    for name in names {
        add_account(name, PASSWORD, Role::user());
    }
    acl::init_acl().expect("rights");
    (store, admin)
}

fn may_read(name: &str) -> Option<bool> {
    acl::get_acl_entity_for_username(b"book", name.as_bytes())
        .unwrap()
        .map(|a| a.can(Permission::Read))
}

fn let_read(name: &str) {
    let mut permissions = acl::new_permissions();
    permissions[Permission::Read as usize] = true;
    acl::update_acl_entity_for_username(b"book", name.as_bytes(), permissions).expect("rights");
}

fn state_of(name: &str) -> (Option<String>, bool, Option<bool>) {
    (role_of(name), accepts(name, PASSWORD), may_read(name))
}

fn untouched() -> (Option<String>, bool, Option<bool>) {
    (Some("user".to_string()), true, Some(false))
}

fn assert_every_route_selects(name: &str, sent: &str, admin: &str) {
    let routes = account_routes(sent);
    let shown = name.replace('&', r"\u0026");
    let ok = |i: usize| {
        let (method, uri, body) = &routes[i];
        let (status, got) = answered(method, uri, body, admin);
        assert_eq!(status, 200, "{method} {uri}: {got}");
        got
    };

    assert_eq!(
        ok(0),
        format!(r#"{{"username":"{shown}","role":"user"}}"#),
        "{name}"
    );

    ok(1);
    assert!(accepts(name, NEXT_PASSWORD), "{name}");
    ok(2);
    assert_eq!(role_of(name).as_deref(), Some("admin"), "{name}");

    for i in [3, 4] {
        let got = ok(i);
        assert!(
            got.contains(&format!(r#""username":"{shown}""#)),
            "{name}: {got}"
        );
    }

    ok(5);
    assert_eq!(may_read(name), Some(true), "{name}");
    ok(6);
    assert_eq!(
        may_read(name),
        Some(true),
        "{name}: the default of an admin"
    );

    ok(7);
    assert_eq!(role_of(name), None, "{name}");
    assert_eq!(may_read(name), None, "{name}");
    assert_eq!(state_of("bob"), untouched(), "{name}");
}

fn assert_refused_without_any_change(sent: &str, accounts: &[&str], admin: &str) {
    for (method, uri, body) in account_routes(sent) {
        let got = answered(method, &uri, body, admin);

        assert_eq!(got.0, 409, "{method} {uri}: {}", got.1);
        for name in accounts {
            assert_eq!(state_of(name), untouched(), "{method} {uri}: {name}");
        }
    }
}

#[test]
fn test_a_number_sign_name_and_its_encoded_spelling_are_never_taken_for_each_other() {
    let _s = crate::serial();
    let accounts = ["bob", "bob#1", "bob%231"];
    let (_store, admin) = with_books(&accounts);

    assert_refused_without_any_change("bob%231", &accounts, &admin);

    assert_every_route_selects("bob%231", "bob%25231", &admin);
    assert_eq!(state_of("bob#1"), untouched());
}

#[test]
fn test_an_account_named_bob_percent_23_is_the_only_one_its_addresses_reach() {
    let _s = crate::serial();
    for others in [&[][..], &["bob#"][..]] {
        let mut accounts = vec!["bob", "bob%23"];
        accounts.extend(others);
        let (_store, admin) = with_books(&accounts);

        assert_refused_without_any_change("bob%23", &accounts, &admin);

        assert_every_route_selects("bob%23", "bob%2523", &admin);
        for name in others {
            assert_eq!(state_of(name), untouched(), "{name}");
        }
    }
}

#[test]
fn test_every_account_route_selects_the_account_its_address_spells() {
    let _s = crate::serial();
    let names = [
        "bob#1",
        "bob?x",
        "caf\u{e9}",
        "j\u{e9}r\u{f4}me",
        "a%20b",
        "50%",
        "bob+1",
        AT,
        "a:b",
        "a::b",
    ];
    let mut accounts = vec!["bob"];
    accounts.extend(names);
    let (_store, admin) = with_books(&accounts);

    for name in names {
        assert_every_route_selects(name, &encoded(name), &admin);
    }
}

#[test]
fn test_a_character_sent_as_it_is_selects_the_account_it_names() {
    let _s = crate::serial();
    let names: Vec<String> = "-_.!~*'()$&,;="
        .chars()
        .map(|c| format!("bob{c}x"))
        .collect();
    let mut accounts = vec!["bob"];
    accounts.extend(names.iter().map(String::as_str));
    let (_store, admin) = with_books(&accounts);

    for name in &names {
        assert_every_route_selects(name, name, &admin);
    }
}

#[test]
fn test_dots_and_encoded_slashes_stay_inside_the_name() {
    let _s = crate::serial();
    let (_store, admin) = with_books(&["bob"]);

    for sent in [
        "..",
        "%2E%2E",
        "%2F",
        "..%2Fbob",
        "%2E%2E%2Fbob",
        "bob%2F..",
    ] {
        for method in ["GET", "DELETE"] {
            let uri = format!("/api/security/user/{sent}");
            let got = answered(method, &uri, "", &admin);

            assert_eq!(
                got,
                (404, format!(r#"{{"error":"user '{sent}' not found"}}"#)),
                "{method} {uri}"
            );
        }
        assert_eq!(state_of("bob"), untouched(), "{sent}");
        assert!(role_of("admin").is_some(), "{sent}");
    }
}

#[test]
fn test_a_name_with_a_space_is_refused_at_creation() {
    let _s = crate::serial();
    let (_store, admin) = with_books(&[]);
    let body = format!(r#"{{"username":"a b","password":"{PASSWORD}","role":"user"}}"#);

    let got = answered("POST", "/api/security/user", &body, &admin);

    assert_eq!(got.0, 400, "{}", got.1);
    assert_eq!(role_of("a b"), None);
    let got = answered("GET", "/api/security/user/a%20b", "", &admin);
    assert_eq!(
        got,
        (404, r#"{"error":"user 'a%20b' not found"}"#.to_string())
    );
}

fn redirected(method: &str, uri: &str, body: &str, id: &str) -> (u16, Vec<u8>) {
    let handler = boot::new_http_handler(boot::new_router());
    let mut req = Request::new();
    req.header.set_host("localhost");
    req.set_request_uri(uri);
    req.header.set_method(method);
    if !body.is_empty() {
        req.set_body_string(body);
    }
    req.header.set_cookie(security::SESSION_COOKIE_NAME, id);
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    handler(&mut ctx);
    let location = ctx.response.header.peek("Location").to_vec();
    (ctx.response.status_code(), location)
}

#[test]
fn test_a_redirect_of_an_account_address_keeps_the_name_as_received() {
    let _s = crate::serial();
    let (_store, admin) = with_books(&[]);
    let not_found = (404, Vec::new());

    for (name, trailing_slash_is_redirected) in [
        (PERCENT_AT, false),
        ("a%2540b", true),
        ("bob.", true),
        ("caf\u{e9}", false),
    ] {
        for (method, direct, body) in account_routes(name) {
            if method == "DELETE" {
                continue;
            }
            let status = if method == "GET" { 301 } else { 308 };
            let redirection = (status, format!("http://localhost{direct}").into_bytes());
            let leading_slash_is_redirected = name == "bob." && !direct.ends_with(name);

            for (sent, is_redirected) in [
                (format!("/{direct}"), leading_slash_is_redirected),
                (format!("{direct}/"), trailing_slash_is_redirected),
                (direct.replacen("/api/", "/API/", 1), false),
                (direct.replacen("/api/", "/api/./", 1), false),
            ] {
                let got = redirected(method, &sent, body, &admin);

                let expected = if is_redirected {
                    &redirection
                } else {
                    &not_found
                };
                assert_eq!(&got, expected, "{method} {sent}");
            }
        }
    }

    let got = redirected(
        "PUT",
        "//api/security/user/a%40b/password.",
        r#"{"password":"password-two"}"#,
        &admin,
    );
    assert_eq!(got, not_found);
}

#[test]
fn test_an_encoded_name_behind_a_double_leading_slash_is_answered_not_found() {
    let _s = crate::serial();
    let (_store, admin) = with_books(&[PERCENT_AT, AT]);

    let got = redirected(
        "PUT",
        "//api/security/user/a%40b/password",
        r#"{"password":"password-two"}"#,
        &admin,
    );

    assert_eq!(got, (404, Vec::new()));
    for name in [PERCENT_AT, AT] {
        assert_eq!(state_of(name), untouched(), "{name}");
    }
}

#[test]
fn test_a_parent_segment_in_an_account_address_is_answered_not_found() {
    let _s = crate::serial();
    let (_store, admin) = with_books(&["bob"]);

    let got = redirected(
        "PUT",
        "/api/security/user/x/../bob/role",
        r#"{"role":"admin"}"#,
        &admin,
    );

    assert_eq!(got, (404, Vec::new()));
    assert_eq!(state_of("bob"), untouched());
}

#[test]
fn test_an_account_address_with_an_encoded_at_sign_is_served_only_as_direct() {
    let _s = crate::serial();
    let (_store, admin) = with_books(&[AT]);
    let direct = "/api/security/user/a%40b";

    let got = answered("GET", direct, "", &admin);

    assert_eq!(
        got,
        (200, format!(r#"{{"username":"{AT}","role":"user"}}"#))
    );
    for sent in [format!("/{direct}"), format!("{direct}/")] {
        let got = redirected("GET", &sent, "", &admin);

        assert_eq!(got, (404, Vec::new()), "{sent}");
    }
}

#[test]
fn test_an_account_address_with_an_encoded_letter_is_redirected_from_extra_slashes() {
    let _s = crate::serial();
    let name = "j\u{e9}";
    let (_store, admin) = with_books(&[name]);
    let direct = "/api/security/user/j%C3%A9";
    let served = (200, format!(r#"{{"username":"{name}","role":"user"}}"#));

    assert_eq!(answered("GET", direct, "", &admin), served);
    for sent in [format!("/{direct}"), format!("{direct}/")] {
        let got = redirected("GET", &sent, "", &admin);

        assert_eq!(
            got,
            (301, format!("http://localhost{direct}").into_bytes()),
            "{sent}"
        );
    }
}

#[test]
fn test_a_name_also_held_as_received_is_answered_conflict() {
    let _s = crate::serial();
    for accounts in [&[PERCENT_AT, AT][..], &[PERCENT_AT][..]] {
        let (_store, admin) = with_books(accounts);

        for (method, uri, body) in account_routes(PERCENT_AT) {
            let got = answered(method, &uri, body, &admin);

            assert_eq!(got, (409, CONFLICT.to_string()), "{method} {uri}");
            for name in accounts {
                assert_eq!(state_of(name), untouched(), "{method} {uri}: {name}");
            }
        }
    }
}

#[test]
fn test_an_unreadable_account_holding_the_received_name_is_answered_conflict() {
    let _s = crate::serial();
    let (_store, admin) = with_books(&[PERCENT_AT, AT]);
    store_document(PERCENT_AT, None);

    for (method, uri, body) in account_routes(PERCENT_AT) {
        let got = answered(method, &uri, body, &admin);

        assert_eq!(got, (409, CONFLICT.to_string()), "{method} {uri}");
    }
    let removed = security::delete_selected_user(AT.as_bytes(), Some(PERCENT_AT.as_bytes()));

    assert!(
        matches!(&removed, Err(SecurityError::AmbiguousName(name)) if name == PERCENT_AT.as_bytes()),
        "{removed:?}"
    );
    assert_eq!(
        stored_document(PERCENT_AT).as_deref(),
        Some(b"null".as_slice())
    );
    assert_eq!(state_of(AT), untouched());
}

#[test]
fn test_the_conflict_is_answered_every_time() {
    let _s = crate::serial();
    let (_store, admin) = with_books(&["bob", "bob#1", "bob%231"]);

    for _ in 0..2 {
        let got = answered("DELETE", "/api/security/user/bob%231", "", &admin);

        assert_eq!(got.0, 409, "{}", got.1);
        for name in ["bob", "bob#1", "bob%231"] {
            assert_eq!(state_of(name), untouched(), "{name}");
        }
    }
}

fn headers(ctx: &RequestCtx) -> Vec<(String, String)> {
    ctx.response
        .header
        .all()
        .into_iter()
        .map(|(k, v)| {
            (
                String::from_utf8_lossy(&k).into_owned(),
                String::from_utf8_lossy(&v).into_owned(),
            )
        })
        .filter(|(k, _)| k != "X-Request-Id" && k != "Date")
        .collect()
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
}

#[test]
fn test_status_body_and_headers_for_a_held_a_missing_and_a_conflicting_name() {
    let _s = crate::serial();
    let (_store, admin) = with_books(&["bob", "a%41b"]);
    add_account("reader", PASSWORD, Role::user());
    let reader = session("reader", Role::user());
    let names = ["bob", "nobody", "a%41b"];

    for (caller, status) in [(reader.as_str(), 403), ("", 401)] {
        for route in 0..8 {
            let answers: Vec<_> = names
                .iter()
                .map(|name| {
                    let (method, uri, body) = &account_routes(name)[route];
                    let mut ctx = served(method, uri, body, caller);
                    assert_eq!(ctx.response.status_code(), status, "{method} {uri}");
                    (ctx.response.body().to_vec(), headers(&ctx))
                })
                .collect();
            assert!(
                answers.iter().all(|a| *a == answers[0]),
                "{status}, route {route}: {answers:?}"
            );
        }
    }

    for (name, status, body) in [
        ("bob", 200, r#"{"username":"bob","role":"user"}"#),
        ("nobody", 404, r#"{"error":"user 'nobody' not found"}"#),
        (
            "a%41b",
            409,
            r#"{"error":"an account is named exactly \"a%41b\": write % as %25 in the path to select it"}"#,
        ),
    ] {
        let mut ctx = served("GET", &format!("/api/security/user/{name}"), "", &admin);
        assert_eq!(ctx.response.status_code(), status, "{name}");
        assert_eq!(ctx.response.body(), body.as_bytes(), "{name}");
        let got = headers(&ctx);
        assert_eq!(
            header(&got, "Content-Type"),
            Some("application/json"),
            "{name}"
        );
        assert!(header(&got, "X-Elysian-Version").is_some(), "{name}");
    }
}

#[test]
fn test_a_name_is_decoded_once_and_only_into_an_allowed_name() {
    let decoded = |received: &str| security::decoded_account_name(received.as_bytes());
    let selects = |received: &str, name: &str| {
        assert_eq!(
            decoded(received).as_deref(),
            Some(name.as_bytes()),
            "{received}"
        );
    };

    selects(PERCENT_AT, AT);
    selects("%61dmin", "admin");
    selects("j%C3%A9", "j\u{e9}");
    selects("a%2Bb", "a+b");
    selects("a%2540b", PERCENT_AT);
    selects(&"%41".repeat(128), &"A".repeat(128));

    let long = "%41".repeat(129);
    for received in [
        "bob",
        "a+b",
        "50%",
        "a%zz",
        "a%4",
        "a%40b%",
        "a%20b",
        "%2F",
        "%00",
        "%FF",
        "%2E",
        long.as_str(),
    ] {
        assert_eq!(decoded(received), None, "{received}");
    }
}

#[test]
fn test_a_name_that_cannot_be_decoded_selects_the_account_as_received() {
    let _s = crate::serial();
    let names = ["50%", "a+b", AT, "a%20b", "%2F", "%00", "%FF", "caf\u{e9}"];
    let (_store, admin) = with_books(&names);

    for name in names {
        let got = answered("GET", &format!("/api/security/user/{name}"), "", &admin);

        assert_eq!(
            got,
            (200, format!(r#"{{"username":"{name}","role":"user"}}"#)),
            "{name}"
        );
    }
}

#[test]
fn test_two_names_of_close_spelling_keep_their_own_rights() {
    let _s = crate::serial();
    let plain = "jos\u{e9}";
    let spelled = "jos%C3%A9";
    let (_store, admin) = with_books(&[plain, spelled]);
    let_read(spelled);

    let got = answered("GET", "/api/acl/jos%C3%A9/book", "", &admin);
    assert_eq!(got.0, 409, "{}", got.1);
    let got = answered("GET", "/api/acl/jos\u{e9}/book", "", &admin);
    assert!(got.1.contains(r#""read":false"#), "{}", got.1);
    let got = answered("GET", "/api/acl/jos%25C3%25A9/book", "", &admin);
    assert!(got.1.contains(r#""read":true"#), "{}", got.1);

    let got = answered("DELETE", "/api/security/user/jos%25C3%25A9", "", &admin);
    assert_eq!(got.0, 200, "{}", got.1);
    assert_eq!(state_of(plain), untouched());

    let body = format!(r#"{{"username":"{spelled}","password":"{PASSWORD}","role":"user"}}"#);
    let got = answered("POST", "/api/security/user", &body, &admin);
    assert_eq!(got.0, 200, "{}", got.1);
    assert_eq!(state_of(spelled), untouched());
}

#[test]
fn test_a_password_change_of_the_own_encoded_name_keeps_the_session() {
    let _s = crate::serial();
    let _store = setup();
    add_account("j\u{e9}", PASSWORD, Role::admin());
    let own = session("j\u{e9}", Role::admin());

    let got = answered(
        "PUT",
        "/api/security/user/j%C3%A9/password",
        r#"{"password":"password-two"}"#,
        &own,
    );

    assert_eq!(got.0, 200, "{}", got.1);
    assert!(accepts("j\u{e9}", NEXT_PASSWORD));
    assert!(session_is_accepted(&own));
}

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl io::Write for Captured {
    fn write(&mut self, p: &[u8]) -> io::Result<usize> {
        self.0.lock().extend_from_slice(p);
        Ok(p.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct RestoreLog;

impl Drop for RestoreLog {
    fn drop(&mut self) {
        log::set_output(None, false);
        let _ = log::configure(&log::Options::default());
    }
}

#[test]
fn test_the_default_admin_is_the_same_account_under_an_encoded_name() {
    let _s = crate::serial();
    let _store = setup();
    add_account("ops", PASSWORD, Role::admin());
    let ops = session("ops", Role::admin());

    let got = answered("DELETE", "/api/security/user/%61dmin", "", &ops);
    assert_eq!(
        got,
        (
            403,
            r#"{"error":"the default admin user cannot be deleted"}"#.to_string()
        )
    );
    assert!(role_of("admin").is_some());

    let captured = Captured::default();
    let _restore = RestoreLog;
    let _ = log::configure(&log::Options::default());
    log::set_output(Some(Box::new(captured.clone())), false);
    let got = answered(
        "PUT",
        "/api/security/user/%61dmin/role",
        r#"{"role":"user"}"#,
        &ops,
    );

    assert_eq!(got.0, 200, "{}", got.1);
    assert_eq!(role_of("admin").as_deref(), Some("user"));
    let logged = String::from_utf8_lossy(&captured.0.lock()).into_owned();
    let line = logged
        .lines()
        .find(|line| line.contains("user role changed"))
        .expect("audit line");
    assert!(line.contains("user=admin "), "{line}");
}

type Change = (&'static str, &'static str, &'static str, fn(), fn() -> bool);

#[test]
fn test_an_account_created_during_a_change_is_seen_by_that_change() {
    let _s = crate::serial();
    let changes: [Change; 5] = [
        (
            "PUT",
            "/api/security/user/a%40b/password",
            r#"{"password":"password-two"}"#,
            || {},
            || accepts(AT, NEXT_PASSWORD),
        ),
        (
            "PUT",
            "/api/security/user/a%40b/role",
            r#"{"role":"admin"}"#,
            || {},
            || role_of(AT).as_deref() == Some("admin"),
        ),
        (
            "DELETE",
            "/api/security/user/a%40b",
            "",
            || {},
            || role_of(AT).is_none(),
        ),
        (
            "PUT",
            "/api/acl/a%40b/book",
            r#"{"permissions":{"read":true}}"#,
            || {},
            || may_read(AT) == Some(true),
        ),
        (
            "PUT",
            "/api/acl/a%40b/book/default",
            "",
            || let_read(AT),
            || may_read(AT) == Some(false),
        ),
    ];

    for (method, uri, body, prepare, changed) in changes {
        let mut refused = 0;
        for n in 1.. {
            assert!(n < 80, "{method} {uri}: the request never ended");
            let (store, admin) = with_books(&[AT]);
            prepare();

            let (seen_tx, seen) = mpsc::channel();
            let (got, stopped) = interleave(
                &store,
                n,
                move || answered(method, uri, body, &admin),
                move || {
                    add_account(PERCENT_AT, PASSWORD, Role::user());
                    let _ = seen_tx.send(changed());
                },
            );
            if !stopped {
                break;
            }

            if seen.try_recv().expect("the state at the creation") {
                assert_eq!(got.0, 200, "{method} {uri} stop {n}: {}", got.1);
            } else {
                assert_eq!(got, (409, CONFLICT.to_string()), "{method} {uri} stop {n}");
                assert!(!changed(), "{method} {uri} stop {n}");
                refused += 1;
            }
        }
        assert!(refused > 0, "{method} {uri}: never refused");
    }
}

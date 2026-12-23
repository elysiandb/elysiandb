use std::net::SocketAddr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use elysiandb::api;
use elysiandb::boot;
use elysiandb::configuration::Config;
use elysiandb::globals;
use elysiandb::gocompat::json::{self, Value};
use elysiandb::httpd::{Request, RequestCtx};
use elysiandb::log;
use elysiandb::security::{self, Role};

use crate::http::{Client, Response};
use crate::process;
use crate::tempdir::TempDir;
use crate::together::{Store, add_account, capture_log, open_session, setup, setup_with};

const NAME: &str = "bob";
const ORDINARY: &str = "carol";
const PASSWORD: &str = "password-one";
const ADMIN_PASSWORD: &str = "password-of-admin";
const WITH_TOKEN: &str = r#","token":true"#;
const PREFIX: &str = "edbs_";
const LIFETIME: i64 = 28_800;
const ANSWER: &str = r#"{"username":"bob","role":"admin"}"#;
const NOT_SAVED: &str = r#"{"error":"the session is closed, but this could not be saved: it may be accepted again after a restart of the server"}"#;
const ME: &str = "/api/security/me";
const LOGOUT: &str = "/api/security/logout";
const ROUTES: [&str; 3] = [ME, "/api/items", "/api/security/user"];
const SITE: &str = "https://site.example";
const OTHER_SITE: &str = "https://elsewhere.example";

struct Reply {
    status: u16,
    body: String,
    set_cookie: String,
}

fn call(method: &str, uri: &str, body: &str, authorization: &str, cookie: &str) -> Reply {
    let handler = boot::new_http_handler(boot::new_router());
    let mut req = Request::new();
    req.header.set_method(method);
    req.set_request_uri(uri);
    if !body.is_empty() {
        req.header.set_content_type("application/json");
        req.set_body_string(body);
    }
    if !authorization.is_empty() {
        req.header.set("Authorization", authorization);
    }
    if !cookie.is_empty() {
        req.header.set_cookie(security::SESSION_COOKIE_NAME, cookie);
    }
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    handler(&mut ctx);

    Reply {
        status: ctx.response.status_code(),
        body: String::from_utf8_lossy(ctx.response.body()).into_owned(),
        set_cookie: String::from_utf8_lossy(ctx.response.header.peek("Set-Cookie")).into_owned(),
    }
}

fn bearer(token: &str) -> String {
    format!("Bearer {token}")
}

fn me(authorization: &str, cookie: &str) -> Reply {
    call("GET", ME, "", authorization, cookie)
}

fn log_in(name: &str, extra: &str) -> Reply {
    let body = format!(r#"{{"username":"{name}","password":"{PASSWORD}"{extra}}}"#);

    call("POST", "/api/security/login", &body, "", "")
}

fn text_of(body: &str, key: &str) -> String {
    json::unmarshal_value(body.as_bytes())
        .expect("json")
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn number_of(body: &str, key: &str) -> i64 {
    json::unmarshal_value(body.as_bytes())
        .expect("json")
        .get(key)
        .and_then(Value::as_f64)
        .unwrap_or_default() as i64
}

fn token_of(name: &str) -> String {
    let got = log_in(name, WITH_TOKEN);
    assert_eq!(got.status, 200, "{}", got.body);
    let token = text_of(&got.body, "token");
    assert!(token.starts_with(PREFIX), "{}", got.body);

    token
}

fn ordinary_token() -> String {
    let account = security::authenticate_user(ORDINARY.as_bytes(), PASSWORD.as_bytes())
        .expect("verified account");

    security::create_session_token(&account)
        .expect("sessions")
        .expect("session")
        .id
}

fn now() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).expect("clock");

    i64::try_from(since.as_secs()).expect("seconds")
}

fn add_accounts() {
    add_account(NAME, PASSWORD, Role::admin());
    add_account(ORDINARY, PASSWORD, Role::user());
    api::add_entity_type(b"items");
}

fn accounts() -> Store {
    let store = setup();
    add_accounts();

    store
}

fn with_accounts(configure: fn(&mut Config)) -> Store {
    let store = setup_with(configure);
    add_accounts();

    store
}

fn assert_statuses(authorization: &str, cookie: &str, status: u16, moment: &str) {
    for route in ROUTES {
        let got = call("GET", route, "", authorization, cookie);
        assert_eq!(got.status, status, "{moment} {route}: {}", got.body);
    }
}

fn assert_refused(authorization: &str, cookie: &str, moment: &str) {
    assert_statuses(authorization, cookie, 401, moment);
}

fn assert_accepted(authorization: &str, cookie: &str, moment: &str) {
    assert_statuses(authorization, cookie, 200, moment);
}

#[test]
fn test_a_login_without_a_session_token_answers_as_a_cookie_login() {
    let _s = crate::serial();
    let _store = accounts();
    let mut attributes = Vec::new();

    for extra in ["", r#","token":false"#, r#","token":null"#] {
        let got = log_in(NAME, extra);

        assert_eq!(got.status, 200, "{extra}: {}", got.body);
        assert_eq!(got.body, ANSWER, "{extra}");
        let (pair, rest) = got.set_cookie.split_once(';').expect("cookie");
        let value = pair.strip_prefix("edb_session=").expect("name");
        assert_eq!(value.len(), 64, "{extra}: {pair}");
        attributes.push(rest.to_string());
        let seen = me("", value);
        assert_eq!(seen.status, 200, "{extra}");
        assert_eq!(seen.body, ANSWER, "{extra}");
    }

    let first = attributes[0].clone();
    assert!(first.contains("HttpOnly"), "{first}");
    assert!(first.contains("SameSite=Strict"), "{first}");
    assert!(attributes.iter().all(|a| *a == first), "{attributes:?}");
}

#[test]
fn test_a_login_with_a_token_field_that_is_not_a_boolean_answers_400() {
    let _s = crate::serial();
    let _store = accounts();

    for extra in [r#","token":"yes""#, r#","token":1"#, r#","token":{}"#] {
        let got = log_in(NAME, extra);

        assert_eq!(got.status, 400, "{extra}");
        assert!(got.body.is_empty(), "{extra}: {}", got.body);
        assert!(got.set_cookie.is_empty(), "{extra}: {}", got.set_cookie);
    }

    assert_eq!(security::active_session_count(), 0);
}

#[test]
fn test_a_login_of_an_ordinary_account_answers_401() {
    let _s = crate::serial();
    let _store = accounts();

    for extra in ["", WITH_TOKEN] {
        let got = log_in(ORDINARY, extra);

        assert_eq!(got.status, 401, "{extra}: {}", got.body);
        assert!(got.body.is_empty(), "{extra}: {}", got.body);
        assert!(got.set_cookie.is_empty(), "{extra}: {}", got.set_cookie);
    }

    assert_eq!(security::active_session_count(), 0);
}

#[test]
fn test_a_login_asking_for_a_session_token_answers_a_token_valid_8_hours() {
    let _s = crate::serial();
    let _store = accounts();
    let before = now();

    let got = log_in(NAME, WITH_TOKEN);

    assert_eq!(got.status, 200, "{}", got.body);
    assert!(got.set_cookie.is_empty(), "{}", got.set_cookie);
    let token = text_of(&got.body, "token");
    let expires_at = number_of(&got.body, "expires_at");
    assert_eq!(
        got.body,
        format!(
            r#"{{"username":"bob","role":"admin","token":"{token}","expires_at":{expires_at}}}"#
        )
    );
    let secret = token.strip_prefix(PREFIX).expect("prefix");
    assert_eq!(secret.len(), 64, "{token}");
    assert!(
        secret
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "{token}"
    );
    assert!(
        (before + LIFETIME..=now() + LIFETIME).contains(&expires_at),
        "{expires_at}"
    );
    assert_eq!(security::active_session_count(), 1);
    assert_accepted(&bearer(&token), "", "after the login");
    assert_eq!(me(&bearer(&token), "").body, ANSWER);
}

#[test]
fn test_a_session_token_past_its_expiry_answers_401() {
    let _s = crate::serial();
    let store = accounts();
    let got = log_in(NAME, WITH_TOKEN);
    let token = text_of(&got.body, "token");
    let expires_at = number_of(&got.body, "expires_at");
    assert_accepted(&bearer(&token), "", "before");
    let folder = globals::config()
        .expect("configuration")
        .store
        .folder
        .clone();
    let path = format!("{folder}/{}", security::SESSIONS_FILENAME);
    let text = std::fs::read_to_string(&path).expect("sessions file");
    let stored = format!(r#""expires_at":{expires_at}"#);
    assert!(text.contains(&stored), "{stored}");

    std::fs::write(&path, text.replace(&stored, r#""expires_at":1"#)).expect("sessions file");
    store.restart();

    assert_refused(&bearer(&token), "", "after the expiry");
}

#[test]
fn test_a_bearer_session_token_alone_decides_the_answer() {
    let _s = crate::serial();
    let _store = accounts();
    let cookie = open_session(NAME, Role::admin());
    let token = token_of(NAME);
    let unknown = format!("{PREFIX}{}", "0".repeat(64));

    for scheme in ["Bearer ", "bearer ", "BEARER ", "Bearer    "] {
        assert_accepted(&format!("{scheme}{token}"), "", scheme);
        assert_refused(&format!("{scheme}{unknown}"), &cookie, scheme);
        assert_refused(&format!("{scheme}{PREFIX}"), &cookie, scheme);
    }

    assert_accepted("", &cookie, "the cookie alone");
}

#[test]
fn test_a_cookie_is_accepted_only_as_the_cookie_login_gave_it() {
    let _s = crate::serial();
    let _store = accounts();
    let token = token_of(NAME);
    let secret = token.strip_prefix(PREFIX).expect("prefix");

    assert_refused("", &token, "the token as a cookie");
    assert_refused("", secret, "the token without its prefix as a cookie");

    assert_accepted(&bearer(&token), "", "the token");
}

#[test]
fn test_only_a_bearer_value_with_the_token_prefix_is_read_as_a_session_token() {
    let _s = crate::serial();
    let _store = accounts();
    let cookie = open_session(NAME, Role::admin());
    let token = token_of(NAME);
    let upper = token.replacen(PREFIX, "EDBS_", 1);

    assert_refused(&bearer(&cookie), "", "the cookie value as a bearer value");
    for uri in [
        format!("{ME}?token={token}"),
        format!("{ME}?access_token={token}"),
        format!("{ME}?authorization=Bearer%20{token}"),
    ] {
        assert_eq!(call("GET", &uri, "", "", "").status, 401, "{uri}");
    }
    for header in [
        "Basic Ym9iOnBhc3N3b3JkLW9uZQ==".to_string(),
        "Bearer".to_string(),
        "Bearer something".to_string(),
        format!("Bearer{token}"),
        format!("Token {token}"),
        bearer(&upper),
    ] {
        assert_accepted(&header, &cookie, &header);
        assert_refused(&header, "", &header);
    }
}

#[test]
fn test_a_logout_with_a_session_token_closes_that_session_only() {
    let _s = crate::serial();
    let _store = accounts();
    let cookie = open_session(NAME, Role::admin());
    let token = token_of(NAME);
    let other = token_of(NAME);

    let got = call("POST", LOGOUT, "", &bearer(&token), &cookie);

    assert_eq!(got.status, 204, "{}", got.body);
    assert!(got.set_cookie.is_empty(), "{}", got.set_cookie);
    assert_refused(&bearer(&token), "", "after the logout");
    assert_accepted(&bearer(&other), "", "the other token");
    assert_accepted("", &cookie, "the cookie");
}

#[test]
fn test_a_logout_with_a_session_token_that_cannot_be_saved_answers_503() {
    let _s = crate::serial();
    let store = accounts();
    let token = token_of(NAME);
    store.block_sessions_writes();

    let got = call("POST", LOGOUT, "", &bearer(&token), "");

    assert_eq!(got.status, 503, "{}", got.body);
    assert_eq!(got.body, NOT_SAVED);
    assert!(got.set_cookie.is_empty(), "{}", got.set_cookie);
    assert_refused(&bearer(&token), "", "after the logout");
}

#[test]
fn test_a_session_token_of_a_deleted_account_answers_401() {
    let _s = crate::serial();
    let _store = accounts();
    let token = token_of(NAME);
    assert_accepted(&bearer(&token), "", "before");

    security::delete_basic_user(NAME.as_bytes()).expect("delete");

    assert_refused(&bearer(&token), "", "after the deletion");
}

#[test]
fn test_a_session_token_of_an_account_with_another_role_answers_401() {
    let _s = crate::serial();
    let _store = accounts();
    let token = token_of(NAME);
    assert_accepted(&bearer(&token), "", "before");

    security::change_user_role(NAME.as_bytes(), b"user").expect("role");

    assert_refused(&bearer(&token), "", "after the new role");
}

#[test]
fn test_a_session_token_opened_before_a_new_password_answers_401() {
    let _s = crate::serial();
    let _store = accounts();
    let token = token_of(NAME);
    assert_accepted(&bearer(&token), "", "before");

    security::change_user_password(NAME.as_bytes(), b"password-two").expect("password");

    assert_refused(&bearer(&token), "", "after the new password");
}

#[test]
fn test_a_new_own_password_keeps_the_session_token_used_to_set_it() {
    let _s = crate::serial();
    let _store = accounts();
    let admin_cookie = open_session("admin", Role::admin());
    let token = token_of(NAME);
    let other = token_of(NAME);

    let got = call(
        "PUT",
        "/api/security/user/bob/password",
        r#"{"password":"password-two"}"#,
        &bearer(&token),
        &admin_cookie,
    );

    assert_eq!(got.status, 200, "{}", got.body);
    assert_accepted(&bearer(&token), "", "the token used");
    assert_refused(&bearer(&other), "", "the other token");
}

#[test]
fn test_a_session_token_is_accepted_after_a_restart() {
    let _s = crate::serial();
    let store = accounts();
    let token = token_of(NAME);

    store.restart();

    assert_accepted(&bearer(&token), "", "after the restart");
}

fn every_admin_route(cfg: &mut Config) {
    cfg.api.hooks.enabled = true;
    cfg.api.schema.enabled = true;
    cfg.monitoring.prometheus.enabled = true;
    cfg.stats.enabled = true;
}

#[test]
fn test_admin_routes_answer_according_to_the_account_of_the_session_token() {
    let _s = crate::serial();
    let _store = with_accounts(every_admin_route);
    let admin_cookie = open_session(NAME, Role::admin());
    let ordinary_cookie = open_session(ORDINARY, Role::user());
    let admin = token_of(NAME);
    let ordinary = ordinary_token();
    let reads = [
        "/api/security/user",
        "/api/security/user/bob",
        ME,
        "/api/acl/bob",
        "/api/hook/items",
        "/monitoring/overview",
        "/monitoring/logs/level",
        "/metrics",
        "/config",
        "/stats",
    ];
    let others = [
        ("POST", LOGOUT),
        ("GET", "/kv/key"),
        ("GET", "/api/export"),
        ("GET", "/api/backup"),
        ("POST", "/api/import"),
        ("POST", "/api/restore"),
        ("POST", "/save"),
        ("POST", "/reset"),
        ("POST", "/api/items/create"),
        ("PUT", "/api/items/schema"),
        ("POST", "/api/items/migrate"),
        ("DELETE", "/api/items"),
    ];

    for (method, route) in reads.map(|route| ("GET", route)).into_iter().chain(others) {
        let got = call(method, route, "", &bearer(&ordinary), &admin_cookie);
        assert_eq!(got.status, 403, "{method} {route}: {}", got.body);
    }
    for route in reads {
        let expected = call("GET", route, "", "", &admin_cookie).status;
        assert!(expected != 401 && expected != 403, "{route}: {expected}");
        for cookie in ["", ordinary_cookie.as_str()] {
            let got = call("GET", route, "", &bearer(&admin), cookie);
            assert_eq!(got.status, expected, "{route}: {}", got.body);
        }
    }

    assert_eq!(me("", &admin_cookie).status, 200);
}

#[test]
fn test_documents_and_transactions_follow_the_account_of_the_session_token() {
    let _s = crate::serial();
    let _store = accounts();
    let admin_cookie = open_session(NAME, Role::admin());
    let ordinary_cookie = open_session(ORDINARY, Role::user());
    let ordinary = bearer(&ordinary_token());
    let document = r#"{"id":"one","title":"kept-title"}"#;
    let got = call("POST", "/api/items", document, "", &admin_cookie);
    assert_eq!(got.status, 200, "{}", got.body);
    let stored = call("GET", "/api/items", "", "", &admin_cookie);
    assert!(stored.body.contains("kept-title"), "{}", stored.body);

    for (method, route, body) in [
        ("GET", "/api/items/one", ""),
        ("POST", "/api/items", r#"{"id":"two"}"#),
        ("PUT", "/api/items/one", r#"{"title":"new-title"}"#),
        ("PUT", "/api/items", r#"[{"id":"one","title":"new-title"}]"#),
        ("DELETE", "/api/items/one", ""),
    ] {
        let got = call(method, route, body, &ordinary, &admin_cookie);
        assert_eq!(got.status, 403, "{method} {route}: {}", got.body);
    }

    let query = r#"{"entity":"items"}"#;
    for (method, route, body) in [("GET", "/api/items", ""), ("POST", "/api/query", query)] {
        let own = call(method, route, body, "", &ordinary_cookie);
        let got = call(method, route, body, &ordinary, &admin_cookie);
        assert_eq!(got.status, 200, "{method} {route}: {}", got.body);
        assert_eq!(got.body, own.body, "{method} {route}");
        assert!(!got.body.contains("kept-title"), "{method} {route}");
    }
    let got = call("POST", "/api/query", query, "", &admin_cookie);
    assert!(got.body.contains("kept-title"), "{}", got.body);

    let begun = call("POST", "/api/tx/begin", "", "", &admin_cookie);
    assert_eq!(begun.status, 200, "{}", begun.body);
    let tx = format!("/api/tx/{}", text_of(&begun.body, "transaction_id"));
    let write = format!("{tx}/entity/items");
    let got = call("POST", &write, r#"{"id":"staged"}"#, "", &admin_cookie);
    assert_eq!(got.status, 200, "{}", got.body);
    for (method, route, body, status) in [
        ("POST", "/entity/items", r#"{"id":"two"}"#, 403),
        ("PUT", "/entity/items/one", r#"{"title":"new-title"}"#, 403),
        ("DELETE", "/entity/items/one", "", 403),
        ("POST", "/commit", "", 400),
    ] {
        let uri = format!("{tx}{route}");
        let got = call(method, &uri, body, &ordinary, &admin_cookie);
        assert_eq!(got.status, status, "{method} {route}: {}", got.body);
    }

    let now_stored = call("GET", "/api/items", "", "", &admin_cookie);
    assert_eq!(now_stored.body, stored.body);
    let commit = format!("{tx}/commit");
    let got = call("POST", &commit, "", "", &admin_cookie);
    assert_eq!(got.status, 200, "{}", got.body);
}

#[test]
fn test_session_tokens_stay_out_of_the_log() {
    let _s = crate::serial();
    let _store = with_accounts(|cfg| cfg.log.access_log = true);
    let (logs, _restore) = capture_log();
    log::configure(&log::Options {
        level: "debug".to_string(),
        ..log::Options::default()
    })
    .expect("log level");

    let token = token_of(NAME);
    let authorization = bearer(&token);
    assert_accepted(&authorization, "", "before");
    assert_refused("", &token, "the token as a cookie");
    let got = call("POST", "/api/items", r#"{"id":"one"}"#, &authorization, "");
    assert_eq!(got.status, 200, "{}", got.body);
    let got = call(
        "PUT",
        "/api/security/user/bob/password",
        r#"{"password":"password-two"}"#,
        &authorization,
        "",
    );
    assert_eq!(got.status, 200, "{}", got.body);
    assert_eq!(call("POST", LOGOUT, "", &authorization, "").status, 204);
    assert_refused(&authorization, "", "after the logout");

    let text = logs.text();
    assert!(
        text.lines()
            .any(|line| line.contains("msg=logout") && line.contains("user=bob")),
        "{text}"
    );
    assert!(
        text.lines().any(|line| {
            line.contains("msg=\"user password changed\"") && line.contains("actor=bob")
        }),
        "{text}"
    );
    assert!(
        text.lines()
            .any(|line| line.contains("component=http") && line.contains("user=bob")),
        "{text}"
    );
    let secret = token.strip_prefix(PREFIX).expect("prefix");
    assert!(!text.contains(secret), "a token is logged");
    assert!(
        !text.contains(&security::hash_session_id(token.as_bytes())),
        "a token hash is logged"
    );
}

fn send(
    client: &Client,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> Response {
    client
        .request(method, path, headers, body.as_bytes(), usize::MAX)
        .unwrap_or_else(|e| panic!("{method} {path}: {e}"))
}

fn preflight(client: &Client, origin: &str, method: &str, path: &str, headers: &str) -> Response {
    send(
        client,
        "OPTIONS",
        path,
        &[
            ("Origin", origin),
            ("Sec-Fetch-Site", "cross-site"),
            ("Access-Control-Request-Method", method),
            ("Access-Control-Request-Headers", headers),
        ],
        "",
    )
}

fn lists(value: Option<&str>, item: &str) -> bool {
    value.is_some_and(|value| {
        value
            .split(',')
            .any(|part| part.trim().eq_ignore_ascii_case(item))
    })
}

fn allow(client: &Client, method: &str, path: &str, headers: &str) {
    let got = preflight(client, SITE, method, path, headers);

    assert_eq!(got.status, 204, "{method} {path}");
    assert_eq!(
        got.header("Access-Control-Allow-Origin"),
        Some(SITE),
        "{method} {path}"
    );
    for header in headers.split(',') {
        assert!(
            lists(got.header("Access-Control-Allow-Headers"), header),
            "{method} {path}: {header}"
        );
    }
    assert!(
        lists(got.header("Access-Control-Allow-Methods"), method),
        "{method} {path}"
    );
}

fn page(
    client: &Client,
    origin: &str,
    method: &str,
    path: &str,
    authorization: &str,
    body: &str,
) -> Response {
    let mut headers = vec![("Origin", origin), ("Sec-Fetch-Site", "cross-site")];
    if !authorization.is_empty() {
        headers.push(("Authorization", authorization));
    }
    if !body.is_empty() {
        headers.push(("Content-Type", "application/json"));
    }

    send(client, method, path, &headers, body)
}

fn assert_readable(got: &Response, status: u16) {
    assert_eq!(got.status, status, "{}", got.text());
    assert_eq!(got.header("Access-Control-Allow-Origin"), Some(SITE));
    assert!(got.header("Set-Cookie").is_none());
}

#[test]
fn test_a_page_of_a_listed_origin_uses_the_api_with_a_session_token() {
    let dir = TempDir::new();
    let folder = dir.path().join("data");
    let config = dir.path().join("elysian.yaml");
    let port = process::free_port();
    let text = format!(
        "store:\n  folder: {}\n  shards: 4\nserver:\n  http:\n    enabled: true\n    host: 127.0.0.1\n    port: {port}\n    cors:\n      allowedOrigins: [\"{SITE}\"]\n  tcp:\n    enabled: false\nlog:\n  level: debug\n  accessLog: true\nsecurity:\n  authentication:\n    enabled: true\n    mode: user\n",
        folder.display()
    );
    process::write_private(&config, text.as_bytes());
    let server = process::spawn(
        &process::binary(),
        &config,
        port,
        &folder,
        Some(ADMIN_PASSWORD),
    );
    let client = Client::without_cookies(
        SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_secs(20),
    );

    allow(&client, "POST", "/api/security/login", "content-type");
    let body = format!(r#"{{"username":"admin","password":"{ADMIN_PASSWORD}","token":true}}"#);
    let got = page(&client, SITE, "POST", "/api/security/login", "", &body);
    assert_readable(&got, 200);
    let token = text_of(&got.text(), "token");
    assert!(token.starts_with(PREFIX), "{}", got.text());
    let authorization = bearer(&token);
    let call_as_page = |method: &str, path: &str, body: &str| {
        page(&client, SITE, method, path, &authorization, body)
    };

    allow(&client, "POST", "/api/books", "authorization,content-type");
    let got = call_as_page("POST", "/api/books", r#"{"id":"dune","title":"Dune"}"#);
    assert_readable(&got, 200);

    allow(&client, "GET", "/api/books", "authorization");
    let got = call_as_page("GET", "/api/books", "");
    assert_readable(&got, 200);
    assert!(got.text().contains("Dune"), "{}", got.text());

    let headers = "authorization,content-type";
    allow(&client, "PUT", "/api/books/dune", headers);
    let got = call_as_page("PUT", "/api/books/dune", r#"{"title":"Dune Messiah"}"#);
    assert_readable(&got, 200);

    let got = preflight(&client, OTHER_SITE, "POST", "/api/books", "authorization");
    assert!(got.header("Access-Control-Allow-Origin").is_none());
    let got = page(
        &client,
        OTHER_SITE,
        "POST",
        "/api/books",
        &authorization,
        r#"{"id":"emma","title":"Emma"}"#,
    );
    assert_eq!(got.status, 403, "{}", got.text());
    assert!(got.header("Access-Control-Allow-Origin").is_none());
    assert!(got.header("Access-Control-Allow-Credentials").is_none());
    let got = call_as_page("GET", "/api/books", "");
    assert!(!got.text().contains("Emma"), "{}", got.text());

    allow(&client, "DELETE", "/api/books/dune", "authorization");
    let got = call_as_page("DELETE", "/api/books/dune", "");
    assert_eq!(got.status / 100, 2, "{}", got.text());
    assert_eq!(got.header("Access-Control-Allow-Origin"), Some(SITE));

    allow(&client, "POST", LOGOUT, "authorization");
    let got = call_as_page("POST", LOGOUT, "");
    assert_readable(&got, 204);
    let got = call_as_page("GET", "/api/books", "");
    assert_readable(&got, 401);

    server.terminate();
    let log = server.log.string();
    assert!(log.contains("level=DEBUG"), "{log}");
    assert!(log.contains("user=admin"), "{log}");
    let secret = token.strip_prefix(PREFIX).expect("prefix");
    assert!(!log.contains(secret), "a token is logged");
    assert!(
        !log.contains(&security::hash_session_id(token.as_bytes())),
        "a token hash is logged"
    );
}

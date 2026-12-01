use std::time::Duration;

use elysiandb::boot;
use elysiandb::globals;
use elysiandb::gocompat::base64::STD_ENCODING;
use elysiandb::httpd::{Handler, Request, RequestCtx};
use elysiandb::security::{self, BasicUser, Role};

const HOUR: Duration = Duration::from_secs(3600);
const TOKEN: &str = "version-header-token";
const USERNAME: &str = "versioned";
const PASSWORD: &str = "versioned-password";

#[derive(Clone, Copy)]
enum Credentials<'a> {
    None,
    Header(&'a str),
    Cookie(&'a str),
}

struct Answer {
    status: u16,
    version: String,
}

fn call(h: &Handler, method: &str, path: &str, body: &str, credentials: Credentials) -> Answer {
    let mut req = Request::new();
    req.header.set_method(method);
    req.set_request_uri(path);
    if !body.is_empty() {
        req.header.set_content_type("application/json");
        req.set_body_string(body);
    }
    match credentials {
        Credentials::None => {}
        Credentials::Header(value) => req.header.set("Authorization", value),
        Credentials::Cookie(id) => req.header.set_cookie(security::SESSION_COOKIE_NAME, id),
    }
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    h(&mut ctx);

    Answer {
        status: ctx.response.status_code(),
        version: String::from_utf8_lossy(ctx.response.header.peek("X-Elysian-Version"))
            .into_owned(),
    }
}

fn setup(mode: &str) -> crate::hook::Setup {
    let enabled = !mode.is_empty();
    let setup = crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = false;
        cfg.api.schema.enabled = false;
        cfg.security.authentication.enabled = enabled;
        cfg.security.authentication.mode = mode.to_string();
        cfg.security.authentication.token = TOKEN.to_string();
    });
    security::reset_login_attempts();
    if !security::basic_user_exists(USERNAME.as_bytes()) {
        let _ = security::create_basic_user(&BasicUser {
            username: USERNAME.as_bytes().to_vec(),
            password: PASSWORD.as_bytes().to_vec(),
            role: Role::admin(),
        });
    }
    setup
}

fn handler() -> Handler {
    boot::new_http_handler(boot::new_router())
}

fn basic(password: &str) -> String {
    format!(
        "Basic {}",
        STD_ENCODING.encode_to_string(format!("{USERNAME}:{password}").as_bytes())
    )
}

fn valid_header(mode: &str) -> String {
    match mode {
        "basic" => basic(PASSWORD),
        "token" => format!("Bearer {TOKEN}"),
        _ => String::new(),
    }
}

fn session() -> String {
    security::create_session(USERNAME.as_bytes(), Role::admin(), HOUR)
        .unwrap_or_default()
        .id
}

fn authenticated<'a>(mode: &str, header: &'a str, cookie: &'a str) -> Credentials<'a> {
    match mode {
        "user" => Credentials::Cookie(cookie),
        _ => Credentials::Header(header),
    }
}

#[test]
fn test_unauthorized_answers_carry_no_version_header() {
    for mode in ["basic", "token", "user"] {
        let _setup = setup(mode);
        let h = handler();

        let wrong = match mode {
            "basic" => Credentials::Header("Basic d3Jvbmc6d3Jvbmc="),
            "token" => Credentials::Header("Bearer wrong-token"),
            _ => Credentials::Cookie("missing-session"),
        };
        for credentials in [Credentials::None, wrong] {
            for (method, path) in [
                ("GET", "/api/books"),
                ("GET", "/kv/key"),
                ("GET", "/monitoring/overview"),
                ("GET", "/config"),
            ] {
                let got = call(&h, method, path, "", credentials);
                assert_eq!(got.status, 401, "{mode}: {method} {path}");
                assert_eq!(got.version, "", "{mode}: {method} {path}");
            }
        }
    }
}

#[test]
fn test_authenticated_answers_carry_the_version_header() {
    for mode in ["basic", "token", "user"] {
        let _setup = setup(mode);
        let h = handler();
        let header = valid_header(mode);
        let cookie = session();
        let credentials = authenticated(mode, &header, &cookie);

        for (method, path) in [
            ("GET", "/api/books"),
            ("GET", "/config"),
            ("GET", "/monitoring/overview"),
        ] {
            let got = call(&h, method, path, "", credentials);
            assert_eq!(got.status, 200, "{mode}: {method} {path}");
            assert_eq!(got.version, globals::version(), "{mode}: {method} {path}");
        }
    }
}

#[test]
fn test_health_and_ready_carry_no_version_header() {
    for mode in ["", "basic", "token", "user"] {
        let _setup = setup(mode);
        let h = handler();
        let header = valid_header(mode);
        let cookie = session();

        for credentials in [Credentials::None, authenticated(mode, &header, &cookie)] {
            for path in ["/health", "/ready"] {
                let got = call(&h, "GET", path, "", credentials);
                assert_eq!(got.status, 200, "{mode:?}: {path}");
                assert_eq!(got.version, "", "{mode:?}: {path}");
            }
        }
    }
}

#[test]
fn test_api_answers_carry_the_version_header_without_authentication() {
    let _setup = setup("");
    let h = handler();

    for (method, path, body) in [
        ("GET", "/api/books", ""),
        ("POST", "/api/books", r#"{"id":"b1"}"#),
        ("GET", "/api/books/b1", ""),
        ("GET", "/api/books/missing", ""),
        ("GET", "/config", ""),
    ] {
        let got = call(&h, method, path, body, Credentials::None);
        assert_ne!(got.status, 401, "{method} {path}");
        assert_eq!(got.version, globals::version(), "{method} {path}");
    }
}

#[test]
fn test_login_answers_carry_no_version_header() {
    let _setup = setup("user");
    let h = handler();

    let ok = format!(r#"{{"username":"{USERNAME}","password":"{PASSWORD}"}}"#);
    let got = call(&h, "POST", "/api/security/login", &ok, Credentials::None);
    assert_eq!(got.status, 200);
    assert_eq!(got.version, "");

    let wrong = format!(r#"{{"username":"{USERNAME}","password":"wrong"}}"#);
    let got = call(&h, "POST", "/api/security/login", &wrong, Credentials::None);
    assert_eq!(got.status, 401);
    assert_eq!(got.version, "");
}

#[test]
fn test_metrics_read_with_the_prometheus_token_carry_no_version_header() {
    let _setup = crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = false;
        cfg.security.authentication.enabled = true;
        cfg.security.authentication.mode = "user".to_string();
        cfg.monitoring.prometheus.enabled = true;
        cfg.monitoring.prometheus.token = TOKEN.to_string();
    });
    let h = handler();

    let bearer = format!("Bearer {TOKEN}");
    let got = call(&h, "GET", "/metrics", "", Credentials::Header(&bearer));
    assert_eq!(got.status, 200);
    assert_eq!(got.version, "");

    let got = call(
        &h,
        "GET",
        "/metrics",
        "",
        Credentials::Header("Bearer wrong"),
    );
    assert_eq!(got.status, 401);
    assert_eq!(got.version, "");
}

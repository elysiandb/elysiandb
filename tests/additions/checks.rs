use std::collections::BTreeSet;
use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use elysiandb::api;
use elysiandb::boot;
use elysiandb::configuration::Config;
use elysiandb::globals;
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::httpd::{Request, RequestCtx};
use elysiandb::log::{self, Options};
use elysiandb::security::{self, BasicUser, Role};
use elysiandb::transaction;

const HOUR: Duration = Duration::from_secs(3600);

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self.0.lock() {
            Ok(mut v) => v.extend_from_slice(buf),
            Err(p) => p.into_inner().extend_from_slice(buf),
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Captured {
    fn text(&self) -> String {
        match self.0.lock() {
            Ok(v) => String::from_utf8_lossy(&v).into_owned(),
            Err(p) => String::from_utf8_lossy(&p.into_inner()).into_owned(),
        }
    }
}

struct RestoreLog;

impl Drop for RestoreLog {
    fn drop(&mut self) {
        log::set_output(None, false);
        let _ = log::configure(&Options::default());
    }
}

fn capture_log() -> (Captured, RestoreLog) {
    let captured = Captured::default();
    let _ = log::configure(&Options::default());
    log::set_output(Some(Box::new(captured.clone())), false);
    (captured, RestoreLog)
}

fn token_config(token: &str) -> Config {
    let mut cfg = Config::default();
    cfg.security.authentication.enabled = true;
    cfg.security.authentication.mode = "token".to_string();
    cfg.security.authentication.token = token.to_string();
    cfg
}

#[test]
fn test_an_example_token_is_reported_at_startup() {
    let _serial = crate::serial();
    let (captured, _restore) = capture_log();

    globals::set_config(Some(Arc::new(token_config("your_secure_token_here"))));
    boot::warn_if_authentication_uses_an_example_token();
    assert!(
        captured
            .text()
            .contains("authentication uses the token of an example configuration"),
        "{}",
        captured.text()
    );

    let (captured, _restore) = capture_log();
    globals::set_config(Some(Arc::new(token_config("a-token-of-our-own"))));
    boot::warn_if_authentication_uses_an_example_token();
    assert!(
        !captured.text().contains("example configuration"),
        "{}",
        captured.text()
    );
}

#[test]
fn test_transaction_ids_are_unique_increasing_and_keep_their_form() {
    let _serial = crate::serial();
    let mut ids = Vec::new();
    for _ in 0..5000 {
        ids.push(transaction::begin_transaction().id);
    }
    for id in &ids {
        let _ = transaction::rollback_transaction(id);
    }

    let unique: BTreeSet<&String> = ids.iter().collect();
    assert_eq!(unique.len(), ids.len(), "two transactions shared an id");
    for pair in ids.windows(2) {
        assert!(pair[0] < pair[1], "{} then {}", pair[0], pair[1]);
    }
    for id in &ids {
        let (head, tail) = id.split_once('.').unwrap_or(("", ""));
        assert!(
            head.len() == 14
                && tail.len() == 9
                && head.bytes().all(|b| b.is_ascii_digit())
                && tail.bytes().all(|b| b.is_ascii_digit()),
            "unexpected id form {id}"
        );
    }
}

fn session_get(
    h: &elysiandb::httpd::Handler,
    path: &str,
    username: &str,
    role: Role,
) -> (u16, String) {
    if !security::basic_user_exists(username.as_bytes()) {
        let _ = security::create_basic_user(&BasicUser {
            username: username.as_bytes().to_vec(),
            password: format!("{username}-password").into_bytes(),
            role: role.clone(),
        });
    }
    let s = security::create_session(username.as_bytes(), role, HOUR).unwrap_or_default();

    let mut req = Request::new();
    req.header.set_method("GET");
    req.set_request_uri(path);
    req.header.set_cookie(security::SESSION_COOKIE_NAME, &s.id);
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    h(&mut ctx);

    (
        ctx.response.status_code(),
        String::from_utf8_lossy(ctx.response.body()).into_owned(),
    )
}

#[test]
fn test_exists_checks_the_read_access_of_the_document() {
    let _setup = crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = false;
        cfg.api.schema.enabled = false;
        cfg.security.authentication.enabled = true;
        cfg.security.authentication.mode = "user".to_string();
    });
    let mut doc = Map::from([("id".to_string(), Value::String("n1".to_string()))]);
    api::write_entity(b"notes", &mut doc);

    for (name, role) in [("admin", Role::admin()), ("reader", Role::user())] {
        if !security::basic_user_exists(name.as_bytes()) {
            let _ = security::create_basic_user(&BasicUser {
                username: name.as_bytes().to_vec(),
                password: format!("{name}-password").into_bytes(),
                role,
            });
        }
    }
    if let Err(err) = elysiandb::acl::init_acl() {
        panic!("cannot initialise the access lists: {err:?}");
    }

    let h = boot::new_http_handler(boot::new_router());
    let (status, body) = session_get(&h, "/api/notes/n1/exists", "admin", Role::admin());
    assert_eq!((status, body.as_str()), (200, r#"{"exists": true}"#));

    let (status, body) = session_get(&h, "/api/notes/n1/exists", "reader", Role::user());
    assert_eq!((status, body.as_str()), (403, "Access denied"));

    let (status, body) = session_get(&h, "/api/notes/missing/exists", "reader", Role::user());
    assert_eq!((status, body.as_str()), (200, r#"{"exists": false}"#));
}

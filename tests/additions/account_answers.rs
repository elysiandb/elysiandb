use std::sync::mpsc;
use std::time::Duration;

use elysiandb::boot;
use elysiandb::security::{self, Role};
use elysiandb::transport::http::api::security as http_security;

use crate::together::{
    Answer, accepts, add_account, answer, interleave, request, setup, setup_with, store_document,
};

const NAME: &str = "bob";
const PASSWORD: &str = "password-one";
const NEXT_PASSWORD: &str = "password-two";
const OTHER_PASSWORD: &str = "password-three";
const HOUR: Duration = Duration::from_secs(3600);

fn session(name: &str, role: Role) -> String {
    security::create_session(name.as_bytes(), role, HOUR)
        .expect("session")
        .id
}

fn change_own_password(id: &str) -> Answer {
    let mut ctx = request(
        "PUT",
        "/api/security/user/bob/password",
        r#"{"password":"password-two"}"#,
        id,
    );
    ctx.set_user_value("user_name", NAME.as_bytes().to_vec());
    http_security::change_user_password_controller(&mut ctx);
    answer(ctx)
}

fn create_account(password: &str, id: &str) -> Answer {
    let body = format!(r#"{{"username":"{NAME}","password":"{password}","role":"user"}}"#);
    let mut ctx = request("POST", "/api/security/user", &body, id);
    http_security::create_user_controller(&mut ctx);
    answer(ctx)
}

#[test]
fn test_an_ended_session_is_answered_unauthorized() {
    let _s = crate::serial();
    let mut unauthorized = 0;
    for n in 1.. {
        assert!(n < 40, "the request never ended");
        let store = setup();
        add_account(NAME, PASSWORD, Role::admin());
        let own = session(NAME, Role::admin());

        let (got, stopped) = interleave(
            &store,
            n,
            move || change_own_password(&own),
            || {
                security::change_user_password(NAME.as_bytes(), OTHER_PASSWORD.as_bytes())
                    .expect("password");
            },
        );
        if !stopped {
            break;
        }

        assert!(
            got.status == 401 || got.status == 403,
            "stop {n}: {} {}",
            got.status,
            got.body
        );
        assert!(got.body.is_empty(), "stop {n}: {}", got.body);
        assert_eq!(got.content_type, "application/json", "stop {n}");
        assert!(accepts(NAME, OTHER_PASSWORD), "stop {n}");
        assert!(!accepts(NAME, NEXT_PASSWORD), "stop {n}");
        unauthorized += usize::from(got.status == 401);
    }
    assert!(unauthorized > 0, "the request was never answered 401");
}

#[test]
fn test_a_second_account_of_a_name_is_answered_conflict() {
    let _s = crate::serial();
    let mut stops = 0;
    for n in 1.. {
        assert!(n < 40, "the request never ended");
        let store = setup_with(|cfg| cfg.api.schema.enabled = true);
        let admin = session("admin", Role::admin());

        let (other_tx, other) = mpsc::channel();
        let first_id = admin.clone();
        let (first, stopped) = interleave(
            &store,
            n,
            move || create_account(PASSWORD, &first_id),
            move || {
                let _ = other_tx.send(create_account(NEXT_PASSWORD, &admin));
            },
        );
        if !stopped {
            break;
        }
        stops += 1;

        let second = other.try_recv().expect("the second answer");
        let mut statuses = [first.status, second.status];
        statuses.sort_unstable();
        assert_eq!(statuses, [200, 409], "stop {n}");
        let (kept, refused) = if first.status == 200 {
            (PASSWORD, second)
        } else {
            (NEXT_PASSWORD, first)
        };
        assert_eq!(
            refused.body, r#"{"error":"user already exists"}"#,
            "stop {n}"
        );
        assert!(accepts(NAME, kept), "stop {n}");
    }
    assert!(stops > 0, "the request was never stopped");
}

#[test]
fn test_a_name_held_by_a_null_document_is_answered_conflict() {
    let _s = crate::serial();
    let _store = setup();
    store_document(NAME, None);
    let admin = session("admin", Role::admin());

    let got = create_account(PASSWORD, &admin);

    assert_eq!(got.status, 409, "{}", got.body);
    assert_eq!(got.body, r#"{"error":"user already exists"}"#);
}

fn served(method: &str, uri: &str, body: &str, id: &str) -> Answer {
    let handler = boot::new_http_handler(boot::new_router());
    let mut ctx = request(method, uri, body, id);
    handler(&mut ctx);
    answer(ctx)
}

#[test]
fn test_a_refused_account_write_keeps_the_refusal_answer() {
    let _s = crate::serial();
    let requests = [
        (
            "POST",
            "/api/security/user",
            r#"{"username":"ann","password":"password-one","role":"user"}"#,
        ),
        (
            "PUT",
            "/api/security/user/bob/password",
            r#"{"password":"password-two"}"#,
        ),
        ("PUT", "/api/security/user/bob/role", r#"{"role":"admin"}"#),
        ("DELETE", "/api/security/user/bob", ""),
    ];
    let full = (libc::ENOSPC, 507, r#"{"error":"disk full"}"#);
    let broken = (libc::EIO, 503, r#"{"error":"storage write failed"}"#);
    let cases = requests
        .iter()
        .map(|request| (*request, full))
        .chain([(requests[1], broken)]);

    for ((method, uri, sent), (errno, status, body)) in cases {
        let store = setup();
        add_account(NAME, PASSWORD, Role::user());
        let admin = session("admin", Role::admin());
        store.reads.fail_writes(errno);

        let got = served(method, uri, sent, &admin);

        assert_eq!(got.status, status, "{method} {uri}: {}", got.body);
        assert_eq!(got.body, body, "{method} {uri}");
    }
}

use std::time::Duration;

use elysiandb::boot;
use elysiandb::security::{self, Role};

use crate::together::{add_account, answer, request, role_of, setup};

fn answered(method: &str, uri: &str, body: &str, id: &str) -> (u16, String) {
    let handler = boot::new_http_handler(boot::new_router());
    let mut ctx = request(method, uri, body, id);
    handler(&mut ctx);
    let got = answer(ctx);
    (got.status, got.body)
}

#[test]
fn test_a_delete_address_holding_a_number_sign_is_answered_not_found() {
    let _s = crate::serial();
    let _store = setup();
    add_account("bob", "password-one", Role::user());
    let admin = security::create_session(b"admin", Role::admin(), Duration::from_secs(3600))
        .expect("session")
        .id;
    for (method, uri, body) in [
        ("POST", "/api/book", r#"{"id":"b1"}"#),
        ("PUT", "/kv/shelf", "full"),
    ] {
        let got = answered(method, uri, body, &admin);
        assert!(got.0 == 200 || got.0 == 204, "{method} {uri}: {}", got.1);
    }
    let kept = ["/api/security/user/bob", "/api/book/b1", "/kv/shelf"];
    let before: Vec<_> = kept
        .iter()
        .map(|uri| answered("GET", uri, "", &admin))
        .collect();

    for uri in [
        "/api/security/user/bob#1",
        "/api/security/user/bob#",
        "/api/security/user/bob?x=#",
        "/api/book#1",
        "/api/book#",
        "/api/book/b1#",
        "/kv/shelf#x",
        "/kv/shelf#",
    ] {
        let got = answered("DELETE", uri, "", &admin);

        assert_eq!(got.0, 404, "{uri}: {}", got.1);
    }

    for (uri, before) in kept.iter().zip(before) {
        assert_eq!(before.0, 200, "{uri}: {}", before.1);
        assert_eq!(answered("GET", uri, "", &admin), before, "{uri}");
    }
    assert!(role_of("bob").is_some());

    for uri in ["/kv/shelf", "/api/book/b1", "/api/security/user/bob"] {
        let got = answered("DELETE", uri, "", &admin);

        assert!(got.0 == 200 || got.0 == 204, "{uri}: {} {}", got.0, got.1);
    }
    assert!(role_of("bob").is_none());
}

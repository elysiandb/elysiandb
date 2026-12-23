use std::sync::Arc;
use std::time::Instant;

use elysiandb::security::{self, Role};

use crate::together::{
    Answer, Store, add_account, interleave, log_in, session_is_accepted, setup, store_document,
};

const NAME: &str = "bob";
const PASSWORD: &str = "password-one";
const NEXT_PASSWORD: &str = "password-two";

fn login_around(change: fn(), check: impl Fn(&Store, usize, &Answer)) {
    let _s = crate::serial();
    let mut stops = 0;
    for n in 1.. {
        assert!(n < 40, "the login never ended");
        let store = setup();
        add_account(NAME, PASSWORD, Role::admin());

        let (got, stopped) = interleave(&store, n, || log_in(NAME, PASSWORD), change);
        if !stopped {
            break;
        }
        stops += 1;

        if got.status == 200 {
            assert!(
                !session_is_accepted(&got.cookie),
                "stop {n}: the session is still accepted"
            );
        } else {
            assert_eq!(got.status, 401, "stop {n}: {}", got.body);
            assert!(got.cookie.is_empty(), "stop {n}: a cookie was sent");
        }
        assert_eq!(security::active_session_count(), 0, "stop {n}");
        check(&store, n, &got);
    }
    assert!(stops > 0, "the login was never stopped");
}

fn expect_a_refusal_at_the_first_stop(n: usize, got: &Answer) {
    if n == 1 {
        assert_eq!(got.status, 401, "{}", got.body);
        assert!(got.cookie.is_empty(), "a cookie was sent");
        assert!(got.body.is_empty(), "{}", got.body);
    }
}

#[test]
fn test_a_login_follows_the_password_in_force() {
    login_around(
        || {
            security::change_user_password(NAME.as_bytes(), NEXT_PASSWORD.as_bytes())
                .expect("password");
        },
        |_, n, got| expect_a_refusal_at_the_first_stop(n, got),
    );
}

#[test]
fn test_a_login_follows_the_removal_of_the_account() {
    login_around(
        || security::delete_basic_user(NAME.as_bytes()).expect("delete"),
        |_, n, got| expect_a_refusal_at_the_first_stop(n, got),
    );
}

#[test]
fn test_a_login_follows_the_role_of_the_account() {
    login_around(
        || security::change_user_role(NAME.as_bytes(), b"user").expect("role"),
        |_, n, got| expect_a_refusal_at_the_first_stop(n, got),
    );
}

struct FrozenClock;

impl Drop for FrozenClock {
    fn drop(&mut self) {
        security::set_login_clock(None);
    }
}

fn freeze_the_login_clock() -> FrozenClock {
    let now = Instant::now();
    security::set_login_clock(Some(Arc::new(move || now)));
    FrozenClock
}

#[test]
fn test_a_login_that_cannot_read_the_account_is_refused_and_counted() {
    let _s = crate::serial();
    let store = setup();
    add_account(NAME, PASSWORD, Role::admin());
    let _clock = freeze_the_login_clock();
    let unknown = log_in("nobody", PASSWORD);
    assert_eq!(unknown.status, 401);

    for attempt in 1..20 {
        store.reads.fail_nth_of_this_thread(2);
        let got = log_in(NAME, PASSWORD);

        assert_eq!(got.status, unknown.status, "attempt {attempt}");
        assert_eq!(got.body, unknown.body, "attempt {attempt}");
        assert!(
            got.cookie.is_empty(),
            "attempt {attempt}: a cookie was sent"
        );
    }

    assert_eq!(security::active_session_count(), 0);
    assert_eq!(log_in(NAME, PASSWORD).status, 429);
}

#[test]
fn test_an_account_that_cannot_be_read_answers_like_an_unknown_one() {
    let _s = crate::serial();
    let _store = setup();
    add_account(NAME, PASSWORD, Role::admin());
    let unknown = log_in("nobody", PASSWORD);

    store_document(NAME, None);
    let got = log_in(NAME, PASSWORD);

    assert_eq!(got.status, unknown.status);
    assert_eq!(got.body, unknown.body);
    assert!(got.cookie.is_empty(), "a cookie was sent");
}

use std::time::Duration;

use elysiandb::security::{self, BasicHashedUser, Role};

use crate::together::{add_account, setup};

const NAME: &str = "bob";
const PASSWORD: &str = "password-one";
const HOUR: Duration = Duration::from_secs(3600);

fn verified() -> BasicHashedUser {
    security::authenticate_user(NAME.as_bytes(), PASSWORD.as_bytes()).expect("verified")
}

fn assert_no_session(account: &BasicHashedUser) {
    let opened = security::create_verified_session(account, HOUR).expect("no error");
    assert!(opened.is_none(), "a session was opened");
    assert_eq!(security::active_session_count(), 0);
}

#[test]
fn test_a_verified_account_opens_a_session() {
    let _s = crate::serial();
    let _store = setup();
    add_account(NAME, PASSWORD, Role::admin());
    let account = verified();

    let session = security::create_verified_session(&account, HOUR)
        .expect("no error")
        .expect("session");

    assert_eq!(session.role, Role::admin());
    assert_eq!(
        session.credentials,
        security::credentials_fingerprint(account.password.as_bytes())
    );
    assert!(
        security::get_session(session.id.as_bytes())
            .expect("sessions")
            .is_some()
    );
}

#[test]
fn test_a_new_password_needs_a_new_verification() {
    let _s = crate::serial();
    let _store = setup();
    add_account(NAME, PASSWORD, Role::admin());
    let account = verified();

    security::change_user_password(NAME.as_bytes(), b"password-two").expect("password");

    assert_no_session(&account);
}

#[test]
fn test_a_deleted_account_opens_no_session() {
    let _s = crate::serial();
    let _store = setup();
    add_account(NAME, PASSWORD, Role::admin());
    let account = verified();

    security::delete_basic_user(NAME.as_bytes()).expect("delete");

    assert_no_session(&account);
}

#[test]
fn test_a_session_takes_the_role_of_the_account() {
    let _s = crate::serial();
    let _store = setup();
    add_account(NAME, PASSWORD, Role::user());
    let account = verified();
    security::change_user_role(NAME.as_bytes(), b"admin").expect("role");

    let session = security::create_verified_session(&account, HOUR)
        .expect("no error")
        .expect("session");

    assert_eq!(session.role, Role::admin());
}

#[test]
fn test_a_verified_admin_without_the_role_opens_no_session() {
    let _s = crate::serial();
    let _store = setup();
    add_account(NAME, PASSWORD, Role::admin());
    let account = verified();

    security::change_user_role(NAME.as_bytes(), b"user").expect("role");

    assert_no_session(&account);
}

#[test]
fn test_an_account_that_cannot_be_read_opens_no_session() {
    let _s = crate::serial();
    let store = setup();
    add_account(NAME, PASSWORD, Role::admin());
    let account = verified();

    store.reads.fail_all();

    assert_no_session(&account);
}

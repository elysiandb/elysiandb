use elysiandb::api;
use elysiandb::security::{self, Role};

use crate::together::{
    Store, add_account, capture_log, give_rights, has_rights, open_session, serve, setup,
};

const NAME: &str = "bob";
const PASSWORD: &str = "password-one";
const ENTITY_ROUTE: &str = "/api/items";
const ADMIN_ROUTE: &str = "/api/security/user";
const REPORT: &str = "the sessions of an account could not be removed from the sessions file: an old session can only work with the current password and role of the account";

fn assert_statuses(cookie: &str, expected: u16, moment: &str) {
    for route in [ENTITY_ROUTE, ADMIN_ROUTE] {
        let got = serve("GET", route, "", cookie);
        assert_eq!(got.status, expected, "{moment} {route}: {}", got.body);
    }
}

fn change_while_sessions_cannot_be_saved(
    method: &str,
    uri: &str,
    body: &str,
    then: impl Fn(),
) -> Store {
    let store = setup();
    add_account(NAME, PASSWORD, Role::admin());
    api::add_entity_type(b"items");
    let admin = open_session("admin", Role::admin());
    let earlier = open_session(NAME, Role::admin());
    assert_statuses(&earlier, 200, "before the change");
    store.block_sessions_writes();
    let (logs, _restore) = capture_log();

    let got = serve(method, uri, body, &admin);

    assert_eq!(got.status, 200, "{}", got.body);
    assert!(got.body.is_empty(), "{}", got.body);
    then();
    assert_statuses(&earlier, 401, "after the change");
    store.restart();
    assert_statuses(&earlier, 401, "after a restart");

    let text = logs.text();
    assert!(
        text.lines().any(|line| {
            line.contains("level=ERROR")
                && line.contains("component=security")
                && line.contains(REPORT)
                && line.contains("user=bob")
                && line.contains("sessions.json")
        }),
        "no report: {text}"
    );
    for id in [&admin, &earlier] {
        assert!(!text.contains(id.as_str()), "a token is logged");
        assert!(
            !text.contains(&security::hash_session_id(id.as_bytes())),
            "a token hash is logged"
        );
    }
    store
}

#[test]
fn test_a_removed_role_ends_the_earlier_session_when_sessions_cannot_be_saved() {
    let _s = crate::serial();
    change_while_sessions_cannot_be_saved(
        "PUT",
        "/api/security/user/bob/role",
        r#"{"role":"user"}"#,
        || {},
    );
}

#[test]
fn test_a_new_password_ends_the_earlier_session_when_sessions_cannot_be_saved() {
    let _s = crate::serial();
    change_while_sessions_cannot_be_saved(
        "PUT",
        "/api/security/user/bob/password",
        r#"{"password":"password-two"}"#,
        || {},
    );
}

#[test]
fn test_a_deleted_account_ends_the_earlier_session_when_sessions_cannot_be_saved() {
    let _s = crate::serial();
    change_while_sessions_cannot_be_saved("DELETE", "/api/security/user/bob", "", || {});
}

#[test]
fn test_an_account_created_again_takes_neither_the_earlier_session_nor_the_earlier_rights() {
    let _s = crate::serial();
    change_while_sessions_cannot_be_saved("DELETE", "/api/security/user/bob", "", || {
        add_account(NAME, PASSWORD, Role::admin());
        assert!(!has_rights(NAME, "items"), "the earlier rights are back");
    });
}

#[test]
fn test_the_rights_of_a_deleted_account_are_removed() {
    let _s = crate::serial();
    let _store = setup();
    add_account(NAME, PASSWORD, Role::user());
    give_rights(NAME, "items");

    security::delete_basic_user(NAME.as_bytes()).expect("delete");

    assert!(!has_rights(NAME, "items"));
}

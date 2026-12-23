use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;

use elysiandb::acl;
use elysiandb::boot;
use elysiandb::cmd;
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::security::{self, Role, SecurityError};
use elysiandb::storage;
use elysiandb::sync::Mutex;
use elysiandb::transport::http::api::security::user_error_status;

use crate::together::{
    Store, accepts, add_account, answer, request, role_of, session_is_accepted, setup,
    store_document, stored_document,
};

const PASSWORD: &str = "password-one";
const HOUR: Duration = Duration::from_secs(3600);

fn session(name: &str, role: Role) -> String {
    security::create_session(name.as_bytes(), role, HOUR)
        .expect("session")
        .id
}

fn answered(method: &str, uri: &str, body: &str, id: &str) -> (u16, String) {
    let handler = boot::new_http_handler(boot::new_router());
    let mut ctx = request(method, uri, body, id);
    handler(&mut ctx);
    let got = answer(ctx);
    (got.status, got.body)
}

fn store_broken(name: &str) {
    storage::engine()
        .expect("engine")
        .update(|tx| {
            tx.put_bytes(
                security::USER_ENTITY.as_bytes(),
                name.as_bytes(),
                b"{broken".to_vec(),
                None,
            )
        })
        .expect("document");
}

fn incomplete_admin(name: &str) -> Map {
    [("id", name), ("username", name), ("role", "admin")]
        .into_iter()
        .map(|(k, v)| (k.to_string(), Value::String(v.to_string())))
        .collect()
}

#[test]
fn test_an_account_whose_document_cannot_be_read_from_disk_is_kept() {
    let _s = crate::serial();
    let store = setup();
    add_account("ann", PASSWORD, Role::user());
    store.reads.fail_reads(libc::EIO);

    let removed = security::delete_basic_user(b"ann");

    let refusal = removed.expect_err("a refusal");
    assert!(
        matches!(refusal, SecurityError::AccountNotRead),
        "{refusal}"
    );
    assert_eq!(user_error_status(&refusal), 503);
    assert_eq!(
        refusal.to_string(),
        "the account could not be read: nothing was deleted, check the disk and try again, or restore a backup"
    );
    store.reads.restore_reads();
    assert!(accepts("ann", PASSWORD));
    security::delete_basic_user(b"ann").expect("a second try");
    assert_eq!(role_of("ann"), None);
}

#[test]
fn test_an_incomplete_account_is_not_an_administrator() {
    let _s = crate::serial();
    let _store = setup();
    store_document("ops", Some(&incomplete_admin("ops")));

    let demoted = security::change_user_role(b"admin", b"user");
    assert!(
        matches!(demoted, Err(SecurityError::LastAdmin)),
        "{demoted:?}"
    );

    store_document("admin", Some(&incomplete_admin("admin")));
    security::delete_basic_user(b"ops").expect("removal");

    assert!(stored_document("ops").is_none());
}

#[test]
fn test_the_name_of_an_unreadable_account_stays_taken() {
    let _s = crate::serial();
    let store = setup();
    add_account("ann", PASSWORD, Role::user());
    add_account("zoe", PASSWORD, Role::user());
    store_broken("ann");
    let admin = session("admin", Role::admin());
    let body = format!(r#"{{"username":"ann","password":"{PASSWORD}","role":"user"}}"#);

    let got = answered("POST", "/api/security/user", &body, &admin);

    assert_eq!(got, (409, r#"{"error":"user already exists"}"#.to_string()));
    assert!(security::basic_user_exists(b"ann"));
    store.reads.fail_reads(libc::EIO);
    assert!(security::basic_user_exists(b"zoe"));
}

fn unreadable_with_leftovers(name: &str) -> (Store, String) {
    let store = setup();
    let admin = session("admin", Role::admin());
    let (status, body) = answered("POST", "/api/book", r#"{"id":"b1"}"#, &admin);
    assert_eq!(status, 200, "{body}");
    add_account(name, PASSWORD, Role::user());
    acl::init_acl().expect("rights");
    session(name, Role::user());
    assert!(has_rights(name));
    assert_eq!(security::active_session_count(), 2);
    store_broken(name);
    (store, admin)
}

fn has_rights(name: &str) -> bool {
    acl::get_acl_entity_for_username(b"book", name.as_bytes())
        .unwrap()
        .is_some()
}

fn assert_gone_with_its_leftovers(name: &str) {
    assert!(stored_document(name).is_none());
    assert!(!has_rights(name));
    assert_eq!(security::active_session_count(), 1);
}

#[test]
fn test_deleting_an_unreadable_account_removes_its_sessions_and_rights() {
    let _s = crate::serial();
    let (_store, admin) = unreadable_with_leftovers("ann");

    let got = answered("DELETE", "/api/security/user/ann", "", &admin);

    assert_eq!(got.0, 200, "{}", got.1);
    assert_gone_with_its_leftovers("ann");
}

struct Hooks {
    stdin: Option<cmd::Input>,
    printf: Option<cmd::PrintfHook>,
}

impl Drop for Hooks {
    fn drop(&mut self) {
        cmd::set_stdin(self.stdin.take());
        cmd::set_printf(self.printf.take());
    }
}

#[test]
fn test_the_command_deleting_an_unreadable_account_removes_its_sessions_and_rights() {
    let _s = crate::serial();
    let (_store, _) = unreadable_with_leftovers("ann");
    let printed = Arc::new(Mutex::new(Vec::new()));
    let sink = printed.clone();
    let _hooks = Hooks {
        stdin: cmd::set_stdin(Some(Box::new(Cursor::new(b"ann\n".to_vec())))),
        printf: cmd::set_printf(Some(Box::new(move |text: &[u8]| {
            sink.lock().extend_from_slice(text);
        }))),
    };
    let _ = cmd::take_failed();

    cmd::delete_user();

    let text = String::from_utf8_lossy(&printed.lock()).into_owned();
    assert!(text.contains("User 'ann' deleted successfully."), "{text}");
    assert!(!cmd::take_failed());
    assert_gone_with_its_leftovers("ann");
}

#[test]
fn test_a_signed_in_administrator_deletes_another_unreadable_account() {
    let _s = crate::serial();
    let _store = setup();
    add_account("ops", PASSWORD, Role::admin());
    add_account("ann", PASSWORD, Role::user());
    store_broken("ann");
    let login = format!(r#"{{"username":"ops","password":"{PASSWORD}"}}"#);
    let handler = boot::new_http_handler(boot::new_router());
    let mut ctx = request("POST", "/api/security/login", &login, "");
    handler(&mut ctx);
    assert_eq!(ctx.response.status_code(), 200);
    let cookie = String::from_utf8_lossy(ctx.response.header.peek("Set-Cookie")).into_owned();
    let id = cookie
        .split(';')
        .next()
        .and_then(|pair| pair.split_once('='))
        .map(|(_, value)| value.to_string())
        .expect("session cookie");

    let got = answered("DELETE", "/api/security/user/ann", "", &id);

    assert_eq!(got.0, 200, "{}", got.1);
    assert!(stored_document("ann").is_none());
    assert!(session_is_accepted(&id));
}

#[test]
fn test_a_disk_failure_between_the_list_and_the_deletion_removes_nothing() {
    let _s = crate::serial();
    let store = setup();
    add_account("ops", PASSWORD, Role::admin());
    add_account("lost-account", PASSWORD, Role::user());
    let admin = session("ops", Role::admin());
    let listed = answered("GET", "/api/security/user", "", &admin);
    assert_eq!(listed.0, 200, "{}", listed.1);
    assert!(listed.1.contains("lost-account"), "{}", listed.1);
    store.reads.fail_reads_of(b"lost-account");

    let got = answered("DELETE", "/api/security/user/lost-account", "", &admin);

    assert_eq!(got.0, 503, "{}", got.1);
    assert!(
        got.1
            .contains("the account could not be read: nothing was deleted"),
        "{}",
        got.1
    );
    store.reads.restore_reads();
    assert!(accepts("lost-account", PASSWORD));
}

#[test]
fn test_another_unreadable_account_is_skipped_when_a_role_changes() {
    let _s = crate::serial();
    let _store = setup();
    add_account("broken", PASSWORD, Role::user());
    add_account("ops", PASSWORD, Role::admin());
    store_broken("broken");
    let admin = session("ops", Role::admin());

    let got = answered(
        "PUT",
        "/api/security/user/admin/role",
        r#"{"role":"user"}"#,
        &admin,
    );

    assert_eq!(got.0, 200, "{}", got.1);
    assert_eq!(role_of("admin").as_deref(), Some("user"));
}

#[test]
fn test_an_unreadable_account_is_not_a_remaining_administrator() {
    let _s = crate::serial();
    let _store = setup();
    add_account("broken", PASSWORD, Role::admin());
    store_broken("broken");
    let admin = session("admin", Role::admin());

    let got = answered(
        "PUT",
        "/api/security/user/admin/role",
        r#"{"role":"user"}"#,
        &admin,
    );

    assert_eq!(
        got,
        (
            409,
            r#"{"error":"at least one admin user must remain"}"#.to_string()
        )
    );
    assert_eq!(role_of("admin").as_deref(), Some("admin"));
}

#[test]
fn test_another_unreadable_account_is_skipped_when_an_administrator_is_deleted() {
    let _s = crate::serial();
    let _store = setup();
    add_account("aaa", PASSWORD, Role::user());
    add_account("zed", PASSWORD, Role::admin());
    add_account("ops", PASSWORD, Role::admin());
    security::change_user_role(b"admin", b"user").expect("role");
    store_broken("aaa");
    let admin = session("ops", Role::admin());

    let got = answered("DELETE", "/api/security/user/zed", "", &admin);

    assert_eq!(got.0, 200, "{}", got.1);
    assert!(stored_document("zed").is_none());
}

#[test]
fn test_the_sessions_stay_open_when_an_account_cannot_be_read() {
    let _s = crate::serial();
    let store = setup();
    add_account("lost-account", PASSWORD, Role::user());
    let own = session("lost-account", Role::user());
    let admin = session("admin", Role::admin());
    store.reads.fail_reads_of(b"lost-account");

    let removed = answered("DELETE", "/api/security/user/lost-account", "", &admin);
    assert_eq!(removed.0, 503, "{}", removed.1);
    let changed = answered(
        "PUT",
        "/api/security/user/lost-account/role",
        r#"{"role":"admin"}"#,
        &admin,
    );
    assert_eq!(changed.0, 500, "{}", changed.1);
    let renewed = answered(
        "PUT",
        "/api/security/user/lost-account/password",
        r#"{"password":"password-two"}"#,
        &admin,
    );
    assert_eq!(renewed.0, 500, "{}", renewed.1);

    store.reads.restore_reads();
    assert!(session_is_accepted(&own));
    assert_eq!(role_of("lost-account").as_deref(), Some("user"));
    assert!(accepts("lost-account", PASSWORD));
}

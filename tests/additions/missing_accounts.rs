use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;

use elysiandb::acl;
use elysiandb::boot;
use elysiandb::cmd;
use elysiandb::security::{self, Role};
use elysiandb::sync::Mutex;

use crate::together::{
    Store, add_account, answer, request, setup, store_document, stored_document,
};

const PASSWORD: &str = "password-one";
const HOUR: Duration = Duration::from_secs(3600);
const MISSING: &str = r#"{"error":"user 'ann' not found"}"#;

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

fn has_rights(name: &str) -> bool {
    acl::get_acl_entity_for_username(b"book", name.as_bytes())
        .unwrap()
        .is_some()
}

fn with_leftovers_of(name: &str) -> (Store, String) {
    let store = setup();
    let admin = session("admin", Role::admin());
    let (status, body) = answered("POST", "/api/book", r#"{"id":"b1"}"#, &admin);
    assert_eq!(status, 200, "{body}");
    add_account(name, PASSWORD, Role::user());
    acl::init_acl().expect("rights");
    session(name, Role::user());
    elysiandb::storage::engine()
        .expect("engine")
        .update(|tx| {
            tx.delete(security::USER_ENTITY.as_bytes(), name.as_bytes());
            Ok(())
        })
        .expect("removal");
    assert!(stored_document(name).is_none());
    assert!(has_rights(name));
    assert_eq!(security::active_session_count(), 2);
    (store, admin)
}

#[test]
fn test_a_missing_account_is_answered_not_found_and_its_leftovers_are_removed() {
    let _s = crate::serial();
    let (_store, admin) = with_leftovers_of("ann");

    for _ in 0..2 {
        let got = answered("DELETE", "/api/security/user/ann", "", &admin);

        assert_eq!(got, (404, MISSING.to_string()));
        assert!(!has_rights("ann"));
        assert_eq!(security::active_session_count(), 1);
    }
}

#[test]
fn test_an_account_that_cannot_be_read_is_deleted() {
    let _s = crate::serial();
    let _store = setup();
    add_account("ann", PASSWORD, Role::user());
    store_document("ann", None);
    let admin = session("admin", Role::admin());

    let got = answered("DELETE", "/api/security/user/ann", "", &admin);

    assert_eq!(got.0, 200, "{}", got.1);
    assert!(stored_document("ann").is_none());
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
fn test_the_command_reports_a_missing_account_and_removes_its_leftovers() {
    let _s = crate::serial();
    let (_store, _) = with_leftovers_of("ann");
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
    assert!(text.contains(r#"user "ann" not found"#), "{text}");
    assert!(!text.contains("deleted successfully"), "{text}");
    assert!(cmd::take_failed());
}

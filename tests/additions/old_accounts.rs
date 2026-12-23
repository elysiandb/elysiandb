use std::io::{self, Cursor};
use std::time::Duration;

use elysiandb::backup;
use elysiandb::boot;
use elysiandb::cmd;
use elysiandb::gocompat::time::Time;
use elysiandb::security::{self, Role};
use elysiandb::storage;

use crate::together::{Store, accepts, add_account, answer, request, role_of, setup};

const PASSWORD: &str = "password-one";
const NEXT_PASSWORD: &str = "password-two";
const NAME: &str = "bob#1";
const ADDRESS: &str = "/api/security/user/bob%231";

fn answered(method: &str, uri: &str, body: &str, id: &str) -> (u16, String) {
    let handler = boot::new_http_handler(boot::new_router());
    let mut ctx = request(method, uri, body, id);
    handler(&mut ctx);
    let got = answer(ctx);
    (got.status, got.body)
}

fn with_old_account(role: Role) -> (Store, String) {
    let store = setup();
    security::validate_username(NAME.as_bytes()).expect("an allowed name");
    add_account(NAME, PASSWORD, role);
    add_account("bob", PASSWORD, Role::user());
    let admin = security::create_session(b"admin", Role::admin(), Duration::from_secs(3600))
        .expect("session")
        .id;
    (store, admin)
}

#[test]
fn test_an_account_with_a_number_sign_is_served_after_a_server_start() {
    let _s = crate::serial();
    let (_store, admin) = with_old_account(Role::user());
    storage::close().expect("closed");

    boot::init_db();
    security::init_admin_user_if_not_exists().expect("default admin");

    assert!(accepts(NAME, PASSWORD));
    let got = answered("GET", ADDRESS, "", &admin);
    assert_eq!(
        got,
        (200, r#"{"username":"bob#1","role":"user"}"#.to_string())
    );
}

#[test]
fn test_an_account_with_a_number_sign_is_restored_from_a_backup() {
    let _s = crate::serial();
    let (_store, _) = with_old_account(Role::user());
    let mut archive = Vec::new();
    backup::create(&mut archive, Time::now()).expect("archive");
    security::delete_basic_user(NAME.as_bytes()).expect("removal");
    assert_eq!(role_of(NAME), None);

    backup::restore(Cursor::new(archive)).expect("restore");

    assert_eq!(role_of(NAME).as_deref(), Some("user"));
    assert!(accepts(NAME, PASSWORD));
}

#[test]
fn test_an_account_with_a_number_sign_logs_in() {
    let _s = crate::serial();
    let (_store, _) = with_old_account(Role::admin());
    let body = format!(r#"{{"username":"{NAME}","password":"{PASSWORD}"}}"#);

    let got = answered("POST", "/api/security/login", &body, "");

    assert_eq!(got.0, 200, "{}", got.1);
    assert!(got.1.contains(r#""username":"bob#1""#), "{}", got.1);
}

#[test]
fn test_an_account_with_a_number_sign_changes_its_password_through_the_api() {
    let _s = crate::serial();
    let (_store, admin) = with_old_account(Role::user());

    let got = answered(
        "PUT",
        &format!("{ADDRESS}/password"),
        r#"{"password":"password-two"}"#,
        &admin,
    );

    assert_eq!(got.0, 200, "{}", got.1);
    assert!(accepts(NAME, NEXT_PASSWORD));
    assert!(accepts("bob", PASSWORD));
}

#[test]
fn test_an_account_with_a_number_sign_is_deleted_through_the_api() {
    let _s = crate::serial();
    let (_store, admin) = with_old_account(Role::user());

    let got = answered("DELETE", ADDRESS, "", &admin);

    assert_eq!(got.0, 200, "{}", got.1);
    assert_eq!(role_of(NAME), None);
    assert!(accepts("bob", PASSWORD));
}

struct Terminal {
    stdin: Option<cmd::Input>,
    password: Option<cmd::ReadPasswordHook>,
}

impl Drop for Terminal {
    fn drop(&mut self) {
        cmd::set_stdin(self.stdin.take());
        cmd::set_read_password(self.password.take());
    }
}

fn typed(name: &str, command: fn()) -> bool {
    let line = format!("{name}\n").into_bytes();
    let _terminal = Terminal {
        stdin: cmd::set_stdin(Some(Box::new(Cursor::new(line)))),
        password: cmd::set_read_password(Some(Box::new(|_| {
            Ok::<_, io::Error>(NEXT_PASSWORD.as_bytes().to_vec())
        }))),
    };
    let _ = cmd::take_failed();
    command();
    !cmd::take_failed()
}

#[test]
fn test_a_name_with_a_space_typed_to_a_command_changes_neither_account() {
    let _s = crate::serial();
    let _store = setup();
    add_account("a b", PASSWORD, Role::user());
    add_account("a%20b", PASSWORD, Role::user());

    assert!(!typed("a b", cmd::change_password));
    assert!(!typed("a b", cmd::delete_user));

    for name in ["a b", "a%20b"] {
        assert!(accepts(name, PASSWORD), "{name}");
        assert_eq!(role_of(name).as_deref(), Some("user"), "{name}");
    }
}

#[test]
fn test_a_name_with_a_slash_is_reached_by_the_commands() {
    let _s = crate::serial();
    let _store = setup();
    add_account("a/b", PASSWORD, Role::user());
    add_account("a%2Fb", PASSWORD, Role::user());

    assert!(typed("a/b", cmd::change_password));
    assert!(accepts("a/b", NEXT_PASSWORD));
    assert!(accepts("a%2Fb", PASSWORD));

    assert!(typed("a/b", cmd::delete_user));
    assert_eq!(role_of("a/b"), None);
    assert!(accepts("a%2Fb", PASSWORD));
}

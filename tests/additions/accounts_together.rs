use std::time::Duration;

use elysiandb::api;
use elysiandb::configuration::Config;
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::security::{self, Role, SecurityError};
use elysiandb::transport::http::api::security as http_security;

use crate::together::{
    Store, accepts, add_account, answer, give_rights, has_rights, interleave, open_session,
    request, role_of, session_is_accepted, setup, setup_with, store_document, stored_document,
};

const NAME: &str = "bob";
const PASSWORD: &str = "password-one";
const NEXT_PASSWORD: &str = "password-two";
const OTHER_PASSWORD: &str = "password-three";
const HOUR: Duration = Duration::from_secs(3600);

fn at_every_stop<R: Send + 'static>(
    configure: fn(&mut Config),
    prepare: impl Fn(),
    first: fn() -> R,
    second: fn() -> Result<(), SecurityError>,
    check: impl Fn(usize, R, Result<(), SecurityError>),
) {
    let _s = crate::serial();
    let mut stops = 0;
    for n in 1.. {
        assert!(n < 40, "the first call never ended");
        let store: Store = setup_with(configure);
        prepare();

        let (second_result, seen) = std::sync::mpsc::channel();
        let (result, stopped) = interleave(&store, n, first, move || {
            let _ = second_result.send(second());
        });
        if !stopped {
            break;
        }
        stops += 1;
        check(n, result, seen.try_recv().expect("the second result"));
    }
    assert!(stops > 0, "the first call was never stopped");
}

fn admins() -> usize {
    security::list_basic_users()
        .expect("accounts")
        .iter()
        .filter(|u| u.get("role").and_then(Value::as_str) == Some("admin"))
        .count()
}

fn new_password() -> Result<(), SecurityError> {
    security::change_user_password(NAME.as_bytes(), NEXT_PASSWORD.as_bytes())
}

fn remove_account() -> Result<(), SecurityError> {
    security::delete_basic_user(NAME.as_bytes())
}

#[test]
fn test_a_deleted_account_stays_deleted() {
    at_every_stop(
        |_| {},
        || add_account(NAME, PASSWORD, Role::user()),
        new_password,
        remove_account,
        |n, changed, removed| {
            assert!(removed.is_ok(), "stop {n}: {removed:?}");
            assert_eq!(role_of(NAME), None, "stop {n}: the account is back");
            if let Err(err) = changed {
                assert!(matches!(err, SecurityError::UserNotFound(_)), "{err}");
            }
        },
    );
}

#[test]
fn test_a_removed_role_stays_removed() {
    at_every_stop(
        |_| {},
        || add_account(NAME, PASSWORD, Role::admin()),
        new_password,
        || security::change_user_role(NAME.as_bytes(), b"user"),
        |n, changed, removed| {
            assert!(removed.is_ok(), "stop {n}: {removed:?}");
            assert_eq!(role_of(NAME).as_deref(), Some("user"), "stop {n}");
            assert!(changed.is_ok(), "stop {n}: {changed:?}");
            assert!(accepts(NAME, NEXT_PASSWORD), "stop {n}");
        },
    );
}

#[test]
fn test_a_new_password_is_kept_through_a_role_change() {
    at_every_stop(
        |_| {},
        || add_account(NAME, PASSWORD, Role::user()),
        || security::change_user_role(NAME.as_bytes(), b"admin"),
        new_password,
        |n, role, password| {
            assert!(role.is_ok() && password.is_ok(), "stop {n}");
            assert_eq!(role_of(NAME).as_deref(), Some("admin"), "stop {n}");
            assert!(accepts(NAME, NEXT_PASSWORD), "stop {n}");
            assert!(!accepts(NAME, PASSWORD), "stop {n}");
        },
    );
}

fn one_admin_is_refused(
    first: fn() -> Result<(), SecurityError>,
    second: fn() -> Result<(), SecurityError>,
) {
    at_every_stop(
        |_| {},
        || add_account("ops", PASSWORD, Role::admin()),
        first,
        second,
        |n, one, other| {
            assert!(admins() >= 1, "stop {n}: no admin remains");
            assert!(one.is_ok() != other.is_ok(), "stop {n}: {one:?} {other:?}");
            for refused in [one, other].into_iter().filter_map(Result::err) {
                assert!(matches!(refused, SecurityError::LastAdmin), "{refused}");
            }
        },
    );
}

fn demote_default_admin() -> Result<(), SecurityError> {
    security::change_user_role(b"admin", b"user")
}

#[test]
fn test_one_admin_always_remains_after_two_role_changes() {
    one_admin_is_refused(
        || security::change_user_role(b"ops", b"user"),
        demote_default_admin,
    );
}

#[test]
fn test_one_admin_always_remains_after_a_deletion_and_a_role_change() {
    one_admin_is_refused(|| security::delete_basic_user(b"ops"), demote_default_admin);
    one_admin_is_refused(demote_default_admin, || security::delete_basic_user(b"ops"));
}

#[test]
fn test_only_a_complete_admin_account_is_a_remaining_admin() {
    let _s = crate::serial();
    let _store = setup();
    let account = |fields: &[(&str, &str)]| -> Map {
        fields
            .iter()
            .map(|(k, v)| (k.to_string(), Value::String(v.to_string())))
            .collect()
    };
    let without_password = account(&[("id", "ops"), ("username", "ops"), ("role", "admin")]);
    let without_role = account(&[("id", "ops"), ("username", "ops"), ("password", "x")]);

    for document in [None, Some(&without_password), Some(&without_role)] {
        store_document("ops", document);

        let demoted = demote_default_admin();

        assert!(
            matches!(demoted, Err(SecurityError::LastAdmin)),
            "{document:?}: {demoted:?}"
        );
        assert_eq!(role_of("admin").as_deref(), Some("admin"), "{document:?}");
    }
}

#[test]
fn test_an_account_that_cannot_be_read_is_kept_without_another_admin() {
    let _s = crate::serial();
    let _store = setup();
    add_account("ops", PASSWORD, Role::admin());
    demote_default_admin().expect("role");
    store_document("ops", None);

    let removed = security::delete_basic_user(b"ops");

    assert!(
        matches!(removed, Err(SecurityError::LastAdmin)),
        "{removed:?}"
    );
    assert!(stored_document("ops").is_some());
}

#[test]
fn test_an_ended_session_cannot_change_its_password() {
    at_every_stop(
        |_| {},
        || add_account(NAME, PASSWORD, Role::admin()),
        || {
            let session =
                security::create_session(NAME.as_bytes(), Role::admin(), HOUR).expect("session");
            security::change_user_password_keeping_session(
                NAME.as_bytes(),
                NEXT_PASSWORD.as_bytes(),
                session.id.as_bytes(),
            )
        },
        || security::change_user_password(NAME.as_bytes(), OTHER_PASSWORD.as_bytes()),
        |n, _, other| {
            assert!(other.is_ok(), "stop {n}: {other:?}");
            assert!(accepts(NAME, OTHER_PASSWORD), "stop {n}");
            assert!(!accepts(NAME, NEXT_PASSWORD), "stop {n}");
        },
    );
}

#[test]
fn test_a_password_change_needs_the_session_it_names() {
    let _s = crate::serial();
    let _store = setup();
    add_account(NAME, PASSWORD, Role::admin());

    let changed = security::change_user_password_keeping_session(
        NAME.as_bytes(),
        NEXT_PASSWORD.as_bytes(),
        b"no-such-session",
    );

    assert!(changed.is_err(), "{changed:?}");
    assert!(accepts(NAME, PASSWORD));
}

#[test]
fn test_an_account_name_is_created_once() {
    at_every_stop(
        |cfg| cfg.api.schema.enabled = true,
        || {},
        || {
            security::create_basic_user(&security::BasicUser {
                username: NAME.as_bytes().to_vec(),
                password: PASSWORD.as_bytes().to_vec(),
                role: Role::user(),
            })
        },
        || {
            security::create_basic_user(&security::BasicUser {
                username: NAME.as_bytes().to_vec(),
                password: NEXT_PASSWORD.as_bytes().to_vec(),
                role: Role::user(),
            })
        },
        |n, first, second| {
            assert!(
                first.is_ok() != second.is_ok(),
                "stop {n}: {first:?} {second:?}"
            );
            let (kept, refused) = if first.is_ok() {
                (PASSWORD, second)
            } else {
                (NEXT_PASSWORD, first)
            };
            assert!(
                matches!(refused, Err(SecurityError::UserAlreadyExists)),
                "stop {n}: {refused:?}"
            );
            assert!(accepts(NAME, kept), "stop {n}");
        },
    );
}

#[test]
fn test_a_name_held_by_a_null_document_is_free_again_once_deleted() {
    let _s = crate::serial();
    let _store = setup();
    add_account(NAME, PASSWORD, Role::user());
    store_document(NAME, None);
    let account = security::BasicUser {
        username: NAME.as_bytes().to_vec(),
        password: NEXT_PASSWORD.as_bytes().to_vec(),
        role: Role::user(),
    };

    let created = security::create_basic_user(&account);
    assert!(
        matches!(created, Err(SecurityError::UserAlreadyExists)),
        "{created:?}"
    );
    assert_eq!(stored_document(NAME).as_deref(), Some(b"null".as_slice()));

    security::delete_basic_user(NAME.as_bytes()).expect("delete");
    security::create_basic_user(&account).expect("create");

    assert!(accepts(NAME, NEXT_PASSWORD));
}

#[test]
fn test_a_refused_account_write_changes_nothing() {
    let _s = crate::serial();
    let writes: [fn() -> Result<(), SecurityError>; 3] = [
        new_password,
        || security::change_user_role(NAME.as_bytes(), b"admin"),
        remove_account,
    ];

    for (case, write) in writes.into_iter().enumerate() {
        let store = setup();
        add_account(NAME, PASSWORD, Role::user());
        give_rights(NAME, "items");
        let session = open_session(NAME, Role::user());
        store.reads.fail_writes(libc::ENOSPC);
        let mut item = Map::from([("id".to_string(), Value::String("one".to_string()))]);
        api::write_entity(b"items", &mut item);

        let written = write();

        assert!(
            matches!(&written, Err(SecurityError::Storage(cause)) if cause == "disk full"),
            "case {case}: {written:?}"
        );
        assert_eq!(role_of(NAME).as_deref(), Some("user"), "case {case}");
        assert!(accepts(NAME, PASSWORD), "case {case}");
        assert!(session_is_accepted(&session), "case {case}");
        assert!(has_rights(NAME, "items"), "case {case}");
    }
}

#[test]
fn test_an_account_deleted_meanwhile_answers_not_found() {
    let _s = crate::serial();
    let mut not_found = 0;
    for n in 1.. {
        assert!(n < 40, "the request never ended");
        let store = setup();
        add_account(NAME, PASSWORD, Role::user());
        let own = security::create_session(NAME.as_bytes(), Role::user(), HOUR).expect("session");
        let admin = security::create_session(b"admin", Role::admin(), HOUR).expect("admin session");

        let id = admin.id.clone();
        let (got, stopped) = interleave(
            &store,
            n,
            move || {
                let mut ctx = request(
                    "PUT",
                    "/api/security/user/bob/password",
                    r#"{"password":"password-two"}"#,
                    &id,
                );
                ctx.set_user_value("user_name", NAME.as_bytes().to_vec());
                http_security::change_user_password_controller(&mut ctx);
                answer(ctx)
            },
            || security::delete_basic_user(NAME.as_bytes()).expect("delete"),
        );
        if !stopped {
            break;
        }

        assert_eq!(role_of(NAME), None, "stop {n}: the account is back");
        assert!(!session_is_accepted(&own.id), "stop {n}");
        assert_eq!(security::active_session_count(), 1, "stop {n}");
        if got.status != 200 {
            assert_eq!(got.status, 404, "stop {n}: {}", got.body);
            assert_eq!(got.body, r#"{"error":"user 'bob' not found"}"#, "stop {n}");
            not_found += 1;
        }
    }
    assert!(not_found > 0, "the request never saw the deletion");
}

use std::time::Duration;

use elysiandb::acl;
use elysiandb::api;
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::security::{self, BasicUser, Role};
use elysiandb::storage;
use elysiandb::transport::http::api::security as http_security;

use crate::together::{
    Answer, Captured, accepts, add_account, answer, capture_log, give_rights, has_rights,
    open_session, request, role_of, serve, setup,
};

const NAME: &str = "bob";
const PASSWORD: &str = "password-one";
const HOUR: Duration = Duration::from_secs(3600);
const RIGHTS: &str = "items";

fn audits_the_deletion(logs: &Captured) -> bool {
    logs.text().lines().any(|line| {
        line.contains("component=audit")
            && line.contains("msg=\"user deleted\"")
            && line.ends_with("user=bob")
    })
}

fn delete_by_route(id: &str) -> Answer {
    let mut ctx = request("DELETE", "/api/security/user/bob", "", id);
    ctx.set_user_value("user_name", NAME.as_bytes().to_vec());
    http_security::delete_user_by_username_controller(&mut ctx);
    answer(ctx)
}

#[test]
fn test_a_deleted_account_loses_its_rights_when_sessions_cannot_be_saved() {
    let _s = crate::serial();
    let store = setup();
    add_account(NAME, PASSWORD, Role::user());
    give_rights(NAME, RIGHTS);
    let admin = security::create_session(b"admin", Role::admin(), HOUR).expect("admin session");
    security::create_session(NAME.as_bytes(), Role::user(), HOUR).expect("session");
    store.block_sessions_writes();
    let (logs, _restore) = capture_log();

    let got = delete_by_route(&admin.id);

    assert_eq!(got.status, 200, "{}", got.body);
    assert_eq!(role_of(NAME), None);
    assert!(!has_rights(NAME, RIGHTS), "the rights are still there");
    assert!(audits_the_deletion(&logs), "no audit line");
}

#[test]
fn test_a_kept_account_keeps_its_rights() {
    let _s = crate::serial();
    let _store = setup();
    add_account(NAME, PASSWORD, Role::admin());
    give_rights(NAME, RIGHTS);
    security::change_user_role(b"admin", b"user").expect("role");
    let own = security::create_session(NAME.as_bytes(), Role::admin(), HOUR).expect("session");
    let (logs, _restore) = capture_log();

    let got = delete_by_route(&own.id);

    assert_eq!(got.status, 409, "{}", got.body);
    assert_eq!(role_of(NAME).as_deref(), Some("admin"));
    assert!(has_rights(NAME, RIGHTS), "the rights are gone");
    assert!(!audits_the_deletion(&logs), "an audit line");
}

#[test]
fn test_a_deleted_account_loses_its_rights() {
    let _s = crate::serial();
    let _store = setup();
    add_account(NAME, PASSWORD, Role::user());
    give_rights(NAME, RIGHTS);
    let admin = security::create_session(b"admin", Role::admin(), HOUR).expect("admin session");
    let (logs, _restore) = capture_log();

    let got = delete_by_route(&admin.id);

    assert_eq!(got.status, 200, "{}", got.body);
    assert_eq!(role_of(NAME), None);
    assert!(!has_rights(NAME, RIGHTS), "the rights are still there");
    assert!(audits_the_deletion(&logs), "no audit line");
}

#[test]
fn test_a_deletion_that_cannot_be_written_keeps_the_account_and_its_rights() {
    let _s = crate::serial();
    let store = setup();
    add_account(NAME, PASSWORD, Role::user());
    give_rights(NAME, RIGHTS);
    store
        .reads
        .fail_writes_holding(acl::get_acl_entity_id(NAME.as_bytes(), RIGHTS.as_bytes()));

    let removed = security::delete_basic_user(NAME.as_bytes());

    assert!(removed.is_err(), "{removed:?}");
    storage::engine().expect("engine").abandon();
    let _ = storage::close();
    store.reads.accept_writes();
    storage::load_db();
    storage::load_json_db();
    assert_eq!(role_of(NAME).as_deref(), Some("user"));
    assert!(has_rights(NAME, RIGHTS), "the rights are gone");
}

#[test]
fn test_a_stop_at_any_write_keeps_or_removes_an_account_with_all_its_rights() {
    let _s = crate::serial();
    let mut stops = 0;
    loop {
        let store = setup();
        add_account(NAME, PASSWORD, Role::user());
        give_rights(NAME, RIGHTS);
        give_rights(NAME, "notes");
        store.reads.allow_writes(stops);

        let removed = security::delete_basic_user(NAME.as_bytes());

        storage::engine().expect("engine").abandon();
        let _ = storage::close();
        store.reads.accept_writes();
        storage::load_db();
        storage::load_json_db();
        let kept = role_of(NAME).is_some();
        assert_eq!(has_rights(NAME, RIGHTS), kept, "stop {stops}");
        assert_eq!(has_rights(NAME, "notes"), kept, "stop {stops}");
        if removed.is_ok() {
            assert!(!kept, "stop {stops}");
            break;
        }
        stops += 1;
        assert!(stops < 20, "the deletion never succeeds");
    }
    assert!(stops > 0, "no write was stopped");
}

#[test]
fn test_an_account_created_again_has_none_of_the_earlier_rights() {
    let _s = crate::serial();
    let _store = setup();
    add_account(NAME, PASSWORD, Role::user());
    give_rights(NAME, RIGHTS);

    security::delete_basic_user(NAME.as_bytes()).expect("delete");
    add_account(NAME, PASSWORD, Role::user());

    assert!(!has_rights(NAME, RIGHTS), "the earlier rights are back");
}

const ALL: acl::Permissions = [true; 8];

fn rights_of(name: &str, entity: &str) -> Option<acl::Permissions> {
    acl::get_acl_entity_for_username(entity.as_bytes(), name.as_bytes())
        .unwrap()
        .map(|a| a.permissions)
}

fn grant_everything(name: &str, entity: &str) {
    give_rights(name, entity);
    acl::update_acl_entity_for_username(entity.as_bytes(), name.as_bytes(), ALL).expect("rights");
    assert_eq!(rights_of(name, entity), Some(ALL));
}

fn assert_default_rights(name: &str, entity: &str) {
    api::add_entity_type(entity.as_bytes());
    acl::init_acl().expect("default rights");
    assert_eq!(
        rights_of(name, entity),
        Some(acl::default_permissions_for_role(&Role::user())),
        "{name} on {entity}"
    );
}

fn store_right(id: &str, username: Option<&str>) {
    let mut data = Map::from([("id".to_string(), Value::String(id.to_string()))]);
    if let Some(username) = username {
        data.insert("username".to_string(), Value::String(username.to_string()));
    }
    storage::engine()
        .expect("engine")
        .update(|tx| {
            tx.ensure_type(acl::ACL_ENTITY.as_bytes());
            tx.put(acl::ACL_ENTITY.as_bytes(), id.as_bytes(), &data)
        })
        .expect("right");
}

fn store_empty_right(id: &str) {
    storage::engine()
        .expect("engine")
        .update(|tx| {
            tx.ensure_type(acl::ACL_ENTITY.as_bytes());
            tx.put_opt(acl::ACL_ENTITY.as_bytes(), id.as_bytes(), None)
        })
        .expect("right");
}

fn right_is_stored(id: &str) -> bool {
    api::entity_exists(acl::ACL_ENTITY.as_bytes(), id.as_bytes())
}

#[test]
fn test_an_account_created_again_has_the_default_rights() {
    let _s = crate::serial();
    let _store = setup();
    add_account(NAME, PASSWORD, Role::user());
    grant_everything(NAME, RIGHTS);
    give_rights_without_a_type(NAME, "ghost");

    security::delete_basic_user(NAME.as_bytes()).expect("delete");

    assert!(!has_rights(NAME, RIGHTS) && !has_rights(NAME, "ghost"));
    add_account(NAME, PASSWORD, Role::user());
    assert_default_rights(NAME, RIGHTS);
    assert_default_rights(NAME, "ghost");
}

fn give_rights_without_a_type(name: &str, entity: &str) {
    acl::reset_acl_entity_to_default(entity.as_bytes(), name.as_bytes()).expect("rights");
    acl::update_acl_entity_for_username(entity.as_bytes(), name.as_bytes(), ALL).expect("rights");
    assert!(!api::entity_type_exists(entity.as_bytes()));
    assert_eq!(rights_of(name, entity), Some(ALL));
}

#[test]
fn test_a_new_account_takes_none_of_the_rights_left_under_its_name() {
    let _s = crate::serial();
    let _store = setup();
    add_account(NAME, PASSWORD, Role::user());
    grant_everything(NAME, RIGHTS);
    give_rights_without_a_type(NAME, "ghost");
    api::delete_entity_by_id(security::USER_ENTITY.as_bytes(), NAME.as_bytes());
    assert_eq!(rights_of(NAME, RIGHTS), Some(ALL));

    add_account(NAME, PASSWORD, Role::user());

    assert!(!has_rights(NAME, "ghost"), "the earlier rights are back");
    assert_default_rights(NAME, RIGHTS);
    assert_default_rights(NAME, "ghost");
}

#[test]
fn test_removing_the_rights_of_a_name_keeps_those_of_a_longer_one() {
    let _s = crate::serial();
    let _store = setup();
    add_account("a", PASSWORD, Role::user());
    add_account("a::b", PASSWORD, Role::user());
    grant_everything("a", RIGHTS);
    grant_everything("a::b", RIGHTS);

    security::delete_basic_user(b"a").expect("delete");

    assert!(!has_rights("a", RIGHTS));
    assert_eq!(rights_of("a::b", RIGHTS), Some(ALL));
    add_account("a", PASSWORD, Role::user());
    assert_eq!(rights_of("a::b", RIGHTS), Some(ALL));
}

#[test]
fn test_a_right_is_removed_only_when_its_name_and_identifier_both_match() {
    let _s = crate::serial();
    let _store = setup();
    add_account("a", PASSWORD, Role::user());
    store_right("a::mine", Some("a"));
    store_right("a::theirs", Some("other"));
    store_right("other::items", Some("a"));

    security::delete_basic_user(b"a").expect("delete");

    assert!(!right_is_stored("a::mine"));
    assert!(right_is_stored("a::theirs"));
    assert!(right_is_stored("other::items"));
}

fn store_damaged_right(id: &str) {
    storage::engine()
        .expect("engine")
        .update(|tx| {
            tx.ensure_type(acl::ACL_ENTITY.as_bytes());
            tx.put_bytes(
                acl::ACL_ENTITY.as_bytes(),
                id.as_bytes(),
                b"{broken".to_vec(),
                None,
            )
        })
        .expect("right");
}

#[test]
fn test_a_damaged_right_does_not_keep_the_account() {
    let _s = crate::serial();
    let _store = setup();
    add_account(NAME, PASSWORD, Role::user());
    grant_everything(NAME, RIGHTS);
    api::add_entity_type(b"ww");
    api::add_entity_type(b"yy");
    store_empty_right("bob::ww");
    store_damaged_right("bob::yy");
    store_damaged_right("bob::qq");
    store_right("bob::zz", None);

    security::delete_basic_user(NAME.as_bytes()).expect("delete");

    assert_eq!(role_of(NAME), None);
    assert!(!has_rights(NAME, RIGHTS));
    assert!(!right_is_stored("bob::ww"));
    assert!(!right_is_stored("bob::yy"));
    assert!(right_is_stored("bob::qq"));
    assert!(right_is_stored("bob::zz"));
}

#[test]
fn test_an_earlier_damaged_right_does_not_keep_a_name() {
    let _s = crate::serial();
    let _store = setup();
    api::add_entity_type(b"ww");
    api::add_entity_type(b"yy");
    store_empty_right("bob::ww");
    store_damaged_right("bob::yy");
    store_damaged_right("bob::qq");
    store_right("bob::zz", None);

    add_account(NAME, PASSWORD, Role::user());

    assert_eq!(role_of(NAME).as_deref(), Some("user"));
    assert!(!right_is_stored("bob::ww"));
    assert!(!right_is_stored("bob::yy"));
    assert!(right_is_stored("bob::qq"));
    assert!(right_is_stored("bob::zz"));
}

#[test]
fn test_a_right_that_the_disk_cannot_read_keeps_the_account_and_the_name() {
    let _s = crate::serial();
    let store = setup();
    add_account(NAME, PASSWORD, Role::user());
    grant_everything(NAME, RIGHTS);
    store.reads.fail_reads_of(b"bob::items");

    let removed = security::delete_basic_user(NAME.as_bytes());

    assert!(removed.is_err(), "{removed:?}");
    store.reads.restore_reads();
    assert_eq!(role_of(NAME).as_deref(), Some("user"));
    assert_eq!(rights_of(NAME, RIGHTS), Some(ALL));
    api::delete_entity_by_id(security::USER_ENTITY.as_bytes(), NAME.as_bytes());
    store.reads.fail_reads_of(b"bob::items");

    let created = security::create_basic_user(&BasicUser {
        username: NAME.as_bytes().to_vec(),
        password: PASSWORD.as_bytes().to_vec(),
        role: Role::user(),
    });

    assert!(created.is_err(), "{created:?}");
    store.reads.restore_reads();
    assert_eq!(role_of(NAME), None);
    assert_eq!(rights_of(NAME, RIGHTS), Some(ALL));
}

#[test]
fn test_a_deletion_over_a_right_that_the_disk_cannot_read_is_answered_503() {
    let _s = crate::serial();
    let store = setup();
    add_account(NAME, PASSWORD, Role::user());
    grant_everything(NAME, RIGHTS);
    let admin = open_session("admin", Role::admin());
    store.reads.fail_reads_of(b"bob::items");

    let got = delete_by_route(&admin);

    assert_eq!(got.status, 503, "{}", got.body);
    assert_eq!(
        got.body,
        r#"{"error":"the account could not be read: nothing was deleted, check the disk and try again, or restore a backup"}"#
    );
    assert_eq!(role_of(NAME).as_deref(), Some("user"));
    assert!(accepts(NAME, PASSWORD));
    store.reads.restore_reads();
    assert_eq!(rights_of(NAME, RIGHTS), Some(ALL));

    let again = delete_by_route(&admin);

    assert_eq!(again.status, 200, "{}", again.body);
    assert_eq!(role_of(NAME), None);
    assert!(!has_rights(NAME, RIGHTS), "the right is still there");
}

#[test]
fn test_a_creation_over_a_right_that_the_disk_cannot_read_is_answered_as_before() {
    let _s = crate::serial();
    let store = setup();
    add_account(NAME, PASSWORD, Role::user());
    grant_everything(NAME, RIGHTS);
    api::delete_entity_by_id(security::USER_ENTITY.as_bytes(), NAME.as_bytes());
    let admin = open_session("admin", Role::admin());
    let body = format!(r#"{{"username":"{NAME}","password":"{PASSWORD}","role":"user"}}"#);
    store.reads.fail_reads_of(b"bob::items");

    let got = serve("POST", "/api/security/user", &body, &admin);

    assert_eq!(got.status, 404, "{}", got.body);
    assert_eq!(
        got.body,
        r#"{"error":"invalid access rights in user data"}"#
    );
    store.reads.restore_reads();
    assert_eq!(role_of(NAME), None);
    assert_eq!(rights_of(NAME, RIGHTS), Some(ALL));
}

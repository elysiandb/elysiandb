use std::sync::Arc;
use std::time::{Duration, Instant};

use elysiandb::acl;
use elysiandb::api;
use elysiandb::boot;
use elysiandb::configuration::Config;
use elysiandb::durable;
use elysiandb::gocompat::json::{self, Map};
use elysiandb::httpd::{Request, RequestCtx};
use elysiandb::log;
use elysiandb::security::{self, BasicUser, Role};
use elysiandb::storage;

use crate::missing_admin::Captured;
use crate::page_sync::FailingSyncFs;

const SCHEMA: &str = r#"{"fields":{"title":{"type":"string"}}}"#;

const GUARD: Duration = Duration::from_secs(20);

fn configure(cfg: &mut Config) {
    cfg.api.schema.enabled = true;
    cfg.security.authentication.enabled = true;
    cfg.security.authentication.mode = "user".to_string();
    cfg.store.crash_recovery.enabled = Some(true);
    cfg.store.durability = "fsync".to_string();
}

fn setup() -> crate::hook::Setup {
    crate::hook::setup_with(configure)
}

struct Disk {
    fs: FailingSyncFs,
    previous: storage::Hooks,
}

impl Drop for Disk {
    fn drop(&mut self) {
        self.fs.fail_log_writes(false);
        self.fs.free_log_disk();
        storage::set_hooks(self.previous.clone());
        let _ = storage::close();
    }
}

fn setup_on_a_disk() -> (crate::hook::Setup, Disk) {
    let fs = FailingSyncFs::new();
    let previous = storage::hooks();
    let setup = crate::hook::setup_with(|cfg| {
        let mut hooks = previous.clone();
        hooks.fs = Some(Arc::new(fs.clone()));
        storage::set_hooks(hooks);
        configure(cfg);
    });

    (setup, Disk { fs, previous })
}

fn write_marked_document() {
    let mut doc = Map::new();
    json::unmarshal(br#"{"id":"o1","mark":"disk-marker"}"#, &mut doc).expect("json");
    api::write_entity(b"other", &mut doc);
    assert!(storage::write_refusal().is_some());
}

fn wait_for_the_disk() {
    let deadline = Instant::now() + GUARD;
    while storage::write_refusal().is_some() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(storage::write_refusal().is_none());
}

fn accounts(count: usize) -> Vec<String> {
    let names: Vec<String> = std::iter::once("admin".to_string())
        .chain((1..count).map(|i| format!("reader{i}")))
        .collect();
    for name in &names {
        let role = if name == "admin" {
            Role::admin()
        } else {
            Role::user()
        };
        security::create_basic_user(&BasicUser {
            username: name.as_bytes().to_vec(),
            password: format!("{name}-password").into_bytes(),
            role,
        })
        .expect("create the account");
    }

    names
}

fn admin_session() -> String {
    security::create_session(b"admin", Role::admin(), Duration::from_secs(3600))
        .expect("open a session")
        .id
}

fn send(session: &str, method: &str, path: &str, body: &str) -> u16 {
    let h = boot::new_http_handler(boot::new_router());
    let mut req = Request::new();
    req.header.set_method(method);
    req.set_request_uri(path);
    req.header.set_content_type("application/json");
    req.header
        .set_cookie(security::SESSION_COOKIE_NAME, session);
    req.set_body(body.as_bytes());
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    h(&mut ctx);

    ctx.response.status_code()
}

fn rights(names: &[String], entity: &str) -> usize {
    names
        .iter()
        .filter(|name| {
            matches!(
                acl::get_acl_entity_for_username(entity.as_bytes(), name.as_bytes()),
                Ok(Some(_))
            )
        })
        .count()
}

fn syncs_of(operation: impl FnOnce()) -> i64 {
    let before = durable::stats().syncs;
    operation();

    durable::stats().syncs - before
}

#[test]
fn type_creation_and_removal_wait_for_the_disk_the_same_whatever_the_accounts() {
    for count in [1, 7] {
        let _setup = setup();
        let names = accounts(count);
        acl::init_acl().expect("rights");
        let session = admin_session();

        let mut status = 0;
        let created = syncs_of(|| status = send(&session, "POST", "/api/thing/create", SCHEMA));
        assert_eq!(status, 200);
        assert_eq!(created, 2, "{count} accounts");
        assert_eq!(rights(&names, "thing"), count);

        let removed = syncs_of(|| status = send(&session, "DELETE", "/api/thing", ""));
        assert_eq!(status, 204);
        assert_eq!(removed, 1, "{count} accounts");
        assert_eq!(rights(&names, "thing"), 0);
    }
}

#[test]
fn missing_rights_are_written_together() {
    let _setup = setup();
    let names = accounts(7);
    acl::init_acl().expect("rights");
    let entities = ["one", "two", "three"];
    for entity in entities {
        api::create_entity_type(entity.as_bytes()).expect("create the type");
    }

    assert_eq!(syncs_of(|| acl::init_acl().expect("rights")), 1);
    for entity in entities {
        assert_eq!(rights(&names, entity), 7, "{entity}");
    }
    assert_eq!(syncs_of(|| acl::init_acl().expect("rights")), 0);
}

#[test]
fn an_existing_right_is_kept() {
    let _setup = setup();
    accounts(3);
    api::create_entity_type(b"one").expect("create the type");
    acl::init_acl().expect("rights");
    acl::update_acl_entity_for_username(b"one", b"reader1", acl::new_permissions())
        .expect("restrict the right");

    api::create_entity_type(b"two").expect("create the type");
    acl::init_acl().expect("rights");

    let kept = acl::get_acl_entity_for_username(b"one", b"reader1")
        .expect("read the right")
        .expect("the right");
    assert_eq!(kept.permissions, acl::new_permissions());
}

#[test]
fn a_right_the_schema_refuses_is_reported() {
    let _setup = setup();
    let names = accounts(3);
    acl::init_acl().expect("rights");
    let mut fields = Map::new();
    json::unmarshal(
        br#"{"username":{"type":"number","required":true}}"#,
        &mut fields,
    )
    .expect("json");
    api::try_update_entity_schema(acl::ACL_ENTITY.as_bytes(), &fields).expect("the schema");
    let session = admin_session();

    let captured = Captured::default();
    log::set_output(Some(Box::new(captured.clone())), false);
    let status = send(&session, "POST", "/api/thing/create", SCHEMA);
    log::set_output(None, false);

    assert_eq!(status, 200);
    assert!(api::entity_type_exists(b"thing"));
    assert_eq!(rights(&names, "thing"), 0);
    let text = captured.text();
    assert!(text.contains("cannot create the default ACLs"), "{text}");
    for name in names {
        assert!(
            text.contains(&format!("unable to write the ACL of {name} on thing")),
            "{text}"
        );
    }
}

#[test]
fn rights_refused_by_a_full_disk_are_written_later() {
    let (_setup, disk) = setup_on_a_disk();
    let names = accounts(3);
    api::create_entity_type(b"thing").expect("create the type");
    disk.fs.fill_log_disk_at("disk-marker");
    write_marked_document();

    acl::init_acl().expect("rights");
    assert_eq!(rights(&names, "thing"), 0);

    disk.fs.free_log_disk();
    wait_for_the_disk();
    acl::init_acl().expect("rights");
    assert_eq!(rights(&names, "thing"), 3);
}

#[test]
fn a_refused_removal_keeps_the_type_and_its_rights() {
    let (_setup, disk) = setup_on_a_disk();
    let names = accounts(3);
    api::create_entity_type(b"thing").expect("create the type");
    acl::init_acl().expect("rights");
    let session = admin_session();
    disk.fs.fail_log_writes(true);
    write_marked_document();

    assert_eq!(send(&session, "DELETE", "/api/thing", ""), 503);
    assert!(api::entity_type_exists(b"thing"));
    assert_eq!(rights(&names, "thing"), 3);

    disk.fs.fail_log_writes(false);
    wait_for_the_disk();
    assert_eq!(send(&session, "DELETE", "/api/thing", ""), 204);
    assert_eq!(rights(&names, "thing"), 0);
}

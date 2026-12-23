use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use elysiandb::acl;
use elysiandb::api;
use elysiandb::ariane::ERR_DISK_FULL;
use elysiandb::boot;
use elysiandb::gocompat::json::{self, Map};
use elysiandb::httpd::{Request, RequestCtx};
use elysiandb::security::{self, BasicUser, Role};
use elysiandb::storage;

const PLENTY: i64 = 1 << 40;

struct LowDisk {
    free: Arc<AtomicI64>,
    previous: storage::Hooks,
}

impl Drop for LowDisk {
    fn drop(&mut self) {
        self.free.store(PLENTY, Ordering::SeqCst);
        storage::set_hooks(self.previous.clone());
        let _ = storage::close();
    }
}

impl LowDisk {
    fn fill(&self) {
        self.free.store(0, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(30);
        while storage::write_refusal() != Some(ERR_DISK_FULL) {
            assert!(Instant::now() < deadline, "writes were never refused");
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn restart(&self) {
        self.free.store(PLENTY, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(90);
        while storage::write_refusal().is_some() {
            assert!(Instant::now() < deadline, "writes stayed refused");
            thread::sleep(Duration::from_millis(20));
        }
        storage::close().expect("close the store");
        open_as_server();
    }
}

fn open_as_server() {
    storage::open(storage::MODE_SERVER).expect("open the store");
}

fn setup() -> (crate::hook::Setup, LowDisk) {
    let free = Arc::new(AtomicI64::new(PLENTY));
    let previous = storage::hooks();
    let probe = free.clone();
    let setup = crate::hook::setup_with(|cfg| {
        let mut hooks = previous.clone();
        hooks.free_space_probe = Some(Arc::new(move || Ok(probe.load(Ordering::SeqCst))));
        storage::set_hooks(hooks);
        cfg.api.hooks.enabled = false;
        cfg.api.schema.enabled = false;
        cfg.security.authentication.enabled = false;
        cfg.store.min_free_disk_mb = 1;
        cfg.store.crash_recovery.enabled = Some(true);
        cfg.store.durability = "write".to_string();
    });
    open_as_server();

    (setup, LowDisk { free, previous })
}

fn send(method: &str, path: &str, body: &str) -> u16 {
    dispatch(Request::new(), method, path, body)
}

fn dispatch(mut req: Request, method: &str, path: &str, body: &str) -> u16 {
    let h = boot::new_http_handler(boot::new_router());
    req.header.set_method(method);
    req.set_request_uri(path);
    req.header.set_content_type("application/json");
    req.set_body(body.as_bytes());
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    h(&mut ctx);

    ctx.response.status_code()
}

fn write(id: &str) {
    let mut doc = Map::new();
    json::unmarshal(format!(r#"{{"id":"{id}"}}"#).as_bytes(), &mut doc).expect("json");
    assert!(api::write_entity(b"shelves", &mut doc).is_empty());
}

#[test]
fn a_type_is_removed_on_a_low_disk_when_no_account_ever_existed() {
    let (_setup, disk) = setup();
    write("s1");
    let accounts = security::USER_ENTITY.as_bytes();
    assert!(!api::entity_type_exists(accounts));
    disk.fill();

    assert_eq!(send("DELETE", "/api/shelves", ""), 204);

    assert!(!api::entity_type_exists(b"shelves"));
    assert!(!api::entity_type_exists(accounts));
    disk.restart();
    assert!(!api::entity_type_exists(b"shelves"));
}

#[test]
fn the_same_deletion_removes_the_rights_left_behind() {
    let _setup = crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = false;
        cfg.security.authentication.enabled = true;
        cfg.security.authentication.mode = "user".to_string();
    });
    for (name, role) in [("root", Role::admin()), ("carol", Role::user())] {
        security::create_basic_user(&BasicUser {
            username: name.as_bytes().to_vec(),
            password: format!("{name}-password").into_bytes(),
            role,
        })
        .expect("create the account");
    }
    write("s1");
    let right = acl::Acl {
        username: b"carol".to_vec(),
        entity: b"shelves".to_vec(),
        permissions: acl::new_permissions(),
    };
    api::write_entity(acl::ACL_ENTITY.as_bytes(), &mut right.to_data_map());
    let left = acl::get_acl_entity_id(b"carol", b"shelves");
    api::delete_all_entities(b"shelves");
    assert!(!api::entity_type_exists(b"shelves"));
    assert!(api::entity_exists(acl::ACL_ENTITY.as_bytes(), &left));
    let session = security::create_session(b"root", Role::admin(), Duration::from_secs(3600))
        .expect("session");
    let mut req = Request::new();
    req.header
        .set_cookie(security::SESSION_COOKIE_NAME, &session.id);

    assert_eq!(dispatch(req, "DELETE", "/api/shelves", ""), 204);

    assert!(!api::entity_exists(acl::ACL_ENTITY.as_bytes(), &left));
}

use std::io::{self, Write};
use std::path::Path;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use elysiandb::acl;
use elysiandb::api;
use elysiandb::boot;
use elysiandb::gocompat::base64::STD_ENCODING;
use elysiandb::gocompat::json::{self, Map};
use elysiandb::hook;
use elysiandb::httpd::{Request, RequestCtx};
use elysiandb::log;
use elysiandb::security::{self, BasicUser, Role};
use elysiandb::storage;

use crate::page_sync::FailingSyncFs;

const SCHEMA: &str = r#"{"fields":{"title":{"type":"string"}}}"#;

const INVALID_BODIES: [&str; 8] = [
    "",
    "{",
    "{}",
    "null",
    "[]",
    r#"{"fields":null}"#,
    r#"{"fields":[]}"#,
    r#"{"fields":"title"}"#,
];

fn setup(mode: &str) -> crate::hook::Setup {
    crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = true;
        cfg.api.schema.enabled = true;
        cfg.security.authentication.enabled = !mode.is_empty();
        cfg.security.authentication.mode = mode.to_string();
    })
}

fn dispatch(mut req: Request, method: &str, path: &str, body: &str) -> (u16, String) {
    let h = boot::new_http_handler(boot::new_router());
    req.header.set_method(method);
    req.set_request_uri(path);
    req.header.set_content_type("application/json");
    req.set_body(body.as_bytes());
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    h(&mut ctx);

    (
        ctx.response.status_code(),
        String::from_utf8_lossy(ctx.response.body()).into_owned(),
    )
}

fn send(method: &str, path: &str, body: &str) -> (u16, String) {
    dispatch(Request::new(), method, path, body)
}

fn create_user(name: &str, role: Role) {
    let _ = security::create_basic_user(&BasicUser {
        username: name.as_bytes().to_vec(),
        password: format!("{name}-password").into_bytes(),
        role,
    });
}

fn send_as(role: Role, name: &str, method: &str, path: &str, body: &str) -> (u16, String) {
    create_user(name, role.clone());

    send_signed(role, name, method, path, body)
}

fn send_signed(role: Role, name: &str, method: &str, path: &str, body: &str) -> (u16, String) {
    let session = security::create_session(name.as_bytes(), role, Duration::from_secs(3600))
        .unwrap_or_default();
    let mut req = Request::new();
    req.header
        .set_cookie(security::SESSION_COOKIE_NAME, &session.id);

    dispatch(req, method, path, body)
}

fn send_basic(name: &str, method: &str, path: &str, body: &str) -> (u16, String) {
    let mut req = Request::new();
    let credentials = format!("{name}:{name}-password");
    req.header.set(
        "Authorization",
        format!(
            "Basic {}",
            STD_ENCODING.encode_to_string(credentials.as_bytes())
        ),
    );

    dispatch(req, method, path, body)
}

fn seed(entity: &str, id: &str, text: &str) {
    let mut doc = Map::new();
    json::unmarshal(text.as_bytes(), &mut doc).expect("json");
    storage::engine()
        .expect("the store is open")
        .update(|tx| tx.put(entity.as_bytes(), id.as_bytes(), &doc))
        .expect("seed");
}

fn bytes(entity: &str, id: &str) -> Option<Vec<u8>> {
    api::read_entity_bytes_by_id(entity.as_bytes(), id.as_bytes()).map(|b| b.to_vec())
}

#[test]
fn type_creation_checks_the_body() {
    let _s = setup("");
    seed("thing", "t1", r#"{"id":"t1"}"#);
    assert!(!api::entity_type_exists(b"thing"));
    let before = bytes("thing", "t1");

    for body in INVALID_BODIES {
        assert_eq!(send("POST", "/api/thing/create", body).0, 400, "{body}");
        assert_eq!(bytes("thing", "t1"), before, "{body}");
        assert_eq!(send("POST", "/api/fresh/create", body).0, 400, "{body}");
        assert!(!api::entity_type_exists(b"fresh"), "{body}");
    }
}

#[test]
fn type_creation_reports_an_existing_type() {
    let _s = setup("");
    assert_eq!(send("POST", "/api/thing/create", SCHEMA).0, 200);

    let again = send("POST", "/api/thing/create", "{");

    assert_eq!(again.0, 400);
    assert!(again.1.contains("already exists"), "{}", again.1);
}

#[test]
fn type_creation_alongside_document_writes() {
    let _s = setup("");

    for i in 0..200 {
        let writer =
            std::thread::spawn(move || send("POST", &format!("/api/race{i}"), r#"{"id":"w1"}"#).0);
        let refused = send("POST", &format!("/api/race{i}/create"), "{}");
        assert_eq!(refused.0, 400);
        assert_eq!(writer.join().expect("writer"), 200);
        assert!(bytes(&format!("race{i}"), "w1").is_some(), "race{i}");
    }
}

fn created_by_an_admin() {
    seed(
        "thing",
        "c1",
        r#"{"id":"c1","_elysiandb_core_username":"carol"}"#,
    );
    seed(
        "thing",
        "d1",
        r#"{"id":"d1","_elysiandb_core_username":"dave"}"#,
    );

    let created = send_as(Role::admin(), "root", "POST", "/api/thing/create", SCHEMA);
    assert_eq!(created.0, 200, "{created:?}");

    let all = send_as(Role::admin(), "root", "GET", "/api/thing", "");
    assert!(all.1.contains("c1") && all.1.contains("d1"), "{all:?}");
    let own = send_as(Role::user(), "carol", "GET", "/api/thing", "");
    assert!(own.1.contains("c1") && !own.1.contains("d1"), "{own:?}");
}

#[test]
fn type_creation_access_in_user_mode() {
    let _s = setup("user");
    create_user("carol", Role::user());

    created_by_an_admin();
}

#[test]
fn type_creation_access_with_existing_rights() {
    let _s = setup("user");
    create_user("carol", Role::user());
    assert_eq!(
        send_as(Role::admin(), "root", "POST", "/api/thing/create", SCHEMA).0,
        200
    );
    storage::engine()
        .expect("the store is open")
        .update(|tx| {
            tx.drop_type(b"thing");
            tx.delete(b"_elysiandb_core_schema", b"thing");
            Ok(())
        })
        .expect("drop the type only");

    created_by_an_admin();
}

#[test]
fn type_creation_access_in_basic_mode() {
    let _s = setup("basic");
    create_user("erin", Role::user());
    seed("thing", "t1", r#"{"id":"t1"}"#);
    let before = send_basic("erin", "GET", "/api/thing", "");

    assert_eq!(send_basic("erin", "POST", "/api/thing/create", "{}").0, 400);
    assert_eq!(send_basic("erin", "GET", "/api/thing", ""), before);
    assert_eq!(
        send_basic("erin", "POST", "/api/thing/create", SCHEMA).0,
        200
    );

    assert_eq!(send_basic("erin", "GET", "/api/thing", ""), before);
    assert_eq!(before.0, 200);
}

fn state() -> Vec<String> {
    let mut out: Vec<String> = api::list_entity_types()
        .iter()
        .map(|name| String::from_utf8_lossy(name).into_owned())
        .collect();
    for entity in [
        "thing",
        "_elysiandb_core_schema",
        security::USER_ENTITY,
        acl::ACL_ENTITY,
        hook::HOOK_ENTITY,
    ] {
        let documents = storage::engine()
            .expect("the store is open")
            .snapshot(entity.as_bytes());
        documents.scan_values(|_, value| {
            let value = value.expect("a stored document");
            out.push(format!("{entity} {}", String::from_utf8_lossy(value)));
            true
        });
    }
    out.sort();

    out
}

#[test]
fn type_creation_for_an_existing_type() {
    let _s = setup("user");
    hook::init_hooks();
    create_user("carol", Role::user());
    let created = send_as(Role::admin(), "root", "POST", "/api/thing/create", SCHEMA);
    assert_eq!(created.0, 200, "{created:?}");
    seed("thing", "t1", r#"{"id":"t1","title":"T"}"#);
    let mut kept = hook::Hook {
        name: "kept".to_string(),
        entity: "thing".to_string(),
        event: "post_read".to_string(),
        language: "javascript".to_string(),
        script: hook::get_default_hook_script_js_for_post_read(),
        enabled: true,
        ..hook::Hook::default()
    };
    hook::create_hook(&mut kept).expect("create the hook");
    let before = state();

    for body in INVALID_BODIES.into_iter().chain([SCHEMA]) {
        let refused = send_signed(Role::admin(), "root", "POST", "/api/thing/create", body);
        assert_eq!(refused.0, 400, "{body}: {refused:?}");
        assert!(refused.1.contains("already exists"), "{body}: {refused:?}");
        assert_eq!(state(), before, "{body}");
    }
}

#[test]
fn type_creation_messages_for_invalid_bodies() {
    let _s = setup("user");
    create_user("root", Role::admin());
    create_user("carol", Role::user());
    seed("thing", "t1", r#"{"id":"t1","title":"T"}"#);
    let before = state();

    for (body, message) in INVALID_BODIES.into_iter().zip([
        "invalid json",
        "invalid json",
        "schema.fields must be an object",
        "schema.fields must be an object",
        "invalid json",
        "schema.fields must be an object",
        "schema.fields must be an object",
        "schema.fields must be an object",
    ]) {
        let refused = send_signed(Role::admin(), "root", "POST", "/api/thing/create", body);
        assert_eq!(
            refused,
            (400, format!(r#"{{"error":"{message}"}}"#)),
            "{body}"
        );
        assert_eq!(state(), before, "{body}");
    }
}

const LAST_SEQ: u64 = u32::MAX as u64 - (1 << 16);

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct RestoreLog;

impl Drop for RestoreLog {
    fn drop(&mut self) {
        log::set_output(None, false);
    }
}

fn set_next_seq(path: &Path, next: u64) {
    let text = std::fs::read_to_string(path).expect("read the manifest");
    let key = "\"next_seq\": ";
    let found: Vec<usize> = text.match_indices(key).map(|(i, _)| i).collect();
    assert_eq!(found.len(), 1, "expected one entity in the manifest");
    let start = found[0] + key.len();
    let end = start
        + text[start..]
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(0);
    let edited = format!("{}{next}{}", &text[..start], &text[end..]);
    std::fs::write(path, edited).expect("write the manifest");
}

#[test]
fn type_creation_when_the_entity_is_full() {
    let _s = setup("");
    let mut fields = Map::new();
    json::unmarshal(br#"{"n":"number"}"#, &mut fields).expect("json");
    api::update_entity_schema(b"seed", &fields);
    let path = storage::engine()
        .expect("the store is open")
        .folder()
        .join("MANIFEST");
    storage::close().expect("close the store");
    set_next_seq(&path, LAST_SEQ);
    storage::load_db();
    let captured = Captured::default();
    let _ = log::configure(&log::Options::default());
    log::set_output(Some(Box::new(captured.clone())), false);
    let _restore = RestoreLog;

    let refused = send("POST", "/api/thing/create", SCHEMA);

    assert_eq!(refused.0, 507, "{refused:?}");
    assert!(!api::entity_type_exists(b"thing"));
    assert!(bytes("_elysiandb_core_schema", "thing").is_none());
    let text = captured.0.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let text = String::from_utf8_lossy(&text);
    assert!(!text.contains("entity type created"), "{text}");

    storage::close().expect("close the store");
    set_next_seq(&path, 100);
    storage::load_db();

    let again = send("POST", "/api/thing/create", SCHEMA);
    assert_eq!(again.0, 200, "{again:?}");
    assert!(api::entity_type_exists(b"thing"));
    assert!(bytes("_elysiandb_core_schema", "thing").is_some());
}

const SCHEMA_ENTITY: &[u8] = b"_elysiandb_core_schema";

const GUARD: Duration = Duration::from_secs(30);

#[test]
fn type_creation_run_twice_at_once() {
    let _s = setup("");
    let engine = storage::engine().expect("the store is open");
    let (held, holding) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let blocker = std::thread::spawn(move || {
        let mut runs = 0;
        engine.update(|tx| {
            runs += 1;
            tx.exists(SCHEMA_ENTITY, b"blocker");
            if runs <= 8 {
                let mut doc = Map::new();
                json::unmarshal(format!(r#"{{"run":{runs}}}"#).as_bytes(), &mut doc).expect("json");
                storage::engine()
                    .expect("the store is open")
                    .update(|other| other.put(SCHEMA_ENTITY, b"blocker", &doc))?;
                tx.put(SCHEMA_ENTITY, b"blocker", &doc)?;
            } else {
                held.send(()).expect("say the lock is held");
                released.recv_timeout(GUARD).expect("release the lock");
            }

            Ok(())
        })
    });
    holding
        .recv_timeout(GUARD)
        .expect("the schema lock is held");

    let creations = ["first", "second"].map(|field| {
        std::thread::spawn(move || {
            let body = format!(r#"{{"fields":{{"{field}":{{"type":"string"}}}}}}"#);
            (field, send("POST", "/api/thing/create", &body))
        })
    });
    std::thread::sleep(Duration::from_millis(500));
    assert!(creations.iter().all(|c| !c.is_finished()));
    release.send(()).expect("let the creations write");
    assert!(blocker.join().expect("the blocker").is_ok());

    let mut replies = creations.map(|c| c.join().expect("a creation"));
    replies.sort_by_key(|(_, reply)| reply.0);
    let [(winner, created), (loser, refused)] = replies;
    assert_eq!(created.0, 200, "{created:?}");
    assert_eq!(
        refused,
        (400, "entity type 'thing' already exists".to_string())
    );
    let stored = bytes("_elysiandb_core_schema", "thing").expect("a schema");
    let stored = String::from_utf8_lossy(&stored);
    assert!(stored.contains(winner), "{stored}");
    assert!(!stored.contains(loser), "{stored}");
}

struct FailingDisk {
    fs: FailingSyncFs,
    previous: storage::Hooks,
}

impl Drop for FailingDisk {
    fn drop(&mut self) {
        self.fs.fail_log_writes(false);
        self.fs.free_log_disk();
        storage::set_hooks(self.previous.clone());
        let _ = storage::close();
    }
}

fn setup_on_a_disk() -> (crate::hook::Setup, FailingDisk) {
    let fs = FailingSyncFs::new();
    let previous = storage::hooks();
    let setup = crate::hook::setup_with(|cfg| {
        let mut hooks = previous.clone();
        hooks.fs = Some(Arc::new(fs.clone()));
        storage::set_hooks(hooks);
        cfg.api.hooks.enabled = false;
        cfg.api.schema.enabled = true;
        cfg.store.crash_recovery.enabled = Some(true);
        cfg.store.durability = "write".to_string();
    });

    (setup, FailingDisk { fs, previous })
}

fn assert_creation_on_a_disk(
    disk: &FailingDisk,
    fail: impl Fn(&FailingSyncFs),
    heal: impl Fn(&FailingSyncFs),
    status: u16,
    message: &str,
) {
    fail(&disk.fs);
    let mut doc = Map::new();
    json::unmarshal(br#"{"id":"o1","mark":"disk-marker"}"#, &mut doc).expect("json");
    api::write_entity(b"other", &mut doc);
    assert!(storage::write_refusal().is_some());

    let refused = send("POST", "/api/thing/create", SCHEMA);

    assert_eq!(refused, (status, format!(r#"{{"error":"{message}"}}"#)));
    assert!(!api::entity_type_exists(b"thing"));
    assert!(bytes("_elysiandb_core_schema", "thing").is_none());

    heal(&disk.fs);
    let deadline = Instant::now() + GUARD;
    while storage::write_refusal().is_some() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(send("POST", "/api/thing/create", SCHEMA).0, 200);
}

#[test]
fn type_creation_on_a_full_disk() {
    let (_setup, disk) = setup_on_a_disk();

    assert_creation_on_a_disk(
        &disk,
        |fs| fs.fill_log_disk_at("disk-marker"),
        FailingSyncFs::free_log_disk,
        507,
        "disk full",
    );
}

#[test]
fn type_creation_on_a_failing_log() {
    let (_setup, disk) = setup_on_a_disk();

    assert_creation_on_a_disk(
        &disk,
        |fs| fs.fail_log_writes(true),
        |fs| fs.fail_log_writes(false),
        503,
        "storage write failed",
    );
}

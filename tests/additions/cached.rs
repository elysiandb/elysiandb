use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use elysiandb::api;
use elysiandb::cache;
use elysiandb::gocompat::json::{self, Map, Value};
use elysiandb::gocompat::time::Duration as GoDuration;
use elysiandb::httpd::{Request, RequestCtx};
use elysiandb::security;
use elysiandb::sync::Mutex;
use elysiandb::transport::http::api as http_api;

const RUN: Duration = Duration::from_millis(1500);
const ACL_ENTITY: &[u8] = b"_elysiandb_core_acl";
const LISTED: usize = 200;
const MIN_PHASES: i64 = 40;
const SAFETY: Duration = Duration::from_secs(60);

fn setup() -> crate::hook::Setup {
    let s = crate::hook::setup_with(|cfg| {
        cfg.api.cache.enabled = true;
        cfg.api.hooks.enabled = false;
    });
    api::index::register();
    cache::init_cache(GoDuration(30 * GoDuration::SECOND.0));
    s
}

fn obj(items: Vec<(&str, Value)>) -> Map {
    items.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

fn num(n: i64) -> Value {
    Value::Number(n as f64)
}

fn text(s: &str) -> Value {
    Value::String(s.to_string())
}

fn get(uri: &str, entity: &str, id: Option<&str>) -> Value {
    let mut req = Request::new();
    req.set_request_uri(uri);
    req.header.set_method("GET");
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    ctx.set_param("entity", entity);
    match id {
        Some(id) => {
            ctx.set_param("id", id);
            http_api::get_by_id_controller(&mut ctx);
        }
        None => http_api::list_controller(&mut ctx),
    }
    json::unmarshal_value(ctx.response.body_bytes())
        .unwrap_or_else(|e| panic!("{uri}: invalid JSON answer: {e}"))
}

fn number(v: &Value) -> i64 {
    match v {
        Value::Number(n) => *n as i64,
        Value::String(s) => s.trim_start_matches('n').parse().unwrap_or(-1),
        _ => -1,
    }
}

fn field<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    match v {
        Value::Object(m) => m.get(key),
        _ => None,
    }
}

fn first(v: &Value) -> Option<&Value> {
    match v {
        Value::Array(a) => a.first(),
        _ => None,
    }
}

fn run(
    write: impl Fn(i64) + Send + Sync + 'static,
    read: impl Fn() -> i64 + Send + Sync + 'static,
) -> (usize, usize, i64) {
    let confirmed = Arc::new(AtomicI64::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let stale = Arc::new(AtomicUsize::new(0));
    let reads = Arc::new(AtomicUsize::new(0));
    let read = Arc::new(read);

    let mut readers = Vec::new();
    for _ in 0..3 {
        let (confirmed, stop, stale, reads, read) = (
            confirmed.clone(),
            stop.clone(),
            stale.clone(),
            reads.clone(),
            read.clone(),
        );
        readers.push(thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                let before = confirmed.load(Ordering::Acquire);
                if read() < before {
                    stale.fetch_add(1, Ordering::Relaxed);
                }
                reads.fetch_add(1, Ordering::Relaxed);
            }
        }));
    }

    let started = std::time::Instant::now();
    let mut n = 0;
    while started.elapsed() < RUN {
        n += 1;
        write(n);
        confirmed.store(n, Ordering::Release);
    }
    stop.store(true, Ordering::Release);
    for r in readers {
        if r.join().is_err() {
            panic!("a reader panicked");
        }
    }

    (
        stale.load(Ordering::Relaxed),
        reads.load(Ordering::Relaxed),
        n,
    )
}

#[test]
fn test_a_cached_response_always_reflects_the_latest_published_version() {
    let _s = setup();
    let mut first_doc = obj(vec![("id", text("1")), ("v", num(0))]);
    let errs = api::write_entity(b"items", &mut first_doc);
    assert!(errs.is_empty(), "{errs:?}");

    let write = |n: i64| {
        let changed = obj(vec![("v", num(n))]);
        if api::update_entity_by_id(b"items", b"1", &changed).is_none() {
            panic!("the document is missing");
        }
    };
    let read_one =
        || number(field(&get("/api/items/1", "items", Some("1")), "v").unwrap_or(&Value::Null));
    let read_list = || {
        let list = get("/api/items", "items", None);
        number(
            first(&list)
                .and_then(|d| field(d, "v"))
                .unwrap_or(&Value::Null),
        )
    };
    let read = move || read_one().min(read_list());

    let (stale, reads, last) = run(write, read);
    assert_eq!(
        stale, 0,
        "{stale} of {reads} reads returned an older version"
    );
    assert!(reads > 0, "the readers never ran");
    assert_eq!(
        read_one(),
        last,
        "the last read by id is not the last version"
    );
    assert_eq!(read_list(), last, "the last list is not the last version");
}

#[test]
fn test_a_cached_list_with_includes_follows_the_included_entity() {
    let _s = setup();
    let mut author = obj(vec![("id", text("a1")), ("name", text("n0"))]);
    let errs = api::write_entity(b"authors", &mut author);
    assert!(errs.is_empty(), "{errs:?}");
    let mut post = obj(vec![
        ("id", text("p1")),
        (
            "author",
            Value::Object(obj(vec![("@entity", text("authors")), ("id", text("a1"))])),
        ),
    ]);
    let errs = api::write_entity(b"posts", &mut post);
    assert!(errs.is_empty(), "{errs:?}");

    let write = |n: i64| {
        let changed = obj(vec![("name", text(&format!("n{n}")))]);
        if api::update_entity_by_id(b"authors", b"a1", &changed).is_none() {
            panic!("the author is missing");
        }
    };
    let read = || {
        let list = get("/api/posts?includes=author", "posts", None);
        let name = first(&list)
            .and_then(|p| field(p, "author"))
            .and_then(|a| field(a, "name"));
        number(name.unwrap_or(&Value::Null))
    };

    let (stale, reads, last) = run(write, read);
    assert_eq!(stale, 0, "{stale} of {reads} lists showed an older author");
    assert!(reads > 0, "the readers never ran");
    assert_eq!(read(), last, "the last list does not show the last author");
}

static VERSIONS: Mutex<Option<HashMap<Vec<u8>, u64>>> = Mutex::new(None);

fn tracked_version(entity: &[u8]) -> (u64, u64, u64) {
    let g = VERSIONS.lock();
    let v = g.as_ref().and_then(|m| m.get(entity).copied()).unwrap_or(0);
    (1, 0, v)
}

fn bump(entity: &[u8]) {
    let mut g = VERSIONS.lock();
    *g.get_or_insert_with(HashMap::new)
        .entry(entity.to_vec())
        .or_insert(0) += 1;
}

#[test]
fn test_a_response_read_while_the_access_rules_change_is_not_kept() {
    let _serial = crate::serial();
    let deps = api::cache_dependencies(b"items", b"", true);
    assert!(
        deps.iter().any(|d| d.as_slice() == ACL_ENTITY),
        "the access rules are not a dependency in user mode: {deps:?}"
    );

    *VERSIONS.lock() = Some(HashMap::new());
    let old_text = cache::set_version_of(None);
    let old_key = cache::set_version_key_of(Some(tracked_version));
    cache::init_cache(GoDuration(30 * GoDuration::SECOND.0));
    let Some(store) = cache::cache_store() else {
        unreachable!()
    };
    let hash = [7u8; 32];

    let stamp = cache::stamp(&deps);
    bump(ACL_ENTITY);
    store.set_with_stamp(b"items", &hash, b"before".to_vec(), &stamp);
    store.set_by_id_with_stamp(b"items", b"1", b"before".to_vec(), &stamp);
    let refused = store.get(b"items", &hash).is_none() && store.get_by_id(b"items", b"1").is_none();

    let stamp = cache::stamp(&deps);
    store.set_with_stamp(b"items", &hash, b"kept".to_vec(), &stamp);
    let kept = store
        .get(b"items", &hash)
        .is_some_and(|v| &v[..] == b"kept");
    bump(ACL_ENTITY);
    let dropped = store.get(b"items", &hash).is_none();

    cache::set_version_of(old_text);
    cache::set_version_key_of(old_key);
    *VERSIONS.lock() = None;

    assert!(
        refused,
        "a response read while the access rules changed was kept"
    );
    assert!(kept, "a response read without any change was not kept");
    assert!(
        dropped,
        "a kept response survived a change of the access rules"
    );
}

fn list_as(user: &str) -> usize {
    listed_as(user).0
}

fn listed_as(user: &str) -> (usize, bool) {
    let mut req = Request::new();
    req.set_request_uri("/api/items");
    req.header.set_method("GET");
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    ctx.set_param("entity", "items");
    ctx.set_user_value(security::USERNAME_KEY, user.as_bytes().to_vec());
    http_api::list_controller(&mut ctx);
    let hit = ctx.response.header.peek("X-Elysian-Cache") == b"HIT";
    let len = match json::unmarshal_value(ctx.response.body_bytes()) {
        Ok(Value::Array(ref a)) => a.len(),
        _ => usize::MAX,
    };
    (len, hit)
}

fn access(read_all: bool) -> Map {
    let permissions = obj(vec![
        ("create", Value::Bool(false)),
        ("read", Value::Bool(read_all)),
        ("update", Value::Bool(false)),
        ("delete", Value::Bool(false)),
        ("owning_read", Value::Bool(true)),
        ("owning_write", Value::Bool(false)),
        ("owning_delete", Value::Bool(false)),
        ("owning_update", Value::Bool(false)),
    ]);
    obj(vec![
        ("id", text("u::items")),
        ("username", text("u")),
        ("entity", text("items")),
        ("permissions", Value::Object(permissions)),
    ])
}

#[test]
fn test_a_cached_list_follows_a_change_of_the_access_rules() {
    let _s = crate::hook::setup_with(|cfg| {
        cfg.api.cache.enabled = true;
        cfg.api.hooks.enabled = false;
        cfg.security.authentication.enabled = true;
        cfg.security.authentication.mode = "user".to_string();
    });
    api::index::register();
    cache::init_cache(GoDuration(30 * GoDuration::SECOND.0));

    for i in 0..LISTED {
        let owner = if i == 0 { "u" } else { "someone" };
        let mut d = obj(vec![
            ("id", text(&format!("i{i}"))),
            ("_elysiandb_core_username", text(owner)),
        ]);
        assert!(api::write_entity(b"items", &mut d).is_empty());
    }
    assert!(api::write_entity(ACL_ENTITY, &mut access(true)).is_empty());
    let expected = |k: i64| if k % 2 == 0 { LISTED } else { 1 };
    assert_eq!(list_as("u"), expected(0), "the first list is wrong");

    let started = Arc::new(AtomicI64::new(0));
    let confirmed = Arc::new(AtomicI64::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let stale = Arc::new(AtomicUsize::new(0));
    let checked = Arc::new(AtomicUsize::new(0));
    let verified = Arc::new(AtomicI64::new(0));

    let touch = {
        let stop = stop.clone();
        thread::spawn(move || {
            let mut n = 0i64;
            while !stop.load(Ordering::Acquire) {
                n += 1;
                let changed = obj(vec![("n", Value::Number(n as f64))]);
                assert!(api::update_entity_by_id(b"items", b"i1", &changed).is_some());
            }
        })
    };

    let mut readers = Vec::new();
    for _ in 0..4 {
        let (started, confirmed, stop, stale, checked, verified) = (
            started.clone(),
            confirmed.clone(),
            stop.clone(),
            stale.clone(),
            checked.clone(),
            verified.clone(),
        );
        readers.push(thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                let before = confirmed.load(Ordering::Acquire);
                let seen = list_as("u");
                if started.load(Ordering::Acquire) != before {
                    continue;
                }
                checked.fetch_add(1, Ordering::Relaxed);
                if seen != expected(before) {
                    stale.fetch_add(1, Ordering::Relaxed);
                }
                verified.fetch_max(before, Ordering::AcqRel);
            }
        }));
    }

    let begun = std::time::Instant::now();
    let mut k = 0;
    let mut timed_out = false;
    while !timed_out && (begun.elapsed() < RUN || k < MIN_PHASES) {
        k += 1;
        started.store(k, Ordering::Release);
        assert!(api::write_entity(ACL_ENTITY, &mut access(k % 2 == 0)).is_empty());
        confirmed.store(k, Ordering::Release);
        thread::sleep(Duration::from_millis(2));
        while verified.load(Ordering::Acquire) < k {
            if begun.elapsed() > SAFETY {
                timed_out = true;
                break;
            }
            thread::yield_now();
        }
    }
    stop.store(true, Ordering::Release);
    for r in readers {
        if r.join().is_err() {
            panic!("a reader panicked");
        }
    }
    if touch.join().is_err() {
        panic!("the writer of the listed documents panicked");
    }

    assert!(
        !timed_out,
        "no read ran without a change of the access rules within {SAFETY:?} (phase {k})"
    );
    let checked = checked.load(Ordering::Relaxed);
    assert!(
        checked > 0,
        "no read ran without a change of the access rules"
    );
    assert_eq!(
        verified.load(Ordering::Acquire),
        k,
        "the last access rules were never read without a change"
    );
    assert_eq!(
        stale.load(Ordering::Relaxed),
        0,
        "lists ignored the access rules in force ({checked} checked)"
    );
    assert_eq!(
        list_as("u"),
        expected(k),
        "the last list ignores the last rules"
    );
}

#[test]
fn test_a_cached_list_follows_a_change_of_the_access_rules_alone() {
    let _s = crate::hook::setup_with(|cfg| {
        cfg.api.cache.enabled = true;
        cfg.api.hooks.enabled = false;
        cfg.security.authentication.enabled = true;
        cfg.security.authentication.mode = "user".to_string();
    });
    api::index::register();
    cache::init_cache(GoDuration(30 * GoDuration::SECOND.0));

    for i in 0..LISTED {
        let owner = if i == 0 { "u" } else { "someone" };
        let mut d = obj(vec![
            ("id", text(&format!("i{i}"))),
            ("_elysiandb_core_username", text(owner)),
        ]);
        assert!(api::write_entity(b"items", &mut d).is_empty());
    }

    for round in 0..8 {
        let read_all = round % 2 == 0;
        let expected = if read_all { LISTED } else { 1 };
        assert!(api::write_entity(ACL_ENTITY, &mut access(read_all)).is_empty());

        let (first, _) = listed_as("u");
        assert_eq!(
            first, expected,
            "round {round}: the list ignores the access rules just changed"
        );
        let (again, hit) = listed_as("u");
        assert_eq!(again, expected, "round {round}: the cached list is wrong");
        assert!(hit, "round {round}: the list was not served from the cache");
    }
}

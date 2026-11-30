use std::sync::Arc;
use std::time::{Duration, Instant};

use elysiandb::api::{self, Guard};
use elysiandb::globals;
use elysiandb::hook::{self, Hook};

use super::{entity, fmt_field, obj, s, setup, write};

fn chain_hook(name: &str, priority: i64, script: &str) -> Hook {
    Hook {
        entity: "chain".to_string(),
        name: name.to_string(),
        event: hook::HOOK_EVENT_POST_READ.to_string(),
        language: "javascript".to_string(),
        enabled: true,
        bypass_acl: true,
        priority,
        script: script.to_string(),
        ..Hook::default()
    }
}

#[test]
fn query_views_stored_by_one_hook_are_read_again_by_the_next() {
    let _s = setup(true);
    hook::init_hooks();
    api::create_entity_type(b"order").expect("create order");
    for i in 0..3 {
        write(
            "order",
            obj(vec![("id", s(&format!("o{i}"))), ("group", s("g"))]),
        );
    }

    hook::create_hook(&mut chain_hook(
        "first",
        10,
        r#"function postRead(ctx) {
  ctx.entity.rows = ctx.query("order", {})
  ctx.entity.group = ctx.group("order", {}, "group")
  ctx.entity.first = ctx.entity.rows.Get(0).id
}"#,
    ))
    .expect("first hook");
    hook::create_hook(&mut chain_hook(
        "second",
        1,
        r#"function postRead(ctx) {
  var x = ctx.entity.rows.Get(0)
  var junk = []
  for (var i = 0; i < 20000; i++) { junk.push({ i: i }) }
  ctx.entity.second = x.id + ":" + ctx.entity.rows.Get(1).id + ":" + ctx.entity.rows.Len() + ":" + ctx.entity.group.Get("g").count
  delete ctx.entity.rows
  delete ctx.entity.group
}"#,
    ))
    .expect("second hook");

    let out = hook::apply_post_read_hooks_for_entity("", "chain", &entity(r#"{"id":"x"}"#));
    assert_eq!(fmt_field(&out, "first"), "o0");
    assert_eq!(fmt_field(&out, "second"), "o0:o1:3:3");
}

#[test]
fn dotted_filters_reach_plain_nested_objects() {
    let _s = setup(true);
    api::create_entity_type(b"deep").expect("create deep");
    write(
        "deep",
        obj(vec![
            ("id", s("d1")),
            (
                "meta",
                elysiandb::gocompat::json::Value::Object(obj(vec![("name", s("a"))])),
            ),
        ]),
    );
    write(
        "deep",
        obj(vec![
            ("id", s("d2")),
            (
                "meta",
                elysiandb::gocompat::json::Value::Object(obj(vec![("name", s("b"))])),
            ),
        ]),
    );

    let e = entity(r#"{"id":"x"}"#);
    let script = r#"function postRead(ctx) {
  var rows = ctx.query("deep", { "meta.name": { eq: "a" } })
  ctx.entity.ids = rows.map(function (r) { return r.id }).join(",")
  ctx.entity.n = ctx.count("deep", { "meta.name": { eq: "a" } })
}"#;
    if let Err(err) = hook::apply_post_read_script("", script, &e, true) {
        panic!("{err}");
    }
    assert_eq!(fmt_field(&e, "ids"), "d1");
    assert_eq!(fmt_field(&e, "n"), "1");
}

const NESTED_ROWS: usize = 16_400;

const NESTED_SCRIPT: &str = r#"function postRead(ctx) {
  var spin = 0
  for (var j = 0; j < 400000; j++) { spin += j % 7 }
  var tag = ctx.entity.id
  var rows = ctx.query("item", {})
  var total = 0
  for (var i = 0; i < rows.length; i++) {
    if (rows[i].tag !== tag) { total += rows[i].v || 0 }
  }
  ctx.entity.total = total
  ctx.entity.spin = spin
}"#;

#[test]
fn nested_reads_finish() {
    let _s = setup(true);
    hook::init_hooks();
    hook::set_folds_enabled(true);
    api::create_entity_type(b"item").expect("create item");
    for i in 0..NESTED_ROWS {
        write(
            "item",
            obj(vec![
                ("id", s(&format!("i{i:05}"))),
                ("tag", s("t")),
                ("v", elysiandb::gocompat::json::Value::Number(1.0)),
            ]),
        );
    }

    let mut h = chain_hook("nested", 1, NESTED_SCRIPT);
    h.entity = "nested".to_string();
    hook::create_hook(&mut h).expect("nested hook");

    let before = hook::folds();
    let out = hook::apply_post_read_hooks_for_entity("", "nested", &entity(r#"{"id":"w0"}"#));
    assert_eq!(fmt_field(&out, "total"), NESTED_ROWS.to_string());
    let warmed = hook::folds();
    assert!(
        warmed.full_passes > before.full_passes,
        "the script should run on the view, stats {warmed:?}"
    );

    let size = 1.max((3 * globals::procs()).div_ceil(8));
    let holder = Guard::new(Some(Instant::now() + Duration::from_secs(40)), None);
    let held: Vec<_> = (1..size)
        .map(|_| api::acquire_hook_lane(Some(&holder)).expect("hold a place"))
        .collect();

    let last = api::acquire_hook_lane(Some(&holder)).expect("hold the last place");
    struct FoldsBack;
    impl Drop for FoldsBack {
        fn drop(&mut self) {
            hook::set_folds_enabled(true);
        }
    }
    let back = FoldsBack;
    hook::set_folds_enabled(false);
    let probe = hook::Request::new("")
        .with_guard(Arc::new(Guard::new(
            Some(Instant::now() + Duration::from_secs(30)),
            None,
        )))
        .post_read("nested", &entity(r#"{"id":"p0"}"#));
    drop(back);
    drop(last);
    assert_eq!(
        fmt_field(&probe, "total"),
        "<nil>",
        "the script should need a place of its own"
    );

    let guard = Arc::new(Guard::new(
        Some(Instant::now() + Duration::from_secs(30)),
        None,
    ));
    let out = hook::Request::new("")
        .with_guard(guard.clone())
        .post_read("nested", &entity(r#"{"id":"m1"}"#));
    drop(held);

    assert_eq!(guard.err(), None);
    assert_eq!(fmt_field(&out, "total"), NESTED_ROWS.to_string());
    let after = hook::folds();
    assert!(
        after.full_passes > warmed.full_passes,
        "the read should run on the view, stats {after:?}"
    );
}

const CROSSING_ROWS: usize = 10_000;

const CROSSING_SCRIPT: &str = r#"function postRead(ctx) {
  var spin = 0
  for (var j = 0; j < 400000; j++) { spin += j % 7 }
  var rows = ctx.query("item", { "author.name": { eq: "n" } })
  ctx.entity.n = rows.length
}"#;

struct FoldsOn;

impl Drop for FoldsOn {
    fn drop(&mut self) {
        hook::set_folds_enabled(true);
    }
}

fn crossing_setup() -> (FoldsOn, super::Setup) {
    let setup = super::setup_with(|cfg| {
        cfg.api.hooks.enabled = true;
        cfg.api.hooks.timeout_ms = 10_000;
        cfg.api.query.workers = 1;
    });
    hook::init_hooks();
    let folds = FoldsOn;
    hook::set_folds_enabled(false);
    api::create_entity_type(b"item").expect("create item");
    api::create_entity_type(b"person").expect("create person");
    write("person", obj(vec![("id", s("u1")), ("name", s("n"))]));
    for i in 0..CROSSING_ROWS {
        write(
            "item",
            obj(vec![
                ("id", s(&format!("i{i:05}"))),
                ("text", s("alpha beta")),
                (
                    "tags",
                    elysiandb::gocompat::json::Value::Array(vec![s("t"), s("u")]),
                ),
                (
                    "author",
                    elysiandb::gocompat::json::Value::Object(obj(vec![
                        ("@entity", s("person")),
                        ("id", s("u1")),
                    ])),
                ),
            ]),
        );
    }

    let mut h = chain_hook("crossing", 1, CROSSING_SCRIPT);
    h.entity = "crossing".to_string();
    hook::create_hook(&mut h).expect("crossing hook");
    let warm = hook::Request::new("").post_read("crossing", &entity(r#"{"id":"w"}"#));
    assert_eq!(fmt_field(&warm, "n"), CROSSING_ROWS.to_string());

    (folds, setup)
}

fn hold_hook_places(holder: &Guard) -> Vec<api::plan::LaneSlot> {
    let size = 1.max((3 * globals::procs()).div_ceil(8));
    (1..size)
        .map(|_| api::acquire_hook_lane(Some(holder)).expect("hold a place"))
        .collect()
}

fn crossing_read(id: &str) -> (String, Arc<Guard>) {
    let guard = Arc::new(Guard::new(
        Some(Instant::now() + Duration::from_secs(30)),
        None,
    ));
    let out = hook::Request::new("")
        .with_guard(guard.clone())
        .post_read("crossing", &entity(&format!(r#"{{"id":"{id}"}}"#)));

    (fmt_field(&out, "n"), guard)
}

#[test]
fn crossing_filters_finish_alone() {
    let _s = crossing_setup();
    let holder = Guard::new(Some(Instant::now() + Duration::from_secs(40)), None);
    let held = hold_hook_places(&holder);

    let (n, guard) = crossing_read("a");
    drop(held);

    assert_eq!(guard.err(), None);
    assert_eq!(n, CROSSING_ROWS.to_string());
}

#[test]
fn crossing_filters_finish() {
    use std::sync::mpsc;

    let _s = crossing_setup();

    let (at_tx, at_rx) = mpsc::channel::<()>();
    let (go_tx, go_rx) = mpsc::channel::<()>();
    let (done_tx, done_rx) = mpsc::channel::<(bool, Option<api::GuardError>)>();
    let reader = std::thread::spawn(move || {
        let guard = Arc::new(Guard::new(
            Some(Instant::now() + Duration::from_secs(30)),
            None,
        ));
        let mut n = 0usize;
        let mut got = false;
        let mut f = |_d: elysiandb::ariane::Doc| -> bool {
            n += 1;
            if n == 1 {
                std::thread::sleep(Duration::from_millis(20));
            }
            if n == 300 {
                let _ = at_tx.send(());
                let _ = go_rx.recv_timeout(Duration::from_secs(40));
                let patient = Guard::until(Some(guard.clone()), None);
                got = api::acquire_hook_lane(Some(&patient)).is_ok();
            }
            true
        };
        let res = api::plan(api::ListQuery {
            entity: b"item",
            search: b"alpha",
            guard: Some(&guard),
            each: Some(&mut f),
            ..api::ListQuery::default()
        });
        let _ = done_tx.send((got, res.err));
    });
    at_rx
        .recv_timeout(Duration::from_secs(40))
        .expect("the reader should reach its pause");

    let mut filters = elysiandb::query::Filters::new();
    filters
        .entry(b"tags".to_vec())
        .or_default()
        .insert(b"all".to_vec(), b"t".to_vec());
    let probe = Guard::new(Some(Instant::now() + Duration::from_millis(800)), None);
    let r = api::plan(api::ListQuery {
        entity: b"item",
        filters: Some(&filters),
        guard: Some(&probe),
        ..api::ListQuery::default()
    });
    assert_eq!(
        r.err,
        Some(api::GuardError::Deadline),
        "the reader should hold the query place"
    );

    let holder = Guard::new(Some(Instant::now() + Duration::from_secs(40)), None);
    let held = hold_hook_places(&holder);
    let hook_thread = std::thread::spawn(|| crossing_read("b"));

    let t = Instant::now();
    while api::heavy_waiting() < 1 && t.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        api::heavy_waiting(),
        1,
        "the hook query should ask for the query place"
    );
    let _ = go_tx.send(());
    let t = Instant::now();
    let mut most = 0;
    while most < 2 && t.elapsed() < Duration::from_secs(5) {
        most = most.max(api::heavy_waiting());
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(most, 2, "the reader should ask for the last hook place");

    let _ = hook_thread.join().expect("hook thread");
    let (got, err) = done_rx
        .recv_timeout(Duration::from_secs(45))
        .expect("the reader should end");
    reader.join().expect("reader thread");
    drop(held);

    assert_eq!(err, None, "the reader should not run out of time");
    assert!(got, "the reader should get the last hook place");
}

#[test]
fn crossing_filters_charge_nothing_to_the_request() {
    use elysiandb::memory;

    struct Budget;
    impl Drop for Budget {
        fn drop(&mut self) {
            memory::configure(0);
        }
    }

    let _s = crossing_setup();
    let mut h = chain_hook(
        "plain",
        1,
        r#"function postRead(ctx) {
  ctx.entity.n = ctx.query("item", { "author.name": { eq: "n" } }).length
}"#,
    );
    h.entity = "plain".to_string();
    hook::create_hook(&mut h).expect("plain hook");

    let _budget = Budget;
    memory::configure(1 << 40);
    let before = memory::REQUESTS.used();
    let guard = Arc::new(Guard::new(
        Some(Instant::now() + Duration::from_secs(30)),
        None,
    ));
    let out = hook::Request::new("")
        .with_guard(guard.clone())
        .post_read("plain", &entity(r#"{"id":"m"}"#));
    let after = memory::REQUESTS.used();
    guard.release_memory();

    assert_eq!(guard.err(), None);
    assert_eq!(fmt_field(&out, "n"), CROSSING_ROWS.to_string());
    assert_eq!(after, before, "the hook query should charge nothing");
}

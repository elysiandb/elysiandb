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

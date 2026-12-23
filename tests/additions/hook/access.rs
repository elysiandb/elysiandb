use elysiandb::api;
use elysiandb::gocompat::json::Value;
use elysiandb::hook;

use super::{entity, fmt_field, obj, s, setup_with, write};

const SCRIPT: &str = r#"
function postRead(ctx) {
  const rows = ctx.query("ledger", { f: { eq: "a" } });
  const ids = [];
  rows.forEach(function (r) { ids.push(r.id) });
  ctx.entity.ids = ids.join(",");
}
"#;

fn access(read_all: bool) {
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
    let mut acl = obj(vec![
        ("id", s("viewer::ledger")),
        ("username", s("viewer")),
        ("entity", s("ledger")),
        ("permissions", Value::Object(permissions)),
    ]);
    api::write_entity(b"_elysiandb_core_acl", &mut acl);
}

fn line(id: &str, owner: &str) {
    write(
        "ledger",
        obj(vec![
            ("id", s(id)),
            ("f", s("a")),
            ("_elysiandb_core_username", s(owner)),
        ]),
    );
}

fn seen() -> String {
    hook::reset_output_memo();
    let out = entity(r#"{"id":"x"}"#);
    if let Err(err) = hook::apply_post_read_script("viewer", SCRIPT, &out, false) {
        panic!("{err}");
    }
    fmt_field(&out, "ids")
}

fn start(read_all: bool) -> super::Setup {
    let s = setup_with(|cfg| {
        cfg.security.authentication.enabled = true;
        cfg.security.authentication.mode = "user".to_string();
    });
    api::create_entity_type(b"ledger").expect("create ledger");
    line("l1", "viewer");
    line("l2", "other");
    access(read_all);
    s
}

#[test]
fn a_query_follows_a_reader_narrowed_to_its_own_documents() {
    let _s = start(true);
    assert_eq!(seen(), "l1,l2");
    access(false);
    assert_eq!(seen(), "l1");
}

#[test]
fn a_query_follows_a_reader_widened_to_every_document() {
    let _s = start(false);
    assert_eq!(seen(), "l1");
    access(true);
    assert_eq!(seen(), "l1,l2");
}

#[test]
fn a_query_follows_a_reader_narrowed_after_successive_writes() {
    let _s = start(true);
    assert_eq!(seen(), "l1,l2");
    line("l3", "other");
    assert_eq!(seen(), "l1,l2,l3");
    line("l4", "viewer");
    assert_eq!(seen(), "l1,l2,l3,l4");
    access(false);
    assert_eq!(seen(), "l1,l4");
}

#[test]
fn a_query_advances_the_result_of_an_unchanged_reader() {
    let _s = start(true);
    assert_eq!(seen(), "l1,l2");
    line("l3", "other");
    assert_eq!(seen(), "l1,l2,l3");
    let before = hook::query_cache();
    line("l4", "viewer");
    assert_eq!(seen(), "l1,l2,l3,l4");
    let after = hook::query_cache();
    assert_eq!(after.misses, before.misses, "{after:?}");
    assert!(after.hits > before.hits, "{after:?}");
}

#[test]
fn a_query_rebuilt_after_many_writes_follows_the_reader() {
    let _s = start(true);
    assert_eq!(seen(), "l1,l2");
    let mut own = vec!["l1".to_string()];
    for i in 0..100 {
        let id = format!("m{i:03}");
        let owner = if i % 2 == 0 { "viewer" } else { "other" };
        line(&id, owner);
        if owner == "viewer" {
            own.push(id);
        }
    }
    access(false);
    assert_eq!(seen(), own.join(","));
}

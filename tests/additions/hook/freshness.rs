use elysiandb::api;
use elysiandb::hook::{self, Hook};

use super::{BUDGET_SCRIPT, Setup, entity, fmt_field, obj, s, setup, write};

const TOTAL_SCRIPT: &str = r#"function postRead(ctx) {
  var rows = ctx.query("expense", { month: { eq: ctx.entity.id } })
  var total = 0
  for (var i = 0; i < rows.length; i++) { total += rows[i].price || 0 }
  ctx.entity.total = total
}"#;

fn expense(id: &str, month: &str, price: f64) {
    write(
        "expense",
        obj(vec![
            ("id", s(id)),
            ("month", s(month)),
            ("price", elysiandb::gocompat::json::Value::Number(price)),
        ]),
    );
}

fn total(request: &hook::Request, month: &str) -> String {
    let out = request.post_read("period", &entity(&format!(r#"{{"id":"{month}"}}"#)));

    fmt_field(&out, "total")
}

fn computed() -> (i64, i64, i64) {
    let stats = hook::folds();

    (stats.cached, stats.incremental, stats.full_passes)
}

fn post_read_hook(entity: &str, script: &str) {
    let mut total_hook = Hook {
        entity: entity.to_string(),
        name: "total".to_string(),
        event: hook::HOOK_EVENT_POST_READ.to_string(),
        language: "javascript".to_string(),
        enabled: true,
        bypass_acl: true,
        priority: 1,
        script: script.to_string(),
        ..Hook::default()
    };
    hook::create_hook(&mut total_hook).expect("total hook");
}

fn purchase(id: &str, month: &str, price: f64) {
    write(
        "purchase",
        obj(vec![
            ("id", s(id)),
            ("budget_month", s(month)),
            ("status", s("achete")),
            ("price", elysiandb::gocompat::json::Value::Number(price)),
        ]),
    );
}

fn spent(request: &hook::Request, month: &str) -> String {
    let out = request.post_read("budget", &entity(&format!(r#"{{"id":"{month}"}}"#)));

    fmt_field(&out, "raw_total")
}

fn two_budget_months() -> Setup {
    let setup = setup(true);
    hook::init_hooks();
    api::create_entity_type(b"purchase").expect("create purchase");
    purchase("p1", "2020-05", 10.0);
    purchase("p2", "2020-06", 20.0);
    post_read_hook("budget", BUDGET_SCRIPT);
    spent(&hook::Request::new(""), "2020-05");
    spent(&hook::Request::new(""), "2020-06");
    hook::reset_output_memo();

    setup
}

fn two_months() -> Setup {
    let setup = setup(true);
    hook::init_hooks();
    api::create_entity_type(b"expense").expect("create expense");
    expense("e1", "may", 10.0);
    expense("e2", "june", 20.0);
    post_read_hook("period", TOTAL_SCRIPT);
    total(&hook::Request::new(""), "may");
    total(&hook::Request::new(""), "june");
    hook::reset_output_memo();

    setup
}

#[test]
fn a_total_computed_before_a_write_is_not_served_after_it() {
    let _s = two_months();
    let page = hook::Request::new("");
    let before = computed();
    assert_eq!(total(&page, "may"), "10");
    assert_ne!(computed(), before, "the total is read through a view");

    expense("e3", "june", 5.0);
    assert_eq!(total(&page, "june"), "20");

    assert_eq!(total(&hook::Request::new(""), "june"), "25");
}

#[test]
fn a_grouped_total_computed_before_a_write_is_not_served_after_it() {
    let _s = two_budget_months();
    let page = hook::Request::new("");
    let before = computed();
    assert_eq!(spent(&page, "2020-05"), "10");
    assert_ne!(computed(), before, "the total is read through a view");

    purchase("p3", "2020-06", 5.0);
    assert_eq!(spent(&page, "2020-06"), "20");

    assert_eq!(spent(&hook::Request::new(""), "2020-06"), "25");
}

#[test]
fn a_total_computed_before_a_wipe_is_not_served_after_it() {
    let _s = two_months();
    let page = hook::Request::new("");
    let before = computed();
    assert_eq!(total(&page, "may"), "10");
    assert_ne!(computed(), before, "the total is read through a view");

    api::delete_all_entities(b"expense");
    total(&page, "june");

    assert_eq!(total(&hook::Request::new(""), "june"), "0");
}

#[test]
fn a_total_that_is_still_current_is_computed_once() {
    let _s = two_months();
    let page = hook::Request::new("");
    assert_eq!(total(&page, "may"), "10");
    assert_eq!(total(&page, "june"), "20");
    let before = computed();

    assert_eq!(total(&hook::Request::new(""), "june"), "20");

    assert_eq!(computed(), before);
}

#[test]
fn a_total_computed_after_a_wipe_is_computed_once() {
    let _s = two_months();
    api::delete_all_entities(b"expense");
    expense("e3", "june", 7.0);
    let before = computed();
    assert_eq!(total(&hook::Request::new(""), "june"), "7");
    assert_ne!(computed(), before, "the total is read through a view");
    let before = computed();

    assert_eq!(total(&hook::Request::new(""), "june"), "7");

    assert_eq!(computed(), before);
}

#[test]
fn a_write_to_another_month_does_not_stop_a_total_from_being_kept() {
    let _s = two_months();
    let page = hook::Request::new("");
    assert_eq!(total(&page, "may"), "10");
    expense("e3", "april", 5.0);
    assert_eq!(total(&page, "june"), "20");
    let before = computed();

    assert_eq!(total(&hook::Request::new(""), "june"), "20");

    assert_eq!(computed(), before);
}

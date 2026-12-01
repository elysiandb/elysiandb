use elysiandb::api;
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::gocompat::rand::Rand;
use elysiandb::hook;

use super::{BUDGET_SCRIPT, entity, fmt_field, obj, random_purchase, rng, s, setup, write};

fn month(i: i64) -> String {
    format!("20{:02}-{:02}", 20 + i / 12, 1 + i % 12)
}

fn outcome(script: &str, parent: &str, folds: bool) -> String {
    hook::reset_output_memo();
    hook::set_folds_enabled(folds);
    let out = entity(parent);
    let res = hook::apply_post_read_script("", script, &out, true);
    hook::set_folds_enabled(true);

    let keys: Vec<String> = out.borrow().keys().cloned().collect();
    let fields = keys
        .iter()
        .map(|k| format!("{k}={}", fmt_field(&out, k)))
        .collect::<Vec<_>>()
        .join(" ");

    match res {
        Ok(_) => fields,
        Err(e) => format!("error {e} {fields}"),
    }
}

fn same(script: &str, parent: &str, label: &str) -> String {
    let fast = outcome(script, parent, true);
    let slow = outcome(script, parent, false);
    assert_eq!(fast, slow, "{label} {parent}: fold and script differ");

    fast
}

fn budget_parent(m: &str) -> String {
    format!(r#"{{"id":"{m}","cap":500.0,"spent_manual_adjust":1.5}}"#)
}

fn compare_months(label: &str) {
    for i in 0..132 {
        same(BUDGET_SCRIPT, &budget_parent(&month(i)), label);
    }
}

fn odd_purchase(r: &mut Rand, id: &str) -> Map {
    let mut d = random_purchase(r, id);
    match r.intn(9) {
        0 => {
            d.insert("budget_month".to_string(), Value::Number(5.0));
        }
        1 => {
            d.insert("budget_month".to_string(), s("2021-1"));
        }
        2 => {
            d.insert("installments".to_string(), s("3"));
        }
        3 => {
            d.insert("installments".to_string(), Value::Number(0.0));
        }
        4 => {
            d.insert("installment_amount".to_string(), s("12.5"));
        }
        5 => {
            d.insert("status".to_string(), s("wishlist"));
            d.insert("installments".to_string(), Value::Number(4.0));
        }
        _ => {}
    }

    d
}

#[test]
fn guarded_budget_answers_like_the_script_for_every_month() {
    let _s = setup(true);
    api::create_entity_type(b"purchase").expect("create purchase");

    let mut r = rng(217);
    for i in 0..3000 {
        let d = random_purchase(&mut r, &format!("p{i:05}"));
        write("purchase", d);
    }

    let before = hook::folds();
    compare_months("initial");
    let after = hook::folds();
    assert_eq!(
        after.fallbacks - before.fallbacks,
        132,
        "every month should be answered without the script loop, stats {after:?}"
    );
    assert!(
        after.full_passes > before.full_passes,
        "the months should be computed on the view, stats {after:?}"
    );

    for round in 0..60 {
        let id = format!("p{:05}", r.intn(3000));
        match r.intn(6) {
            0 => api::delete_entity_by_id(b"purchase", id.as_bytes()),
            1 => {
                let d = random_purchase(&mut r, &format!("n{round:05}"));
                write("purchase", d);
            }
            2 => {
                let mut d = random_purchase(&mut r, &id);
                d.insert("installments".to_string(), Value::Number(6.0));
                d.insert("installment_amount".to_string(), Value::Number(10.1));
                let _ = api::update_entity_by_id(b"purchase", id.as_bytes(), &d);
            }
            3 => {
                let _ = api::update_entity_by_id(
                    b"purchase",
                    id.as_bytes(),
                    &obj(vec![("installments", Value::Number(1.0))]),
                );
            }
            4 => {
                let _ = api::update_entity_by_id(
                    b"purchase",
                    id.as_bytes(),
                    &obj(vec![("budget_month", s(&month(r.intn(48))))]),
                );
            }
            _ => {
                let d = random_purchase(&mut r, &id);
                let _ = api::update_entity_by_id(b"purchase", id.as_bytes(), &d);
            }
        }

        if round % 6 == 5 {
            compare_months(&format!("round {round}"));
        } else {
            for i in [0, 11, 35, 36, 40, 47] {
                same(
                    BUDGET_SCRIPT,
                    &budget_parent(&month(i)),
                    &format!("round {round}"),
                );
            }
        }
    }
}

#[test]
fn guarded_budget_survives_odd_values() {
    let _s = setup(true);
    api::create_entity_type(b"purchase").expect("create purchase");

    let mut r = rng(2170);
    for i in 0..600 {
        let d = odd_purchase(&mut r, &format!("p{i:05}"));
        write("purchase", d);
    }

    compare_months("odd values");

    for i in 0..600 {
        let id = format!("p{i:05}");
        let d = random_purchase(&mut r, &id);
        let _ = api::update_entity_by_id(b"purchase", id.as_bytes(), &d);
    }
    compare_months("regular values");

    let _ = api::update_entity_by_id(
        b"purchase",
        b"p00007",
        &obj(vec![("budget_month", Value::Number(5.0))]),
    );
    compare_months("one number month");
}

#[test]
fn the_last_purchase_of_a_month_can_leave() {
    let _s = setup(true);
    api::create_entity_type(b"purchase").expect("create purchase");

    let mut r = rng(21);
    for i in 0..400 {
        let mut d = random_purchase(&mut r, &format!("p{i:05}"));
        d.insert("budget_month".to_string(), s(&month(r.intn(12))));
        write("purchase", d);
    }
    write(
        "purchase",
        obj(vec![
            ("id", s("lonely")),
            ("budget_month", s(&month(30))),
            ("status", s("achete")),
            ("price", Value::Number(42.25)),
        ]),
    );

    let parent = budget_parent(&month(30));
    let got = same(BUDGET_SCRIPT, &parent, "before");
    assert!(got.contains("purchase_count=1"), "{got}");

    let _ = api::update_entity_by_id(
        b"purchase",
        b"lonely",
        &obj(vec![("budget_month", s(&month(31)))]),
    );
    let got = same(BUDGET_SCRIPT, &parent, "moved");
    assert!(got.contains("purchase_count=0"), "{got}");
    same(BUDGET_SCRIPT, &budget_parent(&month(31)), "moved");

    api::delete_entity_by_id(b"purchase", b"lonely");
    same(BUDGET_SCRIPT, &budget_parent(&month(31)), "deleted");
    compare_months("deleted");
}

const KEYED_SCRIPT: &str = r#"function postRead(ctx) {
  var key = ctx.entity.key
  if (ctx.entity.nan) { key = 0 / 0 }
  if (ctx.entity.negzero) { key = -0 }
  var rows = ctx.query("keyed", {})
  var total = 0, count = 0
  for (var i = 0; i < rows.length; i++) {
    var p = rows[i]
    if (p.f !== key) { continue }
    total += p.amount
    count++
  }
  ctx.entity.total = total
  ctx.entity.count = count
}"#;

const SWAPPED_SCRIPT: &str = r#"function postRead(ctx) {
  var key = ctx.entity.key
  if (ctx.entity.nan) { key = 0 / 0 }
  if (ctx.entity.negzero) { key = -0 }
  var rows = ctx.query("keyed", {})
  var total = 0, count = 0
  for (var i = 0; i < rows.length; i++) {
    var p = rows[i]
    if (key !== p.f) { continue }
    total += p.amount
    count++
  }
  ctx.entity.total = total
  ctx.entity.count = count
}"#;

const TAIL_SCRIPT: &str = r#"function postRead(ctx) {
  var key = ctx.entity.key
  if (ctx.entity.nan) { key = 0 / 0 }
  if (ctx.entity.negzero) { key = -0 }
  var rows = ctx.query("keyed", {})
  var total = 0, count = 0
  for (var i = 0; i < rows.length; i++) {
    var p = rows[i]
    count++
    if (p.f === key) { total += p.amount }
  }
  ctx.entity.total = total
  ctx.entity.count = count
}"#;

const KEYED_PARENTS: [&str; 16] = [
    r#"{"id":"x","key":"ab"}"#,
    r#"{"id":"x","key":"Ab"}"#,
    r#"{"id":"x","key":"AB"}"#,
    r#"{"id":"x","key":"ab "}"#,
    r#"{"id":"x","key":0}"#,
    r#"{"id":"x","negzero":true}"#,
    r#"{"id":"x","key":1}"#,
    r#"{"id":"x","key":1.5}"#,
    r#"{"id":"x","key":"1"}"#,
    r#"{"id":"x","key":true}"#,
    r#"{"id":"x","key":false}"#,
    r#"{"id":"x","key":null}"#,
    r#"{"id":"x"}"#,
    r#"{"id":"x","nan":true}"#,
    r#"{"id":"x","key":{"a":1}}"#,
    r#"{"id":"x","key":"absent"}"#,
];

fn keyed_value(r: &mut Rand) -> Option<Value> {
    Some(match r.intn(13) {
        0 => s("ab"),
        1 => s("Ab"),
        2 => s("AB"),
        3 => s("ab "),
        4 => Value::Number(0.0),
        5 => Value::Number(-0.0),
        6 => Value::Number(1.0),
        7 => Value::Number(1.5),
        8 => s("1"),
        9 => Value::Bool(true),
        10 => Value::Bool(false),
        11 => Value::Null,
        _ => return None,
    })
}

fn keyed_doc(r: &mut Rand, id: &str) -> Map {
    let mut d = obj(vec![
        ("id", s(id)),
        (
            "amount",
            Value::Number(r.intn(100000) as f64 / 1000.0 + 0.1),
        ),
    ]);
    if let Some(v) = keyed_value(r) {
        d.insert("f".to_string(), v);
    }

    d
}

fn compare_keyed(label: &str) {
    for script in [KEYED_SCRIPT, SWAPPED_SCRIPT, TAIL_SCRIPT] {
        for parent in KEYED_PARENTS {
            same(script, parent, label);
        }
    }
}

#[test]
fn guard_keys_follow_strict_equality() {
    let _s = setup(true);
    api::create_entity_type(b"keyed").expect("create keyed");

    let mut r = rng(4217);
    for i in 0..1500 {
        let d = keyed_doc(&mut r, &format!("k{i:05}"));
        write("keyed", d);
    }

    let before = hook::folds();
    compare_keyed("initial");
    let after = hook::folds();
    assert_eq!(
        after.fallbacks - before.fallbacks,
        3 * KEYED_PARENTS.len() as i64 + 3,
        "only the parent with an object key should run the script loop, stats {after:?}"
    );

    for round in 0..40 {
        let id = format!("k{:05}", r.intn(1500));
        match r.intn(4) {
            0 => api::delete_entity_by_id(b"keyed", id.as_bytes()),
            1 => {
                let d = keyed_doc(&mut r, &format!("n{round:05}"));
                write("keyed", d);
            }
            _ => {
                let d = keyed_doc(&mut r, &id);
                let _ = api::update_entity_by_id(b"keyed", id.as_bytes(), &d);
            }
        }
        if round % 8 == 7 {
            compare_keyed(&format!("round {round}"));
        }
    }

    write(
        "keyed",
        obj(vec![
            ("id", s("nested")),
            ("f", Value::Object(obj(vec![("a", Value::Number(1.0))]))),
            ("amount", Value::Number(1.0)),
        ]),
    );
    compare_keyed("nested value");

    api::delete_entity_by_id(b"keyed", b"nested");
    compare_keyed("nested value removed");
}

const ERROR_AFTER_GUARD: &str = r#"function postRead(ctx) {
  var month = ctx.entity.id
  var rows = ctx.query("labelled", {})
  var total = 0
  for (var i = 0; i < rows.length; i++) {
    var p = rows[i]
    if (p.m !== month) { continue }
    total += p.label.split("-")[0].length
  }
  ctx.entity.total = total
}"#;

const ERROR_IN_REST: &str = r#"function postRead(ctx) {
  var month = ctx.entity.id
  var rows = ctx.query("labelled", {})
  var total = 0
  for (var i = 0; i < rows.length; i++) {
    var p = rows[i]
    if (p.spread) {
      if (p.label.split("-")[0] > month) { continue }
      total += 1
      continue
    }
    if (p.m !== month) { continue }
    total += 2
  }
  ctx.entity.total = total
}"#;

#[test]
fn script_errors_surface_for_the_parents_that_reach_them() {
    let _s = setup(true);
    api::create_entity_type(b"labelled").expect("create labelled");

    for i in 0..600 {
        write(
            "labelled",
            obj(vec![
                ("id", s(&format!("l{i:04}"))),
                ("m", s(&month(i % 12))),
                ("label", s(&format!("{}-x", month(i % 7)))),
                ("spread", Value::Bool(i % 4 == 0)),
            ]),
        );
    }

    let parents: Vec<String> = (0..14)
        .map(|i| format!(r#"{{"id":"{}"}}"#, month(i)))
        .collect();
    let check = |label: &str| -> Vec<String> {
        let mut out = Vec::new();
        for script in [ERROR_AFTER_GUARD, ERROR_IN_REST] {
            for p in &parents {
                out.push(same(script, p, label));
            }
        }
        out
    };

    let got = check("clean");
    assert!(got.iter().all(|o| !o.starts_with("error")), "{got:?}");

    let _ = api::update_entity_by_id(b"labelled", b"l0005", &obj(vec![("label", Value::Null)]));
    let got = check("null label");
    let failing = got.iter().filter(|o| o.starts_with("error")).count();
    assert!(
        failing > 0,
        "a null label must raise for its month: {got:?}"
    );
    assert!(
        failing < got.len(),
        "a null label must not raise for every month: {got:?}"
    );

    let _ = api::update_entity_by_id(b"labelled", b"l0004", &obj(vec![("label", Value::Null)]));
    check("null label in the rest");

    let _ = api::update_entity_by_id(b"labelled", b"l0005", &obj(vec![("label", s("2020-01-x"))]));
    let _ = api::update_entity_by_id(b"labelled", b"l0004", &obj(vec![("label", s("2020-01-x"))]));
    let got = check("fixed");
    assert!(got.iter().all(|o| !o.starts_with("error")), "{got:?}");
}

fn reader_access(user: &str, read_all: bool) -> Map {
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
        ("id", s(&format!("{user}::keyed"))),
        ("username", s(user)),
        ("entity", s("keyed")),
        ("permissions", Value::Object(permissions)),
    ])
}

#[test]
fn an_aggregate_counts_the_documents_its_reader_can_read() {
    let _s = super::setup_with(|cfg| {
        cfg.security.authentication.enabled = true;
        cfg.security.authentication.mode = "user".to_string();
    });
    api::create_entity_type(b"keyed").expect("create keyed");

    let mut want = 0.0f64;
    let mut seen = 0;
    let mut want_all = 0.0f64;
    let mut seen_all = 0;
    for i in 0..1200 {
        let owner = if i % 3 == 0 { "own" } else { "other" };
        let key = ["ab", "cd"][i % 2];
        let amount = (i % 97) as f64 + 0.25;
        if key == "ab" {
            want_all += amount;
            seen_all += 1;
        }
        if owner == "own" && key == "ab" {
            want += amount;
            seen += 1;
        }
        write(
            "keyed",
            obj(vec![
                ("id", s(&format!("k{i:05}"))),
                ("f", s(key)),
                ("amount", Value::Number(amount)),
                ("_elysiandb_core_username", s(owner)),
            ]),
        );
    }
    let mut all = reader_access("all", true);
    api::write_entity(b"_elysiandb_core_acl", &mut all);
    let mut own = reader_access("own", false);
    api::write_entity(b"_elysiandb_core_acl", &mut own);

    let run = |user: &str| -> (String, String) {
        hook::reset_output_memo();
        let out = entity(r#"{"id":"x","key":"ab"}"#);
        if let Err(err) = hook::apply_post_read_script(user, KEYED_SCRIPT, &out, false) {
            panic!("{err}");
        }
        (fmt_field(&out, "total"), fmt_field(&out, "count"))
    };

    let before = hook::folds();
    run("all");
    let (total_all, count_all) = run("all");
    let after = hook::folds();
    assert_eq!(
        after.fallbacks, before.fallbacks,
        "aggregate read in full, stats {after:?}"
    );
    assert_eq!(count_all, seen_all.to_string(), "count read in full");
    assert_eq!(
        total_all.parse::<f64>().ok(),
        Some(want_all),
        "total read in full"
    );

    let (total, count) = run("own");
    assert_eq!(count, seen.to_string(), "count read by its reader");
    assert_eq!(
        total.parse::<f64>().ok(),
        Some(want),
        "total read by its reader"
    );
}

struct TightBudget;

impl Drop for TightBudget {
    fn drop(&mut self) {
        elysiandb::memory::configure(0);
    }
}

#[test]
fn aggregates_stay_exact_under_a_tight_memory_budget() {
    let _s = setup(true);
    api::create_entity_type(b"tight").expect("create tight");

    for i in 0..3000 {
        write(
            "tight",
            obj(vec![
                ("id", s(&format!("k{i:05}"))),
                ("f", s(&format!("v{i}"))),
                ("amount", Value::Number((i % 89) as f64 + 0.5)),
            ]),
        );
    }

    elysiandb::memory::configure(16 << 20);
    let _budget = TightBudget;
    hook::reset_query_cache();

    let script = KEYED_SCRIPT.replace(r#"ctx.query("keyed""#, r#"ctx.query("tight""#);
    for round in 0..3 {
        for i in [0, 1, 7, 700, 1499, 2000] {
            same(
                &script,
                &format!(r#"{{"id":"x","key":"v{i}"}}"#),
                &format!("round {round}"),
            );
        }
    }
}

const LEDGER_SCRIPT: &str = r#"function postRead(ctx) {
  var month = ctx.entity.id
  var rows = ctx.query("ledger", {})
  var total = 0, count = 0
  for (var i = 0; i < rows.length; i++) {
    var p = rows[i]
    if (p.kind !== "keep") { continue }
    if (p.m !== month) { continue }
    total += p.label.length + p.note.length + p.amount
    count++
  }
  ctx.entity.total = total
  ctx.entity.count = count
}"#;

fn ledger_doc(i: usize, round: usize) -> Map {
    let kind = if i % 5 < 3 { "skip" } else { "keep" };
    obj(vec![
        ("id", s(&format!("l{i:05}"))),
        ("kind", s(kind)),
        ("m", s(&month((i % 12) as i64))),
        ("label", s(&format!("label-{i}-{round}"))),
        ("note", s(&format!("note-{round}-{i}"))),
        ("amount", Value::Number((i % 41) as f64 + 0.75)),
    ])
}

#[test]
fn a_view_keeps_only_the_rows_it_folds() {
    let _s = setup(true);
    api::create_entity_type(b"ledger").expect("create ledger");

    for i in 0..3000 {
        write("ledger", ledger_doc(i, 0));
    }
    for i in 0..12 {
        same(LEDGER_SCRIPT, &budget_parent(&month(i)), "initial");
    }

    for round in 1..5 {
        for i in (0..3000).filter(|i| i % 5 < 3).take(500) {
            let d = ledger_doc(i, round);
            let id = format!("l{i:05}");
            let _ = api::update_entity_by_id(b"ledger", id.as_bytes(), &d);
        }
        for i in [0, 5, 11] {
            same(
                LEDGER_SCRIPT,
                &budget_parent(&month(i)),
                &format!("round {round}"),
            );
        }
        let stats = hook::folds();
        assert!(
            stats.interned <= 2600,
            "round {round}: the view holds {} strings",
            stats.interned
        );
    }
}

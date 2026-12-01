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

    let range = KEYED_SCRIPT.replace(
        "if (p.f !== key) { continue }",
        "if (p.f > key) { continue }",
    );
    let run_range = |user: &str| -> (String, String) {
        hook::reset_output_memo();
        let out = entity(r#"{"id":"x","key":"ab"}"#);
        if let Err(err) = hook::apply_post_read_script(user, &range, &out, false) {
            panic!("{err}");
        }
        (fmt_field(&out, "total"), fmt_field(&out, "count"))
    };
    let before = hook::folds();
    run_range("all");
    let (total_all, count_all) = run_range("all");
    let after = hook::folds();
    assert_eq!(
        after.fallbacks, before.fallbacks,
        "aggregate by range read in full, stats {after:?}"
    );
    assert!(after.probes > before.probes, "stats {after:?}");
    assert_eq!(
        count_all,
        seen_all.to_string(),
        "count by range read in full"
    );
    assert_eq!(
        total_all.parse::<f64>().ok(),
        Some(want_all),
        "total by range read in full"
    );
    let (total, count) = run_range("own");
    assert_eq!(count, seen.to_string(), "count by range read by its reader");
    assert_eq!(
        total.parse::<f64>().ok(),
        Some(want),
        "total by range read by its reader"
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
        for i in [0, 1, 7, 700, 1499, 2000, 4000] {
            let got = outcome(&script, &format!(r#"{{"id":"x","key":"v{i}"}}"#), true);
            if got.starts_with("error") {
                assert!(got.contains("server busy"), "round {round} v{i}: {got}");
                continue;
            }
            let (total, count) = if i < 3000 {
                (format!("{}", (i % 89) as f64 + 0.5), "1")
            } else {
                ("0".to_string(), "0")
            };
            let words: Vec<&str> = got.split(' ').collect();
            assert!(
                words.contains(&format!("total={total}").as_str())
                    && words.contains(&format!("count={count}").as_str()),
                "round {round} v{i}: {got}"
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

const WEIGHTED_SCRIPT: &str = r#"function postRead(ctx) {
  var month = ctx.entity.id
  var purchases = ctx.query("purchase", { status: { neq: "annule" } })
  var total = 0, weight = 0
  for (var i = 0; i < purchases.length; i++) {
    var p = purchases[i]
    if (!p.budget_month || p.status === "wishlist") { continue }
    var n = p.installments || 1
    var a = p.budget_month.split("-")
    if (n > 1) {
      var b = month.split("-")
      var k = (parseInt(b[0], 10) - parseInt(a[0], 10)) * 12 + parseInt(b[1], 10) - parseInt(a[1], 10)
      if (k < 0 || k >= n) { continue }
      total += (p.installment_amount || 0) * (k + 1) / n
      weight += parseInt(a[1], 10) + k + parseInt(b[1], 10) * 100
    } else {
      if (p.budget_month !== month) { continue }
      total += p.price || 0
      weight += a[0].length
    }
  }
  ctx.entity.total = total
  ctx.entity.weight = weight
}"#;

fn compare_weighted(label: &str) {
    for i in 0..132 {
        same(WEIGHTED_SCRIPT, &budget_parent(&month(i)), label);
    }
}

#[test]
fn replayed_rows_read_the_values_of_their_path() {
    let _s = setup(true);
    api::create_entity_type(b"purchase").expect("create purchase");

    let mut r = rng(1217);
    for i in 0..2500 {
        let d = random_purchase(&mut r, &format!("p{i:05}"));
        write("purchase", d);
    }

    let before = hook::folds();
    compare_weighted("initial");
    let after = hook::folds();
    assert_eq!(
        after.fallbacks - before.fallbacks,
        132,
        "every month should be answered without the script loop, stats {after:?}"
    );

    for round in 0..30 {
        let id = format!("p{:05}", r.intn(2500));
        let d = random_purchase(&mut r, &id);
        let _ = api::update_entity_by_id(b"purchase", id.as_bytes(), &d);
        if round % 10 == 9 {
            compare_weighted(&format!("round {round}"));
        }
    }
}

#[test]
fn kept_traces_serve_after_writes() {
    let _s = setup(true);
    api::create_entity_type(b"purchase").expect("create purchase");

    let mut r = rng(2217);
    let mut spread: Vec<String> = Vec::new();
    for i in 0..2500 {
        let id = format!("p{i:05}");
        let mut d = random_purchase(&mut r, &id);
        if i % 3 == 0 {
            d.insert("status".to_string(), s("achete"));
            d.insert("installments".to_string(), Value::Number(4.0));
            d.insert("installment_amount".to_string(), Value::Number(10.5));
            spread.push(id);
        }
        write("purchase", d);
    }

    compare_months("initial");
    let warm = hook::folds();

    for (round, id) in spread.iter().take(12).enumerate() {
        let _ = api::update_entity_by_id(
            b"purchase",
            id.as_bytes(),
            &obj(vec![(
                "installment_amount",
                Value::Number(round as f64 + 0.25),
            )]),
        );
    }
    compare_months("after writes");
    let after = hook::folds();

    assert!(
        after.full_passes > warm.full_passes,
        "the writes should make some months compute again, stats {after:?}"
    );
    assert_eq!(
        after.probes, warm.probes,
        "the groups should not be probed again, stats {warm:?} -> {after:?}"
    );
}

#[test]
fn a_failing_sum_in_a_group_runs_the_script() {
    let _s = setup(true);
    api::create_entity_type(b"purchase").expect("create purchase");

    let mut r = rng(3217);
    for i in 0..1500 {
        let mut d = random_purchase(&mut r, &format!("p{i:05}"));
        if i == 40 {
            d.insert("status".to_string(), s("achete"));
            d.insert("budget_month".to_string(), s(&month(10)));
            d.insert("installments".to_string(), Value::Number(3.0));
            d.insert("installment_amount".to_string(), Value::Number(7.5));
        }
        write("purchase", d);
    }

    compare_months("initial");

    let _ = api::update_entity_by_id(
        b"purchase",
        b"p00040",
        &obj(vec![("installment_amount", s("12.5"))]),
    );
    let before = hook::folds();
    let got = same(BUDGET_SCRIPT, &budget_parent(&month(11)), "text amount");
    let after = hook::folds();
    assert!(got.contains("12.5"), "{got}");
    assert!(
        after.fallbacks - before.fallbacks >= 2,
        "a text amount should run the script loop, stats {after:?}"
    );
    compare_months("text amount");

    let _ = api::update_entity_by_id(
        b"purchase",
        b"p00040",
        &obj(vec![("installment_amount", Value::Number(12.5))]),
    );
    compare_months("number again");
}

const COMPUTED_SCRIPT: &str = r#"function postRead(ctx) {
  var month = ctx.entity.id
  var purchases = ctx.query("purchase", { status: { neq: "annule" } })
  var total = 0, count = 0
  for (var i = 0; i < purchases.length; i++) {
    var p = purchases[i]
    if (!p.budget_month || p.status === "wishlist") { continue }
    var amt = (p.price || 0) * 3 + (p.installment_amount || 0)
    if (p.budget_month > month) { continue }
    total += amt
    count++
  }
  ctx.entity.total = total
  ctx.entity.count = count
}"#;

#[test]
fn a_value_computed_before_the_condition_stays_exact() {
    let _s = setup(true);
    api::create_entity_type(b"purchase").expect("create purchase");

    let mut r = rng(5217);
    for i in 0..6000 {
        let d = random_purchase(&mut r, &format!("p{i:05}"));
        write("purchase", d);
    }

    for i in 0..60 {
        same(COMPUTED_SCRIPT, &budget_parent(&month(i)), "initial");
    }
    for round in 0..20 {
        let id = format!("p{:05}", r.intn(6000));
        let d = random_purchase(&mut r, &id);
        let _ = api::update_entity_by_id(b"purchase", id.as_bytes(), &d);
        same(
            COMPUTED_SCRIPT,
            &budget_parent(&month(round % 40)),
            &format!("round {round}"),
        );
    }
}

const SIGNED_SCRIPT: &str = r#"function postRead(ctx) {
  var month = ctx.entity.id
  var rows = ctx.query("signed", {})
  var pos = 0, neg = 0, nan = 0
  for (var i = 0; i < rows.length; i++) {
    var p = rows[i]
    if (p.m > month) { continue }
    var y = p.x / p.x
    if (y !== y) {
      nan += p.amount
    } else if (1 / p.x < 0) {
      neg += p.amount
    } else {
      pos += p.amount
    }
  }
  ctx.entity.pos = pos
  ctx.entity.neg = neg
  ctx.entity.nan = nan
}"#;

#[test]
fn signed_zeros_and_nan_keep_their_own_rows() {
    let _s = setup(true);
    api::create_entity_type(b"signed").expect("create signed");

    let xs = [0.0, -0.0, 1.0, -2.5];
    for i in 0..1200 {
        write(
            "signed",
            obj(vec![
                ("id", s(&format!("s{i:05}"))),
                ("m", s(&month((i % 6) as i64))),
                ("x", Value::Number(xs[i % 4])),
                ("amount", Value::Number((i % 13) as f64 + 0.125)),
            ]),
        );
    }

    let before = hook::folds();
    for i in 0..8 {
        same(SIGNED_SCRIPT, &budget_parent(&month(i)), "initial");
    }
    let after = hook::folds();
    assert_eq!(
        after.fallbacks - before.fallbacks,
        8,
        "every month should be answered without the script loop, stats {after:?}"
    );
}

#[test]
fn a_rebuilt_view_answers_the_same() {
    let _s = setup(true);
    api::create_entity_type(b"purchase").expect("create purchase");

    let mut r = rng(6217);
    for i in 0..2500 {
        let d = random_purchase(&mut r, &format!("p{i:05}"));
        write("purchase", d);
    }

    let first: Vec<String> = (0..48)
        .map(|i| same(WEIGHTED_SCRIPT, &budget_parent(&month(i)), "first"))
        .collect();
    let warm = hook::folds();

    hook::reset_query_cache();
    let again: Vec<String> = (0..48)
        .map(|i| same(WEIGHTED_SCRIPT, &budget_parent(&month(i)), "again"))
        .collect();
    let after = hook::folds();

    assert_eq!(first, again, "the same months give the same answers");
    assert!(
        after.probes > warm.probes,
        "a new view should check its groups again, stats {warm:?} -> {after:?}"
    );
}

const RANGE_SCRIPT: &str = r#"function postRead(ctx) {
  var month = ctx.entity.id
  var rows = ctx.query("shrink", {})
  var total = 0, count = 0
  for (var i = 0; i < rows.length; i++) {
    var p = rows[i]
    if (p.m > month) { continue }
    total += p.amount
    count++
  }
  ctx.entity.total = total
  ctx.entity.count = count
}"#;

#[test]
fn aggregates_stay_exact_when_the_budget_shrinks() {
    let _s = setup(true);
    api::create_entity_type(b"shrink").expect("create shrink");

    let mut amounts: Vec<(String, f64)> = Vec::new();
    for i in 0..3000 {
        let m = month((i % 24) as i64);
        let amount = (i % 53) as f64 + 0.375;
        amounts.push((m.clone(), amount));
        write(
            "shrink",
            obj(vec![
                ("id", s(&format!("s{i:05}"))),
                ("m", s(&m)),
                ("label", s(&format!("label-{i}"))),
                ("amount", Value::Number(amount)),
            ]),
        );
    }

    let check = |amounts: &[(String, f64)], label: &str| {
        for i in [0, 3, 11, 23, 30] {
            let m = month(i);
            let got = outcome(RANGE_SCRIPT, &budget_parent(&m), true);
            if got.starts_with("error") {
                assert!(got.contains("server busy"), "{label} {m}: {got}");
                continue;
            }
            let mut total = 0.0;
            let mut count = 0;
            for (x, a) in amounts {
                if x.as_str() <= m.as_str() {
                    total += a;
                    count += 1;
                }
            }
            let words: Vec<&str> = got.split(' ').collect();
            assert!(
                words.contains(&format!("total={total}").as_str())
                    && words.contains(&format!("count={count}").as_str()),
                "{label} {m}: {got}"
            );
        }
    };

    check(&amounts, "warm");
    elysiandb::memory::configure(16 << 20);
    let _budget = TightBudget;
    write(
        "shrink",
        obj(vec![
            ("id", s("s99999")),
            ("m", s(&month(2))),
            ("label", s("late")),
            ("amount", Value::Number(4.5)),
        ]),
    );
    amounts.push((month(2), 4.5));
    check(&amounts, "tight");
}

#[test]
fn a_view_shrinks_after_most_rows_are_deleted() {
    let _s = setup(true);
    api::create_entity_type(b"ledger").expect("create ledger");

    for i in 0..3000 {
        let mut d = ledger_doc(i, 0);
        d.insert("kind".to_string(), s("keep"));
        write("ledger", d);
    }
    for i in 0..12 {
        same(LEDGER_SCRIPT, &budget_parent(&month(i)), "full");
    }
    let full = hook::folds();

    for i in 0..3000 {
        if i % 10 != 0 {
            api::delete_entity_by_id(b"ledger", format!("l{i:05}").as_bytes());
        }
    }
    for i in 0..12 {
        same(LEDGER_SCRIPT, &budget_parent(&month(i)), "after deletes");
    }
    let mut d = ledger_doc(0, 1);
    d.insert("kind".to_string(), s("keep"));
    let _ = api::update_entity_by_id(b"ledger", b"l00000", &d);
    for i in 0..12 {
        same(LEDGER_SCRIPT, &budget_parent(&month(i)), "after a write");
    }
    let after = hook::folds();

    assert!(
        after.interned * 4 < full.interned,
        "strings {} -> {}",
        full.interned,
        after.interned
    );
    assert!(
        after.bytes < full.bytes,
        "bytes {} -> {}",
        full.bytes,
        after.bytes
    );
}

const SIGNED_KEY_SCRIPT: &str = r#"function postRead(ctx) {
  var key = ctx.entity.key
  if (ctx.entity.nan) { key = 0 / 0 }
  if (ctx.entity.negzero) { key = -0 }
  var rows = ctx.query("numbers", {})
  var total = 0, count = 0, inv = 0
  for (var i = 0; i < rows.length; i++) {
    var p = rows[i]
    if (1 / (p.n - key) < 0) { continue }
    total += p.amount
    inv += 1 / (p.n - key)
    count++
  }
  ctx.entity.total = total
  ctx.entity.count = count
  ctx.entity.inv = inv
}"#;

#[test]
fn signed_zero_and_nan_values_on_grouped_rows() {
    let _s = setup(true);
    api::create_entity_type(b"numbers").expect("create numbers");

    let ns = [-1.0, 0.0, -0.0, 0.5, 2.0];
    for i in 0..1500 {
        write(
            "numbers",
            obj(vec![
                ("id", s(&format!("n{i:05}"))),
                ("n", Value::Number(ns[i % 5])),
                ("amount", Value::Number((i % 17) as f64 + 0.25)),
            ]),
        );
    }

    let parents = [
        r#"{"id":"x","negzero":true}"#,
        r#"{"id":"x","key":0}"#,
        r#"{"id":"x","nan":true}"#,
        r#"{"id":"x","key":0.5}"#,
        r#"{"id":"x","key":-1}"#,
    ];
    let before = hook::folds();
    for round in 0..2 {
        for p in parents {
            same(SIGNED_KEY_SCRIPT, p, &format!("round {round}"));
        }
    }
    let after = hook::folds();
    assert_eq!(
        after.fallbacks - before.fallbacks,
        10,
        "every value should be answered without the script loop, stats {after:?}"
    );
}

#[test]
fn a_value_written_later_keeps_its_answer() {
    let _s = setup(true);
    api::create_entity_type(b"purchase").expect("create purchase");

    let mut r = rng(7217);
    for i in 0..1500 {
        let d = random_purchase(&mut r, &format!("p{i:05}"));
        write("purchase", d);
    }

    let later = month(40);
    same(WEIGHTED_SCRIPT, &budget_parent(&later), "absent");
    same(WEIGHTED_SCRIPT, &budget_parent(&month(41)), "absent");

    write(
        "purchase",
        obj(vec![
            ("id", s("later")),
            ("budget_month", s(&later)),
            ("status", s("achete")),
            ("price", Value::Number(12.25)),
            ("installments", Value::Number(3.0)),
            ("installment_amount", Value::Number(4.5)),
        ]),
    );
    for i in 38..44 {
        same(WEIGHTED_SCRIPT, &budget_parent(&month(i)), "present");
    }
}

const NEAR_SCRIPT: &str = r#"function postRead(ctx) {
  var key = ctx.entity.key
  var rows = ctx.query("near", {})
  var total = 0, count = 0
  for (var i = 0; i < rows.length; i++) {
    var p = rows[i]
    if (p.m > key) { continue }
    total += p.amount
    count++
  }
  ctx.entity.total = total
  ctx.entity.count = count
}"#;

#[test]
fn a_view_near_its_share_keeps_serving() {
    let _s = setup(true);
    api::create_entity_type(b"near").expect("create near");

    let mut rows: Vec<(String, f64)> = Vec::new();
    for i in 0..4000 {
        let m = format!("{:04}", i % 500);
        let amount = (i % 29) as f64 + 0.5;
        rows.push((m.clone(), amount));
        write(
            "near",
            obj(vec![
                ("id", s(&format!("n{i:05}"))),
                ("m", s(&m)),
                ("amount", Value::Number(amount)),
            ]),
        );
    }

    let keys: Vec<String> = (0..160).map(|j| format!("{:04}", j * 3)).collect();
    let check = |rows: &[(String, f64)], label: &str| {
        for k in keys.iter().step_by(7) {
            let got = outcome(NEAR_SCRIPT, &format!(r#"{{"id":"x","key":"{k}"}}"#), true);
            let mut total = 0.0;
            let mut count = 0;
            for (m, a) in rows {
                if m.as_str() <= k.as_str() {
                    total += a;
                    count += 1;
                }
            }
            let words: Vec<&str> = got.split(' ').collect();
            assert!(
                words.contains(&format!("total={total}").as_str())
                    && words.contains(&format!("count={count}").as_str()),
                "{label} {k}: {got}"
            );
        }
    };

    for k in &keys {
        outcome(NEAR_SCRIPT, &format!(r#"{{"id":"x","key":"{k}"}}"#), true);
    }
    check(&rows, "warm");
    let warm = hook::folds();
    let (held, traces) = (warm.bytes, warm.traces);
    assert!(traces > 0, "stats {warm:?}");

    let low = held - traces * 3 / 4;
    let high = held - traces / 4;
    let mut chosen = None;
    let mut budget: i64 = 1 << 20;
    while budget < 1 << 34 {
        elysiandb::memory::configure(budget);
        elysiandb::memory::set_level(elysiandb::memory::Level::Normal);
        let half = elysiandb::memory::HOOK_RESULTS.effective() / 2;
        if half > low && half < high {
            chosen = Some(budget);
            break;
        }
        budget += budget / 64;
    }
    let _budget = TightBudget;
    assert!(chosen.is_some(), "no budget between {low} and {high}");

    write(
        "near",
        obj(vec![
            ("id", s("n99999")),
            ("m", s("0003")),
            ("amount", Value::Number(1.5)),
        ]),
    );
    rows.push(("0003".to_string(), 1.5));

    let before = hook::folds();
    check(&rows, "near its share");
    let after = hook::folds();
    assert_eq!(
        after.fallbacks, before.fallbacks,
        "the view should keep answering, stats {after:?}"
    );
    assert!(
        after.traces < before.traces && after.views == before.views && after.bytes > 0,
        "the view should keep its rows, stats {before:?} -> {after:?}"
    );
}

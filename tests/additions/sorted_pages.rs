use std::io::Write;
use std::sync::Arc;

use elysiandb::api::{self, GuardError};
use elysiandb::ariane::{INDEX_FILTER, INDEX_SORT, IndexSpec, composite_spec};
use elysiandb::boot;
use elysiandb::configuration::Config;
use elysiandb::gocompat::json::{self, Map, Value};
use elysiandb::httpd::{Request, RequestCtx};
use elysiandb::query::{Filters, Ops, Sort};
use elysiandb::storage;

const ENTITY: &[u8] = b"item";
const DOCS: usize = 1500;
const SORTABLE: [&str; 5] = ["u", "r", "b", "s", "m"];
const PRESENT: [&str; 4] = ["u", "r", "b", "s"];

struct Random(u64);

impl Random {
    fn next(&mut self, bound: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;

        self.0 % bound
    }

    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.next(items.len() as u64) as usize]
    }
}

struct Hooks(storage::Hooks);

impl Drop for Hooks {
    fn drop(&mut self) {
        let _ = storage::close();
        storage::set_hooks(self.0.clone());
    }
}

fn setup() -> (crate::hook::Setup, Hooks) {
    let previous = storage::hooks();
    let setup = crate::hook::setup_with(|_| {
        let mut hooks = previous.clone();
        hooks.value_cache_bytes = Some(Arc::new(|_: &Config| 1));
        storage::set_hooks(hooks);
    });

    (setup, Hooks(previous))
}

fn document(random: &mut Random, i: usize) -> Map {
    let mut doc = Map::from([
        ("id".to_string(), Value::String(format!("d{i:05}"))),
        ("u".to_string(), Value::Int(random.next(1_000_000) as i64)),
        ("r".to_string(), Value::Int(random.next(40) as i64)),
        ("b".to_string(), Value::Bool(random.next(2) == 0)),
        (
            "s".to_string(),
            Value::String(format!("s{}", random.next(8))),
        ),
        (
            "t".to_string(),
            Value::String(format!("word{}", random.next(100))),
        ),
    ]);
    match random.next(10) {
        0..=2 => {}
        3 => {
            doc.insert("m".to_string(), Value::Null);
        }
        _ => {
            doc.insert("m".to_string(), Value::Int(random.next(6) as i64));
        }
    }

    doc
}

fn seed(random: &mut Random) {
    let engine = storage::engine().expect("the storage engine is not open");
    for field in SORTABLE {
        assert!(engine.ensure_index(ENTITY, &IndexSpec::new(INDEX_SORT, field)));
    }
    assert!(engine.ensure_index(ENTITY, &IndexSpec::new(INDEX_FILTER, "b")));

    let mut docs: Vec<Map> = (0..DOCS).map(|i| document(random, i)).collect();
    api::write_list_of_entities(ENTITY, &mut docs);
    for _ in 0..DOCS / 10 {
        let id = format!("d{:05}", random.next(DOCS as u64));
        api::delete_entity_by_id(ENTITY, id.as_bytes());
    }
}

fn all_documents() -> Vec<Map> {
    api::list_entities(ENTITY, 0, 0, b"", true, None, b"", b"")
}

fn id_of(doc: &Map) -> String {
    match doc.get("id") {
        Some(Value::String(id)) => id.clone(),
        _ => panic!("a document without an id"),
    }
}

#[derive(Clone, PartialEq, PartialOrd)]
enum Key {
    Bool(bool),
    Number(i64),
    Text(String),
}

fn key(doc: &Map, field: &str) -> Option<Key> {
    match doc.get(field) {
        Some(Value::Bool(b)) => Some(Key::Bool(*b)),
        Some(Value::Int(n)) => Some(Key::Number(*n)),
        Some(Value::Number(n)) => Some(Key::Number(*n as i64)),
        Some(Value::String(s)) => Some(Key::Text(s.clone())),
        _ => None,
    }
}

fn expected(docs: &[Map], sorts: &[Sort]) -> Vec<String> {
    let mut rows: Vec<&Map> = docs.iter().collect();
    rows.sort_by(|a, b| {
        for sort in sorts {
            let field = String::from_utf8_lossy(&sort.field);
            let order = match (key(a, &field), key(b, &field)) {
                (Some(x), Some(y)) => {
                    let order = x.partial_cmp(&y).expect("comparable values");
                    if sort.ascending {
                        order
                    } else {
                        order.reverse()
                    }
                }
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => std::cmp::Ordering::Equal,
            };
            if order.is_ne() {
                return order;
            }
        }

        std::cmp::Ordering::Equal
    });

    rows.into_iter().map(id_of).collect()
}

#[derive(Clone, Copy, Debug)]
enum Filter {
    Nothing,
    Exact,
    Verified,
    Searched,
}

impl Filter {
    fn filters(self) -> Option<Filters> {
        let (field, op, value): (&str, &str, &str) = match self {
            Filter::Nothing | Filter::Searched => return None,
            Filter::Exact => ("b", "eq", "true"),
            Filter::Verified => ("t", "contains", "word1"),
        };

        Some(Filters::from([(
            field.as_bytes().to_vec(),
            Ops::from([(op.as_bytes().to_vec(), value.as_bytes().to_vec())]),
        )]))
    }

    fn search(self) -> &'static [u8] {
        match self {
            Filter::Searched => b"word1",
            _ => b"",
        }
    }

    fn keeps(self, doc: &Map) -> bool {
        match self {
            Filter::Nothing => true,
            Filter::Exact => doc.get("b") == Some(&Value::Bool(true)),
            Filter::Verified | Filter::Searched => {
                matches!(doc.get("t"), Some(Value::String(t)) if t.contains("word1"))
            }
        }
    }
}

fn ids(sorts: &[Sort], filter: Filter, offset: i64, limit: i64) -> (Vec<String>, usize) {
    let filters = filter.filters();
    let result = api::plan(api::ListQuery {
        entity: ENTITY,
        sorts: sorts.to_vec(),
        filters: filters.as_ref(),
        search: filter.search(),
        offset,
        limit,
        ..api::ListQuery::default()
    });
    let ids = result
        .ids()
        .into_iter()
        .map(|id| String::from_utf8_lossy(&id).into_owned())
        .collect();

    (ids, result.total)
}

fn count(sorts: &[Sort], filter: Filter) -> usize {
    let filters = filter.filters();

    api::plan(api::ListQuery {
        entity: ENTITY,
        sorts: sorts.to_vec(),
        filters: filters.as_ref(),
        search: filter.search(),
        count_only: true,
        ..api::ListQuery::default()
    })
    .total
}

fn page(all: &[String], offset: i64, limit: i64) -> Vec<String> {
    let start = (offset as usize).min(all.len());
    let end = if limit <= 0 {
        all.len()
    } else {
        (start + limit as usize).min(all.len())
    };

    all[start..end].to_vec()
}

fn sorts_of(random: &mut Random) -> Vec<Sort> {
    let mut sorts = vec![Sort::new(random.pick(&SORTABLE), random.next(2) == 0)];
    for _ in 0..random.next(3) {
        sorts.push(Sort::new(random.pick(&PRESENT), random.next(2) == 0));
    }

    sorts
}

fn offset_of(random: &mut Random, total: usize) -> i64 {
    match random.next(4) {
        0 => random.next(5) as i64,
        1 => total.saturating_sub(random.next(300) as usize) as i64,
        2 => total as i64 + random.next(5) as i64,
        _ => random.next(total as u64 + 1) as i64,
    }
}

fn total_of(sorts: &[Sort], filter: Filter, offset: i64, limit: i64, matched: usize) -> usize {
    if matches!(filter, Filter::Nothing) && sorts.len() == 1 || limit <= 0 {
        return matched;
    }

    matched.min((offset + limit) as usize)
}

#[test]
fn sorted_pages_follow_the_sorted_list() {
    let (_setup, _hooks) = setup();
    let mut random = Random(0x5eed_5eed_5eed_5eed);
    seed(&mut random);
    let docs = all_documents();
    assert!(docs.len() > DOCS * 4 / 5, "{} documents", docs.len());
    let mut dump = Vec::new();

    for round in 0..600 {
        let sorts = sorts_of(&mut random);
        let filter = match random.next(4) {
            0 => Filter::Exact,
            1 => Filter::Verified,
            2 => Filter::Searched,
            _ => Filter::Nothing,
        };
        let kept: Vec<Map> = docs.iter().filter(|d| filter.keeps(d)).cloned().collect();
        let all = expected(&kept, &sorts);
        let offset = offset_of(&mut random, all.len());
        let limit = if random.next(10) == 0 {
            0
        } else {
            1 + random.next(70) as i64
        };

        let (found, total) = ids(&sorts, filter, offset, limit);
        let context = format!("round {round}: {sorts:?} {filter:?} offset {offset} limit {limit}");
        assert_eq!(found, page(&all, offset, limit), "{context}");
        assert_eq!(
            total,
            total_of(&sorts, filter, offset, limit, all.len()),
            "{context}"
        );
        assert_eq!(count(&sorts, filter), all.len(), "{context}");
        writeln!(dump, "{context} total {total} {found:?}").expect("dump");
    }

    if let Ok(path) = std::env::var("ELYSIANDB_PAGES_DUMP") {
        std::fs::write(path, dump).expect("write the dump");
    }
}

#[test]
fn a_far_page_reads_only_the_documents_it_needs() {
    let (_setup, _hooks) = setup();
    let mut random = Random(0x1234_5678_9abc_def1);
    seed(&mut random);
    let engine = storage::engine().expect("the storage engine is not open");
    let docs = all_documents();

    for (sorts, filter, most) in [
        (vec![Sort::new("u", false)], Filter::Nothing, 60),
        (vec![Sort::new("r", false)], Filter::Exact, 60),
        (
            vec![Sort::new("r", true), Sort::new("u", true)],
            Filter::Nothing,
            200,
        ),
        (
            vec![Sort::new("r", false), Sort::new("u", true)],
            Filter::Exact,
            200,
        ),
    ] {
        let kept: Vec<Map> = docs.iter().filter(|d| filter.keeps(d)).cloned().collect();
        let all = expected(&kept, &sorts);
        let offset = all.len() as i64 - 100;

        let before = engine.stats().value_cache_misses;
        let (found, _) = ids(&sorts, filter, offset, 50);
        let read = engine.stats().value_cache_misses - before;

        assert_eq!(found, page(&all, offset, 50), "{sorts:?} {filter:?}");
        assert!(read <= most, "{sorts:?} {filter:?}: {read} documents read");
    }
}

#[test]
fn sorted_pages_of_an_equality_index_follow_the_sorted_list() {
    let (_setup, _hooks) = setup();
    let engine = storage::engine().expect("the storage engine is not open");
    for field in ["r", "u"] {
        assert!(engine.ensure_index(ENTITY, &composite_spec(b"s", field.as_bytes())));
    }
    let mut random = Random(0x0bad_cafe_0bad_cafe);
    seed(&mut random);
    let docs = all_documents();
    let filters = Filters::from([(b"s".to_vec(), Ops::from([(b"eq".to_vec(), b"s3".to_vec())]))]);
    let kept: Vec<Map> = docs
        .iter()
        .filter(|d| d.get("s") == Some(&Value::String("s3".to_string())))
        .cloned()
        .collect();

    for (field, ascending) in [("r", false), ("r", true), ("u", false), ("u", true)] {
        let sorts = [Sort::new(field, ascending)];
        let all = expected(&kept, &sorts);
        let last = all.len() as i64;
        for offset in [0, 1, 7, 50, last / 2, last - 3, last, last + 4] {
            let result = api::plan(api::ListQuery {
                entity: ENTITY,
                sorts: sorts.to_vec(),
                filters: Some(&filters),
                offset,
                limit: 20,
                ..api::ListQuery::default()
            });
            let found: Vec<String> = result
                .ids()
                .into_iter()
                .map(|id| String::from_utf8_lossy(&id).into_owned())
                .collect();
            let context = format!("{field} {ascending} {offset}");
            assert_eq!(found, page(&all, offset, 20), "{context}");
            assert_eq!(result.total, all.len(), "{context}");
        }
    }
}

fn seed_with_an_unreadable_document() {
    let engine = storage::engine().expect("the storage engine is not open");
    for field in ["r", "u"] {
        assert!(engine.ensure_index(ENTITY, &IndexSpec::new(INDEX_SORT, field)));
    }
    let docs: Vec<Map> = (0..100)
        .map(|i| {
            Map::from([
                ("id".to_string(), Value::String(format!("d{i:05}"))),
                ("r".to_string(), Value::Int(i / 10)),
                ("u".to_string(), Value::Int(i)),
                ("t".to_string(), Value::String("word".to_string())),
            ])
        })
        .collect();
    engine
        .update(|tx| {
            for (i, doc) in docs.iter().enumerate() {
                let id = format!("d{i:05}");
                if i == 3 {
                    tx.put_bytes(ENTITY, id.as_bytes(), b"{".to_vec(), Some(doc.clone()))?;
                } else {
                    tx.put(ENTITY, id.as_bytes(), doc)?;
                }
            }
            Ok(())
        })
        .expect("seed");
}

#[test]
fn a_skipped_group_is_not_read() {
    let (_setup, _hooks) = setup();
    seed_with_an_unreadable_document();
    let guard = api::Guard::new(None, None);
    let sorts = vec![Sort::new("r", true), Sort::new("u", true)];
    let page_at = |offset: i64| {
        api::plan(api::ListQuery {
            entity: ENTITY,
            sorts: sorts.clone(),
            offset,
            limit: 3,
            guard: Some(&guard),
            ..api::ListQuery::default()
        })
    };

    let far = page_at(50);
    assert!(far.err.is_none(), "a skipped document was read");
    let found: Vec<Vec<u8>> = far.ids();
    assert_eq!(found, [b"d00050", b"d00051", b"d00052"]);
    assert!(
        page_at(0).err.is_some(),
        "the unreadable document was served"
    );
}

fn answer(method: &str, uri: &str, body: &str) -> (u16, Vec<String>) {
    let handler = boot::new_http_handler(boot::new_router());
    let mut req = Request::new();
    req.header.set_method(method);
    req.set_request_uri(uri);
    if !body.is_empty() {
        req.header.set_content_type("application/json");
        req.set_body(body.as_bytes());
    }
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    handler(&mut ctx);

    let status = ctx.response.status_code();
    let mut rows: Vec<Map> = Vec::new();
    if status == 200 {
        json::unmarshal(ctx.response.body(), &mut rows).expect("a list of documents");
    }

    (status, rows.iter().map(id_of).collect())
}

fn query(offset: i64, filters: &str) -> (u16, Vec<String>) {
    let body = format!(
        r#"{{"entity":"item","offset":{offset},"limit":3,"sorts":{{"r":"asc","u":"asc"}},"filters":{{{filters}}}}}"#
    );

    answer("POST", "/api/query", &body)
}

fn served(ids: [&str; 3]) -> (u16, Vec<String>) {
    (200, ids.map(str::to_string).to_vec())
}

#[test]
fn a_sorted_page_fails_when_it_needs_the_unreadable_document() {
    let (_setup, _hooks) = setup();
    seed_with_an_unreadable_document();

    assert_eq!(query(50, ""), served(["d00050", "d00051", "d00052"]));
    assert_eq!(query(10, ""), served(["d00010", "d00011", "d00012"]));
    assert_eq!(query(2, "").0, 500, "the document is in the page");
    assert_eq!(query(9, "").0, 500, "its group reaches the page");
    assert_eq!(
        query(50, r#""t":{"contains":"wor"}"#).0,
        500,
        "a filter reads it"
    );

    assert_eq!(
        answer("GET", "/api/item?sort[u]=asc&offset=50&limit=3", ""),
        served(["d00050", "d00051", "d00052"])
    );
    let searched = "/api/item?sort[u]=asc&search=word&offset=50&limit=3";
    assert_eq!(answer("GET", searched, "").0, 500, "a search reads it");

    let guard = api::Guard::new(None, None);
    let result = api::plan(api::ListQuery {
        entity: ENTITY,
        sorts: vec![Sort::new("r", true), Sort::new("u", true)],
        search: b"word",
        offset: 50,
        limit: 3,
        guard: Some(&guard),
        ..api::ListQuery::default()
    });
    assert!(
        matches!(result.err, Some(GuardError::Unreadable)),
        "a search on several sort fields reads it"
    );
}

use std::sync::Barrier;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use elysiandb::api;
use elysiandb::boot;
use elysiandb::configuration::Config;
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::httpd::{Handler, Request, RequestCtx};
use elysiandb::storage;

const ENTITY: &[u8] = b"counters";
const ID: &str = "shared";
const RIVAL_WAIT: Duration = Duration::from_secs(1);
const WRITERS: usize = 64;
const ROUNDS: usize = 40;
const LIST_WRITERS: usize = 32;
const LIST_ROUNDS: usize = 30;
const HTTP_WRITERS: usize = 32;
const HTTP_ROUNDS: usize = 30;

fn text(s: &str) -> Value {
    Value::String(s.to_string())
}

fn field<'a>(doc: &'a Map, key: &str) -> Option<&'a str> {
    match doc.get(key) {
        Some(Value::String(s)) => Some(s.as_str()),
        _ => None,
    }
}

fn stored_field(key: &str) -> Option<String> {
    let doc = api::read_entity_by_id(ENTITY, ID.as_bytes())?;
    field(&doc, key).map(str::to_string)
}

fn seed_document(fields: &[String]) {
    let mut seed = Map::from([("id".to_string(), text(ID))]);
    for f in fields {
        seed.insert(f.clone(), text("0"));
    }
    let errs = api::write_entity(ENTITY, &mut seed);
    assert!(errs.is_empty(), "the seed document was rejected");
}

fn rival_commit() {
    let Some(e) = storage::engine() else {
        panic!("the storage engine is not open");
    };
    let res = e.update(|t| {
        let Some(mut current) = t.read(ENTITY, ID.as_bytes()) else {
            panic!("the document is missing");
        };
        let n = field(&current, "rival").map_or(0, |v| v.parse::<usize>().unwrap_or(0));
        current.insert("rival".to_string(), text(&(n + 1).to_string()));
        t.put(ENTITY, ID.as_bytes(), &current)
    });
    if let Err(err) = res {
        panic!("the rival commit failed: {err}");
    }
}

struct Overtaken {
    attempts: usize,
    waited: usize,
}

fn overtaken_update(extra: Option<&[u8]>) -> Overtaken {
    let Some(e) = storage::engine() else {
        panic!("the storage engine is not open");
    };

    let (go, go_rx) = mpsc::channel::<()>();
    let (done_tx, done) = mpsc::channel::<()>();
    let rival = thread::spawn(move || {
        for () in go_rx {
            rival_commit();
            if done_tx.send(()).is_err() {
                break;
            }
        }
    });

    let mut attempts = 0usize;
    let mut waited = 0usize;
    let res = e.update(|tx| {
        attempts += 1;
        let Some(mut current) = tx.read(ENTITY, ID.as_bytes()) else {
            panic!("the document is missing");
        };

        if go.send(()).is_err() {
            panic!("the rival stopped");
        }
        match done.recv_timeout(RIVAL_WAIT) {
            Ok(()) => {}
            Err(RecvTimeoutError::Timeout) => waited += 1,
            Err(RecvTimeoutError::Disconnected) => panic!("the rival stopped"),
        }

        if let Some(entity) = extra
            && waited > 0
        {
            let doc = Map::from([("id".to_string(), text("one"))]);
            tx.put(entity, b"one", &doc)?;
        }

        current.insert("outer".to_string(), text("committed"));
        tx.put(ENTITY, ID.as_bytes(), &current)
    });

    drop(go);
    if rival.join().is_err() {
        panic!("the rival panicked");
    }

    if let Err(err) = res {
        panic!("the update failed after {attempts} attempts: {err}");
    }
    assert!(attempts > 1, "the rival never overtook the update");
    assert_eq!(stored_field("outer").as_deref(), Some("committed"));
    assert_eq!(stored_field("rival"), Some(attempts.to_string()));

    Overtaken { attempts, waited }
}

#[test]
fn test_update_commits_when_every_optimistic_attempt_is_overtaken() {
    let _setup = crate::hook::setup(false);
    seed_document(&["rival".to_string()]);

    let out = overtaken_update(None);
    assert_eq!(
        out.waited, 1,
        "the last of {} attempts must hold the rival back",
        out.attempts
    );
}

#[test]
fn test_locked_update_extends_its_locks_to_a_new_entity() {
    let _setup = crate::hook::setup(false);
    seed_document(&["rival".to_string()]);

    let out = overtaken_update(Some(b"extras"));
    assert!((1..=2).contains(&out.waited), "waited {} times", out.waited);
    let Some(extra) = api::read_entity_by_id(b"extras", b"one") else {
        panic!("the document of the new entity is missing");
    };
    assert_eq!(field(&extra, "id"), Some("one"));
}

fn run_writers<F>(writers: usize, rounds: usize, write: F) -> Vec<String>
where
    F: Fn(&str, &str) -> Result<(), String> + Sync,
{
    let start = Barrier::new(writers);
    let results: Vec<Vec<String>> = thread::scope(|s| {
        let workers: Vec<_> = (0..writers)
            .map(|w| {
                let start = &start;
                let write = &write;
                s.spawn(move || {
                    let key = format!("w{w}");
                    let mut seen = Vec::new();
                    start.wait();
                    for round in 1..=rounds {
                        let value = round.to_string();
                        if let Err(e) = write(&key, &value) {
                            seen.push(format!("{key} round {round}: {e}"));
                            continue;
                        }
                        let stored = stored_field(&key);
                        if stored.as_deref() != Some(value.as_str()) {
                            seen.push(format!("{key} round {round}: stored {stored:?}"));
                        }
                    }
                    seen
                })
            })
            .collect();

        workers
            .into_iter()
            .map(|h| match h.join() {
                Ok(seen) => seen,
                Err(_) => vec!["a writer panicked".to_string()],
            })
            .collect()
    });

    results.into_iter().flatten().collect()
}

fn check_writers(writers: usize, rounds: usize, mismatches: &[String]) {
    let shown = &mismatches[..mismatches.len().min(10)];
    assert!(
        mismatches.is_empty(),
        "{} mismatches: {shown:?}",
        mismatches.len()
    );

    let expected = rounds.to_string();
    for w in 0..writers {
        let key = format!("w{w}");
        assert_eq!(
            stored_field(&key).as_deref(),
            Some(expected.as_str()),
            "{key}"
        );
    }
}

fn writer_fields(writers: usize) -> Vec<String> {
    (0..writers).map(|w| format!("w{w}")).collect()
}

fn concurrent_setup(cfg: &mut Config) {
    cfg.api.hooks.enabled = false;
    cfg.api.schema.enabled = true;
    cfg.security.authentication.enabled = false;
}

#[test]
fn test_concurrent_updates_of_one_document_keep_every_answered_value() {
    let _setup = crate::hook::setup_with(concurrent_setup);
    seed_document(&writer_fields(WRITERS));

    let mismatches = run_writers(WRITERS, ROUNDS, |key, value| {
        let change = Map::from([(key.to_string(), text(value))]);
        let Some(answer) = api::update_entity_by_id(ENTITY, ID.as_bytes(), &change) else {
            return Err("no answer".to_string());
        };
        match field(&answer, key) {
            Some(v) if v == value => Ok(()),
            other => Err(format!("answer {other:?}")),
        }
    });
    check_writers(WRITERS, ROUNDS, &mismatches);
}

#[test]
fn test_concurrent_list_updates_of_one_document_keep_every_answered_value() {
    let _setup = crate::hook::setup_with(concurrent_setup);
    seed_document(&writer_fields(LIST_WRITERS));

    let mismatches = run_writers(LIST_WRITERS, LIST_ROUNDS, |key, value| {
        let change = Map::from([("id".to_string(), text(ID)), (key.to_string(), text(value))]);
        let Some(answers) = api::update_list_of_entities(ENTITY, &[change]) else {
            return Err("no answer".to_string());
        };
        match answers.first().and_then(|a| field(a, key)) {
            Some(v) if v == value => Ok(()),
            other => Err(format!("answer {other:?}")),
        }
    });
    check_writers(LIST_WRITERS, LIST_ROUNDS, &mismatches);
}

fn http_put(h: &Handler, key: &str, value: &str) -> Result<(), String> {
    let mut req = Request::new();
    req.header.set_method("PUT");
    req.set_request_uri(format!("/api/counters/{ID}"));
    req.header.set_content_type("application/json");
    req.set_body(format!("{{\"{key}\":\"{value}\"}}").as_bytes());
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    h(&mut ctx);

    let status = ctx.response.status_code();
    let body = String::from_utf8_lossy(ctx.response.body()).into_owned();
    if status != 200 || !body.contains(&format!("\"{key}\":\"{value}\"")) {
        return Err(format!("status {status} with body {body}"));
    }

    Ok(())
}

#[test]
fn test_concurrent_http_updates_of_one_document_keep_every_answered_value() {
    let _setup = crate::hook::setup_with(concurrent_setup);
    seed_document(&writer_fields(HTTP_WRITERS));

    let h = boot::new_http_handler(boot::new_router());
    let mismatches = run_writers(HTTP_WRITERS, HTTP_ROUNDS, |key, value| {
        http_put(&h, key, value)
    });
    check_writers(HTTP_WRITERS, HTTP_ROUNDS, &mismatches);
}

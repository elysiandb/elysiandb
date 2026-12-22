use std::io::{self, Write};
use std::sync::{Arc, Mutex};

use elysiandb::api;
use elysiandb::ariane::MAX_REFERENCES;
use elysiandb::boot;
use elysiandb::gocompat::json::{self, Map, Value};
use elysiandb::httpd::{Request, RequestCtx};
use elysiandb::log;
use elysiandb::storage;
use elysiandb::transaction;

const PRESENT: &str = r#"{"@entity":"person","id":"p1","name":"Old"}"#;
const MISSING: &str = r#"{"@entity":"person","id":"p2","name":"Gone"}"#;
const LINK: &str = r#"{"@entity":"person","id":"p1"}"#;
const SECOND_LINK: &str = r#"{"@entity":"person","id":"p2"}"#;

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

fn map(text: &str) -> Map {
    let mut m = Map::new();
    json::unmarshal(text.as_bytes(), &mut m).unwrap_or_else(|e| panic!("{text}: {e}"));
    m
}

fn setup() -> crate::hook::Setup {
    let setup = crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = false;
        cfg.api.schema.enabled = true;
    });
    write("person", r#"{"id":"p1","name":"New"}"#);
    seed("team", "t1", &team("Core", MISSING, PRESENT));

    setup
}

fn team(name: &str, lead: &str, first: &str) -> String {
    format!(r#"{{"id":"t1","name":"{name}","lead":{lead},"members":[{first},{MISSING}]}}"#)
}

fn write(entity: &str, text: &str) {
    assert!(api::write_entity(entity.as_bytes(), &mut map(text)).is_empty());
}

fn seed(entity: &str, id: &str, text: &str) {
    let doc = map(text);
    storage::engine()
        .expect("the store is open")
        .update(|tx| tx.put(entity.as_bytes(), id.as_bytes(), &doc))
        .unwrap_or_else(|err| panic!("cannot seed {entity}/{id}: {err}"));
}

fn stored(entity: &str, id: &str) -> Option<Map> {
    api::read_entity_by_id(entity.as_bytes(), id.as_bytes())
}

fn assert_team(expected: &str) {
    assert_eq!(stored("team", "t1"), Some(map(expected)));
}

fn assert_nothing_recreated() {
    assert_eq!(stored("person", "p2"), None);
    assert_eq!(
        stored("person", "p1"),
        Some(map(r#"{"id":"p1","name":"New"}"#))
    );
}

fn request(method: &str, path: &str, body: &str) -> (u16, String) {
    let h = boot::new_http_handler(boot::new_router());
    let mut req = Request::new();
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

fn update(body: &str) {
    let reply = request("PUT", "/api/team/t1", body);
    assert_eq!(reply.0, 200, "{}", reply.1);
}

fn migrate(properties: &str) {
    let body = format!(r#"[{{"set":[{properties}]}}]"#);
    let reply = request("POST", "/api/team/migrate", &body);
    assert_eq!(reply.0, 200, "{}", reply.1);
}

#[test]
fn an_update_keeps_the_copy_of_a_missing_document() {
    let _s = setup();

    update(r#"{"name":"X"}"#);

    assert_team(&team("X", MISSING, LINK));
    assert_nothing_recreated();
}

#[test]
fn a_transaction_keeps_the_copy_of_a_missing_document() {
    let _s = setup();
    let tx = transaction::begin_transaction(b"anonymous").expect("begin");
    let op = transaction::TxOperation {
        kind: "update".to_string(),
        entity: b"team".to_vec(),
        id: b"t1".to_vec(),
        data: map(r#"{"name":"X"}"#),
        fields: api::ByteFields::new(),
    };

    transaction::add_operation(&tx.id, &tx.owner, op).expect("add");
    transaction::commit_transaction(&tx.id, &tx.owner).expect("commit");

    assert_team(&team("X", MISSING, LINK));
    assert_nothing_recreated();
}

#[test]
fn a_migration_keeps_the_copy_of_a_missing_document() {
    for (properties, name) in [(r#"{"name":"X"}"#, "X"), ("{}", "Core")] {
        let _s = setup();

        migrate(properties);

        assert_team(&team(name, MISSING, LINK));
        assert_nothing_recreated();
    }
}

#[test]
fn the_copy_of_an_unreadable_document_is_kept() {
    let _s = setup();
    storage::engine()
        .expect("the store is open")
        .update(|tx| {
            tx.put_bytes(
                b"person",
                b"p2",
                b"{broken".to_vec(),
                Some(map(r#"{"id":"p2"}"#)),
            )
        })
        .expect("damage");

    api::forget_unreadable_reports();
    let captured = Captured::default();
    let _ = log::configure(&log::Options::default());
    log::set_output(Some(Box::new(captured.clone())), false);
    let _restore = RestoreLog;

    update(r#"{"name":"X"}"#);
    update(r#"{"name":"Y"}"#);

    assert_team(&team("Y", MISSING, LINK));
    let text =
        String::from_utf8_lossy(&captured.0.lock().unwrap_or_else(|e| e.into_inner())).into_owned();
    let errors: Vec<&str> = text
        .lines()
        .filter(|l| l.contains("a stored document cannot be read"))
        .collect();
    assert_eq!(errors.len(), 1, "{text}");
    assert!(errors[0].contains("id=p2"), "{text}");
}

#[test]
fn replacing_a_field_with_links_removes_the_copy() {
    let _s = setup();

    update(&format!(
        r#"{{"lead":{LINK},"members":[{LINK},{SECOND_LINK}]}}"#
    ));

    assert_team(&format!(
        r#"{{"id":"t1","name":"Core","lead":{LINK},"members":[{LINK},{SECOND_LINK}]}}"#
    ));
    assert_nothing_recreated();
}

#[test]
fn a_changed_copy_is_written() {
    let _s = setup();

    update(r#"{"lead":{"@entity":"person","id":"p2","name":"Back"}}"#);

    assert_eq!(
        stored("person", "p2"),
        Some(map(r#"{"id":"p2","name":"Back"}"#))
    );
    assert_team(&team("Core", SECOND_LINK, LINK).replace(MISSING, SECOND_LINK));
}

#[test]
fn a_copy_becomes_a_link_once_the_document_exists() {
    let _s = setup();
    update(r#"{"name":"X"}"#);
    write("person", r#"{"id":"p2","name":"Back"}"#);

    update(r#"{"name":"Y"}"#);

    assert_team(&team("Y", SECOND_LINK, LINK).replace(MISSING, SECOND_LINK));
    assert_eq!(
        stored("person", "p2"),
        Some(map(r#"{"id":"p2","name":"Back"}"#))
    );
}

#[test]
fn a_document_created_by_the_same_update_counts_as_present() {
    let _s = setup();

    update(r#"{"extra":{"@entity":"person","id":"p2","name":"Back"}}"#);

    let team = stored("team", "t1").expect("team");
    assert_eq!(team.get("lead"), Some(&Value::Object(map(SECOND_LINK))));
}

#[test]
fn the_simulation_and_the_write_give_the_same_document() {
    let _s = setup();
    let mut simulation = api::WriteSimulation::new(
        Box::new(api::get_entity_schema),
        Box::new(api::read_entity_by_id),
    );
    assert!(simulation.update(b"team", b"t1", &map(r#"{"name":"X"}"#)));
    let simulated = simulation.read(b"team", b"t1");

    update(r#"{"name":"X"}"#);

    assert_eq!(simulated, stored("team", "t1"));
}

#[test]
fn a_plain_link_is_never_looked_up() {
    let mut doc = map(&format!(
        r#"{{"lead":{LINK},"members":[{{"@entity":"person","@id":"p2"}}],"meta":{{"by":{SECOND_LINK}}}}}"#
    ));

    api::relink_copies(&mut doc, |_, _| panic!("a plain link was looked up"));

    assert_eq!(
        doc,
        map(&format!(
            r#"{{"lead":{LINK},"members":[{SECOND_LINK}],"meta":{{"by":{SECOND_LINK}}}}}"#
        ))
    );
}

#[test]
fn a_kept_copy_counts_as_one_link() {
    let _s = setup();
    let pals: Vec<String> = (0..=MAX_REFERENCES)
        .map(|i| format!(r#"{{"@entity":"person","id":"x{i}"}}"#))
        .collect();
    let copy = format!(
        r#"{{"@entity":"person","id":"p9","pals":[{}]}}"#,
        pals.join(",")
    );
    seed("team", "t2", &format!(r#"{{"id":"t2","lead":{copy}}}"#));

    migrate("{}");

    assert_eq!(
        stored("team", "t2"),
        Some(map(&format!(r#"{{"id":"t2","lead":{copy}}}"#)))
    );
}

#[test]
fn a_copy_without_an_id_is_kept() {
    let _s = setup();
    let doc = r#"{"id":"t2","name":"A","lead":{"@entity":"person","name":"Nobody"}}"#;
    seed("team", "t2", doc);

    let reply = request("PUT", "/api/team/t2", r#"{"name":"B"}"#);
    assert_eq!(reply.0, 200, "{}", reply.1);
    migrate("{}");

    assert_eq!(
        stored("team", "t2"),
        Some(map(&doc.replace(r#""name":"A""#, r#""name":"B""#)))
    );
    assert_nothing_recreated();
}

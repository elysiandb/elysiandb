use std::io::{self, Write};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use elysiandb::acl;
use elysiandb::api;
use elysiandb::ariane::MAX_REFERENCES;
use elysiandb::boot;
use elysiandb::gocompat::json::{self, Map, Value};
use elysiandb::httpd::{Request, RequestCtx};
use elysiandb::log;
use elysiandb::security;
use elysiandb::storage;
use elysiandb::transaction;
use elysiandb::transport;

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
        .update(|tx| {
            tx.ensure_type(entity.as_bytes());
            tx.put(entity.as_bytes(), id.as_bytes(), &doc)
        })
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

fn update(body: &str) -> Map {
    let reply = request("PUT", "/api/team/t1", body);
    assert_eq!(reply.0, 200, "{}", reply.1);

    map(&reply.1)
}

fn assert_written_again() {
    assert_eq!(
        stored("person", "p1"),
        Some(map(r#"{"id":"p1","name":"Old"}"#))
    );
    assert_eq!(
        stored("person", "p2"),
        Some(map(r#"{"id":"p2","name":"Gone"}"#))
    );
}

fn put_as(username: &str, body: &str) -> u16 {
    let mut req = Request::new();
    req.header.set_method("PUT");
    req.set_request_uri("/api/team/t1");
    req.set_body(body.as_bytes());
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    ctx.set_user_value(security::USERNAME_KEY, username.as_bytes().to_vec());
    ctx.set_param("entity", "team");
    ctx.set_param("id", "t1");
    transport::http::api::update_by_id_controller(&mut ctx);

    ctx.response.status_code()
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
fn a_document_sent_back_unchanged_recreates_nothing() {
    let _s = setup();

    let reply = update(&team("Core", MISSING, PRESENT));

    assert_eq!(reply, map(&team("Core", MISSING, LINK)));
    assert_team(&team("Core", MISSING, LINK));
    assert_nothing_recreated();
}

#[test]
fn a_field_sent_unchanged_is_answered_as_stored() {
    let fields = [
        format!(r#"{{"lead":{MISSING}}}"#),
        format!(r#"{{"members":[{PRESENT},{MISSING}]}}"#),
    ];
    for body in &fields {
        let _s = setup();

        let reply = update(body);

        assert_eq!(reply, map(&team("Core", MISSING, LINK)), "{body}");
        assert_nothing_recreated();
    }
}

#[test]
fn a_value_is_unchanged_whatever_its_order_and_spacing() {
    let _s = setup();

    update(
        r#"{ "members" : [ {"name":"Old","id":"p1","@entity":"person"} ,
            { "name" : "Gone" , "@entity":"person","id":"p2"} ],
          "lead": {"id":"p2","name":"Gone","@entity":"person"} }"#,
    );

    assert_team(&team("Core", MISSING, LINK));
    assert_nothing_recreated();
}

#[test]
fn a_field_sent_twice_recreates_nothing() {
    let _s = setup();
    let body = format!(r#"{{"lead":{MISSING}}}"#);

    update(&body);
    update(&body);

    assert_team(&team("Core", MISSING, LINK));
    assert_nothing_recreated();
}

#[test]
fn the_same_document_sent_twice_writes_its_documents_again() {
    let _s = setup();
    let body = team("Core", MISSING, PRESENT);
    update(&body);
    assert_nothing_recreated();

    update(&body);

    assert_written_again();
}

#[test]
fn a_changed_list_element_writes_the_whole_list() {
    let _s = setup();

    update(&format!(
        r#"{{"members":[{PRESENT},{{"@entity":"person","id":"p2","name":"Back"}}]}}"#
    ));

    assert_eq!(
        stored("person", "p1"),
        Some(map(r#"{"id":"p1","name":"Old"}"#))
    );
    assert_eq!(
        stored("person", "p2"),
        Some(map(r#"{"id":"p2","name":"Back"}"#))
    );
}

#[test]
fn a_post_with_an_existing_id_writes_its_documents() {
    let _s = setup();

    let reply = request("POST", "/api/team", &team("Core", MISSING, PRESENT));

    assert_eq!(reply.0, 200, "{}", reply.1);
    assert_written_again();
}

#[test]
fn an_unchanged_document_still_needs_the_rights() {
    let _s = crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = false;
        cfg.api.schema.enabled = false;
        cfg.security.authentication.enabled = true;
        cfg.security.authentication.mode = "user".to_string();
    });
    write("person", r#"{"id":"p1","name":"New"}"#);
    let doc = format!(r#"{{"id":"t1","_elysiandb_core_username":"carol","lead":{PRESENT}}}"#);
    seed("team", "t1", &doc);
    let mut permissions = acl::new_permissions();
    permissions[acl::Permission::OwningUpdate as usize] = true;
    let owner = acl::Acl {
        username: b"carol".to_vec(),
        entity: b"team".to_vec(),
        permissions,
    };
    api::write_entity(acl::ACL_ENTITY.as_bytes(), &mut owner.to_data_map());

    assert_eq!(put_as("dave", &doc), 403);
    assert_eq!(put_as("carol", &doc), 403);
    assert_eq!(stored("team", "t1"), Some(map(&doc)));
    assert_eq!(
        stored("person", "p1"),
        Some(map(r#"{"id":"p1","name":"New"}"#))
    );
}

fn operation(kind: &str, entity: &str, id: &str, data: &str) -> transaction::TxOperation {
    transaction::TxOperation {
        kind: kind.to_string(),
        entity: entity.as_bytes().to_vec(),
        id: id.as_bytes().to_vec(),
        data: map(data),
        fields: api::ByteFields::new(),
    }
}

#[test]
fn a_transaction_that_deletes_then_updates_keeps_the_copy() {
    let _s = setup();
    let tx = transaction::begin_transaction(b"anonymous").expect("begin");

    for op in [
        operation("delete", "person", "p1", "{}"),
        operation("update", "team", "t1", r#"{"name":"X"}"#),
    ] {
        transaction::add_operation(&tx.id, &tx.owner, op).expect("add");
    }
    transaction::commit_transaction(&tx.id, &tx.owner).expect("commit");

    assert_team(&team("X", MISSING, PRESENT));
    assert_eq!(stored("person", "p1"), None);
    assert_eq!(stored("person", "p2"), None);
}

struct CreatesOnReport(Option<mpsc::Sender<()>>, Arc<Mutex<mpsc::Receiver<()>>>);

impl Write for CreatesOnReport {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let reported = String::from_utf8_lossy(buf).contains("a stored document cannot be read");
        if reported && let Some(start) = self.0.take() {
            let _ = start.send(());
            let done = self.1.lock().unwrap_or_else(|e| e.into_inner());
            let _ = done.recv_timeout(Duration::from_secs(10));
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_document_created_between_the_read_and_the_commit_is_linked() {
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
    let (start, started) = mpsc::channel();
    let (finish, finished) = mpsc::channel();
    let writer = thread::spawn(move || {
        if started.recv().is_err() {
            return false;
        }
        let engine = storage::engine().expect("the store is open");
        engine
            .update(|tx| {
                tx.delete(b"person", b"p2");
                Ok(())
            })
            .expect("delete");
        seed("person", "p2", r#"{"id":"p2","name":"Back"}"#);
        finish.send(()).is_ok()
    });
    api::forget_unreadable_reports();
    let _ = log::configure(&log::Options::default());
    let output = CreatesOnReport(Some(start), Arc::new(Mutex::new(finished)));
    log::set_output(Some(Box::new(output)), false);
    let restore = RestoreLog;

    update(r#"{"name":"X"}"#);
    drop(restore);

    assert!(writer.join().expect("writer"));
    assert_team(&team("X", SECOND_LINK, LINK).replace(MISSING, SECOND_LINK));
    assert_eq!(
        stored("person", "p2"),
        Some(map(r#"{"id":"p2","name":"Back"}"#))
    );
}

#[test]
fn a_nested_update_keeps_the_copies_of_the_linked_document() {
    let _s = setup();
    seed(
        "person",
        "p1",
        &format!(r#"{{"id":"p1","name":"New","boss":{MISSING}}}"#),
    );

    update(r#"{"lead":{"@entity":"person","id":"p1","name":"Newer"}}"#);

    assert_eq!(
        stored("person", "p1"),
        Some(map(&format!(
            r#"{{"id":"p1","name":"Newer","boss":{MISSING}}}"#
        )))
    );
    assert_eq!(stored("person", "p2"), None);
}

#[test]
fn a_list_update_gives_the_same_result_as_a_single_update() {
    for body in [
        r#"{"id":"t1","name":"X"}"#.to_string(),
        team("Core", MISSING, PRESENT),
    ] {
        let single = {
            let _s = setup();
            let reply = update(&body);
            (
                reply,
                stored("team", "t1"),
                stored("person", "p1"),
                stored("person", "p2"),
            )
        };

        let _s = setup();
        let reply = request("PUT", "/api/team", &format!("[{body}]"));

        assert_eq!(reply.0, 200, "{}", reply.1);
        assert_eq!(
            json::unmarshal_value(reply.1.as_bytes()).expect("decode"),
            Value::Array(vec![Value::Object(single.0)]),
            "{body}"
        );
        assert_eq!(stored("team", "t1"), single.1, "{body}");
        assert_eq!(stored("person", "p1"), single.2, "{body}");
        assert_eq!(stored("person", "p2"), single.3, "{body}");
    }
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
    for body in [
        r#"{"name":"X"}"#.to_string(),
        team("Core", MISSING, PRESENT),
    ] {
        let _s = setup();
        let mut simulation = api::WriteSimulation::new(
            Box::new(api::get_entity_schema),
            Box::new(api::read_entity_by_id),
        );
        assert!(simulation.update(b"team", b"t1", &map(&body)));
        let simulated = simulation.read(b"team", b"t1");

        update(&body);

        assert_eq!(simulated, stored("team", "t1"), "{body}");
    }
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

const PET: &str = r#"{"@entity":"pet","id":"c1","name":"Rex"}"#;

fn holding(inner: &str) -> String {
    format!(r#"{{"@entity":"person","id":"p1","name":"Old",{inner}}}"#)
}

fn holding_pet() -> String {
    holding(&format!(r#""pet":{PET}"#))
}

fn keeper(name: &str, lead: &str) -> String {
    format!(r#"{{"id":"t2","name":"{name}","lead":{lead}}}"#)
}

fn rename_keeper(name: &str) {
    let reply = request("PUT", "/api/team/t2", &format!(r#"{{"name":"{name}"}}"#));
    assert_eq!(reply.0, 200, "{}", reply.1);
}

fn rename_keeper_by_transaction() {
    let tx = transaction::begin_transaction(b"anonymous").expect("begin");
    let op = operation("update", "team", "t2", r#"{"name":"X"}"#);

    transaction::add_operation(&tx.id, &tx.owner, op).expect("add");
    transaction::commit_transaction(&tx.id, &tx.owner).expect("commit");
}

fn assert_keeper(name: &str, lead: &str) {
    assert_eq!(stored("team", "t2"), Some(map(&keeper(name, lead))));
}

fn assert_pet_not_created() {
    assert_eq!(stored("pet", "c1"), None);
    assert_eq!(
        stored("person", "p1"),
        Some(map(r#"{"id":"p1","name":"New"}"#))
    );
}

#[test]
fn a_copy_holding_the_copy_of_a_missing_document_is_kept() {
    let changes: [fn(); 3] = [
        || rename_keeper("X"),
        rename_keeper_by_transaction,
        || migrate(r#"{"name":"X"}"#),
    ];
    for change in changes {
        let _s = setup();
        seed("team", "t2", &keeper("Core", &holding_pet()));

        change();

        assert_keeper("X", &holding_pet());
        assert_pet_not_created();
    }

    let _s = setup();
    seed("team", "t2", &keeper("Core", &holding_pet()));
    let mut simulation = api::WriteSimulation::new(
        Box::new(api::get_entity_schema),
        Box::new(api::read_entity_by_id),
    );

    assert!(simulation.update(b"team", b"t2", &map(r#"{"name":"X"}"#)));

    assert_eq!(
        simulation.read(b"team", b"t2"),
        Some(map(&keeper("X", &holding_pet())))
    );
}

#[test]
fn a_missing_document_three_copies_deep_keeps_the_copy() {
    let lead = holding(&format!(
        r#""friend":{{"@entity":"person","id":"p3","name":"Old","pet":{PET}}}"#
    ));
    for damaged in [false, true] {
        let _s = setup();
        write("person", r#"{"id":"p3","name":"Cee"}"#);
        if damaged {
            storage::engine()
                .expect("the store is open")
                .update(|tx| {
                    tx.put_bytes(
                        b"pet",
                        b"c1",
                        b"{broken".to_vec(),
                        Some(map(r#"{"id":"c1"}"#)),
                    )
                })
                .expect("damage");
        }
        seed("team", "t2", &keeper("Core", &lead));

        rename_keeper("X");

        assert_keeper("X", &lead);
    }
}

#[test]
fn a_copy_holding_a_copy_without_an_id_or_in_lists_is_kept() {
    for inner in [
        r#""pet":{"@entity":"pet","name":"Rex"}"#.to_string(),
        format!(r#""pets":[[{PET}]]"#),
        format!(r#""meta":{{"pets":[{PET}]}}"#),
    ] {
        let _s = setup();
        let lead = holding(&inner);
        seed("team", "t2", &keeper("Core", &lead));

        rename_keeper("X");

        assert_keeper("X", &lead);
        assert_pet_not_created();
    }
}

#[test]
fn a_plain_link_inside_a_copy_does_not_keep_it() {
    let _s = setup();
    let lead =
        holding(r#""pet":{"@entity":"pet","id":"c1"},"pals":[[{"@entity":"person","@id":"p9"}]]"#);
    seed("team", "t2", &keeper("Core", &lead));

    rename_keeper("X");

    assert_keeper("X", LINK);
    assert_pet_not_created();
}

#[test]
fn a_kept_copy_becomes_a_link_once_every_document_exists() {
    let _s = setup();
    seed("team", "t2", &keeper("Core", &holding_pet()));
    rename_keeper("X");
    assert_keeper("X", &holding_pet());
    write("pet", r#"{"id":"c1","name":"Max"}"#);

    rename_keeper("Y");

    assert_keeper("Y", LINK);
    assert_eq!(
        stored("pet", "c1"),
        Some(map(r#"{"id":"c1","name":"Max"}"#))
    );
}

#[test]
fn a_kept_copy_is_removed_by_a_link_or_null() {
    for lead in [LINK, "null"] {
        let _s = setup();
        seed("team", "t2", &keeper("Core", &holding_pet()));

        let reply = request("PUT", "/api/team/t2", &format!(r#"{{"lead":{lead}}}"#));

        assert_eq!(reply.0, 200, "{}", reply.1);
        assert_keeper("Core", lead);
        assert_pet_not_created();
    }
}

#[test]
fn copies_of_documents_that_copy_each_other_become_links() {
    let _s = setup();
    let third = r#"{"@entity":"person","id":"p3","name":"Old"}"#;
    let fourth = format!(r#"{{"@entity":"person","id":"p4","friend":{third}}}"#);
    let lead = format!(r#"{{"@entity":"person","id":"p3","friend":{fourth}}}"#);
    seed(
        "person",
        "p3",
        &format!(r#"{{"id":"p3","friend":{fourth}}}"#),
    );
    seed("person", "p4", &format!(r#"{{"id":"p4","friend":{lead}}}"#));
    seed("team", "t2", &keeper("Core", &lead));

    rename_keeper("X");
    let reply = request("PUT", "/api/person/p3", r#"{"name":"Y"}"#);

    assert_eq!(reply.0, 200, "{}", reply.1);
    assert_keeper("X", r#"{"@entity":"person","id":"p3"}"#);
    assert_eq!(
        stored("person", "p3"),
        Some(map(
            r#"{"id":"p3","name":"Y","friend":{"@entity":"person","id":"p4"}}"#
        ))
    );
}

#[test]
fn a_copy_costs_one_lookup_per_copy_it_holds() {
    let lookups = |lead: &str, readable: bool| {
        let mut doc = map(&keeper("Core", lead));
        let mut count = 0;
        api::relink_copies(&mut doc, |_, _| {
            count += 1;
            readable
        });
        count
    };

    assert_eq!(lookups(PRESENT, true), 1);
    assert_eq!(
        lookups(&holding(r#""pet":{"@entity":"pet","id":"c1"}"#), true),
        1
    );
    assert_eq!(lookups(&holding_pet(), true), 2);
    assert_eq!(lookups(&holding_pet(), false), 1);
}

#[test]
fn a_chain_of_copies_is_looked_up_once() {
    let mut lead = r#"{"@entity":"pet","id":"c9","name":"Last"}"#.to_string();
    for i in (1..9).rev() {
        lead = format!(r#"{{"@entity":"pet","id":"c{i}","pet":{lead}}}"#);
    }
    let text = keeper("Core", &lead);
    let mut doc = map(&text);
    let mut count = 0;

    api::relink_copies(&mut doc, |_, id| {
        count += 1;
        id != b"c9"
    });

    assert_eq!(count, 9);
    assert_eq!(doc, map(&text));
}

#[test]
fn a_post_and_an_import_write_a_linked_document_like_an_update() {
    let target = r#"{"@entity":"person","id":"p3","name":"Newer"}"#;
    let held = holding_pet();
    let before =
        format!(r#"{{"id":"p3","name":"Old","boss":{PRESENT},"gone":{MISSING},"deep":{held}}}"#);
    let after =
        format!(r#"{{"id":"p3","name":"Newer","boss":{LINK},"gone":{MISSING},"deep":{held}}}"#);
    for (method, path, body) in [
        ("PUT", "/api/team/t1", format!(r#"{{"extra":{target}}}"#)),
        (
            "POST",
            "/api/team",
            format!(r#"{{"id":"t9","extra":{target}}}"#),
        ),
        (
            "POST",
            "/api/import",
            format!(r#"{{"team":[{{"id":"t9","extra":{target}}}]}}"#),
        ),
    ] {
        let _s = setup();
        seed("person", "p3", &before);

        let reply = request(method, path, &body);

        assert_eq!(reply.0, 200, "{path}: {}", reply.1);
        assert_eq!(stored("person", "p3"), Some(map(&after)), "{path}");
        assert_nothing_recreated();
        assert_eq!(stored("pet", "c1"), None);
    }
}

use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use elysiandb::api;
use elysiandb::ariane::{self, Engine};
use elysiandb::boot;
use elysiandb::gocompat::json::{self, Map, Value};
use elysiandb::httpd::{Request, RequestCtx};
use elysiandb::journal::{self, KIND_DOC_PUT};
use elysiandb::log;
use elysiandb::storage;

fn map(text: &str) -> Map {
    let mut m = Map::new();
    json::unmarshal(text.as_bytes(), &mut m).unwrap_or_else(|e| panic!("{text}: {e}"));
    m
}

fn setup() -> crate::hook::Setup {
    crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = false;
        cfg.api.schema.enabled = true;
    })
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

fn damage(entity: &str, id: &str) {
    storage::engine()
        .expect("the store is open")
        .update(|tx| {
            tx.put_bytes(
                entity.as_bytes(),
                id.as_bytes(),
                b"{broken".to_vec(),
                Some(map(&format!(r#"{{"id":"{id}"}}"#))),
            )
        })
        .unwrap_or_else(|err| panic!("cannot damage {entity}/{id}: {err}"));
}

fn stored(entity: &str, id: &str) -> Option<Map> {
    api::read_entity_by_id(entity.as_bytes(), id.as_bytes())
}

fn assert_stored(entity: &str, id: &str, expected: &str) {
    assert_eq!(stored(entity, id), Some(map(expected)), "{entity}/{id}");
}

fn count(entity: &str) -> usize {
    api::count_entities(entity.as_bytes())
}

fn migrate(entity: &str, body: &str) -> (u16, String) {
    let h = boot::new_http_handler(boot::new_router());
    let mut req = Request::new();
    req.header.set_method("POST");
    req.set_request_uri(format!("/api/{entity}/migrate"));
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

fn set(entity: &str, properties: &str) -> (u16, String) {
    migrate(entity, &format!(r#"[{{"set":[{properties}]}}]"#))
}

fn assert_ok(reply: (u16, String)) {
    assert_eq!(reply.0, 200, "{}", reply.1);
}

fn refused(message: &str) -> (u16, String) {
    let quoted =
        String::from_utf8(json::marshal(&message.to_string()).expect("encode")).expect("utf-8");
    (
        400,
        format!(
            r#"{{"error" : {}}}"#,
            quoted
                .replace("\\u003c", "<")
                .replace("\\u003e", ">")
                .replace("\\u0026", "&")
        ),
    )
}

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap_or_else(|e| e.into_inner())).into_owned()
    }
}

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

fn capture_log() -> (Captured, RestoreLog) {
    let captured = Captured::default();
    let _ = log::configure(&log::Options::default());
    log::set_output(Some(Box::new(captured.clone())), false);
    (captured, RestoreLog)
}

fn library() {
    write("job", r#"{"id":"j1","title":"Dev","level":1}"#);
    write(
        "author",
        r#"{"id":"a1","name":"Ann","address":{"city":"Paris","zip":"75"},"job":{"@entity":"job","id":"j1"}}"#,
    );
    write(
        "book",
        r#"{"id":"b1","author":{"@entity":"author","id":"a1"},"editor":{"@entity":"author","id":"a1"},"meta":{"id":"m"}}"#,
    );
}

const BOOK: &str = r#"{"id":"b1","author":{"@entity":"author","id":"a1"},"editor":{"@entity":"author","id":"a1"},"meta":{"id":"m"}}"#;

#[test]
fn a_path_through_links_changes_only_the_field_it_names() {
    let _s = setup();
    library();

    assert_ok(set(
        "book",
        r#"{"author.address.city":"Lyon","editor.name":"A."}"#,
    ));
    assert_ok(set("book", r#"{"author.job.title":"Lead","meta.id":"n"}"#));

    assert_stored(
        "author",
        "a1",
        r#"{"id":"a1","name":"A.","address":{"city":"Lyon","zip":"75"},"job":{"@entity":"job","id":"j1"}}"#,
    );
    assert_stored("job", "j1", r#"{"id":"j1","title":"Lead","level":1}"#);
    assert_stored("book", "b1", &BOOK.replace(r#""id":"m""#, r#""id":"n""#));
}

#[test]
fn the_same_path_set_twice_keeps_the_last_value() {
    let _s = setup();
    library();

    assert_ok(migrate(
        "book",
        r#"[{"set":[{"author.name":"X"},{"author.name":"Y"}]}]"#,
    ));

    assert_eq!(
        stored("author", "a1").and_then(|m| m.get("name").cloned()),
        Some(Value::String("Y".to_string()))
    );
}

#[test]
fn id_and_entity_paths_are_refused_before_anything_is_written() {
    let _s = setup();
    library();

    for (path, message) in [
        (
            "id",
            r#"cannot set "id": the id of a document cannot be changed"#,
        ),
        (
            "id.x",
            r#"cannot set "id.x": the id of a document cannot be changed"#,
        ),
        (
            "author.@entity",
            r#"cannot set "author.@entity": a link must be replaced as a whole"#,
        ),
        (
            "author.id",
            r#"cannot set "author.id": a link must be replaced as a whole"#,
        ),
        (
            "author.@id",
            r#"cannot set "author.@id": a link must be replaced as a whole"#,
        ),
        (
            "author._elysiandb_core_username",
            r#"cannot set "author._elysiandb_core_username": the owner of a linked document cannot be changed"#,
        ),
    ] {
        let body = format!(r#"[{{"set":[{{"title":"T"}},{{"{path}":"z"}}]}}]"#);
        let reply = migrate("book", &body);
        let want = refused(&format!("Migration failed: {message}"));
        assert_eq!(reply, want, "{path}");
        assert_stored("book", "b1", BOOK);
    }
}

#[test]
fn an_owner_in_a_linked_object_is_refused() {
    let _s = setup();
    library();

    for value in [
        r#"{"@entity":"author","id":"a1","_elysiandb_core_username":"z"}"#,
        r#"{"@entity":"author","id":"a1","_elysiandb_core_username":null}"#,
        r#"[{"@entity":"author","id":"a2","friend":{"@entity":"author","id":"a3","_elysiandb_core_username":"z"}}]"#,
    ] {
        let reply = set("book", &format!(r#"{{"author":{value}}}"#));
        assert_eq!(
            reply,
            refused(
                r#"Migration failed: cannot set "author": the owner of a linked document cannot be changed"#
            ),
            "{value}"
        );
        assert_stored("book", "b1", BOOK);
    }

    assert_ok(set("book", r#"{"meta":{"_elysiandb_core_username":"z"}}"#));
    assert_ok(set("book", r#"{"_elysiandb_core_username":"z"}"#));
}

#[test]
fn a_core_entity_is_refused_wherever_it_is() {
    let _s = setup();
    library();
    write("account", r#"{"id":"k1","email":"a@b"}"#);
    write(
        "author",
        r#"{"id":"a3","name":"C","account":{"@entity":"account","id":"k1"}}"#,
    );
    seed(
        "author",
        "a2",
        r#"{"id":"a2","name":"B","account":{"@entity":"_elysiandb_core_user","id":"admin"}}"#,
    );
    write(
        "book",
        r#"{"id":"b2","author":{"@entity":"author","id":"a3"}}"#,
    );
    write(
        "book",
        r#"{"id":"b3","author":{"@entity":"author","id":"a2"}}"#,
    );
    let forbidden = (
        403,
        r#"{"error":"core entities cannot be accessed through the generic entity routes"}"#
            .to_string(),
    );

    for value in [
        r#"{"@entity":"_elysiandb_core_user","id":"admin"}"#,
        r#"[{"x":{"@entity":"_elysiandb_core_acl","id":"z"}}]"#,
        r#"[[{"@entity":"_elysiandb_core_user","id":"admin"}]]"#,
    ] {
        assert_eq!(set("book", &format!(r#"{{"c":{value}}}"#)), forbidden);
    }

    assert_eq!(set("book", r#"{"author.account.email":"x"}"#), forbidden);
    assert_stored("account", "k1", r#"{"id":"k1","email":"a@b"}"#);
    assert_stored("book", "b1", BOOK);

    let reply = set(
        "book",
        r#"{"owner.@entity":"_elysiandb_core_user","owner.id":"admin"}"#,
    );
    assert_eq!(reply.0, 400, "{}", reply.1);
}

#[test]
fn a_manual_schema_of_a_linked_document_is_applied_to_what_is_set() {
    let _s = setup();
    library();
    seed("author", "a1", r#"{"id":"a1","address":{"city":"Paris"}}"#);
    api::update_entity_schema(
        b"author",
        &map(
            r#"{"name":{"type":"string","required":true},"age":{"type":"number"},"address":{"type":"object","fields":{"city":{"type":"string"}}}}"#,
        ),
    );

    let reply = set("book", r#"{"author.name":5}"#);
    assert_eq!(
        reply,
        (
            400,
            r#"[{"Field":"author.name","Message":"expected type string but got number"}]"#
                .to_string()
        )
    );
    assert_stored("author", "a1", r#"{"id":"a1","address":{"city":"Paris"}}"#);

    assert_ok(set("book", r#"{"author.age":3,"author.name":"Ann"}"#));
    assert_stored(
        "author",
        "a1",
        r#"{"id":"a1","name":"Ann","age":3,"address":{"city":"Paris"}}"#,
    );
}

#[test]
fn a_missing_linked_document_is_skipped_with_one_warning() {
    let _s = setup();
    library();
    api::delete_entity_by_id(b"author", b"a1");
    write(
        "book",
        r#"{"id":"b2","author":{"@entity":"author","id":"a1"}}"#,
    );
    let (captured, _restore) = capture_log();

    assert_ok(set("book", r#"{"author.name":"X","editor.city":"P"}"#));

    assert_eq!(stored("author", "a1"), None);
    assert_stored("book", "b1", BOOK);
    let text = captured.text();
    let warnings: Vec<&str> = text
        .lines()
        .filter(|l| l.contains("migration skipped dead links"))
        .collect();
    assert_eq!(warnings.len(), 1, "{text}");
    assert!(warnings[0].contains("entity=book"), "{text}");
    assert!(warnings[0].contains("paths=3"), "{text}");
}

#[test]
fn a_document_reached_by_two_paths_gets_both_values() {
    let _s = setup();
    library();

    assert_ok(set(
        "book",
        r#"{"author.name":"X","editor.address.city":"P"}"#,
    ));

    assert_stored(
        "author",
        "a1",
        r#"{"id":"a1","name":"X","address":{"city":"P","zip":"75"},"job":{"@entity":"job","id":"j1"}}"#,
    );
}

#[test]
fn a_link_to_the_document_itself_keeps_both_values() {
    let _s = setup();
    write(
        "node",
        r#"{"id":"n1","color":"blue","parent":{"@entity":"node","id":"n1"}}"#,
    );

    assert_ok(set("node", r#"{"color":"red","parent.size":5}"#));

    assert_stored(
        "node",
        "n1",
        r#"{"id":"n1","color":"red","size":5,"parent":{"@entity":"node","id":"n1"}}"#,
    );
}

#[test]
fn a_document_created_by_an_operation_is_seen_by_the_next() {
    let _s = setup();
    write("node", r#"{"id":"n1"}"#);

    assert_ok(migrate(
        "node",
        r#"[{"set":[{"child":{"@entity":"node","id":"n2","size":1}},{"color":"red"}]}]"#,
    ));

    let child = stored("node", "n2").expect("n2");
    assert_eq!(child.get("color"), Some(&Value::String("red".to_string())));
}

#[test]
fn an_operation_writes_to_the_document_the_previous_one_linked() {
    let _s = setup();
    write("person", r#"{"id":"p1","name":"old"}"#);
    write("person", r#"{"id":"p9","name":"nine"}"#);
    write("node", r#"{"id":"c2"}"#);
    write(
        "node",
        r#"{"id":"c1","owner":{"@entity":"person","id":"p1"}}"#,
    );
    seed(
        "node",
        "c2",
        r#"{"id":"c2","parent":{"@entity":"node","id":"c1"}}"#,
    );
    assert_eq!(api::entity_ids(b"node"), [b"c2".to_vec(), b"c1".to_vec()]);

    assert_ok(migrate(
        "node",
        r#"[{"set":[{"owner":{"@entity":"person","id":"p9"}},{"parent.owner.name":"X"}]}]"#,
    ));

    assert_stored("person", "p1", r#"{"id":"p1","name":"old"}"#);
    assert_stored("person", "p9", r#"{"id":"p9","name":"X"}"#);
}

#[test]
fn a_whole_link_is_set_without_reading_its_document() {
    let _s = setup();
    library();

    assert_ok(set(
        "book",
        r#"{"author":{"@entity":"author","id":"nobody"}}"#,
    ));
    assert_eq!(stored("author", "nobody"), None);

    assert_ok(set(
        "book",
        r#"{"editor":{"@entity":"author","id":"a1","nick":"A"}}"#,
    ));
    let author = stored("author", "a1").expect("a1");
    assert_eq!(author.get("nick"), Some(&Value::String("A".to_string())));
    assert_eq!(author.get("name"), Some(&Value::String("Ann".to_string())));
}

#[test]
fn a_whole_object_without_an_id_creates_one_document_per_run() {
    let _s = setup();
    library();
    write("book", r#"{"id":"b2"}"#);
    let posed = r#"{"label":{"@entity":"label","name":"x"}}"#;

    assert_ok(set("book", posed));
    assert_eq!(count("label"), 2);
    assert_ok(set("book", posed));
    assert_eq!(count("label"), 4);

    let named = r#"{"shelf":{"@entity":"shelf","id":"s1","name":"x"}}"#;
    assert_ok(set("book", named));
    assert_ok(set("book", named));
    assert_eq!(count("shelf"), 1);
}

#[test]
fn an_unreadable_document_fails_the_whole_request() {
    for (entity, id, properties) in [
        ("book", "b2", r#"{"color":"red"}"#),
        ("author", "a2", r#"{"author.name":"X"}"#),
        (
            "author",
            "a2",
            r#"{"reader":{"@entity":"author","id":"a2","n":1}}"#,
        ),
    ] {
        let _s = setup();
        library();
        write("author", r#"{"id":"a2","name":"B"}"#);
        write(
            "book",
            r#"{"id":"b2","author":{"@entity":"author","id":"a2"}}"#,
        );
        damage(entity, id);
        api::forget_unreadable_reports();
        let (captured, _restore) = capture_log();

        let reply = set("book", properties);

        assert_eq!(
            reply,
            (500, r#"{"error":"Error processing request"}"#.to_string()),
            "{entity}/{id}"
        );
        assert_stored("book", "b1", BOOK);
        let text = captured.text();
        assert!(
            text.contains("a stored document cannot be read")
                && text.contains(&format!("entity={entity} id={id} ")),
            "{text}"
        );
    }
}

#[test]
fn a_long_path_gives_a_short_answer_and_one_log_line() {
    let _s = setup();
    library();
    let long = "k".repeat(5000);
    let path = format!("\\n\\\"q{long}.@entity");
    let (captured, _restore) = capture_log();

    let reply = set("book", &format!(r#"{{"{path}":1}}"#));

    assert_eq!(reply.0, 400, "{}", reply.1);
    assert!(reply.1.len() < 400, "{}", reply.1.len());
    let decoded = map(&reply.1);
    assert!(decoded.contains_key("error"), "{}", reply.1);
    let text = captured.text();
    assert!(
        text.lines()
            .filter(|l| l.contains("migration failed"))
            .count()
            == 1,
        "{text}"
    );
    let escaped = text
        .lines()
        .filter(|l| l.contains("migration failed") && l.contains("kkkkkkkk"))
        .count();
    assert_eq!(escaped, 1, "{text}");
}

#[test]
fn a_nested_array_is_left_alone() {
    let _s = setup();
    library();
    seed(
        "book",
        "b1",
        r#"{"id":"b1","grid":[[{"@entity":"author","id":"p9","name":"Z"}]]}"#,
    );

    assert_ok(set("book", r#"{"title":"T"}"#));

    assert_stored(
        "book",
        "b1",
        r#"{"id":"b1","title":"T","grid":[[{"@entity":"author","id":"p9","name":"Z"}]]}"#,
    );
    assert_eq!(stored("author", "p9"), None);
}

#[test]
fn a_path_that_meets_a_value_changes_nothing() {
    let _s = setup();
    library();

    assert_ok(migrate("book", r#"[{"set":[{"a":{}},{"a.b":1}]}]"#));
    let before = stored("book", "b1");

    let reply = migrate("book", r#"[{"set":[{"meta":"text"},{"meta.b":1}]}]"#);

    assert_eq!(reply.0, 500, "{}", reply.1);
    assert_eq!(stored("book", "b1"), before);
}

#[test]
fn a_path_that_meets_a_value_in_a_later_document_changes_nothing() {
    let _s = setup();
    let link = r#"{"@entity":"author","id":"p1"}"#;
    let books = [
        ("b1", format!(r#"{{"id":"b1","author":{link}}}"#)),
        ("b2", format!(r#"{{"id":"b2","authors":[{link}]}}"#)),
        ("b3", format!(r#"{{"id":"b3","author":{link}}}"#)),
    ];
    write("author", r#"{"id":"p1","name":"Ann"}"#);
    for (_, book) in &books {
        write("book", book);
    }

    let reply = migrate("book", r#"[{"set":[{"authors.name":"X"}]}]"#);

    assert_eq!(reply.0, 500, "{}", reply.1);
    for (id, book) in &books {
        assert_stored("book", id, book);
    }
    assert_stored("author", "p1", r#"{"id":"p1","name":"Ann"}"#);
}

struct PreviousHooks(storage::Hooks);

impl Drop for PreviousHooks {
    fn drop(&mut self) {
        storage::set_hooks(self.0.clone());
        let _ = storage::close();
    }
}

fn flags(ids: &[&str]) -> Vec<bool> {
    ids.iter()
        .map(|id| stored("item", id).is_some_and(|m| m.contains_key("flag")))
        .collect()
}

#[test]
fn a_refused_write_stops_the_migration_and_can_be_retried() {
    let fs = crate::page_sync::FailingSyncFs::new();
    let previous = storage::hooks();
    let mut hooks = previous.clone();
    hooks.fs = Some(Arc::new(fs.clone()));
    storage::set_hooks(hooks);
    let _setup = crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = false;
        cfg.api.schema.enabled = true;
        cfg.store.durability = "fsync".to_string();
    });
    let _hooks = PreviousHooks(previous);
    for id in ["i1", "i2", "i3"] {
        write("item", &format!(r#"{{"id":"{id}"}}"#));
    }

    fs.fail_log_writes(true);
    let (captured, _restore) = capture_log();
    let reply = set("item", r#"{"flag":true}"#);

    assert!(reply.0 == 503 || reply.0 == 507, "{reply:?}");
    assert_eq!(flags(&["i2", "i3"]), [false, false]);
    let text = captured.text();
    let stopped: Vec<&str> = text
        .lines()
        .filter(|l| l.contains("migration stopped"))
        .collect();
    assert_eq!(stopped.len(), 1, "{text}");
    for part in ["entity=item", "id=i1", "migrated=0"] {
        assert!(stopped[0].contains(part), "{text}");
    }
    assert!(text.contains("migration failed"), "{text}");
    assert!(!text.contains("migration done"), "{text}");

    fs.fail_log_writes(false);
    storage::close().expect("close");
    storage::load_db();
    assert_ok(set("item", r#"{"flag":true}"#));
    assert_eq!(flags(&["i1", "i2", "i3"]), [true, true, true]);
}

#[test]
fn a_full_entity_stops_the_migration_where_it_is() {
    let _s = crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = false;
        cfg.api.schema.enabled = false;
    });
    write("owner", r#"{"id":"o1"}"#);
    let folder = storage::engine().expect("open").folder().join("MANIFEST");
    storage::close().expect("close");
    let text = std::fs::read_to_string(&folder).expect("manifest");
    let key = "\"next_seq\": ";
    let start = text.find(key).expect("next_seq") + key.len();
    let end = start
        + text[start..]
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(0);
    let last = u32::MAX as u64 - (1 << 16) - 1;
    std::fs::write(&folder, format!("{}{last}{}", &text[..start], &text[end..]))
        .expect("write the manifest");
    storage::load_db();
    for id in ["i1", "i2", "i3"] {
        write("item", &format!(r#"{{"id":"{id}"}}"#));
    }
    let (captured, _restore) = capture_log();

    let reply = set("item", r#"{"made":{"@entity":"owner","name":"new"}}"#);

    assert_eq!(
        reply,
        (
            507,
            r#"{"error":"entity cannot hold more documents"}"#.to_string()
        )
    );
    let text = captured.text();
    let stopped: Vec<&str> = text
        .lines()
        .filter(|l| l.contains("migration stopped"))
        .collect();
    assert_eq!(stopped.len(), 1, "{text}");
    for part in ["id=i2", "migrated=1"] {
        assert!(stopped[0].contains(part), "{text}");
    }
    let made: Vec<bool> = ["i1", "i2", "i3"]
        .iter()
        .map(|id| stored("item", id).is_some_and(|m| m.contains_key("made")))
        .collect();
    assert_eq!(made, [true, false, false]);
    assert_eq!(count("owner"), 2);
}

#[test]
fn the_manual_schema_of_the_migrated_document_is_not_applied() {
    let _s = setup();
    write("item", r#"{"id":"i1","name":"a"}"#);
    api::update_entity_schema(b"item", &map(r#"{"name":"string"}"#));

    assert_ok(set("item", r#"{"name":5}"#));

    assert_eq!(
        stored("item", "i1").and_then(|m| m.get("name").cloned()),
        Some(Value::Number(5.0))
    );
}

fn setup_users() -> crate::hook::Setup {
    crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = false;
        cfg.api.schema.enabled = false;
        cfg.security.authentication.enabled = true;
        cfg.security.authentication.mode = "user".to_string();
    })
}

#[test]
fn a_stored_copy_is_neither_checked_nor_written_by_a_put() {
    let _s = setup_users();
    write("person", r#"{"id":"p1","name":"New"}"#);
    seed(
        "team",
        "t1",
        r#"{"id":"t1","_elysiandb_core_username":"carol","members":[{"@entity":"person","id":"p1","name":"Old"}]}"#,
    );
    let mut perms = elysiandb::acl::new_permissions();
    perms[elysiandb::acl::Permission::OwningUpdate as usize] = true;
    let acl = elysiandb::acl::Acl {
        username: b"carol".to_vec(),
        entity: b"team".to_vec(),
        permissions: perms,
    };
    api::write_entity(
        elysiandb::acl::ACL_ENTITY.as_bytes(),
        &mut acl.to_data_map(),
    );
    let put = |body: &str| {
        let mut req = Request::new();
        req.header.set_method("PUT");
        req.set_request_uri("/api/team/t1");
        req.set_body(body.as_bytes());
        let mut ctx = RequestCtx::new();
        ctx.init(&req, None);
        ctx.set_user_value(elysiandb::security::USERNAME_KEY, b"carol".to_vec());
        ctx.set_param("entity", "team");
        ctx.set_param("id", "t1");
        elysiandb::transport::http::api::update_by_id_controller(&mut ctx);
        ctx.response.status_code()
    };

    assert_eq!(put(r#"{"title":"T"}"#), 200);
    assert_stored("person", "p1", r#"{"id":"p1","name":"New"}"#);

    assert_eq!(
        put(r#"{"members":[{"@entity":"person","id":"p1","name":"Old"}]}"#),
        403
    );
    assert_stored("person", "p1", r#"{"id":"p1","name":"New"}"#);
}

#[test]
fn documents_created_by_an_operation_wait_for_the_next_one() {
    let _s = setup();
    write("category", r#"{"id":"c1"}"#);

    assert_ok(set(
        "category",
        r#"{"parent":{"@entity":"category","name":"Root"}}"#,
    ));
    assert_eq!(count("category"), 2);

    write("node", r#"{"id":"n1"}"#);
    assert_ok(set(
        "node",
        r#"{"parent":{"@entity":"node","id":"root","name":"Root"}}"#,
    ));
    assert_stored("node", "root", r#"{"id":"root","name":"Root"}"#);
}

#[test]
fn a_refusal_on_a_created_document_leaves_nothing_applied() {
    let _s = setup();
    write("node", r#"{"id":"n1"}"#);

    let reply = migrate(
        "node",
        r#"[{"set":[{"child":{"@entity":"node","id":"n2","tag":"x"}},{"tag.sub":1}]}]"#,
    );

    assert_eq!(reply.0, 500, "{}", reply.1);
    assert_stored("node", "n1", r#"{"id":"n1"}"#);
    assert_eq!(stored("node", "n2"), None);
}

#[test]
fn two_objects_with_the_same_id_are_both_written() {
    let _s = setup();
    write("book", r#"{"id":"b1"}"#);

    assert_ok(set(
        "book",
        r#"{"authors":[{"@entity":"author","id":"a1","x":1},{"@entity":"author","id":"a1","y":2}]}"#,
    ));

    assert_stored("author", "a1", r#"{"id":"a1","x":1,"y":2}"#);
}

#[test]
fn a_strict_schema_is_judged_once_on_the_final_document() {
    let _s = crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = false;
        cfg.api.schema.enabled = true;
        cfg.api.schema.strict = true;
    });
    seed("author", "a1", r#"{"id":"a1","age":1}"#);
    write(
        "book",
        r#"{"id":"b1","author":{"@entity":"author","id":"a1"}}"#,
    );
    api::update_entity_schema(
        b"author",
        &map(
            r#"{"name":{"type":"string","required":true},"age":{"type":"number"},"friend":{"type":"object","fields":{"@entity":{"type":"string"}}}}"#,
        ),
    );

    let reply = set("book", r#"{"author.age":2}"#);
    assert_eq!(
        reply,
        (
            400,
            r#"[{"Field":"author.name","Message":"required field missing"}]"#.to_string()
        )
    );

    assert_ok(set(
        "book",
        r#"{"author.age":3,"author.friend":{"@entity":"person","name":"Z"},"author.name":"Ann"}"#,
    ));
}

#[test]
fn an_error_names_the_path_of_the_field_it_is_about() {
    let _s = setup();
    library();
    api::update_entity_schema(b"author", &map(r#"{"name":"string"}"#));

    let reply = set("book", r#"{"author.name":5,"editor.address.city":"P"}"#);

    assert_eq!(
        reply,
        (
            400,
            r#"[{"Field":"author.name","Message":"expected type string but got number"}]"#
                .to_string()
        )
    );
}

#[test]
fn a_migration_that_stops_writes_the_audit_and_the_document() {
    let _s = setup();
    write("node", r#"{"id":"n1","size":{}}"#);
    seed(
        "node",
        "n2",
        r#"{"id":"n2","parent":{"@entity":"node","id":"n1"},"size":{}}"#,
    );
    let (captured, _restore) = capture_log();

    let reply = set("node", r#"{"size":"L","parent.size.width":3}"#);

    let text = captured.text();
    assert_eq!(reply.0, 500, "{}", reply.1);
    assert!(
        text.contains("msg=\"migration stopped\"") && text.contains("id=n2 migrated=1 "),
        "{text}"
    );
    assert!(
        text.contains("msg=\"migration failed\"") && text.contains("updated=1 "),
        "{text}"
    );
    assert_stored(
        "node",
        "n1",
        r#"{"id":"n1","parent":{"size":{"width":3}},"size":"L"}"#,
    );
}

#[test]
fn a_link_posed_then_crossed_to_a_core_entity_writes_nothing() {
    let _s = setup();
    write("person", r#"{"id":"p1","name":"A"}"#);
    seed(
        "person",
        "p2",
        r#"{"id":"p2","account":{"@entity":"_elysiandb_core_user","id":"admin"}}"#,
    );
    write(
        "node",
        r#"{"id":"n1","owner":{"@entity":"person","id":"p1"}}"#,
    );

    let reply = migrate(
        "node",
        r#"[{"set":[{"owner":{"@entity":"person","id":"p2"}},{"owner.account.email":"x"}]}]"#,
    );

    assert_eq!(reply.0, 403, "{}", reply.1);
    assert_stored(
        "node",
        "n1",
        r#"{"id":"n1","owner":{"@entity":"person","id":"p1"}}"#,
    );
}

#[test]
fn a_document_linked_by_a_migration_belongs_to_the_caller() {
    let _s = setup_users();
    write("book", r#"{"id":"b1"}"#);
    let queries = api::parse_migration_query(
        br#"[{"set":[{"label":{"@entity":"label","id":"l1","name":"n"}}]}]"#,
        b"book",
    );

    let (updated, result) = api::execute_migrations_as(&queries, Some(b"carol"));

    assert_eq!((updated, result), (1, Ok(())));
    assert_stored(
        "label",
        "l1",
        r#"{"id":"l1","name":"n","_elysiandb_core_username":"carol"}"#,
    );
}

#[test]
fn a_transaction_update_relinks_stored_copies() {
    let _s = setup();
    write("person", r#"{"id":"p1","name":"New"}"#);
    seed(
        "team",
        "t1",
        r#"{"id":"t1","members":[{"@entity":"person","id":"p1","name":"Old"}]}"#,
    );

    let tx = elysiandb::transaction::begin_transaction(b"anonymous").expect("begin");
    let op = elysiandb::transaction::TxOperation {
        kind: "update".to_string(),
        entity: b"team".to_vec(),
        id: b"t1".to_vec(),
        data: map(r#"{"title":"T"}"#),
        fields: api::ByteFields::new(),
    };
    elysiandb::transaction::add_operation(&tx.id, &tx.owner, op).expect("add");
    elysiandb::transaction::commit_transaction(&tx.id, &tx.owner).expect("commit");

    assert_stored("person", "p1", r#"{"id":"p1","name":"New"}"#);
    assert_stored(
        "team",
        "t1",
        r#"{"id":"t1","title":"T","members":[{"@entity":"person","id":"p1"}]}"#,
    );
}

#[test]
fn the_write_simulation_relinks_stored_copies() {
    let _s = setup();
    let mut simulation = api::WriteSimulation::new(
        Box::new(|_| None),
        Box::new(|_, _| {
            Some(map(
                r#"{"id":"t1","members":[{"@entity":"person","id":"p1","name":"Old"}]}"#,
            ))
        }),
    );

    assert!(simulation.update(b"team", b"t1", &map(r#"{"title":"T"}"#)));

    assert_eq!(
        simulation.read(b"team", b"t1"),
        Some(map(
            r#"{"id":"t1","title":"T","members":[{"@entity":"person","id":"p1"}]}"#
        ))
    );
}

fn links(prefix: &str, count: usize) -> String {
    let items: Vec<String> = (0..count)
        .map(|i| format!(r#"{{"@entity":"item","id":"{prefix}{i}"}}"#))
        .collect();
    format!("[{}]", items.join(","))
}

#[test]
fn an_import_check_uses_the_stored_links() {
    let _s = setup();
    seed(
        "person",
        "p1",
        &format!(
            r#"{{"id":"p1","friend":{{"@entity":"person","id":"p2","pals":{}}}}}"#,
            links("a", 5000)
        ),
    );
    let team = map(&format!(
        r#"{{"id":"t1","lead":{{"@entity":"person","id":"p1","more":{}}}}}"#,
        links("b", 5000)
    ));
    let data = std::collections::BTreeMap::from([(b"team".to_vec(), vec![team])]);

    assert!(api::import_reference_rejections(&data).is_empty());
}

#[test]
fn an_object_without_an_id_under_a_linked_document_is_created_once() {
    let _s = setup();
    write("book", r#"{"id":"b1"}"#);
    write("book", r#"{"id":"b2"}"#);

    assert_ok(set(
        "book",
        r#"{"author":{"@entity":"author","id":"a1","pet":{"@entity":"pet","name":"x"}}}"#,
    ));

    assert_eq!(count("pet"), 1);
    for book in ["b1", "b2"] {
        assert_stored(
            "book",
            book,
            &format!(r#"{{"id":"{book}","author":{{"@entity":"author","id":"a1"}}}}"#),
        );
    }
}

#[test]
fn a_later_operation_sees_what_an_earlier_one_set_through_another_field() {
    let _s = setup();
    write("person", r#"{"id":"p1"}"#);
    write(
        "node",
        r#"{"id":"n1","a":{"@entity":"person","id":"p1"},"b":{"@entity":"person","id":"p1"}}"#,
    );

    assert_ok(migrate("node", r#"[{"set":[{"a.tag":{}},{"b.tag.x":1}]}]"#));

    assert_stored("person", "p1", r#"{"id":"p1","tag":{"x":1}}"#);
}

#[test]
fn an_object_that_targets_the_migrated_document_is_written_to_it() {
    let _s = setup();
    write("node", r#"{"id":"n1"}"#);

    assert_ok(set(
        "node",
        r#"{"self":{"@entity":"node","id":"n1","title":"T"}}"#,
    ));

    assert_stored(
        "node",
        "n1",
        r#"{"id":"n1","title":"T","self":{"@entity":"node","id":"n1"}}"#,
    );
}

#[test]
fn an_owner_refused_in_a_later_operation_leaves_nothing_written() {
    let _s = setup();
    write("node", r#"{"id":"n1"}"#);

    let reply = migrate(
        "node",
        r#"[{"set":[{"a":1},{"x":{"@entity":"label","id":"l1","_elysiandb_core_username":"bob"}}]}]"#,
    );

    assert_eq!(reply.0, 400, "{}", reply.1);
    assert_stored("node", "n1", r#"{"id":"n1"}"#);
}

#[test]
fn a_document_reached_by_no_path_is_not_counted() {
    let _s = setup();
    write("person", r#"{"id":"p1"}"#);
    write(
        "node",
        r#"{"id":"n1","owner":{"@entity":"person","id":"p1"}}"#,
    );
    write(
        "node",
        r#"{"id":"n2","owner":{"@entity":"person","id":"gone"}}"#,
    );
    let queries = api::parse_migration_query(br#"[{"set":[{"owner.age":3}]}]"#, b"node");

    assert_eq!(api::execute_migrations_count(&queries), (1, Ok(())));
}

#[test]
fn a_refused_request_writes_nothing_to_the_store() {
    let _s = setup();
    write("node", r#"{"id":"n1"}"#);
    let engine = storage::engine().expect("the store is open");
    let types = engine.types();
    let version = engine.snapshot(b"node").version();

    let reply = migrate(
        "node",
        r#"[{"set":[{"child":{"@entity":"label","id":"l1","n":1}},{"child.n.x":1}]}]"#,
    );

    assert_eq!(reply.0, 500, "{}", reply.1);
    assert_eq!(engine.types(), types);
    assert_eq!(engine.snapshot(b"node").version(), version);
}

#[test]
fn a_schema_learned_by_an_operation_is_seen_by_the_next() {
    let _s = setup();
    write("author", r#"{"id":"a1","name":"Ann"}"#);
    write(
        "book",
        r#"{"id":"b1","author":{"@entity":"author","id":"a1"}}"#,
    );
    api::update_entity_schema(b"author", &map(r#"{"name":"string"}"#));

    let reply = migrate("book", r#"[{"set":[{"author.age":3},{"author.age":"x"}]}]"#);

    assert_eq!(reply.0, 400, "{}", reply.1);
    assert_stored("author", "a1", r#"{"id":"a1","name":"Ann"}"#);
}

#[test]
fn the_unreadable_document_is_the_error_before_an_impossible_path() {
    let _s = setup();
    write("author", r#"{"id":"a1","name":"Ann"}"#);
    write(
        "book",
        r#"{"id":"b1","title":"T","author":{"@entity":"author","id":"a1"}}"#,
    );
    damage("author", "a1");

    let reply = set("book", r#"{"author.age":1,"title.size":2}"#);

    assert_eq!(
        reply,
        (500, r#"{"error":"Error processing request"}"#.to_string())
    );
}

fn deep_path(segments: usize) -> String {
    vec!["a"; segments].join(".")
}

#[test]
fn a_path_that_makes_a_document_too_deep_writes_nothing() {
    let _s = setup();
    write("item", r#"{"id":"i1"}"#);
    let value = format!("{}1{}", r#"{"v":"#.repeat(100), "}".repeat(100));
    let too_deep = refused("Migration failed: path is too deep: at most 10000 levels");

    assert_eq!(
        set("item", &format!(r#"{{"{}":{value}}}"#, deep_path(9990))),
        too_deep
    );
    assert_eq!(
        set("item", &format!(r#"{{"{}":true}}"#, deep_path(10001))),
        too_deep
    );

    assert_stored("item", "i1", r#"{"id":"i1"}"#);
}

#[test]
fn a_path_of_the_deepest_allowed_level_is_read_back() {
    let _s = crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = false;
        cfg.api.schema.enabled = false;
    });
    write("item", r#"{"id":"i1"}"#);

    assert_ok(set("item", &format!(r#"{{"{}":true}}"#, deep_path(10000))));

    assert!(stored("item", "i1").is_some_and(|doc| doc.contains_key("a")));
}

fn nested(levels: usize) -> String {
    format!("{}1{}", r#"{"a":"#.repeat(levels), "}".repeat(levels))
}

fn setup_without_schema() -> crate::hook::Setup {
    crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = false;
        cfg.api.schema.enabled = false;
    })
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

#[test]
fn a_deep_document_keeps_the_depth_limit_when_migrated() {
    let _s = setup_without_schema();
    let body = format!(r#"{{"id":"i1","z":{}}}"#, nested(9999));
    assert_eq!(request("POST", "/api/item", &body).0, 200);

    assert_ok(set("item", r#"{"note":1}"#));
    let value = nested(100);
    assert_eq!(
        set("item", &format!(r#"{{"{}":{value}}}"#, deep_path(9990))),
        refused("Migration failed: path is too deep: at most 10000 levels")
    );
    assert_ok(set(
        "item",
        &format!(r#"{{"{}":{value}}}"#, deep_path(9900)),
    ));

    let doc = stored("item", "i1").expect("i1");
    assert!(doc.contains_key("a") && doc.contains_key("z"));
}

#[test]
fn ordinary_writes_stay_within_the_depth_limit() {
    let _s = setup_without_schema();
    let dotted = vec!["a"; 12000].join(".");

    let over = format!(r#"{{"id":"d0","a":{}}}"#, nested(10000));
    assert_eq!(request("POST", "/api/item", &over).0, 400);
    assert_eq!(count("item"), 0);

    let full = format!(r#"{{"id":"d1","a":{}}}"#, nested(9999));
    assert_eq!(request("POST", "/api/item", &full).0, 200);
    let sub = format!(
        r#"{{"id":"b1","x":{{"@entity":"part","id":"s1","a":{}}}}}"#,
        nested(9998)
    );
    assert_eq!(request("POST", "/api/book", &sub).0, 200);
    let named = format!(r#"{{"id":"d2","{dotted}":1}}"#);
    assert_eq!(request("POST", "/api/item", &named).0, 200);

    let update = format!(
        r#"{{"b":{},"{dotted}":1,"x":{{"@entity":"part","id":"s1","{dotted}":{}}}}}"#,
        nested(9999),
        nested(9998)
    );
    assert_eq!(request("PUT", "/api/item/d1", &update).0, 200);

    let imported = format!(r#"{{"box":[{{"id":"m1","a":{}}}]}}"#, nested(9997));
    assert_eq!(request("POST", "/api/import", &imported).0, 200);

    let begun = request("POST", "/api/tx/begin", "");
    let id = begun.1.split('"').nth(3).expect("a transaction id");
    let queued = format!(
        r#"{{"id":"t1","{dotted}":1,"x":{{"@entity":"part","id":"s2","a":{}}}}}"#,
        nested(9998)
    );
    let added = request("POST", &format!("/api/tx/{id}/entity/item"), &queued);
    assert_eq!(added.0, 200, "{}", added.1);
    assert_eq!(request("POST", &format!("/api/tx/{id}/commit"), "").0, 200);

    for (entity, id) in [
        ("item", "d1"),
        ("item", "d2"),
        ("item", "t1"),
        ("book", "b1"),
        ("part", "s1"),
        ("part", "s2"),
        ("box", "m1"),
    ] {
        assert!(stored(entity, id).is_some(), "{entity}/{id}");
    }
    let item = stored("item", "d2").expect("d2");
    assert!(item.contains_key(&dotted));
}

struct Stop<'a>(&'a AtomicBool);

impl Drop for Stop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

fn against_a_writer(
    conflicts_of_the_writer: i64,
    change: impl Fn(&Engine) + Sync,
    request: impl FnOnce() -> (u16, String),
) -> (u16, String) {
    let e = storage::engine().expect("the store is open");
    let before = e.stats().conflicts;
    let started = AtomicBool::new(false);
    let stop = AtomicBool::new(false);

    let reply = thread::scope(|scope| {
        let _stop = Stop(&stop);
        let writer = scope.spawn(|| {
            while !stop.load(Ordering::SeqCst) {
                change(&e);
                started.store(true, Ordering::SeqCst);
            }
        });
        while !started.load(Ordering::SeqCst) && !writer.is_finished() {
            thread::yield_now();
        }

        request()
    });

    assert!(
        e.stats().conflicts > before + conflicts_of_the_writer,
        "the request met no concurrent write"
    );

    reply
}

#[test]
fn a_retried_migration_creates_one_document() {
    let _s = setup();
    write("memo", r#"{"id":"m1"}"#);
    let name = "x".repeat(1 << 20);
    let posed = format!(r#"{{"label":{{"@entity":"label","name":"{name}"}}}}"#);
    let memo = map(r#"{"id":"m1"}"#);

    let reply = against_a_writer(
        0,
        |e| {
            e.update(|tx| tx.put(b"memo", b"m1", &memo)).expect("write");
        },
        || set("memo", &posed),
    );

    assert_ok(reply);
    assert_eq!(count("label"), 1);
}

#[test]
fn a_linked_document_changed_during_a_migration_gets_both_changes() {
    let _s = setup();
    write("person", r#"{"id":"p1","visits":0}"#);
    write(
        "memo",
        r#"{"id":"m1","author":{"@entity":"person","id":"p1"}}"#,
    );
    let bio = "x".repeat(1 << 20);
    let visits = AtomicI64::new(0);

    let reply = against_a_writer(
        1,
        |e| {
            e.update(|tx| {
                let mut person = tx.read(b"person", b"p1").expect("p1");
                let Some(Value::Number(seen)) = person.get("visits") else {
                    panic!("p1 has no visits: {person:?}");
                };
                let next = Value::Number(seen + 1.0);
                person.insert("visits".to_string(), next);
                tx.put(b"person", b"p1", &person)
            })
            .expect("write");
            visits.fetch_add(1, Ordering::SeqCst);
        },
        || set("memo", &format!(r#"{{"author.bio":"{bio}"}}"#)),
    );

    assert_ok(reply);
    let person = stored("person", "p1").expect("p1");
    assert_eq!(person.get("bio"), Some(&Value::String(bio)));
    let expected = visits.load(Ordering::SeqCst) as f64;
    assert_eq!(person.get("visits"), Some(&Value::Number(expected)));
}

fn logged(entity: &[u8], id: &[u8]) -> usize {
    let e = storage::engine().expect("the store is open");
    let folder = e.folder().join(ariane::LOG_FOLDER);
    let j = journal::open(&folder, journal::Options::default()).expect("open the log");
    let mut found = 0;
    for segment in j.segments().expect("list the segments") {
        j.scan_segment(segment.id, |records| {
            found += records
                .iter()
                .filter(|r| r.kind == KIND_DOC_PUT && r.entity == entity && r.key == id)
                .count();
            Ok(())
        })
        .expect("read the log");
    }
    j.abandon();

    found
}

#[test]
fn two_fields_of_a_linked_document_are_written_once() {
    let _s = crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = false;
        cfg.api.schema.enabled = true;
        cfg.store.durability = "fsync".to_string();
    });
    write("person", r#"{"id":"p1","name":"Ann","zip":"75"}"#);
    write(
        "memo",
        r#"{"id":"m1","author":{"@entity":"person","id":"p1"}}"#,
    );
    let before = logged(b"person", b"p1");
    assert_eq!(before, 1);

    assert_ok(set("memo", r#"{"author.name":"Bob","author.zip":"69"}"#));

    assert_eq!(logged(b"person", b"p1"), before + 1);
    assert_stored("person", "p1", r#"{"id":"p1","name":"Bob","zip":"69"}"#);
}

#[test]
fn a_long_action_name_gives_a_short_answer() {
    let _s = setup();
    library();
    let action = "k".repeat(5000);

    let reply = migrate("book", &format!(r#"[{{"{action}":[{{}}]}}]"#));

    assert_eq!(reply.0, 400, "{}", reply.1);
    assert!(reply.1.len() < 400, "{}", reply.1.len());
}

#[test]
fn a_value_that_links_its_own_path_is_refused() {
    let _s = setup();
    write("node", r#"{"id":"c1"}"#);

    let reply = set(
        "node",
        r#"{"meta.owner":{"@entity":"node","id":"c1","meta":{"@entity":"person","id":"p1"}}}"#,
    );

    assert_eq!(reply.0, 400, "{}", reply.1);
    assert_stored("node", "c1", r#"{"id":"c1"}"#);
    assert_eq!(count("person"), 0);
}

#[test]
fn the_check_of_one_document_ignores_the_changes_made_to_another() {
    let _s = setup();
    write("node", r#"{"id":"c1","meta":"text"}"#);
    write(
        "node",
        r#"{"id":"c2","parent":{"@entity":"node","id":"c1"}}"#,
    );

    let reply = migrate("node", r#"[{"set":[{"meta":{}},{"parent.meta.x":1}]}]"#);

    assert_eq!(reply.0, 500, "{}", reply.1);
    assert_stored("node", "c1", r#"{"id":"c1","meta":"text"}"#);
    assert_stored(
        "node",
        "c2",
        r#"{"id":"c2","parent":{"@entity":"node","id":"c1"}}"#,
    );
    assert_ok(migrate("node", r#"[{"set":[{"meta":{}}]}]"#));
    assert_ok(migrate("node", r#"[{"set":[{"parent.meta.x":1}]}]"#));
    assert_eq!(
        stored("node", "c1").and_then(|doc| doc.get("meta").cloned()),
        Some(Value::Object(map(r#"{"x":1}"#)))
    );
}

#[test]
fn a_replaced_field_written_through_a_link_fails_after_the_first_document() {
    let updated = r#"{"id":"c1","meta":"text","parent":{"meta":{"x":1}}}"#;
    let untouched = r#"{"id":"c2","parent":{"@entity":"node","id":"c1"}}"#;
    let replaced = r#"{"id":"c2","meta":"text","parent":{"@entity":"node","id":"c1"}}"#;

    for (body, second) in [
        (r#"[{"set":{"meta":"text","parent.meta.x":1}}]"#, untouched),
        (
            r#"[{"set":[{"meta":"text"},{"parent.meta.x":1}]}]"#,
            replaced,
        ),
    ] {
        let _s = setup();
        write("node", r#"{"id":"c1"}"#);
        write("node", untouched);
        assert_eq!(api::entity_ids(b"node"), [b"c1".to_vec(), b"c2".to_vec()]);

        for _ in 0..2 {
            let reply = migrate("node", body);

            assert_eq!(reply.0, 500, "{}", reply.1);
            assert_stored("node", "c1", updated);
            assert_stored("node", "c2", second);
        }

        assert_ok(set("node", r#"{"meta":"text"}"#));
        let reply = set("node", r#"{"parent.meta.x":1}"#);

        assert_eq!(reply.0, 500, "{}", reply.1);
        assert_stored("node", "c1", updated);
        assert_stored("node", "c2", replaced);
    }
}

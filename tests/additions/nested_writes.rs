use elysiandb::acl::{self, Acl, Permission};
use elysiandb::api;
use elysiandb::gocompat::json::{self, Map, Value};
use elysiandb::httpd::{Request, RequestCtx, STATUS_FORBIDDEN, STATUS_OK};
use elysiandb::security;
use elysiandb::transport::http::api as api_controller;
use elysiandb::transport::http::api::transactions as api_transaction;

fn setup() -> crate::hook::Setup {
    crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = false;
        cfg.api.schema.enabled = true;
    })
}

fn setup_ownership() -> crate::hook::Setup {
    let s = crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = false;
        cfg.api.schema.enabled = true;
        cfg.security.authentication.enabled = true;
        cfg.security.authentication.mode = "user".to_string();
    });

    for username in ["alice", "bob"] {
        grant(
            username,
            "notes",
            &[
                Permission::Create,
                Permission::OwningRead,
                Permission::OwningUpdate,
            ],
        );
    }

    s
}

fn new_ctx(username: Option<&str>, method: &str, uri: &str, body: &str) -> RequestCtx {
    let mut req = Request::new();
    req.set_request_uri(uri);
    req.header.set_method(method);
    if !body.is_empty() {
        req.set_body(body.as_bytes());
    }
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    if let Some(username) = username {
        ctx.set_user_value(security::USERNAME_KEY, username.as_bytes().to_vec());
    }
    ctx
}

fn new_user_ctx(username: &str, method: &str, uri: &str, body: &str) -> RequestCtx {
    new_ctx(Some(username), method, uri, body)
}

fn status(ctx: &RequestCtx) -> u16 {
    ctx.response.status_code()
}

fn body(ctx: &RequestCtx) -> String {
    String::from_utf8_lossy(ctx.response.body_bytes()).into_owned()
}

fn object(raw: &[u8]) -> Map {
    let mut m: Option<Map> = None;
    let _ = json::unmarshal(raw, &mut m);
    m.unwrap_or_default()
}

fn doc(text: &str) -> Map {
    let mut m = Map::new();
    if let Err(e) = json::unmarshal(text.as_bytes(), &mut m) {
        panic!("{text}: {e}");
    }
    m
}

fn write(entity: &str, text: &str) {
    api::write_entity(entity.as_bytes(), &mut doc(text));
}

fn text_field(m: &Map, key: &str) -> Option<String> {
    match m.get(key) {
        Some(Value::String(v)) => Some(v.clone()),
        _ => None,
    }
}

fn id_of(ctx: &RequestCtx) -> String {
    match object(ctx.response.body_bytes()).get("id") {
        Some(Value::String(id)) => id.clone(),
        other => panic!("no id in response: {other:?}"),
    }
}

fn create(entity: &str, body: &str) -> RequestCtx {
    let mut ctx = new_ctx(None, "POST", &format!("/api/{entity}"), body);
    ctx.set_param("entity", entity);
    api_controller::create_controller(&mut ctx);
    ctx
}

fn update_by_id_ctx(entity: &str, id: &str, body: &str) -> RequestCtx {
    let mut ctx = new_ctx(None, "PUT", &format!("/api/{entity}/{id}"), body);
    ctx.set_param("entity", entity);
    ctx.set_param("id", id);
    api_controller::update_by_id_controller(&mut ctx);
    ctx
}

fn create_notes_as(username: &str, body: &str) -> RequestCtx {
    let mut ctx = new_user_ctx(username, "POST", "/api/notes", body);
    ctx.set_param("entity", "notes");
    api_controller::create_controller(&mut ctx);
    ctx
}

fn create_note_as(username: &str, body: &str) -> String {
    let ctx = create_notes_as(username, body);
    expect_status(&ctx, STATUS_OK);
    id_of(&ctx)
}

fn update_note_as(username: &str, id: &str, body: &str) -> RequestCtx {
    let mut ctx = new_user_ctx(username, "PUT", &format!("/api/notes/{id}"), body);
    ctx.set_param("entity", "notes");
    ctx.set_param("id", id);
    api_controller::update_by_id_controller(&mut ctx);
    ctx
}

fn update_notes_as(username: &str, body: &str) -> RequestCtx {
    let mut ctx = new_user_ctx(username, "PUT", "/api/notes", body);
    ctx.set_param("entity", "notes");
    api_controller::update_list_controller(&mut ctx);
    ctx
}

fn assert_note(id: &str, owner: &str, title: &str) {
    let Some(stored) = api::read_entity_by_id(b"notes", id.as_bytes()) else {
        panic!("note {id} not found");
    };

    if text_field(&stored, acl::USERNAME_FIELD).as_deref() != Some(owner)
        || text_field(&stored, "title").as_deref() != Some(title)
    {
        panic!("unexpected note {id}: {stored:?}");
    }
}

fn begin(username: &str) -> String {
    let mut ctx = new_user_ctx(username, "POST", "/api/tx/begin", "");
    api_transaction::begin_transaction_controller(&mut ctx);
    text_field(&object(ctx.response.body_bytes()), "transaction_id").unwrap_or_default()
}

fn commit(username: &str, tx_id: &str) {
    let mut ctx = new_user_ctx(username, "POST", "/api/tx/commit", "");
    ctx.set_param("txId", tx_id);
    api_transaction::commit_transaction_controller(&mut ctx);
    expect_status(&ctx, STATUS_OK);
}

fn tx_write_note(username: &str, tx_id: &str, body: &str) -> RequestCtx {
    let mut ctx = new_user_ctx(
        username,
        "POST",
        &format!("/api/tx/{tx_id}/entity/notes"),
        body,
    );
    ctx.set_param("txId", tx_id);
    ctx.set_param("entity", "notes");
    api_transaction::write_transaction_controller(&mut ctx);
    ctx
}

fn tx_update_note(username: &str, tx_id: &str, id: &str, body: &str) -> RequestCtx {
    let mut ctx = new_user_ctx(
        username,
        "PUT",
        &format!("/api/tx/{tx_id}/entity/notes/{id}"),
        body,
    );
    ctx.set_param("txId", tx_id);
    ctx.set_param("entity", "notes");
    ctx.set_param("id", id);
    api_transaction::update_transaction_controller(&mut ctx);
    ctx
}

fn grant(username: &str, entity: &str, permissions: &[Permission]) {
    let mut perms = acl::new_permissions();
    for p in permissions {
        perms[*p as usize] = true;
    }
    let a = Acl {
        username: username.as_bytes().to_vec(),
        entity: entity.as_bytes().to_vec(),
        permissions: perms,
    };
    api::write_entity(acl::ACL_ENTITY.as_bytes(), &mut a.to_data_map());
}

fn setup_nested() -> crate::hook::Setup {
    let store = setup_ownership();

    grant(
        "carol",
        "notes",
        &[Permission::Create, Permission::OwningUpdate],
    );

    write(
        "tags",
        &format!(
            r#"{{"id":"t-alice","name":"alice","{}":"alice"}}"#,
            acl::USERNAME_FIELD
        ),
    );
    write(
        "tags",
        &format!(
            r#"{{"id":"t-bob","name":"bob","{}":"bob"}}"#,
            acl::USERNAME_FIELD
        ),
    );

    grant(
        "alice",
        "tags",
        &[Permission::Create, Permission::OwningUpdate],
    );
    grant("bob", "tags", &[]);
    grant("carol", "tags", &[Permission::Create, Permission::Update]);

    store
}

fn expect_status(ctx: &RequestCtx, expected: u16) {
    if status(ctx) != expected {
        panic!("expected {expected}, got {}: {}", status(ctx), body(ctx));
    }
}

fn assert_absent(entity: &str, id: &str) {
    if let Some(found) = api::read_entity_by_id(entity.as_bytes(), id.as_bytes()) {
        panic!("{entity}/{id} should not exist: {found:?}");
    }
}

fn assert_tag(id: &str, owner: &str, name: &str) {
    let Some(stored) = api::read_entity_by_id(b"tags", id.as_bytes()) else {
        panic!("tag {id} not found");
    };

    if text_field(&stored, acl::USERNAME_FIELD).as_deref() != Some(owner)
        || text_field(&stored, "name").as_deref() != Some(name)
    {
        panic!("unexpected tag {id}: {stored:?}");
    }
}

fn nested(entity: &str, id: &str, fields: &str) -> String {
    format!(r#"{{"@entity":"{entity}","id":"{id}"{fields}}}"#)
}

fn owned_by_field(owner: &str) -> String {
    format!(r#","{}":"{owner}""#, acl::USERNAME_FIELD)
}

#[test]
fn nested_document_needs_create_access_to_its_entity() {
    let _s = setup_nested();

    let ctx = create_notes_as(
        "bob",
        &format!(
            r#"{{"id":"n1","title":"n","tag":{}}}"#,
            nested("tags", "t-new", r#","name":"x""#)
        ),
    );
    expect_status(&ctx, STATUS_FORBIDDEN);
    if body(&ctx) != r#"{"error":"forbidden"}"# {
        panic!("unexpected body: {}", body(&ctx));
    }

    assert_absent("notes", "n1");
    assert_absent("tags", "t-new");
}

#[test]
fn nested_document_of_new_entity_type_needs_create_access() {
    let _s = setup_nested();

    let ctx = create_notes_as(
        "alice",
        r#"{"id":"n1","label":{"@entity":"labels","name":"l"}}"#,
    );
    expect_status(&ctx, STATUS_FORBIDDEN);

    assert_absent("notes", "n1");
    if api::entity_type_exists(b"labels") {
        panic!("the labels type should not exist");
    }
}

#[test]
fn nested_document_needs_update_access_to_existing_document() {
    let _s = setup_nested();

    let ctx = create_notes_as(
        "alice",
        &format!(
            r#"{{"id":"n1","tag":{}}}"#,
            nested("tags", "t-bob", r#","name":"changed""#)
        ),
    );
    expect_status(&ctx, STATUS_FORBIDDEN);

    assert_absent("notes", "n1");
    assert_tag("t-bob", "bob", "bob");
}

#[test]
fn nested_document_can_update_owned_document() {
    let _s = setup_nested();

    let ctx = create_notes_as(
        "alice",
        &format!(
            r#"{{"id":"n1","tag":{}}}"#,
            nested("tags", "t-alice", r#","name":"v2""#)
        ),
    );
    expect_status(&ctx, STATUS_OK);

    assert_tag("t-alice", "alice", "v2");
}

#[test]
fn server_sets_owner_of_new_nested_document() {
    let _s = setup_nested();

    let ctx = create_notes_as(
        "alice",
        &format!(
            r#"{{"id":"n1","tag":{}}}"#,
            nested(
                "tags",
                "t-new",
                &format!(r#","name":"x"{}"#, owned_by_field("bob"))
            )
        ),
    );
    expect_status(&ctx, STATUS_OK);

    assert_tag("t-new", "alice", "x");
}

#[test]
fn server_keeps_owner_of_existing_nested_document() {
    let _s = setup_nested();

    let ctx = create_notes_as(
        "carol",
        &format!(
            r#"{{"id":"n1","tag":{}}}"#,
            nested(
                "tags",
                "t-bob",
                &format!(r#","name":"v2"{}"#, owned_by_field("carol"))
            )
        ),
    );
    expect_status(&ctx, STATUS_OK);
    assert_tag("t-bob", "bob", "v2");

    let ctx = create_notes_as(
        "alice",
        &format!(
            r#"{{"id":"n2","tag":{}}}"#,
            nested(
                "tags",
                "t-alice",
                &format!(r#","name":"v3"{}"#, owned_by_field("bob"))
            )
        ),
    );
    expect_status(&ctx, STATUS_OK);
    assert_tag("t-alice", "alice", "v3");
}

#[test]
fn nested_documents_in_list_are_all_or_nothing() {
    let _s = setup_nested();

    let ctx = create_notes_as(
        "alice",
        &format!(
            r#"[{{"id":"n1","tag":{}}},{{"id":"n2","tag":{}}},{{"id":"n3","tag":{}}}]"#,
            nested("tags", "t-1", r#","name":"one""#),
            nested("tags", "t-2", r#","name":"two""#),
            nested("tags", "t-bob", r#","name":"three""#)
        ),
    );
    expect_status(&ctx, STATUS_FORBIDDEN);

    for id in ["n1", "n2", "n3"] {
        assert_absent("notes", id);
    }
    assert_absent("tags", "t-1");
    assert_absent("tags", "t-2");
    assert_tag("t-bob", "bob", "bob");
}

#[test]
fn nested_documents_deeper_levels_need_access() {
    let _s = setup_nested();

    let deep_refused = nested(
        "tags",
        "t-new",
        &format!(
            r#","name":"x","parent":{}"#,
            nested("tags", "t-bob", r#","name":"changed""#)
        ),
    );
    let ctx = create_notes_as("alice", &format!(r#"{{"id":"n1","tag":{deep_refused}}}"#));
    expect_status(&ctx, STATUS_FORBIDDEN);
    assert_absent("notes", "n1");
    assert_absent("tags", "t-new");
    assert_tag("t-bob", "bob", "bob");

    let deep_allowed = nested(
        "tags",
        "t-new",
        &format!(
            r#","name":"x","parent":{}"#,
            nested(
                "tags",
                "t-deep",
                &format!(r#","name":"d"{}"#, owned_by_field("bob"))
            )
        ),
    );
    let ctx = create_notes_as("alice", &format!(r#"{{"id":"n2","tag":{deep_allowed}}}"#));
    expect_status(&ctx, STATUS_OK);
    assert_tag("t-new", "alice", "x");
    assert_tag("t-deep", "alice", "d");
}

#[test]
fn nested_documents_in_put_follow_the_same_rules() {
    let _s = setup_nested();

    let id = create_note_as("alice", r#"{"title":"alice"}"#);

    let ctx = update_note_as(
        "alice",
        &id,
        &format!(
            r#"{{"title":"v2","tag":{}}}"#,
            nested("tags", "t-bob", r#","name":"changed""#)
        ),
    );
    expect_status(&ctx, STATUS_FORBIDDEN);
    assert_note(&id, "alice", "alice");
    assert_tag("t-bob", "bob", "bob");

    let ctx = update_notes_as(
        "alice",
        &format!(
            r#"[{{"id":"{id}","title":"v2","tag":{}}}]"#,
            nested("tags", "t-bob", r#","name":"changed""#)
        ),
    );
    expect_status(&ctx, STATUS_FORBIDDEN);
    assert_note(&id, "alice", "alice");
    assert_tag("t-bob", "bob", "bob");

    let ctx = update_note_as(
        "alice",
        &id,
        &format!(
            r#"{{"title":"v2","tag":{}}}"#,
            nested(
                "tags",
                "t-new",
                &format!(r#","name":"x"{}"#, owned_by_field("bob"))
            )
        ),
    );
    expect_status(&ctx, STATUS_OK);
    assert_note(&id, "alice", "v2");
    assert_tag("t-new", "alice", "x");

    let ctx = update_notes_as(
        "alice",
        &format!(
            r#"[{{"id":"{id}","title":"v3","tag":{}}}]"#,
            nested(
                "tags",
                "t-list",
                &format!(r#","name":"y"{}"#, owned_by_field("bob"))
            )
        ),
    );
    expect_status(&ctx, STATUS_OK);
    assert_note(&id, "alice", "v3");
    assert_tag("t-list", "alice", "y");
}

#[test]
fn bare_reference_needs_no_access_to_its_entity() {
    let _s = setup_nested();

    let ctx = create_notes_as(
        "bob",
        &format!(r#"{{"id":"n1","tag":{}}}"#, nested("tags", "t-alice", "")),
    );
    expect_status(&ctx, STATUS_OK);
    assert_tag("t-alice", "alice", "alice");
}

#[test]
fn nested_document_without_user_mode_keeps_the_owner_it_is_sent() {
    let _s = setup();

    let ctx = create(
        "notes",
        &format!(
            r#"{{"id":"n1","tag":{}}}"#,
            nested(
                "tags",
                "t-1",
                &format!(r#","name":"x"{}"#, owned_by_field("bob"))
            )
        ),
    );
    expect_status(&ctx, STATUS_OK);
    assert_tag("t-1", "bob", "x");

    let ctx = update_by_id_ctx(
        "notes",
        "n1",
        &format!(
            r#"{{"tag":{}}}"#,
            nested(
                "tags",
                "t-1",
                &format!(r#","name":"y"{}"#, owned_by_field("carol"))
            )
        ),
    );
    expect_status(&ctx, STATUS_OK);
    assert_tag("t-1", "carol", "y");
}

#[test]
fn import_keeps_owner_of_nested_documents() {
    let _s = setup_nested();

    let dump = format!(
        r#"{{"notes":[{{"id":"n1","title":"i"{},"tag":{}}}]}}"#,
        owned_by_field("bob"),
        nested(
            "tags",
            "t-import",
            &format!(r#","name":"z"{}"#, owned_by_field("bob"))
        )
    );
    let mut ctx = new_user_ctx(
        security::DEFAULT_ADMIN_USERNAME,
        "POST",
        "/api/import",
        &dump,
    );
    api_controller::import_controller(&mut ctx);
    expect_status(&ctx, STATUS_OK);

    assert_note("n1", "bob", "i");
    assert_tag("t-import", "bob", "z");
}

fn setup_nested_transaction() -> crate::hook::Setup {
    let s = setup_nested();
    write(
        "notes",
        &format!(
            r#"{{"id":"1","title":"alice","{}":"alice"}}"#,
            acl::USERNAME_FIELD
        ),
    );
    s
}

#[test]
fn transaction_nested_document_needs_access() {
    let _s = setup_nested_transaction();

    let tx_id = begin("alice");
    let bob_tx_id = begin("bob");

    let ctx = tx_write_note(
        "alice",
        &tx_id,
        &format!(
            r#"{{"id":"2","tag":{}}}"#,
            nested("tags", "t-bob", r#","name":"changed""#)
        ),
    );
    expect_status(&ctx, STATUS_FORBIDDEN);

    let ctx = tx_update_note(
        "alice",
        &tx_id,
        "1",
        &format!(
            r#"{{"title":"v2","tag":{}}}"#,
            nested("tags", "t-bob", r#","name":"changed""#)
        ),
    );
    expect_status(&ctx, STATUS_FORBIDDEN);

    let ctx = tx_write_note(
        "bob",
        &bob_tx_id,
        &format!(
            r#"{{"id":"3","tag":{}}}"#,
            nested("tags", "t-new", r#","name":"x""#)
        ),
    );
    expect_status(&ctx, STATUS_FORBIDDEN);

    commit("alice", &tx_id);
    commit("bob", &bob_tx_id);

    assert_absent("notes", "2");
    assert_absent("notes", "3");
    assert_absent("tags", "t-new");
    assert_note("1", "alice", "alice");
    assert_tag("t-bob", "bob", "bob");
}

#[test]
fn transaction_server_keeps_owner_of_nested_document() {
    let _s = setup_nested_transaction();

    let tx_id = begin("alice");

    let ctx = tx_write_note(
        "alice",
        &tx_id,
        &format!(
            r#"{{"id":"2","tag":{}}}"#,
            nested(
                "tags",
                "t-new",
                &format!(r#","name":"x"{}"#, owned_by_field("bob"))
            )
        ),
    );
    expect_status(&ctx, STATUS_OK);

    let ctx = tx_update_note(
        "alice",
        &tx_id,
        "1",
        &format!(
            r#"{{"tag":{}}}"#,
            nested(
                "tags",
                "t-alice",
                &format!(r#","name":"v2"{}"#, owned_by_field("bob"))
            )
        ),
    );
    expect_status(&ctx, STATUS_OK);

    commit("alice", &tx_id);

    assert_tag("t-new", "alice", "x");
    assert_tag("t-alice", "alice", "v2");
}

#[test]
fn transaction_update_keeps_owner_of_updated_document() {
    let _s = setup_nested_transaction();
    grant("dave", "notes", &[Permission::Update]);

    let tx_id = begin("dave");

    let ctx = tx_update_note("dave", &tx_id, "1", r#"{"title":"v2"}"#);
    expect_status(&ctx, STATUS_OK);

    commit("dave", &tx_id);

    assert_note("1", "alice", "v2");
}

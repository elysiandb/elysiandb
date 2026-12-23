use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use crate::acl;
use crate::api::{self, NULL_DOCUMENT_PANIC};
use crate::engine;
use crate::gocompat::json::{self, DecodeState, Kind, Map, RawMessage, Value};
use crate::gocompat::strconv;
use crate::hook;
use crate::httpd::{RequestCtx, STATUS_BAD_REQUEST, STATUS_INTERNAL_SERVER_ERROR, STATUS_OK};
use crate::kv;
use crate::log;
use crate::transport::http::observe;

use super::core_entity::reject_core_entity_references;
use super::create::purge_cache;
use super::export::{ACCOUNTS_NOT_IMPORTED_MESSAGE, account_entities};

pub const PARTIAL_IMPORT_MESSAGE: &str = "the import may be partial";
pub const PARTIAL_IMPORT_KEY: &str = "partialImport";

type Dump = BTreeMap<Vec<u8>, Vec<Option<Map>>>;

type RawDump = BTreeMap<Vec<u8>, Option<Vec<Option<Map>>>>;

fn decode_dump(body: &[u8]) -> Option<(Dump, Vec<Vec<u8>>)> {
    let mut raw: Option<RawDump> = None;
    if json::unmarshal(body, &mut raw).is_err() {
        return None;
    }

    let mut nulls = Vec::new();
    let dump = raw
        .unwrap_or_default()
        .into_iter()
        .map(|(entity, items)| {
            if items.is_none() {
                nulls.push(entity.clone());
            }
            (entity, items.unwrap_or_default())
        })
        .collect();

    Some((dump, nulls))
}

fn refused_entity_name(body: &[u8]) -> Option<String> {
    let mut d = DecodeState::new(body);
    if d.peek() != Kind::Object {
        return None;
    }

    let mut seen = BTreeSet::new();
    let mut refusal = None;
    let mut end = 0;
    let _ = d.object_members(|d, name| {
        let start = d.start();
        if refusal.is_none() {
            refusal = name_refusal(&body[end..start], name, &mut seen);
        }
        d.skip();
        end = d.start();
        Ok(())
    });

    refusal
}

fn name_refusal(member: &[u8], name: &[u8], seen: &mut BTreeSet<Vec<u8>>) -> Option<String> {
    if !is_unicode_text(member) {
        return Some(format!(
            "entity name {} is not valid Unicode, nothing was imported",
            strconv::quote(name)
        ));
    }

    if name.is_empty() {
        return Some("an entity name is empty, nothing was imported".to_string());
    }

    if !seen.insert(name.to_vec()) {
        return Some(format!(
            "entity {} appears more than once in the dump, nothing was imported",
            strconv::quote(name)
        ));
    }

    None
}

fn is_unicode_text(member: &[u8]) -> bool {
    let Ok(mut rest) = std::str::from_utf8(member) else {
        return false;
    };

    let mut after_high = false;
    while let Some(backslash) = rest.find('\\') {
        if after_high && backslash != 0 {
            return false;
        }

        let escape = &rest[backslash + 1..];
        let unit = escape
            .strip_prefix('u')
            .and_then(|hex| hex.get(..4))
            .and_then(|hex| u16::from_str_radix(hex, 16).ok());
        match unit {
            Some(0xD800..=0xDBFF) if !after_high => after_high = true,
            Some(0xDC00..=0xDFFF) if after_high => after_high = false,
            Some(0xD800..=0xDFFF) => return false,
            _ if after_high => return false,
            _ => {}
        }
        rest = &escape[if unit.is_some() { 5 } else { 1 }..];
    }

    !after_high
}

pub fn import_controller(ctx: &mut RequestCtx) {
    ctx.response.header.set("Content-Type", "application/json");

    let Some((mut dump, nulls)) = decode_dump(ctx.post_body()) else {
        ctx.set_status_code(STATUS_BAD_REQUEST);
        ctx.set_body(br#"{"error":"invalid JSON dump"}"#);
        return;
    };

    if let Some(refusal) = refused_entity_name(ctx.post_body()) {
        send_import_response(
            ctx,
            STATUS_BAD_REQUEST,
            vec![("error", json_text(&refusal))],
            &[],
        );
        return;
    }

    if let Some(entity) = nulls.iter().find(|entity| is_importable(entity)) {
        let refusal = format!(
            "entity {} is null: send [] to empty it, nothing was imported",
            strconv::quote(entity)
        );
        send_import_response(
            ctx,
            STATUS_BAD_REQUEST,
            vec![("error", json_text(&refusal))],
            &[],
        );
        return;
    }

    let ignored = remove_account_entities(&mut dump);
    remove_internal_entities(&mut dump);

    let empty = Map::new();
    for items in dump.values() {
        for item in items {
            if reject_core_entity_references(ctx, item.as_ref().unwrap_or(&empty)) {
                return;
            }
        }
    }

    let mut rejected = engine::validate_import(&dump);
    rejected.extend(api::import_reference_rejections(&dump));
    rejected.extend(api::import_listing_rejections(&dump));
    if !rejected.is_empty() {
        send_import_response(
            ctx,
            STATUS_BAD_REQUEST,
            vec![
                (
                    "error",
                    json_text(&"invalid documents, nothing was imported".to_string()),
                ),
                ("rejected", json_text(&rejected)),
            ],
            &ignored,
        );
        return;
    }

    if dump.values().any(|items| items.iter().any(Option::is_none)) {
        observe::set_error(ctx, &NULL_DOCUMENT_PANIC);
        send_import_response(
            ctx,
            STATUS_BAD_REQUEST,
            vec![("error", json_text(&NULL_DOCUMENT_PANIC.to_string()))],
            &ignored,
        );
        return;
    }

    let start = Instant::now();
    let listed = api::ListedIds::of(&dump);
    let Some((rejected, may_be_partial, kept)) = api::try_import_listed(&mut dump, &listed) else {
        ctx.set_status_code(STATUS_INTERNAL_SERVER_ERROR);
        return;
    };
    if may_be_partial {
        ctx.set_user_value(PARTIAL_IMPORT_KEY, true);
    }
    for entity in dump.keys() {
        purge_cache::<Vec<u8>>(entity, &[]);
    }

    let _ = acl::init_acl();

    if !rejected.is_empty() {
        observe::set_error(
            ctx,
            &format!("{} documents could not be imported", rejected.len()),
        );
        observe::audit(
            ctx,
            "import done",
            kv![
                "entity_types" => dump.len(),
                "entities" => count_documents(&dump) - rejected.len(),
                "rejected" => rejected.len(),
                "duration_ms" => log::since(start),
            ],
        );
        let mut response = vec![
            (
                "error",
                json_text(&"some documents could not be imported".to_string()),
            ),
            ("rejected", json_text(&rejected)),
        ];
        if may_be_partial {
            response.push(("warning", json_text(&PARTIAL_IMPORT_MESSAGE.to_string())));
        }
        report_kept_copies(&mut response, &kept);
        send_import_response(ctx, STATUS_INTERNAL_SERVER_ERROR, response, &ignored);
        return;
    }

    observe::audit(
        ctx,
        "import done",
        kv![
            "entity_types" => dump.len(),
            "entities" => count_documents(&dump),
            "rejected" => 0i64,
            "duration_ms" => log::since(start),
        ],
    );
    let mut response = vec![("status", json_text(&"import completed".to_string()))];
    report_kept_copies(&mut response, &kept);
    send_import_response(ctx, STATUS_OK, response, &ignored);
}

fn report_kept_copies(response: &mut Vec<(&str, RawMessage)>, kept: &api::KeptCopies) {
    if kept.total() == 0 {
        return;
    }

    response.push((
        "kept_copies",
        json_text(&Value::Array(kept.entries().to_vec())),
    ));
    response.push((
        "kept_copies_total",
        json_text(&Value::Int(kept.total() as i64)),
    ));
}

fn json_text<T: json::Encode + ?Sized>(v: &T) -> RawMessage {
    RawMessage::new(json::marshal(v).unwrap_or_default())
}

fn count_documents(dump: &Dump) -> usize {
    dump.values().map(Vec::len).sum()
}

fn remove_account_entities(dump: &mut Dump) -> Vec<Vec<u8>> {
    let mut ignored = Vec::new();
    for entity in account_entities() {
        if dump.remove(entity.as_bytes()).is_some() {
            ignored.push(entity.as_bytes().to_vec());
        }
    }

    ignored
}

fn remove_internal_entities(dump: &mut Dump) {
    dump.retain(|entity, _| is_importable(entity));
}

fn is_importable(entity: &[u8]) -> bool {
    !engine::is_core_entity_type(entity) || entity == hook::HOOK_ENTITY.as_bytes()
}

fn send_import_response(
    ctx: &mut RequestCtx,
    status: u16,
    response: Vec<(&str, RawMessage)>,
    ignored: &[Vec<u8>],
) {
    let mut response: BTreeMap<String, RawMessage> = response
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
    if !ignored.is_empty() {
        response.insert("ignored".to_string(), json_text(ignored));
        response.insert(
            "message".to_string(),
            json_text(&ACCOUNTS_NOT_IMPORTED_MESSAGE.to_string()),
        );
    }

    let body = json::marshal(&response).unwrap_or_default();
    ctx.set_status_code(status);
    ctx.set_body(body);
}

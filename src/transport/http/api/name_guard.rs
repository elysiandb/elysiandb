use std::sync::Arc;

use crate::api;
use crate::httpd::{Handler, RequestCtx, STATUS_BAD_REQUEST};
use crate::storage;

const INVALID_ENTITY_NAME_BODY: &str = r#"{"error":"invalid entity name: it must be valid UTF-8"}"#;
const INVALID_KEY_BODY: &str = r#"{"error":"invalid key: it must be valid UTF-8"}"#;

pub fn reject_invalid_entity_name(next: Handler) -> Handler {
    reject_invalid_name(next, "entity", INVALID_ENTITY_NAME_BODY, |_| true)
}

pub fn reject_new_invalid_entity_name(next: Handler) -> Handler {
    reject_invalid_name(next, "entity", INVALID_ENTITY_NAME_BODY, |entity| {
        !api::entity_type_exists(entity) && api::count_entities(entity) == 0
    })
}

pub fn reject_new_invalid_key(next: Handler) -> Handler {
    reject_invalid_name(next, "key", INVALID_KEY_BODY, |key| {
        storage::engine().is_some_and(|e| e.kv_get(key).is_none())
    })
}

fn reject_invalid_name(
    next: Handler,
    param: &'static str,
    body: &'static str,
    refused: fn(&[u8]) -> bool,
) -> Handler {
    Arc::new(move |ctx: &mut RequestCtx| {
        let name = ctx.param(param);
        if std::str::from_utf8(name).is_err() && refused(name) {
            ctx.response.header.set("Content-Type", "application/json");
            ctx.set_status_code(STATUS_BAD_REQUEST);
            ctx.set_body_string(body);
            return;
        }

        next(ctx);
    })
}

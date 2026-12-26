use crate::acl;
use crate::api::{self, ByteFields, encode_document};
use crate::cache;
use crate::globals;
use crate::gocompat::json::{self, Map, Value};
use crate::httpd::{RequestCtx, STATUS_BAD_REQUEST, STATUS_FORBIDDEN, STATUS_OK};
use crate::schema::{self, ValidationError};
use crate::security;
use crate::uuid;

use super::core_entity::{references_core_entity, send_core_entity_forbidden};
use super::guard::write_allowed;
use super::response::cache_enabled;

fn strict_schema() -> bool {
    globals::config().is_some_and(|cfg| cfg.api.schema.strict)
}

pub fn create_controller(ctx: &mut RequestCtx) {
    let entity = ctx.param("entity").to_vec();
    let decoded = json::unmarshal_value(ctx.post_body());
    let nested_types = nested_types_of(&decoded);
    if references_core_entity(&nested_types) {
        send_core_entity_forbidden(ctx);
        return;
    }

    if strict_schema()
        && schema::is_manual_schema(&entity, None)
        && let Ok(tmp) = &decoded
    {
        if let Value::Object(obj) = tmp {
            let errs = schema::validate_entity(&entity, obj, None);
            if !errs.is_empty() {
                send_validation_errors(ctx, &errs);

                return;
            }
        }

        if let Value::Array(arr) = tmp {
            for it in arr {
                if let Value::Object(obj) = it {
                    let errs = schema::validate_entity(&entity, obj, None);
                    if !errs.is_empty() {
                        send_validation_errors(ctx, &errs);

                        return;
                    }
                }
            }
        }
    }

    match payload_of(decoded) {
        Some(Payload::Single(data)) => create_one(ctx, &entity, data),
        Some(Payload::List(list)) => create_many(ctx, &entity, list),
        None => {
            ctx.set_status_code(STATUS_BAD_REQUEST);
            ctx.set_body_string("Invalid JSON");
            return;
        }
    }

    finalize_create(&entity, &nested_types);
}

enum Payload {
    Single(Map),
    List(Vec<Map>),
}

fn payload_of(decoded: Result<Value, json::Error>) -> Option<Payload> {
    let mut value = decoded.ok()?;
    match &mut value {
        Value::Object(obj) if !obj.is_empty() => Some(Payload::Single(std::mem::take(obj))),
        Value::Array(items) if !items.is_empty() => objects_of(items).map(Payload::List),
        _ => None,
    }
}

fn objects_of(items: &mut [Value]) -> Option<Vec<Map>> {
    let mut list = Vec::with_capacity(items.len());
    for item in items {
        let Value::Object(obj) = item else {
            return None;
        };
        list.push(std::mem::take(obj));
    }

    Some(list)
}

pub(crate) fn send_validation_errors(ctx: &mut RequestCtx, errs: &[ValidationError]) {
    let b = json::marshal(errs).unwrap_or_default();
    ctx.set_status_code(STATUS_BAD_REQUEST);
    ctx.response.header.set("Content-Type", "application/json");
    ctx.set_body(b);
}

fn owner_fields(username: &[u8]) -> ByteFields {
    if security::user_authentication_is_enabled() {
        return ByteFields::new().with(acl::USERNAME_FIELD, username);
    }

    ByteFields::new()
}

pub(crate) fn owner(username: &[u8]) -> Option<&[u8]> {
    security::user_authentication_is_enabled().then_some(username)
}

fn ensure_id(data: &mut Map) {
    let has_id = matches!(data.get("id"), Some(Value::String(id)) if !id.is_empty());
    if !has_id {
        data.insert("id".to_string(), Value::String(uuid::new_v7()));
    }
}

fn create_one(ctx: &mut RequestCtx, entity: &[u8], mut data: Map) {
    let username = security::get_current_username(ctx);
    let allowed = acl::can_write_entity(&username, entity, &data)
        .and_then(|allowed| Ok(allowed && acl::can_write_nested_entities(&username, &data)?));
    if !write_allowed(ctx, allowed, send_forbidden) {
        return;
    }

    ensure_id(&mut data);

    let fields = owner_fields(&username);

    let errors = api::write_entity_bytes_as(entity, &mut data, &fields, owner(&username));
    if !errors.is_empty() {
        let response = json::marshal(&errors).unwrap_or_default();
        ctx.response.header.set("Content-Type", "application/json");
        ctx.set_status_code(STATUS_BAD_REQUEST);
        ctx.set_body(response);
        return;
    }

    let response = encode_document(&data, &fields).unwrap_or_default();
    ctx.response.header.set("Content-Type", "application/json");
    ctx.set_status_code(STATUS_OK);
    ctx.set_body(response);
}

fn create_many(ctx: &mut RequestCtx, entity: &[u8], mut list: Vec<Map>) {
    let username = security::get_current_username(ctx);
    let allowed = acl::can_write_list_of_entities(&username, entity, &list).and_then(|allowed| {
        Ok(allowed && acl::can_write_nested_entities_of_list(&username, &list)?)
    });
    if !write_allowed(ctx, allowed, send_forbidden) {
        return;
    }

    let fields = owner_fields(&username);
    for item in list.iter_mut() {
        ensure_id(item);
        fields.apply(item);
    }

    let validation_errors =
        api::write_list_of_entities_bytes_as(entity, &mut list, &fields, owner(&username));

    if has_validation_errors(&validation_errors) {
        send_list_validation_errors(ctx, &validation_errors);

        return;
    }

    let mut response = vec![b'['];
    for (i, item) in list.iter().enumerate() {
        if i > 0 {
            response.push(b',');
        }
        response.extend_from_slice(&encode_document(item, &fields).unwrap_or_default());
    }
    response.push(b']');
    ctx.response.header.set("Content-Type", "application/json");
    ctx.set_status_code(STATUS_OK);
    ctx.set_body(response);
}

fn has_validation_errors(validation_errors: &[Vec<ValidationError>]) -> bool {
    validation_errors.iter().any(|errs| !errs.is_empty())
}

fn send_list_validation_errors(ctx: &mut RequestCtx, validation_errors: &[Vec<ValidationError>]) {
    let response = json::marshal(validation_errors).unwrap_or_default();
    ctx.response.header.set("Content-Type", "application/json");
    ctx.set_status_code(STATUS_BAD_REQUEST);
    ctx.set_body(response);
}

pub(crate) fn nested_types_of(decoded: &Result<Value, json::Error>) -> Vec<Vec<u8>> {
    decoded
        .as_ref()
        .map(api::nested_entity_types)
        .unwrap_or_default()
}

pub(crate) fn purge_cache<E: AsRef<[u8]>>(entity: &[u8], nested_types: &[E]) {
    if !cache_enabled() {
        return;
    }

    let Some(store) = cache::cache_store() else {
        return;
    };

    store.purge(entity);
    for nested in nested_types {
        store.purge(nested.as_ref());
    }
}

pub(crate) fn send_forbidden(ctx: &mut RequestCtx) {
    ctx.response.header.set("Content-Type", "application/json");
    ctx.set_status_code(STATUS_FORBIDDEN);
    ctx.set_body_string(r#"{"error":"forbidden"}"#);
}

fn finalize_create(entity: &[u8], nested_types: &[Vec<u8>]) {
    purge_cache(entity, nested_types);

    let _ = acl::init_acl();
}

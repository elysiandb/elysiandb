use crate::acl::{self, ReadMode};
use crate::api::{self, GuardError};
use crate::ariane::Unreadable;
use crate::cache;
use crate::engine;
use crate::gocompat::json::{self, Map};
use crate::hook;
use crate::httpd::{
    RequestCtx, STATUS_FORBIDDEN, STATUS_INTERNAL_SERVER_ERROR, STATUS_NOT_FOUND, STATUS_OK,
};
use crate::security;
use crate::transport::http::observe;

use super::guard::{admission_refused, guard_stopped, request_guard, send_guard_error};
use super::list::{
    entity_has_hooks, entity_has_post_read_hooks, hook_entity, hook_request, hooks_enabled,
};
use super::pre_read::{marshal_document, marshal_map, release_document};
use super::response::cache_enabled;

pub fn get_by_id_controller(ctx: &mut RequestCtx) {
    let entity = ctx.param("entity").to_vec();
    let id = ctx.param("id").to_vec();
    let username = security::get_current_username(ctx);
    let fields_param = ctx.query_args().peek("fields").to_vec();
    let fields = api::parse_fields_param(&fields_param);
    let includes_param = ctx.query_args().peek("includes").to_vec();

    let cacheable = cache_enabled()
        && !entity_has_hooks(&entity)
        && fields.is_empty()
        && includes_param.is_empty();

    if cacheable
        && let Some(store) = cache::cache_store()
        && let Some(v) = store.get_by_id(&entity, &id)
        && can_read_cached_entity(&username, &entity, &v)
    {
        ctx.response.header.set("Content-Type", "application/json");
        ctx.response.header.set("X-Elysian-Cache", "HIT");
        ctx.set_status_code(STATUS_OK);
        ctx.set_body(&v[..]);
        return;
    }

    let stamp = if cacheable {
        cache::stamp(&[entity.as_slice()])
    } else {
        cache::Stamp::default()
    };

    let (doc, stored) = match api::find_document(&entity, &id) {
        Ok(Some(found)) => found,
        Ok(None) => return not_found(ctx),
        Err(_) => return unreadable(ctx, &username, &entity),
    };

    let post_read = hooks_enabled() && entity_has_post_read_hooks(&entity);
    let plain = !post_read && fields.is_empty() && includes_param.is_empty();
    let mode = plain.then(|| acl::read_mode_for(&username, &entity));
    let as_stored =
        matches!(mode, Some(Ok(ReadMode::ReadAll))) && json::is_canonical_object(&stored);

    let response = if as_stored {
        Ok(stored.to_vec())
    } else {
        let mut data = match api::decode_bytes(&doc, &stored) {
            Ok(Some(data)) => data,
            Ok(None) => return not_found(ctx),
            Err(_) => return unreadable(ctx, &username, &entity),
        };

        match may_read(mode, &username, &entity, &data) {
            Ok(true) => {}
            Ok(false) => return deny(ctx),
            Err(_) => return send_guard_error(ctx, GuardError::Unreadable),
        }

        if !includes_param.is_empty() {
            let mut list = vec![data];
            if let Err(err) = api::read_includes(&mut list, &includes_param) {
                return send_guard_error(ctx, err);
            }
            data = list.pop().unwrap_or_default();
        }

        if !fields.is_empty() {
            data = engine::filter_fields(&data, &fields);
        }

        if post_read {
            if admission_refused(ctx) {
                return;
            }
            let guard = request_guard(ctx);
            let doc = hook_request(&username).with_guard(guard.clone()).post_read(
                hook_entity(&entity).unwrap_or_default(),
                &hook::document_from_json(&data),
            );
            if guard_stopped(ctx, &guard) {
                release_document(&doc);
                return;
            }

            let response = marshal_document(&doc);
            release_document(&doc);
            response
        } else {
            marshal_map(&data)
        }
    };

    let response = match response {
        Ok(response) => response,
        Err(err) => {
            observe::set_error(ctx, &err);
            ctx.set_status_code(STATUS_INTERNAL_SERVER_ERROR);
            ctx.response.header.set("X-Elysian-Cache", "MISS");
            ctx.set_body_string("Error processing request");
            return;
        }
    };

    if cacheable && let Some(store) = cache::cache_store() {
        store.set_by_id_with_stamp(&entity, &id, response.clone(), &stamp);
    }

    ctx.response.header.set("Content-Type", "application/json");
    ctx.response.header.set("X-Elysian-Cache", "MISS");
    ctx.set_status_code(STATUS_OK);
    ctx.set_body(response);
}

fn may_read(
    mode: Option<Result<ReadMode, Unreadable>>,
    username: &[u8],
    entity: &[u8],
    data: &Map,
) -> Result<bool, Unreadable> {
    let Some(mode) = mode else {
        return acl::can_read_entity(username, entity, data);
    };

    Ok(match mode? {
        ReadMode::ReadAll => true,
        ReadMode::ReadOwned => acl::owned_by(data, username),
        ReadMode::ReadNone => false,
    })
}

fn not_found(ctx: &mut RequestCtx) {
    ctx.set_status_code(STATUS_NOT_FOUND);
    ctx.response.header.set("X-Elysian-Cache", "MISS");
    ctx.set_body_string("Entity not found");
}

fn unreadable(ctx: &mut RequestCtx, username: &[u8], entity: &[u8]) {
    match acl::read_mode_for(username, entity) {
        Ok(ReadMode::ReadNone) => deny(ctx),
        _ => send_guard_error(ctx, GuardError::Unreadable),
    }
}

fn deny(ctx: &mut RequestCtx) {
    ctx.set_status_code(STATUS_FORBIDDEN);
    ctx.response.header.set("X-Elysian-Cache", "MISS");
    ctx.set_body_string("Access denied");
}

fn can_read_cached_entity(username: &[u8], entity: &[u8], cached: &[u8]) -> bool {
    if !security::user_authentication_is_enabled() {
        return true;
    }

    let mut data: Option<Map> = None;
    if json::unmarshal(cached, &mut data).is_err() {
        return false;
    }

    acl::can_read_entity(username, entity, &data.unwrap_or_default()).unwrap_or(false)
}

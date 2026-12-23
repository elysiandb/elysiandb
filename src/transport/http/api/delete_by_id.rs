use crate::acl;
use crate::api;
use crate::cache;
use crate::engine;
use crate::httpd::{RequestCtx, STATUS_FORBIDDEN, STATUS_NO_CONTENT, STATUS_NOT_FOUND};
use crate::security;

use super::guard::write_allowed;
use super::response::cache_enabled;

pub fn delete_by_id_controller(ctx: &mut RequestCtx) {
    let entity = ctx.param("entity").to_vec();
    let id = ctx.param("id").to_vec();

    let username = security::get_current_username(ctx);
    let allowed = match api::read_document(&entity, &id) {
        Ok(Some(data)) => acl::can_delete_entity(&username, &entity, &data),
        Ok(None) => {
            ctx.set_status_code(STATUS_NOT_FOUND);
            return;
        }
        Err(document) => acl::can_delete_unreadable(&username, &entity, document),
    };

    if !write_allowed(ctx, allowed, |ctx| ctx.set_status_code(STATUS_FORBIDDEN)) {
        return;
    }

    engine::delete_entity_by_id(&entity, &id);

    ctx.set_status_code(STATUS_NO_CONTENT);

    if cache_enabled()
        && let Some(store) = cache::cache_store()
    {
        store.purge(&entity);
    }
}

use crate::acl;
use crate::engine;
use crate::httpd::{RequestCtx, STATUS_FORBIDDEN};
use crate::security;

pub fn exists_controller(ctx: &mut RequestCtx) {
    let entity = ctx.param("entity").to_vec();
    let id = ctx.param("id").to_vec();

    if let Some(data) = engine::read_entity_by_id(&entity, &id) {
        let username = security::get_current_username(ctx);
        if !acl::can_read_entity(&username, &entity, &data) {
            ctx.set_status_code(STATUS_FORBIDDEN);
            ctx.set_body_string("Access denied");
            return;
        }
    }

    ctx.response.header.set("Content-Type", "application/json");

    let exists = engine::entity_exists(&entity, &id);
    let mut response: &[u8] = br#"{"exists": false}"#;
    if exists {
        response = br#"{"exists": true}"#;
    }

    ctx.set_body(response);
}

use crate::acl::{self, ReadMode};
use crate::api::{self, guard::GuardError};
use crate::httpd::{RequestCtx, STATUS_FORBIDDEN};
use crate::security;

use super::guard::send_guard_error;

pub fn exists_controller(ctx: &mut RequestCtx) {
    let entity = ctx.param("entity").to_vec();
    let id = ctx.param("id").to_vec();
    let username = security::get_current_username(ctx);

    let exists = match api::read_document(&entity, &id) {
        Ok(Some(data)) => match acl::can_read_entity(&username, &entity, &data) {
            Ok(true) => true,
            Ok(false) => return deny(ctx),
            Err(_) => return send_guard_error(ctx, GuardError::Unreadable),
        },
        Ok(None) => false,
        Err(_) => match acl::read_mode_for(&username, &entity) {
            Ok(ReadMode::ReadAll) => true,
            Ok(ReadMode::ReadNone) => return deny(ctx),
            Ok(ReadMode::ReadOwned) | Err(_) => {
                return send_guard_error(ctx, GuardError::Unreadable);
            }
        },
    };

    ctx.response.header.set("Content-Type", "application/json");

    let mut response: &[u8] = br#"{"exists": false}"#;
    if exists {
        response = br#"{"exists": true}"#;
    }

    ctx.set_body(response);
}

fn deny(ctx: &mut RequestCtx) {
    ctx.set_status_code(STATUS_FORBIDDEN);
    ctx.set_body_string("Access denied");
}

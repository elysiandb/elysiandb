use crate::acl::{self, ReadMode};
use crate::api::{self, GuardError, ListQuery};
use crate::httpd::{RequestCtx, STATUS_OK};
use crate::security;

use super::guard::send_guard_error;
use super::response::count_planned;

pub fn count_controller(ctx: &mut RequestCtx) {
    let entity = ctx.param("entity").to_vec();
    ctx.response.header.set("Content-Type", "application/json");

    let username = security::get_current_username(ctx);

    let Ok(mode) = acl::read_mode_for(&username, &entity) else {
        return send_guard_error(ctx, GuardError::Unreadable);
    };

    let count = match mode {
        ReadMode::ReadAll => api::count_entities(&entity),
        ReadMode::ReadNone => 0,
        ReadMode::ReadOwned => {
            let res = api::plan(ListQuery {
                entity: &entity,
                ..ListQuery::default()
            });
            match count_planned(&res, true, mode, &username) {
                Ok(count) => count,
                Err(err) => return send_guard_error(ctx, err),
            }
        }
    };

    ctx.set_status_code(STATUS_OK);
    ctx.set_body(format!(r#"{{"count":{count}}}"#));
}

use crate::httpd::{RequestCtx, STATUS_FORBIDDEN, STATUS_NOT_FOUND, STATUS_OK};
use crate::kv;
use crate::security::{self, SecurityError};
use crate::transport::http::observe;

use super::change_user_role::user_error_status;
use super::response::write_error;
use super::selected_account::unclaimed_name;

pub fn delete_user_by_username_controller(ctx: &mut RequestCtx) {
    ctx.response.header.set("Content-Type", "application/json");
    let username = ctx.param("user_name").to_vec();

    if !matches!(
        security::current_user_can_manage_user(ctx, &username),
        Ok(true)
    ) {
        ctx.set_status_code(STATUS_FORBIDDEN);
        return;
    }

    let held = match security::delete_selected_user(&username, unclaimed_name(ctx).as_deref()) {
        Ok(held) => held,
        Err(err) => {
            write_error(ctx, user_error_status(&err), &err);
            return;
        }
    };

    if !held {
        let missing = SecurityError::UserNotFound(username);
        write_error(ctx, STATUS_NOT_FOUND, &missing);
        return;
    }

    observe::audit(ctx, "user deleted", kv!["user" => username]);
    ctx.set_status_code(STATUS_OK);
}

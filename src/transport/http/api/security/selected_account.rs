use std::sync::Arc;

use crate::engine;
use crate::httpd::{Handler, RequestCtx, STATUS_CONFLICT};
use crate::security::{self, SecurityError, USER_ENTITY};

use super::response::write_error;

const ACCOUNT_NAME_PARAM: &str = "user_name";
const UNCLAIMED_NAME: &str = "unclaimed_user_name";

pub fn selected_account(next: Handler) -> Handler {
    Arc::new(move |ctx: &mut RequestCtx| {
        let received = ctx.param(ACCOUNT_NAME_PARAM).to_vec();
        if let Some(name) = security::decoded_account_name(&received) {
            if engine::entity_exists(USER_ENTITY.as_bytes(), &received) {
                ctx.response.header.set("Content-Type", "application/json");
                write_error(
                    ctx,
                    STATUS_CONFLICT,
                    &SecurityError::AmbiguousName(received),
                );
                return;
            }

            ctx.set_user_value(ACCOUNT_NAME_PARAM, name);
            ctx.set_user_value(UNCLAIMED_NAME, received);
        }

        next(ctx);
    })
}

pub(crate) fn unclaimed_name(ctx: &RequestCtx) -> Option<Vec<u8>> {
    ctx.user_value::<Vec<u8>>(UNCLAIMED_NAME).cloned()
}

use crate::httpd::{RequestCtx, STATUS_INTERNAL_SERVER_ERROR, STATUS_OK};
use crate::security;
use crate::transaction;
use crate::transport::http::observe;

pub fn begin_transaction_controller(ctx: &mut RequestCtx) {
    ctx.response.header.set("Content-Type", "application/json");
    let tx = match transaction::begin_transaction(&security::actor(ctx)) {
        Ok(tx) => tx,
        Err(err) => {
            observe::set_error(ctx, &err);
            ctx.set_status_code(STATUS_INTERNAL_SERVER_ERROR);
            ctx.set_body_string(r#"{"error":"internal server error"}"#);

            return;
        }
    };
    ctx.response
        .set_body_string(format!(r#"{{"transaction_id":"{}"}}"#, tx.id));
    ctx.set_status_code(STATUS_OK);
}

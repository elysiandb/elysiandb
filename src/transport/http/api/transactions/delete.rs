use crate::acl;
use crate::api;
use crate::httpd::{RequestCtx, STATUS_BAD_REQUEST, STATUS_OK};
use crate::security;
use crate::transaction::{self, TxOperation};

use super::super::create::send_forbidden;
use super::super::guard::write_allowed;
use super::{error_body, tx_id};

pub fn delete_transaction_controller(ctx: &mut RequestCtx) {
    ctx.response.header.set("Content-Type", "application/json");

    let tx_id = tx_id(ctx);
    let entity = ctx.param("entity").to_vec();
    let id = ctx.param("id").to_vec();

    let username = security::get_current_username(ctx);
    let allowed = match api::read_document(&entity, &id) {
        Ok(existing) => acl::can_delete_entity(&username, &entity, &existing.unwrap_or_default()),
        Err(document) => acl::can_delete_unreadable(&username, &entity, document),
    };
    if !write_allowed(ctx, allowed, send_forbidden) {
        return;
    }

    let op = TxOperation {
        kind: "delete".to_string(),
        entity,
        id,
        ..TxOperation::default()
    };

    if let Err(err) = transaction::add_operation(&tx_id, &security::actor(ctx), op) {
        ctx.set_status_code(STATUS_BAD_REQUEST);
        ctx.set_body(error_body(&err));

        return;
    }

    ctx.set_status_code(STATUS_OK);
}

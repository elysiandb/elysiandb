use std::time::Instant;

use crate::api::{self, MigrationError};
use crate::engine;
use crate::gocompat::json::append_string;
use crate::httpd::{
    RequestCtx, STATUS_BAD_REQUEST, STATUS_INTERNAL_SERVER_ERROR, STATUS_NOT_FOUND, STATUS_OK,
};
use crate::kv;
use crate::log;
use crate::security;
use crate::transport::http::observe;

use super::core_entity::send_core_entity_forbidden;
use super::create::{owner, send_validation_errors};

fn quoted_entity_message(prefix: &[u8], entity: &[u8], suffix: &[u8]) -> Vec<u8> {
    let mut body = prefix.to_vec();
    body.extend_from_slice(entity);
    body.extend_from_slice(suffix);
    body
}

fn send_failure(ctx: &mut RequestCtx, err: &MigrationError) {
    match err {
        MigrationError::CoreTarget => {
            observe::set_error(ctx, err);
            send_core_entity_forbidden(ctx);
        }
        MigrationError::Schema(errors) => send_validation_errors(ctx, errors),
        _ => {
            let status = if *err == MigrationError::Failed {
                STATUS_INTERNAL_SERVER_ERROR
            } else {
                STATUS_BAD_REQUEST
            };
            let mut body = br#"{"error" : "#.to_vec();
            append_string(
                &mut body,
                format!("Migration failed: {err}").as_bytes(),
                false,
            );
            body.push(b'}');
            ctx.set_status_code(status);
            ctx.set_body(body);
        }
    }
}

pub fn migrate_controller(ctx: &mut RequestCtx) {
    ctx.response.header.set("Content-Type", "application/json");

    let entity = ctx.param("entity").to_vec();

    if !engine::entity_type_exists(&entity) {
        ctx.set_status_code(STATUS_NOT_FOUND);
        ctx.set_body(quoted_entity_message(
            br#"{"error" : "Entity '"#,
            &entity,
            br#"' does not exist."}"#,
        ));

        return;
    }

    let migration_queries = api::parse_migration_query(ctx.post_body(), &entity);

    if migration_queries.is_empty() {
        ctx.set_status_code(STATUS_BAD_REQUEST);
        ctx.set_body_string(
            r#"{"error" : "No valid migration queries found in the request body."}"#,
        );
        return;
    }

    let start = Instant::now();
    let username = security::get_current_username(ctx);
    let (updated, result) = api::execute_migrations_as(&migration_queries, owner(&username));
    if let Err(err) = result {
        observe::audit(
            ctx,
            "migration failed",
            kv!["entity" => entity.as_slice(), "updated" => updated, "err" => log::display(&err)],
        );
        if let MigrationError::NotAnObject(cause) = &err {
            std::panic::panic_any(cause.to_string());
        }

        send_failure(ctx, &err);
        return;
    }

    observe::audit(
        ctx,
        "migration done",
        kv![
            "entity" => entity.as_slice(),
            "queries" => migration_queries.len(),
            "updated" => updated,
            "duration_ms" => log::since(start),
        ],
    );
    ctx.set_status_code(STATUS_OK);
    ctx.set_body(quoted_entity_message(
        br#"{"message" : "Entity '"#,
        &entity,
        br#"' migrated successfully."}"#,
    ));
}

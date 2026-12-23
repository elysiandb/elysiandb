use crate::acl;
use crate::engine;
use crate::gocompat::errors::{self, BoxError};
use crate::httpd::{RequestCtx, STATUS_BAD_REQUEST, STATUS_OK};
use crate::kv;
use crate::transport::http::observe;

use super::put_schema::{
    SchemaPayloadError, encode_storable, refuse_too_deep, report_unsaved, schema_fields,
};

fn refuse_type(ctx: &mut RequestCtx, err: &BoxError) {
    ctx.set_status_code(STATUS_BAD_REQUEST);
    ctx.set_body(errors::message_bytes(err.as_ref()));
}

pub fn create_type_controller(ctx: &mut RequestCtx) {
    let entity = ctx.param("entity").to_vec();
    if let Err(err) = engine::check_new_entity_type(&entity) {
        refuse_type(ctx, &err);

        return;
    }

    let fields_raw = match schema_fields(ctx.post_body()) {
        Ok(fields) => fields,
        Err(SchemaPayloadError::InvalidJson) => {
            ctx.set_status_code(STATUS_BAD_REQUEST);
            ctx.set_body_string(r#"{"error":"invalid json"}"#);

            return;
        }
        Err(SchemaPayloadError::FieldsNotAnObject) => {
            ctx.set_status_code(STATUS_BAD_REQUEST);
            ctx.set_body_string(r#"{"error":"schema.fields must be an object"}"#);

            return;
        }
    };
    if engine::schema_too_deep(&entity, &fields_raw) {
        refuse_too_deep(ctx);

        return;
    }

    let storable = match engine::try_create_entity_type_with_schema(&entity, &fields_raw) {
        Ok(Some(storable)) => storable,
        Ok(None) => {
            report_unsaved(ctx);

            return;
        }
        Err(err) => {
            refuse_type(ctx, &err);

            return;
        }
    };

    let _ = acl::init_acl();

    observe::audit(
        ctx,
        "entity type created",
        kv!["entity" => entity.as_slice()],
    );
    let out = encode_storable(&entity, &storable);
    ctx.set_status_code(STATUS_OK);
    ctx.set_body(out);
}

use crate::boot;
use crate::globals;
use crate::hook;
use crate::httpd::{RequestCtx, STATUS_OK, STATUS_SERVICE_UNAVAILABLE};
use crate::memory;
use crate::storage;

pub fn health_controller(ctx: &mut RequestCtx) {
    if globals::is_starting() {
        ctx.set_status_code(STATUS_SERVICE_UNAVAILABLE);
        return;
    }

    ctx.set_status_code(STATUS_OK);
}

pub fn ready_controller(ctx: &mut RequestCtx) {
    ctx.response.header.set("Content-Type", "application/json");
    if ready() {
        ctx.set_status_code(STATUS_OK);
        ctx.set_body_string(r#"{"status":"ready"}"#);
        return;
    }

    ctx.set_status_code(STATUS_SERVICE_UNAVAILABLE);
    ctx.set_body_string(r#"{"status":"not ready"}"#);
}

fn ready() -> bool {
    !globals::is_starting()
        && !boot::stopping()
        && storage::engine().is_some_and(|e| !e.is_closed())
        && hook::views_ready()
        && memory::current() != memory::Level::Critical
}

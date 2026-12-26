use std::sync::Arc;

use crate::ariane;
use crate::backup::BackupRefusedError;
use crate::gocompat::json::append_string;
use crate::httpd::{Handler, RequestCtx, STATUS_SERVICE_UNAVAILABLE};
use crate::storage::restoring::{self, Phase};
use crate::transport::http::observe;

use super::later_write::RESTORE_WRITE_KEY;

const RUNNING_MESSAGE: &str = "a restore is running";
const INCOMPLETE_MESSAGE: &str = "the last restore did not finish, the data is not available";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Route {
    Open,
    Read,
    Backup,
    Write,
}

fn classify(ctx: &RequestCtx) -> Route {
    let path = ctx.uri().path_original();
    let reset = path == b"/reset" && ctx.method() == b"POST";
    if !path.starts_with(b"/api/") && !path.starts_with(b"/kv/") && !reset {
        return Route::Open;
    }

    if ctx.method() == b"POST"
        && (path == b"/api/restore"
            || path == b"/api/security/login"
            || path == b"/api/security/logout")
    {
        return Route::Open;
    }

    if ctx.is_get() && path == b"/api/security/me" {
        return Route::Open;
    }

    if ctx.is_get() || ctx.is_head() {
        if path == b"/api/backup" {
            return Route::Backup;
        }

        return Route::Read;
    }

    if ctx.method() == b"POST" && path == b"/api/query" {
        return Route::Read;
    }

    Route::Write
}

pub fn refuse_during_restore(next: Handler) -> Handler {
    Arc::new(move |ctx: &mut RequestCtx| {
        let route = classify(ctx);
        let entered = restoring::state();

        let write = match route {
            Route::Write => match restoring::enter_write() {
                Ok(write) => Some(write),
                Err(phase) => return refuse(ctx, route, phase),
            },
            Route::Read | Route::Backup if entered.phase() != Phase::Idle => {
                return refuse(ctx, route, entered.phase());
            }
            _ => None,
        };

        next(ctx);
        let _write = match write {
            Some(write) if ariane::has_unsynced() => {
                ctx.set_user_value(RESTORE_WRITE_KEY, write);
                None
            }
            write => write,
        };
        if ctx.hijacked() {
            return;
        }

        let left = restoring::state();
        if route == Route::Read && left.restores() != entered.restores() {
            refuse(ctx, route, left.phase());
        }
    })
}

fn refuse(ctx: &mut RequestCtx, route: Route, phase: Phase) {
    let message = match phase {
        Phase::Incomplete if route == Route::Backup => {
            BackupRefusedError::RestoreUnfinished.to_string()
        }
        Phase::Incomplete => INCOMPLETE_MESSAGE.to_string(),
        Phase::Running | Phase::Idle => RUNNING_MESSAGE.to_string(),
    };

    ctx.reset_body();
    ctx.response.header.del("X-Elysian-Cache");
    ctx.response.header.del("Retry-After");
    ctx.response.header.set("Content-Type", "application/json");
    if phase != Phase::Incomplete {
        ctx.response.header.set("Retry-After", "30");
    }
    ctx.set_status_code(STATUS_SERVICE_UNAVAILABLE);
    let mut body = b"{\"error\":".to_vec();
    append_string(&mut body, message.as_bytes(), true);
    body.push(b'}');
    ctx.set_body(body);
    observe::set_rejected(ctx, &message);
}

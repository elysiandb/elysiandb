use std::sync::Arc;
use std::time::Instant;

use crate::api::{self, WriteFailure};
use crate::ariane::{self, ERR_WRITE_FAILED, Unsynced};
use crate::globals;
use crate::gocompat::errors::{self as goerrors, BoxError};
use crate::httpd::{RequestCtx, Rescue, STATUS_BAD_REQUEST, Unsettled, handler};
use crate::journal::{Outbox, Verdict};
use crate::security;
use crate::storage;
use crate::transport::http::observe;

use super::server::{send_refused_write, send_write_failure};

pub(super) const RESTORE_WRITE_KEY: &str = "elysian.later.restore_write";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Route {
    PutKey,
    DeleteKey,
    Create,
    Update,
    UpdateList,
    Delete,
    Commit,
    DropType,
    CreateType,
    Schema,
}

impl Route {
    fn audit(self) -> Option<&'static str> {
        match self {
            Route::DropType => Some("entities destroyed"),
            Route::CreateType => Some("entity type created"),
            Route::Schema => Some("schema changed"),
            _ => None,
        }
    }
}

pub(super) fn later_route(method: &[u8], path: &[u8], schema: bool) -> Option<Route> {
    let mut parts = path.strip_prefix(b"/")?.split(|&c| c == b'/');
    let root = parts.next()?;
    let name = parts.next().filter(|name| !name.is_empty())?;
    let id = parts.next();
    let action = parts.next();
    if parts.next().is_some() || id.is_some_and(<[u8]>::is_empty) {
        return None;
    }

    match (method, root, id, action) {
        (b"PUT", b"kv", None, None) => Some(Route::PutKey),
        (b"DELETE", b"kv", None, None) => Some(Route::DeleteKey),
        (b"POST", b"api", None, None) if !matches!(name, b"import" | b"restore" | b"query") => {
            Some(Route::Create)
        }
        (b"POST", b"api", Some(b"create"), None) if schema && name != b"hook" => {
            Some(Route::CreateType)
        }
        (b"PUT", b"api", None, None) => Some(Route::UpdateList),
        (b"PUT", b"api", Some(b"schema"), None) if schema => Some(Route::Schema),
        (b"PUT", b"api", Some(_), None) => Some(Route::Update),
        (b"DELETE", b"api", None, None) => Some(Route::DropType),
        (b"DELETE", b"api", Some(_), None) => Some(Route::Delete),
        (b"POST", b"api", Some(_), Some(b"commit")) if name == b"tx" => Some(Route::Commit),
        _ => None,
    }
}

pub(super) struct PendingWrite {
    pub(super) write: Unsynced,
    pub(super) route: Route,
}

impl Unsettled for PendingWrite {
    fn is_settled(&self) -> bool {
        self.write.settled() && self.write.until().is_none_or(|at| at <= Instant::now())
    }

    fn watch(&self, id: u64, to: Arc<dyn Outbox>) -> Option<Verdict> {
        self.write.watch(id, to)
    }

    fn until(&self) -> Option<Instant> {
        self.write.until()
    }

    fn rescuer(&self) -> Rescue {
        let write = self.write.share();
        Box::new(move |id, to, err| write.rescue(id, to, err))
    }

    fn wait(&self) -> Verdict {
        self.write.wait()
    }

    fn finish(self: Box<Self>, ctx: &mut RequestCtx, verdict: Verdict) {
        ctx.remove_user_value(RESTORE_WRITE_KEY);
        api::take_write_failure();
        match verdict {
            Err(err) => self.report(ctx, err),
            Ok(()) if self.route == Route::DeleteKey && storage::is_closed() => {
                send_write_failure(ctx, WriteFailure::Closed);
                restore_request_id(ctx);
            }
            Ok(()) => self.audit(ctx),
        }
        api::take_write_failure();
        observe::finish_deferred(ctx);
    }
}

impl PendingWrite {
    fn audit(&self, ctx: &RequestCtx) {
        if let Some(message) = self.route.audit() {
            let entity = ctx.param("entity");
            observe::audit(ctx, message, crate::kv!["entity" => entity]);
        }
    }

    fn report(&self, ctx: &mut RequestCtx, err: BoxError) {
        let closed = matches!(
            goerrors::find::<ariane::Error>(err.as_ref()),
            Some(ariane::Error::Closed)
        );
        let operation = match self.route {
            Route::Create if ctx.response.body_bytes().first() == Some(&b'[') => Some("write_list"),
            Route::Create => Some("write"),
            Route::Update => Some("update"),
            Route::UpdateList => Some("update_list"),
            Route::Delete => Some("delete"),
            Route::DropType => Some("delete_all"),
            Route::CreateType | Route::Schema => Some("write"),
            Route::PutKey | Route::DeleteKey | Route::Commit => None,
        };
        if self.route == Route::CreateType && self.write.first_is_durable() {
            self.audit(ctx);
        }
        if let Some(operation) = operation {
            let entity = ctx.param("entity").to_vec();
            api::storage::log_write_error(operation, &entity, Err(err));
        }

        if !closed {
            let refusal = storage::engine().and_then(|e| e.write_refusal());
            send_refused_write(ctx, refusal.unwrap_or(ERR_WRITE_FAILED));
        } else if self.route == Route::PutKey {
            key_not_stored(ctx);
        } else {
            send_write_failure(ctx, WriteFailure::Closed);
        }
        restore_request_id(ctx);
    }
}

fn key_not_stored(ctx: &mut RequestCtx) {
    ctx.error("Failed to store key-value pair", STATUS_BAD_REQUEST);
    if ctx.authenticated() {
        ctx.response
            .header
            .add("X-Elysian-Version", globals::version());
    }
    security::security_headers(handler(|_| {}))(ctx);
}

fn restore_request_id(ctx: &mut RequestCtx) {
    let id = ctx.user_value::<String>(observe::REQUEST_ID_KEY).cloned();
    if let Some(id) = id {
        ctx.response.header.set(observe::REQUEST_ID_HEADER, &id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_only_the_listed_write_routes_may_answer_later() {
        let later =
            |method: &str, path: &str| later_route(method.as_bytes(), path.as_bytes(), true);
        let without_schemas =
            |method: &str, path: &str| later_route(method.as_bytes(), path.as_bytes(), false);
        assert_eq!(
            without_schemas("PUT", "/api/items/schema"),
            Some(Route::Update)
        );
        assert_eq!(without_schemas("POST", "/api/items/create"), None);
        assert_eq!(later("PUT", "/kv/k"), Some(Route::PutKey));
        assert_eq!(later("DELETE", "/kv/a*"), Some(Route::DeleteKey));
        assert_eq!(later("POST", "/api/items"), Some(Route::Create));
        assert_eq!(later("PUT", "/api/items"), Some(Route::UpdateList));
        assert_eq!(later("PUT", "/api/items/1"), Some(Route::Update));
        assert_eq!(later("DELETE", "/api/items/1"), Some(Route::Delete));
        assert_eq!(later("POST", "/api/tx/1/commit"), Some(Route::Commit));
        assert_eq!(later("DELETE", "/api/items"), Some(Route::DropType));
        assert_eq!(later("POST", "/api/items/create"), Some(Route::CreateType));
        assert_eq!(later("PUT", "/api/items/schema"), Some(Route::Schema));
        for (method, path) in [
            ("GET", "/kv/k"),
            ("PUT", "/kv/"),
            ("PUT", "/kv/a/b"),
            ("POST", "/api/import"),
            ("POST", "/api/restore"),
            ("POST", "/api/query"),
            ("PUT", "/api/items/"),
            ("POST", "/api/items/migrate"),
            ("POST", "/api/tx/begin"),
            ("POST", "/api/tx/1/rollback"),
            ("POST", "/api/tx/1/entity/items"),
            ("PUT", "/api/security/user/bob/password"),
            ("PUT", "/api/acl/bob/items"),
            ("DELETE", "/api/hook/items/1"),
            ("POST", "/api/hook/items"),
            ("POST", "/api/hook/create"),
            ("POST", "/api/security/logout"),
            ("POST", "/save"),
            ("POST", "/reset"),
        ] {
            assert_eq!(later(method, path), None, "{method} {path}");
        }
    }
}

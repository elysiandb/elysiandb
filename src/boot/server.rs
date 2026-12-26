use std::io;
use std::net::{IpAddr, Ipv4Addr, TcpListener};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::api::{self, WriteFailure};
use crate::ariane::{self, ERR_WRITE_FAILED};
use crate::globals;
use crate::gocompat::json::append_string;
use crate::httpd::{
    Admission, DEFAULT_MAX_REQUEST_BODY_SIZE, HEADER_EXPECT, Handler, Lane, RequestCtx,
    RequestHeader, STATUS_BAD_REQUEST, STATUS_INSUFFICIENT_STORAGE, STATUS_INTERNAL_SERVER_ERROR,
    STATUS_SERVICE_UNAVAILABLE, Server, ServerConfig, bind_tcp4, has_http_prefix,
};
use crate::httprouter::{Router, trim_slashes};
use crate::kv;
use crate::log::{self, Logger};
use crate::metrics::{self, HttpPathSample};
use crate::routing;
use crate::security;
use crate::storage;
use crate::sync::Mutex;
use crate::transport::http::api as http_api;
use crate::transport::http::observe;

use super::init::config;
use super::later_write::{PendingWrite, later_route};
use super::restore_guard::refuse_during_restore;
use super::tcp::{AddrError, go_addr, resolve_tcp_addr};

pub(crate) const HTTP_LOG: Logger = log::for_component("http");

pub(crate) const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(3);
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const CONCURRENCY: usize = 100_000;
const BUFFER_SIZE: usize = 64 << 10;
const DEFAULT_QUEUE_TIMEOUT: Duration = Duration::from_millis(10_000);

pub(crate) static STOPPING: AtomicBool = AtomicBool::new(false);
pub(crate) static HTTP_SERVER: Mutex<Option<Server>> = Mutex::new(None);

pub fn new_router() -> Router {
    let mut r = Router::new();
    r.save_matched_route_path = true;
    r.panic_handler = Some(observe::panic_handler());
    routing::register_routes(&mut r);

    r
}

pub fn new_http_handler(r: Router) -> Handler {
    observe::middleware(refuse_writes_without_disk(security::protect(
        refuse_during_restore(r.into_handler()),
    )))
}

pub fn changes_data(ctx: &RequestCtx) -> bool {
    if ctx.is_get() || ctx.is_head() || ctx.is_options() {
        return false;
    }

    let path = ctx.uri().path_original();
    if ctx.is_post()
        && matches!(
            trim_slashes(path),
            b"api/query" | b"api/security/login" | b"api/security/logout"
        )
    {
        return false;
    }
    path.starts_with(b"/kv/") || path.starts_with(b"/api/")
}

pub fn refuse_writes_without_disk(next: Handler) -> Handler {
    Arc::new(move |ctx: &mut RequestCtx| {
        let reset = ctx.is_post() && ctx.uri().path_original() == b"/reset";
        if !changes_data(ctx) && !reset {
            next(ctx);
            return;
        }

        let refusal = storage::write_refusal();
        let refuses_deletes = refusal.is_some() && storage::refuses_deletes();
        if let Some(err) = refusal_for(ctx.is_delete() || reset, refusal, refuses_deletes) {
            storage::note_refused_write();
            send_refused_write(ctx, err);
            return;
        }

        let engine = storage::engine();
        let refused = || engine.as_ref().map_or(0, |e| e.refused_writes());
        let before = refused();
        api::take_write_failure();
        let schema = globals::config().is_some_and(|cfg| cfg.api.schema.enabled);
        let route = later_route(ctx.method(), ctx.uri().path_original(), schema)
            .filter(|_| ctx.may_answer_later());
        match (route, &engine) {
            (Some(route), Some(engine)) => {
                let ((), write) = ariane::collect(engine.clone(), || next(ctx));
                if let Some(write) = write {
                    observe::defer(ctx);
                    ctx.answer_later(Box::new(PendingWrite { write, route }));
                }
            }
            _ => next(ctx),
        }

        let failure = api::take_write_failure();
        if ctx.hijacked() {
            return;
        }

        if refused() != before {
            let err = engine
                .as_ref()
                .and_then(|e| e.write_refusal())
                .unwrap_or(ERR_WRITE_FAILED);
            send_refused_write(ctx, err);
        } else if let Some(failure) = failure {
            send_write_failure(ctx, failure);
        } else {
            return;
        }

        if ctx
            .user_value::<bool>(http_api::PARTIAL_IMPORT_KEY)
            .is_some()
        {
            warn_of_a_partial_import(ctx);
        }
    })
}

fn warn_of_a_partial_import(ctx: &mut RequestCtx) {
    let mut body = ctx.response.body().to_vec();
    if body.pop() != Some(b'}') {
        return;
    }

    body.extend_from_slice(b",\"warning\":");
    append_string(&mut body, http_api::PARTIAL_IMPORT_MESSAGE.as_bytes(), true);
    body.push(b'}');
    ctx.set_body(body);
}

#[doc(hidden)]
pub fn refusal_for(
    is_delete: bool,
    refusal: Option<ariane::Error>,
    refuses_deletes: bool,
) -> Option<ariane::Error> {
    if refuses_deletes {
        return Some(refusal.unwrap_or(ERR_WRITE_FAILED));
    }

    if is_delete {
        return None;
    }

    refusal
}

pub(super) fn send_write_failure(ctx: &mut RequestCtx, failure: WriteFailure) {
    let (status, message) = match failure {
        WriteFailure::Closed => (STATUS_SERVICE_UNAVAILABLE, "server shutting down"),
        WriteFailure::EntityFull => (
            STATUS_INSUFFICIENT_STORAGE,
            "entity cannot hold more documents",
        ),
        WriteFailure::Unencodable => (STATUS_INTERNAL_SERVER_ERROR, "cannot encode the document"),
        WriteFailure::ReferencePathTooLong => (STATUS_BAD_REQUEST, "reference path too long"),
        WriteFailure::TooManyReferences => (STATUS_BAD_REQUEST, "too many references"),
        WriteFailure::TooLarge => (STATUS_INSUFFICIENT_STORAGE, "write too large"),
        WriteFailure::Unreadable => (STATUS_INTERNAL_SERVER_ERROR, "Error processing request"),
    };

    ctx.response.reset();
    ctx.response.header.set("Content-Type", "application/json");
    if failure == WriteFailure::Closed {
        ctx.response.header.set("Retry-After", "1");
    }
    ctx.set_status_code(status);
    let mut body = b"{\"error\":".to_vec();
    append_string(&mut body, message.as_bytes(), true);
    body.push(b'}');
    ctx.set_body(body);
    observe::set_rejected(ctx, message);
}

pub(super) fn send_refused_write(ctx: &mut RequestCtx, err: ariane::Error) {
    let status = if err == ariane::ERR_DISK_FULL {
        STATUS_INSUFFICIENT_STORAGE
    } else {
        STATUS_SERVICE_UNAVAILABLE
    };

    let message = err.to_string();
    ctx.response.reset();
    ctx.response.header.set("Content-Type", "application/json");
    ctx.response.header.set("Retry-After", "30");
    ctx.set_status_code(status);
    let mut body = b"{\"error\":".to_vec();
    append_string(&mut body, message.as_bytes(), true);
    body.push(b'}');
    ctx.set_body(body);
    observe::set_rejected(ctx, &message);
}

pub(crate) fn scaled_or(value: i64, unit: usize, fallback: usize) -> usize {
    if value <= 0 {
        return fallback;
    }

    usize::try_from(value)
        .ok()
        .and_then(|v| v.checked_mul(unit))
        .unwrap_or(fallback)
}

fn queue_timeout(ms: i64) -> Duration {
    match ms {
        0 => DEFAULT_QUEUE_TIMEOUT,
        ms if ms < 0 => Duration::ZERO,
        ms => Duration::from_millis(ms as u64),
    }
}

fn reserved_route(h: &RequestHeader) -> bool {
    if !h.is_get() && !h.is_head() {
        return false;
    }
    if !matches!(h.content_length(), -2 | 0) || !h.peek(HEADER_EXPECT).is_empty() {
        return false;
    }
    let uri = h.request_uri();
    let path = match uri.iter().position(|&c| c == b'?') {
        Some(i) => &uri[..i],
        None => uri,
    };
    path == b"/health" || path == b"/ready"
}

fn route_path(target: &[u8]) -> &[u8] {
    let mut uri = target;
    if has_http_prefix(uri)
        && let Some(n) = uri.windows(2).position(|w| w == b"//")
    {
        let rest = &uri[n + 2..];
        uri = match rest.iter().position(|&c| matches!(c, b'/' | b'?' | b'#')) {
            Some(i) if rest[i] == b'/' => &rest[i..],
            _ => b"/",
        };
    }
    let end = uri
        .iter()
        .position(|&c| c == b'?' || c == b'#')
        .unwrap_or(uri.len());
    &uri[..end]
}

fn write_lane(h: &RequestHeader) -> Lane {
    if h.is_get() || h.is_head() || h.is_options() {
        return Lane::Plain;
    }
    let path = route_path(h.request_uri());
    let reads = matches!(
        path,
        b"/api/query" | b"/api/security/login" | b"/api/security/logout" | b"/api/restore"
    ) || path.starts_with(b"/api/tx/") && !path.ends_with(b"/commit");
    if reads || !(path.starts_with(b"/api/") || path.starts_with(b"/kv/")) {
        return Lane::Plain;
    }
    let schema = globals::config().is_some_and(|cfg| cfg.api.schema.enabled);
    if later_route(h.method(), path, schema).is_some() || administers(path) {
        Lane::Write
    } else {
        Lane::LongWrite
    }
}

fn administers(path: &[u8]) -> bool {
    [&b"/api/security/"[..], b"/api/acl/", b"/api/hook/"]
        .iter()
        .any(|root| path.starts_with(root))
        && !path.ends_with(b"/migrate")
        && !path.contains(&b'%')
        && !path.windows(2).any(|w| w == b"//" || w == b"/.")
}

pub fn new_http_server() -> Server {
    let cfg = config();

    let mut sc = ServerConfig::new(http_api::close_after_unread_body(new_http_handler(
        new_router(),
    )));
    sc.header_received = Some(http_api::streaming_routes);
    sc.reserved = Some(reserved_route);
    sc.writes = Some(write_lane);
    sc.admission = Some(Admission {
        classify: http_api::admission_route,
        permits: http_api::admission_permits,
    });
    sc.workers = cfg.server.http.workers.fixed();
    sc.queue_timeout = queue_timeout(cfg.server.http.queue_timeout_ms);
    sc.refused = Some(metrics::request_refused);
    sc.cut_labels = Some(observe::cut_labels);
    sc.name = "ElysianDB".to_string();
    sc.concurrency = CONCURRENCY;
    sc.read_buffer_size = scaled_or(cfg.server.http.max_header_kb, 1 << 10, BUFFER_SIZE);
    sc.write_buffer_size = BUFFER_SIZE;
    sc.max_request_body_size = scaled_or(
        cfg.server.http.max_request_body_mb,
        1 << 20,
        DEFAULT_MAX_REQUEST_BODY_SIZE,
    );
    sc.read_timeout = seconds_or(cfg.server.http.read_timeout_seconds, DEFAULT_HTTP_TIMEOUT);
    sc.write_timeout = seconds_or(cfg.server.http.write_timeout_seconds, DEFAULT_HTTP_TIMEOUT);
    sc.idle_timeout = IDLE_TIMEOUT;

    Server::new(sc)
}

fn copy_error(e: &io::Error) -> io::Error {
    match e.raw_os_error() {
        Some(n) => io::Error::from_raw_os_error(n),
        None => io::Error::new(e.kind(), e.to_string()),
    }
}

pub fn listen_tcp4(addr: &str) -> Result<TcpListener, AddrError> {
    let (ip, port) = resolve_tcp_addr(addr)?;
    let v4 = match ip.map(|ip| ip.to_canonical()) {
        None => Ipv4Addr::UNSPECIFIED,
        Some(IpAddr::V4(v4)) => v4,
        Some(IpAddr::V6(_)) => return Err(AddrError::NotIpv4(go_addr(ip, port))),
    };

    bind_tcp4(&format!("{v4}:{port}"))
        .map_err(|e| AddrError::Listen(go_addr(ip, port), copy_error(e.io_error())))
}

pub fn start_http() {
    let cfg = config();
    let addr = format!("{}:{}", cfg.server.http.host, cfg.server.http.port);

    let srv = new_http_server();

    let ln = match listen_tcp4(&addr) {
        Ok(ln) => ln,
        Err(err) => log::fatal(
            "cannot start the HTTP server",
            kv!["component" => "http", "addr" => addr, "err" => log::display(&err)],
        ),
    };

    *HTTP_SERVER.lock() = Some(srv.clone());
    let fixed = cfg.server.http.workers.fixed() > 0;
    let mode = if fixed { "fixed" } else { "auto" };
    let (workers, reserve) = srv.worker_counts();
    HTTP_LOG.info(
        "http workers started",
        kv!["mode" => mode, "workers" => workers, "reserve" => reserve],
    );
    HTTP_LOG.info("http listening", kv!["addr" => addr]);

    if let Err(err) = srv.serve(ln)
        && !STOPPING.load(Ordering::SeqCst)
    {
        log::fatal(
            "http server stopped",
            kv!["component" => "http", "addr" => addr, "err" => err],
        );
    }
}

pub(crate) fn seconds_or(seconds: i64, fallback: Duration) -> Duration {
    if seconds > 0 {
        return Duration::from_secs(seconds as u64);
    }

    fallback
}

pub fn stopping() -> bool {
    STOPPING.load(Ordering::SeqCst)
}

pub fn stop_http(timeout: Duration) {
    let Some(srv) = HTTP_SERVER.lock().clone() else {
        return;
    };

    STOPPING.store(true, Ordering::SeqCst);
    if srv.shutdown_with_timeout(timeout).is_err() {
        let nanos = i64::try_from(timeout.as_nanos()).unwrap_or(i64::MAX);
        let err = format!("timed out after {}", crate::gocompat::time::Duration(nanos));
        HTTP_LOG.warn("http requests still running at shutdown", kv!["err" => err]);
    }
}

pub fn http_path() -> HttpPathSample {
    let Some(srv) = HTTP_SERVER.lock().clone() else {
        return HttpPathSample::default();
    };
    let view = srv.path_view();
    let count = |n: usize| i64::try_from(n).unwrap_or(i64::MAX);
    HttpPathSample {
        conns_waiting: view.waiting,
        conns_queued: view.queued,
        conns_serving: view.serving,
        conns_writing: view.writing,
        accepted: view.accepted,
        worker_queued: count(view.pool.ordinary_queue),
        worker_reserved_queued: count(view.pool.reserved_queue),
        worker_busy: count(view.pool.busy),
        accept_thread: view.accept_thread,
        poller_thread: view.poller_thread,
    }
}

pub fn http_connections() -> i64 {
    match HTTP_SERVER.lock().as_ref() {
        Some(srv) => i64::from(srv.open_connections()),
        None => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reserved(raw: &str) -> bool {
        let mut h = RequestHeader::new();
        h.parse(raw.as_bytes()).expect("a valid head");
        reserved_route(&h)
    }

    #[test]
    fn test_writes_that_keep_their_worker_are_told_apart() {
        for (method, target, lane) in [
            ("PUT", "/kv/k", Lane::Write),
            ("DELETE", "/kv/k", Lane::Write),
            ("POST", "/api/items", Lane::Write),
            ("PUT", "/api/items/1?x=1", Lane::Write),
            ("DELETE", "/api/items", Lane::Write),
            ("POST", "/api/tx/1/commit", Lane::Write),
            ("POST", "/api/import", Lane::LongWrite),
            ("POST", "/api/items/migrate", Lane::LongWrite),
            ("PUT", "/api/security/user/bob/password", Lane::Write),
            ("DELETE", "/api/security/user/bob", Lane::Write),
            ("PUT", "/api/acl/bob/items", Lane::Write),
            ("PUT", "/api/acl/bob/items/default", Lane::Write),
            ("DELETE", "/api/hook/items/1", Lane::Write),
            ("POST", "/api/acl/migrate", Lane::LongWrite),
            ("POST", "/api/security/../import", Lane::LongWrite),
            ("POST", "/api/acl/./x/y", Lane::LongWrite),
            ("POST", "/api/hook//x/y", Lane::LongWrite),
            ("PUT", "/api/acl/%2e%2e/import", Lane::LongWrite),
            ("PUT", "http://h/api/items/1", Lane::Write),
            ("DELETE", "https://h:1/kv/k", Lane::Write),
            ("POST", "http://h/api/items/migrate?x=1", Lane::LongWrite),
            ("PUT", "http://h/api/acl/bob/items", Lane::Write),
            ("POST", "http://h/api/query?x=1", Lane::Plain),
            ("HEAD", "/kv/k", Lane::Plain),
            ("OPTIONS", "/api/items", Lane::Plain),
            ("POST", "/api/security/login", Lane::Plain),
            ("POST", "/api/security/logout", Lane::Plain),
            ("POST", "http://h", Lane::Plain),
            ("GET", "/api/items", Lane::Plain),
            ("POST", "/api/query", Lane::Plain),
            ("POST", "/api/restore", Lane::Plain),
            ("POST", "/api/tx/begin", Lane::Plain),
            ("POST", "/save", Lane::Plain),
        ] {
            let mut h = RequestHeader::new();
            let head =
                format!("{method} {target} HTTP/1.1\r\nHost: h\r\nContent-Length: 0\r\n\r\n");
            h.parse(head.as_bytes()).expect("a valid head");
            assert_eq!(write_lane(&h), lane, "{method} {target}");
        }
    }

    #[test]
    fn test_reading_the_health_routes_takes_the_reserved_lane() {
        for method in ["GET", "HEAD"] {
            for path in ["/health", "/ready", "/health?full=1"] {
                assert!(
                    reserved(&format!("{method} {path} HTTP/1.1\r\nHost: h\r\n\r\n")),
                    "{method} {path}"
                );
            }
        }
    }

    #[test]
    fn test_any_other_method_on_the_health_routes_takes_the_ordinary_lane() {
        for method in ["POST", "PUT", "PATCH", "DELETE", "OPTIONS", "get"] {
            for path in ["/health", "/ready"] {
                assert!(
                    !reserved(&format!(
                        "{method} {path} HTTP/1.1\r\nHost: h\r\nContent-Length: 5\r\n\r\nhello"
                    )),
                    "{method} {path}"
                );
            }
        }
    }

    #[test]
    fn test_reading_the_health_routes_with_a_body_takes_the_ordinary_lane() {
        for method in ["GET", "HEAD"] {
            for path in ["/health", "/ready"] {
                for head in [
                    "Content-Length: 5\r\n\r\nhello",
                    "Transfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n",
                    "Content-Length: 0\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
                    "Transfer-Encoding: chunked\r\nContent-Length: 0\r\n\r\n0\r\n\r\n",
                    "Expect: 100-continue\r\n\r\n",
                    "Content-Length: 0\r\nExpect: 100-continue\r\n\r\n",
                    "expect: 100-continue\r\n\r\n",
                ] {
                    assert!(
                        !reserved(&format!("{method} {path} HTTP/1.1\r\nHost: h\r\n{head}")),
                        "{method} {path} {head:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn test_reading_the_health_routes_without_a_body_keeps_the_reserved_lane() {
        assert!(reserved("GET /health HTTP/1.1\r\nHost: h\r\n\r\n"));
        assert!(reserved("HEAD /ready HTTP/1.1\r\nHost: h\r\n\r\n"));
        assert!(reserved(
            "GET /health HTTP/1.1\r\nHost: h\r\nContent-Length: 0\r\n\r\n"
        ));
        assert!(reserved(
            "HEAD /ready HTTP/1.1\r\nHost: h\r\nContent-Length: 0\r\n\r\n"
        ));
        assert!(reserved(
            "GET /health HTTP/1.1\r\nHost: h\r\nExpect: \r\n\r\n"
        ));
    }

    #[test]
    fn test_the_health_routes_accept_only_chunked_as_transfer_encoding() {
        for method in ["GET", "HEAD"] {
            for path in ["/health", "/ready"] {
                for (coding, accepted) in [("chunked", true), ("gzip", false), ("identity", false)]
                {
                    let raw = format!(
                        "{method} {path} HTTP/1.1\r\nHost: h\r\nTransfer-Encoding: {coding}\r\n\r\n"
                    );
                    assert_eq!(
                        RequestHeader::new().parse(raw.as_bytes()).is_ok(),
                        accepted,
                        "{method} {path} {coding}"
                    );
                }
            }
        }
    }

    #[test]
    fn test_other_routes_take_the_ordinary_lane() {
        assert!(!reserved("GET /healthy HTTP/1.1\r\nHost: h\r\n\r\n"));
        assert!(!reserved("GET /api/health HTTP/1.1\r\nHost: h\r\n\r\n"));
    }
}

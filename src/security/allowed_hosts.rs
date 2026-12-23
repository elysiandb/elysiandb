use std::sync::Arc;
use std::time::Duration;

use crate::configuration::Config;
use crate::globals;
use crate::httpd::{Handler, RequestCtx, STATUS_FORBIDDEN};
use crate::kv;
use crate::log::{self, Logger, Throttle};
use crate::metrics::is_loopback_host;

use super::login_source::login_source_from_request;
use super::requested_host::{RequestedHost, read_host, requested_host};

const HOST_NOT_ALLOWED: &str = r#"{"error":"this host name is not allowed: add it to server.http.allowedHosts, or enable security.authentication"}"#;
const EVERY_HOST: &str = "*";
const LOCAL_SUFFIXES: [&str; 7] = [
    ".localhost",
    ".local",
    ".internal",
    ".svc",
    ".lan",
    ".test",
    ".home.arpa",
];
const UNCHECKED_PATHS: [&[u8]; 2] = [b"/health", b"/ready"];
const MAX_LOGGED_HOST: usize = 253;
const SECURITY_LOG: Logger = log::for_component("security");
const REFUSAL_LOG_INTERVAL: Duration = Duration::from_secs(60);
const REFUSAL_LOG_KEY: &[u8] = b"host";

static REFUSAL_THROTTLE: Throttle = Throttle::new(REFUSAL_LOG_INTERVAL);

pub fn host_check_is_active(cfg: &Config) -> bool {
    if cfg.security.authentication.enabled {
        return false;
    }

    match cfg.server.http.allowed_hosts.hosts() {
        Some(hosts) => !hosts.iter().any(|host| host.trim() == EVERY_HOST),
        None => is_loopback_host(&cfg.server.http.host),
    }
}

pub fn reset_refused_host_throttle() {
    REFUSAL_THROTTLE.reset(REFUSAL_LOG_KEY);
}

pub fn reject_unlisted_hosts(next: Handler) -> Handler {
    Arc::new(move |ctx: &mut RequestCtx| {
        let Some(name) = refused_name(ctx) else {
            next(ctx);
            return;
        };

        log_refusal(ctx, &name);
        ctx.response.header.set("Content-Type", "application/json");
        ctx.set_status_code(STATUS_FORBIDDEN);
        ctx.set_body_string(HOST_NOT_ALLOWED);
    })
}

fn refused_name(ctx: &RequestCtx) -> Option<Vec<u8>> {
    if UNCHECKED_PATHS.contains(&ctx.uri().path_original()) {
        return None;
    }

    let cfg = globals::config()?;
    if !host_check_is_active(&cfg) {
        return None;
    }

    let RequestedHost::Name(name) = requested_host(ctx) else {
        return None;
    };
    let listed = cfg.server.http.allowed_hosts.hosts().unwrap_or_default();

    (!name_is_allowed(&name, listed)).then_some(name)
}

fn name_is_allowed(name: &[u8], listed: &[String]) -> bool {
    !name.contains(&b'.')
        || LOCAL_SUFFIXES
            .iter()
            .any(|suffix| name.ends_with(suffix.as_bytes()))
        || listed.iter().any(|entry| {
            matches!(read_host(entry.as_bytes()), RequestedHost::Name(other) if other == name)
        })
}

fn log_refusal(ctx: &RequestCtx, name: &[u8]) {
    let (suppressed, ok) = REFUSAL_THROTTLE.allow(REFUSAL_LOG_KEY);
    if !ok {
        return;
    }

    let host = &name[..name.len().min(MAX_LOGGED_HOST)];
    let remote_addr = login_source_from_request(ctx).to_string();
    SECURITY_LOG.warn(
        "request refused: host not allowed",
        &log::with_suppressed(
            kv![
                "host" => host,
                "remote_addr" => remote_addr,
                "hint" => "enable security.authentication, or add this host to server.http.allowedHosts",
            ],
            suppressed,
        ),
    );
}

use std::sync::Arc;
use std::time::{Duration, Instant};

use elysiandb::ariane::ERR_DISK_FULL;
use elysiandb::boot;
use elysiandb::configuration::Config;
use elysiandb::httpd::{Handler, Request, RequestCtx};
use elysiandb::storage;

fn open_config(cfg: &mut Config) {
    cfg.api.hooks.enabled = false;
    cfg.api.schema.enabled = false;
    cfg.security.authentication.enabled = false;
}

fn call(method: &str, path: &str) -> (u16, String) {
    call_through(&boot::new_http_handler(boot::new_router()), method, path)
}

fn call_through(handler: &Handler, method: &str, path: &str) -> (u16, String) {
    let mut req = Request::new();
    req.header.set_method(method);
    req.set_request_uri(path);
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    handler(&mut ctx);

    (
        ctx.response.status_code(),
        String::from_utf8_lossy(ctx.response.body()).into_owned(),
    )
}

#[test]
fn test_requests_on_a_closed_store_are_not_reported_done() {
    let _setup = crate::hook::setup_with(open_config);
    if let Err(err) = storage::put_key_value(b"kept", b"value") {
        panic!("{err}");
    }
    assert_eq!(call("DELETE", "/kv/none").0, 204);
    assert_eq!(call("DELETE", "/kv/no*").0, 204);
    assert_eq!(call("POST", "/reset").0, 200);

    if let Err(err) = storage::close() {
        panic!("cannot close the store: {err}");
    }
    for (method, path) in [
        ("DELETE", "/kv/kept"),
        ("DELETE", "/kv/ke*"),
        ("POST", "/reset"),
    ] {
        let (status, body) = call(method, path);
        assert_eq!(status, 503, "{method} {path}: {body}");
        assert_eq!(body, r#"{"error":"server shutting down"}"#);
    }
}

#[test]
fn test_a_write_refused_just_before_the_close_is_not_reported_done() {
    for (method, path) in [("DELETE", "/kv/kept"), ("POST", "/reset")] {
        let _setup = crate::hook::setup_with(open_config);
        let next: Handler = Arc::new(|ctx: &mut RequestCtx| {
            storage::note_refused_write();
            if let Err(err) = storage::close() {
                panic!("cannot close the store: {err}");
            }
            ctx.response.set_status_code(204);
        });
        let (status, body) = call_through(&boot::refuse_writes_without_disk(next), method, path);
        assert_eq!(status, 503, "{method} {path}: {body}");
    }
}

struct PreviousHooks(storage::Hooks);

impl Drop for PreviousHooks {
    fn drop(&mut self) {
        let _ = storage::close();
        storage::set_hooks(self.0.clone());
    }
}

#[test]
fn test_a_full_disk_is_still_named_after_the_close() {
    let previous = storage::hooks();
    let _setup = crate::hook::setup_with(|cfg| {
        let mut hooks = previous.clone();
        hooks.free_space_probe = Some(Arc::new(|| Ok(0)));
        storage::set_hooks(hooks);
        open_config(cfg);
        cfg.store.min_free_disk_mb = 1;
    });
    let _restore = PreviousHooks(previous.clone());
    if let Err(err) = storage::open(storage::MODE_SERVER) {
        panic!("cannot open the store: {err}");
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    while storage::write_refusal() != Some(ERR_DISK_FULL) {
        assert!(
            Instant::now() < deadline,
            "the disk was never reported full"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    let next: Handler = Arc::new(|ctx: &mut RequestCtx| {
        storage::note_refused_write();
        if let Err(err) = storage::close() {
            panic!("cannot close the store: {err}");
        }
        ctx.response.set_status_code(204);
    });
    let (status, body) = call_through(
        &boot::refuse_writes_without_disk(next),
        "DELETE",
        "/kv/kept",
    );
    assert_eq!(status, 507, "{body}");
    assert_eq!(body, r#"{"error":"disk full"}"#);
}

use elysiandb::boot;
use elysiandb::globals;
use elysiandb::httpd::{Request, RequestCtx};
use elysiandb::storage;

fn get_ready() -> (u16, String, String) {
    let h = boot::new_http_handler(boot::new_router());
    let mut req = Request::new();
    req.header.set_method("GET");
    req.set_request_uri("/ready");
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    h(&mut ctx);

    (
        ctx.response.status_code(),
        String::from_utf8_lossy(ctx.response.header.peek("Content-Type")).into_owned(),
        String::from_utf8_lossy(ctx.response.body()).into_owned(),
    )
}

struct NotStarting;

impl Drop for NotStarting {
    fn drop(&mut self) {
        globals::set_starting(false);
    }
}

#[test]
fn test_ready_answers_whether_the_server_can_serve() {
    let _setup = crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = false;
        cfg.security.authentication.enabled = true;
        cfg.security.authentication.mode = "user".to_string();
    });
    let _reset = NotStarting;

    assert_eq!(
        get_ready(),
        (
            200,
            "application/json".to_string(),
            r#"{"status":"ready"}"#.to_string()
        )
    );

    globals::set_starting(true);
    assert_eq!(get_ready().0, 503);
    assert_eq!(get_ready().2, r#"{"status":"not ready"}"#);
    globals::set_starting(false);

    let _ = storage::close();
    assert_eq!(
        get_ready(),
        (
            503,
            "application/json".to_string(),
            r#"{"status":"not ready"}"#.to_string()
        )
    );
}

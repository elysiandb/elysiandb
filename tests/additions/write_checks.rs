use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use elysiandb::api;
use elysiandb::ariane::{ERR_DISK_FULL, MAX_REFERENCES};
use elysiandb::boot;
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::httpd::{Handler, Request, RequestCtx};
use elysiandb::storage;

use crate::import_failures::{setup_on_a_failing_disk, setup_on_a_fillable_disk};
use crate::page_sync::capture_log;

const MARKER: &str = "write-check-marker";
const DISK_FULL: &str = r#"{"error":"disk full"}"#;
const TOO_MANY: &str = r#"{"error":"too many references"}"#;

fn send(h: &Handler, method: &str, target: &str, body: &str) -> (u16, String) {
    let mut req = Request::new();
    req.header.set_method(method);
    req.set_request_uri(target);
    req.header.set_host("h");
    req.header.set_content_type("application/json");
    req.set_body(body.as_bytes());
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    h(&mut ctx);
    (
        ctx.response.status_code(),
        String::from_utf8_lossy(ctx.response.body()).into_owned(),
    )
}

fn wait_for_a_full_disk() {
    let deadline = Instant::now() + Duration::from_secs(30);
    while storage::write_refusal() != Some(ERR_DISK_FULL) {
        assert!(Instant::now() < deadline, "writes were never refused");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn test_a_post_with_encoded_slashes_is_refused_and_counted_on_a_full_disk() {
    let (_setup, _disk, free) = setup_on_a_fillable_disk(MARKER);
    free.store(0, Ordering::SeqCst);
    wait_for_a_full_disk();
    let h = boot::new_http_handler(boot::new_router());
    let refused = storage::refused_writes();

    let got = send(&h, "POST", "/api/a%2F..%2F..%2Fhealth", r#"{"id":"d1"}"#);

    assert_eq!(got, (507, DISK_FULL.to_string()));
    assert_eq!(storage::refused_writes(), refused + 1);
}

#[test]
fn test_only_the_query_login_and_logout_posts_are_served_on_a_full_disk() {
    let (_setup, _disk, free) = setup_on_a_fillable_disk(MARKER);
    free.store(0, Ordering::SeqCst);
    wait_for_a_full_disk();
    let served = Arc::new(AtomicBool::new(false));
    let seen = served.clone();
    let h = boot::refuse_writes_without_disk(Arc::new(move |_ctx: &mut RequestCtx| {
        seen.store(true, Ordering::SeqCst);
    }));

    for (method, target, is_write) in [
        ("POST", "/api/query", false),
        ("POST", "/api/security/login", false),
        ("POST", "/api/security/logout", false),
        ("PUT", "/api/query", true),
        ("PUT", "/api/security/logbook", true),
        ("POST", "/api/query/", false),
        ("POST", "//api/query", false),
        ("POST", "//api/security/login/", false),
        ("POST", "///api/security/logout//", false),
        ("PUT", "/api/query/", true),
        ("PUT", "/api/security/login/", true),
    ] {
        served.store(false, Ordering::SeqCst);
        let refused = storage::refused_writes();

        let (status, _) = send(&h, method, target, "{}");

        assert_eq!(
            (
                status,
                served.load(Ordering::SeqCst),
                storage::refused_writes() - refused
            ),
            if is_write {
                (507, false, 1)
            } else {
                (200, true, 0)
            },
            "{method} {target}"
        );
    }
}

#[test]
fn test_a_key_delete_with_an_encoded_slash_is_refused_while_the_log_disk_is_full() {
    let (_setup, disk) = setup_on_a_failing_disk();
    if let Err(err) = storage::put_key_value(b"../x", b"kept") {
        panic!("cannot write the key: {err}");
    }
    disk.fs.fill_log_disk_at(MARKER);
    assert!(storage::put_key_value(b"k", MARKER.as_bytes()).is_err());
    assert!(storage::refuses_deletes());
    assert_eq!(storage::write_refusal(), Some(ERR_DISK_FULL));
    let h = boot::new_http_handler(boot::new_router());

    let got = send(&h, "DELETE", "/kv/..%2Fx", "");

    assert_eq!(got, (507, DISK_FULL.to_string()));
    assert_eq!(storage::get_by_key(b"../x").ok(), Some(b"kept".to_vec()));
}

fn assert_answered_on_a_full_disk(method: &str, target: &str, status: u16) {
    let (_setup, _disk, free) = setup_on_a_fillable_disk(MARKER);
    let mut kept = Map::from([
        ("id".to_string(), Value::String("q1".to_string())),
        ("title".to_string(), Value::String("kept".to_string())),
    ]);
    assert!(api::write_entity(b"query", &mut kept).is_empty());
    assert_eq!(api::take_write_failure(), None);
    let before = (
        api::list_entity_types(),
        api::read_entity_by_id(b"query", b"q1"),
        api::count_entities(b"query"),
    );
    free.store(0, Ordering::SeqCst);
    wait_for_a_full_disk();
    let h = boot::new_http_handler(boot::new_router());

    let (got, _) = send(&h, method, target, r#"{"id":"d1","title":"new"}"#);

    assert_eq!(got, status, "{method} {target}");
    let after = (
        api::list_entity_types(),
        api::read_entity_by_id(b"query", b"q1"),
        api::count_entities(b"query"),
    );
    assert_eq!(after, before, "{method} {target}");
}

macro_rules! answered_on_a_full_disk {
    ($($name:ident: $method:literal $target:literal => $status:literal;)*) => {
        $(
            #[test]
            fn $name() {
                assert_answered_on_a_full_disk($method, $target, $status);
            }
        )*
    };
}

answered_on_a_full_disk! {
    test_a_post_on_the_query_address_with_a_trailing_slash_is_redirected:
        "POST" "/api/query/" => 308;
    test_a_post_on_the_query_address_with_a_leading_slash_is_redirected:
        "POST" "//api/query" => 308;
    test_a_post_on_the_query_address_with_outer_slashes_is_redirected:
        "POST" "//api/query/" => 308;
    test_a_post_on_the_login_address_with_a_trailing_slash_is_not_found:
        "POST" "/api/security/login/" => 404;
    test_a_post_on_the_login_address_with_a_leading_slash_is_not_found:
        "POST" "//api/security/login" => 404;
    test_a_post_on_the_logout_address_with_outer_slashes_is_not_found:
        "POST" "//api/security/logout/" => 404;
    test_a_put_on_the_query_address_with_a_trailing_slash_is_refused:
        "PUT" "/api/query/" => 507;
    test_a_put_on_the_login_address_with_a_trailing_slash_is_refused:
        "PUT" "/api/security/login/" => 507;
    test_a_put_on_the_logout_address_with_a_trailing_slash_is_refused:
        "PUT" "/api/security/logout/" => 507;
    test_a_put_on_the_query_address_with_a_leading_slash_is_redirected:
        "PUT" "//api/query" => 308;
    test_a_put_on_the_login_address_with_a_leading_slash_is_redirected:
        "PUT" "//api/security/login" => 308;
    test_a_post_on_the_query_address_with_a_current_segment_is_refused:
        "POST" "/api/./query" => 507;
    test_a_post_on_the_query_address_with_an_inner_double_slash_is_refused:
        "POST" "/api//query" => 507;
    test_a_post_on_the_login_address_with_an_inner_double_slash_is_refused:
        "POST" "/api/security//login" => 507;
    test_a_post_on_the_query_address_with_an_encoded_slash_is_refused:
        "POST" "/api/..%2Fapi/query" => 507;
    test_a_post_on_the_query_address_in_upper_case_is_refused:
        "POST" "/api/QUERY" => 507;
    test_a_post_on_the_login_address_in_another_case_is_refused:
        "POST" "/api/Security/login" => 507;
    test_a_put_on_the_query_address_with_an_inner_double_slash_is_refused:
        "PUT" "/api//query" => 507;
    test_a_put_on_the_query_address_with_an_encoded_slash_is_refused:
        "PUT" "/api/..%2Fapi/query" => 507;
    test_a_put_on_the_query_address_in_upper_case_is_refused:
        "PUT" "/api/QUERY" => 507;
    test_a_post_on_the_query_address_with_upper_case_api_is_not_found:
        "POST" "/API/query" => 404;
    test_a_post_on_the_query_address_after_a_parent_segment_is_not_found:
        "POST" "/x/..%2Fapi/query" => 404;
}

#[test]
fn test_the_access_log_holds_the_encoded_post_and_leaves_health_and_admin_out() {
    let _setup = crate::hook::setup_with(|cfg| cfg.log.access_log = true);
    let h = boot::new_http_handler(boot::new_router());
    let (logs, _restore) = capture_log();

    send(&h, "POST", "/api/a%2F..%2F..%2Fhealth", r#"{"id":"d1"}"#);
    send(&h, "GET", "/health", "");
    send(&h, "GET", "/admin/", "");

    assert_eq!(logs.count("msg=request "), 1);
    assert_eq!(logs.count("method=POST route=/api/{entity} "), 1);
}

fn assert_answered_disk_full(method: &str, target: &str, body: &str) {
    let h = boot::new_http_handler(boot::new_router());
    let refused = storage::refused_writes();

    let got = send(&h, method, target, body);

    assert_eq!(got, (507, DISK_FULL.to_string()), "{method} {target}");
    assert_eq!(storage::refused_writes(), refused + 1, "{method} {target}");
}

macro_rules! refused_under_the_disk_minimum {
    ($($name:ident: $method:literal $target:literal $body:literal;)*) => {
        $(
            #[test]
            fn $name() {
                let (_setup, _disk, free) = setup_on_a_fillable_disk(MARKER);
                free.store(0, Ordering::SeqCst);
                wait_for_a_full_disk();

                assert_answered_disk_full($method, $target, $body);
            }
        )*
    };
}

macro_rules! refused_while_the_disk_fails {
    ($($name:ident: $target:literal;)*) => {
        $(
            #[test]
            fn $name() {
                let (_setup, disk) = setup_on_a_failing_disk();
                disk.fs.fill_log_disk_at(MARKER);
                assert!(storage::put_key_value(b"k", MARKER.as_bytes()).is_err());
                assert!(storage::refuses_deletes());

                assert_answered_disk_full("DELETE", $target, "");
            }
        )*
    };
}

refused_under_the_disk_minimum! {
    test_a_creation_in_a_type_with_an_encoded_slash_is_refused_under_the_disk_minimum:
        "POST" "/api/a%2F..%2F..%2Fb" r#"{"id":"d1"}"#;
    test_a_creation_of_an_id_with_an_encoded_slash_is_refused_under_the_disk_minimum:
        "POST" "/api/book" r#"{"id":"a%2F..%2F..%2Fb"}"#;
    test_a_list_update_of_a_type_with_an_encoded_slash_is_refused_under_the_disk_minimum:
        "PUT" "/api/a%2F..%2F..%2Fb" r#"[{"id":"d1"}]"#;
    test_an_update_in_a_type_with_an_encoded_slash_is_refused_under_the_disk_minimum:
        "PUT" "/api/a%2F..%2F..%2Fb/d1" r#"{"title":"new"}"#;
    test_an_update_of_an_id_with_an_encoded_slash_is_refused_under_the_disk_minimum:
        "PUT" "/api/book/a%2F..%2F..%2F..%2Fb" r#"{"title":"new"}"#;
    test_a_put_on_the_query_address_is_refused_under_the_disk_minimum:
        "PUT" "/api/query" r#"[{"id":"d1"}]"#;
    test_a_put_on_the_security_logbook_address_is_refused_under_the_disk_minimum:
        "PUT" "/api/security/logbook" r#"{"title":"new"}"#;
}

refused_while_the_disk_fails! {
    test_a_delete_of_a_type_with_an_encoded_slash_is_refused_while_the_disk_fails:
        "/api/a%2F..%2F..%2Fb";
    test_a_delete_in_a_type_with_an_encoded_slash_is_refused_while_the_disk_fails:
        "/api/a%2F..%2F..%2Fb/d1";
    test_a_delete_of_an_id_with_an_encoded_slash_is_refused_while_the_disk_fails:
        "/api/book/a%2F..%2F..%2F..%2Fb";
    test_a_delete_on_the_query_address_is_refused_while_the_disk_fails:
        "/api/query";
    test_a_delete_on_the_security_logbook_address_is_refused_while_the_disk_fails:
        "/api/security/logbook";
    test_a_delete_of_a_key_with_an_encoded_slash_is_refused_while_the_disk_fails:
        "/kv/a%2F..%2F..%2Fb";
}

#[test]
fn test_a_put_on_the_query_address_over_the_reference_limit_writes_nothing() {
    let _setup = crate::hook::setup(false);
    let kept = Map::from([
        ("id".to_string(), Value::String("q1".to_string())),
        ("title".to_string(), Value::String("kept".to_string())),
    ]);
    assert!(api::write_entity(b"query", &mut kept.clone()).is_empty());
    assert_eq!(api::take_write_failure(), None);
    let before = api::read_entity_by_id(b"query", b"q1");
    assert!(before.is_some());
    let links: Vec<String> = (0..=MAX_REFERENCES)
        .map(|i| format!(r#"{{"@entity":"users","id":"u{i}"}}"#))
        .collect();
    let body = format!(r#"[{{"id":"q1","links":[{}]}}]"#, links.join(","));
    let h = boot::new_http_handler(boot::new_router());

    let got = send(&h, "PUT", "/api/query", &body);

    assert_eq!(got, (400, TOO_MANY.to_string()));
    assert_eq!(api::read_entity_by_id(b"query", b"q1"), before);
    assert_eq!(api::count_entities(b"users"), 0);
}

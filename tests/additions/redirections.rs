use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use elysiandb::api;
use elysiandb::boot;
use elysiandb::gocompat::json;
use elysiandb::httpd::{Request, RequestCtx};
use elysiandb::security::{self, BasicUser, Role};
use elysiandb::storage;

use crate::delete_requests::{Library, path_of, start};

const HOUR: Duration = Duration::from_secs(3600);
const BODY: &str = r#"{"id":"new","title":"changed"}"#;
const TITLE_SCHEMA: &str = r#"{"fields":{"title":{"type":"string","required":true}}}"#;
const NUMBER_SCHEMA: &str = r#"{"fields":{"title":{"type":"number","required":true}}}"#;
const READS: [&str; 10] = [
    "/api/book",
    "/api/book.",
    "/api/client",
    "/api/l'art",
    "/api/l%27art",
    "/api/book/schema",
    "/api/client/schema",
    "/api/entity/types/name",
    "/kv/a(1)",
    "/kv/a%281%29",
];

fn library() -> Library {
    let s = start();
    for (name, id) in [
        ("book", "1"),
        ("book", "b1"),
        ("book.", "1"),
        ("client", "1"),
        ("client", "c1"),
    ] {
        s.must(
            200,
            "POST",
            &format!("/api/{name}"),
            &format!(r#"{{"id":"{id}","title":"kept"}}"#),
        );
    }
    s
}

fn read(s: &Library, addresses: &[&str]) -> Vec<(u16, String)> {
    addresses
        .iter()
        .map(|address| {
            let got = s.send("GET", address, "");
            (got.status, got.text())
        })
        .collect()
}

fn content(s: &Library) -> Vec<(u16, String)> {
    s.must(200, "GET", "/api/client/c1", "");
    read(s, &READS)
}

fn assert_answered_without_redirection(method: &str, address: &str, status: u16) {
    let s = library();
    let before = content(&s);
    let body = if method == "GET" { "" } else { BODY };
    let got = s.send(method, address, body);
    let location = got.header("Location").unwrap_or("").to_string();
    if let Some(target) = path_of(&location) {
        s.send(method, target, body);
    }
    assert_eq!(
        (got.status, location, content(&s)),
        (status, String::new(), before),
        "{method} {address}"
    );
}

macro_rules! answers {
    ($($name:ident: $method:literal $address:literal => $status:literal;)*) => {
        $(
            #[test]
            fn $name() {
                assert_answered_without_redirection($method, $address, $status);
            }
        )*
    };
}

answers! {
    put_with_encoded_slashes_and_trailing_slash_is_not_found:
        "PUT" "/api/x%2F..%2Fbook/b1/" => 404;
    put_encoded_twice_with_double_leading_slash_is_not_found:
        "PUT" "//api/x%252F..%252Fbook/b1" => 404;
    put_with_encoded_slash_type_and_trailing_slash_is_not_found:
        "PUT" "/api/book%2Fb1/" => 404;
    put_with_final_dot_and_double_leading_slash_is_not_found:
        "PUT" "//api/book/1." => 404;
    put_with_encoded_id_and_trailing_slash_is_not_found:
        "PUT" "/api/book/..%2Fclient%2Fc1/" => 404;
    put_with_encoded_id_and_double_leading_slash_is_not_found:
        "PUT" "//api/book/..%2Fclient%2F1" => 404;
    post_with_parent_segment_is_not_found:
        "POST" "/api/x/../book" => 404;
    post_with_encoded_slash_in_the_type_is_not_allowed:
        "POST" "/api/book/..%2Fclient" => 405;
    post_with_final_dot_and_double_leading_slash_is_not_found:
        "POST" "//api/book." => 404;
    get_encoded_twice_with_double_leading_slash_is_not_found:
        "GET" "//api/x%252F%252E%252E%252Fbook/b1" => 404;
    get_with_parent_segment_is_not_found:
        "GET" "/api/book/../security/user" => 404;
    get_with_encoded_parent_segment_is_not_found:
        "GET" "/api/book/%2e%2e/security/user" => 404;
    get_with_encoded_parent_segment_and_trailing_slash_is_not_found:
        "GET" "/api/book/%2e%2e/" => 404;
    get_with_encoded_id_and_trailing_slash_is_not_found:
        "GET" "/api/book/..%2Fclient%2Fc1/" => 404;
    put_with_final_current_segment_and_slash_is_not_found:
        "PUT" "/api/book/./" => 404;
    put_with_doubled_inner_slash_is_not_found:
        "PUT" "/api//book/1" => 404;
    put_of_a_key_with_doubled_inner_slash_is_not_found:
        "PUT" "/kv//a" => 404;
    put_with_parent_segment_is_not_found:
        "PUT" "/api/book/../client/1" => 404;
    put_with_encoded_type_and_trailing_slash_is_not_found:
        "PUT" "/api/book/..%2Fclient/" => 404;
    put_with_encoded_type_and_double_leading_slash_is_not_found:
        "PUT" "//api/book/..%2Fclient" => 404;
    put_of_a_key_with_brackets_and_double_leading_slash_is_not_found:
        "PUT" "//kv/a(1)" => 404;
    put_of_a_schema_address_in_capitals_with_double_leading_slash_is_not_found:
        "PUT" "//api/book/SCHEMA" => 404;
    put_with_upper_case_api_is_not_found:
        "PUT" "/API/book" => 404;
    put_with_lower_case_hexadecimal_and_trailing_slash_is_not_found:
        "PUT" "/api/caf%c3%a9/b1/" => 404;
    post_with_doubled_inner_slash_is_not_allowed:
        "POST" "/api//book" => 405;
    post_with_a_quote_and_trailing_slash_is_not_found:
        "POST" "/api/l'art/" => 404;
    post_with_upper_case_api_is_not_found:
        "POST" "/API/book" => 404;
    post_with_encoded_type_and_trailing_slash_is_not_found:
        "POST" "/api/book/..%2Fclient/" => 404;
    post_with_encoded_type_and_double_leading_slash_is_not_found:
        "POST" "//api/book/..%2Fclient" => 404;
    get_with_upper_case_api_is_not_found:
        "GET" "/API/book" => 404;
    get_with_an_encoded_query_and_double_leading_slash_is_not_found:
        "GET" "//api/book/%3Flimit%3D1000" => 404;
    get_with_an_encoded_slash_id_and_trailing_slash_is_not_found:
        "GET" "/api/book/%2F/" => 404;
    get_with_lower_case_hexadecimal_and_trailing_slash_is_not_found:
        "GET" "/api/caf%c3%a9/b1/" => 404;
    get_with_a_lower_case_hexadecimal_id_and_trailing_slash_is_not_found:
        "GET" "/api/book/caf%c3%a9/" => 404;
    get_with_an_encoded_at_sign_and_trailing_slash_is_not_found:
        "GET" "/api/book/a%40b.c/" => 404;
    get_with_a_prefixed_path_and_an_address_in_the_query_is_not_found:
        "GET" "//x/api/book?u=https://y" => 404;
    get_with_a_leading_segment_and_outer_slashes_is_not_found:
        "GET" "//e.com/api/book/?u=https://y" => 404;
    post_with_a_leading_segment_and_outer_slashes_is_not_found:
        "POST" "//e.com/api/book/?u=https://y" => 404;
    put_on_a_type_with_a_doubled_inner_slash_is_not_found:
        "PUT" "/api//book" => 404;
    post_of_a_document_with_a_doubled_inner_slash_is_not_found:
        "POST" "/api//book/1" => 404;
    delete_of_a_type_with_a_doubled_inner_slash_is_not_found:
        "DELETE" "/api//book" => 404;
    delete_of_a_document_with_a_doubled_inner_slash_is_not_found:
        "DELETE" "/api//book/1" => 404;
    patch_with_encoded_id_and_trailing_slash_is_not_found:
        "PATCH" "/api/book/..%2Fclient%2Fc1/" => 404;
    patch_with_double_leading_slash_is_not_found:
        "PATCH" "//api/book/1" => 404;
    patch_on_a_document_is_not_allowed:
        "PATCH" "/api/book/1" => 405;
    delete_with_encoded_id_and_trailing_slash_is_not_found:
        "DELETE" "/api/book/..%2Fclient%2Fc1/" => 404;
    delete_of_the_other_type_with_double_leading_slash_is_not_found:
        "DELETE" "//api/client" => 404;
}

fn assert_redirected(method: &str, address: &str, status: u16, target: &str) {
    let s = library();
    let body = if method == "GET" { "" } else { BODY };
    let got = s.send(method, address, body);
    let expected = format!("http://{}{target}", s.addr);
    assert_eq!(
        (got.status, got.header("Location")),
        (status, Some(expected.as_str())),
        "{method} {address}"
    );
}

macro_rules! redirects {
    ($($name:ident: $method:literal $address:literal => $status:literal $target:literal;)*) => {
        $(
            #[test]
            fn $name() {
                assert_redirected($method, $address, $status, $target);
            }
        )*
    };
}

redirects! {
    get_with_trailing_slash_is_redirected:
        "GET" "/api/book/" => 301 "/api/book";
    get_with_double_leading_slash_is_redirected:
        "GET" "//api/book" => 301 "/api/book";
    put_with_upper_case_hexadecimal_and_trailing_slash_is_redirected:
        "PUT" "/api/caf%C3%A9/b1/" => 308 "/api/caf%C3%A9/b1";
    post_with_upper_case_hexadecimal_and_trailing_slash_is_redirected:
        "POST" "/api/caf%C3%A9/" => 308 "/api/caf%C3%A9";
    get_with_an_encoded_question_mark_is_redirected:
        "GET" "//api/book/%3Fx" => 301 "/api/book/%3Fx";
    put_with_an_encoded_question_mark_is_redirected:
        "PUT" "//api/book%3Fa/b1" => 308 "/api/book%3Fa/b1";
    get_of_a_document_keeps_a_double_slash_in_the_query:
        "GET" "/api/book/1/?x=a//b" => 301 "/api/book/1?x=a//b";
    put_of_a_document_keeps_a_double_slash_in_the_query:
        "PUT" "/api/book/1/?x=a//b" => 308 "/api/book/1?x=a//b";
    post_keeps_a_double_slash_in_the_query:
        "POST" "/api/book/?x=a//b" => 308 "/api/book?x=a//b";
    get_keeps_a_double_slash_in_the_query:
        "GET" "/api/book/?x=a//b" => 301 "/api/book?x=a//b";
    get_with_a_double_leading_slash_keeps_a_double_slash_in_the_query:
        "GET" "//api/book/?x=a//b" => 301 "/api/book?x=a//b";
    get_keeps_a_host_in_the_query:
        "GET" "/api/book/?x=//e.com/a" => 301 "/api/book?x=//e.com/a";
    get_with_a_double_leading_slash_keeps_a_host_in_the_query:
        "GET" "//api/book/?x=//e.com/a" => 301 "/api/book?x=//e.com/a";
    get_keeps_an_address_in_the_query:
        "GET" "/api/book/?x=https://e.com/a" => 301 "/api/book?x=https://e.com/a";
    put_with_a_double_leading_slash_keeps_the_query:
        "PUT" "//api/book/1?x=a//b" => 308 "/api/book/1?x=a//b";
    post_with_a_double_leading_slash_keeps_the_query:
        "POST" "//api/book?x=//e.com/a" => 308 "/api/book?x=//e.com/a";
    put_keeps_an_address_in_the_query:
        "PUT" "/api/book/1/?x=https://e.com/a" => 308 "/api/book/1?x=https://e.com/a";
    post_reset_with_a_trailing_slash_is_redirected:
        "POST" "/reset/" => 308 "/reset";
    get_with_a_double_leading_slash_keeps_an_address_in_the_query:
        "GET" "//api/book/?x=https://e.com/a" => 301 "/api/book?x=https://e.com/a";
    put_with_outer_slashes_keeps_an_address_in_the_query:
        "PUT" "//api/book/?x=https://e.com/a" => 308 "/api/book?x=https://e.com/a";
    post_with_outer_slashes_keeps_an_address_in_the_query:
        "POST" "//api/book/?x=https://e.com/a" => 308 "/api/book?x=https://e.com/a";
    put_with_a_double_leading_slash_keeps_an_address_in_the_query:
        "PUT" "//api/book/1?x=https://e.com/a" => 308 "/api/book/1?x=https://e.com/a";
    post_with_a_double_leading_slash_keeps_an_address_in_the_query:
        "POST" "//api/book?x=https://e.com/a" => 308 "/api/book?x=https://e.com/a";
}

#[test]
fn the_admin_address_without_a_trailing_slash_is_redirected() {
    let _setup = crate::hook::setup_with(|cfg| cfg.admin_ui.enabled = true);
    let router = boot::new_router();
    let mut request = Request::new();
    request.header.set_method("GET");
    request.set_request_uri("/admin");
    request.header.set_host("h");
    let mut ctx = RequestCtx::new();
    ctx.init(&request, None);

    router.handler(&mut ctx);

    assert_eq!(
        (
            ctx.response.status_code(),
            ctx.response.header.peek("Location")
        ),
        (301, b"http://h/admin/".as_slice())
    );
}

#[test]
fn a_type_read_with_a_trailing_slash_answers_the_same_once_followed() {
    let s = start();
    s.must(200, "POST", "/api/battle_edge_slash", r#"{"id":"1"}"#);
    let direct = s.must(200, "GET", "/api/battle_edge_slash", "");

    let first = s.send("GET", "/api/battle_edge_slash/", "");

    assert_eq!(first.status, 301);
    let target = first.header("Location").and_then(path_of).expect("target");
    let followed = s.must(200, "GET", target, "");
    assert_eq!(followed.text(), direct.text());
}

#[test]
fn an_object_sent_to_a_type_with_a_trailing_slash_is_refused_once_followed() {
    let s = start();
    s.must(200, "POST", "/api/books", r#"{"id":"1","title":"kept"}"#);
    let before = s.must(200, "GET", "/api/books", "").text();

    let first = s.send("PUT", "/api/books/", r#"{"id":"1","title":"changed"}"#);

    assert_eq!(first.status, 308);
    let target = first.header("Location").and_then(path_of).expect("target");
    s.must(400, "PUT", target, r#"{"id":"1","title":"changed"}"#);
    assert_eq!(s.must(200, "GET", "/api/books", "").text(), before);
}

#[test]
fn a_type_stays_after_a_delete_with_a_trailing_slash() {
    let s = start();
    s.must(200, "POST", "/api/books", r#"{"id":"1","title":"kept"}"#);
    let before = s.must(200, "GET", "/api/books", "").text();

    s.must(404, "DELETE", "/api/books/", "");

    assert_eq!(s.must(200, "GET", "/api/books", "").text(), before);
}

fn library_with_keys() -> Library {
    let s = library();
    s.must(200, "POST", "/api/livres", r#"{"id":"1","title":"kept"}"#);
    for key in ["a1", "a2"] {
        s.must(204, "PUT", &format!("/kv/{key}"), "v");
        s.must(200, "GET", &format!("/kv/{key}"), "");
    }
    s
}

type Stored = (Vec<Option<Vec<u8>>>, Vec<Option<json::Map>>, Vec<Vec<u8>>);

fn stored() -> Stored {
    let keys = ["a1", "a2"]
        .iter()
        .map(|key| storage::get_by_key(key.as_bytes()).ok())
        .collect();
    let documents = [("book", "1"), ("client", "c1"), ("livres", "1")]
        .iter()
        .map(|(name, id)| api::read_entity_by_id(name.as_bytes(), id.as_bytes()))
        .collect();
    (keys, documents, api::list_public_entity_types())
}

fn assert_all_stored(found: &Stored) {
    assert_eq!(found.0, vec![Some(b"v".to_vec()); 2]);
    assert!(found.1.iter().all(Option::is_some), "{:?}", found.1);
}

#[test]
fn keys_remain() {
    let s = library_with_keys();
    let before = stored();
    assert_all_stored(&before);

    for address in ["/api/livres/..%2F..%2Freset/", "/api/book/..%2F..%2Freset/"] {
        for method in ["POST", "DELETE"] {
            let got = s.send(method, address, "");
            let location = got.header("Location").map(str::to_string);
            if let Some(target) = location.as_deref().and_then(path_of) {
                s.send(method, target, "");
            }
            assert_eq!(stored(), before, "{method} {address}");
            assert_eq!((got.status, location), (404, None), "{method} {address}");
        }
    }

    s.must(200, "POST", "/reset", "");
    assert_eq!(stored().0, vec![None, None]);
}

fn answer_to(s: &Library, method: &str, address: &str, host: Option<&str>) -> String {
    let mut request = format!("{method} {address} HTTP/1.1\r\n");
    if let Some(host) = host {
        request.push_str(&format!("Host: {host}\r\n"));
    }
    request.push_str(&format!(
        "Cookie: {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        s.cookie
    ));

    let mut conn = TcpStream::connect(s.addr).expect("connect");
    conn.set_read_timeout(Some(Duration::from_secs(20)))
        .expect("read timeout");
    conn.write_all(request.as_bytes()).expect("write");
    let mut answer = Vec::new();
    conn.read_to_end(&mut answer).expect("read");

    String::from_utf8_lossy(&answer).into_owned()
}

#[test]
fn a_post_on_a_prefixed_reset_address_is_not_found_and_keys_remain() {
    let s = library_with_keys();
    let before = stored();
    assert_all_stored(&before);

    for host in [Some("h"), None] {
        let answer = answer_to(&s, "POST", "//x/reset?u=https://y", host);

        assert!(answer.starts_with("HTTP/1.1 404 "), "{host:?} {answer}");
        assert!(!answer.contains("\r\nLocation:"), "{host:?} {answer}");
        assert_eq!(stored(), before, "{host:?}");
    }
}

#[test]
fn get_of_a_full_address_is_served() {
    let s = library();

    for host in [Some("h"), None] {
        let answer = answer_to(&s, "GET", "http://machine/api/book", host);

        assert!(answer.starts_with("HTTP/1.1 200 "), "{host:?} {answer}");
        assert!(answer.contains(r#""id":"b1""#), "{host:?} {answer}");
    }
}

fn assert_read_as_sent(id: &str) {
    let s = library();
    s.must(
        200,
        "POST",
        "/api/book",
        &format!(r#"{{"id":"{id}","title":"dotted"}}"#),
    );

    let got = s.send("GET", &format!("/api/book/{id}"), "");

    assert_eq!((got.status, got.header("Location")), (200, None));
    assert!(
        got.text().contains(&format!(r#""id":"{id}""#)),
        "{}",
        got.text()
    );
}

#[test]
fn get_of_a_document_with_a_two_dot_id_is_served() {
    assert_read_as_sent("..");
}

#[test]
fn get_of_a_document_with_a_one_dot_id_is_served() {
    assert_read_as_sent(".");
}

type Case = (
    &'static str,
    &'static str,
    &'static str,
    u16,
    Option<&'static str>,
);

const CASES: [Case; 11] = [
    ("PUT", "/api/book/..%2Fclient%2Fc1/", BODY, 404, None),
    ("PUT", "//api/book/..%2Fclient%2Fc1", BODY, 404, None),
    ("PUT", "/api/book/../client/1", BODY, 404, None),
    ("POST", "/api/book/..%2Fclient", BODY, 405, None),
    (
        "PUT",
        "/api/book/1/?x=a//b",
        BODY,
        308,
        Some("/api/book/1?x=a//b"),
    ),
    ("PUT", "//kv/a(1)", BODY, 404, None),
    ("POST", "/api/l'art/", BODY, 404, None),
    ("PUT", "//api/book/SCHEMA", NUMBER_SCHEMA, 404, None),
    ("PATCH", "/api/book/..%2Fclient%2Fc1/", BODY, 404, None),
    ("DELETE", "/api/book/..%2Fclient%2Fc1/", "", 404, None),
    ("DELETE", "//api/client", "", 404, None),
];

const OTHER_DOCUMENTS: [&str; 3] = ["/api/client", "/api/client/1", "/api/client/c1"];
const NAMES_AND_KEYS: [&str; 3] = ["/api/entity/types/name", "/kv/a(1)", "/kv/a%281%29"];
const SCHEMAS: [&str; 2] = ["/api/book/schema", "/api/client/schema"];

fn library_with_schemas() -> Library {
    let s = library();
    for name in ["book", "client"] {
        s.must(200, "PUT", &format!("/api/{name}/schema"), TITLE_SCHEMA);
    }
    s
}

fn limited_account(s: &Library) -> String {
    if !security::basic_user_exists(b"limited") {
        security::create_basic_user(&BasicUser {
            username: b"limited".to_vec(),
            password: b"limited-password".to_vec(),
            role: Role::admin(),
        })
        .expect("account");
    }
    elysiandb::acl::init_acl().expect("access lists");
    elysiandb::acl::update_acl_entity_for_username(
        b"client",
        b"limited",
        elysiandb::acl::new_permissions(),
    )
    .expect("access list");
    let session = security::create_session(b"limited", Role::admin(), HOUR).expect("session");
    let cookie = format!("{}={}", security::SESSION_COOKIE_NAME, session.id);
    let refused = s.send_with(&cookie, "PUT", "/api/client/c1", BODY);
    assert_eq!(refused.status, 403, "{}", refused.text());
    cookie
}

fn assert_unchanged_after_each_case(s: &Library, cookie: &str, reads: &[&str]) {
    let before = read(s, reads);
    for (method, address, body, _, _) in CASES {
        let got = s.send_with(cookie, method, address, body);
        if let Some(target) = got.header("Location").and_then(path_of) {
            s.send_with(cookie, method, target, body);
        }
        assert_eq!(read(s, reads), before, "{method} {address}");
    }
}

fn assert_each_case_answer(s: &Library, cookie: &str) {
    for (method, address, body, status, target) in CASES {
        let got = s.send_with(cookie, method, address, body);
        let expected = target.map(|target| format!("http://{}{target}", s.addr));
        assert_eq!(
            (got.status, got.header("Location")),
            (status, expected.as_deref()),
            "{method} {address}"
        );
    }
}

#[test]
fn documents_of_the_other_type_stay_as_written() {
    let s = library_with_schemas();
    assert_unchanged_after_each_case(&s, &s.cookie, &OTHER_DOCUMENTS);
}

#[test]
fn each_address_gets_its_answer_on_the_requested_host() {
    let s = library_with_schemas();
    assert_each_case_answer(&s, &s.cookie);
}

#[test]
fn no_other_type_or_key_is_stored() {
    let s = library_with_schemas();
    assert_unchanged_after_each_case(&s, &s.cookie, &NAMES_AND_KEYS);
}

#[test]
fn the_schemas_stay() {
    let s = library_with_schemas();
    assert_unchanged_after_each_case(&s, &s.cookie, &SCHEMAS);
}

#[test]
fn documents_of_the_other_type_stay_as_written_for_a_limited_account() {
    let s = library_with_schemas();
    let cookie = limited_account(&s);
    assert_unchanged_after_each_case(&s, &cookie, &OTHER_DOCUMENTS);
}

#[test]
fn each_address_gets_its_answer_for_a_limited_account() {
    let s = library_with_schemas();
    let cookie = limited_account(&s);
    assert_each_case_answer(&s, &cookie);
}

#[test]
fn no_other_type_or_key_is_stored_for_a_limited_account() {
    let s = library_with_schemas();
    let cookie = limited_account(&s);
    assert_unchanged_after_each_case(&s, &cookie, &NAMES_AND_KEYS);
}

#[test]
fn the_schemas_stay_for_a_limited_account() {
    let s = library_with_schemas();
    let cookie = limited_account(&s);
    assert_unchanged_after_each_case(&s, &cookie, &SCHEMAS);
}

const DOUBLED_SLASH_CASES: [(&str, &str, u16); 6] = [
    ("PUT", "/api//book", 404),
    ("POST", "/api//book", 405),
    ("DELETE", "/api//book", 404),
    ("PUT", "/api//book/1", 404),
    ("POST", "/api//book/1", 404),
    ("DELETE", "/api//book/1", 404),
];

#[test]
fn types_documents_and_schemas_stay_after_writes_with_a_doubled_inner_slash() {
    let s = library_with_schemas();
    s.must(200, "POST", "/api/book", r#"{"id":"book","title":"kept"}"#);
    s.must(200, "GET", "/api/book/1", "");
    let types = api::list_public_entity_types();
    assert!(!types.iter().any(Vec::is_empty), "{types:?}");
    let before = content(&s);
    for (method, address, status) in DOUBLED_SLASH_CASES {
        let body = if method == "DELETE" { "" } else { BODY };
        let got = s.send(method, address, body);
        assert_eq!(
            (got.status, got.header("Location")),
            (status, None),
            "{method} {address}"
        );
        assert_eq!(content(&s), before, "{method} {address}");
        assert_eq!(api::list_public_entity_types(), types, "{method} {address}");
    }
}

fn begin(s: &Library) -> String {
    let got = s.must(200, "POST", "/api/tx/begin", "");
    let value = json::unmarshal_value(&got.body).expect("JSON");
    value
        .as_object()
        .and_then(|object| object.get("transaction_id"))
        .and_then(|id| id.as_str())
        .expect("transaction id")
        .to_string()
}

const TRANSACTION_CASES: [(&str, &str, u16, Option<&str>); 17] = [
    ("POST", "//api/tx/begin", 308, Some("/api/tx/begin")),
    ("POST", "/api/tx/begin/", 308, Some("/api/tx/begin")),
    ("POST", "/API/tx/begin", 404, None),
    (
        "POST",
        "/api/tx/{t}/entity/book/",
        308,
        Some("/api/tx/{t}/entity/book"),
    ),
    ("POST", "//api/tx/{t}/entity/book%2F..%2Fclient", 404, None),
    ("POST", "/api/tx/{t}/entity/book/../client", 404, None),
    (
        "PUT",
        "//api/tx/{t}/entity/book/..%2Fclient%2Fc1",
        404,
        None,
    ),
    (
        "PUT",
        "/api/tx/{t}/entity/book/..%2Fclient%2Fc1/",
        404,
        None,
    ),
    (
        "PUT",
        "/api/tx/{t}/entity/book/1/",
        308,
        Some("/api/tx/{t}/entity/book/1"),
    ),
    ("DELETE", "/api/tx/{t}/entity/book/1/", 404, None),
    ("DELETE", "//api/tx/{t}/entity/client/c1", 404, None),
    ("PATCH", "/api/tx/{t}/entity/book/1/", 404, None),
    ("POST", "/api/tx/{t}/COMMIT", 404, None),
    ("POST", "/API/tx/{t}/commit", 404, None),
    (
        "POST",
        "//api/tx/{t}/commit",
        308,
        Some("/api/tx/{t}/commit"),
    ),
    (
        "POST",
        "/api/tx/{t}/commit/",
        308,
        Some("/api/tx/{t}/commit"),
    ),
    (
        "POST",
        "/api/tx/{t}/rollback/",
        308,
        Some("/api/tx/{t}/rollback"),
    ),
];

#[test]
fn transaction_addresses_get_their_answers() {
    let s = library();
    let before = read(&s, &OTHER_DOCUMENTS);
    for (method, address, status, target) in TRANSACTION_CASES {
        let id = begin(&s);
        let address = address.replace("{t}", &id);
        let body = if method == "DELETE" { "" } else { BODY };

        let got = s.send(method, &address, body);

        let expected =
            target.map(|target| format!("http://{}{}", s.addr, target.replace("{t}", &id)));
        assert_eq!(
            (got.status, got.header("Location")),
            (status, expected.as_deref()),
            "{method} {address}"
        );
        if let Some(target) = got.header("Location").and_then(path_of) {
            s.send(method, target, body);
        }
        s.send("POST", &format!("/api/tx/{id}/commit"), "");
        assert_eq!(read(&s, &OTHER_DOCUMENTS), before, "{method} {address}");
    }
}

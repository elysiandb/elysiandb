use elysiandb::configuration::Config;

use crate::harness::{ApiServer, start_admin_session};

const TYPES: [&str; 3] = ["book", "book.", "a"];

const KEYS: [&str; 2] = ["a1", "a2"];

fn library() -> ApiServer {
    let configure = |cfg: &mut Config| {
        cfg.api.cache.enabled = false;
    };
    let s = start_admin_session(Some(&configure));
    for (name, id) in [
        ("book", "1"),
        ("book", "1."),
        ("book", "2"),
        ("book.", "1"),
        ("a", "b"),
    ] {
        s.must_do(
            200,
            "POST",
            &format!("/api/{name}"),
            format!(r#"{{"id":"{id}"}}"#),
            &[],
        );
    }
    for key in KEYS {
        s.must_do(204, "PUT", &format!("/kv/{key}"), "v", &[]);
    }
    s
}

fn content(s: &ApiServer) -> Vec<String> {
    let mut out = Vec::new();
    for name in TYPES {
        let mut ids = s
            .must_do(200, "GET", &format!("/api/{name}"), "", &[])
            .ids();
        ids.sort();
        out.push(format!("{name}: {}", ids.join(" ")));
    }
    for key in KEYS {
        out.push(format!(
            "{key}: {}",
            s.do_("GET", &format!("/kv/{key}"), "", &[]).status
        ));
    }
    out
}

fn path_of(location: &str) -> Option<&str> {
    let rest = location.strip_prefix("http://")?;
    rest.find('/').map(|start| &rest[start..])
}

fn assert_not_found_and_untouched(address: &str) {
    let s = library();
    let before = content(&s);
    let got = s.do_("DELETE", address, "", &[]);
    let location = got.header("Location");
    if let Some(target) = path_of(&location) {
        s.do_("DELETE", target, "", &[]);
    }
    assert_eq!(
        (got.status, location, content(&s)),
        (404, String::new(), before),
        "DELETE {address}"
    );
}

macro_rules! delete_answers_not_found {
    ($($name:ident: $address:literal;)*) => {
        $(
            #[test]
            fn $name() {
                assert_not_found_and_untouched($address);
            }
        )*
    };
}

delete_answers_not_found! {
    delete_type_with_trailing_slash: "/api/book/";
    delete_type_with_two_trailing_slashes: "/api/book//";
    delete_type_followed_by_a_parent_segment: "/api/book/x/..";
    delete_type_with_upper_case_api: "/API/book";
    delete_type_with_trailing_slash_and_query: "/api/book/?a=1";
    delete_type_with_trailing_slash_and_bare_query: "/api/book/?1";
    delete_dotted_type_with_double_leading_slash: "//api/book.";
    delete_dotted_type_with_upper_case_api: "/API/book.";
    delete_dotted_id_with_double_leading_slash: "//api/book/1.";
    delete_encoded_slash_type_with_trailing_slash: "/api/a%2Fb/";
    delete_type_with_double_leading_slash: "//api/book";
    delete_id_with_doubled_inner_slash: "//api//book/1";
    delete_hook_parent_segment_with_double_leading_slash: "//api/hook/../book";
    delete_parent_segment_id_with_double_leading_slash: "//api/book/..";
    delete_encoded_parent_segment_with_double_leading_slash: "//api/book/%2e%2e";
    delete_encoded_digit_id_with_double_leading_slash: "//api/book/%31";
    delete_encoded_slashes_id_with_double_leading_slash: "//api/book/x%2F..%2F5";
    delete_raw_accented_id_with_double_leading_slash: "//api/book/é";
    delete_prefixed_path_with_double_leading_slash: "//x/api/book/1";
    delete_key_pattern_with_double_leading_slash: "//kv/a*";
    delete_id_with_double_leading_slash: "//api/book/1";
    delete_id_with_triple_leading_slash: "///api/book/1";
    delete_id_with_upper_case_api: "/API/book/1";
    delete_id_with_double_leading_slash_and_query: "//api/book/1?x=//y";
    delete_account_with_double_leading_slash: "//api/security/user/ann";
    delete_hook_with_double_leading_slash: "//api/hook/book/h1";
    delete_transaction_write_with_double_leading_slash: "//api/tx/t1/entity/book/1";
    delete_type_with_current_segment: "/api/book/.";
    delete_type_with_doubled_inner_slash: "/api//book";
    delete_type_with_encoded_current_segment: "/api/book/%2E";
}

#[test]
fn delete_on_an_exact_address_removes_what_it_names() {
    let s = library();
    s.must_do(204, "DELETE", "/api/book/1", "", &[]);
    assert_eq!(content(&s)[0], "book: 1. 2");
    s.must_do(204, "DELETE", "/api/book", "", &[]);
    assert_eq!(content(&s)[..3], ["book: ", "book.: 1", "a: b"]);
    s.must_do(204, "DELETE", "/kv/a*", "", &[]);
    assert_eq!(content(&s)[3..], ["a1: 404", "a2: 404"]);
}

#[test]
fn get_put_and_post_keep_their_redirections() {
    let s = library();
    let addresses = [
        ("/api/book/", "/api/book"),
        ("/api/book/?a=1", "/api/book?a=1"),
        ("/API/book", "/api/book"),
        ("//api/book", "/api/book"),
        ("/api/book/1/", "/api/book/1"),
    ];
    for (method, status) in [("GET", 301), ("PUT", 308), ("POST", 308)] {
        for (address, target) in addresses {
            if method == "POST" && target.ends_with("/1") {
                continue;
            }
            let got = s.do_(method, address, "", &[]);
            assert_eq!(
                (got.status, got.header("Location")),
                (status, format!("http://test{target}")),
                "{method} {address}"
            );
        }
    }
}

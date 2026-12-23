use std::net::SocketAddr;
use std::thread::JoinHandle;
use std::time::Duration;

use elysiandb::boot;
use elysiandb::gocompat::json;
use elysiandb::httpd::{Server, ServerConfig, bind_tcp4};
use elysiandb::security::{self, BasicUser, Role};

use crate::http::{Client, Response};

const HOUR: Duration = Duration::from_secs(3600);
const WAIT: Duration = Duration::from_secs(10);
const USERNAME: &str = "keeper";
const PASSWORD: &str = "keeper-password";
const TYPES: [&str; 3] = ["book", "book.", "a"];
const KEYS: [&str; 2] = ["a1", "a2"];

pub(crate) struct Library {
    server: Server,
    pub(crate) addr: SocketAddr,
    thread: Option<JoinHandle<std::io::Result<()>>>,
    client: Client,
    pub(crate) cookie: String,
    _setup: crate::hook::Setup,
}

impl Drop for Library {
    fn drop(&mut self) {
        self.client.close_idle_connections();
        let _ = self.server.shutdown_with_timeout(Duration::from_secs(5));
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Library {
    pub(crate) fn send(&self, method: &str, target: &str, body: &str) -> Response {
        self.send_with(&self.cookie, method, target, body)
    }

    pub(crate) fn send_with(
        &self,
        cookie: &str,
        method: &str,
        target: &str,
        body: &str,
    ) -> Response {
        let mut headers = vec![("Cookie", cookie)];
        if method != "GET" {
            headers.push(("Content-Type", "application/json"));
        }
        self.client
            .request(method, target, &headers, body.as_bytes(), usize::MAX)
            .unwrap_or_else(|e| panic!("{method} {target} failed: {e}"))
    }

    pub(crate) fn must(&self, status: u16, method: &str, target: &str, body: &str) -> Response {
        let got = self.send(method, target, body);
        assert_eq!(got.status, status, "{method} {target}: {}", got.text());
        got
    }
}

pub(crate) fn start() -> Library {
    let setup = crate::hook::setup_with(|cfg| {
        cfg.stats.enabled = true;
        cfg.security.authentication.enabled = true;
        cfg.security.authentication.mode = "user".to_string();
        cfg.security.authentication.token = "test-token".to_string();
        cfg.api.schema.enabled = true;
        cfg.api.schema.strict = true;
        cfg.api.hooks.enabled = true;
    });
    security::reset_login_attempts();
    elysiandb::hook::init_hooks();
    if !security::basic_user_exists(USERNAME.as_bytes()) {
        security::create_basic_user(&BasicUser {
            username: USERNAME.as_bytes().to_vec(),
            password: PASSWORD.as_bytes().to_vec(),
            role: Role::admin(),
        })
        .expect("account");
    }
    if let Err(err) = elysiandb::acl::init_acl() {
        panic!("cannot initialise the access lists: {err:?}");
    }
    let session =
        security::create_session(USERNAME.as_bytes(), Role::admin(), HOUR).expect("session");
    let cookie = format!("{}={}", security::SESSION_COOKIE_NAME, session.id);

    let ln = bind_tcp4("127.0.0.1:0").expect("bind");
    let addr = ln.local_addr().expect("local addr");
    let server = Server::new(ServerConfig::new(
        boot::new_http_handler(boot::new_router()),
    ));
    let s = server.clone();
    let thread = std::thread::spawn(move || s.serve(ln));

    Library {
        server,
        addr,
        thread: Some(thread),
        client: Client::without_cookies(addr, WAIT),
        cookie,
        _setup: setup,
    }
}

fn library() -> Library {
    let s = start();
    for (name, id) in [
        ("book", "1"),
        ("book", "1."),
        ("book", "2"),
        ("book.", "1"),
        ("a", "b"),
    ] {
        s.must(
            200,
            "POST",
            &format!("/api/{name}"),
            &format!(r#"{{"id":"{id}"}}"#),
        );
    }
    for key in KEYS {
        s.must(204, "PUT", &format!("/kv/{key}"), "v");
    }
    s
}

fn content(s: &Library) -> Vec<String> {
    let mut out = Vec::new();
    for name in TYPES {
        let listed = s.must(200, "GET", &format!("/api/{name}"), "");
        let value = json::unmarshal_value(&listed.body)
            .unwrap_or_else(|e| panic!("invalid JSON body {:?}: {e}", listed.text()));
        let mut ids: Vec<&str> = value
            .as_array()
            .unwrap_or_else(|| panic!("expected a JSON array, got {}", listed.text()))
            .iter()
            .filter_map(|item| item.as_object()?.get("id")?.as_str())
            .collect();
        ids.sort();
        out.push(format!("{name}: {}", ids.join(" ")));
    }
    for key in KEYS {
        out.push(format!(
            "{key}: {}",
            s.send("GET", &format!("/kv/{key}"), "").status
        ));
    }
    out
}

pub(crate) fn path_of(location: &str) -> Option<&str> {
    let rest = location.strip_prefix("http://")?;
    rest.find('/').map(|start| &rest[start..])
}

fn assert_not_found_and_untouched(address: &str) {
    let s = library();
    let before = content(&s);
    let got = s.send("DELETE", address, "");
    let location = got.header("Location").unwrap_or("").to_string();
    if let Some(target) = path_of(&location) {
        s.send("DELETE", target, "");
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
    s.must(204, "DELETE", "/api/book/1", "");
    assert_eq!(content(&s)[0], "book: 1. 2");
    s.must(204, "DELETE", "/api/book", "");
    assert_eq!(content(&s)[..3], ["book: ", "book.: 1", "a: b"]);
    s.must(204, "DELETE", "/kv/a*", "");
    assert_eq!(content(&s)[3..], ["a1: 404", "a2: 404"]);
}

#[test]
fn get_put_and_post_keep_their_redirections() {
    let s = library();
    let addresses = [
        ("/api/book/", "/api/book"),
        ("/api/book/?a=1", "/api/book?a=1"),
        ("//api/book", "/api/book"),
        ("/api/book/1/", "/api/book/1"),
    ];
    for (method, status) in [("GET", 301), ("PUT", 308), ("POST", 308)] {
        for (address, target) in addresses {
            if method == "POST" && target.ends_with("/1") {
                continue;
            }
            let got = s.send(method, address, "");
            let expected = format!("http://{}{target}", s.addr);
            assert_eq!(
                (got.status, got.header("Location")),
                (status, Some(expected.as_str())),
                "{method} {address}"
            );
        }
    }
}

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::thread::JoinHandle;
use std::time::Duration;

use elysiandb::boot;
use elysiandb::configuration::StringList;
use elysiandb::gocompat::json::{self, Value};
use elysiandb::httpd::{Server, ServerConfig, bind_tcp4};
use elysiandb::security::{self, BasicUser, Role};

const HOUR: Duration = Duration::from_secs(3600);
const USERNAME: &str = "keeper";
const BASIC: &str = "Basic a2VlcGVyOmtlZXBlci1wYXNzd29yZA==";
const PASSWORD: &str = "keeper-password";
const JSON: &str = "application/json";
const TEXT: &str = "text/plain";
const OTHER: &str = "http://other.test";
const OWN: &str = "http://test";
const FRONT: &str = "https://app.example.test";

struct Running {
    server: Server,
    addr: SocketAddr,
    thread: Option<JoinHandle<std::io::Result<()>>>,
    mode: &'static str,
    cookie: String,
    _setup: crate::hook::Setup,
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.server.shutdown_with_timeout(Duration::from_secs(5));
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn start(mode: &'static str) -> Running {
    start_with(mode, &[])
}

fn start_with(mode: &'static str, origins: &[&str]) -> Running {
    let setup = crate::hook::setup_with(|cfg| {
        cfg.server.http.cors.allowed_origins =
            StringList(Some(origins.iter().map(|o| o.to_string()).collect()));
        cfg.api.hooks.enabled = false;
        cfg.api.schema.enabled = false;
        cfg.security.authentication.enabled = !mode.is_empty();
        cfg.security.authentication.mode = mode.to_string();
    });
    security::reset_login_attempts();
    if !security::basic_user_exists(USERNAME.as_bytes()) {
        security::create_basic_user(&BasicUser {
            username: USERNAME.as_bytes().to_vec(),
            password: PASSWORD.as_bytes().to_vec(),
            role: Role::admin(),
        })
        .expect("account");
    }
    let cookie = if mode == "user" {
        let id =
            security::create_session(USERNAME.as_bytes(), Role::admin(), HOUR).expect("session");
        format!("{}={}", security::SESSION_COOKIE_NAME, id.id)
    } else {
        String::new()
    };

    let ln = bind_tcp4("127.0.0.1:0").expect("bind");
    let addr = ln.local_addr().expect("local addr");
    let server = Server::new(ServerConfig::new(
        boot::new_http_handler(boot::new_router()),
    ));
    let s = server.clone();
    let thread = std::thread::spawn(move || s.serve(ln));

    Running {
        server,
        addr,
        thread: Some(thread),
        mode,
        cookie,
        _setup: setup,
    }
}

impl Running {
    fn exchange(
        &self,
        method: &str,
        target: &str,
        hosts: &[&str],
        headers: &[(&str, &str)],
        body: &str,
    ) -> (u16, String) {
        let answer = self.answer(method, target, hosts, headers, body);
        let status = answer
            .split(' ')
            .nth(1)
            .and_then(|s| s.parse().ok())
            .expect("status");
        let body = answer.split_once("\r\n\r\n").map_or("", |(_, b)| b);

        (status, body.to_string())
    }

    fn answer(
        &self,
        method: &str,
        target: &str,
        hosts: &[&str],
        headers: &[(&str, &str)],
        body: &str,
    ) -> String {
        let mut request = format!("{method} {target} HTTP/1.1\r\n");
        for host in hosts {
            request.push_str(&format!("Host: {host}\r\n"));
        }
        for (name, value) in headers {
            request.push_str(&format!("{name}: {value}\r\n"));
        }
        match self.mode {
            "basic" => request.push_str(&format!("Authorization: {BASIC}\r\n")),
            "user" => request.push_str(&format!("Cookie: {}\r\n", self.cookie)),
            _ => {}
        }
        request.push_str(&format!(
            "Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ));

        let mut conn = TcpStream::connect(self.addr).expect("connect");
        conn.set_read_timeout(Some(Duration::from_secs(20)))
            .expect("read timeout");
        conn.write_all(request.as_bytes()).expect("write");
        let mut answer = Vec::new();
        conn.read_to_end(&mut answer).expect("read");

        String::from_utf8_lossy(&answer).into_owned()
    }

    fn document(&self, id: &str) -> Option<String> {
        let (status, body) = self.exchange("GET", &format!("/api/book/{id}"), &["test"], &[], "");
        (status == 200).then_some(body)
    }

    fn create(
        &self,
        target: &str,
        hosts: &[&str],
        headers: &[(&str, &str)],
        id: &str,
    ) -> (u16, bool) {
        let body = format!(r#"{{"id":"{id}","title":"x"}}"#);
        let (status, _) = self.exchange("POST", target, hosts, headers, &body);
        (status, self.document(id).is_some())
    }

    fn refused(&self, target: &str, hosts: &[&str], headers: &[(&str, &str)], id: &str) {
        assert_eq!(
            self.create(target, hosts, headers, id),
            (403, false),
            "{} {target} {hosts:?} {headers:?}",
            self.mode
        );
    }

    fn accepted(&self, target: &str, hosts: &[&str], headers: &[(&str, &str)], id: &str) {
        assert_eq!(
            self.create(target, hosts, headers, id),
            (200, true),
            "{} {target} {hosts:?} {headers:?}",
            self.mode
        );
    }

    fn unchanged(&self, target: &str, hosts: &[&str], headers: &[(&str, &str)], id: &str) {
        let before = self.document(id);
        assert!(before.is_some(), "{} {id}", self.mode);
        for (method, body) in [("PUT", r#"{"title":"y"}"#), ("DELETE", "")] {
            let (status, text) = self.exchange(method, target, hosts, headers, body);
            assert_eq!(status, 403, "{} {method} {target} {text}", self.mode);
            assert_eq!(self.document(id), before, "{} {method} {target}", self.mode);
        }
    }

    fn accounts(&self) -> Vec<String> {
        let (status, body) = self.exchange("GET", "/api/security/user", &["test"], &[], "");
        assert_eq!(status, 200, "{body}");
        let value = json::unmarshal_value(body.as_bytes()).expect("JSON");
        let Value::Object(list) = &value else {
            panic!("unexpected list of accounts {body}");
        };
        let Some(Value::Array(users)) = list.get("users") else {
            panic!("unexpected list of accounts {body}");
        };
        let mut names: Vec<String> = users
            .iter()
            .filter_map(|user| match user {
                Value::Object(user) => Some(format!(
                    "{} {}",
                    user.get("username").and_then(Value::as_str)?,
                    user.get("role").and_then(Value::as_str)?
                )),
                _ => None,
            })
            .collect();
        names.sort();
        names
    }
}

#[test]
fn document_writes() {
    for mode in ["", "basic", "user"] {
        let s = start(mode);
        s.accepted(
            "/api/book?x=http://a",
            &["test"],
            &[("Origin", OWN)],
            "kept",
        );
        s.accepted("/api/book?x=://", &["test"], &[], "plain");
        for (i, content_type) in [JSON, TEXT].into_iter().enumerate() {
            s.refused(
                "//other.test/api/book?x=://",
                &["test"],
                &[("Origin", OTHER), ("Content-Type", content_type)],
                &format!("new{i}"),
            );
        }
        s.unchanged(
            "//other.test/api/book/kept?x=://",
            &["test"],
            &[("Origin", OTHER)],
            "kept",
        );
    }
}

#[test]
fn full_address_writes() {
    for mode in ["", "basic", "user"] {
        let s = start(mode);
        for (i, target) in ["http://other.test/api/book", "HTTPS://Other.Test/api/book"]
            .into_iter()
            .enumerate()
        {
            s.refused(target, &["test"], &[("Origin", OTHER)], &format!("far{i}"));
            s.accepted(target, &["test"], &[("Origin", OWN)], &format!("own{i}"));
            s.accepted(target, &["test"], &[], &format!("none{i}"));
        }
    }
}

#[test]
fn writes_with_ports() {
    let s = start("user");
    let origin = [("Origin", "http://test:3000")];
    s.accepted("/api/book", &["test:8089"], &[], "kept");
    for (i, target) in ["/api/book", "//test:3000/api/book?x=://"]
        .into_iter()
        .enumerate()
    {
        s.refused(target, &["test:8089"], &origin, &format!("new{i}"));
    }
    for target in ["/api/book/kept", "//test:3000/api/book/kept?x=://"] {
        s.unchanged(target, &["test:8089"], &origin, "kept");
    }
}

#[test]
fn browser_writes() {
    let s = start("user");
    let cases: [(&str, &[(&str, &str)]); 6] = [
        (
            "db.example.test:8089",
            &[("Origin", "http://db.example.test:8089")],
        ),
        (
            "db.example.test:8089",
            &[
                ("Origin", "http://db.example.test:8089"),
                ("Sec-Fetch-Site", "same-origin"),
            ],
        ),
        (
            "DB.Example.Test:8089",
            &[("Origin", "http://db.example.test:8089")],
        ),
        (
            "db.example.test:8089",
            &[("Origin", "HTTP://DB.EXAMPLE.TEST:8089")],
        ),
        (
            "db.example.test",
            &[
                ("Origin", "https://db.example.test"),
                ("X-Forwarded-Proto", "https"),
                ("X-Forwarded-For", "203.0.113.9"),
            ],
        ),
        (
            "127.0.0.1:8089",
            &[
                ("Origin", "https://db.example.test"),
                ("X-Forwarded-Host", "db.example.test"),
                ("Sec-Fetch-Site", "same-origin"),
            ],
        ),
    ];
    for (i, (host, headers)) in cases.into_iter().enumerate() {
        s.accepted("/api/book", &[host], headers, &format!("ok{i}"));
    }

    let cases: [(&str, &[(&str, &str)]); 2] = [
        (
            "127.0.0.1:8089",
            &[
                ("Origin", "https://db.example.test"),
                ("X-Forwarded-Host", "db.example.test"),
            ],
        ),
        (
            "db.example.test:80",
            &[("Origin", "http://db.example.test")],
        ),
    ];
    for (i, (host, headers)) in cases.into_iter().enumerate() {
        s.refused("/api/book", &[host], headers, &format!("no{i}"));
    }
}

#[test]
fn header_variants() {
    let s = start("user");
    let origin = [("Origin", OTHER), ("Content-Type", JSON)];
    let cases: [(&str, &[&str]); 5] = [
        ("/api/book", &[]),
        ("//other.test/api/book", &[]),
        ("//other.test/api/book?x=://", &[]),
        ("//other.test/api/book?x=://", &["test", "test"]),
        ("//other.test/api/book?x=://", &["other.test", "test"]),
    ];
    for (i, (target, hosts)) in cases.into_iter().enumerate() {
        s.refused(target, hosts, &origin, &format!("no{i}"));
    }
}

#[test]
fn account_changes_from_another_origin_are_refused() {
    let s = start("user");
    let own = [("Origin", OWN), ("Content-Type", JSON)];
    let other = [("Origin", OTHER), ("Content-Type", JSON)];
    let account = r#"{"username":"second","password":"second-password","role":"admin"}"#;
    let (status, text) = s.exchange("POST", "/api/security/user", &["test"], &own, account);
    assert_eq!(status, 200, "{text}");
    let before = s.accounts();
    assert!(before.contains(&"second admin".to_string()), "{before:?}");

    let cases = [
        (
            "POST",
            "/api/security/user",
            r#"{"username":"third","password":"third-password","role":"admin"}"#,
        ),
        (
            "PUT",
            "/api/security/user/second/role",
            r#"{"role":"user"}"#,
        ),
        (
            "PUT",
            "/api/security/user/second/password",
            r#"{"password":"changed-password"}"#,
        ),
        ("DELETE", "/api/security/user/second", ""),
    ];
    for (method, target, body) in cases {
        let (status, text) = s.exchange(method, target, &["test"], &other, body);
        assert_eq!(status, 403, "{method} {target} {text}");
        assert_eq!(s.accounts(), before, "{method} {target}");
    }
    assert!(security::authenticate_user(b"second", b"second-password").is_some());
}

fn cross_origin_headers(answer: &str) -> Vec<String> {
    let head = answer.split_once("\r\n\r\n").map_or(answer, |(h, _)| h);
    let mut found: Vec<String> = head
        .lines()
        .filter(|line| {
            line.to_ascii_lowercase()
                .starts_with("access-control-allow-")
        })
        .map(str::to_string)
        .collect();
    found.sort();
    found
}

#[test]
fn an_allowed_origin_can_use_every_document_route() {
    let s = start_with("user", &[FRONT]);
    let wanted = vec![
        "Access-Control-Allow-Credentials: true".to_string(),
        "Access-Control-Allow-Headers: Content-Type, Authorization".to_string(),
        "Access-Control-Allow-Methods: GET, POST, PUT, DELETE, OPTIONS".to_string(),
        format!("Access-Control-Allow-Origin: {FRONT}"),
    ];
    let cases = [
        ("OPTIONS", "/api/book", "", "204"),
        ("POST", "/api/book", r#"{"id":"b1","title":"x"}"#, "200"),
        ("GET", "/api/book/b1", "", "200"),
        ("PUT", "/api/book/b1", r#"{"title":"y"}"#, "200"),
        ("DELETE", "/api/book/b1", "", "204"),
    ];
    for (method, target, body, status) in cases {
        let headers = [
            ("Origin", FRONT),
            ("Sec-Fetch-Site", "cross-site"),
            ("Content-Type", JSON),
        ];
        let answer = s.answer(method, target, &["test"], &headers, body);
        assert!(
            answer.starts_with(&format!("HTTP/1.1 {status} ")),
            "{method} {target} {answer}"
        );
        assert_eq!(cross_origin_headers(&answer), wanted, "{method} {target}");
    }
}

#[test]
fn another_origin_gets_no_cross_origin_header() {
    let s = start_with("user", &[FRONT]);
    s.accepted("/api/book", &["test"], &[], "kept");
    let cases = [
        ("OPTIONS", "/api/book", "", "204"),
        ("GET", "/api/book/kept", "", "200"),
        ("POST", "/api/book", r#"{"id":"b2","title":"x"}"#, "403"),
        ("PUT", "/api/book/kept", r#"{"title":"y"}"#, "403"),
        ("DELETE", "/api/book/kept", "", "403"),
    ];
    for (method, target, body, status) in cases {
        let headers = [("Origin", OTHER), ("Content-Type", JSON)];
        let answer = s.answer(method, target, &["test"], &headers, body);
        assert!(
            answer.starts_with(&format!("HTTP/1.1 {status} ")),
            "{method} {target} {answer}"
        );
        assert!(
            cross_origin_headers(&answer).is_empty(),
            "{method} {target} {answer}"
        );
    }
    assert!(s.document("kept").is_some());
    assert!(s.document("b2").is_none());
}

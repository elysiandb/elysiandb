use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::time::Duration;

use elysiandb::boot;
use elysiandb::configuration::{Config, HostList, StringList, load_config};
use elysiandb::httpd::{Handler, Request, RequestCtx, bind_tcp4};
use elysiandb::log::{self, AttrValue, Options, Query};
use elysiandb::security;

use crate::tempdir::TempDir;

pub(crate) const EVERY_ADDRESS: &str = "0.0.0.0";
const LOOPBACK: &str = "127.0.0.1";
pub(crate) const LOCAL: &str = "localhost:8089";
pub(crate) const DOMAIN: &str = "db.example.com";
const FRONT: &str = "https://app.example.test";
const OTHER: &str = "http://other.test";
const TOKEN: &str = "allowed-hosts-token";
pub(crate) const REFUSAL: &str = r#"{"error":"this host name is not allowed: add it to server.http.allowedHosts, or enable security.authentication"}"#;
const REFUSAL_WARNING: &str = "request refused: host not allowed";

pub(crate) struct Running {
    handler: Handler,
    _setup: crate::hook::Setup,
}

pub(crate) struct Answer {
    pub(crate) status: u16,
    pub(crate) body: String,
    content_type: String,
    cross_origin: Vec<String>,
}

pub(crate) fn listed(hosts: &[&str]) -> HostList {
    HostList::Hosts(hosts.iter().map(|h| h.to_string()).collect())
}

fn start_with(listen: &str, hosts: HostList, edit: impl FnOnce(&mut Config)) -> Running {
    let setup = crate::hook::setup_with(|cfg| {
        cfg.server.http.host = listen.to_string();
        cfg.server.http.allowed_hosts = hosts;
        cfg.api.hooks.enabled = false;
        cfg.api.schema.enabled = false;
        edit(cfg);
    });

    Running {
        handler: boot::new_http_handler(boot::new_router()),
        _setup: setup,
    }
}

pub(crate) fn start(listen: &str, hosts: HostList) -> Running {
    start_with(listen, hosts, |_| {})
}

impl Running {
    fn answer(
        &self,
        method: &str,
        target: &str,
        host: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> Answer {
        let mut req = Request::new();
        req.header.set_method(method);
        req.set_request_uri(target);
        req.header.set_host(host);
        for (name, value) in headers {
            req.header.set(name, value);
        }
        if !body.is_empty() {
            req.header.set_content_type("application/json");
            req.set_body_string(body);
        }
        let mut ctx = RequestCtx::new();
        ctx.init(&req, None);
        (self.handler)(&mut ctx);

        let body = String::from_utf8_lossy(ctx.response.body()).into_owned();
        let text =
            |name: &str| String::from_utf8_lossy(ctx.response.header.peek(name)).into_owned();
        let cross_origin = [
            "Access-Control-Allow-Credentials",
            "Access-Control-Allow-Headers",
            "Access-Control-Allow-Methods",
            "Access-Control-Allow-Origin",
        ]
        .into_iter()
        .filter(|name| !text(name).is_empty())
        .map(|name| format!("{name}: {}", text(name)))
        .collect();

        Answer {
            status: ctx.response.status_code(),
            body,
            content_type: text("Content-Type"),
            cross_origin,
        }
    }

    pub(crate) fn get(&self, target: &str, host: &str) -> Answer {
        self.answer("GET", target, host, &[], "")
    }

    fn accepts(&self, host: &str) {
        let answer = self.get("/api/book", host);
        assert_eq!(answer.status, 200, "{host:?} {}", answer.body);
    }

    fn refuses(&self, host: &str) {
        let answer = self.get("/api/book", host);
        assert_eq!(
            (answer.status, answer.body.as_str()),
            (403, REFUSAL),
            "{host:?}"
        );
    }
}

fn cross_origin_headers_of(origin: &str) -> Vec<String> {
    vec![
        "Access-Control-Allow-Credentials: true".to_string(),
        "Access-Control-Allow-Headers: Content-Type, Authorization".to_string(),
        "Access-Control-Allow-Methods: GET, POST, PUT, DELETE, OPTIONS".to_string(),
        format!("Access-Control-Allow-Origin: {origin}"),
    ]
}

fn allow_front(cfg: &mut Config) {
    cfg.server.http.cors.allowed_origins = StringList(Some(vec![FRONT.to_string()]));
}

const DOCUMENT_ROUTES: [(&str, &str, &str); 5] = [
    ("OPTIONS", "/api/book", ""),
    ("POST", "/api/book", r#"{"id":"b1","title":"x"}"#),
    ("GET", "/api/book/b1", ""),
    ("PUT", "/api/book/b1", r#"{"title":"y"}"#),
    ("DELETE", "/api/book/b1", ""),
];

#[test]
fn authentication_accepts_every_host() {
    let token = format!("Bearer {TOKEN}");
    for mode in ["basic", "token", "user"] {
        for hosts in [HostList::Unset, listed(&[]), listed(&["other.example.com"])] {
            let s = start_with(LOOPBACK, hosts.clone(), |cfg| {
                cfg.security.authentication.enabled = true;
                cfg.security.authentication.mode = mode.to_string();
                cfg.security.authentication.token = TOKEN.to_string();
            });
            for headers in [&[][..], &[("Authorization", token.as_str())][..]] {
                let local = s.answer("GET", "/kv/a", LOCAL, headers, "");
                let domain = s.answer("GET", "/kv/a", DOMAIN, headers, "");
                assert_ne!(domain.status, 403, "{mode} {hosts:?} {}", domain.body);
                assert_eq!(
                    (domain.status, domain.body),
                    (local.status, local.body),
                    "{mode} {hosts:?} {headers:?}"
                );
            }
        }
    }
}

#[test]
fn an_unset_list_on_every_address_accepts_every_host() {
    for listen in [EVERY_ADDRESS, "", "192.0.2.1"] {
        let s = start(listen, HostList::Unset);
        for host in [DOMAIN, LOCAL, "base.space:8089"] {
            s.accepts(host);
        }
    }
}

#[test]
fn an_unset_list_on_loopback_accepts_local_names_only() {
    for listen in [LOOPBACK, "localhost", "::1"] {
        let s = start(listen, HostList::Unset);
        for host in ["", LOCAL, "LOCALHOST:8089", "127.0.0.1:8089", "[::1]:8089"] {
            s.accepts(host);
        }
        s.refuses(DOMAIN);
    }
}

#[test]
fn an_empty_list_accepts_local_names_and_addresses() {
    let s = start(EVERY_ADDRESS, listed(&[]));
    for host in [
        "",
        "localhost",
        "localhost:8089",
        "elysiandb:8089",
        "127.0.0.1:8089",
        "192.0.2.7",
        "[::1]:8089",
        "app.localhost",
        "db.local",
        "host.docker.internal",
        "base.default.svc",
        "nas.lan",
        "db.test",
        "db.home.arpa",
        "DB.Local.",
    ] {
        s.accepts(host);
    }
    for host in [
        DOMAIN,
        "127.0.0.1.example.com",
        "base.space",
        "x.notlocal",
        "localhost.example.com",
        "home.arpa",
    ] {
        s.refuses(host);
    }
}

#[test]
fn listed_names_are_accepted_whatever_the_case_and_port() {
    let s = start(
        EVERY_ADDRESS,
        listed(&["db.example.com", "Base.Default.", "192.0.2.1"]),
    );
    for host in [
        DOMAIN,
        "DB.Example.COM:8089",
        "db.example.com.",
        "base.default:8089",
    ] {
        s.accepts(host);
    }
    for host in [
        "example.com",
        "www.db.example.com",
        "db.example.com.example.org",
    ] {
        s.refuses(host);
    }
    let config = s.get("/config", DOMAIN);
    assert!(
        config
            .body
            .contains(r#""AllowedHosts":["db.example.com","Base.Default.","192.0.2.1"]"#),
        "{}",
        config.body
    );
}

#[test]
fn a_star_accepts_every_host() {
    for hosts in [listed(&["*"]), listed(&["db.example.com", "*"])] {
        let s = start(LOOPBACK, hosts);
        for host in [DOMAIN, "other.example.org:8089"] {
            s.accepts(host);
        }
    }
}

#[test]
fn a_refused_name_gets_a_fixed_answer_and_changes_nothing() {
    let s = start(EVERY_ADDRESS, listed(&[]));
    let created = s.answer(
        "POST",
        "/api/book",
        LOCAL,
        &[],
        r#"{"id":"b1","title":"x"}"#,
    );
    assert_eq!(created.status, 200, "{}", created.body);
    let before = s.get("/api/book/b1", LOCAL).body;

    for (method, target, body) in [
        ("GET", "/api/book/b1", ""),
        ("GET", "/config", ""),
        ("GET", "/admin/", ""),
        ("POST", "/api/book", r#"{"id":"b2","title":"x"}"#),
        ("PUT", "/api/book/b1", r#"{"title":"y"}"#),
        ("DELETE", "/api/book/b1", ""),
        ("POST", "/reset", ""),
    ] {
        let answer = s.answer(method, target, DOMAIN, &[], body);
        assert_eq!(
            (answer.status, answer.body.as_str()),
            (403, REFUSAL),
            "{method} {target}"
        );
        assert_eq!(answer.content_type, "application/json", "{method} {target}");
        assert!(answer.cross_origin.is_empty(), "{method} {target}");
    }
    assert_eq!(
        s.answer("OPTIONS", "/api/book", DOMAIN, &[], "").status,
        204
    );
    assert_eq!(s.get("/api/book/b1", LOCAL).body, before);
    assert_eq!(s.get("/api/book/b2", LOCAL).status, 404);
}

#[test]
fn an_allowed_origin_can_use_every_document_route_by_a_listed_name() {
    let s = start_with(EVERY_ADDRESS, listed(&[DOMAIN]), allow_front);
    let headers = [("Origin", FRONT), ("Sec-Fetch-Site", "cross-site")];
    for ((method, target, body), status) in
        DOCUMENT_ROUTES.into_iter().zip([204, 200, 200, 200, 204])
    {
        let answer = s.answer(method, target, DOMAIN, &headers, body);
        assert_eq!(answer.status, status, "{method} {target} {}", answer.body);
        assert_eq!(
            answer.cross_origin,
            cross_origin_headers_of(FRONT),
            "{method} {target}"
        );
    }
}

#[test]
fn an_allowed_origin_can_read_the_answer_of_a_refused_name() {
    let s = start_with(EVERY_ADDRESS, listed(&[]), allow_front);
    let headers = [("Origin", FRONT), ("Sec-Fetch-Site", "cross-site")];
    for ((method, target, body), status) in
        DOCUMENT_ROUTES.into_iter().zip([204, 403, 403, 403, 403])
    {
        let answer = s.answer(method, target, DOMAIN, &headers, body);
        assert_eq!(answer.status, status, "{method} {target} {}", answer.body);
        if status == 403 {
            assert_eq!(answer.body, REFUSAL, "{method} {target}");
        }
        assert_eq!(
            answer.cross_origin,
            cross_origin_headers_of(FRONT),
            "{method} {target}"
        );
    }
}

#[test]
fn another_origin_gets_no_cross_origin_header_with_a_refused_name() {
    let s = start_with(EVERY_ADDRESS, listed(&[]), allow_front);
    for ((method, target, body), status) in
        DOCUMENT_ROUTES.into_iter().zip([204, 403, 403, 403, 403])
    {
        let answer = s.answer(method, target, DOMAIN, &[("Origin", OTHER)], body);
        assert_eq!(answer.status, status, "{method} {target} {}", answer.body);
        assert!(answer.cross_origin.is_empty(), "{method} {target}");
    }
}

#[test]
fn health_and_ready_answer_every_host() {
    let s = start(EVERY_ADDRESS, listed(&[]));
    for target in ["/health", "/ready"] {
        let local = s.get(target, LOCAL);
        let domain = s.get(target, DOMAIN);
        assert_ne!(domain.status, 403, "{target}");
        assert_eq!(
            (domain.status, domain.body),
            (local.status, local.body),
            "{target}"
        );
    }
}

#[test]
fn only_the_exact_health_and_ready_paths_answer_every_host() {
    let s = start(EVERY_ADDRESS, listed(&[]));
    for (method, target, body) in [
        ("GET", "/api/x%2F..%2F..%2Fhealth", ""),
        ("GET", "/kv/x%2F..%2F..%2Fready", ""),
        ("POST", "/api/x%2F..%2F..%2Fhealth", r#"{"id":"b1"}"#),
    ] {
        let answer = s.answer(method, target, DOMAIN, &[], body);
        assert_eq!(
            (answer.status, answer.body.as_str()),
            (403, REFUSAL),
            "{method} {target}"
        );
    }
    for (target, plain) in [("/health?x=1", "/health"), ("http://h/ready", "/ready")] {
        let local = s.get(plain, LOCAL);
        let domain = s.get(target, DOMAIN);
        assert_ne!(domain.status, 403, "{target}");
        assert_eq!(
            (domain.status, domain.body),
            (local.status, local.body),
            "{target}"
        );
    }
}

#[test]
fn a_target_with_two_slashes_leaves_the_host_header_in_charge() {
    let s = start(EVERY_ADDRESS, listed(&[]));
    let refused = s.get("//localhost/kv/a?x=://", DOMAIN);
    assert_eq!((refused.status, refused.body.as_str()), (403, REFUSAL));

    let accepted = s.get("//db.example.com/kv/a?x=://", LOCAL);
    assert_ne!(accepted.status, 403, "{}", accepted.body);
}

struct CapturedLog;

impl Drop for CapturedLog {
    fn drop(&mut self) {
        log::set_output(None, false);
        let _ = log::configure(&Options::default());
    }
}

fn capture_log() -> CapturedLog {
    for buffer_lines in [0, 1000] {
        if let Err(err) = log::configure(&Options {
            level: "info".to_string(),
            buffer_lines,
            ..Options::default()
        }) {
            panic!("{err}");
        }
    }
    log::set_output(Some(Box::new(io::sink())), false);

    CapturedLog
}

#[test]
fn refused_names_are_logged_once_a_minute_and_cut() {
    let s = start(EVERY_ADDRESS, listed(&[]));
    let _log = capture_log();
    security::reset_refused_host_throttle();
    let long = format!("{}.example.com", "a".repeat(300));

    s.refuses(&long);
    s.refuses(DOMAIN);

    let entries = log::logs(&Query {
        text: REFUSAL_WARNING.as_bytes().to_vec(),
        ..Query::default()
    })
    .entries;
    assert_eq!(entries.len(), 1, "{entries:?}");
    let attr = |key: &str| entries[0].attrs.get(key).cloned();
    let text = |value: &str| Some(AttrValue::Str(value.as_bytes().to_vec()));
    assert_eq!(entries[0].level, "WARN");
    assert_eq!(attr("host"), text(&long[..253]));
    assert_eq!(attr("remote_addr"), text("0.0.0.0"));
    assert_eq!(
        attr("hint"),
        text("enable security.authentication, or add this host to server.http.allowedHosts")
    );
}

#[test]
fn accepted_entries_are_read_from_the_configuration() {
    let dir = TempDir::new();
    let path = dir.path().join("elysian.yaml");
    let read = |yaml: &str| {
        std::fs::write(&path, yaml).expect("write the configuration");
        match load_config(&path) {
            Ok(cfg) => cfg.server.http.allowed_hosts,
            Err(e) => panic!("{yaml}: {e}"),
        }
    };

    for yaml in [
        "store:\n  folder: data\n",
        "server:\n",
        "server:\n  http:\n",
        "server:\n  http: { port: 8089 }\n",
    ] {
        assert_eq!(read(yaml), HostList::Unset, "{yaml}");
    }
    assert_eq!(
        read("server:\n  http:\n    allowedHosts: []\n"),
        listed(&[])
    );
    let entries = [
        "db.example.com",
        "DB.Example.Com.",
        "elysiandb.myproject_default",
        "192.0.2.1",
        "::1",
        "[::1]",
        "*",
    ];
    let yaml = format!(
        "server:\n  http:\n    allowedHosts: [{}]\n",
        entries.map(|e| format!("\"{e}\"")).join(", ")
    );
    assert_eq!(read(&yaml), listed(&entries));
}

#[test]
fn invalid_entries_stop_the_start_with_their_position() {
    let dir = TempDir::new();
    let path = dir.path().join("elysian.yaml");
    let error = |yaml: &str| {
        std::fs::write(&path, yaml).expect("write the configuration");
        match load_config(&path) {
            Ok(_) => panic!("{yaml} was accepted"),
            Err(e) => e.to_string(),
        }
    };

    for entry in [
        "https://db.example.com",
        "db.example.com:8089",
        "[::1]:8089",
        "db.example.com/api",
        "*.example.com",
        ".example.com",
        "db..example.com",
        "db example",
        "",
    ] {
        let yaml =
            format!("server:\n  http:\n    allowedHosts: [\"db.example.com\", \"{entry}\"]\n");
        assert_eq!(
            error(&yaml),
            format!(
                "server.http.allowedHosts[1] is \"{entry}\": use a host name without scheme, port, path or wildcard, such as \"db.example.com\", or \"*\" to accept every host"
            )
        );
    }
    for yaml in [
        "server:\n  http:\n    allowedHosts:\n",
        "server:\n  http:\n    allowedHosts: ~\n",
        "server:\n  http:\n    allowedHosts: null\n    port: 8089\n",
    ] {
        assert_eq!(
            error(yaml),
            "server.http.allowedHosts is empty: set it to [] or list the host names to accept",
            "{yaml}"
        );
    }
    let text = error("server:\n  http:\n    allowedHosts: db.example.com\n");
    assert!(
        text.starts_with("cannot parse the configuration file"),
        "{text}"
    );
}

#[test]
fn shipped_files_set_an_empty_list() {
    for file in ["elysian.yaml", "docker/elysian.yaml"] {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(file);
        match load_config(&path) {
            Ok(cfg) => assert_eq!(cfg.server.http.allowed_hosts, listed(&[]), "{file}"),
            Err(e) => panic!("{file}: {e}"),
        }
    }
}

fn with_the_key_in_a_block(yaml: &str) -> String {
    let line = yaml
        .lines()
        .find(|line| line.starts_with("  http: {"))
        .expect("the http line");
    let (_, inside) = line.split_once('{').expect("opening brace");
    let inside = inside.trim_end().trim_end_matches('}');
    let mut block = "  http:\n".to_string();
    for entry in inside.split(',') {
        block.push_str(&format!("    {}\n", entry.trim()));
    }
    block.push_str("    allowedHosts: []");

    yaml.replacen(line, &block, 1)
}

#[test]
fn shipped_files_start_without_the_key_and_with_it_added() {
    let dir = TempDir::new();
    let path = dir.path().join("elysian.yaml");
    for file in ["elysian.yaml", "docker/elysian.yaml"] {
        let shipped = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(file))
            .unwrap_or_else(|e| panic!("{file}: {e}"));
        let older = shipped.replacen(", allowedHosts: []", "", 1);
        assert_ne!(older, shipped, "{file}");
        let in_the_braces = shipped;
        let in_a_block = with_the_key_in_a_block(&older);
        for (yaml, hosts) in [
            (older, HostList::Unset),
            (in_the_braces, listed(&[])),
            (in_a_block, listed(&[])),
        ] {
            let _s = start_from(&path, &yaml);
            let loaded = load_config(&path).unwrap_or_else(|e| panic!("{file}: {e}"));
            assert_eq!(loaded.server.http.allowed_hosts, hosts, "{yaml}");
            assert_eq!(
                status_from_the_started_server("/health", "localhost"),
                200,
                "{yaml}"
            );
        }
    }
}

const OPEN_DATA_HINT: &str = "anyone who can reach these addresses can read and change all the data: enable security.authentication";
const LINE_TO_ADD: &str = r#". If you keep it disabled, add "allowedHosts: []" to server.http, and list there the domain names your clients use"#;

fn start_from(path: &Path, yaml: &str) -> Running {
    std::fs::write(path, yaml).expect("write the configuration");
    let loaded = load_config(path).unwrap_or_else(|e| panic!("{yaml}: {e}"));

    start_with("", HostList::Unset, |cfg| {
        let store = cfg.store.clone();
        *cfg = loaded;
        cfg.store = store;
    })
}

fn startup_hint() -> Option<AttrValue> {
    let _log = capture_log();
    boot::warn_if_authentication_is_off_on_public_address();
    let entries = log::logs(&Query {
        text: b"authentication is disabled on a non-loopback address".to_vec(),
        ..Query::default()
    })
    .entries;
    assert_eq!(entries.len(), 1, "{entries:?}");

    entries[0].attrs.get("hint").cloned()
}

fn status_from_the_started_server(target: &str, host: &str) -> u16 {
    let server = boot::new_http_server();
    let ln = bind_tcp4("127.0.0.1:0").expect("bind");
    let addr = ln.local_addr().expect("local addr");
    let s = server.clone();
    let thread = std::thread::spawn(move || s.serve(ln));

    let mut conn = TcpStream::connect(addr).expect("connect");
    conn.set_read_timeout(Some(Duration::from_secs(20)))
        .expect("read timeout");
    let request = format!("GET {target} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
    conn.write_all(request.as_bytes()).expect("write");
    let mut answer = Vec::new();
    conn.read_to_end(&mut answer).expect("read");
    let _ = server.shutdown_with_timeout(Duration::from_secs(5));
    let _ = thread.join();

    String::from_utf8_lossy(&answer)
        .split(' ')
        .nth(1)
        .and_then(|status| status.parse().ok())
        .expect("status")
}

#[test]
fn an_older_file_is_told_the_line_to_add() {
    let dir = TempDir::new();
    let path = dir.path().join("elysian.yaml");
    let rest = "  tcp: { enabled: true, host: 0.0.0.0, port: 8088 }\nsecurity:\n  authentication:\n    enabled: false\n    mode: token\n";
    let cases = [
        (
            "server:\n  http:\n    enabled: true\n    host: 0.0.0.0\n    port: 8089\n",
            "server:\n  http:\n    enabled: true\n    host: 0.0.0.0\n    port: 8089\n    allowedHosts: []\n",
        ),
        (
            "server:\n  http: { enabled: true, host: 0.0.0.0, port: 8089 }\n",
            "server:\n  http: { enabled: true, host: 0.0.0.0, port: 8089, allowedHosts: [] }\n",
        ),
    ];
    for (older, updated) in cases {
        let with_the_line = format!("{OPEN_DATA_HINT}{LINE_TO_ADD}");
        for (http, hint, domain) in [
            (older, with_the_line.as_str(), 200),
            (updated, OPEN_DATA_HINT, 403),
        ] {
            let _s = start_from(&path, &format!("{http}{rest}"));
            assert_eq!(
                startup_hint(),
                Some(AttrValue::Str(hint.as_bytes().to_vec())),
                "{http}"
            );
            assert_eq!(
                status_from_the_started_server("/config", DOMAIN),
                domain,
                "{http}"
            );
            assert_eq!(
                status_from_the_started_server("/config", "localhost"),
                200,
                "{http}"
            );
        }
    }
}

#[test]
fn a_file_that_has_the_key_keeps_the_short_warning() {
    let dir = TempDir::new();
    let path = dir.path().join("elysian.yaml");
    let yaml =
        "server:\n  http: { enabled: true, host: 0.0.0.0, port: 8089, allowedHosts: [\"*\"] }\n";
    let _s = start_from(&path, yaml);
    assert_eq!(
        startup_hint(),
        Some(AttrValue::Str(OPEN_DATA_HINT.as_bytes().to_vec())),
        "{yaml}"
    );
}

use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use elysiandb::httpd::RequestCtx;
use elysiandb::security;

use crate::hook;
use crate::process::free_port;
use crate::tempdir::TempDir;

const DEFAULT_PAIR: &str = "Basic YWRtaW46YWRtaW4=";
const CHOSEN: &str = "a-chosen-password";
const WAIT: Duration = Duration::from_secs(60);

fn accepted(peer: &str, host: Option<&str>) -> bool {
    security::reset_login_attempts();
    let mut ctx = RequestCtx::new();
    let peer: IpAddr = peer.parse().expect("a peer address");
    let request = elysiandb::httpd::Request::new();
    ctx.init(&request, Some(SocketAddr::new(peer, 40000)));
    if let Some(host) = host {
        ctx.request.header.set_host(host);
    }
    ctx.request.header.set("Authorization", DEFAULT_PAIR);
    security::check_basic_authentication(&ctx)
}

#[test]
fn test_the_default_password_needs_a_local_address() {
    let _setup = hook::setup_with(|_| {});
    security::init_admin_user_if_not_exists().expect("init admin");

    for host in [
        "localhost",
        "localhost:8089",
        "LOCALHOST:8089",
        "127.0.0.1",
        "127.0.0.1:8089",
        "127.1.2.3",
        "[::1]",
        "[::1]:8089",
    ] {
        assert!(accepted("127.0.0.1", Some(host)), "{host} was refused");
    }

    for host in [
        "",
        "192.168.1.10",
        "192.168.1.10:8089",
        "10.0.0.5",
        "0.0.0.0:8089",
        "[::]:8089",
        "[fd00::1]:8089",
        "db.example.com",
        "db.example.com:8089",
        "localhost.example.com",
        "app.localhost",
        "app.localhost:8089",
        "127.0.0.1.example.com",
        "notlocalhost",
        "examplelocalhost",
        "examplelocalhost:8089",
    ] {
        assert!(!accepted("127.0.0.1", Some(host)), "{host} was accepted");
    }
    assert!(!accepted("127.0.0.1", None), "no Host was accepted");

    for peer in ["172.17.0.1", "192.168.1.10"] {
        for host in ["localhost:8089", "127.0.0.1:8089", "[::1]:8089"] {
            assert!(!accepted(peer, Some(host)), "{peer} {host} was accepted");
        }
    }
}

struct Server {
    _dir: TempDir,
    child: Child,
    port: u16,
}

impl Server {
    fn start(password: Option<&str>, proxies: &str) -> Server {
        let dir = TempDir::new();
        let port = free_port();
        let config = dir.path().join("elysian.yaml");
        std::fs::write(
            &config,
            format!(
                "store:
  folder: {}
  shards: 4
server:
  http: {{ enabled: true, host: 127.0.0.1, port: {port}, trustedProxies: {proxies} }}
  tcp: {{ enabled: false, host: 127.0.0.1, port: 1 }}
security:
  authentication: {{ enabled: true, mode: user }}
log: {{ level: error, format: text }}
",
                dir.path().join("data").display()
            ),
        )
        .expect("write the configuration");

        let mut command = Command::new(env!("CARGO_BIN_EXE_elysiandb"));
        command
            .arg("--config")
            .arg(&config)
            .current_dir(dir.path())
            .env_remove("ELYSIANDB_ADMIN_PASSWORD")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(password) = password {
            command.env("ELYSIANDB_ADMIN_PASSWORD", password);
        }

        let child = command.spawn().expect("run the server");
        let mut server = Server {
            _dir: dir,
            child,
            port,
        };
        let deadline = Instant::now() + WAIT;
        while TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(
                server.child.try_wait().expect("wait").is_none(),
                "the server stopped"
            );
            assert!(Instant::now() < deadline, "the server never answered");
            thread::sleep(Duration::from_millis(20));
        }
        server
    }

    fn login(&self, target: &str, headers: &[&str], password: &str) -> u16 {
        let body = format!(r#"{{"username":"admin","password":"{password}"}}"#);
        let version = if headers.iter().any(|h| h.starts_with("Host:")) {
            "HTTP/1.1"
        } else {
            "HTTP/1.0"
        };
        let mut request = format!(
            "POST {target} {version}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
            body.len()
        );
        for header in headers {
            request.push_str(header);
            request.push_str("\r\n");
        }
        request.push_str("\r\n");
        request.push_str(&body);

        let mut connection = TcpStream::connect(("127.0.0.1", self.port)).expect("connect");
        connection
            .set_read_timeout(Some(WAIT))
            .expect("set a timeout");
        connection.write_all(request.as_bytes()).expect("send");
        let mut answer = Vec::new();
        connection.read_to_end(&mut answer).expect("an answer");
        String::from_utf8_lossy(&answer)
            .split(' ')
            .nth(1)
            .and_then(|status| status.parse().ok())
            .expect("a status")
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

const LOGIN: &str = "/api/security/login";

#[test]
fn test_a_login_with_the_default_password_needs_a_local_address() {
    let _serial = crate::serial();
    let server = Server::start(None, "[]");

    for host in [
        "Host: localhost",
        "Host: LOCALHOST:8089",
        "Host: [::1]:8089",
    ] {
        assert_eq!(server.login(LOGIN, &[host], "admin"), 200, "{host}");
    }
    assert_eq!(server.login(LOGIN, &[], "admin"), 401, "no Host");
    assert_eq!(
        server.login(LOGIN, &["Host: 192.168.1.10"], "admin"),
        401,
        "another address of the machine"
    );

    let outside = format!("http://db.example.com{LOGIN}");
    assert_eq!(server.login(&outside, &["Host: localhost"], "admin"), 200);
    let local = format!("http://localhost{LOGIN}");
    assert_eq!(
        server.login(&local, &["Host: db.example.com"], "admin"),
        401
    );
}

#[test]
fn test_a_chosen_password_works_at_any_address() {
    let _serial = crate::serial();
    let server = Server::start(Some(CHOSEN), "[]");

    assert_eq!(server.login(LOGIN, &["Host: db.example.com"], CHOSEN), 200);
    assert_eq!(server.login(LOGIN, &[], CHOSEN), 200);
}

#[test]
fn test_the_default_password_behind_a_trusted_proxy() {
    let _serial = crate::serial();
    let server = Server::start(None, "[\"127.0.0.1\"]");
    let client = "X-Forwarded-For: 127.0.0.1";

    assert_eq!(
        server.login(LOGIN, &["Host: db.example.com", client], "admin"),
        401,
        "the proxy passes the name it was asked for"
    );
    assert_eq!(
        server.login(LOGIN, &["Host: 127.0.0.1:8089", client], "admin"),
        401,
        "the proxy asks for its upstream address"
    );
    assert_eq!(
        server.login(LOGIN, &["Host: 127.0.0.1:8089"], "admin"),
        401,
        "the proxy adds no forwarding header"
    );
    assert_eq!(
        server.login(
            LOGIN,
            &["Host: localhost", "X-Forwarded-For: 203.0.113.5"],
            "admin"
        ),
        401,
        "a remote client"
    );
}

use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use elysiandb::durable::FsError;
use elysiandb::gocompat::json;
use elysiandb::security::{self, Role, SecurityError};
use elysiandb::transport::http::adminui;

use crate::http::Client;
use crate::process;
use crate::tempdir::TempDir;
use crate::together::{Answer, add_account, answer, log_in, open_session, request, serve, setup};

const NAME: &str = "bob";
const PASSWORD: &str = "password-one";
const ADMIN_PASSWORD: &str = "password-of-admin";
const BODY: &str = r#"{"error":"the session is closed, but this could not be saved: it may be accepted again after a restart of the server"}"#;
const ROUTES: [&str; 2] = ["/api/items", "/api/security/user"];
const LOGOUT: &str = "/api/security/logout";

fn assert_refused(cookie: &str, moment: &str) {
    for route in ROUTES {
        let got = serve("GET", route, "", cookie);
        assert_eq!(got.status, 401, "{moment} {route}: {}", got.body);
    }
}

fn assert_the_logout_answer(got: &Answer, status: u16) {
    assert_eq!(got.status, status, "{}", got.body);
    assert_eq!(got.body, BODY);
    assert_eq!(got.content_type, "application/json");
    assert!(got.retry_after.is_empty(), "{}", got.retry_after);
    assert!(got.cookie.is_empty(), "{}", got.set_cookie);
    assert!(
        got.set_cookie.starts_with("edb_session=;") && got.set_cookie.contains("expires="),
        "the cookie is not cleared: {}",
        got.set_cookie
    );
}

#[test]
fn test_a_logout_that_cannot_be_saved_answers_an_error_and_clears_the_cookie() {
    let _s = crate::serial();
    let store = setup();
    add_account(NAME, PASSWORD, Role::admin());
    let own = open_session(NAME, Role::admin());
    store.block_sessions_writes();

    let got = serve("POST", LOGOUT, "", &own);

    assert_the_logout_answer(&got, 503);
    assert_refused(&own, "after the logout");
}

#[test]
fn test_a_logout_failure_takes_its_status_from_the_cause() {
    let fs = |errno: i32| {
        SecurityError::Fs(FsError::new(
            "write",
            Path::new("sessions.json.tmp"),
            io::Error::from_raw_os_error(errno),
        ))
    };
    let invalid = json::unmarshal_value(b"x").expect_err("not json");

    assert_eq!(adminui::logout_failure_status(&fs(libc::ENOSPC)), 507);
    assert_eq!(adminui::logout_failure_status(&fs(libc::EACCES)), 503);
    assert_eq!(adminui::logout_failure_status(&fs(libc::EIO)), 503);
    assert_eq!(
        adminui::logout_failure_status(&SecurityError::Json(invalid)),
        500
    );
}

#[test]
fn test_a_logout_with_a_sessions_file_that_cannot_be_read_is_remembered() {
    let _s = crate::serial();
    let store = setup();
    add_account(NAME, PASSWORD, Role::admin());
    let own = open_session(NAME, Role::admin());
    store.restart();
    store.block_sessions_reads();

    let mut ctx = request("POST", LOGOUT, "", &own);
    adminui::logout_controller(&mut ctx);
    let got = answer(ctx);

    assert_the_logout_answer(&got, 503);
    store.accept_sessions_reads();
    assert_refused(&own, "once the file can be read");
}

#[test]
fn test_a_session_ends_with_its_role_and_login_works_once_the_role_is_back() {
    let _s = crate::serial();
    let _store = setup();
    add_account(NAME, PASSWORD, Role::admin());
    let own = log_in(NAME, PASSWORD).cookie;

    security::change_user_role(NAME.as_bytes(), b"user").expect("role");

    assert_refused(&own, "without the role");
    assert_eq!(log_in(NAME, PASSWORD).status, 401);

    security::change_user_role(NAME.as_bytes(), b"admin").expect("role");

    assert_eq!(log_in(NAME, PASSWORD).status, 200);
}

type LaterWrite = (&'static str, fn(&Running, &str));

struct Running {
    server: Arc<process::Server>,
    dir: TempDir,
    config: PathBuf,
    folder: PathBuf,
    port: u16,
    admin: String,
}

fn send(port: u16, method: &str, path: &str, body: &str, cookie: &str) -> (u16, String, String) {
    let client = Client::without_cookies(
        SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_secs(20),
    );
    let cookie = format!("{}={cookie}", security::SESSION_COOKIE_NAME);
    let reply = client
        .request(
            method,
            path,
            &[("Content-Type", "application/json"), ("Cookie", &cookie)],
            body.as_bytes(),
            usize::MAX,
        )
        .unwrap_or_else(|e| panic!("{method} {path}: {e}"));
    let opened = reply
        .header("Set-Cookie")
        .and_then(|value| value.split(';').next())
        .and_then(|pair| pair.split_once('='))
        .map(|(_, value)| value.to_string())
        .unwrap_or_default();

    (reply.status, reply.text(), opened)
}

impl Running {
    fn start() -> Running {
        let dir = TempDir::new();
        let folder = dir.path().join("data");
        let config = dir.path().join("elysian.yaml");
        let port = process::free_port();
        let text = format!(
            "store:\n  folder: {}\n  shards: 4\nserver:\n  http:\n    enabled: true\n    host: 127.0.0.1\n    port: {port}\n  tcp:\n    enabled: false\nsecurity:\n  authentication:\n    enabled: true\n    mode: user\n",
            folder.display()
        );
        process::write_private(&config, text.as_bytes());
        let server = process::spawn(
            &process::binary(),
            &config,
            port,
            &folder,
            Some(ADMIN_PASSWORD),
        );
        let mut running = Running {
            server,
            dir,
            config,
            folder,
            port,
            admin: String::new(),
        };
        running.admin = running.log_in("admin", ADMIN_PASSWORD);
        running.as_admin("POST", "/api/items", r#"{"id":"one"}"#);
        running
    }

    fn restart(&mut self) {
        self.server.terminate();
        assert!(self.dir.path().exists());
        self.server = process::spawn(
            &process::binary(),
            &self.config,
            self.port,
            &self.folder,
            Some(ADMIN_PASSWORD),
        );
    }

    fn log_in(&self, name: &str, password: &str) -> String {
        let body = format!(r#"{{"username":"{name}","password":"{password}"}}"#);
        let (status, text, cookie) = send(self.port, "POST", "/api/security/login", &body, "");
        assert_eq!(status, 200, "login of {name}: {text}");
        cookie
    }

    fn as_admin(&self, method: &str, path: &str, body: &str) {
        let (status, text, _) = send(self.port, method, path, body, &self.admin);
        assert_eq!(status, 200, "{method} {path}: {text}");
    }

    fn add_account(&self, name: &str, role: &str) {
        let body = format!(r#"{{"username":"{name}","password":"{PASSWORD}","role":"{role}"}}"#);
        self.as_admin("POST", "/api/security/user", &body);
    }

    fn sessions_draft(&self) -> PathBuf {
        self.folder
            .join(format!("{}.tmp", security::SESSIONS_FILENAME))
    }

    fn log_out_while_the_file_cannot_be_saved(&self, cookie: &str) {
        std::fs::create_dir(self.sessions_draft()).expect("directory");
        std::fs::write(self.sessions_draft().join("kept"), b"x").expect("file");

        let (status, text, _) = send(self.port, "POST", LOGOUT, "", cookie);

        assert_eq!(status, 503, "{text}");
        assert_eq!(text, BODY);
        self.refused(cookie, "after the logout");
    }

    fn repair(&self) {
        std::fs::remove_dir_all(self.sessions_draft()).expect("directory");
    }

    fn statuses(&self, cookie: &str) -> [u16; 2] {
        ROUTES.map(|route| send(self.port, "GET", route, "", cookie).0)
    }

    fn refused(&self, cookie: &str, moment: &str) {
        assert_eq!(self.statuses(cookie), [401, 401], "{moment}");
    }

    fn file_holds(&self, cookie: &str) -> bool {
        let path = self.folder.join(security::SESSIONS_FILENAME);
        let text = std::fs::read_to_string(path).expect("sessions file");
        text.contains(&security::hash_session_id(cookie.as_bytes()))
    }
}

#[test]
fn test_a_logged_out_cookie_is_refused_after_a_repair_a_new_login_and_a_restart() {
    let mut running = Running::start();
    running.add_account(NAME, "admin");
    let earlier = running.log_in(NAME, PASSWORD);
    assert_eq!(running.statuses(&earlier), [200, 200]);
    running.log_out_while_the_file_cannot_be_saved(&earlier);
    running.repair();

    let next = running.log_in(NAME, PASSWORD);
    running.refused(&earlier, "after the new login");
    running.restart();

    running.refused(&earlier, "after the restart");
    assert_eq!(running.statuses(&next), [200, 200]);
    let log = running.server.log.string();
    assert!(!log.contains(&earlier), "a token is logged");
    assert!(
        !log.contains(&security::hash_session_id(earlier.as_bytes())),
        "a token hash is logged"
    );
}

#[test]
fn test_a_logged_out_cookie_is_refused_after_a_restart_and_a_new_password() {
    let mut running = Running::start();
    running.add_account(NAME, "admin");
    let earlier = running.log_in(NAME, PASSWORD);
    running.log_out_while_the_file_cannot_be_saved(&earlier);
    running.restart();
    running.repair();

    running.as_admin(
        "PUT",
        "/api/security/user/bob/password",
        r#"{"password":"password-two"}"#,
    );

    running.refused(&earlier, "after the new password");
    running.restart();
    running.refused(&earlier, "after another restart");
}

#[test]
fn test_every_later_write_leaves_the_logged_out_session_out_of_the_file() {
    let writes: [LaterWrite; 5] = [
        ("a login", |running, _| {
            running.log_in("ops", PASSWORD);
        }),
        ("another logout", |running, other| {
            let (status, text, _) = send(running.port, "POST", LOGOUT, "", other);
            assert_eq!(status, 204, "{text}");
        }),
        ("another password", |running, _| {
            running.as_admin(
                "PUT",
                "/api/security/user/carol/password",
                r#"{"password":"password-two"}"#,
            );
        }),
        ("another role", |running, _| {
            running.as_admin(
                "PUT",
                "/api/security/user/carol/role",
                r#"{"role":"admin"}"#,
            );
        }),
        ("another deletion", |running, _| {
            running.as_admin("DELETE", "/api/security/user/carol", "");
        }),
    ];

    for (case, write) in writes {
        let mut running = Running::start();
        running.add_account(NAME, "admin");
        running.add_account("ops", "admin");
        running.add_account("carol", "user");
        let other = running.log_in("ops", PASSWORD);
        let earlier = running.log_in(NAME, PASSWORD);
        running.log_out_while_the_file_cannot_be_saved(&earlier);
        running.repair();
        assert!(running.file_holds(&earlier), "{case}: already removed");

        write(&running, &other);

        assert!(!running.file_holds(&earlier), "{case}: still in the file");
        running.restart();
        running.refused(&earlier, case);
    }
}

use std::fs::Permissions;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::process::{JSON, Server, free_port, spawn};
use crate::tempdir::TempDir;

const VALUE_BYTES: usize = 1 << 20;
const WRITES: usize = 200;
const REFUSED_BY_DISK: &str = "writes are refused until the disk accepts them";

fn configure(dir: &Path, folder: &Path, port: u16, durability: &str, recovery: bool) -> PathBuf {
    let tcp = free_port();
    let config = format!(
        "store:
  folder: {}
  shards: 4
  durability: {durability}
  crashRecovery: {{ enabled: {recovery} }}
server:
  http: {{ enabled: true, host: 127.0.0.1, port: {port} }}
  tcp: {{ enabled: true, host: 127.0.0.1, port: {tcp} }}
security:
  authentication: {{ enabled: false }}
log: {{ level: info, format: text }}
",
        folder.display()
    );
    let path = dir.join(format!("elysian-{port}.yaml"));
    std::fs::write(&path, config).unwrap_or_else(|err| panic!("{err}"));
    std::fs::write(dir.join(format!("tcp-{port}")), tcp.to_string())
        .unwrap_or_else(|err| panic!("{err}"));
    path
}

fn start(config: &Path, port: u16, folder: &Path) -> Arc<Server> {
    spawn(env!("CARGO_BIN_EXE_elysiandb"), config, port, folder, None)
}

fn run(config: &Path, args: &[&str]) -> (Option<i32>, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_elysiandb"))
        .arg("--config")
        .arg(config)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|err| panic!("cannot run the binary: {err}"));
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.code(), text)
}

fn status(s: &Server, method: &str, path: &str, body: &[u8]) -> u16 {
    s.client
        .send(method, path, JSON, body)
        .unwrap_or_else(|err| panic!("{method} {path}: {err}\n{}", s.log.string()))
        .status
}

fn read(s: &Server, path: &str) -> (u16, Vec<u8>) {
    let resp = s
        .client
        .get(path)
        .unwrap_or_else(|err| panic!("GET {path}: {err}\n{}", s.log.string()));
    (resp.status, resp.body)
}

fn write(s: &Server, i: usize) -> (u16, String) {
    let filler = char::from(b'a' + (i % 26) as u8)
        .to_string()
        .repeat(VALUE_BYTES);
    if i % 10 == 9 {
        let path = format!("/kv/k{i}");
        (status(s, "PUT", &path, filler.as_bytes()), path)
    } else {
        let body = format!(r#"{{"id":"d{i}","v":"{filler}"}}"#);
        let path = format!("/api/items/d{i}");
        (status(s, "POST", "/api/items", body.as_bytes()), path)
    }
}

fn tcp(dir: &Path, port: u16, command: &str) -> String {
    let tcp: u16 = std::fs::read_to_string(dir.join(format!("tcp-{port}")))
        .ok()
        .and_then(|text| text.parse().ok())
        .unwrap_or_else(|| panic!("no TCP port"));
    let mut conn = TcpStream::connect(("127.0.0.1", tcp)).unwrap_or_else(|err| panic!("{err}"));
    conn.set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap_or_else(|err| panic!("{err}"));
    writeln!(conn, "{command}").unwrap_or_else(|err| panic!("{err}"));
    let mut reply = String::new();
    BufReader::new(conn)
        .read_line(&mut reply)
        .unwrap_or_else(|err| panic!("{command}: {err}"));
    reply
}

fn replies_while_refusing(s: &Server, dir: &Path, port: u16) -> Vec<String> {
    let mut replies = vec![tcp(dir, port, "SET other value"), tcp(dir, port, "SAVE")];
    for (method, path) in [
        ("POST", "/api/items"),
        ("PUT", "/kv/other"),
        ("POST", "/save"),
        ("GET", "/health"),
        ("GET", "/ready"),
        ("GET", "/monitoring/overview"),
        ("GET", "/monitoring/details"),
    ] {
        let resp = s
            .client
            .send(method, path, JSON, br#"{"id":"other"}"#)
            .unwrap_or_else(|err| panic!("{method} {path}: {err}"));
        replies.push(format!(
            "{method} {path} {} {}",
            resp.status,
            String::from_utf8_lossy(&resp.body)
        ));
    }
    replies
}

fn copy_folder(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap_or_else(|err| panic!("{err}"));
    for entry in std::fs::read_dir(from).unwrap_or_else(|err| panic!("{err}")) {
        let entry = entry.unwrap_or_else(|err| panic!("{err}"));
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_folder(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap_or_else(|err| panic!("{err}"));
        }
    }
}

fn backup_holds_every_confirmed_write(durability: &str, recovery: bool) -> usize {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let folder = dir.path().join("data");
    let port = free_port();
    let config = configure(dir.path(), &folder, port, durability, recovery);
    let s = start(&config, port, &folder);

    let occupied = folder.join("log").join("000002.seg");
    let foreign = vec![b'x'; 200];
    let mut confirmed = Vec::new();
    let mut refused = false;
    for i in 0..WRITES {
        if i == 3 {
            std::fs::write(&occupied, &foreign).unwrap_or_else(|err| panic!("{err}"));
        }
        let (code, path) = write(&s, i);
        if code >= 300 {
            assert_eq!(code, 503, "write {i}\n{}", s.log.string());
            refused = true;
            break;
        }
        confirmed.push(path);
    }
    assert!(refused, "no write was refused\n{}", s.log.string());
    assert!(confirmed.len() > 30, "{} writes", confirmed.len());
    let replies = replies_while_refusing(&s, dir.path(), port);
    assert_eq!(replies[0].trim_end(), "ERR", "{replies:?}");
    for reply in &replies[2..4] {
        assert!(reply.contains(" 503 "), "{reply}");
        assert!(reply.contains("storage write failed"), "{reply}");
    }
    for reply in &replies {
        assert!(
            !reply.contains("000002.seg") && !reply.contains("Do not restart"),
            "a reply names the file: {reply}"
        );
    }
    let advice = format!(
        "log segment {} already holds data, so writes are refused. Do not restart the server and do not move this file. Run `elysiandb backup --url <address>`. Once it has succeeded, stop the server, restore the archive into an empty folder and start on it. Keep the old folder.",
        occupied.display()
    );
    let deadline = Instant::now() + Duration::from_secs(90);
    while !s.log.string().contains(&advice) {
        assert!(Instant::now() < deadline, "no advice:\n{}", s.log.string());
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        !s.log.string().contains(REFUSED_BY_DISK),
        "{}",
        s.log.string()
    );

    let want: Vec<(u16, Vec<u8>)> = confirmed.iter().map(|path| read(&s, path)).collect();
    assert!(want.iter().all(|(code, _)| *code == 200));

    let archives = dir.path().join("archives");
    std::fs::create_dir_all(&archives).unwrap_or_else(|err| panic!("{err}"));
    let url = format!("http://127.0.0.1:{port}");
    let output = archives.to_string_lossy().into_owned();
    let (code, text) = run(&config, &["backup", "--url", &url, "--output", &output]);
    assert_eq!(code, Some(0), "the backup failed: {text}");
    s.terminate();
    assert!(
        std::fs::read(&occupied).unwrap_or_default() == foreign,
        "the file in the way changed"
    );

    let archive = std::fs::read_dir(&archives)
        .unwrap_or_else(|err| panic!("{err}"))
        .filter_map(Result::ok)
        .map(|e| e.path())
        .next()
        .unwrap_or_else(|| panic!("no archive: {text}"));
    let restored = dir.path().join("restored");
    let new_port = free_port();
    let new_config = configure(dir.path(), &restored, new_port, durability, recovery);
    let (code, text) = run(
        &new_config,
        &["restore", &archive.to_string_lossy(), "--force"],
    );
    assert_eq!(code, Some(0), "the restore failed: {text}");
    let s = start(&new_config, new_port, &restored);
    for (path, want) in confirmed.iter().zip(&want) {
        assert!(
            read(&s, path) == *want,
            "{path} differs in the restored folder"
        );
    }
    s.terminate();

    let old = dir.path().join("old-without-the-file");
    copy_folder(&folder, &old);
    std::fs::remove_file(old.join("log").join("000002.seg")).unwrap_or_else(|err| panic!("{err}"));
    let old_port = free_port();
    let old_config = configure(dir.path(), &old, old_port, durability, recovery);
    let s = start(&old_config, old_port, &old);
    let missing = confirmed
        .iter()
        .filter(|path| read(&s, path).0 != 200)
        .count();
    s.terminate();

    missing
}

#[test]
fn test_a_disk_that_refuses_a_new_segment_is_still_reported() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let folder = dir.path().join("data");
    let port = free_port();
    let config = configure(dir.path(), &folder, port, "fsync", true);
    let s = start(&config, port, &folder);
    let log = folder.join("log");

    let mut refused = false;
    for i in 0..WRITES {
        if i == 3 {
            set_mode(&log, 0o500);
        }
        if write(&s, i).0 >= 300 {
            refused = true;
            break;
        }
    }
    let deadline = Instant::now() + Duration::from_secs(90);
    while refused && !s.log.string().contains(REFUSED_BY_DISK) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    set_mode(&log, 0o700);
    s.terminate();

    assert!(refused, "no write was refused\n{}", s.log.string());
    assert!(
        s.log.string().contains(REFUSED_BY_DISK),
        "{}",
        s.log.string()
    );
}

fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, Permissions::from_mode(mode))
        .unwrap_or_else(|err| panic!("cannot change {path:?}: {err}"));
}

#[test]
fn test_a_backup_holds_every_confirmed_write_while_a_segment_is_occupied_with_fsync() {
    assert_eq!(backup_holds_every_confirmed_write("fsync", true), 0);
}

#[test]
fn test_a_backup_holds_every_confirmed_write_while_a_segment_is_occupied_with_write() {
    assert_eq!(backup_holds_every_confirmed_write("write", true), 0);
}

#[test]
fn test_a_backup_holds_confirmed_writes_that_never_reached_the_log() {
    let missing = backup_holds_every_confirmed_write("default", false);
    assert!(missing > 0, "every confirmed write was in the log");
}

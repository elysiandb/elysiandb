use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use elysiandb::api;
use elysiandb::configuration::Config;
use elysiandb::globals;
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::storage;

use crate::process::{Server, binary, spawn};
use crate::restore::{free_port, run_binary, write_config};
use crate::tempdir::TempDir;

const PASSWORD: &str = "restore-test-password";
const COPIED: [&str; 5] = ["d1", "d2", "d3", "d4", "d5"];

fn plant(folder: &Path, documents: &[(&[u8], &str)]) {
    let _ = storage::close();
    let mut cfg = Config::default();
    cfg.store.folder = folder.to_string_lossy().into_owned();
    cfg.store.shards = 4;
    globals::set_config(Some(Arc::new(cfg)));
    storage::load_db();
    storage::load_json_db();
    for (name, id) in documents {
        let mut d = Map::from([("id".to_string(), Value::String(id.to_string()))]);
        if *id == "d1" {
            let link = Map::from([
                ("@entity".to_string(), Value::String("items".to_string())),
                ("id".to_string(), Value::String("i1".to_string())),
            ]);
            d.insert("link".to_string(), Value::Object(link));
        }
        assert!(api::write_entity(name, &mut d).is_empty());
    }
    storage::close().unwrap_or_else(|err| panic!("cannot close: {err}"));
}

fn server(dir: &Path, folder: &Path) -> (Arc<Server>, String) {
    let port = free_port();
    let config = write_config(dir, folder, port);
    let s = spawn(&binary(), &config, port, folder, Some(PASSWORD));
    s.login("admin", PASSWORD);
    (s, format!("http://127.0.0.1:{port}"))
}

fn shell(command: &str, cookies: &Path) -> Vec<u8> {
    let command = command.replacen(
        "curl ",
        &format!("curl -sS -f -b '{}' ", cookies.display()),
        1,
    );
    let out = Command::new("sh")
        .arg("-c")
        .arg(&command)
        .output()
        .unwrap_or_else(|err| panic!("cannot run sh: {err}"));
    assert!(
        out.status.success(),
        "{command}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn log_in(url: &str, cookies: &Path) {
    let body = format!(r#"{{"username":"admin","password":"{PASSWORD}"}}"#);
    let out = Command::new("curl")
        .args(["-sS", "-f", "-c"])
        .arg(cookies)
        .args(["-H", "Content-Type: application/json", "-d", body.as_str()])
        .arg(format!("{url}/api/security/login"))
        .output()
        .unwrap_or_else(|err| panic!("curl is needed by this test: {err}"));
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn printed(text: &str, label: &str, url: &str) -> String {
    text.lines()
        .find_map(|line| line.trim_start().strip_prefix(label))
        .unwrap_or_else(|| panic!("no {label} command: {text}"))
        .trim_start()
        .replace("http://<server>", url)
}

fn listed(s: &Server, path: &str) -> Vec<String> {
    let (status, body) = s.fetch("GET", path, "", "entity copy");
    assert_eq!(status, 200, "{path}: {}", String::from_utf8_lossy(&body));
    let mut ids = crate::process::listed_ids(&body, "entity copy", path);
    ids.sort();
    ids
}

fn others_are_untouched(s: &Server) {
    assert_eq!(listed(s, "/api/a\u{fffd}"), ["r1"]);
    assert_eq!(listed(s, "/api/a%FF"), ["p1"]);
    assert_eq!(listed(s, "/api/items"), ["i1", "i2"]);
}

#[test]
fn test_the_printed_commands_copy_an_entity_and_the_backup_restores() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let folder = dir.path().join("data");
    let mut documents: Vec<(&[u8], &str)> = vec![
        (b"items", "i1"),
        (b"items", "i2"),
        (b"a\xef\xbf\xbd", "r1"),
        (b"a%FF", "p1"),
    ];
    for id in COPIED {
        documents.push((b"a\xff", id));
    }
    plant(&folder, &documents);
    let out: PathBuf = dir.path().join("out");
    std::fs::create_dir_all(&out).unwrap_or_else(|err| panic!("cannot create a folder: {err}"));

    let config = write_config(dir.path(), &folder, free_port());
    let output = out.to_string_lossy().into_owned();
    let (code, text) = run_binary(&config, &["backup", "--output", output.as_str()]);
    assert_eq!(code, Some(1), "{text}");
    assert_eq!(std::fs::read_dir(&out).map(Iterator::count).ok(), Some(0));

    let (s, url) = server(dir.path(), &folder);
    let cookies = dir.path().join("cookies");
    log_in(&url, &cookies);
    let (status, body) = s.fetch("GET", "/api/backup", "", "entity copy");
    assert_eq!(status, 500);
    assert_eq!(body, br#"{"error":"unable to create the backup"}"#);
    assert!(
        s.log.string().contains("backups are refused until"),
        "{}",
        s.log.string()
    );

    let read = printed(&text, "read:", &url);
    let page = dir.path().join("page.json");
    for offset in (0..).step_by(2) {
        assert!(offset < 20, "the pages never end");
        let documents = shell(
            &read.replace("limit=1000&offset=0", &format!("limit=2&offset={offset}")),
            &cookies,
        );
        if documents.trim_ascii() == b"[]" {
            break;
        }
        std::fs::write(&page, documents).unwrap_or_else(|err| panic!("cannot write: {err}"));
        shell(
            &format!(
                "curl -H 'Content-Type: application/json' --data-binary '@{}' {url}/api/a-copy",
                page.display()
            ),
            &cookies,
        );
    }

    let old = shell(&printed(&text, "count:", &url), &cookies);
    let new = shell(&format!("curl {url}/api/a-copy/count"), &cookies);
    assert_eq!(old, new);
    assert_eq!(listed(&s, "/api/a-copy"), COPIED);
    shell(&printed(&text, "delete:", &url), &cookies);
    others_are_untouched(&s);

    let archive = out.join("after.tar.gz");
    shell(
        &format!("curl -o '{}' {url}/api/backup", archive.display()),
        &cookies,
    );
    s.terminate();

    let restored = dir.path().join("restored");
    let target = dir.path().join("target");
    std::fs::create_dir_all(&restored).unwrap_or_else(|err| panic!("cannot create: {err}"));
    let config = write_config(&restored, &target, free_port());
    let file = archive.to_string_lossy().into_owned();
    let (code, text) = run_binary(&config, &["restore", file.as_str(), "--force"]);
    assert_eq!(code, Some(0), "{text}");

    let (s, _) = server(&restored, &target);
    assert_eq!(listed(&s, "/api/a-copy"), COPIED);
    others_are_untouched(&s);
    s.terminate();
}

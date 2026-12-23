use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use elysiandb::api;
use elysiandb::backup;
use elysiandb::configuration::Config;
use elysiandb::globals;
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::gocompat::time::Time;
use elysiandb::httpd::bind_tcp4;
use elysiandb::security;
use elysiandb::storage;

use crate::restore::{run_binary, write_config};
use crate::tempdir::TempDir;

const WARNING: &str = "Warning: these entities may be missing from the list of entity types but still have documents. They are in the archive: ";
const NOT_READ: &str =
    "Warning: the list of entity types could not be read, so it was not checked.";
const OTHERS: usize = 11;

#[derive(Clone)]
enum Types {
    Listed(Vec<String>),
    Refused,
    Silent,
    Gone,
}

fn start(folder: &Path) {
    let _ = storage::close();
    let mut cfg = Config::default();
    cfg.store.folder = folder.to_string_lossy().into_owned();
    cfg.store.shards = 4;
    cfg.security.authentication.enabled = true;
    cfg.security.authentication.mode = "user".to_string();
    globals::set_config(Some(Arc::new(cfg)));
    storage::load_db();
    storage::load_json_db();
    security::init_admin_user_if_not_exists()
        .unwrap_or_else(|err| panic!("cannot create the admin: {err}"));
}

fn add(entity: &str, id: &str) {
    let mut d = Map::from([("id".to_string(), Value::String(id.to_string()))]);
    assert!(api::write_entity(entity.as_bytes(), &mut d).is_empty());
}

fn all_types() -> Vec<String> {
    let mut types = vec!["items".to_string(), "drafts".to_string()];
    types.extend((0..OTHERS).map(|i| format!("t{i:02}")));
    types
}

fn without(name: &str) -> Vec<String> {
    all_types().into_iter().filter(|t| t != name).collect()
}

fn archive(dir: &Path) -> Vec<u8> {
    start(&dir.join("data"));
    for entity in all_types() {
        add(&entity, "a");
    }
    let out = dir.join("source");
    std::fs::create_dir_all(&out).unwrap_or_else(|err| panic!("cannot create a folder: {err}"));
    let (path, _) = backup::write_file(&out, Time::now().utc())
        .unwrap_or_else(|err| panic!("the backup failed: {err}"));
    let _ = storage::close();
    std::fs::read(path).unwrap_or_else(|err| panic!("cannot read the archive: {err}"))
}

fn request_path(conn: &mut TcpStream) -> Option<String> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match conn.read(&mut byte) {
            Ok(1) => head.push(byte[0]),
            _ => return None,
        }
    }
    String::from_utf8_lossy(&head)
        .split(' ')
        .nth(1)
        .map(str::to_string)
}

fn answer(conn: &mut TcpStream, status: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = conn.write_all(head.as_bytes());
    let _ = conn.write_all(body);
}

fn fake_server(archive: Vec<u8>, before: Types, after: Types) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("local addr"));
    std::thread::spawn(move || {
        let mut held = Vec::new();
        let mut lists = vec![after.clone(), before];
        loop {
            let Ok((mut conn, _)) = listener.accept() else {
                return;
            };
            match request_path(&mut conn).as_deref() {
                Some("/api/backup") => {
                    answer(&mut conn, "200 OK", &archive);
                    if matches!(after, Types::Gone) {
                        return;
                    }
                }
                Some("/api/entity/types/name") => match lists.pop() {
                    Some(Types::Listed(names)) => {
                        let names: Vec<String> = names.iter().map(|n| format!("\"{n}\"")).collect();
                        let body = format!("{{\"entities\":[{}]}}", names.join(","));
                        answer(&mut conn, "200 OK", body.as_bytes());
                    }
                    Some(Types::Refused) => answer(&mut conn, "403 Forbidden", b"{}"),
                    Some(Types::Silent) => held.push(conn),
                    Some(Types::Gone) | None => {}
                },
                _ => answer(&mut conn, "404 Not Found", b""),
            }
        }
    });
    url
}

fn remote_backup(dir: &Path, url: &str, extra: &[&str]) -> String {
    let out = TempDir::new();
    let config = write_config(dir, &dir.join("unused"), 1);
    let folder = out.path().to_string_lossy().into_owned();
    let mut args = vec!["backup", "--url", url, "--output", folder.as_str()];
    args.extend_from_slice(extra);
    let (code, text) = run_binary(&config, &args);
    assert_eq!(code, Some(0), "the backup failed: {text}");
    assert!(text.contains("Backup written to "), "{text}");
    let written: Vec<_> = std::fs::read_dir(out.path())
        .unwrap_or_else(|err| panic!("cannot list the folder: {err}"))
        .filter_map(Result::ok)
        .map(|e| e.path())
        .collect();
    assert_eq!(written.len(), 1, "{written:?}");
    let file = std::fs::File::open(&written[0]).unwrap_or_else(|err| panic!("{err}"));
    backup::verify(file).unwrap_or_else(|err| panic!("{err}"));
    text
}

#[test]
fn test_a_remote_backup_warns_about_documents_of_a_type_the_server_does_not_list() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let tar = archive(dir.path());

    for extra in [&[][..], &["--no-verify"][..]] {
        let run = |before: Types, after: Types| {
            let url = fake_server(tar.clone(), before, after);
            remote_backup(dir.path(), &url, extra)
        };

        let text = run(
            Types::Listed(without("drafts")),
            Types::Listed(without("drafts")),
        );
        let expected = format!("{WARNING}\"drafts\". The server log gives the details.");
        assert!(text.contains(&expected), "{extra:?}: {text}");

        for (before, after) in [
            (all_types(), all_types()),
            (without("drafts"), all_types()),
            (all_types(), without("drafts")),
        ] {
            let text = run(Types::Listed(before), Types::Listed(after));
            assert!(!text.contains("Warning:"), "{extra:?}: {text}");
        }

        for (before, after) in [
            (Types::Refused, Types::Listed(all_types())),
            (Types::Listed(all_types()), Types::Refused),
            (Types::Listed(all_types()), Types::Gone),
        ] {
            let text = run(before, after);
            assert!(text.contains(NOT_READ), "{extra:?}: {text}");
            assert!(!text.contains(WARNING), "{extra:?}: {text}");
        }

        let text = run(Types::Listed(Vec::new()), Types::Listed(Vec::new()));
        assert!(text.contains(" and 3 more. "), "{extra:?}: {text}");
        assert!(!text.contains("_elysiandb_core_"), "{extra:?}: {text}");
    }

    let url = fake_server(tar, Types::Silent, Types::Listed(all_types()));
    let text = remote_backup(dir.path(), &url, &[]);
    assert!(text.contains(NOT_READ), "{text}");
}

#[test]
fn test_a_remote_backup_reads_the_entity_types_of_a_running_server_with_its_login() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    add("items", "a");
    let engine = storage::engine().expect("the storage engine is not open");
    engine
        .update(|tx| tx.put_bytes(b"drafts", b"d1", br#"{"id":"d1"}"#.to_vec(), None))
        .unwrap_or_else(|err| panic!("the write failed: {err}"));
    drop(engine);

    let listener = bind_tcp4("127.0.0.1:0").expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("local addr"));
    let server = elysiandb::boot::new_http_server();
    let serving = server.clone();
    let thread = std::thread::spawn(move || serving.serve(listener));

    let out = dir.path().join("out");
    std::fs::create_dir_all(&out).unwrap_or_else(|err| panic!("cannot create a folder: {err}"));
    let config = write_config(dir.path(), &dir.path().join("unused"), 1);
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_elysiandb"))
        .arg("--config")
        .arg(config)
        .args([
            "backup",
            "--url",
            url.as_str(),
            "--user",
            "admin",
            "--output",
        ])
        .arg(&out)
        .env("ELYSIANDB_PASSWORD", "admin")
        .output()
        .unwrap_or_else(|err| panic!("cannot run the binary: {err}"));

    let _ = server.shutdown_with_timeout(Duration::from_secs(5));
    let _ = thread.join();
    let _ = storage::close();

    let text = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "{text}");
    let expected = format!("{WARNING}\"drafts\". The server log gives the details.");
    assert!(text.contains(&expected), "{text}");
}

#[test]
fn test_a_remote_backup_over_a_reference_limit_names_no_verify() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    add("items", "a");
    let long = "a".repeat(130);
    let doc = format!(r#"{{"id":"a","{long}":{{"@entity":"t","id":"x"}}}}"#);
    let engine = storage::engine().expect("the storage engine is not open");
    engine
        .update(|tx| tx.put_bytes(b"items", b"a", doc.clone().into_bytes(), None))
        .unwrap_or_else(|err| panic!("the write failed: {err}"));
    let mut tar = Vec::new();
    backup::create(&mut tar, Time::now().utc()).unwrap_or_else(|err| panic!("{err}"));
    let _ = storage::close();
    let url = fake_server(tar, Types::Listed(all_types()), Types::Listed(all_types()));
    let out = TempDir::new();
    let config = write_config(dir.path(), &dir.path().join("unused"), 1);
    let folder = out.path().to_string_lossy().into_owned();

    let (code, text) = run_binary(
        &config,
        &["backup", "--url", &url, "--output", folder.as_str()],
    );

    assert_ne!(code, Some(0), "{text}");
    assert!(text.contains(r#"document "a" of "items""#), "{text}");
    assert!(
        text.contains("With --no-verify the archive is saved"),
        "{text}"
    );
}

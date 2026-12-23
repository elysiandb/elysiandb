use std::collections::BTreeSet;
use std::io::{Cursor, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use elysiandb::archive::{gzip, tar};
use elysiandb::ariane::KvFault;
use elysiandb::backup;
use elysiandb::boot;
use elysiandb::cmd;
use elysiandb::configuration::Config;
use elysiandb::crypto::sha256;
use elysiandb::globals;
use elysiandb::gocompat::time::Time;
use elysiandb::httpd::bind_tcp4;
use elysiandb::storage;

use crate::tempdir::TempDir;

fn start(folder: &Path) {
    let _ = storage::close();
    let mut cfg = Config::default();
    cfg.store.folder = folder.to_string_lossy().into_owned();
    cfg.store.shards = 4;
    globals::set_config(Some(Arc::new(cfg)));
    storage::load_db();
    storage::load_json_db();
    elysiandb::security::write_key("0123456789abcdef".repeat(64).as_bytes()).expect("users key");
}

fn folder(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::create_dir_all(&path).unwrap_or_else(|err| panic!("cannot create a folder: {err}"));
    path
}

pub(crate) fn entries(path: &Path) -> Vec<(String, Vec<u8>)> {
    let data = std::fs::read(path).unwrap_or_else(|err| panic!("cannot read: {err}"));
    let mut reader = tar::Reader::new(
        gzip::new_reader(data.as_slice()).unwrap_or_else(|err| panic!("not a gzip file: {err}")),
    );
    let mut out = Vec::new();
    loop {
        let header = match reader.next() {
            Ok(Some(header)) => header,
            Ok(None) => return out,
            Err(err) => panic!("not a tar file: {err}"),
        };
        let mut body = Vec::new();
        reader
            .read_to_end(&mut body)
            .unwrap_or_else(|err| panic!("cannot read an entry: {err}"));
        out.push((String::from_utf8_lossy(&header.name).into_owned(), body));
    }
}

fn with_keys(archive: &Path, out: &Path, keys: &str) -> PathBuf {
    let mut parts = entries(archive);
    let old = parts
        .iter()
        .find(|(name, _)| name == "kv/keys.jsonl")
        .map(|(_, body)| body.clone())
        .unwrap_or_default();
    let hex = |data: &[u8]| -> String {
        sha256::sum256(data)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    };
    for (name, body) in &mut parts {
        if name == "kv/keys.jsonl" {
            *body = keys.as_bytes().to_vec();
        }
        if name == "manifest.json" {
            let text = String::from_utf8_lossy(body)
                .replace(&hex(&old), &hex(keys.as_bytes()))
                .replace(
                    r#""kv_keys": 1"#,
                    &format!(r#""kv_keys": {}"#, keys.lines().count()),
                );
            *body = text.into_bytes();
        }
    }

    let path = out.join("changed.tar.gz");
    pack(&parts, &path);
    path
}

pub(crate) fn pack(parts: &[(String, Vec<u8>)], path: &Path) {
    let gz = gzip::Writer::new_level(Vec::new(), 1)
        .unwrap_or_else(|err| panic!("cannot compress: {err}"));
    let mut writer = tar::Writer::new(gz);
    for (name, body) in parts {
        writer
            .write_header(&tar::Header {
                typeflag: tar::TYPE_REG,
                name: name.clone().into_bytes(),
                size: body.len() as i64,
                mode: 0o600,
                ..tar::Header::default()
            })
            .unwrap_or_else(|err| panic!("cannot write: {err}"));
        writer
            .write_all(body)
            .unwrap_or_else(|err| panic!("cannot write: {err}"));
    }
    writer
        .close()
        .unwrap_or_else(|err| panic!("cannot close: {err}"));
    let mut gz = writer.into_inner();
    gz.close()
        .unwrap_or_else(|err| panic!("cannot close: {err}"));
    std::fs::write(path, gz.get_ref()).unwrap_or_else(|err| panic!("cannot create: {err}"));
}

fn http_delete(path: &str) {
    let handler = boot::new_http_handler(boot::new_router());
    let mut req = elysiandb::httpd::Request::new();
    req.header.set_method("DELETE");
    req.set_request_uri(path);
    let mut ctx = elysiandb::httpd::RequestCtx::new();
    ctx.init(&req, None);
    handler(&mut ctx);
    assert_eq!(ctx.response.status_code(), 204, "{path}");
}

fn put(key: &[u8]) {
    storage::put_key_value(key, b"v").unwrap_or_else(|err| panic!("{err}"));
}

fn refusal(out: &Path, skipping: bool) -> String {
    let written = if skipping {
        backup::write_file_skipping_unreadable(out, Time::now())
    } else {
        backup::write_file(out, Time::now())
    };
    match written {
        Ok(_) => panic!("the backup was written"),
        Err(err) => err.to_string(),
    }
}

const NOT_TEXT: [&[u8]; 4] = [b"k\xff", b"a/b%41\xfe", b"s*x\xfd", b"q?\xfc"];
const ADDRESSES: [&str; 4] = [
    "/kv/k%FF",
    "/kv/a%2Fb%2541%FE",
    "/kv/s%2Ax%FD",
    "/kv/q%3F%FC",
];
const TEXT: [&[u8]; 2] = [b"plain", b"k\xef\xbf\xbd"];

#[test]
fn test_a_key_that_is_not_utf_8_fails_the_backup_until_it_is_deleted() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    for key in NOT_TEXT.iter().chain(&TEXT) {
        put(key);
    }
    let out = folder(dir.path(), "out");
    let old = out.join("elysiandb-backup-20000101T000000Z.tar.gz");
    std::fs::write(&old, b"kept").unwrap_or_else(|err| panic!("cannot write: {err}"));

    let message = refusal(&out, false);
    assert_eq!(
        message,
        format!(
            "4 KV keys are not valid UTF-8 and cannot be saved: delete them, then make a new backup, see the documentation. Deleting a key whose name holds * or ? can also delete other keys. {}",
            globals::SHOW_KEYS_HINT
        )
    );
    assert_eq!(refusal(&out, true), message);
    backup::run_periodic(&out.to_string_lossy(), 1);
    let left: Vec<PathBuf> = std::fs::read_dir(&out)
        .unwrap_or_else(|err| panic!("cannot read the folder: {err}"))
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    assert_eq!(left, [old]);

    for path in ADDRESSES {
        http_delete(path);
    }

    for key in NOT_TEXT {
        assert!(storage::get_by_key(key).is_err(), "{key:?}");
    }
    for key in TEXT {
        assert!(storage::get_by_key(key).is_ok(), "{key:?}");
    }
    let (_, manifest) = backup::write_file(&out, Time::now()).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(manifest.kv_keys, TEXT.len() as i64);
    let _ = storage::close();
}

#[test]
fn test_the_refusal_gives_the_number_of_keys_without_their_names() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    for n in 0..12u8 {
        put(&[b'k', 0xf0 + n]);
    }

    let message = refusal(dir.path(), false);

    assert_eq!(
        message,
        format!(
            "12 KV keys are not valid UTF-8 and cannot be saved: delete them, then make a new backup, see the documentation. {}",
            globals::SHOW_KEYS_HINT
        )
    );
    let _ = storage::close();
}

#[test]
fn test_an_archive_with_a_key_encoding_is_refused_before_the_data_changes() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("source"));
    put(b"plain");
    let out = folder(dir.path(), "out");
    let (path, _) = backup::write_file(&out, Time::now()).unwrap_or_else(|err| panic!("{err}"));
    let archive = with_keys(
        &path,
        dir.path(),
        "{\"key\":\"a/8=\",\"key_encoding\":\"base64\",\"value\":\"v\"}\n",
    );

    start(&dir.path().join("data"));
    put(b"before");
    let data = std::fs::read(&archive).unwrap_or_else(|err| panic!("cannot read: {err}"));
    let message = match backup::restore(Cursor::new(data)) {
        Ok(_) => panic!("the archive was restored"),
        Err(err) => err.to_string(),
    };

    assert!(
        message.contains(r#"unknown field "key_encoding""#),
        "{message}"
    );
    assert_eq!(storage::get_by_key(b"before").ok(), Some(b"v".to_vec()));
    let _ = storage::close();
}

fn show_keys(args: &[&str]) -> (Option<i32>, String) {
    let printed = Arc::new(Mutex::new(Vec::new()));
    let code = Arc::new(Mutex::new(None));
    let output = printed.clone();
    let printf = cmd::set_printf(Some(Box::new(move |text| {
        output
            .lock()
            .unwrap_or_else(|err| panic!("{err}"))
            .extend_from_slice(text);
    })));
    let seen = code.clone();
    let exit = cmd::set_exit(Some(Box::new(move |status| {
        *seen.lock().unwrap_or_else(|err| panic!("{err}")) = Some(status);
    })));
    cmd::set_flag_args(args.iter().map(|arg| arg.as_bytes().to_vec()).collect());

    cmd::backup();

    cmd::set_printf(printf);
    cmd::set_exit(exit);
    cmd::set_flag_args(Vec::new());
    let text =
        String::from_utf8_lossy(&printed.lock().unwrap_or_else(|err| panic!("{err}"))).into_owned();
    let status = *code.lock().unwrap_or_else(|err| panic!("{err}"));
    (status, text)
}

fn keys() -> BTreeSet<Vec<u8>> {
    storage::list_keys().into_iter().collect()
}

#[test]
fn test_each_printed_address_deletes_exactly_its_key() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let data = dir.path().join("data");
    start(&data);
    let listed: [(&[u8], &str); 10] = [
        (b"\xff", "%FF"),
        (b"a%\xfe", "a%25%FE"),
        (b"a/\xfd", "a%2F%FD"),
        (b"a \xfc", "a%20%FC"),
        (b"a\n\xfb", "a%0A%FB"),
        (b"b\xfa", "b%FA"),
        (b"B\xfa", "B%FA"),
        (b"gone", "gone"),
        (b"..", "%2E%2E"),
        (b"a.b", "a%2Eb"),
    ];
    let patterns: [(&[u8], &str, &str); 3] = [
        (b"*\n\xf7", r#""*\n\xf7""#, "/kv/%5C%2A%0A%F7"),
        (b"*\xf9", r#""*\xf9""#, "/kv/%5C%2A%F9"),
        (b"?\xf8", r#""?\xf8""#, "/kv/%3F%F8"),
    ];
    let neighbours = [
        "\u{fffd}",
        "a%\u{fffd}",
        "a/\u{fffd}",
        "a \u{fffd}",
        "a\n\u{fffd}",
        "b\u{fffd}",
        "B\u{fffd}",
        "GONE",
        ".",
        "A.B",
        "plain",
    ];
    for (key, _) in listed {
        put(key);
    }
    for (key, _, _) in patterns {
        put(key);
    }
    for key in neighbours {
        put(key.as_bytes());
    }
    let e = storage::engine().expect("the storage engine is not open");
    for key in [b"gone".as_slice(), b"..", b"a.b"] {
        assert!(e.mark_kv_unreadable(key, KvFault::Missing), "{key:?}");
    }
    drop(e);

    let (status, text) = show_keys(&["backup", "--show-keys"]);

    assert_eq!(status, Some(1), "{text}");
    assert!(
        text.contains("KV keys listed: 13. No archive was written."),
        "{text}"
    );
    for (_, shown, _) in patterns {
        let line = format!("{shown}  no safe address, see the documentation");
        assert!(text.contains(&line), "{line}: {text}");
    }
    assert!(!text.contains("%2A"), "{text}");
    let printed: BTreeSet<&str> = text
        .lines()
        .filter(|line| !line.starts_with('"') && !line.contains("KV keys listed"))
        .filter_map(|line| line.split("  ").next())
        .collect();
    let addresses: BTreeSet<&str> = listed.iter().map(|(_, address)| *address).collect();
    assert_eq!(printed, addresses, "{text}");

    start(&data);
    over_http(|request| {
        for address in printed {
            let mut expected = keys();
            for (key, known) in listed {
                if known == address {
                    assert!(expected.remove(key), "{key:?}");
                }
            }

            let answer = request("DELETE", &format!("/kv/{address}"), "");

            assert!(answer.starts_with("HTTP/1.1 204"), "{address}: {answer}");
            assert_eq!(keys(), expected, "{address}");
        }
        for (key, _, address) in patterns {
            let mut expected = keys();
            assert!(expected.remove(key), "{key:?}");

            let answer = request("DELETE", address, "");

            assert!(answer.starts_with("HTTP/1.1 204"), "{address}: {answer}");
            assert_eq!(keys(), expected, "{address}");
        }
    });
    assert_eq!(keys().len(), neighbours.len());

    let (status, text) = show_keys(&["backup", "--show-keys"]);
    assert_eq!(status, None, "{text}");
    assert!(
        text.starts_with("No KV key blocks a backup. No archive was written."),
        "{text}"
    );

    let (status, text) = show_keys(&["backup", "--show-keys", "--skip-unreadable"]);
    assert_eq!(status, Some(1), "{text}");
    assert!(text.contains("--skip-unreadable"), "{text}");
    let _ = storage::close();
}

fn over_http(run: impl FnOnce(&dyn Fn(&str, &str, &str) -> String)) {
    let listener = bind_tcp4("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let server = boot::new_http_server();
    let serving = server.clone();
    let thread = std::thread::spawn(move || serving.serve(listener));

    run(&|method, path, body| {
        let mut connection = TcpStream::connect(addr).unwrap_or_else(|err| panic!("{err}"));
        connection
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap_or_else(|err| panic!("{err}"));
        write!(
            connection,
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap_or_else(|err| panic!("{err}"));
        let mut answer = Vec::new();
        connection
            .read_to_end(&mut answer)
            .unwrap_or_else(|err| panic!("{err}"));
        String::from_utf8_lossy(&answer).into_owned()
    });

    let _ = server.shutdown_with_timeout(Duration::from_secs(5));
    let _ = thread.join();
}

#[test]
fn test_the_documented_form_also_deletes_the_names_that_differ_only_in_case() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    let star: [&[u8]; 4] = [b"A*\xf6", b"a*\xf6", b"a*\xf5", "a*\u{fffd}".as_bytes()];
    let mark: [&[u8]; 2] = [b"Q?\xf4", b"q?\xf4"];
    let kept: [&[u8]; 3] = [b"a*b", b"ax\xf6", b"qx"];
    for key in star.iter().chain(&mark).chain(&kept) {
        put(key);
    }

    over_http(|request| {
        let found = request("GET", "/kv/A%5C%2A%F6", "");
        assert!(found.contains("A*") && found.contains("a*"), "{found}");

        let answer = request("DELETE", "/kv/A%5C%2A%F6", "");
        assert!(answer.starts_with("HTTP/1.1 204"), "{answer}");
        let left: BTreeSet<Vec<u8>> = mark.iter().chain(&kept).map(|key| key.to_vec()).collect();
        assert_eq!(keys(), left);

        let answer = request("DELETE", "/kv/Q%3F%F4", "");
        assert!(answer.starts_with("HTTP/1.1 204"), "{answer}");
        let left: BTreeSet<Vec<u8>> = kept.iter().map(|key| key.to_vec()).collect();
        assert_eq!(keys(), left);
    });
    let _ = storage::close();
}

#[test]
fn test_the_documented_steps_end_with_a_backup() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    start(&dir.path().join("data"));
    let other = "a*\u{fffd}";
    put(b"A*\xf6");
    storage::put_key_value(other.as_bytes(), b"kept value").unwrap_or_else(|err| panic!("{err}"));
    put(b"plain");
    let out = folder(dir.path(), "out");
    refusal(&out, false);

    over_http(|request| {
        let found = request("GET", "/kv/A%5C%2A%F6", "");
        assert!(
            found.contains("{\"key\":\"a*\u{fffd}\",\"value\":\"kept value\"}"),
            "{found}"
        );

        let answer = request("DELETE", "/kv/A%5C%2A%F6", "");
        assert!(answer.starts_with("HTTP/1.1 204"), "{answer}");
        assert!(storage::get_by_key(other.as_bytes()).is_err());

        let answer = request("PUT", &format!("/kv/{other}"), "kept value");
        assert!(answer.starts_with("HTTP/1.1 204"), "{answer}");
    });

    let (_, manifest) = backup::write_file(&out, Time::now()).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(manifest.kv_keys, 2);
    assert_eq!(
        storage::get_by_key(other.as_bytes()).ok(),
        Some(b"kept value".to_vec())
    );
    let _ = storage::close();
}

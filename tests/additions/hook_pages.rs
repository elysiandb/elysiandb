use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::process::{Server, binary, free_port, spawn_with, write_private};
use crate::repair_pages::{Level, Live, copy_folder, damage, pages_of};
use crate::tempdir::TempDir;

const FIXTURE: &str = "tests/compat/testdata/v0.4.0/hooked";
const ORIGIN: &str = "hook pages";
const COUNTED: &str = r#""n":400"#;
const HOOKED: &str = r#""seen":true"#;
const FEW_FILES: &str = "tests/support/few_files";
const FAILURES: usize = 100;

fn serve(dir: &Path, folder: &Path) -> Arc<Server> {
    serve_with(dir, folder, &binary(), &[])
}

fn serve_with(dir: &Path, folder: &Path, program: &str, env: &[(&str, &str)]) -> Arc<Server> {
    let port = free_port();
    let config = dir.join("hook.yaml");
    write_private(
        &config,
        format!(
            "store:
  folder: {}
  shards: 4
  flushIntervalSeconds: 3600
  memory: {{ limitMB: 256 }}
server:
  http: {{ enabled: true, host: 127.0.0.1, port: {port} }}
  tcp: {{ enabled: false, host: 127.0.0.1, port: 1 }}
log: {{ level: info, format: text }}
security:
  authentication: {{ enabled: false }}
api:
  hooks: {{ enabled: true }}
  schema: {{ enabled: true, strict: false }}
",
            folder.display()
        )
        .as_bytes(),
    );
    let mut all = vec![("ELYSIANDB_PROCS", "4")];
    all.extend_from_slice(env);
    spawn_with(program, &config, port, folder, None, &all)
}

fn get(s: &Server, path: &str) -> (u16, String) {
    let (status, body) = s.fetch("GET", path, "", ORIGIN);
    (status, String::from_utf8_lossy(&body).into_owned())
}

fn damaged_folder(dir: &Path) -> (PathBuf, Live) {
    let folder = dir.join("data");
    copy_folder(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join(FIXTURE),
        &folder,
    );
    write_private(&folder.join("users.key"), &[7u8; 1024]);
    let page = pages_of(&folder, "books", "documents", Level::Leaf).swap_remove(0);
    damage(&folder, &page);
    (folder, page)
}

fn assert_refused_then_served(path: &str, documents: usize) {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (folder, page) = damaged_folder(dir.path());
    let s = serve(dir.path(), &folder);

    for _ in 0..2 {
        let (status, body) = get(&s, path);
        assert_eq!(status, 500, "{path}: {body}\n{}", s.log.string());
        assert!(!body.contains("note 0"), "{path}: {body}");
        let (status, body) = get(&s, "/api/plain/one");
        assert_eq!(status, 200, "{body}\n{}", s.log.string());
    }

    damage(&folder, &page);
    let (status, body) = get(&s, path);
    assert_eq!(status, 200, "{path}: {body}\n{}", s.log.string());
    assert_eq!(body.matches(COUNTED).count(), documents, "{body}");
    assert_eq!(body.matches(HOOKED).count(), documents, "{body}");
}

#[test]
fn test_the_server_keeps_answering_while_hooks_fail() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let (folder, _) = damaged_folder(dir.path());
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join(FEW_FILES);
    let server = binary();
    let s = serve_with(
        dir.path(),
        &folder,
        &script.to_string_lossy(),
        &[("ELYSIANDB_LIMITED", server.as_str())],
    );

    for i in 0..FAILURES {
        for path in ["/api/notes/note-0", "/api/notes"] {
            s.client.close_idle_connections();
            let (status, body) = get(&s, path);
            assert_eq!(status, 500, "{i} {path}: {body}\n{}", s.log.string());
        }
    }

    s.client.close_idle_connections();
    let (status, body) = get(&s, "/api/plain/one");
    assert_eq!(status, 200, "{body}\n{}", s.log.string());
}

#[test]
fn test_a_hook_on_one_document_answers_500_on_a_damaged_page() {
    assert_refused_then_served("/api/notes/note-0", 1);
}

#[test]
fn test_a_hook_on_a_list_answers_500_on_a_damaged_page() {
    assert_refused_then_served("/api/notes", 3);
}

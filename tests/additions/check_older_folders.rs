use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use elysiandb::ariane;
use elysiandb::durable::{MANIFEST_FILE, PAGE_HEADER_SIZE, PAGES_FOLDER};
use elysiandb::pagetree;

use crate::process::{binary, free_port, write_private};
use crate::tempdir::TempDir;

const FIXTURES: &str = "tests/compat/testdata/v0.4.0";
const CLEAN: &str = "clean";
const KILLED: &str = "killed";
const SEGMENT: &str = "log/000001.seg";

const REPLAYS: &str = "The log replays cleanly";
const EVERY_PAGE: &str = "Every data page can be read";
const FAILED: &str = "The check failed";

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap_or_else(|err| panic!("{}: {err}", to.display()));
    let entries = std::fs::read_dir(from).unwrap_or_else(|err| panic!("{}: {err}", from.display()));
    for entry in entries.flatten() {
        let (path, target) = (entry.path(), to.join(entry.file_name()));
        if path.is_dir() {
            copy_tree(&path, &target);
        } else {
            std::fs::copy(&path, &target).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
        }
    }
}

fn older_folder(dir: &Path, kind: &str) -> PathBuf {
    let folder = dir.join("data");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(FIXTURES)
        .join(kind);
    copy_tree(&fixture, &folder);
    write_private(&folder.join("users.key"), &[7u8; 1024]);
    folder
}

fn read_file(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap_or_else(|err| panic!("cannot read {}: {err}", path.display()))
}

fn write_file(path: &Path, data: &[u8]) {
    std::fs::write(path, data).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
}

fn flip(path: &Path, at: usize) {
    let mut data = read_file(path);
    data[at] ^= 0xff;
    write_file(path, &data);
}

fn state(dir: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut out = BTreeMap::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        let entries = std::fs::read_dir(&d).unwrap_or_else(|err| panic!("{}: {err}", d.display()));
        for path in entries.flatten().map(|e| e.path()) {
            if path.is_dir() {
                todo.push(path.clone());
                out.insert(path, None);
            } else {
                let data = read_file(&path);
                out.insert(path, Some(data));
            }
        }
    }
    out
}

fn check(dir: &Path, folder: &Path) -> (Option<i32>, String) {
    let config = dir.join("check.yaml");
    write_private(
        &config,
        format!(
            "store:
  folder: {}
  shards: 4
  flushIntervalSeconds: 3600
server:
  http: {{ enabled: true, host: 127.0.0.1, port: {} }}
  tcp: {{ enabled: false, host: 127.0.0.1, port: 1 }}
log: {{ level: info, format: text }}
security:
  authentication: {{ enabled: false }}
",
            folder.display(),
            free_port()
        )
        .as_bytes(),
    );

    let before = state(folder);
    let out = Command::new(binary())
        .arg("--config")
        .arg(&config)
        .args(["repair-log", "--check"])
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|err| panic!("cannot run the binary: {err}"));
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    let after = state(folder);

    let changed: Vec<&PathBuf> = before
        .keys()
        .chain(after.keys())
        .filter(|path| before.get(*path) != after.get(*path))
        .collect();
    assert!(changed.is_empty(), "the check changed {changed:?}: {text}");

    (out.status.code(), text)
}

fn page_of(folder: &Path, entity: &str) -> (PathBuf, usize) {
    let manifest = ariane::parse_manifest(&read_file(&folder.join(MANIFEST_FILE)))
        .unwrap_or_else(|err| panic!("the manifest cannot be read: {err}"));
    let found = manifest
        .entities
        .iter()
        .find(|e| e.name == entity.as_bytes())
        .unwrap_or_else(|| panic!("no entity {entity} in the manifest"));

    let (mut id, mut size) = (found.slots.id, found.slots.size);
    loop {
        let path = folder
            .join(PAGES_FOLDER)
            .join(format!("{:06}.pgs", id >> 32));
        let start = (id & u64::from(u32::MAX)) as usize + PAGE_HEADER_SIZE as usize;
        let data = read_file(&path);
        let page = pagetree::decode(&data[start..start + size as usize])
            .unwrap_or_else(|err| panic!("page {id:x}: {err}"));
        match page.kids().first() {
            Some(kid) => (id, size) = (kid.id(), kid.size()),
            None => return (path, start + size as usize / 2),
        }
    }
}

#[test]
fn test_check_reads_a_stopped_0_4_0_folder_without_writing() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let folder = older_folder(dir.path(), CLEAN);

    let (code, text) = check(dir.path(), &folder);
    assert_eq!(code, Some(0), "{text}");
    assert!(text.contains(REPLAYS), "{text}");
    assert!(text.contains(EVERY_PAGE), "{text}");
}

#[test]
fn test_check_replays_a_killed_0_4_0_folder_without_writing() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let folder = older_folder(dir.path(), KILLED);

    let (code, text) = check(dir.path(), &folder);
    assert_eq!(code, Some(0), "{text}");
    assert!(text.contains(REPLAYS), "{text}");
    assert!(!text.contains(&format!("{REPLAYS}: 0 batches")), "{text}");
    assert!(text.contains(EVERY_PAGE), "{text}");
}

struct Case {
    name: &'static str,
    kind: &'static str,
    damage: fn(&Path),
    code: Option<i32>,
    says: &'static str,
}

const CASES: &[Case] = &[
    Case {
        name: "torn end of the log",
        kind: KILLED,
        damage: |folder| {
            let path = folder.join(SEGMENT);
            let mut data = read_file(&path);
            data.truncate(data.len() - 7);
            write_file(&path, &data);
        },
        code: Some(0),
        says: "torn batch",
    },
    Case {
        name: "damage inside the log",
        kind: KILLED,
        damage: |folder| {
            let path = folder.join(SEGMENT);
            let len = read_file(&path).len();
            flip(&path, len - 5000);
        },
        code: None,
        says: "The log is damaged",
    },
    Case {
        name: "last manifest, with a previous one",
        kind: CLEAN,
        damage: |folder| flip(&folder.join(MANIFEST_FILE), 0),
        code: Some(0),
        says: "The last checkpoint",
    },
    Case {
        name: "only manifest",
        kind: KILLED,
        damage: |folder| flip(&folder.join(MANIFEST_FILE), 0),
        code: Some(1),
        says: FAILED,
    },
    Case {
        name: "documents page",
        kind: CLEAN,
        damage: |folder| {
            let (path, at) = page_of(folder, "books");
            flip(&path, at);
        },
        code: Some(1),
        says: "Page of entity books (documents) cannot be read",
    },
    Case {
        name: "root page of a small entity",
        kind: CLEAN,
        damage: |folder| {
            let (path, at) = page_of(folder, "notes");
            flip(&path, at);
        },
        code: Some(1),
        says: FAILED,
    },
    Case {
        name: "header of the log segment",
        kind: CLEAN,
        damage: |folder| flip(&folder.join(SEGMENT), 0),
        code: None,
        says: "",
    },
    Case {
        name: "missing log segment",
        kind: KILLED,
        damage: |folder| {
            let path = folder.join(SEGMENT);
            std::fs::remove_file(&path).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
        },
        code: None,
        says: "",
    },
];

#[test]
fn test_check_of_a_damaged_0_4_0_folder_writes_nothing() {
    let _serial = crate::serial();
    for case in CASES {
        let dir = TempDir::new();
        let folder = older_folder(dir.path(), case.kind);
        (case.damage)(&folder);

        let (code, text) = check(dir.path(), &folder);
        let name = case.name;
        assert!(code.is_some(), "{name}: the check was killed: {text}");
        if let Some(expected) = case.code {
            assert_eq!(code, Some(expected), "{name}: {text}");
        }
        assert!(text.contains(case.says), "{name}: {text}");
    }
}

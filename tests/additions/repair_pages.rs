use std::collections::{BTreeMap, BTreeSet};
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use elysiandb::archive::{gzip, tar};
use elysiandb::ariane::{self, Engine, INDEX_SORT, IndexSpec, Manifest, Options, PageRoot};
use elysiandb::cmd;
use elysiandb::durable::{MANIFEST_FILE, PAGE_HEADER_SIZE, PAGES_FOLDER, page_segment_name};
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::journal;
use elysiandb::pagetree;

use crate::process::{Server, binary, free_port, spawn, write_private};
use crate::tempdir::TempDir;

const ITEMS: &str = "items";
const ACLS: &str = "_elysiandb_core_acl";
const USERS: &str = "_elysiandb_core_user";
const READERS: usize = 70;
const SECRET: &str = "never-shown";
const PASSWORD: &str = "repair-pages-test-password";
const CACHED: i64 = 8 << 20;
const PROCESS_LIMIT: Duration = Duration::from_secs(30);
const STAYS_UP: Duration = Duration::from_millis(500);

const STOPS: &str = "The server stops at the start because of these pages.";
const CAN_STOP: &str = "The server can stop at the start because of these pages.";
const STARTS: &str = "The server starts, but requests that read these pages are answered `500`.";
const REBUILD: &str = "Every document page can be read. Keep a copy of the data folder first. Make a backup with `elysiandb backup`: it fails and names the documents if one of them cannot be read. Restoring it rebuilds the damaged pages.";
const OLD_BACKUP: &str =
    "Keep a copy of the data folder first. Restore a backup made before the damage.";
const COUNT_FAILED: &str = "cannot count the data held by the log";
const WARNING: &str = "Skipping the batch does not repair these pages. The server starts, but requests that read them are answered `500`.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Level {
    Root,
    Inner,
    Leaf,
}

#[derive(Clone, Debug)]
pub(crate) struct Live {
    entity: String,
    kind: &'static str,
    level: Level,
    segment: u32,
    offset: u64,
    size: u32,
    parents: Vec<(u32, u64)>,
}

impl Live {
    fn place(&self) -> (u32, u64) {
        (self.segment, self.offset)
    }
}

fn page_path(dir: &Path, segment: u32) -> PathBuf {
    dir.join(PAGES_FOLDER).join(page_segment_name(segment))
}

fn read_file(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap_or_else(|err| panic!("cannot read {}: {err}", path.display()))
}

fn manifest(dir: &Path) -> Manifest {
    ariane::parse_manifest(&read_file(&dir.join(MANIFEST_FILE)))
        .unwrap_or_else(|err| panic!("the manifest cannot be read: {err}"))
}

fn live_pages(dir: &Path) -> Vec<Live> {
    let mut out = Vec::new();
    for me in &manifest(dir).entities {
        let entity = String::from_utf8_lossy(&me.name).into_owned();
        let indexes = me.indexes.iter().chain(&me.derived);
        let trees: Vec<(&'static str, &PageRoot)> = [("documents", &me.slots), ("ids", &me.ids)]
            .into_iter()
            .chain(indexes.filter(|i| !i.dormant).map(|i| ("index", &i.root)))
            .filter(|(_, root)| root.id != 0)
            .collect();
        for (kind, root) in trees {
            let mut todo = vec![(root.id, root.size, Vec::new())];
            while let Some((id, size, parents)) = todo.pop() {
                let (segment, offset) = ((id >> 32) as u32, id & u64::from(u32::MAX));
                let data = read_file(&page_path(dir, segment));
                let start = offset as usize + PAGE_HEADER_SIZE as usize;
                let page = pagetree::decode(&data[start..start + size as usize])
                    .unwrap_or_else(|err| panic!("page {id:x}: {err}"));
                let mut path: Vec<(u32, u64)> = parents.clone();
                path.push((segment, offset));
                todo.extend(page.kids().iter().map(|k| (k.id(), k.size(), path.clone())));
                let level = match (parents.is_empty(), page.leaf()) {
                    (true, _) => Level::Root,
                    (false, false) => Level::Inner,
                    (false, true) => Level::Leaf,
                };
                out.push(Live {
                    entity: entity.clone(),
                    kind,
                    level,
                    segment,
                    offset,
                    size,
                    parents,
                });
            }
        }
    }
    out
}

pub(crate) fn pages_of(dir: &Path, entity: &str, kind: &str, level: Level) -> Vec<Live> {
    let found: Vec<Live> = live_pages(dir)
        .into_iter()
        .filter(|p| p.entity == entity && p.kind == kind && p.level == level)
        .collect();
    assert!(!found.is_empty(), "no {level:?} page of {kind} in {entity}");
    found
}

pub(crate) fn damage(dir: &Path, page: &Live) {
    let path = page_path(dir, page.segment);
    let mut data = read_file(&path);
    data[page.offset as usize + PAGE_HEADER_SIZE as usize + page.size as usize / 2] ^= 0xff;
    std::fs::write(&path, data).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
}

fn line_of(page: &Live) -> String {
    format!(
        "Page of entity {} ({}) cannot be read: pages/{}, offset {}: durable: page checksum mismatch.\n",
        page.entity,
        page.kind,
        page_segment_name(page.segment),
        page.offset
    )
}

pub(crate) fn copy_folder(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap_or_else(|err| panic!("{}: {err}", to.display()));
    let entries = std::fs::read_dir(from).unwrap_or_else(|err| panic!("{}: {err}", from.display()));
    for entry in entries.flatten() {
        let (path, target) = (entry.path(), to.join(entry.file_name()));
        if path.is_dir() {
            copy_folder(&path, &target);
        } else {
            std::fs::copy(&path, &target).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
        }
    }
}

pub(crate) fn folder_state(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        let entries = std::fs::read_dir(&d).unwrap_or_else(|err| panic!("{}: {err}", d.display()));
        for path in entries.flatten().map(|e| e.path()) {
            if path.is_dir() {
                todo.push(path);
            } else {
                let data = read_file(&path);
                out.insert(path, data);
            }
        }
    }
    out
}

fn options(dir: &Path, cache_bytes: i64) -> Options {
    Options {
        folder: dir.to_path_buf(),
        shards: 4,
        durability: journal::Mode::Write,
        cache_bytes,
        ..Options::default()
    }
}

fn open(dir: &Path) -> Arc<Engine> {
    ariane::open(options(dir, 0)).unwrap_or_else(|err| panic!("cannot open the engine: {err}"))
}

fn doc(i: usize) -> Map {
    Map::from([
        ("id".to_string(), Value::String(id_of(i))),
        ("rank".to_string(), Value::Int(i as i64)),
        ("body".to_string(), Value::String(SECRET.to_string())),
    ])
}

fn id_of(i: usize) -> String {
    format!("{SECRET}-{i:05}")
}

fn put(e: &Engine, entity: &str, range: std::ops::Range<usize>) {
    e.update(|tx| {
        for i in range.clone() {
            tx.put(entity.as_bytes(), id_of(i).as_bytes(), &doc(i))?;
        }
        Ok(())
    })
    .unwrap_or_else(|err| panic!("the write failed: {err}"));
}

fn seed(dir: &Path, entity: &str, docs: usize) {
    let e = open(dir);
    for start in (0..docs).step_by(500) {
        put(&e, entity, start..docs.min(start + 500));
    }
    assert!(e.ensure_index(entity.as_bytes(), &IndexSpec::new(INDEX_SORT, "rank")));
    e.checkpoint()
        .unwrap_or_else(|err| panic!("the checkpoint failed: {err}"));
    e.close()
        .unwrap_or_else(|err| panic!("cannot close the engine: {err}"));
}

fn seed_with_a_log(dir: &Path, entity: &str) {
    seed(dir, entity, 400);
    let e = open(dir);
    put(&e, "before", 0..1);
    put(&e, "target", 0..1);
    put(&e, "later", 0..1);
    e.flush_log()
        .unwrap_or_else(|err| panic!("the log could not be flushed: {err}"));
    e.abandon();
}

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    fn sink(&self) -> cmd::Sink {
        let buf = self.0.clone();
        Arc::new(move |b: &[u8]| {
            buf.lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend_from_slice(b)
        })
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap_or_else(|e| e.into_inner())).into_owned()
    }
}

fn check(dir: &Path, cache_bytes: i64) -> (i32, String) {
    let before = folder_state(dir);
    let captured = Captured::default();
    let code = cmd::check_worker(options(dir, cache_bytes), captured.sink());
    let text = captured.text();
    assert!(folder_state(dir) == before, "the check changed the folder");
    assert!(!text.contains(SECRET), "the output shows content: {text}");
    (code, text)
}

fn skip_target(dir: &Path, cache_bytes: i64) -> (i32, String) {
    let captured = Captured::default();
    let code = cmd::check_worker(options(dir, cache_bytes), captured.sink());
    assert!(code == cmd::EXIT_DONE || code == cmd::EXIT_ERROR);
    let target = captured
        .text()
        .lines()
        .filter_map(|l| l.strip_prefix("\u{1e}repair-log batch "))
        .nth(1)
        .and_then(|l| {
            let mut f = l.split(' ').map(str::parse::<u64>);
            Some((f.next()?.ok()?, f.next()?.ok()?))
        })
        .unwrap_or_else(|| panic!("no second batch: {}", captured.text()));

    let before = folder_state(dir);
    let captured = Captured::default();
    let mut input = Cursor::new(format!("{}-{}\n", target.0, target.1).into_bytes());
    let code = cmd::skip_batches(
        options(dir, cache_bytes),
        &[target],
        &mut input,
        captured.sink(),
    );
    let text = captured.text();
    assert!(!text.contains(SECRET), "the output shows content: {text}");
    if code == cmd::EXIT_REFUSED {
        assert!(
            folder_state(dir) == before,
            "the refusal changed the folder"
        );
        assert!(!text.contains("to skip this batch:"), "{text}");
    }
    (code, text)
}

#[test]
fn test_check_reads_every_page_of_a_healthy_folder() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    seed(dir.path(), ITEMS, 400);

    let (code, text) = check(dir.path(), 0);

    assert_eq!(code, cmd::EXIT_DONE, "{text}");
    assert!(
        text.starts_with("Replaying the log, then reading every data page, without writing to the data folder. This can take time on a large folder.\n"),
        "{text}"
    );
    assert!(
        text.contains("Reading the data pages, at most 1 MB.\n"),
        "{text}"
    );
    let live = live_pages(dir.path()).len();
    assert!(live > 20, "only {live} pages");
    assert!(
        text.ends_with(&format!(
            "Every data page can be read: {live} pages, 1 MB.\n"
        )),
        "{text}"
    );
}

#[test]
fn test_check_names_a_damaged_page_by_its_place_only() {
    let _serial = crate::serial();
    let seeded = TempDir::new();
    seed(seeded.path(), ITEMS, 400);

    for (kind, cache, start, advice) in [
        ("documents", 0, STOPS, OLD_BACKUP),
        ("documents", CACHED, STARTS, OLD_BACKUP),
        ("ids", 0, STARTS, REBUILD),
        ("index", 0, STARTS, REBUILD),
        ("index", CACHED, STARTS, REBUILD),
    ] {
        let dir = TempDir::new();
        copy_folder(seeded.path(), dir.path());
        let page = pages_of(dir.path(), ITEMS, kind, Level::Leaf).swap_remove(0);
        damage(dir.path(), &page);

        let (code, text) = check(dir.path(), cache);

        assert_eq!(code, cmd::EXIT_ERROR, "{kind}: {text}");
        assert!(text.contains("The log replays cleanly: "), "{kind}: {text}");
        assert!(
            text.ends_with(&format!(
                "{}1 page cannot be read: 1 of {kind}.\n{start}\n{advice}\n",
                line_of(&page)
            )),
            "{kind}: {text}"
        );
    }
}

#[test]
fn test_check_reads_past_damaged_pages() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    seed(dir.path(), ITEMS, 400);
    let damaged: Vec<Live> = ["documents", "ids", "index"]
        .iter()
        .flat_map(|kind| pages_of(dir.path(), ITEMS, kind, Level::Leaf).split_off(5))
        .collect();
    let counts: Vec<String> = ["documents", "ids", "index"]
        .iter()
        .map(|kind| {
            let n = damaged.iter().filter(|p| p.kind == *kind).count();
            format!("{n} of {kind}")
        })
        .collect();
    assert!(damaged.len() < 20, "{} pages", damaged.len());
    for page in &damaged {
        damage(dir.path(), page);
    }

    let (code, text) = check(dir.path(), CACHED);

    assert_eq!(code, cmd::EXIT_ERROR, "{text}");
    for page in &damaged {
        assert!(text.contains(&line_of(page)), "{page:?}: {text}");
    }
    assert!(
        text.contains(&format!(
            "\n{} pages cannot be read: {}.\n",
            damaged.len(),
            counts.join(", ")
        )),
        "{text}"
    );
}

#[test]
fn test_a_certain_stop_wins_over_other_damage() {
    let _serial = crate::serial();
    let seeded = TempDir::new();
    seed(seeded.path(), ACLS, 400);
    let e = open(seeded.path());
    put(&e, ITEMS, 0..400);
    e.checkpoint()
        .unwrap_or_else(|err| panic!("the checkpoint failed: {err}"));
    e.close()
        .unwrap_or_else(|err| panic!("cannot close the engine: {err}"));

    for pages in [
        [(ACLS, "documents"), (ITEMS, "ids")],
        [(ACLS, "ids"), (ITEMS, "documents")],
        [(ITEMS, "documents"), (ITEMS, "ids")],
    ] {
        let dir = TempDir::new();
        copy_folder(seeded.path(), dir.path());
        for (entity, kind) in pages {
            damage(
                dir.path(),
                &pages_of(dir.path(), entity, kind, Level::Leaf)[0],
            );
        }

        let (code, text) = check(dir.path(), 0);

        assert_eq!(code, cmd::EXIT_ERROR, "{pages:?}: {text}");
        assert!(
            text.ends_with(&format!("\n{STOPS}\n{OLD_BACKUP}\n")),
            "{pages:?}: {text}"
        );
    }
}

#[test]
fn test_a_damaged_root_page_stops_both_commands_without_writing() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    seed_with_a_log(dir.path(), USERS);
    let root = pages_of(dir.path(), USERS, "documents", Level::Root).swap_remove(0);
    damage(dir.path(), &root);
    let failure = format!(
        "no readable checkpoint: MANIFEST: page {:x}: durable: page checksum mismatch",
        (u64::from(root.segment) << 32) | root.offset
    );

    let before = folder_state(dir.path());

    let (code, text) = check(dir.path(), 0);
    assert_eq!(code, cmd::EXIT_ERROR, "{text}");
    assert!(
        text.contains(&format!("The check failed: {failure}")),
        "{text}"
    );

    assert!(
        folder_state(dir.path()) == before,
        "the check changed the folder"
    );

    let captured = Captured::default();
    let mut input = Cursor::new(b"1-1\n".to_vec());
    let code = cmd::skip_batches(
        options(dir.path(), 0),
        &[(1, 1)],
        &mut input,
        captured.sink(),
    );
    let text = captured.text();
    assert_eq!(code, cmd::EXIT_ERROR, "{text}");
    assert!(
        text.contains(&format!("The repair failed: {failure}")),
        "{text}"
    );
    assert!(!text.contains(SECRET), "{text}");
    assert!(
        folder_state(dir.path()) == before,
        "the repair changed the folder"
    );
}

#[test]
fn test_check_ignores_unused_pages() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    seed(dir.path(), ITEMS, 400);
    let old = pages_of(dir.path(), ITEMS, "documents", Level::Leaf);
    let e = open(dir.path());
    put(&e, ITEMS, 0..400);
    e.checkpoint()
        .unwrap_or_else(|err| panic!("the checkpoint failed: {err}"));
    e.close()
        .unwrap_or_else(|err| panic!("cannot close the engine: {err}"));
    let used: BTreeSet<(u32, u64)> = live_pages(dir.path()).iter().map(Live::place).collect();
    let unused: Vec<&Live> = old.iter().filter(|p| !used.contains(&p.place())).collect();
    assert!(!unused.is_empty(), "every old page is still used");
    for page in unused {
        damage(dir.path(), page);
    }

    let (code, text) = check(dir.path(), 0);

    assert_eq!(code, cmd::EXIT_DONE, "{text}");
}

#[test]
fn test_check_counts_at_least_the_pages_it_can_reach() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    seed(dir.path(), ITEMS, 6000);
    let inner = pages_of(dir.path(), ITEMS, "ids", Level::Inner).swap_remove(0);
    let outside = pages_of(dir.path(), ITEMS, "ids", Level::Leaf)
        .into_iter()
        .find(|p| !p.parents.contains(&inner.place()))
        .unwrap_or_else(|| panic!("no leaf outside the damaged page"));
    damage(dir.path(), &inner);
    damage(dir.path(), &outside);

    let (code, text) = check(dir.path(), 0);

    assert_eq!(code, cmd::EXIT_ERROR, "{text}");
    for page in [&inner, &outside] {
        assert!(text.contains(&line_of(page)), "{text}");
    }
    assert!(
        text.contains("At least 2 pages cannot be read: 2 of ids.\n"),
        "{text}"
    );
}

#[test]
fn test_check_names_twenty_damaged_pages_at_most() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    seed(dir.path(), ITEMS, 2000);
    let leaves = pages_of(dir.path(), ITEMS, "ids", Level::Leaf);
    for page in &leaves[..23] {
        damage(dir.path(), page);
    }

    let (code, text) = check(dir.path(), 0);

    assert_eq!(code, cmd::EXIT_ERROR, "{text}");
    assert_eq!(text.matches("Page of entity ").count(), 20, "{text}");
    assert!(
        text.contains("… and 3 more pages.\n23 pages cannot be read: 23 of ids.\n"),
        "{text}"
    );
}

#[test]
fn test_repair_refuses_when_the_server_would_stop_anyway() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    seed_with_a_log(dir.path(), ITEMS);
    let page = pages_of(dir.path(), ITEMS, "documents", Level::Leaf).swap_remove(0);
    damage(dir.path(), &page);

    let (code, text) = skip_target(dir.path(), 0);
    assert_eq!(code, cmd::EXIT_REFUSED, "{text}");
    assert!(text.contains("then reading every data page"), "{text}");
    assert!(text.contains(&line_of(&page)), "{text}");
    assert!(
        text.contains(&format!("Skipping the batch would not let the server start: these pages stop it. Nothing was changed. {OLD_BACKUP}")),
        "{text}"
    );

    let (code, text) = skip_target(dir.path(), CACHED);
    assert_eq!(code, cmd::EXIT_DONE, "{text}");
    assert!(text.contains(&line_of(&page)), "{text}");
    let (warning, question) = (text.find(WARNING), text.find("to skip this batch:"));
    assert!(warning.is_some() && warning < question, "{text}");
}

#[test]
fn test_repair_warns_about_damaged_ids_and_indexes() {
    let _serial = crate::serial();
    let seeded = TempDir::new();
    seed_with_a_log(seeded.path(), ITEMS);
    for kind in ["ids", "index"] {
        let dir = TempDir::new();
        copy_folder(seeded.path(), dir.path());
        let page = pages_of(dir.path(), ITEMS, kind, Level::Leaf).swap_remove(0);
        damage(dir.path(), &page);

        let (code, text) = skip_target(dir.path(), 0);

        assert_eq!(code, cmd::EXIT_DONE, "{kind}: {text}");
        assert!(text.contains(&line_of(&page)), "{kind}: {text}");
        assert!(text.contains(WARNING), "{kind}: {text}");
    }
}

#[test]
fn test_damaged_internal_entities_can_stop_the_server() {
    let _serial = crate::serial();
    let seeded = TempDir::new();
    seed_with_a_log(seeded.path(), ACLS);
    let stops = "would not let the server start: these pages stop it.";
    let can_stop = "may not let the server start: these pages can stop it.";
    for (kind, cache, start, refusal) in [
        ("documents", 0, STOPS, stops),
        ("documents", CACHED, CAN_STOP, can_stop),
        ("ids", CACHED, CAN_STOP, can_stop),
        ("index", CACHED, CAN_STOP, can_stop),
    ] {
        let dir = TempDir::new();
        copy_folder(seeded.path(), dir.path());
        damage(
            dir.path(),
            &pages_of(dir.path(), ACLS, kind, Level::Leaf)[0],
        );

        let (code, text) = check(dir.path(), cache);
        assert_eq!(code, cmd::EXIT_ERROR, "{kind}: {text}");
        assert!(
            text.ends_with(&format!("\n{start}\n{OLD_BACKUP}\n")),
            "{kind}: {text}"
        );

        let (code, text) = skip_target(dir.path(), cache);
        assert_eq!(code, cmd::EXIT_REFUSED, "{kind}: {text}");
        assert!(
            text.contains(&format!(
                "Skipping the batch {refusal} Nothing was changed. {OLD_BACKUP}"
            )),
            "{kind}: {text}"
        );
    }
}

fn write_config(dir: &Path, name: &str, folder: &Path, limit_mb: i64) -> (PathBuf, u16) {
    let port = free_port();
    let path = dir.join(format!("{name}.yaml"));
    write_private(
        &path,
        format!(
            "store:
  folder: {}
  shards: 4
  flushIntervalSeconds: 3600
  memory: {{ limitMB: {limit_mb} }}
server:
  http: {{ enabled: true, host: 127.0.0.1, port: {port} }}
  tcp: {{ enabled: false, host: 127.0.0.1, port: 1 }}
log: {{ level: info, format: text }}
security:
  authentication: {{ enabled: true, mode: user }}
api:
  schema: {{ enabled: true, strict: true }}
",
            folder.display()
        )
        .as_bytes(),
    );
    (path, port)
}

fn command(config: &Path, args: &[&str]) -> Child {
    Command::new(binary())
        .arg("--config")
        .arg(config)
        .args(args)
        .env("ELYSIANDB_ADMIN_PASSWORD", PASSWORD)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap_or_else(|err| panic!("cannot run the binary: {err}"))
}

fn run(config: &Path, args: &[&str]) -> (Option<i32>, String) {
    let out = command(config, args)
        .wait_with_output()
        .unwrap_or_else(|err| panic!("cannot wait for the binary: {err}"));
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

fn index_the_accounts_by_name(folder: &Path) {
    let e = open(folder);
    assert!(e.ensure_index(USERS.as_bytes(), &IndexSpec::new(INDEX_SORT, "username")));
    e.checkpoint()
        .unwrap_or_else(|err| panic!("the checkpoint failed: {err}"));
    e.close()
        .unwrap_or_else(|err| panic!("cannot close the engine: {err}"));
}

fn assert_the_accounts_answer(config: &(PathBuf, u16), folder: &Path) {
    let s = start(config, folder);
    assert_every_account_is_listed(&s);
    s.terminate();
}

fn assert_every_account_is_listed(s: &Server) {
    let (status, body) = fetch(s, "GET", "/api/security/user", "");
    let text = String::from_utf8_lossy(&body);
    assert_eq!(status, 200, "{text}");
    assert!(!text.contains("password"), "{text}");
    let names: Vec<&str> = text
        .split(r#""username":""#)
        .skip(1)
        .filter_map(|rest| rest.split('"').next())
        .collect();
    let expected: Vec<String> = std::iter::once("admin".to_string())
        .chain((0..READERS).map(|i| format!("reader{i:02}")))
        .collect();
    assert_eq!(names, expected);
}

fn server_stops(config: &Path) -> bool {
    let mut child = command(config, &[]);
    let log = Captured::default();
    let sink = log.sink();
    let reader = child.stdout.take().map(|mut out| {
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n @ 1..) = out.read(&mut buf) {
                sink(&buf[..n]);
            }
        })
    });

    let limit = Instant::now() + PROCESS_LIMIT;
    let mut ready: Option<Instant> = None;
    let stopped = loop {
        match child.try_wait() {
            Ok(Some(_)) => break true,
            Ok(None) => {}
            Err(err) => panic!("cannot follow the server: {err}"),
        }
        if ready.is_none() && log.text().contains("ready to serve") {
            ready = Some(Instant::now());
        }
        if ready.is_some_and(|at| at.elapsed() >= STAYS_UP) {
            break false;
        }
        assert!(Instant::now() < limit, "no outcome: {}", log.text());
        std::thread::sleep(Duration::from_millis(5));
    };
    let _ = child.kill();
    let _ = child.wait();
    if let Some(reader) = reader {
        let _ = reader.join();
    }
    stopped
}

fn fetch(s: &Server, method: &str, path: &str, body: &str) -> (u16, Vec<u8>) {
    s.fetch(method, path, body, "repair pages")
}

fn wrote(s: &Server, method: &str, path: &str, body: &str) {
    let (status, body) = fetch(s, method, path, body);
    assert!(
        (200..300).contains(&status),
        "{method} {path}: {status} {}",
        String::from_utf8_lossy(&body)
    );
}

fn start(config: &(PathBuf, u16), folder: &Path) -> Arc<Server> {
    let s = spawn(&binary(), &config.0, config.1, folder, Some(PASSWORD));
    s.login("admin", PASSWORD);
    s
}

fn fill_through_the_server(dir: &Path, folder: &Path, readers: usize) {
    let s = start(&write_config(dir, "fill", folder, 0), folder);
    let docs: Vec<String> = (0..400)
        .map(|i| format!(r#"{{"id":"{}","rank":{i}}}"#, id_of(i)))
        .collect();
    wrote(&s, "POST", "/api/items", &format!("[{}]", docs.join(",")));
    for i in 0..5 {
        wrote(&s, "PUT", &format!("/kv/key{i}"), "value");
    }
    for i in 0..readers {
        wrote(
            &s,
            "POST",
            "/api/security/user",
            &format!(
                r#"{{"username":"reader{i:02}","password":"reader-test-password","role":"user"}}"#
            ),
        );
    }

    let limit = Instant::now() + PROCESS_LIMIT;
    loop {
        wrote(&s, "GET", "/api/items?sort[rank]=desc&limit=5", "");
        wrote(&s, "POST", "/save", "");
        if live_pages(folder)
            .iter()
            .any(|p| p.entity == ITEMS && p.kind == "index")
        {
            break;
        }
        assert!(Instant::now() < limit, "the index is not saved");
        std::thread::sleep(Duration::from_millis(50));
    }
    s.terminate();
}

#[test]
fn test_the_command_and_the_server_agree_on_damaged_pages() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let seeded = dir.path().join("seeded");
    fill_through_the_server(dir.path(), &seeded, READERS);

    for (n, (entity, kind, limit_mb, start, stops)) in [
        (ITEMS, "documents", 0, STOPS, true),
        (ITEMS, "documents", 256, STARTS, false),
        (ITEMS, "ids", 0, STARTS, false),
        (ITEMS, "index", 0, STARTS, false),
        (ACLS, "documents", 0, STOPS, true),
        (ACLS, "documents", 256, CAN_STOP, true),
        (ACLS, "ids", 256, CAN_STOP, true),
        (USERS, "documents", 256, CAN_STOP, true),
        (USERS, "index", 256, CAN_STOP, false),
    ]
    .into_iter()
    .enumerate()
    {
        let folder = dir.path().join(format!("case{n}"));
        copy_folder(&seeded, &folder);
        let earlier = entity == USERS && kind == "index";
        if earlier {
            index_the_accounts_by_name(&folder);
        }
        damage(&folder, &pages_of(&folder, entity, kind, Level::Leaf)[0]);
        let written = write_config(dir.path(), &format!("case{n}"), &folder, limit_mb);
        let config = &written.0;

        let (code, text) = run(config, &["repair-log", "--check"]);
        assert_eq!(
            code,
            Some(cmd::EXIT_ERROR),
            "{entity} {kind} {limit_mb}: {text}"
        );
        assert!(text.contains(start), "{entity} {kind} {limit_mb}: {text}");
        assert_eq!(server_stops(config), stops, "{entity} {kind} {limit_mb}");
        if earlier {
            assert_the_accounts_answer(&written, &folder);
        }
    }
}

fn rows(e: &Engine, entity: &str) -> (u64, BTreeMap<Vec<u8>, Vec<u8>>) {
    let snapshot = e.snapshot(entity.as_bytes());
    let mut out = BTreeMap::new();
    snapshot.ascend(0, |doc| {
        let bytes = doc.bytes().unwrap_or_else(|err| panic!("{entity}: {err}"));
        out.insert(doc.id().into_owned(), bytes.to_vec());
        true
    });
    (snapshot.version(), out)
}

fn login_status(s: &Server, username: &str) -> u16 {
    let password = if username == "admin" {
        PASSWORD
    } else {
        "reader-test-password"
    };
    let body = format!(r#"{{"username":"{username}","password":"{password}"}}"#);
    fetch(s, "POST", "/api/security/login", &body).0
}

#[test]
fn test_a_start_keeps_the_accounts_and_their_rights() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let folder = dir.path().join("data");
    fill_through_the_server(dir.path(), &folder, READERS);

    let s = start(&write_config(dir.path(), "rights", &folder, 256), &folder);
    for name in ["reader00", "reader69"] {
        wrote(
            &s,
            "PUT",
            &format!("/api/security/user/{name}/role"),
            r#"{"role":"admin"}"#,
        );
    }
    for (name, permissions) in [
        ("reader01", r#"{"create":true,"read":true}"#),
        ("reader69", r#"{"read":true}"#),
    ] {
        wrote(
            &s,
            "PUT",
            &format!("/api/acl/{name}/{ITEMS}"),
            &format!(r#"{{"permissions":{permissions}}}"#),
        );
    }
    s.terminate();

    let e = open(&folder);
    let (accounts_version, accounts) = rows(&e, USERS);
    let (_, rights) = rows(&e, ACLS);
    let missing = ["reader02", "reader68"].map(|name| format!("{name}::{ITEMS}"));
    e.update(|tx| {
        for id in &missing {
            tx.delete(ACLS.as_bytes(), id.as_bytes());
        }
        Ok(())
    })
    .unwrap_or_else(|err| panic!("the write failed: {err}"));
    let (_, left) = rows(&e, ACLS);
    assert_eq!(left.len() + missing.len(), rights.len());
    e.checkpoint()
        .unwrap_or_else(|err| panic!("the checkpoint failed: {err}"));
    e.close()
        .unwrap_or_else(|err| panic!("cannot close the engine: {err}"));

    damage(&folder, &pages_of(&folder, USERS, "ids", Level::Leaf)[0]);

    for limit_mb in [256, 0] {
        let name = format!("damaged{limit_mb}");
        let damaged = dir.path().join(&name);
        copy_folder(&folder, &damaged);

        let s = start(
            &write_config(dir.path(), &name, &damaged, limit_mb),
            &damaged,
        );
        assert_every_account_is_listed(&s);
        assert_eq!(login_status(&s, "reader00"), 200, "{}", s.log.string());
        assert_eq!(login_status(&s, "reader69"), 500, "{}", s.log.string());
        assert_eq!(login_status(&s, "admin"), 200, "{}", s.log.string());
        s.terminate();

        let e = open(&damaged);
        assert_eq!(rows(&e, USERS), (accounts_version, accounts.clone()));
        assert_eq!(rows(&e, ACLS).1, rights, "{name}");
        e.abandon();
    }
}

#[test]
fn test_repair_does_not_skip_a_batch_stopped_by_a_damaged_page() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let folder = dir.path().join("data");
    fill_through_the_server(dir.path(), &folder, 1);
    let s = start(&write_config(dir.path(), "log", &folder, 0), &folder);
    wrote(
        &s,
        "PUT",
        &format!("/api/items/{}", id_of(399)),
        r#"{"rank":1000}"#,
    );
    s.kill();

    let last = pages_of(&folder, ITEMS, "documents", Level::Leaf).swap_remove(0);
    damage(&folder, &last);
    let (config, _) = write_config(dir.path(), "repair", &folder, 0);

    let (code, text) = run(&config, &["repair-log", "--check"]);
    assert_eq!(code, Some(cmd::EXIT_FAILING_BATCH), "{text}");
    let range = text
        .lines()
        .find_map(|l| l.strip_prefix("To skip it: elysiandb repair-log --lsn "))
        .unwrap_or_else(|| panic!("no batch named: {text}"))
        .to_string();

    let before = folder_state(&folder);
    let (code, text) = run(&config, &["repair-log", "--lsn", &range]);
    assert_eq!(code, Some(cmd::EXIT_REFUSED), "{text}");
    assert!(text.contains(&line_of(&last)), "{text}");
    assert!(
        text.contains("Skipping the batch would not let the server start"),
        "{text}"
    );
    assert!(folder_state(&folder) == before);
}

fn archives_in(dir: &Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(dir).unwrap_or_else(|err| panic!("{}: {err}", dir.display()));
    entries.flatten().map(|e| e.path()).collect()
}

fn back_up(dir: &Path, name: &str, folder: &Path) -> (Option<i32>, String, PathBuf) {
    let output = dir.join(format!("{name}-archives"));
    std::fs::create_dir_all(&output).unwrap_or_else(|err| panic!("{}: {err}", output.display()));
    let (config, _) = write_config(dir, name, folder, 0);
    let (code, text) = run(&config, &["backup", "--output", &output.to_string_lossy()]);
    (code, text, output)
}

fn backup_of(dir: &Path, name: &str, folder: &Path) -> PathBuf {
    let (code, text, output) = back_up(dir, name, folder);
    assert_eq!(code, Some(0), "{name}: {text}");
    let mut archives = archives_in(&output);
    assert_eq!(archives.len(), 1, "{name}: {archives:?}");
    archives.swap_remove(0)
}

fn gunzipped_manifest(archive: &Path) -> Vec<u8> {
    let gz = gzip::new_reader(Cursor::new(read_file(archive)))
        .unwrap_or_else(|err| panic!("{}: {err}", archive.display()));
    let mut tr = tar::Reader::new(gz);
    let header = tr
        .next()
        .unwrap_or_else(|err| panic!("{}: {err}", archive.display()))
        .unwrap_or_else(|| panic!("{}: empty archive", archive.display()));
    assert_eq!(header.name, b"manifest.json");
    let mut data = Vec::new();
    tr.read_to_end(&mut data)
        .unwrap_or_else(|err| panic!("{}: {err}", archive.display()));
    data
}

fn content_of(archive: &Path) -> BTreeMap<String, Vec<u8>> {
    let gz = gzip::new_reader(Cursor::new(read_file(archive)))
        .unwrap_or_else(|err| panic!("{}: {err}", archive.display()));
    let mut tr = tar::Reader::new(gz);
    let mut out = BTreeMap::new();
    while let Some(header) = tr
        .next()
        .unwrap_or_else(|err| panic!("{}: {err}", archive.display()))
    {
        let mut data = Vec::new();
        tr.read_to_end(&mut data)
            .unwrap_or_else(|err| panic!("{}: {err}", archive.display()));
        out.insert(String::from_utf8_lossy(&header.name).into_owned(), data);
    }
    assert!(out.remove("manifest.json").is_some(), "no manifest");
    out
}

#[test]
fn test_a_backup_rebuilds_damaged_ids_and_indexes() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let seeded = dir.path().join("seeded");
    fill_through_the_server(dir.path(), &seeded, 1);
    let healthy = dir.path().join("healthy");
    copy_folder(&seeded, &healthy);
    let expected = content_of(&backup_of(dir.path(), "healthy", &healthy));
    for (name, lines) in [
        ("entities/items.jsonl", 400),
        ("entities/_elysiandb_core_user.jsonl", 2),
        ("kv/keys.jsonl", 5),
    ] {
        let found = expected
            .get(name)
            .map(|d| d.iter().filter(|&&b| b == b'\n').count());
        assert_eq!(found, Some(lines), "{name}");
    }
    assert!(expected.contains_key("entities/_elysiandb_core_acl.jsonl"));

    for kind in ["index", "ids"] {
        let damaged = dir.path().join(format!("damaged-{kind}"));
        copy_folder(&seeded, &damaged);
        damage(&damaged, &pages_of(&damaged, ITEMS, kind, Level::Leaf)[0]);
        let (config, _) = write_config(dir.path(), "damaged", &damaged, 0);
        let (code, text) = run(&config, &["repair-log", "--check"]);
        assert_eq!(code, Some(cmd::EXIT_ERROR), "{kind}: {text}");
        assert!(text.contains(REBUILD), "{kind}: {text}");

        let damaged_config = write_config(dir.path(), "counted", &damaged, 0);
        let s = start(&damaged_config, &damaged);
        let (status, body) = fetch(&s, "GET", "/api/items/count", "");
        s.terminate();
        assert_eq!(status, 200, "{kind}");
        assert_eq!(String::from_utf8_lossy(&body), r#"{"count":400}"#, "{kind}");

        let archive = backup_of(dir.path(), &format!("damaged-{kind}"), &damaged);
        let manifest = String::from_utf8_lossy(&gunzipped_manifest(&archive)).into_owned();
        assert!(
            manifest.contains("\"name\": \"items\",\n      \"documents\": 400"),
            "{kind}: {manifest}"
        );
        let restored = dir.path().join(format!("restored-{kind}"));
        let config = write_config(dir.path(), "restored", &restored, 0);
        let (code, text) = run(
            &config.0,
            &["restore", &archive.to_string_lossy(), "--force"],
        );
        assert_eq!(code, Some(0), "{kind}: {text}");

        let (code, text) = run(&config.0, &["repair-log", "--check"]);
        assert_eq!(code, Some(cmd::EXIT_DONE), "{kind}: {text}");
        let s = start(&config, &restored);
        let (status, _) = fetch(&s, "GET", &format!("/api/items/{}", id_of(0)), "");
        assert_eq!(status, 200, "{kind}");
        s.terminate();
        let got = content_of(&backup_of(
            dir.path(),
            &format!("restored-{kind}"),
            &restored,
        ));
        assert!(got == expected, "{kind}: the restored content differs");
    }
}

#[test]
fn test_an_earlier_backup_restores_a_folder_whose_count_fails() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let data = dir.path().join("data");
    fill_through_the_server(dir.path(), &data, 1);
    let mut older = manifest(&data);
    older.version.clear();
    let encoded = older
        .encode()
        .unwrap_or_else(|err| panic!("the manifest cannot be written: {err}"));
    std::fs::write(data.join(MANIFEST_FILE), encoded)
        .unwrap_or_else(|err| panic!("the manifest cannot be written: {err}"));
    let healthy = dir.path().join("healthy");
    copy_folder(&data, &healthy);
    let earlier = backup_of(dir.path(), "healthy", &healthy);
    let expected = content_of(&earlier);
    let documents = expected
        .get("entities/items.jsonl")
        .map(|d| d.iter().filter(|&&b| b == b'\n').count());
    assert_eq!(documents, Some(400));
    damage(&data, &pages_of(&data, ITEMS, "documents", Level::Leaf)[0]);

    let config = write_config(dir.path(), "counting", &data, 256);
    let s = start(&config, &data);
    let limit = Instant::now() + PROCESS_LIMIT;
    while !s.log.string().contains(COUNT_FAILED) {
        assert!(
            Instant::now() < limit,
            "no failed count: {}",
            s.log.string()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    wrote(&s, "POST", "/save", "");
    s.terminate();
    assert!(manifest(&data).version.is_empty());

    let (code, text, output) = back_up(dir.path(), "damaged", &data);
    assert_eq!(code, Some(1), "{text}");
    assert!(text.contains("Backup failed: "), "{text}");
    assert!(text.contains("page checksum mismatch"), "{text}");
    let left = archives_in(&output);
    assert!(left.is_empty(), "{left:?}");

    let (code, text) = run(&config.0, &["repair-log", "--check"]);
    assert_eq!(code, Some(cmd::EXIT_ERROR), "{text}");
    assert!(
        text.contains("Page of entity items (documents) cannot be read: "),
        "{text}"
    );
    assert!(text.contains(OLD_BACKUP), "{text}");

    let restored = dir.path().join("restored");
    let config = write_config(dir.path(), "restored", &restored, 256);
    let (code, text) = run(
        &config.0,
        &["restore", &earlier.to_string_lossy(), "--force"],
    );
    assert_eq!(code, Some(0), "{text}");
    let (code, text) = run(&config.0, &["repair-log", "--check"]);
    assert_eq!(code, Some(cmd::EXIT_DONE), "{text}");

    let s = start(&config, &restored);
    let (status, body) = fetch(&s, "GET", "/api/items/count", "");
    assert_eq!(status, 200);
    assert_eq!(String::from_utf8_lossy(&body), r#"{"count":400}"#);
    wrote(&s, "POST", "/save", "");
    s.terminate();
    let log = s.log.string();
    assert!(!log.contains(COUNT_FAILED), "{log}");
    assert!(!manifest(&restored).version.is_empty());
    let got = content_of(&backup_of(dir.path(), "again", &restored));
    assert!(got == expected, "the restored content differs");
}

#[test]
fn test_a_backup_of_damaged_documents_leaves_no_archive() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let folder = dir.path().join("data");
    fill_through_the_server(dir.path(), &folder, 1);
    damage(
        &folder,
        &pages_of(&folder, ITEMS, "documents", Level::Leaf)[0],
    );

    let (code, text, output) = back_up(dir.path(), "damaged", &folder);

    assert_eq!(code, Some(1), "{text}");
    assert!(text.contains("Backup failed: "), "{text}");
    assert!(text.contains("page checksum mismatch"), "{text}");
    let left = archives_in(&output);
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn test_a_write_on_a_damaged_page_is_answered_500_and_logs_nothing() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    let folder = dir.path().join("data");
    fill_through_the_server(dir.path(), &folder, 1);
    damage(
        &folder,
        &pages_of(&folder, ITEMS, "documents", Level::Leaf)[0],
    );
    let config = write_config(dir.path(), "damaged", &folder, 256);
    let s = start(&config, &folder);
    let id = (0..400)
        .map(id_of)
        .find(|id| fetch(&s, "GET", &format!("/api/items/{id}"), "").0 == 500)
        .expect("no document answers 500");

    for (method, path, body) in [
        ("DELETE", format!("/api/items/{id}"), String::new()),
        (
            "POST",
            "/api/items".to_string(),
            format!(r#"{{"id":"{id}"}}"#),
        ),
        (
            "PUT",
            format!("/api/items/{id}"),
            r#"{"rank":1}"#.to_string(),
        ),
    ] {
        assert_eq!(fetch(&s, method, &path, &body).0, 500, "{method}");
    }

    s.kill();
    assert!(!server_stops(&config.0));
    let (_, text) = run(&config.0, &["repair-log", "--check"]);
    assert!(
        text.contains("The log replays cleanly: 0 batches, 0 records"),
        "{text}"
    );
}

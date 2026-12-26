use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use elysiandb::api;
use elysiandb::ariane::LOG_FOLDER;
use elysiandb::boot;
use elysiandb::configuration::{MAX_HTTP_WORKERS, MIN_HTTP_WORKERS, WorkerCount, load_config};
use elysiandb::durable::{DirEntry, File, Fs, FsError, OpenFlags, OsFs};
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::httpd::{RESERVE_WORKERS, worker_limit};
use elysiandb::sync::{Condvar, Mutex};

use crate::long_transfers::{KeptStore, Running, store_with, write_document};
use crate::process::free_port;
use crate::tempdir::TempDir;

const WRITES: usize = 40;
const MIGRATION: &str = r#"[{"set":{"moved":1}}]"#;
const PATIENCE: Duration = Duration::from_secs(60);

fn config_file(dir: &Path, port: u16, workers: Option<&str>) -> PathBuf {
    let path = dir.join("elysian.yaml");
    let line = workers.map_or_else(String::new, |value| format!("    workers: {value}\n"));
    let text = format!(
        "store:
  folder: {}
  shards: 2
server:
  http:
    enabled: true
    host: 127.0.0.1
    port: {port}
{line}  tcp: {{ enabled: false, host: 127.0.0.1, port: 1 }}
security:
  authentication: {{ enabled: false }}
log: {{ level: info, format: text }}
",
        dir.join("data").display()
    );
    std::fs::write(&path, text).expect("write the configuration");
    path
}

struct Process {
    child: Child,
    out: PathBuf,
}

impl Process {
    fn start(dir: &Path, config: &Path, procs: &str) -> Process {
        let out = dir.join("server.log");
        let file = std::fs::File::create(&out).expect("log file");
        let child = Command::new(env!("CARGO_BIN_EXE_elysiandb"))
            .arg("--config")
            .arg(config)
            .env("ELYSIANDB_PROCS", procs)
            .stdin(Stdio::null())
            .stderr(file.try_clone().expect("log file"))
            .stdout(file)
            .spawn()
            .expect("start the server");
        Process { child, out }
    }

    fn text(&self) -> String {
        std::fs::read_to_string(&self.out).unwrap_or_default()
    }

    fn wait_for(&mut self, wanted: &str) {
        wait_for(wanted, || {
            let exited = matches!(self.child.try_wait(), Ok(Some(_)));
            let found = self.text().contains(wanted);
            assert!(found || !exited, "missing {wanted}:\n{}", self.text());
            found
        });
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        thread::sleep(Duration::from_millis(5));
    }
}

fn answered(port: u16, path: &str) -> String {
    let mut text = String::new();
    wait_for("the server did not answer", || {
        let Ok(mut conn) = TcpStream::connect(("127.0.0.1", port)) else {
            return false;
        };
        conn.set_read_timeout(Some(PATIENCE)).expect("read timeout");
        let request =
            format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        conn.write_all(request.as_bytes()).expect("request");
        conn.read_to_string(&mut text).expect("answer");
        true
    });
    text
}

fn started(value: Option<&str>, procs: &str, mode: &str, workers: usize) {
    let dir = TempDir::new();
    let port = free_port();
    let mut server = Process::start(dir.path(), &config_file(dir.path(), port, value), procs);
    server.wait_for("msg=\"http listening\"");

    let text = server.text();
    let before = text.split("msg=\"http listening\"").next().unwrap_or("");
    let line = before
        .lines()
        .find(|line| line.contains("msg=\"http workers started\""))
        .unwrap_or_else(|| panic!("{value:?}, {procs} processors:\n{text}"));
    for wanted in [
        "level=INFO".to_string(),
        "component=http".to_string(),
        format!("mode={mode}"),
        format!("workers={workers}"),
        format!("reserve={RESERVE_WORKERS}"),
    ] {
        assert!(
            line.split(' ').any(|field| field == wanted),
            "{value:?}, {procs} processors, {wanted}: {line}"
        );
    }

    let shown = if mode == "auto" { 0 } else { workers };
    let config = answered(port, "/config");
    assert!(
        config.contains(&format!("\"AllowedHosts\":null,\"Workers\":{shown}}}")),
        "{config}"
    );
}

#[test]
fn test_the_automatic_number_of_http_workers_follows_the_usable_processors() {
    let _serial = crate::serial();
    for (procs, workers) in [("1", 16), ("12", 24), ("64", 32)] {
        for value in [None, Some("auto"), Some("0")] {
            started(value, procs, "auto", workers);
        }
    }
}

#[test]
fn test_a_chosen_number_of_http_workers_is_started_with_its_reserve() {
    let _serial = crate::serial();
    for (value, workers) in [("24", 24), ("48", 48)] {
        started(Some(value), "1", "fixed", workers);
    }
}

#[test]
fn test_the_accepted_values_of_http_workers_are_read() {
    let dir = TempDir::new();
    let min = MIN_HTTP_WORKERS.to_string();
    let max = MAX_HTTP_WORKERS.to_string();
    for (value, expected) in [
        (None, 0),
        (Some("auto"), 0),
        (Some("AUTO"), 0),
        (Some("\" auto \""), 0),
        (Some("0"), 0),
        (Some(""), 0),
        (Some("~"), 0),
        (Some("null"), 0),
        (Some("32.5"), 32),
        (Some(min.as_str()), 16),
        (Some(max.as_str()), 64),
    ] {
        let path = config_file(dir.path(), 8090, value);
        let loaded = load_config(&path).unwrap_or_else(|e| panic!("{value:?}: {e}"));
        assert_eq!(
            loaded.server.http.workers,
            WorkerCount(expected),
            "{value:?}"
        );
    }
}

fn refusal(dir: &Path, value: &str) -> String {
    load_config(&config_file(dir, 8090, Some(value)))
        .map(|loaded| loaded.server.http.workers)
        .expect_err(value)
        .to_string()
}

fn out_of_range(given: &str) -> String {
    format!(
        "server.http.workers is {given}: set it to a number from 16 to 64, or to auto for the default"
    )
}

#[test]
fn test_any_other_value_of_http_workers_stops_the_start_with_the_accepted_ones() {
    let _serial = crate::serial();
    let dir = TempDir::new();
    for value in ["-1", "1", "15", "65", "200"] {
        assert_eq!(refusal(dir.path(), value), out_of_range(value), "{value}");
    }
    for (value, got) in [("\"32\"", "32"), ("many", "many"), ("true", "true")] {
        let error = refusal(dir.path(), value);
        let wanted =
            format!("line 9: \"server.http.workers\" must be an integer or auto, got \"{got}\"");
        assert!(error.contains(&wanted), "{value}: {error}");
    }
    let error = refusal(dir.path(), "[32]");
    assert!(
        error.contains("\"server.http.workers\" must be an integer or auto"),
        "{error}"
    );

    let config = config_file(dir.path(), free_port(), Some("15"));
    let mut server = Process::start(dir.path(), &config, "1");
    let mut code = None;
    wait_for("the server did not stop", || {
        code = server.child.try_wait().expect("wait").map(|s| s.code());
        code.is_some()
    });
    assert_ne!(code, Some(Some(0)));
    let text = server.text();
    assert!(text.contains(&out_of_range("15")), "{text}");
    assert!(!text.contains("http listening"), "{text}");
}

#[derive(Default)]
struct Disk {
    held: Mutex<bool>,
    released: Condvar,
}

impl Disk {
    fn pass(&self) {
        let mut held = self.held.lock();
        while *held {
            held = self.released.wait(held);
        }
    }
}

struct Hold(Arc<Disk>);

impl Hold {
    fn new(disk: &Arc<Disk>) -> Hold {
        *disk.held.lock() = true;
        Hold(disk.clone())
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        *self.0.held.lock() = false;
        self.0.released.notify_all();
    }
}

struct HeldFs(Arc<Disk>);

impl Fs for HeldFs {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        let file = OsFs.open_file(path, flags, mode)?;
        let log = path
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name == LOG_FOLDER);
        if !log {
            return Ok(file);
        }
        Ok(Arc::new(HeldFile(file, self.0.clone())))
    }

    fn remove(&self, path: &Path) -> Result<(), FsError> {
        OsFs.remove(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<(), FsError> {
        OsFs.rename(from, to)
    }

    fn read_dir(&self, path: &Path) -> Result<Vec<DirEntry>, FsError> {
        OsFs.read_dir(path)
    }

    fn mkdir_all(&self, path: &Path, mode: u32) -> Result<(), FsError> {
        OsFs.mkdir_all(path, mode)
    }

    fn sync_dir(&self, path: &Path) -> Result<(), FsError> {
        OsFs.sync_dir(path)
    }
}

struct HeldFile(Arc<dyn File>, Arc<Disk>);

impl File for HeldFile {
    fn read_at(&self, buf: &mut [u8], off: u64) -> (usize, Option<FsError>) {
        self.0.read_at(buf, off)
    }

    fn write_at(&self, buf: &[u8], off: u64) -> (usize, Option<FsError>) {
        self.0.write_at(buf, off)
    }

    fn sync(&self) -> Result<(), FsError> {
        self.1.pass();
        self.0.sync()
    }

    fn truncate(&self, size: u64) -> Result<(), FsError> {
        self.0.truncate(size)
    }

    fn close(&self) -> Result<(), FsError> {
        self.0.close()
    }

    fn size(&self) -> Result<u64, FsError> {
        self.0.size()
    }
}

struct Served {
    running: Running,
    disk: Arc<Disk>,
    _store: KeptStore,
    _setup: crate::hook::Setup,
}

fn served(workers: WorkerCount) -> Served {
    let setup = crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = false;
        cfg.store.durability = "fsync".to_string();
        cfg.server.http.queue_timeout_ms = -1;
        cfg.server.http.workers = workers;
    });
    let disk = Arc::new(Disk::default());
    let fs = disk.clone();
    let store = store_with(|hooks| hooks.fs = Some(Arc::new(HeldFs(fs))));
    write_document("seed", "kept".to_string());
    Served {
        running: Running::serve(boot::new_http_server()),
        disk,
        _store: store,
        _setup: setup,
    }
}

fn post(s: &Served, id: usize) -> TcpStream {
    let body = format!(r#"{{"id":"w{id}"}}"#);
    s.running.send(
        format!(
            "POST /api/items HTTP/1.1\r\nHost: h\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .as_bytes(),
    )
}

fn answer(conn: &mut TcpStream) -> String {
    let mut text = String::new();
    conn.read_to_string(&mut text).expect("an answer");
    text
}

fn unanswered(conn: &TcpStream) -> bool {
    conn.set_nonblocking(true).expect("nonblocking");
    let waiting = matches!(conn.peek(&mut [0]), Err(e) if e.kind() == ErrorKind::WouldBlock);
    conn.set_nonblocking(false).expect("blocking");
    waiting
}

#[test]
fn test_a_read_passes_when_more_workers_than_waiting_writes_are_chosen() {
    let s = served(WorkerCount(64));
    let hold = Hold::new(&s.disk);
    let mut writes: Vec<TcpStream> = (0..WRITES).map(|id| post(&s, id)).collect();
    wait_for("the writes did not all reach a worker", || {
        s.running.server.path_view().serving >= WRITES as i64
    });

    let got = answer(&mut s.running.get("/api/items/seed"));
    assert!(got.starts_with("HTTP/1.1 200 OK"), "{got}");
    assert!(writes.iter().all(unanswered));

    drop(hold);
    for write in &mut writes {
        let got = answer(write);
        assert!(got.starts_with("HTTP/1.1 200 OK"), "{got}");
    }
}

#[test]
fn test_a_read_passes_when_writes_outnumber_the_automatic_workers() {
    let s = served(WorkerCount(0));
    assert!(worker_limit() < WRITES);
    let hold = Hold::new(&s.disk);
    let mut writes: Vec<TcpStream> = (0..WRITES).map(|id| post(&s, id)).collect();
    wait_for("the writes did not all wait for the disk", || {
        s.running.server.parked_answers().0 == WRITES
    });

    let got = answer(&mut s.running.get("/api/items/seed"));
    assert!(got.starts_with("HTTP/1.1 200 OK"), "{got}");
    assert!(writes.iter().all(unanswered));

    drop(hold);
    for write in &mut writes {
        let got = answer(write);
        assert!(got.starts_with("HTTP/1.1 200 OK"), "{got}");
    }
}

#[test]
fn test_a_read_passes_when_writes_that_keep_their_worker_hold_all_theirs() {
    let s = served(WorkerCount(0));
    for id in 0..WRITES {
        let mut document = Map::from([("id".to_string(), Value::String("d".to_string()))]);
        assert!(api::write_entity(format!("gone{id}").as_bytes(), &mut document).is_empty());
    }
    let hold = Hold::new(&s.disk);
    let mut writes: Vec<TcpStream> = (0..WRITES)
        .map(|id| {
            s.running.send(
                format!(
                    "POST /api/gone{id}/migrate HTTP/1.1\r\nHost: h\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{MIGRATION}",
                    MIGRATION.len()
                )
                .as_bytes(),
            )
        })
        .collect();
    let most = worker_limit() as i64 / 2;
    wait_for("the writes did not take their workers", || {
        let view = s.running.server.path_view();
        view.serving == most && view.queued + view.serving >= WRITES as i64
    });
    assert_eq!(s.running.server.parked_answers(), (0, 0));

    let got = answer(&mut s.running.get("/api/items/seed"));
    assert!(got.starts_with("HTTP/1.1 200 OK"), "{got}");
    assert!(writes.iter().all(unanswered));

    drop(hold);
    for write in &mut writes {
        let got = answer(write);
        assert!(got.starts_with("HTTP/1.1 200 OK"), "{got}");
    }
}

#[test]
fn test_the_smallest_and_the_largest_number_of_workers_serve_requests() {
    for workers in [MIN_HTTP_WORKERS, MAX_HTTP_WORKERS] {
        let s = served(WorkerCount(workers));
        assert_eq!(
            s.running.server.worker_threads(),
            workers as usize + RESERVE_WORKERS
        );
        for got in [
            answer(&mut post(&s, 0)),
            answer(&mut s.running.get("/api/items")),
            answer(&mut s.running.get("/api/items/w0")),
            answer(&mut s.running.get("/health")),
        ] {
            assert!(got.starts_with("HTTP/1.1 200 OK"), "{workers}: {got}");
        }
    }
}

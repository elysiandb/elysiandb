use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use elysiandb::boot;
use elysiandb::configuration::Config;
use elysiandb::durable::{DirEntry, File, Fs, FsError, OpenFlags, OsFs};
use elysiandb::journal;
use elysiandb::log::{self, Options as LogOptions};
use elysiandb::storage;
use elysiandb::sync::Mutex;

use crate::long_transfers::{
    Running, dechunk, documents, fill, read_until_len, reopen, store_with, text, write_document,
};

const DOCUMENTS: usize = 400;
const BYTES: usize = 64 << 10;

fn id(i: usize) -> String {
    format!("d{i:05}")
}

fn checkpoint() {
    storage::checkpoint().unwrap_or_else(|err| panic!("cannot checkpoint: {err}"));
}

fn write_and_checkpoint(rounds: std::ops::Range<usize>) {
    for round in rounds {
        write_document(&id(1), format!("round {round}"));
        checkpoint();
    }
}

fn rewrite_compact_and_retire() {
    for i in (0..DOCUMENTS).filter(|i| i % 4 != 0) {
        write_document(&id(i), text(i + DOCUMENTS, BYTES));
    }
    checkpoint();
    let engine = storage::engine().expect("the engine");
    let compacted = engine
        .compact(1000)
        .unwrap_or_else(|err| panic!("cannot compact: {err}"));
    assert!(compacted > 0, "nothing was compacted");
    write_and_checkpoint(0..2);
    thread::sleep(Duration::from_millis(50));
    write_and_checkpoint(2..4);
    thread::sleep(Duration::from_millis(100));

    let first = engine.folder().join("log").join(journal::segment_name(1));
    assert!(
        !first.exists(),
        "the first log segment was not retired, the test proves nothing"
    );
}

#[test]
fn test_an_export_keeps_every_document_while_its_files_are_retired() {
    let _setup = crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = false;
        cfg.server.http.write_timeout_seconds = 120;
    });
    let _store = store_with(|hooks| {
        hooks.retired_file_grace = Some(Duration::from_millis(1));
        hooks.segment_size = Some(1 << 20);
    });
    fill(DOCUMENTS, BYTES);

    let running = Running::serve(boot::new_http_server());
    let mut conn = running.get("/api/export");
    let mut raw = Vec::new();
    read_until_len(&mut conn, &mut raw, 1 << 20);

    rewrite_compact_and_retire();
    assert_eq!(
        running.server.open_connections(),
        1,
        "the export was over before the files were retired"
    );
    conn.read_to_end(&mut raw).expect("the rest of the export");

    let head = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("no response head");
    eprintln!("export: {:?}", String::from_utf8_lossy(&raw[..head]));
    let body = dechunk(&raw).expect("the export was cut");
    let exported = documents(&body);
    eprintln!(
        "export: complete response of {} bytes, {} of {DOCUMENTS} documents",
        body.len(),
        exported.len()
    );

    assert_eq!(exported.len(), DOCUMENTS);
    for i in 0..DOCUMENTS {
        assert!(
            exported.get(&id(i)) == Some(&text(i, BYTES)),
            "document {i} is not the one of the start of the export"
        );
    }
}

const MARKER: &str = "this document cannot be read";

#[derive(Clone, Default)]
struct Damage {
    armed: Arc<AtomicBool>,
    refused: Arc<AtomicUsize>,
}

struct DamagedFile {
    file: Arc<dyn File>,
    log: bool,
    damage: Damage,
}

impl File for DamagedFile {
    fn read_at(&self, buf: &mut [u8], off: u64) -> (usize, Option<FsError>) {
        let (n, err) = self.file.read_at(buf, off);
        if self.log
            && self.damage.armed.load(Ordering::SeqCst)
            && buf[..n]
                .windows(MARKER.len())
                .any(|w| w == MARKER.as_bytes())
        {
            self.damage.refused.fetch_add(1, Ordering::SeqCst);
            return (
                0,
                Some(FsError::bare(io::Error::other("injected read failure"))),
            );
        }
        (n, err)
    }

    fn write_at(&self, buf: &[u8], off: u64) -> (usize, Option<FsError>) {
        self.file.write_at(buf, off)
    }

    fn sync(&self) -> Result<(), FsError> {
        self.file.sync()
    }

    fn truncate(&self, size: u64) -> Result<(), FsError> {
        self.file.truncate(size)
    }

    fn close(&self) -> Result<(), FsError> {
        self.file.close()
    }

    fn size(&self) -> Result<u64, FsError> {
        self.file.size()
    }
}

struct DamagedFs {
    damage: Damage,
}

impl Fs for DamagedFs {
    fn open_file(
        &self,
        path: &Path,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Arc<dyn File>, FsError> {
        let file = OsFs.open_file(path, flags, mode)?;
        Ok(Arc::new(DamagedFile {
            file,
            log: path.extension().is_some_and(|x| x == "seg"),
            damage: self.damage.clone(),
        }))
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

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock()).into_owned()
    }
}

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct RestoreLog;

impl Drop for RestoreLog {
    fn drop(&mut self) {
        log::set_output(None, false);
        let _ = log::configure(&LogOptions::default());
    }
}

#[test]
fn test_an_export_with_an_unreadable_document_is_cut_and_names_it() {
    let _setup = crate::hook::setup_with(|cfg| cfg.api.hooks.enabled = false);
    let damage = Damage::default();
    let _store = store_with(|hooks| {
        hooks.fs = Some(Arc::new(DamagedFs {
            damage: damage.clone(),
        }));
        hooks.value_cache_bytes = Some(Arc::new(|_: &Config| 1));
    });
    fill(5, 100);
    write_document("unreadable-doc", MARKER.to_string());
    reopen();

    let captured = Captured::default();
    let _ = log::configure(&LogOptions::default());
    log::set_output(Some(Box::new(captured.clone())), false);
    let _restore = RestoreLog;
    log::info("capture probe", &[]);
    assert!(
        captured.text().contains("capture probe"),
        "the log is not captured"
    );

    let running = Running::serve(boot::new_http_server());
    damage.armed.store(true, Ordering::SeqCst);
    let mut conn = running.get("/api/export");
    let mut raw = Vec::new();
    let _ = conn.read_to_end(&mut raw);
    damage.armed.store(false, Ordering::SeqCst);

    eprintln!("export: received {:?}", String::from_utf8_lossy(&raw));
    let text = captured.text();
    eprintln!(
        "export: errors logged {:?}",
        text.lines()
            .filter(|line| line.contains("level=ERROR"))
            .collect::<Vec<_>>()
    );
    assert!(
        damage.refused.load(Ordering::SeqCst) >= 1,
        "the document was not refused, the test proves nothing"
    );
    assert!(
        dechunk(&raw).is_none(),
        "the export ended as a complete response without the document"
    );
    assert!(
        text.lines().any(|line| line.contains("level=ERROR")
            && line.contains("a document cannot be read, the export was cut")
            && line.contains("items")
            && line.contains("unreadable-doc")),
        "no error names the document: {text}"
    );
}

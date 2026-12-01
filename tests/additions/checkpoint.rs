use std::io::{self, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex as StdMutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use elysiandb::ariane::{self, INDEX_SORT, IndexSpec};
use elysiandb::configuration::Config;
use elysiandb::globals;
use elysiandb::gocompat::errors::BoxError;
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::journal;
use elysiandb::log::{self, Options as LogOptions};
use elysiandb::storage;

use crate::tempdir::TempDir;

const FIRST: &[u8] = b"aaa";
const LAST: &[u8] = b"zzz";
const ID: &[u8] = b"one";
const RIVAL_WAIT: Duration = Duration::from_secs(1);
const CHECKPOINT_WAIT: Duration = Duration::from_millis(300);
const LOCKED_ATTEMPT: usize = 9;

fn doc(body: &str) -> Map {
    Map::from([
        ("id".to_string(), Value::String("one".to_string())),
        ("body".to_string(), Value::String(body.to_string())),
    ])
}

fn body(entity: &[u8]) -> Option<String> {
    let e = storage::engine()?;
    let d = e.snapshot(entity).get(ID)?;
    let m = d.decode().ok()?;
    match m.get("body") {
        Some(Value::String(s)) => Some(s.clone()),
        _ => None,
    }
}

fn rival_rewrite() {
    let Some(e) = storage::engine() else {
        panic!("the storage engine is not open");
    };
    let res = e.update(|t| {
        let Some(mut current) = t.read(LAST, ID) else {
            panic!("the document is missing");
        };
        let n = match current.get("body") {
            Some(Value::String(s)) => s.parse::<usize>().unwrap_or(0),
            _ => 0,
        };
        current.insert("body".to_string(), Value::String((n + 1).to_string()));
        t.put(LAST, ID, &current)
    });
    if let Err(err) = res {
        panic!("the rival rewrite failed: {err}");
    }
}

#[test]
fn test_live_bytes_match_after_recovery() {
    let _setup = crate::hook::setup(false);
    let Some(e) = storage::engine() else {
        panic!("the storage engine is not open");
    };

    let seeded = e.update(|tx| {
        tx.put(FIRST, ID, &doc("short"))?;
        tx.put(LAST, ID, &doc("0"))
    });
    if let Err(err) = seeded {
        panic!("cannot seed the documents: {err}");
    }
    if let Err(err) = e.checkpoint() {
        panic!("the first checkpoint failed: {err}");
    }

    let (go, go_rx) = mpsc::channel::<()>();
    let (done_tx, done) = mpsc::channel::<()>();
    let rival = thread::spawn(move || {
        for () in go_rx {
            rival_rewrite();
            if done_tx.send(()).is_err() {
                break;
            }
        }
    });

    let long = "x".repeat(400);
    let mut attempts = 0usize;
    let mut checkpoint: Option<JoinHandle<Result<(), BoxError>>> = None;
    let res = e.update(|tx| {
        attempts += 1;
        let Some(mut current) = tx.read(LAST, ID) else {
            panic!("the document is missing");
        };

        if attempts < LOCKED_ATTEMPT {
            if go.send(()).is_err() {
                panic!("the rival stopped");
            }
            match done.recv_timeout(RIVAL_WAIT) {
                Ok(()) => {}
                Err(RecvTimeoutError::Timeout) => panic!("attempt {attempts} held the rival back"),
                Err(RecvTimeoutError::Disconnected) => panic!("the rival stopped"),
            }
        } else if checkpoint.is_none() {
            let ck = e.clone();
            let h = thread::spawn(move || ck.checkpoint());
            thread::sleep(CHECKPOINT_WAIT);
            assert!(
                !h.is_finished(),
                "the checkpoint did not wait for the held entity"
            );
            if let Err(err) = e.update(|t| t.put(FIRST, ID, &doc(&long))) {
                panic!("the racing write failed: {err}");
            }
            checkpoint = Some(h);
        }

        current.insert("outer".to_string(), Value::String("committed".to_string()));
        tx.put(LAST, ID, &current)
    });
    if let Err(err) = res {
        panic!("the held update failed: {err}");
    }

    drop(go);
    if rival.join().is_err() {
        panic!("the rival panicked");
    }
    let Some(h) = checkpoint else {
        panic!("the update never reached its locked attempt");
    };
    match h.join() {
        Ok(Ok(())) => {}
        Ok(Err(err)) => panic!("the raced checkpoint failed: {err}"),
        Err(_) => panic!("the raced checkpoint panicked"),
    }

    let crashed = TempDir::new();
    copy_dir(e.folder(), crashed.path());

    if let Err(err) = e.checkpoint() {
        panic!("the clean checkpoint failed: {err}");
    }
    let expected = e.stats().live_bytes;
    drop(e);
    let _ = storage::close();

    let mut cfg = (*current_config()).clone();
    cfg.store.folder = crashed.path().to_string_lossy().into_owned();
    globals::set_config(Some(Arc::new(cfg)));
    if let Err(err) = storage::open(storage::MODE_TOOL) {
        panic!("cannot open the crashed copy: {err}");
    }
    let Some(e) = storage::engine() else {
        panic!("the storage engine is not open");
    };
    if let Err(err) = e.checkpoint() {
        panic!("the checkpoint after recovery failed: {err}");
    }

    assert_eq!(body(FIRST).as_deref(), Some(long.as_str()));
    assert_eq!(e.stats().live_bytes, expected);
}

fn current_config() -> Arc<Config> {
    match globals::config() {
        Some(cfg) => cfg,
        None => panic!("the configuration is not set"),
    }
}

fn copy_dir(from: &Path, to: &Path) {
    let entries = match std::fs::read_dir(from) {
        Ok(entries) => entries,
        Err(err) => panic!("cannot list {}: {err}", from.display()),
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => panic!("cannot list {}: {err}", from.display()),
        };
        let src = entry.path();
        let dst = to.join(entry.file_name());
        if src.is_dir() {
            if let Err(err) = std::fs::create_dir_all(&dst) {
                panic!("cannot create {}: {err}", dst.display());
            }
            copy_dir(&src, &dst);
        } else if let Err(err) = std::fs::copy(&src, &dst) {
            panic!("cannot copy {}: {err}", src.display());
        }
    }
}

#[derive(Clone, Default)]
struct Captured(Arc<StdMutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self.0.lock() {
            Ok(mut v) => v.extend_from_slice(buf),
            Err(p) => p.into_inner().extend_from_slice(buf),
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Captured {
    fn text(&self) -> String {
        match self.0.lock() {
            Ok(v) => String::from_utf8_lossy(&v).into_owned(),
            Err(p) => String::from_utf8_lossy(&p.into_inner()).into_owned(),
        }
    }
}

struct RestoreLog;

impl Drop for RestoreLog {
    fn drop(&mut self) {
        log::set_output(None, false);
        let _ = log::configure(&LogOptions::default());
    }
}

const SORTED_ENTITY: &[u8] = b"articles";
const SORTED_FIELD: &str = "title";
const SORTED_DOCS: usize = 600;
const SORTED_BATCH: usize = 50;
const TITLE_BYTES: usize = 600;

fn sorted_key(i: usize) -> String {
    format!("doc{:06}", (i * 7919) % 100_003)
}

#[test]
fn test_index_pages_read_back_after_a_checkpoint() {
    let _serial = crate::serial();
    let captured = Captured::default();
    let _ = log::configure(&LogOptions::default());
    log::set_output(Some(Box::new(captured.clone())), false);
    let _restore = RestoreLog;

    let dir = TempDir::new();
    let e = match ariane::open(ariane::Options {
        folder: dir.path().to_path_buf(),
        shards: 4,
        durability: journal::Mode::Write,
        page_segment_size: 32 << 10,
        page_cache_bytes: 64 << 10,
        cache_bytes: 1,
        ..ariane::Options::default()
    }) {
        Ok(e) => e,
        Err(err) => panic!("cannot open the engine: {err}"),
    };

    if let Err(err) = e.update(|tx| {
        tx.ensure_type(SORTED_ENTITY);
        Ok(())
    }) {
        panic!("cannot declare the entity: {err}");
    }
    let spec = IndexSpec::new(INDEX_SORT, SORTED_FIELD);
    assert!(
        e.ensure_index(SORTED_ENTITY, &spec),
        "the index is not ready"
    );

    for start in (0..SORTED_DOCS).step_by(SORTED_BATCH) {
        let written = e.update(|tx| {
            for i in start..start + SORTED_BATCH {
                let key = sorted_key(i);
                let mut d = Map::new();
                d.insert("id".to_string(), Value::String(key.clone()));
                d.insert(
                    SORTED_FIELD.to_string(),
                    Value::String(format!("{key}{}", "t".repeat(TITLE_BYTES))),
                );
                tx.put(SORTED_ENTITY, key.as_bytes(), &d)?;
            }
            Ok(())
        });
        if let Err(err) = written {
            panic!("cannot write the documents: {err}");
        }
    }

    let checkpointed = e.checkpoint();
    let logged = captured.text();

    let read = catch_unwind(AssertUnwindSafe(|| {
        let snap = e.snapshot(SORTED_ENTITY);
        let view = snap.index(&spec)?;
        let mut seqs = Vec::new();
        view.scan_range(None, None, |_, seq| {
            seqs.push(seq);
            true
        });
        Some(
            seqs.into_iter()
                .map(|seq| String::from_utf8_lossy(&snap.indexed(seq).id()).into_owned())
                .collect::<Vec<String>>(),
        )
    }));
    e.abandon();

    if let Err(err) = checkpointed {
        panic!("the checkpoint failed: {err}");
    }
    assert!(
        !logged.contains("a background task failed"),
        "a background task reported an error"
    );
    let ids = match read {
        Ok(Some(ids)) => ids,
        Ok(None) => panic!("the index is not available"),
        Err(_) => panic!("the index could not be read back"),
    };
    let mut expected: Vec<String> = (0..SORTED_DOCS).map(sorted_key).collect();
    expected.sort();
    assert_eq!(
        ids, expected,
        "the index does not list the documents in order"
    );
}

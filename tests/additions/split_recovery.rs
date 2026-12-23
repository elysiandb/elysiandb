use std::collections::{HashMap, HashSet};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use elysiandb::ariane::{self, Engine, Options};
use elysiandb::durable::Fs;
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::journal;
use elysiandb::log;

use crate::memfs::{MemFs, new_mem_fs};
use crate::tempdir::TempDir;

const STEPS: usize = 220;
const DELETED: &str = "\x00deleted";

#[derive(Clone, Default)]
struct Ledger {
    docs: HashMap<String, String>,
    pending: HashMap<String, String>,
    compacted: usize,
}

fn options(dir: &Path, fs: &MemFs) -> Options {
    let fs: Arc<dyn Fs> = Arc::new(fs.clone());
    Options {
        folder: dir.to_path_buf(),
        shards: 4,
        durability: journal::Mode::Sync,
        segment_size: 4 << 10,
        page_cache_bytes: 8 << 10,
        page_segment_size: 16 << 10,
        cache_bytes: 4 << 10,
        fs: Some(fs),
        ..Options::default()
    }
}

fn doc(value: &str, pad: usize) -> Map {
    let mut m = Map::new();
    m.insert("v".to_string(), Value::String(value.to_string()));
    m.insert("pad".to_string(), Value::String(format!("{pad:040}")));
    m
}

fn workload(e: &Engine, l: &mut Ledger) {
    for i in 0..STEPS {
        if i % 7 == 6 {
            let id = format!("s{:04}", i - 2);
            l.pending.insert(id.clone(), DELETED.into());
            if e.update(|tx| {
                tx.delete(b"a", id.as_bytes());
                Ok(())
            })
            .is_err()
            {
                return;
            }
            l.docs.insert(id.clone(), DELETED.into());
            l.pending.remove(&id);
        } else {
            let id = format!("s{i:04}");
            let value = format!("v{i}");
            l.pending.insert(id.clone(), value.clone());
            let d = doc(&value, i);
            if e.update(|tx| {
                tx.ensure_type(b"a");
                tx.put(b"a", id.as_bytes(), &d)
            })
            .is_err()
            {
                return;
            }
            l.docs.insert(id.clone(), value);
            l.pending.remove(&id);
        }

        if i % 40 == 39 {
            let _ = e.checkpoint();
        }

        if i % 97 == 96 {
            let ids: Vec<String> = (i - 96..i - 16)
                .filter(|j| j % 3 != 0)
                .map(|j| format!("s{j:04}"))
                .filter(|id| l.docs.get(id).is_some_and(|v| v != DELETED))
                .collect();
            let value = format!("r{i}");
            for id in &ids {
                l.pending.insert(id.clone(), value.clone());
            }
            let d = doc(&value, i);
            if e.update(|tx| {
                for id in &ids {
                    tx.put(b"a", id.as_bytes(), &d)?;
                }
                Ok(())
            })
            .is_err()
            {
                return;
            }
            for id in ids {
                l.pending.remove(&id);
                l.docs.insert(id, value.clone());
            }
            let _ = e.checkpoint();
            l.compacted += e.compact(2).unwrap_or(0);
        }
    }
}

fn check(label: &str, e: &Engine, l: &Ledger) {
    let snap = e.snapshot(b"a");
    for (id, want) in &l.docs {
        let mut allowed: HashSet<&str> = HashSet::new();
        allowed.insert(want);
        if let Some(p) = l.pending.get(id) {
            allowed.insert(p);
        }
        let got = match snap.get(id.as_bytes()) {
            None => DELETED.to_string(),
            Some(d) => {
                let m = d
                    .decode()
                    .unwrap_or_else(|err| panic!("{label}: document {id} unreadable: {err}"));
                m.get("v")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string()
            }
        };
        assert!(
            allowed.contains(got.as_str()),
            "{label}: document {id} is {got:?}, acknowledged {want:?}"
        );
    }

    let mut seen = 0;
    let mut last = 0u32;
    snap.ascend(0, |d| {
        let id = d.id().into_owned();
        let seq = d.seq();
        assert!(
            seen == 0 || seq > last,
            "{label}: listing out of order at {seen}"
        );
        last = seq;
        assert!(
            snap.get(&id).is_some_and(|g| g.seq() == seq),
            "{label}: listed document {} is not found by id",
            String::from_utf8_lossy(&id)
        );
        seen += 1;
        true
    });
    assert_eq!(seen, snap.len(), "{label}: listing length");
}

struct ServerStopped;

fn stop_by_panic(_: i32) -> ! {
    std::panic::panic_any(ServerStopped)
}

struct ExitHook;

impl ExitHook {
    fn install() -> ExitHook {
        log::set_exit_hook(Some(stop_by_panic));
        ExitHook
    }
}

impl Drop for ExitHook {
    fn drop(&mut self) {
        log::set_exit_hook(None);
    }
}

fn run_until_down(fs: &MemFs, e: &Engine, work: impl FnOnce() + Send) {
    let finished = AtomicBool::new(false);
    std::thread::scope(|sc| {
        let h = sc.spawn(|| {
            if let Err(payload) = catch_unwind(AssertUnwindSafe(work))
                && !(payload.is::<ServerStopped>() && fs.down().wait_timeout(Duration::ZERO))
            {
                resume_unwind(payload);
            }
            finished.store(true, Ordering::SeqCst);
        });
        loop {
            if finished.load(Ordering::SeqCst) {
                break;
            }
            if fs.down().wait_timeout(Duration::from_millis(2)) {
                break;
            }
        }
        if !finished.load(Ordering::SeqCst) {
            e.abandon();
        }
        if let Err(payload) = h.join() {
            resume_unwind(payload);
        }
    });
}

fn crash_run(dir: &Path, crash_at: i64) -> (MemFs, Ledger) {
    let fs = new_mem_fs();
    fs.set_crash_at(crash_at);
    let e = match ariane::open(options(dir, &fs)) {
        Ok(e) => e,
        Err(err) => {
            if crash_at > 0 {
                return (fs, Ledger::default());
            }
            panic!("{err}");
        }
    };

    let mut l = Ledger::default();
    run_until_down(&fs, &e, || workload(&e, &mut l));
    e.abandon();

    (fs, l)
}

fn reopen_and_check(label: &str, dir: &Path, image: &MemFs, acked: &Ledger) {
    let mut l = acked.clone();
    let e = ariane::open(options(dir, image))
        .unwrap_or_else(|err| panic!("{label}: cannot start after the crash: {err}"));
    check(label, &e, &l);

    e.update(|tx| {
        tx.ensure_type(b"a");
        tx.put(b"a", b"after", &doc("after", 0))
    })
    .unwrap_or_else(|err| panic!("{label}: cannot write after recovery: {err}"));
    e.checkpoint()
        .unwrap_or_else(|err| panic!("{label}: cannot checkpoint after recovery: {err}"));
    e.close()
        .unwrap_or_else(|err| panic!("{label}: cannot close after recovery: {err}"));

    let e = ariane::open(options(dir, image))
        .unwrap_or_else(|err| panic!("{label}: cannot start a second time: {err}"));
    l.docs.insert("after".into(), "after".into());
    check(&format!("{label} (second start)"), &e, &l);
    e.abandon();
}

#[test]
fn crash_points_after_page_splits_keep_acknowledged_writes() {
    let _serial = crate::serial();
    let _hook = ExitHook::install();
    let tmp = TempDir::new();
    let dir = tmp.path();

    let (clean, acked) = crash_run(dir, 0);
    let live = acked.docs.values().filter(|v| *v != DELETED).count();
    assert!(
        live > 2 * 64,
        "the workload should split pages, {live} documents"
    );
    assert!(acked.compacted > 0, "the workload should compact the log");
    reopen_and_check("clean run", dir, &clean.after_process_crash(), &acked);
    let total = clean.ops();

    for crash_at in 1..=total {
        let (fs, l) = crash_run(dir, crash_at);
        reopen_and_check(
            &format!("power cut at operation {crash_at}/{total}"),
            dir,
            &fs.after_power_loss(),
            &l,
        );
        reopen_and_check(
            &format!("process crash at operation {crash_at}/{total}"),
            dir,
            &fs.after_process_crash(),
            &l,
        );
    }
}

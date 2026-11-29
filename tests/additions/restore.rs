use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, ThreadId};

use elysiandb::api;
use elysiandb::backup;
use elysiandb::configuration::Config;
use elysiandb::globals;
use elysiandb::gocompat::json::{Map, Value};
use elysiandb::security;
use elysiandb::storage;

use crate::tempdir::TempDir;

const HELPER: &str = "RUN_RESTORE_HELPER";
const FOLDER: &str = "RESTORE_HELPER_FOLDER";
const DOCUMENTS: usize = 3000;
const KV_KEYS: usize = 4000;
const STOP: &str = "the archive stops here";

fn configure(folder: &Path) {
    let mut cfg = Config::default();
    cfg.store.folder = folder.to_string_lossy().into_owned();
    cfg.store.shards = 4;
    globals::set_config(Some(Arc::new(cfg)));
}

fn noise(seed: usize) -> String {
    let mut x = (seed as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut out = String::with_capacity(64);
    for _ in 0..4 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.push_str(&format!("{x:016x}"));
    }
    out
}

fn archive() -> Vec<u8> {
    for i in 0..DOCUMENTS {
        let mut d = Map::from([
            ("id".to_string(), Value::String(format!("d{i}"))),
            ("body".to_string(), Value::String(noise(i))),
        ]);
        assert!(api::write_entity(b"items", &mut d).is_empty());
    }
    for i in 0..KV_KEYS {
        if let Err(err) = storage::put_key_value(format!("k{i}").as_bytes(), noise(i).as_bytes()) {
            panic!("cannot write a key: {err}");
        }
    }

    let mut buf = Vec::new();
    if let Err(err) = backup::create(&mut buf, elysiandb::gocompat::time::Time::now()) {
        panic!("cannot create the archive: {err}");
    }
    buf
}

struct StoppingReader {
    inner: Cursor<Vec<u8>>,
    main: ThreadId,
    helped: Arc<AtomicBool>,
}

impl Read for StoppingReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let current = thread::current();
        if current.name() == Some("restore-reader") {
            self.helped.store(true, Ordering::SeqCst);
        } else if current.id() == self.main && self.helped.load(Ordering::SeqCst) {
            std::panic::panic_any(STOP);
        }
        self.inner.read(buf)
    }
}

fn run_helper() {
    elysiandb::sync::install_base_panic_hook();
    let Some(folder) = std::env::var_os(FOLDER) else {
        panic!("the helper has no folder");
    };
    configure(Path::new(&folder));
    storage::load_db();
    storage::load_json_db();
    if let Err(err) = security::init_admin_user_if_not_exists() {
        panic!("cannot create the default admin: {err}");
    }

    let data = archive();
    let manifest = match backup::verify(Cursor::new(data.clone())) {
        Ok(m) => m,
        Err(err) => panic!("the archive is not valid: {err}"),
    };
    let src = StoppingReader {
        inner: Cursor::new(data),
        main: thread::current().id(),
        helped: Arc::new(AtomicBool::new(false)),
    };
    let res = backup::apply(src, &manifest);
    panic!("the restore returned instead of stopping: {:?}", res.err());
}

fn helper(name: &str, folder: &Path) -> Output {
    match std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args([name, "--exact", "--test-threads=1"])
        .env(HELPER, "1")
        .env(FOLDER, folder)
        .env_remove("RUST_BACKTRACE")
        .output()
    {
        Ok(out) => out,
        Err(err) => panic!("cannot run the helper: {err}"),
    }
}

fn marker(folder: &Path) -> PathBuf {
    folder.join("RESTORING")
}

#[test]
fn test_a_restore_that_panics_ends_the_process() {
    const NAME: &str = "restore::test_a_restore_that_panics_ends_the_process";
    if std::env::var_os(HELPER).is_some() {
        run_helper();
        return;
    }

    let _serial = crate::serial();
    let dir = TempDir::new();
    let out = helper(NAME, dir.path());
    let stderr = String::from_utf8_lossy(&out.stderr);

    assert_eq!(out.status.code(), Some(2), "{:?}: {stderr}", out.status);
    assert!(
        stderr.contains(&format!("fatal error: {STOP}\n")),
        "{stderr}"
    );
    assert!(
        marker(dir.path()).exists(),
        "the interrupted restore left no marker"
    );

    let _ = storage::close();
    configure(dir.path());
    assert!(
        backup::restore_was_interrupted(),
        "the next start does not see the interrupted restore"
    );
}

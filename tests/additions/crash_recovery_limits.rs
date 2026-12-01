use std::io::{self, Write};
use std::sync::{Arc, Mutex};

use elysiandb::configuration::{
    Config, DEFAULT_MAX_LOG_MB, DEFAULT_MAX_REPLAY_MB, LoadError, MIN_MAX_LOG_MB,
    MIN_MAX_REPLAY_MB, default_config, min_max_replay_mb, validate,
};
use elysiandb::log;
use elysiandb::storage::{self, MODE_SERVER};

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Captured {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap_or_else(|e| e.into_inner())).into_owned()
    }
}

struct RestoreLog;

impl Drop for RestoreLog {
    fn drop(&mut self) {
        log::set_output(None, false);
        let _ = log::configure(&log::Options::default());
    }
}

fn capture_log() -> (Captured, RestoreLog) {
    let captured = Captured::default();
    let _ = log::configure(&log::Options::default());
    log::set_output(Some(Box::new(captured.clone())), false);
    (captured, RestoreLog)
}

fn config(max_log_mb: i64, max_replay_mb: i64) -> Config {
    let mut cfg = default_config();
    cfg.store.crash_recovery.max_log_mb = max_log_mb;
    cfg.store.crash_recovery.max_replay_mb = max_replay_mb;
    cfg
}

fn refusal(cfg: &mut Config) -> String {
    match validate(cfg) {
        Err(LoadError::Invalid(msg)) => msg,
        Err(other) => panic!("unexpected error: {other}"),
        Ok(()) => panic!("the configuration was accepted"),
    }
}

fn applied(cfg: &Config) -> (i64, i64) {
    let o = storage::options(cfg, MODE_SERVER);
    (o.max_log_bytes >> 20, o.max_replay_bytes >> 20)
}

#[test]
fn the_limits_keep_their_published_names_and_values() {
    assert_eq!(MIN_MAX_LOG_MB, 64);
    assert_eq!(DEFAULT_MAX_LOG_MB, 100);
    assert_eq!(MIN_MAX_REPLAY_MB, 256);
    assert_eq!(DEFAULT_MAX_REPLAY_MB, 512);
    assert_eq!(min_max_replay_mb(64), 256);
    assert_eq!(min_max_replay_mb(128), 256);
    assert_eq!(min_max_replay_mb(300), 600);
}

#[test]
fn the_defaults_start_and_apply_100_and_512() {
    let _serial = crate::serial();
    let (logs, _restore) = capture_log();
    let mut cfg = config(0, 0);
    validate(&mut cfg).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(applied(&cfg), (DEFAULT_MAX_LOG_MB, DEFAULT_MAX_REPLAY_MB));
    assert_eq!(
        cfg.store.crash_recovery.max_log_mb, 0,
        "the value read is kept"
    );
    assert!(!logs.text().contains("maxLogMB"));
}

#[test]
fn a_negative_max_log_mb_refuses_to_start_and_says_what_to_set() {
    let msg = refusal(&mut config(-1, 0));
    assert!(msg.contains("store.crashRecovery.maxLogMB is -1"), "{msg}");
    assert!(msg.contains("64 or more"), "{msg}");
}

#[test]
fn a_small_max_log_mb_is_raised_to_64_with_a_warning() {
    let _serial = crate::serial();
    let (logs, _restore) = capture_log();
    let mut cfg = config(10, 0);
    validate(&mut cfg).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(applied(&cfg), (64, DEFAULT_MAX_REPLAY_MB));
    assert_eq!(
        cfg.store.crash_recovery.max_log_mb, 10,
        "the value read is kept"
    );
    let text = logs.text();
    assert!(text.contains("level=WARN"), "{text}");
    assert!(text.contains("key=store.crashRecovery.maxLogMB"), "{text}");
    assert!(text.contains("value=10"), "{text}");
    assert!(text.contains("applied=64"), "{text}");

    let mut cfg = config(1, 0);
    validate(&mut cfg).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(applied(&cfg).0, 64);
    let mut cfg = config(63, 0);
    validate(&mut cfg).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(applied(&cfg).0, 64);
    let mut cfg = config(64, 0);
    validate(&mut cfg).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(applied(&cfg).0, 64);
}

#[test]
fn a_high_max_log_mb_without_max_replay_mb_refuses_to_start() {
    let msg = refusal(&mut config(400, 0));
    assert!(msg.contains("maxLogMB is 400"), "{msg}");
    assert!(msg.contains("the effective maxReplayMB is 512"), "{msg}");
    assert!(msg.contains("the minimum is 800"), "{msg}");
    assert!(
        msg.contains("set store.crashRecovery.maxReplayMB to 800 or more"),
        "{msg}"
    );
    assert!(
        msg.contains("set store.crashRecovery.maxLogMB to 256 or less"),
        "{msg}"
    );

    let mut cfg = config(400, 800);
    validate(&mut cfg).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(applied(&cfg), (400, 800));
}

#[test]
fn an_explicit_max_replay_mb_too_low_refuses_to_start() {
    let msg = refusal(&mut config(0, 100));
    assert!(msg.contains("the effective maxReplayMB is 100"), "{msg}");
    assert!(msg.contains("the minimum is 256"), "{msg}");
    assert!(
        msg.contains("set store.crashRecovery.maxReplayMB to 256 or more"),
        "{msg}"
    );
    assert!(!msg.contains("maxLogMB to"), "{msg}");

    let msg = refusal(&mut config(0, -5));
    assert!(msg.contains("the effective maxReplayMB is -5"), "{msg}");

    let mut cfg = config(0, 256);
    validate(&mut cfg).unwrap_or_else(|err| panic!("{err}"));
}

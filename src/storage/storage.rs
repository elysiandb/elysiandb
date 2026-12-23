use std::collections::BTreeMap;
use std::error::Error as StdError;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, LazyLock, mpsc};
use std::time::{Duration, Instant};

use arc_swap::ArcSwapOption;

use crate::ariane::{self, Engine, KvUnreadable, has_expired};
use crate::configuration::{Config, normalized};
use crate::globals;
use crate::gocompat::errors::{self, BoxError};
use crate::gocompat::json::Map;
use crate::gocompat::time::Time;
use crate::journal;
use crate::kv;
use crate::legacy;
use crate::log::{self, Logger, Throttle};
use crate::metrics;
use crate::sync::{Mutex, RwLock, spawn};

pub const DATA_FILE: &str = legacy::DATA_FILE;
pub const JSON_DATA_FILE: &str = legacy::JSON_DATA_FILE;
pub const EXPIRATION_DATA_FILE: &str = legacy::EXPIRATION_FILE;

static CURRENT: ArcSwapOption<Engine> = ArcSwapOption::const_empty();
static LIFECYCLE: Mutex<()> = Mutex::new(());
const STORAGE_LOG: Logger = log::for_component("storage");
const OCCUPIED_SEGMENT: &str = "already holds data, so writes are refused. Do not restart the server and do not move this file. Run `elysiandb backup --url <address>`. Once it has succeeded, stop the server, restore the archive into an empty folder and start on it. Keep the old folder.";
static WRITE_FAILS: Throttle = Throttle::new(Duration::from_secs(60));

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenMode {
    Server,
    Tool,
}

pub const MODE_SERVER: OpenMode = OpenMode::Server;
pub const MODE_TOOL: OpenMode = OpenMode::Tool;

pub type CacheBytes = Arc<dyn Fn(&Config) -> i64 + Send + Sync>;
pub type ApiKeyResolver = Arc<dyn Fn(&Engine, &[u8]) -> Option<Vec<u8>> + Send + Sync>;
pub type GetJsonByKey = Arc<dyn Fn(&[u8]) -> Result<Map, BoxError> + Send + Sync>;
pub type ExpiredKeyRead = Arc<dyn Fn(&[u8]) + Send + Sync>;

#[derive(Clone, Default)]
pub struct Hooks {
    pub value_cache_bytes: Option<CacheBytes>,
    pub page_cache_bytes: Option<CacheBytes>,
    pub dirty_flush_bytes: Option<CacheBytes>,
    pub free_space_probe: Option<ariane::FreeSpaceProbe>,
    pub api_key_resolver: Option<ApiKeyResolver>,
    pub get_json_by_key: Option<GetJsonByKey>,
    pub fs: Option<Arc<dyn crate::durable::Fs>>,
    pub retired_file_grace: Option<Duration>,
    pub segment_size: Option<i64>,
    #[doc(hidden)]
    pub expired_key_read: Option<ExpiredKeyRead>,
}

static HOOKS: RwLock<Hooks> = RwLock::new(Hooks {
    value_cache_bytes: None,
    page_cache_bytes: None,
    dirty_flush_bytes: None,
    free_space_probe: None,
    api_key_resolver: None,
    get_json_by_key: None,
    fs: None,
    retired_file_grace: None,
    segment_size: None,
    expired_key_read: None,
});

pub fn hooks() -> Hooks {
    HOOKS.read().clone()
}

pub fn set_hooks(h: Hooks) {
    *HOOKS.write() = h;
}

fn current_config() -> Arc<Config> {
    match globals::config() {
        Some(cfg) => cfg,
        None => panic!("the configuration is not set"),
    }
}

fn seconds(n: i64) -> Duration {
    let ns = n.wrapping_mul(1_000_000_000);
    if ns <= 0 {
        return Duration::ZERO;
    }

    Duration::from_nanos(ns as u64)
}

pub fn durability(cfg: &Config) -> journal::Mode {
    let value = normalized(&cfg.store.durability);
    let chosen = |v: &[u8]| value.as_slice() == v;
    if chosen(b"fsync") {
        journal::Mode::Sync
    } else if !cfg.store.crash_recovery.recovers() {
        journal::Mode::Background
    } else if chosen(b"write") {
        journal::Mode::Write
    } else {
        journal::Mode::Sync
    }
}

pub fn options(cfg: &Config, mode: OpenMode) -> ariane::Options {
    let durability = durability(cfg);

    let interval = seconds(cfg.store.flush_interval_seconds);

    let cache_bytes = value_cache_bytes(cfg);
    let page_cache_bytes = page_cache_bytes(cfg);
    let dirty_flush_bytes = dirty_flush_bytes(cfg);
    let min_free_bytes = min_free_bytes(cfg);
    let retired_file_grace = HOOKS.read().retired_file_grace.unwrap_or_default();
    let segment_size = HOOKS.read().segment_size.unwrap_or_default();

    ariane::Options {
        folder: PathBuf::from(&cfg.store.folder),
        shards: cfg.store.shards,
        durability,
        flush_interval: interval,
        checkpoint_every: interval,
        max_log_bytes: cfg
            .store
            .crash_recovery
            .effective_max_log_mb()
            .saturating_mul(1 << 20),
        max_replay_bytes: cfg
            .store
            .crash_recovery
            .effective_max_replay_mb()
            .saturating_mul(1 << 20),
        cache_bytes,
        page_cache_bytes,
        dirty_flush_bytes,
        index_workers: cfg.api.index.workers,
        background: mode == OpenMode::Server,
        legacy_recovery: cfg.store.crash_recovery.replays_legacy_logs(),
        on_kv_expired: Some(Arc::new(|n: usize| {
            metrics::kv_expired(i64::try_from(n).unwrap_or(i64::MAX))
        })),
        on_write_error: Some(Arc::new(report_write_error)),
        on_checkpoint: Some(Arc::new(|err: Option<&BoxError>| {
            metrics::record_background_flush(FLUSH_TARGET, err.map(|e| e.as_ref() as &dyn StdError))
        })),
        min_free_bytes,
        free_space: HOOKS.read().free_space_probe.clone(),
        fs: HOOKS.read().fs.clone(),
        retired_file_grace,
        segment_size,
        ..ariane::Options::default()
    }
}

const DEFAULT_MIN_FREE_DISK_MB: i64 = 64;

fn min_free_bytes(cfg: &Config) -> i64 {
    if cfg.store.min_free_disk_mb < 0 {
        return 0;
    }

    if cfg.store.min_free_disk_mb == 0 {
        return DEFAULT_MIN_FREE_DISK_MB << 20;
    }

    cfg.store.min_free_disk_mb << 20
}

pub fn write_refusal() -> Option<ariane::Error> {
    if let Some(e) = CURRENT.load_full() {
        return e.write_refusal();
    }

    None
}

pub fn refuses_deletes() -> bool {
    CURRENT.load_full().is_some_and(|e| e.refuses_deletes())
}

pub fn is_closed() -> bool {
    CURRENT.load_full().is_none_or(|e| e.is_closed())
}

pub fn note_refused_write() {
    if let Some(e) = CURRENT.load_full() {
        e.note_refused_write();
    }
}

pub fn close_within(deadline: Instant, checkpoint_limit: Duration) -> Result<bool, BoxError> {
    let Some(e) = CURRENT.load_full() else {
        return Ok(true);
    };

    let log_limit = deadline.saturating_duration_since(Instant::now());
    let bounded_write = e.journal().mode() != journal::Mode::Background;
    let (written_tx, written_rx) = mpsc::channel();
    let (flushed_tx, flushed_rx) = mpsc::channel();
    let (closed_tx, closed_rx) = mpsc::channel();
    let closer = spawn("storage-close", move || {
        let written = e.journal().write_pending();
        let wrote = written.is_ok();
        let _ = written_tx.send(written);
        if wrote {
            let _ = flushed_tx.send(e.flush_log());
        }
        drop(e);
        let _ = closed_tx.send(close());
    });

    let left = || deadline.saturating_duration_since(Instant::now());
    let written = if bounded_write {
        written_rx.recv_timeout(left())
    } else {
        written_rx
            .recv()
            .map_err(|_| mpsc::RecvTimeoutError::Disconnected)
    };
    let flushed = match written {
        Ok(Ok(())) => flushed_rx.recv_timeout(left()),
        other => other,
    };

    let log_flushed = match flushed {
        Ok(Ok(())) => true,
        Ok(Err(err)) => {
            STORAGE_LOG.error(
                "cannot flush the log at shutdown",
                kv!["err" => log::display(&err)],
            );
            false
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            STORAGE_LOG.error(
                "cannot flush the log at shutdown",
                kv!["limit_ms" => i64::try_from(log_limit.as_millis()).unwrap_or(i64::MAX)],
            );
            return Ok(false);
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            return match closer.join() {
                Err(panic) => std::panic::resume_unwind(panic),
                Ok(()) => Ok(false),
            };
        }
    };

    let limit = checkpoint_limit.min(left());
    match closed_rx.recv_timeout(limit) {
        Ok(res) => res.map(|()| log_flushed),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            if log_flushed {
                STORAGE_LOG.warn(
                    "the last checkpoint did not finish in time, the log will be replayed at the next start",
                    kv!["limit_ms" => i64::try_from(limit.as_millis()).unwrap_or(i64::MAX)],
                );
            }
            Ok(log_flushed)
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => match closer.join() {
            Err(panic) => std::panic::resume_unwind(panic),
            Ok(()) => Ok(log_flushed),
        },
    }
}

pub fn refused_writes() -> i64 {
    if let Some(e) = CURRENT.load_full() {
        return e.refused_writes();
    }

    0
}

fn report_write_error(err: &(dyn StdError + Send + Sync + 'static)) {
    metrics::recovery_write_failed(err);
    let (kind, text) = described(err);
    let (suppressed, ok) = WRITE_FAILS.allow(kind);
    if ok {
        STORAGE_LOG.error(
            "log write failed",
            &log::with_suppressed(kv!["err" => text.as_str()], suppressed),
        );
    }
}

fn described(err: &(dyn StdError + Send + Sync + 'static)) -> (&'static str, String) {
    match errors::find::<journal::Error>(err) {
        Some(journal::Error::SegmentHoldsData { path, .. }) => (
            "log segment",
            format!("log segment {} {OCCUPIED_SEGMENT}", path.display()),
        ),
        _ => ("log", err.to_string()),
    }
}

pub fn value_cache_bytes(cfg: &Config) -> i64 {
    let hook = HOOKS.read().value_cache_bytes.clone();
    match hook {
        Some(f) => f(cfg),
        None => 0,
    }
}

pub fn page_cache_bytes(cfg: &Config) -> i64 {
    let hook = HOOKS.read().page_cache_bytes.clone();
    match hook {
        Some(f) => f(cfg),
        None => 0,
    }
}

pub fn dirty_flush_bytes(cfg: &Config) -> i64 {
    let hook = HOOKS.read().dirty_flush_bytes.clone();
    match hook {
        Some(f) => f(cfg),
        None => 0,
    }
}

pub fn open(mode: OpenMode) -> Result<(), BoxError> {
    let _lifecycle = LIFECYCLE.lock();

    if let Some(old) = CURRENT.load_full() {
        if let Err(err) = old.close() {
            STORAGE_LOG.error(
                "cannot close the previous engine",
                kv!["err" => log::display(&err)],
            );
        }
        CURRENT.store(None);
    }

    super::restoring::follow_mark(Path::new(&current_config().store.folder));

    let e = ariane::open(options(&current_config(), mode))?;

    CURRENT.store(Some(e.clone()));

    let n = e.replayed_records();
    if n > 0 {
        metrics::recovery_replayed(n);
    }

    Ok(())
}

pub fn load_db() {
    if let Err(err) = open(MODE_TOOL) {
        let cfg = current_config();
        log::fatal(
            "cannot open the data folder",
            kv!["component" => "storage", "folder" => cfg.store.folder, "err" => log::display(&err)],
        );
    }
}

pub fn load_json_db() {
    let reload = match CURRENT.load_full() {
        None => true,
        Some(e) => e.folder().as_os_str().as_bytes() != current_config().store.folder.as_bytes(),
    };

    if reload {
        load_db();
    }
}

pub fn engine() -> Option<Arc<Engine>> {
    CURRENT.load_full()
}

pub fn close() -> Result<(), BoxError> {
    let _lifecycle = LIFECYCLE.lock();

    let Some(e) = CURRENT.swap(None) else {
        return Ok(());
    };

    e.close()
}

static CHECKPOINT_FAILURES: AtomicI64 = AtomicI64::new(0);

pub fn checkpoint() -> Result<(), BoxError> {
    flush_with(|e| e.checkpoint())
}

pub fn checkpoint_patiently() -> Result<(), BoxError> {
    flush_with(|e| e.checkpoint_patiently())
}

fn flush_with(run: impl FnOnce(&ariane::Engine) -> Result<(), BoxError>) -> Result<(), BoxError> {
    let Some(e) = CURRENT.load_full() else {
        return Ok(());
    };

    let start = Instant::now();
    let res = run(&e);
    let failure: Option<&dyn StdError> = match &res {
        Err(err) => Some(err.as_ref()),
        Ok(()) => None,
    };
    metrics::record_flush(FLUSH_TARGET, start.elapsed(), true, failure);

    if let Err(err) = res {
        CHECKPOINT_FAILURES.fetch_add(1, Ordering::SeqCst);
        let (suppressed, ok) = WRITE_FAILS.allow(FLUSH_TARGET);
        if ok {
            STORAGE_LOG.error(
                "flush failed",
                &log::with_suppressed(
                    kv!["target" => FLUSH_TARGET, "err" => log::display(&err)],
                    suppressed,
                ),
            );
        }

        return Err(err);
    }

    let n = CHECKPOINT_FAILURES.swap(0, Ordering::SeqCst);
    if n > 0 {
        WRITE_FAILS.reset(FLUSH_TARGET);
        STORAGE_LOG.info(
            "flush working again",
            kv!["target" => FLUSH_TARGET, "failures" => n],
        );
    }

    Ok(())
}

const FLUSH_TARGET: &str = "store";

pub fn write_to_db() {
    let _ = checkpoint();
}

pub fn write_store_db() {
    let _ = checkpoint();
}

pub fn write_json_db() {
    let _ = checkpoint();
}

pub static ERR_KEY_NOT_FOUND: LazyLock<errors::Error> =
    LazyLock::new(|| errors::Error::new("key not found"));

fn key_not_found(key: &[u8]) -> BoxError {
    errors::new(format!("key not found: {}", String::from_utf8_lossy(key)))
}

pub fn get_by_key(key: &[u8]) -> Result<Vec<u8>, BoxError> {
    let Some(e) = CURRENT.load_full() else {
        return Err(key_not_found(key));
    };

    if globals::is_api_key(key) {
        if let Some(v) = api_key_value(&e, key) {
            return Ok(v);
        }

        return Err(key_not_found(key));
    }

    match e.kv_get(key) {
        Some((Ok(v), _)) => Ok(v.unwrap_or_default()),
        Some((Err(unreadable), _)) => Err(Box::new(unreadable)),
        None => Err(key_not_found(key)),
    }
}

fn api_key_value(e: &Engine, key: &[u8]) -> Option<Vec<u8>> {
    let resolver = HOOKS.read().api_key_resolver.clone()?;

    resolver(e, key)
}

pub fn get_by_wildcard_key_with_limit(
    pattern: &[u8],
    limit: i64,
) -> Result<BTreeMap<Vec<u8>, Vec<u8>>, KvUnreadable> {
    let mut out = BTreeMap::new();
    let Some(e) = CURRENT.load_full() else {
        return Ok(out);
    };

    let now = Time::now().unix();
    let mut expired: Vec<(Vec<u8>, i64)> = Vec::new();
    let mut unreadable = None;
    e.kv_match(pattern, limit, |key| {
        let Some((value, exp)) = e.kv_get(key) else {
            return true;
        };

        if has_expired(exp, now) {
            expired.push((key.to_vec(), exp));
            return true;
        }

        match value {
            Ok(value) => {
                out.insert(key.to_vec(), value.unwrap_or_default());
                true
            }
            Err(err) => {
                unreadable = Some(err);
                false
            }
        }
    });

    for (key, exp) in &expired {
        delete_expired_key(&e, key, *exp);
    }

    match unreadable {
        Some(err) => Err(err),
        None => Ok(out),
    }
}

pub fn get_by_wildcard_key(pattern: &[u8]) -> Result<BTreeMap<Vec<u8>, Vec<u8>>, KvUnreadable> {
    get_by_wildcard_key_with_limit(pattern, -1)
}

pub fn delete_by_wildcard_key(pattern: &[u8]) -> usize {
    let Some(e) = CURRENT.load_full() else {
        return 0;
    };

    let mut keys: Vec<Vec<u8>> = Vec::new();
    e.kv_match(pattern, -1, |key| {
        keys.push(key.to_vec());
        true
    });

    for key in &keys {
        e.kv_delete(key);
    }

    keys.len()
}

pub fn put_key_value(key: &[u8], value: &[u8]) -> Result<(), BoxError> {
    store_key_value(key, value, 0, true)
}

pub fn put_key_value_with_ttl(key: &[u8], value: &[u8], ttl: i64) -> Result<(), BoxError> {
    let mut expires_at = 0i64;
    if ttl > 0 {
        expires_at = Time::now().unix().wrapping_add(ttl);
    }

    store_key_value(key, value, expires_at, expires_at == 0)
}

pub fn put_key_value_with_expiration(
    key: &[u8],
    value: &[u8],
    expires_at: i64,
) -> Result<(), BoxError> {
    store_key_value(key, value, expires_at, expires_at <= 0)
}

pub(crate) struct KeyWrite {
    engine: Arc<Engine>,
    ticket: journal::Ticket,
}

pub(crate) fn put_key_value_deferred(
    key: &[u8],
    value: &[u8],
    expires_at: i64,
) -> Result<Option<KeyWrite>, BoxError> {
    stage_key_value(key, value, expires_at, expires_at <= 0)
}

pub(crate) fn wait_key_value(w: &KeyWrite) -> Result<(), BoxError> {
    w.engine.wait_durable(&w.ticket)
}

fn store_key_value(
    key: &[u8],
    value: &[u8],
    expires_at: i64,
    keep_ttl: bool,
) -> Result<(), BoxError> {
    match stage_key_value(key, value, expires_at, keep_ttl)? {
        Some(w) => wait_key_value(&w),
        None => Ok(()),
    }
}

fn stage_key_value(
    key: &[u8],
    value: &[u8],
    expires_at: i64,
    keep_ttl: bool,
) -> Result<Option<KeyWrite>, BoxError> {
    if globals::is_api_key(key) {
        return Ok(None);
    }

    let Some(e) = CURRENT.load_full() else {
        return Err(errors::new("storage is not open"));
    };

    let ticket = e.kv_put_ticket(key, value, expires_at, keep_ttl)?;
    Ok(Some(KeyWrite { engine: e, ticket }))
}

pub fn delete_by_key(key: &[u8]) {
    if globals::is_api_key(key) {
        return;
    }

    if let Some(e) = CURRENT.load_full() {
        e.kv_delete(key);
    }
}

pub fn reset_store() {
    if let Some(e) = CURRENT.load_full()
        && let Err(err) = e.kv_reset()
    {
        STORAGE_LOG.error("key-value reset failed", kv!["err" => log::display(&err)]);
    }
}

pub fn clear_all() -> Result<(), BoxError> {
    let Some(e) = CURRENT.load_full() else {
        return Ok(());
    };

    let cleared = e.update(|tx| {
        tx.clear_all();
        Ok(())
    });
    if let Err(err) = &cleared {
        STORAGE_LOG.error("clear failed", kv!["err" => log::display(err)]);
    }

    cleared
}

pub fn release_indexes() {
    if let Some(e) = CURRENT.load_full() {
        e.release_indexes();
    }
}

pub fn wake_indexes() {
    if let Some(e) = CURRENT.load_full() {
        e.wake_indexes();
    }
}

pub fn count_keys() -> (u64, u64) {
    let Some(e) = CURRENT.load_full() else {
        return (0, 0);
    };

    let (keys, with_ttl) = e.kv_count();

    (keys as u64, with_ttl as u64)
}

pub fn list_keys() -> Vec<Vec<u8>> {
    let Some(e) = CURRENT.load_full() else {
        return Vec::new();
    };

    e.kv_keys()
}

pub fn get_key_expiration(key: &[u8]) -> Option<i64> {
    let e = CURRENT.load_full()?;

    e.kv_expiration(key)
}

pub fn key_has_expired(key: &[u8]) -> bool {
    get_key_expiration(key).is_some_and(|exp| has_expired(exp, Time::now().unix()))
}

pub fn drop_expired_key(key: &[u8]) -> bool {
    let Some(e) = CURRENT.load_full() else {
        return false;
    };
    let Some(exp) = e.kv_expiration(key) else {
        return false;
    };
    if !has_expired(exp, Time::now().unix()) {
        return false;
    }

    delete_expired_key(&e, key, exp);

    true
}

fn delete_expired_key(e: &Engine, key: &[u8], expires_at: i64) {
    let hook = HOOKS.read().expired_key_read.clone();
    if let Some(hook) = hook {
        hook(key);
    }

    if !globals::is_api_key(key) {
        e.kv_delete_expired(key, expires_at);
    }
}

pub fn clean_expirated_keys(now: i64) {
    if let Some(e) = CURRENT.load_full() {
        e.expire_due(now);
    }
}

pub fn clean_all_past_keys() {
    clean_expirated_keys(Time::now().unix().wrapping_sub(1));
}

pub fn count_json_documents() -> u64 {
    let Some(e) = CURRENT.load_full() else {
        return 0;
    };

    let mut total = 0u64;
    for snap in e.snapshot_all().values() {
        total = total.wrapping_add(snap.len() as u64);
    }

    total
}

fn cut<'a>(s: &'a [u8], sep: &[u8]) -> Option<(&'a [u8], &'a [u8])> {
    let i = s.windows(sep.len()).position(|w| w == sep)?;

    Some((&s[..i], &s[i + sep.len()..]))
}

pub fn parse_document_key(key: &[u8]) -> Option<(&[u8], &[u8])> {
    let rest = key.strip_prefix(globals::API_KEY_PREFIX.as_bytes())?;

    let (entity, id) = cut(rest, b":id:")?;
    if entity.is_empty() {
        return None;
    }

    Some((entity, id))
}

pub fn get_json_by_key_no_copy(key: &[u8]) -> Result<Map, BoxError> {
    let Some(e) = CURRENT.load_full() else {
        return Err(errors::new("json store not initialized"));
    };

    let Some((entity, id)) = parse_document_key(key) else {
        return Err(key_not_found(key));
    };

    let Some(doc) = e.snapshot(entity).get(id) else {
        return Err(key_not_found(key));
    };

    doc.decode()
}

pub fn get_json_by_key(key: &[u8]) -> Result<Map, BoxError> {
    let hook = HOOKS.read().get_json_by_key.clone();
    match hook {
        Some(f) => f(key),
        None => get_json_by_key_no_copy(key),
    }
}

pub fn document_version(key: &[u8]) -> Option<String> {
    let e = CURRENT.load_full()?;

    let (entity, id) = parse_document_key(key)?;

    let snap = e.snapshot(entity);
    let doc = snap.get(id)?;

    Some(format!(
        "{}.{}.{}",
        e.instance(),
        snap.generation(),
        doc.lsn()
    ))
}

pub fn put_json_value(key: &[u8], value: &Map) -> Result<(), BoxError> {
    let Some(e) = CURRENT.load_full() else {
        return Err(errors::new("json store not initialized"));
    };

    let Some((entity, id)) = parse_document_key(key) else {
        return Err(errors::new(format!(
            "invalid document key: {}",
            String::from_utf8_lossy(key)
        )));
    };

    e.update(|tx| tx.put(entity, id, value))
}

pub fn delete_json_by_key(key: &[u8]) {
    let Some(e) = CURRENT.load_full() else {
        return;
    };

    let Some((entity, id)) = parse_document_key(key) else {
        return;
    };

    let _ = e.update(|tx| {
        tx.delete(entity, id);
        Ok(())
    });
}

fn api_single_entity_key(entity: &[u8], id: &[u8]) -> Vec<u8> {
    let pattern = globals::API_SINGLE_ENTITY_PATTERN.as_bytes();
    let mut out = Vec::with_capacity(pattern.len() + entity.len() + id.len());
    let mut rest = pattern;
    for arg in [entity, id] {
        let Some((head, tail)) = cut(rest, b"%s") else {
            break;
        };
        out.extend_from_slice(head);
        out.extend_from_slice(arg);
        rest = tail;
    }
    out.extend_from_slice(rest);

    out
}

pub fn list_json_keys() -> Vec<Vec<u8>> {
    let Some(e) = CURRENT.load_full() else {
        return Vec::new();
    };

    let mut keys: Vec<Vec<u8>> = Vec::new();
    for (name, snap) in e.snapshot_all() {
        snap.ascend(0, |d| {
            keys.push(api_single_entity_key(&name, &d.id()));
            true
        });
    }

    keys
}

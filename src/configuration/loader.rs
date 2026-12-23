use crate::config_struct;
use crate::durable::FsError;
use crate::gocompat::json::{self, Encode, EncodeState, quote_text};
use crate::gocompat::strings::{to_lower, trim_space};
use crate::log::{self, Attr, ToValue, Value};
use crate::yaml::{self, HostList, StringList, WorkerCount};
use std::fmt;
use std::io::Read;
use std::net::IpAddr;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

config_struct! {
pub struct SecurityConfig {
    authentication: AuthenticationConfig = "authentication",
}
pub struct AuthenticationConfig {
    enabled: bool = "enabled",
    mode: String = "mode",
    token: String = "token",
}
pub struct AdminUiConfig {
    enabled: bool = "enabled",
}
pub struct ServersConfig {
    http: ServerConfig = "http",
    tcp: TcpServerConfig = "tcp",
}
pub struct LogConfig {
    level: String = "level",
    format: String = "format",
    access_log: bool = "accessLog",
    slow_request_ms: i64 = "slowRequestMs",
    buffer_lines: i64 = "bufferLines",
    flush_interval_seconds: i64 = "flushIntervalSeconds",
}
pub struct PrometheusConfig {
    enabled: bool = "enabled",
    token: String = "token",
}
pub struct MonitoringConfig {
    prometheus: PrometheusConfig = "prometheus",
}
pub struct ServerConfig {
    enabled: bool = "enabled",
    host: String = "host",
    port: i64 = "port",
    cors: CorsConfig = "cors",
    trusted_proxies: StringList = "trustedProxies",
    read_timeout_seconds: i64 = "readTimeoutSeconds",
    write_timeout_seconds: i64 = "writeTimeoutSeconds",
    max_request_body_mb: i64 = "maxRequestBodyMB",
    max_header_kb: i64 = "maxHeaderKB",
    queue_timeout_ms: i64 = "queueTimeoutMs",
    allowed_hosts: HostList = "allowedHosts",
    workers: WorkerCount = "workers",
}
pub struct TcpServerConfig {
    enabled: bool = "enabled",
    host: String = "host",
    port: i64 = "port",
    cors: CorsConfig = "cors",
    trusted_proxies: StringList = "trustedProxies",
    read_timeout_seconds: i64 = "readTimeoutSeconds",
    write_timeout_seconds: i64 = "writeTimeoutSeconds",
    max_line_kb: i64 = "maxLineKB",
}
pub struct CorsConfig {
    allowed_origins: StringList = "allowedOrigins",
}
pub struct CrashRecoveryConfig {
    enabled: Option<bool> = "enabled",
    max_log_mb: i64 = "maxLogMB",
    max_replay_mb: i64 = "maxReplayMB",
}
pub struct StoreConfig {
    folder: String = "folder",
    shards: i64 = "shards",
    flush_interval_seconds: i64 = "flushIntervalSeconds",
    crash_recovery: CrashRecoveryConfig = "crashRecovery",
    durability: String = "durability",
    memory: StoreMemoryConfig = "memory",
    min_free_disk_mb: i64 = "minFreeDiskMB",
    backup: StoreBackupConfig = "backup",
}
pub struct StoreBackupConfig {
    folder: String = "folder",
    every_minutes: i64 = "everyMinutes",
    keep: i64 = "keep",
}
pub struct StoreMemoryConfig {
    limit_mb: i64 = "limitMB",
}
pub struct StatsConfig {
    enabled: bool = "enabled",
}
pub struct ApiSchemaConfig {
    enabled: bool = "enabled",
    strict: bool = "strict",
}
pub struct ApiConfig {
    index: ApiIndexConfig = "index",
    cache: ApiCacheConfig = "cache",
    schema: ApiSchemaConfig = "schema",
    hooks: HooksConfig = "hooks",
    query: ApiQueryConfig = "query",
    response: ApiResponseConfig = "response",
    import: ApiImportConfig = "import",
}
pub struct ApiImportConfig {
    max_body_mb: i64 = "maxBodyMB",
}
pub struct ApiQueryConfig {
    workers: i64 = "workers",
    timeout_ms: i64 = "timeoutMs",
    max_queued: i64 = "maxQueued",
    queue_timeout_ms: i64 = "queueTimeoutMs",
    cancel_on_disconnect: Option<bool> = "cancelOnDisconnect",
}
pub struct ApiResponseConfig {
    spool_mb: i64 = "spoolMB",
}
pub struct HooksConfig {
    enabled: bool = "enabled",
    timeout_ms: i64 = "timeoutMs",
    request_budget_ms: i64 = "requestBudgetMs",
}
pub struct ApiIndexConfig {
    workers: i64 = "workers",
}
pub struct ApiCacheConfig {
    enabled: bool = "enabled",
    cleanup_interval_seconds: i64 = "cleanupIntervalSeconds",
    max_mb: i64 = "maxMB",
    max_entry_kb: i64 = "maxEntryKB",
}
pub struct EngineConfig {
    name: String = "name",
}
pub struct Config {
    store: StoreConfig = "store",
    server: ServersConfig = "server",
    log: LogConfig = "log",
    security: SecurityConfig = "security",
    stats: StatsConfig = "stats",
    api: ApiConfig = "api",
    admin_ui: AdminUiConfig = "adminui",
    engine: EngineConfig = "engine",
    monitoring: MonitoringConfig = "monitoring",
}
}

macro_rules! go_field_names {
    ($($name:ident { $($field:ident => $go:literal,)* })*) => {
        $(
            impl Encode for $name {
                fn encode(&self, e: &mut EncodeState) -> Result<(), json::Error> {
                    let mut first = true;
                    $(
                        e.write_field_name(&mut first, $go);
                        Encode::encode(&self.$field, e)?;
                    )*
                    e.end_struct(first);
                    Ok(())
                }
            }
        )*
    };
}

go_field_names! {
    SecurityConfig {
        authentication => "Authentication",
    }
    AuthenticationConfig {
        enabled => "Enabled",
        mode => "Mode",
        token => "Token",
    }
    AdminUiConfig {
        enabled => "Enabled",
    }
    ServersConfig {
        http => "HTTP",
        tcp => "TCP",
    }
    LogConfig {
        level => "Level",
        format => "Format",
        access_log => "AccessLog",
        slow_request_ms => "SlowRequestMs",
        buffer_lines => "BufferLines",
        flush_interval_seconds => "FlushIntervalSeconds",
    }
    PrometheusConfig {
        enabled => "Enabled",
        token => "Token",
    }
    MonitoringConfig {
        prometheus => "Prometheus",
    }
    ServerConfig {
        enabled => "Enabled",
        host => "Host",
        port => "Port",
        cors => "CORS",
        trusted_proxies => "TrustedProxies",
        read_timeout_seconds => "ReadTimeoutSeconds",
        write_timeout_seconds => "WriteTimeoutSeconds",
        max_request_body_mb => "MaxRequestBodyMB",
        max_header_kb => "MaxHeaderKB",
        queue_timeout_ms => "QueueTimeoutMs",
        allowed_hosts => "AllowedHosts",
        workers => "Workers",
    }
    TcpServerConfig {
        enabled => "Enabled",
        host => "Host",
        port => "Port",
        cors => "CORS",
        trusted_proxies => "TrustedProxies",
        read_timeout_seconds => "ReadTimeoutSeconds",
        write_timeout_seconds => "WriteTimeoutSeconds",
        max_line_kb => "MaxLineKB",
    }
    CorsConfig {
        allowed_origins => "AllowedOrigins",
    }
    StoreConfig {
        folder => "Folder",
        shards => "Shards",
        flush_interval_seconds => "FlushIntervalSeconds",
        crash_recovery => "CrashRecovery",
        durability => "Durability",
        memory => "Memory",
        min_free_disk_mb => "MinFreeDiskMB",
        backup => "Backup",
    }
    StoreBackupConfig {
        folder => "Folder",
        every_minutes => "EveryMinutes",
        keep => "Keep",
    }
    StoreMemoryConfig {
        limit_mb => "LimitMB",
    }
    StatsConfig {
        enabled => "Enabled",
    }
    ApiSchemaConfig {
        enabled => "Enabled",
        strict => "Strict",
    }
    ApiConfig {
        index => "Index",
        cache => "Cache",
        schema => "Schema",
        hooks => "Hooks",
        query => "Query",
        response => "Response",
        import => "Import",
    }
    ApiImportConfig {
        max_body_mb => "MaxBodyMB",
    }
    ApiQueryConfig {
        workers => "Workers",
        timeout_ms => "TimeoutMs",
        max_queued => "MaxQueued",
        queue_timeout_ms => "QueueTimeoutMs",
        cancel_on_disconnect => "CancelOnDisconnect",
    }
    ApiResponseConfig {
        spool_mb => "SpoolMB",
    }
    HooksConfig {
        enabled => "Enabled",
        timeout_ms => "TimeoutMs",
        request_budget_ms => "RequestBudgetMs",
    }
    ApiIndexConfig {
        workers => "Workers",
    }
    ApiCacheConfig {
        enabled => "Enabled",
        cleanup_interval_seconds => "CleanupIntervalSeconds",
        max_mb => "MaxMB",
        max_entry_kb => "MaxEntryKB",
    }
    EngineConfig {
        name => "Name",
    }
    Config {
        store => "Store",
        server => "Server",
        log => "Log",
        security => "Security",
        stats => "Stats",
        api => "Api",
        admin_ui => "AdminUI",
        engine => "Engine",
        monitoring => "Monitoring",
    }
}

pub const MIN_MAX_LOG_MB: i64 = 64;
pub const DEFAULT_MAX_LOG_MB: i64 = 100;
pub const MIN_MAX_REPLAY_MB: i64 = 256;
pub const DEFAULT_MAX_REPLAY_MB: i64 = 512;

pub fn min_max_replay_mb(max_log_mb: i64) -> i64 {
    MIN_MAX_REPLAY_MB.max(max_log_mb.saturating_mul(2))
}

impl CrashRecoveryConfig {
    pub fn effective_max_log_mb(&self) -> i64 {
        match self.max_log_mb {
            0 => DEFAULT_MAX_LOG_MB,
            v if v < MIN_MAX_LOG_MB => MIN_MAX_LOG_MB,
            v => v,
        }
    }

    pub fn effective_max_replay_mb(&self) -> i64 {
        match self.max_replay_mb {
            0 => DEFAULT_MAX_REPLAY_MB,
            v => v,
        }
    }

    pub fn recovers(&self) -> bool {
        self.enabled.unwrap_or(true)
    }

    pub fn replays_legacy_logs(&self) -> bool {
        self.enabled == Some(true)
    }
}

impl Encode for CrashRecoveryConfig {
    fn encode(&self, e: &mut EncodeState) -> Result<(), json::Error> {
        let mut first = true;
        e.write_field_name(&mut first, "Enabled");
        Encode::encode(&self.recovers(), e)?;
        e.write_field_name(&mut first, "MaxLogMB");
        Encode::encode(&self.max_log_mb, e)?;
        e.write_field_name(&mut first, "MaxReplayMB");
        Encode::encode(&self.max_replay_mb, e)?;
        e.end_struct(first);
        Ok(())
    }
}

impl ApiQueryConfig {
    pub fn cancels_abandoned_requests(&self) -> bool {
        self.cancel_on_disconnect.unwrap_or(true)
    }
}

pub const DEFAULT_SLOW_REQUEST_MS: i64 = 500;
pub const DEFAULT_BUFFER_LINES: i64 = 5000;

pub fn default_config() -> Config {
    let mut c = Config::default();
    c.log.level = "info".to_string();
    c.log.format = "text".to_string();
    c.log.slow_request_ms = DEFAULT_SLOW_REQUEST_MS;
    c.log.buffer_lines = DEFAULT_BUFFER_LINES;
    c
}

pub const REDACTED_VALUE: &str = "***";

impl Config {
    pub fn to_json(&self) -> String {
        let mut copy = self.clone();
        if !copy.security.authentication.token.is_empty() {
            copy.security.authentication.token = REDACTED_VALUE.to_string();
        }

        if !copy.monitoring.prometheus.token.is_empty() {
            copy.monitoring.prometheus.token = REDACTED_VALUE.to_string();
        }

        match json::marshal(&copy) {
            Ok(data) => String::from_utf8_lossy(&data).into_owned(),
            Err(_) => "{}".to_string(),
        }
    }
}

#[derive(Debug)]
pub enum LoadError {
    Read(FsError),
    Parse(yaml::Error),
    Invalid(String),
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LoadError::Read(e) => write!(f, "cannot read the configuration file: {e}"),
            LoadError::Parse(e) => {
                write!(f, "cannot parse the configuration file: {}", e.detail())
            }
            LoadError::Invalid(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for LoadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            LoadError::Read(e) => Some(e),
            LoadError::Parse(e) => Some(e),
            LoadError::Invalid(_) => None,
        }
    }
}

impl ToValue for LoadError {
    fn to_value(&self) -> Value<'_> {
        Value::Display(self)
    }
}

fn read_file(path: &Path) -> Result<Vec<u8>, FsError> {
    let mut f = std::fs::File::open(path).map_err(|e| FsError::new("open", path, e))?;
    let mut data = Vec::new();
    f.read_to_end(&mut data)
        .map_err(|e| FsError::new("read", path, e))?;
    Ok(data)
}

pub fn load_config(path: &Path) -> Result<Config, LoadError> {
    let data = read_file(path).map_err(LoadError::Read)?;

    let mut cfg = default_config();
    yaml::unmarshal(&data, &mut cfg).map_err(LoadError::Parse)?;

    if let Err(err) = yaml::unmarshal_strict(&data, &mut Config::default()) {
        warn_ignored_keys(path, &err);
    }

    check_blank_security(path, &data, cfg.security.authentication.enabled)?;

    validate(&mut cfg)?;

    Ok(cfg)
}

const AUTHENTICATION_PATH: [&str; 3] = ["security", "authentication", "enabled"];

#[derive(Default)]
struct Seen {
    depth: usize,
    blank: bool,
    next: Option<Box<Seen>>,
}

impl yaml::Target for Seen {
    const EXPECTED: yaml::Expected = yaml::Expected::Any;

    fn decode_scalar(&mut self, _scalar: &yaml::Scalar<'_>) -> yaml::Outcome {
        self.blank = false;
        yaml::Outcome::Accepted
    }

    fn decode_mapping(
        &mut self,
        d: &mut yaml::Decoder<'_>,
        n: usize,
        _null: bool,
    ) -> Result<bool, yaml::Error> {
        self.blank = false;
        d.mapping_struct(n, self)
    }

    fn set_zero(&mut self) {
        self.blank = true;
        self.next = None;
    }

    fn to_value(&self) -> yaml::Value {
        yaml::Value::Null
    }
}

impl yaml::Fields for Seen {
    const KEYS: &'static [&'static str] = &AUTHENTICATION_PATH;

    fn decode_field(
        &mut self,
        d: &mut yaml::Decoder<'_>,
        index: usize,
        n: usize,
    ) -> Result<bool, yaml::Error> {
        if index != self.depth {
            return Ok(true);
        }
        let depth = self.depth + 1;
        let next = self.next.get_or_insert_with(|| {
            Box::new(Seen {
                depth,
                ..Seen::default()
            })
        });
        d.unmarshal(n, next.as_mut())
    }
}

fn check_blank_security(path: &Path, data: &[u8], enabled: bool) -> Result<(), LoadError> {
    let mut document = Seen::default();
    yaml::unmarshal(data, &mut document).map_err(LoadError::Parse)?;
    let Some(security) = document.next.as_deref() else {
        return Ok(());
    };
    let authentication = security.next.as_deref();

    let switch = authentication.and_then(|a| a.next.as_deref());
    if switch.is_some_and(|s| s.blank) {
        return invalid(
            "security.authentication.enabled is empty: set it to true or false".to_string(),
        );
    }

    if enabled {
        return Ok(());
    }

    let message = if security.blank {
        "security is empty: authentication is off, anyone who can reach this server can use it"
    } else {
        match authentication {
            Some(a) if a.blank => {
                "security.authentication is empty: authentication is off, anyone who can reach this server can use it"
            }
            Some(a) if a.next.is_none() => {
                "security.authentication.enabled is missing: authentication is off, anyone who can reach this server can use it"
            }
            _ => return Ok(()),
        }
    };
    log::warn(
        message,
        &[
            ("component", Value::Str(b"boot")),
            ("path", Value::Str(path.as_os_str().as_bytes())),
        ],
    );

    Ok(())
}

fn warn_ignored_keys(path: &Path, err: &yaml::Error) {
    let keys = err.unknown_keys().join(",");
    let duplicates = err.duplicate_keys().join(",");
    let mut attrs: Vec<Attr<'_>> = vec![
        ("component", Value::Str(b"boot")),
        ("path", Value::Str(path.as_os_str().as_bytes())),
    ];
    if !keys.is_empty() {
        attrs.push(("keys", Value::Str(keys.as_bytes())));
    }
    if !duplicates.is_empty() {
        attrs.push(("duplicate_keys", Value::Str(duplicates.as_bytes())));
    }
    log::warn("unknown configuration keys are ignored", &attrs);
}

pub(crate) fn normalized(s: &str) -> Vec<u8> {
    to_lower(trim_space(s.as_bytes()))
}

fn invalid(msg: String) -> Result<(), LoadError> {
    Err(LoadError::Invalid(msg))
}

fn check_crash_recovery(c: &CrashRecoveryConfig) -> Result<(), LoadError> {
    if c.max_log_mb < 0 {
        return invalid(format!(
            "store.crashRecovery.maxLogMB is {}: set it to {MIN_MAX_LOG_MB} or more, or to 0 for the default of {DEFAULT_MAX_LOG_MB}",
            c.max_log_mb
        ));
    }

    let log_mb = c.effective_max_log_mb();
    if c.max_log_mb > 0 && c.max_log_mb < MIN_MAX_LOG_MB {
        log::warn(
            "store.crashRecovery.maxLogMB is below its minimum and is raised",
            &[
                ("component", Value::Str(b"boot")),
                ("key", Value::Str(b"store.crashRecovery.maxLogMB")),
                ("value", c.max_log_mb.to_value()),
                ("applied", log_mb.to_value()),
            ],
        );
    }

    let replay_mb = c.effective_max_replay_mb();
    let min = min_max_replay_mb(log_mb);
    if replay_mb >= min {
        return Ok(());
    }

    let mut fix = format!("set store.crashRecovery.maxReplayMB to {min} or more");
    if replay_mb >= MIN_MAX_REPLAY_MB {
        fix.push_str(&format!(
            ", or set store.crashRecovery.maxLogMB to {} or less",
            replay_mb / 2
        ));
    }
    invalid(format!(
        "store.crashRecovery.maxReplayMB must cover at least two checkpoint triggers of store.crashRecovery.maxLogMB once checkpoints are stopped: maxLogMB is {log_mb}, the effective maxReplayMB is {replay_mb}, the minimum is {min}; {fix}"
    ))
}

pub const MIN_HTTP_WORKERS: i64 = 16;
pub const MAX_HTTP_WORKERS: i64 = 64;

fn check_http_workers(workers: WorkerCount) -> Result<(), LoadError> {
    let given = workers.0;
    if given == 0 || (MIN_HTTP_WORKERS..=MAX_HTTP_WORKERS).contains(&given) {
        return Ok(());
    }
    invalid(format!(
        "server.http.workers is {given}: set it to a number from {MIN_HTTP_WORKERS} to {MAX_HTTP_WORKERS}, or to auto for the default"
    ))
}

fn check_allowed_hosts(list: &HostList) -> Result<(), LoadError> {
    if *list == HostList::Blank {
        return invalid(
            "server.http.allowedHosts is empty: set it to [] or list the host names to accept"
                .to_string(),
        );
    }

    for (i, entry) in list.hosts().unwrap_or_default().iter().enumerate() {
        if !names_one_host_or_every_host(entry) {
            return invalid(format!(
                "server.http.allowedHosts[{i}] is {}: use a host name without scheme, port, path or wildcard, such as \"db.example.com\", or \"*\" to accept every host",
                quote_text(entry.as_bytes())
            ));
        }
    }

    Ok(())
}

fn names_one_host_or_every_host(entry: &str) -> bool {
    let entry = entry.trim();
    let address = entry
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(entry);
    if entry == "*" || address.parse::<IpAddr>().is_ok() {
        return true;
    }

    let name = entry.strip_suffix('.').unwrap_or(entry);
    name.split('.').all(|label| {
        !label.is_empty()
            && label
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    })
}

pub fn validate(cfg: &mut Config) -> Result<(), LoadError> {
    if let Err(err) = log::parse_level(&cfg.log.level) {
        return invalid(err.message().to_string());
    }

    match normalized(&cfg.log.format).as_slice() {
        b"" | b"text" | b"json" => {}
        _ => {
            return invalid(format!(
                "unknown log format {}: use text or json",
                quote_text(cfg.log.format.as_bytes())
            ));
        }
    }

    if cfg.log.slow_request_ms < 0 {
        return invalid("log.slowRequestMs must be 0 or more".to_string());
    }

    if cfg.log.buffer_lines < 0 {
        return invalid("log.bufferLines must be 0 or more".to_string());
    }

    match cfg.engine.name.as_str() {
        "" | "internal" => {}
        _ => {
            return invalid(format!(
                "unknown engine.name {}: use internal",
                quote_text(cfg.engine.name.as_bytes())
            ));
        }
    }

    match normalized(&cfg.store.durability).as_slice() {
        b"" | b"default" | b"write" | b"fsync" => {}
        _ => {
            return invalid(format!(
                "unknown store.durability {}: use default, write or fsync",
                quote_text(cfg.store.durability.as_bytes())
            ));
        }
    }

    for (name, v) in [
        ("api.cache.maxEntryKB", cfg.api.cache.max_entry_kb),
        ("api.cache.maxMB", cfg.api.cache.max_mb),
        ("api.hooks.requestBudgetMs", cfg.api.hooks.request_budget_ms),
        ("api.hooks.timeoutMs", cfg.api.hooks.timeout_ms),
        ("api.query.timeoutMs", cfg.api.query.timeout_ms),
        ("api.query.workers", cfg.api.query.workers),
        ("api.response.spoolMB", cfg.api.response.spool_mb),
        (
            "server.http.readTimeoutSeconds",
            cfg.server.http.read_timeout_seconds,
        ),
        (
            "server.http.writeTimeoutSeconds",
            cfg.server.http.write_timeout_seconds,
        ),
    ] {
        if v < 0 {
            return invalid(format!("{name} must be 0 or more"));
        }
    }

    if cfg.store.memory.limit_mb < 0 {
        return invalid("store.memory.limitMB must be 0 or more".to_string());
    }

    check_crash_recovery(&cfg.store.crash_recovery)?;
    check_allowed_hosts(&cfg.server.http.allowed_hosts)?;
    check_http_workers(cfg.server.http.workers)?;

    for (name, v) in [
        ("api.query.maxQueued", cfg.api.query.max_queued),
        ("api.query.queueTimeoutMs", cfg.api.query.queue_timeout_ms),
    ] {
        if v < -1 {
            return invalid(format!("{name} must be -1 (no limit), 0 (default) or more"));
        }
    }

    let auth = &mut cfg.security.authentication;
    if auth.enabled {
        auth.mode = String::from_utf8_lossy(&normalized(&auth.mode)).into_owned();

        match auth.mode.as_str() {
            "basic" | "user" => {}
            "token" => {
                if auth.token.is_empty() {
                    return invalid(
                        "token authentication is enabled but no token is provided in the configuration"
                            .to_string(),
                    );
                }
            }
            _ => {
                return invalid(format!(
                    "authentication is enabled with an unknown mode {}: use basic, token or user",
                    quote_text(auth.mode.as_bytes())
                ));
            }
        }
    }

    Ok(())
}

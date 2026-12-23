use std::collections::{BTreeSet, HashMap};
use std::fs::{self, File, Permissions};
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::crypto::{rand, sha256, subtle};
use crate::durable::FsError;
use crate::engine;
use crate::gocompat::json::{self, Decoder};
use crate::httpd::{HEADER_AUTHORIZATION, RequestCtx};
use crate::json_struct;
use crate::kv;
use crate::log::{self, Logger};
use crate::sync::{Mutex, RwLock};

use super::authentication::{
    authentication_is_enabled, basic_authentication_is_enabled, token_authentication_is_enabled,
};
use super::basic_user::{
    BasicHashedUser, ByteString, Role, SESSIONS_FILENAME, SecurityError, USER_ENTITY,
    check_basic_authentication, hex_string,
};
use super::private_file::{remove_private_file, write_private_file};
use super::token::check_token_authentication;
use super::user_auth::{SESSION_COOKIE_NAME, USERNAME_KEY};
use super::{config, text};

pub const SESSION_TTL: Duration = Duration::from_secs(24 * 3600);
const SESSION_TOKEN_TTL: Duration = Duration::from_secs(8 * 3600);
const SESSION_TOKEN_PREFIX: &str = "edbs_";
const BEARER_SCHEME: &[u8] = b"Bearer";
const SECURITY_LOG: Logger = log::for_component("security");

json_struct! {
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct Session {
        pub id: String => -,
        pub token_hash: String => "token_hash",
        pub username: ByteString => "username",
        pub role: Role => "role",
        pub credentials: String => "credentials",
        pub expires_at: i64 => "expires_at",
    }
}

json_struct! {
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct SessionsFile {
        pub sessions: Option<Vec<Session>> => "sessions",
    }
}

pub fn get_current_username(ctx: &RequestCtx) -> Vec<u8> {
    ctx.user_value::<Vec<u8>>(USERNAME_KEY)
        .cloned()
        .unwrap_or_default()
}

pub fn current_user_can_manage_user(
    ctx: &RequestCtx,
    username: &[u8],
) -> Result<bool, SecurityError> {
    let Some(current) = current_session(ctx)? else {
        return Ok(false);
    };

    Ok(current_user_is_admin(ctx) || current.username.as_bytes() != username)
}

pub struct PresentedSession {
    pub id: Vec<u8>,
    pub is_token: bool,
}

fn bearer_session_token(header: &[u8]) -> Option<&[u8]> {
    let (scheme, rest) = header.split_at_checked(BEARER_SCHEME.len())?;
    if !scheme.eq_ignore_ascii_case(BEARER_SCHEME) || !rest.starts_with(b" ") {
        return None;
    }

    let start = rest.iter().position(|&b| b != b' ')?;
    let token = &rest[start..];

    token
        .starts_with(SESSION_TOKEN_PREFIX.as_bytes())
        .then_some(token)
}

pub fn presented_session(ctx: &RequestCtx) -> PresentedSession {
    if let Some(token) = bearer_session_token(ctx.request.header.peek(HEADER_AUTHORIZATION)) {
        return PresentedSession {
            id: token.to_vec(),
            is_token: true,
        };
    }

    let cookie = ctx.request.header.cookie(SESSION_COOKIE_NAME);
    let id = if cookie.starts_with(SESSION_TOKEN_PREFIX.as_bytes()) {
        Vec::new()
    } else {
        cookie.to_vec()
    };

    PresentedSession {
        id,
        is_token: false,
    }
}

pub fn current_session(ctx: &RequestCtx) -> Result<Option<Session>, SecurityError> {
    get_session(&presented_session(ctx).id)
}

pub fn current_user_is_admin(ctx: &RequestCtx) -> bool {
    if !authentication_is_enabled() {
        return true;
    }

    if token_authentication_is_enabled() {
        return check_token_authentication(ctx);
    }

    if basic_authentication_is_enabled() {
        return check_basic_authentication(ctx);
    }

    match current_session(ctx) {
        Ok(Some(session)) => session.role.is_admin(),
        _ => false,
    }
}

fn generate_session_id() -> Result<String, SecurityError> {
    let mut b = [0u8; 32];
    rand::os_random(&mut b).map_err(SecurityError::Random)?;

    Ok(hex_string(&b))
}

pub fn hash_session_id(id: &[u8]) -> String {
    hex_string(&sha256::sum256(id))
}

pub fn credentials_fingerprint(password_hash: &[u8]) -> String {
    hex_string(&sha256::sum256(password_hash)[..16])
}

fn stored_user(username: &[u8]) -> Option<BasicHashedUser> {
    let data = engine::read_entity_by_id(USER_ENTITY.as_bytes(), username)?;

    BasicHashedUser::from_data_map(&data).ok()
}

struct SessionsCacheEntry {
    path: String,
    file: SessionsFile,
    by_hash: HashMap<String, usize>,
    unsaved: bool,
}

static SESSIONS_CACHE: RwLock<Option<Arc<SessionsCacheEntry>>> = RwLock::new(None);

static SESSIONS_MU: Mutex<()> = Mutex::new(());

static REVOKED_SESSIONS: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

fn sessions_path() -> String {
    format!("{}/{}", config().store.folder, SESSIONS_FILENAME)
}

fn copy_sessions(sf: &SessionsFile) -> SessionsFile {
    let sessions = match &sf.sessions {
        Some(list) if !list.is_empty() => Some(list.clone()),
        _ => None,
    };

    SessionsFile { sessions }
}

fn new_sessions_cache_entry(path: String, sf: &SessionsFile, unsaved: bool) -> SessionsCacheEntry {
    let file = copy_sessions(sf);
    let mut by_hash = HashMap::new();
    for (i, s) in file.sessions.iter().flatten().enumerate() {
        if !s.token_hash.is_empty() {
            by_hash.insert(s.token_hash.clone(), i);
        }
    }

    SessionsCacheEntry {
        path,
        file,
        by_hash,
        unsaved,
    }
}

fn cached_entry(path: &str) -> Option<Arc<SessionsCacheEntry>> {
    let cached = SESSIONS_CACHE.read().clone();

    cached.filter(|entry| entry.path == path)
}

fn cached_sessions() -> Result<Arc<SessionsCacheEntry>, SecurityError> {
    if let Some(entry) = cached_entry(&sessions_path()) {
        return Ok(entry);
    }

    let _guard = SESSIONS_MU.lock();

    load_sessions()
}

fn load_sessions() -> Result<Arc<SessionsCacheEntry>, SecurityError> {
    let path = sessions_path();
    if let Some(entry) = cached_entry(&path) {
        return Ok(entry);
    }

    let mut sf = match read_sessions_file(&path) {
        Err(SecurityError::Json(err)) => {
            SECURITY_LOG.warn(
                "the sessions file is not valid, every session ends",
                kv!["path" => path, "err" => log::display(&err), "hint" => "log in again"],
            );

            SessionsFile::default()
        }
        read => read?,
    };

    let unsaved = drop_revoked_sessions(&mut sf);

    Ok(cache_sessions(path, &sf, unsaved))
}

fn drop_revoked_sessions(sf: &mut SessionsFile) -> bool {
    let revoked = REVOKED_SESSIONS.lock();
    let Some(list) = sf.sessions.as_mut() else {
        return false;
    };

    let before = list.len();
    list.retain(|s| !revoked.contains(&s.token_hash));

    list.len() != before
}

pub fn read_sessions_file(path: &str) -> Result<SessionsFile, SecurityError> {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(SessionsFile {
                sessions: Some(Vec::new()),
            });
        }
        Err(e) => return Err(SecurityError::Fs(FsError::new("open", path, e))),
    };

    let mut data = Vec::new();
    file.read_to_end(&mut data)
        .map_err(|e| SecurityError::Fs(FsError::new("read", path, e)))?;

    let mut sf = SessionsFile::default();
    Decoder::new(data.as_slice())
        .decode(&mut sf)
        .map_err(SecurityError::Json)?;

    Ok(sf)
}

fn cache_sessions(path: String, sf: &SessionsFile, unsaved: bool) -> Arc<SessionsCacheEntry> {
    let entry = Arc::new(new_sessions_cache_entry(path, sf, unsaved));
    *SESSIONS_CACHE.write() = Some(entry.clone());

    entry
}

fn unix_now() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
        Err(e) => -i64::try_from(e.duration().as_secs()).unwrap_or(i64::MAX),
    }
}

fn is_active(s: &Session, now: i64) -> bool {
    s.expires_at > now && !s.token_hash.is_empty()
}

pub fn active_session_count() -> usize {
    let Ok(entry) = cached_sessions() else {
        return 0;
    };

    let now = unix_now();

    entry
        .file
        .sessions
        .iter()
        .flatten()
        .filter(|s| is_active(s, now))
        .count()
}

fn write_sessions(path: &str, sf: &SessionsFile) -> Result<(), SecurityError> {
    let mut data = json::marshal(sf).unwrap_or_default();
    data.push(b'\n');

    write_private_file(path, &data).map_err(SecurityError::Fs)
}

fn save_new_session(sf: &SessionsFile) -> Result<(), SecurityError> {
    let path = sessions_path();
    write_sessions(&path, sf)?;
    cache_sessions(path, sf, false);

    Ok(())
}

fn save_revocation(sf: &SessionsFile) -> Result<(), SecurityError> {
    let path = sessions_path();
    let saved = write_sessions(&path, sf);
    cache_sessions(path, sf, saved.is_err());

    saved
}

fn report_unsaved_revocation(saved: Result<(), SecurityError>) -> Result<(), SecurityError> {
    if let Err(err) = &saved {
        SECURITY_LOG.error(
            "cannot save the sessions, a closed session can come back after a restart",
            kv![
                "path" => sessions_path(),
                "err" => log::display(err),
                "hint" => "stop the server and delete sessions.json before the next start, all sessions will end",
            ],
        );
    }

    saved
}

pub fn create_session(
    username: &[u8],
    role: Role,
    ttl: Duration,
) -> Result<Session, SecurityError> {
    let Some(user) = stored_user(username) else {
        return Err(SecurityError::UserNotFoundWrapped(username.to_vec()));
    };

    let _guard = SESSIONS_MU.lock();

    add_session(username, role, &user.password, ttl, "")
}

pub fn create_verified_session(
    verified: &BasicHashedUser,
    ttl: Duration,
) -> Result<Option<Session>, SecurityError> {
    add_verified_session(verified, ttl, "")
}

pub fn create_session_token(verified: &BasicHashedUser) -> Result<Option<Session>, SecurityError> {
    add_verified_session(verified, SESSION_TOKEN_TTL, SESSION_TOKEN_PREFIX)
}

fn add_verified_session(
    verified: &BasicHashedUser,
    ttl: Duration,
    prefix: &str,
) -> Result<Option<Session>, SecurityError> {
    let _guard = SESSIONS_MU.lock();

    let read = catch_unwind(AssertUnwindSafe(|| stored_user(&verified.username)));
    let Ok(Some(current)) = read else {
        return Ok(None);
    };
    if current.password != verified.password
        || (verified.role.is_admin() && !current.role.is_admin())
    {
        return Ok(None);
    }

    add_session(
        &verified.username,
        current.role,
        &verified.password,
        ttl,
        prefix,
    )
    .map(Some)
}

fn add_session(
    username: &[u8],
    role: Role,
    password_hash: &str,
    ttl: Duration,
    prefix: &str,
) -> Result<Session, SecurityError> {
    let mut sf = copy_sessions(&load_sessions()?.file);

    let now = unix_now();
    let mut active: Vec<Session> = sf
        .sessions
        .take()
        .unwrap_or_default()
        .into_iter()
        .filter(|s| is_active(s, now))
        .collect();

    let id = format!("{prefix}{}", generate_session_id()?);

    let session = Session {
        token_hash: hash_session_id(id.as_bytes()),
        id,
        username: ByteString::from(username),
        role,
        credentials: credentials_fingerprint(password_hash.as_bytes()),
        expires_at: now + i64::try_from(ttl.as_secs()).unwrap_or(i64::MAX),
    };

    active.push(session.clone());
    sf.sessions = Some(active);

    save_new_session(&sf)?;

    Ok(session)
}

pub fn get_session(id: &[u8]) -> Result<Option<Session>, SecurityError> {
    if id.is_empty() {
        return Ok(None);
    }

    let entry = cached_sessions()?;

    let hash = hash_session_id(id);
    let Some(&i) = entry.by_hash.get(&hash) else {
        return Ok(None);
    };

    let Some(s) = entry.file.sessions.as_ref().and_then(|list| list.get(i)) else {
        return Ok(None);
    };
    if s.expires_at <= unix_now()
        || subtle::constant_time_compare(s.token_hash.as_bytes(), hash.as_bytes()) != 1
    {
        return Ok(None);
    }

    let mut found = s.clone();
    let Some(user) = stored_user(found.username.as_bytes()) else {
        return Ok(None);
    };
    if found.role != user.role
        || subtle::constant_time_compare(
            found.credentials.as_bytes(),
            credentials_fingerprint(user.password.as_bytes()).as_bytes(),
        ) != 1
    {
        return Ok(None);
    }

    found.id = text(id);

    Ok(Some(found))
}

pub fn protect_sessions_file() {
    let _ = fs::set_permissions(sessions_path(), Permissions::from_mode(0o600));
}

pub fn delete_all_sessions() -> Result<(), SecurityError> {
    let _guard = SESSIONS_MU.lock();

    let path = sessions_path();
    let removed = remove_private_file(&path).map_err(SecurityError::Fs);
    cache_sessions(path, &SessionsFile::default(), removed.is_err());

    report_unsaved_revocation(removed)
}

pub fn delete_session(id: &[u8]) -> Result<(), SecurityError> {
    let _guard = SESSIONS_MU.lock();

    let removed = close_session(id);
    if removed.is_err() {
        REVOKED_SESSIONS.lock().insert(hash_session_id(id));
    }

    report_unsaved_revocation(removed)
}

fn close_session(id: &[u8]) -> Result<(), SecurityError> {
    let mut sf = copy_sessions(&load_sessions()?.file);

    let hash = hash_session_id(id);
    let now = unix_now();
    let updated: Vec<Session> = sf
        .sessions
        .take()
        .unwrap_or_default()
        .into_iter()
        .filter(|s| s.token_hash != hash && is_active(s, now))
        .collect();

    sf.sessions = if updated.is_empty() {
        None
    } else {
        Some(updated)
    };

    save_revocation(&sf)
}

pub fn delete_user_sessions(username: &[u8]) -> Result<(), SecurityError> {
    delete_user_sessions_except(username, b"", "")
}

pub(crate) fn delete_user_sessions_except(
    username: &[u8],
    kept_session_id: &[u8],
    credentials: &str,
) -> Result<(), SecurityError> {
    let _guard = SESSIONS_MU.lock();

    report_unsaved_revocation(close_user_sessions(username, kept_session_id, credentials))
}

fn close_user_sessions(
    username: &[u8],
    kept_session_id: &[u8],
    credentials: &str,
) -> Result<(), SecurityError> {
    let entry = load_sessions()?;
    let mut sf = copy_sessions(&entry.file);

    let kept_hash = if kept_session_id.is_empty() {
        String::new()
    } else {
        hash_session_id(kept_session_id)
    };

    let mut changed = false;
    let mut updated = Vec::new();
    for mut s in sf.sessions.take().unwrap_or_default() {
        if s.username.as_bytes() != username {
            updated.push(s);
            continue;
        }

        if !kept_hash.is_empty() && s.token_hash == kept_hash {
            s.credentials = credentials.to_string();
            updated.push(s);
            changed = true;
            continue;
        }

        changed = true;
    }

    if !changed && !entry.unsaved {
        return Ok(());
    }

    sf.sessions = Some(updated);

    let saved = save_revocation(&sf);
    if changed {
        return saved;
    }

    let _ = report_unsaved_revocation(saved);

    Ok(())
}

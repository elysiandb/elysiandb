use std::fmt;
use std::fs::{OpenOptions, Permissions};
use std::io::{self, Seek, SeekFrom};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::{Arc, OnceLock};

use crate::acl::delete_user_acls_in;
use crate::api;
use crate::api::storage::{
    EntityExists, InvalidDocument, create_entity_checked, delete_entity_checked, edit_entity,
    entity_ids, log_write_error,
};
use crate::ariane::{Tx, Unreadable};
use crate::crypto::{bcrypt, rand, sha256};
use crate::durable::{self, Fs, FsError};
use crate::engine::{self, ByteFields, StoredDocument};
use crate::gocompat::base64::STD_ENCODING;
use crate::gocompat::errors::BoxError;
use crate::gocompat::fmt::{ScanError, fscanf_word};
use crate::gocompat::json::{
    self, Decode, DecodeState, Encode, EncodeState, Expected, Kind, Map, Value,
};
use crate::gocompat::{unicode, utf8};
use crate::httpd::{HEADER_AUTHORIZATION, RequestCtx};
use crate::kv;
use crate::log::{self, Logger};
use crate::query::Sort;
use crate::schema::ValidationError;
use crate::storage;
use crate::sync::RwLock;

use super::admin_account::{AdminAccount, admin_account, check_admin_account};
use super::authentication::{basic_authentication_is_enabled, user_authentication_is_enabled};
use super::login::authenticate_user_from;
use super::login_source::login_source_from_request;
use super::session::{
    credentials_fingerprint, delete_user_sessions, delete_user_sessions_except, get_session,
};
use super::{config, text};

pub const KEY_FILENAME: &str = "users.key";
pub const SESSIONS_FILENAME: &str = "sessions.json";
pub const USER_ENTITY: &str = "_elysiandb_core_user";
pub const DEFAULT_ADMIN_USERNAME: &str = "admin";
pub const DEFAULT_ADMIN_PASSWORD: &str = "admin";
pub const ADMIN_PASSWORD_ENV_VAR: &str = "ELYSIANDB_ADMIN_PASSWORD";
pub const MIN_PASSWORD_LENGTH: usize = 8;
pub const MAX_USERNAME_LENGTH: usize = 128;
pub const ROLE_ADMIN: &str = "admin";
pub const ROLE_USER: &str = "user";

const DUMMY_PASSWORD: &[u8] = b"elysiandb-dummy-password";
const SECURITY_LOG: Logger = log::for_component("security");

#[derive(Debug)]
pub enum SecurityError {
    UserNotFoundWrapped(Vec<u8>),
    UserNotFound(Vec<u8>),
    InvalidRole,
    DefaultAdminProtected,
    LastAdmin,
    UserAlreadyExists,
    SessionEnded,
    AccountNotRead,
    AmbiguousName(Vec<u8>),
    InvalidUsername,
    PasswordTooShort,
    AdminMissing { others: usize },
    AdminNotWritten(Option<String>),
    AdminDamaged(String),
    AdminUnreadable(String),
    AdminNotChanged(String),
    AdminKeyMissing(String),
    InvalidUserData(&'static str),
    Validation(String),
    KeyGeneration(io::Error),
    NoKeyFound(String),
    Random(io::Error),
    Hash(bcrypt::Error),
    Fs(FsError),
    Json(json::Error),
    Storage(String),
}

impl SecurityError {
    pub fn is_user_not_found(&self) -> bool {
        matches!(self, SecurityError::UserNotFoundWrapped(_))
    }

    pub fn message(&self) -> Vec<u8> {
        match self {
            SecurityError::UserNotFoundWrapped(name) | SecurityError::UserNotFound(name) => {
                let mut out = b"user '".to_vec();
                out.extend_from_slice(name);
                out.extend_from_slice(b"' not found");
                out
            }
            SecurityError::AmbiguousName(name) => {
                let mut out = b"an account is named exactly \"".to_vec();
                out.extend_from_slice(name);
                out.extend_from_slice(b"\": write % as %25 in the path to select it");
                out
            }
            other => other.to_string().into_bytes(),
        }
    }
}

impl fmt::Display for SecurityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SecurityError::UserNotFoundWrapped(name) | SecurityError::UserNotFound(name) => {
                write!(f, "user '{}' not found", text(name))
            }
            SecurityError::InvalidRole => f.write_str("invalid role: expected 'admin' or 'user'"),
            SecurityError::DefaultAdminProtected => {
                f.write_str("the default admin user cannot be deleted")
            }
            SecurityError::LastAdmin => f.write_str("at least one admin user must remain"),
            SecurityError::UserAlreadyExists => f.write_str("user already exists"),
            SecurityError::SessionEnded => f.write_str("the session has ended"),
            SecurityError::AccountNotRead => {
                f.write_str("the account could not be read: nothing was deleted, check the disk and try again, or restore a backup")
            }
            SecurityError::AmbiguousName(name) => write!(
                f,
                "an account is named exactly \"{}\": write % as %25 in the path to select it",
                text(name)
            ),
            SecurityError::InvalidUsername => f.write_str(
                "invalid username: 1 to 128 characters, without spaces, control characters or '/'",
            ),
            SecurityError::AdminMissing { others: 0 } => {
                f.write_str("the admin account is empty and there is no other account")
            }
            SecurityError::AdminMissing { .. } => {
                f.write_str("the admin account is missing but other accounts exist")
            }
            SecurityError::AdminNotWritten(None) => {
                f.write_str("the admin account could not be written")
            }
            SecurityError::AdminNotWritten(Some(cause)) => f.write_str(cause),
            SecurityError::AdminDamaged(cause) => {
                write!(f, "the admin account is damaged: {cause}")
            }
            SecurityError::AdminUnreadable(cause) => {
                write!(f, "cannot read the accounts: {cause}")
            }
            SecurityError::AdminNotChanged(cause) => write!(
                f,
                "cannot read the accounts, admin was not changed: {cause}. Copy the data folder, check its disk and its permissions and try again. If it still fails, restore a backup with `elysiandb restore <file>`"
            ),
            SecurityError::AdminKeyMissing(path) => write!(
                f,
                "{path} is missing or empty, the admin account was not changed: restore a backup with `elysiandb restore <file>`"
            ),
            SecurityError::PasswordTooShort => write!(
                f,
                "password must be at least {MIN_PASSWORD_LENGTH} characters long"
            ),
            SecurityError::InvalidUserData(field) => write!(f, "invalid {field} in user data"),
            SecurityError::Validation(text) => f.write_str(text),
            SecurityError::KeyGeneration(e) => write!(f, "failed to generate key: {e}"),
            SecurityError::NoKeyFound(path) => write!(f, "read {path}: no key found"),
            SecurityError::Random(e) => write!(f, "cannot read random bytes: {e}"),
            SecurityError::Hash(e) => e.fmt(f),
            SecurityError::Fs(e) => e.fmt(f),
            SecurityError::Json(e) => e.fmt(f),
            SecurityError::Storage(text) => f.write_str(text),
        }
    }
}

impl std::error::Error for SecurityError {}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Role(pub String);

impl Role {
    pub fn new(role: impl Into<String>) -> Role {
        Role(role.into())
    }

    pub fn admin() -> Role {
        Role(ROLE_ADMIN.to_string())
    }

    pub fn user() -> Role {
        Role(ROLE_USER.to_string())
    }

    pub fn is_admin(&self) -> bool {
        self.0 == ROLE_ADMIN
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Decode for Role {
    const EXPECTED: Expected = Expected::String;

    fn decode(&mut self, d: &mut DecodeState<'_>) -> Result<(), json::Error> {
        self.0.decode(d)
    }
}

impl Encode for Role {
    fn encode(&self, e: &mut EncodeState) -> Result<(), json::Error> {
        self.0.encode(e)
    }

    fn is_empty_value(&self) -> bool {
        self.0.is_empty()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ByteString(pub Vec<u8>);

impl ByteString {
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.0
    }
}

impl From<&[u8]> for ByteString {
    fn from(b: &[u8]) -> ByteString {
        ByteString(b.to_vec())
    }
}

impl From<&str> for ByteString {
    fn from(s: &str) -> ByteString {
        ByteString(s.as_bytes().to_vec())
    }
}

impl Decode for ByteString {
    const EXPECTED: Expected = Expected::String;

    fn decode(&mut self, d: &mut DecodeState<'_>) -> Result<(), json::Error> {
        if d.peek() == Kind::Null {
            d.skip();
            return Ok(());
        }
        let mut text = String::new();
        text.decode(d)?;
        self.0 = text.into_bytes();
        Ok(())
    }
}

impl Encode for ByteString {
    fn encode(&self, e: &mut EncodeState) -> Result<(), json::Error> {
        e.write_string(&self.0);
        Ok(())
    }

    fn is_empty_value(&self) -> bool {
        self.0.is_empty()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BasicUser {
    pub username: Vec<u8>,
    pub password: Vec<u8>,
    pub role: Role,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BasicHashedUser {
    pub username: Vec<u8>,
    pub password: String,
    pub role: Role,
}

fn digest(password: &[u8], key: &[u8]) -> [u8; 32] {
    let mut input = Vec::with_capacity(password.len() + key.len());
    input.extend_from_slice(password);
    input.extend_from_slice(key);
    sha256::sum256(&input)
}

pub(super) fn hash_password(password: &[u8], key: &[u8]) -> Result<String, SecurityError> {
    let hashed = bcrypt::generate_from_password(&digest(password, key), bcrypt::DEFAULT_COST)
        .map_err(SecurityError::Hash)?;
    Ok(String::from_utf8_lossy(&hashed).into_owned())
}

impl BasicUser {
    pub fn to_hased_user(&self) -> Result<BasicHashedUser, SecurityError> {
        let key = create_key_file_or_get_key()?;
        let password = hash_password(&self.password, &key)?;

        let role = if self.role.0.is_empty() {
            Role::user()
        } else {
            self.role.clone()
        };

        Ok(BasicHashedUser {
            username: self.username.clone(),
            password,
            role,
        })
    }
}

fn string_of<'a>(data: &'a Map, key: &str) -> Option<&'a str> {
    match data.get(key) {
        Some(Value::String(s)) => Some(s),
        _ => None,
    }
}

impl BasicHashedUser {
    pub fn to_data_map(&self) -> Map {
        let mut m = Map::new();
        m.insert("id".to_string(), Value::String(text(&self.username)));
        m.insert("username".to_string(), Value::String(text(&self.username)));
        m.insert("password".to_string(), Value::String(self.password.clone()));
        m.insert("role".to_string(), Value::String(self.role.0.clone()));
        m
    }

    pub fn from_data_map(data: &Map) -> Result<BasicHashedUser, SecurityError> {
        let Some(username) = string_of(data, "username") else {
            return Err(SecurityError::InvalidUserData("username"));
        };
        let Some(password) = string_of(data, "password") else {
            return Err(SecurityError::InvalidUserData("password"));
        };
        let Some(role) = string_of(data, "role") else {
            return Err(SecurityError::InvalidUserData("role"));
        };

        Ok(BasicHashedUser {
            username: username.as_bytes().to_vec(),
            password: password.to_string(),
            role: Role::new(role),
        })
    }

    pub fn save(&self) -> Result<(), SecurityError> {
        let fields = account_fields(&self.username);
        let errors =
            engine::write_entity_bytes(USER_ENTITY.as_bytes(), &mut self.to_data_map(), &fields);
        if errors.is_empty() {
            return Ok(());
        }

        Err(validation_error(&errors))
    }
}

fn account_fields(username: &[u8]) -> ByteFields {
    ByteFields::id(username).with("username", username)
}

fn validation_error(errors: &[ValidationError]) -> SecurityError {
    let mut result = String::new();
    for (i, e) in errors.iter().enumerate() {
        result.push_str(&format!("Error {i}: {}\n", e.to_error()));
    }

    SecurityError::Validation(result)
}

fn finish_account_write(op: &str, written: Result<(), BoxError>) -> Result<(), SecurityError> {
    let Err(err) = written else {
        return Ok(());
    };
    let err = match err.downcast::<SecurityError>() {
        Ok(refusal) => return Err(*refusal),
        Err(err) => err,
    };
    if err.is::<EntityExists>() {
        return Err(SecurityError::UserAlreadyExists);
    }
    if let Some(InvalidDocument(errors)) = err.downcast_ref() {
        return Err(validation_error(errors));
    }

    let cause = err.to_string();
    log_write_error(op, USER_ENTITY.as_bytes(), Err(err));

    Err(SecurityError::Storage(cause))
}

fn report_unsaved_sessions(username: &[u8], removed: Result<(), SecurityError>) {
    let Err(err) = removed else {
        return;
    };

    SECURITY_LOG.error(
        "the sessions of an account could not be removed from the sessions file: an old session can only work with the current password and role of the account",
        kv!["user" => username, "err" => log::display(&err)],
    );
}

pub fn init_admin_user_if_not_exists() -> Result<(), SecurityError> {
    if admin_account()? == AdminAccount::Readable {
        return Ok(());
    }

    let stored = check_admin_account()?;
    if stored == AdminAccount::Readable {
        return Ok(());
    }

    let mut password = std::env::var_os(ADMIN_PASSWORD_ENV_VAR)
        .map(|v| v.as_bytes().to_vec())
        .unwrap_or_default();
    let accounts = engine::count_entities(USER_ENTITY.as_bytes());
    let others = accounts
        - usize::from(engine::entity_exists(
            USER_ENTITY.as_bytes(),
            DEFAULT_ADMIN_USERNAME.as_bytes(),
        ));
    if accounts > 0
        && !((basic_authentication_is_enabled() || user_authentication_is_enabled())
            && validate_password(&password).is_ok())
    {
        return Err(SecurityError::AdminMissing { others });
    }
    if password.is_empty() {
        password = DEFAULT_ADMIN_PASSWORD.as_bytes().to_vec();
    }

    let refused = storage::refused_writes();
    let account = BasicUser {
        username: DEFAULT_ADMIN_USERNAME.as_bytes().to_vec(),
        password,
        role: Role::admin(),
    };
    let created = if stored == AdminAccount::Null {
        replace_null_admin(&account)
    } else {
        create_basic_user(&account)
    };
    if accounts == 0 {
        return created;
    }
    match created {
        Ok(()) => {}
        Err(SecurityError::Storage(_)) => return Err(SecurityError::AdminNotWritten(None)),
        Err(err) => return Err(SecurityError::AdminNotWritten(Some(err.to_string()))),
    }
    if storage::engine().is_none_or(|e| e.flush_log().is_err())
        || storage::refused_writes() != refused
        || engine::read_entity_by_id(USER_ENTITY.as_bytes(), DEFAULT_ADMIN_USERNAME.as_bytes())
            .is_none()
    {
        return Err(SecurityError::AdminNotWritten(None));
    }

    log::warn(
        "the admin account was missing, it is created again",
        kv![
            "component" => "security",
            "user" => DEFAULT_ADMIN_USERNAME,
            "accounts" => others,
            "hint" => "its password is the one in ELYSIANDB_ADMIN_PASSWORD, remove the variable now",
        ],
    );

    Ok(())
}

fn replace_null_admin(account: &BasicUser) -> Result<(), SecurityError> {
    init_basic_users_storage()?;

    account.to_hased_user()?.save()
}

fn required_string() -> Value {
    let mut m = Map::new();
    m.insert("type".to_string(), Value::String("string".to_string()));
    m.insert("required".to_string(), Value::Bool(true));
    Value::Object(m)
}

pub fn user_entity_schema() -> Map {
    let mut m = Map::new();
    for field in ["id", "username", "password", "role"] {
        m.insert(field.to_string(), required_string());
    }
    m
}

pub fn init_basic_users_storage() -> Result<(), SecurityError> {
    if engine::entity_type_exists(USER_ENTITY.as_bytes()) {
        return Ok(());
    }

    engine::create_entity_type(USER_ENTITY.as_bytes())
        .map_err(|e| SecurityError::Storage(e.to_string()))?;

    engine::update_entity_schema(USER_ENTITY.as_bytes(), &user_entity_schema());

    Ok(())
}

pub fn get_basic_user_by_username(username: &[u8]) -> Result<Map, SecurityError> {
    init_basic_users_storage()?;

    let Some(mut u) = engine::read_entity_by_id(USER_ENTITY.as_bytes(), username) else {
        return Err(SecurityError::UserNotFound(username.to_vec()));
    };

    u.remove("password");

    Ok(u)
}

pub fn list_basic_users() -> Result<Vec<Map>, SecurityError> {
    init_basic_users_storage()?;

    let mut result = Vec::new();
    let mut unreadable = false;
    if let Some(engine) = storage::engine() {
        engine
            .snapshot(USER_ENTITY.as_bytes())
            .ascend(0, |doc| match api::stored_bytes(&doc) {
                Ok(_) => {
                    if let Ok(Some(mut user)) = api::decode_stored(&doc) {
                        user.remove("password");
                        result.push(user);
                    }
                    true
                }
                Err(_) => {
                    unreadable = true;
                    false
                }
            });
    }
    if unreadable {
        return Err(SecurityError::Storage(
            "Error processing request".to_string(),
        ));
    }
    api::sort_entities(
        &mut result,
        &[Sort {
            field: b"username".to_vec(),
            ascending: true,
        }],
    );

    Ok(result)
}

pub fn validate_username(username: &[u8]) -> Result<(), SecurityError> {
    if username.is_empty()
        || username.len() > MAX_USERNAME_LENGTH
        || username == b"."
        || username == b".."
    {
        return Err(SecurityError::InvalidUsername);
    }

    let mut i = 0;
    while i < username.len() {
        let (r, width) = utf8::decode_rune(&username[i..]);
        i += width;
        if r == '/' as utf8::Rune || unicode::is_space(r) || unicode::is_control(r) {
            return Err(SecurityError::InvalidUsername);
        }
    }

    Ok(())
}

pub fn decoded_account_name(received: &[u8]) -> Option<Vec<u8>> {
    let mut name = Vec::with_capacity(received.len());
    let mut rest = received;
    while let Some((&byte, tail)) = rest.split_first() {
        if byte != b'%' {
            name.push(byte);
            rest = tail;
            continue;
        }
        let [high, low, tail @ ..] = tail else {
            return None;
        };
        name.push(hex_value(*high)? << 4 | hex_value(*low)?);
        rest = tail;
    }

    let selects_another_name =
        name != received && std::str::from_utf8(&name).is_ok() && validate_username(&name).is_ok();

    selects_another_name.then_some(name)
}

fn hex_value(digit: u8) -> Option<u8> {
    char::from(digit)
        .to_digit(16)
        .and_then(|value| u8::try_from(value).ok())
}

pub(crate) fn keep_unclaimed(
    tx: &mut Tx<'_>,
    unclaimed: Option<&[u8]>,
) -> Result<(), SecurityError> {
    let Some(name) = unclaimed else {
        return Ok(());
    };

    tx.exists(USER_ENTITY.as_bytes(), name);
    if engine::entity_exists(USER_ENTITY.as_bytes(), name) {
        return Err(SecurityError::AmbiguousName(name.to_vec()));
    }

    Ok(())
}

pub fn validate_password(password: &[u8]) -> Result<(), SecurityError> {
    if utf8::rune_count(password) < MIN_PASSWORD_LENGTH {
        return Err(SecurityError::PasswordTooShort);
    }

    Ok(())
}

pub fn basic_user_exists(username: &[u8]) -> bool {
    engine::entity_exists(USER_ENTITY.as_bytes(), username)
}

pub fn create_basic_user(user: &BasicUser) -> Result<(), SecurityError> {
    init_basic_users_storage()?;

    let hashed_user = user.to_hased_user()?;

    finish_account_write(
        "write",
        create_entity_checked(
            USER_ENTITY.as_bytes(),
            &hashed_user.username,
            &hashed_user.to_data_map(),
            &account_fields(&hashed_user.username),
            |tx| remove_rights(tx, &hashed_user.username),
        ),
    )
}

pub fn change_user_password(username: &[u8], new_password: &[u8]) -> Result<(), SecurityError> {
    change_password(username, new_password, b"", None)
}

pub fn change_user_password_keeping_session(
    username: &[u8],
    new_password: &[u8],
    session_id: &[u8],
) -> Result<(), SecurityError> {
    change_password(username, new_password, session_id, None)
}

pub fn change_selected_user_password(
    username: &[u8],
    new_password: &[u8],
    session_id: &[u8],
    unclaimed: Option<&[u8]>,
) -> Result<(), SecurityError> {
    change_password(username, new_password, session_id, unclaimed)
}

fn change_password(
    username: &[u8],
    new_password: &[u8],
    kept_session_id: &[u8],
    unclaimed: Option<&[u8]>,
) -> Result<(), SecurityError> {
    match engine::read_stored_document(USER_ENTITY.as_bytes(), username) {
        StoredDocument::Absent | StoredDocument::Null => {
            return Err(SecurityError::UserNotFound(username.to_vec()));
        }
        StoredDocument::Readable(data) => {
            BasicHashedUser::from_data_map(&data)?;
        }
        StoredDocument::Damaged(_) | StoredDocument::ReadFailed(_) => {}
    }

    let session_credentials = if kept_session_id.is_empty() {
        None
    } else {
        let session = get_session(kept_session_id)?.ok_or(SecurityError::SessionEnded)?;
        Some(session.credentials)
    };

    let key = create_key_file_or_get_key()?;

    let password = hash_password(new_password, &key)?;

    let written = edit_entity(USER_ENTITY.as_bytes(), username, |tx, current| {
        keep_unclaimed(tx, unclaimed)?;
        let Some(mut data) = current else {
            return Err(Box::new(SecurityError::UserNotFound(username.to_vec())));
        };
        let user = BasicHashedUser::from_data_map(&data)?;
        if session_credentials.as_ref().is_some_and(|credentials| {
            *credentials != credentials_fingerprint(user.password.as_bytes())
        }) {
            return Err(Box::new(SecurityError::SessionEnded));
        }

        data.insert("password".to_string(), Value::String(password.clone()));

        Ok((data, account_fields(&user.username)))
    });
    finish_account_write("write", written)?;

    let removed = delete_user_sessions_except(
        username,
        kept_session_id,
        &credentials_fingerprint(password.as_bytes()),
    );
    report_unsaved_sessions(username, removed);

    Ok(())
}

pub fn change_user_role(username: &[u8], new_role: &[u8]) -> Result<(), SecurityError> {
    change_selected_user_role(username, new_role, None)
}

pub fn change_selected_user_role(
    username: &[u8],
    new_role: &[u8],
    unclaimed: Option<&[u8]>,
) -> Result<(), SecurityError> {
    let mut role_changed = false;
    let written = edit_entity(USER_ENTITY.as_bytes(), username, |tx, current| {
        keep_unclaimed(tx, unclaimed)?;
        let Some(mut data) = current else {
            return Err(Box::new(SecurityError::UserNotFoundWrapped(
                username.to_vec(),
            )));
        };

        if new_role != ROLE_ADMIN.as_bytes() && new_role != ROLE_USER.as_bytes() {
            return Err(Box::new(SecurityError::InvalidRole));
        }

        let user = BasicHashedUser::from_data_map(&data)?;

        if new_role != ROLE_ADMIN.as_bytes()
            && user.role.is_admin()
            && !another_admin_remains(tx, username)?
        {
            return Err(Box::new(SecurityError::LastAdmin));
        }

        role_changed = user.role.0.as_bytes() != new_role;
        data.insert("role".to_string(), Value::String(text(new_role)));

        Ok((data, account_fields(&user.username)))
    });
    finish_account_write("write", written)?;

    if role_changed {
        report_unsaved_sessions(username, delete_user_sessions(username));
    }

    Ok(())
}

pub fn delete_basic_user(username: &[u8]) -> Result<(), SecurityError> {
    delete_selected_user(username, None).map(drop)
}

pub fn delete_selected_user(
    username: &[u8],
    unclaimed: Option<&[u8]>,
) -> Result<bool, SecurityError> {
    if username == DEFAULT_ADMIN_USERNAME.as_bytes() {
        return Err(SecurityError::DefaultAdminProtected);
    }

    let mut held = false;
    let written = delete_entity_checked(USER_ENTITY.as_bytes(), username, |tx| {
        keep_unclaimed(tx, unclaimed)?;
        let content = tx.try_read(USER_ENTITY.as_bytes(), username);
        held = engine::entity_exists(USER_ENTITY.as_bytes(), username);
        let may_be_admin = match content {
            Ok(Some(data)) => {
                BasicHashedUser::from_data_map(&data).is_ok_and(|user| user.role.is_admin())
            }
            Ok(None) => held,
            Err(err) => match err.downcast_ref::<Unreadable>() {
                Some(unreadable) if unreadable.is_damaged() => held,
                Some(_) => return Err(Box::new(SecurityError::AccountNotRead)),
                None => return Err(err),
            },
        };
        if may_be_admin && !another_admin_remains(tx, username)? {
            return Err(Box::new(SecurityError::LastAdmin));
        }

        remove_rights(tx, username).map_err(|_| SecurityError::AccountNotRead.into())
    });
    finish_account_write("delete", written)?;

    report_unsaved_sessions(username, delete_user_sessions(username));

    Ok(held)
}

fn remove_rights(tx: &mut Tx<'_>, username: &[u8]) -> Result<(), BoxError> {
    if delete_user_acls_in(tx, username) {
        Ok(())
    } else {
        Err(Box::new(SecurityError::InvalidUserData("access rights")))
    }
}

fn another_admin_remains(tx: &mut Tx<'_>, username: &[u8]) -> Result<bool, BoxError> {
    for id in entity_ids(USER_ENTITY.as_bytes()) {
        if id == username {
            continue;
        }
        let data = match tx.try_read(USER_ENTITY.as_bytes(), &id) {
            Ok(data) => data,
            Err(err) if err.is::<Unreadable>() => None,
            Err(err) => return Err(err),
        };
        if data
            .and_then(|data| BasicHashedUser::from_data_map(&data).ok())
            .is_some_and(|user| user.role.is_admin())
        {
            return Ok(true);
        }
    }

    Ok(false)
}

pub(crate) fn hex_string(b: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(b.len() * 2);
    for &x in b {
        out.push(DIGITS[usize::from(x >> 4)] as char);
        out.push(DIGITS[usize::from(x & 0x0f)] as char);
    }
    out
}

pub fn generate_key() -> Result<String, SecurityError> {
    let mut b = vec![0u8; 512];
    rand::os_random(&mut b).map_err(SecurityError::KeyGeneration)?;

    Ok(hex_string(&b))
}

fn key_path() -> String {
    format!("{}/{}", config().store.folder, KEY_FILENAME)
}

pub fn create_key_file_or_get_key() -> Result<Vec<u8>, SecurityError> {
    let cfg = config();
    let path = key_path();
    let fs_error = |op: &'static str, e: io::Error| SecurityError::Fs(FsError::new(op, &path, e));

    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)
        .map_err(|e| fs_error("open", e))?;

    let _ = file.set_permissions(Permissions::from_mode(0o600));

    let size = file.metadata().map_err(|e| fs_error("stat", e))?.len();

    if size == 0 {
        let key = generate_key()?;

        file.write_all_at(key.as_bytes(), 0)
            .map_err(|e| fs_error("write", e))?;

        file.sync_all().map_err(|e| fs_error("sync", e))?;

        let _ = durable::OS.sync_dir(Path::new(&cfg.store.folder));

        return Ok(key.into_bytes());
    }

    file.seek(SeekFrom::Start(0))
        .map_err(|e| fs_error("read", e))?;

    let (key, result) = fscanf_word(&mut file);
    match result {
        Ok(()) => Ok(key),
        Err(ScanError::Io(e)) => Err(fs_error("read", e)),
        Err(_) => Err(SecurityError::NoKeyFound(path.clone())),
    }
}

pub fn write_key(key: &[u8]) -> Result<(), SecurityError> {
    let cfg = config();
    let path = key_path();

    durable::OS
        .mkdir_all(Path::new(&cfg.store.folder), 0o755)
        .map_err(SecurityError::Fs)?;

    durable::write_file_atomic(&durable::OS, Path::new(&path), |w| w.write(key))
        .map_err(SecurityError::Fs)
}

static DUMMY_PASSWORD_HASH: OnceLock<Vec<u8>> = OnceLock::new();

fn spend_password_check(password: &[u8]) {
    let dummy = DUMMY_PASSWORD_HASH.get_or_init(|| {
        bcrypt::generate_from_password(DUMMY_PASSWORD, bcrypt::DEFAULT_COST).unwrap_or_default()
    });

    let sum = sha256::sum256(password);
    let _ = bcrypt::compare_hash_and_password(dummy, &sum);
}

pub fn authenticate_user(username: &[u8], password: &[u8]) -> Option<BasicHashedUser> {
    let Some(u) = engine::read_entity_by_id(USER_ENTITY.as_bytes(), username) else {
        spend_password_check(password);
        return None;
    };

    let Ok(user) = BasicHashedUser::from_data_map(&u) else {
        spend_password_check(password);
        return None;
    };

    let key = create_key_file_or_get_key().ok()?;

    let sum = digest(password, &key);

    if bcrypt::compare_hash_and_password(user.password.as_bytes(), &sum).is_ok() {
        return Some(user);
    }

    None
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BasicHeader {
    NotBasic,
    Undecodable,
    Decoded {
        payload: Vec<u8>,
        credentials: Option<(Vec<u8>, Vec<u8>)>,
    },
}

impl BasicHeader {
    pub fn credentials(&self) -> Option<(&[u8], &[u8])> {
        match self {
            BasicHeader::Decoded {
                credentials: Some((username, password)),
                ..
            } => Some((username, password)),
            _ => None,
        }
    }
}

pub fn parse_basic_header(header: &[u8]) -> BasicHeader {
    let Some(encoded) = header.strip_prefix(b"Basic ") else {
        return BasicHeader::NotBasic;
    };

    let Ok(payload) = STD_ENCODING.decode_string(encoded) else {
        return BasicHeader::Undecodable;
    };

    let credentials = payload
        .iter()
        .position(|&b| b == b':')
        .map(|i| (payload[..i].to_vec(), payload[i + 1..].to_vec()));

    BasicHeader::Decoded {
        payload,
        credentials,
    }
}

pub type Check = Arc<dyn Fn(&RequestCtx) -> bool + Send + Sync>;

static CHECK_BASIC_AUTHENTICATION: RwLock<Option<Check>> = RwLock::new(None);

pub fn check_basic_authentication(ctx: &RequestCtx) -> bool {
    let replaced = CHECK_BASIC_AUTHENTICATION.read().clone();
    match replaced {
        Some(f) => f(ctx),
        None => default_check_basic_authentication(ctx),
    }
}

pub fn set_check_basic_authentication(f: Option<Check>) -> Option<Check> {
    std::mem::replace(&mut *CHECK_BASIC_AUTHENTICATION.write(), f)
}

fn default_check_basic_authentication(ctx: &RequestCtx) -> bool {
    let header = parse_basic_header(ctx.request.header.peek(HEADER_AUTHORIZATION));
    let Some((username, password)) = header.credentials() else {
        return false;
    };

    let (_, _, ok) = authenticate_user_from(username, password, login_source_from_request(ctx));

    ok
}

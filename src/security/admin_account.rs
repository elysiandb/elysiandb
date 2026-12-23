use std::path::Path;

use crate::engine::{self, StoredDocument};
use crate::kv;
use crate::log;
use crate::storage;

use super::basic_user::{
    BasicHashedUser, DEFAULT_ADMIN_USERNAME, KEY_FILENAME, Role, SecurityError, USER_ENTITY,
    change_user_password, create_key_file_or_get_key, hash_password,
};
use super::config;
use super::session::delete_user_sessions;

#[derive(Debug, PartialEq, Eq)]
pub enum AdminAccount {
    Absent,
    Null,
    Readable,
}

pub fn check_admin_account() -> Result<AdminAccount, SecurityError> {
    engine::read_document_pages(USER_ENTITY.as_bytes()).map_err(SecurityError::AdminUnreadable)?;

    admin_account()
}

pub fn admin_account() -> Result<AdminAccount, SecurityError> {
    let stored =
        engine::read_stored_document(USER_ENTITY.as_bytes(), DEFAULT_ADMIN_USERNAME.as_bytes());

    match stored {
        StoredDocument::Absent => Ok(AdminAccount::Absent),
        StoredDocument::Null => Ok(AdminAccount::Null),
        StoredDocument::Readable(data) => BasicHashedUser::from_data_map(&data)
            .map(|_| AdminAccount::Readable)
            .map_err(|err| SecurityError::AdminDamaged(err.to_string())),
        StoredDocument::Damaged(cause) => Err(SecurityError::AdminDamaged(cause)),
        StoredDocument::ReadFailed(cause) => Err(SecurityError::AdminUnreadable(cause)),
    }
}

pub fn change_password_offline(username: &[u8], password: &[u8]) -> Result<(), SecurityError> {
    if username != DEFAULT_ADMIN_USERNAME.as_bytes() {
        return change_user_password(username, password);
    }

    match check_admin_account() {
        Err(SecurityError::AdminDamaged(cause)) => write_admin_again(password, &cause),
        Err(SecurityError::AdminUnreadable(cause)) => Err(SecurityError::AdminNotChanged(cause)),
        Err(err) => Err(err),
        Ok(_) => change_user_password(username, password),
    }
}

fn stored_password() -> Option<String> {
    let data =
        engine::read_entity_by_id(USER_ENTITY.as_bytes(), DEFAULT_ADMIN_USERNAME.as_bytes())?;

    BasicHashedUser::from_data_map(&data)
        .ok()
        .map(|account| account.password)
}

fn existing_users_key() -> Result<Vec<u8>, SecurityError> {
    let path = format!("{}/{}", config().store.folder, KEY_FILENAME);
    if !std::fs::metadata(Path::new(&path)).is_ok_and(|m| m.len() > 0) {
        return Err(SecurityError::AdminKeyMissing(path));
    }

    create_key_file_or_get_key()
}

fn write_admin_again(password: &[u8], cause: &str) -> Result<(), SecurityError> {
    let account = BasicHashedUser {
        username: DEFAULT_ADMIN_USERNAME.as_bytes().to_vec(),
        password: hash_password(password, &existing_users_key()?)?,
        role: Role::admin(),
    };

    delete_user_sessions(&account.username)?;
    let refused = storage::refused_writes();
    account.save()?;
    if storage::engine().is_none_or(|e| e.flush_log().is_err())
        || storage::refused_writes() != refused
        || stored_password().as_deref() != Some(account.password.as_str())
    {
        return Err(SecurityError::AdminNotWritten(None));
    }

    log::warn(
        "the admin account was damaged, it is written again with the new password",
        kv![
            "component" => "security",
            "user" => DEFAULT_ADMIN_USERNAME,
            "err" => cause,
            "hint" => "its role is admin and its sessions are closed, keep the copy of the data folder until you have checked the other accounts",
        ],
    );

    Ok(())
}

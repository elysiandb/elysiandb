use std::fs::{File, Permissions};
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use crate::durable::{self, FsError, OpenFlags, filepath};
use crate::engine;
use crate::gocompat::fmt::fscanf_word;
use crate::kv;
use crate::log;
use crate::storage;

use super::basic_user::{KEY_FILENAME, SecurityError, USER_ENTITY, generate_key};
use super::config;

pub const COMPLETE_KEY_LENGTH: usize = 1024;

static UNUSABLE_KEY_THROTTLE: log::Throttle = log::Throttle::new(Duration::from_secs(60));

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyContent {
    Empty,
    Blank,
    NulByte,
    Key(Vec<u8>),
}

pub fn parse_users_key(data: &[u8]) -> Option<Vec<u8>> {
    let mut reader = data;
    match fscanf_word(&mut reader) {
        (word, Ok(())) => Some(word),
        _ => None,
    }
}

pub fn users_key_content(data: &[u8]) -> KeyContent {
    if data.is_empty() {
        return KeyContent::Empty;
    }
    if data.contains(&0) {
        return KeyContent::NulByte;
    }

    parse_users_key(data).map_or(KeyContent::Blank, KeyContent::Key)
}

fn key_length(data: &[u8]) -> usize {
    data.split(u8::is_ascii_whitespace)
        .find(|word| !word.is_empty())
        .map_or(0, <[u8]>::len)
}

pub fn users_key_path() -> String {
    format!("{}/{}", config().store.folder, KEY_FILENAME)
}

fn read_key_file(path: &str) -> io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    let metadata = file.metadata()?;
    if metadata.is_file() && metadata.permissions().mode() & 0o077 != 0 {
        let _ = file.set_permissions(Permissions::from_mode(0o600));
    }

    let mut data = Vec::new();
    file.read_to_end(&mut data)?;

    Ok(data)
}

fn load_key_data(path: &str) -> Result<Vec<u8>, SecurityError> {
    match read_key_file(path) {
        Ok(data) => Ok(data),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(SecurityError::KeyUnreadable(FsError::new("open", path, e))),
    }
}

pub fn users_key() -> Result<Vec<u8>, SecurityError> {
    let path = users_key_path();
    match users_key_content(&load_key_data(&path)?) {
        KeyContent::Key(key) => Ok(key),
        KeyContent::Empty => Err(SecurityError::KeyMissing(path)),
        KeyContent::Blank | KeyContent::NulByte => Err(SecurityError::NoKeyFound(path)),
    }
}

pub fn users_key_in_service() -> Result<Vec<u8>, SecurityError> {
    users_key().inspect_err(|err| {
        let (suppressed, allowed) = UNUSABLE_KEY_THROTTLE.allow("users key");
        if !allowed {
            return;
        }
        log::error(
            "cannot read the users key, passwords cannot be verified",
            &log::with_suppressed(
                kv![
                    "component" => "security",
                    "path" => users_key_path(),
                    "err" => log::display(err),
                ],
                suppressed,
            ),
        );
    })
}

pub fn report_short_users_key(key: &[u8]) {
    let length = key_length(key);
    if length >= COMPLETE_KEY_LENGTH {
        return;
    }

    log::error(
        "the users key is shorter than expected, some passwords may not be verified",
        kv![
            "component" => "security",
            "path" => users_key_path(),
            "length" => length,
            "hint" => "if logins fail, put users.key back from a copy of the data folder made after the last restore, or stop the server and run `elysiandb restore <file>`",
        ],
    );
}

fn account_count() -> Result<usize, SecurityError> {
    if storage::engine().is_none() {
        return Err(SecurityError::Storage(
            "the storage is not open".to_string(),
        ));
    }

    Ok(engine::count_entities(USER_ENTITY.as_bytes()))
}

pub fn check_users_key() -> Result<(), SecurityError> {
    if account_count()? == 0 {
        return Ok(());
    }

    report_short_users_key(&users_key()?);

    Ok(())
}

fn write_key_file(data: &[u8]) -> Result<(), FsError> {
    let files = durable::or(storage::hooks().fs);
    let path = users_key_path();
    match files.remove(Path::new(&format!("{path}.tmp"))) {
        Err(e) if !e.is_not_exist() => return Err(e),
        _ => {}
    }

    durable::write_file_atomic(&*files, Path::new(&path), |w| w.write(data))
}

fn sync_key_file() -> Result<(), FsError> {
    let files = durable::or(storage::hooks().fs);
    let path = users_key_path();
    let path = Path::new(&path);
    let file = files.open_file(path, OpenFlags::RDONLY, 0)?;
    let synced = file.sync();
    let closed = file.close();
    synced?;
    closed?;

    files.sync_dir(&filepath::dir(path))
}

pub fn prepare_first_users_key() -> Result<(), SecurityError> {
    if account_count()? > 0 {
        return Ok(());
    }

    let path = users_key_path();
    let data = load_key_data(&path)?;
    let incomplete = match users_key_content(&data) {
        KeyContent::Key(_) if key_length(&data) >= COMPLETE_KEY_LENGTH => {
            return sync_key_file().map_err(SecurityError::Fs);
        }
        KeyContent::Empty => false,
        _ => true,
    };

    if incomplete {
        log::warn(
            "the users key was incomplete and no account uses it, a new one is created",
            kv!["component" => "security", "path" => path],
        );
    }

    write_key_file(generate_key()?.as_bytes()).map_err(SecurityError::Fs)
}

pub fn write_key(key: &[u8]) -> Result<(), SecurityError> {
    durable::or(storage::hooks().fs)
        .mkdir_all(Path::new(&config().store.folder), 0o755)
        .map_err(SecurityError::Fs)?;

    write_key_file(key).map_err(SecurityError::Fs)?;
    report_short_users_key(key);

    Ok(())
}

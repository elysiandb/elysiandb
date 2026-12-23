use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::acl::{self, Acl};
use crate::api;
use crate::archive::gzip;
use crate::archive::tar::{self, TYPE_REG};
use crate::ariane::{self, decode_map, limited_document_refs};
use crate::boot;
use crate::cache;
use crate::configuration::Config;
use crate::crypto::sha256::{self, Digest};
use crate::durable::{self, Fs, FsError, filepath};
use crate::engine::{self, ByteFields};
use crate::globals;
use crate::gocompat::base64::STD_ENCODING;
use crate::gocompat::errors::{self, BoxError};
use crate::gocompat::filepath as gofilepath;
use crate::gocompat::json::{self, Decoder, Map, RawMessage, Subject, Value};
use crate::gocompat::strings;
use crate::gocompat::time::{RFC3339, Time};
use crate::hook;
use crate::json_struct;
use crate::kv;
use crate::log;
use crate::schema::SCHEMA_ENTITY;
use crate::security::{self, Role};
use crate::storage;
use crate::storage::restoring;
use crate::sync::{RwLock, RwLockReadGuard};
use crate::transaction;

use super::archive::{
    AdminMissingError, ArchiveError, BackupRefusedError, EntityManifest, FORMAT, FORMAT_VERSION,
    INCOMPLETE_FORMAT_VERSION, IncompleteRestoreError, KEY_PATH, KV_ENCODING_BASE64, KV_PATH,
    KvEntry, MANIFEST_PATH, Manifest, RestoreRunningError, SUPPORTED_FORMAT_VERSION,
    UnfinishedRestoreError, UnreadableMarkError, WritesRunningError, entity_path, hex,
    invalid_archive, json_text, quote, schema_path, text, value_text,
};
use super::create::{contains, create_temp, simple_document_id};

const MAX_MANIFEST_SIZE: u64 = 64 << 20;
const MAX_KEY_SIZE: u64 = 64 << 10;

json_struct! {
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct Report {
        pub entities: BTreeMap<Vec<u8>, i64> => "entities",
        pub schemas: i64 => "schemas",
        pub kv_keys: i64 => "kv_keys",
        pub expired_kv_keys: i64 => "kv_keys_expired",
        pub skipped: Vec<EntityManifest> => "skipped" [omitempty],
        pub no_access: Vec<(String, String)> => -,
    }
}

type TarStream<R> = tar::Reader<gzip::Reader<BufReader<R>>>;

struct ArchiveReader<R: Read> {
    tr: TarStream<R>,
}

static RUNNING: AtomicBool = AtomicBool::new(false);
static GATE: RwLock<()> = RwLock::new(());

pub(super) fn backup_pass() -> Result<RwLockReadGuard<'static, ()>, BoxError> {
    let pass = GATE.read();
    let running = restore_is_running();
    if !restore_mark()? {
        return Ok(pass);
    }

    Err(Box::new(if running {
        BackupRefusedError::RestoreRunning
    } else {
        BackupRefusedError::RestoreUnfinished
    }))
}

struct Running;

impl Running {
    fn claim() -> Result<Running, BoxError> {
        if RUNNING.swap(true, Ordering::SeqCst) {
            return Err(Box::new(RestoreRunningError));
        }

        Ok(Running)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        RUNNING.store(false, Ordering::SeqCst);
    }
}

pub fn restore_is_running() -> bool {
    RUNNING.load(Ordering::SeqCst)
}

pub fn restore<R: Read + Seek + Send>(mut src: R) -> Result<Report, BoxError> {
    let _running = Running::claim()?;
    let manifest = verify_restore(&mut src)?;
    if manifest.is_incomplete() {
        return Err(invalid_archive(format!(
            "the archive is incomplete, {}: restore it with `elysiandb restore` while ElysianDB is stopped",
            manifest.missing_summary()
        )));
    }

    src.seek(SeekFrom::Start(0))?;

    replace(src, &manifest)
}

pub fn verify<R: Read>(src: R) -> Result<Manifest, BoxError> {
    verify_archive(src, Limits::Ignored)
}

pub fn read_manifest<R: Read>(src: R) -> Result<Manifest, BoxError> {
    open_archive(src)?.read_manifest()
}

pub fn verify_restore<R: Read>(src: R) -> Result<Manifest, BoxError> {
    verify_archive(src, Limits::Restore)
}

pub fn verify_written<R: Read>(src: R) -> Result<Manifest, BoxError> {
    verify_archive(src, Limits::Written)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Limits {
    Ignored,
    Restore,
    Written,
}

fn verify_archive<R: Read>(src: R, limits: Limits) -> Result<Manifest, BoxError> {
    let mut archive = open_archive(src)?;

    let manifest = archive.read_manifest()?;
    let mut over = OverLimit::default();

    for path in manifest.paths() {
        archive.next(&path)?;

        let expected = manifest.files.get(&path).map(String::as_str).unwrap_or("");
        verify_entry(
            &mut archive.tr,
            &path,
            expected,
            &manifest.checker_for(&path),
            limits,
            &mut over,
        )?;
    }

    archive.end()?;
    if over.total > 0 {
        return Err(over.refusal(limits));
    }

    Ok(manifest)
}

enum Check<'m> {
    Key,
    Keys(i64),
    Schema(&'m [u8]),
    Documents(i64, &'m [u8]),
    Unexpected,
}

impl Manifest {
    fn checker_for(&self, path: &str) -> Check<'_> {
        if path == KEY_PATH {
            return Check::Key;
        }

        if path == KV_PATH {
            return Check::Keys(self.kv_keys);
        }

        for entity in &self.schemas {
            if schema_path(entity.as_bytes()) == path {
                return Check::Schema(entity.as_bytes());
            }
        }

        for entity in &self.entities {
            if entity_path(entity.name.as_bytes()) == path {
                return Check::Documents(entity.documents, entity.name.as_bytes());
            }
        }

        Check::Unexpected
    }

    fn validate(&self) -> Result<(), BoxError> {
        if self.format != FORMAT {
            return Err(invalid_archive(format!(
                "unknown format {}",
                quote(self.format.as_bytes())
            )));
        }

        if self.format_version < 1 {
            return Err(invalid_archive(format!(
                "invalid format version {}",
                self.format_version
            )));
        }

        let incomplete = self.format_version == INCOMPLETE_FORMAT_VERSION && self.is_incomplete();
        if self.format_version > FORMAT_VERSION && !incomplete {
            let supported = if self.format_version > SUPPORTED_FORMAT_VERSION {
                SUPPORTED_FORMAT_VERSION
            } else {
                FORMAT_VERSION
            };
            return Err(invalid_archive(format!(
                "format version {} is newer than the version {supported} supported by ElysianDB {}",
                self.format_version,
                globals::version()
            )));
        }

        if self.format_version == FORMAT_VERSION && self.is_incomplete() {
            return Err(invalid_archive(format!(
                "format version {FORMAT_VERSION} cannot list skipped documents"
            )));
        }

        for entity in &self.skipped {
            let listed = entity.listed_ids();
            if entity.documents < 1
                || listed > entity.documents
                || (listed < entity.documents && !entity.ids_truncated)
            {
                return Err(invalid_archive(format!(
                    "invalid skipped entry {}",
                    json_text(entity)
                )));
            }
        }

        for count in [self.kv_keys, self.skipped_kv_keys] {
            if count < 0 {
                return Err(invalid_archive(format!("invalid KV key count {count}")));
            }
        }

        for entity in &self.entities {
            if entity.documents < 0 {
                return Err(invalid_archive(format!(
                    "invalid entity entry {}",
                    json_text(entity)
                )));
            }
        }

        let paths = self.paths();
        let mut unique: HashSet<&str> = HashSet::new();
        for path in &paths {
            if !unique.insert(path.as_str()) {
                return Err(invalid_archive(format!("{path} is listed twice")));
            }

            if !self.files.contains_key(path) {
                return Err(invalid_archive(format!("no checksum for {path}")));
            }
        }

        if self.files.len() != paths.len() {
            for path in self.files.keys() {
                if !unique.contains(path.as_str()) {
                    return Err(invalid_archive(format!(
                        "checksum for an unknown file {path}"
                    )));
                }
            }
        }

        Ok(())
    }
}

fn run_check<R: Read>(
    check: &Check<'_>,
    r: R,
    path: &str,
    limits: Limits,
    over: &mut OverLimit,
) -> Result<(), BoxError> {
    match check {
        Check::Key => read_key(r).map(|_| ()),
        Check::Keys(expected) => expect_count(path, *expected, KvReader::new(r, path).count()),
        Check::Schema(entity) => {
            let schema = read_schema(r, path, entity)?;
            if limits != Limits::Ignored
                && let Some(err) = map_reference_limit(schema)
            {
                return Err(invalid_archive(format!("{path}: {err}")));
            }
            Ok(())
        }
        Check::Documents(expected, entity) => {
            let mut documents = DocumentReader::new(r, path, true);
            documents.limits = limits;
            documents.entity = entity.to_vec();
            documents.over = std::mem::take(over);
            let count = documents.count();
            *over = std::mem::take(&mut documents.over);
            expect_count(path, *expected, count)
        }
        Check::Unexpected => Err(invalid_archive(format!("unexpected file {path}"))),
    }
}

fn expect_count(path: &str, expected: i64, count: Result<i64, BoxError>) -> Result<(), BoxError> {
    let n = count?;

    if n != expected {
        return Err(invalid_archive(format!(
            "{path} holds {n} entries, the manifest announces {expected}"
        )));
    }

    Ok(())
}

struct Tee<'r, R> {
    r: &'r mut R,
    hash: Digest,
}

impl<R: Read> Read for Tee<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.r.read(buf)?;
        self.hash.write(&buf[..n]);

        Ok(n)
    }
}

fn verify_entry<R: Read>(
    r: &mut R,
    path: &str,
    expected_sum: &str,
    check: &Check<'_>,
    limits: Limits,
    over: &mut OverLimit,
) -> Result<(), BoxError> {
    let mut tee = Tee {
        r,
        hash: Digest::new(),
    };

    let check_err = run_check(check, &mut tee, path, limits, over);
    if let Err(err) = io::copy(&mut tee, &mut io::sink()) {
        return Err(invalid_archive(format!("{path} cannot be read: {err}")));
    }

    if hex(&tee.hash.sum()) != expected_sum {
        return Err(invalid_archive(format!("checksum mismatch for {path}")));
    }

    check_err
}

pub fn admin_account_to_create<R: Read + Seek>(
    src: &mut R,
    manifest: &Manifest,
) -> Result<bool, BoxError> {
    if !passwords_are_used() || holds_admin(src, manifest)? {
        return Ok(false);
    }

    let password = std::env::var_os(security::ADMIN_PASSWORD_ENV_VAR).unwrap_or_default();
    if security::validate_password(password.as_bytes()).is_err() {
        return Err(Box::new(AdminMissingError));
    }

    Ok(true)
}

pub fn admin_account_stays_missing<R: Read + Seek>(
    src: &mut R,
    manifest: &Manifest,
) -> Result<bool, BoxError> {
    Ok(!passwords_are_used() && !holds_admin(src, manifest)?)
}

fn holds_admin<R: Read + Seek>(src: &mut R, manifest: &Manifest) -> Result<bool, BoxError> {
    let position = src.stream_position()?;
    src.seek(SeekFrom::Start(0))?;
    let held = archive_holds_admin(&mut *src, manifest);
    src.seek(SeekFrom::Start(position))?;
    held
}

fn passwords_are_used() -> bool {
    security::basic_authentication_is_enabled() || security::user_authentication_is_enabled()
}

fn archive_holds_admin<R: Read>(src: R, manifest: &Manifest) -> Result<bool, BoxError> {
    let mut archive = open_archive(src)?;
    archive.next(MANIFEST_PATH)?;
    archive.next(KEY_PATH)?;
    for entity in &manifest.schemas {
        archive.next(&schema_path(entity.as_bytes()))?;
    }

    for entity in &manifest.entities {
        let path = entity_path(entity.name.as_bytes());
        archive.next(&path)?;
        if entity.name.as_bytes() != security::USER_ENTITY.as_bytes() {
            continue;
        }

        let mut accounts = DocumentReader::new(&mut archive.tr, &path, false);
        while let Some((id, _)) = accounts.next_raw()? {
            if id == security::DEFAULT_ADMIN_USERNAME.as_bytes() {
                return Ok(true);
            }
        }

        break;
    }

    Ok(false)
}

pub fn apply<R: Read + Seek + Send>(src: R, manifest: &Manifest) -> Result<Report, BoxError> {
    let _running = Running::claim()?;

    replace(src, manifest)
}

fn replace<R: Read + Seek + Send>(mut src: R, manifest: &Manifest) -> Result<Report, BoxError> {
    admin_account_to_create(&mut src, manifest)?;

    let mut archive = open_archive(src)?;

    archive.next(MANIFEST_PATH)?;

    archive.next(KEY_PATH)?;

    let key = read_key(&mut archive.tr)?;

    let running = restoring::begin(store_folder());
    if !running.wait_for_writes(boot::stopping) {
        return Err(Box::new(WritesRunningError));
    }

    {
        let _gate = GATE.write();
        mark_restoring()?;
    }
    let _fatal = crate::sync::FatalOnPanic;

    if let Err(err) = security::write_key(&key) {
        return Err(Box::new(UnfinishedRestoreError { err: Box::new(err) }));
    }

    transaction::discard_open_transactions();
    if let Err(err) = engine::wipe_all() {
        return Err(Box::new(UnfinishedRestoreError { err }));
    }

    match replace_data(&mut archive, manifest) {
        Ok(mut report) => {
            report.skipped = manifest.skipped.clone();
            if let Err(err) = clear_restoring() {
                return Err(Box::new(UnfinishedRestoreError { err: Box::new(err) }));
            }
            Ok(report)
        }
        Err(err) => Err(Box::new(IncompleteRestoreError { err })),
    }
}

struct WakeIndexes;

impl Drop for WakeIndexes {
    fn drop(&mut self) {
        storage::wake_indexes();
    }
}

fn replace_data<R: Read + Send>(
    archive: &mut ArchiveReader<R>,
    manifest: &Manifest,
) -> Result<Report, BoxError> {
    storage::release_indexes();
    let _wake = WakeIndexes;

    let mut report = Report {
        schemas: restore_schemas(archive, manifest)?,
        ..Report::default()
    };

    for entity in &manifest.entities {
        let path = entity_path(entity.name.as_bytes());
        archive.next(&path)?;

        let count = restore_documents(
            entity.name.as_bytes(),
            DocumentReader::new(&mut archive.tr, &path, false),
        )?;

        report
            .entities
            .insert(entity.name.as_bytes().to_vec(), count);
    }

    restore_keys(archive, &mut report)?;

    report.no_access = finish_restore(&manifest.skipped)?;

    Ok(report)
}

fn restore_documents<R: Read + Send>(
    entity: &[u8],
    mut documents: DocumentReader<R>,
) -> Result<i64, BoxError> {
    let mut next = || documents.next_raw();
    let (count, result) = api::restore_raw_entities(entity, &mut next);
    result?;

    Ok(count as i64)
}

fn restore_schemas<R: Read>(
    archive: &mut ArchiveReader<R>,
    manifest: &Manifest,
) -> Result<i64, BoxError> {
    let mut schemas: VecDeque<Map> = VecDeque::with_capacity(manifest.schemas.len());
    for entity in &manifest.schemas {
        let path = schema_path(entity.as_bytes());
        archive.next(&path)?;

        let data = read_schema(&mut archive.tr, &path, entity.as_bytes())?;

        schemas.push_back(data);
    }

    let (count, result) =
        engine::restore_entities(SCHEMA_ENTITY.as_bytes(), &mut || Ok(schemas.pop_front()));
    result?;

    Ok(count as i64)
}

fn restore_keys<R: Read>(
    archive: &mut ArchiveReader<R>,
    report: &mut Report,
) -> Result<(), BoxError> {
    archive.next(KV_PATH)?;

    let mut keys = KvReader::new(&mut archive.tr, KV_PATH);
    let now = Time::now().unix();
    let mut last: Option<storage::KeyWrite> = None;
    let mut staged = 0usize;
    let mut staged_bytes = 0usize;
    loop {
        let Some((entry, value)) = keys.next()? else {
            break;
        };

        if entry.expires_at > 0 && entry.expires_at <= now {
            report.expired_kv_keys += 1;
            continue;
        }

        if let Some(w) =
            storage::put_key_value_deferred(entry.key.as_bytes(), &value, entry.expires_at)?
        {
            last = Some(w);
            staged += 1;
            staged_bytes += entry.key.as_bytes().len() + value.len();
        }

        report.kv_keys += 1;

        if (staged >= RESTORE_KEY_BATCH || staged_bytes >= RESTORE_KEY_BATCH_BYTES)
            && let Some(w) = last.take()
        {
            storage::wait_key_value(&w)?;
            staged = 0;
            staged_bytes = 0;
        }
    }

    if let Some(w) = last {
        storage::wait_key_value(&w)?;
    }

    Ok(())
}

const RESTORE_KEY_BATCH: usize = 1000;
const RESTORE_KEY_BATCH_BYTES: usize = 8 << 20;
const UPLOAD_PREFIX: &str = ".restore-upload-";

fn config() -> Arc<Config> {
    match globals::config() {
        Some(cfg) => cfg,
        None => panic!("the configuration is not set"),
    }
}

fn store_folder() -> PathBuf {
    PathBuf::from(config().store.folder.clone())
}

fn restoring_path() -> PathBuf {
    filepath::join(&store_folder(), restoring::MARKER)
}

fn mark_restoring() -> Result<(), BoxError> {
    let files = durable::or(storage::hooks().fs);
    let folder = store_folder();
    files.mkdir_all(&folder, 0o755)?;

    let marked = files
        .read_dir(&folder)?
        .iter()
        .any(|e| e.name() == restoring::MARKER);
    let stamp = format!("{}\n", Time::now().utc().format(RFC3339));
    if let Err(err) =
        durable::write_file_atomic(&*files, &restoring_path(), |w| w.write(stamp.as_bytes()))
    {
        if !marked {
            let _ = files.remove(&restoring_path());
        }
        return Err(err.into());
    }

    Ok(())
}

fn clear_restoring() -> Result<(), FsError> {
    let files = durable::or(storage::hooks().fs);
    if let Err(err) = files.remove(&restoring_path())
        && !err.is_not_exist()
    {
        return Err(err);
    }
    let _ = files.sync_dir(&store_folder());

    Ok(())
}

pub fn restore_mark() -> Result<bool, BoxError> {
    let path = restoring_path();
    match fs::metadata(&path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(Box::new(UnreadableMarkError {
            err: Box::new(FsError::new("stat", path, e)),
        })),
    }
}

pub fn restore_was_interrupted() -> bool {
    !matches!(restore_mark(), Ok(false))
}

pub fn new_upload() -> Result<(File, PathBuf), BoxError> {
    let folder = store_folder();
    durable::OS.mkdir_all(&folder, 0o755)?;

    Ok(create_temp(&folder, UPLOAD_PREFIX)?)
}

pub fn remove_abandoned_uploads() {
    let pattern = filepath::join(&store_folder(), format!("{UPLOAD_PREFIX}*"));
    let found = gofilepath::glob(pattern.as_os_str().as_bytes()).unwrap_or_default();
    for path in found {
        let _ = fs::remove_file(Path::new(std::ffi::OsStr::from_bytes(&path)));
    }
}

fn finish_restore(skipped: &[EntityManifest]) -> Result<Vec<(String, String)>, BoxError> {
    security::delete_all_sessions()?;

    if config().api.cache.enabled
        && let Some(store) = cache::cache_store()
    {
        store.purge_all();
    }

    if passwords_are_used() {
        match security::check_admin_account()
            .and_then(|_| security::init_admin_user_if_not_exists())
        {
            Err(security::SecurityError::AdminDamaged(cause)) => log::error(
                "the admin account is damaged",
                kv![
                    "component" => "security",
                    "user" => security::DEFAULT_ADMIN_USERNAME,
                    "err" => cause.as_str(),
                    "hint" => "stop ElysianDB and copy the data folder first, then set a new password for admin with `elysiandb change-password`, or restore a backup with `elysiandb restore <file>`",
                ],
            ),
            other => other?,
        }
    }

    let written = if skips(skipped, acl::ACL_ENTITY) {
        write_missing_acls()?
    } else {
        Vec::new()
    };

    acl::init_acl()?;

    hook::init_hooks();

    storage::checkpoint_patiently()?;

    check_accounts_and_acls(&written)?;

    Ok(written
        .into_iter()
        .filter(|a| a.permissions == acl::new_permissions())
        .map(|a| (text(&a.username), text(&a.entity)))
        .collect())
}

pub fn skips(skipped: &[EntityManifest], entity: &str) -> bool {
    skipped
        .iter()
        .any(|e| e.name.as_bytes() == entity.as_bytes())
}

fn write_missing_acls() -> Result<Vec<Acl>, BoxError> {
    acl::init_acl_storage();

    let entities = engine::list_public_entity_types();
    let mut written = Vec::new();
    for user in security::list_basic_users()? {
        let (Some(Value::String(username)), Some(Value::String(role))) =
            (user.get("username"), user.get("role"))
        else {
            continue;
        };

        let role = Role::new(role.as_str());
        for entity in &entities {
            let id = acl::get_acl_entity_id(username.as_bytes(), entity);
            if engine::entity_exists(acl::ACL_ENTITY.as_bytes(), &id) {
                continue;
            }

            let a = Acl {
                username: username.as_bytes().to_vec(),
                entity: entity.clone(),
                permissions: if role.is_admin() {
                    acl::default_permissions_for_role(&role)
                } else {
                    acl::new_permissions()
                },
            };
            let fields = ByteFields::id(&id)
                .with("username", &a.username)
                .with("entity", &a.entity);
            let refused = engine::write_entity_bytes(
                acl::ACL_ENTITY.as_bytes(),
                &mut a.to_data_map(),
                &fields,
            );
            if let Some(err) = refused.first() {
                return Err(errors::new(format!(
                    "cannot write an ACL: {}",
                    err.to_error()
                )));
            }

            written.push(a);
        }
    }

    Ok(written)
}

fn check_accounts_and_acls(written: &[Acl]) -> Result<(), BoxError> {
    if passwords_are_used()
        && !security::basic_user_exists(security::DEFAULT_ADMIN_USERNAME.as_bytes())
    {
        return Err(errors::new("the admin account was not written"));
    }

    for a in written {
        let stored = acl::get_acl_entity_for_username(&a.entity, &a.username)?;
        if stored.is_none_or(|s| s.permissions != a.permissions) {
            return Err(errors::new("an ACL was not written"));
        }
    }

    Ok(())
}

fn open_archive<R: Read>(src: R) -> Result<ArchiveReader<R>, BoxError> {
    let gz =
        gzip::new_reader(src).map_err(|err| invalid_archive(format!("not a gzip file: {err}")))?;

    Ok(ArchiveReader {
        tr: tar::Reader::new(gz),
    })
}

impl<R: Read> ArchiveReader<R> {
    fn next(&mut self, expected: &str) -> Result<(), BoxError> {
        let header = match self.tr.next() {
            Ok(Some(header)) => header,
            Ok(None) => return Err(invalid_archive(format!("{expected} is missing"))),
            Err(err) => return Err(invalid_archive(format!("unreadable tar stream: {err}"))),
        };

        if header.name != expected.as_bytes() {
            return Err(invalid_archive(format!(
                "expected {expected}, found {}",
                text(&header.name)
            )));
        }

        if header.typeflag != TYPE_REG {
            return Err(invalid_archive(format!("{expected} is not a regular file")));
        }

        Ok(())
    }

    fn end(&mut self) -> Result<(), BoxError> {
        match self.tr.next() {
            Ok(None) => Ok(()),
            Err(err) => Err(invalid_archive(format!("unreadable tar stream: {err}"))),
            Ok(Some(header)) => Err(invalid_archive(format!(
                "unexpected file {}",
                text(&header.name)
            ))),
        }
    }

    fn read_manifest(&mut self) -> Result<Manifest, BoxError> {
        self.next(MANIFEST_PATH)?;

        let mut data = Vec::new();
        if let Err(err) = (&mut self.tr)
            .take(MAX_MANIFEST_SIZE + 1)
            .read_to_end(&mut data)
        {
            return Err(invalid_archive(format!(
                "{MANIFEST_PATH} cannot be read: {err}"
            )));
        }

        if data.len() as u64 > MAX_MANIFEST_SIZE {
            return Err(invalid_archive(format!("{MANIFEST_PATH} is too large")));
        }

        let mut manifest = Manifest::default();
        if let Err(err) = json::unmarshal(&data, &mut manifest) {
            return Err(invalid_archive(format!(
                "{MANIFEST_PATH} is not valid JSON: {}",
                err.reason(Subject::Value)
            )));
        }

        manifest.validate()?;

        Ok(manifest)
    }
}

fn read_key<R: Read>(r: R) -> Result<Vec<u8>, BoxError> {
    let mut data = Vec::new();
    if let Err(err) = r.take(MAX_KEY_SIZE + 1).read_to_end(&mut data) {
        return Err(invalid_archive(format!("{KEY_PATH} cannot be read: {err}")));
    }

    if data.len() as u64 > MAX_KEY_SIZE {
        return Err(invalid_archive(format!("{KEY_PATH} is too large")));
    }

    let key = strings::trim_space(&data);
    if key.is_empty() || key.iter().any(|c| b" \t\r\n\0".contains(c)) {
        return Err(invalid_archive(format!(
            "{KEY_PATH} does not hold a valid key"
        )));
    }

    Ok(key.to_vec())
}

fn read_schema<R: Read>(r: R, path: &str, entity: &[u8]) -> Result<Map, BoxError> {
    let mut decoder = Decoder::new(r);

    let mut data: Option<Map> = None;
    let decoded = decoder.decode(&mut data);
    let data = match (decoded, data) {
        (Ok(()), Some(data)) => data,
        _ => return Err(invalid_archive(format!("{path} is not a JSON object"))),
    };

    let describes = matches!(data.get("id"), Some(Value::String(id)) if id.as_bytes() == entity);
    if !describes {
        return Err(invalid_archive(format!(
            "{path} describes {} instead of {}",
            value_text(data.get("id")),
            quote(entity)
        )));
    }

    if let Some(fields) = data.get("fields")
        && !matches!(fields, Value::Object(_))
    {
        return Err(invalid_archive(format!("{path} has invalid fields")));
    }

    let mut extra = Value::Null;
    match decoder.decode(&mut extra) {
        Err(err) if err.is_eof() => {}
        _ => {
            return Err(invalid_archive(format!(
                "{path} holds more than one schema"
            )));
        }
    }

    Ok(data)
}

const ID_HASH_SIZE: usize = 16;

type RawDocument = (Vec<u8>, Vec<u8>);

const NAMED_ID_BYTES: usize = 128;

fn shortened(id: &[u8]) -> String {
    if id.len() <= NAMED_ID_BYTES {
        return quote(id);
    }
    let mut end = NAMED_ID_BYTES;
    while end > 0 && id[end] & 0xc0 == 0x80 {
        end -= 1;
    }
    format!("{}...", quote(&id[..end]))
}

fn may_hold_references(raw: &[u8]) -> bool {
    contains(raw, b"@entity") || contains(raw, b"\\u")
}

fn map_reference_limit(doc: Map) -> Option<ariane::Error> {
    let doc = Value::Object(doc);
    limited_document_refs(Some(&doc))
        .err()
        .map(ariane::Error::from)
}

enum Refusal {
    Limit(String),
    Unreadable(String),
}

fn refused_by_restore(raw: &[u8]) -> Option<Refusal> {
    match decode_map(raw) {
        Ok(Some(doc)) if may_hold_references(raw) => {
            map_reference_limit(doc).map(|err| Refusal::Limit(err.to_string()))
        }
        Ok(_) => None,
        Err(err) => Some(Refusal::Unreadable(err.to_string())),
    }
}

const NAMED_OVER_LIMIT: usize = 10;

#[derive(Default)]
struct OverLimit {
    named: Vec<String>,
    total: usize,
}

impl OverLimit {
    fn add(&mut self, id: &[u8], entity: &[u8], reason: &str) {
        if self.named.len() < NAMED_OVER_LIMIT {
            self.named.push(format!(
                "document {} of {}: {reason}",
                shortened(id),
                quote(entity)
            ));
        }
        self.total += 1;
    }

    fn refusal(&self, limits: Limits) -> BoxError {
        let place = if limits == Limits::Restore {
            " in the original database"
        } else {
            ""
        };
        let subject = if self.total == 1 {
            "document is"
        } else {
            "documents are"
        };
        let more = match self.total - self.named.len() {
            0 => String::new(),
            n => format!("; and {n} more"),
        };

        Box::new(ArchiveError {
            reason: format!(
                "{} {subject} over the reference limits: {}{more}. Remove references or shorten their path in these documents{place}, then make a new backup",
                self.total,
                self.named.join("; ")
            ),
            over_reference_limits: true,
        })
    }
}

struct DocumentReader<R> {
    decoder: Decoder<R>,
    path: String,
    line: i64,
    ids: Option<HashSet<[u8; ID_HASH_SIZE]>>,
    limits: Limits,
    entity: Vec<u8>,
    over: OverLimit,
}

impl<R: Read> DocumentReader<R> {
    fn new(r: R, path: &str, checked: bool) -> DocumentReader<R> {
        DocumentReader {
            decoder: Decoder::new(r),
            path: path.to_string(),
            line: 0,
            ids: checked.then(HashSet::new),
            limits: Limits::Ignored,
            entity: Vec::new(),
            over: OverLimit::default(),
        }
    }

    fn next_raw(&mut self) -> Result<Option<RawDocument>, BoxError> {
        let mut raw = RawMessage::default();
        if let Err(err) = self.decoder.decode(&mut raw) {
            if err.is_eof() {
                return Ok(None);
            }

            return Err(invalid_archive(format!(
                "{}, document {}: {err}",
                self.path,
                self.line + 1
            )));
        }

        let raw = raw.0;
        let id = match simple_document_id(&raw) {
            Some(id) => id.to_vec(),
            None => {
                let mut data: Option<Map> = None;
                if let Err(err) = json::unmarshal(&raw, &mut data) {
                    return Err(invalid_archive(format!(
                        "{}, document {}: {err}",
                        self.path,
                        self.line + 1
                    )));
                }

                match data.as_ref().and_then(|d| d.get("id")) {
                    Some(Value::String(id)) => id.as_bytes().to_vec(),
                    _ => Vec::new(),
                }
            }
        };

        self.line += 1;

        if id.is_empty() {
            return Err(invalid_archive(format!(
                "{}, document {}: a document must be an object with a string id",
                self.path, self.line
            )));
        }

        if let Some(ids) = &mut self.ids {
            let sum = sha256::sum256(&id);
            let mut key = [0u8; ID_HASH_SIZE];
            key.copy_from_slice(&sum[..ID_HASH_SIZE]);
            if !ids.insert(key) {
                return Err(invalid_archive(format!(
                    "{}, document {}: duplicate id {}",
                    self.path,
                    self.line,
                    quote(&id)
                )));
            }
        }

        if self.limits != Limits::Ignored {
            match refused_by_restore(&raw) {
                Some(Refusal::Limit(reason)) => self.over.add(&id, &self.entity, &reason),
                Some(Refusal::Unreadable(reason)) => {
                    return Err(invalid_archive(format!(
                        "{}, document {}: {reason}",
                        self.path, self.line
                    )));
                }
                None => {}
            }
        }

        Ok(Some((id, raw)))
    }

    fn count(&mut self) -> Result<i64, BoxError> {
        while self.next_raw()?.is_some() {}

        Ok(self.line)
    }
}

struct KvReader<R> {
    decoder: Decoder<R>,
    path: String,
    line: i64,
    keys: HashSet<Vec<u8>>,
}

impl<R: Read> KvReader<R> {
    fn new(r: R, path: &str) -> KvReader<R> {
        let mut decoder = Decoder::new(r);
        decoder.disallow_unknown_fields();

        KvReader {
            decoder,
            path: path.to_string(),
            line: 0,
            keys: HashSet::new(),
        }
    }

    fn next(&mut self) -> Result<Option<(KvEntry, Vec<u8>)>, BoxError> {
        let mut entry = KvEntry::default();
        if let Err(err) = self.decoder.decode(&mut entry) {
            if err.is_eof() {
                return Ok(None);
            }

            return Err(invalid_archive(format!(
                "{}, entry {}: {err}",
                self.path,
                self.line + 1
            )));
        }

        self.line += 1;

        let key = entry.key.as_bytes();
        if globals::is_api_key(key) {
            return Err(invalid_archive(format!(
                "{}, entry {}: invalid key",
                self.path, self.line
            )));
        }

        if !self.keys.insert(key.to_vec()) {
            return Err(invalid_archive(format!(
                "{}, entry {}: duplicate key",
                self.path, self.line
            )));
        }

        if entry.expires_at < 0 {
            return Err(invalid_archive(format!(
                "{}, entry {}: invalid expiration {}",
                self.path, self.line, entry.expires_at
            )));
        }

        match entry.encoding.as_str() {
            "" => {
                let value = entry.value.as_bytes().to_vec();
                Ok(Some((entry, value)))
            }
            KV_ENCODING_BASE64 => match STD_ENCODING.decode_string(entry.value.as_bytes()) {
                Ok(value) => Ok(Some((entry, value))),
                Err(_) => Err(invalid_archive(format!(
                    "{}, entry {}: invalid base64 value",
                    self.path, self.line
                ))),
            },
            other => Err(invalid_archive(format!(
                "{}, entry {}: unknown encoding {}",
                self.path,
                self.line,
                quote(other.as_bytes())
            ))),
        }
    }

    fn count(&mut self) -> Result<i64, BoxError> {
        while self.next()?.is_some() {}

        Ok(self.line)
    }
}

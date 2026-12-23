use std::any::Any;
use std::cell::Cell;
use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::io::IntoRawFd;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::acl::ACL_ENTITY;
use crate::api;
use crate::archive::gzip::{self, BEST_SPEED};
use crate::archive::tar::{self, Header, TYPE_REG};
use crate::ariane::{Doc, KvUnreadable, PointInTime, Snapshot, decode_map, unlisted_entities};
use crate::crypto::{rand, sha256::Digest};
use crate::durable::{self, Fs, FsError, filepath};
use crate::engine;
use crate::globals;
use crate::gocompat::base64::STD_ENCODING;
use crate::gocompat::errors::{self, BoxError};
use crate::gocompat::json::{self, Map, Value};
use crate::gocompat::time::{self as gotime, RFC3339, Time};
use crate::gocompat::utf8;
use crate::log::{self, Value as LogValue};
use crate::pagetree::UnreadablePage;
use crate::schema::SCHEMA_ENTITY;
use crate::security::{self, ByteString};
use crate::storage;

use super::archive::{
    ArchiveError, EntityManifest, FORMAT, FORMAT_VERSION, INCOMPLETE_FORMAT_VERSION, KEY_PATH,
    KV_ENCODING_BASE64, KV_PATH, KvEntry, MANIFEST_PATH, Manifest, UnreadableDocumentsError,
    encode_line, entity_path, file_name, hex, incomplete_file_name, schema_path,
};
use super::findings::{Findings, Watcher};
use super::restore::{backup_pass, verify_written};
use super::status::{BACKUP_LOG, begin, note_failure};

const BEAT_EVERY: Duration = Duration::from_secs(1);
const MAX_READ_PAUSE: Duration = Duration::from_millis(100);

const ENTRY_BUFFER: usize = 64 << 10;
const SPOOL_BUFFER: usize = 4096;
const COPY_BUFFER: usize = 32 << 10;
const TEMP_TRIES: usize = 10000;

const UNKNOWN_PANIC: &str = "unknown panic";

#[derive(Default)]
pub struct Options<'a> {
    pub beat: Option<&'a mut (dyn FnMut() + Send)>,
    pub flush: bool,
    pub pace: bool,
}

enum Body {
    Text(Vec<u8>),
    Schema(Map),
    Entity { slot: usize, snap: Option<Snapshot> },
    Keys,
    Spooled(PathBuf),
}

struct Entry {
    name: String,
    body: Body,
    size: i64,
    measured: bool,
}

impl Entry {
    fn new(name: String, body: Body) -> Entry {
        Entry {
            name,
            body,
            size: 0,
            measured: false,
        }
    }
}

pub struct Source {
    now: Time,
    manifest: Manifest,
    entries: Vec<Entry>,
    point: Option<PointInTime>,
    spool: Option<PathBuf>,
    closed: bool,
    findings: Findings,
}

pub fn prepare(now: Time) -> Result<Source, BoxError> {
    prepare_skipping(now, false, None).inspect_err(note_failure)
}

fn prepare_skipping(
    now: Time,
    skip_unreadable: bool,
    watcher: Option<Watcher>,
) -> Result<Source, BoxError> {
    let _pass = backup_pass()?;
    let manifest = Manifest {
        format: FORMAT.to_string(),
        format_version: FORMAT_VERSION,
        elysiandb_version: globals::version(),
        created_at: now.utc().format(RFC3339),
        engine: globals::engine(),
        entities: Vec::new(),
        schemas: Vec::new(),
        kv_keys: 0,
        skipped: Vec::new(),
        skipped_kv_keys: 0,
        files: BTreeMap::new(),
    };

    check_users_key()?;
    let key = security::users_key_in_service()?;
    security::report_short_users_key(&key);

    let mut s = Source {
        now,
        manifest,
        entries: vec![Entry::new(KEY_PATH.to_string(), Body::Text(key))],
        point: None,
        spool: None,
        closed: false,
        findings: Findings::new(skip_unreadable),
    };
    s.findings.watcher = watcher;

    let Some(e) = storage::engine() else {
        if let Err(err) = s.spool() {
            s.close();
            return Err(err);
        }

        return Ok(s);
    };

    let outcome = catch_unwind(AssertUnwindSafe(|| {
        s.point = Some(e.point_in_time());
        s.add_schemas()?;
        s.add_entities();
        if !s.findings.skip_unreadable && !s.findings.entity_names().is_empty() {
            return Err(unreadable_documents(&s.findings));
        }
        s.add_keys();
        Ok(())
    }));

    match outcome {
        Ok(Ok(())) => Ok(s),
        Ok(Err(err)) => {
            s.close();
            Err(err)
        }
        Err(payload) => {
            s.close();
            Err(stopped(payload.as_ref()))
        }
    }
}

fn stopped(payload: &(dyn Any + Send)) -> BoxError {
    errors::new(format!("the backup stopped: {}", panic_message(payload)))
}

fn unreadable_documents(findings: &Findings) -> BoxError {
    Box::new(UnreadableDocumentsError {
        entities: findings.unreadable(),
        entity_names: findings.entity_names().to_vec(),
        raw_entity_names: findings.raw_entity_names().to_vec(),
    })
}

const UNLISTED_ENTITY: &str = "an entity missing from the list of entity types still has documents: they are kept in the archive, and a restore adds the entity to the list. Check these documents, and delete the entity only if you do not need them";
const UNLISTED_INTERNAL: &str = "an internal collection missing from the list of entity types still has documents: they are kept in the archive";

fn warn_unlisted(name: &[u8], documents: i64) {
    let message = if api::is_core_entity_type(name) {
        UNLISTED_INTERNAL
    } else {
        UNLISTED_ENTITY
    };
    BACKUP_LOG.warn(
        message,
        &[
            ("entity", LogValue::Str(name)),
            ("documents", LogValue::Int(documents)),
        ],
    );
}

fn check_users_key() -> Result<(), BoxError> {
    let has_accounts = catch_unwind(AssertUnwindSafe(|| {
        storage::engine().is_some_and(|e| !e.snapshot(security::USER_ENTITY.as_bytes()).is_empty())
    }))
    .map_err(|payload| stopped(payload.as_ref()))?;
    let Some(cfg) = globals::config() else {
        return Ok(());
    };
    let path = filepath::join(Path::new(&cfg.store.folder), security::KEY_FILENAME);
    let present = match fs::metadata(&path) {
        Ok(meta) => meta.len() > 0,
        Err(err) if err.kind() == io::ErrorKind::NotFound => false,
        Err(err) => return Err(Box::new(FsError::new("stat", &path, err))),
    };
    if has_accounts && !present {
        return Err(errors::new(
            "users.key is missing or empty, and the accounts of the data folder need it. No key was created: put the file back, then run the backup again.",
        ));
    }

    Ok(())
}

impl Source {
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    pub fn close(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;

        if let Some(point) = &self.point {
            point.release();
        }

        if let Some(folder) = self.spool.take() {
            let _ = fs::remove_dir_all(folder);
        }
    }

    fn add_schemas(&mut self) -> Result<(), BoxError> {
        let Some(point) = &self.point else {
            return Ok(());
        };

        let Some(snap) = point.snapshots.get(SCHEMA_ENTITY.as_bytes()).cloned() else {
            return Ok(());
        };

        let mut failed = None;
        snap.ascend(0, |d: Doc| {
            let stored = d.id();
            let raw = match d.bytes().or_else(|err| self.findings.read_again(&d, err)) {
                Ok(raw) => raw,
                Err(err) => {
                    return match self
                        .findings
                        .unread(SCHEMA_ENTITY.as_bytes(), &stored, err, true)
                    {
                        Ok(()) => true,
                        Err(err) => {
                            failed = Some(err);
                            false
                        }
                    };
                }
            };

            let Some(data) = self
                .findings
                .schema(SCHEMA_ENTITY.as_bytes(), &stored, &raw)
            else {
                return true;
            };
            if !utf8::valid(&stored) {
                let empty = point
                    .snapshots
                    .get(stored.as_ref())
                    .is_none_or(|s| s.is_empty());
                if empty {
                    self.findings.leave_out_empty_entity(&stored);
                    return true;
                }
                self.findings.schema_of_unwritable_entity(&stored);
                return true;
            }
            let Some(entity) = schema_entity_of(&data) else {
                return true;
            };

            self.manifest.schemas.push(ByteString(entity.clone()));
            self.entries
                .push(Entry::new(schema_path(&entity), Body::Schema(data)));

            true
        });
        self.findings.flush();

        failed.map_or(Ok(()), Err)
    }

    fn add_entities(&mut self) {
        let Some(point) = &self.point else {
            return;
        };

        let unlisted = unlisted_entities(&point.types, &point.snapshots);
        let mut seen: HashSet<&[u8]> = HashSet::new();
        for name in point.types.iter().chain(&unlisted) {
            if name.as_slice() == SCHEMA_ENTITY.as_bytes() || !seen.insert(name.as_slice()) {
                continue;
            }

            if self.findings.is_left_out(name) {
                continue;
            }

            if !utf8::valid(name) {
                let documents = point.snapshots.get(name).map_or(0, |s| s.len() as i64);
                self.findings.entity_name(name, documents);
                if self.findings.skip_unreadable
                    && let Some(snap) = point.snapshots.get(name)
                {
                    snap.ascend(0, |d: Doc| {
                        self.findings.id_of_unwritable_entity(name, &d.id())
                    });
                }
                continue;
            }

            let snap = point.snapshots.get(name).cloned();
            if unlisted.contains(name) {
                warn_unlisted(name, snap.as_ref().map_or(0, |s| s.len() as i64));
            }

            self.manifest.entities.push(EntityManifest {
                name: ByteString(name.clone()),
                documents: 0,
                ..EntityManifest::default()
            });
            let slot = self.manifest.entities.len() - 1;

            self.entries
                .push(Entry::new(entity_path(name), Body::Entity { slot, snap }));
        }
    }

    fn add_keys(&mut self) {
        self.entries
            .push(Entry::new(KV_PATH.to_string(), Body::Keys));
    }

    pub fn write_archive<W: Write>(&mut self, w: W, opts: Options<'_>) -> Result<(), BoxError> {
        let done = begin();

        let (result, bytes) = self.write_unrecorded(w, opts);

        done(&self.manifest, bytes, result.as_ref().err());

        result
    }

    fn write_unrecorded<W: Write>(
        &mut self,
        w: W,
        mut opts: Options<'_>,
    ) -> (Result<(), BoxError>, i64) {
        let counted = Cell::new(0i64);

        let outcome = catch_unwind(AssertUnwindSafe(|| {
            self.write_counted(Counting { w, n: &counted }, &mut opts)
        }));

        let result = match outcome {
            Ok(result) => result,
            Err(payload) => Err(errors::new(format!(
                "the backup stopped: {}",
                panic_message(payload.as_ref())
            ))),
        };

        (result, counted.get())
    }

    fn write_counted<W: Write>(
        &mut self,
        counted: Counting<'_, W>,
        opts: &mut Options<'_>,
    ) -> Result<(), BoxError> {
        let mut gz = gzip::Writer::new_level(counted, BEST_SPEED)?;

        let Source {
            now,
            manifest,
            entries,
            point,
            findings,
            spool,
            ..
        } = self;
        let point = point.as_ref();
        let pace = opts.pace;
        let flush_gzip = opts.flush || opts.beat.is_some();
        let mut beat = Beat {
            last: Instant::now(),
            opts,
        };

        for e in entries.iter_mut() {
            if e.measured {
                continue;
            }

            let mut beats = || {
                if !beat.due() {
                    return;
                }

                if flush_gzip {
                    let _ = gz.flush();
                    if beat.opts.flush {
                        let _ = gz.get_mut().flush();
                    }
                }

                beat.call();
            };

            let spooled = match (&spool, &e.body) {
                (Some(folder), Body::Entity { .. }) if findings.skip_unreadable => {
                    Some(create_temp(folder, "entry-")?)
                }
                _ => None,
            };
            let (sum, size) = match spooled {
                Some((mut file, path)) => {
                    let written = run(
                        &e.body,
                        point,
                        manifest,
                        findings,
                        Some((&mut file as &mut dyn Write, true)),
                        &mut beats,
                        pace,
                    )?;
                    close_file(file, &path)?;
                    e.body = Body::Spooled(path);
                    written
                }
                None => run(&e.body, point, manifest, findings, None, &mut beats, pace)?,
            };

            e.size = size;
            manifest.files.insert(e.name.clone(), sum);
        }

        let unreadable = findings.unreadable();
        if !findings.skip_unreadable {
            if !unreadable.is_empty() {
                return Err(unreadable_documents(findings));
            }
        } else {
            if !findings.keys.is_empty() {
                BACKUP_LOG.error(
                    "KV keys are left out of the archive",
                    crate::kv!["err" => log::display(&findings.keys)],
                );
            }
            manifest.skipped = unreadable;
            manifest.skipped_kv_keys = findings.keys.count() as i64;
            if manifest.is_incomplete() {
                manifest.format_version = INCOMPLETE_FORMAT_VERSION;
            }
        }

        if !findings.skip_unreadable && !findings.keys.is_empty() {
            return Err(Box::new(std::mem::take(&mut findings.keys)));
        }
        if findings.non_text_keys.count > 0 {
            return Err(Box::new(std::mem::take(&mut findings.non_text_keys)));
        }

        let mut tw = tar::Writer::new(gz);
        let mod_time = now.utc().truncate(gotime::Duration::SECOND);

        let mut manifest_data = json::marshal_indent(&*manifest, "", "  ")?;
        manifest_data.push(b'\n');

        write_entry_header(
            &mut tw,
            MANIFEST_PATH,
            manifest_data.len() as i64,
            &mod_time,
        )?;

        tw.write_all(&manifest_data)?;

        for e in entries.iter() {
            write_entry_header(&mut tw, &e.name, e.size, &mod_time)?;

            let mut beats = || {
                if beat.due() {
                    beat.call();
                }
            };

            let (sum, _) = run(
                &e.body,
                point,
                manifest,
                findings,
                Some((&mut tw as &mut dyn Write, false)),
                &mut beats,
                pace,
            )?;
            if findings.skip_unreadable
                && let Body::Spooled(path) = &e.body
            {
                fs::remove_file(path).map_err(|e| FsError::new("remove", path, e))?;
            }

            if manifest.files.get(&e.name).map(String::as_str) != Some(sum.as_str()) {
                return Err(errors::new(format!(
                    "{} changed while the backup was read",
                    e.name
                )));
            }
        }

        tw.close()?;

        let mut gz = tw.into_inner();
        gz.close()?;

        Ok(())
    }

    fn spool(&mut self) -> Result<(), BoxError> {
        let folder = mkdir_temp(&std::env::temp_dir(), "elysiandb-backup-")?;
        self.spool = Some(folder.clone());

        let mut entries = std::mem::take(&mut self.entries);
        let key = entries.remove(0);
        let Body::Text(key_bytes) = key.body else {
            return Ok(());
        };

        let manifest = &mut self.manifest;
        let entries = &mut self.entries;

        spool_entry(
            &folder,
            key.name,
            manifest,
            entries,
            &mut |w: &mut dyn Write| {
                w.write_all(&key_bytes)?;
                Ok(())
            },
        )?;

        let types = engine::list_entity_types();

        engine::iterate_entities(SCHEMA_ENTITY.as_bytes(), &mut |data: Map| {
            let Some(entity) = schema_entity_of(&data) else {
                return Err(errors::new("a schema has no entity name"));
            };

            manifest.schemas.push(ByteString(entity.clone()));

            spool_entry(
                &folder,
                schema_path(&entity),
                manifest,
                entries,
                &mut |w: &mut dyn Write| encode_line(w, &data),
            )
        })?;

        let mut seen: HashSet<&[u8]> = HashSet::new();
        for entity in &types {
            if entity.as_slice() == SCHEMA_ENTITY.as_bytes() || !seen.insert(entity.as_slice()) {
                continue;
            }

            let mut count = 0i64;

            spool_entry(
                &folder,
                entity_path(entity),
                manifest,
                entries,
                &mut |w: &mut dyn Write| {
                    engine::iterate_entities(entity, &mut |data: Map| {
                        if string_id(&data).is_none() {
                            return Ok(());
                        }

                        count += 1;
                        encode_line(w, &data)
                    })
                },
            )?;

            manifest.entities.push(EntityManifest {
                name: ByteString(entity.clone()),
                documents: count,
                ..EntityManifest::default()
            });
        }

        let mut kv_keys = 0i64;
        let findings = &mut self.findings;
        let result = spool_entry(
            &folder,
            KV_PATH.to_string(),
            manifest,
            entries,
            &mut |w: &mut dyn Write| {
                for key in storage::list_keys() {
                    if globals::is_api_key(&key) || storage::key_has_expired(&key) {
                        continue;
                    }

                    let value = match storage::get_by_key(&key) {
                        Ok(value) => value,
                        Err(err) => {
                            if let Some(err) = err.downcast_ref::<KvUnreadable>() {
                                findings.unreadable_key(*err);
                            }
                            continue;
                        }
                    };

                    if !utf8::valid(&key) {
                        findings.non_text_keys.add(&key);
                        continue;
                    }

                    let mut kv = new_kv_entry(&key, &value);
                    if let Some(expires_at) = storage::get_key_expiration(&key) {
                        kv.expires_at = expires_at;
                    }

                    encode_line(w, &kv)?;

                    kv_keys += 1;
                }

                Ok(())
            },
        );
        manifest.kv_keys += kv_keys;

        result?;
        if !findings.skip_unreadable && !findings.keys.is_empty() {
            return Err(Box::new(std::mem::take(&mut findings.keys)));
        }

        Ok(())
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        self.close();
    }
}

pub fn create<W: Write>(w: W, now: Time) -> Result<Manifest, BoxError> {
    let mut src = prepare(now)?;

    let result = src.write_archive(w, Options::default());
    src.close();
    result?;

    Ok(src.manifest.clone())
}

pub fn write_file(folder: &Path, now: Time) -> Result<(PathBuf, Manifest), BoxError> {
    write_file_with(folder, now, Options::default())
}

pub fn write_file_skipping_unreadable(
    folder: &Path,
    now: Time,
) -> Result<(PathBuf, Manifest), BoxError> {
    write_file_skipping(folder, now, Options::default(), true, None)
}

pub fn write_file_skipping_unreadable_watched(
    folder: &Path,
    now: Time,
    watcher: Watcher,
) -> Result<(PathBuf, Manifest), BoxError> {
    write_file_skipping(folder, now, Options::default(), true, Some(watcher))
}

pub(super) fn write_file_with(
    folder: &Path,
    now: Time,
    opts: Options<'_>,
) -> Result<(PathBuf, Manifest), BoxError> {
    write_file_skipping(folder, now, opts, false, None)
}

fn write_file_skipping(
    folder: &Path,
    now: Time,
    opts: Options<'_>,
    skip_unreadable: bool,
    watcher: Option<Watcher>,
) -> Result<(PathBuf, Manifest), BoxError> {
    let mut draft = draft_file(folder, now, skip_unreadable, watcher).inspect_err(note_failure)?;
    let done = begin();

    let (result, bytes) = draft.src.write_unrecorded(&mut draft.tmp, opts);
    let manifest = draft.src.manifest.clone();
    let result = result.and_then(|()| publish_file(folder, draft));

    done(&manifest, bytes, result.as_ref().err());

    Ok((result?, manifest))
}

struct Draft {
    src: Source,
    tmp: fs::File,
    tmp_path: PathBuf,
    path: PathBuf,
    incomplete_path: PathBuf,
    _cleanup: RemoveOnDrop,
}

fn draft_file(
    folder: &Path,
    now: Time,
    skip_unreadable: bool,
    watcher: Option<Watcher>,
) -> Result<Draft, BoxError> {
    let name = file_name(&now);
    let path = filepath::join(folder, &name);
    let incomplete_path = filepath::join(folder, incomplete_file_name(&now));
    let mut targets = vec![&path];
    if skip_unreadable {
        targets.push(&incomplete_path);
    }
    for target in targets {
        if fs::metadata(target).is_ok() {
            return Err(errors::new(format!("{} already exists", path_text(target))));
        }
    }

    let (tmp, tmp_path) = create_temp(folder, &format!(".{name}."))?;
    let _cleanup = RemoveOnDrop(tmp_path.clone());
    let mut src = prepare_skipping(now, skip_unreadable, watcher)?;
    if skip_unreadable && src.spool.is_none() {
        src.spool = Some(mkdir_temp(folder, ".elysiandb-backup-parts-")?);
    }

    Ok(Draft {
        src,
        tmp,
        tmp_path,
        path,
        incomplete_path,
        _cleanup,
    })
}

fn publish_file(folder: &Path, draft: Draft) -> Result<PathBuf, BoxError> {
    let Draft {
        mut src,
        tmp,
        tmp_path,
        path,
        incomplete_path,
        _cleanup,
    } = draft;

    let mut err = tmp
        .sync_all()
        .map_err(|e| Box::new(FsError::new("sync", &tmp_path, e)) as BoxError)
        .err();

    if let Err(close_err) = close_file(tmp, &tmp_path)
        && err.is_none()
    {
        err = Some(Box::new(close_err));
    }

    if let Some(err) = err {
        return Err(err);
    }

    src.close();

    let path = if !src.manifest.is_incomplete() {
        path
    } else {
        incomplete_path
    };
    publish_read_back(folder, &tmp_path, &path)?;

    Ok(path)
}

fn publish_read_back(folder: &Path, tmp_path: &Path, path: &Path) -> Result<(), BoxError> {
    read_back(tmp_path)?;
    fs::rename(tmp_path, path).map_err(|e| FsError::link("rename", tmp_path, path, e))?;
    durable::OS.sync_dir(folder)?;

    Ok(())
}

fn read_back(path: &Path) -> Result<(), BoxError> {
    let file = fs::File::open(path).map_err(|e| FsError::new("open", path, e))?;

    verify_written(BufReader::new(file)).map_err(|e| {
        let over = e
            .downcast_ref::<ArchiveError>()
            .is_some_and(|found| found.over_reference_limits);
        if over {
            e
        } else {
            errors::new(format!("the archive written cannot be read back: {e}"))
        }
    })?;

    Ok(())
}

fn schema_entity_of(data: &Map) -> Option<Vec<u8>> {
    match data.get("id") {
        Some(Value::String(s)) => Some(s.as_bytes().to_vec()),
        _ => None,
    }
}

fn string_id(data: &Map) -> Option<&[u8]> {
    match data.get("id") {
        Some(Value::String(s)) if !s.is_empty() => Some(s.as_bytes()),
        _ => None,
    }
}

fn spool_entry(
    folder: &Path,
    name: String,
    manifest: &mut Manifest,
    entries: &mut Vec<Entry>,
    write: &mut dyn FnMut(&mut dyn Write) -> Result<(), BoxError>,
) -> Result<(), BoxError> {
    let (file, path) = create_temp(folder, "entry-")?;

    let mut hashed = HashedFile {
        file: &file,
        path: &path,
        hash: Digest::new(),
    };

    let mut err = {
        let mut buffered = GoBuffer::new(&mut hashed, SPOOL_BUFFER);
        let mut err = write(&mut buffered).err();
        if err.is_none() {
            err = buffered
                .flush_buffer()
                .err()
                .map(|e| Box::new(e) as BoxError);
        }
        err
    };
    let sum = hex(&hashed.hash.sum());

    if let Err(close_err) = close_file(file, &path)
        && err.is_none()
    {
        err = Some(Box::new(close_err));
    }

    if let Some(err) = err {
        return Err(err);
    }

    let size = fs::metadata(&path)
        .map_err(|e| FsError::new("stat", &path, e))?
        .len() as i64;

    manifest.files.insert(name.clone(), sum);
    entries.push(Entry {
        name,
        body: Body::Spooled(path),
        size,
        measured: true,
    });

    Ok(())
}

fn run(
    body: &Body,
    point: Option<&PointInTime>,
    manifest: &mut Manifest,
    findings: &mut Findings,
    out: Option<(&mut dyn Write, bool)>,
    beats: &mut dyn FnMut(),
    pace: bool,
) -> Result<(String, i64), BoxError> {
    let (out, measuring) = match out {
        Some((out, first_pass)) => (Some(out), first_pass),
        None => (None, true),
    };
    let mut sum = SumWriter {
        hash: Digest::new(),
        out,
        size: 0,
        beats,
    };

    {
        let mut buffered = GoBuffer::new(&mut sum, ENTRY_BUFFER);
        write_body(
            body,
            point,
            manifest,
            findings,
            &mut buffered,
            measuring,
            pace,
        )?;
        buffered.flush_buffer()?;
    }

    Ok((hex(&sum.hash.sum()), sum.size))
}

fn write_body(
    body: &Body,
    point: Option<&PointInTime>,
    manifest: &mut Manifest,
    findings: &mut Findings,
    w: &mut dyn Write,
    measuring: bool,
    pace: bool,
) -> Result<(), BoxError> {
    match body {
        Body::Text(b) => {
            w.write_all(b)?;
            Ok(())
        }
        Body::Schema(data) => encode_line(w, data),
        Body::Entity { slot, snap } => {
            let Some(snap) = snap else {
                return Ok(());
            };

            let entity = manifest.entities[*slot].name.as_bytes();
            let (count, result) = write_documents(w, entity, findings, measuring, snap, pace);
            manifest.entities[*slot].documents = count;

            result
        }
        Body::Keys => match point {
            Some(point) => write_keys(w, point, manifest, findings, measuring),
            None => Ok(()),
        },
        Body::Spooled(path) => copy_file(path, w),
    }
}

fn write_keys(
    w: &mut dyn Write,
    point: &PointInTime,
    manifest: &mut Manifest,
    findings: &mut Findings,
    measuring: bool,
) -> Result<(), BoxError> {
    let now = point.at.unix();
    let mut count = 0i64;
    for item in &point.kv {
        if globals::is_api_key(&item.key) || (item.expires_at > 0 && now >= item.expires_at) {
            continue;
        }

        let value = match &item.value {
            Ok(value) => value.as_deref().unwrap_or(&[]),
            Err(err) => {
                if measuring {
                    findings.unreadable_key(*err);
                }
                continue;
            }
        };
        if !utf8::valid(&item.key) {
            if measuring {
                findings.non_text_keys.add(&item.key);
            }
            continue;
        }
        let mut kv = new_kv_entry(&item.key, value);
        if item.expires_at > 0 {
            kv.expires_at = item.expires_at;
        }

        encode_line(w, &kv)?;

        count += 1;
    }
    manifest.kv_keys = count;

    Ok(())
}

fn copy_file(path: &Path, w: &mut dyn Write) -> Result<(), BoxError> {
    let mut f = File::open(path).map_err(|e| FsError::new("open", path, e))?;
    let mut buf = vec![0u8; COPY_BUFFER];
    loop {
        let n = match f.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(Box::new(FsError::new("read", path, e))),
        };

        w.write_all(&buf[..n])?;
    }
}

fn is_acl_of_unwritable_entity(entity: &[u8], stored_id: &[u8]) -> bool {
    entity == ACL_ENTITY.as_bytes()
        && stored_id
            .windows(2)
            .position(|w| w == b"::")
            .is_some_and(|at| !utf8::valid(&stored_id[at + 2..]))
}

const ESCAPED_BY_THE_STORE: &[u8] = b"\\u";

fn write_documents(
    w: &mut dyn Write,
    entity: &[u8],
    findings: &mut Findings,
    measuring: bool,
    snap: &Snapshot,
    pace: bool,
) -> (i64, Result<(), BoxError>) {
    let mut count = 0i64;
    let mut failed: Option<BoxError> = None;

    let pause: Box<dyn FnMut(Duration) + Send> = Box::new(move |took: Duration| {
        if pace {
            std::thread::sleep(took.min(MAX_READ_PAUSE));
        }
    });

    snap.scan_values_paced(Some(pause), |d, raw| {
        if is_acl_of_unwritable_entity(entity, &d.id()) {
            return true;
        }

        let recovered;
        let raw = match raw {
            Ok(raw) => raw,
            Err(err) => match findings.read_again(d, err) {
                Ok(bytes) => {
                    recovered = bytes;
                    &recovered[..]
                }
                Err(err) => {
                    return match findings.unread(entity, &d.id(), err, measuring) {
                        Ok(()) => true,
                        Err(err) => {
                            failed = Some(err);
                            false
                        }
                    };
                }
            },
        };

        let line = if measuring {
            findings.document(entity, &d.id(), raw)
        } else {
            document_line(&d.id(), raw)
        };

        let written = match line {
            None => return true,
            Some(Line::Stored) => w.write_all(raw).and_then(|()| w.write_all(b"\n")),
            Some(Line::Encoded(data)) => {
                count += 1;
                if let Err(err) = encode_line(w, &data) {
                    failed = Some(err);
                    return false;
                }

                return true;
            }
        };

        count += 1;
        if let Err(err) = written {
            failed = Some(Box::new(err));
            return false;
        }

        true
    });
    findings.flush();

    (count, failed.map_or(Ok(()), Err))
}

pub(super) enum Line {
    Stored,
    Encoded(Map),
}

pub(super) fn document_line(stored_id: &[u8], raw: &[u8]) -> Option<Line> {
    if !json::valid(raw) {
        return None;
    }

    let simple =
        simple_document_id(raw).filter(|id| !id.is_empty() && !contains(raw, ESCAPED_BY_THE_STORE));
    if let Some(id) = simple
        && (stored_id.is_empty() || id == stored_id)
    {
        return Some(Line::Stored);
    }

    let mut data = match decode_map(raw) {
        Ok(Some(data)) => data,
        _ => return None,
    };

    if stored_id.is_empty() {
        string_id(&data)?;
    } else if shifted_id(stored_id, &data) {
        data.insert(
            "id".to_string(),
            Value::String(utf8::decode_string(stored_id)),
        );
        return Some(Line::Encoded(data));
    }

    if simple.is_some() {
        return Some(Line::Stored);
    }

    Some(Line::Encoded(data))
}

pub(super) fn shifted_id(stored_id: &[u8], data: &Map) -> bool {
    !stored_id.is_empty()
        && !matches!(data.get("id"), Some(Value::String(id)) if *id == utf8::decode_string(stored_id))
}

pub(super) fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

pub(super) fn simple_document_id(raw: &[u8]) -> Option<&[u8]> {
    let mut i = skip_space(raw, 0);
    if i >= raw.len() || raw[i] != b'{' {
        return None;
    }
    i += 1;

    let mut id: &[u8] = b"";
    let mut found = false;
    loop {
        i = skip_space(raw, i);
        if i >= raw.len() {
            return None;
        }

        if raw[i] == b'}' {
            return if found { Some(id) } else { None };
        }

        if raw[i] == b',' {
            i += 1;
            continue;
        }

        let (key_start, key_end, next, plain) = scan_string(raw, i)?;
        if !plain {
            return None;
        }

        i = skip_space(raw, next);
        if i >= raw.len() || raw[i] != b':' {
            return None;
        }
        i = skip_space(raw, i + 1);

        if &raw[key_start..key_end] == b"id" {
            if i >= raw.len() || raw[i] != b'"' {
                return None;
            }

            let (val_start, val_end, after, val_plain) = scan_string(raw, i)?;
            if !val_plain {
                return None;
            }

            id = &raw[val_start..val_end];
            found = true;
            i = after;
            continue;
        }

        i = skip_value(raw, i)?;
    }
}

fn skip_space(raw: &[u8], mut i: usize) -> usize {
    while i < raw.len() && matches!(raw[i], b' ' | b'\n' | b'\t' | b'\r') {
        i += 1;
    }

    i
}

fn scan_string(raw: &[u8], i: usize) -> Option<(usize, usize, usize, bool)> {
    if i >= raw.len() || raw[i] != b'"' {
        return None;
    }

    let start = i + 1;
    let mut plain = true;
    let mut j = start;
    while j < raw.len() {
        match raw[j] {
            b'\\' => {
                plain = false;
                j += 1;
            }
            b'"' => return Some((start, j, j + 1, plain)),
            _ => {}
        }
        j += 1;
    }

    None
}

fn skip_value(raw: &[u8], mut i: usize) -> Option<usize> {
    let mut depth = 0usize;
    while i < raw.len() {
        match raw[i] {
            b'"' => {
                let (_, _, next, _) = scan_string(raw, i)?;
                i = next;
                if depth == 0 {
                    return Some(i);
                }
                continue;
            }
            b'{' | b'[' => depth += 1,
            b'}' | b']' => {
                if depth == 0 {
                    return Some(i);
                }
                depth -= 1;
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            b',' => {
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }

    None
}

pub(super) fn new_kv_entry(key: &[u8], value: &[u8]) -> KvEntry {
    if utf8::valid(value) {
        return KvEntry {
            key: ByteString(key.to_vec()),
            value: ByteString(value.to_vec()),
            ..KvEntry::default()
        };
    }

    KvEntry {
        key: ByteString(key.to_vec()),
        value: ByteString(STD_ENCODING.encode_to_string(value).into_bytes()),
        encoding: KV_ENCODING_BASE64.to_string(),
        expires_at: 0,
    }
}

struct Beat<'o, 'a> {
    last: Instant,
    opts: &'o mut Options<'a>,
}

impl Beat<'_, '_> {
    fn due(&mut self) -> bool {
        if self.last.elapsed() < BEAT_EVERY {
            return false;
        }
        self.last = Instant::now();

        true
    }

    fn call(&mut self) {
        if let Some(beat) = self.opts.beat.as_deref_mut() {
            beat();
        }
    }
}

struct Counting<'c, W> {
    w: W,
    n: &'c Cell<i64>,
}

impl<W: Write> Write for Counting<'_, W> {
    fn write(&mut self, p: &[u8]) -> io::Result<usize> {
        let n = self.w.write(p)?;
        self.n.set(self.n.get() + n as i64);

        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.w.flush()
    }
}

struct SumWriter<'o, 'b> {
    hash: Digest,
    out: Option<&'o mut dyn Write>,
    size: i64,
    beats: &'b mut dyn FnMut(),
}

impl Write for SumWriter<'_, '_> {
    fn write(&mut self, p: &[u8]) -> io::Result<usize> {
        self.size += p.len() as i64;
        self.hash.write(p);
        (self.beats)();

        match self.out.as_mut() {
            None => Ok(p.len()),
            Some(out) => {
                out.write_all(p)?;
                Ok(p.len())
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct HashedFile<'a> {
    file: &'a File,
    path: &'a Path,
    hash: Digest,
}

impl Write for HashedFile<'_> {
    fn write(&mut self, p: &[u8]) -> io::Result<usize> {
        let mut file = self.file;
        if let Err(e) = file.write_all(p) {
            return Err(io::Error::new(
                e.kind(),
                FsError::new("write", self.path, e),
            ));
        }
        self.hash.write(p);

        Ok(p.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct GoBuffer<'a> {
    w: &'a mut dyn Write,
    buf: Vec<u8>,
    size: usize,
    err: Option<(io::ErrorKind, String)>,
}

impl<'a> GoBuffer<'a> {
    fn new(w: &'a mut dyn Write, size: usize) -> GoBuffer<'a> {
        GoBuffer {
            w,
            buf: Vec::with_capacity(size),
            size,
            err: None,
        }
    }

    fn available(&self) -> usize {
        self.size - self.buf.len()
    }

    fn sticky(&self) -> io::Result<()> {
        match &self.err {
            Some((kind, msg)) => Err(io::Error::new(*kind, msg.clone())),
            None => Ok(()),
        }
    }

    fn fail(&mut self, e: io::Error) -> io::Error {
        self.err = Some((e.kind(), e.to_string()));
        e
    }

    fn flush_buffer(&mut self) -> io::Result<()> {
        self.sticky()?;
        if self.buf.is_empty() {
            return Ok(());
        }

        if let Err(e) = self.w.write_all(&self.buf) {
            return Err(self.fail(e));
        }
        self.buf.clear();

        Ok(())
    }
}

impl Write for GoBuffer<'_> {
    fn write(&mut self, mut p: &[u8]) -> io::Result<usize> {
        let mut nn = 0;
        while p.len() > self.available() {
            self.sticky()?;

            let n = if self.buf.is_empty() {
                if let Err(e) = self.w.write_all(p) {
                    return Err(self.fail(e));
                }
                p.len()
            } else {
                let n = self.available();
                self.buf.extend_from_slice(&p[..n]);
                self.flush_buffer()?;
                n
            };

            nn += n;
            p = &p[n..];
        }

        self.sticky()?;
        self.buf.extend_from_slice(p);

        Ok(nn + p.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_buffer()
    }
}

fn write_entry_header<W: Write>(
    tw: &mut tar::Writer<W>,
    name: &str,
    size: i64,
    mod_time: &Time,
) -> io::Result<()> {
    tw.write_header(&Header {
        name: name.as_bytes().to_vec(),
        mode: 0o600,
        size,
        mod_time: mod_time.clone(),
        typeflag: TYPE_REG,
        ..Header::default()
    })
}

fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(p) = payload.downcast_ref::<UnreadablePage>() {
        return p.to_string();
    }

    if let Some(s) = payload.downcast_ref::<&str>() {
        return (*s).to_string();
    }

    if let Some(s) = payload.downcast_ref::<String>() {
        return s.clone();
    }

    UNKNOWN_PANIC.to_string()
}

struct RemoveOnDrop(PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub(super) fn path_text(path: &Path) -> String {
    String::from_utf8_lossy(path.as_os_str().as_bytes()).into_owned()
}

pub(crate) fn close_file(file: File, path: &Path) -> Result<(), FsError> {
    let fd = file.into_raw_fd();
    if unsafe { libc::close(fd) } != 0 {
        return Err(FsError::new("close", path, io::Error::last_os_error()));
    }

    Ok(())
}

fn join_path(dir: &Path, name: &str) -> Vec<u8> {
    let mut out = dir.as_os_str().as_bytes().to_vec();
    if out.last() != Some(&b'/') {
        out.push(b'/');
    }
    out.extend_from_slice(name.as_bytes());

    out
}

fn next_random() -> String {
    let mut b = [0u8; 4];
    if rand::os_random(&mut b).is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        b = nanos.to_le_bytes();
    }

    u32::from_le_bytes(b).to_string()
}

fn temp_folder(dir: &Path) -> PathBuf {
    if dir.as_os_str().is_empty() {
        return std::env::temp_dir();
    }

    dir.to_path_buf()
}

pub(crate) fn create_temp(dir: &Path, prefix: &str) -> Result<(File, PathBuf), FsError> {
    let base = join_path(&temp_folder(dir), prefix);

    let mut tries = 0;
    loop {
        let mut name = base.clone();
        name.extend_from_slice(next_random().as_bytes());
        let name = PathBuf::from(OsString::from_vec(name));

        match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&name)
        {
            Ok(file) => return Ok((file, name)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                tries += 1;
                if tries < TEMP_TRIES {
                    continue;
                }

                let mut pattern = base.clone();
                pattern.push(b'*');
                return Err(FsError::new(
                    "open",
                    PathBuf::from(OsString::from_vec(pattern)),
                    e,
                ));
            }
            Err(e) => return Err(FsError::new("open", name, e)),
        }
    }
}

fn mkdir_temp(dir: &Path, prefix: &str) -> Result<PathBuf, FsError> {
    let dir = temp_folder(dir);
    let base = join_path(&dir, prefix);

    let mut tries = 0;
    loop {
        let mut name = base.clone();
        name.extend_from_slice(next_random().as_bytes());
        let name = PathBuf::from(OsString::from_vec(name));

        match fs::DirBuilder::new().mode(0o700).create(&name) {
            Ok(()) => return Ok(name),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                tries += 1;
                if tries < TEMP_TRIES {
                    continue;
                }

                let mut pattern = base.clone();
                pattern.push(b'*');
                return Err(FsError::new(
                    "mkdir",
                    PathBuf::from(OsString::from_vec(pattern)),
                    e,
                ));
            }
            Err(e) => {
                if e.kind() == io::ErrorKind::NotFound
                    && let Err(stat_err) = fs::metadata(&dir)
                    && stat_err.kind() == io::ErrorKind::NotFound
                {
                    return Err(FsError::new("stat", &dir, stat_err));
                }

                return Err(FsError::new("mkdir", name, e));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_a_file_that_cannot_be_read_back_is_not_published() {
        let folder = mkdir_temp(&std::env::temp_dir(), "elysiandb-read-back-")
            .unwrap_or_else(|err| panic!("cannot create a folder: {err}"));
        let tmp_path = folder.join(".archive.tmp");
        let path = folder.join("archive.tar.gz");
        fs::write(&tmp_path, b"not an archive").unwrap_or_else(|err| panic!("cannot write: {err}"));

        let result = publish_read_back(&folder, &tmp_path, &path);

        let text = result.err().map(|err| err.to_string()).unwrap_or_default();
        assert!(
            text.starts_with("the archive written cannot be read back: "),
            "{text}"
        );
        assert!(!path.exists());
        let _ = fs::remove_dir_all(&folder);
    }
}

use std::collections::{BTreeMap, HashSet};
use std::fmt;

use crate::acl::USERNAME_FIELD;
use crate::ariane::{self, Tx, shown_name};
use crate::gocompat::errors::{self, BoxError};
use crate::gocompat::json::{self, Map, Value};
use crate::gocompat::utf8;
use crate::json_struct;
use crate::kv;
use crate::log;
use crate::schema::{self, ValidationError};

use super::field::{NotAnObject, kind_of, set_nested_field};
use super::listing::ListedIds;
use super::references::stored_reference_limit;
use super::relationship::{explicit_id, extract_sub_entities, sub_entity_name};
use super::simulation::nested_entity_types;
use super::storage::{
    API_LOG, ByteFields, check_sub_entity, db, is_core_entity_type, load_sub_entity,
    log_write_error, note_write_failure, persist_entity, rehearse, relink_readable_copies,
    schema_enabled, schema_entity, store_sub_entity, update, update_schema_if_needed,
};

json_struct! {
    #[derive(Clone, Debug, Default, PartialEq)]
    pub struct MigrationQuery {
        pub entity: Vec<u8> => "Entity",
        pub action: String => "Action",
        pub properties: Option<Map> => "Properties",
    }
}

pub const ACTION_SET: &str = "set";

const SHOWN_PATH: usize = 128;
const MAX_DEPTH: usize = 10000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MigrationError {
    UnsupportedAction(String),
    MissingId,
    NotAnObject(NotAnObject),
    References(ariane::Error),
    IdChange(String),
    LinkPath(String),
    LinkOwner(String),
    CoreTarget,
    TooDeep,
    Schema(Vec<ValidationError>),
    Failed,
}

impl fmt::Display for MigrationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MigrationError::UnsupportedAction(action) => write!(f, "unsupported action: {action}"),
            MigrationError::MissingId => f.write_str("missing id"),
            MigrationError::NotAnObject(err) => err.fmt(f),
            MigrationError::References(err) => err.fmt(f),
            MigrationError::IdChange(path) => write!(
                f,
                "cannot set \"{path}\": the id of a document cannot be changed"
            ),
            MigrationError::LinkPath(path) => write!(
                f,
                "cannot set \"{path}\": a link must be replaced as a whole"
            ),
            MigrationError::LinkOwner(path) => write!(
                f,
                "cannot set \"{path}\": the owner of a linked document cannot be changed"
            ),
            MigrationError::CoreTarget => f.write_str("core entity reference"),
            MigrationError::TooDeep => {
                write!(f, "path is too deep: at most {MAX_DEPTH} levels")
            }
            MigrationError::Schema(errors) => match errors.first() {
                Some(err) => err.to_error().fmt(f),
                None => f.write_str("schema validation failed"),
            },
            MigrationError::Failed => f.write_str("internal error"),
        }
    }
}

impl std::error::Error for MigrationError {}

fn take_object(v: &mut Value) -> Option<Option<Map>> {
    match v {
        Value::Object(m) => Some(Some(std::mem::take(m))),
        Value::Null => Some(None),
        _ => None,
    }
}

fn object_list(payload: &mut Value) -> Option<Vec<Option<Map>>> {
    match payload {
        Value::Null => Some(Vec::new()),
        Value::Array(items) => {
            if !items
                .iter()
                .all(|i| matches!(i, Value::Object(_) | Value::Null))
            {
                return None;
            }
            items.iter_mut().map(take_object).collect()
        }
        _ => None,
    }
}

pub fn parse_migration_query(s: &[u8], entity: &[u8]) -> Vec<MigrationQuery> {
    let Ok(mut raw) = json::unmarshal_value(s) else {
        return Vec::new();
    };

    let Some(raw_items) = object_list(&mut raw) else {
        return Vec::new();
    };

    let mut out = Vec::with_capacity(raw_items.len());
    for item in raw_items.into_iter().flatten() {
        for (action, mut payload) in item {
            if let Some(props_list) = object_list(&mut payload) {
                for props in props_list {
                    out.push(MigrationQuery {
                        entity: entity.to_vec(),
                        action: action.clone(),
                        properties: props,
                    });
                }

                continue;
            }

            if let Value::Object(props) = &mut payload {
                out.push(MigrationQuery {
                    entity: entity.to_vec(),
                    action: action.clone(),
                    properties: Some(std::mem::take(props)),
                });
            }
        }
    }

    out
}

pub fn execute_migrations(migration_queries: &[MigrationQuery]) -> Result<(), MigrationError> {
    execute_migrations_count(migration_queries).1
}

pub fn execute_migrations_count(
    migration_queries: &[MigrationQuery],
) -> (usize, Result<(), MigrationError>) {
    execute_migrations_as(migration_queries, None)
}

pub fn execute_migrations_as(
    migration_queries: &[MigrationQuery],
    owner: Option<&[u8]>,
) -> (usize, Result<(), MigrationError>) {
    if let Err(err) = check_request(migration_queries) {
        return (0, Err(err));
    }

    let mut updated = 0;
    for run in migration_queries.chunk_by(|a, b| a.entity == b.entity) {
        let (done, result) = migrate_entity(&run[0].entity, run, owner);
        updated += done;
        if result.is_err() {
            return (updated, result);
        }
    }

    (updated, Ok(()))
}

fn shown(path: &str) -> String {
    path.chars().take(SHOWN_PATH).collect()
}

fn carries_owner(value: &Value) -> bool {
    let mut stack = vec![value];
    while let Some(value) = stack.pop() {
        match value {
            Value::Object(m) => {
                if sub_entity_name(m).is_some() && m.contains_key(USERNAME_FIELD) {
                    return true;
                }
                stack.extend(m.values());
            }
            Value::Array(items) => stack.extend(items.iter()),
            _ => {}
        }
    }

    false
}

fn depth_of(value: &Value) -> usize {
    let mut deepest = 0;
    let mut stack = vec![(value, 1)];
    while let Some((value, level)) = stack.pop() {
        match value {
            Value::Object(m) => {
                deepest = deepest.max(level);
                stack.extend(m.values().map(|v| (v, level + 1)));
            }
            Value::Array(items) => {
                deepest = deepest.max(level);
                stack.extend(items.iter().map(|v| (v, level + 1)));
            }
            _ => {}
        }
    }

    deepest
}

fn properties(query: &MigrationQuery) -> impl Iterator<Item = (&String, &Value)> {
    query.properties.iter().flatten()
}

fn check_request(queries: &[MigrationQuery]) -> Result<(), MigrationError> {
    if let Some(query) = queries.iter().find(|q| q.action != ACTION_SET) {
        return Err(MigrationError::UnsupportedAction(shown(&query.action)));
    }

    let core = queries.iter().flat_map(properties).any(|(_, value)| {
        nested_entity_types(value)
            .iter()
            .any(|entity| is_core_entity_type(entity))
    });
    if core {
        return Err(MigrationError::CoreTarget);
    }

    for (path, value) in queries.iter().flat_map(properties) {
        if path.split('.').next() == Some("id") {
            return Err(MigrationError::IdChange(shown(path)));
        }
        if path.split('.').any(|part| part == "@entity") {
            return Err(MigrationError::LinkPath(shown(path)));
        }
        if carries_owner(value) {
            return Err(MigrationError::LinkOwner(shown(path)));
        }
        if path.split('.').count() + depth_of(value) > MAX_DEPTH {
            return Err(MigrationError::TooDeep);
        }
    }

    Ok(())
}

type Target = (Vec<u8>, Vec<u8>);

type Applied = (Vec<u8>, Vec<u8>, usize, usize, usize);

struct Held {
    doc: Map,
    dirty: bool,
    touched: bool,
    checked: BTreeMap<String, String>,
}

#[derive(Default)]
struct Pass {
    table: BTreeMap<Target, Held>,
    pending: HashSet<Applied>,
    created: Vec<Vec<u8>>,
    dead: usize,
}

struct Job<'a> {
    entity: &'a [u8],
    owner: Option<&'a [u8]>,
}

#[derive(Debug)]
struct Stop(MigrationError);

impl fmt::Display for Stop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for Stop {}

#[derive(Debug)]
struct ReadFailed;

impl fmt::Display for ReadFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a read failed")
    }
}

impl std::error::Error for ReadFailed {}

fn stop(err: MigrationError) -> BoxError {
    Box::new(Stop(err))
}

fn check_reads(tx: &Tx<'_>) -> Result<(), BoxError> {
    if tx.has_failed() {
        return Err(Box::new(ReadFailed));
    }

    Ok(())
}

fn read_document(tx: &mut Tx<'_>, pass: &mut Pass, target: &Target) -> Result<bool, BoxError> {
    if pass.table.contains_key(target) {
        return Ok(true);
    }

    let doc = tx.read(&target.0, &target.1);
    check_reads(tx)?;
    let Some(doc) = doc else {
        return Ok(false);
    };
    pass.table.insert(
        target.clone(),
        Held {
            doc,
            dirty: false,
            touched: false,
            checked: BTreeMap::new(),
        },
    );

    Ok(true)
}

enum Next {
    Arrive,
    Dead,
    Follow(Target, usize),
}

fn walk(doc: &Map, key: &str, parts: &[&str], at: usize) -> Result<Next, MigrationError> {
    let mut node = doc;
    for i in at..parts.len() - 1 {
        match node.get(parts[i]) {
            None => break,
            Some(Value::Object(m)) => {
                let Some(name) = sub_entity_name(m) else {
                    node = m;
                    continue;
                };
                if is_core_entity_type(name.as_bytes()) {
                    return Err(MigrationError::CoreTarget);
                }
                match parts[i + 1] {
                    "id" | "@id" => return Err(MigrationError::LinkPath(shown(key))),
                    USERNAME_FIELD => return Err(MigrationError::LinkOwner(shown(key))),
                    _ => {}
                }

                return Ok(match explicit_id(m) {
                    Some(id) => Next::Follow((name.into_bytes(), id.as_bytes().to_vec()), i + 1),
                    None => Next::Dead,
                });
            }
            Some(other) => {
                return Err(MigrationError::NotAnObject(NotAnObject {
                    property: shown(key),
                    prefix: shown(&parts[..=i].join(".")),
                    kind: kind_of(other),
                }));
            }
        }
    }

    Ok(Next::Arrive)
}

fn persist(tx: &mut Tx<'_>, target: &Target, mut held: Held) -> Result<(), BoxError> {
    if !held.dirty {
        return Ok(());
    }

    relink_readable_copies(tx, &mut held.doc);
    check_linked(tx, target, &held)?;
    let id = utf8::decode_string(&target.1);
    held.doc.insert("id".to_string(), Value::String(id));
    persist_entity(tx, &target.0, &held.doc, &ByteFields::id(&target.1));
    update_schema_if_needed(tx, &target.0, &held.doc);

    Ok(())
}

fn flush(tx: &mut Tx<'_>, pass: &mut Pass) -> Result<(), BoxError> {
    for (target, held) in std::mem::take(&mut pass.table) {
        persist(tx, &target, held)?;
    }

    Ok(())
}

fn check_table(tx: &mut Tx<'_>, pass: &mut Pass) -> Result<(), BoxError> {
    for (target, held) in pass.table.iter_mut() {
        if !std::mem::take(&mut held.touched) {
            continue;
        }

        relink_readable_copies(tx, &mut held.doc);
        check_linked(tx, target, held)?;
        held.checked.clear();
        if let Some(limit) = stored_reference_limit(&held.doc) {
            return Err(stop(MigrationError::References(limit)));
        }
        update_schema_if_needed(tx, &target.0, &held.doc);
    }

    Ok(())
}

fn check_linked(tx: &mut Tx<'_>, target: &Target, held: &Held) -> Result<(), BoxError> {
    if held.checked.is_empty() || !schema_enabled() {
        return Ok(());
    }
    let current = tx.read_shared(schema_entity(), &target.0);
    check_reads(tx)?;
    let Some(current) = current else {
        return Ok(());
    };
    if !schema::is_manual_schema(&target.0, Some(&current)) {
        return Ok(());
    }

    let updates: Map = held
        .doc
        .iter()
        .filter(|(key, _)| held.checked.contains_key(*key))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let errors =
        schema::validate_entity_update(&target.0, Some(&held.doc), &updates, Some(&current));
    if errors.is_empty() {
        return Ok(());
    }

    Err(stop(MigrationError::Schema(located(&held.checked, errors))))
}

fn located(
    checked: &BTreeMap<String, String>,
    errors: Vec<ValidationError>,
) -> Vec<ValidationError> {
    errors
        .into_iter()
        .map(|e| {
            let root = e.field.split(['.', '[']).next().unwrap_or_default();
            let prefix = checked
                .get(root)
                .or_else(|| checked.values().next())
                .map_or("", String::as_str)
                .to_string();
            prefixed(&prefix, e)
        })
        .collect()
}

fn prefixed(prefix: &str, e: ValidationError) -> ValidationError {
    let field = if prefix.is_empty() {
        e.field
    } else if e.field.is_empty() {
        prefix.to_string()
    } else {
        format!("{prefix}.{}", e.field)
    };

    ValidationError::new(shown(&field), e.message)
}

struct Set<'a> {
    op: usize,
    index: usize,
    key: &'a str,
    value: &'a Value,
}

fn apply(
    tx: &mut Tx<'_>,
    job: &Job<'_>,
    pass: &mut Pass,
    applied: &HashSet<Applied>,
    set: &Set<'_>,
    target: &Target,
    at: usize,
) -> Result<(), BoxError> {
    let parts: Vec<&str> = set.key.split('.').collect();
    let linked: Applied = (target.0.clone(), target.1.clone(), set.op, set.index, at);
    if at > 0 && (applied.contains(&linked) || pass.pending.contains(&linked)) {
        return Ok(());
    }

    let last = parts[parts.len() - 1];
    let mut holder = Map::from([(last.to_string(), set.value.clone())]);
    let explicit = explicit_targets(set.value);
    link_written(&mut holder, |name, id| {
        applied.contains(&posed_key(name, id, set))
    });
    let subs = extract_sub_entities(b"", &mut holder);
    if !subs.is_empty() {
        for sub in subs {
            write_posed(tx, job, pass, set, &explicit, sub)?;
        }
        if !read_document(tx, pass, target)? {
            return Ok(());
        }
        if let Some(held) = pass.table.get(target)
            && !matches!(
                walk(&held.doc, set.key, &parts, at).map_err(stop)?,
                Next::Arrive
            )
        {
            return Err(stop(MigrationError::LinkPath(shown(set.key))));
        }
    }

    let value = holder.remove(last).unwrap_or_else(|| set.value.clone());
    let Some(held) = pass.table.get_mut(target) else {
        return Ok(());
    };
    set_nested_field(&mut held.doc, &parts[at..].join("."), value)
        .map_err(|err| stop(MigrationError::NotAnObject(err)))?;
    held.dirty = true;
    held.touched = true;
    if at > 0 {
        held.checked
            .insert(parts[at].to_string(), parts[..at].join("."));
        pass.pending.insert(linked);
    }

    Ok(())
}

fn explicit_targets(value: &Value) -> HashSet<Target> {
    let mut targets = HashSet::new();
    let mut stack = vec![value];
    while let Some(value) = stack.pop() {
        match value {
            Value::Object(m) => {
                if let Some(name) = sub_entity_name(m)
                    && let Some(id) = explicit_id(m)
                {
                    targets.insert((name.into_bytes(), id.as_bytes().to_vec()));
                }
                stack.extend(m.values());
            }
            Value::Array(items) => stack.extend(items.iter()),
            _ => {}
        }
    }

    targets
}

fn posed_key(name: &[u8], id: &[u8], set: &Set<'_>) -> Applied {
    (name.to_vec(), id.to_vec(), set.op, set.index, usize::MAX)
}

fn link_written(map: &mut Map, written: impl Fn(&[u8], &[u8]) -> bool) {
    let mut stack: Vec<&mut Value> = map.values_mut().collect();
    while let Some(value) = stack.pop() {
        match value {
            Value::Object(m) => {
                let target = sub_entity_name(m).zip(explicit_id(m).map(str::to_string));
                match target {
                    Some((name, id)) if written(name.as_bytes(), id.as_bytes()) => {
                        *m = Map::from([
                            ("@entity".to_string(), Value::String(name)),
                            ("id".to_string(), Value::String(id)),
                        ]);
                    }
                    _ => stack.extend(m.values_mut()),
                }
            }
            Value::Array(items) => stack.extend(
                items
                    .iter_mut()
                    .filter(|item| matches!(item, Value::Object(_))),
            ),
            _ => {}
        }
    }
}

fn write_posed(
    tx: &mut Tx<'_>,
    job: &Job<'_>,
    pass: &mut Pass,
    set: &Set<'_>,
    explicit: &HashSet<Target>,
    sub: Map,
) -> Result<(), BoxError> {
    let name = match sub.get("@entity") {
        Some(Value::String(name)) => name.clone().into_bytes(),
        _ => Vec::new(),
    };
    let id = explicit_id(&sub).unwrap_or_default().as_bytes().to_vec();
    let posed: Target = (name, id);
    let once: Option<Applied> = explicit
        .contains(&posed)
        .then(|| posed_key(&posed.0, &posed.1, set));

    if let Some(held) = pass.table.remove(&posed) {
        persist(tx, &posed, held)?;
    }
    let is_new = posed.0 == job.entity && !tx.exists(&posed.0, &posed.1);
    let loaded = load_sub_entity(tx, sub, job.owner, &ListedIds::default());
    check_reads(tx)?;
    let errors = check_sub_entity(tx, &loaded);
    check_reads(tx)?;
    if !errors.is_empty() {
        let errors = errors.into_iter().map(|e| prefixed(set.key, e)).collect();
        return Err(stop(MigrationError::Schema(errors)));
    }
    store_sub_entity(tx, &loaded);
    if is_new {
        pass.created.push(posed.1);
    }
    pass.pending.extend(once);

    Ok(())
}

fn migrate_root(
    tx: &mut Tx<'_>,
    job: &Job<'_>,
    pass: &mut Pass,
    applied: &HashSet<Applied>,
    set_of: (usize, &MigrationQuery),
    id: &[u8],
) -> Result<bool, BoxError> {
    let (op, query) = set_of;
    let root: Target = (job.entity.to_vec(), id.to_vec());
    if !read_document(tx, pass, &root)? {
        return Ok(false);
    }

    let empty = query.properties.as_ref().is_none_or(Map::is_empty);
    let mut arrived = empty;
    for (index, (key, value)) in properties(query).enumerate() {
        let parts: Vec<&str> = key.split('.').collect();
        let mut target = root.clone();
        let mut at = 0;
        loop {
            if !read_document(tx, pass, &target)? {
                pass.dead += 1;
                break;
            }
            let Some(held) = pass.table.get(&target) else {
                break;
            };
            match walk(&held.doc, key, &parts, at).map_err(stop)? {
                Next::Dead => {
                    pass.dead += 1;
                    break;
                }
                Next::Follow(next, position) => {
                    target = next;
                    at = position;
                }
                Next::Arrive => {
                    let set = Set {
                        op,
                        index,
                        key,
                        value,
                    };
                    apply(tx, job, pass, applied, &set, &target, at)?;
                    arrived = true;
                    break;
                }
            }
        }
    }

    if empty && let Some(held) = pass.table.get_mut(&root) {
        held.dirty = true;
        held.touched = true;
    }

    Ok(arrived)
}

fn root_ids(entity: &[u8]) -> Result<Vec<Vec<u8>>, MigrationError> {
    let mut ids = Vec::new();
    if let Some(engine) = db() {
        engine.snapshot(entity).ascend(0, |doc| {
            ids.push(doc.id().into_owned());
            true
        });
    }
    if ids.iter().any(Vec::is_empty) {
        return Err(MigrationError::MissingId);
    }

    Ok(ids)
}

fn limit_of(err: &BoxError) -> Option<ariane::Error> {
    errors::find::<ariane::Error>(err.as_ref())
        .filter(|limit| {
            matches!(
                **limit,
                ariane::ERR_TOO_MANY_REFERENCES | ariane::ERR_REFERENCE_PATH_TOO_LONG
            )
        })
        .cloned()
}

fn refused(entity: &[u8], err: BoxError) -> MigrationError {
    let err = match err.downcast::<Stop>() {
        Ok(stopped) => return stopped.0,
        Err(err) => err,
    };
    if let Some(limit) = limit_of(&err) {
        return MigrationError::References(limit);
    }

    log_write_error("migrate", entity, Err(err));

    MigrationError::Failed
}

fn stopped(entity: &[u8], id: &[u8], migrated: usize, err: BoxError) -> MigrationError {
    note_write_failure(&err);
    API_LOG.error(
        "migration stopped",
        kv![
            "entity" => shown_name(entity),
            "id" => shown_name(id),
            "migrated" => migrated,
            "err" => log::display(&err),
        ],
    );
    let err = match err.downcast::<Stop>() {
        Ok(stopped) => return stopped.0,
        Err(err) => err,
    };

    limit_of(&err).map_or(MigrationError::Failed, MigrationError::References)
}

fn check_entity(
    job: &Job<'_>,
    queries: &[MigrationQuery],
    roots: &[Vec<u8>],
) -> Result<(), MigrationError> {
    for id in roots {
        let result = rehearse(|tx| {
            let mut pass = Pass::default();
            let none = HashSet::new();
            let mut targets = vec![id.clone()];
            for (op, query) in queries.iter().enumerate() {
                for target in &targets {
                    migrate_root(tx, job, &mut pass, &none, (op, query), target)?;
                }
                check_table(tx, &mut pass)?;
                pass.pending.clear();
                targets.append(&mut pass.created);
            }

            flush(tx, &mut pass)
        });
        result.map_err(|err| refused(job.entity, err))?;
    }

    Ok(())
}

#[derive(Default)]
struct Tally {
    updated: usize,
    dead: usize,
}

fn write_entity(
    job: &Job<'_>,
    queries: &[MigrationQuery],
    mut roots: Vec<Vec<u8>>,
    tally: &mut Tally,
) -> Result<(), MigrationError> {
    let mut known: HashSet<Vec<u8>> = roots.iter().cloned().collect();
    for (op, query) in queries.iter().enumerate() {
        let mut applied = HashSet::new();
        let mut created = Vec::new();
        for id in &roots {
            let mut done = (false, Pass::default());
            let result = update(|tx| {
                let mut pass = Pass::default();
                let counted = migrate_root(tx, job, &mut pass, &applied, (op, query), id)?;
                flush(tx, &mut pass)?;
                done = (counted, pass);

                Ok(())
            });
            if let Err(err) = result {
                return Err(stopped(job.entity, id, tally.updated, err));
            }

            let (counted, pass) = done;
            if counted {
                tally.updated += 1;
            }
            tally.dead += pass.dead;
            applied.extend(pass.pending);
            created.extend(pass.created);
        }
        roots.extend(created.into_iter().filter(|id| known.insert(id.clone())));
    }

    Ok(())
}

fn migrate_entity(
    entity: &[u8],
    queries: &[MigrationQuery],
    owner: Option<&[u8]>,
) -> (usize, Result<(), MigrationError>) {
    let job = Job { entity, owner };
    let roots = match root_ids(entity) {
        Ok(ids) => ids,
        Err(err) => return (0, Err(err)),
    };

    if let Err(err) = check_entity(&job, queries, &roots) {
        return (0, Err(err));
    }

    let mut tally = Tally::default();
    let result = write_entity(&job, queries, roots, &mut tally);
    if tally.dead > 0 {
        API_LOG.warn(
            "migration skipped dead links",
            kv!["entity" => entity, "paths" => tally.dead],
        );
    }

    (tally.updated, result)
}

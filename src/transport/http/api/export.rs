use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use crate::acl;
use crate::api;
use crate::ariane::{self, Doc, NotAnObject, Snapshot, unlisted_entities};
use crate::gocompat::errors::BoxError;
use crate::gocompat::json;
use crate::httpd::{Long, RequestCtx, STATUS_OK, StreamWriter};
use crate::kv;
use crate::log::{self, Logger};
use crate::schema;
use crate::security;
use crate::storage;
use crate::transport::http::observe;

use super::guard::long_refused;

const API_LOG: Logger = log::for_component("api");

pub const ACCOUNTS_NOT_IMPORTED_MESSAGE: &str =
    "accounts and ACLs are not imported, use a backup and restore to move them";

pub fn account_entities() -> [&'static str; 2] {
    [acl::ACL_ENTITY, security::USER_ENTITY]
}

pub fn export_controller(ctx: &mut RequestCtx) {
    ctx.response.header.set("Content-Type", "application/json");
    ctx.set_status_code(STATUS_OK);

    stream_export(ctx);
}

const UNLISTED_ENTITY: &str = "an entity missing from the list of entity types still has documents: they are exported, and an import adds the entity to the list. Check these documents, and delete the entity only if you do not need them";
const UNLISTED_INTERNAL: &str = "an internal collection missing from the list of entity types still has documents: they are exported";

fn warn_unlisted(name: &[u8], documents: i64) {
    let message = if api::is_core_entity_type(name) {
        UNLISTED_INTERNAL
    } else {
        UNLISTED_ENTITY
    };
    API_LOG.warn(message, kv!["entity" => name, "documents" => documents]);
}

fn stream_export(ctx: &mut RequestCtx) {
    let Some(e) = storage::engine() else {
        ctx.set_body_string("{}");
        return;
    };

    if !ctx.long_exchange(Long::Transfer) {
        return long_refused(ctx);
    }

    let held = e.hold_files();
    let (snaps, types) = e.snapshot_with_types();
    let mut skipped: BTreeSet<&[u8]> = BTreeSet::new();
    skipped.insert(schema::SCHEMA_ENTITY.as_bytes());
    for entity in account_entities() {
        skipped.insert(entity.as_bytes());
    }

    let unlisted = unlisted_entities(&types, &snaps);
    for name in unlisted.iter().filter(|t| !skipped.contains(t.as_slice())) {
        warn_unlisted(name, snaps.get(name).map_or(0, |s| s.len() as i64));
    }

    let mut names: Vec<Vec<u8>> = types
        .into_iter()
        .chain(unlisted)
        .filter(|t| !skipped.contains(t.as_slice()))
        .collect();
    names.sort();
    names.dedup();

    let request_id = observe::request_id(ctx);
    let conn = ctx.conn().cloned();

    ctx.set_body_stream_writer(move |w| {
        let _held = held;
        let mut position = Position::default();
        let written = catch_unwind(AssertUnwindSafe(|| {
            write_export(w, &snaps, &names, &mut position)
        }));
        let entity = names.get(position.entity).map_or(&[][..], Vec::as_slice);

        match written {
            Ok(Ok(())) => return,
            Ok(Err(Failure::Write)) => {}
            Ok(Err(Failure::Read { id, err })) => API_LOG.error(
                "a document cannot be read, the export was cut",
                kv![
                    "entity" => entity,
                    "id" => id.as_slice(),
                    "err" => err.to_string(),
                    "request_id" => request_id,
                ],
            ),
            Err(payload) => API_LOG.error(
                "a page cannot be read, the export was cut",
                kv![
                    "entity" => entity,
                    "err" => observe::panic_message(payload.as_ref()),
                    "request_id" => request_id,
                ],
            ),
        }

        if let Some(conn) = &conn {
            conn.close();
        }
    });
}

#[derive(Default)]
struct Position {
    entity: usize,
    sent: Option<i64>,
}

enum Failure {
    Read { id: Vec<u8>, err: BoxError },
    Write,
}

impl From<io::Error> for Failure {
    fn from(_: io::Error) -> Failure {
        Failure::Write
    }
}

fn write_export(
    w: &mut StreamWriter<'_>,
    snaps: &BTreeMap<Vec<u8>, Snapshot>,
    names: &[Vec<u8>],
    position: &mut Position,
) -> Result<(), Failure> {
    w.write_all(b"{")?;
    while let Some(name) = names.get(position.entity) {
        if position.entity > 0 {
            w.write_all(b",")?;
        }

        w.write_all(&json::marshal(name).map_err(io::Error::other)?)?;
        w.write_all(b":[")?;

        if let Some(snap) = snaps.get(name) {
            write_documents(w, name, snap, position)?;
        }

        w.write_all(b"]")?;
        w.flush()?;
        position.entity += 1;
        position.sent = None;
    }
    w.write_all(b"}")?;

    Ok(())
}

fn write_documents(
    w: &mut StreamWriter<'_>,
    entity: &[u8],
    snap: &Snapshot,
    position: &mut Position,
) -> Result<(), Failure> {
    let from = position.sent.map_or(0, |rank| rank + 1);

    walk(snap, from, |rank, d| {
        match content(&d) {
            Ok(Some(b)) => {
                if position.sent.is_some() {
                    w.write_all(b",")?;
                }
                w.write_all(&b)?;
                position.sent = Some(rank);
            }
            Ok(None) => API_LOG.warn(
                "a document stored as null was left out of the export",
                kv!["entity" => entity, "id" => d.id().as_ref()],
            ),
            Err(err) => {
                return Err(Failure::Read {
                    id: d.id().into_owned(),
                    err,
                });
            }
        }

        Ok(())
    })
}

fn walk(
    snap: &Snapshot,
    from: i64,
    mut visit: impl FnMut(i64, Doc) -> Result<(), Failure>,
) -> Result<(), Failure> {
    let mut rank = from;
    let mut visited = Ok(());
    snap.ascend(from, |d| {
        visited = visit(rank, d);
        rank += 1;
        visited.is_ok()
    });

    visited
}

fn content(d: &Doc) -> Result<Option<Arc<[u8]>>, BoxError> {
    let b = d.bytes()?;
    if *b == *b"null" {
        return Ok(None);
    }

    match ariane::decode_map(&b)? {
        Some(_) => Ok(Some(b)),
        None => Err(Box::new(NotAnObject(d.id().into_owned()))),
    }
}

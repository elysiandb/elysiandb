use std::fmt;
use std::os::unix::ffi::OsStrExt;

use crate::api;
use crate::api::storage::{
    InvalidDocument, StoredDocument, edit_entity, entity_ids, log_write_error,
    read_stored_document, try_delete_all_entities_with, write_missing_entities,
};
use crate::ariane::{Tx, Unreadable};
use crate::engine::{self, ByteFields};
use crate::gocompat::json::{self, Encode, EncodeState, Map, Value};
use crate::kv;
use crate::log;
use crate::schema::{self, SCHEMA_ENTITY, ValidationError};
use crate::security::{self, Role, SecurityError, USER_ENTITY, text};
use crate::storage;
use crate::sync::Mutex;

pub const USERNAME_FIELD: &str = "_elysiandb_core_username";
pub const ACL_ENTITY: &str = "_elysiandb_core_acl";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Permission {
    Create,
    Read,
    Update,
    Delete,
    OwningRead,
    OwningWrite,
    OwningDelete,
    OwningUpdate,
}

impl Permission {
    pub const ALL: [Permission; 8] = [
        Permission::Create,
        Permission::Read,
        Permission::Update,
        Permission::Delete,
        Permission::OwningRead,
        Permission::OwningWrite,
        Permission::OwningDelete,
        Permission::OwningUpdate,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Permission::Create => "create",
            Permission::Read => "read",
            Permission::Update => "update",
            Permission::Delete => "delete",
            Permission::OwningRead => "owning_read",
            Permission::OwningWrite => "owning_write",
            Permission::OwningDelete => "owning_delete",
            Permission::OwningUpdate => "owning_update",
        }
    }
}

pub type Permissions = [bool; 8];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AclError(pub Vec<u8>);

impl AclError {
    pub fn message(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Display for AclError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&text(&self.0))
    }
}

fn concat(parts: &[&[u8]]) -> Vec<u8> {
    parts.concat()
}

impl std::error::Error for AclError {}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Acl {
    pub username: Vec<u8>,
    pub entity: Vec<u8>,
    pub permissions: Permissions,
}

pub fn new_permissions() -> Permissions {
    [false; 8]
}

pub fn default_permissions_for_role(role: &Role) -> Permissions {
    let mut p = new_permissions();

    if role.is_admin() {
        return [true; 8];
    }

    p[Permission::OwningRead as usize] = true;
    p[Permission::OwningWrite as usize] = true;
    p[Permission::OwningDelete as usize] = true;
    p[Permission::OwningUpdate as usize] = true;

    p
}

impl Acl {
    pub fn to_data_map(&self) -> Map {
        let mut perms = Map::new();
        for p in Permission::ALL {
            perms.insert(
                p.name().to_string(),
                Value::Bool(self.permissions[p as usize]),
            );
        }

        let id = get_acl_entity_id(&self.username, &self.entity);

        let mut m = Map::new();
        m.insert("id".to_string(), Value::String(text(&id)));
        m.insert("username".to_string(), Value::String(text(&self.username)));
        m.insert("entity".to_string(), Value::String(text(&self.entity)));
        m.insert("permissions".to_string(), Value::Object(perms));
        m
    }

    pub fn can(&self, p: Permission) -> bool {
        self.permissions[p as usize]
    }

    pub fn grant(&mut self, p: Permission) {
        self.permissions[p as usize] = true;
    }

    pub fn revoke(&mut self, p: Permission) {
        self.permissions[p as usize] = false;
    }
}

impl Encode for Acl {
    fn encode(&self, e: &mut EncodeState) -> Result<(), json::Error> {
        let mut first = true;
        e.write_field_name(&mut first, "username");
        e.write_string(&self.username);
        e.write_field_name(&mut first, "entity");
        e.write_string(&self.entity);
        e.write_field_name(&mut first, "permissions");
        e.write_byte(b'{');
        for (i, allowed) in self.permissions.iter().enumerate() {
            if i > 0 {
                e.write_byte(b',');
            }
            e.write_string(i.to_string().as_bytes());
            e.write_byte(b':');
            e.write_bool(*allowed);
        }
        e.write_byte(b'}');
        e.end_struct(first);
        Ok(())
    }
}

fn field_schema(kind: &str) -> Value {
    let mut m = Map::new();
    m.insert("type".to_string(), Value::String(kind.to_string()));
    m.insert("required".to_string(), Value::Bool(true));
    Value::Object(m)
}

pub fn acl_entity_schema() -> Map {
    let mut permissions = Map::new();
    for p in Permission::ALL {
        permissions.insert(p.name().to_string(), field_schema("boolean"));
    }

    let mut permissions_field = Map::new();
    permissions_field.insert("type".to_string(), Value::String("object".to_string()));
    permissions_field.insert("required".to_string(), Value::Bool(true));
    permissions_field.insert("fields".to_string(), Value::Object(permissions));

    let mut m = Map::new();
    m.insert("username".to_string(), field_schema("string"));
    m.insert("entity".to_string(), field_schema("string"));
    m.insert("permissions".to_string(), Value::Object(permissions_field));
    m
}

pub fn init_acl_storage() {
    if !engine::entity_type_exists(ACL_ENTITY.as_bytes()) {
        engine::add_entity_type(ACL_ENTITY.as_bytes());
    }

    let current = engine::get_entity_schema(ACL_ENTITY.as_bytes());
    if !schema::is_manual_schema(ACL_ENTITY.as_bytes(), current.as_ref()) {
        engine::update_entity_schema(ACL_ENTITY.as_bytes(), &acl_entity_schema());
    }
}

static LAST_SIGNATURE: Mutex<Option<Vec<u8>>> = Mutex::new(None);

fn acl_signature() -> Vec<u8> {
    let Some(e) = storage::engine() else {
        return Vec::new();
    };

    let version = |entity: &[u8]| {
        let snap = e.snapshot(entity);
        format!("{}.{}", snap.generation(), snap.version())
    };

    let mut sig = e.folder().as_os_str().as_bytes().to_vec();
    for entity in [USER_ENTITY, ACL_ENTITY, SCHEMA_ENTITY] {
        sig.push(b'|');
        sig.extend_from_slice(version(entity.as_bytes()).as_bytes());
    }
    sig.push(b'|');
    for (i, t) in e.types().iter().enumerate() {
        if i > 0 {
            sig.push(0);
        }
        sig.extend_from_slice(t);
    }

    sig
}

pub fn init_acl() -> Result<(), AclError> {
    if !security::user_authentication_is_enabled() {
        return Ok(());
    }

    let sig = acl_signature();
    if !sig.is_empty() && LAST_SIGNATURE.lock().as_deref() == Some(sig.as_slice()) {
        return Ok(());
    }

    init_acl_storage();

    let (acls, every_account_read) = default_acls();

    let stored = match save_acl_list(&acls) {
        Ok(stored) => stored,
        Err(err) => {
            log::error(
                "cannot create the default ACLs",
                kv!["component" => "acl", "err" => err.message()],
            );
            return Err(err);
        }
    };

    if every_account_read && stored {
        *LAST_SIGNATURE.lock() = Some(sig);
    }

    Ok(())
}

fn save_acl_list(acls: &[Acl]) -> Result<bool, AclError> {
    let (acls, ids): (Vec<&Acl>, Vec<Vec<u8>>) = acls
        .iter()
        .map(|a| (a, get_acl_entity_id(&a.username, &a.entity)))
        .filter(|(_, id)| !engine::entity_exists(ACL_ENTITY.as_bytes(), id))
        .unzip();
    if ids.is_empty() {
        return Ok(true);
    }

    let (refused, stored) = write_missing_entities(ACL_ENTITY.as_bytes(), &ids, |at| {
        (acls[at].to_data_map(), acl_fields(acls[at]))
    });
    if refused.is_empty() {
        return Ok(stored);
    }

    let errs: Vec<Vec<u8>> = refused
        .iter()
        .map(|(at, errors)| invalid_acl(acls[*at], errors).0)
        .collect();

    Err(AclError(errs.join(&b'\n')))
}

fn acl_fields(a: &Acl) -> ByteFields {
    ByteFields::id(&get_acl_entity_id(&a.username, &a.entity))
        .with("username", &a.username)
        .with("entity", &a.entity)
}

fn invalid_acl(a: &Acl, errors: &[ValidationError]) -> AclError {
    let messages: Vec<String> = errors.iter().map(|e| e.to_error().to_string()).collect();

    AclError(concat(&[
        b"unable to write the ACL of ",
        &a.username,
        b" on ",
        &a.entity,
        b": ",
        messages.join("; ").as_bytes(),
    ]))
}

fn write_acl(a: &Acl) -> Result<(), AclError> {
    let validation_errors =
        engine::write_entity_bytes(ACL_ENTITY.as_bytes(), &mut a.to_data_map(), &acl_fields(a));
    if validation_errors.is_empty() {
        return Ok(());
    }

    Err(invalid_acl(a, &validation_errors))
}

fn write_selected_acl(
    a: &Acl,
    unclaimed: Option<&[u8]>,
) -> Result<Result<(), AclError>, SecurityError> {
    if unclaimed.is_none() {
        return Ok(write_acl(a));
    }

    let id = get_acl_entity_id(&a.username, &a.entity);
    if matches!(
        read_stored_document(ACL_ENTITY.as_bytes(), &id),
        StoredDocument::Damaged(_)
    ) {
        if let Some(name) =
            unclaimed.filter(|name| engine::entity_exists(USER_ENTITY.as_bytes(), name))
        {
            return Err(SecurityError::AmbiguousName(name.to_vec()));
        }

        return Ok(write_acl(a));
    }

    let written = edit_entity(ACL_ENTITY.as_bytes(), &id, |tx, _| {
        security::keep_unclaimed(tx, unclaimed)?;

        Ok((a.to_data_map(), acl_fields(a)))
    });
    let Err(err) = written else {
        return Ok(Ok(()));
    };
    let err = match err.downcast::<SecurityError>() {
        Ok(refusal) => return Err(*refusal),
        Err(err) => err,
    };
    if let Some(InvalidDocument(errors)) = err.downcast_ref() {
        return Ok(Err(invalid_acl(a, errors)));
    }

    log_write_error("write", ACL_ENTITY.as_bytes(), Err(err));

    Ok(Ok(()))
}

fn string_of<'a>(data: &'a Map, key: &str) -> Option<&'a str> {
    match data.get(key) {
        Some(Value::String(s)) => Some(s),
        _ => None,
    }
}

pub fn generate_acl_fo_allr_entities() -> Vec<Acl> {
    default_acls().0
}

fn readable_users() -> (Vec<Map>, bool) {
    let mut users = Vec::new();
    if security::init_basic_users_storage().is_err() {
        return (users, false);
    }

    let mut every_account_read = true;
    let mut found = Vec::new();
    if let Some(e) = storage::engine() {
        e.snapshot(USER_ENTITY.as_bytes()).ascend(0, |doc| {
            match api::decode_stored(&doc) {
                Ok(Some(user)) => found.push((doc.id().into_owned(), user)),
                Ok(None) => {}
                Err(_) => every_account_read = false,
            }
            true
        });
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    users.extend(found.into_iter().map(|(_, user)| user));

    (users, every_account_read)
}

fn default_acls() -> (Vec<Acl>, bool) {
    let mut acls = Vec::new();

    let (users, every_account_read) = readable_users();

    let entities = engine::list_public_entity_types();

    for user in &users {
        let (Some(username), Some(role)) = (string_of(user, "username"), string_of(user, "role"))
        else {
            continue;
        };

        let role = Role::new(role);

        for entity in &entities {
            acls.push(Acl {
                username: username.as_bytes().to_vec(),
                entity: entity.clone(),
                permissions: default_permissions_for_role(&role),
            });
        }
    }

    (acls, every_account_read)
}

pub fn get_acl_entity_id(username: &[u8], entity: &[u8]) -> Vec<u8> {
    let mut id = Vec::with_capacity(username.len() + 2 + entity.len());
    id.extend_from_slice(username);
    id.extend_from_slice(b"::");
    id.extend_from_slice(entity);
    id
}

pub fn get_acl_entity_for_username(
    entity: &[u8],
    username: &[u8],
) -> Result<Option<Acl>, Unreadable> {
    let id = get_acl_entity_id(username, entity);
    let Some(doc) = storage::engine().and_then(|e| e.snapshot(ACL_ENTITY.as_bytes()).get(&id))
    else {
        return Ok(None);
    };

    let Some(data) = api::decode_stored(&doc)? else {
        return Ok(Some(Acl {
            username: username.to_vec(),
            entity: entity.to_vec(),
            permissions: new_permissions(),
        }));
    };

    let mut acl = Acl {
        username: string_of(&data, "username")
            .unwrap_or_default()
            .as_bytes()
            .to_vec(),
        entity: string_of(&data, "entity")
            .unwrap_or_default()
            .as_bytes()
            .to_vec(),
        permissions: new_permissions(),
    };

    if let Some(Value::Object(perms)) = data.get("permissions") {
        for (k, v) in perms {
            if let (Some(p), Value::Bool(allowed)) = (string_to_permission(k), v) {
                acl.permissions[p as usize] = *allowed;
            }
        }
    }

    Ok(Some(acl))
}

pub fn update_acl_entity_for_username(
    entity: &[u8],
    username: &[u8],
    permissions: Permissions,
) -> Result<(), AclError> {
    write_acl(&updated_acl(entity, username, permissions)?)
}

pub fn update_selected_acl(
    entity: &[u8],
    username: &[u8],
    permissions: Permissions,
    unclaimed: Option<&[u8]>,
) -> Result<Result<(), AclError>, SecurityError> {
    match updated_acl(entity, username, permissions) {
        Ok(acl) => write_selected_acl(&acl, unclaimed),
        Err(err) => Ok(Err(err)),
    }
}

fn updated_acl(entity: &[u8], username: &[u8], permissions: Permissions) -> Result<Acl, AclError> {
    let existing = match get_acl_entity_for_username(entity, username) {
        Ok(Some(mut existing)) => {
            existing.permissions = permissions;
            existing
        }
        Ok(None) => {
            return Err(AclError(concat(&[
                b"ACL does not exist for username ",
                username,
                b" and entity ",
                entity,
            ])));
        }
        Err(_) => Acl {
            username: username.to_vec(),
            entity: entity.to_vec(),
            permissions,
        },
    };

    Ok(existing)
}

pub fn string_to_permission(s: &str) -> Option<Permission> {
    Permission::ALL.into_iter().find(|p| p.name() == s)
}

pub(crate) fn delete_user_acls_in(tx: &mut Tx<'_>, username: &[u8]) -> bool {
    let prefix = get_acl_entity_id(username, b"");
    let owner = text(username);
    for id in entity_ids(ACL_ENTITY.as_bytes()) {
        if !id.starts_with(&prefix) {
            continue;
        }
        match read_stored_document(ACL_ENTITY.as_bytes(), &id) {
            StoredDocument::ReadFailed(_) => return false,
            StoredDocument::Absent => {}
            StoredDocument::Readable(right) if string_of(&right, "username").is_some() => {
                let Some(data) = tx.read(ACL_ENTITY.as_bytes(), &id) else {
                    continue;
                };
                if string_of(&data, "username").is_some_and(|found| found == owner) {
                    tx.delete(ACL_ENTITY.as_bytes(), &id);
                }
            }
            _ => {
                if engine::entity_type_exists(&id[prefix.len()..]) {
                    tx.exists(ACL_ENTITY.as_bytes(), &id);
                    tx.delete(ACL_ENTITY.as_bytes(), &id);
                }
            }
        }
    }

    true
}

pub fn delete_entities_with_acls(entity: &[u8]) -> bool {
    try_delete_all_entities_with(entity, |tx| {
        for username in entity_ids(security::USER_ENTITY.as_bytes()) {
            let id = get_acl_entity_id(&username, entity);
            if tx.exists(ACL_ENTITY.as_bytes(), &id) {
                tx.delete(ACL_ENTITY.as_bytes(), &id);
            }
        }
    })
}

pub fn reset_acl_entity_to_default(entity: &[u8], username: &[u8]) -> Result<(), AclError> {
    write_acl(&default_acl(entity, username)?)
}

pub fn reset_selected_acl(
    entity: &[u8],
    username: &[u8],
    unclaimed: Option<&[u8]>,
) -> Result<Result<(), AclError>, SecurityError> {
    match default_acl(entity, username) {
        Ok(acl) => write_selected_acl(&acl, unclaimed),
        Err(err) => Ok(Err(err)),
    }
}

fn default_acl(entity: &[u8], username: &[u8]) -> Result<Acl, AclError> {
    let user = api::read_document(USER_ENTITY.as_bytes(), username)
        .map_err(|_| AclError(concat(&[b"user ", username, b" cannot be read"])))?;

    let role = user.as_ref().and_then(|user| {
        match (string_of(user, "username"), string_of(user, "role")) {
            (Some(u), Some(r)) if u.as_bytes() == username => Some(Role::new(r)),
            _ => None,
        }
    });

    let Some(role) = role else {
        return Err(AclError(concat(&[b"user ", username, b" not found"])));
    };

    let permissions = default_permissions_for_role(&role);

    let existing = match get_acl_entity_for_username(entity, username) {
        Ok(Some(mut existing)) => {
            existing.permissions = permissions;
            existing
        }
        Ok(None) | Err(_) => Acl {
            username: username.to_vec(),
            entity: entity.to_vec(),
            permissions,
        },
    };

    Ok(existing)
}

use crate::api;
use crate::ariane::Unreadable;
use crate::engine;
use crate::globals::CORE_FIELDS_PREFIX;
use crate::gocompat::json::{Map, Value};
use crate::security::{self, Role};
use crate::storage::deep_copy_document;

use super::init::{
    Acl, Permission, USERNAME_FIELD, default_permissions_for_role, get_acl_entity_for_username,
    init_acl,
};

pub fn can_create_entity(username: &[u8], entity: &[u8]) -> Result<bool, Unreadable> {
    if !security::user_authentication_is_enabled() {
        return Ok(true);
    }

    if let Some(acl) = get_acl_entity_for_username(entity, username)? {
        return Ok(acl.can(Permission::Create));
    }

    if entity.starts_with(CORE_FIELDS_PREFIX.as_bytes()) {
        return Ok(false);
    }

    if !engine::entity_type_exists(entity) {
        return Ok(role_can_create(username));
    }

    if init_acl().is_err() {
        return Ok(false);
    }

    let acl = get_acl_entity_for_username(entity, username)?;

    Ok(acl.is_some_and(|acl| acl.can(Permission::Create)))
}

fn role_can_create(username: &[u8]) -> bool {
    let Ok(user) = security::get_basic_user_by_username(username) else {
        return false;
    };

    let role = match user.get("role") {
        Some(Value::String(role)) => role.as_str(),
        _ => "",
    };

    default_permissions_for_role(&Role::new(role))[Permission::Create as usize]
}

fn string_of<'a>(data: &'a Map, key: &str) -> Option<&'a str> {
    match data.get(key) {
        Some(Value::String(s)) => Some(s),
        _ => None,
    }
}

fn owner_of(data: &Map) -> Option<&str> {
    string_of(data, USERNAME_FIELD).filter(|owner| !owner.is_empty())
}

pub fn can_write_entity(username: &[u8], entity: &[u8], data: &Map) -> Result<bool, Unreadable> {
    can_write_list_of_entities(username, entity, std::slice::from_ref(data))
}

pub fn can_write_list_of_entities(
    username: &[u8],
    entity: &[u8],
    list: &[Map],
) -> Result<bool, Unreadable> {
    if !security::user_authentication_is_enabled() {
        return Ok(true);
    }

    if !can_create_entity(username, entity)? {
        return Ok(false);
    }

    for item in list {
        let id = match string_of(item, "id") {
            Some(id) if !id.is_empty() && engine::entity_exists(entity, id.as_bytes()) => id,
            _ => continue,
        };

        if !can_update_entity(username, entity, id.as_bytes(), item)? {
            return Ok(false);
        }
    }

    Ok(true)
}

pub fn can_write_nested_entities(username: &[u8], data: &Map) -> Result<bool, Unreadable> {
    can_write_nested_entities_of_list(username, std::slice::from_ref(data))
}

pub fn can_write_nested_entities_of_list(
    username: &[u8],
    list: &[Map],
) -> Result<bool, Unreadable> {
    if !security::user_authentication_is_enabled() {
        return Ok(true);
    }

    for item in list {
        let mut copy = deep_copy_document(item);
        for mut sub in api::extract_sub_entities(b"", &mut copy) {
            let entity = match sub.remove("@entity").as_ref() {
                Some(Value::String(entity)) => entity.clone(),
                _ => String::new(),
            };
            sub.remove(USERNAME_FIELD);

            if !can_write_nested_entity(username, entity.as_bytes(), &sub)? {
                return Ok(false);
            }
        }
    }

    Ok(true)
}

fn can_write_nested_entity(username: &[u8], entity: &[u8], sub: &Map) -> Result<bool, Unreadable> {
    match string_of(sub, "id") {
        Some(id) if !id.is_empty() && engine::entity_exists(entity, id.as_bytes()) => {
            can_update_entity(username, entity, id.as_bytes(), sub)
        }
        _ => can_create_entity(username, entity),
    }
}

pub fn can_delete_entity(username: &[u8], entity: &[u8], data: &Map) -> Result<bool, Unreadable> {
    if !security::user_authentication_is_enabled() {
        return Ok(true);
    }

    let Some(acl) = get_acl_entity_for_username(entity, username)? else {
        return Ok(false);
    };

    if acl.can(Permission::Delete) {
        return Ok(true);
    }

    let Some(owner) = owner_of(data) else {
        return Ok(false);
    };

    Ok(acl.can(Permission::OwningDelete) && owner.as_bytes() == username)
}

pub fn can_delete_unreadable(
    username: &[u8],
    entity: &[u8],
    document: Unreadable,
) -> Result<bool, Unreadable> {
    if !security::user_authentication_is_enabled() {
        return Ok(true);
    }

    let Some(acl) = get_acl_entity_for_username(entity, username)? else {
        return Ok(false);
    };

    if acl.can(Permission::Delete) {
        return Ok(true);
    }

    if acl.can(Permission::OwningDelete) {
        return Err(document);
    }

    Ok(false)
}

pub fn can_update_entity(
    username: &[u8],
    entity: &[u8],
    id: &[u8],
    updates: &Map,
) -> Result<bool, Unreadable> {
    if !security::user_authentication_is_enabled() {
        return Ok(true);
    }

    let Some(acl) = get_acl_entity_for_username(entity, username)? else {
        return Ok(false);
    };

    if acl.can(Permission::Update) {
        return Ok(true);
    }

    can_owning_update(&acl, entity, id, username, updates)
}

pub fn can_update_list_of_entities(
    username: &[u8],
    entity: &[u8],
    updates: &[Map],
) -> Result<bool, Unreadable> {
    if !security::user_authentication_is_enabled() {
        return Ok(true);
    }

    let Some(acl) = get_acl_entity_for_username(entity, username)? else {
        return Ok(false);
    };

    if acl.can(Permission::Update) {
        return Ok(true);
    }

    for item in updates {
        let Some(id) = string_of(item, "id").filter(|id| !id.is_empty()) else {
            return Ok(false);
        };

        if !can_owning_update(&acl, entity, id.as_bytes(), username, item)? {
            return Ok(false);
        }
    }

    Ok(true)
}

fn can_owning_update(
    acl: &Acl,
    entity: &[u8],
    id: &[u8],
    username: &[u8],
    updates: &Map,
) -> Result<bool, Unreadable> {
    if !acl.can(Permission::OwningUpdate) {
        return Ok(false);
    }

    let keeps_the_owner = match updates.get(USERNAME_FIELD) {
        None => true,
        Some(Value::String(new_owner)) => new_owner.as_bytes() == username,
        Some(_) => false,
    };
    if !keeps_the_owner {
        return Ok(false);
    }

    let existing = api::read_document(entity, id)?.unwrap_or_default();

    Ok(owner_of(&existing).is_some_and(|owner| owner.as_bytes() == username))
}

pub fn can_read_entity(username: &[u8], entity: &[u8], data: &Map) -> Result<bool, Unreadable> {
    if !security::user_authentication_is_enabled() {
        return Ok(true);
    }

    let Some(acl) = get_acl_entity_for_username(entity, username)? else {
        return Ok(false);
    };

    if acl.can(Permission::Read) {
        return Ok(true);
    }

    let Some(owner) = owner_of(data) else {
        return Ok(false);
    };

    Ok(acl.can(Permission::OwningRead) && owner.as_bytes() == username)
}

pub fn filter_list_of_entities(
    username: &[u8],
    entity: &[u8],
    mut data: Vec<Map>,
) -> Result<Vec<Map>, Unreadable> {
    if !security::user_authentication_is_enabled() {
        return Ok(data);
    }

    let Some(acl) = get_acl_entity_for_username(entity, username)? else {
        return Ok(Vec::new());
    };

    if acl.can(Permission::Read) {
        return Ok(data);
    }

    let owning_read = acl.can(Permission::OwningRead);
    data.retain(|item| owning_read && owned_by(item, username));

    Ok(data)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadMode {
    ReadAll,
    ReadNone,
    ReadOwned,
}

pub fn read_mode_for(username: &[u8], entity: &[u8]) -> Result<ReadMode, Unreadable> {
    if !security::user_authentication_is_enabled() {
        return Ok(ReadMode::ReadAll);
    }

    let Some(acl) = get_acl_entity_for_username(entity, username)? else {
        return Ok(ReadMode::ReadNone);
    };

    if acl.can(Permission::Read) {
        return Ok(ReadMode::ReadAll);
    }

    if acl.can(Permission::OwningRead) {
        return Ok(ReadMode::ReadOwned);
    }

    Ok(ReadMode::ReadNone)
}

pub fn owned_by(data: &Map, username: &[u8]) -> bool {
    owner_of(data).is_some_and(|owner| owner.as_bytes() == username)
}

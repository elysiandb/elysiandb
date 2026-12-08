use crate::api;
use crate::hook;

use super::list::hooks_enabled;

const API_PREFIX: &[u8] = b"/api/";
const QUERY_PATH: &[u8] = b"/api/query";
const NOT_DOCUMENTS: [&[u8]; 7] = [
    b"export",
    b"backup",
    b"entity",
    b"security",
    b"acl",
    b"hook",
    b"tx",
];

pub fn admission_permits() -> usize {
    api::lane_slots().saturating_add(1)
}

pub fn admission_route(raw: &[u8]) -> bool {
    let Some((method, target)) = request_line(raw) else {
        return false;
    };

    let path = target_path(target);
    match method {
        b"POST" => path == QUERY_PATH,
        b"GET" | b"HEAD" => path.strip_prefix(API_PREFIX).is_some_and(may_take_a_slot),
        _ => false,
    }
}

pub fn stops_when_abandoned(raw: &[u8]) -> bool {
    let Some((method, target)) = request_line(raw) else {
        return false;
    };

    let path = target_path(target);
    match method {
        b"POST" => path == QUERY_PATH,
        b"GET" | b"HEAD" => path.strip_prefix(API_PREFIX).is_some_and(reads_documents),
        _ => false,
    }
}

fn reads_documents(rest: &[u8]) -> bool {
    let mut parts = rest.split(|&c| c == b'/');
    let entity = parts.next().unwrap_or_default();
    let id = parts.next();
    if parts.next().is_some() || entity.is_empty() || NOT_DOCUMENTS.contains(&entity) {
        return false;
    }

    !matches!(id, Some(b"count" | b"schema"))
}

fn may_take_a_slot(rest: &[u8]) -> bool {
    let mut parts = rest.split(|&c| c == b'/');
    let entity = parts.next().unwrap_or_default();
    let Some(id) = parts.next() else {
        return entity != b"export" && entity != b"backup";
    };
    if parts.next().is_some() {
        return false;
    }
    if id.is_empty() {
        return true;
    }

    hooks_enabled()
        && (entity.contains(&b'%')
            || std::str::from_utf8(entity).is_ok_and(hook::declares_post_read_hooks))
}

fn request_line(raw: &[u8]) -> Option<(&[u8], &[u8])> {
    let mut rest = raw;
    let line = loop {
        let end = rest.iter().position(|&c| c == b'\n')?;
        let line = &rest[..end];
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        rest = &rest[end + 1..];
        if !line.is_empty() {
            break line;
        }
    };

    let space = line.iter().position(|&c| c == b' ')?;
    let method = &line[..space];
    let after = &line[space + 1..];
    let last = after.iter().rposition(|&c| c == b' ')?;

    Some((method, &after[..last]))
}

fn target_path(target: &[u8]) -> &[u8] {
    let mut uri = target;
    if let Some(n) = uri.windows(2).position(|w| w == b"//")
        && !uri[..n].contains(&b'/')
    {
        let rest = &uri[n + 2..];
        uri = match rest.iter().position(|&c| matches!(c, b'/' | b'?' | b'#')) {
            Some(i) if rest[i] == b'/' => &rest[i..],
            _ => b"/",
        };
    }

    let end = uri
        .iter()
        .position(|&c| c == b'?' || c == b'#')
        .unwrap_or(uri.len());

    &uri[..end]
}

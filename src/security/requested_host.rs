use std::net::{IpAddr, Ipv6Addr};

use crate::httpd::RequestCtx;

use super::login_source::parse_ip;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RequestedHost {
    Absent,
    Address(IpAddr),
    Name(Vec<u8>),
}

pub fn requested_host(ctx: &RequestCtx) -> RequestedHost {
    read_host(ctx.request.header.host())
}

pub fn read_host(value: &[u8]) -> RequestedHost {
    let value = value.trim_ascii();
    if let Some(ip) = parse_ip(value) {
        return RequestedHost::Address(ip);
    }

    let host = match value.strip_prefix(b"[") {
        Some(rest) => bracketed_address(rest).unwrap_or(value),
        None => without_port(value),
    };
    let host = host.strip_suffix(b".").unwrap_or(host);
    if host.is_empty() {
        return RequestedHost::Absent;
    }

    let name = host.to_ascii_lowercase();
    match parse_ip(&name) {
        Some(ip) => RequestedHost::Address(ip),
        None => RequestedHost::Name(name),
    }
}

fn is_port_suffix(rest: &[u8]) -> bool {
    match rest.strip_prefix(b":") {
        Some(port) => port.iter().all(u8::is_ascii_digit),
        None => rest.is_empty(),
    }
}

fn bracketed_address(rest: &[u8]) -> Option<&[u8]> {
    let end = rest.iter().position(|&c| c == b']')?;
    if !is_port_suffix(&rest[end + 1..]) {
        return None;
    }

    let address = rest[..end].split(|&c| c == b'%').next()?;
    std::str::from_utf8(address)
        .ok()?
        .parse::<Ipv6Addr>()
        .ok()?;

    Some(address)
}

fn without_port(value: &[u8]) -> &[u8] {
    match value.iter().position(|&c| c == b':') {
        Some(at) if is_port_suffix(&value[at..]) => &value[..at],
        _ => value,
    }
}

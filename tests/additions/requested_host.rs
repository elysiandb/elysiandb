use std::net::IpAddr;

use elysiandb::httpd::RequestCtx;
use elysiandb::security::{RequestedHost, read_host, requested_host};

use crate::allowed_hosts::{DOMAIN, EVERY_ADDRESS, LOCAL, REFUSAL, listed, start};

fn address(text: &str) -> RequestedHost {
    RequestedHost::Address(text.parse::<IpAddr>().expect("address"))
}

fn name(text: &str) -> RequestedHost {
    RequestedHost::Name(text.as_bytes().to_vec())
}

fn requested(header: &str, target: &str) -> RequestedHost {
    let mut ctx = RequestCtx::new();
    ctx.request.set_request_uri(target);
    ctx.request.header.set_host(header);
    requested_host(&ctx)
}

#[test]
fn requested_host_reads_names_addresses_and_ports() {
    let cases = [
        ("", RequestedHost::Absent),
        ("  ", RequestedHost::Absent),
        (":8089", RequestedHost::Absent),
        ("localhost", name("localhost")),
        ("LocalHost:8089", name("localhost")),
        (" db.example.com ", name("db.example.com")),
        ("DB.Example.COM", name("db.example.com")),
        ("db.example.com.", name("db.example.com")),
        ("db.example.com.:8089", name("db.example.com")),
        ("db.example.com..", name("db.example.com.")),
        ("db.example.com:", name("db.example.com")),
        ("db.example.com:http", name("db.example.com:http")),
        ("127.0.0.1", address("127.0.0.1")),
        ("127.0.0.1:8089", address("127.0.0.1")),
        ("127.0.0.1.", address("127.0.0.1")),
        ("127.0.0.1.example.com", name("127.0.0.1.example.com")),
        ("127.1", name("127.1")),
        ("0.0.0.0:8089", address("0.0.0.0")),
        ("::1", address("::1")),
        ("[::1]", address("::1")),
        ("[::1]:8089", address("::1")),
        ("[FE80::1%25en0]:8089", address("fe80::1")),
        ("::ffff:192.0.2.1", address("192.0.2.1")),
        ("[::ffff:192.0.2.1]:80", address("192.0.2.1")),
        ("[::1].example.com", name("[::1].example.com")),
        ("[db.example.com]", name("[db.example.com]")),
    ];
    for (value, want) in cases {
        assert_eq!(read_host(value.as_bytes()), want, "{value:?}");
    }
}

#[test]
fn an_upper_case_localhost_with_its_port_is_the_name_localhost() {
    assert_eq!(requested("LOCALHOST:8089", "/kv/a"), name("localhost"));
}

#[test]
fn a_bracketed_loopback_address_with_its_port_is_that_address() {
    assert_eq!(requested("[::1]:8089", "/kv/a"), address("::1"));
}

#[test]
fn requested_host_comes_from_the_host_header_whatever_the_target() {
    let cases = [
        ("db.example.com:8089", "/kv/a", name("db.example.com")),
        ("", "/kv/a", RequestedHost::Absent),
        ("localhost", "http://db.example.com/kv/a", name("localhost")),
        (
            "db.example.com",
            "HTTPS://LocalHost:8089/kv/a",
            name("db.example.com"),
        ),
        (
            "db.example.com",
            "//localhost/kv/a?x=://",
            name("db.example.com"),
        ),
        (
            "localhost",
            "//db.example.com/kv/a?x=://",
            name("localhost"),
        ),
    ];
    for (header, target, want) in cases {
        assert_eq!(requested(header, target), want, "{header:?} {target}");
    }

    let s = start(EVERY_ADDRESS, listed(&[]));
    let refused = s.get("http://localhost/kv/a", DOMAIN);
    assert_eq!((refused.status, refused.body.as_str()), (403, REFUSAL));

    let local = s.get("/kv/a", LOCAL);
    let accepted = s.get("http://db.example.com/kv/a", LOCAL);
    assert_ne!(accepted.status, 403, "{}", accepted.body);
    assert_eq!((accepted.status, accepted.body), (local.status, local.body));
}

use elysiandb::acl::{self, Acl, Permission};
use elysiandb::api;
use elysiandb::ariane::decode_map;
use elysiandb::configuration::Config;
use elysiandb::gocompat::json::{self, Map, Value, is_canonical_object};
use elysiandb::gocompat::time::Duration;
use elysiandb::httpd::{Request, RequestCtx};
use elysiandb::security;
use elysiandb::storage;
use elysiandb::transport::http::api as api_controller;

const ITEMS: &str = "items";
const OWNER_FIELD: &str = "_elysiandb_core_username";

struct Read {
    status: u16,
    body: Vec<u8>,
    content_type: String,
    cache: String,
}

fn get_as(user: &str, id: &str, query: &str) -> Read {
    let mut req = Request::new();
    req.set_request_uri(format!("/api/{ITEMS}/{id}{query}"));
    req.header.set_method("GET");
    let mut ctx = RequestCtx::new();
    ctx.init(&req, None);
    ctx.set_param("entity", ITEMS);
    ctx.set_param("id", id);
    ctx.set_user_value(security::USERNAME_KEY, user.as_bytes().to_vec());
    api_controller::get_by_id_controller(&mut ctx);
    let body = ctx.response.body().to_vec();
    let header = |name: &str| String::from_utf8_lossy(ctx.response.header.peek(name)).into_owned();

    Read {
        status: ctx.response.status_code(),
        body,
        content_type: header("Content-Type"),
        cache: header("X-Elysian-Cache"),
    }
}

fn get(id: &str) -> Read {
    get_as("", id, "")
}

fn setup(edit: impl FnOnce(&mut Config)) -> crate::hook::Setup {
    crate::hook::setup_with(|cfg| {
        cfg.api.hooks.enabled = false;
        cfg.api.schema.enabled = false;
        cfg.api.cache.enabled = false;
        edit(cfg);
    })
}

fn put_raw(id: &str, raw: &[u8]) {
    let Some(e) = storage::engine() else {
        panic!("the storage engine is not open");
    };
    let doc = decode_map(raw).ok().flatten();
    e.update(|tx| tx.put_bytes(ITEMS.as_bytes(), id.as_bytes(), raw.to_vec(), doc.clone()))
        .unwrap_or_else(|err| panic!("the write failed: {err}"));
}

fn decoded_and_encoded_again(raw: &[u8]) -> Vec<u8> {
    let doc =
        decode_map(raw).unwrap_or_else(|err| panic!("{}: {err}", String::from_utf8_lossy(raw)));
    json::marshal(&doc.unwrap_or_default()).unwrap_or_else(|err| panic!("{err}"))
}

fn deep(levels: usize) -> Vec<u8> {
    format!("{{\"a\":{}{}}}", "[".repeat(levels), "]".repeat(levels)).into_bytes()
}

fn sent_as_stored() -> Vec<Vec<u8>> {
    let texts = [
        r#"{}"#,
        r#"{"id":"a","name":"x"}"#,
        r#"{"a":0,"b":-1,"c":999999999999999,"d":-0,"e":100}"#,
        r#"{"a":1.5,"b":-0.000001,"c":0.1,"d":123456.789,"e":99999999999999.9,"f":0.000001}"#,
        r#"{"a":"\"\\\b\f\n\r\t","b":"\u003c\u003e\u0026\u2028\u2029"}"#,
        "{\"a\":\"\u{e9}\u{20ac}\u{1f600}\u{fffd}\u{7f}\",\"\u{e9}\":\"/\"}",
        r#"{"a":{"b":[1,{"c":[]},{}],"d":null},"e":true,"f":false}"#,
        r#"{"A":1,"a":2,"aa":3,"b":4}"#,
    ];
    let mut docs: Vec<Vec<u8>> = texts.iter().map(|t| t.as_bytes().to_vec()).collect();
    docs.push(deep(63));
    docs
}

fn decoded_before_sending() -> Vec<Vec<u8>> {
    let texts = [
        r#"{"b":1,"a":2}"#,
        r#"{"a":1,"a":2}"#,
        r#"{"a": 1}"#,
        "{\"a\":1}\n",
        r#"{"a":1.0}"#,
        r#"{"a":1E5}"#,
        r#"{"a":1e5}"#,
        r#"{"a":1e-07}"#,
        r#"{"a":1e+21}"#,
        r#"{"a":1e-7}"#,
        r#"{"a":9007199254740992}"#,
        r#"{"a":0.30000000000000004}"#,
        r#"{"a":0.0000001}"#,
        r#"{"a":1.50}"#,
        r#"{"a":0.0}"#,
        r#"{"a":9007199254740993}"#,
        r#"{"a":100000000000000000000000}"#,
        r#"{"a":"\u0008"}"#,
        r#"{"a":"\u000c"}"#,
        r#"{"a":"\u001f"}"#,
        r#"{"a":"\/"}"#,
        r#"{"a":"\u00e9"}"#,
        r#"{"a":"\ufffd"}"#,
        r#"{"a":"\u003C"}"#,
        r#"{"a":"<>&"}"#,
        r#"{"a<b":1}"#,
        r#"{"a\u003cb":1}"#,
        "{\"a\":\"\u{2028}\u{2029}\"}",
    ];
    let mut docs: Vec<Vec<u8>> = texts.iter().map(|t| t.as_bytes().to_vec()).collect();
    docs.push(b"{\"a\":\"\xff\"}".to_vec());
    docs.push(b"{\"\xc3\":1}".to_vec());
    docs.push(deep(70));
    docs
}

#[test]
fn test_a_document_is_read_as_if_it_had_been_decoded_and_encoded_again() {
    let _setup = setup(|_| {});
    let kept = sent_as_stored().into_iter().map(|raw| (raw, true));
    let decoded = decoded_before_sending().into_iter().map(|raw| (raw, false));
    for (i, (raw, as_stored)) in kept.chain(decoded).enumerate() {
        let shown = String::from_utf8_lossy(&raw).into_owned();
        assert_eq!(is_canonical_object(&raw), as_stored, "{shown}");
        let expected = decoded_and_encoded_again(&raw);
        if as_stored {
            assert_eq!(expected, raw, "{shown}");
        }

        let id = format!("d{i}");
        put_raw(&id, &raw);
        let read = get(&id);
        assert_eq!(read.status, 200, "{shown}");
        assert_eq!(
            String::from_utf8_lossy(&read.body),
            String::from_utf8_lossy(&expected),
            "{shown}"
        );
        assert_eq!(read.body, expected, "{shown}");
        assert_eq!(read.content_type, "application/json", "{shown}");
        assert_eq!(read.cache, "MISS", "{shown}");
    }
}

#[test]
fn test_a_document_that_cannot_be_decoded_is_refused_and_not_sent() {
    let _setup = setup(|_| {});
    let damaged: [&[u8]; 9] = [
        b"{broken",
        b"[1]",
        b"\"x\"",
        b"{\"a\":1}x",
        b"{\"a\":01}",
        b"{\"a\":1.}",
        b"{\"a\":1e400}",
        b"{\"a\":\"x\x01\"}",
        b"{\"a\":1,}",
    ];
    for (i, raw) in damaged.iter().enumerate() {
        let shown = String::from_utf8_lossy(raw).into_owned();
        assert!(!is_canonical_object(raw), "{shown}");
        let id = format!("d{i}");
        put_raw(&id, raw);
        let read = get(&id);
        assert_eq!(read.status, 500, "{shown}");
        assert_ne!(read.body, raw.to_vec(), "{shown}");
    }
}

#[test]
fn test_an_absent_or_empty_document_is_not_found() {
    let _setup = setup(|_| {});
    put_raw("empty", b"null");
    for id in ["empty", "absent"] {
        let read = get(id);
        assert_eq!(read.status, 404, "{id}");
        assert_eq!(read.body, b"Entity not found", "{id}");
        assert_eq!(read.cache, "MISS", "{id}");
    }
}

#[test]
fn test_a_written_document_is_sent_as_stored() {
    let _setup = setup(|_| {});
    let text = r#"{"id":"w","title":"a<b & \"c\" \u00e9\ud83d\ude00","price":19.90,"qty":3,"count":1e3,"tags":["x",null,true],"meta":{"z":1,"a":-2.5}}"#;
    let Ok(mut doc) = json::unmarshal_value_with_integers(text.as_bytes()).map(object) else {
        panic!("invalid test JSON");
    };
    assert!(api::write_entity(ITEMS.as_bytes(), &mut doc).is_empty());

    let Some(stored) = api::read_entity_bytes_by_id(ITEMS.as_bytes(), b"w") else {
        panic!("the document is not stored");
    };
    assert!(
        is_canonical_object(&stored),
        "{}",
        String::from_utf8_lossy(&stored)
    );
    let read = get("w");
    assert_eq!(read.status, 200);
    assert_eq!(read.body, stored.to_vec());
    assert_eq!(read.body, decoded_and_encoded_again(&stored));
}

fn object(mut value: Value) -> Map {
    match &mut value {
        Value::Object(m) => std::mem::take(m),
        _ => panic!("not an object"),
    }
}

#[test]
fn test_fields_keep_only_what_is_asked() {
    let _setup = setup(|_| {});
    put_raw("f", br#"{"a":1,"b":2,"id":"f"}"#);
    assert_eq!(get_as("", "f", "?fields=b").body, br#"{"b":2}"#);
    assert_eq!(get("f").body, br#"{"a":1,"b":2,"id":"f"}"#);
}

#[test]
fn test_a_cached_read_answers_the_same_bytes() {
    let _setup = setup(|cfg| {
        cfg.api.cache.enabled = true;
        cfg.api.cache.cleanup_interval_seconds = 60;
    });
    elysiandb::cache::init_cache(Duration(60 * Duration::SECOND.0));
    let raw = br#"{"id":"c","v":"cached"}"#;
    put_raw("c", raw);
    for wanted in ["MISS", "HIT"] {
        let read = get("c");
        assert_eq!(read.status, 200);
        assert_eq!(read.cache, wanted);
        assert_eq!(read.body, raw);
    }
}

fn grant(user: &str, permission: Permission) {
    let mut permissions = acl::new_permissions();
    permissions[permission as usize] = true;
    let rules = Acl {
        username: user.as_bytes().to_vec(),
        entity: ITEMS.as_bytes().to_vec(),
        permissions,
    };
    assert!(api::write_entity(acl::ACL_ENTITY.as_bytes(), &mut rules.to_data_map()).is_empty());
}

#[test]
fn test_a_stored_document_is_sent_only_to_those_allowed_to_read_it() {
    let _setup = setup(|cfg| {
        cfg.security.authentication.enabled = true;
        cfg.security.authentication.mode = "user".to_string();
    });
    grant("reader", Permission::Read);
    grant("owner", Permission::OwningRead);
    grant("writer", Permission::Delete);
    let mine = format!(r#"{{"{OWNER_FIELD}":"owner","id":"m"}}"#);
    let theirs = format!(r#"{{"{OWNER_FIELD}":"other","id":"t"}}"#);
    put_raw("m", mine.as_bytes());
    put_raw("t", theirs.as_bytes());

    for (user, id, status) in [
        ("reader", "m", 200),
        ("reader", "t", 200),
        ("owner", "m", 200),
        ("owner", "t", 403),
        ("writer", "m", 403),
        ("nobody", "m", 403),
        ("nobody", "absent", 404),
    ] {
        let read = get_as(user, id, "");
        assert_eq!(read.status, status, "{user} {id}");
        if status == 200 {
            let raw = if id == "m" { &mine } else { &theirs };
            assert_eq!(read.body, raw.as_bytes(), "{user} {id}");
        }
    }
}

struct Draws(u64);

impl Draws {
    fn next(&mut self, below: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) as usize % below
    }

    fn pick(&mut self, from: &[&'static str]) -> &'static str {
        from[self.next(from.len())]
    }

    fn value(&mut self, depth: usize, out: &mut String) {
        match self.next(if depth < 3 { 6 } else { 4 }) {
            0 => out.push_str(self.pick(&["true", "false", "null", "tru", "nul"])),
            1 => self.number(out),
            2 | 3 => self.string(out),
            4 => self.object(depth + 1, out),
            _ => {
                out.push('[');
                for i in 0..self.next(4) {
                    if i > 0 {
                        out.push(',');
                    }
                    self.value(depth + 1, out);
                }
                out.push(']');
            }
        }
    }

    fn number(&mut self, out: &mut String) {
        out.push_str(self.pick(&["", "", "-", "+"]));
        out.push_str(self.pick(&[
            "0",
            "1",
            "10",
            "007",
            "999999999999999",
            "9007199254740993",
            "100000000000000000000",
            "1000000000000000000000",
            "",
        ]));
        out.push_str(self.pick(&["", "", "", ".5", ".50", ".000001", ".0000001", "."]));
        out.push_str(self.pick(&["", "", "", "e5", "e+21", "e-7", "E5", "e-07", "e400", "e"]));
    }

    fn string(&mut self, out: &mut String) {
        out.push('"');
        for _ in 0..self.next(4) {
            out.push_str(self.pick(&[
                "a", "b", "/", "<", "&", "\u{e9}", "\u{2028}", "\u{1}", "\\\"", "\\\\", "\\/",
                "\\b", "\\u0008", "\\u003c", "\\u003C", "\\u2028", "\\ufffd", "\\ud800", "\\x",
            ]));
        }
        out.push('"');
    }

    fn object(&mut self, depth: usize, out: &mut String) {
        out.push('{');
        for i in 0..self.next(4) {
            if i > 0 {
                out.push_str(self.pick(&[",", ",", ",", ", "]));
            }
            self.string(out);
            out.push(':');
            self.value(depth, out);
        }
        out.push('}');
    }
}

#[test]
fn test_every_document_kept_as_stored_is_unchanged_by_decoding_and_encoding() {
    let mut draws = Draws(1);
    let mut kept = 0;
    for _ in 0..200_000 {
        let mut text = String::new();
        draws.object(0, &mut text);
        let raw = text.as_bytes();
        if is_canonical_object(raw) {
            kept += usize::from(raw.len() > 2);
            assert_eq!(decoded_and_encoded_again(raw), raw, "{text}");
        }
    }
    assert!(kept > 2_000, "{kept}");
}

#[test]
fn test_every_decimal_number_kept_as_stored_is_the_shortest_form() {
    let mut draws = Draws(3);
    let mut kept = 0;
    for _ in 0..300_000 {
        let mut text = String::from("{\"n\":");
        text.push_str(draws.pick(&["", "-"]));
        if draws.next(2) == 0 {
            text.push('0');
        } else {
            text.push_str(draws.pick(&["1", "2", "4", "7", "9"]));
            for _ in 0..draws.next(16) {
                text.push_str(draws.pick(&["0", "1", "5", "7", "9"]));
            }
        }
        if draws.next(4) > 0 {
            text.push('.');
            for _ in 0..draws.next(8) {
                text.push('0');
            }
            for _ in 0..draws.next(17) {
                text.push_str(draws.pick(&["0", "1", "3", "5", "6", "9"]));
            }
        }
        text.push('}');
        if is_canonical_object(text.as_bytes()) {
            kept += 1;
            assert_eq!(
                decoded_and_encoded_again(text.as_bytes()),
                text.as_bytes(),
                "{text}"
            );
        }
    }
    assert!(kept > 50_000, "{kept}");
}

#[test]
fn test_what_the_encoder_writes_for_short_numbers_and_text_is_kept_as_stored() {
    let mut draws = Draws(2);
    let letters = [
        "a",
        "<",
        ">",
        "&",
        "\"",
        "\\",
        "\n",
        "\t",
        "\u{8}",
        "\u{c}",
        "\r",
        "\u{e9}",
        "\u{2028}",
        "\u{2029}",
        "\u{1f600}",
        "\u{7f}",
    ];
    for _ in 0..50_000 {
        let scale = 10f64.powi(draws.next(7) as i32);
        let text: String = (0..draws.next(6)).map(|_| draws.pick(&letters)).collect();
        let doc = Map::from([
            (
                "n".to_string(),
                Value::Number(draws.next(1_000_000_000) as f64 / scale),
            ),
            ("s".to_string(), Value::String(text)),
        ]);
        let raw = json::marshal(&doc).unwrap_or_else(|err| panic!("{err}"));
        assert!(
            is_canonical_object(&raw),
            "{}",
            String::from_utf8_lossy(&raw)
        );
    }
}

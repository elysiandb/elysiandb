#![allow(dead_code)]

use elysiandb::gocompat::json::{self, Value};
use std::path::PathBuf;

pub fn golden_path(rel: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(rel)
}

pub fn read_golden(rel: &str) -> Vec<u8> {
    std::fs::read(golden_path(rel)).unwrap_or_else(|e| panic!("cannot read {rel}: {e}"))
}

pub fn lines(data: &[u8]) -> Vec<&[u8]> {
    let mut out: Vec<&[u8]> = data.split(|&b| b == b'\n').collect();
    if out.last().is_some_and(|l| l.is_empty()) {
        out.pop();
    }
    out
}

pub fn read_jsonl(rel: &str) -> Vec<Value> {
    let data = read_golden(rel);
    lines(&data)
        .into_iter()
        .enumerate()
        .map(|(i, line)| {
            json::unmarshal_value_with_integers(line)
                .unwrap_or_else(|e| panic!("{rel}:{}: {e}", i + 1))
        })
        .collect()
}

pub fn read_json(rel: &str) -> Value {
    let data = read_golden(rel);
    json::unmarshal_value_with_integers(&data).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

pub fn unhex(s: &str) -> Vec<u8> {
    assert!(s.len().is_multiple_of(2), "odd hex length: {s}");
    (0..s.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(&s[i..i + 2], 16).unwrap_or_else(|e| panic!("bad hex {s}: {e}"))
        })
        .collect()
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn str_field<'a>(row: &'a Value, key: &str) -> &'a str {
    row.get(key)
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("missing string field {key} in {row:?}"))
}

fn insert_after(text: &str, open: &str, field: &str, close: &str, add: &str) -> String {
    assert_eq!(text.matches(open).count(), 1, "one {open} in {text}");
    let start = text.find(open).unwrap_or_else(|| unreachable!()) + open.len();
    let at = start
        + text[start..]
            .find(field)
            .unwrap_or_else(|| panic!("no {field} after {open} in {text}"));
    let end = at
        + text[at..]
            .find(close)
            .unwrap_or_else(|| panic!("no end of {field} in {text}"));
    format!("{}{add}{}", &text[..end], &text[end..])
}

pub fn with_limit_keys(go: &str) -> String {
    let out = insert_after(
        go,
        "\"HTTP\":{",
        "\"WriteTimeoutSeconds\":",
        "}",
        ",\"MaxRequestBodyMB\":0,\"MaxHeaderKB\":0,\"QueueTimeoutMs\":0,\"AllowedHosts\":null,\"Workers\":0",
    );
    let out = insert_after(
        &out,
        "\"TCP\":{",
        "\"WriteTimeoutSeconds\":",
        "}",
        ",\"MaxLineKB\":0",
    );
    insert_after(
        &out,
        "\"Response\":{",
        "\"SpoolMB\":",
        "}",
        "},\"Import\":{\"MaxBodyMB\":0",
    )
}

fn sets_crash_recovery(yaml: &[u8]) -> bool {
    let mut probe = elysiandb::configuration::Config::default();
    if elysiandb::yaml::unmarshal(yaml, &mut probe).is_err() {
        return false;
    }
    probe.store.crash_recovery.enabled.is_some()
}

pub fn with_crash_recovery_default(go: &str, yaml: Option<&[u8]>) -> String {
    if yaml.is_some_and(sets_crash_recovery) {
        return go.to_string();
    }
    let off = "\"CrashRecovery\":{\"Enabled\":false";
    assert_eq!(
        go.matches(off).count(),
        1,
        "one unset crash recovery in {go}"
    );
    go.replacen(off, "\"CrashRecovery\":{\"Enabled\":true", 1)
}

pub fn crash_recovery_unset(yaml: &[u8]) -> bool {
    !sets_crash_recovery(yaml)
}

pub fn durability_unset(yaml: &[u8]) -> bool {
    let mut probe = elysiandb::configuration::Config::default();
    if elysiandb::yaml::unmarshal(yaml, &mut probe).is_err() {
        return true;
    }
    probe.store.durability.is_empty()
}

pub fn with_durability_shown(go: &str, mode: &str) -> String {
    let shown = "crash_recovery=true";
    let mut out = String::with_capacity(go.len());
    for line in go.split_inclusive('\n') {
        if line.contains("msg=\"configuration loaded\"") {
            assert_eq!(
                line.matches(shown).count(),
                1,
                "one {shown} in the configuration line {line}"
            );
            out.push_str(&line.replacen(shown, &format!("{shown} durability={mode}"), 1));
        } else {
            out.push_str(line);
        }
    }
    out
}

pub fn with_crash_recovery_shown(go: &str, unset: bool) -> String {
    if !unset {
        return go.to_string();
    }
    go.replace("\"crash_recovery\":false", "\"crash_recovery\":true")
        .replace("crash_recovery=false", "crash_recovery=true")
}

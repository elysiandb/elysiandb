use std::io::{self, Write};
use std::sync::Arc;

use elysiandb::configuration::{Config, load_config};
use elysiandb::log::{self, Options};
use elysiandb::sync::Mutex;

use crate::tempdir::TempDir;

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn load(yaml: &str) -> (Result<Config, String>, String) {
    let dir = TempDir::new();
    let path = dir.path().join("elysian.yaml");
    std::fs::write(&path, yaml).expect("write");
    let captured = Captured::default();
    let _ = log::configure(&Options::default());
    log::set_output(Some(Box::new(captured.clone())), false);
    let loaded = load_config(&path).map_err(|e| e.to_string());
    log::set_output(None, false);
    let text = String::from_utf8_lossy(&captured.0.lock()).into_owned();
    (loaded, text)
}

const EMPTY: [&str; 5] = ["", "null", "Null", "NULL", "~"];
const REFUSAL: &str = "security.authentication.enabled is empty: set it to true or false";
const OFF: &str = "is empty: authentication is off, anyone who can reach this server can use it";
const MISSING: &str = "security.authentication.enabled is missing: authentication is off, anyone who can reach this server can use it";

#[test]
fn test_a_switch_left_blank_stops_the_load() {
    let _serial = crate::serial();
    for value in EMPTY {
        for yaml in [
            format!(
                "security:\n  authentication:\n    enabled: {value}\n    mode: token\n    token: t\n"
            ),
            format!("security: {{authentication: {{enabled: {value}, mode: token}}}}\n"),
        ] {
            let (loaded, _) = load(&yaml);
            match loaded {
                Err(err) => assert_eq!(err, REFUSAL, "{yaml:?}"),
                Ok(_) => panic!("loaded: {yaml:?}"),
            }
        }
    }
}

#[test]
fn test_a_blank_section_loads_with_a_warning() {
    let _serial = crate::serial();
    for value in EMPTY {
        for (yaml, name) in [
            (
                format!("security:\n  authentication: {value}\n"),
                "security.authentication ",
            ),
            (format!("security: {value}\n"), "security "),
        ] {
            let (loaded, text) = load(&yaml);
            let cfg = match loaded {
                Ok(cfg) => cfg,
                Err(err) => panic!("{yaml:?}: {err}"),
            };
            assert!(!cfg.security.authentication.enabled, "{yaml:?}");
            let message = format!("{name}{OFF}");
            assert_eq!(text.matches(&message).count(), 1, "{yaml:?}: {text}");
            assert_eq!(text.matches(OFF).count(), 1, "{yaml:?}: {text}");
        }
    }
}

#[test]
fn test_a_reference_to_a_blank_value_counts_as_blank() {
    let _serial = crate::serial();
    let (loaded, _) = load("none: &none\nsecurity:\n  authentication:\n    enabled: *none\n");
    match loaded {
        Err(err) => assert_eq!(err, REFUSAL),
        Ok(_) => panic!("loaded"),
    }
    let (loaded, text) = load("none: &none\nsecurity:\n  authentication: *none\n");
    assert!(loaded.is_ok_and(|cfg| !cfg.security.authentication.enabled));
    assert!(
        text.contains(&format!("security.authentication {OFF}")),
        "{text}"
    );
}

#[test]
fn test_a_blank_switch_is_found_among_other_entries() {
    let _serial = crate::serial();
    let blank = "security:\n  authentication:\n    enabled:\n    mode: token\n";
    for yaml in [
        format!("extra: {{{{ name }}}}\n{blank}"),
        format!("{blank}security:\n  authentication:\n    token: t\n"),
        format!("base: &base\n  authentication:\n    mode: token\n{blank}  <<: *base\n"),
    ] {
        let (loaded, _) = load(&yaml);
        match loaded {
            Err(err) => assert_eq!(err, REFUSAL, "{yaml:?}"),
            Ok(_) => panic!("loaded: {yaml:?}"),
        }
    }
}

#[test]
fn test_set_or_absent_settings_load_as_before() {
    let _serial = crate::serial();
    for (yaml, enabled) in [
        ("store:\n  shards: 4\n", false),
        (
            "security:\n  authentication:\n    enabled: true\n    mode: token\n    token: t\n",
            true,
        ),
        ("security:\n  authentication:\n    enabled: false\n", false),
        ("security: {}\n", false),
        (
            "security:\n  authentication:\n    enabled: true\n    mode: user\nsecurity: {}\n",
            true,
        ),
    ] {
        let (loaded, text) = load(yaml);
        let cfg = match loaded {
            Ok(cfg) => cfg,
            Err(err) => panic!("{yaml:?}: {err}"),
        };
        assert_eq!(cfg.security.authentication.enabled, enabled, "{yaml:?}");
        assert!(!text.contains("is empty"), "{yaml:?}: {text}");
        assert!(!text.contains("is missing"), "{yaml:?}: {text}");
    }
}

#[test]
fn test_a_section_without_its_switch_loads_with_a_warning() {
    let _serial = crate::serial();
    for yaml in [
        "security:\n  authentication:\n    mode: token\n",
        "security:\n  authentication: {}\n",
        "security: {authentication: {mode: basic}}\n",
        "base: &base\n  mode: token\nsecurity:\n  authentication:\n    <<: *base\n",
    ] {
        let (loaded, text) = load(yaml);
        let cfg = match loaded {
            Ok(cfg) => cfg,
            Err(err) => panic!("{yaml:?}: {err}"),
        };
        assert!(!cfg.security.authentication.enabled, "{yaml:?}");
        assert_eq!(text.matches(MISSING).count(), 1, "{yaml:?}: {text}");
    }
}

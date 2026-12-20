use std::io::{self, Write};
use std::sync::{Arc, Mutex as StdMutex};

use elysiandb::boot;
use elysiandb::configuration::Config;
use elysiandb::globals;
use elysiandb::log::{self, Options as LogOptions};

#[derive(Clone, Default)]
struct Captured(Arc<StdMutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self.0.lock() {
            Ok(mut v) => v.extend_from_slice(buf),
            Err(p) => p.into_inner().extend_from_slice(buf),
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Captured {
    fn text(&self) -> String {
        match self.0.lock() {
            Ok(v) => String::from_utf8_lossy(&v).into_owned(),
            Err(p) => String::from_utf8_lossy(&p.into_inner()).into_owned(),
        }
    }
}

struct RestoreLog;

impl Drop for RestoreLog {
    fn drop(&mut self) {
        log::set_output(None, false);
        let _ = log::configure(&LogOptions::default());
    }
}

fn configuration_line(crash_recovery: Option<bool>, durability: Option<&str>) -> String {
    let _serial = crate::serial();
    let mut cfg = Config::default();
    cfg.store.crash_recovery.enabled = crash_recovery;
    if let Some(value) = durability {
        cfg.store.durability = value.to_string();
    }
    globals::set_config(Some(Arc::new(cfg)));

    let captured = Captured::default();
    let _ = log::configure(&LogOptions::default());
    log::set_output(Some(Box::new(captured.clone())), false);
    let _restore = RestoreLog;
    boot::log_configuration(b"elysian.yaml");

    let text = captured.text();
    let lines: Vec<&str> = text
        .lines()
        .filter(|l| l.contains("msg=\"configuration loaded\""))
        .collect();
    assert_eq!(lines.len(), 1, "{text}");
    lines[0].to_string()
}

fn assert_mode(line: &str, recovers: bool, mode: &str) {
    let fields = format!(" crash_recovery={recovers} durability={mode} cache=");
    assert!(line.contains(&fields), "{fields} not in {line}");
    assert_eq!(line.matches(" durability=").count(), 1, "{line}");
}

#[test]
fn test_the_boot_line_shows_fsync_without_a_value() {
    assert_mode(&configuration_line(None, None), true, "fsync");
}

#[test]
fn test_the_boot_line_shows_fsync_for_default() {
    assert_mode(&configuration_line(None, Some("default")), true, "fsync");
}

#[test]
fn test_the_boot_line_shows_fsync_for_a_spaced_upper_case_value() {
    assert_mode(&configuration_line(None, Some(" FSYNC ")), true, "fsync");
}

#[test]
fn test_the_boot_line_shows_write() {
    assert_mode(
        &configuration_line(Some(true), Some("write")),
        true,
        "write",
    );
}

#[test]
fn test_the_boot_line_shows_background_without_crash_recovery() {
    assert_mode(&configuration_line(Some(false), None), false, "background");
}

#[test]
fn test_the_boot_line_shows_background_for_write_without_crash_recovery() {
    assert_mode(
        &configuration_line(Some(false), Some("write")),
        false,
        "background",
    );
}

#[test]
fn test_the_boot_line_shows_fsync_without_crash_recovery() {
    assert_mode(
        &configuration_line(Some(false), Some("fsync")),
        false,
        "fsync",
    );
}

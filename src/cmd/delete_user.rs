use crate::globals::{self, GOLD, RED, RESET};
use crate::security::{self, SecurityError};

use super::cmd::{mark_failed, printf, println, scanln_word};

pub fn delete_user() {
    let Some(cfg) = globals::config() else {
        panic!("the configuration is not set");
    };
    if !cfg.security.authentication.enabled {
        printf(format!(
            "{GOLD}Authentication is disabled in the configuration.{RESET}\n"
        ));
        mark_failed();
        return;
    }

    let mode = cfg.security.authentication.mode.as_str();
    if mode != "basic" && mode != "user" {
        printf(format!(
            "{GOLD}Delete user command only supports basic and user authentication modes.{RESET}\n"
        ));
        mark_failed();
        return;
    }

    let username = match get_username_input() {
        Ok(name) => name,
        Err(message) => {
            println(message);
            mark_failed();
            return;
        }
    };

    let held = match security::delete_selected_user(&username, None) {
        Ok(held) => held,
        Err(err) => {
            match err {
                SecurityError::DefaultAdminProtected | SecurityError::LastAdmin => {
                    was_not_deleted(&username, &err);
                }
                _ => failed_to_delete(&username, &err),
            }
            mark_failed();
            return;
        }
    };

    if !held {
        let mut out = GOLD.as_bytes().to_vec();
        out.extend_from_slice(b"user \"");
        out.extend_from_slice(&username);
        out.extend_from_slice(b"\" not found");
        out.extend_from_slice(RESET.as_bytes());
        out.push(b'\n');
        printf(out);
        mark_failed();
        return;
    }

    let mut out = GOLD.as_bytes().to_vec();
    out.extend_from_slice(b"User '");
    out.extend_from_slice(&username);
    out.extend_from_slice(b"' deleted successfully.");
    out.extend_from_slice(RESET.as_bytes());
    out.push(b'\n');
    printf(out);
}

fn was_not_deleted(username: &[u8], err: &SecurityError) {
    let mut out = GOLD.as_bytes().to_vec();
    out.extend_from_slice(b"User '");
    out.extend_from_slice(username);
    out.extend_from_slice(b"' was not deleted: ");
    out.extend_from_slice(&err.message());
    out.push(b'.');
    out.extend_from_slice(RESET.as_bytes());
    out.push(b'\n');
    printf(out);
}

fn failed_to_delete(username: &[u8], err: &SecurityError) {
    let mut out = RED.as_bytes().to_vec();
    out.extend_from_slice(b"Failed to delete user '");
    out.extend_from_slice(username);
    out.extend_from_slice(b"': ");
    out.extend_from_slice(&err.message());
    out.extend_from_slice(RESET.as_bytes());
    out.push(b'\n');
    printf(out);
}

fn get_username_input() -> Result<Vec<u8>, String> {
    printf("Enter username to delete: ");
    let username = scanln_word();

    if username.is_empty() {
        return Err("username cannot be empty".to_string());
    }

    Ok(username)
}

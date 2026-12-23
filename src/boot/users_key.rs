use crate::kv;
use crate::log::{self, ToValue};
use crate::security::{self, SecurityError};

const UNUSED_NOTE: &str = "accounts are not used in this authentication mode, ElysianDB starts";

fn passwords_are_used() -> bool {
    security::basic_authentication_is_enabled() || security::user_authentication_is_enabled()
}

pub fn refuse_unusable_users_key() {
    if let Err(err) = security::check_users_key() {
        report_unusable_users_key(&err);
    }
}

fn report_unusable_users_key(err: &SecurityError) {
    let used = passwords_are_used();
    let path = security::users_key_path();
    let mut fields = vec![
        ("component", "security".to_value()),
        ("path", path.to_value()),
    ];
    let (message, hint) = match err {
        SecurityError::KeyMissing(_) => (
            "the users key is missing but accounts exist, passwords cannot be verified",
            "put users.key back from a copy of the data folder made after the last restore, or stop the server and run `elysiandb restore <file>`",
        ),
        _ => {
            fields.push(("err", log::display(err)));
            (
                "cannot read the users key",
                "check that the file is valid and that ElysianDB can read it, or stop the server and run `elysiandb restore <file>`",
            )
        }
    };
    if !used {
        fields.push(("note", UNUSED_NOTE.to_value()));
    }
    fields.push(("hint", hint.to_value()));

    if used {
        log::fatal(message, &fields);
    }
    log::error(message, &fields);
}

pub fn report_default_admin_failure(err: &SecurityError, first_start: bool) {
    if first_start && err.is_users_key() {
        report_unusable_users_key(err);
        return;
    }

    log::error(
        "default admin creation failed",
        kv!["component" => "security", "err" => log::display(err)],
    );
}

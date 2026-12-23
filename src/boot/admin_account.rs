use crate::log::{self, ToValue};
use crate::security::{self, AdminAccount, SecurityError};

const DAMAGED: &str = "the admin account is damaged";
const UNREADABLE: &str = "cannot read the accounts";
const UNUSED_NOTE: &str = "accounts are not used in this authentication mode, ElysianDB starts";

pub fn refuse_damaged_admin(repairing: bool) {
    match security::check_admin_account() {
        Ok(_) => {}
        Err(SecurityError::AdminDamaged(_)) if repairing => {}
        Err(err) => report(&err, true),
    }
}

pub(super) fn refuse_damaged_admin_at_server_start() {
    if let Err(err) = security::check_admin_account() {
        report(&err, !only_other_accounts_are_unreadable(&err));
    }
}

fn only_other_accounts_are_unreadable(err: &SecurityError) -> bool {
    matches!(err, SecurityError::AdminUnreadable(_))
        && security::basic_authentication_is_enabled()
        && matches!(security::admin_account(), Ok(AdminAccount::Readable))
}

pub fn refuse_unreadable_admin(err: &SecurityError) {
    if passwords_are_used() {
        report(err, true);
    }
}

fn passwords_are_used() -> bool {
    security::basic_authentication_is_enabled() || security::user_authentication_is_enabled()
}

fn report(err: &SecurityError, stops: bool) {
    let used = passwords_are_used();
    let (message, cause, hint) = match err {
        SecurityError::AdminDamaged(cause) if used => (
            DAMAGED,
            cause,
            "stop ElysianDB and copy the data folder first, then set a new password for admin with `elysiandb change-password`, or restore a backup with `elysiandb restore <file>`",
        ),
        SecurityError::AdminDamaged(cause) => (
            DAMAGED,
            cause,
            "stop ElysianDB and copy the data folder first, then restore a backup with `elysiandb restore <file>`, or switch to basic or user mode and set a new password for admin with `elysiandb change-password`",
        ),
        SecurityError::AdminUnreadable(cause) => (
            UNREADABLE,
            cause,
            "stop ElysianDB and copy the data folder first, then check the disk and the permissions of the data folder and try again. If it still fails, restore a backup with `elysiandb restore <file>`",
        ),
        _ => return,
    };
    let mut fields = vec![("component", "security".to_value())];
    if matches!(err, SecurityError::AdminDamaged(_)) {
        fields.push(("user", security::DEFAULT_ADMIN_USERNAME.to_value()));
    }
    fields.push(("err", cause.as_str().to_value()));
    if !used {
        fields.push(("note", UNUSED_NOTE.to_value()));
    }
    fields.push(("hint", hint.to_value()));

    if used && stops {
        log::fatal(message, &fields);
    }
    log::error(message, &fields);
}

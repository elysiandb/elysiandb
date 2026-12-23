use std::ffi::OsStr;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::Path;
use std::sync::Arc;

use elysiandb::api;
use elysiandb::boot;
use elysiandb::cmd;
use elysiandb::configuration;
use elysiandb::globals::{self, BLUE, BOLD, GOLD, GRAY, RESET};
use elysiandb::gocompat::flag::FlagSet;
use elysiandb::kv;
use elysiandb::log::{self, Options, ToValue, Value};
use elysiandb::metrics;
use elysiandb::security;
use elysiandb::sync;
use elysiandb::transport::http::observe;

const USAGE: &str = "Usage: elysiandb [-config <path>] [<command> [<arguments>]]

Options:
  -config <path>  Path to configuration file (default \"elysian.yaml\")

Commands: backup, change-password, create-user, delete-user, export-legacy, help, repair-log, reset, restore, server (default).
Run \"elysiandb help\" to describe them.
";

fn pad(text: &str, width: usize) -> String {
    let mut out = text.to_string();
    for _ in text.chars().count()..width {
        out.push(' ');
    }
    out
}

fn banner() {
    let line = "═".repeat(67);
    let mut out = format!("\n{BLUE}");
    out.push_str(&format!(" ╔{line}╗\n"));
    out.push_str(&format!(
        " ║ {GOLD}{BOLD}{}{RESET}{BLUE}   ║\n",
        pad("ElysianDB", 63)
    ));
    out.push_str(&format!(
        " ║ {GRAY}{}{RESET}{BLUE}   ║\n",
        pad("A modern, lightweight KV datastore", 63)
    ));
    out.push_str(&format!(
        " ║ {GOLD}{}{RESET}{BLUE}   ║\n",
        pad("→ Instant REST API, out of the box", 63)
    ));
    out.push_str(&format!(" ╚{line}╝{RESET}\n"));
    cmd::print(out);
}

fn raise_open_file_limit() {
    let mut lim = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) } != 0
        || lim.rlim_cur == lim.rlim_max
    {
        return;
    }

    let mut raised = lim;
    raised.rlim_cur = raised.rlim_max;
    adjust_file_limit(&mut raised);
    unsafe {
        libc::setrlimit(libc::RLIMIT_NOFILE, &raised);
    }
}

#[cfg(target_os = "macos")]
fn adjust_file_limit(lim: &mut libc::rlimit) {
    let mut value: u32 = 0;
    let mut len: libc::size_t = std::mem::size_of::<u32>();
    let name = c"kern.maxfilesperproc";
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&raw mut value).cast::<libc::c_void>(),
            &raw mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return;
    }
    if lim.rlim_cur > libc::rlim_t::from(value) {
        lim.rlim_cur = libc::rlim_t::from(value);
    }
}

#[cfg(not(target_os = "macos"))]
fn adjust_file_limit(_: &mut libc::rlimit) {}

fn main() {
    metrics::started_at();
    sync::install_base_panic_hook();
    observe::install_panic_hook();
    raise_open_file_limit();
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }

    sync::run_fatal(run);
}

fn run() {
    let mut flags = FlagSet::new(USAGE);
    flags.string("config", b"elysian.yaml");
    let args: Vec<Vec<u8>> = std::env::args_os().skip(1).map(|a| a.into_vec()).collect();
    if let Err(err) = flags.parse(args) {
        let mut out = Vec::new();
        let _ = flags.write_error(&err, &mut out);
        cmd::write_stderr(out);
        std::process::exit(err.exit_code());
    }

    let config_filename = flags.get_string("config").to_vec();
    let path = Path::new(OsStr::from_bytes(&config_filename));

    let cfg = match configuration::load_config(path) {
        Ok(cfg) => cfg,
        Err(err) => log::fatal(
            "cannot load the configuration",
            kv![
                "component" => "boot",
                "path" => Value::Str(&config_filename),
                "err" => log::display(&err),
            ],
        ),
    };

    if let Err(err) = log::configure(&Options {
        level: cfg.log.level.clone(),
        format: cfg.log.format.clone(),
        buffer_lines: cfg.log.buffer_lines,
    }) {
        log::fatal(
            "invalid log configuration",
            kv![
                "component" => "boot",
                "path" => Value::Str(&config_filename),
                "err" => err,
            ],
        );
    }

    if log::format() == log::FORMAT_TEXT && log::stdout_is_terminal() {
        banner();
    }

    globals::set_config(Some(Arc::new(cfg)));
    let args = flags.args().to_vec();
    let check_worker = args
        .first()
        .is_some_and(|a| a == cmd::REPAIR_LOG_COMMAND.as_bytes())
        && cmd::is_check_worker();
    if !check_worker {
        boot::log_configuration(&config_filename);
    }

    cmd::set_flag_args(args.clone());
    if cmd::opens_storage(&args) {
        boot::refuse_after_interrupted_restore();
    }

    if args.is_empty() || args[0] == cmd::SERVER_COMMAND.as_bytes() {
        boot::apply_memory_limit();
        boot::init_db();
        init_admin();
        cmd::start_server();
        return;
    }

    let handlers = cmd::get_handlers();
    let handler = std::str::from_utf8(&args[0])
        .ok()
        .and_then(|name| handlers.get(name))
        .copied();
    let Some(handler) = handler else {
        let mut out = GOLD.as_bytes().to_vec();
        out.extend_from_slice(b"Unknown command: ");
        out.extend_from_slice(&args[0]);
        out.extend_from_slice(RESET.as_bytes());
        out.push(b'\n');
        cmd::print(out);
        print_list_of_commands();
        return;
    };

    if args[0] == cmd::HELP_COMMAND.as_bytes() || args[0] == cmd::REPAIR_LOG_COMMAND.as_bytes() {
        handler();
        return;
    }

    if cmd::runs_without_storage(&args) {
        handler();
        return;
    }

    if args[0] == cmd::RESTORE_COMMAND.as_bytes() {
        boot::init_bulk_tool();
    } else {
        boot::init_tool();
    }
    if uses_accounts(&args[0]) {
        boot::refuse_damaged_admin(args[0] == cmd::CHANGE_PASSWORD_COMMAND.as_bytes());
        boot::refuse_unusable_users_key();
    }
    if args[0] == cmd::RESTORE_COMMAND.as_bytes()
        || args[0] == cmd::RESET_COMMAND.as_bytes()
        || api::count_entities(security::USER_ENTITY.as_bytes()) > 0
        || args[0] == cmd::BACKUP_COMMAND.as_bytes()
            && api::entity_type_exists(security::USER_ENTITY.as_bytes())
    {
        if args[0] == cmd::BACKUP_COMMAND.as_bytes() {
            prepare_backup_key();
        }
        security::protect_sessions_file();
    } else {
        init_admin();
    }
    handler();
    let closed = cmd::close_storage();
    if changes_accounts(&args[0]) && (cmd::take_failed() || !closed) {
        cmd::exit(1);
    }
}

fn changes_accounts(command: &[u8]) -> bool {
    [
        cmd::CREATE_USER_COMMAND,
        cmd::CHANGE_PASSWORD_COMMAND,
        cmd::DELETE_USER_COMMAND,
    ]
    .iter()
    .any(|name| name.as_bytes() == command)
}

fn uses_accounts(command: &[u8]) -> bool {
    [
        cmd::CREATE_USER_COMMAND,
        cmd::DELETE_USER_COMMAND,
        cmd::CHANGE_PASSWORD_COMMAND,
        cmd::EXPORT_LEGACY_COMMAND,
    ]
    .iter()
    .any(|name| command == name.as_bytes())
}

fn prepare_backup_key() {
    if let Err(err) = security::prepare_first_users_key() {
        log::error(
            "cannot create the users key",
            kv!["component" => "security", "err" => log::display(&err)],
        );
    }
}

fn init_admin() {
    let first_start = api::count_entities(security::USER_ENTITY.as_bytes()) == 0;
    match security::init_admin_user_if_not_exists() {
        Ok(()) => {}
        Err(
            err @ (security::SecurityError::AdminDamaged(_)
            | security::SecurityError::AdminUnreadable(_)),
        ) => boot::refuse_unreadable_admin(&err),
        Err(security::SecurityError::AdminMissing { others }) => report_missing_admin(others),
        Err(err @ security::SecurityError::AdminNotWritten(None)) => log::fatal(
            "default admin creation failed",
            kv![
                "component" => "security",
                "err" => log::display(&err),
                "hint" => "check the free space and the permissions of the data folder, then start again",
            ],
        ),
        Err(err @ security::SecurityError::AdminNotWritten(Some(_))) => log::fatal(
            "default admin creation failed",
            kv!["component" => "security", "err" => log::display(&err)],
        ),
        Err(err) => boot::report_default_admin_failure(&err, first_start),
    }
    security::protect_sessions_file();
}

fn report_missing_admin(others: usize) {
    let used =
        security::basic_authentication_is_enabled() || security::user_authentication_is_enabled();
    let message = if others > 0 {
        "the admin account is missing but other accounts exist, no account was changed"
    } else {
        "the admin account is empty and there is no other account, no account was changed"
    };
    let hint = if used {
        "restore a backup with `elysiandb restore`, or start once with ELYSIANDB_ADMIN_PASSWORD set to at least 8 characters"
    } else {
        "restore a backup with `elysiandb restore`, or switch to basic or user mode and start once with ELYSIANDB_ADMIN_PASSWORD set to at least 8 characters"
    };
    let mut fields = vec![
        ("component", "security".to_value()),
        ("user", security::DEFAULT_ADMIN_USERNAME.to_value()),
    ];
    if others > 0 {
        fields.push(("accounts", others.to_value()));
    }
    if !used {
        fields.push((
            "note",
            "accounts are not used in this authentication mode, ElysianDB starts".to_value(),
        ));
    }
    fields.push(("hint", hint.to_value()));
    if used {
        log::fatal(message, &fields);
    }
    log::error(message, &fields);
}

fn print_list_of_commands() {
    cmd::print_help();
}

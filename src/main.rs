//! Single-binary entry point and top-level CLI dispatcher for CowHome.
//!
//! Initializes monotonic process uptime tracking, installs `SIGINT` / `SIGTERM` /
//! `SIGHUP` handlers and the raw-mode panic recovery hook, dispatches `clap`-parsed
//! commands, and maps [`AppError`] variants to deterministic POSIX exit codes.

use std::path::Path;
use std::process;

use cowhome::cli::args::{CliCommand, parse_cli_args, peek_raw_flags, print_help, print_version};
use cowhome::cli::config_menu::run_config_menu;
use cowhome::cli::fritz_test::run_fritz_connection_test;
use cowhome::cli::import_export::{ExportRequest, run_export, run_import};
use cowhome::cli::input::{
    install_terminal_panic_hook, restore_terminal_state, stdin_is_interactive,
};
use cowhome::cli::output::{ConsolePrinter, write_stdout_line};
use cowhome::cli::runtime_menu::{elevate_subcommand_via_sudo, run_runtime_menu};
use cowhome::cli::setup_menu::execute_setup_action;
use cowhome::cli::status_view::show_runtime_status;
use cowhome::core::config::{
    AppConfig, DebugConfig, effective_explicit_config_path, is_system_etc_path,
    load_config_for_editor, load_runtime_config, load_runtime_config_lenient, resolve_config_path,
    resolve_database_path, validate_config_file,
};
use cowhome::core::constants::app_meta::NAME;
use cowhome::core::constants::cli_style::{EXIT_SIGINT, EXIT_SUCCESS};
use cowhome::core::constants::fhs_paths::SYSTEMD_UNIT_NAME;
use cowhome::core::constants::service_defaults::CREATE_SERVICE;
use cowhome::core::diagnostics::{DiagnosticsQuery, init_process_clock};
use cowhome::core::error::{AppError, AppResult};
use cowhome::core::logger::{ColorChoice, LogLevel, Logger};
use cowhome::core::process::{
    enable_sighup_reload, install_signal_handlers, is_shutdown_requested, received_sigint,
};
use cowhome::core::security::{PathPresence, is_root, is_write_restricted, probe_path_presence};
use cowhome::core::validation::validate_host_or_ip;
use cowhome::db::Database;
use cowhome::services::diagnostics::DiagnosticsService;
use cowhome::setup::systemd::control_service_unit;
use cowhome::web::daemon::{DaemonCliOverrides, run_daemon_supervisor};

// =============================================================================
/// Application entry point translating [`AppResult`] into POSIX process exit codes.
fn main() {
    init_process_clock();
    install_signal_handlers();
    install_terminal_panic_hook();

    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    let (debug_hint, color_hint) = peek_raw_flags(&raw_args);
    match dispatch(&raw_args) {
        Ok(code) => {
            if is_shutdown_requested() && stdin_is_interactive() {
                restore_terminal_state();
            }
            process::exit(if received_sigint() { EXIT_SIGINT } else { code });
        }
        Err(AppError::Cancelled) => {
            if is_shutdown_requested() && stdin_is_interactive() {
                restore_terminal_state();
            }
            process::exit(if received_sigint() {
                EXIT_SIGINT
            } else {
                EXIT_SUCCESS
            });
        }
        Err(err) => {
            report_fatal_error(&err, debug_hint, color_hint);
            process::exit(err.exit_code());
        }
    }
}

// =============================================================================
/// Routes parsed [`CliCommand`] variants to their corresponding workflows.
///
/// # Errors
/// Returns [`AppError`] on invalid CLI usage, configuration errors, or failed subcommands.
fn dispatch(raw_args: &[String]) -> AppResult<i32> {
    let cli = parse_cli_args(raw_args)?;
    let flags @ (debug, quiet, color) = (cli.debug, cli.quiet, cli.color);
    let logger = build_default_logger(debug, color, &DebugConfig::default());
    let printer = ConsolePrinter::new(logger.colors_enabled());

    match cli.command {
        CliCommand::Help(text) => {
            write_stdout_line(text.trim_end());
            Ok(EXIT_SUCCESS)
        }
        CliCommand::Version => {
            print_version();
            Ok(EXIT_SUCCESS)
        }
        CliCommand::InteractiveMenu(cfg) => run_interactive_or_help(cfg.as_deref(), debug, color),
        CliCommand::Daemon {
            config_file: cfg,
            host,
            port,
        } => run_daemon(cfg.as_deref(), (host.as_deref(), port), debug, color),
        cmd @ (CliCommand::Start | CliCommand::Stop | CliCommand::Restart | CliCommand::Reload) => {
            dispatch_unit_command(&cmd, &logger, printer, quiet)
        }
        CliCommand::Setup(act) => execute_setup_action(act, flags, &logger, printer).map(|()| 0),
        other => dispatch_config_commands(other, flags, &logger, printer),
    }
}

// =============================================================================
/// Dispatches `start`, `stop`, `restart`, and `reload` systemd unit verbs.
///
/// # Errors
/// Returns [`AppError`] if `CREATE_SERVICE = false` or `systemctl` fails.
fn dispatch_unit_command(
    cmd: &CliCommand,
    logger: &Logger,
    printer: ConsolePrinter,
    quiet: bool,
) -> AppResult<i32> {
    if !CREATE_SERVICE {
        return Err(AppError::Usage(format!(
            "'{NAME}' does not install a systemd service unit"
        )));
    }
    let (verb, past_tense) = match cmd {
        CliCommand::Start => ("start", "Started"),
        CliCommand::Stop => ("stop", "Stopped"),
        CliCommand::Restart => ("restart", "Restarted"),
        _ => ("reload", "Reloaded"),
    };
    control_service_unit(verb, logger)?;
    if !quiet {
        printer.print_success(&format!("{past_tense} {SYSTEMD_UNIT_NAME}"));
    }
    Ok(EXIT_SUCCESS)
}

// =============================================================================
/// Dispatches configuration, test, diagnostics, and import/export commands.
///
/// # Errors
/// Returns [`AppError`] if the selected workflow fails.
fn dispatch_config_commands(
    cmd: CliCommand,
    flags: (bool, bool, ColorChoice),
    logger: &Logger,
    printer: ConsolePrinter,
) -> AppResult<i32> {
    let (debug, _, color) = flags;
    match cmd {
        CliCommand::Status(cfg) => run_status_cmd(cfg.as_deref(), flags)?,
        CliCommand::Test(cfg) => run_test_cmd(cfg.as_deref(), debug, color)?,
        CliCommand::Diagnostics(cfg, query) => {
            run_diagnostics(cfg.as_deref(), &query, debug, color)?;
        }
        CliCommand::Config(cfg) => run_config_cmd(cfg.as_deref(), debug, color, printer)?,
        CliCommand::Validate(cfg) => run_validate(cfg.as_deref(), flags)?,
        other => dispatch_backup_command(other, flags, logger, printer)?,
    }
    Ok(EXIT_SUCCESS)
}

// =============================================================================
/// Dispatches `cowhome export` and `cowhome import` CLI commands.
///
/// # Errors
/// Returns [`AppError`] if exporting or importing fails.
fn dispatch_backup_command(
    cmd: CliCommand,
    flags: (bool, bool, ColorChoice),
    logger: &Logger,
    printer: ConsolePrinter,
) -> AppResult<()> {
    let (_, quiet, _) = flags;
    match cmd {
        CliCommand::Export {
            format,
            output,
            overwrite,
            config_file,
        } => {
            let req = ExportRequest {
                format,
                output_file: output.as_deref(),
                overwrite,
                explicit_cfg: config_file.as_deref(),
                quiet,
            };
            run_export(&req, logger, printer)
        }
        CliCommand::Import {
            source,
            overwrite,
            config_file,
        } => {
            let cfg_ref = config_file.as_deref();
            run_import(&source, overwrite, cfg_ref, flags, logger, printer).map(|_| ())
        }
        _ => Ok(()),
    }
}

// =============================================================================
/// Loads runtime config leniently (non-root safe) and renders `cowhome status`.
///
/// # Errors
/// Returns [`AppError`] if an explicit `--file` is missing or TOML syntax is invalid.
fn run_status_cmd(explicit_file: Option<&Path>, flags: (bool, bool, ColorChoice)) -> AppResult<()> {
    let (debug, quiet, color) = flags;
    let (cfg, path, cfg_locked) = load_runtime_config_lenient(explicit_file)?;
    if quiet {
        return Ok(());
    }
    let (logger, printer) = build_runtime_context(&cfg, debug, color, !cfg_locked);
    show_runtime_status(&cfg, &path, cfg_locked, &logger, printer);
    Ok(())
}

// =============================================================================
/// Loads runtime config and executes `cowhome test` (`TR-064` & `AHA` connection test).
///
/// # Errors
/// Returns [`AppError`] if credentials are missing or FritzBox probing fails.
fn run_test_cmd(explicit_file: Option<&Path>, debug: bool, color: ColorChoice) -> AppResult<()> {
    let (cfg, path) = load_runtime_config(explicit_file)?;
    let (logger, printer) = build_runtime_context(&cfg, debug, color, true);
    run_fritz_connection_test(&cfg, &path, &logger, printer)
}

// =============================================================================
/// Loads persisted disk config and opens `cowhome config` (auto-elevating on `0750` `/etc`).
///
/// # Errors
/// Returns [`AppError`] if loading configuration, `sudo` elevation, or TUI editing fails.
fn run_config_cmd(
    explicit_file: Option<&Path>,
    debug: bool,
    color: ColorChoice,
    printer: ConsolePrinter,
) -> AppResult<()> {
    let resolved = resolve_config_path(explicit_file);
    let forwarded = effective_explicit_config_path(explicit_file);
    if is_system_etc_path(&resolved) && !is_root() && stdin_is_interactive() {
        return elevate_subcommand_via_sudo("config", forwarded.as_deref(), debug, color, printer);
    }
    match load_config_for_editor(explicit_file) {
        Ok((cfg, path)) => {
            let (logger, _printer) = build_runtime_context(&cfg, debug, color, true);
            run_config_menu(&cfg, &path, false, (debug, color), &logger)
        }
        Err(AppError::Auth(_)) if stdin_is_interactive() => {
            elevate_subcommand_via_sudo("config", forwarded.as_deref(), debug, color, printer)
        }
        Err(err) => Err(err),
    }
}

// =============================================================================
/// Launches the interactive Runtime TUI on TTYs or prints `clap` help when piped.
///
/// # Errors
/// Returns [`AppError`] if interactive menu execution fails.
fn run_interactive_or_help(
    explicit_file: Option<&Path>,
    debug: bool,
    color: ColorChoice,
) -> AppResult<i32> {
    if stdin_is_interactive() {
        run_runtime_menu(explicit_file, debug, color)?;
    } else {
        print_help(color);
    }
    Ok(EXIT_SUCCESS)
}

// =============================================================================
/// Starts the full async `cowhome daemon` supervisor (`axum`, workers, `RulesEngine`).
///
/// # Errors
/// Returns [`AppError`] if `CREATE_SERVICE = false`, config validation, or port binding fails.
fn run_daemon(
    explicit_file: Option<&Path>,
    (host_override, port_override): (Option<&str>, Option<u16>),
    debug_override: bool,
    color: ColorChoice,
) -> AppResult<i32> {
    if !CREATE_SERVICE {
        return Err(AppError::Usage(format!(
            "'{NAME}' is an on-demand CLI tool without a background daemon"
        )));
    }
    enable_sighup_reload();
    let (mut cfg, _path) = load_runtime_config(explicit_file)?;
    if let Some(host) = host_override {
        validate_host_or_ip(host)?;
        cfg.server.host = host.to_owned();
    }
    if let Some(port) = port_override {
        cfg.server.port = port;
    }
    cfg.validate()?;
    let (logger, _printer) = build_runtime_context(&cfg, debug_override, color, true);
    let overrides = DaemonCliOverrides {
        explicit_cfg_path: explicit_file.map(Path::to_path_buf),
        host_override: host_override.map(str::to_owned),
        port_override,
        debug_override,
    };
    run_daemon_supervisor(cfg, overrides, logger)
}

// =============================================================================
/// Emits a pretty-printed Universal Diagnostics Schema v1.0 JSON report to `stdout`.
///
/// # Errors
/// Returns [`AppError`] on invalid query range, config error, or JSON serialization failure.
fn run_diagnostics(
    explicit_file: Option<&Path>,
    query: &DiagnosticsQuery,
    debug_override: bool,
    color: ColorChoice,
) -> AppResult<()> {
    let (cfg, path, cfg_locked) = load_runtime_config_lenient(explicit_file)?;
    let (logger, printer) = build_runtime_context(&cfg, debug_override, color, !cfg_locked);
    let (db_opt, db_restricted, db_err) = open_diagnostics_db(&cfg, &path, &logger);
    let collector = DiagnosticsService::new(cfg, db_opt, None, None, None, None, logger)
        .with_config_path(path)
        .with_offline_db_state(db_restricted, db_err);
    let report = collector.collect_report(query)?;
    let encoded = serde_json::to_string_pretty(&report)
        .map_err(|err| AppError::Service(format!("Diagnostics serialization failed: {err}")))?;
    printer.stdout_line(&encoded);
    Ok(())
}

// =============================================================================
/// Opens SQLite for offline diagnostics, distinguishing `Missing`, `Restricted`, and broken DBs.
fn open_diagnostics_db(
    cfg: &AppConfig,
    cfg_path: &Path,
    logger: &Logger,
) -> (Option<Database>, bool, Option<String>) {
    let db_path = resolve_database_path(cfg, Some(cfg_path));
    match probe_path_presence(&db_path) {
        PathPresence::Missing => return (None, false, None),
        PathPresence::Restricted => return (None, true, None),
        PathPresence::Present if is_write_restricted(&db_path) => return (None, true, None),
        PathPresence::Present => {}
    }
    match Database::open(&db_path, &cfg.weather.timezone, logger.clone()) {
        Ok(db) => (Some(db), false, None),
        Err(AppError::Auth(_)) => (None, true, None),
        Err(err) => {
            let msg = err.to_string();
            logger.warning(&format!(
                "Diagnostics proceeding without SQLite database '{}': {msg}",
                db_path.display()
            ));
            (None, false, Some(msg))
        }
    }
}

// =============================================================================
/// Validates a configuration file strictly and reports status on `stderr`.
///
/// # Errors
/// Returns [`AppError`] if the configuration file is missing, unreadable, or invalid.
fn run_validate(explicit_file: Option<&Path>, flags: (bool, bool, ColorChoice)) -> AppResult<()> {
    let (debug_override, quiet, color) = flags;
    let (cfg, path) = validate_config_file(explicit_file)?;
    if !quiet {
        let (_logger, printer) = build_runtime_context(&cfg, debug_override, color, true);
        printer.print_success(&format!("Configuration '{}' is valid", path.display()));
    }
    Ok(())
}

// =============================================================================
/// Builds the default [`Logger`] before runtime configuration is loaded.
fn build_default_logger(
    debug_override: bool,
    color: ColorChoice,
    default_dbg: &DebugConfig,
) -> Logger {
    let level = if debug_override {
        LogLevel::Debug
    } else {
        default_dbg.level
    };
    Logger::new_with_color(level, default_dbg.console_colors, color)
}

// =============================================================================
/// Builds the dependency-injected [`Logger`] (with secret redaction) and [`ConsolePrinter`].
fn build_runtime_context(
    cfg: &AppConfig,
    debug_override: bool,
    color: ColorChoice,
    redact_secrets: bool,
) -> (Logger, ConsolePrinter) {
    let level = if debug_override {
        LogLevel::Debug
    } else {
        cfg.debug.level
    };
    let logger = Logger::new_with_color(level, cfg.debug.console_colors, color);
    if redact_secrets {
        logger.reconfigure_with_color(
            level,
            cfg.debug.console_colors,
            color,
            &[cfg.api.api_key_str(), cfg.fritzbox.password_str()],
        );
    }
    let printer = ConsolePrinter::new(logger.colors_enabled());
    (logger, printer)
}

// =============================================================================
/// Logs unrecoverable errors to `journald` and emits a formatted error line on `stderr`.
fn report_fatal_error(err: &AppError, debug_override: bool, color: ColorChoice) {
    let default_dbg = DebugConfig::default();
    let logger = build_default_logger(debug_override, color, &default_dbg);
    let printer = ConsolePrinter::new(logger.colors_enabled());

    match err {
        AppError::Usage(_) => {}
        AppError::Io { .. } | AppError::Setup(_) | AppError::Security(_) => {
            logger.critical(&err.to_string());
        }
        _ => logger.error(&err.to_string()),
    }
    printer.print_error(&err.to_string());
    if matches!(err, AppError::Usage(_)) {
        eprintln!("Try '{NAME} --help' for usage information.");
    }
}

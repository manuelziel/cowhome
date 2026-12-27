//! Frequency-ordered interactive `Runtime` main menu (`cowhome` without arguments).
//!
//! Adheres to `_project-resources/docs/design_guidelines.md`: clears the screen,
//! displays live installation/service status, and renders the 7 canonical 1-word
//! operational options via `inquire::Select` (`↑/↓` + `j/k`, `Esc` / `Exit` = `0`).

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::cli::args::print_help;
use crate::cli::config_menu::run_config_menu;
use crate::cli::input::{prompt_select, wait_for_enter};
use crate::cli::output::ConsolePrinter;
use crate::cli::status_view::{show_runtime_header_status, show_runtime_status};
use crate::core::config::{
    AppConfig, effective_explicit_config_path, is_system_etc_path, load_config_for_editor,
    load_runtime_config_lenient, validate_config_file,
};
use crate::core::constants::{
    fhs_paths::SYSTEMD_UNIT_NAME,
    service_defaults::{CREATE_SERVICE, ELEVATED_CONFIG_TIMEOUT_SECS, SUDO_TIMEOUT_SECS},
};
use crate::core::error::{AppError, AppResult};
use crate::core::logger::{ColorChoice, LogLevel, Logger};
use crate::core::process::{is_shutdown_requested, run_command_inherited};
use crate::core::security::is_root;
use crate::core::validation::validate_cli_path;
use crate::setup::systemd::control_service_unit;

// =============================================================================
/// Typed actions exposed in the frequency-ordered `Runtime` main menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RuntimeMenuAction {
    /// Inspect live service, configuration, storage, and device status.
    Status,
    /// Open interactive configuration submenu (`Back` / `Esc`).
    Configure,
    /// Start `cowhome.service` via `systemctl`.
    Start,
    /// Stop `cowhome.service` via `systemctl`.
    Stop,
    /// Restart `cowhome.service` via `systemctl`.
    Restart,
    /// Validate `config.toml` syntax, schema, and security policy.
    Validate,
    /// Display CLI usage help.
    Help,
}

/// Canonical 7-item operational menu order for service apps (`design_guidelines.md`).
const SERVICE_RUNTIME_ITEMS: &[(RuntimeMenuAction, &str)] = &[
    (RuntimeMenuAction::Status, "Status"),
    (RuntimeMenuAction::Configure, "Configure"),
    (RuntimeMenuAction::Start, "Start"),
    (RuntimeMenuAction::Stop, "Stop"),
    (RuntimeMenuAction::Restart, "Restart"),
    (RuntimeMenuAction::Validate, "Validate"),
    (RuntimeMenuAction::Help, "Help"),
];

/// Compact 4-item operational menu order for on-demand CLI tools (`CREATE_SERVICE = false`).
const CLI_RUNTIME_ITEMS: &[(RuntimeMenuAction, &str)] = &[
    (RuntimeMenuAction::Status, "Status"),
    (RuntimeMenuAction::Configure, "Configure"),
    (RuntimeMenuAction::Validate, "Validate"),
    (RuntimeMenuAction::Help, "Help"),
];

/// Active runtime menu items selected at compile time from [`CREATE_SERVICE`].
const RUNTIME_MENU_ITEMS: &[(RuntimeMenuAction, &str)] = if CREATE_SERVICE {
    SERVICE_RUNTIME_ITEMS
} else {
    CLI_RUNTIME_ITEMS
};

// =============================================================================
/// Borrowed context passed to a single interactive `Runtime` menu dispatch step.
struct RuntimeActionCtx<'a> {
    /// Optional explicit `--file` argument passed to `cowhome`.
    explicit_file: Option<&'a Path>,
    /// Loaded (or fallback) runtime configuration.
    config: &'a AppConfig,
    /// Resolved configuration path.
    config_path: &'a Path,
    /// Whether `config_path` is unreadable without `sudo` (`0750`/`0640`).
    cfg_locked: bool,
    /// CLI `--verbose` / `--debug` override flag.
    debug_override: bool,
    /// CLI `--color` choice.
    color_choice: ColorChoice,
    /// Active logger instance.
    logger: &'a Logger,
    /// Console renderer.
    printer: ConsolePrinter,
}

// =============================================================================
/// Runs the frequency-ordered Runtime TUI loop until `Exit`/`Esc` (`0`) or `Ctrl+C` (`130`).
///
/// # Errors
/// Returns [`AppError::Cancelled`] on `SIGINT` or [`AppError`] on fatal stream failure.
pub fn run_runtime_menu(
    explicit_file: Option<&Path>,
    debug_override: bool,
    color_choice: ColorChoice,
) -> AppResult<()> {
    let (mut config, mut config_path, mut cfg_locked) = load_runtime_config_lenient(explicit_file)?;
    loop {
        let logger = build_menu_logger(&config, cfg_locked, debug_override, color_choice);
        let colors = logger.colors_enabled();
        let printer = ConsolePrinter::new(colors);

        render_runtime_header(&config_path, printer);
        let Some(action) = prompt_select("", RUNTIME_MENU_ITEMS, "Exit", colors)? else {
            return Ok(());
        };
        let ctx = RuntimeActionCtx {
            explicit_file,
            config: &config,
            config_path: &config_path,
            cfg_locked,
            debug_override,
            color_choice,
            logger: &logger,
            printer,
        };
        dispatch_runtime_action(action, &ctx)?;
        refresh_runtime_snapshot(
            explicit_file,
            &mut config,
            &mut config_path,
            &mut cfg_locked,
        )?;
    }
}

// =============================================================================
/// Reloads `config` after a menu action, keeping the last valid snapshot on TOML syntax errors.
///
/// # Errors
/// Propagates [`AppError::Security`] (`CWE-59`) or [`AppError::Cancelled`].
fn refresh_runtime_snapshot(
    explicit_file: Option<&Path>,
    config: &mut AppConfig,
    config_path: &mut PathBuf,
    cfg_locked: &mut bool,
) -> AppResult<()> {
    match load_runtime_config_lenient(explicit_file) {
        Ok((fresh_cfg, fresh_path, locked)) => {
            *config = fresh_cfg;
            *config_path = fresh_path;
            *cfg_locked = locked;
            Ok(())
        }
        Err(err @ (AppError::Security(_) | AppError::Cancelled)) => Err(err),
        Err(_) => Ok(()),
    }
}

// =============================================================================
/// Builds a [`Logger`] for the active `Runtime` menu iteration with secret redaction.
fn build_menu_logger(
    config: &AppConfig,
    cfg_locked: bool,
    debug_override: bool,
    color_choice: ColorChoice,
) -> Logger {
    let level = if debug_override {
        LogLevel::Debug
    } else {
        config.debug.level
    };
    let logger = Logger::new_with_color(level, config.debug.console_colors, color_choice);
    if !cfg_locked {
        logger.reconfigure_with_color(
            level,
            config.debug.console_colors,
            color_choice,
            &[config.api.api_key_str(), config.fritzbox.password_str()],
        );
    }
    logger
}

// =============================================================================
/// Clears screen and renders the `CowHome Runtime` banner and compact live status rows.
fn render_runtime_header(config_path: &Path, printer: ConsolePrinter) {
    printer.clear_screen();
    printer.print_banner("Runtime");
    show_runtime_header_status(config_path, printer);
    eprintln!();
}

// =============================================================================
/// Executes a chosen [`RuntimeMenuAction`] (`Configure` opens nested; others pause on `Enter`).
///
/// # Errors
/// Returns [`AppError::Cancelled`] on `SIGINT` or [`AppError`] on fatal terminal failure.
fn dispatch_runtime_action(action: RuntimeMenuAction, ctx: &RuntimeActionCtx<'_>) -> AppResult<()> {
    let colors = ctx.logger.colors_enabled();
    if action == RuntimeMenuAction::Configure {
        match launch_config_editor(ctx) {
            Ok(()) => return Ok(()),
            Err(AppError::Cancelled) => return Err(AppError::Cancelled),
            Err(err) => {
                eprintln!();
                ctx.printer.print_error(&err.to_string());
                return wait_for_enter(colors);
            }
        }
    }
    eprintln!();
    execute_paused_action(action, ctx);
    if is_shutdown_requested() {
        return Err(AppError::Cancelled);
    }
    wait_for_enter(colors)
}

// =============================================================================
/// Opens `cowhome config` (`nested = true`) or elevates via `sudo` when `/etc/cowhome` is `0750`.
///
/// # Errors
/// Returns [`AppError`] if loading configuration, interactive editing, or `sudo` elevation fails.
fn launch_config_editor(ctx: &RuntimeActionCtx<'_>) -> AppResult<()> {
    let forwarded_cfg = effective_explicit_config_path(ctx.explicit_file);
    if ctx.cfg_locked || (is_system_etc_path(ctx.config_path) && !is_root()) {
        return elevate_subcommand_via_sudo(
            "config",
            forwarded_cfg.as_deref(),
            ctx.debug_override,
            ctx.color_choice,
            ctx.printer,
        );
    }
    match load_config_for_editor(ctx.explicit_file) {
        Ok((disk_cfg, disk_path)) => run_config_menu(
            &disk_cfg,
            &disk_path,
            true,
            (ctx.debug_override, ctx.color_choice),
            ctx.logger,
        ),
        Err(AppError::Auth(_)) => elevate_subcommand_via_sudo(
            "config",
            forwarded_cfg.as_deref(),
            ctx.debug_override,
            ctx.color_choice,
            ctx.printer,
        ),
        Err(err) => Err(err),
    }
}

// =============================================================================
/// Executes non-nested actions (`Status`, `Start`, `Stop`, `Restart`, `Validate`, `Help`).
fn execute_paused_action(action: RuntimeMenuAction, ctx: &RuntimeActionCtx<'_>) {
    let result = run_paused_action_inner(action, ctx);
    if let Err(err) = result
        && !matches!(err, AppError::Cancelled)
    {
        ctx.printer.print_error(&err.to_string());
    }
}

// =============================================================================
/// Dispatches the selected non-nested [`RuntimeMenuAction`] and returns its [`AppResult`].
///
/// # Errors
/// Returns [`AppError`] on service control, validation, or `sudo` elevation failure.
fn run_paused_action_inner(action: RuntimeMenuAction, ctx: &RuntimeActionCtx<'_>) -> AppResult<()> {
    match action {
        RuntimeMenuAction::Status => {
            show_runtime_status(
                ctx.config,
                ctx.config_path,
                ctx.cfg_locked,
                ctx.logger,
                ctx.printer,
            );
            Ok(())
        }
        RuntimeMenuAction::Start => run_unit_verb("start", "Started", ctx),
        RuntimeMenuAction::Stop => run_unit_verb("stop", "Stopped", ctx),
        RuntimeMenuAction::Restart => run_unit_verb("restart", "Restarted", ctx),
        RuntimeMenuAction::Validate => run_validate_action(ctx),
        RuntimeMenuAction::Help => {
            print_help(ctx.color_choice);
            Ok(())
        }
        RuntimeMenuAction::Configure => Ok(()),
    }
}

// =============================================================================
/// Runs `systemctl <verb>` on `cowhome.service` and prints a `✓` confirmation line.
///
/// # Errors
/// Returns [`AppError`] if `systemctl` fails.
fn run_unit_verb(verb: &str, past_tense: &str, ctx: &RuntimeActionCtx<'_>) -> AppResult<()> {
    control_service_unit(verb, ctx.logger)?;
    ctx.printer
        .print_success(&format!("{past_tense} {SYSTEMD_UNIT_NAME}"));
    Ok(())
}

// =============================================================================
/// Validates `ctx.config_path` directly or elevates via `sudo` when `0750`-locked.
///
/// # Errors
/// Returns [`AppError`] if validation or `sudo` elevation fails.
fn run_validate_action(ctx: &RuntimeActionCtx<'_>) -> AppResult<()> {
    if ctx.cfg_locked {
        return elevate_subcommand_via_sudo(
            "validate",
            Some(ctx.config_path),
            ctx.debug_override,
            ctx.color_choice,
            ctx.printer,
        );
    }
    let (_, path) = validate_config_file(Some(ctx.config_path))?;
    ctx.printer
        .print_success(&format!("Configuration '{}' is valid", path.display()));
    Ok(())
}

// =============================================================================
/// Re-invokes `<current_exe> <subcommand>` under `sudo` from an interactive TTY.
///
/// # Errors
/// Returns [`AppError`] if resolving `current_exe` or executing `sudo` fails.
pub fn elevate_subcommand_via_sudo(
    subcommand: &str,
    explicit_file: Option<&Path>,
    debug: bool,
    color: ColorChoice,
    printer: ConsolePrinter,
) -> AppResult<()> {
    let exe = std::env::current_exe()
        .map_err(|err| AppError::io("Failed resolving current binary path for sudo", err))?;
    let exe_str = exe
        .to_str()
        .ok_or_else(|| AppError::Config("Current executable path is not valid UTF-8".into()))?;
    let args = build_sudo_cli_args(exe_str, subcommand, explicit_file, debug, color)?;
    printer.print_info("Elevating privileges via sudo...");
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let timeout = Duration::from_secs(ELEVATED_CONFIG_TIMEOUT_SECS.max(SUDO_TIMEOUT_SECS));
    if !run_command_inherited("sudo", &arg_refs, timeout)? {
        return Err(AppError::Auth(format!(
            "Elevated '{subcommand}' did not complete successfully"
        )));
    }
    Ok(())
}

// =============================================================================
/// Builds and validates the argument vector passed to `sudo -- <exe> <subcommand> ...`.
///
/// # Errors
/// Returns [`AppError::Validation`] if `explicit_file` is non-UTF-8, empty, or has control chars.
fn build_sudo_cli_args(
    exe_str: &str,
    subcommand: &str,
    explicit_file: Option<&Path>,
    debug: bool,
    color: ColorChoice,
) -> AppResult<Vec<String>> {
    let mut args = vec![
        String::from("--"),
        exe_str.to_owned(),
        subcommand.to_owned(),
    ];
    if let Some(cfg_path) = explicit_file {
        validate_cli_path(cfg_path, "Configuration file path")?;
        let cfg_str = cfg_path.to_str().ok_or_else(|| {
            AppError::Validation("Configuration file path is not valid UTF-8".into())
        })?;
        args.push(String::from("--file"));
        args.push(cfg_str.to_owned());
    }
    if debug {
        args.push(String::from("--verbose"));
    }
    if color != ColorChoice::Auto {
        args.push(format!("--color={}", color.as_cli_str()));
    }
    Ok(args)
}

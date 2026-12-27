//! Privileged setup action runners (`install`, `update`, `reinstall`, `uninstall`, `purge`).
//!
//! Separated from [`super::setup_menu`] so interactive menu rendering and privileged
//! `sudo` handoff / `inquire` confirmation workflows stay focused.

use std::path::Path;
use std::time::Duration;

use crate::cli::input::{prompt_confirm, stdin_is_interactive};
use crate::cli::output::ConsolePrinter;
use crate::core::config::{custom_external_data_dir, load_config_for_editor};
use crate::core::constants::{
    app_meta::{NAME, SOFTWARE_NAME, SYSLOG_IDENTIFIER},
    fhs_paths::{CONFIG_DIR, CONFIG_FILE, STATE_DIR, SYSTEMD_UNIT_NAME},
    service_defaults::{CREATE_SERVICE, ELEVATED_SETUP_TIMEOUT_SECS, SUDO_TIMEOUT_SECS},
};
use crate::core::error::{AppError, AppResult};
use crate::core::logger::{ColorChoice, Logger};
use crate::core::process::run_command_inherited;
use crate::core::security::is_root;
use crate::setup::installer::{self, has_residual_install_state, is_installed};

/// Forwarded global CLI flags `(debug, quiet, color)` for `sudo` setup delegation.
pub type SetupFlags = (bool, bool, ColorChoice);

// =============================================================================
/// Executes `install` and prints post-installation `Next steps:`.
///
/// # Errors
/// Returns [`AppError`] if root elevation or installation fails.
pub fn run_install(
    opts: (bool, bool),
    flags: SetupFlags,
    logger: &Logger,
    printer: ConsolePrinter,
) -> AppResult<()> {
    let (force, skip_deps) = opts;
    if !is_root() {
        return delegate_or_reject_root("install", opts, flags, printer);
    }
    let quiet = flags.1;
    if !quiet {
        printer.print_header(&format!("Installing {SOFTWARE_NAME}"));
    }
    let mut observer = |ev| {
        if !quiet {
            printer.render_setup_event(&ev);
        }
    };
    installer::install(force, skip_deps, logger, &mut observer)?;
    if !quiet {
        print_install_next_steps(printer);
    }
    Ok(())
}

// =============================================================================
/// Prints post-install guidance (`sudo cowhome config`, `test`, and `CREATE_SERVICE` logs).
fn print_install_next_steps(printer: ConsolePrinter) {
    printer.print_success(&format!("{SOFTWARE_NAME} installed successfully!"));
    eprintln!();
    printer.print_info("Next steps:");
    eprintln!("  1. Configure: sudo {NAME} config");
    eprintln!("  2. Test FritzBox: sudo {NAME} test");
    if CREATE_SERVICE {
        eprintln!("  3. Enable & start: sudo systemctl enable --now {SYSTEMD_UNIT_NAME}");
        eprintln!("  4. View logs: sudo journalctl -u {SYSTEMD_UNIT_NAME} -f");
    } else {
        eprintln!("  3. Check status: {NAME} status");
        eprintln!("  4. View logs: sudo journalctl -t {SYSLOG_IDENTIFIER} -f");
    }
}

// =============================================================================
/// Executes zero-data-loss `update`.
///
/// # Errors
/// Returns [`AppError`] if root elevation or update fails.
pub fn run_update(
    skip_deps: bool,
    flags: SetupFlags,
    logger: &Logger,
    printer: ConsolePrinter,
) -> AppResult<()> {
    if !is_root() {
        return delegate_or_reject_root("update", (false, skip_deps), flags, printer);
    }
    let quiet = flags.1;
    if !quiet {
        printer.print_header(&format!("Updating {SOFTWARE_NAME}"));
    }
    let mut observer = |ev| {
        if !quiet {
            printer.render_setup_event(&ev);
        }
    };
    installer::update(skip_deps, logger, &mut observer)?;
    if !quiet {
        printer.print_success("Update completed successfully!");
    }
    Ok(())
}

// =============================================================================
/// Executes `reinstall`.
///
/// # Errors
/// Returns [`AppError`] if root elevation or reinstallation fails.
pub fn run_reinstall(
    skip_deps: bool,
    flags: SetupFlags,
    logger: &Logger,
    printer: ConsolePrinter,
) -> AppResult<()> {
    if !is_root() {
        return delegate_or_reject_root("reinstall", (false, skip_deps), flags, printer);
    }
    let quiet = flags.1;
    if !quiet {
        printer.print_header(&format!("Reinstalling {SOFTWARE_NAME}"));
    }
    let mut observer = |ev| {
        if !quiet {
            printer.render_setup_event(&ev);
        }
    };
    installer::reinstall(skip_deps, logger, &mut observer)?;
    if !quiet {
        printer.print_success("Reinstallation completed successfully!");
    }
    Ok(())
}

// =============================================================================
/// Executes `uninstall` after destructive confirmation unless `force` is set.
///
/// # Errors
/// Returns [`AppError`] if root elevation, confirmation, or uninstallation fails.
pub fn run_uninstall(
    force: bool,
    flags: SetupFlags,
    logger: &Logger,
    printer: ConsolePrinter,
) -> AppResult<bool> {
    let quiet = flags.1;
    if !is_installed() {
        if !quiet {
            printer.print_warning(&format!("{SOFTWARE_NAME} is not installed"));
        }
        return Ok(false);
    }
    if !is_root() {
        delegate_or_reject_root("uninstall", (force, false), flags, printer)?;
        return Ok(!is_installed());
    }
    if !quiet {
        printer.print_header(&format!("Uninstalling {SOFTWARE_NAME}"));
    }
    let question = format!("Are you sure you want to uninstall {SOFTWARE_NAME}?");
    if !confirm_destructive(
        &question,
        "Uninstall cancelled",
        (force, quiet),
        logger.colors_enabled(),
        printer,
    )? {
        return Ok(false);
    }
    run_with_setup_observer(quiet, printer, |obs| installer::uninstall(logger, obs))?;
    print_uninstall_preserved_note(quiet, printer);
    Ok(true)
}

// =============================================================================
/// Invokes an installer operation with a `quiet`-aware [`crate::setup::SetupEvent`] observer.
///
/// # Errors
/// Propagates any [`AppError`] returned by `op`.
fn run_with_setup_observer<F>(quiet: bool, printer: ConsolePrinter, op: F) -> AppResult<()>
where
    F: FnOnce(&mut dyn FnMut(crate::setup::SetupEvent)) -> AppResult<()>,
{
    let mut observer = |ev| {
        if !quiet {
            printer.render_setup_event(&ev);
        }
    };
    op(&mut observer)
}

// =============================================================================
/// Prints post-uninstall preservation notice when `--quiet` is not set.
fn print_uninstall_preserved_note(quiet: bool, printer: ConsolePrinter) {
    if quiet {
        return;
    }
    let data_desc = describe_installed_data_dirs();
    printer.print_success(&format!("{SOFTWARE_NAME} uninstalled completely!"));
    printer.print_info(&format!(
        "Note: Config ({CONFIG_DIR}) and data ({data_desc}) were preserved"
    ));
    printer.print_info("Use 'purge' or 'uninstall --purge' to remove all configuration and data");
}

// =============================================================================
/// Executes `purge` after destructive confirmation unless `force` is set.
///
/// # Errors
/// Returns [`AppError`] if root elevation, confirmation, or purge fails.
pub fn run_purge(
    force: bool,
    flags: SetupFlags,
    logger: &Logger,
    printer: ConsolePrinter,
) -> AppResult<bool> {
    let quiet = flags.1;
    if !has_residual_install_state() {
        if !quiet {
            printer.print_warning(&format!(
                "{SOFTWARE_NAME} is not installed (nothing to purge)"
            ));
        }
        return Ok(false);
    }
    if !is_root() {
        delegate_or_reject_root("purge", (force, false), flags, printer)?;
        return Ok(!has_residual_install_state());
    }
    print_purge_banner(quiet, printer);
    if !confirm_destructive(
        "Are you ABSOLUTELY sure? This cannot be undone!",
        "Purge cancelled",
        (force, quiet),
        logger.colors_enabled(),
        printer,
    )? {
        return Ok(false);
    }
    run_with_setup_observer(quiet, printer, |obs| installer::purge(logger, obs))?;
    if !quiet {
        printer.print_success(&format!(
            "{SOFTWARE_NAME} purged completely! All data removed."
        ));
    }
    Ok(true)
}

// =============================================================================
/// Prints the destructive purge header and data-directory warning unless `--quiet` is set.
fn print_purge_banner(quiet: bool, printer: ConsolePrinter) {
    if !quiet {
        let data_desc = describe_installed_data_dirs();
        printer.print_header(&format!("Purging {SOFTWARE_NAME}"));
        printer.print_warning("This will remove ALL configuration and data!");
        printer.print_warning(&format!("Data directory: {data_desc}"));
    }
}

// =============================================================================
/// Formats `STATE_DIR` plus any configured external `directories.path_data` for setup notices.
fn describe_installed_data_dirs() -> String {
    let cfg_path = Path::new(CONFIG_FILE);
    if let Ok((cfg, _)) = load_config_for_editor(Some(cfg_path))
        && let Some(ext) = custom_external_data_dir(&cfg, Some(cfg_path))
    {
        return format!("{STATE_DIR} + {}", ext.display());
    }
    STATE_DIR.to_owned()
}

// =============================================================================
/// Enforces an interactive confirmation prompt unless `force` (`--force` / `--yes`) is set.
///
/// # Errors
/// Returns [`AppError::Usage`] if non-interactive without `--force` or [`AppError`] on `Ctrl+C`.
fn confirm_destructive(
    question: &str,
    cancel_msg: &str,
    mode: (bool, bool),
    colors: bool,
    printer: ConsolePrinter,
) -> AppResult<bool> {
    let (force, quiet) = mode;
    if force {
        return Ok(true);
    }
    if !stdin_is_interactive() {
        return Err(AppError::Usage(
            "Destructive setup action requires interactive confirmation or '--force'/'--yes'"
                .into(),
        ));
    }
    if prompt_confirm(question, false, colors)? == Some(true) {
        return Ok(true);
    }
    if !quiet {
        printer.print_info(cancel_msg);
    }
    Ok(false)
}

// =============================================================================
/// Re-invokes the current binary under `sudo` when launched from an unprivileged TTY.
///
/// # Errors
/// Returns [`AppError::Auth`] on non-TTY or [`AppError::Setup`] if `sudo` fails.
fn delegate_or_reject_root(
    subcommand: &str,
    opts: (bool, bool),
    flags: SetupFlags,
    printer: ConsolePrinter,
) -> AppResult<()> {
    if !stdin_is_interactive() {
        return Err(AppError::Auth(format!(
            "Root privileges required (run: sudo ./setup.sh {subcommand})"
        )));
    }
    let exe = std::env::current_exe()
        .map_err(|err| AppError::io("Failed resolving current binary path for sudo", err))?;
    let exe_str = exe
        .to_str()
        .ok_or_else(|| AppError::Setup("Current executable path is not valid UTF-8".into()))?;

    if !flags.1 {
        printer.print_info("Elevating privileges via sudo...");
    }
    let args = build_sudo_setup_args(exe_str, subcommand, opts, flags);
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let timeout = Duration::from_secs(ELEVATED_SETUP_TIMEOUT_SECS.max(SUDO_TIMEOUT_SECS));
    if !run_command_inherited("sudo", &arg_refs, timeout)? {
        return Err(AppError::Setup(format!(
            "Elevated 'setup {subcommand}' did not complete successfully"
        )));
    }
    Ok(())
}

// =============================================================================
/// Builds the explicit argument list passed to `sudo` when elevating setup actions.
fn build_sudo_setup_args(
    exe_str: &str,
    subcommand: &str,
    opts: (bool, bool),
    flags: SetupFlags,
) -> Vec<String> {
    let (force, skip_deps) = opts;
    let (debug, quiet, color) = flags;
    let mut args = vec![
        "--".to_owned(),
        exe_str.to_owned(),
        "setup".to_owned(),
        subcommand.to_owned(),
    ];
    if force {
        args.push("--force".to_owned());
    }
    if skip_deps {
        args.push("--no-deps".to_owned());
    }
    if debug {
        args.push("--verbose".to_owned());
    }
    if quiet {
        args.push("--quiet".to_owned());
    }
    if color != ColorChoice::Auto {
        args.push(format!("--color={}", color.as_cli_str()));
    }
    args
}

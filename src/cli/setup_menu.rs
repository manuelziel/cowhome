//! Context-sensitive interactive `Setup` TUI menu (`inquire::Select`) and dispatcher.
//!
//! Renders the 63-column `<App> Setup` banner, live status rows (`Software`,
//! `Dependencies`, `Internet`), and context-sensitive `inquire` menu options
//! (`INSTALLED_MENU_ITEMS` vs `UNINSTALLED_MENU_ITEMS`), delegating mutations to [`super::setup_ops`].

use crate::cli::input::{prompt_select, stdin_is_interactive, wait_for_enter};
use crate::cli::output::ConsolePrinter;
pub use crate::cli::setup_args::SetupAction;
use crate::cli::setup_ops::{
    SetupFlags, run_install, run_purge, run_reinstall, run_uninstall, run_update,
};
use crate::cli::status_view::{
    show_detailed_setup_status, show_detailed_version, show_setup_header_status,
    show_system_requirements,
};
use crate::core::error::{AppError, AppResult};
use crate::core::logger::Logger;
use crate::core::process::is_shutdown_requested;
use crate::setup::installer::{has_residual_install_state, is_installed};

// =============================================================================
/// Control-flow outcome after processing a single interactive Setup menu selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MenuOutcome {
    /// Remain inside the interactive Setup menu after `Continue`.
    Continue,
    /// Remain inside Setup menu immediately (when confirmation was cancelled via `Esc` / `n`).
    ContinueImmediate,
    /// Pause for acknowledgment (`Continue`) and then exit the menu.
    PauseAndExit,
}

// =============================================================================
/// Typed actions rendered in the context-sensitive interactive `Setup` menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SetupMenuItem {
    /// Fresh installation (`!installed`).
    Install,
    /// Zero-data-loss binary & unit update (`installed`).
    Update,
    /// Full reinstallation preserving configuration and state (`installed`).
    Reinstall,
    /// Remove binary & unit while preserving `/etc` and `/var/lib` (`installed`).
    Uninstall,
    /// Completely remove all files, configuration, state, and service user (`installed`).
    Purge,
    /// Display detailed FHS, dependency, network, and service status (`installed`).
    DetailedStatus,
    /// Display OS and host package requirements (`!installed`).
    Requirements,
    /// Display detailed version and license metadata (`!installed`).
    VersionInfo,
}

/// Canonical 1-word options shown when CowHome is already installed.
const INSTALLED_MENU_ITEMS: &[(SetupMenuItem, &str)] = &[
    (SetupMenuItem::Update, "Update"),
    (SetupMenuItem::Reinstall, "Reinstall"),
    (SetupMenuItem::Uninstall, "Uninstall"),
    (SetupMenuItem::Purge, "Purge"),
    (SetupMenuItem::DetailedStatus, "Status"),
];

/// Canonical 1-word options shown before CowHome is installed.
const UNINSTALLED_MENU_ITEMS: &[(SetupMenuItem, &str)] = &[
    (SetupMenuItem::Install, "Install"),
    (SetupMenuItem::Requirements, "Requirements"),
    (SetupMenuItem::VersionInfo, "Version"),
];

/// Options shown after `Uninstall` when `/etc/cowhome` or `/var/lib/cowhome` still exists.
const RESIDUAL_MENU_ITEMS: &[(SetupMenuItem, &str)] = &[
    (SetupMenuItem::Install, "Install"),
    (SetupMenuItem::Purge, "Purge"),
    (SetupMenuItem::Requirements, "Requirements"),
    (SetupMenuItem::VersionInfo, "Version"),
];

// =============================================================================
/// Executes a parsed [`SetupAction`] from CLI arguments.
///
/// # Errors
/// Returns [`AppError`] on missing privileges, `Ctrl+C`, or setup errors.
pub fn execute_setup_action(
    action: SetupAction,
    flags: SetupFlags,
    logger: &Logger,
    printer: ConsolePrinter,
) -> AppResult<()> {
    match action {
        SetupAction::Interactive { skip_deps } => run_setup_menu(skip_deps, flags, logger, printer),
        SetupAction::Install { force, skip_deps } => {
            run_install((force, skip_deps), flags, logger, printer)
        }
        SetupAction::Update { skip_deps } => run_update(skip_deps, flags, logger, printer),
        SetupAction::Reinstall { skip_deps } => run_reinstall(skip_deps, flags, logger, printer),
        SetupAction::Uninstall { force } => {
            run_uninstall(force, flags, logger, printer).map(|_| ())
        }
        SetupAction::Purge { force } => run_purge(force, flags, logger, printer).map(|_| ()),
        readonly => {
            execute_readonly_setup_action(&readonly, flags.1, printer);
            Ok(())
        }
    }
}

// =============================================================================
/// Dispatches non-mutating setup subcommands (`status`, `requirements`, `version`).
fn execute_readonly_setup_action(action: &SetupAction, quiet: bool, printer: ConsolePrinter) {
    match *action {
        SetupAction::Status { skip_deps } if !quiet => {
            show_detailed_setup_status(skip_deps, printer)
        }
        SetupAction::Requirements if !quiet => show_system_requirements(printer),
        SetupAction::Version => show_detailed_version(),
        _ => {}
    }
}

// =============================================================================
/// Runs the context-sensitive interactive Setup TUI via `inquire::Select`.
///
/// # Errors
/// Returns [`AppError`] if `stdin` is non-interactive, `Ctrl+C` occurs, or terminal I/O fails.
pub fn run_setup_menu(
    skip_deps: bool,
    flags: SetupFlags,
    logger: &Logger,
    printer: ConsolePrinter,
) -> AppResult<()> {
    if !stdin_is_interactive() {
        return Err(AppError::Usage(
            "Interactive setup menu requires a TTY (specify 'install', 'status', etc.)".into(),
        ));
    }
    let colors = logger.colors_enabled();
    let menu_flags = (flags.0, false, flags.2);
    loop {
        let items = if is_installed() {
            INSTALLED_MENU_ITEMS
        } else if has_residual_install_state() {
            RESIDUAL_MENU_ITEMS
        } else {
            UNINSTALLED_MENU_ITEMS
        };
        render_setup_header(skip_deps, printer);
        let Some(item) = prompt_select("", items, "Exit", colors)? else {
            return Ok(());
        };
        let outcome = dispatch_setup_item(item, skip_deps, menu_flags, logger, printer)?;
        if !finish_setup_menu_turn(outcome, colors)? {
            return Ok(());
        }
    }
}

// =============================================================================
/// Applies [`MenuOutcome`] pauses/exits after a single Setup menu action (`false` = exit).
///
/// # Errors
/// Returns [`AppError::Cancelled`] on `Ctrl+C` or [`AppError`] on terminal failure.
fn finish_setup_menu_turn(outcome: MenuOutcome, colors: bool) -> AppResult<bool> {
    if is_shutdown_requested() {
        return Err(AppError::Cancelled);
    }
    match outcome {
        MenuOutcome::ContinueImmediate => Ok(true),
        MenuOutcome::Continue => {
            wait_for_enter(colors)?;
            Ok(true)
        }
        MenuOutcome::PauseAndExit => {
            wait_for_enter(colors)?;
            Ok(false)
        }
    }
}

// =============================================================================
/// Renders the Setup banner and compact status rows (`Software`, `Dependencies`, `Internet`).
fn render_setup_header(skip_deps: bool, printer: ConsolePrinter) {
    printer.clear_screen();
    printer.print_banner("Setup");
    show_setup_header_status(skip_deps, printer);
    eprintln!();
}

// =============================================================================
/// Executes a resolved [`SetupMenuItem`] inside the interactive Setup menu.
///
/// # Errors
/// Returns [`AppError::Cancelled`] if interrupted via `Ctrl+C`.
fn dispatch_setup_item(
    item: SetupMenuItem,
    skip_deps: bool,
    flags: SetupFlags,
    logger: &Logger,
    printer: ConsolePrinter,
) -> AppResult<MenuOutcome> {
    eprintln!();
    match item {
        SetupMenuItem::Install => outcome_from_mutation(
            run_install((false, skip_deps), flags, logger, printer),
            printer,
        ),
        SetupMenuItem::Update => {
            outcome_from_mutation(run_update(skip_deps, flags, logger, printer), printer)
        }
        SetupMenuItem::Reinstall => {
            outcome_from_mutation(run_reinstall(skip_deps, flags, logger, printer), printer)
        }
        SetupMenuItem::Uninstall => {
            outcome_from_confirmable(run_uninstall(false, flags, logger, printer), printer)
        }
        SetupMenuItem::Purge => {
            outcome_from_confirmable(run_purge(false, flags, logger, printer), printer)
        }
        other => Ok(render_readonly_setup_item(other, skip_deps, printer)),
    }
}

// =============================================================================
/// Renders read-only Setup menu views (`Status`, `Requirements`, `Version`).
fn render_readonly_setup_item(
    item: SetupMenuItem,
    skip_deps: bool,
    printer: ConsolePrinter,
) -> MenuOutcome {
    match item {
        SetupMenuItem::DetailedStatus => show_detailed_setup_status(skip_deps, printer),
        SetupMenuItem::Requirements => show_system_requirements(printer),
        SetupMenuItem::VersionInfo => show_detailed_version(),
        _ => {}
    }
    MenuOutcome::Continue
}

// =============================================================================
/// Maps a mutation result to `PauseAndExit` on success or prints non-SIGINT errors.
///
/// # Errors
/// Propagates [`AppError::Cancelled`] on `SIGINT`.
fn outcome_from_mutation(res: AppResult<()>, printer: ConsolePrinter) -> AppResult<MenuOutcome> {
    outcome_from_confirmable(res.map(|()| true), printer)
}

// =============================================================================
/// Maps a confirmable teardown result (`true` = executed, `false` = cancelled via `Esc`/`n`).
///
/// # Errors
/// Propagates [`AppError::Cancelled`] on `SIGINT`.
fn outcome_from_confirmable(
    res: AppResult<bool>,
    printer: ConsolePrinter,
) -> AppResult<MenuOutcome> {
    match res {
        Ok(true) => Ok(MenuOutcome::PauseAndExit),
        Ok(false) => Ok(MenuOutcome::ContinueImmediate),
        Err(AppError::Cancelled) => Err(AppError::Cancelled),
        Err(err) => {
            printer.print_error(&err.to_string());
            Ok(MenuOutcome::Continue)
        }
    }
}

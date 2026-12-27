//! Unified 2-stage `inquire` configuration hub (`cowhome config` and `Runtime -> Configure`).
//!
//! Matches `cowbox`, `cownet`, and `cowapi`: presents a flat 5-item top-level hub
//! (`Settings`, `Test`, `Automations`, `Import`, `Export` + context-sensitive `Back`/`Exit`,
//! `<= 9` items in `j`/`k` vim mode) above the `Settings` `config.toml` draft editor.

use std::path::Path;

use crate::cli::config_prompts::EditorFeedback;
use crate::cli::config_toml_menu::{
    offer_service_reload_if_active, print_config_summary_rows, reconfigure_editor_logger,
    requires_service_restart, run_settings_menu,
};
use crate::cli::fritz_test::{run_paused_automations_tool, run_paused_fritz_test};
use crate::cli::import_export::{ImportOutcome, run_interactive_export, run_interactive_import};
use crate::cli::input::{prompt_select, stdin_is_interactive};
use crate::cli::output::ConsolePrinter;
use crate::core::config::AppConfig;
use crate::core::constants::{
    app_meta::{NAME, SOFTWARE_NAME},
    cli_style::{ANSI_BLUE, ANSI_GREEN, ANSI_YELLOW},
    fhs_paths::SYSTEMD_UNIT_NAME,
};
use crate::core::error::{AppError, AppResult};
use crate::core::logger::{ColorChoice, Logger};
use crate::core::security::{PathPresence, probe_path_presence};

// =============================================================================
/// Top-level domains exposed in `cowhome config` (`<= 9` items -> `j`/`k` vim mode).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfigHubAction {
    /// Open Stage 2 `CowHome Settings` (`config.toml` draft editor).
    Settings,
    /// Probe live FritzBox `TR-064` & `AHA` credentials without daemon.
    Test,
    /// Break-glass emergency shutdown of all active Smart Heating automations.
    Automations,
    /// Import and validate a `.json`, `.yaml`, or `.toml` backup or configuration.
    Import,
    /// Export SQLite domain backup (`JSON`/`YAML`) or redacted `config.toml` (`TOML`).
    Export,
}

/// Canonical 5-item top-level configuration hub (`<= 9` items with `Back`/`Exit`).
const CONFIG_HUB_ITEMS: &[(ConfigHubAction, &str)] = &[
    (ConfigHubAction::Settings, "Settings"),
    (ConfigHubAction::Test, "Test"),
    (ConfigHubAction::Automations, "Automations"),
    (ConfigHubAction::Import, "Import"),
    (ConfigHubAction::Export, "Export"),
];

// =============================================================================
/// Runs the 2-stage interactive configuration hub (`nested = true` -> `Back`, `false` -> `Exit`).
///
/// # Errors
/// Returns [`AppError`] on non-interactive `stdin`, `Ctrl+C` (`130`), or terminal I/O failure.
pub fn run_config_menu(
    initial_config: &AppConfig,
    config_path: &Path,
    nested: bool,
    cli_flags: (bool, ColorChoice),
    logger: &Logger,
) -> AppResult<()> {
    if !stdin_is_interactive() {
        return Err(AppError::Usage(format!(
            "'{NAME} config' requires an interactive terminal"
        )));
    }
    let mut cfg = initial_config.clone();
    let mut restart_pending = false;
    let exit_label = if nested { "Back" } else { "Exit" };
    let mut feedback: Option<EditorFeedback> = None;

    loop {
        let colors = logger.colors_enabled();
        let printer = ConsolePrinter::new(colors);
        render_hub_header(&cfg, config_path, &mut feedback, printer);
        let Some(action) = prompt_select("", CONFIG_HUB_ITEMS, exit_label, colors)? else {
            return Ok(());
        };
        feedback = dispatch_hub_action(
            action,
            &mut cfg,
            config_path,
            &mut restart_pending,
            cli_flags,
            logger,
        )?;
    }
}

// =============================================================================
/// Dispatches a selected [`ConfigHubAction`] and returns optional [`EditorFeedback`].
///
/// # Errors
/// Returns [`AppError`] on `Ctrl+C` (`130`) or terminal I/O failure.
fn dispatch_hub_action(
    action: ConfigHubAction,
    cfg: &mut AppConfig,
    config_path: &Path,
    restart_pending: &mut bool,
    cli_flags: (bool, ColorChoice),
    logger: &Logger,
) -> AppResult<Option<EditorFeedback>> {
    let (_, color_choice) = cli_flags;
    let printer = ConsolePrinter::new(logger.colors_enabled());
    match action {
        ConfigHubAction::Settings => {
            run_settings_menu(cfg, config_path, restart_pending, cli_flags, logger)
        }
        ConfigHubAction::Test => {
            run_paused_fritz_test((cfg, cfg), config_path, color_choice, logger)?;
            Ok(None)
        }
        ConfigHubAction::Automations => {
            run_paused_automations_tool(cfg, config_path, logger)?;
            Ok(None)
        }
        ConfigHubAction::Import => apply_hub_import(
            cfg,
            config_path,
            restart_pending,
            cli_flags,
            logger,
            printer,
        ),
        ConfigHubAction::Export => run_hub_export(cfg, config_path, logger, printer),
    }
}

// =============================================================================
/// Renders `═══ CowHome Configuration ═══` overview rows and transient feedback banner.
fn render_hub_header(
    cfg: &AppConfig,
    config_path: &Path,
    feedback: &mut Option<EditorFeedback>,
    printer: ConsolePrinter,
) {
    printer.clear_screen();
    printer.print_header(&format!("{SOFTWARE_NAME} Configuration"));
    let file_state = match probe_path_presence(config_path) {
        PathPresence::Present => printer.colorize("[saved]", ANSI_GREEN),
        PathPresence::Missing => printer.colorize("[not created yet]", ANSI_YELLOW),
        PathPresence::Restricted => printer.colorize("[restricted — re-run with sudo]", ANSI_BLUE),
    };
    printer.print_kv_line(
        "Config File",
        &format!("{} {file_state}", config_path.display()),
    );
    print_config_summary_rows(cfg, config_path, printer);
    eprintln!();
    if let Some(fb) = feedback.take() {
        fb.render(printer);
        eprintln!();
    }
}

// =============================================================================
/// Wraps [`run_interactive_export`] and surfaces recoverable errors as [`EditorFeedback`].
///
/// # Errors
/// Propagates [`AppError::Cancelled`] on `SIGINT`.
fn run_hub_export(
    cfg: &AppConfig,
    config_path: &Path,
    logger: &Logger,
    printer: ConsolePrinter,
) -> AppResult<Option<EditorFeedback>> {
    match run_interactive_export(cfg, config_path, logger, printer) {
        Ok(fb) => Ok(fb),
        Err(AppError::Cancelled) => Err(AppError::Cancelled),
        Err(err) => Ok(Some(EditorFeedback::Error(err.to_string()))),
    }
}

// =============================================================================
/// Runs `Import` from the hub, updating `cfg`/`logger` and offering daemon reload when needed.
///
/// # Errors
/// Propagates [`AppError::Cancelled`] on `SIGINT`.
fn apply_hub_import(
    cfg: &mut AppConfig,
    config_path: &Path,
    restart_pending: &mut bool,
    cli_flags: (bool, ColorChoice),
    logger: &Logger,
    printer: ConsolePrinter,
) -> AppResult<Option<EditorFeedback>> {
    let (fb, outcome_opt) = match run_interactive_import(Some(config_path), logger, printer) {
        Ok(Some(pair)) => pair,
        Ok(None) => return Ok(None),
        Err(AppError::Cancelled) => return Err(AppError::Cancelled),
        Err(err) => return Ok(Some(EditorFeedback::Error(err.to_string()))),
    };
    let Some(outcome) = outcome_opt else {
        return Ok(Some(fb));
    };
    match outcome {
        ImportOutcome::DatabaseBackup => {
            *restart_pending = true;
            let msg = match fb {
                EditorFeedback::Success(m) | EditorFeedback::Info(m) | EditorFeedback::Error(m) => {
                    m
                }
            };
            offer_service_reload_if_active(restart_pending, msg, logger)
        }
        ImportOutcome::Config(boxed) => {
            let (new_cfg, out) = *boxed;
            *restart_pending |=
                requires_service_restart(cfg, &new_cfg, config_path) || out.unit_updated;
            *cfg = new_cfg;
            reconfigure_editor_logger(cfg, cli_flags, logger);
            finish_imported_config_feedback(config_path, out, restart_pending, logger)
        }
    }
}

// =============================================================================
/// Builds the post-import feedback banner and offers `reload`/`restart` when active.
///
/// # Errors
/// Propagates [`AppError::Cancelled`] on `SIGINT`.
fn finish_imported_config_feedback(
    config_path: &Path,
    out: crate::setup::storage_migration::StorageCommitOutcome,
    restart_pending: &mut bool,
    logger: &Logger,
) -> AppResult<Option<EditorFeedback>> {
    if let Some((_, new_db)) = out.migrated_from_to {
        if out.service_restarted {
            *restart_pending = false;
            return Ok(Some(EditorFeedback::Success(format!(
                "Imported config, migrated DB to '{}', and restarted {SYSTEMD_UNIT_NAME}.",
                new_db.display()
            ))));
        }
        let msg = format!(
            "Imported configuration into '{}' and migrated database to '{}'.",
            config_path.display(),
            new_db.display()
        );
        return offer_service_reload_if_active(restart_pending, msg, logger);
    }
    let msg = format!("Imported configuration into '{}'.", config_path.display());
    offer_service_reload_if_active(restart_pending, msg, logger)
}

//! Interactive `inquire` configuration & sysadmin manager (`cowhome config`).
//!
//! Follows `_project-resources/docs/design_guidelines.md`: concise 1-word labels
//! (`Server`, `FritzBox`, `Weather`, `Limits`, `Tools`, `Backup` — keeping `Configure`
//! `<= 9` items in `vim_mode` even when `Save` is active), `[y/N]`-guarded `Reset`,
//! transient [`EditorFeedback`] banners, live `SIGHUP` reload / `restart`, and `Back` vs `Exit`.

use std::path::Path;

use crate::cli::config_prompts::{EditorFeedback, reset_working_to_defaults};
use crate::cli::config_sections::{
    edit_fritzbox_section, edit_server_and_api_section, edit_system_and_limits_section,
    edit_weather_section,
};
use crate::cli::fritz_test::run_tools_submenu;
use crate::cli::import_export::{run_interactive_export, run_interactive_import};
use crate::cli::input::{prompt_confirm, prompt_select, stdin_is_interactive};
use crate::cli::output::ConsolePrinter;
use crate::cli::status_view::format_api_key_badge;
use crate::core::config::{AppConfig, save_config};
use crate::core::constants::{
    app_meta::{NAME, SOFTWARE_NAME},
    cli_style::{ANSI_GREEN, ANSI_YELLOW},
    fhs_paths::SYSTEMD_UNIT_NAME,
    service_defaults::CREATE_SERVICE,
};
use crate::core::error::{AppError, AppResult};
use crate::core::logger::{ColorChoice, LogLevel, Logger};
use crate::core::security::{PathPresence, probe_path_presence};
use crate::core::validation::{format_host_port, mask_secret};
use crate::setup::systemd::{control_service_unit, query_unit_status};

// =============================================================================
/// Typed actions exposed in the interactive `cowhome config` menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfigMenuAction {
    /// Edit HTTP bind address, port, base URL, API key, and trusted proxies.
    Server,
    /// Edit FritzBox host, credentials, and polling interval.
    Fritzbox,
    /// Edit home coordinates, IANA timezone, and forecast horizon.
    Weather,
    /// Edit rate limits, automation/daemon intervals, or logging.
    Limits,
    /// Open `Tools` sub-selector (`Test` | `Automations`).
    Tools,
    /// Export or import SQLite backups (`YAML` / `JSON` / `TOML`).
    Backup,
    /// Validate and persist pending modifications to `config.toml`.
    SaveChanges,
    /// Restore all settings in memory to built-in defaults (`[y/N]`).
    ResetDefaults,
}

/// Canonical 1-word noun sections (`6` base + `Save` + `Reset` + `Exit` = `9 <= MENU_FILTER_THRESHOLD`).
const BASE_CONFIG_ITEMS: &[(ConfigMenuAction, &str)] = &[
    (ConfigMenuAction::Server, "Server"),
    (ConfigMenuAction::Fritzbox, "FritzBox"),
    (ConfigMenuAction::Weather, "Weather"),
    (ConfigMenuAction::Limits, "Limits"),
    (ConfigMenuAction::Tools, "Tools"),
    (ConfigMenuAction::Backup, "Backup"),
];

// =============================================================================
/// Typed actions inside the `Backup` sub-selector (`Back` / `Esc`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackupMenuAction {
    /// Export SQLite backup or configuration file.
    Export,
    /// Import SQLite backup or configuration file.
    Import,
}

/// Ordered 1-word `(action, label)` slice for `Backup`.
const BACKUP_MENU_ITEMS: &[(BackupMenuAction, &str)] = &[
    (BackupMenuAction::Export, "Export"),
    (BackupMenuAction::Import, "Import"),
];

// =============================================================================
/// Mutable configuration state tracking persisted vs. in-memory settings and notices.
struct ConfigEditorState {
    /// Last persisted configuration snapshot on disk.
    saved: AppConfig,
    /// Working configuration edited interactively before saving.
    working: AppConfig,
    /// Whether `config_path` already exists on disk (enables `Save` on new `--file` targets).
    persisted_on_disk: bool,
    /// Sticky flag tracking saved server/daemon changes until `systemctl restart`.
    restart_pending: bool,
    /// Transient feedback banner rendered above the next `Configure` menu frame.
    feedback: Option<EditorFeedback>,
}

impl ConfigEditorState {
    /// Returns `true` when `working` differs from the persisted `saved` state.
    fn is_dirty(&self) -> bool {
        self.working != self.saved
    }

    /// Returns `true` when `Save` should be offered (`is_dirty` or target file not created yet).
    fn can_save(&self) -> bool {
        self.is_dirty() || !self.persisted_on_disk
    }
}

// =============================================================================
/// Runs the interactive configuration editor (`nested = true` uses `Back`, `false` uses `Exit`).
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
    let mut state = ConfigEditorState {
        saved: initial_config.clone(),
        working: initial_config.clone(),
        persisted_on_disk: probe_path_presence(config_path) != PathPresence::Missing,
        restart_pending: false,
        feedback: None,
    };
    let exit_label = if nested { "Back" } else { "Exit" };

    while step_config_menu(&mut state, config_path, exit_label, cli_flags, logger)? {}
    Ok(())
}

// =============================================================================
/// Renders and processes one interactive configuration menu turn (`false` = leave menu).
///
/// # Errors
/// Returns [`AppError`] on `Ctrl+C` / `EOF` or unrecoverable terminal stream errors.
fn step_config_menu(
    state: &mut ConfigEditorState,
    config_path: &Path,
    exit_label: &str,
    cli_flags: (bool, ColorChoice),
    logger: &Logger,
) -> AppResult<bool> {
    let colors = logger.colors_enabled();
    let printer = ConsolePrinter::new(colors);
    let items = build_config_menu_items(state.can_save());

    render_config_header(state, config_path, printer);
    let Some(action) = prompt_select("", &items, exit_label, colors)? else {
        return Ok(!confirm_leave_menu(state, colors)?);
    };
    state.feedback = dispatch_config_action(action, state, config_path, cli_flags, logger)?;
    Ok(true)
}

// =============================================================================
/// Builds the dynamic `(ConfigMenuAction, &str)` list, inserting `Save` when savable.
fn build_config_menu_items(can_save: bool) -> Vec<(ConfigMenuAction, &'static str)> {
    let mut items = BASE_CONFIG_ITEMS.to_vec();
    if can_save {
        items.push((ConfigMenuAction::SaveChanges, "Save"));
    }
    items.push((ConfigMenuAction::ResetDefaults, "Reset"));
    items
}

// =============================================================================
/// Guards `Back` / `Exit` / `Esc` with `Discard unsaved changes?` when `is_dirty`.
///
/// # Errors
/// Returns [`AppError`] on `Ctrl+C` or terminal I/O failure.
fn confirm_leave_menu(state: &mut ConfigEditorState, colors: bool) -> AppResult<bool> {
    if !state.is_dirty() {
        return Ok(true);
    }
    eprintln!();
    if prompt_confirm("Discard unsaved changes?", false, colors)? == Some(true) {
        return Ok(true);
    }
    state.feedback = Some(EditorFeedback::Info("Kept unsaved changes.".into()));
    Ok(false)
}

// =============================================================================
/// Dispatches `action` and returns optional [`EditorFeedback`] for the next screen frame.
///
/// # Errors
/// Returns [`AppError`] on `Ctrl+C` or terminal I/O failure.
fn dispatch_config_action(
    action: ConfigMenuAction,
    state: &mut ConfigEditorState,
    config_path: &Path,
    cli_flags: (bool, ColorChoice),
    logger: &Logger,
) -> AppResult<Option<EditorFeedback>> {
    let colors = logger.colors_enabled();
    let (_, color_choice) = cli_flags;
    match action {
        ConfigMenuAction::Server => edit_server_and_api_section(&mut state.working, colors),
        ConfigMenuAction::Fritzbox => edit_fritzbox_section(&mut state.working, colors),
        ConfigMenuAction::Weather => edit_weather_section(&mut state.working, colors),
        ConfigMenuAction::Limits => edit_system_and_limits_section(&mut state.working, colors),
        ConfigMenuAction::Tools => {
            run_tools_submenu(
                &state.saved,
                &state.working,
                config_path,
                color_choice,
                logger,
            )?;
            Ok(None)
        }
        ConfigMenuAction::Backup => run_backup_submenu(state, config_path, cli_flags, logger),
        ConfigMenuAction::SaveChanges => save_working_config(state, config_path, cli_flags, logger),
        ConfigMenuAction::ResetDefaults => reset_working_to_defaults(&mut state.working, colors),
    }
}

// =============================================================================
/// Opens the 2-item `Backup` selector (`Export` / `Import`; `Esc` returns immediately).
///
/// # Errors
/// Returns [`AppError`] on `Ctrl+C` or terminal I/O failure.
fn run_backup_submenu(
    state: &mut ConfigEditorState,
    config_path: &Path,
    cli_flags: (bool, ColorChoice),
    logger: &Logger,
) -> AppResult<Option<EditorFeedback>> {
    let colors = logger.colors_enabled();
    let printer = ConsolePrinter::new(colors);
    printer.print_subsection("Backup");
    let Some(action) = prompt_select("", BACKUP_MENU_ITEMS, "Back", colors)? else {
        return Ok(None);
    };
    let outcome = match action {
        BackupMenuAction::Export => {
            run_interactive_export(&state.working, config_path, logger, printer)
        }
        BackupMenuAction::Import => {
            apply_interactive_import(state, config_path, cli_flags, logger, printer)
        }
    };
    match outcome {
        Ok(fb) => Ok(fb),
        Err(AppError::Cancelled) => Err(AppError::Cancelled),
        Err(err) => Ok(Some(EditorFeedback::Error(err.to_string()))),
    }
}

// =============================================================================
/// Runs `Backup -> Import` and synchronizes `state` + `logger` when `config.toml` changed.
///
/// # Errors
/// Returns [`AppError`] on `Ctrl+C`, validation/persistence failure, or terminal I/O error.
fn apply_interactive_import(
    state: &mut ConfigEditorState,
    config_path: &Path,
    cli_flags: (bool, ColorChoice),
    logger: &Logger,
    printer: ConsolePrinter,
) -> AppResult<Option<EditorFeedback>> {
    let Some((fb, imported_cfg)) = run_interactive_import(Some(config_path), logger, printer)?
    else {
        return Ok(None);
    };
    let Some(new_cfg) = imported_cfg else {
        return Ok(Some(fb));
    };
    commit_persisted_state(state, new_cfg, cli_flags, logger);
    let msg = format!("Imported configuration into '{}'.", config_path.display());
    offer_active_service_reload(state, msg, logger)
}

// =============================================================================
/// Updates `state.saved`, `state.working`, `persisted_on_disk`, and `logger` after a disk write.
fn commit_persisted_state(
    state: &mut ConfigEditorState,
    persisted: AppConfig,
    (debug_override, color_choice): (bool, ColorChoice),
    logger: &Logger,
) {
    state.restart_pending |=
        state.saved.server != persisted.server || state.saved.daemon != persisted.daemon;
    state.saved = persisted.clone();
    state.working = persisted;
    state.persisted_on_disk = true;
    let level = if debug_override {
        LogLevel::Debug
    } else {
        state.saved.debug.level
    };
    logger.reconfigure_with_color(
        level,
        state.saved.debug.console_colors,
        color_choice,
        &[
            state.saved.api.api_key_str(),
            state.saved.fritzbox.password_str(),
        ],
    );
}

// =============================================================================
/// Formats the colored persistence badge (`[UNSAVED CHANGES]`, `[not created yet]`, `[saved]`).
fn format_state_badge(state: &ConfigEditorState, printer: ConsolePrinter) -> String {
    if state.is_dirty() {
        printer.colorize("[UNSAVED CHANGES]", ANSI_YELLOW)
    } else if !state.persisted_on_disk {
        printer.colorize("[not created yet]", ANSI_YELLOW)
    } else {
        printer.colorize("[saved]", ANSI_GREEN)
    }
}

// =============================================================================
/// Renders `═══ CowHome Configuration ═══`, current values, state badge, and feedback banner.
fn render_config_header(
    state: &mut ConfigEditorState,
    config_path: &Path,
    printer: ConsolePrinter,
) {
    let state_badge = format_state_badge(state, printer);
    printer.clear_screen();
    printer.print_header(&format!("{SOFTWARE_NAME} Configuration"));
    eprintln!("  Config File:    {} {state_badge}", config_path.display());
    print_config_summary_lines(&state.working, printer);
    if let Some(fb) = state.feedback.take() {
        fb.render(printer);
        eprintln!();
    }
}

// =============================================================================
/// Prints the 4 domain summary rows (`Server`, `FritzBox`, `Weather`, `Limits`) with masked secrets.
fn print_config_summary_lines(cfg: &AppConfig, printer: ConsolePrinter) {
    let fb_user = Some(cfg.fritzbox.username.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("default");
    let vac = printer.enabled_badge(cfg.automation.vacation_mode, "on", "off");
    let rl_on = format!("{}/min", cfg.rate_limit.max_requests_per_minute_per_ip);
    let rl = printer.enabled_badge(cfg.rate_limit.enabled, &rl_on, "off");
    let listen = format_host_port(&cfg.server.host, cfg.server.port);
    let key_badge = format_api_key_badge(cfg.api.api_key_str(), printer);
    let fb_pass = mask_secret(cfg.fritzbox.password_str());
    let w = &cfg.weather;
    eprintln!("  Server:         {listen} · Key: {key_badge}");
    eprintln!(
        "  FritzBox:       {} · User: {fb_user} · Pass: {fb_pass} · Poll: {}s",
        cfg.fritzbox.host, cfg.fritzbox.poll_interval
    );
    eprintln!(
        "  Weather:        {:.4}, {:.4} · {} ({}d)",
        w.latitude, w.longitude, w.timezone, w.forecast_days
    );
    eprintln!(
        "  Limits:         Log: {} · Rate limit: {rl} · Vacation: {vac}\n",
        cfg.debug.level
    );
}

// =============================================================================
/// Validates and atomically writes `state.working` to `config_path`, then offers live reload.
///
/// # Errors
/// Returns [`AppError`] on `Ctrl+C` or terminal failure during the reload prompt.
fn save_working_config(
    state: &mut ConfigEditorState,
    config_path: &Path,
    cli_flags: (bool, ColorChoice),
    logger: &Logger,
) -> AppResult<Option<EditorFeedback>> {
    eprintln!();
    if let Err(err) = save_config(&state.working, config_path) {
        if matches!(err, AppError::Cancelled) {
            return Err(err);
        }
        return Ok(Some(EditorFeedback::Error(err.to_string())));
    }
    let next = state.working.clone();
    commit_persisted_state(state, next, cli_flags, logger);
    logger.info(&format!(
        "Configuration saved to '{}'",
        config_path.display()
    ));
    let saved_msg = format!("Saved configuration to '{}'.", config_path.display());
    offer_active_service_reload(state, saved_msg, logger)
}

// =============================================================================
/// Prompts to `reload` (`SIGHUP`) or `restart` `cowhome.service` when active.
///
/// # Errors
/// Returns [`AppError`] on `Ctrl+C` or terminal failure.
fn offer_active_service_reload(
    state: &mut ConfigEditorState,
    saved_msg: String,
    logger: &Logger,
) -> AppResult<Option<EditorFeedback>> {
    if !CREATE_SERVICE || query_unit_status().active_state != "active" {
        return Ok(Some(EditorFeedback::Success(saved_msg)));
    }
    let (verb, label) = reload_verb_and_prompt(state.restart_pending);
    if prompt_confirm(&label, true, logger.colors_enabled())? != Some(true) {
        return Ok(Some(EditorFeedback::Success(saved_msg)));
    }
    match control_service_unit(verb, logger) {
        Ok(()) => {
            state.restart_pending = false;
            Ok(Some(EditorFeedback::Success(format!(
                "{saved_msg} Applied '{verb}' on {SYSTEMD_UNIT_NAME}."
            ))))
        }
        Err(AppError::Cancelled) => Err(AppError::Cancelled),
        Err(err) => Ok(Some(EditorFeedback::Error(format!(
            "{saved_msg} Service '{verb}' failed: {err}"
        )))),
    }
}

// =============================================================================
/// Selects `("restart", ...)` when server/daemon fields changed, else `("reload", ...)`.
fn reload_verb_and_prompt(restart_pending: bool) -> (&'static str, String) {
    if restart_pending {
        (
            "restart",
            format!("Restart {SYSTEMD_UNIT_NAME} now to apply server/daemon changes?"),
        )
    } else {
        (
            "reload",
            format!("Reload {SYSTEMD_UNIT_NAME} now (SIGHUP) to apply changes?"),
        )
    }
}

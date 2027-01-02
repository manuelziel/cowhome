//! Stage 2 interactive `inquire` `config.toml` draft editor (`cowhome config -> Settings`).
//!
//! Follows `_project-resources/docs/design_guidelines.md` and sibling parity (`cowbox`,
//! `cownet`, `cowapi`): 6 canonical 1-word sections (`Server`, `FritzBox`, `Weather`,
//! `Storage`, `Limits`, `General`) so even with dynamic `Save` + `Reset` + `Back` total
//! items stay `<= 9` (`j`/`k` vim mode), with live DB migration & `SIGHUP` reload.

use std::path::Path;

use crate::cli::config_prompts::{EditorFeedback, reset_working_to_defaults};
use crate::cli::config_sections::{
    edit_fritzbox_section, edit_general_section, edit_rate_limit_section,
    edit_server_and_api_section, edit_storage_section, edit_weather_section,
};
use crate::cli::input::{prompt_confirm, prompt_select};
use crate::cli::output::ConsolePrinter;
use crate::cli::status_view::format_api_key_badge;
use crate::core::config::{AppConfig, resolve_database_path};
use crate::core::constants::{
    app_meta::SOFTWARE_NAME,
    cli_style::{ANSI_BLUE, ANSI_GREEN, ANSI_YELLOW},
    fhs_paths::SYSTEMD_UNIT_NAME,
    service_defaults::CREATE_SERVICE,
};
use crate::core::error::{AppError, AppResult};
use crate::core::logger::{ColorChoice, LogLevel, Logger};
use crate::core::security::{PathPresence, probe_path_presence};
use crate::core::validation::{format_host_port, mask_secret};
use crate::setup::storage_migration::{
    StorageCommitOutcome, check_migration_target_conflict, is_service_running_or_transitioning,
    persist_config_with_storage_sync,
};
use crate::setup::systemd::{control_service_unit, query_unit_status};

// =============================================================================
/// Typed actions exposed in `cowhome config -> Settings` (`config.toml`, max `9` items).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsMenuAction {
    /// Edit HTTP bind host/port, `base_url`, `api_key`, and `trusted_proxies`.
    Server,
    /// Edit FritzBox host, credentials, and polling interval.
    Fritzbox,
    /// Edit home coordinates, IANA timezone, and forecast horizon.
    Weather,
    /// Edit SQLite database directory (`[directories]`) and retention (`[storage]`).
    Storage,
    /// Edit sliding-window HTTP rate-limiting thresholds (`[rate_limit]`).
    Limits,
    /// Edit `Automation` (`[automation]`, `[daemon]`) and `Logging` (`[debug]`).
    General,
    /// Validate and persist pending modifications (migrating `cowhome.db` if path changed).
    SaveChanges,
    /// Restore all TOML settings in memory to built-in defaults (`[y/N]`).
    ResetDefaults,
}

/// Canonical 6-item domain sections (`6` + `Save` + `Reset` + `Back` = `9 <= 9`).
const BASE_SETTINGS_ITEMS: &[(SettingsMenuAction, &str)] = &[
    (SettingsMenuAction::Server, "Server"),
    (SettingsMenuAction::Fritzbox, "FritzBox"),
    (SettingsMenuAction::Weather, "Weather"),
    (SettingsMenuAction::Storage, "Storage"),
    (SettingsMenuAction::Limits, "Limits"),
    (SettingsMenuAction::General, "General"),
];

// =============================================================================
/// Mutable draft state tracking persisted vs. in-memory `AppConfig` and notices.
struct SettingsEditorState {
    /// Last persisted configuration snapshot on disk.
    saved: AppConfig,
    /// Working configuration edited interactively before saving.
    working: AppConfig,
    /// Permission-aware presence of `config_path` (`Present`, `Missing`, or `Restricted`).
    config_presence: PathPresence,
    /// Sticky flag tracking saved non-hot-reloadable changes until `systemctl restart`.
    restart_pending: bool,
    /// Transient feedback banner rendered above the next `Settings` menu frame.
    feedback: Option<EditorFeedback>,
}

impl SettingsEditorState {
    /// Returns `true` when `working` differs from the persisted `saved` state.
    fn is_dirty(&self) -> bool {
        self.working != self.saved
    }

    /// Returns `true` when `Save` should be offered (`is_dirty` or target file not created yet).
    fn can_save(&self) -> bool {
        self.is_dirty() || self.config_presence == PathPresence::Missing
    }
}

// =============================================================================
/// Runs the interactive `Settings` (`config.toml`) submenu and updates `current_cfg` on save.
///
/// # Errors
/// Returns [`AppError`] on `Ctrl+C` (`130`) or unrecoverable terminal I/O failure.
pub fn run_settings_menu(
    current_cfg: &mut AppConfig,
    config_path: &Path,
    restart_pending: &mut bool,
    cli_flags: (bool, ColorChoice),
    logger: &Logger,
) -> AppResult<Option<EditorFeedback>> {
    let initial_presence = probe_path_presence(config_path);
    let mut state = SettingsEditorState {
        saved: current_cfg.clone(),
        working: current_cfg.clone(),
        config_presence: initial_presence,
        restart_pending: *restart_pending,
        feedback: None,
    };
    while step_settings_menu(&mut state, config_path, cli_flags, logger)? {}

    *restart_pending = state.restart_pending;
    let created =
        initial_presence == PathPresence::Missing && state.config_presence == PathPresence::Present;
    let changed = state.saved != *current_cfg || created;
    *current_cfg = state.saved;
    if changed {
        Ok(Some(EditorFeedback::Success(format!(
            "Saved Settings to '{}'.",
            config_path.display()
        ))))
    } else {
        Ok(None)
    }
}

// =============================================================================
/// Renders and processes one `Settings` menu turn (`false` = return to `Configuration` hub).
///
/// # Errors
/// Returns [`AppError`] on `Ctrl+C` / `EOF` or unrecoverable terminal stream errors.
fn step_settings_menu(
    state: &mut SettingsEditorState,
    config_path: &Path,
    cli_flags: (bool, ColorChoice),
    logger: &Logger,
) -> AppResult<bool> {
    let colors = logger.colors_enabled();
    let printer = ConsolePrinter::new(colors);
    let items = build_settings_items(state.can_save());

    render_settings_header(state, config_path, printer);
    let Some(action) = prompt_select("", &items, "Back", colors)? else {
        return Ok(!confirm_leave_settings(state, colors)?);
    };
    state.feedback = dispatch_settings_action(action, state, config_path, cli_flags, logger)?;
    Ok(true)
}

// =============================================================================
/// Builds the dynamic `(SettingsMenuAction, &str)` list, inserting `Save` when dirty.
fn build_settings_items(can_save: bool) -> Vec<(SettingsMenuAction, &'static str)> {
    let mut items = BASE_SETTINGS_ITEMS.to_vec();
    if can_save {
        items.push((SettingsMenuAction::SaveChanges, "Save"));
    }
    items.push((SettingsMenuAction::ResetDefaults, "Reset"));
    items
}

// =============================================================================
/// Guards `Back` / `Esc` with `Discard unsaved changes?` when `is_dirty`.
///
/// # Errors
/// Returns [`AppError`] on `Ctrl+C` or terminal I/O failure.
fn confirm_leave_settings(state: &mut SettingsEditorState, colors: bool) -> AppResult<bool> {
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
fn dispatch_settings_action(
    action: SettingsMenuAction,
    state: &mut SettingsEditorState,
    config_path: &Path,
    cli_flags: (bool, ColorChoice),
    logger: &Logger,
) -> AppResult<Option<EditorFeedback>> {
    let colors = logger.colors_enabled();
    match action {
        SettingsMenuAction::Server => edit_server_and_api_section(&mut state.working, colors),
        SettingsMenuAction::Fritzbox => edit_fritzbox_section(&mut state.working, colors),
        SettingsMenuAction::Weather => edit_weather_section(&mut state.working, colors),
        SettingsMenuAction::Storage => {
            edit_storage_section(&mut state.working, config_path, colors)
        }
        SettingsMenuAction::Limits => edit_rate_limit_section(&mut state.working, colors),
        SettingsMenuAction::General => edit_general_section(&mut state.working, colors),
        SettingsMenuAction::SaveChanges => {
            save_working_settings(state, config_path, cli_flags, logger)
        }
        SettingsMenuAction::ResetDefaults => reset_working_to_defaults(&mut state.working, colors),
    }
}

// =============================================================================
/// Formats the colored persistence badge (`[UNSAVED CHANGES]`, `[restricted]`, `[not created yet]`, `[saved]`).
fn format_state_badge(state: &SettingsEditorState, printer: ConsolePrinter) -> String {
    if state.is_dirty() {
        return printer.colorize("[UNSAVED CHANGES]", ANSI_YELLOW);
    }
    match state.config_presence {
        PathPresence::Restricted => printer.colorize("[restricted — re-run with sudo]", ANSI_BLUE),
        PathPresence::Missing => printer.colorize("[not created yet]", ANSI_YELLOW),
        PathPresence::Present => printer.colorize("[saved]", ANSI_GREEN),
    }
}

// =============================================================================
/// Renders `═══ CowHome Settings ═══`, summary rows in menu order, and feedback banner.
fn render_settings_header(
    state: &mut SettingsEditorState,
    config_path: &Path,
    printer: ConsolePrinter,
) {
    let badge = format_state_badge(state, printer);
    printer.clear_screen();
    printer.print_header(&format!("{SOFTWARE_NAME} Settings"));
    printer.print_kv_line("Config File", &format!("{} {badge}", config_path.display()));
    print_config_summary_rows(&state.working, config_path, printer);
    eprintln!();
    if let Some(fb) = state.feedback.take() {
        fb.render(printer);
        eprintln!();
    }
}

// =============================================================================
/// Prints the 6 domain summary rows (`Server`..`General`) shared across Hub and `Settings`.
pub(crate) fn print_config_summary_rows(
    cfg: &AppConfig,
    config_path: &Path,
    printer: ConsolePrinter,
) {
    let fb_user = Some(cfg.fritzbox.username.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("default");
    let listen = format_host_port(&cfg.server.host, cfg.server.port);
    let key_badge = format_api_key_badge(cfg.api.api_key_str(), printer);
    let fb_pass = mask_secret(cfg.fritzbox.password_str());
    let w = &cfg.weather;
    let db_path = resolve_database_path(cfg, Some(config_path));
    let srv_row = format!("{listen} · {} · Key: {key_badge}", cfg.server.base_url);
    let fb_row = format!(
        "{} · User: {fb_user} · Pass: {fb_pass} · Poll: {} s",
        cfg.fritzbox.host, cfg.fritzbox.poll_interval
    );
    let w_row = format!(
        "{:.4}, {:.4} · {} · {} d",
        w.latitude, w.longitude, w.timezone, w.forecast_days
    );
    let st_row = format!(
        "{} · Retention: {} d",
        db_path.display(),
        cfg.storage.retention_days
    );
    printer.print_kv_line("Server", &srv_row);
    printer.print_kv_line("FritzBox", &fb_row);
    printer.print_kv_line("Weather", &w_row);
    printer.print_kv_line("Storage", &st_row);
    print_lower_summary_rows(cfg, printer);
}

// =============================================================================
/// Prints `Limits` and `General` summary rows in exact Stage 2 menu order.
fn print_lower_summary_rows(cfg: &AppConfig, printer: ConsolePrinter) {
    let rl_on = format!(
        "{}/min · {} logins/{} s",
        cfg.rate_limit.max_requests_per_minute_per_ip,
        cfg.rate_limit.max_login_attempts,
        cfg.rate_limit.window
    );
    let rl = printer.enabled_badge(cfg.rate_limit.enabled, &rl_on, "disabled");
    let vac = printer.enabled_badge(cfg.automation.vacation_mode, "on", "off");
    let workers = printer.enabled_badge(cfg.daemon.enabled, "enabled", "disabled");
    let colors = printer.enabled_badge(cfg.debug.console_colors, "on", "off");
    printer.print_kv_line("Limits", &rl);
    printer.print_kv_line(
        "General",
        &format!(
            "Rules: {} s · Vacation: {vac} · Workers: {workers} · Log: {} · Colors: {colors}",
            cfg.automation.interval, cfg.debug.level
        ),
    );
}

// =============================================================================
/// Validates, optionally migrates `cowhome.db`, writes `config.toml`, and offers live reload.
///
/// # Errors
/// Returns [`AppError`] on `Ctrl+C` or terminal failure during prompts.
fn save_working_settings(
    state: &mut SettingsEditorState,
    config_path: &Path,
    cli_flags: (bool, ColorChoice),
    logger: &Logger,
) -> AppResult<Option<EditorFeedback>> {
    eprintln!();
    let colors = logger.colors_enabled();
    let overwrite_db = match confirm_target_db_overwrite(state, config_path, colors) {
        Ok(Some(allow)) => allow,
        Ok(None) => {
            return Ok(Some(EditorFeedback::Info(
                "Save cancelled (existing target database preserved).".into(),
            )));
        }
        Err(AppError::Cancelled) => return Err(AppError::Cancelled),
        Err(err) => return Ok(Some(EditorFeedback::Error(err.to_string()))),
    };
    let outcome = match persist_config_with_storage_sync(
        Some(&state.saved),
        &state.working,
        config_path,
        (true, overwrite_db),
        logger,
    ) {
        Ok(out) => out,
        Err(AppError::Cancelled) => return Err(AppError::Cancelled),
        Err(err) => return Ok(Some(EditorFeedback::Error(err.to_string()))),
    };
    finalize_saved_settings(state, config_path, outcome, cli_flags, logger)
}

// =============================================================================
/// Prompts `[y/N]` if migrating `cowhome.db` would replace an existing DB at the new path.
///
/// # Errors
/// Returns [`AppError`] on symlink/special-file detection or `Ctrl+C`.
fn confirm_target_db_overwrite(
    state: &SettingsEditorState,
    config_path: &Path,
    colors: bool,
) -> AppResult<Option<bool>> {
    let Some(conflict_db) =
        check_migration_target_conflict(Some(&state.saved), &state.working, config_path)?
    else {
        return Ok(Some(false));
    };
    let question = format!(
        "Target database '{}' already exists. Overwrite with current database?",
        conflict_db.display()
    );
    match prompt_confirm(&question, false, colors)? {
        Some(true) => Ok(Some(true)),
        Some(false) | None => Ok(None),
    }
}

// =============================================================================
/// Updates editor state + `logger` after persistence and prompts for `reload` / `restart`.
///
/// # Errors
/// Returns [`AppError`] on `Ctrl+C` or terminal failure.
fn finalize_saved_settings(
    state: &mut SettingsEditorState,
    config_path: &Path,
    outcome: StorageCommitOutcome,
    cli_flags: (bool, ColorChoice),
    logger: &Logger,
) -> AppResult<Option<EditorFeedback>> {
    state.restart_pending |=
        requires_service_restart(&state.saved, &state.working, config_path) || outcome.unit_updated;
    state.saved = state.working.clone();
    state.config_presence = PathPresence::Present;
    reconfigure_editor_logger(&state.saved, cli_flags, logger);

    if let Some((_, new_db)) = outcome.migrated_from_to {
        if outcome.service_restarted {
            state.restart_pending = false;
            return Ok(Some(EditorFeedback::Success(format!(
                "Saved configuration, migrated database to '{}', and restarted {SYSTEMD_UNIT_NAME}.",
                new_db.display()
            ))));
        }
        let msg = format!(
            "Saved configuration to '{}' and migrated database to '{}'.",
            config_path.display(),
            new_db.display()
        );
        return offer_service_reload_if_active(&mut state.restart_pending, msg, logger);
    }
    let saved_msg = format!("Saved configuration to '{}'.", config_path.display());
    offer_service_reload_if_active(&mut state.restart_pending, saved_msg, logger)
}

// =============================================================================
/// Reconfigures `logger` verbosity, ANSI colors, and redacted secrets in memory.
pub(crate) fn reconfigure_editor_logger(
    cfg: &AppConfig,
    (debug_override, color_choice): (bool, ColorChoice),
    logger: &Logger,
) {
    let level = if debug_override {
        LogLevel::Debug
    } else {
        cfg.debug.level
    };
    logger.reconfigure_with_color(
        level,
        cfg.debug.console_colors,
        color_choice,
        &[cfg.api.api_key_str(), cfg.fritzbox.password_str()],
    );
}

// =============================================================================
/// Returns `true` when modified fields require `systemctl restart` instead of `SIGHUP` reload.
pub(crate) fn requires_service_restart(
    previous: &AppConfig,
    updated: &AppConfig,
    config_path: &Path,
) -> bool {
    previous.server != updated.server
        || previous.daemon != updated.daemon
        || resolve_database_path(previous, Some(config_path))
            != resolve_database_path(updated, Some(config_path))
}

// =============================================================================
/// Prompts to `reload` (`SIGHUP`) or `restart` `cowhome.service` when currently active.
///
/// # Errors
/// Returns [`AppError`] on `Ctrl+C` or terminal failure.
pub(crate) fn offer_service_reload_if_active(
    restart_pending: &mut bool,
    saved_msg: String,
    logger: &Logger,
) -> AppResult<Option<EditorFeedback>> {
    if !CREATE_SERVICE || !is_service_running_or_transitioning(&query_unit_status().active_state) {
        return Ok(Some(EditorFeedback::Success(saved_msg)));
    }
    let (verb, prompt) = reload_verb_and_prompt(*restart_pending);
    if prompt_confirm(&prompt, true, logger.colors_enabled())? != Some(true) {
        return Ok(Some(EditorFeedback::Success(saved_msg)));
    }
    match control_service_unit(verb, logger) {
        Ok(()) => {
            *restart_pending = false;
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
/// Selects `("restart", ...)` when non-hot-reloadable fields changed, else `("reload", ...)`.
fn reload_verb_and_prompt(restart_pending: bool) -> (&'static str, String) {
    if restart_pending {
        (
            "restart",
            format!("Restart {SYSTEMD_UNIT_NAME} now to apply server/daemon/storage changes?"),
        )
    } else {
        (
            "reload",
            format!("Reload {SYSTEMD_UNIT_NAME} now (SIGHUP) to apply changes?"),
        )
    }
}

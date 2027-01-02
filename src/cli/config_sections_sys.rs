//! Interactive `inquire` editors for `Storage`, `Limits`, and `General` (`cowhome config -> Settings`).
//!
//! Separated from [`super::config_sections`] so both TUI dialog modules stay well below
//! `400` lines while supporting single-field `Esc` step-back across every prompt.

use std::path::Path;

use super::config_sections::{StepOutcome, apply_opt, run_stepped_prompts};
use crate::cli::config_prompts::{
    EditorFeedback, edit_debug_section, prompt_u32_positive, prompt_u64_seconds,
};
use crate::cli::input::{prompt_confirm, prompt_int, prompt_select, prompt_validated_text};
use crate::cli::output::ConsolePrinter;
use crate::core::config::{
    AppConfig, RateLimitConfig, resolve_database_path, validate_data_directory_path,
};
use crate::core::constants::cli_style::{ANSI_CYAN, ANSI_DIM};
use crate::core::domain_constants::analytics::history_defaults::MAX_RETENTION_DAYS;
use crate::core::error::AppResult;

// =============================================================================
/// Typed sub-sections inside `Settings -> General` (`<= 9` items -> `j`/`k` vim mode).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GeneralSubsection {
    /// Edit rules evaluation interval, vacation mode, and background daemon flag.
    Automation,
    /// Edit log verbosity and ANSI console colors (`[debug]`).
    Logging,
}

/// Concise 1-word sub-sections inside `Settings -> General`.
const GENERAL_SUBSECTIONS: &[(GeneralSubsection, &str)] = &[
    (GeneralSubsection::Automation, "Automation"),
    (GeneralSubsection::Logging, "Logging"),
];

// =============================================================================
/// Edits `[directories]` (`path_data`) and `[storage]` (`retention_days`) with 1-field `Esc`.
///
/// # Errors
/// Returns [`crate::core::error::AppError`] on `Ctrl+C` or terminal failure.
pub fn edit_storage_section(
    working: &mut AppConfig,
    config_path: &Path,
    colors: bool,
) -> AppResult<Option<EditorFeedback>> {
    let printer = ConsolePrinter::new(colors);
    printer.print_subsection("Storage");
    let cur_db = resolve_database_path(working, Some(config_path));
    eprintln!(
        "  {} {}",
        printer.colorize("Current database:", ANSI_DIM),
        printer.colorize(&cur_db.display().to_string(), ANSI_CYAN)
    );
    let mut draft = (
        working.directories.path_data.clone(),
        working.storage.retention_days,
    );
    if !run_stepped_prompts(2, |step| prompt_storage_step(&mut draft, step, colors))? {
        return Ok(None);
    }
    if draft.0 == working.directories.path_data && draft.1 == working.storage.retention_days {
        return Ok(Some(EditorFeedback::Info("Storage unchanged.".into())));
    }
    working.directories.path_data = draft.0;
    working.storage.retention_days = draft.1;
    let next_db = resolve_database_path(working, Some(config_path));
    Ok(Some(EditorFeedback::Success(format!(
        "Updated Storage (target DB: '{}'; select 'Save' to apply/migrate).",
        next_db.display()
    ))))
}

// =============================================================================
/// Executes one field prompt (`0..2`) of `Settings -> Storage`.
///
/// # Errors
/// Returns [`crate::core::error::AppError`] on `Ctrl+C` or terminal failure.
fn prompt_storage_step(
    draft: &mut (String, u32),
    step: usize,
    colors: bool,
) -> AppResult<StepOutcome> {
    if step == 0 {
        let label = "Database directory (relative to /var/lib/cowhome or absolute mount)";
        let err = "Enter a valid directory path (no '..', protected OS/home root, or .db file)";
        let opt = prompt_validated_text(
            label,
            Some(&draft.0),
            |s| validate_data_directory_path(s).is_ok(),
            err,
            colors,
        )?;
        return Ok(apply_opt(opt, &mut draft.0));
    }
    let max_ret = i64::from(MAX_RETENTION_DAYS);
    let cur_ret = i64::from(draft.1).clamp(1, max_ret);
    let label = "History retention in days (1..3650)";
    let opt = prompt_int(label, 1, max_ret, cur_ret, colors)?
        .map(|v| u32::try_from(v).unwrap_or(draft.1));
    Ok(apply_opt(opt, &mut draft.1))
}

// =============================================================================
/// Edits `working.rate_limit` (`enabled`, `window`, `max_login_attempts`, `rpm`) with 1-field `Esc`.
///
/// # Errors
/// Returns [`crate::core::error::AppError`] on `Ctrl+C` or terminal failure.
pub fn edit_rate_limit_section(
    working: &mut AppConfig,
    colors: bool,
) -> AppResult<Option<EditorFeedback>> {
    ConsolePrinter::new(colors).print_subsection("Limits");
    let mut draft = working.rate_limit.clone();
    if !run_stepped_prompts(4, |step| prompt_rate_limit_step(&mut draft, step, colors))? {
        return Ok(None);
    }
    if draft == working.rate_limit {
        return Ok(Some(EditorFeedback::Info(
            "Rate-Limiting unchanged.".into(),
        )));
    }
    working.rate_limit = draft;
    Ok(Some(EditorFeedback::Success(
        "Updated Limits settings.".into(),
    )))
}

// =============================================================================
/// Executes one field prompt (`0..4`) of `Settings -> Limits`.
///
/// # Errors
/// Returns [`crate::core::error::AppError`] on `Ctrl+C` or terminal failure.
fn prompt_rate_limit_step(
    draft: &mut RateLimitConfig,
    step: usize,
    colors: bool,
) -> AppResult<StepOutcome> {
    match step {
        0 => Ok(apply_opt(
            prompt_confirm("Enable rate limiting?", draft.enabled, colors)?,
            &mut draft.enabled,
        )),
        1 => Ok(apply_opt(
            prompt_u64_seconds("Lockout window in seconds", draft.window, colors)?,
            &mut draft.window,
        )),
        2 => Ok(apply_opt(
            prompt_u32_positive("Max failed logins", draft.max_login_attempts, colors)?,
            &mut draft.max_login_attempts,
        )),
        _ => Ok(apply_opt(
            prompt_u32_positive(
                "Max requests/min per IP",
                draft.max_requests_per_minute_per_ip,
                colors,
            )?,
            &mut draft.max_requests_per_minute_per_ip,
        )),
    }
}

// =============================================================================
/// Opens the `Settings -> General` submenu (`Automation` | `Logging`; `<= 9` items).
///
/// # Errors
/// Returns [`crate::core::error::AppError`] on `Ctrl+C` or terminal failure.
pub fn edit_general_section(
    working: &mut AppConfig,
    colors: bool,
) -> AppResult<Option<EditorFeedback>> {
    let initial = (
        working.automation.clone(),
        working.daemon.clone(),
        working.debug.clone(),
    );
    let printer = ConsolePrinter::new(colors);
    let mut feedback: Option<EditorFeedback> = None;
    loop {
        render_general_header(working, &mut feedback, printer);
        let Some(selected) = prompt_select("", GENERAL_SUBSECTIONS, "Back", colors)? else {
            break;
        };
        eprintln!();
        feedback = match selected {
            GeneralSubsection::Automation => edit_automation_and_daemon_fields(working, colors)?,
            GeneralSubsection::Logging => edit_debug_section(working, colors)?,
        };
    }
    if working.automation == initial.0 && working.daemon == initial.1 && working.debug == initial.2
    {
        Ok(None)
    } else {
        Ok(Some(EditorFeedback::Success(
            "Updated General settings.".into(),
        )))
    }
}

// =============================================================================
/// Renders `═══ General ═══` summary rows (`Automation`, `Logging`) and transient feedback.
fn render_general_header(
    cfg: &AppConfig,
    feedback: &mut Option<EditorFeedback>,
    printer: ConsolePrinter,
) {
    printer.clear_screen();
    printer.print_header("General");
    let vac = printer.enabled_badge(cfg.automation.vacation_mode, "on", "off");
    let workers = printer.enabled_badge(cfg.daemon.enabled, "enabled", "disabled");
    let colors_badge = printer.enabled_badge(cfg.debug.console_colors, "enabled", "disabled");
    printer.print_kv_line(
        "Automation",
        &format!(
            "{} s cycle · Vacation: {vac} · Workers: {workers}",
            cfg.automation.interval
        ),
    );
    printer.print_kv_line(
        "Logging",
        &format!("{} · Colors: {colors_badge}", cfg.debug.level),
    );
    eprintln!();
    if let Some(fb) = feedback.take() {
        fb.render(printer);
        eprintln!();
    }
}

// =============================================================================
/// Edits `working.automation` (`interval`, `vacation_mode`) and `working.daemon.enabled`.
///
/// # Errors
/// Returns [`crate::core::error::AppError`] on `Ctrl+C` or terminal failure.
fn edit_automation_and_daemon_fields(
    working: &mut AppConfig,
    colors: bool,
) -> AppResult<Option<EditorFeedback>> {
    let mut draft = (
        working.automation.interval,
        working.automation.vacation_mode,
        working.daemon.enabled,
    );
    if !run_stepped_prompts(3, |step| prompt_automation_step(&mut draft, step, colors))? {
        return Ok(None);
    }
    let unchanged = draft.0 == working.automation.interval
        && draft.1 == working.automation.vacation_mode
        && draft.2 == working.daemon.enabled;
    working.automation.interval = draft.0;
    working.automation.vacation_mode = draft.1;
    working.daemon.enabled = draft.2;
    let fb = if unchanged {
        EditorFeedback::Info("Automation settings unchanged.".into())
    } else {
        EditorFeedback::Success("Updated Automation settings.".into())
    };
    Ok(Some(fb))
}

// =============================================================================
/// Executes one field prompt (`0..3`) of `Settings -> General -> Automation`.
///
/// # Errors
/// Returns [`crate::core::error::AppError`] on `Ctrl+C` or terminal failure.
fn prompt_automation_step(
    draft: &mut (u64, bool, bool),
    step: usize,
    colors: bool,
) -> AppResult<StepOutcome> {
    match step {
        0 => Ok(apply_opt(
            prompt_u64_seconds("Rules evaluation interval in seconds", draft.0, colors)?,
            &mut draft.0,
        )),
        1 => Ok(apply_opt(
            prompt_confirm("Enable global vacation mode?", draft.1, colors)?,
            &mut draft.1,
        )),
        _ => Ok(apply_opt(
            prompt_confirm("Enable background workers?", draft.2, colors)?,
            &mut draft.2,
        )),
    }
}

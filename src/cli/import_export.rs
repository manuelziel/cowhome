//! Backup and configuration export (`cowhome export`) and format detection.
//!
//! Re-exports [`ImportedConfigResult`], [`run_import`], and [`run_interactive_import`]
//! from `import_flow` so export and import workflows each stay `< 350` lines.

use std::path::{Path, PathBuf};

use clap::ValueEnum;

pub use super::import_flow::{
    ImportOutcome, ImportedConfigResult, run_import, run_interactive_import,
};
use crate::cli::backup_db::build_db_backup_value;
use crate::cli::config_prompts::EditorFeedback;
use crate::cli::input::{prompt_confirm, prompt_select_at, prompt_text, stdin_is_interactive};
use crate::cli::output::ConsolePrinter;
use crate::cli::yaml_codec::{emit_yaml_document, parse_yaml_document};
use crate::core::config::{
    AppConfig, format_config_toml, is_system_data_context, load_config_file, resolve_config_path,
};
use crate::core::constants::{
    app_meta::{NAME, SOFTWARE_NAME},
    fhs_paths::{CONFIG_FILE, SYSTEMD_UNIT_NAME},
    service_defaults::{CREATE_SERVICE, PRIVATE_FILE_MODE},
};
use crate::core::error::{AppError, AppResult};
use crate::core::logger::Logger;
use crate::core::security::{
    PathPresence, apply_caller_ownership_if_sudo, atomic_write_file, ensure_local_parent_dirs,
    expand_tilde, is_root, probe_path_presence, stat_regular_nofollow,
};
use crate::core::validation::validate_cli_path;
use crate::setup::storage_migration::is_service_running_or_transitioning;
use crate::setup::systemd::{control_service_unit, query_unit_status};

/// Canonical export format selector items matching `cowbox`, `cownet`, and `cowapi`.
const EXPORT_FORMAT_ITEMS: &[(ConfigFormat, &str)] = &[
    (ConfigFormat::Json, "JSON"),
    (ConfigFormat::Yaml, "YAML"),
    (ConfigFormat::Toml, "TOML"),
];

/// Top-level keys identifying an `AppConfig` (`config.toml`) document in JSON or YAML.
const APP_CONFIG_KEYS: &[&str] = &[
    "debug",
    "server",
    "api",
    "directories",
    "storage",
    "rate_limit",
    "fritzbox",
    "daemon",
    "weather",
    "automation",
];

// =============================================================================
/// Serialization format supported by `export` and `import`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum ConfigFormat {
    /// Pretty-printed `JSON` (`RFC 8259`).
    #[default]
    Json,
    /// Two-space indented `YAML 1.2` block mapping.
    #[value(alias = "yml")]
    Yaml,
    /// `TOML v1.0` configuration document (`config.toml`).
    Toml,
}

impl ConfigFormat {
    /// Detects the document format from file extension or leading content token.
    #[must_use]
    pub fn detect(path: &Path, content: &str) -> Self {
        if let Some(ext) = path.extension().and_then(|s| s.to_str()) {
            match ext.to_ascii_lowercase().as_str() {
                "json" => return Self::Json,
                "yaml" | "yml" => return Self::Yaml,
                "toml" => return Self::Toml,
                _ => {}
            }
        }
        let trimmed = content.trim_start();
        if trimmed.starts_with('{') {
            Self::Json
        } else if trimmed
            .lines()
            .filter(|l| !l.trim_start().starts_with('#'))
            .any(|l| l.trim_start().starts_with('['))
        {
            Self::Toml
        } else {
            Self::Yaml
        }
    }

    /// Returns the canonical lowercase file extension for this format.
    const fn extension(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Yaml => "yaml",
            Self::Toml => "toml",
        }
    }
}

// =============================================================================
/// Bundled CLI parameters for `cowhome export`.
#[derive(Debug, Clone)]
pub struct ExportRequest<'a> {
    /// Selected serialization format (`Json`, `Yaml`, or `Toml`).
    pub format: ConfigFormat,
    /// Optional destination file (`None` writes pure data to `stdout`).
    pub output_file: Option<&'a Path>,
    /// Allow replacing an existing `output_file`.
    pub overwrite: bool,
    /// Optional explicit `config.toml` path (`--file`).
    pub explicit_cfg: Option<&'a Path>,
    /// Suppress non-error confirmation messages on `stderr`.
    pub quiet: bool,
}

// =============================================================================
/// Exports CowHome backup (`JSON`/`YAML`) or redacted `config.toml` (`TOML`) to `stdout` or `0600` file.
///
/// # Errors
/// Returns [`AppError`] on config/DB read failure, existing file without `--overwrite`, or I/O.
pub fn run_export(
    req: &ExportRequest<'_>,
    logger: &Logger,
    printer: ConsolePrinter,
) -> AppResult<()> {
    let (cfg, cfg_path) = load_config_file(req.explicit_cfg)?;
    let encoded = render_export_payload(&cfg, Some(&cfg_path), req.format, logger)?;

    let Some(raw_dest) = req.output_file else {
        printer.stdout_line(encoded.trim_end());
        return Ok(());
    };

    validate_cli_path(raw_dest, "Export output path")?;
    let dest = resolve_user_path(raw_dest)?;
    write_private_export_file(&dest, &encoded, req.overwrite)?;
    logger.info(&format!("Exported configuration to '{}'", dest.display()));
    if !req.quiet {
        printer.print_success(&format!(
            "Exported configuration to '{}' (mode 0600)",
            dest.display()
        ));
    }
    Ok(())
}

// =============================================================================
/// Outcome of a single interactive export write attempt in [`run_interactive_export`].
enum ExportWriteAttempt {
    /// Export succeeded or was explicitly cancelled via `No`; return banner to hub.
    Done(EditorFeedback),
    /// Validation/write error or `Esc` on overwrite prompt; remain on path prompt.
    RetryPath,
}

// =============================================================================
/// Interactive TUI export workflow (`cowhome config -> Export`), unified with `cowbox` & `cownet`.
///
/// # Errors
/// Returns [`AppError`] on `Ctrl+C` (`Cancelled`) or terminal stream failure.
pub fn run_interactive_export(
    config: &AppConfig,
    config_path: &Path,
    logger: &Logger,
    printer: ConsolePrinter,
) -> AppResult<Option<EditorFeedback>> {
    let colors = logger.colors_enabled();
    printer.print_subsection("Export");
    let (mut step, mut fmt_idx, mut fmt) = (0usize, 0usize, ConfigFormat::Json);
    let mut path_draft = String::new();
    loop {
        if step == 0 {
            let Some(chosen) = prompt_export_format(fmt_idx, colors)? else {
                return Ok(None);
            };
            fmt = chosen;
            fmt_idx = export_format_index(fmt);
            sync_export_path_draft(&mut path_draft, fmt);
            step = 1;
            continue;
        }
        let Some(raw) = prompt_text("Export destination file path", Some(&path_draft), colors)?
            .filter(|s| !s.trim().is_empty())
        else {
            step = 0;
            continue;
        };
        path_draft = raw;
        if let ExportWriteAttempt::Done(fb) =
            attempt_export_write(config, config_path, fmt, &path_draft, logger, printer)?
        {
            return Ok(Some(fb));
        }
    }
}

// =============================================================================
/// Prompts the user to select an export format (`JSON`/`YAML`/`TOML`) with `"Back"`.
///
/// # Errors
/// Propagates [`AppError::Cancelled`] (`Ctrl+C`) or terminal stream failure.
fn prompt_export_format(fmt_idx: usize, colors: bool) -> AppResult<Option<ConfigFormat>> {
    prompt_select_at(
        "Select export format",
        EXPORT_FORMAT_ITEMS,
        fmt_idx,
        "Back",
        colors,
    )
}

// =============================================================================
/// Returns the menu index of `fmt` within [`EXPORT_FORMAT_ITEMS`].
fn export_format_index(fmt: ConfigFormat) -> usize {
    EXPORT_FORMAT_ITEMS
        .iter()
        .position(|(item, _)| *item == fmt)
        .unwrap_or(0)
}

// =============================================================================
/// Updates `draft` to `<name>-backup.<ext>` when empty or still holding a default filename.
fn sync_export_path_draft(draft: &mut String, fmt: ConfigFormat) {
    let is_default = draft.is_empty()
        || EXPORT_FORMAT_ITEMS
            .iter()
            .any(|(f, _)| *draft == format!("{NAME}-backup.{}", f.extension()));
    if is_default {
        *draft = format!("{NAME}-backup.{}", fmt.extension());
    }
}

// =============================================================================
/// Validates destination path, handles overwrite confirmation (`Esc` retries path), and writes.
///
/// # Errors
/// Propagates [`AppError::Cancelled`] (`Ctrl+C`) or terminal prompt stream errors.
fn attempt_export_write(
    config: &AppConfig,
    config_path: &Path,
    fmt: ConfigFormat,
    raw_out: &str,
    logger: &Logger,
    printer: ConsolePrinter,
) -> AppResult<ExportWriteAttempt> {
    let dest = match resolve_validated_export_dest(raw_out) {
        Ok(d) => d,
        Err(AppError::Cancelled) => return Err(AppError::Cancelled),
        Err(err) => {
            printer.print_error(&err.to_string());
            return Ok(ExportWriteAttempt::RetryPath);
        }
    };
    if let Some(early) = check_export_overwrite_confirm(&dest, logger.colors_enabled())? {
        return Ok(early);
    }
    match render_export_payload(config, Some(config_path), fmt, logger)
        .and_then(|enc| write_private_export_file(&dest, &enc, true))
    {
        Ok(()) => {
            logger.info(&format!("Exported backup to '{}'", dest.display()));
            let msg = format!("Exported backup to '{}' (mode 0600).", dest.display());
            Ok(ExportWriteAttempt::Done(EditorFeedback::Success(msg)))
        }
        Err(AppError::Cancelled) => Err(AppError::Cancelled),
        Err(err) => {
            printer.print_error(&err.to_string());
            Ok(ExportWriteAttempt::RetryPath)
        }
    }
}

// =============================================================================
/// Prompts overwrite confirmation when `dest` already exists (`Esc` retries path, `No` cancels).
///
/// # Errors
/// Propagates [`AppError::Cancelled`] (`Ctrl+C`) or terminal prompt stream errors.
fn check_export_overwrite_confirm(
    dest: &Path,
    colors: bool,
) -> AppResult<Option<ExportWriteAttempt>> {
    if probe_path_presence(dest) == PathPresence::Missing {
        return Ok(None);
    }
    let q = format!("File '{}' exists. Overwrite?", dest.display());
    match prompt_confirm(&q, false, colors)? {
        Some(true) => Ok(None),
        Some(false) => Ok(Some(ExportWriteAttempt::Done(EditorFeedback::Info(
            "Export cancelled.".into(),
        )))),
        None => Ok(Some(ExportWriteAttempt::RetryPath)),
    }
}

// =============================================================================
/// Parses `raw` as `JSON` or `YAML` into a generic [`serde_json::Value`].
///
/// # Errors
/// Returns [`AppError::Config`] if `raw` is not valid JSON or YAML.
pub(crate) fn parse_structured_doc(
    raw: &str,
    fmt: ConfigFormat,
    path: &Path,
) -> AppResult<serde_json::Value> {
    match fmt {
        ConfigFormat::Json => serde_json::from_str(raw)
            .map_err(|e| AppError::Config(format!("Invalid JSON in '{}': {e}", path.display()))),
        _ => parse_yaml_document(raw)
            .map_err(|e| AppError::Config(format!("Invalid YAML in '{}': {e}", path.display()))),
    }
}

// =============================================================================
/// Returns `true` if `val` contains `AppConfig` (`config.toml`) section keys.
pub(crate) fn is_app_config_payload(val: &serde_json::Value) -> bool {
    val.as_object()
        .is_some_and(|obj| APP_CONFIG_KEYS.iter().any(|k| obj.contains_key(*k)))
}

// =============================================================================
/// Validates `raw_out` (`CWE-59`, `~user` expansion, non-symlink regular file) prior to overwrite prompt.
///
/// # Errors
/// Returns [`AppError`] on invalid path, unknown `~user`, symlink, directory, or special file.
fn resolve_validated_export_dest(raw_out: &str) -> AppResult<PathBuf> {
    let raw_path = Path::new(raw_out);
    validate_cli_path(raw_path, "Export output path")?;
    let resolved = resolve_user_path(raw_path)?;
    stat_regular_nofollow(&resolved, "Export output path")?;
    Ok(resolved)
}

// =============================================================================
/// Serializes either the SQLite domain backup (`Json`/`Yaml`) or redacted `AppConfig` (`Toml`).
///
/// # Errors
/// Returns [`AppError`] if querying SQLite or serializing JSON fails.
fn render_export_payload(
    cfg: &AppConfig,
    cfg_path: Option<&Path>,
    format: ConfigFormat,
    logger: &Logger,
) -> AppResult<String> {
    match format {
        ConfigFormat::Toml => Ok(format_config_toml(&cfg.redacted_for_export())),
        ConfigFormat::Json => {
            let val = build_db_backup_value(cfg, cfg_path, logger)?;
            let mut s = serde_json::to_string_pretty(&val)
                .map_err(|e| AppError::Config(format!("JSON serialization failed: {e}")))?;
            s.push('\n');
            Ok(s)
        }
        ConfigFormat::Yaml => {
            let val = build_db_backup_value(cfg, cfg_path, logger)?;
            Ok(emit_yaml_document(
                &val,
                &format!("{SOFTWARE_NAME} configuration backup"),
            ))
        }
    }
}

// =============================================================================
/// Atomically writes `encoded` to `dest` (`0600`) and hands ownership back to `SUDO_USER`.
///
/// # Errors
/// Returns [`AppError`] on symlink, directory/special target, overwrite refusal, or filesystem error.
fn write_private_export_file(dest: &Path, encoded: &str, overwrite: bool) -> AppResult<()> {
    let exists = stat_regular_nofollow(dest, "Output path")?;
    if exists && !overwrite {
        return Err(AppError::Validation(format!(
            "Output file '{}' already exists (pass --overwrite to replace)",
            dest.display()
        )));
    }
    ensure_local_parent_dirs(dest)?;
    atomic_write_file(dest, encoded.as_bytes(), PRIVATE_FILE_MODE)?;
    apply_caller_ownership_if_sudo(dest)
}

// =============================================================================
/// Expands leading `~`, `~/...`, or `~user/...` against POSIX `passwd` home directories.
///
/// # Errors
/// Returns [`AppError::Auth`] if `~` expansion is requested and `passwd` lookup fails.
pub(crate) fn resolve_user_path(raw_path: &Path) -> AppResult<PathBuf> {
    match raw_path.to_str() {
        Some(text) if text.starts_with('~') => expand_tilde(text),
        _ => Ok(raw_path.to_path_buf()),
    }
}

// =============================================================================
/// Prints confirmation after importing `AppConfig` (including any live DB relocation).
pub(crate) fn report_imported_config(
    dest: &Path,
    migrated: Option<&(PathBuf, PathBuf)>,
    printer: ConsolePrinter,
) {
    if let Some((_, new_db)) = migrated {
        printer.print_success(&format!(
            "Imported configuration into '{}' and migrated database to '{}'",
            dest.display(),
            new_db.display()
        ));
    } else {
        printer.print_success(&format!(
            "Imported and validated configuration into '{}'",
            dest.display()
        ));
    }
}

// =============================================================================
/// Reloads or restarts an active `cowhome.service` after a CLI `import` onto `/etc/cowhome/config.toml`.
///
/// # Errors
/// Propagates [`AppError::Cancelled`] (`SIGINT`) from confirmation or `systemctl`.
pub(crate) fn sync_daemon_after_cli_import(
    dest: &Path,
    needs_restart: bool,
    quiet: bool,
    printer: ConsolePrinter,
    logger: &Logger,
) -> AppResult<()> {
    let active_state = query_unit_status().active_state;
    if !CREATE_SERVICE
        || dest != Path::new(CONFIG_FILE)
        || !is_service_running_or_transitioning(&active_state)
    {
        return Ok(());
    }
    let verb = if needs_restart { "restart" } else { "reload" };
    let should_apply = if is_root() {
        true
    } else if !quiet && stdin_is_interactive() {
        let q = format!("Apply '{verb}' on {SYSTEMD_UNIT_NAME} now?");
        prompt_confirm(&q, true, logger.colors_enabled())? == Some(true)
    } else {
        false
    };
    if should_apply {
        apply_post_import_verb(verb, quiet, printer, logger)?;
    }
    Ok(())
}

// =============================================================================
/// Restarts an active `cowhome.service` after a CLI SQLite entity backup restore (`JSON`/`YAML`).
///
/// # Errors
/// Propagates [`AppError::Cancelled`] (`SIGINT`) from confirmation or `systemctl`.
pub(crate) fn sync_daemon_after_db_backup_import(
    target_cfg: Option<&Path>,
    quiet: bool,
    printer: ConsolePrinter,
    logger: &Logger,
) -> AppResult<()> {
    let cfg_dest = resolve_config_path(target_cfg);
    if !is_system_data_context(Some(&cfg_dest)) {
        return Ok(());
    }
    sync_daemon_after_cli_import(Path::new(CONFIG_FILE), true, quiet, printer, logger)
}

// =============================================================================
/// Executes `systemctl <verb>` after import, propagating `SIGINT` and logging warnings.
///
/// # Errors
/// Propagates [`AppError::Cancelled`].
fn apply_post_import_verb(
    verb: &str,
    quiet: bool,
    printer: ConsolePrinter,
    logger: &Logger,
) -> AppResult<()> {
    match control_service_unit(verb, logger) {
        Ok(()) if !quiet => printer.print_info(&format!("Applied '{verb}' on {SYSTEMD_UNIT_NAME}")),
        Ok(()) => {}
        Err(AppError::Cancelled) => return Err(AppError::Cancelled),
        Err(err) => logger.warning(&format!("Service '{verb}' after import failed: {err}")),
    }
    Ok(())
}

//! Backup and configuration restore pipeline (`cowhome import` & `cowhome config -> Import`).
//!
//! Restores SQLite domain backups (`JSON`/`YAML`) or `AppConfig` (`TOML`/`JSON`/`YAML`),
//! preserving on-disk secrets when `**REDACTED**` is imported, prompting separately for
//! target-DB collisions in TUI mode, migrating `cowhome.db`, and syncing `cowhome.service`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use super::import_export::{
    ConfigFormat, is_app_config_payload, parse_structured_doc, report_imported_config,
    resolve_user_path, sync_daemon_after_cli_import, sync_daemon_after_db_backup_import,
};
use crate::cli::backup_db::{import_db_backup_value, is_db_backup_payload};
use crate::cli::config_prompts::EditorFeedback;
use crate::cli::config_toml_menu::requires_service_restart;
use crate::cli::input::{prompt_confirm, prompt_text, stdin_is_interactive};
use crate::cli::output::ConsolePrinter;
use crate::core::config::{
    AppConfig, effective_explicit_config_path, is_system_data_context, is_system_etc_path,
    load_config_for_editor, load_runtime_config, parse_strict_import_json,
    parse_strict_import_toml, resolve_config_path, validate_explicit_config_arg,
};
use crate::core::constants::service_defaults::{ELEVATED_CONFIG_TIMEOUT_SECS, SUDO_TIMEOUT_SECS};
use crate::core::error::{AppError, AppResult};
use crate::core::logger::{ColorChoice, Logger};
use crate::core::process::run_command_inherited;
use crate::core::security::{
    PathPresence, is_root, probe_path_presence, read_file_nofollow, stat_regular_nofollow,
};
use crate::core::validation::validate_cli_path;
use crate::setup::storage_migration::{
    StorageCommitOutcome, check_migration_target_conflict, persist_config_with_storage_sync,
};

/// Imported configuration outcome returned to interactive TUI callers.
pub type ImportedConfigResult = (AppConfig, StorageCommitOutcome);

// =============================================================================
/// Structured outcome returned by [`run_import`] and [`run_interactive_import`].
#[derive(Debug, Clone)]
pub enum ImportOutcome {
    /// Restored an [`AppConfig`] document plus storage migration metadata.
    Config(Box<ImportedConfigResult>),
    /// Restored SQLite domain entities (`groups`, `automations`, `names`, `tariffs`).
    DatabaseBackup,
}

/// Interactive resolution for an existing target database collision during TUI `Import`.
enum TuiDbConflictChoice {
    /// Proceed with `overwrite_target_db = bool`.
    Proceed(bool),
    /// User pressed `Esc`; step back one prompt without losing `path_draft`.
    StepBack,
    /// User explicitly answered `No`; preserve existing target DB and return to hub.
    Cancel,
}

/// Control-flow outcome of a single TUI import execution attempt.
enum TuiImportAttempt {
    /// Finished (succeeded or cancelled via explicit `No`); return banner + outcome to hub.
    Done(EditorFeedback, Option<ImportOutcome>),
    /// User pressed `Esc` on target-DB conflict confirmation; step back to overwrite prompt.
    StepBackToConfirm,
    /// Recoverable validation/I/O error printed inline; retry path prompt preserving draft.
    RetryPath,
}

/// Execution options `(overwrite_cfg, overwrite_target_db, quiet, sync_daemon, debug, color)`.
type ImportExecOpts = (bool, bool, bool, bool, bool, ColorChoice);

// =============================================================================
/// Imports a CowHome SQLite entity backup (`JSON`/`YAML`) or `AppConfig` (`TOML`/`JSON`/`YAML`).
///
/// # Errors
/// Returns [`AppError`] on missing/invalid input, overwrite refusal, or persistence failure.
pub fn run_import(
    source_file: &Path,
    overwrite: bool,
    target_cfg: Option<&Path>,
    cli_flags: (bool, bool, ColorChoice),
    logger: &Logger,
    printer: ConsolePrinter,
) -> AppResult<Option<ImportOutcome>> {
    let (debug, quiet, color) = cli_flags;
    let opts = (overwrite, overwrite, quiet, true, debug, color);
    execute_import(source_file, opts, target_cfg, logger, printer)
}

// =============================================================================
/// Interactive TUI import workflow (`cowhome config -> Import`).
///
/// # Errors
/// Returns [`AppError`] on `Ctrl+C` (`Cancelled`) or terminal stream failure.
pub fn run_interactive_import(
    explicit_cfg: Option<&Path>,
    logger: &Logger,
    printer: ConsolePrinter,
) -> AppResult<Option<(EditorFeedback, Option<ImportOutcome>)>> {
    let colors = logger.colors_enabled();
    printer.print_subsection("Import");
    let (mut step, mut overwrite_cfg) = (0usize, false);
    let mut path_draft = String::new();
    loop {
        if step == 0 {
            let def = Some(path_draft.as_str()).filter(|s| !s.is_empty());
            let label = "Backup file path to import (.json, .yaml, .toml)";
            let Some(raw) = prompt_text(label, def, colors)?.filter(|s| !s.trim().is_empty())
            else {
                return Ok(None);
            };
            path_draft = raw;
            step = 1;
            continue;
        }
        let Some(ov) = prompt_confirm("Overwrite existing entries?", overwrite_cfg, colors)? else {
            step = 0;
            continue;
        };
        overwrite_cfg = ov;
        let src = Path::new(&path_draft);
        match attempt_tui_import(src, overwrite_cfg, explicit_cfg, logger, printer)? {
            TuiImportAttempt::Done(fb, outcome) => return Ok(Some((fb, outcome))),
            TuiImportAttempt::StepBackToConfirm => step = 1,
            TuiImportAttempt::RetryPath => step = 0,
        }
    }
}

// =============================================================================
/// Runs target-DB conflict preview and [`execute_import`] while preserving `path_draft` on errors.
///
/// # Errors
/// Propagates [`AppError::Cancelled`] (`Ctrl+C`) or terminal prompt stream errors.
fn attempt_tui_import(
    src: &Path,
    overwrite_cfg: bool,
    explicit_cfg: Option<&Path>,
    logger: &Logger,
    printer: ConsolePrinter,
) -> AppResult<TuiImportAttempt> {
    let colors = logger.colors_enabled();
    let overwrite_db = match confirm_tui_db_conflict_if_any(src, explicit_cfg, colors) {
        Ok(TuiDbConflictChoice::Proceed(v)) => v,
        Ok(TuiDbConflictChoice::StepBack) => return Ok(TuiImportAttempt::StepBackToConfirm),
        Ok(TuiDbConflictChoice::Cancel) => {
            let msg = "Import cancelled (existing target database preserved).";
            return Ok(TuiImportAttempt::Done(
                EditorFeedback::Info(msg.into()),
                None,
            ));
        }
        Err(AppError::Cancelled) => return Err(AppError::Cancelled),
        Err(err) => {
            printer.print_error(&err.to_string());
            return Ok(TuiImportAttempt::RetryPath);
        }
    };
    let opts = (
        overwrite_cfg,
        overwrite_db,
        true,
        false,
        false,
        ColorChoice::Auto,
    );
    run_tui_import_exec(src, opts, explicit_cfg, logger, printer)
}

// =============================================================================
/// Invokes [`execute_import`] for TUI mode, printing recoverable errors inline to retain draft.
///
/// # Errors
/// Propagates [`AppError::Cancelled`] (`Ctrl+C`).
fn run_tui_import_exec(
    src: &Path,
    opts: ImportExecOpts,
    explicit_cfg: Option<&Path>,
    logger: &Logger,
    printer: ConsolePrinter,
) -> AppResult<TuiImportAttempt> {
    match execute_import(src, opts, explicit_cfg, logger, printer) {
        Ok(outcome) => {
            let fb = EditorFeedback::Success(format!("Imported backup from '{}'.", src.display()));
            Ok(TuiImportAttempt::Done(fb, outcome))
        }
        Err(AppError::Cancelled) => Err(AppError::Cancelled),
        Err(err) => {
            printer.print_error(&err.to_string());
            Ok(TuiImportAttempt::RetryPath)
        }
    }
}

// =============================================================================
/// Prompts `[y/N]` in TUI mode when an imported `AppConfig` would replace an existing target DB.
///
/// # Errors
/// Returns [`AppError`] on invalid source path, schema error, symlink, or `Ctrl+C`.
fn confirm_tui_db_conflict_if_any(
    source_file: &Path,
    target_cfg: Option<&Path>,
    colors: bool,
) -> AppResult<TuiDbConflictChoice> {
    validate_cli_path(source_file, "Import source path")?;
    validate_explicit_config_arg(target_cfg)?;
    let (src, raw) = read_import_source(source_file)?;
    let fmt = ConfigFormat::detect(&src, &raw);
    let dest = resolve_config_path(target_cfg);
    let existing = read_existing_config_opt(&dest)?;
    let Some(cfg) = try_parse_app_config_for_preview(&raw, fmt, &src, existing.as_ref())? else {
        return Ok(TuiDbConflictChoice::Proceed(false));
    };
    let Some(conflict_db) = check_migration_target_conflict(existing.as_ref(), &cfg, &dest)? else {
        return Ok(TuiDbConflictChoice::Proceed(false));
    };
    let q = format!(
        "Target database '{}' already exists. Overwrite with current database?",
        conflict_db.display()
    );
    match prompt_confirm(&q, false, colors)? {
        Some(true) => Ok(TuiDbConflictChoice::Proceed(true)),
        Some(false) => Ok(TuiDbConflictChoice::Cancel),
        None => Ok(TuiDbConflictChoice::StepBack),
    }
}

// =============================================================================
/// Parses `raw` as `AppConfig` if it represents a TOML or JSON/YAML config backup (`None` for DB backups).
///
/// # Errors
/// Returns [`AppError`] if `raw` is an `AppConfig` document with syntax/validation errors.
fn try_parse_app_config_for_preview(
    raw: &str,
    fmt: ConfigFormat,
    src: &Path,
    existing: Option<&AppConfig>,
) -> AppResult<Option<AppConfig>> {
    if fmt == ConfigFormat::Toml {
        return parse_strict_import_toml(raw, &src.display().to_string(), existing).map(Some);
    }
    let doc = parse_structured_doc(raw, fmt, src)?;
    if is_db_backup_payload(&doc) || !is_app_config_payload(&doc) {
        return Ok(None);
    }
    parse_strict_import_json(doc, &src.display().to_string(), existing).map(Some)
}

// =============================================================================
/// Shared import pipeline used by both CLI (`cowhome import`) and TUI (`config -> Import`).
///
/// # Errors
/// Returns [`AppError`] on validation, filesystem write, SQLite migration, or `SIGINT` failure.
fn execute_import(
    source_file: &Path,
    opts: ImportExecOpts,
    target_cfg: Option<&Path>,
    logger: &Logger,
    printer: ConsolePrinter,
) -> AppResult<Option<ImportOutcome>> {
    validate_cli_path(source_file, "Import source path")?;
    validate_explicit_config_arg(target_cfg)?;
    let (src, raw) = read_import_source(source_file)?;
    let fmt = ConfigFormat::detect(&src, &raw);
    let dest = resolve_config_path(target_cfg);

    if fmt == ConfigFormat::Toml {
        if needs_cli_sudo_for_etc(&dest, opts.3) {
            elevate_import_via_sudo(&src, target_cfg, opts, printer)?;
            return Ok(None);
        }
        let existing = read_existing_config_opt(&dest)?;
        let cfg = parse_strict_import_toml(&raw, &src.display().to_string(), existing.as_ref())?;
        return commit_imported_app_config(existing.as_ref(), cfg, &dest, opts, logger, printer);
    }
    import_structured_payload(&raw, fmt, (&src, &dest), opts, target_cfg, logger, printer)
}

// =============================================================================
/// Dispatches a parsed `JSON`/`YAML` document to SQLite entity restore or `AppConfig` import.
///
/// # Errors
/// Returns [`AppError`] if the document matches neither schema or restore fails.
fn import_structured_payload(
    raw: &str,
    fmt: ConfigFormat,
    (src, dest): (&Path, &Path),
    opts: ImportExecOpts,
    target_cfg: Option<&Path>,
    logger: &Logger,
    printer: ConsolePrinter,
) -> AppResult<Option<ImportOutcome>> {
    let (overwrite_cfg, _, quiet, sync_daemon, _, _) = opts;
    let doc = parse_structured_doc(raw, fmt, src)?;
    if is_db_backup_payload(&doc) {
        if sync_daemon && is_system_data_context(Some(dest)) && !is_root() && stdin_is_interactive()
        {
            elevate_import_via_sudo(src, target_cfg, opts, printer)?;
            return Ok(None);
        }
        import_sqlite_entity_backup(&doc, src, overwrite_cfg, target_cfg, quiet, logger, printer)?;
        if sync_daemon {
            sync_daemon_after_db_backup_import(target_cfg, quiet, printer, logger)?;
        }
        return Ok(Some(ImportOutcome::DatabaseBackup));
    }
    if is_app_config_payload(&doc) {
        if needs_cli_sudo_for_etc(dest, sync_daemon) {
            elevate_import_via_sudo(src, target_cfg, opts, printer)?;
            return Ok(None);
        }
        let existing = read_existing_config_opt(dest)?;
        let cfg = parse_strict_import_json(doc, &src.display().to_string(), existing.as_ref())?;
        return commit_imported_app_config(existing.as_ref(), cfg, dest, opts, logger, printer);
    }
    Err(AppError::Validation(format!(
        "Unrecognized backup schema in '{}' (expected CowHome backup or AppConfig keys)",
        src.display()
    )))
}

// =============================================================================
/// Returns `true` when a CLI `AppConfig` import targets `/etc` from an unprivileged TTY.
fn needs_cli_sudo_for_etc(dest: &Path, sync_daemon: bool) -> bool {
    sync_daemon && is_system_etc_path(dest) && !is_root() && stdin_is_interactive()
}

// =============================================================================
/// Re-invokes `sudo -- <exe> import ...` from an interactive unprivileged CLI session.
///
/// # Errors
/// Returns [`AppError`] if resolving `current_exe` or `sudo` execution fails.
fn elevate_import_via_sudo(
    src: &Path,
    target_cfg: Option<&Path>,
    opts: ImportExecOpts,
    printer: ConsolePrinter,
) -> AppResult<()> {
    let quiet = opts.2;
    let args = build_sudo_import_args(src, target_cfg, opts)?;
    if !quiet {
        printer.print_info("Elevating privileges via sudo...");
    }
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let timeout = Duration::from_secs(ELEVATED_CONFIG_TIMEOUT_SECS.max(SUDO_TIMEOUT_SECS));
    if !run_command_inherited("sudo", &refs, timeout)? {
        return Err(AppError::Auth(
            "Elevated 'import' did not complete successfully".into(),
        ));
    }
    Ok(())
}

// =============================================================================
/// Builds the explicit argument vector for `sudo -- <exe> import ...` forwarding global CLI flags.
///
/// # Errors
/// Returns [`AppError`] if executable, source, or `--file` paths are not valid UTF-8.
fn build_sudo_import_args(
    src: &Path,
    target_cfg: Option<&Path>,
    (overwrite, _, quiet, _, debug, color): ImportExecOpts,
) -> AppResult<Vec<String>> {
    let exe = std::env::current_exe()
        .map_err(|e| AppError::io("Failed resolving current binary path for sudo", e))?;
    let exe_s = exe
        .to_str()
        .ok_or_else(|| AppError::Config("Executable path is not valid UTF-8".into()))?;
    let src_s = src
        .to_str()
        .ok_or_else(|| AppError::Validation("Import source path is not valid UTF-8".into()))?;
    let mut args = vec!["--".into(), exe_s.into(), "import".into(), src_s.into()];
    if overwrite {
        args.push("--overwrite".into());
    }
    if quiet {
        args.push("--quiet".into());
    }
    if debug {
        args.push("--verbose".into());
    }
    if color != ColorChoice::Auto {
        args.push(format!("--color={}", color.as_cli_str()));
    }
    if let Some(cfg_path) = effective_explicit_config_path(target_cfg) {
        let cfg_s = cfg_path.to_str().ok_or_else(|| {
            AppError::Validation("Configuration file path is not valid UTF-8".into())
        })?;
        args.extend(["--file".into(), cfg_s.into()]);
    }
    Ok(args)
}

// =============================================================================
/// Reads existing `AppConfig` at `dest` when readable so redacted secrets can be preserved.
///
/// # Errors
/// Propagates symlink or malformed-TOML errors on `dest` (ignoring `NotFound` / `Auth`).
fn read_existing_config_opt(dest: &Path) -> AppResult<Option<AppConfig>> {
    match load_config_for_editor(Some(dest)) {
        Ok((cfg, _)) if probe_path_presence(dest) == PathPresence::Present => Ok(Some(cfg)),
        Ok(_) | Err(AppError::Auth(_)) => Ok(None),
        Err(err) => Err(err),
    }
}

// =============================================================================
/// Resolves `source_file`, rejects symlinks/directories/special files, and reads UTF-8 (`O_NOFOLLOW`).
///
/// # Errors
/// Returns [`AppError`] on missing file, symlink, directory/special path, or read failure.
fn read_import_source(source_file: &Path) -> AppResult<(PathBuf, String)> {
    let src = resolve_user_path(source_file)?;
    if !stat_regular_nofollow(&src, "Import source")? {
        return Err(AppError::Validation(format!(
            "Import source '{}' not found",
            src.display()
        )));
    }
    let raw = read_file_nofollow(&src)?;
    Ok((src, raw))
}

// =============================================================================
/// Restores a validated SQLite entity backup (`groups`, `schedules`, `names`, `tariffs`).
///
/// # Errors
/// Returns [`AppError`] if loading runtime config or importing SQLite backup records fails.
fn import_sqlite_entity_backup(
    doc: &Value,
    src: &Path,
    overwrite: bool,
    target_cfg: Option<&Path>,
    quiet: bool,
    logger: &Logger,
    printer: ConsolePrinter,
) -> AppResult<()> {
    let (cfg, cfg_path) = load_runtime_config(target_cfg)?;
    import_db_backup_value(doc, overwrite, &cfg, Some(&cfg_path), logger)?;
    logger.info(&format!("Imported backup from '{}'", src.display()));
    if !quiet {
        printer.print_success(&format!(
            "Imported groups, schedules, names, & tariffs from '{}'",
            src.display()
        ));
    }
    Ok(())
}

// =============================================================================
/// Persists imported `cfg` (with storage migration) and optionally syncs `cowhome.service`.
///
/// # Errors
/// Returns [`AppError`] on overwrite conflict, migration error, write failure, or `SIGINT`.
fn commit_imported_app_config(
    existing: Option<&AppConfig>,
    cfg: AppConfig,
    dest: &Path,
    (overwrite_cfg, overwrite_db, quiet, sync_daemon, _, _): ImportExecOpts,
    logger: &Logger,
    printer: ConsolePrinter,
) -> AppResult<Option<ImportOutcome>> {
    let out = persist_config_with_storage_sync(
        existing,
        &cfg,
        dest,
        (overwrite_cfg, overwrite_db),
        logger,
    )?;
    if !quiet {
        report_imported_config(dest, out.migrated_from_to.as_ref(), printer);
    }
    if sync_daemon && !out.service_restarted {
        let needs_restart = out.unit_updated
            || existing.is_some_and(|prev| requires_service_restart(prev, &cfg, dest));
        sync_daemon_after_cli_import(dest, needs_restart, quiet, printer, logger)?;
    }
    Ok(Some(ImportOutcome::Config(Box::new((cfg, out)))))
}

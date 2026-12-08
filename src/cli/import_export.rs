//! Backup and configuration export/import (`cowhome export` & `cowhome import`).
//!
//! Supports both full CowHome SQLite entity backups (`YAML` / `JSON`: groups, schedules,
//! custom names, & `EnWG § 40` tariffs) and `config.toml` (`TOML` / `AppConfig`), with
//! `CWE-59` symlink checks, `~` expansion, `0600` permissions, and `SUDO_USER` ownership.

use std::path::{Path, PathBuf};

use chrono::Local;
use clap::ValueEnum;
use serde_json::Value;

use crate::cli::backup_db::{build_db_backup_value, import_db_backup_value, is_db_backup_payload};
use crate::cli::config_prompts::EditorFeedback;
use crate::cli::input::{prompt_confirm, prompt_select, prompt_validated_text};
use crate::cli::output::ConsolePrinter;
use crate::cli::yaml_codec::{emit_yaml_document, parse_yaml_document};
use crate::core::config::{
    AppConfig, format_config_toml, load_config_file, load_runtime_config, parse_strict_config_toml,
    resolve_config_path, save_config_checked, validate_explicit_config_arg,
};
use crate::core::config_schema::parse_strict_json_value;
use crate::core::constants::{
    app_meta::SOFTWARE_NAME,
    cli_style::{ANSI_CYAN, ANSI_DIM},
    service_defaults::PRIVATE_FILE_MODE,
};
use crate::core::error::{AppError, AppResult};
use crate::core::logger::Logger;
use crate::core::security::{
    PathPresence, apply_caller_ownership_if_sudo, atomic_write_file, ensure_local_parent_dirs,
    expand_tilde, probe_path_presence, read_file_nofollow, stat_regular_nofollow,
};
use crate::core::validation::validate_cli_path;

/// Top-level keys identifying an `AppConfig` (`config.toml`) document in JSON or YAML.
const APP_CONFIG_KEYS: &[&str] = &[
    "debug",
    "server",
    "api",
    "rate_limit",
    "fritzbox",
    "daemon",
    "weather",
    "automation",
];

/// Interactive format options when file extension does not imply a format.
const FORMAT_ITEMS: &[(ConfigFormat, &str)] = &[
    (ConfigFormat::Yaml, "YAML"),
    (ConfigFormat::Json, "JSON"),
    (ConfigFormat::Toml, "TOML"),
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
    /// Parses `--format <json|yaml|toml>` case-insensitively.
    ///
    /// # Errors
    /// Returns [`AppError::Usage`] if `raw` is not a supported format name.
    pub fn parse_flag(raw: &str) -> AppResult<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "json" => Ok(Self::Json),
            "yaml" | "yml" => Ok(Self::Yaml),
            "toml" => Ok(Self::Toml),
            other => Err(AppError::Usage(format!(
                "Unsupported export format '{other}' (expected 'json', 'yaml', or 'toml')"
            ))),
        }
    }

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
/// Exports CowHome backup (`JSON`/`YAML`) or `config.toml` (`TOML`) to `stdout` or `0600` file.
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
/// Imports a CowHome SQLite entity backup (`JSON`/`YAML`) or `AppConfig` (`TOML`/`JSON`/`YAML`).
///
/// Returns `Ok(Some(AppConfig))` when `config.toml` was updated so interactive callers
/// can refresh their in-memory editor state, or `Ok(None)` for SQLite entity backups.
///
/// # Errors
/// Returns [`AppError`] on missing/invalid input, overwrite refusal, or persistence failure.
pub fn run_import(
    source_file: &Path,
    overwrite: bool,
    target_cfg: Option<&Path>,
    quiet: bool,
    logger: &Logger,
    printer: ConsolePrinter,
) -> AppResult<Option<AppConfig>> {
    validate_cli_path(source_file, "Import source path")?;
    validate_explicit_config_arg(target_cfg)?;
    let (src, raw) = read_import_source(source_file)?;
    let fmt = ConfigFormat::detect(&src, &raw);
    if fmt == ConfigFormat::Toml {
        let cfg = parse_strict_config_toml(&raw, &src.display().to_string())?;
        persist_imported_app_config(&cfg, overwrite, target_cfg, quiet, printer)?;
        return Ok(Some(cfg));
    }
    let doc = parse_structured_doc(&raw, fmt, &src)?;
    if is_db_backup_payload(&doc) {
        import_sqlite_entity_backup(&doc, &src, overwrite, target_cfg, quiet, logger, printer)?;
        return Ok(None);
    }
    if is_app_config_payload(&doc) {
        let cfg = parse_strict_json_value(doc, &src.display().to_string())?;
        persist_imported_app_config(&cfg, overwrite, target_cfg, quiet, printer)?;
        return Ok(Some(cfg));
    }
    Err(AppError::Validation(format!(
        "Unrecognized backup schema in '{}' (expected CowHome backup or AppConfig keys)",
        src.display()
    )))
}

// =============================================================================
/// Resolves `source_file`, rejects symlinks/directories/special files, and reads UTF-8 (`O_NOFOLLOW`).
///
/// # Errors
/// Returns [`AppError`] on missing file, symlink, directory/special path, or read failure.
fn read_import_source(source_file: &Path) -> AppResult<(PathBuf, String)> {
    let src = resolve_user_path(source_file)?;
    let exists = stat_regular_nofollow(&src, "Import source")?;
    if !exists {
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
/// Interactive TUI export workflow (`cowhome config` -> `Backup` -> `Export`).
///
/// # Errors
/// Returns [`AppError`] on `Ctrl+C` (`Cancelled`), export error, or terminal stream failure.
pub fn run_interactive_export(
    config: &AppConfig,
    config_path: &Path,
    logger: &Logger,
    printer: ConsolePrinter,
) -> AppResult<Option<EditorFeedback>> {
    let colors = logger.colors_enabled();
    printer.print_subsection("Export");
    let Some(dest) = prompt_export_destination(colors, printer)? else {
        return Ok(None);
    };
    if !confirm_export_overwrite(&dest, colors)? {
        return Ok(Some(EditorFeedback::Info("Export cancelled.".into())));
    }
    let Some(fmt) = detect_interactive_export_format(&dest, colors)? else {
        return Ok(None);
    };
    let encoded = render_export_payload(config, Some(config_path), fmt, logger)?;
    write_private_export_file(&dest, &encoded, true)?;
    Ok(Some(EditorFeedback::Success(format!(
        "Backup exported to '{}' (mode 0600).",
        dest.display()
    ))))
}

// =============================================================================
/// Displays the default backup path and prompts for the resolved destination `PathBuf`.
///
/// # Errors
/// Returns [`AppError`] on `Ctrl+C`, `~` expansion failure, or terminal stream error.
fn prompt_export_destination(colors: bool, printer: ConsolePrinter) -> AppResult<Option<PathBuf>> {
    let default_path = default_export_path();
    let default_str = default_path.display().to_string();
    eprintln!(
        "  {} {}",
        printer.colorize("Default location:", ANSI_DIM),
        printer.colorize(&default_str, ANSI_CYAN)
    );
    let Some(raw) = prompt_validated_text(
        "Output file path",
        Some(&default_str),
        |s| !s.trim().is_empty(),
        "File path cannot be empty",
        colors,
    )?
    else {
        return Ok(None);
    };
    validate_cli_path(Path::new(&raw), "Export output path")?;
    resolve_user_path(Path::new(&raw)).map(Some)
}

// =============================================================================
/// Builds the timestamped default `~/cowhome-export_YYYYMMDD_HHMMSS.yaml` path.
fn default_export_path() -> PathBuf {
    let ts = Local::now().format("%Y%m%d_%H%M%S");
    let default_name = format!("cowhome-export_{ts}.yaml");
    expand_tilde(&format!("~/{default_name}")).unwrap_or_else(|_| PathBuf::from(&default_name))
}

// =============================================================================
/// Confirms overwriting `dest` when it already exists (`[y/N]`).
///
/// # Errors
/// Returns [`AppError::Cancelled`] on `Ctrl+C` or [`AppError`] on stream error.
fn confirm_export_overwrite(dest: &Path, colors: bool) -> AppResult<bool> {
    if probe_path_presence(dest) == PathPresence::Missing {
        return Ok(true);
    }
    Ok(prompt_confirm("File already exists. Overwrite?", false, colors)? == Some(true))
}

// =============================================================================
/// Interactive TUI import workflow (`cowhome config` -> `Backup` -> `Import`).
///
/// Returns `(EditorFeedback, Option<AppConfig>)` so `cowhome config` refreshes its
/// live `saved`/`working` snapshot whenever `config.toml` was replaced.
///
/// # Errors
/// Returns [`AppError`] on `Ctrl+C` (`Cancelled`), import error, or terminal stream failure.
pub fn run_interactive_import(
    explicit_cfg: Option<&Path>,
    logger: &Logger,
    printer: ConsolePrinter,
) -> AppResult<Option<(EditorFeedback, Option<AppConfig>)>> {
    let colors = logger.colors_enabled();
    printer.print_subsection("Import");
    let mut path_draft = String::new();
    loop {
        let def = Some(path_draft.as_str()).filter(|s| !s.is_empty());
        let Some(raw) = prompt_validated_text(
            "Backup file path to import",
            def,
            |s| !s.trim().is_empty(),
            "File path cannot be empty",
            colors,
        )?
        else {
            return Ok(None);
        };
        path_draft.clone_from(&raw);
        let Some(overwrite) = prompt_confirm("Overwrite existing entries?", false, colors)? else {
            continue;
        };
        let src = Path::new(&raw);
        let imported_cfg = run_import(src, overwrite, explicit_cfg, true, logger, printer)?;
        let fb = EditorFeedback::Success(format!("Imported backup from '{}'.", src.display()));
        return Ok(Some((fb, imported_cfg)));
    }
}

// =============================================================================
/// Determines `ConfigFormat` from `dest` extension or prompts (`YAML`/`JSON`/`TOML`).
///
/// # Errors
/// Returns [`AppError`] on `Ctrl+C` or terminal failure.
fn detect_interactive_export_format(dest: &Path, colors: bool) -> AppResult<Option<ConfigFormat>> {
    if let Some(ext) = dest.extension().and_then(|s| s.to_str())
        && let Ok(parsed) = ConfigFormat::parse_flag(ext)
    {
        return Ok(Some(parsed));
    }
    prompt_select("Select export format", FORMAT_ITEMS, "Back", colors)
}

// =============================================================================
/// Serializes either the SQLite domain backup (`Json`/`Yaml`) or `AppConfig` (`Toml`).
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
        ConfigFormat::Toml => Ok(format_config_toml(cfg)),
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
/// Parses `raw` as `JSON` or `YAML` into a generic [`Value`].
///
/// # Errors
/// Returns [`AppError::Config`] if `raw` is not valid JSON or YAML.
fn parse_structured_doc(raw: &str, fmt: ConfigFormat, path: &Path) -> AppResult<Value> {
    match fmt {
        ConfigFormat::Json => serde_json::from_str(raw)
            .map_err(|e| AppError::Config(format!("Invalid JSON in '{}': {e}", path.display()))),
        _ => parse_yaml_document(raw)
            .map_err(|e| AppError::Config(format!("Invalid YAML in '{}': {e}", path.display()))),
    }
}

// =============================================================================
/// Returns `true` if `val` contains `AppConfig` (`config.toml`) section keys.
fn is_app_config_payload(val: &Value) -> bool {
    val.as_object()
        .is_some_and(|obj| APP_CONFIG_KEYS.iter().any(|k| obj.contains_key(*k)))
}

// =============================================================================
/// Writes a validated [`AppConfig`] to `target_cfg` (`config.toml`) respecting `overwrite`.
///
/// # Errors
/// Returns [`AppError`] if `dest` is a symlink, exists without `--overwrite`, or write fails.
fn persist_imported_app_config(
    cfg: &AppConfig,
    overwrite: bool,
    target_cfg: Option<&Path>,
    quiet: bool,
    printer: ConsolePrinter,
) -> AppResult<()> {
    let dest = resolve_config_path(target_cfg);
    save_config_checked(cfg, &dest, overwrite)?;
    if !quiet {
        printer.print_success(&format!(
            "Imported and validated configuration into '{}'",
            dest.display()
        ));
    }
    Ok(())
}

// =============================================================================
/// Expands leading `~`, `~/...`, or `~user/...` against POSIX `passwd` home directories.
///
/// # Errors
/// Returns [`AppError::Auth`] if `~` expansion is requested and `passwd` lookup fails.
fn resolve_user_path(raw_path: &Path) -> AppResult<PathBuf> {
    match raw_path.to_str() {
        Some(text) if text.starts_with('~') => expand_tilde(text),
        _ => Ok(raw_path.to_path_buf()),
    }
}

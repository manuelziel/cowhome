//! Database storage directory (`[directories]`) and retention (`[storage]`) configuration.
//!
//! Resolves the active SQLite database directory and fixed `cowhome.db` file path across
//! FHS 3.0 installed deployments, custom external SSD/USB mounts, and local dev mode.

use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::core::config::{AppConfig, is_installed_context, is_system_etc_path};
use crate::core::constants::fhs_paths::{CONFIG_FILE, LOCAL_DB_FILE, STATE_DIR};
use crate::core::domain_constants::analytics::history_defaults::{
    DEFAULT_RETENTION_DAYS, MAX_RETENTION_DAYS,
};
use crate::core::error::{AppError, AppResult};
use crate::core::security::{PathPresence, probe_path_presence};
use crate::core::validation::validate_safe_path;

/// Protected OS and home roots rejected for `directories.path_data` (`systemd` sandbox & FHS).
const FORBIDDEN_DATA_ROOTS: &[&str] = &[
    "/etc", "/usr", "/boot", "/proc", "/sys", "/dev", "/run", "/bin", "/sbin", "/lib", "/lib64",
    "/home", "/root", "/tmp",
];

/// Shared top-level mount/package roots rejected unless a dedicated subdirectory is specified.
const TOP_LEVEL_MOUNT_ROOTS: &[&str] = &["/mnt", "/srv", "/media", "/opt"];

/// File extensions indicating the caller accidentally passed a DB filename instead of a directory.
const FORBIDDEN_DB_FILE_SUFFIXES: &[&str] = &[".db", ".sqlite", ".sqlite3", ".wal", ".shm"];

// =============================================================================
/// Persistent SQLite storage directory configuration (`[directories]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DirectoriesConfig {
    /// Directory containing `cowhome.db` (relative to `/var/lib/cowhome` or absolute mount).
    pub path_data: String,
}

impl Default for DirectoriesConfig {
    /// Defaults to `/var/lib/cowhome` (`STATE_DIR`, resolved to `.` in uninstalled dev mode).
    fn default() -> Self {
        Self {
            path_data: STATE_DIR.to_owned(),
        }
    }
}

// =============================================================================
/// Automated time-series & presence history retention configuration (`[storage]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StorageConfig {
    /// Number of days to retain `state_history` and `presence_history` rows (`1..=3650`).
    pub retention_days: u32,
}

impl Default for StorageConfig {
    /// Defaults to `365` days (`1` year).
    fn default() -> Self {
        Self {
            retention_days: DEFAULT_RETENTION_DAYS,
        }
    }
}

// =============================================================================
/// Validates `[directories].path_data` and `[storage].retention_days` invariants.
///
/// # Errors
/// Returns [`AppError::Validation`] on path traversal, forbidden OS roots, file suffixes, or bounds.
pub fn validate_storage_and_directories(
    directories: &DirectoriesConfig,
    storage: &StorageConfig,
) -> AppResult<()> {
    validate_data_directory_path(&directories.path_data)?;
    if !(1..=MAX_RETENTION_DAYS).contains(&storage.retention_days) {
        return Err(AppError::Validation(format!(
            "storage.retention_days ({}) must be between 1 and {MAX_RETENTION_DAYS}",
            storage.retention_days
        )));
    }
    Ok(())
}

// =============================================================================
/// Validates `raw` as a safe, non-traversing directory path suitable for `cowhome.service`.
///
/// # Errors
/// Returns [`AppError::Validation`] if `raw` is invalid, targets a DB filename, or a forbidden root.
pub fn validate_data_directory_path(raw: &str) -> AppResult<()> {
    if raw != raw.trim() {
        return Err(AppError::Validation(
            "directories.path_data must not contain leading or trailing whitespace".into(),
        ));
    }
    validate_safe_path(raw, "directories.path_data")?;
    let norm = normalize_lexical_dir(Path::new(raw));
    let lower = norm.to_string_lossy().to_ascii_lowercase();
    if FORBIDDEN_DB_FILE_SUFFIXES
        .iter()
        .any(|sfx| lower.ends_with(sfx))
    {
        return Err(AppError::Validation(format!(
            "directories.path_data '{raw}' must be a directory (filename '{LOCAL_DB_FILE}' is automatic)"
        )));
    }
    if norm.is_absolute() && is_forbidden_system_data_root(&norm) {
        return Err(AppError::Validation(format!(
            "directories.path_data '{raw}' targets a protected system/mount root; \
             use '{STATE_DIR}' or a dedicated mount subdirectory (e.g. /mnt/ssd/cowhome or /srv/cowhome)"
        )));
    }
    Ok(())
}

// =============================================================================
/// Returns `true` when `path` is `/`, a protected OS/home/`/var` tree, or a bare mount root.
fn is_forbidden_system_data_root(path: &Path) -> bool {
    path == Path::new("/")
        || FORBIDDEN_DATA_ROOTS
            .iter()
            .any(|root| path.starts_with(root))
        || (path.starts_with("/var") && !path.starts_with(STATE_DIR))
        || TOP_LEVEL_MOUNT_ROOTS
            .iter()
            .any(|root| path == Path::new(root))
}

// =============================================================================
/// Returns the resolved config path when `--file` or non-blank `CONFIG_FILE` is set (`sudo`-safe).
#[must_use]
pub fn effective_explicit_config_path(explicit_file: Option<&Path>) -> Option<PathBuf> {
    if explicit_file.is_some() || crate::core::config::non_blank_config_env().is_some() {
        Some(crate::core::config::resolve_config_path(explicit_file))
    } else {
        None
    }
}

// =============================================================================
/// Returns `true` when active execution targets installed system FHS paths (`/etc` / `/var/lib`).
#[must_use]
pub fn is_system_data_context(active_config_path: Option<&Path>) -> bool {
    if let Some(cfg_path) = active_config_path {
        if is_system_etc_path(cfg_path) {
            return true;
        }
        if !is_installed_context() {
            return false;
        }
    }
    is_installed_context()
        || (probe_path_presence(Path::new(CONFIG_FILE)) != PathPresence::Missing
            && probe_path_presence(Path::new(STATE_DIR)) != PathPresence::Missing)
}

// =============================================================================
/// Resolves the effective directory containing `cowhome.db` for `cfg` and `active_config_path`.
#[must_use]
pub fn resolve_data_directory(cfg: &AppConfig, active_config_path: Option<&Path>) -> PathBuf {
    let raw = cfg.directories.path_data.trim();
    let system_ctx = is_system_data_context(active_config_path);
    let normalized = normalize_lexical_dir(Path::new(raw));
    if raw.is_empty() || normalized == Path::new(".") || normalized == Path::new(STATE_DIR) {
        return if system_ctx {
            PathBuf::from(STATE_DIR)
        } else {
            PathBuf::from(".")
        };
    }
    if normalized.is_absolute() {
        normalized
    } else if system_ctx {
        normalize_lexical_dir(&Path::new(STATE_DIR).join(normalized))
    } else {
        normalized
    }
}

// =============================================================================
/// Collapses redundant separators and `CurDir` (`.` / leading `./`) segments lexically.
fn normalize_lexical_dir(path: &Path) -> PathBuf {
    let mut clean = PathBuf::new();
    for comp in path.components() {
        if !matches!(comp, Component::CurDir) {
            clean.push(comp.as_os_str());
        }
    }
    if clean.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        clean
    }
}

// =============================================================================
/// Resolves the full SQLite database file path (`<resolved_dir>/cowhome.db` or `cowhome.db`).
#[must_use]
pub fn resolve_database_path(cfg: &AppConfig, active_config_path: Option<&Path>) -> PathBuf {
    let dir = resolve_data_directory(cfg, active_config_path);
    if dir == Path::new(".") {
        PathBuf::from(LOCAL_DB_FILE)
    } else {
        dir.join(LOCAL_DB_FILE)
    }
}

// =============================================================================
/// Returns `Some(dir)` when `cfg` resolves to an absolute external directory outside `STATE_DIR`.
#[must_use]
pub fn custom_external_data_dir(
    cfg: &AppConfig,
    active_config_path: Option<&Path>,
) -> Option<PathBuf> {
    let dir = resolve_data_directory(cfg, active_config_path);
    (dir.is_absolute() && !dir.starts_with(STATE_DIR)).then_some(dir)
}

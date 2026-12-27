//! Zero-data-loss SQLite storage directory migration and `cowhome.service` unit sync.
//!
//! Coordinates atomic database relocation (`systemctl stop`, `PRAGMA wal_checkpoint(TRUNCATE)`,
//! cross-filesystem `EXDEV`-safe `.tmp` copy + pre-rename `PRAGMA quick_check(1)` + `.bak`
//! target rollback, `ReadWritePaths=-` unit update, atomic `config.toml` commit, and source
//! cleanup) strictly for CLI/TUI configuration saves and imports.

use std::fs;
use std::path::{Path, PathBuf};

use super::storage_io::{
    checkpoint_source_database, ensure_data_directory_ready, remove_db_bundle,
    restore_target_backup, same_existing_inode, stage_and_swap_migrated_db,
    unlink_if_regular_present, verify_sufficient_target_space,
};
use crate::core::config::{
    AppConfig, custom_external_data_dir, is_system_etc_path, load_config_for_editor,
    resolve_data_directory, resolve_database_path, save_config_checked,
};
use crate::core::constants::{
    fhs_paths::{LOCAL_DB_FILE, STATE_DIR},
    service_defaults::CREATE_SERVICE,
};
use crate::core::error::{AppError, AppResult};
use crate::core::logger::Logger;
use crate::core::security::{
    PathPresence, ensure_no_ancestor_symlinks, ensure_not_symlink, is_root, probe_path_presence,
    stat_regular_nofollow,
};
use crate::setup::SetupEvent;
use crate::setup::systemd::{
    control_service_unit, install_or_update_unit, query_unit_status, systemd_unit_needs_update,
};

// =============================================================================
/// Summary of actions performed while persisting `AppConfig` and syncing storage paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageCommitOutcome {
    /// `Some((old_db, new_db))` when an existing SQLite database was migrated to a new path.
    pub migrated_from_to: Option<(PathBuf, PathBuf)>,
    /// Whether `/etc/systemd/system/cowhome.service` was updated and `daemon-reload` executed.
    pub unit_updated: bool,
    /// Whether an active `cowhome.service` was stopped for DB migration and restarted cleanly.
    pub service_restarted: bool,
}

// =============================================================================
/// Returns `true` when `active_state` indicates the unit is running or mid-transition.
#[must_use]
pub(crate) fn is_service_running_or_transitioning(active_state: &str) -> bool {
    matches!(active_state, "active" | "activating" | "reloading")
}

// =============================================================================
/// Returns `true` when `old_db` and `new_db` resolve to the same path or POSIX `(dev, ino)`.
fn db_paths_equivalent(old_db: &Path, new_db: &Path) -> bool {
    if old_db == new_db || same_existing_inode(old_db, new_db) {
        return true;
    }
    same_existing_inode(db_parent_dir(old_db), db_parent_dir(new_db))
}

// =============================================================================
/// Resolves the non-empty parent directory of `db_path` (`.` for relative bare filenames).
fn db_parent_dir(db_path: &Path) -> &Path {
    db_path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

// =============================================================================
/// Returns `Some(target_db_path)` if saving `updated` would overwrite a distinct existing DB.
///
/// # Errors
/// Returns [`AppError`] if either resolved database path is a symlink, directory, or special file.
pub fn check_migration_target_conflict(
    previous: Option<&AppConfig>,
    updated: &AppConfig,
    config_path: &Path,
) -> AppResult<Option<PathBuf>> {
    let old_cfg = resolve_previous_config(previous, config_path);
    let old_db = resolve_database_path(&old_cfg, Some(config_path));
    let new_db = resolve_database_path(updated, Some(config_path));
    if db_paths_equivalent(&old_db, &new_db) {
        return Ok(None);
    }
    let src_exists = stat_regular_nofollow(&old_db, "Source database path")?;
    let dst_exists = stat_regular_nofollow(&new_db, "Target database path")?;
    Ok((src_exists && dst_exists).then_some(new_db))
}

// =============================================================================
/// Validates `updated`, migrates `cowhome.db` if `directories.path_data` changed, updates
/// `cowhome.service` (`ReadWritePaths=-`), and atomically saves `config.toml`.
///
/// # Errors
/// Returns [`AppError`] on validation, insufficient privileges/disk space, conflict, or I/O failure.
pub fn persist_config_with_storage_sync(
    previous: Option<&AppConfig>,
    updated: &AppConfig,
    config_path: &Path,
    (overwrite_cfg, overwrite_target_db): (bool, bool),
    logger: &Logger,
) -> AppResult<StorageCommitOutcome> {
    updated.validate()?;
    verify_config_overwrite_allowed(config_path, overwrite_cfg)?;
    let old_cfg = resolve_previous_config(previous, config_path);
    let old_db = resolve_database_path(&old_cfg, Some(config_path));
    let new_db = resolve_database_path(updated, Some(config_path));
    if db_paths_equivalent(&old_db, &new_db) {
        return commit_unchanged_storage_config(updated, config_path, overwrite_cfg, logger);
    }
    execute_live_db_migration(
        (&old_cfg, updated),
        (&old_db, &new_db),
        config_path,
        (overwrite_cfg, overwrite_target_db),
        logger,
    )
}

// =============================================================================
/// Rejects an existing `config_path` upfront when `overwrite_cfg == false` before DB work.
///
/// # Errors
/// Returns [`AppError`] on symlink/special-file targets or existing config without `--overwrite`.
fn verify_config_overwrite_allowed(config_path: &Path, overwrite_cfg: bool) -> AppResult<()> {
    if overwrite_cfg || (is_system_etc_path(config_path) && !is_root()) {
        return Ok(());
    }
    if stat_regular_nofollow(config_path, "Configuration path")? {
        return Err(AppError::Validation(format!(
            "Target configuration '{}' already exists (pass --overwrite to replace)",
            config_path.display()
        )));
    }
    Ok(())
}

// =============================================================================
/// Provisions an external data directory (`0750 cowhome:cowhome`) during `install`/`update`,
/// emitting a warning rather than aborting if an external USB/SSD drive is unmounted.
///
/// # Errors
/// Returns [`AppError::Security`] if `dir` or any ancestor is a symbolic link (`CWE-59`).
pub fn provision_external_data_dir_best_effort(
    dir: &Path,
    logger: &Logger,
    on_event: &mut dyn FnMut(SetupEvent),
) -> AppResult<()> {
    let probe_file = dir.join(LOCAL_DB_FILE);
    ensure_no_ancestor_symlinks(&probe_file)?;
    ensure_not_symlink(dir)?;
    match ensure_data_directory_ready(dir, true) {
        Ok(()) => {
            on_event(SetupEvent::Completed(format!(
                "Database directory verified: {}",
                dir.display()
            )));
            Ok(())
        }
        Err(AppError::Security(msg)) => Err(AppError::Security(msg)),
        Err(err) => {
            logger.warning(&format!(
                "External database directory '{}' currently unavailable ({err})",
                dir.display()
            ));
            on_event(SetupEvent::Warning(format!(
                "External database directory '{}' unavailable right now ({err})",
                dir.display()
            )));
            Ok(())
        }
    }
}

// =============================================================================
/// Removes `cowhome.db`, `-wal`, and `-shm` inside a custom external directory during `purge`,
/// deleting `dir` itself only when completely empty (never wiping unrelated mount files).
///
/// # Errors
/// Returns [`AppError`] if any database file is a symlink or file deletion fails.
pub fn purge_custom_external_db_files(
    dir: &Path,
    logger: &Logger,
    on_event: &mut dyn FnMut(SetupEvent),
) -> AppResult<()> {
    ensure_not_symlink(dir)?;
    let db_file = dir.join(LOCAL_DB_FILE);
    let had_db = probe_path_presence(&db_file) != PathPresence::Missing;
    remove_db_bundle(&db_file)?;
    if had_db {
        logger.info(&format!(
            "Removed external database '{}'",
            db_file.display()
        ));
        on_event(SetupEvent::Completed(format!(
            "External database removed: {}",
            db_file.display()
        )));
    }
    if fs::remove_dir(dir).is_ok() {
        logger.info(&format!(
            "Removed empty external data directory '{}'",
            dir.display()
        ));
    }
    Ok(())
}

// =============================================================================
/// Loads the existing configuration from `config_path` when `previous` is not supplied.
fn resolve_previous_config(previous: Option<&AppConfig>, config_path: &Path) -> AppConfig {
    if let Some(cfg) = previous {
        return cfg.clone();
    }
    if probe_path_presence(config_path) == PathPresence::Present
        && let Ok((cfg, _)) = load_config_for_editor(Some(config_path))
    {
        return cfg;
    }
    AppConfig::default()
}

// =============================================================================
/// Saves `updated` when the resolved database path is unchanged and syncs `cowhome.service`.
///
/// # Errors
/// Returns [`AppError`] if writing `config.toml` or updating `cowhome.service` fails.
fn commit_unchanged_storage_config(
    updated: &AppConfig,
    config_path: &Path,
    overwrite_cfg: bool,
    logger: &Logger,
) -> AppResult<StorageCommitOutcome> {
    let is_sys = is_system_etc_path(config_path);
    let mut unit_updated = false;
    if is_sys && is_root() {
        let data_dir = resolve_data_directory(updated, Some(config_path));
        ensure_data_directory_ready(&data_dir, true)?;
        unit_updated = sync_unit_if_needed(updated, config_path, true, logger)?;
    }
    save_config_checked(updated, config_path, overwrite_cfg)?;
    Ok(StorageCommitOutcome {
        migrated_from_to: None,
        unit_updated,
        service_restarted: false,
    })
}

// =============================================================================
/// Executes the transactional live SQLite relocation, unit update, and old-file cleanup.
///
/// # Errors
/// Returns [`AppError`] on privilege, conflict, free-space, copy, checksum, or commit failure.
fn execute_live_db_migration(
    (old_cfg, updated): (&AppConfig, &AppConfig),
    (old_db, new_db): (&Path, &Path),
    config_path: &Path,
    (overwrite_cfg, overwrite_target_db): (bool, bool),
    logger: &Logger,
) -> AppResult<StorageCommitOutcome> {
    let is_sys = is_system_etc_path(config_path);
    if is_sys && !is_root() {
        return Err(AppError::Auth(format!(
            "Root privileges required to migrate database to '{}' (re-run with sudo)",
            new_db.display()
        )));
    }
    let (src_exists, dst_exists) = prepare_migration_endpoints(old_db, new_db, is_sys)?;
    if db_paths_equivalent(old_db, new_db) {
        return commit_unchanged_storage_config(updated, config_path, overwrite_cfg, logger);
    }
    if src_exists && dst_exists && !overwrite_target_db {
        return Err(AppError::Conflict(format!(
            "Target database '{}' already exists (confirm overwrite to replace)",
            new_db.display()
        )));
    }
    if !src_exists {
        return commit_empty_path_change(updated, config_path, overwrite_cfg, is_sys, logger);
    }
    verify_sufficient_target_space(old_db, new_db)?;
    let flags = (overwrite_cfg, dst_exists, is_sys);
    run_stopped_migration_transaction(
        (old_cfg, updated),
        (old_db, new_db),
        config_path,
        flags,
        logger,
    )
}

// =============================================================================
/// Validates source/target paths (`CWE-59`) and creates/verifies the target directory.
///
/// # Errors
/// Returns [`AppError`] on symlinks, non-regular DB files, or directory/traversal failure.
fn prepare_migration_endpoints(
    old_db: &Path,
    new_db: &Path,
    is_sys: bool,
) -> AppResult<(bool, bool)> {
    let src_exists = stat_regular_nofollow(old_db, "Source database path")?;
    ensure_no_ancestor_symlinks(new_db)?;
    if let Some(new_dir) = new_db.parent().filter(|p| !p.as_os_str().is_empty()) {
        ensure_data_directory_ready(new_dir, is_sys)?;
    }
    let dst_exists = stat_regular_nofollow(new_db, "Target database path")?;
    Ok((src_exists, dst_exists))
}

// =============================================================================
/// Commits a storage path change when no source `cowhome.db` exists on disk yet.
///
/// # Errors
/// Returns [`AppError`] if updating `cowhome.service` or saving `config.toml` fails.
fn commit_empty_path_change(
    updated: &AppConfig,
    config_path: &Path,
    overwrite_cfg: bool,
    is_sys: bool,
    logger: &Logger,
) -> AppResult<StorageCommitOutcome> {
    let unit_updated = sync_unit_if_needed(updated, config_path, is_sys, logger)?;
    save_config_checked(updated, config_path, overwrite_cfg)?;
    Ok(StorageCommitOutcome {
        migrated_from_to: None,
        unit_updated,
        service_restarted: false,
    })
}

// =============================================================================
/// Stops `cowhome.service` if active, copies & verifies `cowhome.db`, commits config, and restarts.
///
/// # Errors
/// Rolls back partial target files, restores `.bak` target DB & `cowhome.service`, and restarts.
fn run_stopped_migration_transaction(
    (old_cfg, updated): (&AppConfig, &AppConfig),
    (old_db, new_db): (&Path, &Path),
    config_path: &Path,
    flags: (bool, bool, bool),
    logger: &Logger,
) -> AppResult<StorageCommitOutcome> {
    let (_, dst_existed, is_sys) = flags;
    let unit_state = query_unit_status().active_state;
    let was_active = is_sys && CREATE_SERVICE && is_service_running_or_transitioning(&unit_state);
    if was_active {
        control_service_unit("stop", logger)?;
    }
    let mut bak: Option<PathBuf> = None;
    let reloc = perform_atomic_db_relocation(
        updated,
        (old_db, new_db),
        config_path,
        flags,
        &mut bak,
        logger,
    );
    let unit_updated = match reloc {
        Ok(u) => u,
        Err(err) => {
            let rb = (dst_existed, is_sys, was_active);
            rollback_failed_migration(old_cfg, new_db, bak.as_deref(), config_path, rb, logger);
            return Err(err);
        }
    };
    finalize_migrated_source(old_db, new_db, bak.as_deref(), was_active, logger)?;
    Ok(StorageCommitOutcome {
        migrated_from_to: Some((old_db.to_path_buf(), new_db.to_path_buf())),
        unit_updated,
        service_restarted: was_active,
    })
}

// =============================================================================
/// Checkpoints `old_db`, stages/verifies/swaps `new_db` (recording `.bak`), updates unit & config.
///
/// # Errors
/// Returns [`AppError`] if checkpointing, copying, `PRAGMA quick_check(1)`, or config save fails.
fn perform_atomic_db_relocation(
    updated: &AppConfig,
    (old_db, new_db): (&Path, &Path),
    config_path: &Path,
    (overwrite_cfg, dst_existed, is_sys): (bool, bool, bool),
    target_bak_out: &mut Option<PathBuf>,
    logger: &Logger,
) -> AppResult<bool> {
    checkpoint_source_database(old_db)?;
    verify_sufficient_target_space(old_db, new_db)?;
    *target_bak_out = stage_and_swap_migrated_db(old_db, new_db, dst_existed, is_sys)?;
    let unit_updated = sync_unit_if_needed(updated, config_path, is_sys, logger)?;
    save_config_checked(updated, config_path, overwrite_cfg)?;
    Ok(unit_updated)
}

// =============================================================================
/// Restores target `.bak` (or removes staged `new_db`), unit, & service after an aborted migration.
fn rollback_failed_migration(
    old_cfg: &AppConfig,
    new_db: &Path,
    target_bak: Option<&Path>,
    config_path: &Path,
    (dst_existed, is_sys, was_active): (bool, bool, bool),
    logger: &Logger,
) {
    if target_bak.is_some() {
        restore_target_backup(target_bak, new_db);
    } else if !dst_existed && let Err(err) = remove_db_bundle(new_db) {
        logger.debug(&format!("Rollback target DB cleanup note: {err}"));
    }
    if is_sys
        && is_root()
        && let Err(err) = sync_unit_if_needed(old_cfg, config_path, true, logger)
    {
        logger.warning(&format!("Rollback systemd unit sync failed: {err}"));
    }
    if was_active && let Err(err) = control_service_unit("start", logger) {
        logger.warning(&format!(
            "Failed restarting service after migration rollback: {err}"
        ));
    }
}

// =============================================================================
/// Deletes `old_db` (+ sidecars) unless same-inode as `new_db`, and restarts `cowhome.service`.
///
/// # Errors
/// Returns [`AppError`] if restarting `cowhome.service` fails.
fn finalize_migrated_source(
    old_db: &Path,
    new_db: &Path,
    target_bak: Option<&Path>,
    was_active: bool,
    logger: &Logger,
) -> AppResult<()> {
    if let Some(bak) = target_bak
        && let Err(err) = unlink_if_regular_present(bak)
    {
        logger.debug(&format!("Post-commit target backup cleanup note: {err}"));
    }
    if !same_existing_inode(old_db, new_db)
        && let Err(err) = remove_db_bundle(old_db)
    {
        logger.warning(&format!(
            "Migrated DB to '{}', but old DB '{}' cleanup failed: {err}",
            new_db.display(),
            old_db.display()
        ));
    }
    if let Some(old_dir) = old_db.parent()
        && old_dir != Path::new(STATE_DIR)
        && old_dir != Path::new(".")
        && !old_dir.as_os_str().is_empty()
        && let Err(_not_empty) = fs::remove_dir(old_dir)
    {
        // Non-empty custom directories (e.g. shared mount roots) are intentionally kept.
    }
    logger.info(&format!(
        "Migrated SQLite database from '{}' to '{}'",
        old_db.display(),
        new_db.display()
    ));
    if was_active {
        control_service_unit("start", logger)?;
    }
    Ok(())
}

// =============================================================================
/// Updates `cowhome.service` (`ReadWritePaths=-`) and runs `daemon-reload` when needed.
///
/// # Errors
/// Returns [`AppError`] if writing the unit file or `systemctl daemon-reload` fails.
fn sync_unit_if_needed(
    cfg: &AppConfig,
    config_path: &Path,
    is_sys: bool,
    logger: &Logger,
) -> AppResult<bool> {
    if !is_sys || !is_root() {
        return Ok(false);
    }
    let ext_dir = custom_external_data_dir(cfg, Some(config_path));
    if !systemd_unit_needs_update(ext_dir.as_deref()) {
        return Ok(false);
    }
    let mut noop = |_ev: SetupEvent| {};
    install_or_update_unit(ext_dir.as_deref(), logger, &mut noop)?;
    Ok(true)
}

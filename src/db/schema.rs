//! SQLite baseline DDL (`PRAGMA user_version = 1`), indexes, and LWW timestamp seeding.
//!
//! Creates all 8 CowHome tables and 8 performance indexes on startup, verifies schema
//! compatibility, seeds sub-second LWW timestamps from `updated_at`, and hands off
//! ownership of `/var/lib/cowhome` (`0750`), `.db`, `-wal`, and `-shm` to `cowhome:cowhome`.

use std::collections::HashMap;
use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use rusqlite::Connection;

use crate::core::constants::{
    database_defaults::DB_SCHEMA_VERSION,
    fhs_paths::STATE_DIR,
    service_defaults::{PRIVATE_DIR_MODE, SERVICE_GROUP, SERVICE_USER},
};
use crate::core::error::{AppError, AppResult};
use crate::core::logger::Logger;
use crate::core::security::{
    apply_caller_ownership_if_sudo, apply_ownership_if_root, ensure_not_symlink, is_root,
    lookup_passwd_by_name,
};
use crate::core::time_util::{
    build_automation_lww_key, build_group_lww_key, build_name_lww_key, build_setting_lww_key,
};

/// SQLite expression extracting exact sub-second Unix epoch (`f64`) from `updated_at`.
const SQL_SUBSEC_EPOCH: &str = "(CAST(strftime('%s', updated_at) AS REAL) + \
    (CAST(strftime('%f', updated_at) AS REAL) - CAST(CAST(strftime('%f', updated_at) AS INTEGER) AS REAL)))";

/// Baseline table definitions matching CowHome schema `v1`.
const SCHEMA_TABLES: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS entities (
        entity_id INTEGER PRIMARY KEY AUTOINCREMENT,
        ain TEXT UNIQUE NOT NULL,
        name TEXT NOT NULL,
        device_type TEXT,
        created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
        updated_at DATETIME DEFAULT CURRENT_TIMESTAMP
    )",
    "CREATE TABLE IF NOT EXISTS state_history (
        state_id INTEGER PRIMARY KEY AUTOINCREMENT,
        entity_id INTEGER NOT NULL,
        state_json TEXT NOT NULL,
        timestamp DATETIME DEFAULT CURRENT_TIMESTAMP,
        FOREIGN KEY (entity_id) REFERENCES entities(entity_id) ON DELETE CASCADE
    )",
    "CREATE TABLE IF NOT EXISTS automation_config (
        config_id INTEGER PRIMARY KEY AUTOINCREMENT,
        feature_name TEXT NOT NULL,
        scope_type TEXT NOT NULL DEFAULT 'global',
        scope_id TEXT NOT NULL DEFAULT 'global',
        is_active INTEGER NOT NULL DEFAULT 0,
        config_json TEXT NOT NULL DEFAULT '{}',
        updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
        UNIQUE(feature_name, scope_type, scope_id)
    )",
    "CREATE TABLE IF NOT EXISTS device_custom_names (
        ain TEXT PRIMARY KEY,
        custom_name TEXT NOT NULL,
        updated_at DATETIME DEFAULT CURRENT_TIMESTAMP
    )",
    "CREATE TABLE IF NOT EXISTS presence_history (
        presence_id INTEGER PRIMARY KEY AUTOINCREMENT,
        mac_address TEXT NOT NULL,
        is_home INTEGER NOT NULL,
        timestamp DATETIME DEFAULT CURRENT_TIMESTAMP
    )",
    "CREATE TABLE IF NOT EXISTS software_groups (
        group_id INTEGER PRIMARY KEY AUTOINCREMENT,
        name TEXT NOT NULL,
        created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
        updated_at DATETIME DEFAULT CURRENT_TIMESTAMP
    )",
    "CREATE TABLE IF NOT EXISTS software_group_members (
        group_id INTEGER NOT NULL,
        ain TEXT NOT NULL UNIQUE,
        PRIMARY KEY (group_id, ain),
        FOREIGN KEY (group_id) REFERENCES software_groups(group_id) ON DELETE CASCADE
    )",
    "CREATE TABLE IF NOT EXISTS system_settings (
        setting_key TEXT PRIMARY KEY,
        setting_value TEXT NOT NULL,
        updated_at DATETIME DEFAULT CURRENT_TIMESTAMP
    )",
];

/// Baseline B-tree indexes accelerating time-series and scope queries.
const SCHEMA_INDEXES: &[&str] = &[
    "CREATE INDEX IF NOT EXISTS idx_entities_ain ON entities(ain)",
    "CREATE INDEX IF NOT EXISTS idx_state_history_entity ON state_history(entity_id, timestamp DESC)",
    "CREATE INDEX IF NOT EXISTS idx_state_history_timestamp ON state_history(timestamp)",
    "CREATE INDEX IF NOT EXISTS idx_custom_names_ain ON device_custom_names(ain)",
    "CREATE INDEX IF NOT EXISTS idx_presence_history_mac ON presence_history(mac_address, timestamp DESC)",
    "CREATE INDEX IF NOT EXISTS idx_group_members_ain ON software_group_members(ain)",
    "CREATE UNIQUE INDEX IF NOT EXISTS idx_group_members_unique_ain ON software_group_members(ain)",
    "CREATE INDEX IF NOT EXISTS idx_automation_config_scope ON automation_config(scope_type, scope_id)",
];

// =============================================================================
/// Initializes tables, indexes, and `PRAGMA user_version = 1`, verifying compatibility.
///
/// # Errors
/// Returns [`AppError::Database`] if DDL execution fails or `user_version > DB_SCHEMA_VERSION`.
pub(super) fn initialize_and_verify_schema(conn: &Connection, logger: &Logger) -> AppResult<()> {
    let current_ver: i32 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if current_ver > DB_SCHEMA_VERSION {
        return Err(AppError::Database(format!(
            "Schema mismatch: database is v{current_ver}, application expects v{DB_SCHEMA_VERSION}"
        )));
    }
    if current_ver == 0 {
        logger.info("Initializing baseline SQLite schema (v1)...");
    }
    for ddl in SCHEMA_TABLES {
        conn.execute_batch(ddl)?;
    }
    for idx in SCHEMA_INDEXES {
        conn.execute_batch(idx)?;
    }
    if current_ver < DB_SCHEMA_VERSION {
        conn.pragma_update(None, "user_version", DB_SCHEMA_VERSION)?;
    }
    Ok(())
}

// =============================================================================
/// Hands off `0750` DB directory and `.db` / `-wal` / `-shm` ownership when running as `root`.
pub(super) fn ensure_database_ownership(db_path: &Path, logger: &Logger) {
    if db_path.as_os_str() == ":memory:" || !is_root() {
        return;
    }
    let service_ctx = db_path.starts_with(STATE_DIR)
        || (db_path.is_absolute() && lookup_passwd_by_name(SERVICE_USER).is_ok());
    if !service_ctx {
        handoff_local_db_to_caller(db_path, logger);
        return;
    }
    if let Some(parent) = db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty() && *p != Path::new("/"))
        && parent.exists()
        && ensure_not_symlink(parent).is_ok()
    {
        if let Err(err) = fs::set_permissions(parent, Permissions::from_mode(PRIVATE_DIR_MODE)) {
            logger.debug(&format!(
                "Skipped chmod 0750 on '{}': {err}",
                parent.display()
            ));
        }
        if let Err(err) = apply_ownership_if_root(parent, SERVICE_USER, SERVICE_GROUP) {
            logger.debug(&format!("Skipped dir ownership handoff: {err}"));
        }
    }
    chown_db_files(db_path, logger);
}

// =============================================================================
/// Hands off local relative `.db`, `-wal`, and `-shm` files back to `SUDO_USER` in dev mode.
fn handoff_local_db_to_caller(db_path: &Path, logger: &Logger) {
    for candidate in [
        db_path.to_path_buf(),
        sidecar_path(db_path, "-wal"),
        sidecar_path(db_path, "-shm"),
    ] {
        if candidate.exists()
            && let Err(err) = apply_caller_ownership_if_sudo(&candidate)
        {
            logger.debug(&format!(
                "Skipped local SUDO_USER DB handoff on '{}': {err}",
                candidate.display()
            ));
        }
    }
}

// =============================================================================
/// Applies `cowhome:cowhome` ownership onto existing `.db`, `-wal`, and `-shm` files.
fn chown_db_files(db_path: &Path, logger: &Logger) {
    for candidate in [
        db_path.to_path_buf(),
        sidecar_path(db_path, "-wal"),
        sidecar_path(db_path, "-shm"),
    ] {
        if candidate.exists()
            && let Err(err) = apply_ownership_if_root(&candidate, SERVICE_USER, SERVICE_GROUP)
        {
            logger.debug(&format!(
                "Skipped DB ownership handoff on '{}': {err}",
                candidate.display()
            ));
        }
    }
}

// =============================================================================
/// Appends `suffix` (`"-wal"` or `"-shm"`) onto `base`.
pub(super) fn sidecar_path(base: &Path, suffix: &str) -> PathBuf {
    let mut raw = base.as_os_str().to_os_string();
    raw.push(suffix);
    PathBuf::from(raw)
}

// =============================================================================
/// Seeds the in-memory LWW timestamp map from `updated_at` columns across mutable tables.
pub(super) fn seed_lww_timestamps(conn: &Connection) -> HashMap<String, f64> {
    let mut map = HashMap::new();
    seed_automation_lww(conn, &mut map);
    seed_groups_lww(conn, &mut map);
    seed_keyed_table_lww(
        conn,
        "device_custom_names",
        "ain",
        build_name_lww_key,
        &mut map,
    );
    seed_keyed_table_lww(
        conn,
        "system_settings",
        "setting_key",
        build_setting_lww_key,
        &mut map,
    );
    map
}

// =============================================================================
/// Loads persisted sub-second LWW timestamps from `automation_config`.
fn seed_automation_lww(conn: &Connection, out: &mut HashMap<String, f64>) {
    let sql = format!(
        "SELECT feature_name, scope_type, scope_id, {SQL_SUBSEC_EPOCH} \
         FROM automation_config WHERE updated_at IS NOT NULL"
    );
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return;
    };
    let Ok(rows) = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, Option<f64>>(3)?.unwrap_or(0.0),
        ))
    }) else {
        return;
    };
    for (feat, stype, sid, ts) in rows.flatten() {
        if ts > 0.0 {
            out.insert(build_automation_lww_key(&stype, &sid, &feat), ts);
        }
    }
}

// =============================================================================
/// Loads persisted sub-second LWW timestamps from `software_groups`.
fn seed_groups_lww(conn: &Connection, out: &mut HashMap<String, f64>) {
    let sql = format!(
        "SELECT group_id, {SQL_SUBSEC_EPOCH} FROM software_groups WHERE updated_at IS NOT NULL"
    );
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return;
    };
    let Ok(rows) = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, Option<f64>>(1)?.unwrap_or(0.0),
        ))
    }) else {
        return;
    };
    for (gid, ts) in rows.flatten().filter(|&(_, ts)| ts > 0.0) {
        out.insert(build_group_lww_key(gid), ts);
    }
}

// =============================================================================
/// Loads persisted sub-second LWW timestamps from a keyed settings/names table.
fn seed_keyed_table_lww(
    conn: &Connection,
    table: &str,
    key_col: &str,
    builder: fn(&str) -> String,
    out: &mut HashMap<String, f64>,
) {
    let sql =
        format!("SELECT {key_col}, {SQL_SUBSEC_EPOCH} FROM {table} WHERE updated_at IS NOT NULL");
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return;
    };
    let Ok(rows) = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<f64>>(1)?.unwrap_or(0.0),
        ))
    }) else {
        return;
    };
    for (key, ts) in rows.flatten().filter(|&(_, ts)| ts > 0.0) {
        out.insert(builder(&key), ts);
    }
}

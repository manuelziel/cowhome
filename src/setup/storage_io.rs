//! Low-level SQLite `WAL` checkpointing, `statvfs` space checks, and `EXDEV`-safe copy I/O.
//!
//! Separated from [`super::storage_migration`] so transactional orchestration and
//! `O_NOFOLLOW` filesystem/SQLite primitives each remain compact (`< 360` lines).

use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags};

use crate::core::constants::{
    database_defaults::BUSY_TIMEOUT_MS,
    diagnostics_defaults::BYTES_PER_MIB,
    fhs_paths::LOCAL_DB_FILE,
    service_defaults::{
        DIR_MODE, GROUP_CONFIG_MODE, PRIVATE_DIR_MODE, PRIVATE_FILE_MODE, SERVICE_GROUP,
        SERVICE_USER,
    },
};
use crate::core::diagnostics::{query_disk_space, resolve_storage_probe_dir};
use crate::core::error::{AppError, AppResult};
use crate::core::security::{
    apply_caller_ownership_if_sudo, apply_ownership_if_root, ensure_not_symlink,
    lookup_passwd_by_name,
};

/// Minimum free disk headroom (`16 MiB`) required beyond the existing SQLite bundle size.
const MIGRATION_HEADROOM_BYTES: u64 = 16 * 1024 * 1024;

// =============================================================================
/// Checks whether two existing paths refer to the exact same POSIX `(st_dev, st_ino)` inode.
#[must_use]
pub(super) fn same_existing_inode(path_a: &Path, path_b: &Path) -> bool {
    match (fs::symlink_metadata(path_a), fs::symlink_metadata(path_b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

// =============================================================================
/// Ensures `dir` exists as a non-symlink directory (`0750 cowhome:cowhome` or `0755` local)
/// and verifies that `SERVICE_USER` holds search (`+x`) traversal rights on every ancestor.
///
/// # Errors
/// Returns [`AppError`] on symlinks, non-directory collisions, inaccessible parents, or I/O error.
pub(super) fn ensure_data_directory_ready(dir: &Path, is_sys: bool) -> AppResult<()> {
    if dir.as_os_str().is_empty() || dir == Path::new(".") {
        return Ok(());
    }
    ensure_not_symlink(dir)?;
    let service_dir = is_sys || (dir.is_absolute() && lookup_passwd_by_name(SERVICE_USER).is_ok());
    ensure_directory_chain(dir, service_dir)?;
    let leaf_mode = if service_dir {
        PRIVATE_DIR_MODE
    } else {
        DIR_MODE
    };
    fs::set_permissions(dir, Permissions::from_mode(leaf_mode))
        .map_err(|e| AppError::io(format!("Failed chmod on '{}'", dir.display()), e))?;
    if service_dir {
        apply_ownership_if_root(dir, SERVICE_USER, SERVICE_GROUP)?;
        verify_service_user_traversal(dir)?;
    } else {
        apply_caller_ownership_if_sudo(dir)?;
    }
    Ok(())
}

// =============================================================================
/// Creates any missing directory segments with explicit `0755` (`umask 0077`-safe) without
/// modifying permissions on pre-existing ancestor directories.
///
/// # Errors
/// Returns [`AppError`] on symlinks, non-directory collisions, or directory creation failures.
fn ensure_directory_chain(dir: &Path, service_dir: bool) -> AppResult<()> {
    let mut cur = PathBuf::new();
    for comp in dir.components() {
        cur.push(comp.as_os_str());
        if matches!(cur.to_str(), Some("/" | ".")) {
            continue;
        }
        ensure_not_symlink(&cur)?;
        match fs::symlink_metadata(&cur) {
            Ok(meta) if !meta.is_dir() => {
                let msg = format!(
                    "Database storage path '{}' exists as a non-directory",
                    cur.display()
                );
                return Err(AppError::Validation(msg));
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => create_dir_segment(&cur, service_dir)?,
            Err(e) => {
                return Err(AppError::io(
                    format!("Failed inspecting '{}'", cur.display()),
                    e,
                ));
            }
        }
    }
    Ok(())
}

// =============================================================================
/// Creates a single missing directory segment with explicit `0755` permissions.
///
/// # Errors
/// Returns [`AppError`] if `create_dir`, `chmod`, or `SUDO_USER` ownership handoff fails.
fn create_dir_segment(cur: &Path, service_dir: bool) -> AppResult<()> {
    fs::create_dir(cur)
        .map_err(|err| AppError::io(format!("Failed creating '{}'", cur.display()), err))?;
    fs::set_permissions(cur, Permissions::from_mode(DIR_MODE))
        .map_err(|err| AppError::io(format!("Failed chmod on '{}'", cur.display()), err))?;
    if !service_dir {
        apply_caller_ownership_if_sudo(cur)?;
    }
    Ok(())
}

// =============================================================================
/// Verifies `SERVICE_USER` holds `+x` search permission on every ancestor directory of `dir`.
///
/// Prevents `root` migrations into user-private mounts (e.g. `/media/<user>/...` `0750`) where
/// `cowhome.service` (`User=cowhome`) would subsequently fail at startup with `EACCES`.
///
/// # Errors
/// Returns [`AppError::Validation`] if any ancestor denies `+x` to `SERVICE_USER`.
fn verify_service_user_traversal(dir: &Path) -> AppResult<()> {
    if !dir.is_absolute() {
        return Ok(());
    }
    let Ok(svc) = lookup_passwd_by_name(SERVICE_USER) else {
        return Ok(());
    };
    let Some(parent) = dir.parent() else {
        return Ok(());
    };
    for anc in parent.ancestors() {
        if anc.as_os_str().is_empty() {
            continue;
        }
        check_single_ancestor_execute(anc, svc.uid, svc.gid)?;
    }
    Ok(())
}

// =============================================================================
/// Checks POSIX execute/search (`+x`) bit on `anc` for `(uid, gid)`.
///
/// # Errors
/// Returns [`AppError`] if `anc` metadata cannot be read or `+x` is denied.
fn check_single_ancestor_execute(anc: &Path, uid: u32, gid: u32) -> AppResult<()> {
    let meta = fs::metadata(anc)
        .map_err(|e| AppError::io(format!("Failed inspecting '{}'", anc.display()), e))?;
    let mode = meta.mode();
    let allowed = if meta.uid() == uid {
        (mode & 0o100) != 0
    } else if meta.gid() == gid {
        (mode & 0o010) != 0
    } else {
        (mode & 0o001) != 0
    };
    if !allowed {
        return Err(AppError::Validation(format!(
            "Service user '{SERVICE_USER}' lacks search (+x) permission on parent '{}' \
             (mode {:04o}) — use a mount under /mnt or /srv, or grant o+x on parent directories",
            anc.display(),
            mode & 0o7777
        )));
    }
    Ok(())
}

// =============================================================================
/// Verifies the target mount has enough free bytes for `old_db` + sidecars + `16 MiB` headroom.
///
/// # Errors
/// Returns [`AppError::Validation`] if `statvfs` reports insufficient free space on the target.
pub(super) fn verify_sufficient_target_space(old_db: &Path, new_db: &Path) -> AppResult<()> {
    let required = database_bundle_bytes(old_db).saturating_add(MIGRATION_HEADROOM_BYTES);
    let probe_dir = resolve_storage_probe_dir(new_db);
    if let Some(stats) = query_disk_space(probe_dir)
        && stats.free_bytes < required
    {
        let req_mb = required as f64 / BYTES_PER_MIB;
        let free_mb = stats.free_bytes as f64 / BYTES_PER_MIB;
        return Err(AppError::Validation(format!(
            "Insufficient free disk space on '{}' (need {req_mb:.1} MiB, available {free_mb:.1} MiB)",
            probe_dir.display()
        )));
    }
    Ok(())
}

// =============================================================================
/// Sums byte sizes of `db_path`, `<db_path>-wal`, and `<db_path>-shm`.
fn database_bundle_bytes(db_path: &Path) -> u64 {
    let len_of = |p: &Path| fs::symlink_metadata(p).map_or(0, |m| m.len());
    len_of(db_path)
        .saturating_add(len_of(&db_sidecar_path(db_path, "-wal")))
        .saturating_add(len_of(&db_sidecar_path(db_path, "-shm")))
}

// =============================================================================
/// Folds all committed `WAL` frames into `db_path` via `PRAGMA wal_checkpoint(TRUNCATE)`.
///
/// # Errors
/// Returns [`AppError::Database`] if opening or checkpointing `db_path` fails.
pub(super) fn checkpoint_source_database(db_path: &Path) -> AppResult<()> {
    let conn = Connection::open(db_path)?;
    conn.busy_timeout(Duration::from_millis(u64::from(BUSY_TIMEOUT_MS)))?;
    let (busy, log_frames, ckpt_frames): (i64, i64, i64) =
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
    if busy != 0 || (log_frames > 0 && ckpt_frames < log_frames) {
        return Err(AppError::Conflict(format!(
            "Database '{}' has active locks blocking WAL checkpoint \
             (busy={busy}, checkpointed={ckpt_frames}/{log_frames}); stop concurrent readers/writers",
            db_path.display()
        )));
    }
    Ok(())
}

// =============================================================================
/// Copies `old_db` to `.tmp`, verifies `PRAGMA quick_check(1)` **before** touching `new_db`,
/// stages any pre-existing `new_db` as `.bak`, and atomically renames `.tmp -> new_db`.
///
/// Returns `Ok(Some(backup_path))` when a pre-existing `new_db` was backed up for rollback.
///
/// # Errors
/// Returns [`AppError`] on symlink detection, copy/sync failure, or integrity check failure.
pub(super) fn stage_and_swap_migrated_db(
    old_db: &Path,
    new_db: &Path,
    dst_existed: bool,
    is_sys: bool,
) -> AppResult<Option<PathBuf>> {
    let parent = new_db
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let tmp_path = build_migration_sibling_path(parent, "migrate", "tmp");
    let svc_file = is_sys || (new_db.is_absolute() && lookup_passwd_by_name(SERVICE_USER).is_ok());
    let mode = if svc_file {
        GROUP_CONFIG_MODE
    } else {
        PRIVATE_FILE_MODE
    };
    let res = (|| -> AppResult<Option<PathBuf>> {
        stream_copy_to_temp(old_db, &tmp_path, mode, svc_file)?;
        verify_migrated_database(&tmp_path)?;
        let bak_opt = backup_existing_target_db(new_db, parent, dst_existed)?;
        if let Err(err) = fs::rename(&tmp_path, new_db) {
            restore_target_backup(bak_opt.as_deref(), new_db);
            return Err(AppError::io(
                format!("Failed renaming onto '{}'", new_db.display()),
                err,
            ));
        }
        sync_parent_dir(parent);
        Ok(bak_opt)
    })();
    if res.is_err()
        && let Err(_e) = fs::remove_file(&tmp_path)
    {}
    res
}

// =============================================================================
/// Checkpoints and renames a pre-existing `new_db` to `.bak` prior to atomic replacement.
///
/// # Errors
/// Returns [`AppError`] if removing stale sidecars or renaming `new_db` to `.bak` fails.
fn backup_existing_target_db(
    new_db: &Path,
    parent: &Path,
    dst_existed: bool,
) -> AppResult<Option<PathBuf>> {
    if !dst_existed {
        remove_sidecars_only(new_db)?;
        return Ok(None);
    }
    let has_nonempty_wal =
        fs::symlink_metadata(db_sidecar_path(new_db, "-wal")).is_ok_and(|m| m.len() > 0);
    if let Err(chk_err) = checkpoint_source_database(new_db)
        && has_nonempty_wal
    {
        return Err(chk_err);
    }
    let bak_path = build_migration_sibling_path(parent, "prev", "bak");
    ensure_not_symlink(&bak_path)?;
    fs::rename(new_db, &bak_path).map_err(|e| {
        AppError::io(
            format!("Failed staging rollback backup of '{}'", new_db.display()),
            e,
        )
    })?;
    remove_sidecars_only(new_db)?;
    Ok(Some(bak_path))
}

// =============================================================================
/// Restores `bak_path` back onto `new_db` during rollback when a post-swap step fails.
pub(super) fn restore_target_backup(bak_path: Option<&Path>, new_db: &Path) {
    let Some(bak) = bak_path else {
        return;
    };
    if let Err(_rm_err) = remove_db_bundle(new_db) {
        // Best-effort removal of uncommitted staged target prior to backup restore.
    }
    if fs::rename(bak, new_db).is_ok()
        && let Some(parent) = new_db.parent()
    {
        sync_parent_dir(parent);
    }
}

// =============================================================================
/// Generates a unique hidden sibling path (`.<db>.<tag>.<pid>.<nanos>.<ext>`) inside `parent`.
fn build_migration_sibling_path(parent: &Path, tag: &str, ext: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    parent.join(format!(
        ".{LOCAL_DB_FILE}.{tag}.{}.{nanos}.{ext}",
        std::process::id()
    ))
}

// =============================================================================
/// Streams `src` (`O_NOFOLLOW`) into `tmp_path` (`O_CREAT | O_EXCL | O_NOFOLLOW`), syncs, & chowns.
///
/// # Errors
/// Returns [`AppError`] if opening, copying, `sync_all`, `chmod`, or `chown` fails.
fn stream_copy_to_temp(
    src: &Path,
    tmp_path: &Path,
    mode: u32,
    service_file: bool,
) -> AppResult<()> {
    let mut reader = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(src)
        .map_err(|e| AppError::io(format!("Failed opening '{}'", src.display()), e))?;
    let mut writer = OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(mode)
        .open(tmp_path)
        .map_err(|e| AppError::io(format!("Failed creating '{}'", tmp_path.display()), e))?;
    io::copy(&mut reader, &mut writer)
        .map_err(|e| AppError::io(format!("Failed copying to '{}'", tmp_path.display()), e))?;
    writer
        .flush()
        .and_then(|()| writer.sync_all())
        .map_err(|e| AppError::io(format!("Failed fsync on '{}'", tmp_path.display()), e))?;
    fs::set_permissions(tmp_path, Permissions::from_mode(mode))
        .map_err(|e| AppError::io(format!("Failed chmod on '{}'", tmp_path.display()), e))?;
    if service_file {
        apply_ownership_if_root(tmp_path, SERVICE_USER, SERVICE_GROUP)
    } else {
        apply_caller_ownership_if_sudo(tmp_path)
    }
}

// =============================================================================
/// Verifies `db_path` structural integrity via `PRAGMA quick_check(1)`.
///
/// # Errors
/// Returns [`AppError::Database`] if `db_path` cannot be opened or `quick_check(1)` is not `"ok"`.
pub(super) fn verify_migrated_database(db_path: &Path) -> AppResult<()> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(db_path, flags)?;
    let verdict: String = conn.query_row("PRAGMA quick_check(1);", [], |row| row.get(0))?;
    if !verdict.eq_ignore_ascii_case("ok") {
        return Err(AppError::Database(format!(
            "Migrated SQLite database '{}' failed integrity check: {verdict}",
            db_path.display()
        )));
    }
    Ok(())
}

// =============================================================================
/// Deletes `<db_path>`, `<db_path>-wal`, and `<db_path>-shm` if present (`CWE-59`-checked).
///
/// # Errors
/// Returns [`AppError`] if any file is a symbolic link or unlinking fails.
pub(super) fn remove_db_bundle(db_path: &Path) -> AppResult<()> {
    unlink_if_regular_present(db_path)?;
    remove_sidecars_only(db_path)
}

// =============================================================================
/// Removes stale `-wal` and `-shm` sidecar files associated with `db_path`.
///
/// # Errors
/// Returns [`AppError`] if a sidecar is a symbolic link or unlinking fails.
fn remove_sidecars_only(db_path: &Path) -> AppResult<()> {
    unlink_if_regular_present(&db_sidecar_path(db_path, "-wal"))?;
    unlink_if_regular_present(&db_sidecar_path(db_path, "-shm"))
}

// =============================================================================
/// Unlinks `path` if it exists after verifying via `ensure_not_symlink` (`CWE-59`).
///
/// # Errors
/// Returns [`AppError`] if `path` is a symlink or `fs::remove_file` fails.
pub(super) fn unlink_if_regular_present(path: &Path) -> AppResult<()> {
    ensure_not_symlink(path)?;
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(AppError::io(
            format!("Failed removing '{}'", path.display()),
            err,
        )),
    }
}

// =============================================================================
/// Appends `suffix` (`"-wal"` or `"-shm"`) onto `db_path`.
fn db_sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

// =============================================================================
/// Flushes parent directory metadata best-effort after an atomic database `rename`.
fn sync_parent_dir(parent: &Path) {
    if let Ok(handle) = File::open(parent)
        && let Err(_sync_err) = handle.sync_all()
    {
        // Virtual filesystems (`tmpfs`) may return `EINVAL` on directory `fsync`.
    }
}

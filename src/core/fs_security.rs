//! Symlink-safe (`CWE-59`) path probing, atomic `O_NOFOLLOW` file I/O, and directory helpers.
//!
//! Re-exported through [`crate::core::security`] so callers share a single cohesive API
//! while both modules remain compact (`< 320` lines) and within `<= 30` LOC per function.

use std::ffi::CString;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::core::constants::app_meta::NAME;
use crate::core::constants::service_defaults::DIR_MODE;
use crate::core::error::{AppError, AppResult};
use crate::core::security::apply_caller_ownership_if_sudo;

/// Monotonic counter disambiguating concurrent atomic temporary files in the same process.
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

// =============================================================================
/// Three-state non-privileged path probe distinguishing missing files from `0750` `EACCES`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathPresence {
    /// Path metadata is accessible (`symlink_metadata` succeeded).
    Present,
    /// Parent directory is restricted (`EACCES` / `PermissionDenied`, e.g., `0750` FHS dir).
    Restricted,
    /// Path does not exist (`NotFound` or non-permission error).
    Missing,
}

// =============================================================================
/// Probes `path` via `symlink_metadata` without following symlinks (`Present`/`Restricted`/`Missing`).
#[must_use]
pub fn probe_path_presence(path: &Path) -> PathPresence {
    match fs::symlink_metadata(path) {
        Ok(_) => PathPresence::Present,
        Err(err) if err.kind() == ErrorKind::PermissionDenied => PathPresence::Restricted,
        Err(_) => PathPresence::Missing,
    }
}

// =============================================================================
/// Returns `true` when `path` or its parent directory denies effective write access (`WAL`-safe).
#[must_use]
pub fn is_write_restricted(path: &Path) -> bool {
    let file_denied = matches!(
        OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path),
        Err(err) if matches!(err.kind(), ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem)
    );
    if file_denied {
        return true;
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    is_dir_write_restricted(parent)
}

// =============================================================================
/// Checks whether effective UID/GID lacks `W_OK | X_OK` on `dir` (`EACCES` or `EROFS`).
fn is_dir_write_restricted(dir: &Path) -> bool {
    let Ok(c_dir) = CString::new(dir.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `c_dir` is a valid NUL-terminated path and `faccessat` performs no mutation.
    let rc = unsafe {
        libc::faccessat(
            libc::AT_FDCWD,
            c_dir.as_ptr(),
            libc::W_OK | libc::X_OK,
            libc::AT_EACCESS,
        )
    };
    rc != 0
        && matches!(
            std::io::Error::last_os_error().kind(),
            ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem
        )
}

// =============================================================================
/// Verifies ancestor & leaf symlinks, directories, and special files in a single `lstat` pass.
///
/// Returns `Ok(true)` if `path` exists as a regular file, or `Ok(false)` if `NotFound`.
///
/// # Errors
/// Returns [`AppError::Security`] on symlinks, [`AppError::Validation`] on directories or
/// non-regular special files (`/dev/null`, FIFOs, sockets), or [`AppError::Auth`] on `EACCES`.
pub fn stat_regular_nofollow(path: &Path, label: &str) -> AppResult<bool> {
    ensure_no_ancestor_symlinks(path)?;
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(AppError::Security(format!(
            "Symbolic link rejected (CWE-59): '{}'",
            path.display()
        ))),
        Ok(meta) if meta.is_dir() => Err(AppError::Validation(format!(
            "{label} '{}' is a directory, expected a file",
            path.display()
        ))),
        Ok(meta) if !meta.is_file() => Err(AppError::Validation(format!(
            "{label} '{}' is not a regular file",
            path.display()
        ))),
        Ok(_) => Ok(true),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) if err.kind() == ErrorKind::PermissionDenied => Err(AppError::Auth(format!(
            "Permission denied accessing '{}' (re-run with sudo)",
            path.display()
        ))),
        Err(err) => Err(AppError::io(
            format!("Failed inspecting metadata of '{}'", path.display()),
            err,
        )),
    }
}

// =============================================================================
/// Verifies that no intermediate or leaf parent directory of `target_path` is a symlink (`CWE-59`).
///
/// # Errors
/// Returns [`AppError::Security`] if a parent segment is a symlink or [`AppError::Auth`]/[`AppError::Io`].
pub fn ensure_no_ancestor_symlinks(target_path: &Path) -> AppResult<()> {
    let Some(parent) = target_path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Ok(());
    };
    let mut current = PathBuf::new();
    for component in parent.components() {
        current.push(component.as_os_str());
        if is_checkable_ancestor(&current, parent) {
            ensure_not_symlink(&current)?;
        }
    }
    Ok(())
}

// =============================================================================
/// Returns `true` when `current` is not `/` or `.` and not an OS depth-1 compatibility root.
fn is_checkable_ancestor(current: &Path, leaf_parent: &Path) -> bool {
    if current == Path::new("/") || current == Path::new(".") {
        return false;
    }
    if current.parent() == Some(Path::new("/")) {
        return current == leaf_parent
            && !matches!(current.to_str(), Some("/tmp" | "/var" | "/home" | "/etc"));
    }
    true
}

// =============================================================================
/// Creates missing parent directories for a local `--file` / `-o` path and hands them to `SUDO_USER`.
///
/// # Errors
/// Returns [`AppError`] if any parent segment is a symlink or `mkdir` fails.
pub fn ensure_local_parent_dirs(target_path: &Path) -> AppResult<()> {
    ensure_no_ancestor_symlinks(target_path)?;
    let Some(parent) = target_path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Ok(());
    };
    let mut current = PathBuf::new();
    for component in parent.components() {
        current.push(component.as_os_str());
        if !current.exists() {
            ensure_not_symlink(&current)?;
            create_owned_local_dir(&current)?;
        }
    }
    Ok(())
}

// =============================================================================
/// Creates `dir` with `DIR_MODE` permissions and transfers ownership to `SUDO_USER` when root.
///
/// # Errors
/// Returns [`AppError`] if `mkdir`, `chmod`, or `chown` fails.
fn create_owned_local_dir(dir: &Path) -> AppResult<()> {
    fs::create_dir(dir).map_err(|err| {
        AppError::io(
            format!("Failed creating parent directory '{}'", dir.display()),
            err,
        )
    })?;
    fs::set_permissions(dir, Permissions::from_mode(DIR_MODE))
        .map_err(|err| AppError::io(format!("Failed setting mode on '{}'", dir.display()), err))?;
    apply_caller_ownership_if_sudo(dir)
}

// =============================================================================
/// Rejects `path` if it exists as a symbolic link (`CWE-59`).
///
/// # Errors
/// Returns [`AppError::Security`] on symlinks, [`AppError::Auth`] on `EACCES`, or [`AppError::Io`].
pub fn ensure_not_symlink(path: &Path) -> AppResult<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(AppError::Security(format!(
            "Symbolic link rejected (CWE-59): '{}'",
            path.display()
        ))),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) if err.kind() == ErrorKind::PermissionDenied => Err(AppError::Auth(format!(
            "Permission denied accessing '{}' (re-run with sudo)",
            path.display()
        ))),
        Err(err) => Err(AppError::io(
            format!("Failed inspecting metadata of '{}'", path.display()),
            err,
        )),
    }
}

// =============================================================================
/// Reads a regular UTF-8 text file safely using `O_NOFOLLOW` after `stat_regular_nofollow`.
///
/// # Errors
/// Returns [`AppError::Security`] on symlinks, [`AppError::Validation`] on directories or
/// special files, [`AppError::Auth`] on `EACCES`, or [`AppError::Io`] on read failure.
pub fn read_file_nofollow(path: &Path) -> AppResult<String> {
    stat_regular_nofollow(path, "File path")?;
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|err| map_open_nofollow_err(path, err))?;

    let mut content = String::new();
    file.read_to_string(&mut content)
        .map_err(|err| AppError::io(format!("Failed reading '{}'", path.display()), err))?;
    Ok(content)
}

// =============================================================================
/// Writes `contents` atomically via a sibling `O_NOFOLLOW` tempfile, `fsync`, and `rename`.
///
/// # Errors
/// Returns [`AppError::Security`] on symlinks, [`AppError::Validation`] if `path` is a
/// directory or special file, or [`AppError::Io`] on write error.
pub fn atomic_write_file(path: &Path, contents: &[u8], mode: u32) -> AppResult<()> {
    stat_regular_nofollow(path, "Target file path")?;
    let parent = resolve_parent_dir(path)?;
    let tmp_path = build_atomic_temp_path(parent, path);

    let result = write_and_sync_temp_file(&tmp_path, contents, mode).and_then(|()| {
        fs::rename(&tmp_path, path)
            .map_err(|e| AppError::io(format!("Failed renaming onto '{}'", path.display()), e))?;
        sync_directory_best_effort(parent);
        Ok(())
    });
    if result.is_err()
        && let Err(_cleanup_err) = fs::remove_file(&tmp_path)
    {
        // Orphan cleanup is best-effort if `open` failed before creation.
    }
    result
}

// =============================================================================
/// Maps `ELOOP` to [`AppError::Security`], `EACCES` to [`AppError::Auth`], else [`AppError::Io`].
fn map_open_nofollow_err(path: &Path, err: std::io::Error) -> AppError {
    if err.raw_os_error() == Some(libc::ELOOP) {
        AppError::Security(format!(
            "Symbolic link rejected while opening '{}'",
            path.display()
        ))
    } else if err.kind() == ErrorKind::PermissionDenied {
        AppError::Auth(format!(
            "Permission denied accessing '{}' (re-run with sudo)",
            path.display()
        ))
    } else {
        AppError::io(format!("Failed opening '{}'", path.display()), err)
    }
}

// =============================================================================
/// Ensures the parent directory of `path` exists, is not a symlink, and has `DIR_MODE`.
///
/// # Errors
/// Returns [`AppError`] if `parent` is a symlink or directory creation fails.
fn resolve_parent_dir(path: &Path) -> AppResult<&Path> {
    let parent = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    ensure_not_symlink(parent)?;
    if !parent.exists() {
        fs::create_dir_all(parent)
            .map_err(|e| AppError::io(format!("Failed creating '{}'", parent.display()), e))?;
        fs::set_permissions(parent, Permissions::from_mode(DIR_MODE))
            .map_err(|e| AppError::io(format!("Failed chmod on '{}'", parent.display()), e))?;
    }
    Ok(parent)
}

// =============================================================================
/// Generates a unique sibling temporary file path inside `parent` for atomic `rename`.
fn build_atomic_temp_path(parent: &Path, target: &Path) -> PathBuf {
    let base = target.file_name().and_then(|n| n.to_str()).unwrap_or(NAME);
    let pid = std::process::id();
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    parent.join(format!(".{base}.tmp.{pid}.{seq}.{nanos}"))
}

// =============================================================================
/// Creates `tmp_path` exclusively (`O_CREAT | O_EXCL | O_NOFOLLOW`), writes, and syncs.
///
/// # Errors
/// Returns [`AppError`] if opening, writing, syncing, or `chmod` on `tmp_path` fails.
fn write_and_sync_temp_file(tmp_path: &Path, contents: &[u8], mode: u32) -> AppResult<()> {
    let mut tmp_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(mode)
        .open(tmp_path)
        .map_err(|err| map_open_nofollow_err(tmp_path, err))?;

    tmp_file
        .write_all(contents)
        .map_err(|err| AppError::io(format!("Failed writing '{}'", tmp_path.display()), err))?;
    tmp_file
        .sync_all()
        .map_err(|err| AppError::io(format!("Failed syncing '{}'", tmp_path.display()), err))?;
    fs::set_permissions(tmp_path, Permissions::from_mode(mode))
        .map_err(|err| AppError::io(format!("Failed chmod on '{}'", tmp_path.display()), err))
}

// =============================================================================
/// Flushes parent directory metadata after atomic rename so updates survive power loss.
fn sync_directory_best_effort(parent: &Path) {
    if let Ok(dir_handle) = File::open(parent)
        && let Err(_sync_err) = dir_handle.sync_all()
    {
        // Virtual filesystems such as `tmpfs` may return `EINVAL` on directory `fsync`.
    }
}

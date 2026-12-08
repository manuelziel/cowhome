//! Elevated `sudo` staging, `/etc/cowhome` directory provisioning (`0750`), and atomic commit.
//!
//! Separated from [`crate::core::config_io`] so both modules remain compact (`< 430` lines)
//! and every function adheres strictly to the `<= 30` code-line SRP limit.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::core::constants::app_meta::NAME;
use crate::core::constants::service_defaults::{
    DIR_MODE, PRIVATE_DIR_MODE, PRIVATE_FILE_MODE, SERVICE_GROUP, SERVICE_USER, SUDO_TIMEOUT_SECS,
};
use crate::core::error::{AppError, AppResult};
use crate::core::process::{run_cleanup_command, run_command_inherited};
use crate::core::security::{atomic_write_file, lookup_group_gid};

/// Monotonic counter disambiguating concurrent staged `sudo` config files in one process.
static SUDO_STAGE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Short non-interactive cleanup timeout in seconds for removing aborted `.tmp` files in `/etc`.
const SUDO_CLEANUP_TIMEOUT_SECS: u64 = 5;

// =============================================================================
/// Resolves `/etc/cowhome` group (`SERVICE_GROUP` if provisioned, else `"root"`) and directory mode.
pub(crate) fn resolve_etc_dir_policy() -> (&'static str, u32) {
    let dir_mode = if SERVICE_USER == "root" && SERVICE_GROUP == "root" {
        DIR_MODE
    } else {
        PRIVATE_DIR_MODE
    };
    let group = if SERVICE_GROUP != "root" && lookup_group_gid(SERVICE_GROUP).is_ok() {
        SERVICE_GROUP
    } else {
        "root"
    };
    (group, dir_mode)
}

// =============================================================================
/// Stages `contents` in a `0600` tempfile and atomically installs into `/etc/...` via `sudo`.
///
/// # Errors
/// Returns [`AppError`] if staging or elevated atomic installation fails.
pub(crate) fn save_config_via_sudo(
    contents: &[u8],
    target_path: &Path,
    mode: u32,
    overwrite: bool,
) -> AppResult<()> {
    let target_str = target_path.to_str().ok_or_else(|| {
        AppError::Validation(format!("Non-UTF-8 config path '{}'", target_path.display()))
    })?;
    let seq = SUDO_STAGE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let temp_path = std::env::temp_dir().join(format!(
        ".{NAME}-cfg.{}.{seq}.{nanos}.tmp",
        std::process::id()
    ));
    let temp_str = temp_path
        .to_str()
        .ok_or_else(|| AppError::Config("Temporary directory path is not valid UTF-8".into()))?;

    atomic_write_file(&temp_path, contents, PRIVATE_FILE_MODE)?;
    let res = run_sudo_config_install(temp_str, target_path, target_str, seq, (mode, overwrite));
    if let Err(_cleanup_err) = fs::remove_file(&temp_path) {
        // Staging file cleanup is best-effort after `sudo install` completes.
    }
    res
}

// =============================================================================
/// Stages into `<target>.tmp.<pid>.<seq>` and atomically renames over `target_str` via `sudo`.
///
/// # Errors
/// Returns [`AppError`] if `target_str` is a symlink/directory, exists without `overwrite`, or fails.
fn run_sudo_config_install(
    temp_str: &str,
    target_path: &Path,
    target_str: &str,
    seq: u64,
    (mode, overwrite): (u32, bool),
) -> AppResult<()> {
    let timeout = Duration::from_secs(SUDO_TIMEOUT_SECS);
    let policy = resolve_etc_dir_policy();
    ensure_sudo_target_ready(target_path, target_str, policy, overwrite, timeout)?;

    let staged = format!("{target_str}.tmp.{}.{seq}", std::process::id());
    let mode_str = format!("{mode:04o}");
    let args = [
        "--", "install", "-o", "root", "-g", policy.0, "-m", &mode_str, "--", temp_str, &staged,
    ];
    if !run_command_inherited("sudo", &args, timeout)? {
        return Err(AppError::Config(format!(
            "Failed staging configuration for '{target_str}' via sudo"
        )));
    }
    commit_staged_sudo_file(&staged, target_str, timeout)
}

// =============================================================================
/// Atomically renames `staged` onto `target_str` via `sudo mv -f`, cleaning up even on `SIGINT`.
///
/// # Errors
/// Returns [`AppError`] if `sudo mv` fails, is interrupted, or times out.
fn commit_staged_sudo_file(staged: &str, target_str: &str, timeout: Duration) -> AppResult<()> {
    let mv_res = run_command_inherited(
        "sudo",
        &["--", "mv", "-f", "--", staged, target_str],
        timeout,
    );
    if !matches!(mv_res, Ok(true)) {
        run_cleanup_command(
            "sudo",
            &["-n", "--", "rm", "-f", "--", staged],
            Duration::from_secs(SUDO_CLEANUP_TIMEOUT_SECS),
        );
        return mv_res.and(Err(AppError::Config(format!(
            "Failed installing configuration to '{target_str}' via sudo"
        ))));
    }
    Ok(())
}

// =============================================================================
/// Ensures `target_path`'s parent exists (`0750 root:<group>`) and rejects symlinks/directories.
///
/// # Errors
/// Returns [`AppError`] on symlinks, directory target, existing file without `overwrite`, or `sudo` error.
fn ensure_sudo_target_ready(
    target_path: &Path,
    target_str: &str,
    etc_policy: (&str, u32),
    overwrite: bool,
    timeout: Duration,
) -> AppResult<()> {
    if let Some(parent) = target_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        ensure_sudo_parent_dir(parent, etc_policy, timeout)?;
    }
    if !run_command_inherited("sudo", &["--", "test", "!", "-L", target_str], timeout)? {
        return Err(AppError::Security(format!(
            "Symbolic link rejected (CWE-59): '{target_str}'"
        )));
    }
    if !run_command_inherited("sudo", &["--", "test", "!", "-d", target_str], timeout)? {
        return Err(AppError::Validation(format!(
            "Configuration path '{target_str}' is a directory, expected a file"
        )));
    }
    let regular_args = ["--", "test", "!", "-e", target_str, "-o", "-f", target_str];
    if !run_command_inherited("sudo", &regular_args, timeout)? {
        return Err(AppError::Validation(format!(
            "Configuration path '{target_str}' is not a regular file"
        )));
    }
    if !overwrite && run_command_inherited("sudo", &["--", "test", "-e", target_str], timeout)? {
        return Err(AppError::Validation(format!(
            "Target configuration '{target_str}' already exists (pass --overwrite to replace)"
        )));
    }
    Ok(())
}

// =============================================================================
/// Walks every ancestor segment of `parent`, rejecting symlinks and creating missing subdirs.
///
/// # Errors
/// Returns [`AppError`] on symlinks (`CWE-59`) or directory creation failure (`CWE-276`).
fn ensure_sudo_parent_dir(
    parent: &Path,
    etc_policy: (&str, u32),
    timeout: Duration,
) -> AppResult<()> {
    let mut cur = PathBuf::new();
    for comp in parent.components() {
        cur.push(comp.as_os_str());
        if matches!(cur.to_str(), Some("/" | "." | "/etc")) {
            continue;
        }
        if let Some(cur_str) = cur.to_str() {
            ensure_sudo_dir_segment(cur_str, etc_policy, timeout)?;
        }
    }
    Ok(())
}

// =============================================================================
/// Verifies one `/etc/...` directory segment is not a symlink and provisions it if absent.
///
/// # Errors
/// Returns [`AppError::Security`] on symlinks or [`AppError::Config`] if `install -d` fails.
fn ensure_sudo_dir_segment(
    dir_str: &str,
    (group, dir_mode): (&str, u32),
    timeout: Duration,
) -> AppResult<()> {
    if !run_command_inherited("sudo", &["--", "test", "!", "-L", dir_str], timeout)? {
        return Err(AppError::Security(format!(
            "Symbolic link rejected (CWE-59): '{dir_str}'"
        )));
    }
    if run_command_inherited("sudo", &["--", "test", "-d", dir_str], timeout)? {
        return Ok(());
    }
    let mode_str = format!("{dir_mode:04o}");
    let args = [
        "--", "install", "-d", "-o", "root", "-g", group, "-m", &mode_str, "--", dir_str,
    ];
    if !run_command_inherited("sudo", &args, timeout)? {
        return Err(AppError::Config(format!(
            "Failed creating directory '{dir_str}' via sudo"
        )));
    }
    Ok(())
}

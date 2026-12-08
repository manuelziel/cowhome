//! Privilege checks, `SUDO_USER` identity resolution, and `CWE-59` file security API.
//!
//! Enforces OWASP ASVS v4.0 boundaries at every user-identity and filesystem edge,
//! re-exporting symlink-safe I/O helpers from [`crate::core::fs_security`].

use std::ffi::{CStr, CString};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::core::constants::app_meta::NAME;
use crate::core::constants::service_defaults::SUDO_TIMEOUT_SECS;
use crate::core::error::{AppError, AppResult};
pub use crate::core::fs_security::{
    PathPresence, atomic_write_file, ensure_local_parent_dirs, ensure_no_ancestor_symlinks,
    ensure_not_symlink, is_write_restricted, probe_path_presence, read_file_nofollow,
    stat_regular_nofollow,
};
use crate::core::process::run_command_inherited;

/// Buffer size in bytes for POSIX reentrant `getpwnam_r` / `getpwuid_r` / `getgrnam_r` lookups.
const PASSWD_BUF_LEN: usize = 4096;

// =============================================================================
/// Resolved POSIX account identity of a user on the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallerIdentity {
    /// Login username from the system `passwd` database.
    pub username: String,
    /// Numeric POSIX user ID.
    pub uid: u32,
    /// Numeric POSIX primary group ID.
    pub gid: u32,
    /// Absolute home directory path (`pw_dir`).
    pub home_dir: PathBuf,
}

// =============================================================================
/// Returns `true` if the current process runs with effective UID `0` (`root`).
#[must_use]
pub fn is_root() -> bool {
    // SAFETY: `geteuid` is an async-signal-safe, stateless POSIX syscall with no preconditions.
    unsafe { libc::geteuid() == 0 }
}

// =============================================================================
/// Verifies that the process already holds `root` privileges.
///
/// # Errors
/// Returns [`AppError::Auth`] if effective UID is not `0`.
pub fn ensure_root_privileges() -> AppResult<()> {
    if is_root() {
        return Ok(());
    }
    Err(AppError::Auth(format!(
        "Root privileges are required (run via 'sudo ./setup.sh' or 'sudo {NAME} ...')"
    )))
}

// =============================================================================
/// Ensures administrative privileges are active, prompting via `sudo -v` if non-root.
///
/// # Errors
/// Returns [`AppError::Cancelled`] on `SIGINT` or [`AppError::Auth`] if `sudo -v` fails.
pub fn ensure_sudo_authenticated() -> AppResult<()> {
    if is_root() {
        return Ok(());
    }
    let timeout = Duration::from_secs(SUDO_TIMEOUT_SECS);
    let ok = match run_command_inherited("sudo", &["-v"], timeout) {
        Ok(ok) => ok,
        Err(AppError::Cancelled) => return Err(AppError::Cancelled),
        Err(err) => return Err(AppError::Auth(format!("Failed to invoke sudo: {err}"))),
    };
    if !ok {
        return Err(AppError::Auth("sudo credential verification failed".into()));
    }
    Ok(())
}

// =============================================================================
/// Resolves the invoking desktop/CLI user's identity, honoring `SUDO_USER` when elevated.
///
/// # Errors
/// Returns [`AppError::Auth`] if the `passwd` record cannot be resolved.
pub fn resolve_caller_identity() -> AppResult<CallerIdentity> {
    if let Ok(sudo_user) = std::env::var("SUDO_USER") {
        let trimmed = sudo_user.trim();
        if !trimmed.is_empty() && trimmed != "root" {
            return lookup_passwd_by_name(trimmed);
        }
    }
    // SAFETY: `geteuid` is stateless and always valid on POSIX targets.
    let euid = unsafe { libc::geteuid() };
    lookup_passwd_by_uid(euid)
}

// =============================================================================
/// Expands a leading `~`, `~/...`, or `~user[/...]` prefix against POSIX `passwd` home dirs.
///
/// # Errors
/// Returns [`AppError::Auth`] if `~` expansion is requested and user lookup fails.
pub fn expand_tilde(raw_path: &str) -> AppResult<PathBuf> {
    if raw_path == "~" {
        return Ok(resolve_caller_identity()?.home_dir);
    }
    if let Some(relative) = raw_path.strip_prefix("~/") {
        return Ok(resolve_caller_identity()?.home_dir.join(relative));
    }
    if let Some(rest) = raw_path.strip_prefix('~') {
        let (user, sub) = rest
            .split_once('/')
            .map_or((rest, None), |(u, s)| (u, Some(s)));
        let home = lookup_passwd_by_name(user)?.home_dir;
        return Ok(match sub.filter(|s| !s.is_empty()) {
            Some(s) => home.join(s),
            None => home,
        });
    }
    Ok(PathBuf::from(raw_path))
}

// =============================================================================
/// Queries the POSIX `passwd` database by username via thread-safe `getpwnam_r`.
///
/// # Errors
/// Returns [`AppError::Auth`] if the account does not exist or lookup fails.
pub fn lookup_passwd_by_name(username: &str) -> AppResult<CallerIdentity> {
    let c_name = CString::new(username)
        .map_err(|_| AppError::Auth(format!("Invalid username '{username}'")))?;
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut result_ptr: *mut libc::passwd = std::ptr::null_mut();
    let mut buffer: Vec<libc::c_char> = vec![0; PASSWD_BUF_LEN];

    // SAFETY: Pointers reference valid stack/heap storage outliving the call.
    let rc = unsafe {
        libc::getpwnam_r(
            c_name.as_ptr(),
            &mut pwd,
            buffer.as_mut_ptr(),
            buffer.len(),
            &mut result_ptr,
        )
    };
    extract_passwd_identity(rc, result_ptr, &pwd, username)
}

// =============================================================================
/// Queries the POSIX `passwd` database by numeric UID via thread-safe `getpwuid_r`.
///
/// # Errors
/// Returns [`AppError::Auth`] if the UID has no `passwd` entry or lookup fails.
pub fn lookup_passwd_by_uid(uid: u32) -> AppResult<CallerIdentity> {
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut result_ptr: *mut libc::passwd = std::ptr::null_mut();
    let mut buffer: Vec<libc::c_char> = vec![0; PASSWD_BUF_LEN];

    // SAFETY: Pointers reference valid stack/heap storage outliving the call.
    let rc = unsafe {
        libc::getpwuid_r(
            uid,
            &mut pwd,
            buffer.as_mut_ptr(),
            buffer.len(),
            &mut result_ptr,
        )
    };
    extract_passwd_identity(rc, result_ptr, &pwd, &uid.to_string())
}

// =============================================================================
/// Resolves a POSIX group name to its numeric GID via thread-safe `getgrnam_r`.
///
/// # Errors
/// Returns [`AppError::Auth`] if the group does not exist.
pub fn lookup_group_gid(group_name: &str) -> AppResult<u32> {
    let c_name = CString::new(group_name)
        .map_err(|_| AppError::Auth(format!("Invalid group name '{group_name}'")))?;
    let mut grp: libc::group = unsafe { std::mem::zeroed() };
    let mut result_ptr: *mut libc::group = std::ptr::null_mut();
    let mut buffer: Vec<libc::c_char> = vec![0; PASSWD_BUF_LEN];

    // SAFETY: Pointers reference valid stack/heap storage outliving `getgrnam_r`.
    let rc = unsafe {
        libc::getgrnam_r(
            c_name.as_ptr(),
            &mut grp,
            buffer.as_mut_ptr(),
            buffer.len(),
            &mut result_ptr,
        )
    };
    if rc != 0 || result_ptr.is_null() {
        return Err(AppError::Auth(format!("Group '{group_name}' not found")));
    }
    Ok(grp.gr_gid)
}

// =============================================================================
/// Converts a populated `libc::passwd` record into a safe [`CallerIdentity`].
///
/// # Errors
/// Returns [`AppError::Auth`] if the lookup status is non-zero or strings are missing.
fn extract_passwd_identity(
    rc: i32,
    result_ptr: *const libc::passwd,
    pwd: &libc::passwd,
    subject: &str,
) -> AppResult<CallerIdentity> {
    if rc != 0 || result_ptr.is_null() || pwd.pw_name.is_null() || pwd.pw_dir.is_null() {
        return Err(AppError::Auth(format!(
            "Failed to resolve user identity for '{subject}' (errno {rc})"
        )));
    }
    // SAFETY: `getpw*_r` succeeded and populated null-terminated strings inside `buffer`.
    let username = unsafe { CStr::from_ptr(pwd.pw_name) }
        .to_string_lossy()
        .into_owned();
    let home_str = unsafe { CStr::from_ptr(pwd.pw_dir) }
        .to_string_lossy()
        .into_owned();
    if home_str.is_empty() {
        return Err(AppError::Auth(format!(
            "Resolved empty home directory for user '{username}'"
        )));
    }
    Ok(CallerIdentity {
        username,
        uid: pwd.pw_uid,
        gid: pwd.pw_gid,
        home_dir: PathBuf::from(home_str),
    })
}

// =============================================================================
/// Transitions `path` ownership to `user_name:group_name` when running as `root` (`CWE-59`-safe).
///
/// # Errors
/// Returns [`AppError`] if `path` is a symlink or `chown` fails for an existing account.
pub fn apply_ownership_if_root(path: &Path, user_name: &str, group_name: &str) -> AppResult<()> {
    if !is_root() || (user_name == "root" && group_name == "root") {
        return Ok(());
    }
    ensure_not_symlink(path)?;
    let uid = if user_name == "root" {
        0
    } else {
        lookup_passwd_by_name(user_name)?.uid
    };
    let gid = if group_name == "root" {
        0
    } else {
        lookup_group_gid(group_name)?
    };
    std::os::unix::fs::chown(path, Some(uid), Some(gid)).map_err(|err| {
        AppError::io(
            format!("Failed setting ownership on '{}'", path.display()),
            err,
        )
    })
}

// =============================================================================
/// Hands ownership of a user-facing file (such as `export -o`) back to `SUDO_USER` when root.
///
/// # Errors
/// Returns [`AppError`] if `path` is a symlink or `chown` fails.
pub fn apply_caller_ownership_if_sudo(path: &Path) -> AppResult<()> {
    if !is_root() {
        return Ok(());
    }
    ensure_not_symlink(path)?;
    if let Ok(caller) = resolve_caller_identity()
        && caller.uid != 0
    {
        std::os::unix::fs::chown(path, Some(caller.uid), Some(caller.gid)).map_err(|err| {
            AppError::io(
                format!("Failed handing ownership on '{}'", path.display()),
                err,
            )
        })?;
    }
    Ok(())
}

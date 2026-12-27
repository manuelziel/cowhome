//! Atomic configuration persistence (`save_config`), ENV overrides, and commented TOML formatting.
//!
//! Separated from [`crate::core::config`], [`crate::core::config_schema`], and
//! [`crate::core::config_sudo`] to maintain strict single-responsibility module bounds.

use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use secrecy::SecretString;

use crate::core::config::{
    AppConfig, is_system_etc_path, non_blank_config_env, resolve_config_path,
};
use crate::core::config_sudo::{resolve_etc_dir_policy, save_config_via_sudo};
use crate::core::constants::service_defaults::MIN_API_KEY_LEN;
use crate::core::error::{AppError, AppResult};
use crate::core::logger::LogLevel;
use crate::core::security::{
    apply_caller_ownership_if_sudo, apply_ownership_if_root, atomic_write_file,
    ensure_local_parent_dirs, ensure_not_symlink, expand_tilde, is_root, read_file_nofollow,
    stat_regular_nofollow,
};
use crate::core::validation::{
    is_api_key_secure, validate_cli_path, validate_host_or_ip, validate_http_endpoint,
};

// =============================================================================
/// Validates an explicit `--file` or non-blank `CONFIG_FILE` env path (including `~` lookup).
///
/// # Errors
/// Returns [`AppError`] if an explicit/env path is non-UTF-8, empty, has control chars, or invalid `~user`.
pub(crate) fn validate_explicit_config_arg(explicit_file: Option<&Path>) -> AppResult<()> {
    if let Some(custom) = explicit_file {
        return validate_config_path_input(custom, "Configuration file path");
    }
    if let Some(env_cfg) = non_blank_config_env() {
        return validate_config_path_input(Path::new(&env_cfg), "CONFIG_FILE");
    }
    Ok(())
}

// =============================================================================
/// Validates CLI path syntax and verifies any leading `~` / `~user` home lookup upfront.
///
/// # Errors
/// Returns [`AppError`] if `validate_cli_path` or `expand_tilde` fails.
fn validate_config_path_input(path: &Path, label: &str) -> AppResult<()> {
    validate_cli_path(path, label)?;
    if let Some(s) = path.to_str().filter(|s| s.starts_with('~')) {
        expand_tilde(s)?;
    }
    Ok(())
}

// =============================================================================
/// Loads persisted TOML configuration for `cowhome config`, defaulting cleanly if not created yet.
///
/// # Errors
/// Returns [`AppError::Auth`] on `0750`/`0640` locks, or [`AppError`] on symlinks/dirs/invalid TOML.
pub fn load_config_for_editor(explicit_file: Option<&Path>) -> AppResult<(AppConfig, PathBuf)> {
    validate_explicit_config_arg(explicit_file)?;
    let path = resolve_config_path(explicit_file);
    if !ensure_regular_config_target(&path)? {
        return Ok((AppConfig::default(), path));
    }
    let raw_text = read_file_nofollow(&path)?;
    let cfg: AppConfig = toml::from_str(&raw_text).map_err(|err| {
        AppError::Config(format!(
            "Invalid TOML syntax in '{}': {err}",
            path.display()
        ))
    })?;
    Ok((cfg, path))
}

// =============================================================================
/// Verifies `path` is a regular non-symlink file, returning `Ok(true)` if the file exists.
///
/// # Errors
/// Returns [`AppError`] on symlink detection, directory/special path, `EACCES`, or metadata failure.
fn ensure_regular_config_target(path: &Path) -> AppResult<bool> {
    stat_regular_nofollow(path, "Configuration path")
}

// =============================================================================
/// Loads persisted TOML configuration without environment overrides (`export`, `daemon`, `status`).
///
/// # Errors
/// Returns [`AppError`] if an explicit `--file`/`CONFIG_FILE` is missing, locked, or invalid TOML.
pub fn load_config_file(explicit_file: Option<&Path>) -> AppResult<(AppConfig, PathBuf)> {
    validate_explicit_config_arg(explicit_file)?;
    let env_explicit = explicit_file.is_none() && non_blank_config_env().is_some();
    let path = resolve_config_path(explicit_file);
    if !ensure_regular_config_target(&path)? {
        if explicit_file.is_some() || env_explicit {
            return Err(AppError::Config(format!(
                "Configuration file '{}' does not exist",
                path.display()
            )));
        }
        return Ok((AppConfig::default(), path));
    }
    load_config_for_editor(Some(&path))
}

// =============================================================================
/// Loads runtime configuration applying `Defaults < Config-Datei < ENV` cascade.
///
/// # Errors
/// Returns [`AppError`] if the config file is unreadable/invalid or an ENV override fails validation.
pub fn load_runtime_config(explicit_file: Option<&Path>) -> AppResult<(AppConfig, PathBuf)> {
    let (mut cfg, path) = load_config_file(explicit_file)?;
    apply_env_overrides(&mut cfg)?;
    Ok((cfg, path))
}

// =============================================================================
/// Loads runtime config for read-only discovery (`status` / `Runtime` TUI), returning
/// `(config, path, permission_locked)` instead of failing when `/etc/cowhome` is `0750`.
///
/// # Errors
/// Returns [`AppError`] if an explicit `--file`/`CONFIG_FILE` fails, ENV is invalid, or TOML is malformed.
pub fn load_runtime_config_lenient(
    explicit_file: Option<&Path>,
) -> AppResult<(AppConfig, PathBuf, bool)> {
    let env_explicit = explicit_file.is_none() && non_blank_config_env().is_some();
    match load_config_file(explicit_file) {
        Ok((mut cfg, path)) => {
            apply_env_overrides(&mut cfg)?;
            Ok((cfg, path, false))
        }
        Err(AppError::Auth(_)) if explicit_file.is_none() && !env_explicit => {
            let mut cfg = AppConfig::default();
            apply_env_overrides(&mut cfg)?;
            Ok((cfg, resolve_config_path(None), true))
        }
        Err(err) => Err(err),
    }
}

// =============================================================================
/// Applies optional environment variable overrides (`Defaults < Config < ENV`).
///
/// # Errors
/// Returns [`AppError::Validation`] if any non-empty environment override is invalid.
pub fn apply_env_overrides(cfg: &mut AppConfig) -> AppResult<()> {
    if let Some(raw_lvl) = non_empty_env("LOG_LEVEL") {
        cfg.debug.level = LogLevel::parse_strict(&raw_lvl)?;
    }
    if let Some(key) = non_empty_env("API_KEY") {
        if !is_api_key_secure(&key) {
            return Err(AppError::Validation(format!(
                "Environment API_KEY must be >= {MIN_API_KEY_LEN} ASCII graphic characters and not a placeholder"
            )));
        }
        cfg.api.api_key = SecretString::from(key);
    }
    apply_server_and_fritz_env_overrides(cfg)
}

// =============================================================================
/// Applies optional `SERVER_*` / `API_ENDPOINT` and `FRITZBOX_*` environment overrides.
///
/// # Errors
/// Returns [`AppError::Validation`] if host, port, or base URL overrides are invalid.
fn apply_server_and_fritz_env_overrides(cfg: &mut AppConfig) -> AppResult<()> {
    if let Some(host) = non_empty_env("SERVER_HOST") {
        validate_host_or_ip(&host)?;
        cfg.server.host = host;
    }
    if let Some(port_raw) = non_empty_env("SERVER_PORT") {
        let port: u16 = port_raw.parse().map_err(|_| {
            AppError::Validation(format!("Environment SERVER_PORT '{port_raw}' is invalid"))
        })?;
        if port == 0 {
            return Err(AppError::Validation(
                "Environment SERVER_PORT must be >= 1".into(),
            ));
        }
        cfg.server.port = port;
    }
    if let Some(url) = non_empty_env("SERVER_BASE_URL").or_else(|| non_empty_env("API_ENDPOINT")) {
        validate_http_endpoint(&url)?;
        cfg.server.base_url = url;
    }
    if let Some(fb_host) = non_empty_env("FRITZBOX_HOST") {
        validate_host_or_ip(&fb_host)?;
        cfg.fritzbox.host = fb_host;
    }
    if let Some(fb_user) = non_empty_env("FRITZBOX_USERNAME") {
        cfg.fritzbox.username = fb_user;
    }
    if let Some(fb_pass) = non_empty_env("FRITZBOX_PASSWORD") {
        cfg.fritzbox.password = SecretString::from(fb_pass);
    }
    Ok(())
}

// =============================================================================
/// Reads a trimmed non-empty environment variable by `name`.
fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

// =============================================================================
/// Validates `config` and writes it atomically (elevating via `sudo` for `/etc` when non-root).
///
/// # Errors
/// Returns [`AppError`] on validation, symlink, `sudo`, or filesystem write failure.
pub fn save_config(config: &AppConfig, target_path: &Path) -> AppResult<()> {
    save_config_checked(config, target_path, true)
}

// =============================================================================
/// Validates `config`, enforces `overwrite` when false, and writes atomically to `target_path`.
///
/// # Errors
/// Returns [`AppError`] on validation, existing file without `overwrite`, symlink, or write error.
pub fn save_config_checked(
    config: &AppConfig,
    target_path: &Path,
    overwrite: bool,
) -> AppResult<()> {
    config.validate()?;
    let serialized = format_config_toml(config);
    let mode = config.target_file_mode(target_path);
    let system_etc = is_system_etc_path(target_path);

    if system_etc && !is_root() {
        return save_config_via_sudo(serialized.as_bytes(), target_path, mode, overwrite);
    }
    save_config_direct(
        serialized.as_bytes(),
        target_path,
        (mode, system_etc, overwrite),
    )
}

// =============================================================================
/// Writes validated config bytes directly (local user path or `/etc` when already `root`).
///
/// # Errors
/// Returns [`AppError`] on symlink, directory target, `--overwrite` guard, or I/O error.
fn save_config_direct(
    contents: &[u8],
    target_path: &Path,
    (mode, system_etc, overwrite): (u32, bool, bool),
) -> AppResult<()> {
    verify_direct_target(target_path, overwrite)?;
    let (etc_group, etc_dir_mode) = resolve_etc_dir_policy();
    if system_etc {
        ensure_root_etc_parent(target_path, etc_group, etc_dir_mode)?;
    } else {
        ensure_local_parent_dirs(target_path)?;
    }
    atomic_write_file(target_path, contents, mode)?;
    if system_etc {
        apply_ownership_if_root(target_path, "root", etc_group)
    } else {
        apply_caller_ownership_if_sudo(target_path)
    }
}

// =============================================================================
/// Validates `target_path` against symlinks, directory/special targets, and missing `--overwrite`.
///
/// # Errors
/// Returns [`AppError`] if `target_path` is a symlink/directory/special file or exists without `overwrite`.
fn verify_direct_target(target_path: &Path, overwrite: bool) -> AppResult<()> {
    let exists = stat_regular_nofollow(target_path, "Configuration path")?;
    if !overwrite && exists {
        return Err(AppError::Validation(format!(
            "Target configuration '{}' already exists (pass --overwrite to replace)",
            target_path.display()
        )));
    }
    Ok(())
}

// =============================================================================
/// Provisions any missing `/etc/...` segments with `dir_mode` and `root:group` (`CWE-276`).
///
/// # Errors
/// Returns [`AppError`] on symlink detection or directory creation/permission failure.
fn ensure_root_etc_parent(target_path: &Path, group: &str, dir_mode: u32) -> AppResult<()> {
    let Some(parent) = target_path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Ok(());
    };
    let mut cur = PathBuf::new();
    for comp in parent.components() {
        cur.push(comp.as_os_str());
        if matches!(cur.to_str(), Some("/" | "." | "/etc")) {
            continue;
        }
        ensure_not_symlink(&cur)?;
        if !cur.exists() {
            fs::create_dir(&cur)
                .map_err(|e| AppError::io(format!("Failed creating '{}'", cur.display()), e))?;
            fs::set_permissions(&cur, Permissions::from_mode(dir_mode))
                .map_err(|e| AppError::io(format!("Failed chmod on '{}'", cur.display()), e))?;
            apply_ownership_if_root(&cur, "root", group)?;
        }
    }
    Ok(())
}

// =============================================================================
/// Renders `config` into commented `TOML v1.0` preserving all `assets/config.default.toml` comments.
#[must_use]
pub fn format_config_toml(config: &AppConfig) -> String {
    let mut out = String::with_capacity(2560);
    out.push_str(
        "# =========================\n# CowHome Configuration\n# =========================\n\n",
    );
    append_debug_and_server_toml(&mut out, config);
    append_api_and_storage_toml(&mut out, config);
    append_rate_limit_toml(&mut out, config);
    append_fritzbox_and_daemon_toml(&mut out, config);
    append_weather_and_automation_toml(&mut out, config);
    out
}

// =============================================================================
/// Appends commented `[debug]` and `[server]` TOML tables to `out`.
fn append_debug_and_server_toml(out: &mut String, config: &AppConfig) {
    out.push_str("# ----------- DEBUGGING -----------\n[debug]\n");
    out.push_str("# Set to DEBUG, INFO, WARNING, ERROR, CRITICAL or NOTSET\n");
    out.push_str(&format!(
        "level = {}\n\n# Enable colored console output\nconsole_colors = {}\n\n",
        toml_quote(config.debug.level.as_str()),
        config.debug.console_colors
    ));
    out.push_str("# ----------- SERVER (HTTP REST API) -----------\n[server]\n");
    out.push_str(
        "# IP address the server will bind to (127.0.0.1 behind local nginx, 0.0.0.0 for LAN access)\n",
    );
    out.push_str(&format!(
        "host = {}\n\n# Port the server will listen on\nport = {}\n\n",
        toml_quote(&config.server.host),
        config.server.port
    ));
    out.push_str(&format!(
        "# Public or LAN base URL used by clients\nbase_url = {}\n\n",
        toml_quote(&config.server.base_url)
    ));
}

// =============================================================================
/// Appends commented `[api]`, `[directories]`, and `[storage]` TOML tables to `out`.
fn append_api_and_storage_toml(out: &mut String, config: &AppConfig) {
    let proxies = toml::Value::from(config.api.trusted_proxies.clone()).to_string();
    let api_key = toml_quote(config.api.api_key_str());
    let data_dir = toml_quote(&config.directories.path_data);
    out.push_str("# ----------- API SECURITY -----------\n[api]\n");
    out.push_str(&format!(
        "# Master API Key required for all REST requests (must be >= 16 printable ASCII chars)\napi_key = {api_key}\n\n"
    ));
    out.push_str(&format!(
        "# Trusted reverse proxy IPs or CIDRs allowed to supply X-Forwarded-For / X-Real-IP headers\ntrusted_proxies = {proxies}\n\n"
    ));
    out.push_str("# ----------- DIRECTORIES -----------\n[directories]\n");
    out.push_str(
        "# SQLite database directory (relative to /var/lib/cowhome or absolute mount such as /mnt/ssd/cowhome)\n",
    );
    out.push_str(
        "# Filename 'cowhome.db' is managed automatically; changes via CLI migrate existing data safely.\n",
    );
    out.push_str(&format!("path_data = {data_dir}\n\n"));
    out.push_str("# ----------- STORAGE & LIFECYCLE -----------\n[storage]\n");
    out.push_str(&format!(
        "# Automatic time-series & presence history retention period in days (1..3650, default: 365)\nretention_days = {}\n\n",
        config.storage.retention_days
    ));
}

// =============================================================================
/// Appends commented `[rate_limit]` TOML table to `out`.
fn append_rate_limit_toml(out: &mut String, config: &AppConfig) {
    let rl = &config.rate_limit;
    out.push_str(
        "# ----------- RATE LIMITING (Brute-Force & DoS Protection) -----------\n[rate_limit]\n",
    );
    out.push_str(&format!(
        "# Enable sliding-window rate limiting and auth brute-force protection\nenabled = {}\n\n",
        rl.enabled
    ));
    out.push_str(&format!(
        "# Time window in seconds for failed auth lockouts (default: 3600 = 1 hour)\nwindow = {}\n\n",
        rl.window
    ));
    out.push_str(&format!(
        "# Maximum failed API key authentication attempts per IP within window\nmax_login_attempts = {}\n\n",
        rl.max_login_attempts
    ));
    out.push_str(&format!(
        "# Maximum total HTTP requests per minute per IP\nmax_requests_per_minute_per_ip = {}\n\n",
        rl.max_requests_per_minute_per_ip
    ));
}

// =============================================================================
/// Appends commented `[fritzbox]` and `[daemon]` TOML tables to `out`.
fn append_fritzbox_and_daemon_toml(out: &mut String, config: &AppConfig) {
    out.push_str("# ----------- FRITZBOX -----------\n[fritzbox]\n");
    out.push_str(&format!(
        "# IP or hostname of your FritzBox\nhost = {}\n\n",
        toml_quote(&config.fritzbox.host)
    ));
    out.push_str(&format!(
        "# FritzBox Smart Home / TR-064 username\nusername = {}\n\n",
        toml_quote(&config.fritzbox.username)
    ));
    out.push_str(&format!(
        "# Password for the FritzBox user\npassword = {}\n\n",
        toml_quote(config.fritzbox.password_str())
    ));
    out.push_str(&format!(
        "# Background hardware polling interval in seconds (default: 60)\npoll_interval = {}\n\n",
        config.fritzbox.poll_interval
    ));
    out.push_str("# ----------- DAEMON CONFIGURATION -----------\n[daemon]\n");
    out.push_str(&format!(
        "# Enable background polling and automation cycles in daemon mode\nenabled = {}\n\n",
        config.daemon.enabled
    ));
}

// =============================================================================
/// Appends commented `[weather]` and `[automation]` TOML tables to `out`.
fn append_weather_and_automation_toml(out: &mut String, config: &AppConfig) {
    out.push_str("# ----------- WEATHER (Open-Meteo) -----------\n[weather]\n");
    out.push_str("# Home coordinates for outdoor climate and 5-day heating forecasts\n");
    out.push_str(&format!(
        "latitude = {}\nlongitude = {}\n\n",
        config.weather.latitude, config.weather.longitude
    ));
    out.push_str(
        "# Home IANA timezone for schedules and forecasts (e.g. \"Europe/Berlin\" or \"auto\")\n",
    );
    out.push_str(&format!(
        "timezone = {}\n\n",
        toml_quote(&config.weather.timezone)
    ));
    out.push_str(&format!(
        "# Weather update interval in seconds (default: 3600 = 1 hour)\nupdate_interval = {}\n\n",
        config.weather.update_interval
    ));
    out.push_str(&format!(
        "# Number of forecast days to fetch (1..16)\nforecast_days = {}\n\n",
        config.weather.forecast_days
    ));
    out.push_str("# ----------- AUTOMATION -----------\n[automation]\n");
    out.push_str(&format!(
        "# Rules Engine evaluation interval in seconds (default: 60)\ninterval = {}\n\n",
        config.automation.interval
    ));
    out.push_str(&format!(
        "# Global vacation mode override (true = frost protection active)\nvacation_mode = {}\n",
        config.automation.vacation_mode
    ));
}

// =============================================================================
/// Escapes a string literal strictly according to TOML v1.0 quoting rules.
fn toml_quote(value: &str) -> String {
    toml::Value::String(value.to_owned()).to_string()
}

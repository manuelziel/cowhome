//! Strict TOML schema validation (`deny_unknown_fields`) for `cowhome validate`.
//!
//! Separated from [`crate::core::config`] and [`crate::core::config_io`] so schema
//! deserialization, runtime models, and atomic persistence each remain focused (`<= 500` lines).

use std::path::{Path, PathBuf};

use secrecy::SecretString;
use serde::Deserialize;

use crate::core::config::{
    ApiConfig, AppConfig, AutomationConfig, DirectoriesConfig, FritzboxConfig, RateLimitConfig,
    ServerConfig, StorageConfig, WeatherConfig, resolve_config_path, validate_explicit_config_arg,
};
use crate::core::constants::service_defaults::REDACTED_VALUE;
use crate::core::error::{AppError, AppResult};
use crate::core::logger::LogLevel;
use crate::core::security::{read_file_nofollow, stat_regular_nofollow};
use crate::core::validation::is_api_key_secure;

// =============================================================================
/// Strict top-level TOML schema rejecting misspelled or unknown tables (`cowhome validate`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StrictConfigSchema {
    /// Optional `[debug]` table.
    debug: Option<StrictDebug>,
    /// Optional legacy `[app]` metadata table accepted for backwards compatibility.
    #[allow(dead_code)]
    app: Option<StrictLegacyApp>,
    /// Optional `[server]` table.
    server: Option<StrictServer>,
    /// Optional `[api]` table.
    api: Option<StrictApi>,
    /// Optional `[directories]` table.
    directories: Option<StrictDirectories>,
    /// Optional `[storage]` table.
    storage: Option<StrictStorage>,
    /// Optional `[rate_limit]` table.
    rate_limit: Option<StrictRateLimit>,
    /// Optional `[fritzbox]` table.
    fritzbox: Option<StrictFritzbox>,
    /// Optional `[daemon]` table.
    daemon: Option<StrictDaemon>,
    /// Optional `[weather]` table.
    weather: Option<StrictWeather>,
    /// Optional `[automation]` table.
    automation: Option<StrictAutomation>,
}

// =============================================================================
/// Optional `[app]` section accepted when validating older `config.toml` files.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct StrictLegacyApp {
    /// Application display name.
    name: Option<String>,
    /// Author name.
    author: Option<String>,
    /// Package description.
    description: Option<String>,
    /// Suite title.
    suite_title: Option<String>,
}

// =============================================================================
/// Strict `[debug]` section schema.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StrictDebug {
    /// Raw severity string parsed via [`LogLevel::parse_strict`].
    level: Option<String>,
    /// Optional ANSI color toggle.
    console_colors: Option<bool>,
}

// =============================================================================
/// Strict `[server]` section schema.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StrictServer {
    /// Bind host or IP literal.
    host: Option<String>,
    /// TCP listen port.
    port: Option<u16>,
    /// External base URL.
    base_url: Option<String>,
}

// =============================================================================
/// Strict `[api]` section schema.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StrictApi {
    /// API secret key.
    api_key: Option<String>,
    /// Trusted reverse proxy IPs or CIDRs.
    trusted_proxies: Option<Vec<String>>,
}

// =============================================================================
/// Strict `[directories]` section schema.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StrictDirectories {
    /// SQLite database directory path.
    path_data: Option<String>,
}

// =============================================================================
/// Strict `[storage]` section schema.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StrictStorage {
    /// Time-series & presence retention period in days (`1..=3650`).
    retention_days: Option<u32>,
}

// =============================================================================
/// Strict `[rate_limit]` section schema.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StrictRateLimit {
    /// Rate limiter activation flag.
    enabled: Option<bool>,
    /// Auth lockout window in seconds.
    window: Option<u64>,
    /// Max failed logins per window.
    max_login_attempts: Option<u32>,
    /// Max requests per minute per IP.
    max_requests_per_minute_per_ip: Option<u32>,
}

// =============================================================================
/// Strict `[fritzbox]` section schema.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StrictFritzbox {
    /// FritzBox hostname or IP.
    host: Option<String>,
    /// FritzBox username.
    username: Option<String>,
    /// FritzBox password.
    password: Option<String>,
    /// Polling interval in seconds.
    poll_interval: Option<u64>,
}

// =============================================================================
/// Strict `[daemon]` section schema.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StrictDaemon {
    /// Background daemon enablement toggle.
    enabled: Option<bool>,
}

// =============================================================================
/// Strict `[weather]` section schema.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StrictWeather {
    /// Home latitude.
    latitude: Option<f64>,
    /// Home longitude.
    longitude: Option<f64>,
    /// Home IANA timezone or `"auto"`.
    timezone: Option<String>,
    /// Update interval in seconds.
    update_interval: Option<u64>,
    /// Forecast days (`1`..=`16`).
    forecast_days: Option<u8>,
}

// =============================================================================
/// Strict `[automation]` section schema.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StrictAutomation {
    /// RulesEngine evaluation interval in seconds.
    interval: Option<u64>,
    /// Global vacation mode flag.
    vacation_mode: Option<bool>,
}

// =============================================================================
/// Strictly validates a TOML configuration file (`cowhome validate [--file <path>]`).
///
/// # Errors
/// Returns [`AppError`] on missing files, directories, special files, symlinks, `EACCES`, or invalid values.
pub fn validate_config_file(explicit_file: Option<&Path>) -> AppResult<(AppConfig, PathBuf)> {
    validate_explicit_config_arg(explicit_file)?;
    let path = resolve_config_path(explicit_file);
    let exists = stat_regular_nofollow(&path, "Configuration path")?;
    if !exists {
        return Err(AppError::Validation(format!(
            "Configuration file '{}' not found",
            path.display()
        )));
    }
    let raw_text = read_file_nofollow(&path)?;
    let cfg = parse_strict_config_toml(&raw_text, &path.display().to_string())?;
    Ok((cfg, path))
}

// =============================================================================
/// Strictly parses and validates a TOML string (`deny_unknown_fields`) into [`AppConfig`].
///
/// # Errors
/// Returns [`AppError::Validation`] if unknown keys, syntax errors, or invalid bounds occur.
pub fn parse_strict_config_toml(raw_text: &str, source_label: &str) -> AppResult<AppConfig> {
    let strict: StrictConfigSchema = toml::from_str(raw_text).map_err(|err| {
        AppError::Validation(format!(
            "TOML schema/syntax error in '{source_label}': {err}"
        ))
    })?;
    let cfg = convert_strict_to_config(strict)?;
    cfg.validate()?;
    Ok(cfg)
}

// =============================================================================
/// Strictly parses and validates a `serde_json::Value` (`deny_unknown_fields`) into [`AppConfig`].
///
/// # Errors
/// Returns [`AppError::Validation`] on unknown fields, type mismatches, or invalid bounds.
pub fn parse_strict_json_value(val: serde_json::Value, source_label: &str) -> AppResult<AppConfig> {
    let strict: StrictConfigSchema = serde_json::from_value(val)
        .map_err(|err| AppError::Validation(format!("Schema error in '{source_label}': {err}")))?;
    let cfg = convert_strict_to_config(strict)?;
    cfg.validate()?;
    Ok(cfg)
}

// =============================================================================
/// Strictly parses a TOML import backup, preserving `existing` secrets when `**REDACTED**`.
///
/// # Errors
/// Returns [`AppError::Validation`] on unknown keys, syntax errors, missing unredacted API key, or bounds.
pub fn parse_strict_import_toml(
    raw_text: &str,
    source_label: &str,
    existing: Option<&AppConfig>,
) -> AppResult<AppConfig> {
    let strict: StrictConfigSchema = toml::from_str(raw_text).map_err(|err| {
        AppError::Validation(format!(
            "TOML schema/syntax error in '{source_label}': {err}"
        ))
    })?;
    let mut cfg = convert_strict_to_config(strict)?;
    restore_redacted_secrets(&mut cfg, existing)?;
    cfg.validate()?;
    Ok(cfg)
}

// =============================================================================
/// Strictly parses a JSON/YAML import backup, preserving `existing` secrets when `**REDACTED**`.
///
/// # Errors
/// Returns [`AppError::Validation`] on unknown keys, type mismatches, missing unredacted API key, or bounds.
pub fn parse_strict_import_json(
    val: serde_json::Value,
    source_label: &str,
    existing: Option<&AppConfig>,
) -> AppResult<AppConfig> {
    let strict: StrictConfigSchema = serde_json::from_value(val)
        .map_err(|err| AppError::Validation(format!("Schema error in '{source_label}': {err}")))?;
    let mut cfg = convert_strict_to_config(strict)?;
    restore_redacted_secrets(&mut cfg, existing)?;
    cfg.validate()?;
    Ok(cfg)
}

// =============================================================================
/// Restores `api.api_key` and `fritzbox.password` from `existing` when set to `**REDACTED**`.
///
/// # Errors
/// Returns [`AppError::Validation`] if `api.api_key` is redacted and no valid `existing` key exists.
fn restore_redacted_secrets(cfg: &mut AppConfig, existing: Option<&AppConfig>) -> AppResult<()> {
    if cfg.api.api_key_str().trim() == REDACTED_VALUE {
        if let Some(prev) = existing.filter(|e| {
            let k = e.api.api_key_str().trim();
            k != REDACTED_VALUE && is_api_key_secure(k)
        }) {
            cfg.api.api_key = prev.api.api_key.clone();
        } else {
            return Err(AppError::Validation(
                "Imported configuration has redacted 'api.api_key' (\"**REDACTED**\"), \
                 and target configuration has no valid existing API key to preserve"
                    .into(),
            ));
        }
    }
    if cfg.fritzbox.password_str().trim() == REDACTED_VALUE {
        cfg.fritzbox.password = existing
            .filter(|e| e.fritzbox.password_str().trim() != REDACTED_VALUE)
            .map_or_else(SecretString::default, |e| e.fritzbox.password.clone());
    }
    Ok(())
}

// =============================================================================
/// Maps a parsed [`StrictConfigSchema`] into an [`AppConfig`] ready for domain validation.
///
/// # Errors
/// Returns [`AppError::Validation`] if `debug.level` is not a valid [`LogLevel`].
fn convert_strict_to_config(strict: StrictConfigSchema) -> AppResult<AppConfig> {
    let mut cfg = AppConfig::default();
    if let Some(dbg) = strict.debug {
        if let Some(lvl) = dbg.level {
            cfg.debug.level = LogLevel::parse_strict(&lvl)?;
        }
        cfg.debug.console_colors = dbg.console_colors.unwrap_or(cfg.debug.console_colors);
    }
    apply_strict_core_sections(
        &mut cfg,
        strict.server,
        strict.api,
        strict.directories,
        strict.storage,
        strict.rate_limit,
    );
    apply_strict_domain_sections(
        &mut cfg,
        strict.fritzbox,
        strict.daemon,
        strict.weather,
        strict.automation,
    );
    Ok(cfg)
}

// =============================================================================
/// Applies optional strict `[server]`, `[api]`, `[directories]`, `[storage]`, and `[rate_limit]` sections.
fn apply_strict_core_sections(
    cfg: &mut AppConfig,
    server: Option<StrictServer>,
    api: Option<StrictApi>,
    directories: Option<StrictDirectories>,
    storage: Option<StrictStorage>,
    rate_limit: Option<StrictRateLimit>,
) {
    if let Some(srv) = server {
        apply_strict_server(&mut cfg.server, srv);
    }
    if let Some(a) = api {
        apply_strict_api(&mut cfg.api, a);
    }
    if let Some(d) = directories {
        apply_strict_directories(&mut cfg.directories, d);
    }
    if let Some(s) = storage {
        apply_strict_storage(&mut cfg.storage, s);
    }
    if let Some(rl) = rate_limit {
        apply_strict_rate_limit(&mut cfg.rate_limit, rl);
    }
}

// =============================================================================
/// Applies optional strict `[server]` fields onto `target`.
fn apply_strict_server(target: &mut ServerConfig, src: StrictServer) {
    if let Some(v) = src.host {
        target.host = v;
    }
    if let Some(v) = src.port {
        target.port = v;
    }
    if let Some(v) = src.base_url {
        target.base_url = v;
    }
}

// =============================================================================
/// Applies optional strict `[api]` fields onto `target`.
fn apply_strict_api(target: &mut ApiConfig, src: StrictApi) {
    if let Some(v) = src.api_key {
        target.api_key = SecretString::from(v);
    }
    if let Some(v) = src.trusted_proxies {
        target.trusted_proxies = v;
    }
}

// =============================================================================
/// Applies optional strict `[directories]` fields onto `target`.
fn apply_strict_directories(target: &mut DirectoriesConfig, src: StrictDirectories) {
    if let Some(v) = src.path_data {
        target.path_data = v;
    }
}

// =============================================================================
/// Applies optional strict `[storage]` fields onto `target`.
fn apply_strict_storage(target: &mut StorageConfig, src: StrictStorage) {
    if let Some(v) = src.retention_days {
        target.retention_days = v;
    }
}

// =============================================================================
/// Applies optional strict `[rate_limit]` fields onto `target`.
fn apply_strict_rate_limit(target: &mut RateLimitConfig, src: StrictRateLimit) {
    if let Some(v) = src.enabled {
        target.enabled = v;
    }
    if let Some(v) = src.window {
        target.window = v;
    }
    if let Some(v) = src.max_login_attempts {
        target.max_login_attempts = v;
    }
    if let Some(v) = src.max_requests_per_minute_per_ip {
        target.max_requests_per_minute_per_ip = v;
    }
}

// =============================================================================
/// Applies optional `[fritzbox]`, `[daemon]`, `[weather]`, and `[automation]` fields.
fn apply_strict_domain_sections(
    cfg: &mut AppConfig,
    fb: Option<StrictFritzbox>,
    daemon: Option<StrictDaemon>,
    weather: Option<StrictWeather>,
    auto: Option<StrictAutomation>,
) {
    if let Some(f) = fb {
        apply_strict_fritzbox(&mut cfg.fritzbox, f);
    }
    if let Some(enabled) = daemon.and_then(|d| d.enabled) {
        cfg.daemon.enabled = enabled;
    }
    if let Some(w) = weather {
        apply_strict_weather(&mut cfg.weather, w);
    }
    if let Some(a) = auto {
        apply_strict_automation(&mut cfg.automation, a);
    }
}

// =============================================================================
/// Applies optional strict `[fritzbox]` fields onto `target`.
fn apply_strict_fritzbox(target: &mut FritzboxConfig, src: StrictFritzbox) {
    if let Some(v) = src.host {
        target.host = v;
    }
    if let Some(v) = src.username {
        target.username = v;
    }
    if let Some(v) = src.password {
        target.password = SecretString::from(v);
    }
    if let Some(v) = src.poll_interval {
        target.poll_interval = v;
    }
}

// =============================================================================
/// Applies optional strict `[weather]` fields onto `target`.
fn apply_strict_weather(target: &mut WeatherConfig, src: StrictWeather) {
    if let Some(v) = src.latitude {
        target.latitude = v;
    }
    if let Some(v) = src.longitude {
        target.longitude = v;
    }
    if let Some(v) = src.timezone {
        target.timezone = v;
    }
    if let Some(v) = src.update_interval {
        target.update_interval = v;
    }
    if let Some(v) = src.forecast_days {
        target.forecast_days = v;
    }
}

// =============================================================================
/// Applies optional strict `[automation]` fields onto `target`.
fn apply_strict_automation(target: &mut AutomationConfig, src: StrictAutomation) {
    if let Some(v) = src.interval {
        target.interval = v;
    }
    if let Some(v) = src.vacation_mode {
        target.vacation_mode = v;
    }
}

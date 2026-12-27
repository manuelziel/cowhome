//! Typed TOML configuration models, path resolution, and resilient runtime loading.
//!
//! Resolves `/etc/cowhome/config.toml` (installed) vs `./config.toml` (local dev mode),
//! protects secrets in RAM via [`SecretString`], and applies `Defaults < Config < ENV`.

use std::path::{Path, PathBuf};

use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize, Serializer};

pub(crate) use crate::core::config_io::validate_explicit_config_arg;
pub use crate::core::config_io::{
    apply_env_overrides, format_config_toml, load_config_file, load_config_for_editor,
    load_runtime_config, load_runtime_config_lenient, save_config, save_config_checked,
};
pub use crate::core::config_schema::{
    parse_strict_config_toml, parse_strict_import_json, parse_strict_import_toml,
    parse_strict_json_value, validate_config_file,
};
pub use crate::core::config_storage::{
    DirectoriesConfig, StorageConfig, custom_external_data_dir, effective_explicit_config_path,
    is_system_data_context, resolve_data_directory, resolve_database_path,
    validate_data_directory_path, validate_storage_and_directories,
};
use crate::core::constants::fhs_paths::{BINARY_PATH, CONFIG_DIR, CONFIG_FILE, LOCAL_CONFIG_FILE};
use crate::core::constants::service_defaults::{
    DEFAULT_CONSOLE_COLORS, DEFAULT_DAEMON_ENABLED, DEFAULT_FRITZBOX_HOST,
    DEFAULT_FRITZBOX_POLL_SECS, DEFAULT_LOG_LEVEL, DEFAULT_MAX_LOGIN_ATTEMPTS,
    DEFAULT_MAX_REQUESTS_PER_MIN, DEFAULT_PLACEHOLDER_API_KEY, DEFAULT_RATE_LIMIT_ENABLED,
    DEFAULT_RATE_LIMIT_WINDOW_SECS, DEFAULT_SERVER_BASE_URL, DEFAULT_SERVER_HOST,
    DEFAULT_SERVER_PORT, DEFAULT_TRUSTED_PROXIES, GROUP_CONFIG_MODE, MIN_API_KEY_LEN,
    PRIVATE_FILE_MODE, REDACTED_VALUE, SERVICE_USER,
};
use crate::core::domain_constants::automation::{
    automation_defaults::{ENGINE_INTERVAL_SECS, VACATION_MODE_DEFAULT},
    weather_defaults::{
        FORECAST_DAYS, LATITUDE, LONGITUDE, MAX_FORECAST_DAYS, TIMEZONE, UPDATE_INTERVAL_SECS,
    },
};
use crate::core::error::{AppError, AppResult};
use crate::core::logger::LogLevel;
use crate::core::security::{PathPresence, expand_tilde, probe_path_presence};
use crate::core::validation::{
    constant_time_eq, is_api_key_secure, parse_ip_or_cidr, validate_coordinates,
    validate_host_or_ip, validate_http_endpoint, validate_timezone,
};

// =============================================================================
/// Top-level typed runtime configuration matching `assets/config.default.toml`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    /// Logging verbosity and console color settings (`[debug]`).
    pub debug: DebugConfig,
    /// HTTP REST server bind address, port, and public base URL (`[server]`).
    pub server: ServerConfig,
    /// Inbound REST API authentication key and reverse-proxy trust (`[api]`).
    pub api: ApiConfig,
    /// Persistent SQLite storage directory (`[directories]`).
    pub directories: DirectoriesConfig,
    /// Automated time-series & presence retention (`[storage]`).
    pub storage: StorageConfig,
    /// Two-tier sliding-window DoS & auth lockout settings (`[rate_limit]`).
    pub rate_limit: RateLimitConfig,
    /// FritzBox AHA & TR-064 gateway credentials and poll interval (`[fritzbox]`).
    pub fritzbox: FritzboxConfig,
    /// Foreground daemon enablement (`[daemon]`).
    pub daemon: DaemonConfig,
    /// Open-Meteo location, IANA timezone, and forecast horizon (`[weather]`).
    pub weather: WeatherConfig,
    /// `RulesEngine` evaluation interval and vacation override (`[automation]`).
    pub automation: AutomationConfig,
}

impl AppConfig {
    /// Validates all configuration bounds, network literals, coordinates, and API key policy.
    ///
    /// # Errors
    /// Returns [`AppError::Validation`] if any field violates security or domain bounds.
    pub fn validate(&self) -> AppResult<()> {
        self.validate_runtime_bounds()?;
        if !is_api_key_secure(self.api.api_key_str()) {
            return Err(AppError::Validation(format!(
                "api.api_key must be >= {MIN_API_KEY_LEN} printable ASCII chars (no placeholders)"
            )));
        }
        Ok(())
    }

    /// Validates all runtime bounds except placeholder `api_key` (allows fail-closed daemon boot).
    ///
    /// # Errors
    /// Returns [`AppError::Validation`] on invalid host, port `0`, bad CIDR, or out-of-range intervals.
    pub fn validate_runtime_bounds(&self) -> AppResult<()> {
        validate_host_or_ip(&self.server.host)?;
        if self.server.port == 0 {
            return Err(AppError::Validation("server.port must be >= 1".into()));
        }
        validate_http_endpoint(&self.server.base_url)?;
        for entry in &self.api.trusted_proxies {
            parse_ip_or_cidr(entry)?;
        }
        if self.rate_limit.window == 0
            || self.rate_limit.max_login_attempts == 0
            || self.rate_limit.max_requests_per_minute_per_ip == 0
        {
            return Err(AppError::Validation(
                "rate_limit window and attempt thresholds must be >= 1".into(),
            ));
        }
        validate_storage_and_directories(&self.directories, &self.storage)?;
        self.validate_hardware_and_weather()
    }

    /// Validates `[fritzbox]`, `[weather]`, and `[automation]` bounds.
    ///
    /// # Errors
    /// Returns [`AppError::Validation`] on invalid FritzBox host, coordinates, or timezone.
    fn validate_hardware_and_weather(&self) -> AppResult<()> {
        validate_host_or_ip(&self.fritzbox.host)?;
        if self.fritzbox.poll_interval == 0 {
            return Err(AppError::Validation(
                "fritzbox.poll_interval must be >= 1s".into(),
            ));
        }
        validate_coordinates(self.weather.latitude, self.weather.longitude)?;
        validate_timezone(&self.weather.timezone)?;
        if self.weather.update_interval == 0
            || !(1..=MAX_FORECAST_DAYS).contains(&self.weather.forecast_days)
        {
            return Err(AppError::Validation(format!(
                "weather.update_interval >= 1s and forecast_days in 1..={MAX_FORECAST_DAYS} required"
            )));
        }
        if self.automation.interval == 0 {
            return Err(AppError::Validation(
                "automation.interval must be >= 1s".into(),
            ));
        }
        Ok(())
    }

    /// Selects `0640` (`GROUP_CONFIG_MODE`) when no secrets are set or when running under `/etc/`
    /// with a non-root `SERVICE_USER`, and `0600` (`PRIVATE_FILE_MODE`) otherwise.
    #[must_use]
    pub fn target_file_mode(&self, target_path: &Path) -> u32 {
        let secrets_empty = self.api.api_key_str().trim().is_empty()
            && self.fritzbox.password_str().trim().is_empty();
        if secrets_empty || (is_system_etc_path(target_path) && SERVICE_USER != "root") {
            GROUP_CONFIG_MODE
        } else {
            PRIVATE_FILE_MODE
        }
    }

    /// Returns a cloned [`AppConfig`] with non-empty secrets replaced by `**REDACTED**` for export.
    #[must_use]
    pub fn redacted_for_export(&self) -> Self {
        let mut out = self.clone();
        if !out.api.api_key_str().trim().is_empty() {
            out.api.api_key = SecretString::from(REDACTED_VALUE.to_owned());
        }
        if !out.fritzbox.password_str().trim().is_empty() {
            out.fritzbox.password = SecretString::from(REDACTED_VALUE.to_owned());
        }
        out
    }
}

// =============================================================================
/// Serializes a [`SecretString`] for `0600` config backups (sanitized separately in diagnostics).
///
/// # Errors
/// Propagates any underlying `S::Error` emitted by the target serializer.
fn serialize_secret_string<S: Serializer>(
    secret: &SecretString,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(secret.expose_secret())
}

// =============================================================================
/// Logging threshold and ANSI color configuration (`[debug]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DebugConfig {
    /// Minimum log severity forwarded to `journald` and the diagnostics ring buffer.
    pub level: LogLevel,
    /// Whether ANSI escape codes are allowed when attached to a TTY.
    pub console_colors: bool,
}

impl Default for DebugConfig {
    /// Returns default logging verbosity (`INFO`) and TTY color preferences.
    fn default() -> Self {
        Self {
            level: LogLevel::parse_strict(DEFAULT_LOG_LEVEL).unwrap_or(LogLevel::Info),
            console_colors: DEFAULT_CONSOLE_COLORS,
        }
    }
}

// =============================================================================
/// HTTP server bind address, port, and public base URL (`[server]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    /// IPv4/IPv6 bind address or hostname (`127.0.0.1` or `0.0.0.0`).
    pub host: String,
    /// TCP port on which `axum` listens (`8010`).
    pub port: u16,
    /// External base URL advertised to mobile clients.
    pub base_url: String,
}

impl Default for ServerConfig {
    /// Returns default local bind settings (`127.0.0.1:8010`).
    fn default() -> Self {
        Self {
            host: DEFAULT_SERVER_HOST.to_owned(),
            port: DEFAULT_SERVER_PORT,
            base_url: DEFAULT_SERVER_BASE_URL.to_owned(),
        }
    }
}

// =============================================================================
/// Inbound REST API security settings (`[api]`) with zeroize-backed [`SecretString`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ApiConfig {
    /// Bearer / `X-API-Key` authentication secret (`Debug`-redacted & zeroized on drop).
    #[serde(serialize_with = "serialize_secret_string")]
    pub api_key: SecretString,
    /// Reverse proxy IPs or CIDRs allowed to set `X-Forwarded-For` / `X-Real-IP`.
    pub trusted_proxies: Vec<String>,
}

impl ApiConfig {
    /// Exposes the raw API key slice exclusively for authorized header/save/mask callers.
    #[must_use]
    pub fn api_key_str(&self) -> &str {
        self.api_key.expose_secret()
    }
}

impl PartialEq for ApiConfig {
    /// Compares `[api]` fields using constant-time equality (`NIST SP 800-63B`) on `api_key`.
    fn eq(&self, other: &Self) -> bool {
        constant_time_eq(
            self.api_key.expose_secret().as_bytes(),
            other.api_key.expose_secret().as_bytes(),
        ) && self.trusted_proxies == other.trusted_proxies
    }
}

impl Eq for ApiConfig {}

impl Default for ApiConfig {
    /// Returns fail-closed placeholder API key and loopback trusted proxies.
    fn default() -> Self {
        Self {
            api_key: SecretString::from(DEFAULT_PLACEHOLDER_API_KEY.to_owned()),
            trusted_proxies: DEFAULT_TRUSTED_PROXIES
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
        }
    }
}

// =============================================================================
/// Sliding-window DoS and authentication brute-force protection (`[rate_limit]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RateLimitConfig {
    /// Enable IP request rate limiting and failed-login lockouts.
    pub enabled: bool,
    /// Sliding lockout window in seconds (`3600` = `1` hour).
    pub window: u64,
    /// Maximum failed authentication attempts per IP within `window`.
    pub max_login_attempts: u32,
    /// Maximum total HTTP requests per minute per IP.
    pub max_requests_per_minute_per_ip: u32,
}

impl Default for RateLimitConfig {
    /// Returns default two-tier sliding-window rate limits (`120/min`, `5` logins/`3600 s`).
    fn default() -> Self {
        Self {
            enabled: DEFAULT_RATE_LIMIT_ENABLED,
            window: DEFAULT_RATE_LIMIT_WINDOW_SECS,
            max_login_attempts: DEFAULT_MAX_LOGIN_ATTEMPTS,
            max_requests_per_minute_per_ip: DEFAULT_MAX_REQUESTS_PER_MIN,
        }
    }
}

// =============================================================================
/// FritzBox AHA & TR-064 gateway connection settings (`[fritzbox]`) with [`SecretString`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct FritzboxConfig {
    /// Hostname or IP address of the FritzBox (`fritz.box` or `192.168.178.1`).
    pub host: String,
    /// FritzBox Smart Home / TR-064 username.
    pub username: String,
    /// FritzBox Smart Home / TR-064 password (`Debug`-redacted & zeroized on drop).
    #[serde(serialize_with = "serialize_secret_string")]
    pub password: SecretString,
    /// Background polling interval in seconds.
    pub poll_interval: u64,
}

impl FritzboxConfig {
    /// Exposes the raw FritzBox password slice exclusively for gateway/save/mask callers.
    #[must_use]
    pub fn password_str(&self) -> &str {
        self.password.expose_secret()
    }
}

impl PartialEq for FritzboxConfig {
    /// Compares `[fritzbox]` fields using constant-time equality (`NIST SP 800-63B`) on `password`.
    fn eq(&self, other: &Self) -> bool {
        self.host == other.host
            && self.username == other.username
            && constant_time_eq(
                self.password.expose_secret().as_bytes(),
                other.password.expose_secret().as_bytes(),
            )
            && self.poll_interval == other.poll_interval
    }
}

impl Eq for FritzboxConfig {}

impl Default for FritzboxConfig {
    /// Returns default FritzBox endpoint (`fritz.box`, `60 s` poll interval).
    fn default() -> Self {
        Self {
            host: DEFAULT_FRITZBOX_HOST.to_owned(),
            username: String::new(),
            password: SecretString::default(),
            poll_interval: DEFAULT_FRITZBOX_POLL_SECS,
        }
    }
}

// =============================================================================
/// Background daemon enablement settings (`[daemon]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DaemonConfig {
    /// Execute background polling and automation workers in daemon mode.
    pub enabled: bool,
}

impl Default for DaemonConfig {
    /// Returns default background worker enablement (`true`).
    fn default() -> Self {
        Self {
            enabled: DEFAULT_DAEMON_ENABLED,
        }
    }
}

// =============================================================================
/// Open-Meteo coordinates, home IANA timezone, and forecast horizon (`[weather]`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WeatherConfig {
    /// Home WGS-84 latitude (`-90.0`..=`90.0`).
    pub latitude: f64,
    /// Home WGS-84 longitude (`-180.0`..=`180.0`).
    pub longitude: f64,
    /// Home IANA timezone (`"Europe/Berlin"` or `"auto"`).
    pub timezone: String,
    /// Weather refresh interval in seconds (`3600`).
    pub update_interval: u64,
    /// Number of forecast days requested from Open-Meteo (`1`..=`16`).
    pub forecast_days: u8,
}

impl Default for WeatherConfig {
    /// Returns default coordinates, `Europe/Berlin` timezone, and `5`-day horizon.
    fn default() -> Self {
        Self {
            latitude: LATITUDE,
            longitude: LONGITUDE,
            timezone: TIMEZONE.to_owned(),
            update_interval: UPDATE_INTERVAL_SECS,
            forecast_days: FORECAST_DAYS,
        }
    }
}

// =============================================================================
/// `RulesEngine` scheduling and house-wide vacation override (`[automation]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AutomationConfig {
    /// Evaluation interval in seconds (`60`).
    pub interval: u64,
    /// Global frost-protection vacation override flag.
    pub vacation_mode: bool,
}

impl Default for AutomationConfig {
    /// Returns default `RulesEngine` evaluation interval (`60 s`) and `vacation_mode = false`.
    fn default() -> Self {
        Self {
            interval: ENGINE_INTERVAL_SECS,
            vacation_mode: VACATION_MODE_DEFAULT,
        }
    }
}

// =============================================================================
/// Reads `CONFIG_FILE` from the environment, treating empty or whitespace-only values as unset.
pub(crate) fn non_blank_config_env() -> Option<std::ffi::OsString> {
    std::env::var_os("CONFIG_FILE").filter(|v| !v.to_string_lossy().trim().is_empty())
}

// =============================================================================
/// Resolves the active configuration path (`--file`, `CONFIG_FILE` env, `/etc`, or local).
#[must_use]
pub fn resolve_config_path(explicit_file: Option<&Path>) -> PathBuf {
    if let Some(custom) = explicit_file {
        return expand_if_tilde(custom);
    }
    if let Some(env_cfg) = non_blank_config_env() {
        return expand_if_tilde(Path::new(&env_cfg));
    }
    let sys_cfg = Path::new(CONFIG_FILE);
    let local_cfg = Path::new(LOCAL_CONFIG_FILE);
    let sys_presence = probe_path_presence(sys_cfg);
    if is_installed_context()
        || sys_presence == PathPresence::Present
        || (sys_presence == PathPresence::Restricted && !local_cfg.exists())
    {
        return sys_cfg.to_path_buf();
    }
    local_cfg.to_path_buf()
}

// =============================================================================
/// Expands leading `~` / `~user` prefixes when resolvable against `passwd`.
fn expand_if_tilde(path: &Path) -> PathBuf {
    match path.to_str() {
        Some(s) if s.starts_with('~') => expand_tilde(s).unwrap_or_else(|_| path.to_path_buf()),
        _ => path.to_path_buf(),
    }
}

// =============================================================================
/// Returns `true` when `path` targets `/etc/` (including relative paths resolved via `cwd`).
#[must_use]
pub fn is_system_etc_path(path: &Path) -> bool {
    if path == Path::new("/etc") || path.starts_with("/etc/") || path.starts_with(CONFIG_DIR) {
        return true;
    }
    for ancestor in path.ancestors().skip(1) {
        let probe = if ancestor.as_os_str().is_empty() {
            Path::new(".")
        } else {
            ancestor
        };
        if let Ok(abs) = probe.canonicalize() {
            return abs == Path::new("/etc") || abs.starts_with("/etc/");
        }
    }
    false
}

// =============================================================================
/// Returns `true` when running from `/usr/local/bin/cowhome`.
#[must_use]
pub(crate) fn is_installed_context() -> bool {
    std::env::current_exe()
        .map(|exe| exe == Path::new(BINARY_PATH))
        .unwrap_or(false)
}

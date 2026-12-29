//! Async Open-Meteo outdoor climate client (`WeatherService`).
//!
//! Periodically fetches current weather conditions, 2-hour hourly preview slots, and
//! 5-day forecasts from `api.open-meteo.com/v1/forecast` with exponential retry backoff,
//! enriches observations with `WMO-No. 8` Magnus dew point and absolute humidity, updates
//! the Digital Twin (`StateRegistry`), and persists `WEATHER_01` in SQLite.

use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use chrono_tz::Tz;
use reqwest::Client;
use tokio::sync::watch;

use super::{is_stop_signaled, run_until_shutdown, sleep_interruptible, wait_or_stop};
use crate::core::config::WeatherConfig;
use crate::core::constants::service_defaults::{
    DEFAULT_MAX_RETRIES, WORKER_MIN_SLEEP_SECS, WORKER_STARTUP_DELAY_SECS,
};
use crate::core::domain_constants::{
    automation::weather_defaults::{
        BASE_URL, CURRENT_VARS, DAILY_VARS, HOURLY_VARS, REQUEST_TIMEOUT_SECS, TIMEZONE,
        TIMEZONE_AUTO, UPDATE_INTERVAL_SECS, WEATHER_MAX_STALE_SECS,
    },
    hardware::special_devices::WEATHER_AIN,
};
use crate::core::error::{AppError, AppResult};
use crate::core::logger::Logger;
use crate::core::time_util::{now_epoch_f64, resolve_home_tz};
use crate::core::validation::sanitize_log_uri;
use crate::db::Database;
use crate::models::registry::StateRegistry;
use crate::models::weather::{CurrentWeather, OpenMeteoResponse, WeatherSnapshot};

// =============================================================================
/// Async Open-Meteo weather service shared via `Arc<WeatherService>`.
#[derive(Debug)]
pub struct WeatherService {
    /// Pooled `rustls` HTTP client.
    http: Client,
    /// Hot-reloadable `[weather]` configuration.
    config: RwLock<WeatherConfig>,
    /// Latest cached [`WeatherSnapshot`].
    snapshot: RwLock<WeatherSnapshot>,
    /// Optional SQLite handle for `WEATHER_01` history persistence.
    db: Option<Database>,
    /// Optional Digital Twin registry updated after each successful fetch.
    registry: Option<Arc<StateRegistry>>,
    /// Application logger.
    logger: Logger,
}

impl WeatherService {
    /// Creates a new [`WeatherService`] initialized from `config`.
    ///
    /// # Errors
    /// Returns [`AppError::Service`] if building the `rustls` HTTP client fails.
    pub fn new(
        config: WeatherConfig,
        db: Option<Database>,
        registry: Option<Arc<StateRegistry>>,
        logger: Logger,
    ) -> AppResult<Self> {
        let http = Client::builder()
            .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECS))
            .build()
            .map_err(|e| AppError::Service(format!("Failed building Weather HTTP client: {e}")))?;
        let init_tz = initial_timezone_name(&config.timezone, &logger);
        let mut snap = WeatherSnapshot {
            status: String::from("unknown"),
            timezone: init_tz,
            last_update: None,
            current: None,
            hourly: Vec::new(),
            daily: Vec::new(),
        };
        if let Some(ref database) = db {
            rehydrate_fresh_weather_from_db(database, &mut snap, now_epoch_f64());
        }
        if snap.current.is_some()
            && let Some(ref reg) = registry
        {
            reg.set_weather(Some(snap.clone()));
        }
        Ok(Self {
            http,
            config: RwLock::new(config),
            snapshot: RwLock::new(snap),
            db,
            registry,
            logger,
        })
    }

    /// Applies updated `[weather]` settings on `SIGHUP` reload.
    pub fn reconfigure(&self, new_cfg: WeatherConfig) {
        let resolved_tz = initial_timezone_name(&new_cfg.timezone, &self.logger);
        if let Ok(mut cfg) = self.config.write() {
            *cfg = new_cfg;
        }
        if let Ok(mut snap) = self.snapshot.write() {
            snap.timezone = resolved_tz;
        }
    }

    /// Returns a cloned copy of the latest [`WeatherSnapshot`], pruning stale (`> 3 h`) data.
    #[must_use]
    pub fn get_snapshot(&self) -> WeatherSnapshot {
        let mut snap = self.snapshot.read().map(|g| g.clone()).unwrap_or_default();
        if !snap.is_fresh(now_epoch_f64()) {
            if snap.status == "online" {
                snap.status = String::from("stale");
            }
            snap.current = None;
            snap.hourly.clear();
            snap.daily.clear();
        }
        snap
    }

    /// Returns a cloned copy of the latest fresh [`CurrentWeather`] (`<= 3 h`), or `None` if stale.
    #[must_use]
    pub fn get_current_weather(&self) -> Option<CurrentWeather> {
        let now_ts = now_epoch_f64();
        self.snapshot
            .read()
            .ok()
            .filter(|g| g.is_fresh(now_ts))
            .and_then(|g| g.current.clone())
    }

    /// Returns the operational status token (`"online"`, `"loading"`, `"error"`, `"unknown"`).
    #[must_use]
    pub fn get_status(&self) -> String {
        self.snapshot
            .read()
            .map(|g| g.status.clone())
            .unwrap_or_else(|_| String::from("unknown"))
    }

    /// Returns the resolved home IANA timezone name (`"Europe/Berlin"`).
    #[must_use]
    pub fn get_timezone_name(&self) -> String {
        self.snapshot
            .read()
            .map(|g| g.timezone.clone())
            .unwrap_or_else(|_| TIMEZONE.to_owned())
    }

    /// Resolves the home [`Tz`] instance for wall-clock schedule evaluation.
    #[must_use]
    pub fn get_tz(&self) -> Tz {
        let name = self.get_timezone_name();
        resolve_home_tz(Some(&name))
    }

    /// Runs the periodic background Open-Meteo fetch loop until `shutdown_rx` signals `true`.
    pub async fn run_loop(self: Arc<Self>, mut shutdown_rx: watch::Receiver<bool>) {
        self.set_status("loading");
        self.logger.info("WeatherService started");
        let startup = Duration::from_secs(WORKER_STARTUP_DELAY_SECS);
        if !wait_or_stop(&mut shutdown_rx, startup).await {
            self.run_fetch_cycles(&mut shutdown_rx).await;
        }
        self.logger.info("WeatherService stopped");
    }

    /// Executes periodic Open-Meteo fetch iterations until shutdown is requested.
    async fn run_fetch_cycles(&self, shutdown_rx: &mut watch::Receiver<bool>) {
        loop {
            if is_stop_signaled(Some(shutdown_rx)) {
                break;
            }
            let started = Instant::now();
            match self.fetch_once_interruptible(Some(shutdown_rx)).await {
                Ok(_) => {}
                Err(AppError::Cancelled) => break,
                Err(_) if is_stop_signaled(Some(shutdown_rx)) => break,
                Err(err) => {
                    self.set_status("error");
                    self.logger.error(&format!(
                        "Weather fetch error: {}",
                        sanitize_log_uri(&err.to_string())
                    ));
                }
            }
            let interval = self
                .config
                .read()
                .map_or(UPDATE_INTERVAL_SECS, |c| c.update_interval);
            let sleep_secs = interval
                .saturating_sub(started.elapsed().as_secs())
                .max(WORKER_MIN_SLEEP_SECS);
            if wait_or_stop(shutdown_rx, Duration::from_secs(sleep_secs)).await {
                break;
            }
        }
    }

    /// Fetches Open-Meteo once (with exponential retry backoff), updates caches, and persists `WEATHER_01`.
    ///
    /// # Errors
    /// Returns [`AppError::Cancelled`] on shutdown or [`AppError::Service`] on HTTP/JSON failure.
    pub async fn fetch_once(&self) -> AppResult<WeatherSnapshot> {
        self.fetch_once_interruptible(None).await
    }

    /// Fetches Open-Meteo once with optional `shutdown_rx` to abort retry sleeps immediately.
    ///
    /// # Errors
    /// Returns [`AppError::Cancelled`] on shutdown or [`AppError::Service`] on HTTP/JSON failure.
    async fn fetch_once_interruptible(
        &self,
        shutdown_rx: Option<&mut watch::Receiver<bool>>,
    ) -> AppResult<WeatherSnapshot> {
        let cfg = self
            .config
            .read()
            .map(|g| g.clone())
            .map_err(|_| AppError::Service("Weather config lock poisoned".into()))?;
        let url = build_open_meteo_url(&cfg);
        let raw = self.get_with_retries(&url, shutdown_rx).await?;
        let now_ts = now_epoch_f64();
        let next_tz = self.resolve_effective_tz(&cfg.timezone, raw.timezone.as_deref());
        let tz_obj = resolve_home_tz(Some(&next_tz));
        let (current, hourly, daily) = raw.into_snapshot_parts(tz_obj);
        let snap = WeatherSnapshot {
            status: String::from("online"),
            timezone: next_tz.clone(),
            last_update: Some(now_ts),
            current,
            hourly,
            daily,
        };
        self.commit_weather_snapshot(&snap, &next_tz, now_ts).await;
        Ok(snap)
    }

    /// Updates RAM caches (`WeatherService`, `StateRegistry`) and persists `WEATHER_01` in SQLite.
    async fn commit_weather_snapshot(&self, snap: &WeatherSnapshot, next_tz: &str, now_ts: f64) {
        if let Ok(mut guard) = self.snapshot.write() {
            *guard = snap.clone();
        }
        if let Some(ref reg) = self.registry {
            reg.set_weather(Some(snap.clone()));
        }
        if let Some(ref db) = self.db {
            db.set_default_timezone(next_tz);
            if let Some(hist_val) = snap.to_history_json()
                && let Err(err) = db
                    .run_blocking(move |d| d.persist_weather_history(&hist_val, Some(now_ts)))
                    .await
            {
                self.logger
                    .error(&format!("Failed to persist weather history: {err}"));
            }
        }
        self.logger.debug("Weather data updated successfully");
    }

    /// Performs a `GET` request with up to `DEFAULT_MAX_RETRIES` exponential backoff retries.
    ///
    /// # Errors
    /// Returns [`AppError::Cancelled`] on shutdown or [`AppError::Service`] if all attempts fail.
    async fn get_with_retries(
        &self,
        url: &str,
        mut shutdown_rx: Option<&mut watch::Receiver<bool>>,
    ) -> AppResult<OpenMeteoResponse> {
        let mut last_err = String::from("uninitialized");
        for attempt in 0..=DEFAULT_MAX_RETRIES {
            if attempt > 0 {
                let delay = Duration::from_secs(1_u64 << (attempt - 1).min(4));
                if sleep_interruptible(shutdown_rx.as_deref_mut(), delay).await {
                    return Err(AppError::Cancelled);
                }
            }
            let fut = self.execute_get_attempt(url);
            let outcome = run_until_shutdown(shutdown_rx.as_deref_mut(), fut)
                .await
                .ok_or(AppError::Cancelled)?;
            match outcome {
                AttemptOutcome::Success(parsed) => return Ok(*parsed),
                AttemptOutcome::Fatal(msg) => return Err(weather_fetch_err(&msg)),
                AttemptOutcome::Retry { reason, wait_secs } => {
                    last_err = reason;
                    if let Some(s) = wait_secs.map(Duration::from_secs)
                        && sleep_interruptible(shutdown_rx.as_deref_mut(), s).await
                    {
                        return Err(AppError::Cancelled);
                    }
                }
            }
        }
        Err(weather_fetch_err(&last_err))
    }

    /// Executes one Open-Meteo HTTP `GET` and classifies retryable vs. terminal failures.
    async fn execute_get_attempt(&self, url: &str) -> AttemptOutcome {
        match self.http.get(url).send().await {
            Ok(resp) if resp.status().is_success() => {
                match resp.json::<OpenMeteoResponse>().await {
                    Ok(parsed) => AttemptOutcome::Success(Box::new(parsed)),
                    Err(e) => AttemptOutcome::Fatal(format!("JSON parse failed: {e}")),
                }
            }
            Ok(resp) => {
                let code = resp.status().as_u16();
                let reason = format!("HTTP {code}");
                if matches!(code, 429 | 500 | 502 | 503 | 504) {
                    let wait_secs = parse_retry_after_secs(&resp).map(|s| s.min(30));
                    AttemptOutcome::Retry { reason, wait_secs }
                } else {
                    AttemptOutcome::Fatal(reason)
                }
            }
            Err(err) => AttemptOutcome::Retry {
                reason: sanitize_log_uri(&err.to_string()),
                wait_secs: None,
            },
        }
    }

    /// Updates `snapshot.status` atomically and mirrors it onto `StateRegistry`.
    fn set_status(&self, status: &str) {
        let updated = if let Ok(mut guard) = self.snapshot.write() {
            guard.status = status.to_owned();
            Some(guard.clone())
        } else {
            None
        };
        if let (Some(snap), Some(reg)) = (updated, &self.registry) {
            reg.set_weather(Some(snap));
        }
    }

    /// Updates the home IANA timezone from Open-Meteo when `config.timezone` is `"auto"`.
    fn resolve_effective_tz(&self, configured_tz: &str, api_tz: Option<&str>) -> String {
        let cfg_trim = configured_tz.trim();
        let allow_auto = cfg_trim.is_empty()
            || cfg_trim.eq_ignore_ascii_case(TIMEZONE_AUTO)
            || cfg_trim.eq_ignore_ascii_case(TIMEZONE);
        if allow_auto
            && let Some(cand) = api_tz.map(str::trim).filter(|s| s.contains('/'))
            && cand.parse::<Tz>().is_ok()
        {
            return cand.to_owned();
        }
        self.get_timezone_name()
    }
}

// =============================================================================
/// Rehydrates `WEATHER_01` from SQLite into `snap` only when younger than [`WEATHER_MAX_STALE_SECS`].
fn rehydrate_fresh_weather_from_db(db: &Database, snap: &mut WeatherSnapshot, now_ts: f64) {
    let Some((map, ts)) = db
        .log_db_opt(
            "rehydrate_weather_snapshot",
            db.get_latest_state_snapshot(WEATHER_AIN),
        )
        .flatten()
    else {
        return;
    };
    if ts > now_ts + 300.0 || (now_ts - ts) > WEATHER_MAX_STALE_SECS {
        return;
    }
    if let Ok(mut cur) = serde_json::from_value::<CurrentWeather>(serde_json::Value::Object(map))
        && cur.temperature.is_some()
    {
        cur.enrich_psychrometrics();
        snap.status = String::from("online");
        snap.last_update = Some(ts);
        snap.current = Some(cur);
    }
}

// =============================================================================
/// Resolves initial configured timezone string with fallback to `Europe/Berlin`.
fn initial_timezone_name(raw_tz: &str, logger: &Logger) -> String {
    let trimmed = raw_tz.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case(TIMEZONE_AUTO) {
        return TIMEZONE.to_owned();
    }
    if trimmed.parse::<Tz>().is_ok() {
        trimmed.to_owned()
    } else {
        logger.warning(&format!(
            "Invalid configured timezone '{trimmed}', falling back to {TIMEZONE}"
        ));
        TIMEZONE.to_owned()
    }
}

// =============================================================================
/// Builds the Open-Meteo `/forecast` request URL for `cfg`.
fn build_open_meteo_url(cfg: &WeatherConfig) -> String {
    format!(
        "{BASE_URL}/forecast?latitude={}&longitude={}&current={CURRENT_VARS}\
         &hourly={HOURLY_VARS}&daily={DAILY_VARS}&timezone=auto&forecast_days={}",
        cfg.latitude, cfg.longitude, cfg.forecast_days
    )
}

// =============================================================================
/// Outcome classification for a single Open-Meteo HTTP `GET` attempt.
enum AttemptOutcome {
    /// Decoded Open-Meteo JSON payload.
    Success(Box<OpenMeteoResponse>),
    /// Transient HTTP/network error eligible for backoff (+ optional `Retry-After` seconds).
    Retry {
        reason: String,
        wait_secs: Option<u64>,
    },
    /// Non-retryable HTTP client or JSON schema error.
    Fatal(String),
}

// =============================================================================
/// Formats a standardized [`AppError::Service`] for Open-Meteo fetch failures.
fn weather_fetch_err(reason: &str) -> AppError {
    AppError::Service(format!("Failed to fetch weather data ({reason})"))
}

// =============================================================================
/// Extracts an integer `Retry-After` header duration in seconds, if present.
fn parse_retry_after_secs(resp: &reqwest::Response) -> Option<u64> {
    resp.headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
}

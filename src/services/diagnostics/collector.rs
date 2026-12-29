//! Universal Diagnostics Schema v1.0 5-block domain collector (`DiagnosticsService`).
//!
//! Assembles `meta`, `config_sanitized`, `health_checks`, `active_alerts`,
//! `domain_diagnostics` (Digital Twin, `decision_trace`, `time_series_analysis`),
//! `recent_errors`, and `recent_logs` for REST API and CLI consumers.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use chrono::Utc;
use serde_json::{Map, Value, json};

use super::alerts::{
    build_full_health_checks, collect_active_alerts, resolve_overall_health_status,
};
use super::series::{
    analyze_single_entity, load_offline_devices_from_db, resolve_target_identifiers,
    serialize_live_device,
};
use crate::core::config::AppConfig;
use crate::core::constants::{
    app_meta::{SOFTWARE_NAME, SYSLOG_IDENTIFIER, VERSION},
    diagnostics_defaults::{DEFAULT_LOG_LIMIT, MAX_LOG_LIMIT, SCHEMA_VERSION},
    service_defaults::CREATE_SERVICE,
};
use crate::core::diagnostics::{
    DiagnosticsQuery, collect_recent_logs, process_uptime_seconds, redact_sensitive_json,
    validate_diagnostics_range,
};
use crate::core::domain_constants::{
    automation::{
        automation_identifiers::SCOPE_GLOBAL,
        weather_defaults::{TIMEZONE, TIMEZONE_AUTO, WEATHER_MAX_STALE_SECS},
    },
    hardware::special_devices::WEATHER_AIN,
};
use crate::core::error::{AppError, AppResult};
use crate::core::heating_forecast::ForecastDayInput;
use crate::core::logger::Logger;
use crate::core::psychrometrics::{calculate_absolute_humidity, calculate_dew_point};
use crate::core::time_util::{
    current_os_timezone_abbr, now_epoch_f64, now_utc_iso8601, resolve_home_tz,
};
use crate::db::Database;
use crate::db::efficiency::AnalyticsContext;
use crate::models::registry::StateRegistry;
use crate::services::automation::RulesEngine;
use crate::services::rate_limiter::RateLimiter;
use crate::services::weather::WeatherService;

// =============================================================================
/// Domain-aware Universal Diagnostics Schema v1.0 collector for REST API & CLI.
#[derive(Debug, Clone)]
pub struct DiagnosticsService {
    /// Active application configuration.
    config: AppConfig,
    /// Optional active configuration file path used to resolve offline SQLite paths.
    config_path: Option<PathBuf>,
    /// Optional SQLite database handle.
    db: Option<Database>,
    /// Whether offline SQLite access was denied due to `0750`/`0640` permissions.
    offline_db_restricted: bool,
    /// Optional error message when opening an existing offline SQLite database failed.
    offline_db_error: Option<String>,
    /// Optional live in-memory Digital Twin registry.
    registry: Option<Arc<StateRegistry>>,
    /// Optional live `RulesEngine` instance.
    rules_engine: Option<Arc<RulesEngine>>,
    /// Optional live Open-Meteo `WeatherService`.
    weather_service: Option<Arc<WeatherService>>,
    /// Optional live sliding-window `RateLimiter`.
    rate_limiter: Option<Arc<RateLimiter>>,
    /// Application logger.
    logger: Logger,
}

impl DiagnosticsService {
    /// Creates a new [`DiagnosticsService`] wired to available runtime services.
    #[must_use]
    pub fn new(
        config: AppConfig,
        db: Option<Database>,
        registry: Option<Arc<StateRegistry>>,
        rules_engine: Option<Arc<RulesEngine>>,
        weather_service: Option<Arc<WeatherService>>,
        rate_limiter: Option<Arc<RateLimiter>>,
        logger: Logger,
    ) -> Self {
        Self {
            config,
            config_path: None,
            db,
            offline_db_restricted: false,
            offline_db_error: None,
            registry,
            rules_engine,
            weather_service,
            rate_limiter,
            logger,
        }
    }

    /// Attaches the resolved configuration file path for context-aware offline DB resolution.
    #[must_use]
    pub fn with_config_path(mut self, path: PathBuf) -> Self {
        self.config_path = Some(path);
        self
    }

    /// Records offline DB restriction (`0750`/`0640`) or open failure for `cowhome diagnostics`.
    #[must_use]
    pub fn with_offline_db_state(mut self, restricted: bool, error: Option<String>) -> Self {
        self.offline_db_restricted = restricted;
        self.offline_db_error = error;
        self
    }

    /// Collects the complete sanitized 5-block diagnostics report synchronously (CLI-safe).
    ///
    /// # Errors
    /// Returns [`AppError::Validation`] if `query.range` is not a supported range token.
    pub fn collect_report(&self, query: &DiagnosticsQuery) -> AppResult<Value> {
        let eff_range = validate_diagnostics_range(query.range.as_deref())?;
        let log_limit = query
            .limit
            .unwrap_or(DEFAULT_LOG_LIMIT)
            .clamp(1, MAX_LOG_LIMIT);
        let live_trace = self
            .rules_engine
            .as_ref()
            .map_or_else(|| json!({}), |e| e.get_last_evaluation_trace());
        let offline_db = (
            self.config_path.as_deref(),
            self.offline_db_restricted,
            self.offline_db_error.as_deref(),
        );
        let (ws, rl) = (
            self.weather_service.as_deref(),
            self.rate_limiter.as_deref(),
        );
        let health = build_full_health_checks(&self.config, offline_db, self.db.as_ref(), ws, rl);
        let dev_filter = query.device.as_deref();
        let mut domain = self.collect_domain_diagnostics(dev_filter, eff_range, live_trace);
        let alerts = collect_active_alerts(&health, &domain, ws.is_some());
        strip_internal_twin_alert_keys(&mut domain);
        Ok(
            self.assemble_sanitized_report(
                eff_range, dev_filter, log_limit, health, alerts, domain,
            ),
        )
    }

    /// Wraps collected diagnostics blocks into the redacted Universal Diagnostics Schema v1.0 root.
    fn assemble_sanitized_report(
        &self,
        eff_range: &str,
        device_filter: Option<&str>,
        log_limit: usize,
        health: Value,
        alerts: Vec<Value>,
        domain: Value,
    ) -> Value {
        let cfg_json = serde_json::to_value(&self.config).unwrap_or_else(|_| json!({}));
        let raw = json!({
            "schema_version": SCHEMA_VERSION,
            "status": resolve_overall_health_status(&health, &alerts),
            "meta": self.build_meta(eff_range, device_filter),
            "config_sanitized": redact_sensitive_json(&cfg_json),
            "health_checks": health, "active_alerts": alerts, "domain_diagnostics": domain,
            "recent_errors": collect_recent_logs(&self.logger, log_limit, true),
            "recent_logs": collect_recent_logs(&self.logger, log_limit, false),
        });
        redact_sensitive_json(&raw)
    }

    /// Collects the 5-block diagnostics report on `tokio`'s blocking pool for `axum` handlers.
    ///
    /// # Errors
    /// Returns [`AppError`] on invalid `query.range` or blocking task failure.
    pub async fn collect_report_async(&self, query: DiagnosticsQuery) -> AppResult<Value> {
        validate_diagnostics_range(query.range.as_deref())?;
        let svc = self.clone();
        tokio::task::spawn_blocking(move || svc.collect_report(&query))
            .await
            .map_err(|err| AppError::Service(format!("Diagnostics worker failed: {err}")))?
    }

    /// Builds Block 1 (`meta`) including home IANA timezone and `live_memory_attached`.
    fn build_meta(&self, range_key: &str, device_filter: Option<&str>) -> Value {
        let tz_name = self.resolve_home_tz_name();
        let home_tz = resolve_home_tz(Some(&tz_name));
        let now_local = Utc::now().with_timezone(&home_tz).to_rfc3339();

        json!({
            "software": SOFTWARE_NAME,
            "version": VERSION,
            "syslog_identifier": SYSLOG_IDENTIFIER,
            "generated_at_utc": now_utc_iso8601(),
            "generated_at_local": now_local,
            "timezone_iana": tz_name,
            "os_timezone": current_os_timezone_abbr(),
            "uptime_seconds": process_uptime_seconds(),
            "daemon_mode": CREATE_SERVICE && self.config.daemon.enabled,
            "live_memory_attached": self.registry.is_some(),
            "arch": std::env::consts::ARCH,
            "requested_range": range_key,
            "device_filter": device_filter,
        })
    }

    /// Assembles Block 4 (`domain_diagnostics`: `digital_twin`, `decision_trace`, `time_series_analysis`).
    fn collect_domain_diagnostics(
        &self,
        device_filter: Option<&str>,
        range_str: &str,
        live_trace: Value,
    ) -> Value {
        let tz_name = self.resolve_home_tz_name();
        let (daily_fc, live_out) = self.extract_forecast_and_outdoor();
        let twin = self.collect_digital_twin_snapshot(&daily_fc, live_out, &tz_name);
        let traces = self.collect_decision_traces(live_trace);
        let targets = resolve_target_identifiers(&twin, device_filter);

        let mut series_map = Map::with_capacity(targets.len());
        for id in targets {
            let entry = analyze_single_entity(
                &id,
                range_str,
                self.db.as_ref(),
                self.registry.as_deref(),
                &daily_fc,
                &tz_name,
                live_out,
            );
            series_map.insert(id, entry);
        }

        json!({
            "digital_twin": twin,
            "decision_trace": traces,
            "time_series_analysis": series_map,
        })
    }

    /// Collects Digital Twin state from live `StateRegistry` or offline SQLite fallback.
    fn collect_digital_twin_snapshot(
        &self,
        daily_fc: &[ForecastDayInput],
        live_out: Option<f64>,
        tz_name: &str,
    ) -> Value {
        let groups = self
            .db
            .as_ref()
            .and_then(|d| d.log_db_opt("get_all_software_groups", d.get_all_software_groups()))
            .unwrap_or_default();
        if let Some(ref reg) = self.registry {
            return self.build_live_twin_snapshot(reg, groups, daily_fc, live_out, tz_name);
        }
        self.build_offline_twin_snapshot(groups, daily_fc, live_out, tz_name)
    }

    /// Assembles Digital Twin snapshot from an attached live `StateRegistry`.
    fn build_live_twin_snapshot(
        &self,
        reg: &StateRegistry,
        groups: Vec<Value>,
        daily_fc: &[ForecastDayInput],
        live_out: Option<f64>,
        tz_name: &str,
    ) -> Value {
        let devices: Vec<Value> = reg
            .get_all_devices()
            .iter()
            .map(|d| serialize_live_device(d, reg, self.db.as_ref()))
            .collect();
        let live_targets = reg.get_live_thermostat_targets();
        let eff = reg.get_heating_efficiency().or_else(|| {
            let ctx = AnalyticsContext {
                since: None,
                range_str: None,
                daily_forecast: daily_fc,
                live_targets: Some(&live_targets),
                live_outdoor_temp: live_out,
            };
            self.db.as_ref()?.get_house_heating_efficiency(&ctx)
        });
        let energy = self.resolve_live_twin_energy(reg, tz_name);
        let weather = self
            .weather_service
            .as_deref()
            .and_then(WeatherService::get_current_weather);
        let climate = self
            .db
            .as_ref()
            .map(Database::get_building_insulation_config);
        json!({
            "source": "live_registry", "devices": devices, "software_groups": groups,
            "weather": weather, "house_heating_efficiency": eff,
            "house_energy_summary": energy, "building_climate": climate,
        })
    }

    /// Resolves settings-fresh house energy summary from `StateRegistry` or SQLite.
    fn resolve_live_twin_energy(
        &self,
        reg: &StateRegistry,
        tz_name: &str,
    ) -> Option<crate::core::energy_analytics::EnergySummary> {
        let live_sw = reg.get_live_switch_states();
        let cached_en = reg.get_energy_summary().filter(|s| {
            self.db
                .as_ref()
                .is_none_or(|d| d.is_cached_energy_summary_current(Some(s)))
        });
        cached_en.or_else(|| {
            let fresh = self
                .db
                .as_ref()
                .and_then(|d| d.get_house_energy_summary(Some(tz_name), None, Some(&live_sw)));
            if let Some(ref s) = fresh {
                reg.set_energy_summary(Some(s.clone()));
            }
            fresh
        })
    }

    /// Assembles Digital Twin snapshot offline from SQLite when the daemon is not attached.
    fn build_offline_twin_snapshot(
        &self,
        groups: Vec<Value>,
        daily_fc: &[ForecastDayInput],
        live_out: Option<f64>,
        tz_name: &str,
    ) -> Value {
        let db = self.db.as_ref();
        let devices = db.map_or_else(Vec::new, load_offline_devices_from_db);
        let ctx = AnalyticsContext {
            since: None,
            range_str: None,
            daily_forecast: daily_fc,
            live_targets: None,
            live_outdoor_temp: live_out,
        };
        let eff = db.and_then(|d| d.get_house_heating_efficiency(&ctx));
        let energy = db.and_then(|d| d.get_house_energy_summary(Some(tz_name), None, None));
        let now_ts = now_epoch_f64();
        let weather = db
            .and_then(|d| d.log_db_opt("offline_weather", d.get_latest_state_snapshot(WEATHER_AIN)))
            .flatten()
            .filter(|(_, ts)| *ts <= now_ts + 300.0 && (now_ts - *ts) <= WEATHER_MAX_STALE_SECS)
            .map(|(snap, _)| enrich_offline_weather(Value::Object(snap)));
        let climate = db.map(Database::get_building_insulation_config);
        json!({
            "source": "sqlite_fallback", "devices": devices, "software_groups": groups,
            "weather": weather, "house_heating_efficiency": eff,
            "house_energy_summary": energy, "building_climate": climate,
        })
    }

    /// Collects live `RulesEngine` trace plus persisted `global` & `device` rule configurations.
    fn collect_decision_traces(&self, live_trace: Value) -> Value {
        let global_rules = self
            .db
            .as_ref()
            .and_then(|d| {
                d.log_db_opt(
                    "get_all_automation_configs",
                    d.get_all_automation_configs(SCOPE_GLOBAL, SCOPE_GLOBAL),
                )
            })
            .unwrap_or_else(|| json!({}));
        let device_rules: HashMap<String, Value> = self
            .db
            .as_ref()
            .and_then(|d| {
                d.log_db_opt(
                    "get_all_device_scope_configs",
                    d.get_all_device_scope_configs(),
                )
            })
            .unwrap_or_default();

        json!({
            "live_engine_trace": live_trace,
            "configured_global_rules": global_rules,
            "configured_device_rules": device_rules,
        })
    }

    /// Resolves configured or Open-Meteo-inferred home IANA timezone name.
    fn resolve_home_tz_name(&self) -> String {
        if let Some(ref ws) = self.weather_service {
            let tz = ws.get_timezone_name();
            if !tz.is_empty() {
                return tz;
            }
        }
        let cfg_tz = self.config.weather.timezone.trim();
        if !cfg_tz.is_empty() && !cfg_tz.eq_ignore_ascii_case(TIMEZONE_AUTO) {
            return cfg_tz.to_owned();
        }
        TIMEZONE.to_owned()
    }

    /// Extracts `(daily_forecast, live_outdoor_temp)` from fresh `WeatherService` state.
    fn extract_forecast_and_outdoor(&self) -> (Vec<ForecastDayInput>, Option<f64>) {
        let Some(ref ws) = self.weather_service else {
            return (Vec::new(), None);
        };
        let snap = ws.get_snapshot();
        if !snap.is_fresh(crate::core::time_util::now_epoch_f64()) {
            return (Vec::new(), None);
        }
        let out_t = snap.current.as_ref().and_then(|c| c.temperature);
        (snap.to_forecast_inputs(), out_t)
    }
}

// =============================================================================
/// Strips transient `_*` internal alert-evaluation markers from `digital_twin.devices`.
fn strip_internal_twin_alert_keys(domain: &mut Value) {
    let Some(devs) = domain
        .pointer_mut("/digital_twin/devices")
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    for dev in devs {
        if let Some(obj) = dev.as_object_mut() {
            obj.remove("_frost_risk_active");
            obj.remove("_climate_alert_code");
        }
    }
}

// =============================================================================
/// Attaches `dew_point_c` and `abs_humidity_gm3` onto an offline `WEATHER_01` SQLite snapshot.
fn enrich_offline_weather(mut snap: Value) -> Value {
    if let Some(obj) = snap.as_object_mut() {
        let t_opt = obj.get("temperature").and_then(Value::as_f64);
        let rh_opt = obj.get("humidity").and_then(Value::as_f64);
        if let (Some(t), Some(rh)) = (t_opt, rh_opt.filter(|&r| r > 0.0)) {
            obj.entry(String::from("dew_point_c"))
                .or_insert_with(|| json!(calculate_dew_point(t, rh)));
            obj.entry(String::from("abs_humidity_gm3"))
                .or_insert_with(|| json!(calculate_absolute_humidity(t, rh)));
        }
    }
    snap
}

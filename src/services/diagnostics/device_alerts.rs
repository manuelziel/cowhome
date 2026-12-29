//! Per-device `ANSI/ISA-18.2` hardware, climate, window, frost, & `EnergyGuard` alerts.
//!
//! Separated from [`super::alerts`] so system health probes and per-device alert
//! builders each stay modular (`<= 450` lines per file, `<= 30` LOC per function).

use std::collections::HashSet;

use serde_json::{Map, Value, json};

use crate::core::constants::diagnostics_defaults::{
    ALERT_BATTERY_LOW, ALERT_DEVICE_ENERGY_CUTOFF, ALERT_DEVICE_ENERGY_EXCEEDED,
    ALERT_DEVICE_OFFLINE, ALERT_FRITZ_OFFSET_ACTIVE, ALERT_FROST_RISK_WARNING,
    ALERT_HIGH_HUMIDITY_WARNING, ALERT_MOLD_RISK_WARNING, ALERT_VALVE_ERROR_PREFIX,
    ALERT_WINDOW_OPEN_LONG,
};
use crate::core::domain_constants::{
    analytics::history_defaults::MAX_TELEMETRY_CONTINUITY_GAP_SECS,
    automation::{
        automation_defaults::{
            ENERGY_GUARD_STATUS_CUTOFF_ACTIVE, ENERGY_GUARD_STATUS_EXCEEDED,
            ENERGY_GUARD_STATUS_MANUAL_BYPASS, ENERGY_GUARD_STATUS_TREND_WARNING,
            FROST_RISK_TRIGGER_TEMP_C, WINDOW_OPEN_ALERT_MAX_OUTDOOR_C, WINDOW_OPEN_ALERT_MINUTES,
        },
        psychrometrics::{ADVICE_DO_NOT_VENTILATE, ADVICE_VENTILATE_NOW},
    },
    hardware::{
        device_types,
        fritz_api::{LOW_BATTERY_THRESHOLD, thermostat_error_description},
        special_devices::WEATHER_AIN,
    },
};
use crate::core::error::AppError;
use crate::core::psychrometrics::round_decimals;
use crate::core::time_util::{normalize_ain, now_epoch_f64};
use crate::db::Database;
use crate::services::automation::actuation::{RULE_TEMP_EPSILON, preheat_paused_reasons};

// =============================================================================
/// House-wide weather and `Summer Pause` context used when evaluating device alerts.
pub(super) struct DeviceAlertContext {
    /// Current outdoor temperature (`°C`) from `WEATHER_01`, if available.
    pub outdoor_temp_c: Option<f64>,
    /// Normalized thermostat AINs currently paused by `WeatherSmartHeating` (`Summer Pause`).
    pub summer_suppressed_ains: HashSet<String>,
}

impl DeviceAlertContext {
    /// Extracts outdoor temperature and `Summer Pause` AINs from `domain_diagnostics`.
    #[must_use]
    pub(super) fn from_domain(domain: &Value) -> Self {
        let outdoor_temp_c = domain
            .pointer("/digital_twin/weather/temperature")
            .and_then(Value::as_f64);
        let summer_suppressed_ains = domain
            .pointer("/decision_trace/live_engine_trace/summer_pause_suppressed_ains")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(normalize_ain)
                    .collect()
            })
            .unwrap_or_default();
        Self {
            outdoor_temp_c,
            summer_suppressed_ains,
        }
    }
}

// =============================================================================
/// Derives active hardware, climate, window, frost, & `EnergyGuard` alerts across `devices`.
#[must_use]
pub(super) fn build_device_alerts(devices: &[Value], ctx: &DeviceAlertContext) -> Vec<Value> {
    let mut alerts = Vec::new();
    for dev in devices {
        let ain = dev.get("ain").and_then(Value::as_str).unwrap_or("");
        if ain.is_empty() || ain == WEATHER_AIN {
            continue;
        }
        let name = dev
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(ain);
        append_reachability_and_battery_alerts(dev, ain, name, &mut alerts);
        append_thermostat_hardware_alerts(dev, ain, name, &mut alerts);
        append_window_and_frost_alerts(dev, ain, name, ctx, &mut alerts);
        append_climate_humidity_alerts(dev, ain, name, &mut alerts);
        append_switch_energy_alerts(dev, ain, name, &mut alerts);
    }
    alerts
}

// =============================================================================
/// Appends `device_offline` or `battery_low` (`battery_low || battery_level <= 20 %`) alerts.
fn append_reachability_and_battery_alerts(
    dev: &Value,
    ain: &str,
    name: &str,
    alerts: &mut Vec<Value>,
) {
    if dev.get("present").and_then(Value::as_bool) == Some(false) {
        alerts.push(json!({
            "severity": "warning", "category": "device", "code": ALERT_DEVICE_OFFLINE,
            "device": ain, "name": name,
            "message": format!("Device '{name}' ({ain}) is offline (not reachable via FRITZ!Box)"),
        }));
        return;
    }
    let low_flag = dev.get("battery_low").and_then(Value::as_bool) == Some(true);
    let bat = dev.get("battery_level").and_then(Value::as_i64);
    if low_flag || bat.is_some_and(|b| b <= i64::from(LOW_BATTERY_THRESHOLD)) {
        let sfx = bat.map_or_else(String::new, |b| format!(" ({b}%)"));
        alerts.push(json!({
            "severity": "warning", "category": "device", "code": ALERT_BATTERY_LOW,
            "device": ain, "name": name, "battery_level": bat,
            "message": format!("Device '{name}' ({ain}) reports low battery{sfx}; replace batteries soon"),
        }));
    }
}

// =============================================================================
/// Appends `valve_error_1..6` and `fritz_offset_active` alerts for thermostats onto `alerts`.
fn append_thermostat_hardware_alerts(dev: &Value, ain: &str, name: &str, alerts: &mut Vec<Value>) {
    let err_code = dev.get("error_code").and_then(Value::as_u64).unwrap_or(0);
    if err_code > 0 {
        alerts.push(build_valve_error_alert(dev, ain, name, err_code));
    }
    let dtype = dev.get("device_type").and_then(Value::as_str).unwrap_or("");
    let f_off = dev
        .get("fritz_temperature_offset")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    if matches!(
        dtype,
        device_types::THERMOSTAT | device_types::THERMOSTAT_GROUP
    ) && f_off.abs() >= RULE_TEMP_EPSILON
    {
        let msg = format!(
            "Thermostat '{name}' ({ain}) has an active FRITZ!Box hardware offset \
             ({f_off:+.1} °C); set FRITZ!Box offset to 0.0 °C to enable CowHome calibration"
        );
        alerts.push(json!({
            "severity": "warning", "category": "device", "code": ALERT_FRITZ_OFFSET_ACTIVE,
            "device": ain, "name": name, "fritz_temperature_offset": f_off, "message": msg,
        }));
    }
}

// =============================================================================
/// Appends `window_open_long` (`>= 30 min` in cool weather) and `frost_risk_warning` (`<= 10 °C`).
fn append_window_and_frost_alerts(
    dev: &Value,
    ain: &str,
    name: &str,
    ctx: &DeviceAlertContext,
    alerts: &mut Vec<Value>,
) {
    if dev.get("present").and_then(Value::as_bool) == Some(false) {
        return;
    }
    let dtype = dev.get("device_type").and_then(Value::as_str).unwrap_or("");
    append_long_open_window_if_needed(dev, ain, name, dtype, ctx, alerts);
    if !matches!(dtype, device_types::THERMOSTAT | device_types::SENSOR) {
        return;
    }
    let temp = dev
        .get("temperature_current")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let frost_active = match dev.get("_frost_risk_active").and_then(Value::as_bool) {
        Some(latched) => latched,
        None => temp > 0.0 && temp <= FROST_RISK_TRIGGER_TEMP_C,
    };
    if frost_active && temp > 0.0 {
        alerts.push(json!({
            "severity": "error", "category": "device", "code": ALERT_FROST_RISK_WARNING,
            "device": ain, "name": name, "temperature_current": temp,
            "message": format!(
                "Indoor temperature on '{name}' ({ain}) dropped to {temp:.1} °C (<= 10.0 °C frost-risk threshold); check heating system and close open windows"
            ),
        }));
    }
}

// =============================================================================
/// Emits `window_open_long` when a non-summer thermostat window stays open `>= 30 min` below `15 °C`.
fn append_long_open_window_if_needed(
    dev: &Value,
    ain: &str,
    name: &str,
    dtype: &str,
    ctx: &DeviceAlertContext,
    alerts: &mut Vec<Value>,
) {
    if dtype != device_types::THERMOSTAT
        || dev.get("window_open").and_then(Value::as_bool) != Some(true)
    {
        return;
    }
    let mins = dev
        .get("window_open_minutes")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let summer_paused = ctx.summer_suppressed_ains.contains(&normalize_ain(ain))
        || dev.get("preheat_paused_reason").and_then(Value::as_str)
            == Some(preheat_paused_reasons::SUMMER_PAUSE);
    let cool_outside = ctx
        .outdoor_temp_c
        .is_none_or(|t| t < WINDOW_OPEN_ALERT_MAX_OUTDOOR_C);
    if mins >= (WINDOW_OPEN_ALERT_MINUTES as f64) && !summer_paused && cool_outside {
        alerts.push(json!({
            "severity": "warning", "category": "device", "code": ALERT_WINDOW_OPEN_LONG,
            "device": ain, "name": name, "window_open_minutes": mins,
            "message": format!(
                "Window on '{name}' ({ain}) has been open for {mins:.0} min during cool weather; close window to prevent room overcooling"
            ),
        }));
    }
}

// =============================================================================
/// Appends mutually exclusive `mold_risk_warning` or `high_humidity_warning` alerts onto `alerts`.
fn append_climate_humidity_alerts(dev: &Value, ain: &str, name: &str, alerts: &mut Vec<Value>) {
    if dev.get("present").and_then(Value::as_bool) == Some(false) {
        return;
    }
    let Some(code) = dev.get("_climate_alert_code").and_then(Value::as_str) else {
        return;
    };
    if !matches!(code, ALERT_MOLD_RISK_WARNING | ALERT_HIGH_HUMIDITY_WARNING) {
        return;
    }
    let rh = dev.get("humidity").and_then(Value::as_f64);
    let wall = dev.get("wall_surface_humidity_pct").and_then(Value::as_f64);
    let dew = dev.get("dew_point_c").and_then(Value::as_f64);
    let advice = dev.get("ventilation_advice").and_then(Value::as_str);
    let delta = dev
        .get("humidity_delta_outdoor_gm3")
        .and_then(Value::as_f64);
    let msg = format_climate_alert_message(code, name, ain, rh, wall, dew, advice, delta);
    alerts.push(json!({
        "severity": "warning", "category": "device", "code": code,
        "device": ain, "name": name,
        "humidity": rh, "wall_surface_humidity_pct": wall, "dew_point_c": dew,
        "ventilation_advice": advice, "humidity_delta_outdoor_gm3": delta,
        "message": msg,
    }));
}

// =============================================================================
/// Formats an outdoor-aware `DIN 4108-2` cause-and-remedy message for `mold_risk_warning` / `high_humidity_warning`.
#[allow(clippy::too_many_arguments)]
fn format_climate_alert_message(
    code: &str,
    name: &str,
    ain: &str,
    rh: Option<f64>,
    wall_rh: Option<f64>,
    dew_c: Option<f64>,
    advice: Option<&str>,
    delta_gm3: Option<f64>,
) -> String {
    let remedy = match advice {
        Some(ADVICE_VENTILATE_NOW) => match delta_gm3 {
            Some(d) => format!("air out briefly now (outdoor air is {d:.1} g/m³ drier)"),
            None => String::from("air out briefly now"),
        },
        Some(ADVICE_DO_NOT_VENTILATE) => String::from(
            "keep windows closed (outdoor air is humid) and increase room heating or dehumidification",
        ),
        _ => String::from("ventilate briefly or increase room heating"),
    };
    if code == ALERT_MOLD_RISK_WARNING {
        let w = wall_rh.unwrap_or(80.0);
        format!(
            "Thermal-bridge surface humidity on '{name}' ({ain}) is {w:.1}% (>= 80% DIN 4108-2 mold limit); {remedy}"
        )
    } else {
        let r = rh.unwrap_or(60.0);
        let dew_sfx = dew_c.map_or_else(String::new, |d| format!(", dew point {d:.1} °C"));
        format!("Sustained indoor humidity on '{name}' ({ain}) is {r:.1}%{dew_sfx}; {remedy}")
    }
}

// =============================================================================
/// Appends `device_energy_cutoff` or `device_daily_kwh_exceeded` alerts for switches onto `alerts`.
fn append_switch_energy_alerts(dev: &Value, ain: &str, name: &str, alerts: &mut Vec<Value>) {
    let Some(st) = dev.get("energy_guard_status").and_then(Value::as_str) else {
        return;
    };
    let (code, msg) = match st {
        ENERGY_GUARD_STATUS_CUTOFF_ACTIVE => (
            ALERT_DEVICE_ENERGY_CUTOFF,
            format!(
                "Switch '{name}' ({ain}) turned off after reaching its daily EnergyGuard kWh limit"
            ),
        ),
        ENERGY_GUARD_STATUS_EXCEEDED | ENERGY_GUARD_STATUS_MANUAL_BYPASS => (
            ALERT_DEVICE_ENERGY_EXCEEDED,
            format!("Switch '{name}' ({ain}) exceeded its daily EnergyGuard kWh limit ({st})"),
        ),
        ENERGY_GUARD_STATUS_TREND_WARNING => (
            ALERT_DEVICE_ENERGY_EXCEEDED,
            format!(
                "Switch '{name}' ({ain}) shows a rising electricity trend above EnergyGuard tolerance"
            ),
        ),
        _ => return,
    };
    alerts.push(json!({
        "severity": "warning", "category": "device", "code": code,
        "device": ain, "name": name, "energy_guard_status": st, "message": msg,
    }));
}

// =============================================================================
/// Builds a structured `valve_error_<code>` alert entry for `dev`.
fn build_valve_error_alert(dev: &Value, ain: &str, name: &str, err_code: u64) -> Value {
    #[allow(clippy::cast_possible_truncation)]
    let desc = dev
        .get("error_description")
        .and_then(Value::as_str)
        .map_or_else(
            || thermostat_error_description(err_code as u8).to_owned(),
            str::to_owned,
        );
    json!({
        "severity": "error", "category": "device",
        "code": format!("{ALERT_VALVE_ERROR_PREFIX}{err_code}"),
        "device": ain, "name": name, "error_code": err_code, "error_description": desc,
        "message": format!("Thermostat '{name}' ({ain}) valve error {err_code}: {desc}"),
    })
}

// =============================================================================
/// Computes continuous `window_open == true` duration in minutes from recent SQLite snapshots.
#[must_use]
pub(super) fn query_sqlite_window_open_minutes(db: Option<&Database>, ain: &str) -> f64 {
    let Some(database) = db else {
        return 0.0;
    };
    let ent = match database.resolve_entity(ain) {
        Ok(e) => e,
        Err(AppError::NotFound(_)) => return 0.0,
        Err(e) => {
            let _ = database.log_db_opt::<()>("resolve_entity_window_open", Err(e));
            return 0.0;
        }
    };
    let now_ts = now_epoch_f64();
    let Some(rows) = database.log_db_opt(
        "query_sqlite_window_open_minutes",
        database.fetch_bounded_history_rows(ent.entity_id, now_ts - 86_400.0, now_ts),
    ) else {
        return 0.0;
    };
    compute_continuous_window_minutes(&rows, now_ts)
}

// =============================================================================
/// Computes continuous `window_open == true` minutes, resetting across offline/downtime gaps.
fn compute_continuous_window_minutes(rows: &[(f64, Map<String, Value>)], now_ts: f64) -> f64 {
    let mut open_since: Option<f64> = None;
    let mut prev_ts: Option<f64> = None;
    for (ts, map) in rows {
        if prev_ts.is_some_and(|p| (*ts - p) > MAX_TELEMETRY_CONTINUITY_GAP_SECS) {
            open_since = None;
        }
        prev_ts = Some(*ts);
        if map.get("present").and_then(Value::as_bool) == Some(false) {
            open_since = None;
            continue;
        }
        match map.get("window_open").and_then(Value::as_bool) {
            Some(true) => {
                open_since.get_or_insert(*ts);
            }
            Some(false) => open_since = None,
            None => {}
        }
    }
    if prev_ts.is_none_or(|last| (now_ts - last) > MAX_TELEMETRY_CONTINUITY_GAP_SECS) {
        return 0.0;
    }
    open_since.map_or(0.0, |since| {
        round_decimals(((now_ts - since) / 60.0).max(0.0), 1)
    })
}

//! Strongly typed `EnergyGuard` configuration & validation for smart switches and switch groups.
//!
//! Separated from [`super::automation`] so automation model definitions stay modular (`<= 500`
//! lines per file). Enforces `"notify_only"` as the fail-safe default action and validates
//! daily kWh and tolerance bounds before persistence.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::core::domain_constants::automation::{
    automation_defaults::{
        ENERGY_ACTION_NOTIFY_ONLY, ENERGY_ACTION_TURN_OFF, ENERGY_GUARD_DEFAULT_MAX_DAILY_KWH,
        ENERGY_GUARD_DEFAULT_TOLERANCE_PCT, ENERGY_GUARD_MAX_DAILY_KWH,
        ENERGY_GUARD_MAX_TOLERANCE_PCT, ENERGY_GUARD_MIN_MAX_DAILY_KWH,
        ENERGY_GUARD_MIN_TOLERANCE_PCT,
    },
    automation_identifiers::{ADAPTIVE_START, HEATING_SCHEDULE},
};
use crate::core::error::{AppError, AppResult};
use crate::core::psychrometrics::round_decimals;
use crate::core::time_util::normalize_client_timestamp;

// =============================================================================
/// Default daily energy cap (`2.0 kWh/day`) when omitted in JSON.
const fn default_max_daily_kwh() -> f64 {
    ENERGY_GUARD_DEFAULT_MAX_DAILY_KWH
}

/// Default warning/trend tolerance percentage (`20.0 %`) when omitted in JSON.
const fn default_tolerance_percent() -> f64 {
    ENERGY_GUARD_DEFAULT_TOLERANCE_PCT
}

/// Fail-safe default `action_on_limit` (`"notify_only"`) when omitted in JSON.
fn default_action_on_limit() -> String {
    ENERGY_ACTION_NOTIFY_ONLY.to_owned()
}

// =============================================================================
/// Configuration for `EnergyGuard` (per-switch or switch-group daily kWh & trend guard).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EnergyGuardConfig {
    /// Target switch AINs controlled by this scope (auto-bound on `device` & `group` scopes).
    #[serde(default)]
    pub affected_devices: Vec<String>,
    /// Daily energy limit (`kWh` since `00:00` local time; `0.0` = trend-only monitoring).
    #[serde(default = "default_max_daily_kwh")]
    pub max_daily_kwh: f64,
    /// 7-day rising trend threshold in percent for trend-only mode (`max_daily_kwh == 0.0`, `1.0..=200.0 %`).
    #[serde(default = "default_tolerance_percent")]
    pub tolerance_percent: f64,
    /// Action taken when `today_kwh >= max_daily_kwh` (`"notify_only"` or `"turn_off"`).
    #[serde(default = "default_action_on_limit")]
    pub action_on_limit: String,
}

impl Default for EnergyGuardConfig {
    /// Returns the fail-safe default `EnergyGuardConfig` (`2.0 kWh/day`, `20.0 %`, `notify_only`).
    fn default() -> Self {
        Self {
            affected_devices: Vec::new(),
            max_daily_kwh: ENERGY_GUARD_DEFAULT_MAX_DAILY_KWH,
            tolerance_percent: ENERGY_GUARD_DEFAULT_TOLERANCE_PCT,
            action_on_limit: ENERGY_ACTION_NOTIFY_ONLY.to_owned(),
        }
    }
}

impl EnergyGuardConfig {
    /// Parses, normalizes, and validates an `EnergyGuard` JSON configuration object.
    ///
    /// # Errors
    /// Returns [`AppError::Validation`] if `max_daily_kwh`, `tolerance_percent`, or
    /// `action_on_limit` is out of bounds or `"turn_off"` is paired with `max_daily_kwh <= 0.0`.
    pub fn from_validated_value(raw: &Value) -> AppResult<Self> {
        let mut cfg: Self = serde_json::from_value(raw.clone())
            .map_err(|e| AppError::Validation(format!("Invalid EnergyGuard config: {e}")))?;
        cfg.validate_and_normalize()?;
        Ok(cfg)
    }

    /// Validates bounds and normalizes string/float fields in place.
    ///
    /// # Errors
    /// Returns [`AppError::Validation`] on invalid numeric bounds or unknown action tokens.
    pub fn validate_and_normalize(&mut self) -> AppResult<()> {
        if !self.max_daily_kwh.is_finite()
            || !(ENERGY_GUARD_MIN_MAX_DAILY_KWH..=ENERGY_GUARD_MAX_DAILY_KWH)
                .contains(&self.max_daily_kwh)
        {
            return Err(AppError::Validation(format!(
                "max_daily_kwh must be between {ENERGY_GUARD_MIN_MAX_DAILY_KWH} and {ENERGY_GUARD_MAX_DAILY_KWH}"
            )));
        }
        if !self.tolerance_percent.is_finite()
            || !(ENERGY_GUARD_MIN_TOLERANCE_PCT..=ENERGY_GUARD_MAX_TOLERANCE_PCT)
                .contains(&self.tolerance_percent)
        {
            return Err(AppError::Validation(format!(
                "tolerance_percent must be between {ENERGY_GUARD_MIN_TOLERANCE_PCT} and {ENERGY_GUARD_MAX_TOLERANCE_PCT}"
            )));
        }
        self.max_daily_kwh = round_decimals(self.max_daily_kwh, 3);
        self.tolerance_percent = round_decimals(self.tolerance_percent, 1);
        self.action_on_limit = normalize_action_token(&self.action_on_limit)?;
        if self.action_on_limit == ENERGY_ACTION_TURN_OFF && self.max_daily_kwh <= 0.0 {
            return Err(AppError::Validation(
                "action_on_limit='turn_off' requires max_daily_kwh > 0.0".into(),
            ));
        }
        Ok(())
    }
}

/// Legacy alias keys stripped after canonicalizing an [`EnergyGuardConfig`] JSON map.
const ENERGY_GUARD_ALIAS_KEYS: &[&str] = &["daily_limit_kwh", "action", "turn_off_on_limit"];

// =============================================================================
/// Merges `incoming` onto `existing`, normalizes aliases, validates bounds, and writes canonical keys.
///
/// # Errors
/// Returns [`AppError::Validation`] if the merged configuration fails [`EnergyGuardConfig`] checks.
pub fn merge_and_validate_energy_guard_map(
    mut existing: Map<String, Value>,
    mut incoming: Map<String, Value>,
) -> AppResult<Map<String, Value>> {
    normalize_energy_guard_map(&mut existing);
    normalize_energy_guard_map(&mut incoming);
    existing.extend(incoming);
    for &alias in ENERGY_GUARD_ALIAS_KEYS {
        existing.remove(alias);
    }
    let validated = EnergyGuardConfig::from_validated_value(&Value::Object(existing.clone()))?;
    existing.insert(
        String::from("max_daily_kwh"),
        Value::from(validated.max_daily_kwh),
    );
    existing.insert(
        String::from("tolerance_percent"),
        Value::from(validated.tolerance_percent),
    );
    existing.insert(
        String::from("action_on_limit"),
        Value::String(validated.action_on_limit),
    );
    Ok(existing)
}

// =============================================================================
/// Normalizes `EnergyGuard` client alias fields (`daily_limit_kwh`, `action`, `turn_off_on_limit`).
pub fn normalize_energy_guard_map(map: &mut Map<String, Value>) {
    if !map.contains_key("max_daily_kwh")
        && let Some(val) = map.get("daily_limit_kwh").cloned()
    {
        map.insert(String::from("max_daily_kwh"), val);
    }
    if !map.contains_key("action_on_limit") {
        if let Some(val) = map.get("action").cloned() {
            map.insert(String::from("action_on_limit"), val);
        } else if let Some(turn_off) = map.get("turn_off_on_limit").and_then(Value::as_bool) {
            let tok = if turn_off {
                ENERGY_ACTION_TURN_OFF
            } else {
                ENERGY_ACTION_NOTIFY_ONLY
            };
            map.insert(
                String::from("action_on_limit"),
                Value::String(tok.to_owned()),
            );
        }
    }
}

// =============================================================================
/// Validates and normalizes `action_on_limit` (`"notify_only"` or `"turn_off"`).
///
/// # Errors
/// Returns [`AppError::Validation`] if `raw` is not one of the two supported action tokens.
fn normalize_action_token(raw: &str) -> AppResult<String> {
    let lower = raw.trim().to_ascii_lowercase();
    match lower.as_str() {
        "" | ENERGY_ACTION_NOTIFY_ONLY | "notify" | "alert_only" => {
            Ok(ENERGY_ACTION_NOTIFY_ONLY.to_owned())
        }
        ENERGY_ACTION_TURN_OFF | "cutoff" | "switch_off" => Ok(ENERGY_ACTION_TURN_OFF.to_owned()),
        other => Err(AppError::Validation(format!(
            "Invalid EnergyGuard action_on_limit '{other}' (expected '{ENERGY_ACTION_NOTIFY_ONLY}' or '{ENERGY_ACTION_TURN_OFF}')"
        ))),
    }
}

// =============================================================================
/// Parses a loose boolean JSON scalar (`bool`, `"true"`, `"1"`, `"yes"`, `"on"`, or non-zero number).
#[must_use]
pub fn parse_loose_automation_bool(val: &Value) -> bool {
    match val {
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|v| v != 0.0),
        Value::String(s) => matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "true" | "1" | "yes" | "on"
        ),
        _ => false,
    }
}

// =============================================================================
/// Extracts `is_active` / `enabled` / `active` from a batch automation feature JSON object.
#[must_use]
pub fn extract_active_flag(data: &Map<String, Value>) -> Option<bool> {
    for key in ["is_active", "enabled", "active"] {
        if let Some(val) = data.get(key).filter(|v| !v.is_null()) {
            return Some(parse_loose_automation_bool(val));
        }
    }
    None
}

// =============================================================================
/// Resolves per-feature `client_timestamp` / `timestamp` inside a batch automation entry.
///
/// # Errors
/// Returns [`AppError::Validation`] if an explicit timestamp field is malformed.
pub fn extract_feature_ts(data: &Map<String, Value>, fallback: f64) -> AppResult<f64> {
    if let Some(raw) = data
        .get("client_timestamp")
        .or_else(|| data.get("timestamp"))
        .filter(|v| !v.is_null())
    {
        return normalize_client_timestamp(Some(raw), None, None).map(|(ts, _)| ts);
    }
    Ok(fallback)
}

// =============================================================================
/// Orders batch updates so whichever `Pre-Heat` toggle actually changed runs last.
pub fn order_batch_features(items: &mut [(&'static str, &Map<String, Value>)], current: &Value) {
    let cur_on = current
        .get(ADAPTIVE_START)
        .and_then(|v| v.get("is_active"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let s_preheat = items
        .iter()
        .find(|&&(f, _)| f == HEATING_SCHEDULE)
        .and_then(|(_, d)| d.get("config")?.get("preheat_enabled"))
        .map(parse_loose_automation_bool);
    let a_act = items
        .iter()
        .find(|&&(f, _)| f == ADAPTIVE_START)
        .and_then(|(_, d)| extract_active_flag(d));
    let last_feat = if let (Some(sp), Some(aa)) = (s_preheat, a_act)
        && sp == cur_on
        && aa != cur_on
    {
        ADAPTIVE_START
    } else {
        HEATING_SCHEDULE
    };
    items.sort_by_key(|&(feat, _)| u8::from(feat == last_feat));
}

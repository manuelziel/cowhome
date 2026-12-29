//! `system_settings` key-value persistence & thermostat static calibration offsets.
//!
//! Provides LWW-protected zero-write upserts for bounded numeric system settings (tariffs,
//! base fees) and CowHome's authoritative thermostat calibration offsets (`-5.0..=+5.0 °C`).

use rusqlite::{OptionalExtension, params};
use serde_json::Value;

use super::Database;
use crate::core::building_physics::{
    BuildingInsulationConfig, classify_frsi_preset, preset_frsi_for_class,
    resolve_building_insulation_update,
};
use crate::core::domain_constants::{
    analytics::energy_defaults::{
        DEFAULT_ANNUAL_BUDGET_KWH, DEFAULT_BILLING_START_DATE, DEFAULT_BUDGET_TOLERANCE_PCT,
        MAX_ANNUAL_BUDGET_KWH, MAX_BUDGET_TOLERANCE_PCT, MIN_ANNUAL_BUDGET_KWH,
        MIN_BUDGET_TOLERANCE_PCT, SETTING_KEY_ANNUAL_BUDGET_KWH, SETTING_KEY_BILLING_START_DATE,
        SETTING_KEY_BUDGET_TOLERANCE_PCT,
    },
    automation::psychrometrics::{
        DIN_4108_FRSI, INSULATION_CLASS_CUSTOM, MAX_THERMAL_BRIDGE_FRSI, MIN_THERMAL_BRIDGE_FRSI,
        SETTING_KEY_BUILDING_INSULATION_CLASS, SETTING_KEY_THERMAL_BRIDGE_FRSI,
    },
    hardware::fritz_api::{
        DEFAULT_THERMOSTAT_OFFSET, HALF_DEGREE_FACTOR, MAX_THERMOSTAT_OFFSET,
        MIN_THERMOSTAT_OFFSET, OFFSET_SETTING_KEY_PREFIX,
    },
};
use crate::core::energy_budget::{EnergyBudgetConfig, validate_billing_start_date};
use crate::core::error::{AppError, AppResult};
use crate::core::psychrometrics::round_decimals;
use crate::core::time_util::{build_setting_lww_key, normalize_ain, now_epoch_f64};

/// Floating-point tolerance when verifying `0.5 °C` quantization steps.
const OFFSET_STEP_EPSILON: f64 = 1e-4;

// =============================================================================
/// Validation specification for bounded numeric values stored in `system_settings`.
#[derive(Debug, Clone, Copy)]
pub(super) struct NumericSettingSpec<'a> {
    /// Setting key in `system_settings`.
    pub key: &'a str,
    /// Fallback default when missing or out of bounds.
    pub default: f64,
    /// Inclusive lower bound.
    pub min_val: f64,
    /// Inclusive upper bound.
    pub max_val: f64,
    /// Decimal places for rounding.
    pub decimals: i32,
}

impl Database {
    /// Reads the persisted CowHome static calibration offset (`°C`) for thermostat `ain`.
    #[must_use]
    pub fn get_thermostat_offset(&self, ain: &str) -> f64 {
        let key = format!("{OFFSET_SETTING_KEY_PREFIX}{}", normalize_ain(ain));
        let raw = self.get_numeric_setting(
            &key,
            DEFAULT_THERMOSTAT_OFFSET,
            MIN_THERMOSTAT_OFFSET,
            MAX_THERMOSTAT_OFFSET,
            1,
        );
        (raw * HALF_DEGREE_FACTOR).round() / HALF_DEGREE_FACTOR
    }

    /// Validates and persists a thermostat calibration offset (`-5.0..=+5.0 °C`, `0.5 °C` steps).
    ///
    /// Returns `(authoritative_offset_c, was_applied)`.
    ///
    /// # Errors
    /// Returns [`AppError::Validation`] on invalid offset or [`AppError::Database`] on SQL error.
    pub fn set_thermostat_offset(
        &self,
        ain: &str,
        raw_offset: &Value,
        effective_ts: Option<f64>,
    ) -> AppResult<(f64, bool)> {
        let val = validate_thermostat_offset(raw_offset)?;
        let setting_key = format!("{OFFSET_SETTING_KEY_PREFIX}{}", normalize_ain(ain));
        let eff_ts = effective_ts.unwrap_or_else(now_epoch_f64);
        let lww_key = build_setting_lww_key(&setting_key);
        if self.is_lww_stale(std::slice::from_ref(&lww_key), eff_ts) {
            return Ok((self.get_thermostat_offset(ain), false));
        }
        let formatted = format!("{val:.1}");
        self.upsert_system_setting(&setting_key, &formatted, eff_ts)?;
        self.record_lww_mutation(&[lww_key], eff_ts);
        Ok((val, true))
    }

    /// Reads the configured annual house electricity budget (`kWh/year`, `0.0` = disabled).
    #[must_use]
    pub fn get_annual_budget_kwh(&self) -> f64 {
        self.get_numeric_setting(
            SETTING_KEY_ANNUAL_BUDGET_KWH,
            DEFAULT_ANNUAL_BUDGET_KWH,
            MIN_ANNUAL_BUDGET_KWH,
            MAX_ANNUAL_BUDGET_KWH,
            1,
        )
    }

    /// Validates (`0.0..=100_000.0 kWh/year`) and persists the annual house budget with LWW.
    ///
    /// # Errors
    /// Returns [`AppError::Validation`] or [`AppError::Database`].
    pub fn set_annual_budget_kwh(
        &self,
        raw_budget: &Value,
        effective_ts: Option<f64>,
    ) -> AppResult<(f64, bool)> {
        self.set_numeric_setting(
            NumericSettingSpec {
                key: SETTING_KEY_ANNUAL_BUDGET_KWH,
                default: DEFAULT_ANNUAL_BUDGET_KWH,
                min_val: MIN_ANNUAL_BUDGET_KWH,
                max_val: MAX_ANNUAL_BUDGET_KWH,
                decimals: 1,
            },
            raw_budget,
            effective_ts,
        )
    }

    /// Reads the configured billing-year start date (`"MM-DD"`, default `"01-01"`).
    #[must_use]
    pub fn get_billing_start_date(&self) -> String {
        let raw =
            self.get_string_setting(SETTING_KEY_BILLING_START_DATE, DEFAULT_BILLING_START_DATE);
        validate_billing_start_date(&raw).unwrap_or_else(|_| DEFAULT_BILLING_START_DATE.to_owned())
    }

    /// Validates (`MM-DD`) and persists the billing-year start date with LWW protection.
    ///
    /// # Errors
    /// Returns [`AppError::Validation`] or [`AppError::Database`].
    pub fn set_billing_start_date(
        &self,
        raw_date: &Value,
        effective_ts: Option<f64>,
    ) -> AppResult<(String, bool)> {
        let s = raw_date.as_str().ok_or_else(|| {
            AppError::Validation("billing_start_date must be a MM-DD string".into())
        })?;
        let normalized = validate_billing_start_date(s)?;
        self.set_string_setting(
            SETTING_KEY_BILLING_START_DATE,
            &normalized,
            DEFAULT_BILLING_START_DATE,
            effective_ts,
        )
    }

    /// Reads the configured house budget tolerance percentage (`1.0..=200.0 %`, default `20.0`).
    #[must_use]
    pub fn get_budget_tolerance_percent(&self) -> f64 {
        self.get_numeric_setting(
            SETTING_KEY_BUDGET_TOLERANCE_PCT,
            DEFAULT_BUDGET_TOLERANCE_PCT,
            MIN_BUDGET_TOLERANCE_PCT,
            MAX_BUDGET_TOLERANCE_PCT,
            1,
        )
    }

    /// Validates (`1.0..=200.0 %`) and persists the house budget tolerance with LWW protection.
    ///
    /// # Errors
    /// Returns [`AppError::Validation`] or [`AppError::Database`].
    pub fn set_budget_tolerance_percent(
        &self,
        raw_tol: &Value,
        effective_ts: Option<f64>,
    ) -> AppResult<(f64, bool)> {
        self.set_numeric_setting(
            NumericSettingSpec {
                key: SETTING_KEY_BUDGET_TOLERANCE_PCT,
                default: DEFAULT_BUDGET_TOLERANCE_PCT,
                min_val: MIN_BUDGET_TOLERANCE_PCT,
                max_val: MAX_BUDGET_TOLERANCE_PCT,
                decimals: 1,
            },
            raw_tol,
            effective_ts,
        )
    }

    /// Loads the combined [`EnergyBudgetConfig`] from `system_settings`.
    #[must_use]
    pub fn get_energy_budget_config(&self) -> EnergyBudgetConfig {
        EnergyBudgetConfig {
            annual_budget_kwh: self.get_annual_budget_kwh(),
            billing_start_date: self.get_billing_start_date(),
            budget_tolerance_percent: self.get_budget_tolerance_percent(),
        }
    }

    /// Reads the configured house-wide `DIN 4108-2` thermal-bridge factor (`0.40..=0.95`, default `0.70`).
    #[must_use]
    pub fn get_thermal_bridge_frsi(&self) -> f64 {
        self.get_numeric_setting(
            SETTING_KEY_THERMAL_BRIDGE_FRSI,
            DIN_4108_FRSI,
            MIN_THERMAL_BRIDGE_FRSI,
            MAX_THERMAL_BRIDGE_FRSI,
            2,
        )
    }

    /// Loads the combined [`BuildingInsulationConfig`] from `system_settings`.
    #[must_use]
    pub fn get_building_insulation_config(&self) -> BuildingInsulationConfig {
        let frsi = self.get_thermal_bridge_frsi();
        let raw_cls = self.get_string_setting(SETTING_KEY_BUILDING_INSULATION_CLASS, "");
        let cls = if raw_cls.eq_ignore_ascii_case(INSULATION_CLASS_CUSTOM) {
            INSULATION_CLASS_CUSTOM
        } else if let Some((canon, p_frsi)) = preset_frsi_for_class(&raw_cls)
            && (frsi - p_frsi).abs() < 1e-4
        {
            canon
        } else {
            classify_frsi_preset(frsi)
        };
        BuildingInsulationConfig {
            building_insulation_class: cls.to_owned(),
            thermal_bridge_frsi: frsi,
        }
    }

    /// Validates and persists `building_insulation_class` and `thermal_bridge_frsi` with LWW protection.
    ///
    /// # Errors
    /// Returns [`AppError::Validation`] on invalid class/bounds or [`AppError::Database`] on SQL error.
    pub fn set_building_insulation(
        &self,
        raw_class: Option<&Value>,
        raw_frsi: Option<&Value>,
        effective_ts: Option<f64>,
    ) -> AppResult<(BuildingInsulationConfig, bool)> {
        let current = self.get_building_insulation_config();
        let next = resolve_building_insulation_update(raw_class, raw_frsi, &current)?;
        let eff_ts = effective_ts.unwrap_or_else(now_epoch_f64);
        let lww_keys = [
            build_setting_lww_key(SETTING_KEY_BUILDING_INSULATION_CLASS),
            build_setting_lww_key(SETTING_KEY_THERMAL_BRIDGE_FRSI),
        ];
        if self.is_lww_stale(&lww_keys, eff_ts) {
            return Ok((current, false));
        }
        self.upsert_system_setting(
            SETTING_KEY_BUILDING_INSULATION_CLASS,
            &next.building_insulation_class,
            eff_ts,
        )?;
        self.upsert_system_setting(
            SETTING_KEY_THERMAL_BRIDGE_FRSI,
            &format!("{:.2}", next.thermal_bridge_frsi),
            eff_ts,
        )?;
        self.record_lww_mutation(&lww_keys, eff_ts);
        Ok((next, true))
    }

    /// Reads and bounds-checks a floating-point setting from `system_settings`.
    #[must_use]
    pub(super) fn get_numeric_setting(
        &self,
        key: &str,
        default: f64,
        min_val: f64,
        max_val: f64,
        decimals: i32,
    ) -> f64 {
        let fetched = self.log_db_opt(
            "get_numeric_setting",
            self.with_conn(|conn| {
                conn.query_row(
                    "SELECT setting_value FROM system_settings WHERE setting_key = ? LIMIT 1",
                    params![key],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .map_err(AppError::from)
            }),
        );
        if let Some(Some(text)) = fetched
            && let Ok(val) = text.trim().parse::<f64>()
            && val.is_finite()
            && (min_val..=max_val).contains(&val)
        {
            return round_decimals(val, decimals);
        }
        default
    }

    /// Validates and persists a bounded numeric `system_settings` entry with LWW protection.
    ///
    /// # Errors
    /// Returns [`AppError::Validation`] on invalid input or [`AppError::Database`] on SQL error.
    pub(super) fn set_numeric_setting(
        &self,
        spec: NumericSettingSpec<'_>,
        raw_val: &Value,
        effective_ts: Option<f64>,
    ) -> AppResult<(f64, bool)> {
        let parsed = parse_strict_f64(raw_val, spec.key)?;
        let val = round_decimals(parsed, spec.decimals);
        if !(spec.min_val..=spec.max_val).contains(&val) {
            return Err(AppError::Validation(format!(
                "{} must be between {} and {}",
                spec.key, spec.min_val, spec.max_val
            )));
        }
        let eff_ts = effective_ts.unwrap_or_else(now_epoch_f64);
        let lww_key = build_setting_lww_key(spec.key);
        if self.is_lww_stale(std::slice::from_ref(&lww_key), eff_ts) {
            let cur = self.get_numeric_setting(
                spec.key,
                spec.default,
                spec.min_val,
                spec.max_val,
                spec.decimals,
            );
            return Ok((cur, false));
        }
        self.upsert_system_setting(spec.key, &val.to_string(), eff_ts)?;
        self.record_lww_mutation(&[lww_key], eff_ts);
        Ok((val, true))
    }

    /// Reads a string setting from `system_settings`, returning `default` when missing.
    #[must_use]
    pub(super) fn get_string_setting(&self, key: &str, default: &str) -> String {
        let fetched = self.log_db_opt(
            "get_string_setting",
            self.with_conn(|conn| {
                conn.query_row(
                    "SELECT setting_value FROM system_settings WHERE setting_key = ? LIMIT 1",
                    params![key],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .map_err(AppError::from)
            }),
        );
        if let Some(Some(text)) = fetched {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
        default.to_owned()
    }

    /// Persists a pre-validated string `system_settings` entry with LWW protection.
    ///
    /// # Errors
    /// Returns [`AppError::Database`] if upserting `system_settings` fails.
    pub(super) fn set_string_setting(
        &self,
        key: &str,
        normalized: &str,
        default: &str,
        effective_ts: Option<f64>,
    ) -> AppResult<(String, bool)> {
        let eff_ts = effective_ts.unwrap_or_else(now_epoch_f64);
        let lww_key = build_setting_lww_key(key);
        if self.is_lww_stale(std::slice::from_ref(&lww_key), eff_ts) {
            return Ok((self.get_string_setting(key, default), false));
        }
        self.upsert_system_setting(key, normalized, eff_ts)?;
        self.record_lww_mutation(&[lww_key], eff_ts);
        Ok((normalized.to_owned(), true))
    }

    /// Performs a zero-write upsert into `system_settings` only when `setting_value` changes.
    ///
    /// # Errors
    /// Returns [`AppError::Database`] if upserting `system_settings` fails.
    fn upsert_system_setting(&self, key: &str, value: &str, eff_ts: f64) -> AppResult<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO system_settings (setting_key, setting_value, updated_at)
                 VALUES (?, ?, datetime(?, 'unixepoch', 'subsec'))
                 ON CONFLICT(setting_key) DO UPDATE
                 SET setting_value = excluded.setting_value, updated_at = excluded.updated_at
                 WHERE system_settings.setting_value IS NOT excluded.setting_value",
                params![key, value, eff_ts],
            )?;
            Ok(())
        })
    }
}

// =============================================================================
/// Parses a JSON scalar into `f64`, explicitly rejecting booleans and `null`.
///
/// # Errors
/// Returns [`AppError::Validation`] if `raw` is not a finite numeric scalar.
fn parse_strict_f64(raw: &Value, field_name: &str) -> AppResult<f64> {
    let val = match raw {
        Value::Number(num) => num
            .as_f64()
            .ok_or_else(|| AppError::Validation(format!("{field_name} must be a valid number")))?,
        Value::String(s) => s
            .trim()
            .parse::<f64>()
            .map_err(|_| AppError::Validation(format!("{field_name} must be a valid number")))?,
        _ => {
            return Err(AppError::Validation(format!(
                "{field_name} must be a number"
            )));
        }
    };
    if !val.is_finite() {
        return Err(AppError::Validation(format!(
            "{field_name} must be a finite number"
        )));
    }
    Ok(val)
}

// =============================================================================
/// Validates that a thermostat offset lies in `[-5.0, +5.0] °C` in `0.5 °C` steps.
///
/// # Errors
/// Returns [`AppError::Validation`] if `raw` is out of range or not a `0.5 °C` increment.
fn validate_thermostat_offset(raw: &Value) -> AppResult<f64> {
    let val = parse_strict_f64(raw, "offset")?;
    if !(MIN_THERMOSTAT_OFFSET..=MAX_THERMOSTAT_OFFSET).contains(&val) {
        return Err(AppError::Validation(format!(
            "offset must be between {MIN_THERMOSTAT_OFFSET} and {MAX_THERMOSTAT_OFFSET} °C"
        )));
    }
    let rounded = (val * HALF_DEGREE_FACTOR).round() / HALF_DEGREE_FACTOR;
    if (val - rounded).abs() > OFFSET_STEP_EPSILON {
        return Err(AppError::Validation(
            "offset must be in 0.5 °C increments".into(),
        ));
    }
    Ok(rounded)
}

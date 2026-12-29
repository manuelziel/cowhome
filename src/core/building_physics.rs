//! Configurable `DIN 4108-2` building insulation presets and $f_{\text{Rsi}}$ validation.
//!
//! Maps user-friendly building insulation classes (`uninsulated_old`, `partially_insulated`,
//! `standard_din`, `modern_insulated`, `custom`) to bounded thermal-bridge temperature factors
//! ($f_{\text{Rsi}} \in [0.40, 0.95]$) and validates optional per-room `HumidityControl` overrides.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::core::domain_constants::automation::{
    automation_identifiers::HUMIDITY_LEGACY_KEYS,
    psychrometrics::{
        DIN_4108_FRSI, FRSI_MODERN_INSULATED, FRSI_PARTIALLY_INSULATED, FRSI_STANDARD_DIN,
        FRSI_UNINSULATED_OLD, INSULATION_CLASS_CUSTOM, INSULATION_CLASS_MODERN_INSULATED,
        INSULATION_CLASS_PARTIALLY_INSULATED, INSULATION_CLASS_STANDARD_DIN,
        INSULATION_CLASS_UNINSULATED_OLD, MAX_THERMAL_BRIDGE_FRSI, MIN_THERMAL_BRIDGE_FRSI,
        SETTING_KEY_THERMAL_BRIDGE_FRSI,
    },
};
use crate::core::error::{AppError, AppResult};
use crate::core::psychrometrics::round_decimals;

/// Tolerance used when matching a persisted `f_Rsi` float against named preset values.
const FRSI_MATCH_EPSILON: f64 = 1e-4;

// =============================================================================
/// House-wide `DIN 4108-2` building insulation class and thermal-bridge factor (`f_Rsi`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BuildingInsulationConfig {
    /// Named building insulation preset (`uninsulated_old`..`modern_insulated` or `custom`).
    pub building_insulation_class: String,
    /// Effective `DIN 4108-2` thermal-bridge temperature factor (`0.40..=0.95`, default `0.70`).
    pub thermal_bridge_frsi: f64,
}

impl Default for BuildingInsulationConfig {
    /// Returns the `DIN 4108-2` minimum-insulation default (`standard_din`, `0.70`).
    fn default() -> Self {
        Self {
            building_insulation_class: INSULATION_CLASS_STANDARD_DIN.to_owned(),
            thermal_bridge_frsi: DIN_4108_FRSI,
        }
    }
}

// =============================================================================
/// Resolves a named insulation preset string to `(canonical_name, reference_frsi)`.
#[must_use]
pub fn preset_frsi_for_class(raw: &str) -> Option<(&'static str, f64)> {
    match raw.trim().to_ascii_lowercase().as_str() {
        INSULATION_CLASS_UNINSULATED_OLD => {
            Some((INSULATION_CLASS_UNINSULATED_OLD, FRSI_UNINSULATED_OLD))
        }
        INSULATION_CLASS_PARTIALLY_INSULATED => Some((
            INSULATION_CLASS_PARTIALLY_INSULATED,
            FRSI_PARTIALLY_INSULATED,
        )),
        INSULATION_CLASS_STANDARD_DIN => Some((INSULATION_CLASS_STANDARD_DIN, FRSI_STANDARD_DIN)),
        INSULATION_CLASS_MODERN_INSULATED => {
            Some((INSULATION_CLASS_MODERN_INSULATED, FRSI_MODERN_INSULATED))
        }
        _ => None,
    }
}

// =============================================================================
/// Returns a concise human-readable label for a `building_insulation_class` token (`CLI`).
#[must_use]
pub fn format_insulation_class_label(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        INSULATION_CLASS_UNINSULATED_OLD => "Uninsulated old build",
        INSULATION_CLASS_PARTIALLY_INSULATED => "Partially insulated",
        INSULATION_CLASS_STANDARD_DIN => "Standard DIN 4108-2",
        INSULATION_CLASS_MODERN_INSULATED => "Modern insulated (GEG/KfW)",
        _ => "Custom",
    }
}

// =============================================================================
/// Classifies a validated `f_Rsi` value into its matching preset token or `"custom"`.
#[must_use]
pub fn classify_frsi_preset(frsi: f64) -> &'static str {
    if (frsi - FRSI_UNINSULATED_OLD).abs() < FRSI_MATCH_EPSILON {
        INSULATION_CLASS_UNINSULATED_OLD
    } else if (frsi - FRSI_PARTIALLY_INSULATED).abs() < FRSI_MATCH_EPSILON {
        INSULATION_CLASS_PARTIALLY_INSULATED
    } else if (frsi - FRSI_STANDARD_DIN).abs() < FRSI_MATCH_EPSILON {
        INSULATION_CLASS_STANDARD_DIN
    } else if (frsi - FRSI_MODERN_INSULATED).abs() < FRSI_MATCH_EPSILON {
        INSULATION_CLASS_MODERN_INSULATED
    } else {
        INSULATION_CLASS_CUSTOM
    }
}

// =============================================================================
/// Parses and bounds-checks a `DIN 4108-2` `thermal_bridge_frsi` value (`0.40..=0.95`).
///
/// # Errors
/// Returns [`AppError::Validation`] if `raw` is not a finite number inside `[0.40, 0.95]`.
pub fn validate_thermal_bridge_frsi(raw: &Value, field_name: &str) -> AppResult<f64> {
    let parsed = match raw {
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
    if !parsed.is_finite() {
        return Err(AppError::Validation(format!(
            "{field_name} must be a finite number"
        )));
    }
    let val = round_decimals(parsed, 2);
    if !(MIN_THERMAL_BRIDGE_FRSI..=MAX_THERMAL_BRIDGE_FRSI).contains(&val) {
        return Err(AppError::Validation(format!(
            "{field_name} must be between {MIN_THERMAL_BRIDGE_FRSI:.2} and {MAX_THERMAL_BRIDGE_FRSI:.2}"
        )));
    }
    Ok(val)
}

// =============================================================================
/// Validates a `building_insulation_class` JSON string token against known presets + `"custom"`.
///
/// # Errors
/// Returns [`AppError::Validation`] if `raw` is not a supported insulation class string.
fn parse_insulation_class_token(raw: &Value) -> AppResult<(&'static str, Option<f64>)> {
    let s = raw
        .as_str()
        .map(str::trim)
        .ok_or_else(|| AppError::Validation("building_insulation_class must be a string".into()))?;
    if s.eq_ignore_ascii_case(INSULATION_CLASS_CUSTOM) {
        return Ok((INSULATION_CLASS_CUSTOM, None));
    }
    preset_frsi_for_class(s)
        .map(|(canon, frsi)| (canon, Some(frsi)))
        .ok_or_else(|| {
            AppError::Validation(format!(
                "Invalid building_insulation_class '{s}' (expected one of: \
                 '{INSULATION_CLASS_UNINSULATED_OLD}', '{INSULATION_CLASS_PARTIALLY_INSULATED}', \
                 '{INSULATION_CLASS_STANDARD_DIN}', '{INSULATION_CLASS_MODERN_INSULATED}', \
                 '{INSULATION_CLASS_CUSTOM}')"
            ))
        })
}

// =============================================================================
/// Resolves partial or full `(building_insulation_class, thermal_bridge_frsi)` updates.
///
/// # Errors
/// Returns [`AppError::Validation`] if either supplied value fails token or bounds validation.
pub fn resolve_building_insulation_update(
    raw_class: Option<&Value>,
    raw_frsi: Option<&Value>,
    current: &BuildingInsulationConfig,
) -> AppResult<BuildingInsulationConfig> {
    let parsed_cls = raw_class.map(parse_insulation_class_token).transpose()?;
    let eff_raw_frsi = if parsed_cls.is_some() && raw_frsi.is_some_and(Value::is_null) {
        None
    } else {
        raw_frsi
    };
    let parsed_frsi = eff_raw_frsi
        .map(|v| validate_thermal_bridge_frsi(v, SETTING_KEY_THERMAL_BRIDGE_FRSI))
        .transpose()?;
    let (cls, frsi) = match (parsed_cls, parsed_frsi) {
        (Some((c, Some(p_frsi))), None) => (c, p_frsi),
        (Some((c, None)), None) => (c, current.thermal_bridge_frsi),
        (None, Some(v)) => (classify_frsi_preset(v), v),
        (Some((c, None)), Some(v)) => (c, v),
        (Some((c, Some(p_frsi))), Some(v)) => resolve_both_class_and_frsi(c, p_frsi, v, current),
        (None, None) => return Ok(current.clone()),
    };
    Ok(BuildingInsulationConfig {
        building_insulation_class: cls.to_owned(),
        thermal_bridge_frsi: frsi,
    })
}

// =============================================================================
/// Arbitrates full-object `PUT` payloads providing both a named preset class and numeric `f_Rsi`.
fn resolve_both_class_and_frsi(
    class_tok: &'static str,
    preset_frsi: f64,
    incoming_frsi: f64,
    current: &BuildingInsulationConfig,
) -> (&'static str, f64) {
    let matches_preset = (incoming_frsi - preset_frsi).abs() < FRSI_MATCH_EPSILON;
    let class_changed = class_tok != current.building_insulation_class;
    let frsi_unchanged = (incoming_frsi - current.thermal_bridge_frsi).abs() < FRSI_MATCH_EPSILON;
    if matches_preset || (class_changed && frsi_unchanged) {
        (class_tok, preset_frsi)
    } else {
        (classify_frsi_preset(incoming_frsi), incoming_frsi)
    }
}

// =============================================================================
/// Merges and validates `HumidityControl` config maps including optional per-scope `f_Rsi` overrides.
///
/// # Errors
/// Returns [`AppError::Validation`] if `thermal_bridge_frsi` is non-null and outside `[0.40, 0.95]`.
pub fn merge_and_validate_humidity_control_map(
    mut existing: Map<String, Value>,
    incoming: Map<String, Value>,
    clear_frsi_override: bool,
) -> AppResult<Map<String, Value>> {
    existing.extend(incoming);
    for &k in HUMIDITY_LEGACY_KEYS {
        existing.remove(k);
    }
    for alias in ["frsi", "f_rsi"] {
        existing.remove(alias);
    }
    if clear_frsi_override {
        existing.remove(SETTING_KEY_THERMAL_BRIDGE_FRSI);
        return Ok(existing);
    }
    if let Some(raw) = existing.get(SETTING_KEY_THERMAL_BRIDGE_FRSI).cloned() {
        if raw.is_null() {
            existing.remove(SETTING_KEY_THERMAL_BRIDGE_FRSI);
        } else {
            let val = validate_thermal_bridge_frsi(&raw, SETTING_KEY_THERMAL_BRIDGE_FRSI)?;
            existing.insert(SETTING_KEY_THERMAL_BRIDGE_FRSI.to_owned(), json!(val));
        }
    }
    Ok(existing)
}

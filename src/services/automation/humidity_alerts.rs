//! 20-minute debounced `DIN 4108-2` mold-risk & sustained room-humidity alert tracker.
//!
//! Evaluates mutually exclusive `mold_risk_warning` (Priority 1: `wall_surface_humidity_pct >= 80 %`,
//! hysteresis reset `<= 75 %`) and `high_humidity_warning` (Priority 2: `humidity > threshold`,
//! hysteresis reset `<= threshold - 4 %`) after `HUMIDITY_SUSTAIN_MINUTES` (`20 min`) across
//! active `HumidityControl` scopes (including `Alert-only` `max_temp_boost_c = 0.0 °C`).

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

use super::humidity_helpers::{ScopeClimate, is_window_or_draft_active};
use crate::core::constants::diagnostics_defaults::{
    ALERT_HIGH_HUMIDITY_WARNING, ALERT_MOLD_RISK_WARNING,
};
use crate::core::domain_constants::{
    analytics::history_defaults::{FLOAT_EPSILON, MAX_TELEMETRY_CONTINUITY_GAP_SECS},
    automation::{
        automation_defaults::{HUMIDITY_HYSTERESIS_PERCENT, HUMIDITY_SUSTAIN_MINUTES},
        psychrometrics::{WALL_RH_MOLD_LIMIT_PCT, WALL_RH_TARGET_MAX_PCT},
    },
};
use crate::core::error::AppError;
use crate::core::psychrometrics::{ClimateGradients, calculate_wall_surface_humidity};
use crate::core::time_util::normalize_ain;
use crate::db::Database;
use crate::models::automation::HumidityControlConfig;
use crate::models::device::DeviceState;
use crate::models::registry::StateRegistry;

// =============================================================================
/// Per-scope monotonic debounce & hysteresis tracker for `DIN 4108-2` climate alerts.
#[derive(Debug, Default)]
pub(super) struct HumidityAlertTracker {
    /// Monotonic start instant of continuous `wall_surface_humidity_pct >= 80 %` per scope key.
    mold_since: HashMap<String, Instant>,
    /// Monotonic start instant of continuous `humidity > humidity_threshold` per scope key.
    rh_since: HashMap<String, Instant>,
    /// Currently latched alert code (`mold_risk_warning` or `high_humidity_warning`) per scope key.
    latched_by_scope: HashMap<String, &'static str>,
    /// Normalized AINs holding an active climate alert in the current `RulesEngine` cycle.
    cycle_alert_ains: HashSet<String>,
    /// Normalized AINs holding an explicit room `f_Rsi` override in the current `RulesEngine` cycle.
    cycle_frsi_override_ains: HashSet<String>,
}

impl HumidityAlertTracker {
    /// Resets per-cycle active alert & room-`f_Rsi` override tracking before `RulesEngine` runs.
    pub(super) fn begin_cycle(&mut self) {
        self.cycle_alert_ains.clear();
        self.cycle_frsi_override_ains.clear();
    }

    /// Marks `config`'s actors & sensor as holding an active room `f_Rsi` override this cycle.
    pub(super) fn record_scope_frsi_overrides(&mut self, config: &HumidityControlConfig) {
        if config.thermal_bridge_frsi.is_none() {
            return;
        }
        for ain in &config.actor_ain {
            self.cycle_frsi_override_ains.insert(normalize_ain(ain));
        }
        if !config.sensor_ain.trim().is_empty() {
            self.cycle_frsi_override_ains
                .insert(normalize_ain(&config.sensor_ain));
        }
    }

    /// Evicts orphaned climate alerts & stale room-`f_Rsi` overrides from `registry`.
    pub(super) fn finish_cycle(&self, registry: &StateRegistry) {
        registry.retain_climate_alerts(&self.cycle_alert_ains);
        for dev in registry.get_all_devices() {
            if dev.active_thermal_bridge_frsi.is_some()
                && !self
                    .cycle_frsi_override_ains
                    .contains(&normalize_ain(&dev.ain))
            {
                registry.mutate_device(&dev.ain, |d| d.active_thermal_bridge_frsi = None);
            }
        }
    }

    /// Clears debounce timers, hysteresis latches, and registry flags for a disabled/lost scope.
    pub(super) fn clear_scope(
        &mut self,
        scope_key: &str,
        config: &HumidityControlConfig,
        registry: &StateRegistry,
    ) {
        self.mold_since.remove(scope_key);
        self.rh_since.remove(scope_key);
        self.latched_by_scope.remove(scope_key);
        for ain in &config.actor_ain {
            registry.set_device_climate_alert(ain, None);
        }
        if !config.sensor_ain.trim().is_empty() {
            registry.set_device_climate_alert(&config.sensor_ain, None);
        }
    }

    /// Evaluates mutually exclusive `mold_risk_warning` > `high_humidity_warning` for `scope_key`.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn evaluate_scope(
        &mut self,
        scope_key: &str,
        source_ain: &str,
        config: &HumidityControlConfig,
        registry: &StateRegistry,
        db: &Database,
        climate: ScopeClimate,
        gradients: &ClimateGradients,
        now_ts: f64,
        eff_frsi: f64,
    ) {
        let wall_rh = climate
            .2
            .map(|t_out| calculate_wall_surface_humidity(climate.0, climate.1, t_out, eff_frsi));
        let window_draft = is_window_or_draft_active(config, registry, gradients.min_delta_t_10m);
        let sustain_secs = (HUMIDITY_SUSTAIN_MINUTES as f64) * 60.0;
        let sql_mold_ok = if wall_rh.is_some_and(|w| w >= WALL_RH_MOLD_LIMIT_PCT - FLOAT_EPSILON) {
            query_sql_mold_sustained(db, source_ain, now_ts, sustain_secs).await
        } else {
            false
        };
        let prev = self.latched_by_scope.get(scope_key).copied();
        let mold_alert =
            self.evaluate_mold_branch(scope_key, wall_rh, window_draft, sql_mold_ok, prev);
        let rh_alert = self.evaluate_rh_branch(
            scope_key,
            climate.1,
            config.humidity_threshold,
            window_draft,
            gradients,
            now_ts,
            prev,
        );
        let chosen = mold_alert.or(rh_alert);
        self.apply_chosen_scope_alert(scope_key, chosen, config, registry);
    }

    /// Evaluates Priority 1 (`mold_risk_warning`: trigger `>= 80 %`, recovery `<= 75 %`).
    fn evaluate_mold_branch(
        &mut self,
        scope_key: &str,
        wall_rh: Option<f64>,
        window_draft: bool,
        sql_mold_sustained: bool,
        prev: Option<&'static str>,
    ) -> Option<&'static str> {
        let Some(w) = wall_rh else {
            self.mold_since.remove(scope_key);
            return None;
        };
        if prev == Some(ALERT_MOLD_RISK_WARNING) {
            if w > WALL_RH_TARGET_MAX_PCT + FLOAT_EPSILON {
                return Some(ALERT_MOLD_RISK_WARNING);
            }
            self.mold_since.remove(scope_key);
            return None;
        }
        if w < WALL_RH_MOLD_LIMIT_PCT - FLOAT_EPSILON || window_draft {
            if w < WALL_RH_MOLD_LIMIT_PCT - FLOAT_EPSILON {
                self.mold_since.remove(scope_key);
            }
            return None;
        }
        let sustain_dur = Duration::from_secs(HUMIDITY_SUSTAIN_MINUTES * 60);
        let since = *self
            .mold_since
            .entry(scope_key.to_owned())
            .or_insert_with(Instant::now);
        (since.elapsed() >= sustain_dur || sql_mold_sustained).then_some(ALERT_MOLD_RISK_WARNING)
    }

    /// Evaluates Priority 2 (`high_humidity_warning`: trigger `> threshold`, recovery `<= threshold - 4 %`).
    #[allow(clippy::too_many_arguments)]
    fn evaluate_rh_branch(
        &mut self,
        scope_key: &str,
        rh_in: f64,
        threshold: f64,
        window_draft: bool,
        gradients: &ClimateGradients,
        now_ts: f64,
        prev: Option<&'static str>,
    ) -> Option<&'static str> {
        let rec_rh = threshold - HUMIDITY_HYSTERESIS_PERCENT;
        if rh_in <= threshold + FLOAT_EPSILON {
            self.rh_since.remove(scope_key);
        }
        if prev == Some(ALERT_HIGH_HUMIDITY_WARNING) && rh_in > rec_rh + FLOAT_EPSILON {
            return Some(ALERT_HIGH_HUMIDITY_WARNING);
        }
        if rh_in <= threshold + FLOAT_EPSILON || window_draft {
            return None;
        }
        let sustain_secs = (HUMIDITY_SUSTAIN_MINUTES as f64) * 60.0;
        let sustain_dur = Duration::from_secs(HUMIDITY_SUSTAIN_MINUTES * 60);
        let since = *self
            .rh_since
            .entry(scope_key.to_owned())
            .or_insert_with(Instant::now);
        let sql_ok = gradients.first_exceeded_ts > 0.0
            && (now_ts - gradients.first_exceeded_ts) >= sustain_secs;
        (since.elapsed() >= sustain_dur || sql_ok).then_some(ALERT_HIGH_HUMIDITY_WARNING)
    }

    /// Stores `chosen` on `scope_key` and assigns it to the single primary representative device.
    fn apply_chosen_scope_alert(
        &mut self,
        scope_key: &str,
        chosen: Option<&'static str>,
        config: &HumidityControlConfig,
        registry: &StateRegistry,
    ) {
        match chosen {
            Some(code) => {
                self.latched_by_scope.insert(scope_key.to_owned(), code);
            }
            None => {
                self.latched_by_scope.remove(scope_key);
            }
        }
        let rep = resolve_representative_ain(config, registry);
        let rep_norm = rep.as_deref().map(normalize_ain);
        for ain in &config.actor_ain {
            if Some(normalize_ain(ain)) != rep_norm {
                registry.set_device_climate_alert(ain, None);
            }
        }
        if !config.sensor_ain.trim().is_empty()
            && Some(normalize_ain(&config.sensor_ain)) != rep_norm
        {
            registry.set_device_climate_alert(&config.sensor_ain, None);
        }
        if let Some(ain) = rep {
            registry.set_device_climate_alert(&ain, chosen);
            if chosen.is_some() {
                self.cycle_alert_ains.insert(normalize_ain(&ain));
            }
        }
    }
}

// =============================================================================
/// Returns `true` if `dev` is online with valid temperature (`> 0 °C`) and humidity telemetry.
fn has_valid_climate_telemetry(dev: &DeviceState) -> bool {
    let temp_ok = dev
        .as_thermostat()
        .is_some_and(|t| t.temperature_current > 0.0)
        || dev
            .as_sensor()
            .and_then(|s| s.temperature_current)
            .is_some_and(|t| t > 0.0);
    dev.present && temp_ok && dev.humidity.is_some()
}

// =============================================================================
/// Picks the single representative device AIN for a scope (avoiding 3x room-group duplicate alerts).
fn resolve_representative_ain(
    config: &HumidityControlConfig,
    registry: &StateRegistry,
) -> Option<String> {
    let s_trim = config.sensor_ain.trim();
    let sensor = (!s_trim.is_empty())
        .then(|| registry.get_device(s_trim))
        .flatten();
    if let Some(actor) = config
        .actor_ain
        .iter()
        .filter_map(|a| registry.get_device(a))
        .find(has_valid_climate_telemetry)
    {
        return Some(actor.ain);
    }
    if let Some(s) = sensor.as_ref().filter(|d| has_valid_climate_telemetry(d)) {
        return Some(s.ain.clone());
    }
    if let Some(actor) = config
        .actor_ain
        .iter()
        .filter_map(|a| registry.get_device(a))
        .find(|d| d.present)
    {
        return Some(actor.ain);
    }
    sensor.filter(|d| d.present).map(|d| d.ain)
}

// =============================================================================
/// Checks whether SQLite `state_history` shows continuous `wall_surface_humidity_pct >= 80 %` for `sustain_secs`.
async fn query_sql_mold_sustained(
    db: &Database,
    source_ain: &str,
    now_ts: f64,
    sustain_secs: f64,
) -> bool {
    if source_ain.is_empty() {
        return false;
    }
    let src = source_ain.to_owned();
    let cutoff = now_ts - sustain_secs.max(3600.0);
    db.run_blocking(move |d| {
        let ent = match d.resolve_entity(&src) {
            Ok(e) => e,
            Err(AppError::NotFound(_)) => return Ok(false),
            Err(e) => {
                let _ = d.log_db_opt::<()>("resolve_entity_mold_alert", Err(e));
                return Ok(false);
            }
        };
        let Some(rows) = d.log_db_opt(
            "query_sql_mold_sustained",
            d.fetch_bounded_history_rows(ent.entity_id, cutoff, now_ts),
        ) else {
            return Ok(false);
        };
        Ok(is_mold_sustained_in_rows(&rows, now_ts, sustain_secs))
    })
    .await
    .unwrap_or(false)
}

// =============================================================================
/// Evaluates continuous `wall_surface_humidity_pct >= 80 %` duration, resetting on offline/gap breaks.
fn is_mold_sustained_in_rows(
    rows: &[(f64, Map<String, Value>)],
    now_ts: f64,
    sustain_secs: f64,
) -> bool {
    let mut earliest_high: Option<f64> = None;
    let mut prev_ts: Option<f64> = None;
    for (ts, map) in rows {
        if prev_ts.is_some_and(|p| (*ts - p) > MAX_TELEMETRY_CONTINUITY_GAP_SECS) {
            earliest_high = None;
        }
        prev_ts = Some(*ts);
        if map.get("present").and_then(Value::as_bool) == Some(false) {
            earliest_high = None;
            continue;
        }
        let wall = map.get("wall_surface_humidity_pct").and_then(Value::as_f64);
        if wall.is_some_and(|w| w >= WALL_RH_MOLD_LIMIT_PCT - FLOAT_EPSILON) {
            earliest_high.get_or_insert(*ts);
        } else if wall.is_some() {
            earliest_high = None;
        }
    }
    if prev_ts.is_none_or(|last| (now_ts - last) > MAX_TELEMETRY_CONTINUITY_GAP_SECS) {
        return false;
    }
    earliest_high.is_some_and(|first| (now_ts - first) >= sustain_secs)
}

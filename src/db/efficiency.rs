//! 4-Factor Thermal Heating Efficiency Score (`VDI 2067/3807`) & 5-Day Forecast queries.
//!
//! Orchestrates `state_history` window reads, `WEATHER_01` outdoor temperature averaging,
//! 7–14d learned building signatures, and device/group/house aggregation via
//! `super::efficiency_math`.

use std::collections::HashMap;

use rusqlite::params;
use serde_json::{Value, json};

use super::Database;
pub use super::efficiency_math::compute_weather_compensated_heating_rate;
use super::efficiency_math::{IntegratedMetrics, attach_forecast_fields, build_efficiency_payload};
use super::entities_sync::deduplicate_ains_by_norm;
use super::history::resolve_efficiency_window;
use super::streaming::{stream_outdoor_temp_avg_on, stream_thermostat_metrics_on};
use crate::core::domain_constants::{
    analytics::efficiency_defaults::{
        FALLBACK_STEP_SECS, FORECAST_BASELINE_DAYS, FORECAST_SIGNATURE_DAYS,
        MIN_BASELINE_HDD_KELVIN, MIN_DAYS_SPAN, MINUTES_PER_HOUR, SECONDS_PER_DAY,
        SECONDS_PER_MINUTE,
    },
    automation::automation_defaults::{DEFAULT_HEATING_RATE_MIN_PER_C, PREHEAT_REF_OUTDOOR_TEMP_C},
    hardware::{
        device_types,
        special_devices::{GROUP_ID_PREFIX, WEATHER_AIN},
    },
};
use crate::core::heating_forecast::{
    DeviceForecastRequest, ForecastDayInput, HeatingForecast, aggregate_forecasts,
    build_device_forecast,
};
use crate::core::psychrometrics::round_decimals;
use crate::core::time_util::normalize_ain;

// =============================================================================
/// Evaluation context passed to [`Database::get_heating_efficiency`] and house/group aggregators.
#[derive(Debug, Clone, Default)]
pub struct AnalyticsContext<'a> {
    /// Optional start UNIX timestamp (seconds or milliseconds).
    pub since: Option<i64>,
    /// Optional time-window token (`"24h"`, `"7d"`, `"30d"`, ...).
    pub range_str: Option<&'a str>,
    /// Optional 5-day Open-Meteo daily forecast entries.
    pub daily_forecast: &'a [ForecastDayInput],
    /// Optional map of normalized AIN -> live target temperature (`°C`).
    pub live_targets: Option<&'a HashMap<String, f64>>,
    /// Optional live outdoor temperature (`°C`) from `WeatherService`.
    pub live_outdoor_temp: Option<f64>,
}

// =============================================================================
/// Weather-compensated heating-rate telemetry for a device or group scope.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScopeHeatingMetrics {
    /// Learned or fallback base heating rate (`min / °C`).
    pub heating_rate_min_per_c: f64,
    /// Weather-compensated effective heating rate (`min / °C`).
    pub effective_heating_rate_min_per_c: f64,
    /// Effective heating speed (`°C / h`).
    pub heating_rate_c_per_hour: f64,
    /// Current outdoor temperature (`°C`), if known.
    pub outdoor_temp_c: Option<f64>,
    /// Clamped outdoor thermal-inertia multiplier (`0.70..=1.60`).
    pub outdoor_inertia_factor: f64,
}

impl Database {
    /// Resolves current outdoor temperature (`°C`) from live input or latest `WEATHER_01` row.
    #[must_use]
    pub fn resolve_current_outdoor_temp(&self, live_outdoor_temp: Option<f64>) -> Option<f64> {
        if let Some(t) = live_outdoor_temp.filter(|v| v.is_finite()) {
            return Some(round_decimals(t, 1));
        }
        let (snap, _) = self.log_db_opt(
            "outdoor_temp_snapshot",
            self.get_latest_state_snapshot(WEATHER_AIN),
        )??;
        snap.get("temperature")
            .and_then(Value::as_f64)
            .map(|t| round_decimals(t, 1))
    }

    /// Resolves base and weather-compensated heating rates (`min/°C` & `°C/h`) across `ains`.
    #[must_use]
    pub fn resolve_scope_heating_metrics(
        &self,
        ains: &[String],
        live_outdoor_temp: Option<f64>,
        since: Option<i64>,
        range_str: Option<&str>,
    ) -> ScopeHeatingMetrics {
        let resolved: Vec<(f64, f64, f64)> = ains
            .iter()
            .filter_map(|a| self.resolve_heating_rate_and_window(a, since, range_str))
            .filter(|&(r, _, _)| r > 0.0)
            .collect();
        let base_rate = if resolved.is_empty() {
            DEFAULT_HEATING_RATE_MIN_PER_C
        } else {
            let sum: f64 = resolved.iter().map(|r| r.0).sum();
            round_decimals(sum / (resolved.len() as f64), 1)
        };
        let cur_out = self.resolve_current_outdoor_temp(live_outdoor_temp);
        let ref_out = self.resolve_reference_outdoor_temp(&resolved);
        let (eff_rate, c_per_h, f_out) =
            compute_weather_compensated_heating_rate(base_rate, cur_out, ref_out);
        ScopeHeatingMetrics {
            heating_rate_min_per_c: base_rate,
            effective_heating_rate_min_per_c: eff_rate,
            heating_rate_c_per_hour: c_per_h,
            outdoor_temp_c: cur_out,
            outdoor_inertia_factor: f_out,
        }
    }

    /// Resolves historical reference outdoor temperature (`°C`) for learned heating-rate windows.
    fn resolve_reference_outdoor_temp(&self, resolved: &[(f64, f64, f64)]) -> f64 {
        if resolved.is_empty() {
            return PREHEAT_REF_OUTDOOR_TEMP_C;
        }
        let start_ts = resolved.iter().map(|r| r.1).fold(f64::INFINITY, f64::min);
        let end_ts = resolved.iter().map(|r| r.2).fold(0.0_f64, f64::max);
        if let Some(w_ent) = self.log_db_opt("weather_entity", self.resolve_entity(WEATHER_AIN))
            && let Some((avg_c, first_ts)) = self
                .log_db_opt(
                    "weather_ref_history",
                    self.with_conn(|c| {
                        stream_outdoor_temp_avg_on(c, w_ent.entity_id, start_ts, end_ts)
                    }),
                )
                .flatten()
            && (end_ts - first_ts) >= FALLBACK_STEP_SECS
        {
            return avg_c;
        }
        PREHEAT_REF_OUTDOOR_TEMP_C
    }

    /// Computes the 4-factor Thermal Heating Efficiency + 5-day forecast for a device or group.
    #[must_use]
    pub fn get_heating_efficiency(&self, ain: &str, ctx: &AnalyticsContext<'_>) -> Option<Value> {
        let trimmed = ain.trim();
        if trimmed.starts_with(GROUP_ID_PREFIX) {
            return self.get_group_heating_efficiency(trimmed, ctx);
        }
        let entity = self.log_db_opt("efficiency_entity", self.resolve_entity(trimmed))?;
        if !matches!(
            entity.device_type.as_str(),
            device_types::THERMOSTAT | device_types::THERMOSTAT_GROUP
        ) {
            return None;
        }
        self.compute_entity_efficiency(entity.entity_id, &entity.ain, trimmed, ctx)
    }

    /// Streams thermostat metrics and assembles the `HeatingEfficiency` payload for one entity.
    fn compute_entity_efficiency(
        &self,
        entity_id: i64,
        entity_ain: &str,
        trimmed: &str,
        ctx: &AnalyticsContext<'_>,
    ) -> Option<Value> {
        let window = resolve_efficiency_window(ctx.since, ctx.range_str);
        let presets = self.get_thermostat_presets(trimmed);
        let (acc_opt, last_tgt) = self.log_db_opt(
            "efficiency_history",
            self.with_conn(|c| stream_thermostat_metrics_on(c, entity_id, window, presets)),
        )?;
        let acc = acc_opt?;
        let avg_out = self.resolve_average_outdoor_temp(window.0, window.1);
        let metrics = self.resolve_scope_heating_metrics(
            &[entity_ain.to_owned()],
            ctx.live_outdoor_temp,
            ctx.since,
            ctx.range_str,
        );
        let fc = self.compute_device_forecast(
            entity_ain, entity_id, last_tgt, window, presets, &acc, avg_out, ctx,
        );
        Some(build_efficiency_payload(
            &acc,
            avg_out,
            presets.0,
            metrics.heating_rate_min_per_c,
            metrics.effective_heating_rate_min_per_c,
            Some(&fc),
        ))
    }

    /// Resolves members of `group_id` and aggregates their heating efficiency payloads.
    fn get_group_heating_efficiency(
        &self,
        group_id: &str,
        ctx: &AnalyticsContext<'_>,
    ) -> Option<Value> {
        let grp = self.log_db_opt("efficiency_group", self.get_software_group(group_id))??;
        let members: Vec<String> = grp
            .get("members")?
            .as_array()?
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        self.aggregate_efficiency_for_ains(&members, ctx)
    }

    /// Averages `HeatingEfficiency` and `HeatingForecast` payloads across `ains`.
    #[must_use]
    pub fn aggregate_efficiency_for_ains(
        &self,
        ains: &[String],
        ctx: &AnalyticsContext<'_>,
    ) -> Option<Value> {
        let items: Vec<Value> = ains
            .iter()
            .filter_map(|a| self.get_heating_efficiency(a, ctx))
            .collect();
        if items.is_empty() {
            return None;
        }
        let forecasts: Vec<HeatingForecast> = items
            .iter()
            .filter_map(|it| serde_json::from_value(it.get("heating_forecast")?.clone()).ok())
            .collect();
        let agg_fc = aggregate_forecasts(&forecasts);
        let mut payload = build_aggregated_efficiency_json(&items);
        attach_forecast_fields(&mut payload, agg_fc.as_ref());
        Some(payload)
    }

    /// Computes the house-wide `HeatingEfficiency` across all registered thermostats.
    #[must_use]
    pub fn get_house_heating_efficiency(&self, ctx: &AnalyticsContext<'_>) -> Option<Value> {
        let raw_ains = self.log_db_opt(
            "house_thermostat_ains",
            self.with_conn(|conn| {
                let mut stmt =
                    conn.prepare("SELECT ain FROM entities WHERE device_type IN (?, ?)")?;
                let rows = stmt
                    .query_map(
                        params![device_types::THERMOSTAT, device_types::THERMOSTAT_GROUP],
                        |r| r.get::<_, String>(0),
                    )?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            }),
        )?;
        let ains = deduplicate_ains_by_norm(raw_ains);
        (!ains.is_empty()).then(|| self.aggregate_efficiency_for_ains(&ains, ctx))?
    }

    /// Computes time-weighted average outdoor temperature (`°C`) over `[start_ts, end_ts]`.
    fn resolve_average_outdoor_temp(&self, start_ts: f64, end_ts: f64) -> f64 {
        if let Some(ent) = self.log_db_opt("weather_entity", self.resolve_entity(WEATHER_AIN))
            && let Some((avg_c, _)) = self
                .log_db_opt(
                    "weather_avg_history",
                    self.with_conn(|c| {
                        stream_outdoor_temp_avg_on(c, ent.entity_id, start_ts, end_ts)
                    }),
                )
                .flatten()
        {
            return avg_c;
        }
        self.resolve_current_outdoor_temp(None)
            .unwrap_or(PREHEAT_REF_OUTDOOR_TEMP_C)
    }

    /// Resolves 7–14d learned intensity + baseline and builds a 5-day [`HeatingForecast`].
    #[allow(clippy::too_many_arguments)]
    fn compute_device_forecast(
        &self,
        ain: &str,
        entity_id: i64,
        last_target_c: Option<f64>,
        window: (f64, f64),
        presets: (f64, f64),
        acc: &IntegratedMetrics,
        avg_out: f64,
        ctx: &AnalyticsContext<'_>,
    ) -> HeatingForecast {
        let (group_id, rules, global_vac) = self.resolve_scope_forecast_rules(ain);
        let norm_ain = normalize_ain(ain);
        let live_tgt = ctx.live_targets.and_then(|m| m.get(&norm_ain).copied());
        let curr_tgt = live_tgt
            .or(last_target_c)
            .unwrap_or_else(|| round_decimals(acc.w_tgt / acc.dt, 1));
        let (intensity, base_min) =
            self.resolve_forecast_baseline(entity_id, window, presets, acc, avg_out);

        build_device_forecast(&DeviceForecastRequest {
            ain,
            group_id: group_id.as_deref(),
            rules: &rules,
            global_vacation: global_vac.as_ref(),
            current_target: curr_tgt,
            comfort_temp: presets.0,
            eco_temp: presets.1,
            learned_intensity: intensity,
            baseline_daily_minutes: base_min,
            fallback_outdoor_temp: avg_out,
            daily_forecast: ctx.daily_forecast,
            now_ts: None,
        })
    }

    /// Resolves `(learned_intensity_min_per_k_d, baseline_daily_minutes)` over 7–14 days.
    fn resolve_forecast_baseline(
        &self,
        entity_id: i64,
        window: (f64, f64),
        presets: (f64, f64),
        acc: &IntegratedMetrics,
        avg_out: f64,
    ) -> (f64, f64) {
        let start_7d = window.1 - FORECAST_BASELINE_DAYS * SECONDS_PER_DAY;
        let (acc_7d, used_fb) = self.load_7d_baseline_metrics(entity_id, window, presets, acc);
        let days = (acc_7d.dt / SECONDS_PER_DAY).max(MIN_DAYS_SPAN);
        let dem_daily = (acc_7d.dem / SECONDS_PER_MINUTE) / days;
        let out_7d = if used_fb {
            avg_out
        } else {
            self.resolve_average_outdoor_temp(start_7d, window.1)
        };
        let intensity = if dem_daily > 0.0 {
            dem_daily / ((acc_7d.w_in / acc_7d.dt) - out_7d).max(MIN_BASELINE_HDD_KELVIN)
        } else {
            self.resolve_14d_signature_intensity(entity_id, window.1, presets)
        };
        (intensity, dem_daily)
    }

    /// Loads 7-day baseline [`IntegratedMetrics`], reusing `acc` when `window` already spans 7 days.
    fn load_7d_baseline_metrics(
        &self,
        entity_id: i64,
        (start_ts, end_ts): (f64, f64),
        presets: (f64, f64),
        acc: &IntegratedMetrics,
    ) -> (IntegratedMetrics, bool) {
        let span_7d = FORECAST_BASELINE_DAYS * SECONDS_PER_DAY;
        if ((end_ts - start_ts) - span_7d).abs() <= FALLBACK_STEP_SECS {
            return (*acc, true);
        }
        let start_7d = end_ts - span_7d;
        let s7 = self
            .log_db_opt(
                "forecast_7d_history",
                self.with_conn(|c| {
                    stream_thermostat_metrics_on(c, entity_id, (start_7d, end_ts), presets)
                }),
            )
            .and_then(|(a, _)| a);
        s7.map_or((*acc, true), |a| (a, false))
    }

    /// Falls back to a 14-day signature window when the 7-day window had zero heating demand.
    fn resolve_14d_signature_intensity(
        &self,
        entity_id: i64,
        end_ts: f64,
        (comfort, eco): (f64, f64),
    ) -> f64 {
        let start_14d = end_ts - FORECAST_SIGNATURE_DAYS * SECONDS_PER_DAY;
        let Some(a14) = self
            .log_db_opt(
                "forecast_14d_history",
                self.with_conn(|c| {
                    stream_thermostat_metrics_on(c, entity_id, (start_14d, end_ts), (comfort, eco))
                }),
            )
            .and_then(|(a, _)| a)
            .filter(|a| a.dem > 0.0)
        else {
            return 0.0;
        };
        let d14 = (a14.dem / SECONDS_PER_MINUTE) / (a14.dt / SECONDS_PER_DAY).max(MIN_DAYS_SPAN);
        let out14 = self.resolve_average_outdoor_temp(start_14d, end_ts);
        d14 / ((a14.w_in / a14.dt) - out14).max(MIN_BASELINE_HDD_KELVIN)
    }
}

// =============================================================================
/// Averages scalar and factor fields across multiple per-device `HeatingEfficiency` payloads.
fn build_aggregated_efficiency_json(items: &[Value]) -> Value {
    let score = average_json_field(items, "score", 2);
    let r_base = average_json_field(items, "heating_rate_min_per_c", 1);
    let r_eff = average_json_field(items, "effective_heating_rate_min_per_c", 1).max(0.1);
    json!({
        "score": score,
        "score_percent": (score * 100.0).round() as i64,
        "heating_demand_minutes": average_json_field(items, "heating_demand_minutes", 1),
        "daily_heating_minutes": average_json_field(items, "daily_heating_minutes", 1),
        "observed_days": average_json_field(items, "observed_days", 2),
        "avg_indoor_temp": average_json_field(items, "avg_indoor_temp", 1),
        "avg_target_temp": average_json_field(items, "avg_target_temp", 1),
        "avg_outdoor_temp": average_json_field(items, "avg_outdoor_temp", 1),
        "estimated_savings_percent": average_json_field(items, "estimated_savings_percent", 1),
        "heating_rate_min_per_c": r_base,
        "effective_heating_rate_min_per_c": r_eff,
        "heating_rate_c_per_hour": round_decimals(MINUTES_PER_HOUR / r_eff, 1),
        "overshoot_minutes": average_json_field(items, "overshoot_minutes", 1),
        "window_open_minutes": average_json_field(items, "window_open_minutes", 1),
        "factors": build_averaged_factors_json(items),
    })
}

// =============================================================================
/// Averages numeric property `key` across `items`, rounded to `dec` decimal places.
fn average_json_field(items: &[Value], key: &str, dec: i32) -> f64 {
    let sum: f64 = items
        .iter()
        .filter_map(|it| it.get(key).and_then(Value::as_f64))
        .sum();
    round_decimals(sum / (items.len() as f64), dec)
}

// =============================================================================
/// Averages the 4 efficiency sub-score fields under `"factors"` across `items`.
fn build_averaged_factors_json(items: &[Value]) -> Value {
    let n = items.len() as f64;
    let avg_f = |k: &str| {
        let sum: f64 = items
            .iter()
            .filter_map(|it| it.get("factors")?.get(k)?.as_f64())
            .sum();
        round_decimals(sum / n, 2)
    };
    json!({
        "demand_score": avg_f("demand_score"),
        "setback_score": avg_f("setback_score"),
        "recovery_score": avg_f("recovery_score"),
        "precision_score": avg_f("precision_score"),
    })
}

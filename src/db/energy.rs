//! Smart Energy metering (`DIN EN IEC 62053-21`), tariffs (`EnWG § 40`), & grid-meter priority.
//!
//! Stores electricity working price (`EUR/kWh`) and monthly base fee (`EUR/month`) in
//! `system_settings` with LWW protection, integrates 365-day switch/meter history, and
//! prioritizes dedicated optical main grid meters (`FRITZ!Smart Energy 250`) on house totals.

use std::collections::{HashMap, HashSet};

use rusqlite::params;
use serde_json::{Map, Value};

use super::Database;
use super::entities_sync::deduplicate_ains_by_norm;
use super::settings::NumericSettingSpec;
use crate::core::domain_constants::{
    analytics::{
        efficiency_defaults::SECONDS_PER_DAY,
        energy_defaults::{
            DEFAULT_BASE_FEE_EUR_PER_MONTH, DEFAULT_PRICE_EUR_PER_KWH, GRID_METER_PRODUCT_HINT,
            IDENTIFIER_HOUSE, MAX_BASE_FEE_EUR_PER_MONTH, MAX_PRICE_EUR_PER_KWH,
            MIN_BASE_FEE_EUR_PER_MONTH, MIN_PRICE_EUR_PER_KWH, SETTING_KEY_BASE_FEE,
            SETTING_KEY_PRICE, YEAR_DAYS,
        },
    },
    automation::weather_defaults::{TIMEZONE, TIMEZONE_AUTO},
    hardware::{
        device_capabilities, device_types, fritz_api::SUBUNIT_DEFAULT_SUFFIX,
        special_devices::GROUP_ID_PREFIX,
    },
};
use crate::core::energy_analytics::{
    EnergySample, EnergySummary, aggregate_energy_summaries, build_device_energy_summary,
    reconstruct_rate_7d,
};
use crate::core::energy_budget::compute_house_budget_summary;
use crate::core::error::AppResult;
use crate::core::time_util::{normalize_ain, now_epoch_f64};
use crate::models::group::format_group_id;
use crate::models::registry::LiveSwitchTelemetry;

impl Database {
    /// Reads the configured working electricity tariff (`EUR/kWh`, default `0.35`).
    #[must_use]
    pub fn get_electricity_price(&self) -> f64 {
        self.get_numeric_setting(
            SETTING_KEY_PRICE,
            DEFAULT_PRICE_EUR_PER_KWH,
            MIN_PRICE_EUR_PER_KWH,
            MAX_PRICE_EUR_PER_KWH,
            4,
        )
    }

    /// Validates (`0.0..=5.0 EUR/kWh`) and persists the electricity price with LWW protection.
    ///
    /// # Errors
    /// Returns [`AppError::Validation`](crate::core::error::AppError::Validation) or
    /// [`AppError::Database`](crate::core::error::AppError::Database).
    pub fn set_electricity_price(
        &self,
        raw_price: &Value,
        effective_ts: Option<f64>,
    ) -> AppResult<(f64, bool)> {
        self.set_numeric_setting(
            NumericSettingSpec {
                key: SETTING_KEY_PRICE,
                default: DEFAULT_PRICE_EUR_PER_KWH,
                min_val: MIN_PRICE_EUR_PER_KWH,
                max_val: MAX_PRICE_EUR_PER_KWH,
                decimals: 4,
            },
            raw_price,
            effective_ts,
        )
    }

    /// Reads the configured monthly electricity base fee (`EUR/month`, default `0.00`).
    #[must_use]
    pub fn get_electricity_base_fee(&self) -> f64 {
        self.get_numeric_setting(
            SETTING_KEY_BASE_FEE,
            DEFAULT_BASE_FEE_EUR_PER_MONTH,
            MIN_BASE_FEE_EUR_PER_MONTH,
            MAX_BASE_FEE_EUR_PER_MONTH,
            2,
        )
    }

    /// Validates (`0.0..=500.0 EUR/month`) and persists the monthly base fee with LWW protection.
    ///
    /// # Errors
    /// Returns [`AppError::Validation`](crate::core::error::AppError::Validation) or
    /// [`AppError::Database`](crate::core::error::AppError::Database).
    pub fn set_electricity_base_fee(
        &self,
        raw_fee: &Value,
        effective_ts: Option<f64>,
    ) -> AppResult<(f64, bool)> {
        self.set_numeric_setting(
            NumericSettingSpec {
                key: SETTING_KEY_BASE_FEE,
                default: DEFAULT_BASE_FEE_EUR_PER_MONTH,
                min_val: MIN_BASE_FEE_EUR_PER_MONTH,
                max_val: MAX_BASE_FEE_EUR_PER_MONTH,
                decimals: 2,
            },
            raw_fee,
            effective_ts,
        )
    }

    /// Returns `true` when `cached` reflects the persisted SQLite tariff and annual budget config.
    #[must_use]
    pub fn is_cached_energy_summary_current(&self, cached: Option<&EnergySummary>) -> bool {
        let Some(sum) = cached else {
            return false;
        };
        let Some(ref b) = sum.budget else {
            return false;
        };
        let budget_cfg = self.get_energy_budget_config();
        (sum.electricity_price_eur_per_kwh - self.get_electricity_price()).abs() < 1e-4
            && (sum.electricity_base_fee_eur_per_month - self.get_electricity_base_fee()).abs()
                < 1e-3
            && (b.annual_budget_kwh - budget_cfg.annual_budget_kwh).abs() < 1e-2
            && b.billing_start_date == budget_cfg.billing_start_date
            && (b.budget_tolerance_percent - budget_cfg.budget_tolerance_percent).abs() < 1e-2
    }

    /// Computes the [`EnergySummary`] (today, 7d, 30d, 365d + forecast) for a switch or group.
    #[must_use]
    pub fn get_energy_consumption_summary(
        &self,
        ain: &str,
        tz_name: Option<&str>,
        now_ts: Option<f64>,
        live_switches: Option<&HashMap<String, LiveSwitchTelemetry>>,
    ) -> Option<EnergySummary> {
        let trimmed = ain.trim();
        if trimmed.starts_with(GROUP_ID_PREFIX) {
            return self.get_group_energy_summary(trimmed, tz_name, now_ts, live_switches);
        }
        let entity = self.log_db_opt("energy_entity", self.resolve_entity(trimmed))?;
        if entity.device_type != device_types::SWITCH {
            return None;
        }
        let eff_now = now_ts.unwrap_or_else(now_epoch_f64);
        let samples =
            self.load_switch_energy_samples(entity.entity_id, &entity.ain, eff_now, live_switches)?;
        let eff_tz = self.resolve_home_tz_name(tz_name);
        Some(build_device_energy_summary(
            &entity.ain,
            &samples,
            self.get_electricity_price(),
            self.get_electricity_base_fee(),
            Some(eff_now),
            Some(&eff_tz),
        ))
    }

    /// Loads leap-year-safe (`366 d`) [`EnergySample`] rows for a single switch entity.
    fn load_switch_energy_samples(
        &self,
        entity_id: i64,
        ain: &str,
        eff_now: f64,
        live_switches: Option<&HashMap<String, LiveSwitchTelemetry>>,
    ) -> Option<Vec<EnergySample>> {
        let rows = self.log_db_opt(
            "energy_history",
            self.fetch_bounded_history_rows(
                entity_id,
                eff_now - (YEAR_DAYS + 1.0) * SECONDS_PER_DAY,
                eff_now,
            ),
        )?;
        let mut samples: Vec<EnergySample> = rows
            .into_iter()
            .map(|(ts, map)| map_to_energy_sample(ts, &map))
            .collect();
        append_live_switch_sample(&mut samples, ain, eff_now, live_switches);
        Some(samples)
    }

    /// Resolves members of `group_id` and aggregates their [`EnergySummary`] records.
    fn get_group_energy_summary(
        &self,
        group_id: &str,
        tz_name: Option<&str>,
        now_ts: Option<f64>,
        live_switches: Option<&HashMap<String, LiveSwitchTelemetry>>,
    ) -> Option<EnergySummary> {
        let grp = self.log_db_opt("energy_group", self.get_software_group(group_id))??;
        let gid_num = grp.get("id")?.as_str()?.parse::<i64>().ok()?;
        let members: Vec<String> = grp
            .get("members")?
            .as_array()?
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        self.aggregate_energy_for_ains(
            &members,
            &format_group_id(gid_num),
            tz_name,
            now_ts,
            live_switches,
        )
    }

    /// Aggregates [`EnergySummary`] objects across `ains` (`identifier = "house"` or `"group-*"`).
    #[must_use]
    pub fn aggregate_energy_for_ains(
        &self,
        ains: &[String],
        identifier: &str,
        tz_name: Option<&str>,
        now_ts: Option<f64>,
        live_switches: Option<&HashMap<String, LiveSwitchTelemetry>>,
    ) -> Option<EnergySummary> {
        let items: Vec<EnergySummary> = ains
            .iter()
            .filter_map(|a| self.get_energy_consumption_summary(a, tz_name, now_ts, live_switches))
            .collect();
        aggregate_energy_summaries(
            &items,
            self.get_electricity_price(),
            self.get_electricity_base_fee(),
            identifier,
        )
    }

    /// Computes the house-wide [`EnergySummary`], prioritizing non-switchable optical grid
    /// meters (`FRITZ!Smart Energy 250`) over downstream smart plugs (`200/210`).
    #[must_use]
    pub fn get_house_energy_summary(
        &self,
        tz_name: Option<&str>,
        now_ts: Option<f64>,
        live_switches: Option<&HashMap<String, LiveSwitchTelemetry>>,
    ) -> Option<EnergySummary> {
        let filtered = self.query_deduped_switch_ains()?;
        let grid: Vec<String> = filtered
            .iter()
            .filter(|a| self.is_grid_meter_device(a, live_switches))
            .cloned()
            .collect();
        let active = if grid.is_empty() { filtered } else { grid };
        let (eff_now, eff_tz) = (
            now_ts.unwrap_or_else(now_epoch_f64),
            self.resolve_home_tz_name(tz_name),
        );
        let mut summary = self.aggregate_energy_for_ains(
            &active,
            IDENTIFIER_HOUSE,
            Some(&eff_tz),
            Some(eff_now),
            live_switches,
        )?;
        let samples = self.load_samples_for_ains(&active, eff_now, live_switches);
        summary.budget = Some(compute_house_budget_summary(
            &self.get_energy_budget_config(),
            &samples,
            summary.today_kwh,
            reconstruct_rate_7d(&summary),
            eff_now,
            Some(&eff_tz),
        ));
        Some(summary)
    }

    /// Loads `366 d` [`EnergySample`] series for all switch `ains` contributing to house totals.
    fn load_samples_for_ains(
        &self,
        ains: &[String],
        eff_now: f64,
        live_switches: Option<&HashMap<String, LiveSwitchTelemetry>>,
    ) -> Vec<Vec<EnergySample>> {
        ains.iter()
            .filter_map(|ain| {
                let ent = self.log_db_opt("budget_entity", self.resolve_entity(ain))?;
                (ent.device_type == device_types::SWITCH).then_some(ent)
            })
            .filter_map(|ent| {
                self.load_switch_energy_samples(ent.entity_id, &ent.ain, eff_now, live_switches)
            })
            .collect()
    }

    /// Queries all `switch` entities, deduplicating parent AINs that expose `-1` sub-units.
    fn query_deduped_switch_ains(&self) -> Option<Vec<String>> {
        let raw_ains = self.log_db_opt(
            "house_switch_ains",
            self.with_conn(|conn| {
                let mut stmt = conn.prepare("SELECT ain FROM entities WHERE device_type = ?")?;
                let rows = stmt
                    .query_map(params![device_types::SWITCH], |r| r.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            }),
        )?;
        let ains = deduplicate_ains_by_norm(raw_ains);
        let norm_set: HashSet<String> = ains.iter().map(|a| normalize_ain(a)).collect();
        let filtered: Vec<String> = ains
            .into_iter()
            .filter(|a| {
                !norm_set.contains(&format!("{}{SUBUNIT_DEFAULT_SUFFIX}", normalize_ain(a)))
            })
            .collect();
        (!filtered.is_empty()).then_some(filtered)
    }

    /// Resolves the effective IANA home timezone name (`Europe/Berlin` fallback).
    fn resolve_home_tz_name(&self, explicit: Option<&str>) -> String {
        if let Some(tz) = explicit
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case(TIMEZONE_AUTO))
        {
            return tz.to_owned();
        }
        let cfg_tz = self.default_timezone();
        if !cfg_tz.trim().is_empty() && !cfg_tz.eq_ignore_ascii_case(TIMEZONE_AUTO) {
            return cfg_tz;
        }
        TIMEZONE.to_owned()
    }

    /// Detects dedicated optical grid meters (`power_meter` without `switch`, or product `"250"`).
    fn is_grid_meter_device(
        &self,
        ain: &str,
        live_switches: Option<&HashMap<String, LiveSwitchTelemetry>>,
    ) -> bool {
        let norm = normalize_ain(ain);
        if let Some(live) = live_switches.and_then(|m| m.get(&norm)) {
            if is_grid_meter_meta(&live.capabilities, live.product_name.as_deref()) {
                return true;
            }
            if !live.capabilities.is_empty() || live.product_name.is_some() {
                return false;
            }
        }
        let Some((snap, _)) = self
            .log_db_opt("grid_meter_snapshot", self.get_latest_state_snapshot(ain))
            .flatten()
        else {
            return false;
        };
        let caps: Vec<String> = snap
            .get("capabilities")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let prod = snap.get("product_name").and_then(Value::as_str);
        is_grid_meter_meta(&caps, prod)
    }
}

// =============================================================================
/// Appends the live in-memory telemetry sample if newer than the latest DB snapshot.
fn append_live_switch_sample(
    samples: &mut Vec<EnergySample>,
    ain: &str,
    eff_now: f64,
    live_switches: Option<&HashMap<String, LiveSwitchTelemetry>>,
) {
    let norm = normalize_ain(ain);
    if let Some(live) = live_switches.and_then(|m| m.get(&norm))
        && samples.last().is_none_or(|last| eff_now >= last.timestamp)
    {
        samples.push(EnergySample {
            timestamp: eff_now,
            present: live.present,
            power_current_w: Some(live.power_current),
            energy_total_wh: Some(live.energy_total),
        });
    }
}

// =============================================================================
/// Checks capabilities and product name for dedicated electricity-meter markers.
fn is_grid_meter_meta(capabilities: &[String], product_name: Option<&str>) -> bool {
    if !capabilities.is_empty() {
        let has_meter = capabilities
            .iter()
            .any(|c| c == device_capabilities::POWER_METER);
        let has_relay = capabilities
            .iter()
            .any(|c| c == device_capabilities::SWITCH);
        if has_meter && !has_relay {
            return true;
        }
    }
    product_name.is_some_and(|p| p.contains(GRID_METER_PRODUCT_HINT))
}

// =============================================================================
/// Converts a JSON `state_history` map into a typed [`EnergySample`].
fn map_to_energy_sample(timestamp: f64, map: &Map<String, Value>) -> EnergySample {
    EnergySample {
        timestamp,
        present: map.get("present") != Some(&Value::Bool(false)),
        power_current_w: map.get("power_current").and_then(Value::as_f64),
        energy_total_wh: map.get("energy_total").and_then(Value::as_f64),
    }
}

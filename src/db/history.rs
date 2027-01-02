//! Column-oriented time-series history retrieval (`GET /api/v1/history`) & window slicing.
//!
//! Formats `state_history` snapshots into compact `columns` + `points` 2D numeric arrays,
//! attaches inline `efficiency`, `heating_forecast`, or `energy_summary` blocks, and
//! provides pre-window baseline row loading for step-before thermal/energy integration.

use std::collections::HashMap;

use serde::Deserialize;
use serde_json::{Value, json};

use super::Database;
use super::efficiency::AnalyticsContext;
use super::history_fmt::extract_group_id_and_members;
use super::streaming::{
    default_present, for_each_unclamped_windowed_row, stream_history_points_on,
};
use crate::core::domain_constants::{
    analytics::{
        efficiency_defaults::SECONDS_PER_DAY,
        history_defaults::{
            DEFAULT_RANGE, FLOAT_EPSILON, MAX_TELEMETRY_CONTINUITY_GAP_SECS, RANGE_ALL,
            SUPPORTED_RANGES, THERMOSTAT_COLUMNS,
        },
    },
    automation::{psychrometrics::WALL_RH_MOLD_LIMIT_PCT, sync_defaults::MILLISECOND_THRESHOLD},
    hardware::{device_types, special_devices::GROUP_ID_PREFIX},
};
use crate::core::error::{AppError, AppResult};
use crate::core::heating_forecast::ForecastDayInput;
use crate::core::psychrometrics::round_decimals;
use crate::core::time_util::{normalize_client_timestamp, now_epoch_f64};
use crate::models::registry::LiveSwitchTelemetry;

// =============================================================================
/// Parameter bundle for `GET /api/v1/history` queries on single devices or software groups.
#[derive(Debug, Clone)]
pub struct HistoryQuery<'a> {
    /// Device AIN (`"09995 0123456"`, `"WEATHER_01"`, `"ROUTER_01"`) or `"group-<id>"`.
    pub ain: &'a str,
    /// Optional lower-bound UNIX timestamp (seconds or milliseconds).
    pub since: Option<i64>,
    /// Optional named range (`"24h"`, `"7d"`, `"30d"`, `"90d"`, `"180d"`, `"365d"`, `"1y"`, `"all"`).
    pub range_str: Option<&'a str>,
    /// Maximum number of points (`0` = capped to `MAX_LIMIT`).
    pub limit: usize,
    /// Optional 5-day Open-Meteo daily forecast for inline `heating_forecast`.
    pub daily_forecast: &'a [ForecastDayInput],
    /// Optional map of normalized AIN -> live target temperature (`°C`).
    pub live_targets: Option<&'a HashMap<String, f64>>,
    /// Optional home IANA timezone name for local midnight energy slicing.
    pub tz_name: Option<&'a str>,
    /// Optional map of normalized AIN -> live smart-switch telemetry.
    pub live_switches: Option<&'a HashMap<String, LiveSwitchTelemetry>>,
    /// Optional live outdoor temperature (`°C`) from `WeatherService`.
    pub live_outdoor_temp: Option<f64>,
}

impl Database {
    /// Fetches column-oriented history points and inline analytics for a device or group.
    ///
    /// # Errors
    /// Returns [`AppError::Validation`] on unsupported `range`, [`AppError::NotFound`] on
    /// unknown device/group, or [`AppError::Database`] on SQLite query failure.
    pub fn get_device_history(&self, q: &HistoryQuery<'_>) -> AppResult<Value> {
        let trimmed = q.ain.trim();
        let norm_since = normalize_since_seconds(q.since);
        if trimmed.starts_with(GROUP_ID_PREFIX) {
            return self.get_group_history(trimmed, q, norm_since);
        }
        let range_mod = resolve_sql_range_modifier(norm_since, q.range_str)?;
        let entity = self.resolve_entity(trimmed)?;
        let (columns, points) = self.with_conn(|conn| {
            stream_history_points_on(
                conn,
                entity.entity_id,
                &entity.device_type,
                norm_since,
                range_mod,
                q.limit,
            )
        })?;
        let count = points.len();
        let mut out = json!({
            "device": entity.ain,
            "device_type": entity.device_type,
            "columns": columns,
            "points": points,
            "count": count,
        });
        self.attach_history_analytics(&mut out, &entity.ain, &entity.device_type, q);
        Ok(out)
    }

    /// Attaches inline `efficiency`/`heating_forecast` or `energy_summary` onto a history response.
    fn attach_history_analytics(
        &self,
        out: &mut Value,
        ain: &str,
        device_type: &str,
        q: &HistoryQuery<'_>,
    ) {
        let Some(obj) = out.as_object_mut() else {
            return;
        };
        if matches!(
            device_type,
            device_types::THERMOSTAT | device_types::THERMOSTAT_GROUP
        ) {
            let ctx = AnalyticsContext {
                since: q.since,
                range_str: q.range_str,
                daily_forecast: q.daily_forecast,
                live_targets: q.live_targets,
                live_outdoor_temp: q.live_outdoor_temp,
            };
            let eff = self.get_heating_efficiency(ain, &ctx);
            let fc = eff
                .as_ref()
                .and_then(|v| v.get("heating_forecast"))
                .cloned()
                .unwrap_or(Value::Null);
            obj.insert(String::from("efficiency"), eff.unwrap_or(Value::Null));
            obj.insert(String::from("heating_forecast"), fc);
        } else if device_type == device_types::SWITCH {
            let summary = self
                .get_energy_consumption_summary(ain, q.tz_name, None, q.live_switches)
                .and_then(|s| serde_json::to_value(s).ok())
                .unwrap_or(Value::Null);
            obj.insert(String::from("energy_summary"), summary);
        }
    }

    /// Fetches representative history points + aggregated analytics for a virtual software group.
    ///
    /// # Errors
    /// Returns [`AppError::NotFound`] if the group is missing or [`AppError`] on SQL/range error.
    fn get_group_history(
        &self,
        group_id: &str,
        q: &HistoryQuery<'_>,
        norm_since: Option<i64>,
    ) -> AppResult<Value> {
        let grp = self
            .get_software_group(group_id)?
            .ok_or_else(|| AppError::NotFound(format!("Software group '{group_id}' not found")))?;
        let range_mod = resolve_sql_range_modifier(norm_since, q.range_str)?;
        let (gid_prefixed, members) = extract_group_id_and_members(&grp);
        let (columns, points) =
            self.find_group_member_points(&members, norm_since, range_mod, q.limit)?;
        let ctx = AnalyticsContext {
            since: norm_since,
            range_str: q.range_str,
            daily_forecast: q.daily_forecast,
            live_targets: q.live_targets,
            live_outdoor_temp: q.live_outdoor_temp,
        };
        let eff = self.aggregate_efficiency_for_ains(&members, &ctx);
        let fc = eff
            .as_ref()
            .and_then(|v| v.get("heating_forecast"))
            .cloned()
            .unwrap_or(Value::Null);
        let energy = self
            .aggregate_energy_for_ains(&members, &gid_prefixed, q.tz_name, None, q.live_switches)
            .and_then(|s| serde_json::to_value(s).ok())
            .unwrap_or(Value::Null);
        Ok(json!({
            "device": gid_prefixed, "device_type": device_types::THERMOSTAT_GROUP,
            "columns": columns, "points": points, "count": points.len(),
            "efficiency": eff, "heating_forecast": fc, "energy_summary": energy,
        }))
    }

    /// Selects columnar points from the first group member holding thermostat or switch data.
    ///
    /// # Errors
    /// Returns [`AppError::Database`] if querying `state_history` fails.
    fn find_group_member_points(
        &self,
        members: &[String],
        since: Option<i64>,
        range_mod: Option<&'static str>,
        limit: usize,
    ) -> AppResult<(Vec<&'static str>, Vec<Value>)> {
        let mut columns = THERMOSTAT_COLUMNS.to_vec();
        for fmt_type in [device_types::THERMOSTAT_GROUP, device_types::SWITCH] {
            for member_ain in members {
                let Ok(ent) = self.resolve_entity(member_ain) else {
                    continue;
                };
                let matches = if fmt_type == device_types::THERMOSTAT_GROUP {
                    matches!(
                        ent.device_type.as_str(),
                        device_types::THERMOSTAT | device_types::THERMOSTAT_GROUP
                    )
                } else {
                    ent.device_type == fmt_type
                };
                if !matches {
                    continue;
                }
                let (cols, pts) = self.with_conn(|conn| {
                    stream_history_points_on(conn, ent.entity_id, fmt_type, since, range_mod, limit)
                })?;
                columns = cols;
                if !pts.is_empty() {
                    return Ok((columns, pts));
                }
            }
        }
        Ok((columns, Vec::new()))
    }

    /// Streams continuous `window_open == true` minutes for `entity_id` in `O(1)` RAM.
    ///
    /// # Errors
    /// Returns [`AppError::Database`] if querying `state_history` fails.
    pub fn stream_window_open_minutes(
        &self,
        entity_id: i64,
        start_ts: f64,
        now_ts: f64,
    ) -> AppResult<f64> {
        self.with_conn(|conn| {
            let (mut open_since, mut prev_ts): (Option<f64>, Option<f64>) = (None, None);
            for_each_unclamped_windowed_row::<RawWindowRow, _>(
                conn,
                entity_id,
                start_ts,
                now_ts,
                |ts, r| {
                    if prev_ts.is_some_and(|p| (ts - p) > MAX_TELEMETRY_CONTINUITY_GAP_SECS) {
                        open_since = None;
                    }
                    prev_ts = Some(ts);
                    if !r.present || r.window_open == Some(false) {
                        open_since = None;
                    } else if r.window_open == Some(true) {
                        open_since.get_or_insert(ts);
                    }
                },
            )?;
            if prev_ts.is_none_or(|last| (now_ts - last) > MAX_TELEMETRY_CONTINUITY_GAP_SECS) {
                return Ok(0.0);
            }
            Ok(open_since.map_or(0.0, |s| round_decimals(((now_ts - s) / 60.0).max(0.0), 1)))
        })
    }

    /// Streams continuous `wall_surface_humidity_pct >= 80 %` duration check in `O(1)` RAM.
    ///
    /// # Errors
    /// Returns [`AppError::Database`] if querying `state_history` fails.
    pub fn stream_mold_sustained(
        &self,
        entity_id: i64,
        start_ts: f64,
        now_ts: f64,
        sustain_secs: f64,
    ) -> AppResult<bool> {
        self.with_conn(|conn| {
            let (mut earliest, mut prev_ts): (Option<f64>, Option<f64>) = (None, None);
            for_each_unclamped_windowed_row::<RawWallHumidityRow, _>(
                conn,
                entity_id,
                start_ts,
                now_ts,
                |ts, r| {
                    if prev_ts.is_some_and(|p| (ts - p) > MAX_TELEMETRY_CONTINUITY_GAP_SECS) {
                        earliest = None;
                    }
                    prev_ts = Some(ts);
                    if !r.present {
                        earliest = None;
                    } else if let Some(w) = r.wall_surface_humidity_pct {
                        if w >= WALL_RH_MOLD_LIMIT_PCT - FLOAT_EPSILON {
                            earliest.get_or_insert(ts);
                        } else {
                            earliest = None;
                        }
                    }
                },
            )?;
            if prev_ts.is_none_or(|last| (now_ts - last) > MAX_TELEMETRY_CONTINUITY_GAP_SECS) {
                return Ok(false);
            }
            Ok(earliest.is_some_and(|first| (now_ts - first) >= sustain_secs))
        })
    }

    /// Streams online `(timestamp, temp_c, rh_pct)` climate samples without `serde_json::Map` trees.
    ///
    /// # Errors
    /// Returns [`AppError::Database`] if querying `state_history` fails.
    pub fn stream_online_climate_samples(
        &self,
        entity_id: i64,
        start_ts: f64,
        now_ts: f64,
    ) -> AppResult<Vec<(f64, f64, f64)>> {
        self.with_conn(|conn| {
            let mut out = Vec::new();
            for_each_unclamped_windowed_row::<RawClimateRow, _>(
                conn,
                entity_id,
                start_ts,
                now_ts,
                |ts, r| {
                    if r.present
                        && let (Some(tc), Some(rh)) = (r.temperature_current, r.humidity)
                        && tc > 0.0
                    {
                        out.push((ts, tc, rh));
                    }
                },
            )?;
            Ok(out)
        })
    }
}

// =============================================================================
/// Stack-only JSON projection for continuous `window_open` duration checks (`0` heap strings).
#[derive(Debug, Clone, Copy, Deserialize)]
struct RawWindowRow {
    /// Device reachability flag (`true` unless explicitly `false`).
    #[serde(default = "default_present")]
    present: bool,
    /// Open-window state flag.
    #[serde(default)]
    window_open: Option<bool>,
}

// =============================================================================
/// Stack-only JSON projection for sustained `DIN 4108-2` wall-humidity mold checks.
#[derive(Debug, Clone, Copy, Deserialize)]
struct RawWallHumidityRow {
    /// Device reachability flag (`true` unless explicitly `false`).
    #[serde(default = "default_present")]
    present: bool,
    /// Computed thermal-bridge wall surface relative humidity (`%`).
    #[serde(default)]
    wall_surface_humidity_pct: Option<f64>,
}

// =============================================================================
/// Stack-only JSON projection for online indoor temperature & humidity samples.
#[derive(Debug, Clone, Copy, Deserialize)]
struct RawClimateRow {
    /// Device reachability flag (`true` unless explicitly `false`).
    #[serde(default = "default_present")]
    present: bool,
    /// Indoor temperature (`°C`).
    #[serde(default)]
    temperature_current: Option<f64>,
    /// Relative indoor humidity (`%`).
    #[serde(default)]
    humidity: Option<f64>,
}

// =============================================================================
/// Normalizes `since` from milliseconds (`>= 100_000_000_000`) to UNIX seconds per `openapi.yaml`.
#[must_use]
fn normalize_since_seconds(since: Option<i64>) -> Option<i64> {
    since.map(|raw| {
        if (raw as f64) >= MILLISECOND_THRESHOLD {
            raw / 1000
        } else {
            raw
        }
    })
}

// =============================================================================
/// Resolves `(start_ts, end_ts)` in UNIX seconds for efficiency & ramp window evaluation.
#[must_use]
pub fn resolve_efficiency_window(since: Option<i64>, range_str: Option<&str>) -> (f64, f64) {
    let now_ts = now_epoch_f64();
    if let Some(s) = since.filter(|&v| v > 0) {
        let s_val = json!(s);
        let eff = normalize_client_timestamp(Some(&s_val), None, Some(now_ts))
            .map_or(now_ts - SECONDS_PER_DAY, |(ts, _)| ts);
        return (eff, now_ts);
    }
    let key = range_str
        .unwrap_or(DEFAULT_RANGE)
        .trim()
        .to_ascii_lowercase();
    if key == RANGE_ALL {
        return (0.0, now_ts);
    }
    let span = match key.as_str() {
        "7d" => 7.0 * SECONDS_PER_DAY,
        "30d" => 30.0 * SECONDS_PER_DAY,
        "90d" => 90.0 * SECONDS_PER_DAY,
        "180d" => 180.0 * SECONDS_PER_DAY,
        "365d" | "1y" => 365.0 * SECONDS_PER_DAY,
        _ => SECONDS_PER_DAY,
    };
    (now_ts - span, now_ts)
}

// =============================================================================
/// Maps `range_str` into SQLite's `datetime('now', <modifier>)` literal, validating input.
///
/// # Errors
/// Returns [`AppError::Validation`] if `range_str` is not in [`SUPPORTED_RANGES`].
fn resolve_sql_range_modifier(
    since: Option<i64>,
    range_str: Option<&str>,
) -> AppResult<Option<&'static str>> {
    if since.is_some() {
        return Ok(None);
    }
    let raw = range_str.unwrap_or(DEFAULT_RANGE).trim();
    if raw.is_empty() || raw.eq_ignore_ascii_case(RANGE_ALL) {
        return Ok(None);
    }
    match raw.to_ascii_lowercase().as_str() {
        "24h" => Ok(Some("-24 hours")),
        "7d" => Ok(Some("-7 days")),
        "30d" => Ok(Some("-30 days")),
        "90d" => Ok(Some("-90 days")),
        "180d" => Ok(Some("-180 days")),
        "365d" => Ok(Some("-365 days")),
        "1y" => Ok(Some("-1 year")),
        _ => Err(AppError::Validation(format!(
            "Invalid range '{raw}'. Supported: {}",
            SUPPORTED_RANGES.join(", ")
        ))),
    }
}

//! Semantic time-series curve summarization & offline Digital Twin fallback helpers.
//!
//! Computes `OTel`-aligned metric summaries (`start`, `end`, `min`, `max`, `avg`, `delta`),
//! discrete state transitions, target-ID filtering, and SQLite offline snapshots.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};

use super::device_alerts::query_sqlite_window_open_minutes;
use crate::core::domain_constants::{
    analytics::history_defaults::DEFAULT_LIMIT,
    hardware::{
        device_types,
        fritz_api::{
            DEFAULT_THERMOSTAT_OFFSET, SUBUNIT_DEFAULT_SUFFIX, thermostat_error_description,
        },
        special_devices::{GROUP_ID_PREFIX, WEATHER_AIN},
    },
};
use crate::core::heating_forecast::ForecastDayInput;
use crate::core::psychrometrics::round_decimals;
use crate::core::time_util::normalize_ain;
use crate::db::Database;
use crate::db::history::HistoryQuery;
use crate::models::device::DeviceState;
use crate::models::registry::StateRegistry;

/// Maximum discrete state transitions included per entity curve summary (`30`).
const MAX_TRANSITIONS: usize = 30;

/// Numeric telemetry columns summarized statistically in `curve_summary.metrics`.
const WATCHED_METRICS: &[&str] = &[
    "temperature_current",
    "temperature_hardware",
    "temperature_target",
    "humidity",
    "power_current",
    "energy_total",
    "voltage",
];

/// Discrete state columns tracked in `curve_summary.state_transitions`.
const WATCHED_TRANSITIONS: &[&str] = &[
    "temperature_target",
    "hardware_target_temperature",
    "state",
    "window_open",
    "humidity_guard_active",
    "preheat_active",
    "energy_guard_status",
    "manual_bypass_active",
];

// =============================================================================
/// Serializes a live [`DeviceState`] including transient hold, offset, & runtime alert metadata.
#[must_use]
pub(super) fn serialize_live_device(
    device: &DeviceState,
    registry: &StateRegistry,
    db: Option<&Database>,
) -> Value {
    let mut val = serde_json::to_value(device).unwrap_or_else(|_| json!({}));
    let Some(obj) = val.as_object_mut() else {
        return val;
    };
    if let Some(t) = device.as_thermostat() {
        obj.insert(
            String::from("target_hold_until"),
            json!(round_decimals(t.target_hold_until, 3)),
        );
        obj.insert(
            String::from("offset_control_active"),
            json!(t.offset_control_active),
        );
        if t.window_open {
            let mem_mins = registry.get_window_open_minutes(&device.ain).unwrap_or(0.0);
            let sql_mins = query_sqlite_window_open_minutes(db, &device.ain);
            obj.insert(
                String::from("window_open_minutes"),
                json!(round_decimals(mem_mins.max(sql_mins), 1)),
            );
        }
    }
    obj.insert(
        String::from("_frost_risk_active"),
        json!(registry.is_frost_risk_active(&device.ain)),
    );
    if let Some(code) = registry.get_climate_alert(&device.ain) {
        obj.insert(String::from("_climate_alert_code"), json!(code));
    }
    val
}

// =============================================================================
/// Reconstructs latest persisted device states from SQLite when no live daemon is attached.
#[must_use]
pub(super) fn load_offline_devices_from_db(db: &Database) -> Vec<Value> {
    let rows: Vec<(String, String, String)> = db
        .log_db_opt(
            "load_offline_entities",
            db.with_conn(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT ain, name, device_type FROM entities
                     WHERE ain != ? ORDER BY entity_id ASC",
                )?;
                let mapped = stmt
                    .query_map([WEATHER_AIN], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                    .collect::<rusqlite::Result<_>>()?;
                Ok(mapped)
            }),
        )
        .unwrap_or_default();
    let norm_set: HashSet<String> = rows.iter().map(|(a, _, _)| normalize_ain(a)).collect();
    rows.into_iter()
        .filter(|(ain, _, dtype)| {
            dtype != device_types::GENERIC
                || !norm_set.contains(&format!("{}{SUBUNIT_DEFAULT_SUFFIX}", normalize_ain(ain)))
        })
        .map(|(ain, name, dtype)| build_offline_device_entry(db, ain, name, dtype))
        .collect()
}

// =============================================================================
/// Reconstructs a single offline Digital Twin JSON device record from SQLite.
fn build_offline_device_entry(db: &Database, ain: String, name: String, dtype: String) -> Value {
    let snap = db.log_db_opt(
        "offline_device_snapshot",
        db.get_latest_state_snapshot(&ain),
    );
    let mut state_map = snap.flatten().map(|(m, _)| m).unwrap_or_default();
    state_map.entry("ain").or_insert_with(|| json!(&ain));
    state_map
        .entry("device_type")
        .or_insert_with(|| json!(dtype));
    if !name.is_empty() {
        state_map.entry("name").or_insert_with(|| json!(name));
    }
    let dt = state_map
        .get("device_type")
        .and_then(Value::as_str)
        .unwrap_or("");
    if matches!(
        dt,
        device_types::THERMOSTAT | device_types::THERMOSTAT_GROUP
    ) || state_map.contains_key("error_code")
    {
        enrich_offline_thermostat(db, &ain, &mut state_map);
    }
    Value::Object(state_map)
}

// =============================================================================
/// Resolves user `device_filter` (`None` / `"all"` / `"group-1"` / AIN / display name) to target IDs.
#[must_use]
pub(super) fn resolve_target_identifiers(twin: &Value, device_filter: Option<&str>) -> Vec<String> {
    let devices = twin
        .get("devices")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let groups = twin
        .get("software_groups")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let needle = device_filter.unwrap_or("").trim();
    if needle.is_empty() || needle.eq_ignore_ascii_case("all") {
        return collect_all_target_identifiers(devices, groups);
    }
    match_filtered_target_identifiers(devices, groups, needle)
}

// =============================================================================
/// Collects all group IDs plus all thermostat and switch AINs for unfiltered diagnostics.
fn collect_all_target_identifiers(devices: &[Value], groups: &[Value]) -> Vec<String> {
    let mut ids: Vec<String> = groups
        .iter()
        .filter_map(|g| g.get("id").and_then(Value::as_str))
        .map(|id| format!("{GROUP_ID_PREFIX}{id}"))
        .collect();
    ids.extend(
        devices
            .iter()
            .filter(|d| {
                matches!(
                    d.get("device_type").and_then(Value::as_str).unwrap_or(""),
                    device_types::THERMOSTAT
                        | device_types::THERMOSTAT_GROUP
                        | device_types::SWITCH
                )
            })
            .filter_map(|d| d.get("ain").and_then(Value::as_str))
            .filter(|a| !a.is_empty())
            .map(str::to_owned),
    );
    ids
}

// =============================================================================
/// Matches a user `needle` against software groups first, then individual devices.
fn match_filtered_target_identifiers(
    devices: &[Value],
    groups: &[Value],
    needle: &str,
) -> Vec<String> {
    let needle_low = needle.to_ascii_lowercase();
    if let Some(group_ids) = match_group_target_identifiers(groups, &needle_low) {
        return group_ids;
    }
    let needle_norm = normalize_ain(&needle_low);
    for dev in devices {
        let ain = dev.get("ain").and_then(Value::as_str).unwrap_or("");
        let dname = dev
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if needle_low == dname || needle_norm == normalize_ain(&ain.to_ascii_lowercase()) {
            return vec![ain.to_owned()];
        }
    }
    vec![needle.to_owned()]
}

// =============================================================================
/// Resolves `needle_low` against software group IDs or display names, returning group + member IDs.
fn match_group_target_identifiers(groups: &[Value], needle_low: &str) -> Option<Vec<String>> {
    for grp in groups {
        let raw_id = grp.get("id").and_then(Value::as_str).unwrap_or("");
        let gid = format!("{GROUP_ID_PREFIX}{raw_id}");
        let gname = grp
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if needle_low == gid.to_ascii_lowercase()
            || needle_low == raw_id.to_ascii_lowercase()
            || needle_low == gname
        {
            let mut out = vec![gid];
            if let Some(mems) = grp.get("members").and_then(Value::as_array) {
                out.extend(
                    mems.iter()
                        .filter_map(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                );
            }
            return Some(out);
        }
    }
    None
}

// =============================================================================
/// Generates `curve_summary`, `efficiency`, `heating_forecast`, `energy_summary`, & `ramp_diagnostics`.
pub(super) fn analyze_single_entity(
    identifier: &str,
    range_str: &str,
    db: Option<&Database>,
    registry: Option<&StateRegistry>,
    daily_forecast: &[ForecastDayInput],
    tz_name: &str,
    live_outdoor_temp: Option<f64>,
) -> Value {
    let Some(database) = db else {
        return json!({ "device": identifier, "error": "Database unavailable" });
    };
    let live_targets = registry.map(StateRegistry::get_live_thermostat_targets);
    let live_switches = registry.map(StateRegistry::get_live_switch_states);
    let q = HistoryQuery {
        ain: identifier,
        since: None,
        range_str: Some(range_str),
        limit: DEFAULT_LIMIT,
        daily_forecast,
        live_targets: live_targets.as_ref(),
        tz_name: Some(tz_name),
        live_switches: live_switches.as_ref(),
        live_outdoor_temp,
    };
    match database.get_device_history(&q) {
        Ok(hist) => build_entity_analysis_json(database, identifier, range_str, &hist),
        Err(err) => json!({ "device": identifier, "range": range_str, "error": err.to_string() }),
    }
}

// =============================================================================
/// Formats a retrieved history JSON object into a complete diagnostics entity summary.
fn build_entity_analysis_json(
    database: &Database,
    identifier: &str,
    range_str: &str,
    hist: &Value,
) -> Value {
    let cols = extract_string_array(hist.get("columns"));
    let pts = hist
        .get("points")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let summary = summarize_history_points(&cols, pts);
    let dtype = hist
        .get("device_type")
        .and_then(Value::as_str)
        .unwrap_or("");
    let is_group = identifier.to_ascii_lowercase().starts_with(GROUP_ID_PREFIX);
    let is_thermo = matches!(
        dtype,
        device_types::THERMOSTAT | device_types::THERMOSTAT_GROUP
    );
    let ramps = (!is_group && is_thermo)
        .then(|| database.get_heating_ramp_diagnostics(identifier, None, Some(range_str)));
    let field = |k: &str| hist.get(k).cloned().unwrap_or(Value::Null);
    json!({
        "device": hist.get("device").and_then(Value::as_str).unwrap_or(identifier),
        "device_type": field("device_type"), "range": range_str, "curve_summary": summary,
        "efficiency": field("efficiency"), "heating_forecast": field("heating_forecast"),
        "energy_summary": field("energy_summary"), "ramp_diagnostics": ramps,
    })
}

// =============================================================================
/// Extracts owned string items from an optional JSON array value.
fn extract_string_array(val: Option<&Value>) -> Vec<String> {
    val.and_then(Value::as_array).map_or_else(Vec::new, |arr| {
        arr.iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    })
}

// =============================================================================
/// Summarizes columnar `points` into min/max/avg/delta stats and discrete transitions.
fn summarize_history_points(columns: &[String], points: &[Value]) -> Value {
    if points.is_empty() || columns.is_empty() {
        return json!({ "sample_count": 0, "metrics": {}, "state_transitions": [] });
    }
    let col_idx: HashMap<&str, usize> = columns
        .iter()
        .enumerate()
        .map(|(i, n)| (n.as_str(), i))
        .collect();
    let metrics = compute_watched_metric_stats(&col_idx, points);
    let transitions = extract_transitions(&col_idx, points);
    let tail_start = transitions.len().saturating_sub(MAX_TRANSITIONS);
    let ts_of = |p: Option<&Value>| {
        p.and_then(Value::as_array)
            .and_then(|r| r.first())
            .cloned()
            .unwrap_or(Value::Null)
    };
    json!({
        "sample_count": points.len(),
        "first_timestamp": ts_of(points.first()),
        "last_timestamp": ts_of(points.last()),
        "metrics": metrics, "state_transitions": &transitions[tail_start..],
    })
}

// =============================================================================
/// Computes `{start, end, min, max, avg, delta}` statistics across [`WATCHED_METRICS`].
fn compute_watched_metric_stats(
    col_idx: &HashMap<&str, usize>,
    points: &[Value],
) -> Map<String, Value> {
    let mut metrics = Map::new();
    for &metric in WATCHED_METRICS {
        let Some(&idx) = col_idx.get(metric) else {
            continue;
        };
        let vals: Vec<f64> = points
            .iter()
            .filter_map(Value::as_array)
            .filter_map(|row| row.get(idx)?.as_f64())
            .collect();
        if let (Some(&first), Some(&last)) = (vals.first(), vals.last()) {
            let min_v = vals.iter().copied().reduce(f64::min).unwrap_or(first);
            let max_v = vals.iter().copied().reduce(f64::max).unwrap_or(first);
            let avg_v = vals.iter().sum::<f64>() / (vals.len() as f64);
            metrics.insert(
                metric.to_owned(),
                json!({
                    "start": round_decimals(first, 2), "end": round_decimals(last, 2),
                    "min": round_decimals(min_v, 2), "max": round_decimals(max_v, 2),
                    "avg": round_decimals(avg_v, 2), "delta": round_decimals(last - first, 2),
                }),
            );
        }
    }
    metrics
}

// =============================================================================
/// Extracts discrete setpoint, relay, window, and guard state transitions across `points`.
fn extract_transitions(col_idx: &HashMap<&str, usize>, points: &[Value]) -> Vec<Value> {
    let active_cols: Vec<(&str, usize)> = WATCHED_TRANSITIONS
        .iter()
        .filter_map(|&k| col_idx.get(k).map(|&idx| (k, idx)))
        .collect();
    let mut transitions = Vec::new();
    let mut prev_vals: HashMap<&str, Value> = HashMap::new();

    for row_val in points {
        let Some(row) = row_val.as_array() else {
            continue;
        };
        let ts = row.first().cloned().unwrap_or(Value::Null);
        for &(key, idx) in &active_cols {
            let Some(val) = row.get(idx).filter(|v| !v.is_null()) else {
                continue;
            };
            if let Some(prev) = prev_vals.get(key)
                && prev != val
            {
                transitions.push(json!({
                    "timestamp": ts,
                    "field": key,
                    "from": prev,
                    "to": val,
                }));
            }
            prev_vals.insert(key, val.clone());
        }
    }
    transitions
}

// =============================================================================
/// Populates AVM error description, offsets, `Pre-Heat` defaults, & open-window minutes offline.
fn enrich_offline_thermostat(db: &Database, ain: &str, state: &mut Map<String, Value>) {
    let err_code = state.get("error_code").and_then(Value::as_u64).unwrap_or(0);
    state.insert(String::from("error_code"), json!(err_code));
    #[allow(clippy::cast_possible_truncation)]
    state
        .entry(String::from("error_description"))
        .or_insert_with(|| json!(thermostat_error_description(err_code as u8)));
    state.insert(
        String::from("temperature_offset"),
        json!(db.get_thermostat_offset(ain)),
    );
    state
        .entry(String::from("fritz_temperature_offset"))
        .or_insert_with(|| json!(DEFAULT_THERMOSTAT_OFFSET));
    state
        .entry(String::from("preheat_active"))
        .or_insert_with(|| json!(false));
    for key in [
        "preheat_target_temp",
        "preheat_target_time",
        "preheat_paused_reason",
    ] {
        state.entry(String::from(key)).or_insert(Value::Null);
    }
    if state.get("window_open").and_then(Value::as_bool) == Some(true) {
        let mins = query_sqlite_window_open_minutes(Some(db), ain);
        state.insert(String::from("window_open_minutes"), json!(mins));
    }
}

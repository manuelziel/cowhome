//! Columnar point formatting helpers for `GET /api/v1/history` (`src/db/history.rs`).
//!
//! Converts persisted `state_history` JSON maps into compact `columns` + `points`
//! 2D numeric arrays matching `openapi.yaml` across thermostat, switch, sensor,
//! weather, and router device types.

use serde_json::{Map, Value, json};

use crate::core::domain_constants::{
    analytics::history_defaults::{
        ROUTER_COLUMNS, SENSOR_COLUMNS, SWITCH_COLUMNS, THERMOSTAT_COLUMNS, WEATHER_COLUMNS,
    },
    automation::weather_defaults::UNKNOWN_WEATHER_CODE,
    hardware::{device_types, fritz_api::DEFAULT_BATTERY_LEVEL},
};
use crate::models::group::format_group_id;

// =============================================================================
/// Extracts `(group-<id>, member_ains)` from a `get_software_group` JSON object.
pub(super) fn extract_group_id_and_members(grp: &Value) -> (String, Vec<String>) {
    let gid_num = grp
        .get("id")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0);
    let members = grp
        .get("members")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    (format_group_id(gid_num), members)
}

// =============================================================================
/// Formats raw `state_history` rows into `(columns, 2D_points)` matching `openapi.yaml`.
pub(super) fn format_history_points(
    device_type: &str,
    rows: &[(i64, String)],
) -> (Vec<&'static str>, Vec<Value>) {
    let cols = match device_type {
        device_types::THERMOSTAT | device_types::THERMOSTAT_GROUP => THERMOSTAT_COLUMNS,
        device_types::SWITCH => SWITCH_COLUMNS,
        device_types::SENSOR => SENSOR_COLUMNS,
        device_types::WEATHER => WEATHER_COLUMNS,
        _ => ROUTER_COLUMNS,
    };
    let points = rows
        .iter()
        .map(|(ts, raw)| {
            let map = serde_json::from_str::<Value>(raw)
                .ok()
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            format_single_point(device_type, *ts, &map)
        })
        .collect();
    (cols.to_vec(), points)
}

// =============================================================================
/// Formats a single JSON state map into its typed columnar array row.
fn format_single_point(device_type: &str, ts: i64, s: &Map<String, Value>) -> Value {
    let bat = s
        .get("battery_level")
        .and_then(Value::as_i64)
        .unwrap_or(i64::from(DEFAULT_BATTERY_LEVEL));
    let (t_cur, hum) = (
        num_or_zero(s, "temperature_current"),
        num_or_zero(s, "humidity"),
    );
    match device_type {
        device_types::THERMOSTAT | device_types::THERMOSTAT_GROUP => {
            format_thermostat_point(ts, t_cur, hum, bat, s)
        }
        device_types::SWITCH => json!([
            ts,
            bool_flag(s, "state"),
            num_or_zero(s, "power_current"),
            num_or_zero(s, "energy_total"),
            t_cur,
            num_or_zero(s, "voltage"),
        ]),
        device_types::SENSOR => json!([ts, t_cur, hum, bat]),
        device_types::WEATHER => {
            let wc = s
                .get("weather_code")
                .and_then(Value::as_i64)
                .unwrap_or(i64::from(UNKNOWN_WEATHER_CODE));
            json!([
                ts,
                num_or_zero(s, "temperature"),
                num_or_zero(s, "apparent_temperature"),
                hum,
                num_or_zero(s, "wind_speed"),
                wc,
            ])
        }
        _ => json!([ts, bool_flag(s, "present")]),
    }
}

// =============================================================================
/// Formats a thermostat or thermostat-group columnar point row.
fn format_thermostat_point(
    ts: i64,
    t_cur: f64,
    hum: f64,
    bat: i64,
    s: &Map<String, Value>,
) -> Value {
    let t_tgt = num_or_zero(s, "temperature_target");
    let t_hw = s
        .get("temperature_hardware")
        .and_then(Value::as_f64)
        .unwrap_or(t_cur);
    let hw_tgt = s
        .get("hardware_target_temperature")
        .and_then(Value::as_f64)
        .unwrap_or(t_tgt);
    json!([
        ts,
        t_cur,
        t_tgt,
        hum,
        bat,
        bool_flag(s, "window_open"),
        t_hw,
        hw_tgt,
        bool_flag(s, "humidity_guard_active"),
        bool_flag(s, "preheat_active"),
    ])
}

// =============================================================================
/// Extracts a floating-point field from `map`, defaulting to `0.0`.
fn num_or_zero(map: &Map<String, Value>, key: &str) -> f64 {
    map.get(key).and_then(Value::as_f64).unwrap_or(0.0)
}

// =============================================================================
/// Extracts a boolean field from `map` as `1` (`true`) or `0` (`false`).
fn bool_flag(map: &Map<String, Value>, key: &str) -> i64 {
    i64::from(map.get(key).and_then(Value::as_bool).unwrap_or(false))
}

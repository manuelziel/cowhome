//! Zero-`Map` columnar point projection helpers for `GET /api/v1/history` (`src/db/history.rs`).
//!
//! Projects stack-deserialized `state_history` fields directly into compact `columns` + `points`
//! 2D numeric arrays matching `openapi.yaml` across thermostat, switch, sensor, weather,
//! and router device types without allocating intermediate `serde_json::Map` trees.

use serde::Deserialize;
use serde_json::{Value, json};

use crate::core::domain_constants::{
    analytics::history_defaults::{
        ROUTER_COLUMNS, SENSOR_COLUMNS, SWITCH_COLUMNS, THERMOSTAT_COLUMNS, WEATHER_COLUMNS,
    },
    automation::weather_defaults::UNKNOWN_WEATHER_CODE,
    hardware::{device_types, fritz_api::DEFAULT_BATTERY_LEVEL},
};
use crate::models::group::format_group_id;

// =============================================================================
/// Stack-only JSON projection for columnar `GET /api/v1/history` rows (`0` heap strings).
#[derive(Debug, Clone, Copy, Default, Deserialize)]
pub(super) struct RawHistoryPointRow {
    /// Reachability flag for `ROUTER_01`.
    #[serde(default)]
    pub present: Option<bool>,
    /// Relay ON/OFF state for `switch`.
    #[serde(default)]
    pub state: Option<bool>,
    /// Open-window state for `thermostat`.
    #[serde(default)]
    pub window_open: Option<bool>,
    /// Active `HumidityGuard` flag for `thermostat`.
    #[serde(default)]
    pub humidity_guard_active: Option<bool>,
    /// Active `Pre-Heat` flag for `thermostat`.
    #[serde(default)]
    pub preheat_active: Option<bool>,
    /// Battery charge percentage (`0..=100`).
    #[serde(default)]
    pub battery_level: Option<i64>,
    /// WMO weather interpretation code (`0..=99`).
    #[serde(default)]
    pub weather_code: Option<i64>,
    /// Indoor or switch temperature (`°C`).
    #[serde(default)]
    pub temperature_current: Option<f64>,
    /// Target temperature (`°C`).
    #[serde(default)]
    pub temperature_target: Option<f64>,
    /// Raw valve sensor temperature (`°C`).
    #[serde(default)]
    pub temperature_hardware: Option<f64>,
    /// Raw valve target temperature (`°C`).
    #[serde(default)]
    pub hardware_target_temperature: Option<f64>,
    /// Relative humidity (`%`).
    #[serde(default)]
    pub humidity: Option<f64>,
    /// Active power (`W`).
    #[serde(default)]
    pub power_current: Option<f64>,
    /// Cumulative energy (`Wh`).
    #[serde(default)]
    pub energy_total: Option<f64>,
    /// Mains voltage (`V`).
    #[serde(default)]
    pub voltage: Option<f64>,
    /// Outdoor temperature (`°C`).
    #[serde(default)]
    pub temperature: Option<f64>,
    /// Outdoor apparent temperature (`°C`).
    #[serde(default)]
    pub apparent_temperature: Option<f64>,
    /// Outdoor wind speed (`km/h`).
    #[serde(default)]
    pub wind_speed: Option<f64>,
}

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
/// Resolves the canonical `openapi.yaml` history column list for `device_type`.
#[must_use]
pub(super) fn columns_for_device_type(device_type: &str) -> &'static [&'static str] {
    match device_type {
        device_types::THERMOSTAT | device_types::THERMOSTAT_GROUP => THERMOSTAT_COLUMNS,
        device_types::SWITCH => SWITCH_COLUMNS,
        device_types::SENSOR => SENSOR_COLUMNS,
        device_types::WEATHER => WEATHER_COLUMNS,
        _ => ROUTER_COLUMNS,
    }
}

// =============================================================================
/// Projects a stack [`RawHistoryPointRow`] into a columnar `Value::Array` matching `openapi.yaml`.
#[must_use]
pub(super) fn project_history_point(device_type: &str, ts: i64, r: &RawHistoryPointRow) -> Value {
    let bat = r.battery_level.unwrap_or(i64::from(DEFAULT_BATTERY_LEVEL));
    let (t_cur, hum) = (
        r.temperature_current.unwrap_or(0.0),
        r.humidity.unwrap_or(0.0),
    );
    match device_type {
        device_types::THERMOSTAT | device_types::THERMOSTAT_GROUP => {
            project_thermostat_point(ts, t_cur, hum, bat, r)
        }
        device_types::SWITCH => json!([
            ts,
            i64::from(r.state.unwrap_or(false)),
            r.power_current.unwrap_or(0.0),
            r.energy_total.unwrap_or(0.0),
            t_cur,
            r.voltage.unwrap_or(0.0),
        ]),
        device_types::SENSOR => json!([ts, t_cur, hum, bat]),
        device_types::WEATHER => json!([
            ts,
            r.temperature.unwrap_or(0.0),
            r.apparent_temperature.unwrap_or(0.0),
            hum,
            r.wind_speed.unwrap_or(0.0),
            r.weather_code.unwrap_or(i64::from(UNKNOWN_WEATHER_CODE)),
        ]),
        _ => json!([ts, i64::from(r.present.unwrap_or(false))]),
    }
}

// =============================================================================
/// Projects one thermostat row into the 10-column `openapi.yaml` thermostat history tuple.
fn project_thermostat_point(
    ts: i64,
    t_cur: f64,
    hum: f64,
    bat: i64,
    r: &RawHistoryPointRow,
) -> Value {
    let t_tgt = r.temperature_target.unwrap_or(0.0);
    json!([
        ts,
        t_cur,
        t_tgt,
        hum,
        bat,
        i64::from(r.window_open.unwrap_or(false)),
        r.temperature_hardware.unwrap_or(t_cur),
        r.hardware_target_temperature.unwrap_or(t_tgt),
        i64::from(r.humidity_guard_active.unwrap_or(false)),
        i64::from(r.preheat_active.unwrap_or(false)),
    ])
}

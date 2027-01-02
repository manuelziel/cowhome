//! Zero-`Map` / zero-`String`-copy SQLite row streaming for analytics & `/api/v1/history`.
//!
//! Eliminates multi-gigabyte `musl` (`mallocng`) slab fragmentation by borrowing raw JSON
//! slices directly from SQLite page buffers (`ValueRef::Text`) into stack-only typed
//! `#[derive(Deserialize)]` projections and folding thermostat/weather integrals in `O(1)` RAM.

use rusqlite::{Connection, Row, params, types::ValueRef};
use serde::Deserialize;
use serde_json::Value;

use super::efficiency_math::IntegratedMetrics;
use super::history_fmt::{RawHistoryPointRow, columns_for_device_type, project_history_point};
use super::ramp_math::circulation_between_temps;
use crate::core::domain_constants::{
    analytics::{
        efficiency_defaults::{
            DEMAND_DELTA_THRESHOLD_C, FALLBACK_STEP_SECS, OVERSHOOT_DELTA_THRESHOLD_C,
            SECONDS_PER_MINUTE,
        },
        history_defaults::MAX_LIMIT,
    },
    automation::automation_defaults::{DEAD_TIME_THRESHOLD_MINUTES, FROST_PROTECTION_TEMP},
};
use crate::core::energy_analytics::EnergySample;
use crate::core::error::AppResult;
use crate::core::psychrometrics::round_decimals;

/// Default online flag (`true`) when `"present"` is omitted in historical JSON rows.
pub(super) const fn default_present() -> bool {
    true
}

// =============================================================================
/// Stack-only JSON projection for smart-switch & power-meter energy integration (`0` heap strings).
#[derive(Debug, Clone, Copy, Deserialize)]
struct RawEnergyRow {
    /// Device reachability flag (`true` unless explicitly `false`).
    #[serde(default = "default_present")]
    present: bool,
    /// Instantaneous active power (`W`).
    #[serde(default)]
    power_current: Option<f64>,
    /// Cumulative monotonic energy counter (`Wh`).
    #[serde(default)]
    energy_total: Option<f64>,
}

// =============================================================================
/// Stack-only JSON projection for 4-factor thermostat step-before integration (`0` heap strings).
#[derive(Debug, Clone, Copy, Deserialize)]
struct RawThermostatRow {
    /// Device reachability flag (`true` unless explicitly `false`).
    #[serde(default = "default_present")]
    present: bool,
    /// Open-window flag.
    #[serde(default)]
    window_open: bool,
    /// Measured room/thermostat indoor temperature (`°C`).
    #[serde(default)]
    temperature_current: f64,
    /// Raw valve hardware sensor temperature (`°C`) for boiler circulation detection.
    #[serde(default)]
    temperature_hardware: Option<f64>,
    /// Logical target setpoint temperature (`°C`).
    #[serde(default)]
    temperature_target: f64,
}

// =============================================================================
/// Stack-only JSON projection for `WEATHER_01` outdoor temperature integration.
#[derive(Debug, Clone, Copy, Deserialize)]
struct RawWeatherRow {
    /// Outdoor air temperature (`°C`).
    #[serde(default)]
    temperature: Option<f64>,
}

// =============================================================================
/// Streams `[start_ts, end_ts]` (+ pre-window baseline) into flat [`EnergySample`] structs.
///
/// # Errors
/// Returns [`crate::core::error::AppError::Database`] if preparing or executing SQLite fails.
pub(super) fn stream_energy_samples_on(
    conn: &Connection,
    entity_id: i64,
    start_ts: f64,
    end_ts: f64,
) -> AppResult<Vec<EnergySample>> {
    let mut out = Vec::new();
    for_each_windowed_row::<RawEnergyRow, _>(conn, entity_id, start_ts, end_ts, |ts, row| {
        out.push(EnergySample {
            timestamp: ts,
            present: row.present,
            power_current_w: row.power_current,
            energy_total_wh: row.energy_total,
        });
    })?;
    Ok(out)
}

// =============================================================================
/// Streams thermostat history in `O(1)` RAM, returning `(integrated_metrics, last_target_c)`.
///
/// # Errors
/// Returns [`crate::core::error::AppError::Database`] if preparing or executing SQLite fails.
pub(super) fn stream_thermostat_metrics_on(
    conn: &Connection,
    entity_id: i64,
    (start_ts, end_ts): (f64, f64),
    (comfort_temp, eco_temp): (f64, f64),
) -> AppResult<(Option<IntegratedMetrics>, Option<f64>)> {
    let mut acc = IntegratedMetrics::zeroed();
    let max_idle = DEAD_TIME_THRESHOLD_MINUTES * SECONDS_PER_MINUTE;
    let limits = (comfort_temp, eco_temp, max_idle);
    let mut prev: Option<(f64, RawThermostatRow)> = None;
    let mut prev_in: Option<f64> = None;
    for_each_windowed_row::<RawThermostatRow, _>(conn, entity_id, start_ts, end_ts, |ts, row| {
        if let Some((p_ts, p_row)) = prev.replace((ts, row)) {
            let dt = (ts - p_ts).max(FALLBACK_STEP_SECS);
            fold_thermostat_step(&mut acc, &p_row, &row, dt, limits, &mut prev_in);
        }
    })?;
    let last_tgt = prev.map(|(p_ts, p_row)| {
        let dt = (end_ts - p_ts).max(FALLBACK_STEP_SECS);
        fold_thermostat_step(&mut acc, &p_row, &p_row, dt, limits, &mut prev_in);
        p_row.temperature_target
    });
    if acc.idle > 0.0 && acc.idle <= max_idle {
        acc.dem += acc.idle;
    }
    Ok(((acc.dt > 0.0).then_some(acc), last_tgt))
}

// =============================================================================
/// Folds one online thermostat step into `acc` without intermediate heap allocations.
fn fold_thermostat_step(
    acc: &mut IntegratedMetrics,
    curr: &RawThermostatRow,
    next: &RawThermostatRow,
    dt: f64,
    (comfort_temp, eco_temp, max_idle): (f64, f64, f64),
    prev_in: &mut Option<f64>,
) {
    let t_in = curr.temperature_current;
    if !curr.present || t_in <= 0.0 {
        return;
    }
    let t_tgt = curr.temperature_target;
    acc.dt += dt;
    acc.w_in += t_in * dt;
    acc.w_tgt += t_tgt * dt;
    acc.min_in = acc.min_in.min(t_in);
    let has_dem = !curr.window_open && (t_tgt - t_in) >= DEMAND_DELTA_THRESHOLD_C;
    let circ = circulation_between_temps(
        t_in,
        curr.temperature_hardware.filter(|&v| v > 0.0),
        next.temperature_current,
        next.temperature_hardware.filter(|&v| v > 0.0),
    );
    fold_demand_idle(acc, dt, has_dem, circ, max_idle);
    if curr.window_open && t_tgt > FROST_PROTECTION_TEMP {
        acc.win += dt;
    }
    let cooldown = t_tgt < comfort_temp && prev_in.is_some_and(|p| t_in < p);
    if !curr.window_open
        && !cooldown
        && t_tgt > eco_temp
        && (t_in - t_tgt) > OVERSHOOT_DELTA_THRESHOLD_C
    {
        acc.over += dt;
    }
    *prev_in = Some(t_in);
}

// =============================================================================
/// Accumulates active demand seconds while discarding idle boiler dead-time (`> 25 min`).
fn fold_demand_idle(
    acc: &mut IntegratedMetrics,
    dt: f64,
    has_demand: bool,
    circulating: bool,
    max_idle: f64,
) {
    if !has_demand {
        if acc.idle <= max_idle {
            acc.dem += acc.idle;
        }
        acc.idle = 0.0;
        return;
    }
    if circulating {
        if acc.idle <= max_idle {
            acc.dem += acc.idle;
        }
        acc.idle = 0.0;
        acc.dem += dt;
    } else {
        acc.idle += dt;
    }
}

// =============================================================================
/// Streams `WEATHER_01` in `O(1)` RAM, returning `Some((weighted_avg_c, first_sample_ts))`.
///
/// # Errors
/// Returns [`crate::core::error::AppError::Database`] if preparing or executing SQLite fails.
pub(super) fn stream_outdoor_temp_avg_on(
    conn: &Connection,
    entity_id: i64,
    start_ts: f64,
    end_ts: f64,
) -> AppResult<Option<(f64, f64)>> {
    let mut first_ts: Option<f64> = None;
    let mut prev: Option<(f64, Option<f64>)> = None;
    let mut count = 0_usize;
    let (mut total_dt, mut weighted) = (0.0_f64, 0.0_f64);
    for_each_windowed_row::<RawWeatherRow, _>(conn, entity_id, start_ts, end_ts, |ts, row| {
        count += 1;
        first_ts.get_or_insert(ts);
        if let Some((p_ts, Some(temp))) = prev.replace((ts, row.temperature)) {
            let dt = ts - p_ts;
            if dt > 0.0 {
                total_dt += dt;
                weighted += temp * dt;
            }
        }
    })?;
    if let Some((p_ts, Some(temp))) = prev {
        let raw_dt = end_ts - p_ts;
        let dt = if raw_dt > 0.0 || count > 1 {
            raw_dt
        } else {
            FALLBACK_STEP_SECS
        };
        if dt > 0.0 {
            total_dt += dt;
            weighted += temp * dt;
        }
    }
    Ok((total_dt > 0.0)
        .then(|| first_ts.map(|f_ts| (round_decimals(weighted / total_dt, 1), f_ts)))
        .flatten())
}

// =============================================================================
/// Streams clamped step-before baseline + window rows through `on_row` with `0` `String` copies.
///
/// # Errors
/// Returns [`crate::core::error::AppError::Database`] if preparing or reading SQLite rows fails.
pub(super) fn for_each_windowed_row<T, F>(
    conn: &Connection,
    entity_id: i64,
    start_ts: f64,
    end_ts: f64,
    on_row: F,
) -> AppResult<()>
where
    T: for<'de> Deserialize<'de>,
    F: FnMut(f64, T),
{
    stream_window_rows_on(conn, entity_id, start_ts, end_ts, true, on_row)
}

// =============================================================================
/// Streams unclamped pre-window baseline + window rows so real downtime gaps stay visible.
///
/// # Errors
/// Returns [`crate::core::error::AppError::Database`] if preparing or reading SQLite rows fails.
pub(super) fn for_each_unclamped_windowed_row<T, F>(
    conn: &Connection,
    entity_id: i64,
    start_ts: f64,
    end_ts: f64,
    on_row: F,
) -> AppResult<()>
where
    T: for<'de> Deserialize<'de>,
    F: FnMut(f64, T),
{
    stream_window_rows_on(conn, entity_id, start_ts, end_ts, false, on_row)
}

// =============================================================================
/// Shared SQLite window streamer with optional `ts.max(start_ts)` clamping for integrals.
///
/// # Errors
/// Returns [`crate::core::error::AppError::Database`] if preparing or reading SQLite rows fails.
fn stream_window_rows_on<T, F>(
    conn: &Connection,
    entity_id: i64,
    start_ts: f64,
    end_ts: f64,
    clamp_baseline: bool,
    mut on_row: F,
) -> AppResult<()>
where
    T: for<'de> Deserialize<'de>,
    F: FnMut(f64, T),
{
    let mut base_stmt = conn.prepare(
        "SELECT CAST(strftime('%s', timestamp) AS REAL), state_json FROM state_history
         WHERE entity_id = ? AND timestamp < datetime(?, 'unixepoch')
         ORDER BY timestamp DESC, state_id DESC LIMIT 1",
    )?;
    drain_typed_statement(&mut base_stmt, params![entity_id, start_ts], |ts, item| {
        on_row(if clamp_baseline { ts.max(start_ts) } else { ts }, item);
    })?;
    let mut win_stmt = conn.prepare(
        "SELECT CAST(strftime('%s', timestamp) AS REAL), state_json FROM state_history
         WHERE entity_id = ? AND timestamp >= datetime(?, 'unixepoch')
           AND timestamp <= datetime(?, 'unixepoch')
         ORDER BY timestamp ASC, state_id ASC",
    )?;
    drain_typed_statement(
        &mut win_stmt,
        params![entity_id, start_ts, end_ts],
        |ts, item| {
            on_row(if clamp_baseline { ts.max(start_ts) } else { ts }, item);
        },
    )
}

// =============================================================================
/// Parses `(timestamp_f64, borrowed_json_bytes)` rows directly from `stmt` without `String` copies.
///
/// # Errors
/// Returns [`crate::core::error::AppError::Database`] if SQLite stepping fails.
fn drain_typed_statement<T, P, F>(
    stmt: &mut rusqlite::Statement<'_>,
    params: P,
    mut on_row: F,
) -> AppResult<()>
where
    T: for<'de> Deserialize<'de>,
    P: rusqlite::Params,
    F: FnMut(f64, T),
{
    let mut rows = stmt.query(params)?;
    while let Some(row) = rows.next()? {
        let opt_ts: Option<f64> = row.get(0)?;
        if let (Some(ts), Some(bytes)) = (opt_ts, borrow_json_bytes(row, 1)?)
            && let Ok(parsed) = serde_json::from_slice::<T>(bytes)
        {
            on_row(ts, parsed);
        }
    }
    Ok(())
}

// =============================================================================
/// Streams `GET /api/v1/history` rows directly into compact `(columns, 2D_points)` arrays.
///
/// # Errors
/// Returns [`crate::core::error::AppError::Database`] if preparing or stepping SQLite fails.
pub(super) fn stream_history_points_on(
    conn: &Connection,
    entity_id: i64,
    device_type: &str,
    since: Option<i64>,
    range_mod: Option<&'static str>,
    limit: usize,
) -> AppResult<(Vec<&'static str>, Vec<Value>)> {
    let cols = columns_for_device_type(device_type);
    let capped = if limit == 0 {
        MAX_LIMIT
    } else {
        limit.min(MAX_LIMIT)
    };
    let eff_limit = i64::try_from(capped).unwrap_or(MAX_LIMIT as i64);
    let points = if let Some(since_ts) = since {
        let mut s = conn.prepare(
            "SELECT CAST(strftime('%s', timestamp) AS INTEGER), state_json FROM state_history
             WHERE entity_id = ? AND timestamp > datetime(?, 'unixepoch')
             ORDER BY timestamp ASC, state_id ASC LIMIT ?",
        )?;
        collect_streamed_points(&mut s, params![entity_id, since_ts, eff_limit], device_type)?
    } else if let Some(modifier) = range_mod {
        let mut s = conn.prepare(
            "SELECT CAST(strftime('%s', timestamp) AS INTEGER), state_json FROM state_history
             WHERE entity_id = ? AND timestamp >= datetime('now', ?)
             ORDER BY timestamp ASC, state_id ASC LIMIT ?",
        )?;
        collect_streamed_points(&mut s, params![entity_id, modifier, eff_limit], device_type)?
    } else {
        let mut s = conn.prepare(
            "SELECT CAST(strftime('%s', timestamp) AS INTEGER), state_json FROM state_history
             WHERE entity_id = ? ORDER BY timestamp ASC, state_id ASC LIMIT ?",
        )?;
        collect_streamed_points(&mut s, params![entity_id, eff_limit], device_type)?
    };
    Ok((cols.to_vec(), points))
}

// =============================================================================
/// Steps `stmt` and projects each borrowed JSON row directly into its columnar `Value::Array`.
///
/// # Errors
/// Returns [`crate::core::error::AppError::Database`] if stepping `stmt` fails.
fn collect_streamed_points<P: rusqlite::Params>(
    stmt: &mut rusqlite::Statement<'_>,
    params: P,
    device_type: &str,
) -> AppResult<Vec<Value>> {
    let mut points = Vec::new();
    let mut rows = stmt.query(params)?;
    while let Some(row) = rows.next()? {
        let Some(ts) = row.get::<_, Option<i64>>(0)? else {
            continue;
        };
        let Some(bytes) = borrow_json_bytes(row, 1)? else {
            continue;
        };
        let Ok(parsed) = serde_json::from_slice::<RawHistoryPointRow>(bytes) else {
            continue;
        };
        points.push(project_history_point(device_type, ts, &parsed));
    }
    Ok(points)
}

// =============================================================================
/// Borrows the raw UTF-8/byte slice of column `idx` directly from SQLite's page buffer.
///
/// # Errors
/// Returns [`rusqlite::Error`] if accessing column `idx` fails.
fn borrow_json_bytes<'a>(row: &'a Row<'_>, idx: usize) -> rusqlite::Result<Option<&'a [u8]>> {
    match row.get_ref(idx)? {
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => Ok(Some(bytes)),
        ValueRef::Null | ValueRef::Integer(_) | ValueRef::Real(_) => Ok(None),
    }
}

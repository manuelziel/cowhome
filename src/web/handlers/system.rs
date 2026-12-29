//! System, Router TR-064, Storage, Energy Tariff, & Universal Diagnostics HTTP handlers.
//!
//! Serves `/api/v1/system/status`, `/hosts`, `/calls`, `/storage`, `/energy` (`/settings`),
//! and `/diagnostics` (`/ai-diagnostics`).

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::response::Response;
use serde_json::{Map, Value, json};

use crate::core::building_physics::BuildingInsulationConfig;
use crate::core::constants::diagnostics_defaults::{
    DEFAULT_LOG_LIMIT, DEFAULT_RANGE, MAX_LOG_LIMIT,
};
use crate::core::diagnostics::{DiagnosticsQuery, validate_diagnostics_range};
use crate::core::domain_constants::{
    analytics::energy_defaults::{
        ANNUAL_BUDGET_KEYS, BASE_FEE_PAYLOAD_KEYS, BILLING_START_DATE_KEYS, BUDGET_TOLERANCE_KEYS,
        CURRENCY, PRICE_PAYLOAD_KEYS, SETTING_KEY_ANNUAL_BUDGET_KWH, SETTING_KEY_BASE_FEE,
        SETTING_KEY_BILLING_START_DATE, SETTING_KEY_BUDGET_TOLERANCE_PCT, SETTING_KEY_PRICE,
    },
    automation::psychrometrics::{
        INSULATION_CLASS_KEYS, SETTING_KEY_BUILDING_INSULATION_CLASS,
        SETTING_KEY_THERMAL_BRIDGE_FRSI, THERMAL_BRIDGE_FRSI_KEYS,
    },
    hardware::tr064_defaults::DEFAULT_CALL_LIMIT,
};
use crate::core::error::AppError;
use crate::services::diagnostics::DiagnosticsService;
use crate::web::response::{
    ApiError, ApiResult, api_success, extract_request_timestamp, parse_json_object,
};
use crate::web::state::AppState;

// =============================================================================
/// `GET /api/v1/system/status` — fetches FritzBox TR-064 device info, WAN IP, & WLAN status.
///
/// # Errors
/// Infallible partial queries degrade gracefully to defaults matching Python `SystemStatusHandler`.
pub async fn get_system_status(State(state): State<Arc<AppState>>) -> ApiResult<Response> {
    let router_info = state
        .tr064
        .get_device_info()
        .await
        .and_then(|i| serde_json::to_value(i).ok())
        .unwrap_or_else(|| json!({}));
    let has_info = router_info.as_object().is_some_and(|m| !m.is_empty());
    let (conn, wan_ip) = resolve_wan_connection_status(&state, has_info).await;
    let wlan_main = match state.tr064.get_wlan_status().await {
        Ok(w) => serde_json::to_value(w).unwrap_or_else(|_| json!({ "enabled": false })),
        Err(err) => {
            state
                .logger
                .debug(&format!("TR-064 main WLAN status unavailable: {err}"));
            json!({ "enabled": false })
        }
    };
    let wlan_guest = serde_json::to_value(state.tr064.get_guest_wlan_status().await)
        .unwrap_or_else(|_| json!({ "enabled": false }));

    Ok(api_success(
        json!({
            "router_info": router_info,
            "wan_ip": wan_ip,
            "connection_status": conn,
            "wlan_main": wlan_main,
            "wlan_guest": wlan_guest,
        }),
        "Router status retrieved",
    ))
}

// =============================================================================
/// Resolves TR-064 WAN `connection_status` JSON and external IP with `DeviceInfo` fallback.
async fn resolve_wan_connection_status(
    state: &AppState,
    has_info: bool,
) -> (Value, Option<String>) {
    let mut conn = match state.tr064.get_system_status().await {
        Ok(st) => serde_json::to_value(st).unwrap_or_else(|_| json!({})),
        Err(_) => json!({
            "is_connected": has_info, "is_linked": has_info, "uptime": 0,
            "external_ip": Value::Null, "bytes_sent": 0, "bytes_received": 0,
        }),
    };
    if has_info
        && !conn
            .get("is_connected")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        && let Some(obj) = conn.as_object_mut()
    {
        obj.insert(String::from("is_connected"), json!(true));
    }
    let mut wan_ip = conn
        .get("external_ip")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if wan_ip.is_none() {
        wan_ip = state.tr064.get_external_ip().await;
    }
    if let (Some(ip), Some(obj)) = (&wan_ip, conn.as_object_mut())
        && obj.get("external_ip").is_none_or(Value::is_null)
    {
        obj.insert(String::from("external_ip"), json!(ip));
    }
    (conn, wan_ip)
}

// =============================================================================
/// `GET /api/v1/system/hosts` — returns LAN/WLAN hosts connected to the FritzBox.
///
/// # Errors
/// Returns [`ApiError`] (`503 Service Unavailable`) if TR-064 host enumeration fails.
pub async fn get_system_hosts(State(state): State<Arc<AppState>>) -> ApiResult<Response> {
    let hosts = state
        .tr064
        .get_connected_hosts()
        .await
        .map_err(|e| ApiError::logged(e, &state.logger))?;
    Ok(api_success(
        json!({ "hosts": hosts }),
        "Connected hosts retrieved",
    ))
}

// =============================================================================
/// `GET /api/v1/system/calls` — returns recent FritzBox call list and answering-machine state.
///
/// # Errors
/// Returns [`ApiError`] (`503 Service Unavailable`) if TR-064 telephony query fails.
pub async fn get_system_calls(State(state): State<Arc<AppState>>) -> ApiResult<Response> {
    let calls = state.tr064.get_call_list(DEFAULT_CALL_LIMIT).await;
    let tam = state.tr064.get_answering_machine_status().await;
    Ok(api_success(
        json!({
            "calls": calls,
            "answering_machine": tam,
        }),
        "Call log retrieved",
    ))
}

// =============================================================================
/// `GET /api/v1/system/storage` — returns SQLite `.db`/`-wal`/`-shm` & host `statvfs` metrics.
///
/// # Errors
/// Returns [`ApiError`] (`503 Service Unavailable`) if querying SQLite storage fails.
pub async fn get_system_storage(State(state): State<Arc<AppState>>) -> ApiResult<Response> {
    let mut stats = state
        .db
        .run_blocking(|db| db.get_storage_stats())
        .await
        .map_err(|e| ApiError::logged(e, &state.logger))?;
    strip_rest_storage_paths(&mut stats);
    Ok(api_success(stats, "Storage diagnostics retrieved"))
}

// =============================================================================
/// Strips host filesystem paths (`database.path`, `disk.mount_point`) from REST storage responses.
fn strip_rest_storage_paths(stats: &mut Value) {
    if let Some(db_obj) = stats.get_mut("database").and_then(Value::as_object_mut) {
        db_obj.remove("path");
    }
    if let Some(disk_obj) = stats.get_mut("disk").and_then(Value::as_object_mut) {
        disk_obj.remove("mount_point");
    }
}

// =============================================================================
/// `GET /api/v1/system/energy` (`/settings`) — returns tariff, base fee, annual budget & summary.
///
/// # Errors
/// Returns [`ApiError`] if SQLite fails.
pub async fn get_system_energy(State(state): State<Arc<AppState>>) -> ApiResult<Response> {
    let cached = state.registry.get_energy_summary();
    let (tz, live_sw) = (
        state.home_tz_name(),
        state.registry.get_live_switch_states(),
    );
    let probe = cached.clone();
    let mut snap = state
        .db
        .run_blocking(move |db| load_current_system_settings(&db, probe.as_ref(), &tz, &live_sw))
        .await
        .map_err(|e| ApiError::logged(e, &state.logger))?;
    snap.summary = snap
        .summary
        .inspect(|s| state.registry.set_energy_summary(Some(s.clone())))
        .or(cached);
    Ok(api_success(
        build_energy_settings_payload(&snap, None),
        "Energy settings retrieved",
    ))
}

// =============================================================================
/// `PUT /api/v1/system/energy` (`/settings`) — updates tariff, budget, & building insulation.
///
/// # Errors
/// Returns [`ApiError`] (`400 Bad Request`) if payload omits all fields or fails bounds checks.
pub async fn put_system_energy(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    let payload = parse_json_object(&body)?;
    let updates = extract_energy_values(&payload)?;
    let (eff_ts, is_explicit) = extract_request_timestamp(Some(&payload), None, &headers)?;
    let (ts_opt, tz, live_sw) = (
        is_explicit.then_some(eff_ts),
        state.home_tz_name(),
        state.registry.get_live_switch_states(),
    );
    let res = state
        .db
        .run_blocking(move |db| apply_energy_setting_updates(&db, updates, ts_opt, &tz, &live_sw))
        .await
        .map_err(|e| ApiError::logged(e, &state.logger))?;
    state.registry.set_energy_summary(res.summary.clone());
    if res.insulation_applied {
        super::state_weather::sync_insulation_update(&state, res.ins_cfg.thermal_bridge_frsi).await;
    }
    let stale = !res.any_applied;
    let msg = if stale {
        "Stale system setting ignored"
    } else {
        "System settings updated"
    };
    Ok(api_success(
        build_energy_settings_payload(&res, Some(stale)),
        msg,
    ))
}

// =============================================================================
/// Builds the JSON payload returned by `GET` and `PUT /api/v1/system/energy` (`/settings`).
fn build_energy_settings_payload(
    res: &AppliedSystemSettings,
    ignored_stale: Option<bool>,
) -> Value {
    let mut obj = json!({
        SETTING_KEY_PRICE: res.price,
        SETTING_KEY_BASE_FEE: res.base_fee,
        SETTING_KEY_ANNUAL_BUDGET_KWH: res.budget_cfg.annual_budget_kwh,
        SETTING_KEY_BILLING_START_DATE: res.budget_cfg.billing_start_date,
        SETTING_KEY_BUDGET_TOLERANCE_PCT: res.budget_cfg.budget_tolerance_percent,
        SETTING_KEY_BUILDING_INSULATION_CLASS: res.ins_cfg.building_insulation_class,
        SETTING_KEY_THERMAL_BRIDGE_FRSI: res.ins_cfg.thermal_bridge_frsi,
        "currency": CURRENCY,
        "energy_summary": res.summary,
    });
    if let Some(stale) = ignored_stale
        && let Some(map) = obj.as_object_mut()
    {
        map.insert(String::from("ignored_stale"), json!(stale));
    }
    obj
}

// =============================================================================
/// `GET /api/v1/system/diagnostics` (`/ai-diagnostics`) — Universal Diagnostics Schema v1.0.
///
/// # Errors
/// Returns [`ApiError`] (`400 Bad Request`) if `range` or `limit` query parameters are invalid.
pub async fn get_system_diagnostics(
    State(state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> ApiResult<Response> {
    let query = parse_diagnostics_query(&params)?;
    let collector = DiagnosticsService::new(
        state.config_snapshot(),
        Some(state.db.clone()),
        Some(Arc::clone(&state.registry)),
        state.rules_engine.clone(),
        state.weather_service.clone(),
        Some(Arc::clone(&state.rate_limiter)),
        state.logger.clone(),
    );
    let mut report = collector
        .collect_report_async(query)
        .await
        .map_err(|e| ApiError::logged(e, &state.logger))?;
    if let Some(cfg_obj) = report
        .get_mut("config_sanitized")
        .and_then(Value::as_object_mut)
    {
        cfg_obj.remove("directories");
    }
    Ok(api_success(report, "System diagnostics report generated"))
}

// =============================================================================
/// Validates `range`, `limit`, and `device` query parameters for `/system/diagnostics`.
///
/// # Errors
/// Returns [`ApiError`] (`400 Bad Request`) if `range` or `limit` is malformed or out of bounds.
fn parse_diagnostics_query(params: &HashMap<String, String>) -> ApiResult<DiagnosticsQuery> {
    let range_raw = params.get("range").map_or(DEFAULT_RANGE, String::as_str);
    let range_str = validate_diagnostics_range(Some(range_raw))?.to_owned();
    let log_limit = match params.get("limit") {
        None => DEFAULT_LOG_LIMIT,
        Some(raw) => {
            let n = raw.trim().parse::<usize>().map_err(|_| {
                AppError::Validation("Parameter 'limit' must be an integer.".into())
            })?;
            if !(1..=MAX_LOG_LIMIT).contains(&n) {
                let msg = format!("Parameter 'limit' must be between 1 and {MAX_LOG_LIMIT}.");
                return Err(AppError::Validation(msg).into());
            }
            n
        }
    };
    let device = params
        .get("device")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Ok(DiagnosticsQuery {
        range: Some(range_str),
        limit: Some(log_limit),
        device,
    })
}

// =============================================================================
/// Parsed optional fields from `PUT /api/v1/system/energy` (`/settings`).
struct EnergySettingPatch {
    /// Optional working electricity tariff (`EUR/kWh`).
    price: Option<Value>,
    /// Optional monthly base fee (`EUR/month`).
    base_fee: Option<Value>,
    /// Optional annual house electricity budget (`kWh/year`).
    annual_budget: Option<Value>,
    /// Optional billing-year start date (`"MM-DD"`).
    billing_start: Option<Value>,
    /// Optional budget tolerance percentage (`%`).
    tolerance_pct: Option<Value>,
    /// Optional building insulation preset class (`"uninsulated_old"`..`"custom"`).
    insulation_class: Option<Value>,
    /// Optional `DIN 4108-2` thermal-bridge temperature factor (`0.40..=0.95`).
    thermal_bridge_frsi: Option<Value>,
}

/// Result returned by [`apply_energy_setting_updates`].
struct AppliedSystemSettings {
    /// Active working electricity tariff (`EUR/kWh`).
    price: f64,
    /// Active monthly base fee (`EUR/month`).
    base_fee: f64,
    /// Active annual house electricity budget configuration.
    budget_cfg: crate::core::energy_budget::EnergyBudgetConfig,
    /// Active building insulation class & thermal-bridge `f_Rsi`.
    ins_cfg: BuildingInsulationConfig,
    /// True if at least one setting update passed LWW checks.
    any_applied: bool,
    /// True if building insulation / `f_Rsi` was updated in this request.
    insulation_applied: bool,
    /// Recomputed house-wide energy summary.
    summary: Option<crate::core::energy_analytics::EnergySummary>,
}

// =============================================================================
/// Extracts optional tariff, budget, & building-insulation fields from `PUT /system/energy`.
///
/// # Errors
/// Returns [`ApiError`] (`400 Bad Request`) if none of the supported setting fields are provided.
fn extract_energy_values(payload: &Map<String, Value>) -> ApiResult<EnergySettingPatch> {
    let find = |keys: &[&str]| keys.iter().find_map(|k| payload.get(*k).cloned());
    let patch = EnergySettingPatch {
        price: find(PRICE_PAYLOAD_KEYS),
        base_fee: find(BASE_FEE_PAYLOAD_KEYS),
        annual_budget: find(ANNUAL_BUDGET_KEYS),
        billing_start: find(BILLING_START_DATE_KEYS),
        tolerance_pct: find(BUDGET_TOLERANCE_KEYS),
        insulation_class: find(INSULATION_CLASS_KEYS),
        thermal_bridge_frsi: find(THERMAL_BRIDGE_FRSI_KEYS),
    };
    if patch.price.is_none()
        && patch.base_fee.is_none()
        && patch.annual_budget.is_none()
        && patch.billing_start.is_none()
        && patch.tolerance_pct.is_none()
        && patch.insulation_class.is_none()
        && patch.thermal_bridge_frsi.is_none()
    {
        return Err(AppError::Validation(format!(
            "Missing system setting field: provide at least one of '{SETTING_KEY_PRICE}', '{SETTING_KEY_BASE_FEE}', '{SETTING_KEY_ANNUAL_BUDGET_KWH}', '{SETTING_KEY_BILLING_START_DATE}', '{SETTING_KEY_BUDGET_TOLERANCE_PCT}', '{SETTING_KEY_BUILDING_INSULATION_CLASS}', or '{SETTING_KEY_THERMAL_BRIDGE_FRSI}'"
        ))
        .into());
    }
    Ok(patch)
}

// =============================================================================
/// Loads current tariff, budget, building insulation, & stale-refreshed energy summary.
fn load_current_system_settings(
    db: &crate::db::Database,
    cached: Option<&crate::core::energy_analytics::EnergySummary>,
    tz_name: &str,
    live_sw: &HashMap<String, crate::models::registry::LiveSwitchTelemetry>,
) -> crate::core::error::AppResult<AppliedSystemSettings> {
    let stale = !db.is_cached_energy_summary_current(cached);
    let summary = stale
        .then(|| db.get_house_energy_summary(Some(tz_name), None, Some(live_sw)))
        .flatten();
    Ok(AppliedSystemSettings {
        price: db.get_electricity_price(),
        base_fee: db.get_electricity_base_fee(),
        budget_cfg: db.get_energy_budget_config(),
        ins_cfg: db.get_building_insulation_config(),
        any_applied: false,
        insulation_applied: false,
        summary,
    })
}

// =============================================================================
/// Applies parsed system setting patches on SQLite and recomputes the house summary.
///
/// # Errors
/// Returns [`AppError`] on validation bounds or SQLite errors.
fn apply_energy_setting_updates(
    db: &crate::db::Database,
    patch: EnergySettingPatch,
    ts_opt: Option<f64>,
    tz_name: &str,
    live_sw: &HashMap<String, crate::models::registry::LiveSwitchTelemetry>,
) -> crate::core::error::AppResult<AppliedSystemSettings> {
    let mut any_applied = apply_tariff_and_budget_patch(db, &patch, ts_opt)?;
    let mut insulation_applied = false;
    if patch.insulation_class.is_some() || patch.thermal_bridge_frsi.is_some() {
        let applied = db
            .set_building_insulation(
                patch.insulation_class.as_ref(),
                patch.thermal_bridge_frsi.as_ref(),
                ts_opt,
            )?
            .1;
        insulation_applied = applied;
        any_applied |= applied;
    }
    Ok(AppliedSystemSettings {
        price: db.get_electricity_price(),
        base_fee: db.get_electricity_base_fee(),
        budget_cfg: db.get_energy_budget_config(),
        ins_cfg: db.get_building_insulation_config(),
        any_applied,
        insulation_applied,
        summary: db.get_house_energy_summary(Some(tz_name), None, Some(live_sw)),
    })
}

// =============================================================================
/// Applies optional tariff and annual budget fields from `patch` on SQLite.
///
/// # Errors
/// Returns [`AppError`] on validation bounds or SQLite errors.
fn apply_tariff_and_budget_patch(
    db: &crate::db::Database,
    patch: &EnergySettingPatch,
    ts_opt: Option<f64>,
) -> crate::core::error::AppResult<bool> {
    let mut applied = false;
    if let Some(ref val) = patch.price {
        applied |= db.set_electricity_price(val, ts_opt)?.1;
    }
    if let Some(ref val) = patch.base_fee {
        applied |= db.set_electricity_base_fee(val, ts_opt)?.1;
    }
    if let Some(ref val) = patch.annual_budget {
        applied |= db.set_annual_budget_kwh(val, ts_opt)?.1;
    }
    if let Some(ref val) = patch.billing_start {
        applied |= db.set_billing_start_date(val, ts_opt)?.1;
    }
    if let Some(ref val) = patch.tolerance_pct {
        applied |= db.set_budget_tolerance_percent(val, ts_opt)?.1;
    }
    Ok(applied)
}

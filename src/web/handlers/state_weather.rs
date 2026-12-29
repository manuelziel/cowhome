//! State, Weather, History, & OpenAPI/Swagger documentation HTTP handlers.
//!
//! Serves `GET /api/v1/state`, `GET /api/v1/weather`, `GET /api/v1/history`,
//! `GET /api/v1/docs`, and `GET /api/v1/openapi.yaml`.

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use serde_json::{Value, json};

use crate::core::building_physics::BuildingInsulationConfig;
use crate::core::constants::embedded_assets::{OPENAPI_SPEC_YAML, SWAGGER_UI_HTML};
use crate::core::domain_constants::{
    analytics::history_defaults::{DEFAULT_LIMIT, DEFAULT_RANGE, MAX_LIMIT},
    automation::automation_defaults::{HUMIDITY_HYSTERESIS_PERCENT, HUMIDITY_THRESHOLD},
};
use crate::core::energy_analytics::EnergySummary;
use crate::core::error::AppError;
use crate::core::psychrometrics::{DevicePsychrometricsInput, compute_device_psychrometrics};
use crate::db::efficiency::AnalyticsContext;
use crate::db::history::HistoryQuery;
use crate::web::response::{ApiError, ApiResult, api_success};
use crate::web::state::AppState;

// =============================================================================
/// `GET /api/v1/state` — returns the complete Digital Twin, weather, efficiency, & energy summary.
///
/// # Errors
/// Returns [`ApiError`] if background SQLite cache population fails.
pub async fn get_state(State(state): State<Arc<AppState>>) -> ApiResult<Response> {
    let weather = state
        .weather_service
        .as_deref()
        .and_then(crate::services::weather::WeatherService::get_current_weather);
    let (temp_out, abs_out) = weather
        .as_ref()
        .map_or((None, None), |cw| cw.outdoor_psychrometrics());
    let (eff, energy, building_climate) = resolve_house_summaries(&state).await?;
    enrich_missing_device_psychrometrics(
        &state,
        temp_out,
        abs_out,
        building_climate.thermal_bridge_frsi,
    );
    let devices = state.registry.get_all_devices();
    let forecast = eff
        .as_ref()
        .and_then(|e| e.get("heating_forecast"))
        .cloned()
        .unwrap_or(Value::Null);
    Ok(api_success(
        json!({
            "devices": devices, "weather": weather, "heating_efficiency": eff,
            "heating_forecast": forecast, "energy_summary": energy,
            "building_climate": building_climate,
        }),
        "success",
    ))
}

// =============================================================================
/// Populates missing `DIN 4108-2` psychrometrics on humidity-bearing Digital Twin devices.
fn enrich_missing_device_psychrometrics(
    state: &AppState,
    temp_out: Option<f64>,
    abs_out: Option<f64>,
    house_frsi: f64,
) {
    for dev in state.registry.get_all_devices() {
        if dev.humidity.is_some() && dev.dew_point_c.is_none() {
            let eff_frsi = dev.active_thermal_bridge_frsi.unwrap_or(house_frsi);
            let psych = compute_device_psychrometrics(&DevicePsychrometricsInput {
                temp_in_c: extract_device_temp(&dev),
                rel_humidity_in_pct: dev.humidity,
                fallback_target_c: dev.as_thermostat().map(|t| t.temperature_target),
                temp_base_c: None,
                temp_out_c: temp_out,
                abs_out_gm3: abs_out,
                humidity_threshold: HUMIDITY_THRESHOLD,
                hysteresis_percent: HUMIDITY_HYSTERESIS_PERCENT,
                guard_active: dev.humidity_guard_active,
                rule_active: false,
                thermal_bridge_frsi: eff_frsi,
            });
            state
                .registry
                .mutate_device(&dev.ain, |d| d.apply_psychrometrics(psych));
        }
    }
}

// =============================================================================
/// Refreshes Digital Twin psychrometrics & triggers `RulesEngine` after a house `f_Rsi` change.
pub(super) async fn sync_insulation_update(state: &AppState, house_frsi: f64) {
    refresh_registry_psychrometrics_for_frsi(state, house_frsi);
    if let Some(ref eng) = state.rules_engine {
        eng.evaluate_now().await;
    }
}

// =============================================================================
/// Recomputes Digital Twin wall-humidity psychrometrics immediately after a house `f_Rsi` update.
fn refresh_registry_psychrometrics_for_frsi(state: &AppState, house_frsi: f64) {
    let (temp_out, abs_out) = state
        .weather_service
        .as_deref()
        .and_then(crate::services::weather::WeatherService::get_current_weather)
        .map_or((None, None), |cw| cw.outdoor_psychrometrics());
    for dev in state.registry.get_all_devices() {
        if dev.humidity.is_none() {
            continue;
        }
        let eff_frsi = dev.active_thermal_bridge_frsi.unwrap_or(house_frsi);
        let mut psych = compute_device_psychrometrics(&DevicePsychrometricsInput {
            temp_in_c: extract_device_temp(&dev).filter(|&t| t > 0.0),
            rel_humidity_in_pct: dev.humidity,
            fallback_target_c: dev.as_thermostat().map(|t| t.temperature_target),
            temp_base_c: None,
            temp_out_c: temp_out,
            abs_out_gm3: abs_out,
            humidity_threshold: HUMIDITY_THRESHOLD,
            hysteresis_percent: HUMIDITY_HYSTERESIS_PERCENT,
            guard_active: dev.humidity_guard_active,
            rule_active: false,
            thermal_bridge_frsi: eff_frsi,
        });
        if temp_out.is_some() && dev.ventilation_advice.is_some() {
            psych.ventilation_advice.clone_from(&dev.ventilation_advice);
        }
        state
            .registry
            .mutate_device(&dev.ain, |d| d.apply_psychrometrics(psych));
    }
}

// =============================================================================
/// Extracts measured indoor temperature (`°C`) from a thermostat or climate sensor.
fn extract_device_temp(dev: &crate::models::device::DeviceState) -> Option<f64> {
    dev.as_thermostat()
        .map(|t| t.temperature_current)
        .or_else(|| dev.as_sensor().and_then(|s| s.temperature_current))
}

// =============================================================================
/// Reads cached house efficiency, energy summaries, & building climate settings from SQLite.
///
/// # Errors
/// Returns [`ApiError`] if the blocking SQLite task fails.
async fn resolve_house_summaries(
    state: &AppState,
) -> ApiResult<(
    Option<Value>,
    Option<EnergySummary>,
    BuildingInsulationConfig,
)> {
    let cached_eff = state.registry.get_heating_efficiency();
    let cached_en = state.registry.get_energy_summary();
    let (daily_fc, live_out) = state.forecast_and_outdoor();
    let tz = state.home_tz_name();
    let live_t = state.registry.get_live_thermostat_targets();
    let live_sw = state.registry.get_live_switch_states();
    let (need_eff, en_probe) = (cached_eff.is_none(), cached_en.clone());
    let (db_eff, db_en, ins_cfg) = state
        .db
        .run_blocking(move |db| {
            let h_in = (&daily_fc[..], &live_t, live_out);
            let (eff, en) =
                load_fresh_house_summaries(&db, need_eff, en_probe.as_ref(), h_in, (&tz, &live_sw));
            Ok((eff, en, db.get_building_insulation_config()))
        })
        .await
        .map_err(|e| ApiError::logged(e, &state.logger))?;
    let eff = db_eff
        .inspect(|e| state.registry.set_heating_efficiency(Some(e.clone())))
        .or(cached_eff);
    let en = db_en
        .inspect(|s| state.registry.set_energy_summary(Some(s.clone())))
        .or(cached_en);
    Ok((eff, en, ins_cfg))
}

// =============================================================================
/// Queries missing or settings-stale house efficiency & energy summaries on SQLite.
fn load_fresh_house_summaries(
    db: &crate::db::Database,
    need_eff: bool,
    en_probe: Option<&EnergySummary>,
    (daily_fc, live_targets, live_out): (
        &[crate::core::heating_forecast::ForecastDayInput],
        &HashMap<String, f64>,
        Option<f64>,
    ),
    (tz_name, live_sw): (
        &str,
        &HashMap<String, crate::models::registry::LiveSwitchTelemetry>,
    ),
) -> (Option<Value>, Option<EnergySummary>) {
    let ctx = AnalyticsContext {
        since: None,
        range_str: None,
        daily_forecast: daily_fc,
        live_targets: Some(live_targets),
        live_outdoor_temp: live_out,
    };
    let eff = need_eff
        .then(|| db.get_house_heating_efficiency(&ctx))
        .flatten();
    let en = (!db.is_cached_energy_summary_current(en_probe))
        .then(|| db.get_house_energy_summary(Some(tz_name), None, Some(live_sw)))
        .flatten();
    (eff, en)
}

// =============================================================================
/// `GET /api/v1/weather` — returns cached current weather, 2h hourly slots, & 5-day forecast.
///
/// # Errors
/// Returns [`ApiError`] (`503 Service Unavailable`) if `weather_service` is not configured.
pub async fn get_weather(State(state): State<Arc<AppState>>) -> ApiResult<Response> {
    let Some(ref ws) = state.weather_service else {
        return Ok((
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(json!({
                "status": "error",
                "message": "Weather service is not configured or available",
                "code": StatusCode::SERVICE_UNAVAILABLE.as_u16(),
                "data": Value::Null,
            })),
        )
            .into_response());
    };
    let snap = ws.get_snapshot();
    Ok(api_success(
        serde_json::to_value(snap).unwrap_or_else(|_| json!({})),
        "success",
    ))
}

// =============================================================================
/// `GET /api/v1/history` — returns column-oriented time-series history and inline analytics.
///
/// # Errors
/// Returns [`ApiError`] (`400` / `404` / `503`) on invalid query params or unknown device/group.
pub async fn get_history(
    State(state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> ApiResult<Response> {
    let (device, since, limit, range_val) = parse_history_query_params(&params)?;
    let (daily_fc, live_out) = state.forecast_and_outdoor();
    let tz_name = state.home_tz_name();
    let live_targets = state.registry.get_live_thermostat_targets();
    let live_switches = state.registry.get_live_switch_states();

    let payload = state
        .db
        .run_blocking(move |db| {
            db.get_device_history(&HistoryQuery {
                ain: &device,
                since,
                range_str: Some(&range_val),
                limit,
                daily_forecast: &daily_fc,
                live_targets: Some(&live_targets),
                tz_name: Some(&tz_name),
                live_switches: Some(&live_switches),
                live_outdoor_temp: live_out,
            })
        })
        .await
        .map_err(|e| ApiError::logged(e, &state.logger))?;
    Ok(api_success(payload, "Historical data retrieved"))
}

// =============================================================================
/// Validates `device`, `since`, `limit`, and `range` query parameters for `GET /api/v1/history`.
///
/// # Errors
/// Returns [`ApiError`] (`400 Bad Request`) if `device` is missing or numeric bounds fail.
fn parse_history_query_params(
    params: &HashMap<String, String>,
) -> ApiResult<(String, Option<i64>, usize, String)> {
    let device = params
        .get("device")
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::Validation("Missing required query parameter: 'device'".into()))?
        .to_owned();
    let since = match params.get("since") {
        Some(raw) => {
            let v = raw
                .trim()
                .parse::<i64>()
                .ok()
                .filter(|&n| n >= 0)
                .ok_or_else(|| {
                    AppError::Validation(
                        "Query parameter 'since' must be a non-negative integer UNIX timestamp"
                            .into(),
                    )
                })?;
            Some(v)
        }
        None => None,
    };
    let limit = match params.get("limit") {
        Some(raw) => raw
            .trim()
            .parse::<usize>()
            .ok()
            .filter(|&n| n <= MAX_LIMIT)
            .ok_or_else(|| {
                AppError::Validation(format!(
                    "Query parameter 'limit' must be between 0 and {MAX_LIMIT} (0 = unlimited)"
                ))
            })?,
        None => DEFAULT_LIMIT,
    };
    let range_val = params
        .get("range")
        .map_or_else(|| DEFAULT_RANGE.to_owned(), |s| s.trim().to_owned());
    Ok((device, since, limit, range_val))
}

// =============================================================================
/// `GET /api/v1/docs` — serves the zero-secret `sessionStorage`-gated Swagger UI HTML shell.
pub async fn get_docs_ui() -> Response {
    Html(SWAGGER_UI_HTML).into_response()
}

// =============================================================================
/// `GET /api/v1/openapi.yaml` — serves the header-authenticated OpenAPI 3.0.3 YAML specification.
pub async fn get_openapi_spec() -> Response {
    let mut resp = OPENAPI_SPEC_YAML.into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/yaml; charset=utf-8"),
    );
    resp
}

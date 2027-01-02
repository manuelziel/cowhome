//! SQLite summary/snapshot loaders & twin helpers for [`super::energy_guard::EnergyGuardRule`].
//!
//! Separated from [`super::energy_guard`] so stateful daily cutoff/bypass transitions and
//! blocking SQLite pool queries each stay concise (`<= 500` lines per file, `<= 30` LOC).

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use chrono::DateTime;
use chrono_tz::Tz;
use serde_json::{Map, Value, json};

use super::chain::filter_target_list;
use super::runner::RulesEngine;
use super::scopes::{ScopeConfigMap, parse_feature_cfg};
use super::trace::RuleSet;
use crate::core::domain_constants::{
    analytics::{efficiency_defaults::TREND_RISING, energy_defaults::MONTH_DAYS},
    automation::{
        automation_defaults::{
            ENERGY_GUARD_PREWARN_RATIO, ENERGY_GUARD_STATUS_EXCEEDED, ENERGY_GUARD_STATUS_OK,
            ENERGY_GUARD_STATUS_TREND_WARNING, ENERGY_GUARD_STATUS_WARNING,
        },
        automation_identifiers::ENERGY_GUARD,
    },
    hardware::device_types,
};
use crate::core::energy_analytics::{
    EnergySummary, aggregate_energy_summaries, build_device_energy_summary,
};
use crate::core::error::AppError;
use crate::core::logger::Logger;
use crate::core::process::is_shutdown_requested;
use crate::core::psychrometrics::round_decimals;
use crate::core::time_util::normalize_ain;
use crate::db::Database;
use crate::models::automation::EnergyGuardConfig;
use crate::models::device::DeviceState;
use crate::models::registry::{LiveSwitchTelemetry, StateRegistry};
use crate::services::fritz::FritzAhaClient;

// =============================================================================
/// Resolves `device_type == "switch"` devices from `targets`.
#[must_use]
pub(super) fn collect_target_switches(
    targets: &[String],
    registry: &StateRegistry,
) -> Vec<DeviceState> {
    targets
        .iter()
        .filter_map(|ain| registry.get_device(ain))
        .filter(|d| d.device_type == device_types::SWITCH)
        .collect()
}

// =============================================================================
/// Fetches bounded-window [`EnergySummary`] (`1.5 d` daily cap, `31 d` trend) on the SQLite pool.
pub(super) async fn fetch_switch_energy_summary(
    db: &Database,
    ain: &str,
    span_days: f64,
    tz_name: &str,
    live_sw: &HashMap<String, LiveSwitchTelemetry>,
    logger: &Logger,
) -> Option<EnergySummary> {
    let ain_owned = ain.to_owned();
    let tz_owned = tz_name.to_owned();
    let live_clone = live_sw.clone();
    match db
        .run_blocking(move |d| {
            Ok(d.get_windowed_switch_energy_summary(
                &ain_owned,
                span_days,
                Some(&tz_owned),
                None,
                Some(&live_clone),
            ))
        })
        .await
    {
        Ok(res) => res,
        Err(err) => {
            logger.warning(&format!(
                "EnergyGuard failed querying energy summary for '{ain}': {err}"
            ));
            None
        }
    }
}

// =============================================================================
/// Loads the latest persisted `(state_map, timestamp)` snapshot for `ain` on the SQLite pool.
pub(super) async fn fetch_latest_switch_snapshot(
    db: &Database,
    ain: &str,
    logger: &Logger,
) -> Option<(Map<String, Value>, f64)> {
    let ain_owned = ain.to_owned();
    match db
        .run_blocking(move |d| {
            Ok(d.log_db_opt(
                "energy_guard_snapshot",
                d.get_latest_state_snapshot(&ain_owned),
            )
            .flatten())
        })
        .await
    {
        Ok(res) => res,
        Err(err) => {
            logger.warning(&format!(
                "EnergyGuard failed loading baseline snapshot for '{ain}': {err}"
            ));
            None
        }
    }
}

// =============================================================================
/// Loads bounded [`EnergySummary`] records for `switches`, summing `scope_today_kwh` & group trend.
pub(super) async fn fetch_scope_switch_summaries(
    switches: &[DeviceState],
    cfg: &EnergyGuardConfig,
    tz_name: &str,
    live_sw: &HashMap<String, LiveSwitchTelemetry>,
    db: &Database,
    logger: &Logger,
) -> (
    Vec<(DeviceState, EnergySummary)>,
    f64,
    Option<EnergySummary>,
) {
    let span_days = if cfg.max_daily_kwh > 0.0 {
        1.5
    } else {
        MONTH_DAYS + 1.0
    };
    let mut items = Vec::with_capacity(switches.len());
    let mut total_kwh = 0.0_f64;
    for dev in switches {
        if is_shutdown_requested() {
            break;
        }
        let sum = fetch_switch_energy_summary(db, &dev.ain, span_days, tz_name, live_sw, logger)
            .await
            .unwrap_or_else(|| {
                build_device_energy_summary(&dev.ain, &[], 0.0, 0.0, None, Some(tz_name))
            });
        total_kwh += sum.today_kwh.max(0.0);
        items.push((dev.clone(), sum));
    }
    let grp_trend = (cfg.max_daily_kwh <= 0.0 && items.len() > 1).then(|| {
        let only: Vec<EnergySummary> = items.iter().map(|(_, s)| s.clone()).collect();
        aggregate_energy_summaries(&only, 0.0, 0.0, "group")
    });
    (items, round_decimals(total_kwh, 3), grp_trend.flatten())
}

// =============================================================================
/// Classifies sub-limit consumption into `"warning"`, `"trend_warning"`, or `"ok"`.
///
/// When `max_daily_kwh > 0.0`, evaluates strictly against the configured daily cap
/// (`>= 90 %` -> `"warning"`, `< 90 %` -> `"ok"`) so rising 7d-vs-30d trends never
/// fire false warnings well below the user's cap. `"trend_warning"` applies only
/// in trend-only mode (`max_daily_kwh <= 0.0`).
#[must_use]
pub(super) fn classify_sub_limit_status(
    scope_today_kwh: f64,
    summary: &EnergySummary,
    cfg: &EnergyGuardConfig,
) -> &'static str {
    if cfg.max_daily_kwh > 0.0 {
        if scope_today_kwh >= cfg.max_daily_kwh * ENERGY_GUARD_PREWARN_RATIO {
            return ENERGY_GUARD_STATUS_WARNING;
        }
        return ENERGY_GUARD_STATUS_OK;
    }
    if summary.flat_forecast.trend_direction == TREND_RISING
        && summary.flat_forecast.trend_delta_percent > cfg.tolerance_percent
    {
        return ENERGY_GUARD_STATUS_TREND_WARNING;
    }
    ENERGY_GUARD_STATUS_OK
}

// =============================================================================
/// Updates `SwitchFields` `EnergyGuard` telemetry (and optional hold timer) on `registry`.
pub(super) fn update_switch_guard_twin(
    registry: &StateRegistry,
    ain: &str,
    today_kwh: f64,
    max_daily_kwh: Option<f64>,
    status: &str,
    manual_bypass: bool,
    hold_override: Option<Option<Instant>>,
) {
    registry.mutate_device(ain, |d| {
        if let Some(sw) = d.as_switch_mut() {
            sw.today_kwh = Some(today_kwh);
            sw.max_daily_kwh = max_daily_kwh;
            sw.energy_guard_status = Some(status.to_owned());
            sw.manual_bypass_active = Some(manual_bypass);
            if let Some(hold_opt) = hold_override {
                sw.state_hold_until = hold_opt;
            }
        }
    });
}

// =============================================================================
/// Clears all `EnergyGuard` Digital Twin fields (`today_kwh`, `max_daily_kwh`, status, bypass, hold).
pub(super) fn clear_switch_guard_twin(registry: &StateRegistry, ain: &str) {
    registry.mutate_device(ain, |d| {
        if let Some(sw) = d.as_switch_mut()
            && (sw.today_kwh.is_some()
                || sw.max_daily_kwh.is_some()
                || sw.energy_guard_status.is_some()
                || sw.manual_bypass_active.is_some()
                || sw.state_hold_until.is_some())
        {
            sw.today_kwh = None;
            sw.max_daily_kwh = None;
            sw.energy_guard_status = None;
            sw.manual_bypass_active = None;
            sw.state_hold_until = None;
        }
    });
}

// =============================================================================
/// Builds the per-scope `EnergyGuard` diagnostic decision trace JSON object.
#[must_use]
pub(super) fn build_energy_guard_trace_json(
    config: &EnergyGuardConfig,
    is_active: bool,
    targets: &[String],
    blocked_schedule_ains: &HashSet<String>,
    manual_bypass_day_by_ain: &HashMap<String, String>,
) -> Value {
    let norm_targets: HashSet<String> = targets.iter().map(|a| normalize_ain(a)).collect();
    let mut cutoff_ains: Vec<String> = norm_targets
        .intersection(blocked_schedule_ains)
        .cloned()
        .collect();
    cutoff_ains.sort();
    let mut bypass_ains: Vec<String> = norm_targets
        .iter()
        .filter(|n| manual_bypass_day_by_ain.contains_key(*n))
        .cloned()
        .collect();
    bypass_ains.sort();
    json!({
        "is_active": is_active,
        "max_daily_kwh": config.max_daily_kwh,
        "tolerance_percent": config.tolerance_percent,
        "action_on_limit": config.action_on_limit,
        "cutoff_ains": cutoff_ains,
        "manual_bypass_ains": bypass_ains,
    })
}

// =============================================================================
/// Borrowed per-switch evaluation context shared across `EnergyGuard` cutoff helpers.
pub(super) struct SwitchEvalCtx<'a> {
    /// Target switch device snapshot.
    pub dev: &'a DeviceState,
    /// Normalized switch AIN (`normalize_ain(&dev.ain)`).
    pub norm: &'a str,
    /// Active `EnergyGuard` scope configuration.
    pub cfg: &'a EnergyGuardConfig,
    /// Per-switch daily/rolling [`EnergySummary`].
    pub summary: &'a EnergySummary,
    /// Scope-level trend reference (`group` aggregate in trend-only mode, else `summary`).
    pub trend_summary: &'a EnergySummary,
    /// Summed daily kWh across all switches in the active scope.
    pub scope_today_kwh: f64,
    /// Current local calendar day (`"YYYY-MM-DD"`).
    pub local_day: &'a str,
}

impl<'a> SwitchEvalCtx<'a> {
    /// Creates a borrowed [`SwitchEvalCtx`] for `dev`.
    #[must_use]
    pub(super) fn new(
        dev: &'a DeviceState,
        norm: &'a str,
        cfg: &'a EnergyGuardConfig,
        summary: &'a EnergySummary,
        trend_summary: &'a EnergySummary,
        scope_today_kwh: f64,
        local_day: &'a str,
    ) -> Self {
        Self {
            dev,
            norm,
            cfg,
            summary,
            trend_summary,
            scope_today_kwh,
            local_day,
        }
    }
}

// =============================================================================
/// Sends `set_switch(false)` via AHA, returning `true` if cutoff succeeded.
pub(super) async fn send_switch_cutoff_command(
    ctx: &SwitchEvalCtx<'_>,
    registry: &StateRegistry,
    aha: &FritzAhaClient,
    logger: &Logger,
) -> bool {
    let (ain, name, cap) = (&ctx.dev.ain, &ctx.dev.name, ctx.cfg.max_daily_kwh);
    match aha.set_switch(ain, false).await {
        Ok(()) => {
            logger.info(&format!(
                "EnergyGuard [{name}]: daily limit {:.3}/{cap:.3} kWh reached -> turned OFF.",
                ctx.scope_today_kwh
            ));
            registry.mutate_device(ain, |d| {
                if let Some(sw) = d.as_switch_mut() {
                    sw.state = false;
                }
            });
            true
        }
        Err(AppError::Cancelled) => false,
        Err(err) => {
            logger.warning(&format!("EnergyGuard cutoff failed on {name}: {err}"));
            update_switch_guard_twin(
                registry,
                ain,
                ctx.summary.today_kwh,
                Some(cap),
                ENERGY_GUARD_STATUS_EXCEEDED,
                false,
                None,
            );
            false
        }
    }
}

impl RulesEngine {
    /// Runs `EnergyGuard` prior to `PowerSchedule` and invalidates midnight-released schedule slots.
    pub(super) async fn run_energy_guard_step(
        &self,
        rules: &mut RuleSet,
        configs: &ScopeConfigMap,
        targets: &[String],
        is_global: bool,
        now_dt: DateTime<Tz>,
    ) -> HashSet<String> {
        let (eg_on, eg_cfg) = parse_feature_cfg::<EnergyGuardConfig>(configs, ENERGY_GUARD);
        let scope_targets = if is_global {
            if eg_cfg.affected_devices.is_empty() {
                return HashSet::new();
            }
            filter_target_list(&eg_cfg.affected_devices, targets)
        } else {
            targets.to_vec()
        };
        let (blocked, released) = rules
            .energy_guard
            .evaluate_scope(
                &eg_cfg,
                eg_on,
                &scope_targets,
                &self.registry,
                &self.db,
                &self.aha,
                now_dt,
            )
            .await;
        if !released.is_empty() {
            rules.schedule.invalidate_devices(&released);
        }
        blocked
    }
}

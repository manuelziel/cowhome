//! Async background `RulesEngine` orchestrating CowHome's 7 smart automation rules.
//!
//! Evaluates `Global` -> `Group` -> `Standalone Device` -> `Global Fallback` scopes
//! under the Single-Authority Pattern (`"Group overrides Room"`), delegating the 5-tier
//! per-scope rule chain to `super::chain` and `super::chain_climate`.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use serde_json::{Value, json};
use tokio::sync::{Mutex, watch};

use super::chain::extract_group_members;
use super::scopes::{
    ScopeConfigMap, clear_reference_sensors, load_db_scopes, parse_feature_cfg,
    restore_unlinked_thermostats,
};
use super::trace::{
    RuleSet, build_cycle_evaluation_trace, resolve_device_schedule_slot,
    sync_thermostat_group_paused_reasons,
};
use crate::core::constants::service_defaults::{
    WORKER_MIN_SLEEP_SECS as MIN_SLEEP_SECS, WORKER_STARTUP_DELAY_SECS as STARTUP_DELAY_SECS,
};
use crate::core::domain_constants::{
    automation::{
        automation_defaults::ENGINE_INTERVAL_SECS,
        automation_identifiers::{
            APPARENT_TEMPERATURE, SCOPE_DEVICE, SCOPE_GLOBAL, SCOPE_GROUP, VACATION_MODE,
        },
    },
    hardware::device_types,
};
use crate::core::logger::Logger;
use crate::core::process::is_shutdown_requested;
use crate::core::time_util::{normalize_ain, resolve_home_tz};
use crate::db::Database;
use crate::db::efficiency::AnalyticsContext;
use crate::models::automation::{ApparentTemperatureConfig, VacationModeConfig};
use crate::models::registry::StateRegistry;
use crate::services::fritz::{FritzAhaClient, FritzTr064Client};
use crate::services::weather::WeatherService;
use crate::services::{is_stop_signaled, wait_or_stop};

/// Startup wait attempts (`10` × `2 s`) for `FritzPollingWorker` to populate `StateRegistry`.
const STARTUP_WAIT_ATTEMPTS: u32 = 10;

// =============================================================================
/// Async `RulesEngine` shared across `axum` handlers, CLI, and daemon tasks.
#[derive(Debug)]
pub struct RulesEngine {
    /// Serialized rule set guarded by an async mutex so `evaluate_now` & overrides never race.
    pub(super) rules: Mutex<RuleSet>,
    /// Evaluation interval in seconds (hot-reloadable on `SIGHUP`).
    interval_secs: AtomicU64,
    /// SQLite database handle.
    pub(super) db: Database,
    /// Digital Twin state registry.
    pub(super) registry: Arc<StateRegistry>,
    /// FritzBox AHA HTTP client.
    pub(super) aha: Arc<FritzAhaClient>,
    /// FritzBox TR-064 SOAP client.
    pub(super) tr064: Arc<FritzTr064Client>,
    /// Optional Open-Meteo weather client.
    pub(super) weather_service: Option<Arc<WeatherService>>,
    /// Most recent structured evaluation trace for `/system/diagnostics` & `/system/ai-diagnostics`.
    last_trace: RwLock<Value>,
    /// Application logger.
    pub(super) logger: Logger,
}

impl RulesEngine {
    /// Creates a new [`RulesEngine`] instance.
    #[must_use]
    pub fn new(
        interval_secs: u64,
        db: Database,
        registry: Arc<StateRegistry>,
        aha: Arc<FritzAhaClient>,
        tr064: Arc<FritzTr064Client>,
        weather_service: Option<Arc<WeatherService>>,
        logger: Logger,
    ) -> Self {
        let rules = RuleSet::new(&logger);
        Self {
            rules: Mutex::new(rules),
            interval_secs: AtomicU64::new(interval_secs.max(MIN_SLEEP_SECS)),
            db,
            registry,
            aha,
            tr064,
            weather_service,
            last_trace: RwLock::new(json!({})),
            logger,
        }
    }

    /// Hot-reloads the `RulesEngine` evaluation interval on `SIGHUP`.
    pub fn reconfigure(&self, interval_secs: u64) {
        self.interval_secs
            .store(interval_secs.max(MIN_SLEEP_SECS), Ordering::Relaxed);
    }

    /// Returns a cloned JSON snapshot of the most recent evaluation cycle trace.
    #[must_use]
    pub fn get_last_evaluation_trace(&self) -> Value {
        self.last_trace
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| json!({}))
    }

    /// Triggers an immediate serialized rule evaluation cycle across all scopes.
    pub async fn evaluate_now(&self) {
        let mut guard = self.rules.lock().await;
        self.evaluate_all_scopes(&mut guard).await;
    }

    /// Clears all cached `HeatingSchedule` slots and `AdaptiveStart` latches.
    pub async fn invalidate_schedule_cache(&self) {
        let mut guard = self.rules.lock().await;
        guard.schedule.invalidate_all();
        let all_ains: Vec<String> = self
            .registry
            .get_all_devices()
            .into_iter()
            .map(|d| d.ain)
            .collect();
        guard
            .adaptive_start
            .clear_devices(&all_ains, false, Some(&self.registry));
    }

    /// Invalidates cached schedule & pre-heat state for a specific `(scope_type, scope_id)`.
    pub async fn invalidate_schedule_scope(&self, scope_type: &str, scope_id: &str) {
        let mut guard = self.rules.lock().await;
        if scope_type == SCOPE_GROUP && !scope_id.is_empty() {
            let members = self.fetch_group_members_for_invalidation(scope_id).await;
            guard.schedule.invalidate_devices(&members);
            guard
                .adaptive_start
                .clear_devices(&members, false, Some(&self.registry));
        } else if scope_type == SCOPE_DEVICE && !scope_id.is_empty() {
            let slice = [scope_id.to_owned()];
            guard.schedule.invalidate_devices(&slice);
            guard
                .adaptive_start
                .clear_devices(&slice, false, Some(&self.registry));
        } else {
            guard.schedule.invalidate_all();
            let all_ains: Vec<String> = self
                .registry
                .get_all_devices()
                .into_iter()
                .map(|d| d.ain)
                .collect();
            guard
                .adaptive_start
                .clear_devices(&all_ains, false, Some(&self.registry));
        }
    }

    /// Queries member AINs for `group_id` on the blocking SQLite pool, logging any failure.
    async fn fetch_group_members_for_invalidation(&self, group_id: &str) -> Vec<String> {
        let sid = group_id.to_owned();
        let res = self
            .db
            .run_blocking(move |d| {
                Ok(
                    d.log_db_opt("get_software_group", d.get_software_group(&sid))
                        .flatten(),
                )
            })
            .await;
        match res {
            Ok(grp) => extract_group_members(grp.as_ref()),
            Err(err) => {
                self.logger.warning(&format!(
                    "Failed querying group '{group_id}' during cache invalidation: {err}"
                ));
                Vec::new()
            }
        }
    }

    /// Synchronizes manual user override state on `ains` against their active `HeatingSchedule` slot.
    pub async fn notify_manual_override(&self, ains: &[String]) {
        let mut guard = self.rules.lock().await;
        guard
            .adaptive_start
            .record_manual_override(ains, Some(&self.registry));
        let now_dt = self.now_local();
        let local_day = now_dt.format("%Y-%m-%d").to_string();
        for ain in ains {
            self.apply_single_manual_override(&mut guard, ain, now_dt, &local_day)
                .await;
        }
    }

    /// Updates `HumidityControl`, `PresenceProfiling`, `EnergyGuard`, and `HeatingSchedule` for `ain`.
    async fn apply_single_manual_override(
        &self,
        guard: &mut RuleSet,
        ain: &str,
        now_dt: DateTime<Tz>,
        local_day: &str,
    ) {
        let dev = self.registry.get_device(ain);
        let slot = resolve_device_schedule_slot(ain, &self.db, &self.registry, now_dt).await;
        let slot_ref = slot.as_ref().map(|(s, t)| (s.as_str(), *t));
        if let Some(ref d) = dev {
            if let Some(target_c) = d.as_thermostat().map(|t| t.temperature_target) {
                guard
                    .humidity
                    .record_manual_override(&d.ain, target_c, slot_ref);
                guard
                    .presence
                    .record_manual_override(&d.ain, slot_ref.map(|(s, _)| s));
            }
            if let Some(sw) = d.as_switch() {
                guard.energy_guard.record_manual_switch_state(
                    &d.ain,
                    sw.state,
                    local_day,
                    &self.registry,
                );
            }
        }
        guard
            .schedule
            .sync_manual_override(ain, dev.as_ref(), slot_ref);
    }

    /// Runs the background periodic evaluation loop until `shutdown_rx` signals `true`.
    pub async fn run_loop(self: Arc<Self>, mut shutdown_rx: watch::Receiver<bool>) {
        let iv = self.interval_secs.load(Ordering::Relaxed);
        self.logger
            .info(&format!("Starting RulesEngine (Interval: {iv}s)..."));
        if !self.wait_for_initial_devices(&mut shutdown_rx).await {
            self.logger.info("RulesEngine stopped.");
            return;
        }
        loop {
            if is_stop_signaled(Some(&shutdown_rx)) {
                break;
            }
            let started = Instant::now();
            self.logger.debug("Starting rule evaluation cycle...");
            self.evaluate_now().await;
            if is_stop_signaled(Some(&shutdown_rx)) {
                break;
            }
            let interval = self
                .interval_secs
                .load(Ordering::Relaxed)
                .max(ENGINE_INTERVAL_SECS.min(MIN_SLEEP_SECS));
            let sleep_secs = interval
                .saturating_sub(started.elapsed().as_secs())
                .max(MIN_SLEEP_SECS);
            if wait_or_stop(&mut shutdown_rx, Duration::from_secs(sleep_secs)).await {
                break;
            }
        }
        self.logger.info("RulesEngine stopped.");
    }

    /// Waits up to `STARTUP_WAIT_ATTEMPTS` for `FritzPollingWorker` to populate `StateRegistry`.
    async fn wait_for_initial_devices(&self, shutdown_rx: &mut watch::Receiver<bool>) -> bool {
        let mut attempts = 0_u32;
        while !is_stop_signaled(Some(shutdown_rx))
            && self.registry.get_all_devices().is_empty()
            && attempts < STARTUP_WAIT_ATTEMPTS
        {
            if wait_or_stop(shutdown_rx, Duration::from_secs(STARTUP_DELAY_SECS)).await {
                return false;
            }
            attempts += 1;
        }
        !is_stop_signaled(Some(shutdown_rx))
    }

    /// Resolves current local wall-clock [`DateTime<Tz>`] in the home IANA timezone.
    #[must_use]
    pub fn now_local(&self) -> DateTime<Tz> {
        let tz = match &self.weather_service {
            Some(ws) => ws.get_tz(),
            None => {
                let fallback = self.db.default_timezone();
                resolve_home_tz(Some(&fallback))
            }
        };
        Utc::now().with_timezone(&tz)
    }

    /// Evaluates Global Guards, Group Scopes, Standalone Devices, and Global Fallbacks.
    async fn evaluate_all_scopes(&self, rules: &mut RuleSet) {
        if is_shutdown_requested() {
            return;
        }
        let (groups, devs, glob, house_frsi) = load_db_scopes(&self.db, &self.logger).await;
        if is_shutdown_requested() {
            return;
        }
        rules.weather.last_suppressed_ains.clear();
        rules.presence.begin_cycle();
        rules.energy_guard.begin_cycle();
        rules.humidity.begin_cycle(house_frsi);
        let expired = rules
            .humidity
            .check_expired_boosts(&self.registry, &self.aha, None)
            .await;
        self.invalidate_released_boost_slots(rules, &expired);
        let vac = self.evaluate_global_guards(rules, &glob).await;
        let traces = if is_shutdown_requested() {
            None
        } else {
            self.evaluate_scoped_tiers(rules, &groups, &devs, glob, &vac)
                .await
        };
        match traces {
            Some(st) if !is_shutdown_requested() => {
                self.finalize_evaluation_cycle(rules, &groups, &vac, st)
                    .await;
            }
            _ => rules.presence.end_cycle(),
        }
    }

    /// Evaluates Group, Device, and Global Fallback tiers, returning `None` if interrupted.
    async fn evaluate_scoped_tiers(
        &self,
        rules: &mut RuleSet,
        groups: &[Value],
        devs: &HashMap<String, Value>,
        glob: ScopeConfigMap,
        vac: &HashSet<String>,
    ) -> Option<Vec<Value>> {
        let mut traces = Vec::new();
        let mut managed = self
            .evaluate_group_scopes(rules, groups, &glob, vac, &mut traces)
            .await;
        self.evaluate_device_scopes(rules, devs, &glob, vac, &mut managed, &mut traces)
            .await;
        if is_shutdown_requested() {
            return None;
        }
        let unmanaged = self.collect_unmanaged_thermostats(&managed);
        let id = SCOPE_GLOBAL;
        self.evaluate_scope_chain(rules, glob, &unmanaged, vac, true, id, id, &mut traces)
            .await;
        Some(traces)
    }

    /// Invalidates cached `HeatingSchedule` slots for expired boosts without manual overrides.
    fn invalidate_released_boost_slots(&self, rules: &mut RuleSet, expired_ains: &[String]) {
        let released: Vec<String> = expired_ains
            .iter()
            .filter(|ain| !rules.schedule.is_manual_override_active(ain))
            .cloned()
            .collect();
        if !released.is_empty() {
            rules.schedule.invalidate_devices(&released);
        }
    }

    /// Collects ungrouped thermostats without an explicit `device` scope for global fallback.
    fn collect_unmanaged_thermostats(&self, managed: &HashSet<String>) -> Vec<String> {
        self.registry
            .get_all_devices()
            .into_iter()
            .filter(|d| {
                !managed.contains(&normalize_ain(&d.ain))
                    && matches!(
                        d.device_type.as_str(),
                        device_types::THERMOSTAT | device_types::THERMOSTAT_GROUP
                    )
            })
            .map(|d| d.ain)
            .collect()
    }

    /// Syncs group paused reasons, unlinked calibrations, house efficiency, & cycle trace.
    async fn finalize_evaluation_cycle(
        &self,
        rules: &mut RuleSet,
        groups: &[Value],
        vacation_locked: &HashSet<String>,
        scope_traces: Vec<Value>,
    ) {
        let eg_released = rules.energy_guard.finish_cycle(&self.registry);
        if !eg_released.is_empty() {
            rules.schedule.invalidate_devices(&eg_released);
        }
        rules.humidity.finish_cycle(&self.registry);
        sync_thermostat_group_paused_reasons(groups, &self.registry);
        restore_unlinked_thermostats(
            &rules.apparent_temp,
            &self.registry,
            self.weather_service.as_deref(),
            &self.aha,
            rules.humidity.effective_house_frsi(),
        )
        .await;
        self.update_house_heating_efficiency().await;

        let trace = build_cycle_evaluation_trace(
            rules,
            vacation_locked,
            scope_traces,
            &self.registry,
            self.now_local(),
        );
        if let Ok(mut g) = self.last_trace.write() {
            *g = trace;
        }
        rules.presence.end_cycle();
    }

    /// Evaluates house-wide `VacationMode` guard and global `ApparentTemperature` enrichment.
    async fn evaluate_global_guards(
        &self,
        rules: &mut RuleSet,
        global_configs: &ScopeConfigMap,
    ) -> HashSet<String> {
        clear_reference_sensors(&self.registry, &self.db).await;
        let (app_on, app_cfg) =
            parse_feature_cfg::<ApparentTemperatureConfig>(global_configs, APPARENT_TEMPERATURE);
        if app_on {
            rules.apparent_temp.enrich_only(&app_cfg, &self.registry);
        }
        let (vac_on, vac_cfg) =
            parse_feature_cfg::<VacationModeConfig>(global_configs, VACATION_MODE);
        if !vac_on {
            return HashSet::new();
        }
        rules
            .vacation
            .evaluate(&vac_cfg, &self.registry, &self.aha, &self.db)
            .await;
        rules.vacation.locked_ains.clone()
    }

    /// Refreshes cached house-wide `heating_efficiency` (+ 5-day forecast) in `StateRegistry`.
    async fn update_house_heating_efficiency(&self) {
        let (daily_fc, live_out) = match &self.weather_service {
            Some(ws) => {
                let snap = ws.get_snapshot();
                if snap.is_fresh(crate::core::time_util::now_epoch_f64()) {
                    let out_t = snap.current.as_ref().and_then(|c| c.temperature);
                    (snap.to_forecast_inputs(), out_t)
                } else {
                    (Vec::new(), None)
                }
            }
            None => (Vec::new(), None),
        };
        let live_targets = self.registry.get_live_thermostat_targets();
        if let Ok(eff) = self
            .db
            .run_blocking(move |d| {
                let ctx = AnalyticsContext {
                    since: None,
                    range_str: None,
                    daily_forecast: &daily_fc,
                    live_targets: Some(&live_targets),
                    live_outdoor_temp: live_out,
                };
                Ok(d.get_house_heating_efficiency(&ctx))
            })
            .await
        {
            self.registry.set_heating_efficiency(eff);
        }
    }
}

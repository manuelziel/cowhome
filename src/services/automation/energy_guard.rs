//! Smart-plug & switch-group `EnergyGuard` rule (daily kWh cap, trend warning & same-day bypass).
//!
//! Evaluates **before** `PowerSchedule` (`HeatingSchedule` on switches) so an auto-cutoff
//! plug stays off until `00:00` local midnight unless the user deliberately re-enables it
//! via app or physical socket button (`manual_bypass_active = true`), protected against
//! DECT-ULE radio poll lag via monotonic [`Instant`] hold timers.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use chrono::DateTime;
use chrono_tz::Tz;
use serde_json::Value;

use super::energy_guard_helpers::{
    SwitchEvalCtx, build_energy_guard_trace_json, classify_sub_limit_status,
    clear_switch_guard_twin, collect_target_switches, fetch_latest_switch_snapshot,
    fetch_scope_switch_summaries, send_switch_cutoff_command, update_switch_guard_twin,
};
use crate::core::domain_constants::{
    automation::{
        automation_defaults::{
            ENERGY_ACTION_TURN_OFF, ENERGY_GUARD_STATUS_CUTOFF_ACTIVE,
            ENERGY_GUARD_STATUS_EXCEEDED, ENERGY_GUARD_STATUS_MANUAL_BYPASS,
        },
        sync_defaults::TARGET_HOLD_SECONDS,
    },
    hardware::device_capabilities,
};
use crate::core::logger::Logger;
use crate::core::process::is_shutdown_requested;
use crate::core::time_util::{normalize_ain, now_epoch_f64, resolve_local_midnight_ts};
use crate::db::Database;
use crate::models::automation::EnergyGuardConfig;
use crate::models::device::DeviceState;
use crate::models::registry::StateRegistry;
use crate::services::fritz::FritzAhaClient;

// =============================================================================
/// Stateful per-switch daily kWh & trend energy guard (`EnergyGuard`).
#[derive(Debug)]
pub struct EnergyGuardRule {
    /// Local calendar day (`"YYYY-MM-DD"`) when auto-cutoff first tripped per normalized AIN.
    tripped_day_by_ain: HashMap<String, String>,
    /// Local calendar day (`"YYYY-MM-DD"`) when user manually bypassed cutoff per normalized AIN.
    manual_bypass_day_by_ain: HashMap<String, String>,
    /// Normalized switch AINs currently blocked from `PowerSchedule` re-ON today.
    blocked_schedule_ains: HashSet<String>,
    /// Monotonic DECT-ULE radio grace deadlines suppressing stale `<state>1</state>` poll echos.
    cutoff_hold_until: HashMap<String, Instant>,
    /// Normalized switch AINs confirmed `state == false` at least once since daily cutoff.
    cutoff_off_confirmed: HashSet<String>,
    /// Local calendar day (`"YYYY-MM-DD"`) already checked for SQLite restart rehydration per AIN.
    hydrated_day_by_ain: HashMap<String, String>,
    /// Normalized switch AINs actively evaluated by an enabled `EnergyGuard` scope in this cycle.
    cycle_active_ains: HashSet<String>,
    /// Application logger.
    logger: Logger,
}

impl EnergyGuardRule {
    /// Creates a new [`EnergyGuardRule`].
    #[must_use]
    pub fn new(logger: Logger) -> Self {
        Self {
            tripped_day_by_ain: HashMap::new(),
            manual_bypass_day_by_ain: HashMap::new(),
            blocked_schedule_ains: HashSet::new(),
            cutoff_hold_until: HashMap::new(),
            cutoff_off_confirmed: HashSet::new(),
            hydrated_day_by_ain: HashMap::new(),
            cycle_active_ains: HashSet::new(),
            logger,
        }
    }

    /// Resets per-cycle tracking of switches covered by an active `EnergyGuard` scope.
    pub fn begin_cycle(&mut self) {
        self.cycle_active_ains.clear();
    }

    /// Releases orphaned `EnergyGuard` locks and twin fields on switches removed from active scopes.
    pub fn finish_cycle(&mut self, registry: &StateRegistry) -> Vec<String> {
        let unmanaged: Vec<DeviceState> = registry
            .get_all_devices()
            .into_iter()
            .filter(|d| {
                d.device_type == crate::core::domain_constants::hardware::device_types::SWITCH
                    && !self.cycle_active_ains.contains(&normalize_ain(&d.ain))
            })
            .collect();
        self.clear_inactive_switches(&unmanaged, registry)
    }

    /// Returns normalized switch AINs currently held off by `EnergyGuard` cutoff.
    #[must_use]
    pub fn active_cutoff_ains(&self) -> &HashSet<String> {
        &self.blocked_schedule_ains
    }

    /// Returns normalized switch AINs currently running under a same-day manual bypass.
    #[must_use]
    pub fn active_manual_bypass_ains(&self) -> HashSet<String> {
        self.manual_bypass_day_by_ain.keys().cloned().collect()
    }

    /// Synchronizes manual switch ON/OFF commands (`set_switch` / `toggle_switch`) on tripped plugs.
    pub fn record_manual_switch_state(
        &mut self,
        ain: &str,
        is_on: bool,
        local_day: &str,
        registry: &StateRegistry,
    ) {
        let norm = normalize_ain(ain);
        self.cutoff_hold_until.remove(&norm);
        if self.tripped_day_by_ain.get(&norm).map(String::as_str) != Some(local_day) {
            return;
        }
        let status = if is_on {
            self.manual_bypass_day_by_ain
                .insert(norm.clone(), local_day.to_owned());
            self.blocked_schedule_ains.remove(&norm);
            ENERGY_GUARD_STATUS_MANUAL_BYPASS
        } else {
            self.manual_bypass_day_by_ain.remove(&norm);
            self.cutoff_off_confirmed.insert(norm.clone());
            self.blocked_schedule_ains.insert(norm);
            ENERGY_GUARD_STATUS_CUTOFF_ACTIVE
        };
        registry.mutate_device(ain, |d| {
            if let Some(sw) = d.as_switch_mut() {
                sw.energy_guard_status = Some(status.to_owned());
                sw.manual_bypass_active = Some(is_on);
                sw.state_hold_until = None;
            }
        });
    }

    /// Evaluates `EnergyGuard`, returning `(blocked_schedule_ains, midnight_released_ains)`.
    #[allow(clippy::too_many_arguments)]
    pub async fn evaluate_scope(
        &mut self,
        config: &EnergyGuardConfig,
        is_active: bool,
        targets: &[String],
        registry: &StateRegistry,
        db: &Database,
        aha: &FritzAhaClient,
        now_dt: DateTime<Tz>,
    ) -> (HashSet<String>, Vec<String>) {
        let local_day = now_dt.format("%Y-%m-%d").to_string();
        let mut released = self.evict_stale_day_entries(&local_day);
        let switch_devs = collect_target_switches(targets, registry);
        if switch_devs.is_empty() {
            return (HashSet::new(), released);
        }
        if !is_active {
            released.extend(self.clear_inactive_switches(&switch_devs, registry));
            return (HashSet::new(), released);
        }
        let tz = now_dt.timezone().name();
        let blocked = self
            .evaluate_active_switches(&switch_devs, config, &local_day, tz, registry, db, aha)
            .await;
        (blocked, released)
    }

    /// Fetches scope switch summaries and evaluates each switch against summed `scope_today_kwh`.
    #[allow(clippy::too_many_arguments)]
    async fn evaluate_active_switches(
        &mut self,
        switches: &[DeviceState],
        cfg: &EnergyGuardConfig,
        local_day: &str,
        tz_name: &str,
        registry: &StateRegistry,
        db: &Database,
        aha: &FritzAhaClient,
    ) -> HashSet<String> {
        for dev in switches {
            self.cycle_active_ains.insert(normalize_ain(&dev.ain));
        }
        let live = registry.get_live_switch_states();
        let (items, sum_kwh, grp_trend) =
            fetch_scope_switch_summaries(switches, cfg, tz_name, &live, db, &self.logger).await;
        let mut blocked = HashSet::new();
        for (dev, summary) in &items {
            if is_shutdown_requested() {
                break;
            }
            let norm = normalize_ain(&dev.ain);
            let trend_ref = grp_trend.as_ref().unwrap_or(summary);
            let ctx = SwitchEvalCtx::new(dev, &norm, cfg, summary, trend_ref, sum_kwh, local_day);
            if let Some(a) = self
                .evaluate_single_switch(&ctx, tz_name, registry, db, aha)
                .await
            {
                blocked.insert(a);
            }
        }
        blocked
    }

    /// Builds the per-scope `EnergyGuard` diagnostic decision trace JSON object.
    #[must_use]
    pub fn describe_scope_trace(
        &self,
        config: &EnergyGuardConfig,
        is_active: bool,
        targets: &[String],
    ) -> Value {
        build_energy_guard_trace_json(
            config,
            is_active,
            targets,
            &self.blocked_schedule_ains,
            &self.manual_bypass_day_by_ain,
        )
    }

    /// Evicts entries from previous calendar days (`00:00` reset), returning released AINs.
    fn evict_stale_day_entries(&mut self, local_day: &str) -> Vec<String> {
        let released: Vec<String> = self
            .tripped_day_by_ain
            .iter()
            .filter(|&(_, day)| day != local_day)
            .map(|(ain, _)| ain.clone())
            .collect();
        for ain in &released {
            self.tripped_day_by_ain.remove(ain);
            self.manual_bypass_day_by_ain.remove(ain);
            self.blocked_schedule_ains.remove(ain);
            self.cutoff_hold_until.remove(ain);
            self.cutoff_off_confirmed.remove(ain);
        }
        self.manual_bypass_day_by_ain
            .retain(|_, day| day == local_day);
        self.hydrated_day_by_ain.retain(|_, day| day == local_day);
        released
    }

    /// Clears guard maps and twin telemetry when `EnergyGuard` is disabled, returning released AINs.
    fn clear_inactive_switches(
        &mut self,
        switches: &[DeviceState],
        registry: &StateRegistry,
    ) -> Vec<String> {
        let mut released = Vec::new();
        for dev in switches {
            let norm = normalize_ain(&dev.ain);
            if self.blocked_schedule_ains.remove(&norm) {
                released.push(norm.clone());
            }
            self.tripped_day_by_ain.remove(&norm);
            self.manual_bypass_day_by_ain.remove(&norm);
            self.cutoff_hold_until.remove(&norm);
            self.cutoff_off_confirmed.remove(&norm);
            clear_switch_guard_twin(registry, &dev.ain);
        }
        released
    }

    /// Rehydrates same-day `cutoff_active` / `manual_bypass` state from SQLite after a daemon restart.
    async fn hydrate_switch_if_needed(
        &mut self,
        dev: &DeviceState,
        norm: &str,
        local_day: &str,
        tz_name: &str,
        db: &Database,
    ) {
        if self.hydrated_day_by_ain.get(norm).map(String::as_str) == Some(local_day) {
            return;
        }
        self.hydrated_day_by_ain
            .insert(norm.to_owned(), local_day.to_owned());
        if self.tripped_day_by_ain.contains_key(norm) {
            return;
        }
        let midnight_ts = resolve_local_midnight_ts(now_epoch_f64(), Some(tz_name));
        let Some((snap, ts)) = fetch_latest_switch_snapshot(db, &dev.ain, &self.logger).await
        else {
            return;
        };
        if ts < midnight_ts {
            return;
        }
        let st = snap.get("energy_guard_status").and_then(Value::as_str);
        let bypassed = snap.get("manual_bypass_active").and_then(Value::as_bool) == Some(true)
            || st == Some(ENERGY_GUARD_STATUS_MANUAL_BYPASS);
        if bypassed {
            self.tripped_day_by_ain
                .insert(norm.to_owned(), local_day.to_owned());
            self.manual_bypass_day_by_ain
                .insert(norm.to_owned(), local_day.to_owned());
        } else if st == Some(ENERGY_GUARD_STATUS_CUTOFF_ACTIVE) {
            self.tripped_day_by_ain
                .insert(norm.to_owned(), local_day.to_owned());
            self.cutoff_off_confirmed.insert(norm.to_owned());
            self.blocked_schedule_ains.insert(norm.to_owned());
        }
    }

    /// Evaluates one switch against summed scope daily kWh & trend rules, returning its normalized AIN if locked.
    async fn evaluate_single_switch(
        &mut self,
        ctx: &SwitchEvalCtx<'_>,
        tz_name: &str,
        registry: &StateRegistry,
        db: &Database,
        aha: &FritzAhaClient,
    ) -> Option<String> {
        self.hydrate_switch_if_needed(ctx.dev, ctx.norm, ctx.local_day, tz_name, db)
            .await;
        if ctx.cfg.max_daily_kwh > 0.0 && ctx.scope_today_kwh >= ctx.cfg.max_daily_kwh {
            return self.handle_limit_exceeded(ctx, registry, aha).await;
        }
        self.tripped_day_by_ain.remove(ctx.norm);
        self.manual_bypass_day_by_ain.remove(ctx.norm);
        self.blocked_schedule_ains.remove(ctx.norm);
        self.cutoff_hold_until.remove(ctx.norm);
        self.cutoff_off_confirmed.remove(ctx.norm);
        let status = classify_sub_limit_status(ctx.scope_today_kwh, ctx.trend_summary, ctx.cfg);
        let cap_opt = (ctx.cfg.max_daily_kwh > 0.0).then_some(ctx.cfg.max_daily_kwh);
        update_switch_guard_twin(
            registry,
            &ctx.dev.ain,
            ctx.summary.today_kwh,
            cap_opt,
            status,
            false,
            None,
        );
        None
    }

    /// Handles daily kWh limit exceedance with edge-triggered cutoff and same-day manual bypass.
    async fn handle_limit_exceeded(
        &mut self,
        ctx: &SwitchEvalCtx<'_>,
        registry: &StateRegistry,
        aha: &FritzAhaClient,
    ) -> Option<String> {
        let can_switch = ctx.dev.capabilities.is_empty()
            || ctx
                .dev
                .capabilities
                .iter()
                .any(|c| c == device_capabilities::SWITCH);
        if ctx.cfg.action_on_limit != ENERGY_ACTION_TURN_OFF || !can_switch {
            self.blocked_schedule_ains.remove(ctx.norm);
            update_switch_guard_twin(
                registry,
                &ctx.dev.ain,
                ctx.summary.today_kwh,
                Some(ctx.cfg.max_daily_kwh),
                ENERGY_GUARD_STATUS_EXCEEDED,
                false,
                None,
            );
            return None;
        }
        if self.tripped_day_by_ain.get(ctx.norm).map(String::as_str) != Some(ctx.local_day) {
            return self.dispatch_initial_cutoff(ctx, registry, aha).await;
        }
        self.handle_already_tripped_switch(ctx, registry, aha).await
    }

    /// Performs the one-shot daily cutoff (`set_switch(false)`) with monotonic DECT-ULE hold.
    async fn dispatch_initial_cutoff(
        &mut self,
        ctx: &SwitchEvalCtx<'_>,
        registry: &StateRegistry,
        aha: &FritzAhaClient,
    ) -> Option<String> {
        let is_on = ctx.dev.as_switch().is_some_and(|s| s.state);
        let hold_opt = if ctx.dev.present && is_on {
            if !send_switch_cutoff_command(ctx, registry, aha, &self.logger).await {
                return None;
            }
            let hold = Instant::now() + Duration::from_secs(TARGET_HOLD_SECONDS as u64);
            self.cutoff_hold_until.insert(ctx.norm.to_owned(), hold);
            self.cutoff_off_confirmed.remove(ctx.norm);
            Some(hold)
        } else {
            self.cutoff_off_confirmed.insert(ctx.norm.to_owned());
            self.cutoff_hold_until.remove(ctx.norm);
            None
        };
        self.tripped_day_by_ain
            .insert(ctx.norm.to_owned(), ctx.local_day.to_owned());
        self.blocked_schedule_ains.insert(ctx.norm.to_owned());
        update_switch_guard_twin(
            registry,
            &ctx.dev.ain,
            ctx.summary.today_kwh,
            Some(ctx.cfg.max_daily_kwh),
            ENERGY_GUARD_STATUS_CUTOFF_ACTIVE,
            false,
            Some(hold_opt),
        );
        Some(ctx.norm.to_owned())
    }

    /// Keeps cutoff locked, retries unconfirmed radio drops, or latches physical `manual_bypass`.
    async fn handle_already_tripped_switch(
        &mut self,
        ctx: &SwitchEvalCtx<'_>,
        registry: &StateRegistry,
        aha: &FritzAhaClient,
    ) -> Option<String> {
        let is_on = ctx.dev.as_switch().is_some_and(|s| s.state);
        if !is_on {
            self.cutoff_off_confirmed.insert(ctx.norm.to_owned());
            self.cutoff_hold_until.remove(ctx.norm);
        }
        let in_hold = self
            .cutoff_hold_until
            .get(ctx.norm)
            .is_some_and(|&until| Instant::now() < until);
        let bypassed = self
            .manual_bypass_day_by_ain
            .get(ctx.norm)
            .map(String::as_str)
            == Some(ctx.local_day);
        if bypassed || (is_on && !in_hold && self.cutoff_off_confirmed.contains(ctx.norm)) {
            self.latch_same_day_bypass(ctx, registry);
            return None;
        }
        if is_on && !in_hold && !self.cutoff_off_confirmed.contains(ctx.norm) {
            return self.dispatch_initial_cutoff(ctx, registry, aha).await;
        }
        self.keep_cutoff_locked(ctx, registry)
    }

    /// Re-asserts `cutoff_active` twin state and schedule lock for `ctx.norm`.
    fn keep_cutoff_locked(
        &mut self,
        ctx: &SwitchEvalCtx<'_>,
        registry: &StateRegistry,
    ) -> Option<String> {
        self.blocked_schedule_ains.insert(ctx.norm.to_owned());
        update_switch_guard_twin(
            registry,
            &ctx.dev.ain,
            ctx.summary.today_kwh,
            Some(ctx.cfg.max_daily_kwh),
            ENERGY_GUARD_STATUS_CUTOFF_ACTIVE,
            false,
            None,
        );
        Some(ctx.norm.to_owned())
    }

    /// Latches a same-day `manual_bypass` entry and unblocks `PowerSchedule` for `ctx.norm`.
    fn latch_same_day_bypass(&mut self, ctx: &SwitchEvalCtx<'_>, registry: &StateRegistry) {
        self.manual_bypass_day_by_ain
            .insert(ctx.norm.to_owned(), ctx.local_day.to_owned());
        self.blocked_schedule_ains.remove(ctx.norm);
        update_switch_guard_twin(
            registry,
            &ctx.dev.ain,
            ctx.summary.today_kwh,
            Some(ctx.cfg.max_daily_kwh),
            ENERGY_GUARD_STATUS_MANUAL_BYPASS,
            true,
            Some(None),
        );
    }
}

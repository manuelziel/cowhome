//! 4-state `HumidityControl` v2 FSM transitions (`IDLE`, `TRANSIENT_DEBOUNCE`,
//! `THERMAL_SHIELDING`, `RECOVERY_CHECK`) and $\max(T_{\text{guard}}, T_{\text{preheat}})$ actuation.

use std::collections::HashSet;

use super::actuation::{RULE_TEMP_EPSILON, dispatch_thermostat_target, humidity_guard_states};
use super::humidity::HumidityControlRule;
use super::humidity_helpers::{
    ScopeClimate, compute_stepdown_target, enrich_scope_psychrometrics, is_window_or_draft_active,
};
use crate::core::domain_constants::{
    analytics::history_defaults::FLOAT_EPSILON,
    automation::automation_defaults::{
        HUMIDITY_ACTION_TEMP_CAP, HUMIDITY_DURATION_MINUTES, HUMIDITY_HYSTERESIS_PERCENT,
        HUMIDITY_SUSTAIN_MINUTES, HUMIDITY_TRANSIENT_ABS_JUMP_GM3 as TRANSIENT_ABS_JUMP_GM3,
        HUMIDITY_TRANSIENT_RH_JUMP_PCT as TRANSIENT_RH_JUMP_PCT,
    },
    hardware::device_types,
};
use crate::core::psychrometrics::{
    ClimateGradients, GuardTempParams, calculate_guard_temperature,
    calculate_projected_base_humidity,
};
use crate::core::time_util::normalize_ain;
use crate::models::automation::HumidityControlConfig;
use crate::models::registry::StateRegistry;
use crate::services::fritz::FritzAhaClient;

impl HumidityControlRule {
    /// Expires schedule-bound manual targets once `HeatingSchedule` enters a different slot.
    pub(super) fn expire_slot_manual_overrides(
        &mut self,
        ains: &[String],
        registry: &StateRegistry,
        active_slot_id: Option<&str>,
    ) {
        let Some(active_slot) = active_slot_id else {
            return;
        };
        for ain in ains {
            let key = registry
                .get_device(ain)
                .map_or_else(|| normalize_ain(ain), |d| normalize_ain(&d.ain));
            if self
                .manual_targets
                .get(&key)
                .is_some_and(|(_, saved)| saved.as_deref() != Some(active_slot))
            {
                self.manual_targets.remove(&key);
            }
        }
    }

    /// Clears stored manual targets for `ains` when `HumidityControl` is disabled on the scope.
    pub(super) fn clear_manual_targets(&mut self, ains: &[String], registry: &StateRegistry) {
        for ain in ains {
            let norm_in = normalize_ain(ain);
            self.manual_targets.remove(&norm_in);
            if let Some(dev) = registry.get_device(ain) {
                self.manual_targets.remove(&normalize_ain(&dev.ain));
            }
        }
    }

    /// Evaluates `RECOVERY_CHECK` vs continued `THERMAL_SHIELDING`.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn handle_active_shielding(
        &mut self,
        scope_key: &str,
        config: &HumidityControlConfig,
        registry: &StateRegistry,
        aha: &FritzAhaClient,
        climate: ScopeClimate,
        base_temp: f64,
        d_t_10m: f64,
        sched_ctx: (Option<f64>, Option<&str>),
        now_ts: f64,
    ) {
        let phi_proj = calculate_projected_base_humidity(climate.0, climate.1, base_temp);
        let recovered =
            phi_proj <= (config.humidity_threshold - HUMIDITY_HYSTERESIS_PERCENT) + FLOAT_EPSILON;
        if recovered || is_window_or_draft_active(config, registry, d_t_10m) {
            self.release_scope_devices(&config.actor_ain, registry, aha, sched_ctx.0, true)
                .await;
            if recovered {
                self.high_humidity_since.remove(scope_key);
                self.transient_latched.remove(scope_key);
            }
            let next_st = if recovered {
                humidity_guard_states::IDLE
            } else {
                humidity_guard_states::TRANSIENT_DEBOUNCE
            };
            self.set_scope_state_and_enrich(
                scope_key, next_st, config, registry, climate, base_temp,
            );
            return;
        }
        self.apply_shielding_or_stepdown(
            scope_key, config, registry, aha, climate, base_temp, sched_ctx, now_ts,
        )
        .await;
    }

    /// Evaluates transition from `IDLE` into `TRANSIENT_DEBOUNCE` or `THERMAL_SHIELDING`.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn handle_unshielded(
        &mut self,
        scope_key: &str,
        config: &HumidityControlConfig,
        registry: &StateRegistry,
        aha: &FritzAhaClient,
        climate: ScopeClimate,
        base_temp: f64,
        gradients: ClimateGradients,
        sched_ctx: (Option<f64>, Option<&str>),
        now_ts: f64,
        heating_allowed: bool,
    ) {
        let phi_proj = calculate_projected_base_humidity(climate.0, climate.1, base_temp);
        let rec_limit = config.humidity_threshold - HUMIDITY_HYSTERESIS_PERCENT + FLOAT_EPSILON;
        if climate.1 <= config.humidity_threshold
            && (!self.high_humidity_since.contains_key(scope_key) || phi_proj <= rec_limit)
        {
            self.high_humidity_since.remove(scope_key);
            self.transient_latched.remove(scope_key);
            let idle = humidity_guard_states::IDLE;
            self.set_scope_state_and_enrich(scope_key, idle, config, registry, climate, base_temp);
            return;
        }
        let (first_ts, latched) = self.latch_exceedance_spike(scope_key, &gradients);
        let sustain_secs = (HUMIDITY_SUSTAIN_MINUTES as f64) * 60.0;
        if !heating_allowed
            || config.max_temp_boost_c <= 0.0
            || (latched && (now_ts - first_ts) < sustain_secs)
            || is_window_or_draft_active(config, registry, gradients.min_delta_t_10m)
        {
            let st = if !heating_allowed || config.max_temp_boost_c <= 0.0 {
                humidity_guard_states::IDLE
            } else {
                humidity_guard_states::TRANSIENT_DEBOUNCE
            };
            self.set_scope_state_and_enrich(scope_key, st, config, registry, climate, base_temp);
            return;
        }
        self.apply_shielding_or_stepdown(
            scope_key, config, registry, aha, climate, base_temp, sched_ctx, now_ts,
        )
        .await;
    }

    /// Latches `high_humidity_since` and `transient_latched` spike flags for `scope_key`.
    fn latch_exceedance_spike(&mut self, scope_key: &str, g: &ClimateGradients) -> (f64, bool) {
        let is_spike = g.delta_rh_15m >= (TRANSIENT_RH_JUMP_PCT - FLOAT_EPSILON)
            || g.delta_x_15m >= (TRANSIENT_ABS_JUMP_GM3 - FLOAT_EPSILON);
        let first_ts = *self
            .high_humidity_since
            .entry(scope_key.to_owned())
            .or_insert(g.first_exceeded_ts);
        let latched = self
            .transient_latched
            .get(scope_key)
            .copied()
            .unwrap_or(false)
            || is_spike;
        self.transient_latched.insert(scope_key.to_owned(), latched);
        (first_ts, latched)
    }

    /// Records `state_name` on `scope_key` and enriches passive psychrometrics without active boosts.
    fn set_scope_state_and_enrich(
        &mut self,
        scope_key: &str,
        state_name: &'static str,
        config: &HumidityControlConfig,
        registry: &StateRegistry,
        climate: ScopeClimate,
        base_temp: f64,
    ) {
        self.scope_states.insert(scope_key.to_owned(), state_name);
        let empty = HashSet::new();
        let eff_frsi = config.effective_frsi(self.effective_house_frsi());
        enrich_scope_psychrometrics(
            config, registry, climate, base_temp, &empty, None, true, eff_frsi,
        );
    }

    /// Computes per-actor $T_{\text{guard}}$ and actuates via $\max(T_{\text{guard}}, T_{\text{user/preheat}})$.
    #[allow(clippy::too_many_arguments)]
    async fn apply_shielding_or_stepdown(
        &mut self,
        scope_key: &str,
        config: &HumidityControlConfig,
        registry: &StateRegistry,
        aha: &FritzAhaClient,
        climate: ScopeClimate,
        base_temp: f64,
        sched_ctx: (Option<f64>, Option<&str>),
        now_ts: f64,
    ) {
        let (_, mut scope_state) =
            self.compute_desired_for_base(config, registry, climate, base_temp, now_ts);
        let times = (now_ts, now_ts + (HUMIDITY_DURATION_MINUTES as f64) * 60.0);
        let mut boosting = HashSet::new();
        for ain in &config.actor_ain {
            let Some(actor) = registry.get_device(ain) else {
                continue;
            };
            let (is_b, st) = self
                .actuate_shielded_actor(
                    &actor, config, climate, base_temp, sched_ctx, times, registry, aha,
                )
                .await;
            if is_b {
                boosting.insert(normalize_ain(&actor.ain));
                scope_state = st;
            }
        }
        self.scope_states.insert(scope_key.to_owned(), scope_state);
        let eff_frsi = config.effective_frsi(self.effective_house_frsi());
        enrich_scope_psychrometrics(
            config, registry, climate, base_temp, &boosting, None, true, eff_frsi,
        );
    }

    /// Computes `(desired_target_c, state_name)` for a given unboosted baseline temperature.
    fn compute_desired_for_base(
        &self,
        config: &HumidityControlConfig,
        registry: &StateRegistry,
        climate: ScopeClimate,
        actor_base_temp: f64,
        now_ts: f64,
    ) -> (f64, &'static str) {
        let eff_frsi = config.effective_frsi(self.effective_house_frsi());
        let t_guard = calculate_guard_temperature(&GuardTempParams {
            temp_in_c: climate.0,
            rel_humidity_in_pct: climate.1,
            temp_base_c: actor_base_temp,
            temp_out_c: climate.2,
            humidity_threshold: config.humidity_threshold,
            hysteresis_percent: HUMIDITY_HYSTERESIS_PERCENT,
            max_temp_boost_c: config.max_temp_boost_c,
            action_temp: HUMIDITY_ACTION_TEMP_CAP,
            thermal_bridge_frsi: eff_frsi,
        });
        compute_stepdown_target(
            config,
            registry,
            &self.shielding_since,
            climate,
            actor_base_temp,
            t_guard,
            now_ts,
            eff_frsi,
        )
    }

    /// Updates per-actor boost tracking and dispatches $\max(T_{\text{guard}}, T_{\text{user/preheat}})$.
    #[allow(clippy::too_many_arguments)]
    async fn actuate_shielded_actor(
        &mut self,
        actor: &crate::models::device::DeviceState,
        config: &HumidityControlConfig,
        climate: ScopeClimate,
        base_temp: f64,
        (scheduled_base, active_slot_id): (Option<f64>, Option<&str>),
        (now_ts, expiry): (f64, f64),
        registry: &StateRegistry,
        aha: &FritzAhaClient,
    ) -> (bool, &'static str) {
        if !matches!(
            actor.device_type.as_str(),
            device_types::THERMOSTAT | device_types::THERMOSTAT_GROUP
        ) {
            return (false, humidity_guard_states::IDLE);
        }
        let norm = normalize_ain(&actor.ain);
        self.latch_physical_dial_override(actor, &norm, scheduled_base, active_slot_id, now_ts);
        let (cur_t, unboosted, saved_t) = self.resolve_actor_unboosted(actor, &norm, base_temp);
        let (desired, state_name) =
            self.compute_desired_for_base(config, registry, climate, unboosted, now_ts);
        let eff_target = desired.max(unboosted);
        let actor_guard_active = desired > unboosted + RULE_TEMP_EPSILON;
        let was_boosting =
            self.record_actor_shield_state(&norm, actor_guard_active, saved_t, (now_ts, expiry));
        let should_dispatch =
            (actor_guard_active || was_boosting) && (cur_t - eff_target).abs() >= RULE_TEMP_EPSILON;
        if should_dispatch {
            if self
                .apply_actor_target(actor, eff_target, desired, unboosted, registry, aha)
                .await
                && actor_guard_active
            {
                self.last_guard_targets.insert(norm, eff_target);
            }
        } else if actor_guard_active {
            self.last_guard_targets.insert(norm, eff_target);
        }
        (actor_guard_active, state_name)
    }

    /// Detects physical radiator dial changes (even after a prior app override) and syncs `manual_targets`.
    fn latch_physical_dial_override(
        &mut self,
        actor: &crate::models::device::DeviceState,
        norm_ain: &str,
        scheduled_base: Option<f64>,
        active_slot_id: Option<&str>,
        now_ts: f64,
    ) {
        let Some(t) = actor.as_thermostat() else {
            return;
        };
        let cur_t = t.temperature_target;
        if t.window_open || cur_t <= 0.0 || t.target_hold_until > now_ts {
            return;
        }
        let expected = self
            .last_guard_targets
            .get(norm_ain)
            .copied()
            .or_else(|| self.manual_targets.get(norm_ain).map(|&(mt, _)| mt));
        if expected.is_none_or(|exp| (cur_t - exp).abs() < RULE_TEMP_EPSILON) {
            return;
        }
        self.last_guard_targets.remove(norm_ain);
        if scheduled_base.is_some_and(|sb| (cur_t - sb).abs() < RULE_TEMP_EPSILON) {
            self.manual_targets.remove(norm_ain);
        } else {
            let slot = active_slot_id.map(str::to_owned);
            self.manual_targets
                .insert(norm_ain.to_owned(), (cur_t, slot));
        }
        self.previous_targets.insert(norm_ain.to_owned(), cur_t);
    }

    /// Resolves `(current_target, unboosted_target, saved_baseline)` for `actor`.
    fn resolve_actor_unboosted(
        &self,
        actor: &crate::models::device::DeviceState,
        norm_ain: &str,
        base_temp: f64,
    ) -> (f64, f64, f64) {
        let cur_t = actor.as_thermostat().map_or(0.0, |t| t.temperature_target);
        let manual_t = self
            .manual_targets
            .get(norm_ain)
            .map(|&(t, _)| t)
            .or_else(|| self.cycle_override_ains.contains(norm_ain).then_some(cur_t))
            .filter(|&t| t > 0.0);
        let user_or_base = manual_t.unwrap_or(base_temp);
        let preheat_t = actor
            .as_thermostat()
            .filter(|t| t.preheat_active)
            .and_then(|t| t.preheat_target_temp)
            .unwrap_or(0.0);
        let unboosted = user_or_base.max(preheat_t);
        let saved_t = if user_or_base > 0.0 {
            user_or_base
        } else {
            cur_t
        };
        (cur_t, unboosted, saved_t)
    }

    /// Dispatches `eff_target` to `actor`, returning `true` when twin/hardware state updated.
    async fn apply_actor_target(
        &self,
        actor: &crate::models::device::DeviceState,
        eff_target: f64,
        desired: f64,
        base_temp: f64,
        registry: &StateRegistry,
        aha: &FritzAhaClient,
    ) -> bool {
        if actor.as_thermostat().is_some_and(|t| t.window_open) {
            registry.mutate_device(&actor.ain, |d| {
                if let Some(t) = d.as_thermostat_mut() {
                    t.temperature_target = eff_target;
                }
            });
            return true;
        }
        self.logger.info(&format!(
            "HumidityGuard [{}]: target {eff_target}°C (guard {desired}°C, base {base_temp}°C).",
            actor.name
        ));
        if let Err(err) = dispatch_thermostat_target(actor, eff_target, registry, aha).await {
            self.logger.warning(&format!(
                "HumidityGuard target failed on {}: {err}",
                actor.name
            ));
            return false;
        }
        true
    }

    /// Updates normalized shield/boost maps for `norm_ain` according to `actor_guard_active`.
    fn record_actor_shield_state(
        &mut self,
        norm_ain: &str,
        actor_guard_active: bool,
        saved_base: f64,
        (now_ts, expiry): (f64, f64),
    ) -> bool {
        let was_boosting = self.boost_until.contains_key(norm_ain);
        if actor_guard_active {
            self.previous_targets
                .entry(norm_ain.to_owned())
                .or_insert(saved_base);
            self.shielding_since
                .entry(norm_ain.to_owned())
                .or_insert(now_ts);
            self.boost_until.insert(norm_ain.to_owned(), expiry);
        } else {
            self.boost_until.remove(norm_ain);
            self.shielding_since.remove(norm_ain);
            self.previous_targets.remove(norm_ain);
            self.last_guard_targets.remove(norm_ain);
        }
        was_boosting
    }

    /// Computes the post-release target setpoint honoring manual overrides and `Pre-Heat`.
    pub(super) fn resolve_released_target(
        &self,
        actor: &crate::models::device::DeviceState,
        saved_base: Option<f64>,
        scheduled_base_temp: Option<f64>,
    ) -> Option<f64> {
        let norm = normalize_ain(&actor.ain);
        if let Some(mt) = self
            .manual_targets
            .get(&norm)
            .map(|&(t, _)| t)
            .filter(|&t| t > 0.0)
        {
            return Some(mt);
        }
        if self.cycle_override_ains.contains(&norm) {
            return saved_base.filter(|&t| t > 0.0);
        }
        let preheat_t = actor
            .as_thermostat()
            .filter(|t| t.preheat_active)
            .and_then(|t| t.preheat_target_temp)
            .unwrap_or(0.0);
        let base_restore = scheduled_base_temp.filter(|&t| t > 0.0).or(saved_base);
        (base_restore.is_some() || preheat_t > 0.0)
            .then(|| base_restore.unwrap_or(0.0).max(preheat_t))
            .filter(|&t| t > 0.0)
    }
}

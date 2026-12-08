//! 4-state `HumidityControl` v2 FSM transitions (`IDLE`, `TRANSIENT_DEBOUNCE`,
//! `THERMAL_SHIELDING`, `RECOVERY_CHECK`) and $\max(T_{\text{guard}}, T_{\text{preheat}})$ actuation.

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
        scheduled_base: Option<f64>,
        now_ts: f64,
    ) {
        let phi_proj = calculate_projected_base_humidity(climate.0, climate.1, base_temp);
        let recovered =
            phi_proj <= (config.humidity_threshold - HUMIDITY_HYSTERESIS_PERCENT) + FLOAT_EPSILON;
        if recovered || is_window_or_draft_active(config, registry, d_t_10m) {
            self.release_scope_devices(&config.actor_ain, registry, aha, scheduled_base, true)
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
            self.scope_states.insert(scope_key.to_owned(), next_st);
            enrich_scope_psychrometrics(config, registry, climate, base_temp, false, None, true);
            return;
        }
        self.apply_shielding_or_stepdown(
            scope_key, config, registry, aha, climate, base_temp, now_ts,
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
            self.scope_states
                .insert(scope_key.to_owned(), humidity_guard_states::IDLE);
            enrich_scope_psychrometrics(config, registry, climate, base_temp, false, None, true);
            return;
        }
        let is_spike = gradients.delta_rh_15m >= (TRANSIENT_RH_JUMP_PCT - FLOAT_EPSILON)
            || gradients.delta_x_15m >= (TRANSIENT_ABS_JUMP_GM3 - FLOAT_EPSILON);
        let first_ts = *self
            .high_humidity_since
            .entry(scope_key.to_owned())
            .or_insert(gradients.first_exceeded_ts);
        let latched = self
            .transient_latched
            .get(scope_key)
            .copied()
            .unwrap_or(false)
            || is_spike;
        self.transient_latched.insert(scope_key.to_owned(), latched);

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
            self.scope_states.insert(scope_key.to_owned(), st);
            enrich_scope_psychrometrics(config, registry, climate, base_temp, false, None, true);
            return;
        }
        self.apply_shielding_or_stepdown(
            scope_key, config, registry, aha, climate, base_temp, now_ts,
        )
        .await;
    }

    /// Computes $T_{\text{guard}}$ and actuates scope actors via $\max(T_{\text{guard}}, T_{\text{preheat}})$.
    #[allow(clippy::too_many_arguments)]
    async fn apply_shielding_or_stepdown(
        &mut self,
        scope_key: &str,
        config: &HumidityControlConfig,
        registry: &StateRegistry,
        aha: &FritzAhaClient,
        climate: ScopeClimate,
        base_temp: f64,
        now_ts: f64,
    ) {
        let t_guard = calculate_guard_temperature(&GuardTempParams {
            temp_in_c: climate.0,
            rel_humidity_in_pct: climate.1,
            temp_base_c: base_temp,
            temp_out_c: climate.2,
            humidity_threshold: config.humidity_threshold,
            hysteresis_percent: HUMIDITY_HYSTERESIS_PERCENT,
            max_temp_boost_c: config.max_temp_boost_c,
            action_temp: HUMIDITY_ACTION_TEMP_CAP,
        });
        let (desired, state_name) = compute_stepdown_target(
            config,
            registry,
            &self.shielding_since,
            climate,
            base_temp,
            t_guard,
            now_ts,
        );
        self.scope_states.insert(scope_key.to_owned(), state_name);
        let guard_active = desired > base_temp + RULE_TEMP_EPSILON;
        let expiry = now_ts + (HUMIDITY_DURATION_MINUTES as f64) * 60.0;

        for ain in &config.actor_ain {
            if let Some(actor) = registry.get_device(ain) {
                self.actuate_shielded_actor(
                    &actor,
                    desired,
                    base_temp,
                    guard_active,
                    (now_ts, expiry),
                    registry,
                    aha,
                )
                .await;
            }
        }
        enrich_scope_psychrometrics(
            config,
            registry,
            climate,
            base_temp,
            guard_active,
            None,
            true,
        );
    }

    /// Updates boost tracking maps and dispatches $\max(T_{\text{guard}}, T_{\text{preheat}})$ to `actor`.
    #[allow(clippy::too_many_arguments)]
    async fn actuate_shielded_actor(
        &mut self,
        actor: &crate::models::device::DeviceState,
        desired: f64,
        base_temp: f64,
        guard_active: bool,
        (now_ts, expiry): (f64, f64),
        registry: &StateRegistry,
        aha: &FritzAhaClient,
    ) {
        if !matches!(
            actor.device_type.as_str(),
            device_types::THERMOSTAT | device_types::THERMOSTAT_GROUP
        ) {
            return;
        }
        let norm = normalize_ain(&actor.ain);
        let (cur_t, guard_floor, eff_target, saved_t) =
            self.resolve_shielded_targets(actor, &norm, desired, base_temp);
        let was_boosting = self.record_actor_shield_state(
            &norm,
            guard_active,
            (cur_t, guard_floor, saved_t),
            (now_ts, expiry),
        );
        if (guard_active || was_boosting) && (cur_t - eff_target).abs() >= RULE_TEMP_EPSILON {
            if self
                .apply_actor_target(actor, eff_target, desired, base_temp, registry, aha)
                .await
                && guard_active
            {
                self.last_guard_targets.insert(norm, eff_target);
            }
        } else if guard_active {
            self.last_guard_targets.insert(norm, eff_target);
        }
    }

    /// Resolves `(current_target, guard_floor, effective_target, saved_baseline)` for `actor`.
    fn resolve_shielded_targets(
        &self,
        actor: &crate::models::device::DeviceState,
        norm_ain: &str,
        desired: f64,
        base_temp: f64,
    ) -> (f64, f64, f64, f64) {
        let cur_t = actor.as_thermostat().map_or(0.0, |t| t.temperature_target);
        let is_manual = self.cycle_override_ains.contains(norm_ain);
        let preheat_t = actor
            .as_thermostat()
            .filter(|t| t.preheat_active)
            .and_then(|t| t.preheat_target_temp)
            .unwrap_or(0.0);
        let guard_floor = desired.max(preheat_t);
        let eff_target = guard_floor.max(if is_manual { cur_t } else { 0.0 });
        let saved_t = if is_manual && cur_t > 0.0 {
            cur_t
        } else if base_temp > 0.0 {
            base_temp
        } else {
            cur_t
        };
        (cur_t, guard_floor, eff_target, saved_t)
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

    /// Updates normalized shield/boost maps (preserving `shielding_since` during `RECOVERY_CHECK`).
    fn record_actor_shield_state(
        &mut self,
        norm_ain: &str,
        guard_active: bool,
        (cur_t, guard_floor, saved_base): (f64, f64, f64),
        (now_ts, expiry): (f64, f64),
    ) -> bool {
        let was_boosting = self.boost_until.contains_key(norm_ain);
        if guard_active {
            let last_guard = self.last_guard_targets.get(norm_ain).copied();
            let user_dialed_above = cur_t > guard_floor + RULE_TEMP_EPSILON
                && last_guard.is_none_or(|lg| (cur_t - lg).abs() >= RULE_TEMP_EPSILON);
            if user_dialed_above {
                self.previous_targets.insert(norm_ain.to_owned(), cur_t);
            } else {
                self.previous_targets
                    .entry(norm_ain.to_owned())
                    .or_insert(saved_base);
            }
            self.shielding_since
                .entry(norm_ain.to_owned())
                .or_insert(now_ts);
            self.boost_until.insert(norm_ain.to_owned(), expiry);
        } else {
            self.boost_until.remove(norm_ain);
            self.previous_targets.remove(norm_ain);
            self.last_guard_targets.remove(norm_ain);
        }
        was_boosting
    }
}

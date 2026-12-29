//! Building-physics `HumidityControl` v2 (`Humidity Guard`) per `DIN 4108-2`.
//!
//! Coordinates scope entry/release, expired boost restoration, gradient computation,
//! and diagnostic tracing, delegating FSM state transitions to `super::humidity_fsm`.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use super::actuation::{RULE_TEMP_EPSILON, dispatch_thermostat_target, humidity_guard_states};
use super::humidity_alerts::HumidityAlertTracker;
use super::humidity_helpers::{
    ScopeClimate, build_humidity_scope_trace, build_scope_key, collect_scope_gradients,
    enrich_scope_psychrometrics, outdoor_climate, resolve_scope_base_temp, resolve_scope_climate,
};
use crate::core::domain_constants::automation::psychrometrics::DIN_4108_FRSI;
use crate::core::logger::Logger;
use crate::core::psychrometrics::{ClimateGradients, ClimateSample};
use crate::core::time_util::{normalize_ain, now_epoch_f64};
use crate::db::Database;
use crate::models::automation::HumidityControlConfig;
use crate::models::registry::StateRegistry;
use crate::services::fritz::FritzAhaClient;
use crate::services::weather::WeatherService;

// =============================================================================
/// Evaluation context passed to [`HumidityControlRule::evaluate`].
pub struct HumidityEvalParams<'a> {
    /// Active `HeatingSchedule` slot base temperature, if scheduled.
    pub scheduled_base_temp: Option<f64>,
    /// Active `HeatingSchedule` slot identifier (`mon_10_eco`), if scheduled.
    pub active_slot_id: Option<String>,
    /// False when `VacationMode` or `Summer Pause` blocks heating boosts.
    pub heating_allowed: bool,
    /// Normalized AINs holding an active manual user schedule override.
    pub manual_override_ains: &'a HashSet<String>,
}

// =============================================================================
/// Stateful `DIN 4108-2` `HumidityControl` v2 rule.
#[derive(Debug)]
pub struct HumidityControlRule {
    /// Active boost expiration epochs (`s`) per normalized device AIN.
    pub(super) boost_until: HashMap<String, f64>,
    /// Saved pre-boost baseline target temperatures (`°C`) per normalized device AIN.
    pub(super) previous_targets: HashMap<String, f64>,
    /// Last target temperature (`°C`) actively confirmed by `HumidityGuard` per normalized AIN.
    pub(super) last_guard_targets: HashMap<String, f64>,
    /// Timestamp (`s`) when continuous thermal shielding started per normalized device AIN.
    pub(super) shielding_since: HashMap<String, f64>,
    /// Earliest exceedance timestamp (`s`) per scope key.
    pub(super) high_humidity_since: HashMap<String, f64>,
    /// Whether a transient spike was latched during the current exceedance per scope key.
    pub(super) transient_latched: HashMap<String, bool>,
    /// Current 4-state FSM identifier per scope key.
    pub(super) scope_states: HashMap<String, &'static str>,
    /// Rolling 30-minute indoor climate samples per normalized sensor/actor key.
    recent_samples: HashMap<String, Vec<ClimateSample>>,
    /// Schedule-independent manual targets `(target_c, slot_id_at_override)` per normalized AIN.
    pub(super) manual_targets: HashMap<String, (f64, Option<String>)>,
    /// Active manual override AINs for the current scope evaluation.
    pub cycle_override_ains: HashSet<String>,
    /// Debounced `DIN 4108-2` mold-risk & high-humidity alert tracker.
    alerts: HumidityAlertTracker,
    /// House-wide `DIN 4108-2` thermal-bridge factor (`f_Rsi`) refreshed per cycle.
    house_frsi: f64,
    /// Timestamp of most recent `evaluate` call.
    last_eval_ts: Option<f64>,
    /// Application logger.
    pub(super) logger: Logger,
}

impl HumidityControlRule {
    /// Creates a new [`HumidityControlRule`].
    #[must_use]
    pub fn new(logger: Logger) -> Self {
        Self {
            boost_until: HashMap::new(),
            previous_targets: HashMap::new(),
            last_guard_targets: HashMap::new(),
            shielding_since: HashMap::new(),
            high_humidity_since: HashMap::new(),
            transient_latched: HashMap::new(),
            scope_states: HashMap::new(),
            recent_samples: HashMap::new(),
            manual_targets: HashMap::new(),
            cycle_override_ains: HashSet::new(),
            alerts: HumidityAlertTracker::default(),
            house_frsi: DIN_4108_FRSI,
            last_eval_ts: None,
            logger,
        }
    }

    /// Refreshes `house_frsi` and resets per-cycle active climate alert tracking.
    pub fn begin_cycle(&mut self, house_frsi: f64) {
        self.house_frsi = if house_frsi > 0.0 {
            house_frsi
        } else {
            DIN_4108_FRSI
        };
        self.alerts.begin_cycle();
    }

    /// Returns the active house-wide `DIN 4108-2` `f_Rsi` fallback for scopes without an override.
    #[must_use]
    pub(super) fn effective_house_frsi(&self) -> f64 {
        if self.house_frsi > 0.0 {
            self.house_frsi
        } else {
            DIN_4108_FRSI
        }
    }

    /// Retains only active climate alerts from the just-completed `RulesEngine` cycle.
    pub fn finish_cycle(&self, registry: &StateRegistry) {
        self.alerts.finish_cycle(registry);
    }

    /// Returns normalized AINs currently holding an active thermal-shielding boost.
    #[must_use]
    pub fn active_boost_ains(&self) -> HashSet<String> {
        let now = self.last_eval_ts.unwrap_or_else(now_epoch_f64);
        self.boost_until
            .iter()
            .filter(|&(_, &exp)| now < exp)
            .map(|(ain, _)| normalize_ain(ain))
            .collect()
    }

    /// Returns normalized AINs holding a schedule-independent manual target override.
    #[must_use]
    pub fn manual_override_ains(&self) -> HashSet<String> {
        self.manual_targets.keys().cloned().collect()
    }

    /// Records a manual thermostat setpoint or preset override (even without `HeatingSchedule`).
    pub fn record_manual_override(&mut self, ain: &str, target_c: f64, slot: Option<(&str, f64)>) {
        if target_c <= 0.0 {
            return;
        }
        let norm = normalize_ain(ain);
        self.last_guard_targets.remove(&norm);
        if let Some((_, sched_t)) = slot
            && (target_c - sched_t).abs() < RULE_TEMP_EPSILON
        {
            self.manual_targets.remove(&norm);
        } else {
            let slot_id = slot.map(|(s, _)| s.to_owned());
            self.manual_targets
                .insert(norm.clone(), (target_c, slot_id));
        }
        if self.shielding_since.contains_key(&norm) || self.boost_until.contains_key(&norm) {
            self.previous_targets.insert(norm, target_c);
        }
    }

    /// Restores expired legacy boost timers not managed by active v2 shielding.
    pub async fn check_expired_boosts(
        &mut self,
        registry: &StateRegistry,
        aha: &FritzAhaClient,
        now_ts: Option<f64>,
    ) -> Vec<String> {
        let now = now_ts.unwrap_or_else(now_epoch_f64);
        let expired: Vec<String> = self
            .boost_until
            .iter()
            .filter(|&(ain, &exp)| now >= exp && !self.shielding_since.contains_key(ain))
            .map(|(ain, _)| ain.clone())
            .collect();
        for ain in &expired {
            self.boost_until.remove(ain);
            self.last_guard_targets.remove(ain);
            let saved = self.previous_targets.remove(ain);
            registry.mutate_device(ain, |d| d.humidity_guard_active = false);
            if let Some(actor) = registry.get_device(ain) {
                self.restore_released_actor(&actor, saved, None, registry, aha)
                    .await;
            }
        }
        expired
    }

    /// Releases active thermal shielding for `ains`, coordinating with active `Pre-Heat`.
    pub async fn release_scope_devices(
        &mut self,
        ains: &[String],
        registry: &StateRegistry,
        aha: &FritzAhaClient,
        scheduled_base_temp: Option<f64>,
        restore_targets: bool,
    ) {
        for ain in ains {
            let actor_opt = registry.get_device(ain);
            let norm_in = normalize_ain(ain);
            let key = actor_opt
                .as_ref()
                .map_or_else(|| norm_in.clone(), |d| normalize_ain(&d.ain));
            let (was_guarded, saved_base) = self.remove_actor_guard_entries(&key, &norm_in);
            registry.mutate_device(&key, |d| d.humidity_guard_active = false);
            if let Some(actor) = actor_opt.filter(|_| was_guarded && restore_targets) {
                self.restore_released_actor(&actor, saved_base, scheduled_base_temp, registry, aha)
                    .await;
            }
        }
    }

    /// Eagerly removes `shielding_since`, `boost_until`, and `previous_targets` without short-circuiting.
    fn remove_actor_guard_entries(&mut self, key: &str, norm_in: &str) -> (bool, Option<f64>) {
        let s_primary = self.shielding_since.remove(key).is_some();
        let s_alias = (key != norm_in) && self.shielding_since.remove(norm_in).is_some();
        let b_primary = self.boost_until.remove(key).is_some();
        let b_alias = (key != norm_in) && self.boost_until.remove(norm_in).is_some();
        let p_primary = self.previous_targets.remove(key);
        let p_alias = if key != norm_in {
            self.previous_targets.remove(norm_in)
        } else {
            None
        };
        self.last_guard_targets.remove(key);
        if key != norm_in {
            self.last_guard_targets.remove(norm_in);
        }
        (
            s_primary || s_alias || b_primary || b_alias,
            p_primary.or(p_alias),
        )
    }

    /// Restores the baseline, manual override, or active `Pre-Heat` target on a released `actor`.
    async fn restore_released_actor(
        &self,
        actor: &crate::models::device::DeviceState,
        saved_base: Option<f64>,
        scheduled_base_temp: Option<f64>,
        registry: &StateRegistry,
        aha: &FritzAhaClient,
    ) {
        let Some(target) = self.resolve_released_target(actor, saved_base, scheduled_base_temp)
        else {
            return;
        };
        if actor.as_thermostat().is_some_and(|t| t.window_open) {
            registry.mutate_device(&actor.ain, |d| {
                if let Some(t) = d.as_thermostat_mut() {
                    t.temperature_target = target;
                }
            });
            return;
        }
        let cur_t = actor.as_thermostat().map_or(0.0, |t| t.temperature_target);
        if (cur_t - target).abs() >= RULE_TEMP_EPSILON
            && let Err(err) = dispatch_thermostat_target(actor, target, registry, aha).await
        {
            self.logger.warning(&format!(
                "Failed releasing HumidityGuard on {}: {err}",
                actor.name
            ));
        }
    }

    /// Passively enriches `DIN 4108-2` telemetry when `HumidityControl` is disabled.
    pub fn enrich_passive_scope(
        &mut self,
        config: &HumidityControlConfig,
        registry: &StateRegistry,
        weather_service: Option<&WeatherService>,
        scheduled_base_temp: Option<f64>,
    ) {
        let skey = build_scope_key(config);
        self.scope_states.remove(&skey);
        self.high_humidity_since.remove(&skey);
        self.transient_latched.remove(&skey);
        self.alerts.clear_scope(&skey, config, registry);
        let (_, temp_in, rh_in) = resolve_scope_climate(config, registry);
        let (temp_out, abs_out) = outdoor_climate(weather_service);
        let base_t = resolve_scope_base_temp(
            config,
            registry,
            &self.previous_targets,
            &self.manual_targets,
            scheduled_base_temp,
        );
        let climate = (
            temp_in.unwrap_or(0.0),
            rh_in.unwrap_or(0.0),
            temp_out,
            abs_out,
        );
        let empty = HashSet::new();
        let eff_frsi = self.effective_house_frsi();
        enrich_scope_psychrometrics(
            config, registry, climate, base_t, &empty, rh_in, false, eff_frsi,
        );
    }

    /// Evaluates the 4-state `HumidityControl` v2 FSM for a room/group/global scope.
    pub async fn evaluate(
        &mut self,
        config: &HumidityControlConfig,
        registry: &StateRegistry,
        weather_service: Option<&WeatherService>,
        aha: &FritzAhaClient,
        db: &Database,
        params: HumidityEvalParams<'_>,
    ) {
        let now_ts = self
            .prepare_eval_cycle(config, registry, aha, &params)
            .await;
        if config.actor_ain.is_empty() && config.sensor_ain.trim().is_empty() {
            return;
        }
        let (src_ain, Some(temp_in), Some(rh_in)) = resolve_scope_climate(config, registry) else {
            self.release_scope_without_telemetry(config, registry, aha, &params)
                .await;
            return;
        };
        self.release_if_boost_disabled(config, registry, aha, &params)
            .await;
        let (temp_out, abs_out) = outdoor_climate(weather_service);
        let climate: ScopeClimate = (temp_in, rh_in, temp_out, abs_out);
        let samples = &mut self.recent_samples;
        let grad =
            collect_scope_gradients(samples, &src_ain, config, temp_in, rh_in, now_ts, db).await;
        let (prev, manual) = (&self.previous_targets, &self.manual_targets);
        let base_t =
            resolve_scope_base_temp(config, registry, prev, manual, params.scheduled_base_temp);
        self.dispatch_fsm_branch(
            &src_ain, config, registry, aha, db, climate, base_t, grad, now_ts, &params,
        )
        .await;
    }

    /// Refreshes cycle override state, expires slot overrides, and checks legacy boost timers.
    async fn prepare_eval_cycle(
        &mut self,
        config: &HumidityControlConfig,
        registry: &StateRegistry,
        aha: &FritzAhaClient,
        params: &HumidityEvalParams<'_>,
    ) -> f64 {
        self.cycle_override_ains = params.manual_override_ains.clone();
        self.expire_slot_manual_overrides(
            &config.actor_ain,
            registry,
            params.active_slot_id.as_deref(),
        );
        let now_ts = now_epoch_f64();
        self.last_eval_ts = Some(now_ts);
        drop(self.check_expired_boosts(registry, aha, Some(now_ts)).await);
        now_ts
    }

    /// Releases active boosts when `heating_allowed` is false or `max_temp_boost_c <= 0.0`.
    async fn release_if_boost_disabled(
        &mut self,
        config: &HumidityControlConfig,
        registry: &StateRegistry,
        aha: &FritzAhaClient,
        params: &HumidityEvalParams<'_>,
    ) {
        if !params.heating_allowed || config.max_temp_boost_c <= 0.0 {
            self.release_scope_devices(
                &config.actor_ain,
                registry,
                aha,
                params.scheduled_base_temp,
                params.heating_allowed,
            )
            .await;
        }
    }

    /// Releases active boosts and resets FSM state to `IDLE` when sensor telemetry is lost.
    async fn release_scope_without_telemetry(
        &mut self,
        config: &HumidityControlConfig,
        registry: &StateRegistry,
        aha: &FritzAhaClient,
        params: &HumidityEvalParams<'_>,
    ) {
        let skey = build_scope_key(config);
        self.high_humidity_since.remove(&skey);
        self.transient_latched.remove(&skey);
        self.alerts.clear_scope(&skey, config, registry);
        self.scope_states.insert(skey, humidity_guard_states::IDLE);
        self.release_scope_devices(
            &config.actor_ain,
            registry,
            aha,
            params.scheduled_base_temp,
            params.heating_allowed,
        )
        .await;
    }

    /// Returns `true` if `config` allows heating and any scope actor holds `shielding_since`.
    fn is_scope_shielding(
        &self,
        config: &HumidityControlConfig,
        registry: &StateRegistry,
        heating_allowed: bool,
    ) -> bool {
        heating_allowed
            && config.max_temp_boost_c > 0.0
            && config.actor_ain.iter().any(|a| {
                let key = registry
                    .get_device(a)
                    .map_or_else(|| normalize_ain(a), |d| normalize_ain(&d.ain));
                self.shielding_since.contains_key(&key)
            })
    }

    /// Routes evaluation to `handle_active_shielding` or `handle_unshielded`, then updates climate alerts.
    #[allow(clippy::too_many_arguments)]
    async fn dispatch_fsm_branch(
        &mut self,
        src_ain: &str,
        config: &HumidityControlConfig,
        registry: &StateRegistry,
        aha: &FritzAhaClient,
        db: &Database,
        climate: ScopeClimate,
        base_t: f64,
        gradients: ClimateGradients,
        now_ts: f64,
        params: &HumidityEvalParams<'_>,
    ) {
        let skey = build_scope_key(config);
        let sched_ctx = (params.scheduled_base_temp, params.active_slot_id.as_deref());
        if self.is_scope_shielding(config, registry, params.heating_allowed) {
            let d_t = gradients.min_delta_t_10m;
            self.handle_active_shielding(
                &skey, config, registry, aha, climate, base_t, d_t, sched_ctx, now_ts,
            )
            .await;
        } else {
            let allow = params.heating_allowed;
            self.handle_unshielded(
                &skey, config, registry, aha, climate, base_t, gradients, sched_ctx, now_ts, allow,
            )
            .await;
        }
        let eff_frsi = config.effective_frsi(self.effective_house_frsi());
        self.alerts.record_scope_frsi_overrides(config);
        self.alerts
            .evaluate_scope(
                &skey, src_ain, config, registry, db, climate, &gradients, now_ts, eff_frsi,
            )
            .await;
    }

    /// Builds the `HumidityControl` per-scope diagnostic decision trace JSON object.
    #[must_use]
    pub fn describe_scope_trace(
        &self,
        config: &HumidityControlConfig,
        is_active: bool,
        targets: &[String],
        registry: &StateRegistry,
        weather_service: Option<&WeatherService>,
        scheduled_base_temp: Option<f64>,
    ) -> Value {
        let boost_set = self.active_boost_ains();
        let eff_frsi = config.effective_frsi(self.effective_house_frsi());
        build_humidity_scope_trace(
            config,
            is_active,
            targets,
            registry,
            weather_service,
            scheduled_base_temp,
            &self.scope_states,
            &self.previous_targets,
            &self.manual_targets,
            &boost_set,
            eff_frsi,
        )
    }
}

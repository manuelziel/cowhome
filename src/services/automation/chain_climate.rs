//! `AdaptiveStart` & `HumidityControl` v2 scope steps inside `RulesEngine`.
//!
//! Separated from [`super::chain`] so the predictive pre-heat and `DIN 4108-2`
//! $\max(T_{\text{guard}}, T_{\text{preheat}})$ steps stay concise (`<= 300` lines).

use std::collections::HashSet;

use chrono::DateTime;
use chrono_tz::Tz;
use serde_json::Value;

use super::chain::filter_target_list;
use super::humidity::HumidityEvalParams;
use super::runner::RulesEngine;
use super::schedule::HeatingScheduleRule;
use super::scopes::{
    ScopeConfigMap, parse_feature_cfg, resolve_preheat_state, resolve_schedule_transition,
    resolve_scheduled_base_temp,
};
use super::trace::RuleSet;
use crate::core::domain_constants::automation::automation_identifiers::{
    HEATING_SCHEDULE, HUMIDITY_CONTROL,
};
use crate::core::time_util::{normalize_ain, now_epoch_f64};
use crate::models::automation::{
    AdaptiveStartConfig, HeatingScheduleConfig, HumidityControlConfig,
};

impl RulesEngine {
    /// Runs `AdaptiveStart` (`Pre-Heat`) and returns targets not currently pre-heating.
    pub(super) async fn run_adaptive_start_step(
        &self,
        rules: &mut RuleSet,
        configs: &ScopeConfigMap,
        all_targets: &[String],
        active_targets: &[String],
        is_global: bool,
        now_dt: DateTime<Tz>,
    ) -> Vec<String> {
        if all_targets.is_empty() {
            return active_targets.to_vec();
        }
        self.reconcile_schedule_aligned_overrides(rules, configs, active_targets, now_dt);
        let eligible = self.prepare_adaptive_candidates(rules, all_targets, active_targets);
        let (preheat_on, adp_opt) = resolve_bound_adaptive_cfg(configs, eligible, is_global);
        let Some(adp_cfg) = adp_opt else {
            rules
                .adaptive_start
                .clear_devices(all_targets, preheat_on, Some(&self.registry));
            return active_targets.to_vec();
        };
        let next_trans = resolve_schedule_transition(configs, now_dt);
        rules
            .adaptive_start
            .evaluate(
                &adp_cfg,
                true,
                &self.registry,
                &self.db,
                self.weather_service.as_deref(),
                &self.aha,
                next_trans,
                now_dt.timezone(),
            )
            .await;
        let post_ts = now_epoch_f64();
        active_targets
            .iter()
            .filter(|t| !rules.adaptive_start.is_device_preheating(t, post_ts))
            .cloned()
            .collect()
    }

    /// Clears window-opened, suppressed, and manually overridden `AdaptiveStart` latches.
    fn prepare_adaptive_candidates(
        &self,
        rules: &mut RuleSet,
        all_targets: &[String],
        active_targets: &[String],
    ) -> Vec<String> {
        let now_ts = now_epoch_f64();
        let win_rel: Vec<String> = all_targets
            .iter()
            .filter(|t| {
                rules.adaptive_start.is_device_preheating(t, now_ts)
                    && self
                        .registry
                        .get_device(t)
                        .is_some_and(|d| d.as_thermostat().is_some_and(|tm| tm.window_open))
            })
            .cloned()
            .collect();
        if !win_rel.is_empty() {
            rules.schedule.invalidate_devices(&win_rel);
        }
        let active_norm: HashSet<String> =
            active_targets.iter().map(|t| normalize_ain(t)).collect();
        let suppressed: Vec<String> = all_targets
            .iter()
            .filter(|t| !active_norm.contains(&normalize_ain(t)))
            .cloned()
            .collect();
        if !suppressed.is_empty() {
            rules
                .adaptive_start
                .clear_devices(&suppressed, false, Some(&self.registry));
        }
        let overridden: Vec<String> = active_targets
            .iter()
            .filter(|t| rules.schedule.is_manual_override_active(t))
            .cloned()
            .collect();
        if !overridden.is_empty() {
            rules
                .adaptive_start
                .clear_devices(&overridden, true, Some(&self.registry));
        }
        active_targets
            .iter()
            .filter(|t| !rules.schedule.is_manual_override_active(t))
            .cloned()
            .collect()
    }

    /// Reconciles intra-slot manual overrides (physical dial turns & resets) on unguarded devices.
    fn reconcile_schedule_aligned_overrides(
        &self,
        rules: &mut RuleSet,
        configs: &ScopeConfigMap,
        active_targets: &[String],
        now_dt: DateTime<Tz>,
    ) {
        let (sch_on, sch_cfg) =
            parse_feature_cfg::<HeatingScheduleConfig>(configs, HEATING_SCHEDULE);
        if !sch_on || active_targets.is_empty() {
            return;
        }
        let now_ts = now_epoch_f64();
        let boosting = rules.humidity.active_boost_ains();
        let cutoff = rules.energy_guard.active_cutoff_ains();
        let unguarded: Vec<String> = active_targets
            .iter()
            .filter(|t| {
                let norm = normalize_ain(t);
                !rules.adaptive_start.is_device_preheating(t, now_ts)
                    && !boosting.contains(&norm)
                    && !cutoff.contains(&norm)
            })
            .cloned()
            .collect();
        rules
            .schedule
            .reconcile_intra_slot_overrides(&unguarded, &sch_cfg, &self.registry, now_dt);
    }

    /// Runs `HumidityControl` v2 with $T_{\text{eff}} = \max(T_{\text{guard}}, T_{\text{preheat}})$.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn run_humidity_step(
        &self,
        rules: &mut RuleSet,
        configs: &ScopeConfigMap,
        non_summer: &[String],
        post_preheat: &[String],
        is_global: bool,
        all_targets: &[String],
        now_dt: DateTime<Tz>,
    ) -> Vec<String> {
        let prev_guarded = rules.humidity.active_boost_ains();
        let (hum_on, raw) = parse_feature_cfg::<HumidityControlConfig>(configs, HUMIDITY_CONTROL);
        let (cfg, allow) = self
            .prepare_humidity_scope_config(
                rules,
                raw.sanitized(),
                non_summer,
                all_targets,
                is_global,
            )
            .await;
        let overrides = resolve_humidity_overrides(rules, configs);
        let base = resolve_scheduled_base_temp(configs, now_dt);
        let active_slot = resolve_active_schedule_slot_id(configs, now_dt);
        let ctx = (allow, base, active_slot, non_summer, all_targets);
        self.dispatch_humidity_scope(rules, hum_on, &cfg, ctx, &overrides)
            .await;
        self.finalize_humidity_step(
            rules,
            configs,
            (non_summer, post_preheat),
            (&prev_guarded, &overrides),
            now_dt,
        )
        .await
    }

    /// Invokes active `HumidityControlRule::evaluate` or passive scope release/enrichment.
    async fn dispatch_humidity_scope(
        &self,
        rules: &mut RuleSet,
        hum_on: bool,
        hum_cfg: &HumidityControlConfig,
        (heating_allowed, sched_base, active_slot_id, non_summer, all_targets): (
            bool,
            Option<f64>,
            Option<String>,
            &[String],
            &[String],
        ),
        overrides: &HashSet<String>,
    ) {
        if hum_on && (!all_targets.is_empty() || !hum_cfg.sensor_ain.trim().is_empty()) {
            let p = HumidityEvalParams {
                scheduled_base_temp: sched_base,
                active_slot_id,
                heating_allowed,
                manual_override_ains: overrides,
            };
            rules
                .humidity
                .evaluate(
                    hum_cfg,
                    &self.registry,
                    self.weather_service.as_deref(),
                    &self.aha,
                    &self.db,
                    p,
                )
                .await;
        } else {
            self.release_inactive_humidity_scope(
                rules,
                hum_cfg,
                non_summer,
                overrides.clone(),
                sched_base,
            )
            .await;
        }
    }

    /// Releases blocked summer/vacation actors and resolves `(bound_humidity_config, heating_allowed)`.
    async fn prepare_humidity_scope_config(
        &self,
        rules: &mut RuleSet,
        mut hum_cfg: HumidityControlConfig,
        non_summer: &[String],
        all_targets: &[String],
        is_global: bool,
    ) -> (HumidityControlConfig, bool) {
        let allowed_norm: HashSet<String> = non_summer.iter().map(|t| normalize_ain(t)).collect();
        let blocked: Vec<String> = all_targets
            .iter()
            .filter(|t| !allowed_norm.contains(&normalize_ain(t)))
            .cloned()
            .collect();
        if !blocked.is_empty() {
            rules
                .humidity
                .release_scope_devices(&blocked, &self.registry, &self.aha, None, false)
                .await;
        }
        let current = if hum_cfg.actor_ain.is_empty() {
            all_targets.to_vec()
        } else if is_global {
            filter_target_list(&hum_cfg.actor_ain, all_targets)
        } else {
            hum_cfg.actor_ain.clone()
        };
        let eligible: Vec<String> = current
            .iter()
            .filter(|t| allowed_norm.contains(&normalize_ain(t)))
            .cloned()
            .collect();
        let heating_allowed = !eligible.is_empty();
        hum_cfg.actor_ain = if heating_allowed { eligible } else { current };
        (hum_cfg, heating_allowed)
    }

    /// Releases active boosts and enriches passive psychrometrics when `HumidityControl` is off.
    async fn release_inactive_humidity_scope(
        &self,
        rules: &mut RuleSet,
        hum_cfg: &HumidityControlConfig,
        non_summer: &[String],
        overrides: HashSet<String>,
        sched_base: Option<f64>,
    ) {
        rules.humidity.cycle_override_ains = overrides;
        if !non_summer.is_empty() {
            rules
                .humidity
                .release_scope_devices(non_summer, &self.registry, &self.aha, sched_base, true)
                .await;
            rules
                .humidity
                .clear_manual_targets(non_summer, &self.registry);
        }
        rules.humidity.enrich_passive_scope(
            hum_cfg,
            &self.registry,
            self.weather_service.as_deref(),
            sched_base,
        );
    }

    /// Re-syncs `PresenceProfiling` / `HeatingSchedule` on released devices and filters boosting AINs.
    async fn finalize_humidity_step(
        &self,
        rules: &mut RuleSet,
        configs: &ScopeConfigMap,
        (non_summer, post_preheat): (&[String], &[String]),
        (prev_guarded, overrides): (&HashSet<String>, &HashSet<String>),
        now_dt: DateTime<Tz>,
    ) -> Vec<String> {
        let boosting = rules.humidity.active_boost_ains();
        let released_away = collect_released_ains(non_summer, prev_guarded, &boosting, |n| {
            rules.presence.last_setback_ains.contains(n)
        });
        if !released_away.is_empty() {
            drop(
                self.run_presence_step(rules, configs, &released_away, now_dt)
                    .await,
            );
        }
        let released_sched = collect_released_ains(post_preheat, prev_guarded, &boosting, |n| {
            !overrides.contains(n)
        });
        if !released_sched.is_empty() {
            rules.schedule.invalidate_devices(&released_sched);
        }
        post_preheat
            .iter()
            .filter(|t| !boosting.contains(&normalize_ain(t)))
            .cloned()
            .collect()
    }
}

// =============================================================================
/// Resolves `(preheat_on, bound_adaptive_config)` for `eligible` targets in `configs`.
fn resolve_bound_adaptive_cfg(
    configs: &ScopeConfigMap,
    mut eligible: Vec<String>,
    is_global: bool,
) -> (bool, Option<AdaptiveStartConfig>) {
    let (preheat_on, adp_map) = resolve_preheat_state(configs);
    let mut adp_cfg: AdaptiveStartConfig =
        serde_json::from_value(Value::Object(adp_map)).unwrap_or_default();
    if is_global && (!adp_cfg.target_ains.is_empty() || !adp_cfg.target_ain.trim().is_empty()) {
        let exp = if !adp_cfg.target_ains.is_empty() {
            adp_cfg.target_ains.clone()
        } else {
            vec![adp_cfg.target_ain.clone()]
        };
        eligible = filter_target_list(&exp, &eligible);
    }
    if !preheat_on || eligible.is_empty() {
        return (preheat_on, None);
    }
    adp_cfg.target_ain = eligible[0].clone();
    adp_cfg.target_ains = eligible;
    (true, Some(adp_cfg))
}

// =============================================================================
/// Resolves active manual overrides from both `HeatingSchedule` and `HumidityControl`.
fn resolve_humidity_overrides(rules: &RuleSet, configs: &ScopeConfigMap) -> HashSet<String> {
    let mut overrides = rules.humidity.manual_override_ains();
    let (sch_on, _) = parse_feature_cfg::<HeatingScheduleConfig>(configs, HEATING_SCHEDULE);
    if sch_on {
        overrides.extend(rules.schedule.manual_override_ains());
    }
    overrides
}

// =============================================================================
/// Resolves the active `HeatingSchedule` slot identifier when scheduled in `configs`.
pub(super) fn resolve_active_schedule_slot_id(
    configs: &ScopeConfigMap,
    now_dt: DateTime<Tz>,
) -> Option<String> {
    let (sch_on, sch_cfg) = parse_feature_cfg::<HeatingScheduleConfig>(configs, HEATING_SCHEDULE);
    sch_on.then(|| HeatingScheduleRule::resolve_active_slot(&sch_cfg, now_dt).0)
}

// =============================================================================
/// Filters `candidates` that just exited `prev_guarded -> !boosting` and satisfy `pred`.
fn collect_released_ains<F>(
    candidates: &[String],
    prev_guarded: &HashSet<String>,
    boosting: &HashSet<String>,
    pred: F,
) -> Vec<String>
where
    F: Fn(&str) -> bool,
{
    candidates
        .iter()
        .filter(|t| {
            let n = normalize_ain(t);
            prev_guarded.contains(&n) && !boosting.contains(&n) && pred(&n)
        })
        .cloned()
        .collect()
}

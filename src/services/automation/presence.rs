//! `PresenceProfiling` (`Auto-Away`) rule via TR-064 smartphone Wi-Fi host tracking.
//!
//! Queries active LAN/WLAN MAC addresses once per `RulesEngine` cycle, persists
//! deduplicated `presence_history` pings, and lowers scope thermostats after all
//! tracked MACs have been absent for `timeout_minutes` (respecting `HumidityGuard`).

use std::collections::{HashMap, HashSet};

use super::actuation::{RULE_TEMP_EPSILON, dispatch_thermostat_target};
use crate::core::domain_constants::{
    automation::automation_defaults::FROST_PROTECTION_TEMP,
    hardware::{device_types, fritz_api::MAX_THERMOSTAT_TEMP},
};
use crate::core::logger::Logger;
use crate::core::time_util::{normalize_ain, now_epoch_f64};
use crate::db::Database;
use crate::models::automation::PresenceProfilingConfig;
use crate::models::device::DeviceState;
use crate::models::registry::StateRegistry;
use crate::services::fritz::{FritzAhaClient, FritzTr064Client};

// =============================================================================
/// `PresenceProfiling` (`Auto-Away`) rule via TR-064 smartphone Wi-Fi host tracking.
#[derive(Debug)]
pub struct PresenceProfilingRule {
    /// Normalized AINs currently in away setback.
    pub last_setback_ains: HashSet<String>,
    /// Pre-setback target temperatures per normalized AIN.
    pre_setback_targets: HashMap<String, f64>,
    /// Scheduled base temperature at which setback was last applied per normalized AIN.
    setback_applied_base: HashMap<String, Option<f64>>,
    /// Normalized AINs manually overridden while away mapped to their schedule slot at override.
    manual_bypass_slots: HashMap<String, Option<String>>,
    /// True while running inside a `RulesEngine` multi-scope cycle.
    in_engine_cycle: bool,
    /// Per-cycle cache of active lowercased router MACs.
    cycle_active_macs: Option<HashSet<String>>,
    /// Per-cycle deduplication set of already recorded MAC presence pings.
    cycle_pinged_macs: HashSet<String>,
    /// Application logger.
    logger: Logger,
}

impl PresenceProfilingRule {
    /// Creates a new [`PresenceProfilingRule`].
    #[must_use]
    pub fn new(logger: Logger) -> Self {
        Self {
            last_setback_ains: HashSet::new(),
            pre_setback_targets: HashMap::new(),
            setback_applied_base: HashMap::new(),
            manual_bypass_slots: HashMap::new(),
            in_engine_cycle: false,
            cycle_active_macs: None,
            cycle_pinged_macs: HashSet::new(),
            logger,
        }
    }

    /// Records a manual thermostat override until return or the next `HeatingSchedule` slot boundary.
    pub fn record_manual_override(&mut self, ain: &str, active_slot_id: Option<&str>) {
        let norm = normalize_ain(ain);
        self.manual_bypass_slots
            .insert(norm.clone(), active_slot_id.map(str::to_owned));
        self.last_setback_ains.remove(&norm);
        self.setback_applied_base.remove(&norm);
        self.pre_setback_targets.remove(&norm);
    }

    /// Expires `Auto-Away` manual bypasses once `HeatingSchedule` transitions into a new slot.
    pub fn expire_slot_bypasses(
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
                .manual_bypass_slots
                .get(&key)
                .is_some_and(|saved| saved.as_deref() != Some(active_slot))
            {
                self.manual_bypass_slots.remove(&key);
            }
        }
    }

    /// Initializes per-cycle TR-064 and `presence_history` deduplication caches.
    pub fn begin_cycle(&mut self) {
        self.last_setback_ains.clear();
        self.in_engine_cycle = true;
        self.cycle_active_macs = None;
        self.cycle_pinged_macs.clear();
    }

    /// Clears per-cycle caches after `RulesEngine` finishes all scopes.
    pub fn end_cycle(&mut self) {
        self.in_engine_cycle = false;
        self.cycle_active_macs = None;
        self.cycle_pinged_macs.clear();
    }

    /// Evaluates Wi-Fi presence and applies/restores away setback across `config.affected_devices`.
    #[allow(clippy::too_many_arguments)]
    pub async fn evaluate(
        &mut self,
        config: &PresenceProfilingConfig,
        is_active: bool,
        registry: &StateRegistry,
        db: &Database,
        aha: &FritzAhaClient,
        tr064: &FritzTr064Client,
        scheduled_base_temp: Option<f64>,
    ) {
        if !self.in_engine_cycle {
            self.last_setback_ains.clear();
        }
        if config.tracked_mac_addresses.is_empty() {
            return;
        }
        let active_macs = self.resolve_connected_macs(tr064).await;
        let anyone_home = self
            .record_presence_pings(&config.tracked_mac_addresses, &active_macs, db)
            .await;

        if is_active && !config.learning_mode_only && !anyone_home {
            if has_timeout_expired(&config.tracked_mac_addresses, config.timeout_minutes, db).await
            {
                self.apply_away_setback(config, registry, aha, scheduled_base_temp)
                    .await;
            }
        } else if anyone_home {
            self.restore_from_setback(config, registry, aha, scheduled_base_temp)
                .await;
        } else if !is_active {
            self.manual_bypass_slots.clear();
        }
    }

    /// Resolves active router MACs once per cycle via TR-064.
    async fn resolve_connected_macs(&mut self, tr064: &FritzTr064Client) -> HashSet<String> {
        if self.in_engine_cycle
            && let Some(ref cached) = self.cycle_active_macs
        {
            return cached.clone();
        }
        let fetched = match tr064.get_connected_hosts().await {
            Ok(hosts) => hosts
                .into_iter()
                .map(|h| h.mac.trim().to_ascii_lowercase())
                .filter(|m| !m.is_empty())
                .collect(),
            Err(err) => {
                self.logger
                    .warning(&format!("Failed querying TR-064 hosts: {err}"));
                HashSet::new()
            }
        };
        if self.in_engine_cycle {
            self.cycle_active_macs = Some(fetched.clone());
        }
        fetched
    }

    /// Persists unrecorded MAC pings in SQLite and returns `true` if any tracked MAC is online.
    async fn record_presence_pings(
        &mut self,
        tracked: &[String],
        active_macs: &HashSet<String>,
        db: &Database,
    ) -> bool {
        let mut anyone_home = false;
        let mut to_insert: Vec<(String, bool)> = Vec::new();
        for mac in tracked {
            let norm = mac.trim().to_ascii_lowercase();
            if !norm.is_empty() {
                let home = active_macs.contains(&norm);
                anyone_home = anyone_home || home;
                if !self.in_engine_cycle || self.cycle_pinged_macs.insert(norm.clone()) {
                    to_insert.push((norm, home));
                }
            }
        }
        if !to_insert.is_empty() {
            persist_presence_batch(db, to_insert, &self.logger).await;
        }
        anyone_home
    }

    /// Lowers target temperature on scope thermostats when all tracked MACs are away.
    async fn apply_away_setback(
        &mut self,
        config: &PresenceProfilingConfig,
        registry: &StateRegistry,
        aha: &FritzAhaClient,
        scheduled_base: Option<f64>,
    ) {
        for dev in resolve_presence_candidates(config, registry) {
            self.apply_single_away_setback(&dev, config, registry, aha, scheduled_base)
                .await;
        }
    }

    /// Evaluates and dispatches away setback for a single eligible thermostat `dev`.
    async fn apply_single_away_setback(
        &mut self,
        dev: &DeviceState,
        config: &PresenceProfilingConfig,
        registry: &StateRegistry,
        aha: &FritzAhaClient,
        scheduled_base: Option<f64>,
    ) {
        let norm = normalize_ain(&dev.ain);
        if self.manual_bypass_slots.contains_key(&norm) {
            return;
        }
        self.last_setback_ains.insert(norm.clone());
        let cur_t = dev.as_thermostat().map_or(0.0, |t| t.temperature_target);
        let saved = *self
            .pre_setback_targets
            .entry(norm.clone())
            .or_insert(cur_t);
        if dev.humidity_guard_active {
            self.setback_applied_base.remove(&norm);
            return;
        }
        if self.setback_applied_base.get(&norm) == Some(&scheduled_base) {
            return;
        }
        self.setback_applied_base.insert(norm, scheduled_base);
        let setback =
            compute_setback_target(scheduled_base.unwrap_or(saved), config.away_temp_offset);
        let is_sched = scheduled_base.is_some();
        self.dispatch_away_setback_if_needed(dev, cur_t, setback, is_sched, registry, aha)
            .await;
    }

    /// Sends `setback` to `dev` when required by scheduled or unscheduled setback comparison.
    async fn dispatch_away_setback_if_needed(
        &self,
        dev: &DeviceState,
        cur_t: f64,
        setback: f64,
        is_scheduled: bool,
        registry: &StateRegistry,
        aha: &FritzAhaClient,
    ) {
        let should_send = if is_scheduled {
            (cur_t - setback).abs() >= RULE_TEMP_EPSILON
        } else {
            cur_t > setback
        };
        if should_send {
            self.logger
                .info(&format!("Presence setback on {} to {setback}°C.", dev.name));
            if let Err(err) = dispatch_thermostat_target(dev, setback, registry, aha).await {
                self.logger.warning(&format!(
                    "Failed dispatching presence setback on {}: {err}",
                    dev.name
                ));
            }
        }
    }

    /// Restores pre-setback setpoints when a resident reconnects to Wi-Fi.
    async fn restore_from_setback(
        &mut self,
        config: &PresenceProfilingConfig,
        registry: &StateRegistry,
        aha: &FritzAhaClient,
        scheduled_base: Option<f64>,
    ) {
        for dev in resolve_presence_candidates(config, registry) {
            let norm = normalize_ain(&dev.ain);
            self.manual_bypass_slots.remove(&norm);
            self.setback_applied_base.remove(&norm);
            let restore = self.pre_setback_targets.remove(&norm);
            if !dev.humidity_guard_active
                && scheduled_base.is_none()
                && let Some(temp) = restore.filter(|&t| t > 0.0)
            {
                self.logger
                    .info(&format!("Presence restored on {} -> {temp}°C.", dev.name));
                if let Err(err) = dispatch_thermostat_target(&dev, temp, registry, aha).await {
                    self.logger.warning(&format!(
                        "Failed restoring presence target on {}: {err}",
                        dev.name
                    ));
                }
            }
        }
    }
}

// =============================================================================
/// Writes a batch of `(mac, is_present)` records in a single SQLite transaction.
async fn persist_presence_batch(db: &Database, batch: Vec<(String, bool)>, logger: &Logger) {
    let now_ts = now_epoch_f64();
    if let Err(err) = db
        .run_blocking(move |d| {
            d.with_tx(|tx| {
                for (mac, home) in &batch {
                    d.insert_presence_ping_on(tx, mac, *home, Some(now_ts))?;
                }
                Ok(())
            })
        })
        .await
    {
        logger.warning(&format!("Failed recording presence history pings: {err}"));
    }
}

// =============================================================================
/// Computes clamped away setback target (`°C`) from `base` and `away_temp_offset`.
fn compute_setback_target(base: f64, away_temp_offset: f64) -> f64 {
    let raw = if away_temp_offset >= 5.0 {
        away_temp_offset
    } else {
        base + away_temp_offset
    };
    raw.clamp(FROST_PROTECTION_TEMP, MAX_THERMOSTAT_TEMP)
}

// =============================================================================
/// Returns `true` when every tracked MAC has been absent for at least `timeout_minutes`.
async fn has_timeout_expired(tracked: &[String], timeout_minutes: u64, db: &Database) -> bool {
    let macs = tracked.to_vec();
    let now = now_epoch_f64();
    let threshold = (timeout_minutes as f64) * 60.0;
    db.run_blocking(move |d| {
        for mac in &macs {
            if let Ok(Some(last_seen)) = d.get_last_presence_seen(mac)
                && (now - last_seen) < threshold
            {
                return Ok(false);
            }
        }
        Ok(true)
    })
    .await
    .unwrap_or(false)
}

// =============================================================================
/// Resolves target thermostat [`DeviceState`] entries for `PresenceProfiling`.
fn resolve_presence_candidates(
    config: &PresenceProfilingConfig,
    registry: &StateRegistry,
) -> Vec<DeviceState> {
    let raw: Vec<DeviceState> = if config.affected_devices.is_empty() {
        registry.get_all_devices()
    } else {
        config
            .affected_devices
            .iter()
            .filter_map(|a| registry.get_device(a))
            .collect()
    };
    raw.into_iter()
        .filter(|d| {
            matches!(
                d.device_type.as_str(),
                device_types::THERMOSTAT | device_types::THERMOSTAT_GROUP
            )
        })
        .collect()
}

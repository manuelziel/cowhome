//! Cyclic FritzBox Smart Home (`AHA`) and Router (`TR-064`) background polling worker.
//!
//! Coordinates the periodic polling loop, physical radiator dial auto-sync across
//! software groups, Digital Twin updates, and single-transaction SQLite batch commits.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};
use tokio::sync::watch;

use super::maintenance::init_prune_date_guard;
use super::state_builder::{
    TEMP_CHANGE_THRESHOLD, apply_software_group_authority, build_device_state,
    build_software_group_ain_map, resolve_display_name,
};
use super::sync_logic::{preserve_enriched_twin_state, resolve_effective_user_target};
use crate::core::constants::service_defaults::{
    DEFAULT_FRITZBOX_POLL_SECS, DEFAULT_RATE_LIMIT_WINDOW_SECS, WORKER_MIN_SLEEP_SECS,
    WORKER_STARTUP_DELAY_SECS,
};
use crate::core::domain_constants::{
    analytics::history_defaults::DEFAULT_RETENTION_DAYS,
    automation::sync_defaults::TARGET_HOLD_SECONDS,
    hardware::{device_types, fritz_bitmask, special_devices::ROUTER_AIN},
};
use crate::core::error::{AppError, AppResult};
use crate::core::logger::Logger;
use crate::core::time_util::{normalize_ain, now_epoch_f64};
use crate::db::Database;
use crate::models::device::DeviceState;
use crate::models::registry::StateRegistry;
use crate::services::fritz::{FritzAhaClient, FritzTr064Client, ParsedDeviceList, RawAhaDevice};
use crate::services::rate_limiter::RateLimiter;
use crate::services::weather::WeatherService;
use crate::services::{is_stop_signaled, run_until_shutdown, wait_or_stop};

// =============================================================================
/// Mutable inter-cycle tracking state owned by [`FritzPollingWorker`].
#[derive(Debug, Default)]
pub(super) struct WorkerCycleState {
    /// Previous user target temperatures per normalized AIN for dial-turn group sync.
    pub last_target_temps: HashMap<String, f64>,
    /// Normalized AINs that have already logged an active FritzBox hardware offset warning.
    pub warned_fritz_offsets: HashSet<String>,
    /// Local `"YYYY-MM-DD"` date string of the most recent `00:00` auto-prune run.
    pub last_prune_date: Option<String>,
    /// Monotonic timestamp of the most recent rate-limiter cleanup.
    pub last_rl_cleanup: Option<Instant>,
}

// =============================================================================
/// Dependency bundle passed when constructing [`FritzPollingWorker`].
pub struct PollingWorkerDeps {
    /// Initial FritzBox poll interval in seconds.
    pub poll_interval_secs: u64,
    /// Initial rate-limiter window in seconds.
    pub rate_limit_window_secs: u64,
    /// Initial time-series history retention period in days.
    pub retention_days: u32,
    /// Shared Digital Twin registry.
    pub registry: Arc<StateRegistry>,
    /// Pooled SQLite `WAL` database.
    pub db: Database,
    /// FritzBox AHA client.
    pub aha: Arc<FritzAhaClient>,
    /// FritzBox TR-064 client.
    pub tr064: Arc<FritzTr064Client>,
    /// Optional rate limiter for periodic expired-key cleanup.
    pub rate_limiter: Option<Arc<RateLimiter>>,
    /// Optional weather service for psychrometrics & 5-day heating forecast.
    pub weather_service: Option<Arc<WeatherService>>,
    /// Application logger.
    pub logger: Logger,
}

// =============================================================================
/// Async background FritzBox polling worker shared via `Arc<FritzPollingWorker>`.
#[derive(Debug)]
pub struct FritzPollingWorker {
    /// Hot-reloadable `(poll_interval_secs, rate_limit_window_secs, retention_days)`.
    timing: RwLock<(u64, u64, u32)>,
    /// Digital Twin state registry.
    pub(super) registry: Arc<StateRegistry>,
    /// SQLite database.
    pub(super) db: Database,
    /// FritzBox AHA client.
    aha: Arc<FritzAhaClient>,
    /// FritzBox TR-064 client.
    pub(super) tr064: Arc<FritzTr064Client>,
    /// Optional HTTP rate limiter.
    pub(super) rate_limiter: Option<Arc<RateLimiter>>,
    /// Optional Open-Meteo weather service.
    pub(super) weather_service: Option<Arc<WeatherService>>,
    /// Inter-cycle dial-sync, warning, and prune state.
    pub(super) cycle_state: Mutex<WorkerCycleState>,
    /// Application logger.
    pub(super) logger: Logger,
}

impl FritzPollingWorker {
    /// Constructs a new [`FritzPollingWorker`] initialized from `deps`.
    #[must_use]
    pub fn new(deps: PollingWorkerDeps) -> Self {
        let tz_name = deps
            .weather_service
            .as_ref()
            .map_or_else(|| deps.db.default_timezone(), |ws| ws.get_timezone_name());
        let init_prune = init_prune_date_guard(now_epoch_f64(), &tz_name);
        Self {
            timing: RwLock::new((
                deps.poll_interval_secs.max(5),
                deps.rate_limit_window_secs,
                deps.retention_days.max(1),
            )),
            registry: deps.registry,
            db: deps.db,
            aha: deps.aha,
            tr064: deps.tr064,
            rate_limiter: deps.rate_limiter,
            weather_service: deps.weather_service,
            cycle_state: Mutex::new(WorkerCycleState {
                last_prune_date: init_prune,
                ..WorkerCycleState::default()
            }),
            logger: deps.logger,
        }
    }

    /// Updates `poll_interval_secs`, `rate_limit_window_secs`, and `retention_days` on `SIGHUP`.
    pub fn reconfigure(
        &self,
        poll_interval_secs: u64,
        rate_limit_window_secs: u64,
        retention_days: u32,
    ) {
        if let Ok(mut guard) = self.timing.write() {
            *guard = (
                poll_interval_secs.max(5),
                rate_limit_window_secs,
                retention_days.max(1),
            );
        }
    }

    /// Runs the periodic background polling loop until `shutdown_rx` signals `true`.
    pub async fn run_loop(self: Arc<Self>, mut shutdown_rx: watch::Receiver<bool>) {
        let init_interval = self
            .timing
            .read()
            .map_or(DEFAULT_FRITZBOX_POLL_SECS, |g| g.0);
        self.logger.info(&format!(
            "Starting FritzBox polling loop (Interval: {init_interval}s)"
        ));
        let startup = Duration::from_secs(WORKER_STARTUP_DELAY_SECS);
        if !wait_or_stop(&mut shutdown_rx, startup).await {
            self.run_poll_cycles(&mut shutdown_rx).await;
        }
        self.logger.info("Stopping FritzBox polling worker...");
    }

    /// Executes periodic FritzBox poll and maintenance cycles until shutdown is signaled.
    async fn run_poll_cycles(&self, shutdown_rx: &mut watch::Receiver<bool>) {
        loop {
            if is_stop_signaled(Some(shutdown_rx)) {
                break;
            }
            let started = Instant::now();
            self.execute_poll_cycle_interruptible(Some(shutdown_rx))
                .await;
            if is_stop_signaled(Some(shutdown_rx)) {
                break;
            }
            let (poll_secs, rl_win, retention_days) = self.timing.read().map_or(
                (
                    DEFAULT_FRITZBOX_POLL_SECS,
                    DEFAULT_RATE_LIMIT_WINDOW_SECS,
                    DEFAULT_RETENTION_DAYS,
                ),
                |g| *g,
            );
            self.cleanup_rate_limiter_if_due(started, rl_win);
            self.prune_history_if_due(now_epoch_f64(), retention_days)
                .await;
            let sleep_secs = poll_secs
                .saturating_sub(started.elapsed().as_secs())
                .max(WORKER_MIN_SLEEP_SECS);
            if wait_or_stop(shutdown_rx, Duration::from_secs(sleep_secs)).await {
                break;
            }
        }
    }

    /// Executes one complete AHA + TR-064 + Presence + atomic SQLite commit poll cycle.
    pub async fn execute_poll_cycle(&self) {
        self.execute_poll_cycle_interruptible(None).await;
    }

    /// Executes one poll cycle, cancelling in-flight read polls immediately on `shutdown_rx`.
    async fn execute_poll_cycle_interruptible(
        &self,
        mut shutdown_rx: Option<&mut watch::Receiver<bool>>,
    ) {
        let now_ts = now_epoch_f64();
        let Some((aha_res, router_state, presence_pings)) =
            self.poll_gateway_inputs(shutdown_rx.as_deref_mut()).await
        else {
            return;
        };
        if let Some(raw_devices) = self.unpack_aha_devices(aha_res) {
            self.process_and_commit_cycle(
                raw_devices,
                router_state,
                presence_pings,
                now_ts,
                shutdown_rx.as_deref(),
            )
            .await;
        } else {
            self.registry
                .update_device(ROUTER_AIN, router_state.clone());
            self.commit_atomic_batch(Vec::new(), router_state, presence_pings, now_ts)
                .await;
        }
    }

    /// Polls AHA devices, TR-064 router state, and Wi-Fi presence MACs, returning `None` on stop.
    async fn poll_gateway_inputs(
        &self,
        mut shutdown_rx: Option<&mut watch::Receiver<bool>>,
    ) -> Option<(
        AppResult<ParsedDeviceList>,
        DeviceState,
        Vec<(String, bool)>,
    )> {
        let aha_res =
            run_until_shutdown(shutdown_rx.as_deref_mut(), self.aha.get_devices()).await?;
        if matches!(aha_res, Err(AppError::Cancelled)) {
            return None;
        }
        let router =
            run_until_shutdown(shutdown_rx.as_deref_mut(), self.poll_router_device()).await?;
        let pings = run_until_shutdown(shutdown_rx, self.poll_configured_presence_macs()).await?;
        Some((aha_res, router, pings))
    }

    /// Extracts raw AHA devices, updates fallback firmware, and prunes suppressed shell AINs.
    fn unpack_aha_devices(
        &self,
        aha_res: AppResult<ParsedDeviceList>,
    ) -> Option<Vec<RawAhaDevice>> {
        match aha_res {
            Ok(list) => {
                if let Some(ref fw) = list.firmware_version {
                    self.tr064.set_fallback_firmware(Some(fw));
                }
                for shell_ain in &list.suppressed_shell_ains {
                    self.registry.remove_device(shell_ain);
                }
                Some(list.devices)
            }
            Err(err) => {
                self.logger
                    .error(&format!("Failed to poll Smart Home devices: {err}"));
                None
            }
        }
    }

    /// Syncs software groups, builds Digital Twin states, and commits one atomic SQLite tx.
    async fn process_and_commit_cycle(
        &self,
        raw_devices: Vec<RawAhaDevice>,
        router_state: DeviceState,
        presence_pings: Vec<(String, bool)>,
        now_ts: f64,
        shutdown_rx: Option<&watch::Receiver<bool>>,
    ) {
        let Some((groups, custom_names)) = self.load_groups_and_names().await else {
            return;
        };
        if is_stop_signaled(shutdown_rx) {
            return;
        }
        self.sync_software_group_thermostats(&raw_devices, &groups, now_ts)
            .await;
        if is_stop_signaled(shutdown_rx) {
            return;
        }
        let mut built = self.build_polled_devices(&raw_devices, &groups, &custom_names);
        let baselines = self.load_missing_baselines(&built).await;
        self.apply_preservation_and_registry(&mut built, &baselines, now_ts);
        self.registry
            .update_device(ROUTER_AIN, router_state.clone());
        self.commit_atomic_batch(built, router_state, presence_pings, now_ts)
            .await;
        if !is_stop_signaled(shutdown_rx) {
            self.refresh_house_analytics().await;
        }
    }

    /// Builds sorted [`DeviceState`] entries enriched with display names and group authority.
    fn build_polled_devices(
        &self,
        raw_devices: &[RawAhaDevice],
        groups: &[Value],
        custom_names: &HashMap<String, String>,
    ) -> Vec<DeviceState> {
        let sw_map = build_software_group_ain_map(groups);
        let mut built: Vec<DeviceState> = raw_devices
            .iter()
            .map(|raw| {
                let disp =
                    resolve_display_name(&raw.ain, &raw.normalized_ain, &raw.name, custom_names);
                let sw_info = sw_map.get(&raw.normalized_ain);
                let grp_ain = sw_info.map(|i| i.prefixed_id.clone());
                let mut st = build_device_state(raw, disp, grp_ain, &self.db);
                apply_software_group_authority(&mut st, sw_info);
                self.warn_on_fritz_offset(&st);
                st
            })
            .collect();
        built.sort_by_key(|s| u8::from(s.device_type == device_types::THERMOSTAT));
        built
    }

    /// Applies target/sensor preservation onto `built` and updates `StateRegistry`.
    fn apply_preservation_and_registry(
        &self,
        built: &mut [DeviceState],
        baselines: &HashMap<String, Map<String, Value>>,
        now_ts: f64,
    ) {
        let mut last_targets = self
            .cycle_state
            .lock()
            .map(|g| g.last_target_temps.clone())
            .unwrap_or_default();
        let house_frsi = self.db.get_thermal_bridge_frsi();
        for st in built {
            let bmap = baselines.get(&st.ain);
            preserve_enriched_twin_state(
                st,
                &self.registry,
                bmap,
                self.weather_service.as_deref(),
                house_frsi,
                &mut last_targets,
                now_ts,
            );
            self.registry.update_device(&st.ain, st.clone());
        }
        if let Ok(mut guard) = self.cycle_state.lock() {
            guard.last_target_temps = last_targets;
        }
    }

    /// Mirrors physical radiator dial changes across members of the same software group.
    async fn sync_software_group_thermostats(
        &self,
        devices: &[RawAhaDevice],
        groups: &[Value],
        now_ts: f64,
    ) {
        if groups.is_empty() {
            return;
        }
        let mut last_targets = self
            .cycle_state
            .lock()
            .map(|g| g.last_target_temps.clone())
            .unwrap_or_default();
        let mut current_targets =
            self.collect_polled_thermostat_targets(devices, &mut last_targets, now_ts);

        for grp in groups {
            let gname = grp.get("name").and_then(Value::as_str).unwrap_or("Unknown");
            let Some(members) = grp.get("members").and_then(Value::as_array) else {
                continue;
            };
            let norm_members: Vec<String> = members
                .iter()
                .filter_map(Value::as_str)
                .map(normalize_ain)
                .collect();
            let changed_src = norm_members.iter().find_map(|norm| {
                let (cur, prev) = (*current_targets.get(norm)?, *last_targets.get(norm)?);
                ((cur - prev).abs() > TEMP_CHANGE_THRESHOLD).then(|| (norm.clone(), cur))
            });
            if let Some((src_ain, target_temp)) = changed_src {
                self.mirror_group_target(
                    gname,
                    &norm_members,
                    &src_ain,
                    target_temp,
                    &mut current_targets,
                    &mut last_targets,
                    now_ts,
                )
                .await;
            }
        }
        last_targets.extend(current_targets);
        if let Ok(mut guard) = self.cycle_state.lock() {
            guard.last_target_temps = last_targets;
        }
    }

    /// Collects effective user targets for polled thermostats while respecting active holds.
    fn collect_polled_thermostat_targets(
        &self,
        devices: &[RawAhaDevice],
        last_targets: &mut HashMap<String, f64>,
        now_ts: f64,
    ) -> HashMap<String, f64> {
        let mut current_targets = HashMap::new();
        for dev in devices {
            if (dev.bitmask & fritz_bitmask::THERMOSTAT) == 0 && dev.hkr_temp.is_none() {
                continue;
            }
            let raw_t = dev.target_temperature.unwrap_or(0.0);
            let eff_t =
                resolve_effective_user_target(&self.registry, &dev.ain, raw_t, None, now_ts);
            current_targets.insert(dev.normalized_ain.clone(), eff_t);
            if let Some(prev) = self.registry.get_device(&dev.ain)
                && prev
                    .as_thermostat()
                    .is_some_and(|t| t.target_hold_until > now_ts)
            {
                last_targets.insert(dev.normalized_ain.clone(), eff_t);
            }
        }
        current_targets
    }

    /// Sends `set_target_temperature` to all sibling thermostats in `norm_members`.
    #[allow(clippy::too_many_arguments)]
    async fn mirror_group_target(
        &self,
        group_name: &str,
        norm_members: &[String],
        source_ain: &str,
        target_temp: f64,
        current_targets: &mut HashMap<String, f64>,
        last_targets: &mut HashMap<String, f64>,
        now_ts: f64,
    ) {
        self.logger.info(&format!(
            "Auto-Sync: Group '{group_name}' changed on {source_ain} -> {target_temp}°C"
        ));
        for sib in norm_members {
            if sib == source_ain {
                continue;
            }
            let Some(&sib_cur) = current_targets.get(sib) else {
                continue;
            };
            if (sib_cur - target_temp).abs() <= TEMP_CHANGE_THRESHOLD {
                continue;
            }
            match self.aha.set_target_temperature(sib, target_temp).await {
                Ok(()) => {
                    current_targets.insert(sib.clone(), target_temp);
                    last_targets.insert(sib.clone(), target_temp);
                    self.registry.mutate_device(sib, |dev| {
                        if let Some(t) = dev.as_thermostat_mut() {
                            t.temperature_target = target_temp;
                            t.hardware_target_temperature = Some(target_temp);
                            t.target_hold_until = now_ts + TARGET_HOLD_SECONDS;
                        }
                    });
                }
                Err(err) => {
                    self.logger.warning(&format!(
                        "Auto-Sync failed for {sib} in group '{group_name}': {err}"
                    ));
                }
            }
        }
    }
}

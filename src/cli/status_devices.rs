//! Digital Twin device, software group, efficiency, & energy CLI formatters (`cowhome status`).
//!
//! Follows `_project-resources/docs/design_guidelines.md` (`ANSI/ISA-18.2` Calm UI & § 8):
//! renders aligned device tables via [`ConsolePrinter::print_table_aligned`], uses
//! `20.8 °C -> 21.0 °C` setpoint notation, pairs anomalies with explicit symbols (`✓`/`✗`),
//! and hides routine background noise such as nominal battery percentages (`> 20%`).

use std::collections::HashMap;

use serde_json::Value;

use crate::cli::output::{ColumnAlign, ConsolePrinter};
use crate::core::building_physics::format_insulation_class_label;
use crate::core::constants::cli_style::{
    ANSI_CYAN, ANSI_GREEN, ANSI_RED, ANSI_YELLOW, SYM_ERR, SYM_OK,
};
use crate::core::domain_constants::{
    analytics::energy_defaults::{
        BUDGET_STATUS_EXCEEDED, BUDGET_STATUS_SPIKE_TOLERATED, BUDGET_STATUS_WARNING,
    },
    automation::automation_defaults::{
        ENERGY_GUARD_STATUS_CUTOFF_ACTIVE, ENERGY_GUARD_STATUS_EXCEEDED,
        ENERGY_GUARD_STATUS_MANUAL_BYPASS, ENERGY_GUARD_STATUS_TREND_WARNING,
        ENERGY_GUARD_STATUS_WARNING, FROST_RISK_TRIGGER_TEMP_C,
    },
    hardware::{device_capabilities, device_types, fritz_api::LOW_BATTERY_THRESHOLD},
};

/// Column headers used by [`ConsolePrinter::print_table_aligned`] for Smart Home device lists.
const DEVICE_TABLE_HEADERS: &[&str] = &["Device", "Type", "AIN", "Telemetry"];

/// Column alignments (`Left` text, `Right` numeric/AIN identifier).
const DEVICE_TABLE_ALIGN: &[ColumnAlign] = &[
    ColumnAlign::Left,
    ColumnAlign::Left,
    ColumnAlign::Right,
    ColumnAlign::Left,
];

// =============================================================================
/// Renders 24h Heating Efficiency, Smart Energy, Software Groups, & Smart Home Devices.
pub fn render_state_section(data: &Value, printer: ConsolePrinter) {
    let eff = data.get("heating_efficiency");
    let en = data.get("energy_summary");
    render_heating_efficiency_line(eff, printer);
    render_energy_summary_line(en, printer);
    let has_prior = eff.is_some_and(|v| v.get("score").is_some())
        || en.is_some_and(|v| v.get("today_kwh").is_some());
    render_building_climate_line(data.get("building_climate"), has_prior);
    printer.print_subsection("Smart Home Devices");
    let Some(devices) = data.get("devices").and_then(Value::as_array) else {
        eprintln!("  No devices found in Digital Twin.");
        return;
    };
    if devices.is_empty() {
        eprintln!("  No devices found in Digital Twin.");
        return;
    }

    let (group_order, group_members, ungrouped) = partition_devices_by_group(devices);
    for gid in group_order {
        if let Some(mems) = group_members.get(&gid) {
            render_device_group(&gid, mems, printer);
        }
    }
    if !ungrouped.is_empty() {
        eprintln!("  {}", printer.colorize("Standalone Devices:", ANSI_GREEN));
        render_device_table(&ungrouped, printer);
    }
}

// =============================================================================
/// Renders the house-wide `DIN 4108-2` building insulation / `f_Rsi` summary line when present.
fn render_building_climate_line(bc_opt: Option<&Value>, has_prior: bool) {
    let Some(bc) = bc_opt else {
        return;
    };
    if let Some(frsi) = bc.get("thermal_bridge_frsi").and_then(Value::as_f64) {
        let cls = str_or_default(bc, "building_insulation_class", "standard_din");
        let label = format_insulation_class_label(cls);
        let lead = if has_prior { "" } else { "\n" };
        eprintln!("{lead}  Thermal bridge f_Rsi: {frsi:.2} · {label}");
    }
}

// =============================================================================
/// Renders the house-wide 24h `Heating Efficiency` summary line when present.
fn render_heating_efficiency_line(eff_opt: Option<&Value>, printer: ConsolePrinter) {
    let Some(eff) = eff_opt.filter(|v| v.get("score").is_some()) else {
        return;
    };
    let pct = eff
        .get("score_percent")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let dem = f64_or_zero(eff, "heating_demand_minutes");
    let out_t = f64_or_zero(eff, "avg_outdoor_temp");
    let sav = f64_or_zero(eff, "estimated_savings_percent");
    let rate_sfx = eff
        .get("heating_rate_c_per_hour")
        .and_then(Value::as_f64)
        .map_or_else(String::new, |r| format!("Rate +{r} °C/h · "));
    let badge = printer.colorize(&format!("{SYM_OK} {pct}%"), ANSI_GREEN);
    eprintln!(
        "\n  Heating Efficiency: {badge} · Demand {dem} min · {rate_sfx}Outdoor Ø {out_t} °C · Savings ~{sav}%"
    );
}

// =============================================================================
/// Renders the house-wide `Smart Energy` consumption & 30d forecast line.
fn render_energy_summary_line(en_opt: Option<&Value>, printer: ConsolePrinter) {
    let Some(en) = en_opt.filter(|v| v.get("today_kwh").is_some()) else {
        return;
    };
    let pw = f64_or_zero(en, "power_current_w");
    let tk = f64_or_zero(en, "today_kwh");
    let te = f64_or_zero(en, "today_cost_eur");
    let mk = f64_or_zero(en, "month_kwh");
    let me = f64_or_zero(en, "month_cost_eur");
    let pm = f64_or_zero(en, "projected_month_kwh");
    let pe = f64_or_zero(en, "projected_month_cost_eur");
    let badge = printer.colorize(&format!("{SYM_OK} {pw} W"), ANSI_GREEN);
    let budget_sfx = format_house_budget_suffix(en.get("budget"), printer);
    eprintln!(
        "  Smart Energy:       {badge} · Today {tk} kWh · {te:.2} € · 30d {mk} kWh · {me:.2} € · Forecast {pm} kWh · {pe:.2} €{budget_sfx}"
    );
}

// =============================================================================
/// Formats the optional dynamic annual budget suffix (`ANSI/ISA-18.2` symbol + label) for CLI.
fn format_house_budget_suffix(budget_opt: Option<&Value>, printer: ConsolePrinter) -> String {
    let Some(b) = budget_opt.filter(|v| f64_or_zero(v, "annual_budget_kwh") > 0.0) else {
        return String::new();
    };
    let allow = f64_or_zero(b, "dynamic_daily_allowance_kwh");
    match str_or_default(b, "budget_status", "") {
        BUDGET_STATUS_EXCEEDED => {
            let txt = format!("{SYM_ERR} Budget {allow} kWh/d [EXCEEDED]");
            format!(" · {}", printer.colorize(&txt, ANSI_RED))
        }
        BUDGET_STATUS_WARNING => {
            let txt = format!("{SYM_ERR} Budget {allow} kWh/d [WARN]");
            format!(" · {}", printer.colorize(&txt, ANSI_YELLOW))
        }
        BUDGET_STATUS_SPIKE_TOLERATED => format!(" · Budget {allow} kWh/d · spike ok"),
        _ => format!(" · Budget {allow} kWh/d"),
    }
}

// =============================================================================
/// Splits `/state` `devices` into ordered `(group_ids, group_members_map, ungrouped)`.
fn partition_devices_by_group(
    devices: &[Value],
) -> (Vec<String>, HashMap<String, Vec<&Value>>, Vec<&Value>) {
    let mut group_order: Vec<String> = Vec::new();
    let mut group_members: HashMap<String, Vec<&Value>> = HashMap::new();
    let mut ungrouped: Vec<&Value> = Vec::new();
    for dev in devices {
        let gid_opt = dev
            .get("group_id")
            .or_else(|| dev.get("group_ain"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        if let Some(gid) = gid_opt {
            if !group_members.contains_key(gid) {
                group_order.push(gid.to_owned());
            }
            group_members.entry(gid.to_owned()).or_default().push(dev);
        } else {
            ungrouped.push(dev);
        }
    }
    (group_order, group_members, ungrouped)
}

// =============================================================================
/// Renders one Software Group header (`Room Group` or `Switch Group`), badges, & member table.
fn render_device_group(gid: &str, members: &[&Value], printer: ConsolePrinter) {
    let first = members.first().copied();
    let gname = first
        .and_then(|m| m.get("managed_by").and_then(Value::as_str))
        .unwrap_or(gid);
    let first_thm = members
        .iter()
        .copied()
        .find(|m| str_or_default(m, "device_type", "") == device_types::THERMOSTAT);
    let target = first_thm.map_or(0.0, |m| f64_or_zero(m, "temperature_target"));
    let badge_sfx = format_group_badges(members, target);
    if first_thm.is_some() {
        let title = printer.colorize(&format!("Room Group: {gname}"), ANSI_GREEN);
        eprintln!("  {title} · {gid} · Target {target} °C{badge_sfx}");
    } else {
        let title = printer.colorize(&format!("Switch Group: {gname}"), ANSI_GREEN);
        eprintln!("  {title} · {gid}{badge_sfx}");
    }
    render_device_table(members, printer);
    eprintln!();
}

// =============================================================================
/// Builds `Pre-Heat`, `Humidity Guard`, & `EnergyGuard` badge suffix for a Group header.
fn format_group_badges(members: &[&Value], fallback_target: f64) -> String {
    let mut badges = Vec::new();
    if let Some(b) = resolve_group_preheat_badge(members, fallback_target) {
        badges.push(b);
    }
    if members
        .iter()
        .any(|m| m.get("humidity_guard_active").and_then(Value::as_bool) == Some(true))
    {
        badges.push(format!("{SYM_ERR} Guard active"));
    }
    let has_eg = |s: &str| {
        members
            .iter()
            .any(|m| m.get("energy_guard_status").and_then(Value::as_str) == Some(s))
    };
    if has_eg(ENERGY_GUARD_STATUS_CUTOFF_ACTIVE) {
        badges.push(format!("{SYM_ERR} Energy cutoff [CUTOFF]"));
    } else if has_eg(ENERGY_GUARD_STATUS_MANUAL_BYPASS) {
        badges.push(format!("{SYM_ERR} Energy bypass [BYPASS]"));
    } else if has_eg(ENERGY_GUARD_STATUS_EXCEEDED) {
        badges.push(format!("{SYM_ERR} Energy limit [EXCEEDED]"));
    }
    if badges.is_empty() {
        String::new()
    } else {
        format!(" · {}", badges.join(" · "))
    }
}

// =============================================================================
/// Resolves an active or paused `Pre-Heat` badge across group `members`.
fn resolve_group_preheat_badge(members: &[&Value], fallback_target: f64) -> Option<String> {
    if let Some(pre) = members
        .iter()
        .copied()
        .find(|m| m.get("preheat_active").and_then(Value::as_bool) == Some(true))
    {
        return Some(format_preheat_badge(pre, fallback_target));
    }
    members
        .iter()
        .find_map(|m| m.get("preheat_paused_reason").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .map(|r| format!("Pre-Heat paused: {r}"))
}

// =============================================================================
/// Formats `"Pre-Heat -> 21.0°C at 06:30"` from a thermostat JSON object.
fn format_preheat_badge(dev: &Value, fallback_target: f64) -> String {
    let tgt = dev
        .get("preheat_target_temp")
        .and_then(Value::as_f64)
        .unwrap_or(fallback_target);
    match dev
        .get("preheat_target_time")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        Some(time_str) => format!("Pre-Heat -> {tgt} °C at {time_str}"),
        None => format!("Pre-Heat -> {tgt} °C"),
    }
}

// =============================================================================
/// Renders `devices` as a clean, ANSI-aware aligned table (`Device`, `Type`, `AIN`, `Telemetry`).
fn render_device_table(devices: &[&Value], printer: ConsolePrinter) {
    let rows: Vec<Vec<String>> = devices
        .iter()
        .map(|dev| {
            vec![
                printer.colorize(str_or_default(dev, "name", "Unknown"), ANSI_CYAN),
                str_or_default(dev, "device_type", "unknown").to_owned(),
                str_or_default(dev, "ain", "Unknown").to_owned(),
                format_device_metrics(dev, printer),
            ]
        })
        .collect();
    printer.print_table_aligned(
        DEVICE_TABLE_HEADERS,
        &rows,
        Some(&[16, 10, 14, 24]),
        DEVICE_TABLE_ALIGN,
    );
}

// =============================================================================
/// Dispatches Calm-UI telemetry formatting by `device_type`.
fn format_device_metrics(dev: &Value, printer: ConsolePrinter) -> String {
    match str_or_default(dev, "device_type", "") {
        t if t == device_types::THERMOSTAT => format_thermostat_metrics(dev, printer),
        t if t == device_types::SWITCH => format_switch_metrics(dev, printer),
        _ => format_sensor_or_router_metrics(dev, printer),
    }
}

// =============================================================================
/// Formats `thermostat` metrics (`20.8°C -> 21.0°C` + symbol-prefixed active modes & anomalies).
fn format_thermostat_metrics(dev: &Value, printer: ConsolePrinter) -> String {
    let cur = f64_or_zero(dev, "temperature_current");
    let tgt = f64_or_zero(dev, "temperature_target");
    let tgt_str = if tgt <= 0.0 {
        String::from("OFF")
    } else {
        format!("{tgt} °C")
    };
    let mut parts = vec![format!("{cur} °C -> {tgt_str}")];
    if dev.get("present").and_then(Value::as_bool) == Some(false) {
        parts.push(printer.status_badge(false, "Online", "Offline"));
    }
    append_thermostat_mode_badges(dev, tgt, &mut parts, printer);
    append_climate_and_anomaly_badges(dev, &mut parts, printer);
    parts.join(" · ")
}

// =============================================================================
/// Appends `Pre-Heat`, `Pre-Heat paused`, and `Guard active` badges onto thermostat `parts`.
fn append_thermostat_mode_badges(
    dev: &Value,
    tgt: f64,
    parts: &mut Vec<String>,
    printer: ConsolePrinter,
) {
    if dev.get("preheat_active").and_then(Value::as_bool) == Some(true) {
        parts.push(format_preheat_badge(dev, tgt));
    } else if let Some(r) = dev
        .get("preheat_paused_reason")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        parts.push(format!("Pre-Heat paused: {r}"));
    }
    if dev.get("present").and_then(Value::as_bool) != Some(false)
        && dev.get("window_open").and_then(Value::as_bool) == Some(true)
    {
        parts.push(printer.colorize(&format!("{SYM_ERR} Window open [WARN]"), ANSI_YELLOW));
    }
    if dev.get("humidity_guard_active").and_then(Value::as_bool) == Some(true) {
        parts.push(printer.colorize(&format!("{SYM_ERR} Guard active"), ANSI_YELLOW));
    }
}

// =============================================================================
/// Appends `Hum`, low-battery warning (`<= 20%` only), frost-risk, & valve fault badges onto `parts`.
fn append_climate_and_anomaly_badges(
    dev: &Value,
    parts: &mut Vec<String>,
    printer: ConsolePrinter,
) {
    if has_capability(dev, device_capabilities::HUMIDITY_SENSOR)
        && let Some(h) = dev.get("humidity").and_then(Value::as_f64)
    {
        parts.push(format!("{h}% RH"));
    }
    append_frost_risk_if_needed(dev, parts, printer);
    append_low_battery_if_needed(dev, parts, printer);
    if dev.get("error_code").and_then(Value::as_i64).unwrap_or(0) > 0 {
        let desc = str_or_default(dev, "error_description", "Valve fault");
        parts.push(printer.colorize(&format!("{SYM_ERR} Valve: {desc}"), ANSI_RED));
    }
}

// =============================================================================
/// Formats `switch` or optical `power_meter` Calm-UI overview metrics (`● ON`/`○ OFF` + `W`).
fn format_switch_metrics(dev: &Value, printer: ConsolePrinter) -> String {
    let mut parts = vec![resolve_switch_state_badge(dev, printer)];
    let pw = f64_or_zero(dev, "power_current");
    if pw != 0.0 || has_capability(dev, device_capabilities::POWER_METER) {
        parts.push(format!("{pw} W"));
    }
    append_switch_guard_badge(dev, &mut parts, printer);
    append_low_battery_if_needed(dev, &mut parts, printer);
    parts.join(" · ")
}

// =============================================================================
/// Appends symbol- and severity-paired `EnergyGuard` badges onto `switch` metrics (`NO_COLOR`-safe).
fn append_switch_guard_badge(dev: &Value, parts: &mut Vec<String>, printer: ConsolePrinter) {
    let Some(st) = dev.get("energy_guard_status").and_then(Value::as_str) else {
        return;
    };
    let tk = f64_or_zero(dev, "today_kwh");
    let mk = f64_or_zero(dev, "max_daily_kwh");
    let in_grp = !str_or_default(dev, "group_id", "").is_empty();
    let kwh_s = if in_grp || mk <= 0.0 {
        format!("{tk} kWh")
    } else {
        format!("{tk}/{mk} kWh")
    };
    let label = if st == ENERGY_GUARD_STATUS_TREND_WARNING {
        printer.colorize(&format!("{SYM_ERR} Trend rising [WARN]"), ANSI_YELLOW)
    } else {
        let (tag, sfx, col) = match st {
            ENERGY_GUARD_STATUS_CUTOFF_ACTIVE => ("Cutoff", "[CUTOFF]", ANSI_RED),
            ENERGY_GUARD_STATUS_MANUAL_BYPASS => ("Bypass", "[BYPASS]", ANSI_YELLOW),
            ENERGY_GUARD_STATUS_EXCEEDED => ("Limit", "[EXCEEDED]", ANSI_YELLOW),
            ENERGY_GUARD_STATUS_WARNING => ("Near limit", "[WARN]", ANSI_YELLOW),
            _ => return,
        };
        printer.colorize(&format!("{SYM_ERR} {tag} · {kwh_s} {sfx}"), col)
    };
    parts.push(label);
}

// =============================================================================
/// Resolves the symbol-prefixed primary state badge (`● ON`, `○ OFF`, `✓ Online`, `✗ Offline`).
fn resolve_switch_state_badge(dev: &Value, printer: ConsolePrinter) -> String {
    let present = dev.get("present").and_then(Value::as_bool).unwrap_or(true);
    if !present {
        return printer.status_badge(false, "Online", "Offline");
    }
    let is_sw = has_capability(dev, device_capabilities::SWITCH)
        || dev
            .get("capabilities")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty);
    if !is_sw {
        return printer.status_badge(true, "Online", "Offline");
    }
    let is_on = dev.get("state").and_then(Value::as_bool) == Some(true);
    printer.enabled_badge(is_on, "ON", "OFF")
}

// =============================================================================
/// Formats `sensor`, `repeater`, `router`, or generic device metrics (Calm UI).
fn format_sensor_or_router_metrics(dev: &Value, printer: ConsolePrinter) -> String {
    let present = dev.get("present").and_then(Value::as_bool) == Some(true);
    let mut parts = vec![printer.status_badge(present, "Online", "Offline")];
    if let Some(tc) = dev.get("temperature_current").and_then(Value::as_f64) {
        parts.push(format!("{tc} °C"));
    }
    if has_capability(dev, device_capabilities::HUMIDITY_SENSOR)
        && let Some(h) = dev.get("humidity").and_then(Value::as_f64)
    {
        parts.push(format!("{h}% RH"));
    }
    append_frost_risk_if_needed(dev, &mut parts, printer);
    append_low_battery_if_needed(dev, &mut parts, printer);
    parts.join(" · ")
}

// =============================================================================
/// Emits `✗ Frost risk [ERR]` on online indoor thermostats/sensors when `0 < temp <= 10.0 °C`.
fn append_frost_risk_if_needed(dev: &Value, parts: &mut Vec<String>, printer: ConsolePrinter) {
    if dev.get("present").and_then(Value::as_bool) == Some(false) {
        return;
    }
    let dtype = str_or_default(dev, "device_type", "");
    if !matches!(dtype, device_types::THERMOSTAT | device_types::SENSOR) {
        return;
    }
    if dev
        .get("temperature_current")
        .and_then(Value::as_f64)
        .is_some_and(|t| t > 0.0 && t <= FROST_RISK_TRIGGER_TEMP_C)
    {
        parts.push(printer.colorize(&format!("{SYM_ERR} Frost risk [ERR]"), ANSI_RED));
    }
}

// =============================================================================
/// Emits `✗ Low battery X%` only on online devices when `battery_low == true` or `battery_level <= 20%`.
fn append_low_battery_if_needed(dev: &Value, parts: &mut Vec<String>, printer: ConsolePrinter) {
    if dev.get("present").and_then(Value::as_bool) == Some(false) {
        return;
    }
    let low_flag = dev.get("battery_low").and_then(Value::as_bool) == Some(true);
    let bat_opt = dev.get("battery_level").and_then(Value::as_i64);
    if let Some(pct) = bat_opt.filter(|&p| low_flag || p <= i64::from(LOW_BATTERY_THRESHOLD)) {
        parts.push(printer.colorize(&format!("{SYM_ERR} Low battery {pct}%"), ANSI_YELLOW));
    } else if low_flag {
        parts.push(printer.colorize(&format!("{SYM_ERR} Low battery"), ANSI_YELLOW));
    }
}

// =============================================================================
/// Returns `true` if `dev.capabilities` contains `cap_name`.
fn has_capability(dev: &Value, cap_name: &str) -> bool {
    dev.get("capabilities")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|c| c.as_str() == Some(cap_name)))
}

// =============================================================================
/// Extracts a floating-point field from `v`, defaulting to `0.0`.
fn f64_or_zero(v: &Value, key: &str) -> f64 {
    v.get(key).and_then(Value::as_f64).unwrap_or(0.0)
}

// =============================================================================
/// Extracts a string slice field from `v`, defaulting to `fallback`.
pub(super) fn str_or_default<'a>(v: &'a Value, key: &str, fallback: &'a str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or(fallback)
}

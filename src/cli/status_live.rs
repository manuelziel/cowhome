//! Live FritzBox, Router, & Storage status probes (`cowhome status`).
//!
//! Queries the running local CowHome REST API (`/system/status`, `/system/storage`,
//! `/state`) when reachable, delegating device formatting to [`super::status_devices`],
//! or falls back gracefully to offline SQLite storage telemetry.

use std::path::Path;
use std::time::Duration;

use reqwest::StatusCode;
use serde_json::Value;

use crate::cli::output::ConsolePrinter;
use crate::cli::status_devices::{render_state_section, str_or_default};
use crate::core::config::{AppConfig, resolve_database_path};
use crate::core::constants::{
    app_meta::NAME,
    route_paths::{HEADER_AUTHORIZATION, STATE, SYSTEM_STATUS, SYSTEM_STORAGE},
    service_defaults::LOCAL_API_TIMEOUT_SECS as STATUS_HTTP_TIMEOUT_SECS,
};
use crate::core::error::AppError;
use crate::core::logger::Logger;
use crate::core::security::{PathPresence, is_write_restricted, probe_path_presence};
use crate::core::validation::{format_local_loopback_authority, is_api_key_secure};
use crate::db::Database;

// =============================================================================
/// Queries live local daemon endpoints (or offline SQLite) and renders domain telemetry.
pub fn render_live_cowhome_telemetry(
    config: &AppConfig,
    config_path: &Path,
    logger: &Logger,
    printer: ConsolePrinter,
) {
    if !is_api_key_secure(config.api.api_key_str()) {
        eprintln!();
        printer.print_warning(
            "API key is missing or still set to a default placeholder — live API telemetry skipped.",
        );
        render_offline_sqlite_summary(config, config_path, logger, printer);
        return;
    }
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return;
    };
    if rt.block_on(try_render_from_local_api(config, printer)) {
        return;
    }
    render_offline_sqlite_summary(config, config_path, logger, printer);
}

// =============================================================================
/// Fetches `/system/status`, `/system/storage`, and `/state` from the running daemon.
async fn try_render_from_local_api(config: &AppConfig, printer: ConsolePrinter) -> bool {
    let authority = format_local_loopback_authority(&config.server.host, config.server.port);
    let base = format!("http://{authority}");
    let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_secs(STATUS_HTTP_TIMEOUT_SECS))
        .build()
    else {
        return false;
    };
    let auth = format!("Bearer {}", config.api.api_key_str());
    if !fetch_and_render_router(&client, &base, &auth, printer).await {
        return false;
    }
    fetch_and_render_endpoint(&client, &format!("{base}{SYSTEM_STORAGE}"), &auth, |d| {
        render_storage_details(d, printer);
    })
    .await;
    fetch_and_render_endpoint(&client, &format!("{base}{STATE}"), &auth, |d| {
        render_state_section(d, printer);
    })
    .await;
    true
}

// =============================================================================
/// Queries `/system/status` and reports actionable feedback when offline or `401`.
async fn fetch_and_render_router(
    client: &reqwest::Client,
    base: &str,
    auth: &str,
    printer: ConsolePrinter,
) -> bool {
    let Ok(resp) = client
        .get(format!("{base}{SYSTEM_STATUS}"))
        .header(HEADER_AUTHORIZATION, auth)
        .send()
        .await
    else {
        eprintln!();
        printer.print_info(&format!(
            "CowHome daemon not reachable at {base} — showing offline SQLite telemetry."
        ));
        return false;
    };
    if resp.status() == StatusCode::UNAUTHORIZED {
        eprintln!();
        printer.print_error("Local API authentication failed (HTTP 401 — check api.api_key).");
        return false;
    }
    if !resp.status().is_success() {
        return false;
    }
    if let Ok(json) = resp.json::<Value>().await
        && let Some(data) = json.get("data")
    {
        render_router_section(data, printer);
    }
    true
}

// =============================================================================
/// Fetches a JSON `{ "data": ... }` endpoint and passes `data` to `render_fn`.
async fn fetch_and_render_endpoint<F>(client: &reqwest::Client, url: &str, auth: &str, render_fn: F)
where
    F: FnOnce(&Value),
{
    if let Ok(resp) = client
        .get(url)
        .header(HEADER_AUTHORIZATION, auth)
        .send()
        .await
        && resp.status().is_success()
        && let Ok(json) = resp.json::<Value>().await
        && let Some(data) = json.get("data")
    {
        render_fn(data);
    }
}

// =============================================================================
/// Renders offline SQLite storage metrics when the background daemon is not running.
fn render_offline_sqlite_summary(
    config: &AppConfig,
    config_path: &Path,
    logger: &Logger,
    printer: ConsolePrinter,
) {
    let db_path = resolve_database_path(config, Some(config_path));
    match probe_path_presence(&db_path) {
        PathPresence::Missing => return,
        PathPresence::Restricted => {
            print_offline_db_restricted(printer);
            return;
        }
        PathPresence::Present if is_write_restricted(&db_path) => {
            print_offline_db_restricted(printer);
            return;
        }
        PathPresence::Present => {}
    }
    match Database::open(&db_path, &config.weather.timezone, logger.clone()) {
        Ok(db) => {
            match db.get_storage_stats() {
                Ok(stats) => render_storage_details(&stats, printer),
                Err(err) => printer
                    .print_warning(&format!("Failed reading offline SQLite telemetry: {err}")),
            }
            db.close();
        }
        Err(AppError::Auth(_)) => print_offline_db_restricted(printer),
        Err(err) => {
            printer.print_warning(&format!("Offline SQLite database unavailable: {err}"));
        }
    }
}

// =============================================================================
/// Prints a uniform `0750/0640` `sudo` hint when offline SQLite metrics require root/service group.
fn print_offline_db_restricted(printer: ConsolePrinter) {
    printer.print_info(&format!(
        "Offline SQLite telemetry protected (0750/0640) — run 'sudo {NAME} status' for full details."
    ));
}

// =============================================================================
/// Renders the *FritzBox & Router* section (`ONLINE`/`OFFLINE`, Model, WAN IP, WLAN).
fn render_router_section(data: &Value, printer: ConsolePrinter) {
    printer.print_subsection("FritzBox & Router");
    let conn = data.get("connection_status");
    let info = data.get("router_info");
    let has_info = info
        .and_then(Value::as_object)
        .is_some_and(|m| !m.is_empty());
    if has_info || is_wan_online(conn) {
        printer.print_success("FritzBox Connection: ONLINE");
    } else {
        printer.print_error("FritzBox Connection: OFFLINE");
    }
    let wan_ip = conn
        .and_then(|c| c.get("external_ip").and_then(Value::as_str))
        .or_else(|| data.get("wan_ip").and_then(Value::as_str))
        .unwrap_or("Unknown");
    if let Some(info_val) = info.filter(|_| has_info) {
        print_router_identity_rows(info_val, wan_ip);
    }
    eprintln!(
        "  WLAN (Main):  {}",
        format_wlan_label(data.get("wlan_main"), printer)
    );
    eprintln!(
        "  WLAN (Guest): {}",
        format_wlan_label(data.get("wlan_guest"), printer)
    );
}

// =============================================================================
/// Prints `Router Model`, `Firmware`, and `WAN IP` rows from `router_info`.
fn print_router_identity_rows(info_val: &Value, wan_ip: &str) {
    eprintln!(
        "  Router Model: {}",
        str_or_default(info_val, "model", "Unknown")
    );
    eprintln!(
        "  Firmware:     {}",
        str_or_default(info_val, "software_version", "Unknown")
    );
    eprintln!("  WAN IP:       {wan_ip}");
}

// =============================================================================
/// Checks `is_connected` / `is_linked` flags on `connection_status`.
fn is_wan_online(conn: Option<&Value>) -> bool {
    conn.and_then(|c| {
        c.get("is_connected")
            .and_then(Value::as_bool)
            .or_else(|| c.get("is_linked").and_then(Value::as_bool))
    })
    .unwrap_or(false)
}

// =============================================================================
/// Formats a WLAN status JSON block into a `● ON (SSID)` / `● ON` / `○ OFF` toggle badge.
fn format_wlan_label(wlan: Option<&Value>, printer: ConsolePrinter) -> String {
    let Some(w) = wlan else {
        return printer.enabled_badge(false, "ON", "OFF");
    };
    if let Some(obj) = w.as_object() {
        if !obj.get("enabled").and_then(Value::as_bool).unwrap_or(false) {
            return printer.enabled_badge(false, "ON", "OFF");
        }
        let on_lbl = match obj
            .get("ssid")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            Some(ssid) => format!("ON ({ssid})"),
            None => String::from("ON"),
        };
        return printer.enabled_badge(true, &on_lbl, "OFF");
    }
    printer.enabled_badge(w.as_bool().unwrap_or(false), "ON", "OFF")
}

// =============================================================================
/// Renders detailed `.db` / `-wal` / `-shm` sizes, row counts, and history range.
fn render_storage_details(payload: &Value, printer: ConsolePrinter) {
    printer.print_subsection("Storage & Database Telemetry");
    let db = payload.get("database").unwrap_or(payload);
    let disk = payload.get("disk").unwrap_or(payload);
    let i64_of = |k: &str| db.get(k).and_then(Value::as_i64).unwrap_or(0);
    let used_pct = disk
        .get("used_percent")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let (db_h, wal_h) = (
        str_or_default(db, "db_size_human", "?"),
        str_or_default(db, "wal_size_human", "?"),
    );
    let (shm_h, tot_h) = (
        str_or_default(db, "shm_size_human", "?"),
        str_or_default(db, "total_size_human", "?"),
    );
    eprintln!("  Database Size:   {db_h} (WAL: {wal_h}, SHM: {shm_h}, Total: {tot_h})");
    eprintln!(
        "  Data Points:     {} across {} entities",
        i64_of("history_records_count"),
        i64_of("entities_count")
    );
    let (free_h, disk_tot) = (
        str_or_default(disk, "free_human", "?"),
        str_or_default(disk, "total_human", "?"),
    );
    eprintln!("  Partition Usage: {free_h} free of {disk_tot} ({used_pct:.1}% used)");
    print_history_range_row(db);
}

// =============================================================================
/// Prints the optional `History Range: <oldest> -> <newest>` row when records exist.
fn print_history_range_row(db: &Value) {
    if let (Some(old), Some(new)) = (
        db.get("oldest_record").and_then(Value::as_str),
        db.get("newest_record").and_then(Value::as_str),
    ) {
        eprintln!("  History Range:   {old} -> {new}");
    }
}

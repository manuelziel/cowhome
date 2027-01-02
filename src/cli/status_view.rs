//! Status, system requirements, and version views for CowHome (`cowhome status`).
//!
//! Displays masked secrets (`••••••••abcd`), HTTP server & FritzBox parameters,
//! live `systemd` service health, SQLite database presence, and `statvfs` disk space.

use std::path::Path;

use crate::cli::output::{ConsolePrinter, write_stdout_line};
use crate::cli::status_live::render_live_cowhome_telemetry;
use crate::core::config::{
    AppConfig, custom_external_data_dir, load_config_for_editor, resolve_database_path,
};
use crate::core::constants::app_meta::{
    AUTHORS, LAST_MODIFIED, LICENSE, NAME, SOFTWARE_NAME, VERSION,
};
use crate::core::constants::cli_style::{
    ANSI_BLUE, ANSI_GREEN, ANSI_RED, ANSI_YELLOW, SYM_ERR, SYM_INFO, SYM_OK,
};
use crate::core::constants::diagnostics_defaults::{
    BYTES_PER_GIB, DISK_FAIL_PERCENT, DISK_WARN_PERCENT,
};
use crate::core::constants::fhs_paths::{
    BINARY_PATH, DESKTOP_ENTRY_PATH, RUN_DIR, STATE_DIR, SYSTEMD_UNIT_PATH,
};
use crate::core::constants::service_defaults::{CREATE_SERVICE, ENABLE_DESKTOP_ENTRY};
use crate::core::diagnostics::{query_disk_space, resolve_storage_probe_dir};
use crate::core::logger::Logger;
use crate::core::security::{PathPresence, probe_path_presence};
use crate::core::validation::{format_host_port, is_api_key_secure, mask_secret};
use crate::setup::deps::{REQUIRED_DEPENDENCIES, read_os_pretty_name};
use crate::setup::installer::{SetupStatusReport, inspect_setup_status};

// =============================================================================
/// Displays *Active Configuration*, *Service & Storage Health*, and live device telemetry.
pub fn show_runtime_status(
    config: &AppConfig,
    config_path: &Path,
    config_locked: bool,
    logger: &Logger,
    printer: ConsolePrinter,
) {
    logger.debug(&format!(
        "Rendering status view (log threshold {})",
        logger.min_level()
    ));
    render_active_config_section(config, config_path, config_locked, printer);
    render_service_and_storage_section(config, config_path, printer);
    if !config_locked {
        render_live_cowhome_telemetry(config, config_path, logger, printer);
    }
}

// =============================================================================
/// Prints *Active Configuration* with masked credentials (or `0750` permission hint).
fn render_active_config_section(
    config: &AppConfig,
    config_path: &Path,
    config_locked: bool,
    printer: ConsolePrinter,
) {
    printer.print_header("Active Configuration");
    printer.print_kv_line("Config File", &config_path.display().to_string());
    if config_locked {
        printer.print_info(&format!(
            "Protected (0750/0640) — run 'sudo {NAME} status' for full config & live devices"
        ));
        return;
    }
    render_unlocked_config_rows(config, config_path, printer);
}

// =============================================================================
/// Prints non-secret and masked credential key-value rows when `config.toml` is readable.
fn render_unlocked_config_rows(config: &AppConfig, config_path: &Path, printer: ConsolePrinter) {
    let fb = &config.fritzbox;
    let fb_user = Some(fb.username.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("default");
    let listen = format_host_port(&config.server.host, config.server.port);
    let fb_pass = mask_secret(fb.password_str());
    let key_badge = format_api_key_badge(config.api.api_key_str(), printer);
    printer.print_kv_line("Log Level", config.debug.level.as_str());
    printer.print_kv_line(
        "HTTP Server",
        &format!("{listen} · {}", config.server.base_url),
    );
    printer.print_kv_line("API Key", &key_badge);
    printer.print_kv_line(
        "FritzBox",
        &format!(
            "{} · User: {fb_user} · Pass: {fb_pass} · Poll: {} s",
            fb.host, fb.poll_interval
        ),
    );
    render_domain_config_rows(config, config_path, printer);
}

// =============================================================================
/// Prints `Weather`, `Storage`, and `Automation` key-value rows for `cowhome status`.
fn render_domain_config_rows(config: &AppConfig, config_path: &Path, printer: ConsolePrinter) {
    let vac = printer.enabled_badge(config.automation.vacation_mode, "on", "off");
    let dmn = printer.enabled_badge(config.daemon.enabled, "enabled", "disabled");
    let db_path = resolve_database_path(config, Some(config_path));
    let w = &config.weather;
    printer.print_kv_line(
        "Weather",
        &format!("{:.4}, {:.4} · {}", w.latitude, w.longitude, w.timezone),
    );
    printer.print_kv_line(
        "Storage",
        &format!(
            "{} · Retention: {} d",
            db_path.display(),
            config.storage.retention_days
        ),
    );
    printer.print_kv_line(
        "Automation",
        &format!(
            "{} s cycle · Vacation: {vac} · Workers: {dmn}",
            config.automation.interval
        ),
    );
}

// =============================================================================
/// Renders masked valid API keys (`••••••••abcd`) or a warning badge for insecure placeholders.
#[must_use]
pub fn format_api_key_badge(api_key: &str, printer: ConsolePrinter) -> String {
    if is_api_key_secure(api_key) {
        mask_secret(api_key)
    } else if api_key.trim().is_empty() {
        printer.colorize(&format!("{SYM_ERR} -- · not set"), ANSI_YELLOW)
    } else {
        printer.colorize(&format!("{SYM_ERR} insecure placeholder"), ANSI_YELLOW)
    }
}

// =============================================================================
/// Prints live `systemd` unit state, database path, and `statvfs` disk space telemetry.
fn render_service_and_storage_section(
    config: &AppConfig,
    config_path: &Path,
    printer: ConsolePrinter,
) {
    let section_title = if CREATE_SERVICE {
        "Service & Storage Health"
    } else {
        "Software & Storage Health"
    };
    printer.print_header(section_title);
    let report = inspect_setup_status(false);
    render_software_status_lines(&report, printer);
    render_service_status_line(&report, printer);

    let db_path = resolve_database_path(config, Some(config_path));
    let (db_color, db_sym, db_state) = match probe_path_presence(&db_path) {
        PathPresence::Present => (ANSI_GREEN, SYM_OK, "present"),
        PathPresence::Restricted => (ANSI_BLUE, SYM_INFO, "restricted — re-run with sudo"),
        PathPresence::Missing => (ANSI_BLUE, SYM_INFO, "not initialized"),
    };
    printer.print_status_line(
        "Database",
        db_color,
        db_sym,
        &format!("{} · {db_state}", db_path.display()),
    );
    render_disk_space_line(resolve_storage_probe_dir(&db_path), printer);
}

// =============================================================================
/// Queries `statvfs` on `probe_dir` and renders the two-stage `ISA-18.2` `Disk Space:` row.
fn render_disk_space_line(probe_dir: &Path, printer: ConsolePrinter) {
    if let Some(disk) = query_disk_space(probe_dir) {
        let free_gb = disk.free_bytes as f64 / BYTES_PER_GIB;
        let (color, sym, suffix) = if disk.used_percent >= DISK_FAIL_PERCENT {
            (ANSI_RED, SYM_ERR, " [CRITICAL]")
        } else if disk.used_percent >= DISK_WARN_PERCENT {
            (ANSI_YELLOW, SYM_ERR, " [WARN]")
        } else {
            (ANSI_GREEN, SYM_OK, "")
        };
        let msg = format!(
            "{free_gb:.2} GB free · {:.1}% used{suffix}",
            disk.used_percent
        );
        printer.print_status_line("Disk Space", color, sym, &msg);
    }
}

// =============================================================================
/// Renders the compact Setup TUI header status (`Software`, `Dependencies`, `Internet`).
pub fn show_setup_header_status(skip_deps: bool, printer: ConsolePrinter) {
    let report = inspect_setup_status(true);
    render_software_status_lines(&report, printer);
    render_dependencies_status_line(&report, skip_deps, printer);
    if report.internet_connected {
        printer.print_status_line("Internet", ANSI_GREEN, SYM_OK, "Connected");
    } else {
        printer.print_status_line("Internet", ANSI_YELLOW, SYM_ERR, "Not available");
    }
}

// =============================================================================
/// Renders the Runtime TUI header status (`Software`, `Dependencies`, `Service`, `Config`).
pub fn show_runtime_header_status(config_path: &Path, printer: ConsolePrinter) {
    let report = inspect_setup_status(false);
    render_software_status_lines(&report, printer);
    render_dependencies_status_line(&report, false, printer);
    render_service_status_line(&report, printer);

    eprintln!("\nConfiguration:");
    printer.print_kv_line("Install path", BINARY_PATH);
    printer.print_kv_line("Config file", &config_path.display().to_string());
}

// =============================================================================
/// Renders `Software: ✗ Not installed` or `Installed` / `Location` / `Size` / `Modified`.
fn render_software_status_lines(report: &SetupStatusReport, printer: ConsolePrinter) {
    let Some(info) = &report.installed_info else {
        printer.print_status_line("Software", ANSI_YELLOW, SYM_ERR, "Not installed");
        return;
    };
    printer.print_status_line(
        "Installed",
        ANSI_BLUE,
        SYM_INFO,
        &format!("v{}", info.version),
    );
    printer.print_status_line("Location", ANSI_BLUE, SYM_INFO, BINARY_PATH);
    printer.print_status_line("Size", ANSI_BLUE, SYM_INFO, &info.size_human);
    printer.print_status_line("Modified", ANSI_BLUE, SYM_INFO, &info.modified_local);
}

// =============================================================================
/// Renders the single-line `Dependencies:` summary row.
fn render_dependencies_status_line(
    report: &SetupStatusReport,
    skip_deps: bool,
    printer: ConsolePrinter,
) {
    if skip_deps {
        printer.print_status_line(
            "Dependencies",
            ANSI_YELLOW,
            SYM_ERR,
            "Check skipped · --no-deps",
        );
    } else if report.dependencies.all_satisfied() {
        printer.print_status_line("Dependencies", ANSI_GREEN, SYM_OK, "All satisfied");
    } else {
        printer.print_status_line("Dependencies", ANSI_RED, SYM_ERR, "Missing packages");
    }
}

// =============================================================================
/// Renders the single-line `Service:` summary row when the binary is installed.
fn render_service_status_line(report: &SetupStatusReport, printer: ConsolePrinter) {
    if !CREATE_SERVICE || !report.binary_installed {
        return;
    }
    let summary = report.service.summary_label();
    if report.service.is_running_and_enabled() {
        printer.print_status_line("Service", ANSI_GREEN, SYM_OK, &summary);
    } else if summary == "not installed" {
        printer.print_status_line("Service", ANSI_RED, SYM_ERR, &summary);
    } else {
        printer.print_status_line("Service", ANSI_YELLOW, SYM_ERR, &summary);
    }
}

// =============================================================================
/// Renders `═══ System Requirements ═══` matching `02_linux/_project_template`.
pub fn show_system_requirements(printer: ConsolePrinter) {
    let os_info = read_os_pretty_name();
    let deps_list: Vec<&str> = REQUIRED_DEPENDENCIES.iter().map(|d| d.binary).collect();
    let deps_summary = if deps_list.is_empty() {
        String::from("-- · self-contained binary")
    } else {
        deps_list.join(", ")
    };
    printer.print_header("System Requirements");
    eprintln!("Required for {SOFTWARE_NAME}:");
    eprintln!("  • Operating System:  {os_info}");
    eprintln!("  • Required binaries: {deps_summary}");
    eprintln!("  • Installation path: {BINARY_PATH}");
    if CREATE_SERVICE {
        eprintln!("  • Service file:      {SYSTEMD_UNIT_PATH}");
    }
}

// =============================================================================
/// Prints detailed multi-line version metadata to `stdout` (`setup version`).
pub fn show_detailed_version() {
    write_stdout_line(&format!(
        "{SOFTWARE_NAME}\nVersion: v{VERSION} ({LAST_MODIFIED})\nAuthor: {AUTHORS}\nLicense: {LICENSE}"
    ));
}

// =============================================================================
/// Displays detailed FHS, dependency, internet, and `systemd` status (`setup status`).
pub fn show_detailed_setup_status(skip_deps: bool, printer: ConsolePrinter) {
    let report = inspect_setup_status(true);
    printer.print_header(&format!("{SOFTWARE_NAME} Setup Status"));
    render_software_status_lines(&report, printer);
    render_dependencies_status_line(&report, skip_deps, printer);
    render_service_status_line(&report, printer);
    if report.internet_connected {
        printer.print_status_line("Internet", ANSI_GREEN, SYM_OK, "Connected");
    } else {
        printer.print_status_line("Internet", ANSI_YELLOW, SYM_ERR, "Not available");
    }

    eprintln!("\nFHS Paths:");
    eprintln!("  • Binary:          {BINARY_PATH}");
    eprintln!("  • Config file:     {}", report.config_path.display());
    eprintln!("  • State directory: {STATE_DIR}");
    if let Ok((cfg, _)) = load_config_for_editor(Some(&report.config_path))
        && let Some(ext_dir) = custom_external_data_dir(&cfg, Some(&report.config_path))
    {
        eprintln!("  • Data directory:  {}", ext_dir.display());
    }
    eprintln!("  • Runtime path:    {RUN_DIR}");
    if ENABLE_DESKTOP_ENTRY {
        eprintln!("  • Desktop entry:   {DESKTOP_ENTRY_PATH}");
    }
    if CREATE_SERVICE {
        eprintln!("  • Service unit:    {SYSTEMD_UNIT_PATH}");
    }
}

//! Direct live FritzBox `TR-064` & `AHA` connection test (`cowhome test`).
//!
//! Verifies FritzBox credentials, SOAP router management (`DeviceInfo` & `SystemStatus`),
//! and Smart Home `AHA` session login (`PBKDF2-HMAC-SHA256` / `MD5`) directly from
//! `config.toml` without requiring the background daemon to be running.

use std::path::Path;

use crate::cli::emergency_disable::run_emergency_disable_automations;
use crate::cli::input::{prompt_select, wait_for_enter};
use crate::cli::output::ConsolePrinter;
use crate::core::config::AppConfig;
use crate::core::constants::service_defaults::{
    SECS_PER_DAY_U64, SECS_PER_HOUR_U64, SECS_PER_MINUTE_U64,
};
use crate::core::error::{AppError, AppResult};
use crate::core::logger::{ColorChoice, Logger};
use crate::core::process::is_shutdown_requested;
use crate::services::fritz::{FritzAhaClient, FritzTr064Client};

// =============================================================================
/// Typed actions inside the interactive `Configure -> Tools` sub-selector (`Back` / `Esc`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolsMenuAction {
    /// Run live `TR-064` & `AHA` connection test with current working settings.
    ConnectionTest,
    /// Break-glass shutdown of all active automations across scopes.
    Automations,
}

/// Ordered 1-word `(action, label)` slice for `Configure -> Tools`.
const TOOLS_MENU_ITEMS: &[(ToolsMenuAction, &str)] = &[
    (ToolsMenuAction::ConnectionTest, "Test"),
    (ToolsMenuAction::Automations, "Automations"),
];

// =============================================================================
/// Opens the 2-item `Tools` selector (`Test` / `Automations`; `Esc` returns immediately).
///
/// # Errors
/// Returns [`AppError`] on `Ctrl+C` / `EOF` or terminal failure.
pub fn run_tools_submenu(
    saved: &AppConfig,
    working: &AppConfig,
    config_path: &Path,
    color_choice: ColorChoice,
    logger: &Logger,
) -> AppResult<()> {
    let colors = logger.colors_enabled();
    ConsolePrinter::new(colors).print_subsection("Tools");
    let Some(tool) = prompt_select("", TOOLS_MENU_ITEMS, "Back", colors)? else {
        return Ok(());
    };
    match tool {
        ToolsMenuAction::ConnectionTest => {
            run_paused_fritz_test((saved, working), config_path, color_choice, logger)
        }
        ToolsMenuAction::Automations => run_paused_automations_tool(working, config_path, logger),
    }
}

// =============================================================================
/// Runs `cowhome test` with an isolated logger so unsaved drafts never mutate editor state.
///
/// # Errors
/// Returns [`AppError::Cancelled`] on `Ctrl+C`/`EOF` or terminal failure.
fn run_paused_fritz_test(
    (saved, working): (&AppConfig, &AppConfig),
    config_path: &Path,
    color_choice: ColorChoice,
    editor_logger: &Logger,
) -> AppResult<()> {
    let test_logger = Logger::new_with_color(
        editor_logger.min_level(),
        working.debug.console_colors,
        color_choice,
    );
    test_logger.reconfigure_with_color(
        editor_logger.min_level(),
        working.debug.console_colors,
        color_choice,
        &[
            saved.api.api_key_str(),
            saved.fritzbox.password_str(),
            working.api.api_key_str(),
            working.fritzbox.password_str(),
        ],
    );
    let colors = test_logger.colors_enabled();
    let printer = ConsolePrinter::new(colors);
    if let Err(err) = run_fritz_connection_test(working, config_path, &test_logger, printer) {
        if matches!(err, AppError::Cancelled) {
            return Err(err);
        }
        printer.print_error(&err.to_string());
    }
    if is_shutdown_requested() {
        return Err(AppError::Cancelled);
    }
    wait_for_enter(colors)
}

// =============================================================================
/// Runs the break-glass automation shutdown tool and pauses on `Continue`.
///
/// # Errors
/// Returns [`AppError::Cancelled`] on `Ctrl+C`/`EOF` or terminal failure.
fn run_paused_automations_tool(
    working: &AppConfig,
    config_path: &Path,
    logger: &Logger,
) -> AppResult<()> {
    let colors = logger.colors_enabled();
    let printer = ConsolePrinter::new(colors);
    match run_emergency_disable_automations(working, config_path, logger, printer) {
        Ok(()) => {}
        Err(AppError::Cancelled) => return Err(AppError::Cancelled),
        Err(err) => printer.print_error(&err.to_string()),
    }
    if is_shutdown_requested() {
        return Err(AppError::Cancelled);
    }
    wait_for_enter(colors)
}

// =============================================================================
/// Executes live `TR-064` and `AHA` connectivity probes against `config.fritzbox`.
///
/// # Errors
/// Returns [`AppError`] if FritzBox password is missing or either subsystem probe fails.
pub fn run_fritz_connection_test(
    config: &AppConfig,
    config_path: &Path,
    logger: &Logger,
    printer: ConsolePrinter,
) -> AppResult<()> {
    if config.fritzbox.password_str().trim().is_empty() {
        return Err(AppError::Config(format!(
            "No FritzBox password configured in '{}'",
            config_path.display()
        )));
    }

    printer.print_header(&format!(
        "Testing FritzBox Connection ({})",
        config.fritzbox.host
    ));

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| AppError::Service(format!("Failed initializing tokio runtime: {err}")))?;

    let (tr064_ok, aha_ok) = rt.block_on(async {
        let tr_ok = test_tr064_subsystem(config, logger, printer).await;
        eprintln!();
        let ah_ok = test_aha_subsystem(config, logger, printer).await;
        eprintln!();
        (tr_ok, ah_ok)
    });

    if tr064_ok && aha_ok {
        printer.print_success("All connection tests passed! The credentials are valid.");
        Ok(())
    } else {
        Err(AppError::Auth(
            "Connection test failed. Please check your credentials in config.toml.".into(),
        ))
    }
}

// =============================================================================
/// Probes `TR-064` SOAP router management (`get_device_info` + `get_system_status`).
async fn test_tr064_subsystem(
    config: &AppConfig,
    logger: &Logger,
    printer: ConsolePrinter,
) -> bool {
    eprintln!("Testing TR-064 (Router Management)...");
    let client = match FritzTr064Client::new(
        &config.fritzbox.host,
        &config.fritzbox.username,
        config.fritzbox.password_str(),
        logger.clone(),
    ) {
        Ok(c) => c,
        Err(err) => {
            printer.print_error(&format!("TR-064 client initialization failed: {err}"));
            return false;
        }
    };
    let info_opt = client.get_device_info().await;
    match client.get_system_status().await {
        Ok(status) => report_tr064_ok(info_opt.as_ref(), Some(status.uptime), printer),
        Err(err) => report_tr064_fallback(info_opt.as_ref(), &err, printer),
    }
}

// =============================================================================
/// Prints a green `TR-064 connection OK` block with model, firmware, and optional uptime.
fn report_tr064_ok(
    info_opt: Option<&crate::services::fritz::tr064::RouterInfo>,
    uptime_secs: Option<u64>,
    printer: ConsolePrinter,
) -> bool {
    let headline = if uptime_secs.is_some() {
        "TR-064 connection OK"
    } else {
        "TR-064 DeviceInfo OK (WAN status restricted)"
    };
    printer.print_success(headline);
    eprintln!(
        "  Model:    {}",
        info_opt.map_or("Unknown", |i| i.model.as_str())
    );
    eprintln!(
        "  Firmware: {}",
        info_opt.map_or("Unknown", |i| i.software_version.as_str())
    );
    if let Some(secs) = uptime_secs {
        eprintln!("  Uptime:   {}", format_human_uptime(secs));
    }
    true
}

// =============================================================================
/// Handles `get_system_status` errors, succeeding if `DeviceInfo` responded or printing failure.
fn report_tr064_fallback(
    info_opt: Option<&crate::services::fritz::tr064::RouterInfo>,
    err: &AppError,
    printer: ConsolePrinter,
) -> bool {
    if info_opt.is_some() {
        return report_tr064_ok(info_opt, None, printer);
    }
    printer.print_error("TR-064 connection FAILED");
    eprintln!("  Error: {err}");
    false
}

// =============================================================================
/// Probes `AHA` HTTP Smart Home authentication and `getdevicelistinfos` XML parsing.
async fn test_aha_subsystem(config: &AppConfig, logger: &Logger, printer: ConsolePrinter) -> bool {
    eprintln!("Testing AHA (Smart Home)...");
    let client = match FritzAhaClient::new(
        &config.fritzbox.host,
        &config.fritzbox.username,
        config.fritzbox.password_str(),
        logger.clone(),
    ) {
        Ok(c) => c,
        Err(err) => {
            printer.print_error(&format!("AHA client initialization failed: {err}"));
            return false;
        }
    };
    match client.get_devices().await {
        Ok(devices) => {
            printer.print_success("AHA connection OK");
            eprintln!("  Found {} Smart Home device(s).", devices.devices.len());
            true
        }
        Err(err) => {
            printer.print_error("AHA connection FAILED");
            eprintln!("  Error: {err}");
            false
        }
    }
}

// =============================================================================
/// Formats uptime in seconds as compact human text (`"14d 6h 12m"` or `"4m 18s"`).
fn format_human_uptime(total_secs: u64) -> String {
    let days = total_secs / SECS_PER_DAY_U64;
    let hours = (total_secs % SECS_PER_DAY_U64) / SECS_PER_HOUR_U64;
    let mins = (total_secs % SECS_PER_HOUR_U64) / SECS_PER_MINUTE_U64;
    let secs = total_secs % SECS_PER_MINUTE_U64;
    if days > 0 {
        format!("{days}d {hours}h {mins}m")
    } else if hours > 0 {
        format!("{hours}h {mins}m")
    } else if mins > 0 {
        format!("{mins}m {secs}s")
    } else {
        format!("{secs}s")
    }
}

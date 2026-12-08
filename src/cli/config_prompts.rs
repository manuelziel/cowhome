//! Validated `inquire` prompt primitives and [`EditorFeedback`] for `cowhome config`.
//!
//! Enforces `clig.dev` & Calm-UI ergonomics: inline validation in `inquire`, masked
//! `SecretString` password entry, `Esc` step-back (`Ok(None)`), and `Ctrl+C` (`EXIT_SIGINT`).

use secrecy::{ExposeSecret, SecretString};

use crate::cli::input::{
    prompt_confirm, prompt_int, prompt_secret, prompt_select_at, prompt_text, prompt_validated_text,
};
use crate::cli::output::ConsolePrinter;
use crate::core::config::AppConfig;
use crate::core::constants::service_defaults::{
    DEFAULT_FRITZBOX_POLL_SECS, MAX_INTERVAL_SECS, MAX_RATE_LIMIT_COUNT, MIN_API_KEY_LEN,
};
use crate::core::error::AppResult;
use crate::core::logger::LogLevel;
use crate::core::validation::{
    is_api_key_secure, mask_secret, parse_ip_or_cidr, validate_host_or_ip, validate_http_endpoint,
    validate_timezone,
};

/// Selectable log levels inside `Configure -> Limits -> Logging` (`<= 9` items -> `j`/`k`).
const LOG_LEVEL_ITEMS: &[(LogLevel, &str)] = &[
    (LogLevel::Debug, "DEBUG"),
    (LogLevel::Info, "INFO"),
    (LogLevel::Warning, "WARNING"),
    (LogLevel::Error, "ERROR"),
    (LogLevel::Critical, "CRITICAL"),
    (LogLevel::Notset, "NOTSET"),
];

// =============================================================================
/// Transient status banner rendered above the next `Configure` menu frame.
#[derive(Debug, Clone)]
pub enum EditorFeedback {
    /// Green `✓` confirmation message.
    Success(String),
    /// Blue `ℹ` informational message.
    Info(String),
    /// Red `✗` error message.
    Error(String),
}

impl EditorFeedback {
    /// Emits this feedback notice on `stderr` through `printer`.
    pub fn render(&self, printer: ConsolePrinter) {
        match self {
            Self::Success(msg) => printer.print_success(msg),
            Self::Info(msg) => printer.print_info(msg),
            Self::Error(msg) => printer.print_error(msg),
        }
    }
}

// =============================================================================
/// Prompts for a hostname or IP address (`RFC 1035` / `IPv4` / `IPv6`, `Esc` = `None`).
///
/// # Errors
/// Returns [`crate::core::error::AppError`] on `Ctrl+C` or terminal failure.
pub fn prompt_checked_host(label: &str, default: &str, colors: bool) -> AppResult<Option<String>> {
    prompt_validated_text(
        label,
        Some(default),
        |raw| validate_host_or_ip(raw).is_ok(),
        "Enter a valid hostname, IPv4, or IPv6 address",
        colors,
    )
}

// =============================================================================
/// Prompts for an `http://` or `https://` base URL (`Esc` = `None`).
///
/// # Errors
/// Returns [`crate::core::error::AppError`] on `Ctrl+C` or terminal failure.
pub fn prompt_checked_url(label: &str, default: &str, colors: bool) -> AppResult<Option<String>> {
    prompt_validated_text(
        label,
        Some(default),
        |raw| validate_http_endpoint(raw).is_ok(),
        "Enter a valid http:// or https:// base URL",
        colors,
    )
}

// =============================================================================
/// Prompts for a masked REST API key (`>= 16` printable ASCII chars, `Enter` keeps valid key).
///
/// # Errors
/// Returns [`crate::core::error::AppError`] on `Ctrl+C` or terminal failure.
pub fn prompt_api_key(current_key: &SecretString, colors: bool) -> AppResult<Option<SecretString>> {
    let current_raw = current_key.expose_secret();
    let allow_keep = is_api_key_secure(current_raw);
    let prompt = format!("API key (current: {})", mask_secret(current_raw));
    let err_msg =
        format!("API key must be >= {MIN_API_KEY_LEN} printable ASCII chars (no placeholders)");
    let Some(edit) = prompt_secret(
        &prompt,
        (allow_keep, false),
        is_api_key_secure,
        &err_msg,
        colors,
    )?
    else {
        return Ok(None);
    };
    Ok(Some(edit.unwrap_or_else(|| current_key.clone())))
}

// =============================================================================
/// Prompts for a masked FritzBox password (`Enter` keeps current, `"-"` clears).
///
/// # Errors
/// Returns [`crate::core::error::AppError`] on `Ctrl+C` or terminal failure.
pub fn prompt_fritz_password(
    current_pw: &SecretString,
    colors: bool,
) -> AppResult<Option<SecretString>> {
    let current_raw = current_pw.expose_secret();
    let prompt = format!("FritzBox password (current: {})", mask_secret(current_raw));
    let Some(edit) = prompt_secret(
        &prompt,
        (true, true),
        |raw| !raw.trim().is_empty(),
        "Password cannot be empty (enter '-' to clear)",
        colors,
    )?
    else {
        return Ok(None);
    };
    Ok(Some(edit.unwrap_or_else(|| current_pw.clone())))
}

// =============================================================================
/// Prompts for comma-separated `trusted_proxies` IPs/CIDRs (empty clears list, `Esc` = `None`).
///
/// # Errors
/// Returns [`crate::core::error::AppError`] on `Ctrl+C` or terminal failure.
pub fn prompt_trusted_proxies(current: &[String], colors: bool) -> AppResult<Option<Vec<String>>> {
    let mut draft = current.join(", ");
    let printer = ConsolePrinter::new(colors);
    loop {
        let Some(raw) = prompt_text(
            "Trusted proxies (comma-separated IPs/CIDRs, empty for none)",
            Some(&draft),
            colors,
        )?
        else {
            return Ok(None);
        };
        draft.clone_from(&raw);
        let tokens: Vec<String> = raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        if let Some(err) = tokens.iter().find_map(|t| parse_ip_or_cidr(t).err()) {
            printer.print_error(&err.to_string());
            continue;
        }
        return Ok(Some(tokens));
    }
}

// =============================================================================
/// Prompts for a bounded floating-point number in `[min_val, max_val]` (`Esc` = `None`).
///
/// # Errors
/// Returns [`crate::core::error::AppError`] on `Ctrl+C` or terminal failure.
pub fn prompt_float(
    label: &str,
    min_val: f64,
    max_val: f64,
    default_val: f64,
    colors: bool,
) -> AppResult<Option<f64>> {
    let def_str = default_val.to_string();
    let err_msg = format!("Enter a decimal number between {min_val} and {max_val}");
    let Some(raw) = prompt_validated_text(
        label,
        Some(&def_str),
        move |s| {
            s.parse::<f64>()
                .is_ok_and(|v| v.is_finite() && (min_val..=max_val).contains(&v))
        },
        &err_msg,
        colors,
    )?
    else {
        return Ok(None);
    };
    Ok(raw.parse::<f64>().ok())
}

// =============================================================================
/// Prompts for an IANA timezone or `"auto"` (`Esc` = `None`).
///
/// # Errors
/// Returns [`crate::core::error::AppError`] on `Ctrl+C` or terminal failure.
pub fn prompt_checked_timezone(current: &str, colors: bool) -> AppResult<Option<String>> {
    prompt_validated_text(
        "Timezone (IANA name or 'auto')",
        Some(current),
        |raw| validate_timezone(raw).is_ok(),
        "Enter 'auto' or a valid IANA timezone (e.g. Europe/Berlin)",
        colors,
    )
}

// =============================================================================
/// Prompts for a positive duration in seconds (`1..=MAX_INTERVAL_SECS`, `Esc` = `None`).
///
/// # Errors
/// Returns [`crate::core::error::AppError`] on `Ctrl+C` or terminal failure.
pub fn prompt_u64_seconds(label: &str, current: u64, colors: bool) -> AppResult<Option<u64>> {
    let fallback = i64::try_from(DEFAULT_FRITZBOX_POLL_SECS).unwrap_or(1);
    let cur = i64::try_from(current)
        .unwrap_or(fallback)
        .clamp(1, MAX_INTERVAL_SECS);
    let Some(val) = prompt_int(label, 1, MAX_INTERVAL_SECS, cur, colors)? else {
        return Ok(None);
    };
    Ok(Some(u64::try_from(val).unwrap_or(1)))
}

// =============================================================================
/// Prompts for a positive `u32` counter (`1..=MAX_RATE_LIMIT_COUNT`, `Esc` = `None`).
///
/// # Errors
/// Returns [`crate::core::error::AppError`] on `Ctrl+C` or terminal failure.
pub fn prompt_u32_positive(label: &str, current: u32, colors: bool) -> AppResult<Option<u32>> {
    let cur = i64::from(current).clamp(1, MAX_RATE_LIMIT_COUNT);
    let Some(val) = prompt_int(label, 1, MAX_RATE_LIMIT_COUNT, cur, colors)? else {
        return Ok(None);
    };
    Ok(Some(u32::try_from(val).unwrap_or(1)))
}

// =============================================================================
/// Returns the menu index of `target` inside [`LOG_LEVEL_ITEMS`].
fn log_level_index(target: LogLevel) -> usize {
    LOG_LEVEL_ITEMS
        .iter()
        .position(|(lvl, _)| *lvl == target)
        .unwrap_or(1)
}

// =============================================================================
/// Edits `[debug]` (`level` via `Select` and `console_colors` via `Confirm`) with `Esc` step-back.
///
/// # Errors
/// Returns [`crate::core::error::AppError`] on `Ctrl+C` or terminal failure.
pub fn edit_debug_section(
    working: &mut AppConfig,
    colors: bool,
) -> AppResult<Option<EditorFeedback>> {
    let prompt = format!("Select log level (current: {})", working.debug.level);
    let mut cur_idx = log_level_index(working.debug.level);
    let mut colors_draft = working.debug.console_colors;
    loop {
        let Some(level) = prompt_select_at(&prompt, LOG_LEVEL_ITEMS, cur_idx, "Back", colors)?
        else {
            return Ok(None);
        };
        cur_idx = log_level_index(level);
        let Some(con_colors) =
            prompt_confirm("Enable colored console output?", colors_draft, colors)?
        else {
            continue;
        };
        colors_draft = con_colors;
        if level == working.debug.level && colors_draft == working.debug.console_colors {
            return Ok(Some(EditorFeedback::Info("Logging unchanged.".into())));
        }
        working.debug.level = level;
        working.debug.console_colors = colors_draft;
        return Ok(Some(EditorFeedback::Success(
            "Updated Logging settings.".into(),
        )));
    }
}

// =============================================================================
/// Restores `working` to [`AppConfig::default`] after destructive `[y/N]` confirmation.
///
/// # Errors
/// Returns [`crate::core::error::AppError`] on `Ctrl+C` or terminal failure.
pub fn reset_working_to_defaults(
    working: &mut AppConfig,
    colors: bool,
) -> AppResult<Option<EditorFeedback>> {
    let defaults = AppConfig::default();
    if *working == defaults {
        return Ok(Some(EditorFeedback::Info(
            "Settings already match defaults.".into(),
        )));
    }
    eprintln!();
    match prompt_confirm("Reset all settings to defaults?", false, colors)? {
        Some(true) => {
            *working = defaults;
            Ok(Some(EditorFeedback::Info(
                "Settings reset to defaults (select 'Save' to apply).".into(),
            )))
        }
        Some(false) | None => Ok(Some(EditorFeedback::Info("Reset cancelled.".into()))),
    }
}

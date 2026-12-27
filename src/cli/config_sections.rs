//! Interactive `inquire` editors for `Server`, `FritzBox`, and `Weather` (`cowhome config -> Settings`).
//!
//! Re-exports [`edit_storage_section`], [`edit_rate_limit_section`], and [`edit_general_section`]
//! from `config_sections_sys` so both TUI modules remain compact (`< 360` lines).

use secrecy::{ExposeSecret, SecretString};

pub use super::config_sections_sys::{
    edit_general_section, edit_rate_limit_section, edit_storage_section,
};
use crate::cli::config_prompts::{
    EditorFeedback, prompt_api_key, prompt_checked_host, prompt_checked_timezone,
    prompt_checked_url, prompt_float, prompt_fritz_password, prompt_trusted_proxies,
    prompt_u64_seconds,
};
use crate::cli::input::{prompt_int, prompt_text};
use crate::cli::output::ConsolePrinter;
use crate::core::config::{AppConfig, FritzboxConfig, ServerConfig, WeatherConfig};
use crate::core::constants::service_defaults::DEFAULT_SERVER_PORT;
use crate::core::domain_constants::automation::weather_defaults::MAX_FORECAST_DAYS;
use crate::core::error::AppResult;
use crate::core::validation::{constant_time_eq, validate_coordinates};

// =============================================================================
/// Outcome of a single stepped prompt inside a multi-field section dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StepOutcome {
    /// Advance to `step + 1`.
    Next,
    /// Step back to `step - 1` (or leave section when `step == 0`).
    Back,
    /// Re-prompt the current `step` after reporting a cross-field validation error.
    Retry,
}

// =============================================================================
/// Draft state across the 5 prompts of `Settings -> Server`.
struct ServerDraft {
    /// Draft `[server]` fields (`host`, `port`, `base_url`).
    server: ServerConfig,
    /// Draft `api.api_key`.
    api_key: SecretString,
    /// Draft `api.trusted_proxies`.
    proxies: Vec<String>,
}

// =============================================================================
/// Runs a `0..total_steps` field wizard with single-field `Esc` step-back.
///
/// # Errors
/// Returns [`crate::core::error::AppError`] on `Ctrl+C` or terminal failure.
pub(super) fn run_stepped_prompts<F>(total_steps: usize, mut prompt_fn: F) -> AppResult<bool>
where
    F: FnMut(usize) -> AppResult<StepOutcome>,
{
    let mut step = 0usize;
    while step < total_steps {
        match prompt_fn(step)? {
            StepOutcome::Next => step += 1,
            StepOutcome::Retry => {}
            StepOutcome::Back if step == 0 => return Ok(false),
            StepOutcome::Back => step -= 1,
        }
    }
    Ok(true)
}

// =============================================================================
/// Maps `Option<T>` (`None` on `Esc`) into [`StepOutcome`] while updating `slot`.
pub(super) fn apply_opt<T>(opt: Option<T>, slot: &mut T) -> StepOutcome {
    match opt {
        Some(val) => {
            *slot = val;
            StepOutcome::Next
        }
        None => StepOutcome::Back,
    }
}

// =============================================================================
/// Edits `[server]` (`host`, `port`, `base_url`) and `[api]` (`api_key`, `trusted_proxies`).
///
/// # Errors
/// Returns [`crate::core::error::AppError`] on `Ctrl+C` or terminal failure.
pub fn edit_server_and_api_section(
    working: &mut AppConfig,
    colors: bool,
) -> AppResult<Option<EditorFeedback>> {
    ConsolePrinter::new(colors).print_subsection("Server");
    let mut draft = ServerDraft {
        server: working.server.clone(),
        api_key: working.api.api_key.clone(),
        proxies: working.api.trusted_proxies.clone(),
    };
    if !run_stepped_prompts(5, |step| prompt_server_step(&mut draft, step, colors))? {
        return Ok(None);
    }
    if server_draft_unchanged(&draft, working) {
        return Ok(Some(EditorFeedback::Info(
            "Server settings unchanged.".into(),
        )));
    }
    working.server = draft.server;
    working.api.api_key = draft.api_key;
    working.api.trusted_proxies = draft.proxies;
    Ok(Some(EditorFeedback::Success(
        "Updated Server settings.".into(),
    )))
}

// =============================================================================
/// Executes one field prompt (`0..5`) of `Settings -> Server`.
///
/// # Errors
/// Returns [`crate::core::error::AppError`] on `Ctrl+C` or terminal failure.
fn prompt_server_step(
    draft: &mut ServerDraft,
    step: usize,
    colors: bool,
) -> AppResult<StepOutcome> {
    match step {
        0 => Ok(apply_opt(
            prompt_checked_host("Server bind address", &draft.server.host, colors)?,
            &mut draft.server.host,
        )),
        1 => {
            let def = i64::from(draft.server.port).max(1);
            let opt = prompt_int("Server port", 1, i64::from(u16::MAX), def, colors)?
                .map(|p| u16::try_from(p).unwrap_or(DEFAULT_SERVER_PORT));
            Ok(apply_opt(opt, &mut draft.server.port))
        }
        2 => Ok(apply_opt(
            prompt_checked_url("External base URL", &draft.server.base_url, colors)?,
            &mut draft.server.base_url,
        )),
        3 => Ok(apply_opt(
            prompt_api_key(&draft.api_key, colors)?,
            &mut draft.api_key,
        )),
        _ => Ok(apply_opt(
            prompt_trusted_proxies(&draft.proxies, colors)?,
            &mut draft.proxies,
        )),
    }
}

// =============================================================================
/// Checks whether `draft` matches `working.server` and `working.api` in constant time.
fn server_draft_unchanged(draft: &ServerDraft, working: &AppConfig) -> bool {
    draft.server == working.server
        && draft.proxies == working.api.trusted_proxies
        && constant_time_eq(
            draft.api_key.expose_secret().as_bytes(),
            working.api.api_key.expose_secret().as_bytes(),
        )
}

// =============================================================================
/// Edits `[fritzbox]` (`host`, `username`, `password`, `poll_interval`) with 1-field `Esc` step-back.
///
/// # Errors
/// Returns [`crate::core::error::AppError`] on `Ctrl+C` or terminal failure.
pub fn edit_fritzbox_section(
    working: &mut AppConfig,
    colors: bool,
) -> AppResult<Option<EditorFeedback>> {
    ConsolePrinter::new(colors).print_subsection("FritzBox");
    let mut draft = working.fritzbox.clone();
    if !run_stepped_prompts(4, |step| prompt_fritzbox_step(&mut draft, step, colors))? {
        return Ok(None);
    }
    if draft == working.fritzbox {
        return Ok(Some(EditorFeedback::Info(
            "FritzBox settings unchanged.".into(),
        )));
    }
    working.fritzbox = draft;
    Ok(Some(EditorFeedback::Success(
        "Updated FritzBox settings.".into(),
    )))
}

// =============================================================================
/// Executes one field prompt (`0..4`) of `Settings -> FritzBox`.
///
/// # Errors
/// Returns [`crate::core::error::AppError`] on `Ctrl+C` or terminal failure.
fn prompt_fritzbox_step(
    draft: &mut FritzboxConfig,
    step: usize,
    colors: bool,
) -> AppResult<StepOutcome> {
    match step {
        0 => Ok(apply_opt(
            prompt_checked_host("FritzBox host", &draft.host, colors)?,
            &mut draft.host,
        )),
        1 => Ok(apply_opt(
            prompt_text(
                "FritzBox username (empty for default)",
                Some(&draft.username),
                colors,
            )?,
            &mut draft.username,
        )),
        2 => Ok(apply_opt(
            prompt_fritz_password(&draft.password, colors)?,
            &mut draft.password,
        )),
        _ => Ok(apply_opt(
            prompt_u64_seconds("Poll interval in seconds", draft.poll_interval, colors)?,
            &mut draft.poll_interval,
        )),
    }
}

// =============================================================================
/// Edits `[weather]` (`latitude`, `longitude`, `timezone`, `update_interval`, `forecast_days`).
///
/// # Errors
/// Returns [`crate::core::error::AppError`] on `Ctrl+C` or terminal failure.
pub fn edit_weather_section(
    working: &mut AppConfig,
    colors: bool,
) -> AppResult<Option<EditorFeedback>> {
    ConsolePrinter::new(colors).print_subsection("Weather");
    let mut draft = working.weather.clone();
    if !run_stepped_prompts(5, |step| prompt_weather_step(&mut draft, step, colors))? {
        return Ok(None);
    }
    if draft == working.weather {
        return Ok(Some(EditorFeedback::Info(
            "Weather settings unchanged.".into(),
        )));
    }
    working.weather = draft;
    Ok(Some(EditorFeedback::Success(
        "Updated Weather settings.".into(),
    )))
}

// =============================================================================
/// Executes one field prompt (`0..5`) of `Settings -> Weather`.
///
/// # Errors
/// Returns [`crate::core::error::AppError`] on `Ctrl+C` or terminal failure.
fn prompt_weather_step(
    draft: &mut WeatherConfig,
    step: usize,
    colors: bool,
) -> AppResult<StepOutcome> {
    match step {
        0 => Ok(apply_opt(
            prompt_float("Latitude (-90..90)", -90.0, 90.0, draft.latitude, colors)?,
            &mut draft.latitude,
        )),
        1 => prompt_longitude_step(draft, colors),
        2 => Ok(apply_opt(
            prompt_checked_timezone(&draft.timezone, colors)?,
            &mut draft.timezone,
        )),
        3 => Ok(apply_opt(
            prompt_u64_seconds("Weather refresh in seconds", draft.update_interval, colors)?,
            &mut draft.update_interval,
        )),
        _ => {
            let max_d = i64::from(MAX_FORECAST_DAYS);
            let cur_d = i64::from(draft.forecast_days);
            let opt = prompt_int("Forecast days", 1, max_d, cur_d, colors)?
                .map(|d| u8::try_from(d).unwrap_or(1));
            Ok(apply_opt(opt, &mut draft.forecast_days))
        }
    }
}

// =============================================================================
/// Prompts `longitude` and validates the `(latitude, longitude)` pair.
///
/// # Errors
/// Returns [`crate::core::error::AppError`] on `Ctrl+C` or terminal failure.
fn prompt_longitude_step(draft: &mut WeatherConfig, colors: bool) -> AppResult<StepOutcome> {
    let Some(lon) = prompt_float(
        "Longitude (-180..180)",
        -180.0,
        180.0,
        draft.longitude,
        colors,
    )?
    else {
        return Ok(StepOutcome::Back);
    };
    draft.longitude = lon;
    if let Err(err) = validate_coordinates(draft.latitude, draft.longitude) {
        ConsolePrinter::new(colors).print_error(&err.to_string());
        return Ok(StepOutcome::Retry);
    }
    Ok(StepOutcome::Next)
}

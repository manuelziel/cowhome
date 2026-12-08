//! Canonical `inquire` TUI prompt adapter (`NO_COLOR`, `vim_mode`, `Esc`, and `SIGINT`).
//!
//! Centralizes `<= 9` `j`/`k` vs. `> 9` live search, `MultiSelect`, `SecretString`
//! password entry, `Esc` = back, and `Ctrl+C` / PTY hangup safety via [`crate::cli::tty_guard`].

use std::fmt;

use inquire::ui::{Color, RenderConfig, Styled};
use inquire::validator::Validation;
use inquire::{Confirm, CustomType, MultiSelect, Password, PasswordDisplayMode, Select, Text};
use secrecy::SecretString;

use crate::cli::tty_guard::run_with_shutdown_guard;
pub use crate::cli::tty_guard::{
    install_terminal_panic_hook, restore_terminal_state, stdin_is_interactive,
};
use crate::core::constants::cli_style::{
    DEFAULT_PAGE_SIZE, MENU_FILTER_THRESHOLD, SYM_ERR, SYM_OK,
};
#[cfg(doc)]
use crate::core::error::AppError;
use crate::core::error::AppResult;

// =============================================================================
/// Display wrapper pairing an optional typed menu action with its visible label.
#[derive(Clone)]
struct MenuOption<T> {
    /// `Some(action)` for domain items or `None` for the trailing `Back` / `Exit` entry.
    action: Option<T>,
    /// Visible 1-word (or concise) menu label.
    label: String,
}

impl<T> fmt::Display for MenuOption<T> {
    /// Renders the plain menu label inside `inquire::Select` / `MultiSelect`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label)
    }
}

// =============================================================================
/// Builds an accessible `inquire` [`RenderConfig`] honoring `NO_COLOR` and symbol prefixes.
#[must_use]
pub fn build_render_config(colors_enabled: bool) -> RenderConfig<'static> {
    if !colors_enabled {
        let mut cfg = RenderConfig::empty()
            .with_prompt_prefix(Styled::new("?"))
            .with_answered_prompt_prefix(Styled::new(SYM_OK))
            .with_highlighted_option_prefix(Styled::new(">"))
            .with_scroll_up_prefix(Styled::new("^"))
            .with_scroll_down_prefix(Styled::new("v"))
            .with_selected_checkbox(Styled::new("[x]"))
            .with_unselected_checkbox(Styled::new("[ ]"));
        cfg.error_message = cfg.error_message.with_prefix(Styled::new(SYM_ERR));
        return cfg;
    }
    let mut cfg = RenderConfig::default_colored()
        .with_answered_prompt_prefix(Styled::new(SYM_OK).with_fg(Color::LightGreen))
        .with_highlighted_option_prefix(Styled::new(">").with_fg(Color::LightCyan));
    cfg.error_message = cfg
        .error_message
        .with_prefix(Styled::new(SYM_ERR).with_fg(Color::LightRed));
    cfg
}

// =============================================================================
/// Builds a headerless [`RenderConfig`] for banner screens (`prompt == ""`).
fn build_headerless_render_config(colors_enabled: bool) -> RenderConfig<'static> {
    build_render_config(colors_enabled)
        .with_prompt_prefix(Styled::new(""))
        .with_answered_prompt_prefix(Styled::new(""))
        .with_canceled_prompt_indicator(Styled::new(""))
}

// =============================================================================
/// Prompts a menu (`<= 9` items: `↑/↓` + `j/k`; `> 9` items: live filter + pagination).
///
/// # Errors
/// Returns [`AppError::Cancelled`] (`130`) on `Ctrl+C` or [`AppError`] on TTY/I/O errors.
pub fn prompt_select<T: Copy>(
    prompt: &str,
    items: &[(T, &str)],
    exit_label: &str,
    colors_enabled: bool,
) -> AppResult<Option<T>> {
    prompt_select_at(prompt, items, 0, exit_label, colors_enabled)
}

// =============================================================================
/// Prompts a menu starting at `default_idx` (`Ok(None)` on `Esc` or `exit_label`).
///
/// # Errors
/// Returns [`AppError::Cancelled`] (`130`) on `Ctrl+C` or [`AppError`] on TTY/I/O errors.
pub fn prompt_select_at<T: Copy>(
    prompt: &str,
    items: &[(T, &str)],
    default_idx: usize,
    exit_label: &str,
    colors_enabled: bool,
) -> AppResult<Option<T>> {
    let mut options: Vec<MenuOption<T>> = items
        .iter()
        .map(|(act, lbl)| MenuOption {
            action: Some(*act),
            label: (*lbl).to_owned(),
        })
        .collect();
    options.push(MenuOption {
        action: None,
        label: exit_label.to_owned(),
    });
    run_select_options(prompt, options, default_idx, exit_label, colors_enabled)
}

// =============================================================================
/// Configures and executes `inquire::Select` according to [`MENU_FILTER_THRESHOLD`].
///
/// # Errors
/// Returns [`AppError`] on `Ctrl+C`/`SIGTERM` or terminal failure.
fn run_select_options<T: Copy>(
    prompt: &str,
    options: Vec<MenuOption<T>>,
    default_idx: usize,
    exit_label: &str,
    colors_enabled: bool,
) -> AppResult<Option<T>> {
    let total = options.len();
    let start = default_idx.min(total.saturating_sub(1));
    let hint = format_select_hint(total, exit_label);
    let is_short = total <= MENU_FILTER_THRESHOLD;
    let display_prompt = match (is_short, prompt.is_empty()) {
        (true, true) => String::from("\r"),
        (true, false) => format!("{prompt}\n"),
        (false, true) => String::from("Filter:"),
        (false, false) => prompt.to_owned(),
    };
    let cfg = match (is_short, prompt.is_empty()) {
        (true, true) => build_headerless_render_config(colors_enabled),
        (false, true) => build_render_config(colors_enabled).with_prompt_prefix(Styled::new(">")),
        _ => build_render_config(colors_enabled),
    };
    let base = Select::new(&display_prompt, options)
        .with_starting_cursor(start)
        .with_help_message(&hint)
        .with_render_config(cfg);
    let select = if is_short {
        base.with_vim_mode(true)
            .without_filtering()
            .with_page_size(total)
    } else {
        base.with_page_size(DEFAULT_PAGE_SIZE)
    };
    Ok(run_with_shutdown_guard(|| select.prompt())?.and_then(|chosen| chosen.action))
}

// =============================================================================
/// Formats the bottom help hint for [`run_select_options`].
fn format_select_hint(total: usize, exit_label: &str) -> String {
    let esc = if exit_label.eq_ignore_ascii_case("exit") {
        "esc to exit"
    } else if exit_label.eq_ignore_ascii_case("cancel") {
        "esc to cancel"
    } else {
        "esc to go back"
    };
    let nav = if total <= MENU_FILTER_THRESHOLD {
        "↑↓/jk to move"
    } else {
        "↑↓ to move, type to filter"
    };
    format!("{nav}, enter to select, {esc}")
}

// =============================================================================
/// Builds `0`-indexed [`MenuOption`] entries for string slices.
fn build_indexed_options(items: &[String]) -> Vec<MenuOption<usize>> {
    items
        .iter()
        .enumerate()
        .map(|(idx, text)| MenuOption {
            action: Some(idx),
            label: text.clone(),
        })
        .collect()
}

// =============================================================================
/// Prompts the user to pick one entry from a dynamic list (`0`-based index, `None` on `Esc`).
///
/// # Errors
/// Returns [`AppError`] on `Ctrl+C` or terminal failure.
pub fn prompt_choice_from_list(
    prompt: &str,
    items: &[String],
    colors_enabled: bool,
) -> AppResult<Option<usize>> {
    if items.is_empty() {
        return Ok(None);
    }
    let mut options = build_indexed_options(items);
    options.push(MenuOption {
        action: None,
        label: String::from("Cancel"),
    });
    run_select_options(prompt, options, 0, "Cancel", colors_enabled)
}

// =============================================================================
/// Prompts a multi-select checkbox list (`Space` toggles, `Enter` confirms, `Esc` = `None`).
///
/// # Errors
/// Returns [`AppError`] on `Ctrl+C` or terminal failure.
pub fn prompt_multi_select(
    prompt: &str,
    items: &[String],
    default_indices: &[usize],
    colors_enabled: bool,
) -> AppResult<Option<Vec<usize>>> {
    let multi = MultiSelect::new(prompt, build_indexed_options(items))
        .with_default(default_indices)
        .with_page_size(DEFAULT_PAGE_SIZE)
        .with_help_message("↑↓ to move, space to toggle, enter to confirm, esc to go back")
        .with_render_config(build_render_config(colors_enabled));
    Ok(run_with_shutdown_guard(|| multi.prompt())?
        .map(|picked| picked.into_iter().filter_map(|m| m.action).collect()))
}

// =============================================================================
/// Prompts for a single line of text (`Esc` returns `Ok(None)`).
///
/// # Errors
/// Returns [`AppError`] on `Ctrl+C` or terminal failure.
pub fn prompt_text(
    prompt: &str,
    default_val: Option<&str>,
    colors_enabled: bool,
) -> AppResult<Option<String>> {
    let input = default_val
        .filter(|s| !s.is_empty())
        .into_iter()
        .fold(Text::new(prompt), Text::with_initial_value)
        .with_help_message("enter to confirm, esc to cancel")
        .with_render_config(build_render_config(colors_enabled));
    Ok(run_with_shutdown_guard(|| input.prompt())?.map(|s| s.trim().to_owned()))
}

// =============================================================================
/// Prompts for text with inline validation (`Esc` returns `Ok(None)`).
///
/// # Errors
/// Returns [`AppError`] on `Ctrl+C` or terminal failure.
pub fn prompt_validated_text<F>(
    prompt: &str,
    default_val: Option<&str>,
    validator: F,
    error_message: &str,
    colors_enabled: bool,
) -> AppResult<Option<String>>
where
    F: Fn(&str) -> bool + Clone + Send + Sync + 'static,
{
    let err_text = error_message.to_owned();
    let input = default_val
        .filter(|s| !s.is_empty())
        .into_iter()
        .fold(Text::new(prompt), Text::with_initial_value)
        .with_help_message("enter to confirm, esc to cancel")
        .with_render_config(build_render_config(colors_enabled))
        .with_validator(move |raw: &str| match raw.trim() {
            "" => Ok(Validation::Invalid("Input cannot be empty".into())),
            s if validator(s) => Ok(Validation::Valid),
            _ => Ok(Validation::Invalid(err_text.clone().into())),
        });
    Ok(run_with_shutdown_guard(|| input.prompt())?.map(|s| s.trim().to_owned()))
}

// =============================================================================
/// Prompts for a bounded integer in `[min_val, max_val]` (`Esc` returns `Ok(None)`).
///
/// # Errors
/// Returns [`AppError`] on `Ctrl+C` or terminal failure.
pub fn prompt_int(
    prompt: &str,
    min_val: i64,
    max_val: i64,
    default_val: i64,
    colors_enabled: bool,
) -> AppResult<Option<i64>> {
    let custom = CustomType::<i64>::new(prompt)
        .with_default(default_val)
        .with_help_message("enter to confirm, esc to cancel")
        .with_error_message("Enter a valid integer")
        .with_validator(move |&val: &i64| {
            if (min_val..=max_val).contains(&val) {
                Ok(Validation::Valid)
            } else {
                Ok(Validation::Invalid(
                    format!("Value must be between {min_val} and {max_val}").into(),
                ))
            }
        })
        .with_render_config(build_render_config(colors_enabled));
    run_with_shutdown_guard(|| custom.prompt())
}

// =============================================================================
/// Prompts for a boolean confirmation (`Esc` returns `Ok(None)`).
///
/// # Errors
/// Returns [`AppError`] on `Ctrl+C` or terminal failure.
pub fn prompt_confirm(
    question: &str,
    default_yes: bool,
    colors_enabled: bool,
) -> AppResult<Option<bool>> {
    let confirm = Confirm::new(question)
        .with_default(default_yes)
        .with_help_message("enter (y/n), esc to cancel")
        .with_render_config(build_render_config(colors_enabled));
    run_with_shutdown_guard(|| confirm.prompt())
}

// =============================================================================
/// Prompts for a masked secret (`Esc` = `None`, empty = `Some(None)`, `"-"` = clear).
///
/// # Errors
/// Returns [`AppError`] on `Ctrl+C` or terminal failure.
pub fn prompt_secret<F>(
    prompt: &str,
    policy: (bool, bool),
    validator: F,
    error_message: &str,
    colors_enabled: bool,
) -> AppResult<Option<Option<SecretString>>>
where
    F: Fn(&str) -> bool + Clone + Send + Sync + 'static,
{
    let (allow_keep, allow_clear) = policy;
    let help = if allow_clear {
        "masked — enter keeps current, '-' clears, esc goes back"
    } else {
        "masked — enter keeps current, esc goes back"
    };
    let err_text = error_message.to_owned();
    let pw = Password::new(prompt)
        .with_display_mode(PasswordDisplayMode::Masked)
        .without_confirmation()
        .with_help_message(help)
        .with_render_config(build_render_config(colors_enabled))
        .with_validator(move |raw: &str| match raw.trim() {
            "" if allow_keep => Ok(Validation::Valid),
            "-" if allow_clear => Ok(Validation::Valid),
            s if validator(s) => Ok(Validation::Valid),
            _ => Ok(Validation::Invalid(err_text.clone().into())),
        });
    let Some(raw) = run_with_shutdown_guard(|| pw.prompt())? else {
        return Ok(None);
    };
    Ok(Some(match raw.trim() {
        "" => None,
        "-" if allow_clear => Some(SecretString::from(String::new())),
        s => Some(SecretString::from(s.to_owned())),
    }))
}

// =============================================================================
/// Pauses an interactive screen until the user presses `Enter` or `Esc`.
///
/// # Errors
/// Returns [`AppError::Cancelled`] (`130` on `Ctrl+C`, `0` on `SIGTERM`) or [`AppError`].
pub fn wait_for_enter(colors_enabled: bool) -> AppResult<()> {
    eprintln!();
    let pause = Select::new("\r", vec!["Continue"])
        .without_filtering()
        .with_help_message("enter or esc to continue")
        .with_render_config(build_headerless_render_config(colors_enabled));
    run_with_shutdown_guard(|| pause.prompt()).map(|_| ())
}

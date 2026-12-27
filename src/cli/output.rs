//! `NO_COLOR`-aware terminal styling, banners, status lines, and aligned tables.
//!
//! Enforces strict `clig.dev` stream separation (`stderr` for interactive TUI/notices,
//! `stdout` reserved exclusively for machine-readable `--version`, `export`, and
//! `diagnostics` payloads) matching `02_linux/_project_template`.

use std::io::{self, IsTerminal, Write};

use crate::core::constants::app_meta::{DESCRIPTION, NAME, SOFTWARE_NAME, VERSION};
use crate::core::constants::cli_style::{
    ANSI_BLUE, ANSI_BOLD, ANSI_CLEAR_SCREEN, ANSI_CYAN, ANSI_DIM, ANSI_GREEN, ANSI_RED, ANSI_RESET,
    ANSI_WHITE, ANSI_YELLOW, BANNER_WIDTH, STATUS_LABEL_WIDTH, SYM_ACTIVE, SYM_ERR, SYM_INACTIVE,
    SYM_INFO, SYM_OK,
};
use crate::core::logger::ColorChoice;
use crate::setup::SetupEvent;

// =============================================================================
/// Writes pure machine-readable data to `stdout` without panicking on closed pipes (`EPIPE`).
pub fn write_stdout_line(payload: &str) {
    let mut out = io::stdout().lock();
    if let Err(_pipe_err) = writeln!(out, "{payload}") {
        // Downstream consumer (e.g., `head`) closed the pipe early (`EPIPE`).
    }
}

// =============================================================================
/// Writes `<name> <version>` to `stdout` without panicking on closed pipes (`EPIPE`).
pub fn print_version() {
    write_stdout_line(&format!("{NAME} {VERSION}"));
}

// =============================================================================
/// Dependency-injected console renderer honoring `NO_COLOR` and TTY detection.
#[derive(Debug, Clone, Copy)]
pub struct ConsolePrinter {
    /// Whether ANSI escape codes are enabled for `stderr` output.
    colors_enabled: bool,
}

impl ConsolePrinter {
    /// Creates a new printer with pre-evaluated ANSI color support.
    #[must_use]
    pub const fn new(colors_enabled: bool) -> Self {
        Self { colors_enabled }
    }

    /// Clears the interactive terminal screen when both `stdin` and `stderr` are non-`dumb` TTYs.
    pub fn clear_screen(self) {
        let term_ok = std::env::var("TERM")
            .map(|t| !t.eq_ignore_ascii_case("dumb"))
            .unwrap_or(true);
        if io::stdin().is_terminal() && io::stderr().is_terminal() && term_ok {
            let mut err = io::stderr().lock();
            if write!(err, "{ANSI_CLEAR_SCREEN}").is_ok()
                && let Err(_flush_err) = err.flush()
            {
                // Best-effort TTY clear; non-fatal if stream closed concurrently.
            }
        }
    }

    /// Prints the 63-column application mode banner (`<App> Setup` / `<App> Runtime`).
    pub fn print_banner(self, mode: &str) {
        let border = "═".repeat(BANNER_WIDTH);
        if self.colors_enabled {
            eprintln!("\n{ANSI_BOLD}{ANSI_CYAN}{border}{ANSI_RESET}");
            eprintln!("{ANSI_BOLD}{ANSI_WHITE}  {SOFTWARE_NAME} {mode}{ANSI_RESET}");
            eprintln!("  {DESCRIPTION}");
            eprintln!("{ANSI_DIM}  Version: {VERSION}{ANSI_RESET}");
            eprintln!("{ANSI_BOLD}{ANSI_CYAN}{border}{ANSI_RESET}\n");
        } else {
            eprintln!("\n{border}");
            eprintln!("  {SOFTWARE_NAME} {mode}");
            eprintln!("  {DESCRIPTION}");
            eprintln!("  Version: {VERSION}");
            eprintln!("{border}\n");
        }
    }

    /// Prints a prominent bold-cyan section header (`═══ Title ═══`) on `stderr`.
    pub fn print_header(self, title: &str) {
        let raw = format!("═══ {title} ═══");
        if self.colors_enabled {
            eprintln!("\n{ANSI_BOLD}{ANSI_CYAN}{raw}{ANSI_RESET}\n");
        } else {
            eprintln!("\n{raw}\n");
        }
    }

    /// Prints an inline cyan subsection header (`═══ Title ═══`) without trailing blank line.
    pub fn print_subsection(self, title: &str) {
        let raw = format!("═══ {title} ═══");
        if self.colors_enabled {
            eprintln!("\n{ANSI_CYAN}{raw}{ANSI_RESET}");
        } else {
            eprintln!("\n{raw}");
        }
    }

    /// Prints a 15-char aligned key-value status row (`  Label:          ✓ Message`).
    pub fn print_status_line(self, label: &str, ansi_color: &str, symbol: &str, message: &str) {
        let label_col = format!("{label}:");
        let status_text = format!("{symbol} {message}");
        let colored = self.colorize(&status_text, ansi_color);
        eprintln!("  {label_col:<STATUS_LABEL_WIDTH$} {colored}");
    }

    /// Prints a 15-char aligned key-value metadata row (`  Label:          Value`).
    pub fn print_kv_line(self, label: &str, value: &str) {
        let label_col = format!("{label}:");
        eprintln!("  {label_col:<STATUS_LABEL_WIDTH$} {value}");
    }

    /// Prints a green `✓` success line on `stderr`.
    pub fn print_success(self, message: &str) {
        eprintln!(
            "{}",
            self.colorize(&format!("{SYM_OK} {message}"), ANSI_GREEN)
        );
    }

    /// Prints a yellow `✗` warning line on `stderr`.
    pub fn print_warning(self, message: &str) {
        eprintln!(
            "{}",
            self.colorize(&format!("{SYM_ERR} {message}"), ANSI_YELLOW)
        );
    }

    /// Prints a red `✗` error line on `stderr`.
    pub fn print_error(self, message: &str) {
        eprintln!(
            "{}",
            self.colorize(&format!("{SYM_ERR} {message}"), ANSI_RED)
        );
    }

    /// Prints a blue `ℹ` informational line on `stderr`.
    pub fn print_info(self, message: &str) {
        eprintln!(
            "{}",
            self.colorize(&format!("{SYM_INFO} {message}"), ANSI_BLUE)
        );
    }

    /// Writes pure machine-readable data to `stdout` without panicking on `EPIPE`.
    pub fn stdout_line(self, payload: &str) {
        write_stdout_line(payload);
    }

    /// Formats a colored `✓` / `✗` inline status badge for table cells.
    #[must_use]
    pub fn status_badge(self, ok: bool, ok_label: &str, err_label: &str) -> String {
        if ok {
            self.colorize(&format!("{SYM_OK} {ok_label}"), ANSI_GREEN)
        } else {
            self.colorize(&format!("{SYM_ERR} {err_label}"), ANSI_RED)
        }
    }

    /// Formats an `ISA-18.2` calm toggle badge (`●` green when enabled, dimmed `○` when disabled).
    #[must_use]
    pub fn enabled_badge(self, enabled: bool, on_label: &str, off_label: &str) -> String {
        if enabled {
            self.colorize(&format!("{SYM_ACTIVE} {on_label}"), ANSI_GREEN)
        } else {
            self.colorize(&format!("{SYM_INACTIVE} {off_label}"), ANSI_DIM)
        }
    }

    /// Wraps `text` in `ansi_code` when colors are active, or returns `text` unchanged.
    #[must_use]
    pub fn colorize(self, text: &str, ansi_code: &str) -> String {
        if self.colors_enabled && !ansi_code.is_empty() {
            format!("{ansi_code}{text}{ANSI_RESET}")
        } else {
            text.to_owned()
        }
    }

    /// Prints a formatted, column-aligned table on `stderr` with 2-space indentation.
    pub fn print_table(self, headers: &[&str], rows: &[Vec<String>], min_widths: Option<&[usize]>) {
        for line in format_table(headers, rows, min_widths) {
            eprintln!("{line}");
        }
    }

    /// Prints a formatted table on `stderr` honoring per-column [`ColumnAlign`] rules.
    pub fn print_table_aligned(
        self,
        headers: &[&str],
        rows: &[Vec<String>],
        min_widths: Option<&[usize]>,
        alignments: &[ColumnAlign],
    ) {
        for line in format_table_aligned(headers, rows, min_widths, Some(alignments)) {
            eprintln!("{line}");
        }
    }

    /// Renders a domain [`SetupEvent`] to `stderr`.
    pub fn render_setup_event(self, event: &SetupEvent) {
        match event {
            SetupEvent::Step(msg) | SetupEvent::Skipped(msg) => self.print_info(msg),
            SetupEvent::Completed(msg) => self.print_success(msg),
            SetupEvent::Warning(msg) => self.print_warning(msg),
        }
    }
}

// =============================================================================
/// Horizontal cell alignment for terminal table columns (`Left` text, `Right` numbers/units).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ColumnAlign {
    /// Left-align text labels, identifiers, and descriptions (default).
    #[default]
    Left,
    /// Right-align numeric values, units, percentages, and timestamps.
    Right,
}

// =============================================================================
/// Builds left-aligned table lines accounting for ANSI escape codes and UTF-8 glyphs.
#[must_use]
pub fn format_table(
    headers: &[&str],
    rows: &[Vec<String>],
    min_widths: Option<&[usize]>,
) -> Vec<String> {
    format_table_aligned(headers, rows, min_widths, None)
}

// =============================================================================
/// Builds aligned table lines honoring optional per-column [`ColumnAlign`] specifications.
#[must_use]
pub fn format_table_aligned(
    headers: &[&str],
    rows: &[Vec<String>],
    min_widths: Option<&[usize]>,
    alignments: Option<&[ColumnAlign]>,
) -> Vec<String> {
    if headers.is_empty() {
        return Vec::new();
    }
    let widths = compute_column_widths(headers, rows, min_widths);
    let mut lines = Vec::with_capacity(rows.len() + 2);
    lines.push(format_table_row_aligned(headers, &widths, alignments));

    let underlines: Vec<String> = widths.iter().map(|&w| "-".repeat(w)).collect();
    let underline_refs: Vec<&str> = underlines.iter().map(String::as_str).collect();
    lines.push(format_table_row_aligned(&underline_refs, &widths, None));

    for row in rows {
        let cell_refs: Vec<&str> = row.iter().map(String::as_str).collect();
        lines.push(format_table_row_aligned(&cell_refs, &widths, alignments));
    }
    lines
}

// =============================================================================
/// Computes visible display widths for each column across headers, rows, and `min_widths`.
fn compute_column_widths(
    headers: &[&str],
    rows: &[Vec<String>],
    min_widths: Option<&[usize]>,
) -> Vec<usize> {
    let col_count = headers.len();
    let mut widths: Vec<usize> = headers
        .iter()
        .enumerate()
        .map(|(idx, h)| {
            let min_w = min_widths.and_then(|mw| mw.get(idx).copied()).unwrap_or(0);
            visible_char_width(h).max(min_w)
        })
        .collect();

    for row in rows {
        for (idx, cell) in row.iter().enumerate().take(col_count) {
            widths[idx] = widths[idx].max(visible_char_width(cell));
        }
    }
    widths
}

// =============================================================================
/// Formats a single indented table row using precomputed widths and column alignments.
fn format_table_row_aligned(
    cells: &[&str],
    widths: &[usize],
    alignments: Option<&[ColumnAlign]>,
) -> String {
    let mut line = String::from("  ");
    let last_idx = widths.len().saturating_sub(1);

    for (idx, &col_width) in widths.iter().enumerate() {
        let cell = cells.get(idx).copied().unwrap_or("");
        let align = alignments
            .and_then(|al| al.get(idx).copied())
            .unwrap_or(ColumnAlign::Left);
        let pad = col_width.saturating_sub(visible_char_width(cell));
        if align == ColumnAlign::Right {
            line.push_str(&" ".repeat(pad));
            line.push_str(cell);
        } else {
            line.push_str(cell);
            if idx < last_idx {
                line.push_str(&" ".repeat(pad));
            }
        }
        if idx < last_idx {
            line.push_str("  ");
        }
    }
    line
}

// =============================================================================
/// Computes printable character width of `text` after stripping ANSI CSI sequences.
#[must_use]
pub fn visible_char_width(text: &str) -> usize {
    let mut count = 0usize;
    let mut chars = text.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for seq_ch in chars.by_ref() {
                if seq_ch.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            count += 1;
        }
    }
    count
}

// =============================================================================
/// Pre-scans raw tokens before `--` for `(debug, color)` so early errors obey CLI flags.
#[must_use]
pub fn peek_raw_flags(raw_args: &[String]) -> (bool, ColorChoice) {
    let (mut debug, mut choice, mut idx) = (false, ColorChoice::Auto, 0);
    let (mut seen_subcmd, mut in_setup) = (false, false);
    while idx < raw_args.len() && raw_args[idx] != "--" {
        let tok = raw_args[idx].as_str();
        if let Some((col, skip)) = scan_color_or_valued_flag(tok, raw_args.get(idx + 1)) {
            choice = col.unwrap_or(choice);
            idx += skip;
        } else if matches!(tok, "--verbose" | "--debug") {
            debug = true;
        } else if let Some(cluster) = tok
            .strip_prefix('-')
            .filter(|s| !s.is_empty() && !s.starts_with('-'))
        {
            let (found_dbg, skip_next) = scan_short_cluster(cluster, in_setup);
            debug |= found_dbg;
            idx += usize::from(skip_next);
        } else if !tok.starts_with('-') && !seen_subcmd {
            seen_subcmd = true;
            in_setup = tok == "setup";
        }
        idx += 1;
    }
    (debug, choice)
}

// =============================================================================
/// Matches `--color[=<v>]` or value-taking long flags, returning `(color_update, extra_skip)`.
fn scan_color_or_valued_flag(
    tok: &str,
    next: Option<&String>,
) -> Option<(Option<ColorChoice>, usize)> {
    if let Some(val) = tok.strip_prefix("--color=") {
        return Some((parse_color_token(val), 0));
    }
    if tok == "--color" {
        return Some((
            next.and_then(|s| parse_color_token(s)),
            usize::from(next.is_some()),
        ));
    }
    if matches!(
        tok,
        "--file"
            | "--output"
            | "--format"
            | "--limit"
            | "--range"
            | "--device"
            | "--host"
            | "--address"
            | "--port"
    ) {
        return Some((None, 1));
    }
    None
}

// =============================================================================
/// Scans a POSIX short-flag cluster, stopping at value-taking flags (`-f`, `-o`, `-a`, `-p`).
fn scan_short_cluster(cluster: &str, in_setup: bool) -> (bool, bool) {
    let mut dbg = false;
    let mut chars = cluster.chars().peekable();
    while let Some(ch) = chars.next() {
        if matches!(ch, 'v' | 'd') {
            dbg = true;
        } else if matches!(ch, 'o' | 'a' | 'p') || (ch == 'f' && !in_setup) {
            return (dbg, chars.peek().is_none());
        }
    }
    (dbg, false)
}

// =============================================================================
/// Maps a raw `--color` token (`auto`, `always`, `never`) into [`ColorChoice`].
fn parse_color_token(raw: &str) -> Option<ColorChoice> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" => Some(ColorChoice::Auto),
        "always" => Some(ColorChoice::Always),
        "never" => Some(ColorChoice::Never),
        _ => None,
    }
}

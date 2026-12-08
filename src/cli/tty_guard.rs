//! Raw-mode TTY panic/signal/hangup recovery and `inquire` outcome mapping.
//!
//! Separated from [`crate::cli::input`] so both modules stay compact (`< 380` lines)
//! and detect Linux PTY disconnects (`POLLHUP` / `EIO` / `UnexpectedEof` / `SIGHUP`)
//! without spinning inside `crossterm`'s event loop.

use std::io::{self, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Once};
use std::thread;
use std::time::Duration;

use inquire::error::InquireError;

use crate::core::constants::cli_style::{EXIT_SIGINT, EXIT_SUCCESS};
use crate::core::constants::service_defaults::SUBPROCESS_POLL_MS;
use crate::core::error::{AppError, AppResult};
use crate::core::process::{is_shutdown_requested, received_sigint, record_sigint};

/// Ensures the raw-mode panic recovery hook is installed at most once per process.
static PANIC_HOOK_ONCE: Once = Once::new();

// =============================================================================
/// Registers a `std::panic::set_hook` restoring cooked TTY state and cursor visibility.
pub fn install_terminal_panic_hook() {
    PANIC_HOOK_ONCE.call_once(|| {
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal_state();
            prev_hook(info);
        }));
    });
}

// =============================================================================
/// Restores cooked `STDIN_FILENO` (`ICANON | ECHO | ISIG`) and cursor visibility.
pub fn restore_terminal_state() {
    if io::stdin().is_terminal() {
        // SAFETY: `tio` is stack-allocated and `STDIN_FILENO` is an active terminal.
        unsafe {
            let mut tio: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(libc::STDIN_FILENO, &raw mut tio) == 0 {
                tio.c_lflag |= libc::ICANON | libc::ECHO | libc::ISIG;
                libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw const tio);
            }
        }
    }
    if io::stderr().is_terminal()
        && io::stderr()
            .write_all(b"\x1b[?25h\x1b[?1049l\x1b[0m\r\n")
            .is_ok()
        && let Err(_flush_err) = io::stderr().flush()
    {
        // Best-effort cursor restore during teardown.
    }
}

// =============================================================================
/// Returns `true` when both `stdin` and `stderr` are attached to interactive terminals.
#[must_use]
pub fn stdin_is_interactive() -> bool {
    io::stdin().is_terminal() && io::stderr().is_terminal()
}

// =============================================================================
/// Runs a blocking `inquire` prompt while watching for `SIGTERM`, `SIGHUP`, or PTY hangup.
///
/// # Errors
/// Returns [`AppError::Cancelled`] on signal/EOF/hangup or [`AppError`] on TTY failure.
pub(crate) fn run_with_shutdown_guard<T, F>(prompt_fn: F) -> AppResult<Option<T>>
where
    F: FnOnce() -> Result<T, InquireError>,
{
    if is_shutdown_requested() || is_stdin_hung_up() {
        return Err(AppError::Cancelled);
    }
    let active = Arc::new(AtomicBool::new(true));
    let watcher = spawn_tty_hangup_watcher(Arc::clone(&active));
    let result = prompt_fn();
    active.store(false, Ordering::SeqCst);
    watcher.thread().unpark();
    if watcher.join().is_err() {
        // Watcher thread never panics; ignore defensive join error.
    }
    map_inquire_result(result)
}

// =============================================================================
/// Spawns a lightweight background watcher exiting cleanly on `SIGTERM`/`SIGHUP` or PTY `POLLHUP`.
fn spawn_tty_hangup_watcher(active: Arc<AtomicBool>) -> thread::JoinHandle<()> {
    let poll = Duration::from_millis(SUBPROCESS_POLL_MS);
    thread::spawn(move || {
        while active.load(Ordering::SeqCst) {
            if (is_shutdown_requested() || is_stdin_hung_up())
                && active
                    .compare_exchange(true, false, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
            {
                restore_terminal_state();
                let code = if received_sigint() {
                    EXIT_SIGINT
                } else {
                    EXIT_SUCCESS
                };
                std::process::exit(code);
            }
            thread::park_timeout(poll);
        }
    })
}

// =============================================================================
/// Returns `true` when `STDIN_FILENO` reports kernel hangup (`POLLHUP` / `POLLNVAL`).
fn is_stdin_hung_up() -> bool {
    let mut pfd = libc::pollfd {
        fd: libc::STDIN_FILENO,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: `pfd` is stack-allocated and `timeout = 0` performs a non-blocking poll.
    let ready = unsafe { libc::poll(&raw mut pfd, 1, 0) > 0 };
    ready && (pfd.revents & (libc::POLLHUP | libc::POLLNVAL)) != 0
}

// =============================================================================
/// Maps `inquire` outcomes to `Ok(None)` on `Esc` and `Err(Cancelled)` on `EOF`/`EIO`/`Ctrl+C`.
///
/// # Errors
/// Returns [`AppError::Cancelled`] on `EOF`/`EIO`/`Ctrl+C`, [`AppError::Usage`], or [`AppError::Io`].
fn map_inquire_result<T>(result: Result<T, InquireError>) -> AppResult<Option<T>> {
    if is_shutdown_requested() {
        return Err(AppError::Cancelled);
    }
    match result {
        Ok(val) => Ok(Some(val)),
        Err(InquireError::OperationCanceled) => Ok(None),
        Err(InquireError::OperationInterrupted) => {
            record_sigint();
            eprintln!();
            Err(AppError::Cancelled)
        }
        Err(InquireError::NotTTY) => Err(AppError::Usage(
            "Interactive prompt requires an active TTY".into(),
        )),
        Err(InquireError::IO(e))
            if e.kind() == io::ErrorKind::UnexpectedEof || e.raw_os_error() == Some(libc::EIO) =>
        {
            Err(AppError::Cancelled)
        }
        Err(InquireError::IO(e)) => Err(AppError::io("Terminal prompt I/O failure", e)),
        Err(other) => Err(AppError::Config(format!(
            "Interactive prompt error: {other}"
        ))),
    }
}

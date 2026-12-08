//! Domain service, hardware gateway, weather, polling worker, & diagnostics layer (`Layer 4`).
//!
//! Depends strictly on `crate::core`, `crate::models`, and `crate::db`.

use std::future::Future;
use std::time::Duration;

use tokio::sync::watch;

use crate::core::process::is_shutdown_requested;

pub mod application;
pub mod automation;
pub mod diagnostics;
pub mod fritz;
pub mod rate_limiter;
pub mod weather;
pub mod worker;

// =============================================================================
/// Returns `true` if either `shutdown_rx` or the global POSIX signal flag requested shutdown.
#[must_use]
pub(crate) fn is_stop_signaled(shutdown_rx: Option<&watch::Receiver<bool>>) -> bool {
    is_shutdown_requested() || shutdown_rx.is_some_and(|rx| *rx.borrow())
}

// =============================================================================
/// Sleeps for `duration` or returns `true` immediately when `shutdown_rx` signals shutdown.
pub(crate) async fn wait_or_stop(
    shutdown_rx: &mut watch::Receiver<bool>,
    duration: Duration,
) -> bool {
    if *shutdown_rx.borrow() || is_shutdown_requested() {
        return true;
    }
    let woke_on_stop = tokio::select! {
        _ = tokio::time::sleep(duration) => false,
        _ = shutdown_rx.wait_for(|&stop| stop) => true,
    };
    woke_on_stop || *shutdown_rx.borrow() || is_shutdown_requested()
}

// =============================================================================
/// Sleeps for `duration`, waking early when `shutdown_rx` (if provided) or global shutdown fires.
pub(crate) async fn sleep_interruptible(
    shutdown_rx: Option<&mut watch::Receiver<bool>>,
    duration: Duration,
) -> bool {
    match shutdown_rx {
        Some(rx) => wait_or_stop(rx, duration).await,
        None => {
            if is_shutdown_requested() {
                return true;
            }
            tokio::time::sleep(duration).await;
            is_shutdown_requested()
        }
    }
}

// =============================================================================
/// Races read-only async `fut` against `shutdown_rx`, returning `None` immediately on stop.
pub(crate) async fn run_until_shutdown<F, T>(
    shutdown_rx: Option<&mut watch::Receiver<bool>>,
    fut: F,
) -> Option<T>
where
    F: Future<Output = T>,
{
    if is_stop_signaled(shutdown_rx.as_deref()) {
        return None;
    }
    match shutdown_rx {
        Some(rx) => tokio::select! {
            biased;
            _ = rx.wait_for(|&stop| stop) => None,
            res = fut => (!is_shutdown_requested()).then_some(res),
        },
        None => {
            let res = fut.await;
            (!is_shutdown_requested()).then_some(res)
        }
    }
}

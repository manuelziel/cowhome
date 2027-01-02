//! Async foreground `systemd` (`Type=simple`) daemon supervisor (`cowhome daemon`).
//!
//! Sits in `crate::web` (`Layer 5`) above `crate::services` (`Layer 4`): constructs
//! [`RuntimeStack`] + [`AppState`], binds the `axum` REST API server, launches background
//! workers, applies live `SIGHUP` reloads, and drains all tasks cleanly on `SIGINT`/`SIGTERM`.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::TcpListener;
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant as TokioInstant;

use super::router::build_router;
use super::state::AppState;
use crate::core::config::{AppConfig, load_runtime_config, resolve_config_path};
use crate::core::constants::{
    app_meta::{SOFTWARE_NAME, VERSION},
    cli_style::{EXIT_SIGINT, EXIT_SUCCESS},
    service_defaults::{
        BLOCKING_THREAD_KEEP_ALIVE_SECS, BLOCKING_THREAD_POOL_SIZE, SERVICE_TIMEOUT_STOP_SEC,
    },
};
use crate::core::error::{AppError, AppResult};
use crate::core::logger::{LogLevel, Logger};
use crate::core::process::{
    is_shutdown_requested, received_sigint, record_sigint, request_shutdown, take_reload_requested,
};
use crate::services::application::RuntimeStack;

// =============================================================================
/// Immutable CLI flag overrides preserved across live `SIGHUP` reloads (`Defaults < Config < ENV < CLI`).
#[derive(Debug, Clone, Default)]
pub struct DaemonCliOverrides {
    /// Optional explicit `--file` configuration path.
    pub explicit_cfg_path: Option<std::path::PathBuf>,
    /// Optional `-a` / `--host` bind address override.
    pub host_override: Option<String>,
    /// Optional `-p` / `--port` listen port override.
    pub port_override: Option<u16>,
    /// Whether `-v` / `--verbose` / `-d` / `--debug` was passed on the command line.
    pub debug_override: bool,
}

// =============================================================================
/// Runs the full CowHome daemon in the foreground until `SIGINT` or `SIGTERM`.
///
/// # Errors
/// Returns [`AppError`] if creating the `tokio` runtime, opening SQLite, or binding
/// `server.host:server.port` fails.
pub fn run_daemon_supervisor(
    initial_config: AppConfig,
    overrides: DaemonCliOverrides,
    logger: Logger,
) -> AppResult<i32> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .max_blocking_threads(BLOCKING_THREAD_POOL_SIZE)
        .thread_keep_alive(Duration::from_secs(BLOCKING_THREAD_KEEP_ALIVE_SECS))
        .enable_all()
        .build()
        .map_err(|err| AppError::Service(format!("Failed initializing tokio runtime: {err}")))?;

    rt.block_on(run_async_daemon(initial_config, &overrides, logger))
}

// =============================================================================
/// Async supervisor spawning HTTP server + background workers and awaiting OS signals.
///
/// # Errors
/// Returns [`AppError`] if initializing [`RuntimeStack`], binding TCP, or registering signals fails.
async fn run_async_daemon(
    initial_config: AppConfig,
    overrides: &DaemonCliOverrides,
    logger: Logger,
) -> AppResult<i32> {
    logger.info(&format!(
        "{SOFTWARE_NAME} v{VERSION} daemon starting in foreground"
    ));
    let cfg_path = resolve_config_path(overrides.explicit_cfg_path.as_deref());
    let stack = RuntimeStack::build(&initial_config, Some(&cfg_path), &logger)?;
    let web_state = build_web_state(&initial_config, &stack, &logger);
    let listener = bind_http_listener(&initial_config, &logger).await?;
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let http_h = spawn_http_server(
        listener,
        Arc::clone(&web_state),
        shutdown_rx.clone(),
        &logger,
    );
    let worker_hs = spawn_background_workers(&initial_config, &stack, &shutdown_rx, &logger);

    let code = supervise_os_signals(&stack, &web_state, overrides, &logger).await?;
    drain_daemon_tasks(shutdown_tx, http_h, worker_hs, &logger).await;
    stack.db.wal_checkpoint();
    stack.db.close();
    logger.info(&format!("{SOFTWARE_NAME} daemon stopped cleanly."));
    Ok(code)
}

// =============================================================================
/// Binds the async `TcpListener` on `server.host:server.port` and logs the listening URI.
///
/// # Errors
/// Returns [`AppError::Io`] if binding the configured TCP socket fails.
async fn bind_http_listener(config: &AppConfig, logger: &Logger) -> AppResult<TcpListener> {
    let bind_addr =
        crate::core::validation::format_host_port(&config.server.host, config.server.port);
    let listener = TcpListener::bind(&bind_addr)
        .await
        .map_err(|err| AppError::io(format!("Failed binding HTTP server on '{bind_addr}'"), err))?;
    logger.info(&format!("REST API listening on http://{bind_addr}"));
    Ok(listener)
}

// =============================================================================
/// Wires [`AppState`] from [`RuntimeStack`] handles without cyclic upward imports.
fn build_web_state(config: &AppConfig, stack: &RuntimeStack, logger: &Logger) -> Arc<AppState> {
    AppState::new(
        config.clone(),
        stack.db.clone(),
        Arc::clone(&stack.registry),
        Arc::clone(&stack.aha),
        Arc::clone(&stack.tr064),
        Some(Arc::clone(&stack.weather_service)),
        Some(Arc::clone(&stack.rules_engine)),
        Arc::clone(&stack.rate_limiter),
        logger.clone(),
    )
}

// =============================================================================
/// Spawns the `axum` HTTP server task with graceful shutdown wired to `shutdown_rx`.
fn spawn_http_server(
    listener: TcpListener,
    web_state: Arc<AppState>,
    mut shutdown_rx: watch::Receiver<bool>,
    logger: &Logger,
) -> JoinHandle<()> {
    let router = build_router(web_state);
    let http_logger = logger.clone();
    tokio::spawn(async move {
        let make_svc = router.into_make_service_with_connect_info::<SocketAddr>();
        let server = axum::serve(listener, make_svc).with_graceful_shutdown(async move {
            if shutdown_rx.wait_for(|&stop| stop).await.is_err() {
                // Shutdown sender dropped; proceed with graceful HTTP drain.
            }
        });
        if let Err(err) = server.await {
            http_logger.error(&format!("HTTP server error: {err}"));
        }
    })
}

// =============================================================================
/// Spawns `WeatherService`, `FritzPollingWorker`, and `RulesEngine` when `daemon.enabled`.
fn spawn_background_workers(
    config: &AppConfig,
    stack: &RuntimeStack,
    shutdown_rx: &watch::Receiver<bool>,
    logger: &Logger,
) -> Vec<JoinHandle<()>> {
    if !config.daemon.enabled {
        logger.warning("Background polling & automation disabled (daemon.enabled = false).");
        return Vec::new();
    }
    let ws = Arc::clone(&stack.weather_service);
    let ws_rx = shutdown_rx.clone();
    let poller = Arc::clone(&stack.poller);
    let poll_rx = shutdown_rx.clone();
    let engine = Arc::clone(&stack.rules_engine);
    let eng_rx = shutdown_rx.clone();

    vec![
        tokio::spawn(async move { ws.run_loop(ws_rx).await }),
        tokio::spawn(async move { poller.run_loop(poll_rx).await }),
        tokio::spawn(async move { engine.run_loop(eng_rx).await }),
    ]
}

// =============================================================================
/// Signals graceful shutdown and awaits/aborts HTTP + worker tasks within `SERVICE_TIMEOUT_STOP_SEC`.
async fn drain_daemon_tasks(
    shutdown_tx: watch::Sender<bool>,
    http_handle: JoinHandle<()>,
    worker_handles: Vec<JoinHandle<()>>,
    logger: &Logger,
) {
    logger.info("Initiating graceful shutdown of HTTP server and background workers...");
    if shutdown_tx.send(true).is_err() {
        logger.debug("All shutdown receivers had already closed.");
    }
    let stop_timeout = Duration::from_secs(SERVICE_TIMEOUT_STOP_SEC.saturating_sub(2).max(3));
    let deadline = TokioInstant::now() + stop_timeout;
    await_or_abort_handle("HTTP server", http_handle, deadline, logger).await;
    for handle in worker_handles {
        await_or_abort_handle("Background worker", handle, deadline, logger).await;
    }
}

// =============================================================================
/// Awaits `handle` until `deadline`, explicitly aborting and reaping it on timeout.
async fn await_or_abort_handle(
    label: &str,
    mut handle: JoinHandle<()>,
    deadline: TokioInstant,
    logger: &Logger,
) {
    match tokio::time::timeout_at(deadline, &mut handle).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) if !err.is_cancelled() => {
            logger.warning(&format!("{label} task join error during shutdown: {err}"));
        }
        Ok(Err(_)) => {}
        Err(_) => {
            logger.warning(&format!(
                "{label} exceeded graceful shutdown timeout; aborting task."
            ));
            handle.abort();
            if let Err(_cancelled) = handle.await {
                // Expected cancellation error after explicit abort().
            }
        }
    }
}

// =============================================================================
/// Registers `SIGINT`, `SIGTERM`, and `SIGHUP` listeners via `tokio::signal::unix`.
///
/// # Errors
/// Returns [`AppError::Io`] if registering any POSIX signal stream fails.
fn register_daemon_signals() -> AppResult<(Signal, Signal, Signal)> {
    let sigint = signal(SignalKind::interrupt())
        .map_err(|e| AppError::io("Failed registering SIGINT listener", e))?;
    let sigterm = signal(SignalKind::terminate())
        .map_err(|e| AppError::io("Failed registering SIGTERM listener", e))?;
    let sighup = signal(SignalKind::hangup())
        .map_err(|e| AppError::io("Failed registering SIGHUP listener", e))?;
    Ok((sigint, sigterm, sighup))
}

// =============================================================================
/// Awaits `SIGINT`, `SIGTERM`, and `SIGHUP` via `tokio::signal::unix`.
///
/// # Errors
/// Returns [`AppError::Io`] if registering POSIX signal listeners fails.
async fn supervise_os_signals(
    stack: &RuntimeStack,
    web_state: &AppState,
    overrides: &DaemonCliOverrides,
    logger: &Logger,
) -> AppResult<i32> {
    let (mut sigint, mut sigterm, mut sighup) = register_daemon_signals()?;
    if is_shutdown_requested() {
        return Ok(if received_sigint() {
            EXIT_SIGINT
        } else {
            EXIT_SUCCESS
        });
    }
    if take_reload_requested() {
        handle_sighup_reload(stack, web_state, overrides, logger).await;
    }
    loop {
        tokio::select! {
            _ = sigint.recv() => {
                record_sigint();
                logger.info("Received SIGINT; shutting down...");
                return Ok(EXIT_SIGINT);
            }
            _ = sigterm.recv() => {
                request_shutdown();
                logger.info("Received SIGTERM; shutting down...");
                return Ok(EXIT_SUCCESS);
            }
            _ = sighup.recv() => {
                handle_sighup_reload(stack, web_state, overrides, logger).await;
            }
        }
    }
}

// =============================================================================
/// Reloads `config.toml` and hot-reconfigures `Logger`, `RuntimeStack`, & `AppState` on `SIGHUP`.
async fn handle_sighup_reload(
    stack: &RuntimeStack,
    web_state: &AppState,
    overrides: &DaemonCliOverrides,
    logger: &Logger,
) {
    logger.info("Received SIGHUP; reloading runtime configuration...");
    let (mut new_cfg, path) = match load_runtime_config(overrides.explicit_cfg_path.as_deref()) {
        Ok(pair) => pair,
        Err(err) => {
            logger.error(&format!("SIGHUP reload failed (keeping previous): {err}"));
            return;
        }
    };
    if let Some(ref host) = overrides.host_override {
        new_cfg.server.host.clone_from(host);
    }
    if let Some(port) = overrides.port_override {
        new_cfg.server.port = port;
    }
    if let Err(err) = new_cfg.validate() {
        logger.error(&format!("SIGHUP reload rejected (keeping previous): {err}"));
        return;
    }
    let dbg = overrides.debug_override;
    apply_validated_sighup_config(stack, web_state, new_cfg, &path, dbg, logger).await;
}

// =============================================================================
/// Applies a validated [`AppConfig`] on `SIGHUP`, warning if non-hot-reloadable fields changed.
async fn apply_validated_sighup_config(
    stack: &RuntimeStack,
    web_state: &AppState,
    mut new_cfg: AppConfig,
    path: &Path,
    debug_override: bool,
    logger: &Logger,
) {
    let prev = web_state.config_snapshot();
    if prev.server != new_cfg.server
        || prev.daemon != new_cfg.daemon
        || prev.directories != new_cfg.directories
    {
        logger.warning(
            "SIGHUP reload: server/daemon/directories changes require 'systemctl restart'.",
        );
        new_cfg.server = prev.server;
        new_cfg.daemon = prev.daemon;
        new_cfg.directories = prev.directories;
    }
    let lvl = if debug_override {
        LogLevel::Debug
    } else {
        new_cfg.debug.level
    };
    let secrets = [new_cfg.api.api_key_str(), new_cfg.fritzbox.password_str()];
    logger.reconfigure(lvl, new_cfg.debug.console_colors, &secrets);
    stack.apply_reload(&new_cfg, logger).await;
    web_state.reconfigure(new_cfg);
    logger.info(&format!("Reloaded configuration from '{}'", path.display()));
}

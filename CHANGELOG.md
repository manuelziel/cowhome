# Changelog

All notable changes to **CowHome** are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.0.5] - 2026-12-27

### Added
- Added CLI-exclusive SQLite storage configuration (`[directories] path_data`, `[storage] retention_days = 1..3650`) with zero-data-loss live database migration (`systemctl stop` on `active`/`activating`/`reloading`, verified `(busy == 0)` `PRAGMA wal_checkpoint(TRUNCATE)` & post-stop `statvfs` check, `EXDEV`-safe `.tmp` copy + pre-rename `PRAGMA quick_check(1)`, `.bak` target rollback with WAL-loss guard, `(dev, ino)` same-inode, `/var`/mount-root & `umask 0077`-safe `SERVICE_USER` `+x` traversal guards, and fault-tolerant `ReadWritePaths=-` `cowhome.service` sync) plus `cowhome daemon -a/--host -p/--port` CLI bind overrides preserved across `SIGHUP` (`config_storage.rs`, `storage_migration.rs`, `storage_io.rs`, `systemd.rs`, `args.rs`, `daemon.rs`).

### Changed
- Harmonized CLI & TUI with `cowbox`, `cownet`, and `cowapi`: introduced a 2-stage `cowhome config` hub (`Settings`, `Test`, `Automations`, `Import`, `Export`) with session-wide `restart_pending` above the 6-section `Settings` draft editor (`Server`, `FritzBox`, `Weather`, `Storage`, `Limits`, `General`), added `ConsolePrinter::print_kv_line`, 1-field `Esc` step-back & draft retention in `Import`/`Export`, daemon restart sync after SQLite entity backup imports, `CONFIG_FILE` forwarding across `sudo`, and interactive export (`cowhome-backup.<ext>`) (`config_menu.rs`, `config_toml_menu.rs`, `config_sections.rs`, `output.rs`, `import_export.rs`, `import_flow.rs`, `runtime_menu.rs`, `main.rs`).

### Security
- Masked `api.api_key` and `fritzbox.password` as `"**REDACTED**"` in exported TOML backups while preserving only validated (`is_api_key_secure`) on-disk secrets on import, stripped host storage paths from REST `/api/v1/system/storage` & `/api/v1/system/diagnostics` (`system.rs`, `openapi.yaml`), and synced `_project_template` `v0.0.13` type-preserving `redact_sensitive_json` + recursive `sanitize_log_uri` scrubbing (`diagnostics.rs`, `config_schema.rs`).

## [0.0.4] - 2026-12-09

### Fixed
- Cleared `HeatingSchedule` `manual_override` whenever a thermostat or switch returns to the active slot's scheduled target via API/App or physical dial (while preserving `AdaptiveStart` `aborted_epochs` on active pre-heat aborts), restoring upcoming `Pre-Heat` cycles after manual `Comfort -> Eco` resets (`schedule.rs`, `runner.rs`, `scope_binding.rs`, `trace.rs`, `chain_climate.rs`, `adaptive_start.rs`).

## [0.0.3] - 2026-12-08

### Added
- Adopted `clap` `4.5` (`derive`), `inquire` `0.7`, and `secrecy` `0.10` (`SecretString`/`zeroize`), `cowhome reload` (`SIGHUP`), `--color=auto|always|never` (`ColorChoice`), top-level `-f`/`--file`, `Defaults < Config < ENV < CLI` cascade, and `./build.sh clean` / post-`deploy` cache pruning (`-k`).
- Added dynamic `ConfigurationDirectory=`/`{{SERVICE_DIR_MODE}}` in `cowhome.service` (`systemd.rs`), `src/core/fs_security.rs` (`PathPresence`, `stat_regular_nofollow`), `src/core/config_sudo.rs` (`/etc` staging), `src/cli/tty_guard.rs` (raw-mode TTY/hangup recovery), `ColumnAlign::Right` & `ISA-18.2` `enabled_badge` (`●`/`○`) in `output.rs`, `validate_cli_path` (`validation.rs`), `wait_for_shutdown_or_timeout` (`process.rs`), `health_checks.database.restricted` (`openapi.yaml`, `alerts.rs`), and a `Configure -> Tools` sub-selector (`fritz_test.rs`).

### Changed
- Replaced hand-rolled CLI parsers & numbered prompts with `clap` derive and `inquire` TUIs (`<= 9` items `↑/↓` + `j/k`, `> 9` live filter + pagination, single-field `Esc` step-back, `EditorFeedback` banners, `Ctrl+C` = `130`), slimmed `[profile.dev]`, and synchronized `assets/openapi.yaml`, ES6+ `swagger.html`, `README.md`, & `_project-resources/docs/{design_guidelines,specifications}.md`.
- Anchored SQLite strictly to FHS 3.0 (`/var/lib/cowhome/cowhome.db`, `cowhome.db` locally via `resolve_database_path`), enforced `NO_COLOR`/WCAG `✓`/`✗`/`●`/`○` badges & right-aligned `AIN` columns (`status_view.rs`, `status_devices.rs`, `swagger.html`), completed RFC 1574 `# Errors` docstrings, and split overlong functions/files (`<= 500` lines, `fs_security.rs`, `history_fmt.rs`).

### Fixed
- Enforced immediate `EXIT_SIGINT` (`130`) on `Ctrl+C` (including `sudo` child delegation, `1500 ms` grace window, and `run_cleanup_command`) while treating PTY hangup/`EOF`/`EIO` (`POLLHUP`/`POLLNVAL`), `SIGTERM`, and CLI `SIGHUP` as clean shutdowns (`0`), aborting in-flight daemon worker polls/retries & timed-out tasks cleanly on `SIGINT`/`SIGTERM` without false `ERROR` logs (`process.rs`, `web/daemon.rs`, `services/mod.rs`, `weather.rs`, `poller.rs`, `runner.rs`), checking early `SIGHUP` on daemon startup, skipping redundant `sudo` prompts when `uninstall`/`purge` has nothing to remove, and keeping `Purge` accessible & `Setup` TUI open on residual/cancelled teardown (`status.rs`, `setup_menu.rs`, `setup_ops.rs`).
- Preserved `config.default.toml` comments, `0640` `/etc` mode, `SUDO_USER` ownership, and `-v`/`--verbose` across saves, enforced `StrictConfigSchema` (`deny_unknown_fields`), `--overwrite`, `~user` tilde lookup, blank `CONFIG_FILE` ignore, `--file` UTF-8 checks, isolated test logging (`fritz_test.rs`), & regular/directory/special-file `0750` `CWE-59` guards (`fs_security.rs`, `config_io.rs`, `config_sudo.rs`, `import_export.rs`, `installer.rs`, `users.rs`, `db/mod.rs`), and synced `Configure -> Backup -> Import`.
- Cleared `HumidityGuard` `boost_until` without `||` short-circuiting, normalized guard state keys (`normalize_ain`), prevented `RECOVERY_CHECK` step-down sawtooth re-boosts & sensor-drop zombie states, preserved mid-guard manual setpoints & window-open targets, and invalidated non-overridden `HeatingSchedule` slots on boost exit so scheduled `Comfort -> Eco` transitions apply reliably without latching false `manual_override` (`humidity.rs`, `humidity_fsm.rs`, `humidity_helpers.rs`, `chain_climate.rs`, `runner.rs`).
- Preserved sub-second LWW timestamps across restarts (`db/schema.rs`), redacted multi-URI/`@`-password & configured secrets from `journalctl` logs (`validation.rs`, `diagnostics.rs`), distinguished `Missing` vs. `0750`/`0640`-/read-only-`restricted` (`is_write_restricted`: `AT_EACCESS` & `EROFS`) vs. failed offline DBs (`fs_security.rs`, `main.rs`, `status_live.rs`, `alerts.rs`, `db/storage.rs`), detected broken binary/desktop symlinks (`status.rs`), added two-stage `ISA-18.2` `[WARN]`/`[CRITICAL]` disk labels (`status_view.rs`), and logged unexpected SQLite/RPC errors explicitly (`log_db_opt`).

### Removed
- Removed configurable `[database]` / `db_path` from `assets/config.default.toml`, `AppConfig`, `StrictConfigSchema`, and `Configure` TUI (`config_sections.rs`, `config_prompts.rs`, `config_menu.rs`) as well as redundant root `docs/` in favor of FHS 3.0 `StateDirectory=` and `_project-resources/docs/`.

## [0.0.2] - 2026-11-24

### Added
- Post-save `systemctl reload` (`SIGHUP`) / `systemctl restart` prompt and `[y/N]`-guarded `Reset to Defaults` in `src/cli/config_menu.rs`.

### Changed
- Upgraded crate to Rust Edition `2024` (`rust-version = "1.100"`) and synchronized `--range` CLI help & `openapi.yaml` `requested_range` enum across all 8 canonical windows (`24h`..`all`).
- Standardized `Runtime` (`7` items without `Setup / Maintenance`), `Setup` (`1`-word labels), and `Configure` TUIs (`runtime_menu.rs`, `setup_menu.rs`, `config_menu.rs`, `config_sections.rs`) with dynamic `Save Changes` and context-sensitive `0) Back` vs. `0) Exit`.

## [0.0.1] - 2026-11-19

### Added
- Single-binary Rust core (`src/core/`, `src/models/`) with FHS 3.0 paths, `CWE-59` security, `SIGHUP` config, journald logger, DIN 4108-2/VDI 2067/EnWG § 40 physics, and `StateRegistry`.
- Wear-leveled `WAL` SQLite engine (`src/db/`) with zero-write/LWW caches, Deadband + Pre-Edge Anchor history, Single-Authority groups/automations, 4-factor efficiency, and ramp analytics.
- Pure-Rust FritzBox AHA (`PBKDF2`/`MD5`, HAN-FUN linking) & TR-064 SOAP Digest gateways, Open-Meteo `WeatherService`, async `FritzPollingWorker`, and 7-rule 5-tier `RulesEngine`.
- `axum` REST API v1 (`/api/v1/*`, RFC 6750 auth, 2-tier `RateLimiter`, LWW, deferred room-sensor valve actuation, embedded OpenAPI/Swagger UI) and 5-block Universal Diagnostics Schema v1.0.
- POSIX CLI, FHS `systemd` installer (`src/setup/`), and dynamic list-generated TUI menus (`print_action_menu`, `resolve_menu_action`) with `sudo` elevation and `JSON`/`YAML`/`TOML` backups.

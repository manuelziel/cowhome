//! Declarative `clap` model (`SetupCliArgs`, `SetupAction`) for `cowhome setup` and `./setup.sh`.
//!
//! Leaf subcommand module inside `src/cli/` supporting both canonical subcommands (`install`,
//! `update`, `reinstall`, `uninstall`, `purge`, `status`, `requirements`, `version`) and
//! legacy `./setup.sh` flags (`--upgrade`, `--reinstall`, `--remove`, `--purge`, `--info`).

use clap::{Args, Subcommand};

use crate::core::error::{AppError, AppResult};

// =============================================================================
/// Declarative `clap` arguments for `<name> setup [COMMAND] [OPTIONS]`.
#[derive(Debug, Clone, Args)]
#[command(
    disable_version_flag = true,
    after_help = "\
Examples:
  ./setup.sh                  Interactive setup menu (elevates via sudo if needed)
  sudo ./setup.sh install     Install binary, config.toml, and system files
  ./setup.sh status           Check installation, dependencies, and network
  ./setup.sh --upgrade        Update binary and system files keeping config.toml
  sudo ./setup.sh uninstall   Remove binary & unit keeping /etc and /var/lib
  sudo ./setup.sh purge --yes Non-interactive full removal including config & data"
)]
pub struct SetupCliArgs {
    /// Optional explicit setup subcommand (defaults to interactive Setup TUI).
    #[command(subcommand)]
    pub command: Option<SetupSubcommand>,
    /// Skip interactive confirmation prompts (`--force` / `-f` / `--yes` / `-y`).
    #[arg(
        short = 'f',
        short_alias = 'y',
        long = "force",
        alias = "yes",
        global = true
    )]
    pub force: bool,
    /// Skip host package dependency checks (`--no-deps`).
    #[arg(long = "no-deps", global = true)]
    pub no_deps: bool,
    /// Alias for `setup update` (`./setup.sh --upgrade`).
    #[arg(long = "upgrade", conflicts_with_all = ["reinstall_flag", "remove_flag", "info_flag"])]
    pub upgrade_flag: bool,
    /// Alias for `setup reinstall` (`./setup.sh --reinstall`).
    #[arg(long = "reinstall", conflicts_with_all = ["upgrade_flag", "remove_flag", "info_flag"])]
    pub reinstall_flag: bool,
    /// Alias for `setup uninstall` (`./setup.sh --remove`).
    #[arg(long = "remove", conflicts_with_all = ["upgrade_flag", "reinstall_flag", "info_flag"])]
    pub remove_flag: bool,
    /// Complete teardown including `/etc/<name>` and `/var/lib/<name>` (`--purge`).
    #[arg(long = "purge", global = true)]
    pub purge_flag: bool,
    /// Alias for `setup status` (`./setup.sh --info`).
    #[arg(long = "info", conflicts_with_all = ["upgrade_flag", "reinstall_flag", "remove_flag"])]
    pub info_flag: bool,
    /// Show detailed version information (`./setup.sh --version` / `-V`).
    #[arg(short = 'V', long = "version")]
    pub version_flag: bool,
}

// =============================================================================
/// Subcommands accepted under `<name> setup <COMMAND>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Subcommand)]
pub enum SetupSubcommand {
    /// Install binary, default config, systemd unit, and optional desktop starter.
    Install,
    /// Update binary and unit while preserving `/etc/<name>` and `/var/lib/<name>`.
    #[command(visible_alias = "upgrade")]
    Update,
    /// Reinstall all system files while preserving configuration and state.
    Reinstall,
    /// Remove binary and unit while preserving `/etc/<name>` and `/var/lib/<name>`.
    #[command(visible_alias = "remove")]
    Uninstall,
    /// Remove all installed files including `/etc/<name>`, `/var/lib/<name>`, and service user.
    Purge,
    /// Display detailed FHS, dependency, network, and service status.
    Status,
    /// Check operating system and host package requirements.
    Requirements,
    /// Show detailed software version and license metadata.
    Version,
}

// =============================================================================
/// Normalized setup action dispatched by [`crate::cli::setup_menu::execute_setup_action`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupAction {
    /// Launch the interactive context-sensitive Setup TUI menu.
    Interactive {
        /// Skip dependency installation (`--no-deps`).
        skip_deps: bool,
    },
    /// Install binary, default config, systemd unit, and optional desktop starter.
    Install {
        /// Overwrite an existing installation without aborting (`--force` / `--yes`).
        force: bool,
        /// Skip dependency installation (`--no-deps`).
        skip_deps: bool,
    },
    /// Update binary and unit while preserving `config.toml` and `/var/lib/<name>`.
    Update {
        /// Skip dependency installation (`--no-deps`).
        skip_deps: bool,
    },
    /// Reinstall all system files while preserving `config.toml` and `/var/lib/<name>`.
    Reinstall {
        /// Skip dependency installation (`--no-deps`).
        skip_deps: bool,
    },
    /// Remove binary and unit while keeping `/etc/<name>` and `/var/lib/<name>`.
    Uninstall {
        /// Skip interactive confirmation (`--force` / `--yes`).
        force: bool,
    },
    /// Remove all installed files including `/etc/<name>` and `/var/lib/<name>`.
    Purge {
        /// Skip interactive confirmation (`--force` / `--yes`).
        force: bool,
    },
    /// Show installation status (`status` / `--info`).
    Status {
        /// Skip dependency check (`--no-deps`).
        skip_deps: bool,
    },
    /// Show OS and package requirements (`requirements`).
    Requirements,
    /// Show multi-line software version block (`version` / `-V` / `--version`).
    Version,
}

impl SetupCliArgs {
    /// Resolves `clap`-parsed setup arguments into a normalized [`SetupAction`].
    ///
    /// # Errors
    /// Returns [`AppError::Usage`] if legacy action flags conflict with an explicit subcommand.
    pub fn into_action(self) -> AppResult<SetupAction> {
        let has_legacy_flag =
            self.upgrade_flag || self.reinstall_flag || self.remove_flag || self.info_flag;
        if self.command.is_some() && has_legacy_flag {
            return Err(AppError::Usage(
                "Cannot combine a setup subcommand with '--upgrade'/'--reinstall'/'--remove'/'--info'"
                    .into(),
            ));
        }
        if let Some(sub) = self.command {
            return Ok(map_subcommand(
                sub,
                self.force,
                self.no_deps,
                self.purge_flag,
            ));
        }
        Ok(map_flag_action(&self))
    }
}

// =============================================================================
/// Maps an explicit [`SetupSubcommand`] to its [`SetupAction`].
const fn map_subcommand(
    sub: SetupSubcommand,
    force: bool,
    skip_deps: bool,
    purge_flag: bool,
) -> SetupAction {
    match sub {
        SetupSubcommand::Install => SetupAction::Install { force, skip_deps },
        SetupSubcommand::Update => SetupAction::Update { skip_deps },
        SetupSubcommand::Reinstall => SetupAction::Reinstall { skip_deps },
        SetupSubcommand::Uninstall if purge_flag => SetupAction::Purge { force },
        SetupSubcommand::Uninstall => SetupAction::Uninstall { force },
        SetupSubcommand::Purge => SetupAction::Purge { force },
        SetupSubcommand::Status => SetupAction::Status { skip_deps },
        SetupSubcommand::Requirements => SetupAction::Requirements,
        SetupSubcommand::Version => SetupAction::Version,
    }
}

// =============================================================================
/// Maps legacy `./setup.sh` flags (or empty interactive invocation) to [`SetupAction`].
const fn map_flag_action(args: &SetupCliArgs) -> SetupAction {
    if args.version_flag {
        SetupAction::Version
    } else if args.upgrade_flag {
        SetupAction::Update {
            skip_deps: args.no_deps,
        }
    } else if args.reinstall_flag {
        SetupAction::Reinstall {
            skip_deps: args.no_deps,
        }
    } else if args.purge_flag {
        SetupAction::Purge { force: args.force }
    } else if args.remove_flag {
        SetupAction::Uninstall { force: args.force }
    } else if args.info_flag {
        SetupAction::Status {
            skip_deps: args.no_deps,
        }
    } else {
        SetupAction::Interactive {
            skip_deps: args.no_deps,
        }
    }
}

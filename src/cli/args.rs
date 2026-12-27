//! Declarative `POSIX.1-2017` / `clig.dev` CLI parser built on `clap` (`derive`).
//!
//! Defines global flags (`-v`/`--verbose`, `-d`/`--debug`, `-q`/`--quiet`, `-i`/`--interactive`,
//! `--color`, `-h`/`--help`, `-V`/`--version`), runtime subcommands, and `setup` delegation.

use std::io::IsTerminal;
use std::path::PathBuf;

use clap::{CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum, error::ErrorKind};

use crate::cli::import_export::ConfigFormat;
use crate::cli::output::write_stdout_line;
pub use crate::cli::output::{peek_raw_flags, print_version};
use crate::cli::setup_args::{SetupAction, SetupCliArgs};
use crate::core::constants::app_meta::{DESCRIPTION, NAME, SYSLOG_IDENTIFIER, VERSION};
use crate::core::constants::diagnostics_defaults::MAX_LOG_LIMIT;
use crate::core::constants::service_defaults::CREATE_SERVICE;
use crate::core::diagnostics::DiagnosticsQuery;
use crate::core::error::{AppError, AppResult};
use crate::core::logger::{ColorChoice, resolve_color_mode};

// =============================================================================
/// `--color` CLI flag values mapped onto [`ColorChoice`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
enum CliColorChoice {
    /// Respect `NO_COLOR`, `TERM=dumb`, TTY attachment, and `debug.console_colors`.
    #[default]
    Auto,
    /// Force ANSI color output on `stderr`.
    Always,
    /// Disable all ANSI color sequences (`--color=never`).
    Never,
}

impl From<CliColorChoice> for ColorChoice {
    /// Converts the `clap` [`CliColorChoice`] value into [`ColorChoice`].
    fn from(val: CliColorChoice) -> Self {
        match val {
            CliColorChoice::Auto => Self::Auto,
            CliColorChoice::Always => Self::Always,
            CliColorChoice::Never => Self::Never,
        }
    }
}

// =============================================================================
/// Shared `-f` / `--file` configuration path flag flattened across CLI commands.
#[derive(Debug, Clone, Default, clap::Args)]
struct FileArg {
    /// Explicit configuration file path (`--file` / `-f`).
    #[arg(short = 'f', long = "file", value_name = "PATH")]
    file: Option<PathBuf>,
}

// =============================================================================
/// `cowhome daemon` options supporting `-f`/`--file`, `-a`/`--host`, and `-p`/`--port`.
#[derive(Debug, Clone, Default, clap::Args)]
struct DaemonArgs {
    /// Optional explicit configuration file path.
    #[command(flatten)]
    file_arg: FileArg,
    /// Optional HTTP bind host or IP override (`--host` / `--address` / `-a`).
    #[arg(short = 'a', long = "host", alias = "address", value_name = "HOST")]
    host: Option<String>,
    /// Optional HTTP listen port override (`--port` / `-p`, `1..=65535`).
    #[arg(
        short = 'p',
        long = "port",
        value_name = "PORT",
        value_parser = clap::value_parser!(u16).range(1..=65535)
    )]
    port: Option<u16>,
}

// =============================================================================
/// Declarative root CLI definition parsed via [`clap::Parser`].
#[derive(Debug, Parser)]
#[command(
    name = NAME,
    version = VERSION,
    about = DESCRIPTION,
    propagate_version = true
)]
struct RootCli {
    /// Optional subcommand (launches interactive Runtime TUI when omitted on a TTY).
    #[command(subcommand)]
    command: Option<RootSubcommand>,
    /// Optional top-level configuration file path for interactive Runtime TUI or `--info`.
    #[command(flatten)]
    file_arg: FileArg,
    /// Enable verbose `DEBUG` logging (`-v` / `--verbose` / `-d` / `--debug`).
    #[arg(
        short = 'v',
        short_alias = 'd',
        long = "verbose",
        alias = "debug",
        global = true
    )]
    debug: bool,
    /// Suppress non-error progress notices (`-q` / `--quiet`).
    #[arg(short = 'q', long = "quiet", global = true)]
    quiet: bool,
    /// Launch interactive Runtime TUI explicitly (`-i` / `--interactive`).
    #[arg(short = 'i', long = "interactive", global = true)]
    interactive: bool,
    /// Control ANSI color output (`auto`, `always`, `never`).
    #[arg(long = "color", value_enum, default_value_t = CliColorChoice::Auto, global = true)]
    color: CliColorChoice,
    /// Alias for `status` (`--info`).
    #[arg(long = "info")]
    info_flag: bool,
}

// =============================================================================
/// Subcommands exposed on `<name> <COMMAND>`.
#[derive(Debug, Subcommand)]
enum RootSubcommand {
    /// Display active configuration, service health, storage, and live device status.
    Status(FileArg),
    /// Probe live FritzBox `TR-064` & `AHA` credentials without daemon (`test`).
    Test(FileArg),
    /// Open the interactive `inquire` configuration hub (`Settings`, `Test`, `Automations`, `Import`, `Export`).
    Config(FileArg),
    /// Strictly validate TOML syntax, schema, security bounds, and symlinks.
    Validate(FileArg),
    /// Export CowHome backup (`JSON`, `YAML`) or `config.toml` (`TOML`).
    Export {
        /// Output serialization format (`json`, `yaml`, `toml`).
        #[arg(long = "format", value_enum, default_value_t = ConfigFormat::Json)]
        format: ConfigFormat,
        /// Optional destination file path (`stdout` when omitted).
        #[arg(short = 'o', long = "output")]
        output: Option<PathBuf>,
        /// Overwrite an existing destination file (`--overwrite` / `--force` / `-y`).
        #[arg(short = 'y', long = "overwrite", alias = "force", alias = "yes")]
        overwrite: bool,
        #[command(flatten)]
        file_arg: FileArg,
    },
    /// Validate and atomically import a `JSON`, `YAML`, or `TOML` backup.
    Import {
        /// Input backup file path.
        source: PathBuf,
        /// Overwrite existing entries or target `config.toml` (`--overwrite` / `--force` / `-y`).
        #[arg(short = 'y', long = "overwrite", alias = "force", alias = "yes")]
        overwrite: bool,
        #[command(flatten)]
        file_arg: FileArg,
    },
    /// Emit sanitized Universal Diagnostics Schema v1.0 JSON to `stdout`.
    Diagnostics {
        #[command(flatten)]
        file_arg: FileArg,
        /// Time window (`24h`, `7d`, `30d`, `90d`, `180d`, `365d`, `1y`, `all`).
        #[arg(long = "range")]
        range: Option<String>,
        /// Maximum log entries (`1..=200`).
        #[arg(long = "limit", value_parser = clap::value_parser!(u16).range(1..=(MAX_LOG_LIMIT as i64)))]
        limit: Option<u16>,
        /// Optional device or subsystem filter.
        #[arg(long = "device")]
        device: Option<String>,
    },
    /// Run foreground service loop (`systemd` `ExecStart=` target).
    #[command(hide = !CREATE_SERVICE)]
    Daemon(DaemonArgs),
    /// Start `<name>.service` via `systemctl`.
    #[command(hide = !CREATE_SERVICE)]
    Start,
    /// Stop `<name>.service` via `systemctl`.
    #[command(hide = !CREATE_SERVICE)]
    Stop,
    /// Restart `<name>.service` via `systemctl`.
    #[command(hide = !CREATE_SERVICE)]
    Restart,
    /// Reload `<name>.service` (`SIGHUP`) via `systemctl`.
    #[command(hide = !CREATE_SERVICE)]
    Reload,
    /// System installation, update, uninstall, purge, requirements, or setup status.
    Setup(SetupCliArgs),
    /// Print software version (`<name> <version>`) to `stdout`.
    Version,
}

// =============================================================================
/// Parsed CLI invocation combining the normalized [`CliCommand`] with global flags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCli {
    /// Selected subcommand or TUI entrypoint.
    pub command: CliCommand,
    /// Override log threshold to `DEBUG` (`-v` / `--verbose` / `-d` / `--debug`).
    pub debug: bool,
    /// Suppress non-error status output (`-q` / `--quiet`).
    pub quiet: bool,
    /// ANSI color mode (`--color=auto|always|never`).
    pub color: ColorChoice,
}

// =============================================================================
/// Normalized top-level CLI command dispatched by `main`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliCommand {
    /// Launch interactive Runtime TUI menu (no arguments or `-i` / `--interactive`).
    InteractiveMenu(Option<PathBuf>),
    /// Run foreground service loop (`daemon`).
    Daemon {
        /// Optional explicit configuration file (`--file <path>`).
        config_file: Option<PathBuf>,
        /// Optional bind host override (`--host <host>` / `-a <host>`).
        host: Option<String>,
        /// Optional listen port override (`--port <port>` / `-p <port>`).
        port: Option<u16>,
    },
    /// Start `<name>.service` via `systemctl`.
    Start,
    /// Stop `<name>.service` via `systemctl`.
    Stop,
    /// Restart `<name>.service` via `systemctl`.
    Restart,
    /// Reload `<name>.service` (`SIGHUP`) via `systemctl`.
    Reload,
    /// Display configuration, service, storage, and live device status (`status` / `--info`).
    Status(Option<PathBuf>),
    /// Probe live FritzBox `TR-064` & `AHA` credentials without daemon (`test`).
    Test(Option<PathBuf>),
    /// Emit sanitized Universal Diagnostics Schema v1.0 JSON to `stdout`.
    Diagnostics(Option<PathBuf>, DiagnosticsQuery),
    /// Open interactive configuration & admin editor (`config`).
    Config(Option<PathBuf>),
    /// Strictly validate TOML syntax, schema, security bounds, and symlinks.
    Validate(Option<PathBuf>),
    /// Export CowHome backup (`JSON`, `YAML`) or `config.toml` (`TOML`).
    Export {
        /// Serialization format (`json`, `yaml`, `toml`).
        format: ConfigFormat,
        /// Optional output file path (`--output <path>` / `-o <path>`).
        output: Option<PathBuf>,
        /// Allow overwriting an existing output file (`--overwrite`).
        overwrite: bool,
        /// Optional explicit source configuration file (`--file <path>`).
        config_file: Option<PathBuf>,
    },
    /// Validate and atomically import `JSON`, `YAML`, or `TOML` backup/configuration.
    Import {
        /// Input backup file path.
        source: PathBuf,
        /// Allow overwriting existing entries / target `config.toml` (`--overwrite`).
        overwrite: bool,
        /// Optional explicit destination configuration file (`--file <path>`).
        config_file: Option<PathBuf>,
    },
    /// System installation, update, uninstall, purge, requirements, or setup status.
    Setup(SetupAction),
    /// Render pre-formatted `clap` help text to `stdout` (`0`).
    Help(String),
    /// Print binary name and semantic version to `stdout` (`0`).
    Version,
}

// =============================================================================
/// Builds the root [`clap::Command`] with the canonical `journalctl` footer.
fn build_root_command() -> clap::Command {
    RootCli::command().after_help(format!("Logs: journalctl -t {SYSLOG_IDENTIFIER} -f"))
}

// =============================================================================
/// Formats a `clap` [`clap::builder::StyledStr`] honoring `--color`, `NO_COLOR`, and `stdout` TTY.
fn format_clap_styled(styled: &clap::builder::StyledStr, color: ColorChoice) -> String {
    if resolve_color_mode(true, std::io::stdout().is_terminal(), color) {
        styled.ansi().to_string()
    } else {
        styled.to_string()
    }
}

// =============================================================================
/// Parses command-line arguments (excluding `argv[0]`) into a [`ParsedCli`].
///
/// # Errors
/// Returns [`AppError::Usage`] (exit code `2`) on invalid flags, values, or subcommands.
pub fn parse_cli_args(args: &[String]) -> AppResult<ParsedCli> {
    let (_, pre_color) = peek_raw_flags(args);
    let argv = std::iter::once(NAME.to_owned()).chain(args.iter().cloned());
    let root = match build_root_command()
        .try_get_matches_from(argv)
        .and_then(|m| RootCli::from_arg_matches(&m))
    {
        Ok(parsed) => parsed,
        Err(err) => return map_clap_error(&err, pre_color),
    };
    let color = ColorChoice::from(root.color);
    let command = normalize_root_command(
        root.command,
        root.file_arg.file,
        root.interactive,
        root.info_flag,
    )?;
    Ok(ParsedCli {
        command,
        debug: root.debug,
        quiet: root.quiet,
        color,
    })
}

// =============================================================================
/// Maps `clap` `--help` / `--version` display signals to exit-`0` commands and errors to `Usage`.
///
/// # Errors
/// Returns [`AppError::Usage`] for all genuine CLI syntax or value errors.
fn map_clap_error(err: &clap::Error, color: ColorChoice) -> AppResult<ParsedCli> {
    let ok_cmd = |command| ParsedCli {
        command,
        debug: false,
        quiet: false,
        color,
    };
    match err.kind() {
        ErrorKind::DisplayHelp | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand => Ok(ok_cmd(
            CliCommand::Help(format_clap_styled(&err.render(), color)),
        )),
        ErrorKind::DisplayVersion => Ok(ok_cmd(CliCommand::Version)),
        _ => {
            let msg = err.to_string();
            let line = msg.lines().next().unwrap_or("Invalid CLI arguments");
            Err(AppError::Usage(
                line.trim_start_matches("error: ").to_owned(),
            ))
        }
    }
}

// =============================================================================
/// Normalizes parsed [`RootSubcommand`] variants into [`CliCommand`].
///
/// # Errors
/// Returns [`AppError::Usage`] on conflicting flags or disabled service commands.
fn normalize_root_command(
    sub: Option<RootSubcommand>,
    top_file: Option<PathBuf>,
    interactive: bool,
    info_flag: bool,
) -> AppResult<CliCommand> {
    if info_flag && sub.is_some() {
        return Err(AppError::Usage(
            "'--info' cannot be combined with another subcommand".into(),
        ));
    }
    let Some(cmd) = sub else {
        return Ok(if info_flag {
            CliCommand::Status(top_file)
        } else {
            CliCommand::InteractiveMenu(top_file)
        });
    };
    if interactive && !matches!(cmd, RootSubcommand::Setup(_)) {
        return Err(AppError::Usage(
            "'--interactive' cannot be combined with an explicit subcommand".into(),
        ));
    }
    convert_subcommand(cmd, top_file)
}

// =============================================================================
/// Rejects `--file` passed both before and after a subcommand.
///
/// # Errors
/// Returns [`AppError::Usage`] if both `top_file` and `sub_file` are `Some`.
fn merge_file(top_file: Option<PathBuf>, sub_file: Option<PathBuf>) -> AppResult<Option<PathBuf>> {
    match (top_file, sub_file) {
        (Some(_), Some(_)) => Err(AppError::Usage(
            "'--file' cannot be specified both before and after a subcommand".into(),
        )),
        (top, sub) => Ok(sub.or(top)),
    }
}

// =============================================================================
/// Converts a non-empty [`RootSubcommand`] into its [`CliCommand`] counterpart.
///
/// # Errors
/// Returns [`AppError::Usage`] on conflicting `--file` or disabled service commands.
fn convert_subcommand(cmd: RootSubcommand, top_file: Option<PathBuf>) -> AppResult<CliCommand> {
    match cmd {
        RootSubcommand::Status(fa) => Ok(CliCommand::Status(merge_file(top_file, fa.file)?)),
        RootSubcommand::Test(fa) => Ok(CliCommand::Test(merge_file(top_file, fa.file)?)),
        RootSubcommand::Config(fa) => Ok(CliCommand::Config(merge_file(top_file, fa.file)?)),
        RootSubcommand::Validate(fa) => Ok(CliCommand::Validate(merge_file(top_file, fa.file)?)),
        RootSubcommand::Diagnostics {
            file_arg,
            range,
            limit,
            device,
        } => Ok(CliCommand::Diagnostics(
            merge_file(top_file, file_arg.file)?,
            DiagnosticsQuery {
                range,
                limit: limit.map(usize::from),
                device,
            },
        )),
        RootSubcommand::Setup(s) if top_file.is_none() => Ok(CliCommand::Setup(s.into_action()?)),
        RootSubcommand::Version if top_file.is_none() => Ok(CliCommand::Version),
        RootSubcommand::Setup(_) | RootSubcommand::Version => Err(AppError::Usage(
            "'--file' cannot be combined with 'setup' or 'version'".into(),
        )),
        other @ (RootSubcommand::Export { .. } | RootSubcommand::Import { .. }) => {
            convert_backup_subcommand(other, top_file)
        }
        service_cmd => convert_service_subcommand(service_cmd, top_file),
    }
}

// =============================================================================
/// Maps `export` and `import` subcommands into [`CliCommand`].
///
/// # Errors
/// Returns [`AppError::Usage`] if `--file` was provided twice.
fn convert_backup_subcommand(
    cmd: RootSubcommand,
    top_file: Option<PathBuf>,
) -> AppResult<CliCommand> {
    match cmd {
        RootSubcommand::Export {
            format,
            output,
            overwrite,
            file_arg,
        } => Ok(CliCommand::Export {
            format,
            output,
            overwrite,
            config_file: merge_file(top_file, file_arg.file)?,
        }),
        RootSubcommand::Import {
            source,
            overwrite,
            file_arg,
        } => Ok(CliCommand::Import {
            source,
            overwrite,
            config_file: merge_file(top_file, file_arg.file)?,
        }),
        _ => Ok(CliCommand::InteractiveMenu(top_file)),
    }
}

// =============================================================================
/// Converts `daemon` / `start` / `stop` / `restart` / `reload`, guarding on [`CREATE_SERVICE`].
///
/// # Errors
/// Returns [`AppError::Usage`] when `CREATE_SERVICE` is `false` or `--file` conflicts.
fn convert_service_subcommand(
    cmd: RootSubcommand,
    top_file: Option<PathBuf>,
) -> AppResult<CliCommand> {
    if !CREATE_SERVICE {
        return Err(AppError::Usage(format!(
            "'{NAME}' is an on-demand CLI tool without a background systemd service"
        )));
    }
    if let RootSubcommand::Daemon(da) = cmd {
        return Ok(CliCommand::Daemon {
            config_file: merge_file(top_file, da.file_arg.file)?,
            host: da.host,
            port: da.port,
        });
    }
    if top_file.is_some() {
        return Err(AppError::Usage(
            "'--file' cannot be combined with service unit control commands".into(),
        ));
    }
    match cmd {
        RootSubcommand::Start => Ok(CliCommand::Start),
        RootSubcommand::Stop => Ok(CliCommand::Stop),
        RootSubcommand::Restart => Ok(CliCommand::Restart),
        RootSubcommand::Reload => Ok(CliCommand::Reload),
        _ => Ok(CliCommand::InteractiveMenu(None)),
    }
}

// =============================================================================
/// Writes general CLI usage documentation generated by `clap` to `stdout`.
pub fn print_help(color: ColorChoice) {
    let mut cmd = build_root_command();
    let rendered = format_clap_styled(&cmd.render_help(), color);
    write_stdout_line(rendered.trim_end());
}

//! `octoscode` subcommands: `update`, `doctor`, `config`, and thin passthrough
//! to sibling `octoloop` (`crates/octos-olp`) for `olp` / `olp-mcp-serve` /
//! `olp-runtime-watch` / `outer-duty`.
//!
//! The TUI's CLI is a hand-rolled `Cli::parse()` with no clap subcommands, and
//! the default no-subcommand invocation launches the TUI. [`dispatch`] inspects
//! `argv` for a leading subcommand positional *before* the normal launch path.

pub mod acp;
pub mod config;
pub mod doctor;
pub mod github;
pub mod headless;
pub mod install_method;
pub mod update;

use std::path::PathBuf;
use std::process::Command;

use clap::Parser;
use eyre::Result;

use acp::AcpCli;
use config::{ConfigArgs, ConfigCli};
use doctor::DoctorArgs;
use update::UpdateArgs;

/// Recognized subcommand names. Kept tiny so we never shadow a flag.
const SUBCOMMANDS: &[&str] = &[
    "acp",
    "update",
    "doctor",
    "config",
    "olp",
    "olp-mcp-serve",
    "olp-runtime-watch",
    "outer-duty",
];

/// Inspect `argv` (excluding the program name) for a leading subcommand. If the
/// first non-flag positional is a known subcommand, run it and return its exit
/// code; otherwise return `None` so the caller launches the TUI as before.
pub fn dispatch<I, S>(args: I) -> Result<Option<i32>>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let argv: Vec<String> = args.into_iter().map(Into::into).collect();
    match route(&argv) {
        Some(Route::Acp(args)) => Ok(Some(acp::run(args)?)),
        Some(Route::Update(args)) => Ok(Some(update::run(args)?.exit_code())),
        Some(Route::Doctor(args)) => Ok(Some(doctor::run(args)?)),
        Some(Route::Config(args)) => Ok(Some(config::run(args)?)),
        Some(Route::OctoloopPassthrough(passthrough_args)) => {
            Ok(Some(exec_octoloop(&passthrough_args)))
        }
        None => Ok(None),
    }
}

/// A routed (parsed) subcommand, ready to run.
#[derive(Debug)]
enum Route {
    Acp(AcpCli),
    Update(UpdateArgs),
    Doctor(DoctorArgs),
    Config(ConfigArgs),
    /// Thin exec passthrough to the extracted `octoloop` binary (`crates/octos-olp`)
    /// for `olp`, `olp-mcp-serve`, `olp-runtime-watch`, and `outer-duty`.
    OctoloopPassthrough(Vec<String>),
}

/// Resolve the sibling `octoloop` binary next to the current `octoscode`
/// executable, or an executable `octoloop` on `$PATH`. Returns `None` when no
/// external `octoloop` binary is installed so single-binary installs can use
/// the in-process `octos-olp` fallback cleanly.
fn find_octoloop_binary() -> Option<PathBuf> {
    let bin_name = if cfg!(windows) {
        "octoloop.exe"
    } else {
        "octoloop"
    };
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join(bin_name);
        if sibling.is_file() {
            return Some(sibling);
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(bin_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn run_octoloop_fallback(args: &[String]) -> i32 {
    #[cfg(feature = "olp-fallback")]
    {
        let argv: Vec<String> = std::iter::once("octoscode".to_string())
            .chain(args.iter().cloned())
            .collect();
        match octos_olp::cmd::dispatch(argv) {
            Ok(Some(code)) => code,
            Ok(None) => 2,
            Err(err) => {
                eprintln!("octoscode: {err}");
                1
            }
        }
    }
    #[cfg(not(feature = "olp-fallback"))]
    {
        let _ = args;
        eprintln!(
            "octoscode: `octoloop` binary not found on PATH or alongside octoscode (install crate `octos-olp` or build with `--features olp-fallback`)"
        );
        127
    }
}

fn exec_octoloop(args: &[String]) -> i32 {
    let Some(bin) = find_octoloop_binary() else {
        return run_octoloop_fallback(args);
    };
    let mut cmd = Command::new(&bin);
    cmd.args(args);
    if std::env::var_os("OCTOSCODE_BIN").is_none()
        && let Ok(exe) = std::env::current_exe()
    {
        cmd.env("OCTOSCODE_BIN", exe);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = cmd.exec();
        eprintln!(
            "octoscode: failed to exec `{}` (from crate `octos-olp`): {err}",
            bin.display()
        );
        127
    }
    #[cfg(not(unix))]
    {
        match cmd.status() {
            Ok(status) => status.code().unwrap_or(1),
            Err(err) => {
                eprintln!(
                    "octoscode: failed to launch `{}` (from crate `octos-olp`): {err}",
                    bin.display()
                );
                127
            }
        }
    }
}

fn route(argv: &[String]) -> Option<Route> {
    let first = argv.get(1)?;
    if !SUBCOMMANDS.contains(&first.as_str()) {
        return None;
    }
    let prog = format!("octoscode {first}");
    let sub_argv: Vec<String> = std::iter::once(prog)
        .chain(argv.iter().skip(2).cloned())
        .collect();
    match first.as_str() {
        "acp" => Some(Route::Acp(AcpCli::parse_from(&sub_argv))),
        "update" => Some(Route::Update(UpdateCli::parse_from(&sub_argv).into_args())),
        "doctor" => Some(Route::Doctor(DoctorCli::parse_from(&sub_argv).into_args())),
        "config" => Some(Route::Config(ConfigCli::parse_from(&sub_argv).into_args())),
        "olp" | "olp-mcp-serve" | "olp-runtime-watch" | "outer-duty" => {
            Some(Route::OctoloopPassthrough(argv[1..].to_vec()))
        }
        _ => unreachable!("guarded by SUBCOMMANDS"),
    }
}

/// `octoscode update` flags.
#[derive(Debug, Parser)]
#[command(
    name = "octoscode update",
    about = "Update octoscode in place (cargo-dist installs) or print the right upgrade command"
)]
struct UpdateCli {
    /// Only report whether an update is available (exit 10 if newer).
    #[arg(long)]
    check: bool,
    /// Update to a specific version (e.g. 0.1.2).
    #[arg(long, value_name = "X.Y.Z", conflicts_with = "tag")]
    version: Option<String>,
    /// Update to a specific GitHub release tag (e.g. v0.1.2).
    #[arg(long, value_name = "TAG", conflicts_with = "version")]
    tag: Option<String>,
    /// Allow updating to a prerelease (alpha/beta/rc).
    #[arg(long)]
    prerelease: bool,
    /// Re-install even if already current.
    #[arg(long)]
    force: bool,
    /// Skip the interactive confirmation.
    #[arg(long, short = 'y')]
    yes: bool,
    /// Emit machine-readable JSON.
    #[arg(long)]
    json: bool,
}

impl UpdateCli {
    fn into_args(self) -> UpdateArgs {
        UpdateArgs {
            check: self.check,
            version: self.version,
            tag: self.tag,
            prerelease: self.prerelease,
            force: self.force,
            yes: self.yes,
            json: self.json,
        }
    }
}

/// `octoscode doctor` flags.
#[derive(Debug, Parser)]
#[command(
    name = "octoscode doctor",
    about = "Diagnose octoscode, its octos backend, terminal, and config"
)]
struct DoctorCli {
    /// Emit machine-readable JSON (support bundle).
    #[arg(long)]
    json: bool,
    /// Add resolved paths/versions to each line.
    #[arg(long, short = 'v')]
    verbose: bool,
    /// Treat warnings as failures (affects the exit code).
    #[arg(long)]
    strict: bool,
    /// stdio child command to probe (e.g. `octos serve --stdio`).
    #[arg(long = "stdio-command", value_name = "CMD")]
    stdio_command: Option<String>,
    /// WS endpoint to record for the connectivity check.
    #[arg(long = "endpoint", value_name = "WS_URL")]
    endpoint: Option<String>,
    /// Bearer token for UI Protocol authentication. Falls back to OCTOS_AUTH_TOKEN.
    #[arg(long = "auth-token", value_name = "TOKEN")]
    auth_token: Option<String>,
    /// Override the server data directory to check locally.
    #[arg(long = "data-dir", value_name = "DIR")]
    data_dir: Option<std::path::PathBuf>,
}

impl DoctorCli {
    fn into_args(self) -> DoctorArgs {
        DoctorArgs {
            json: self.json,
            verbose: self.verbose,
            strict: self.strict,
            stdio_command: self.stdio_command,
            endpoint: self.endpoint,
            auth_token: self.auth_token,
            data_dir: self.data_dir,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn route_returns_none_for_no_subcommand() {
        assert!(route(&argv(&["octoscode"])).is_none());
        assert!(route(&argv(&["octoscode", "--lang", "zh"])).is_none());
        assert!(route(&argv(&["octoscode", "chat"])).is_none());
    }

    #[test]
    fn route_passthroughs_octoloop_subcommands() {
        for sub in ["olp", "olp-mcp-serve", "olp-runtime-watch", "outer-duty"] {
            match route(&argv(&["octoscode", sub, "--help"])) {
                Some(Route::OctoloopPassthrough(args)) => {
                    assert_eq!(args, vec![sub.to_string(), "--help".to_string()]);
                }
                other => panic!("expected OctoloopPassthrough for {sub}, got {other:?}"),
            }
        }
    }

    #[test]
    fn route_recognizes_update_with_flags() {
        let routed = route(&argv(&["octoscode", "update", "--check", "--json"]));
        match routed {
            Some(Route::Update(args)) => {
                assert!(args.check);
                assert!(args.json);
            }
            other => panic!("expected Route::Update, got {other:?}"),
        }
    }

    #[test]
    fn route_recognizes_doctor_with_flags() {
        let routed = route(&argv(&["octoscode", "doctor", "--strict", "--verbose"]));
        match routed {
            Some(Route::Doctor(args)) => {
                assert!(args.strict);
                assert!(args.verbose);
            }
            other => panic!("expected Route::Doctor, got {other:?}"),
        }
    }

    #[test]
    fn doctor_data_dir_and_stdio_flags_parse() {
        let args = DoctorCli::parse_from([
            "octoscode doctor",
            "--stdio-command",
            "octos serve --stdio",
            "--data-dir",
            "/tmp/x",
        ])
        .into_args();
        assert_eq!(args.stdio_command.as_deref(), Some("octos serve --stdio"));
        assert_eq!(
            args.data_dir.as_deref(),
            Some(std::path::Path::new("/tmp/x"))
        );
    }

    #[test]
    fn route_recognizes_config_and_defaults_to_show() {
        match route(&argv(&["octoscode", "config"])) {
            Some(Route::Config(args)) => {
                assert!(matches!(args.action, config::ConfigAction::Show));
            }
            other => panic!("expected Route::Config, got {other:?}"),
        }
        match route(&argv(&["octoscode", "config", "path"])) {
            Some(Route::Config(args)) => assert!(matches!(args.action, config::ConfigAction::Path)),
            other => panic!("expected Route::Config(Path), got {other:?}"),
        }
        match route(&argv(&[
            "octoscode",
            "config",
            "show",
            "--config",
            "/tmp/c.json",
        ])) {
            Some(Route::Config(args)) => {
                assert!(matches!(args.action, config::ConfigAction::Show));
                assert_eq!(
                    args.config.as_deref(),
                    Some(std::path::Path::new("/tmp/c.json"))
                );
            }
            other => panic!("expected Route::Config(Show), got {other:?}"),
        }
    }

    #[test]
    fn update_version_and_tag_conflict() {
        let err = UpdateCli::try_parse_from([
            "octoscode update",
            "--version",
            "0.1.2",
            "--tag",
            "v0.1.2",
        ]);
        assert!(err.is_err(), "version and tag must conflict");
    }
}

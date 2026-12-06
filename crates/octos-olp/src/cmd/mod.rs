//! `octoloop` subcommand dispatcher (`olp`, `olp-mcp-serve`,
//! `olp-runtime-watch`, `outer-duty`).

pub mod olp;
pub mod olp_mcp;
pub mod olp_runtime_watch;
#[cfg(unix)]
pub mod olp_runtime_watch_ledger;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod outer_duty;

use clap::Parser;
use eyre::Result;

use olp_runtime_watch::{OlpRuntimeWatchArgs, OlpRuntimeWatchCli};

const SUBCOMMANDS: &[&str] = &["olp", "olp-mcp-serve", "olp-runtime-watch", "outer-duty"];

#[derive(Debug)]
enum Route {
    Olp(Vec<String>),
    OlpMcpServe,
    OlpRuntimeWatch(OlpRuntimeWatchArgs),
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    OuterDuty(OuterDutyArgs),
    UsageError,
}

#[derive(Debug)]
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub struct OuterDutyArgs {
    pub action: String,
    pub project: String,
    pub signature: String,
    pub duties: String,
    pub command: Vec<String>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn parse_outer_duty_args(rest: &[String]) -> Result<OuterDutyArgs, String> {
    let mut action = String::new();
    let mut project = String::new();
    let mut signature = String::new();
    let mut duties = String::new();
    let mut command = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        let token = rest[i].as_str();
        match token {
            "hold" | "check" | "lease" if action.is_empty() => action = token.to_string(),
            "--" => {
                command = rest[i + 1..].to_vec();
                break;
            }
            _ if token.starts_with("--") => {
                let value = rest
                    .get(i + 1)
                    .ok_or_else(|| format!("outer-duty: {token} requires a value"))?;
                match token {
                    "--project" if project.is_empty() => project = value.clone(),
                    "--signature" if signature.is_empty() => signature = value.clone(),
                    "--duties" if duties.is_empty() => duties = value.clone(),
                    other => return Err(format!("outer-duty: unknown flag {other}")),
                }
                i += 1;
            }
            other => {
                return Err(format!(
                    "outer-duty: unexpected argument {other:?} (expected hold|check|lease)"
                ));
            }
        }
        i += 1;
    }
    if action.is_empty() {
        return Err("outer-duty: action required (hold|check|lease)".into());
    }
    if project.is_empty() {
        return Err("outer-duty: --project is required".into());
    }
    if action == "hold" && command.is_empty() {
        return Err("outer-duty hold: a child command after `--` is required".into());
    }
    Ok(OuterDutyArgs {
        action,
        project,
        signature,
        duties,
        command,
    })
}

fn route(argv: &[String]) -> Option<Route> {
    let first = argv.get(1)?;
    if !SUBCOMMANDS.contains(&first.as_str()) {
        return None;
    }
    let prog = format!("octoloop {first}");
    let sub_argv: Vec<String> = std::iter::once(prog)
        .chain(argv.iter().skip(2).cloned())
        .collect();
    match first.as_str() {
        "olp" => Some(Route::Olp(argv.iter().skip(2).cloned().collect())),
        "olp-mcp-serve" => Some(Route::OlpMcpServe),
        "olp-runtime-watch" => match OlpRuntimeWatchCli::parse_from(&sub_argv).into_args() {
            Ok(args) => Some(Route::OlpRuntimeWatch(args)),
            Err(report) => {
                eprintln!("{report}");
                Some(Route::UsageError)
            }
        },
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        "outer-duty" => match parse_outer_duty_args(&sub_argv[1..]) {
            Ok(args) => Some(Route::OuterDuty(args)),
            Err(message) => {
                eprintln!("{message}");
                Some(Route::UsageError)
            }
        },
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        "outer-duty" => {
            eprintln!(
                "outer-duty: unsupported on this platform (Linux and macOS only; see OUTER_LOOP_PROTOCOL R7)"
            );
            Some(Route::UsageError)
        }
        _ => unreachable!("guarded by SUBCOMMANDS"),
    }
}

pub fn dispatch<I, S>(args: I) -> Result<Option<i32>>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let argv: Vec<String> = args.into_iter().map(Into::into).collect();
    match route(&argv) {
        Some(Route::Olp(rest)) => Ok(Some(olp::run(&rest))),
        Some(Route::OlpMcpServe) => Ok(Some(olp_mcp::run())),
        Some(Route::OlpRuntimeWatch(args)) => Ok(Some(olp_runtime_watch::run(args)?)),
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        Some(Route::OuterDuty(args)) => Ok(Some(outer_duty::run(args))),
        Some(Route::UsageError) => Ok(Some(2)),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn route_outer_duty_golden() {
        let argv = |a: &[&str]| -> Vec<String> {
            std::iter::once("octoloop".to_string())
                .chain(a.iter().map(|s| s.to_string()))
                .collect()
        };
        let args = parse_outer_duty_args(&["check".into(), "--project".into(), "/tmp".into()][..])
            .expect("valid check parses");
        assert_eq!(args.action, "check");
        assert_eq!(args.project, "/tmp");
        assert!(args.command.is_empty());
        let args = parse_outer_duty_args(
            &[
                "hold".into(),
                "--project".into(),
                "/tmp".into(),
                "--signature".into(),
                "s".into(),
                "--duties".into(),
                "d".into(),
                "--".into(),
                "agent".into(),
                "--flag".into(),
            ][..],
        )
        .expect("valid hold parses");
        assert_eq!(args.action, "hold");
        assert_eq!(args.signature, "s");
        assert_eq!(args.duties, "d");
        assert_eq!(args.command, vec!["agent", "--flag"]);

        assert!(
            parse_outer_duty_args(
                &[
                    "check".into(),
                    "--project".into(),
                    "/tmp".into(),
                    "--wat".into(),
                    "x".into()
                ][..]
            )
            .is_err()
        );
        assert!(
            parse_outer_duty_args(&["fly".into(), "--project".into(), "/tmp".into()][..]).is_err()
        );
        assert!(parse_outer_duty_args(&["check".into()][..]).is_err());
        assert!(
            parse_outer_duty_args(&["hold".into(), "--project".into(), "/tmp".into()][..]).is_err()
        );
        assert!(parse_outer_duty_args(&["check".into(), "--project".into()][..]).is_err());

        assert!(matches!(
            route(&argv(&["outer-duty", "check", "--project", "/tmp"])),
            Some(Route::OuterDuty(_))
        ));
        assert!(matches!(
            route(&argv(&[
                "outer-duty",
                "check",
                "--project",
                "/tmp",
                "--wat",
                "x"
            ])),
            Some(Route::UsageError)
        ));
    }
}

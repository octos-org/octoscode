//! Antigravity-grade workflow shortcuts (`/plan`, `/grill-me`, `/boost`,
//! `/goal operator`, and `/schedule` wiring `cron/*` + `monitor/*` zero-token
//! watchers).

use octos_core::SessionKey;
use octos_ui_protocol::autonomy_rpc::{
    AutonomyListParams, GoalOperatorTransitionParams, MonitorCreateParams, MonitorIdParams,
};
use octos_ui_protocol::ui_protocol::{
    CronCreateMode, CronCreateParams, CronCreateSchedule, CronDeleteParams, CronListParams,
    CronRunNowParams, CronToggleParams, TurnId,
};

use crate::model::AppUiCommand;

/// Structured prompt template for `/plan <task>`.
pub fn build_plan_prompt(task: &str) -> String {
    format!(
        "Create a clear, step-by-step implementation plan for the following request. \
         Inspect the codebase read-only first, identify risks, edge cases, exact files \
         to modify, and verification commands. Do NOT modify files until the plan is approved.\n\n\
         Request: {}",
        task.trim()
    )
}

/// Structured interactive design interview prompt for `/grill-me [topic]`.
pub fn build_grill_me_prompt(topic: &str) -> String {
    let focus = topic.trim();
    if focus.is_empty() {
        "Interview me thoroughly about my current task before proposing code. \
         Ask concise, high-leverage design questions one batch at a time covering \
         requirements, edge cases, constraints, tradeoffs, and verification criteria."
            .to_string()
    } else {
        format!(
            "Interview me thoroughly about the following topic before writing code. \
             Ask concise, high-leverage design questions covering requirements, \
             edge cases, architecture tradeoffs, and verification criteria.\n\n\
             Topic: {focus}"
        )
    }
}

/// Structured deep-reasoning & verification prompt for `/boost [task]`.
pub fn build_boost_prompt(task: &str) -> String {
    let focus = task.trim();
    if focus.is_empty() {
        "Enter deep analysis and verification mode: review the current problem from \
         multiple perspectives (correctness, security, concurrency, performance, and \
         maintainability), explicitly challenge assumptions, and verify every claim \
         with targeted tests."
            .to_string()
    } else {
        format!(
            "Analyze and solve the following task with deep engineering rigor:\n\
             1. Examine architecture, invariants, edge cases, security, and failure modes.\n\
             2. Compare at least two approaches and choose the cleanest design.\n\
             3. Implement cleanly with focused diffs and add thorough regression tests.\n\
             4. Verify formatting, lints, and full test coverage before finishing.\n\n\
             Task: {focus}"
        )
    }
}

/// Validate a standard 5-field cron expression (`min hour dom mon dow`).
pub fn validate_cron_expression(expr: &str) -> Result<String, String> {
    let trimmed = expr.trim();
    let fields: Vec<&str> = trimmed.split_whitespace().collect();
    if fields.len() != 5 {
        return Err(format!(
            "cron expression must have 5 whitespace-separated fields (got {}): `{trimmed}`",
            fields.len()
        ));
    }
    for field in &fields {
        if !field
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '*' | '/' | '-' | ',' | '?'))
        {
            return Err(format!("invalid characters in cron field `{field}`"));
        }
    }
    Ok(fields.join(" "))
}

/// Parsed `/schedule` command actions mapping directly onto OUP `cron/*` & `monitor/*`.
#[derive(Debug, Clone, PartialEq)]
pub enum ScheduleAction {
    ListCrons,
    CreateCron {
        schedule: CronCreateSchedule,
        message: String,
    },
    ToggleCron {
        job_id: String,
        enabled: bool,
    },
    DeleteCron {
        job_id: String,
    },
    RunCronNow {
        job_id: String,
    },
    ListMonitors,
    CreateMonitor {
        name: String,
        argv: Vec<String>,
        interval_seconds: Option<u64>,
        filter_regex: Option<String>,
    },
    PauseMonitor {
        monitor_id: String,
    },
    ResumeMonitor {
        monitor_id: String,
    },
    DeleteMonitor {
        monitor_id: String,
    },
}

/// Parse `/schedule` arguments into a typed [`ScheduleAction`].
///
/// Supported syntax:
/// - `/schedule` or `/schedule list`
/// - `/schedule cron "<5-field expr>" <prompt>`
/// - `/schedule every <seconds> <prompt>`
/// - `/schedule run <job_id>`
/// - `/schedule toggle <job_id> <on|off>`
/// - `/schedule delete <job_id>`
/// - `/schedule monitors`
/// - `/schedule watch <name> [--every <secs>] [--filter <regex>] -- <argv...>`
/// - `/schedule watch pause|resume|delete <monitor_id>`
pub fn parse_schedule_args(raw: &str) -> Result<ScheduleAction, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("list") {
        return Ok(ScheduleAction::ListCrons);
    }

    let tokens = crate::profiles::command_tokens(trimmed);
    let Some((head, rest)) = tokens.split_first() else {
        return Ok(ScheduleAction::ListCrons);
    };

    match head.to_ascii_lowercase().as_str() {
        "list" => Ok(ScheduleAction::ListCrons),
        "cron" => {
            if rest.len() < 2 {
                return Err("Usage: /schedule cron \"*/5 * * * *\" <prompt>".into());
            }
            let expr = validate_cron_expression(&rest[0])?;
            let message = rest[1..].join(" ");
            if message.trim().is_empty() {
                return Err("cron prompt cannot be empty".into());
            }
            Ok(ScheduleAction::CreateCron {
                schedule: CronCreateSchedule::Cron { expr },
                message,
            })
        }
        "every" => {
            if rest.len() < 2 {
                return Err("Usage: /schedule every <seconds> <prompt>".into());
            }
            let secs: i64 = rest[0]
                .trim_end_matches('s')
                .parse()
                .map_err(|_| format!("invalid interval seconds `{}`", rest[0]))?;
            if secs <= 0 {
                return Err("interval seconds must be greater than zero".into());
            }
            let message = rest[1..].join(" ");
            if message.trim().is_empty() {
                return Err("schedule prompt cannot be empty".into());
            }
            Ok(ScheduleAction::CreateCron {
                schedule: CronCreateSchedule::Every {
                    every_ms: secs.saturating_mul(1000),
                },
                message,
            })
        }
        "run" => {
            let job_id = rest
                .first()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "Usage: /schedule run <job_id>".to_string())?;
            Ok(ScheduleAction::RunCronNow {
                job_id: job_id.clone(),
            })
        }
        "toggle" => {
            if rest.len() < 2 {
                return Err("Usage: /schedule toggle <job_id> <on|off>".into());
            }
            let enabled = match rest[1].to_ascii_lowercase().as_str() {
                "on" | "true" | "enable" | "enabled" => true,
                "off" | "false" | "disable" | "disabled" => false,
                other => {
                    return Err(format!(
                        "expected `on` or `off` for toggle state, got `{other}`"
                    ));
                }
            };
            Ok(ScheduleAction::ToggleCron {
                job_id: rest[0].clone(),
                enabled,
            })
        }
        "delete" | "rm" => {
            let job_id = rest
                .first()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "Usage: /schedule delete <job_id>".to_string())?;
            Ok(ScheduleAction::DeleteCron {
                job_id: job_id.clone(),
            })
        }
        "monitors" => Ok(ScheduleAction::ListMonitors),
        "watch" | "monitor" => parse_watch_subcommand(rest),
        other => Err(format!(
            "Unknown /schedule subcommand `{other}`. Try: list | cron | every | run | toggle | delete | monitors | watch"
        )),
    }
}

fn parse_watch_subcommand(rest: &[String]) -> Result<ScheduleAction, String> {
    let Some((first, tail)) = rest.split_first() else {
        return Ok(ScheduleAction::ListMonitors);
    };
    match first.to_ascii_lowercase().as_str() {
        "list" => return Ok(ScheduleAction::ListMonitors),
        "pause" => {
            let id = tail
                .first()
                .ok_or_else(|| "Usage: /schedule watch pause <monitor_id>".to_string())?;
            return Ok(ScheduleAction::PauseMonitor {
                monitor_id: id.clone(),
            });
        }
        "resume" => {
            let id = tail
                .first()
                .ok_or_else(|| "Usage: /schedule watch resume <monitor_id>".to_string())?;
            return Ok(ScheduleAction::ResumeMonitor {
                monitor_id: id.clone(),
            });
        }
        "delete" | "rm" => {
            let id = tail
                .first()
                .ok_or_else(|| "Usage: /schedule watch delete <monitor_id>".to_string())?;
            return Ok(ScheduleAction::DeleteMonitor {
                monitor_id: id.clone(),
            });
        }
        _ => {}
    }

    let name = first.clone();
    let mut interval_seconds: Option<u64> = None;
    let mut filter_regex: Option<String> = None;
    let mut idx = 0usize;
    let mut argv = Vec::new();
    while idx < tail.len() {
        match tail[idx].as_str() {
            "--" => {
                argv.extend_from_slice(&tail[idx + 1..]);
                break;
            }
            "--every" => {
                let Some(val) = tail.get(idx + 1) else {
                    return Err("--every requires a value in seconds".into());
                };
                let secs: u64 = val
                    .trim_end_matches('s')
                    .parse()
                    .map_err(|_| format!("invalid --every seconds `{val}`"))?;
                interval_seconds = Some(secs.max(1));
                idx += 2;
            }
            "--filter" => {
                let Some(val) = tail.get(idx + 1) else {
                    return Err("--filter requires a regex pattern".into());
                };
                filter_regex = Some(val.clone());
                idx += 2;
            }
            _ => {
                argv.extend_from_slice(&tail[idx..]);
                break;
            }
        }
    }
    if argv.is_empty() {
        return Err(
            "Usage: /schedule watch <name> [--every <secs>] [--filter <regex>] -- <command args...>"
                .into(),
        );
    }
    Ok(ScheduleAction::CreateMonitor {
        name,
        argv,
        interval_seconds,
        filter_regex,
    })
}

/// Convert a [`ScheduleAction`] into the concrete OUP [`AppUiCommand`].
pub fn schedule_action_to_command(
    action: ScheduleAction,
    session_id: SessionKey,
    profile_id: Option<String>,
) -> AppUiCommand {
    match action {
        ScheduleAction::ListCrons => AppUiCommand::CronList(CronListParams {
            session_id: Some(session_id),
        }),
        ScheduleAction::CreateCron { schedule, message } => {
            AppUiCommand::CronCreate(CronCreateParams {
                session_id,
                schedule,
                message,
                deliver: false,
                channel: None,
                chat_id: None,
                mode: CronCreateMode::Agent,
                timezone: None,
                starts_at_ms: None,
                ends_at_ms: None,
            })
        }
        ScheduleAction::ToggleCron { job_id, enabled } => {
            AppUiCommand::CronToggle(CronToggleParams {
                job_id,
                enabled,
                session_id: Some(session_id),
            })
        }
        ScheduleAction::DeleteCron { job_id } => {
            AppUiCommand::CronDelete(CronDeleteParams { session_id, job_id })
        }
        ScheduleAction::RunCronNow { job_id } => AppUiCommand::CronRunNow(CronRunNowParams {
            session_id,
            job_id,
            request_id: TurnId::new().0.to_string(),
        }),
        ScheduleAction::ListMonitors => AppUiCommand::MonitorList(AutonomyListParams {
            session_id: Some(session_id),
            profile_id,
        }),
        ScheduleAction::CreateMonitor {
            name,
            argv,
            interval_seconds,
            filter_regex,
        } => AppUiCommand::MonitorCreate(MonitorCreateParams {
            session_id,
            profile_id,
            name,
            argv,
            filter_regex,
            mode: Some("poll".into()),
            interval_seconds,
            batch_ms: None,
            timeout_secs: None,
            persistent: Some(true),
            max_events_per_hour: None,
            goal_id: None,
        }),
        ScheduleAction::PauseMonitor { monitor_id } => {
            AppUiCommand::MonitorPause(MonitorIdParams {
                monitor_id,
                session_id: Some(session_id),
                profile_id,
            })
        }
        ScheduleAction::ResumeMonitor { monitor_id } => {
            AppUiCommand::MonitorResume(MonitorIdParams {
                monitor_id,
                session_id: Some(session_id),
                profile_id,
            })
        }
        ScheduleAction::DeleteMonitor { monitor_id } => {
            AppUiCommand::MonitorDelete(MonitorIdParams {
                monitor_id,
                session_id: Some(session_id),
                profile_id,
            })
        }
    }
}

/// Validate a `session/goal/operator_transition` action against the pinned
/// `octos` backend's accepted operator vocabulary (`reopen` | `archive`).
pub fn validate_goal_operator_action(action: &str) -> Result<&'static str, String> {
    match action.trim().to_ascii_lowercase().as_str() {
        "reopen" => Ok("reopen"),
        "archive" => Ok("archive"),
        other => Err(format!(
            "unsupported operator transition `{other}`: backend accepts `reopen` or `archive` \
             (use `/goal pause`, `/goal resume`, or `/goal stop` for active goal lifecycle)"
        )),
    }
}

/// Build a typed `session/goal/operator_transition` command.
pub fn build_goal_operator_transition(
    session_id: SessionKey,
    profile_id: Option<String>,
    goal_id: String,
    action: &str,
    reason: &str,
) -> AppUiCommand {
    AppUiCommand::GoalOperatorTransition(GoalOperatorTransitionParams {
        session_id,
        goal_id,
        action: action.to_string(),
        reason: if reason.trim().is_empty() {
            format!("operator requested {action}")
        } else {
            reason.trim().to_string()
        },
        profile_id,
    })
}

/// Parse sharded tasks from `/swarm <task1> | <task2> | ...`.
pub fn parse_swarm_shards(args: &str) -> Vec<String> {
    args.split('|')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cron_expression_validation_and_schedule_parser() {
        assert_eq!(
            validate_cron_expression("*/5 * * * *").unwrap(),
            "*/5 * * * *"
        );
        assert!(validate_cron_expression("*/5 * *").is_err());
        assert!(validate_cron_expression("0 0 * * ;rm").is_err());

        let act = parse_schedule_args("cron \"*/15 * * * *\" check build health").unwrap();
        assert!(matches!(
            act,
            ScheduleAction::CreateCron {
                schedule: CronCreateSchedule::Cron { ref expr },
                ref message
            } if expr == "*/15 * * * *" && message == "check build health"
        ));

        let watch =
            parse_schedule_args("watch ci-log --every 30 --filter ERROR -- tail -n 20 build.log")
                .unwrap();
        assert!(matches!(
            watch,
            ScheduleAction::CreateMonitor {
                ref name,
                ref argv,
                interval_seconds: Some(30),
                filter_regex: Some(ref f),
            } if name == "ci-log" && argv == &["tail", "-n", "20", "build.log"] && f == "ERROR"
        ));

        assert_eq!(
            parse_schedule_args("watch pause mon-1").unwrap(),
            ScheduleAction::PauseMonitor {
                monitor_id: "mon-1".into()
            }
        );
        assert_eq!(
            parse_schedule_args("toggle job-7 off").unwrap(),
            ScheduleAction::ToggleCron {
                job_id: "job-7".into(),
                enabled: false
            }
        );
        assert_eq!(
            parse_schedule_args("run job-7").unwrap(),
            ScheduleAction::RunCronNow {
                job_id: "job-7".into()
            }
        );
    }

    #[test]
    fn workflow_templates_and_swarm_shard_parsing() {
        assert!(build_plan_prompt("refactor parser").contains("refactor parser"));
        assert!(build_grill_me_prompt("auth flow").contains("auth flow"));
        assert!(build_boost_prompt("cache race").contains("cache race"));
        assert_eq!(
            parse_swarm_shards("audit auth | fix tests | update docs"),
            vec!["audit auth", "fix tests", "update docs"]
        );
    }
}

//! Non-interactive headless CLI runner (`octoscode -p <PROMPT>` / piped stdin).
//!
//! Drives any [`AppUiBackend`] through bootstrap → `turn/start` → streaming
//! event loop until turn completion/failure, emitting `text`, `json`, or
//! streaming `ndjson` output to stdout with a scripting-ready exit code (`0` on
//! completion, `1` on error or timeout).

use std::io::{IsTerminal, Read, Write};
use std::time::{Duration, Instant};

use clap::ValueEnum;
use eyre::{Result, eyre};
use octos_core::SessionKey;
use octos_ui_protocol::app_ui::AppUiEvent;
use octos_ui_protocol::ui_protocol::{InputItem, TurnId, TurnStartParams, UiNotification};
use serde::Deserialize;

use crate::cli::Cli;
use crate::client_event::ClientEvent;
use crate::model::AppUiCommand;
use crate::transport::AppUiBackend;

/// Output serialization format for headless `-p` / `--print` runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OutputFormat {
    /// Stream assistant response text directly to stdout.
    #[default]
    Text,
    /// Emit a single structured JSON summary document upon turn completion.
    Json,
    /// Stream one JSON event per line (NDJSON) as deltas, tools, and completion arrive.
    Ndjson,
}

/// Summary produced by a headless run (also serialized for `--output-format json`).
#[derive(Debug, Clone, serde::Serialize)]
pub struct HeadlessSummary {
    pub session_id: String,
    pub status: String,
    pub output: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub elapsed_ms: u64,
}

/// Combine an optional `-p/--print` prompt with piped stdin (when stdin is not a TTY).
pub fn resolve_headless_prompt(explicit: Option<&str>) -> Result<String> {
    let piped = if !std::io::stdin().is_terminal() {
        let mut buf = String::new();
        std::io::stdin().read_to_string(&mut buf)?;
        let trimmed = buf.trim().to_string();
        (!trimmed.is_empty()).then_some(trimmed)
    } else {
        None
    };

    match (explicit.map(str::trim).filter(|s| !s.is_empty()), piped) {
        (Some(p), Some(stdin_text)) => Ok(format!("{p}\n\n{stdin_text}")),
        (Some(p), None) => Ok(p.to_string()),
        (None, Some(stdin_text)) => Ok(stdin_text),
        (None, None) => Err(eyre!(
            "headless mode requires a prompt via `-p <PROMPT>` or piped stdin"
        )),
    }
}

/// Execute a headless prompt run using the configured backend from [`Cli`].
pub fn run(cli: Cli) -> Result<i32> {
    let prompt = resolve_headless_prompt(cli.print_prompt.as_deref().or(cli.prompt.as_deref()))?;
    let mut backend = crate::transport::build_backend(&cli);
    let mut stdout = std::io::stdout();
    let timeout = Duration::from_secs(600);
    run_with_backend(
        backend.as_mut(),
        &prompt,
        cli.output_format,
        cli.model.as_deref(),
        timeout,
        &mut stdout,
    )
}

fn start_turn_command(session_id: SessionKey, prompt: &str) -> AppUiCommand {
    AppUiCommand::SubmitPrompt(TurnStartParams {
        origin: None,
        tool_context: None,
        session_id,
        turn_id: TurnId::new(),
        input: vec![InputItem::Text {
            text: prompt.to_string(),
        }],
        media: Vec::new(),
        topic: None,
        rewrite_for: None,
        reasoning_effort: None,
        live_video: false,
    })
}

/// Testable core headless loop writing to any `Write` sink.
pub fn run_with_backend<W: Write>(
    backend: &mut dyn AppUiBackend,
    prompt: &str,
    format: OutputFormat,
    requested_model: Option<&str>,
    timeout: Duration,
    out: &mut W,
) -> Result<i32> {
    let started = Instant::now();
    let snapshot = backend.bootstrap()?;

    let mut session_id: Option<SessionKey> = snapshot.sessions.first().map(|s| s.id.clone());
    let mut turn_dispatched = false;
    let mut output = String::new();
    let active_model = requested_model.map(str::to_owned);
    let mut final_error: Option<String> = None;
    let mut completed = false;

    if let Some(sid) = session_id.clone() {
        if format == OutputFormat::Ndjson {
            let line = serde_json::json!({
                "type": "session",
                "session_id": sid.to_string(),
            });
            writeln!(out, "{line}")?;
            out.flush()?;
        }
        backend.send(start_turn_command(sid, prompt))?;
        turn_dispatched = true;
    }

    while started.elapsed() < timeout {
        let mut saw_any = false;
        while let Some(client_event) = backend.next_event()? {
            saw_any = true;
            match client_event {
                ClientEvent::RpcError(err) => {
                    final_error = Some(err.message);
                    completed = true;
                }
                ClientEvent::App(event) => match *event {
                    AppUiEvent::Snapshot(snap) => {
                        if session_id.is_none()
                            && let Some(first) = snap.sessions.first()
                        {
                            session_id = Some(first.id.clone());
                        }
                        if !turn_dispatched && let Some(sid) = session_id.clone() {
                            if format == OutputFormat::Ndjson {
                                let line = serde_json::json!({
                                    "type": "session",
                                    "session_id": sid.to_string(),
                                });
                                writeln!(out, "{line}")?;
                                out.flush()?;
                            }
                            backend.send(start_turn_command(sid, prompt))?;
                            turn_dispatched = true;
                        }
                    }
                    AppUiEvent::Protocol(notif) => match notif {
                        UiNotification::MessageDelta(delta) => {
                            if !delta.text.is_empty() {
                                output.push_str(&delta.text);
                                match format {
                                    OutputFormat::Text => {
                                        write!(out, "{}", delta.text)?;
                                        out.flush()?;
                                    }
                                    OutputFormat::Ndjson => {
                                        let line = serde_json::json!({
                                            "type": "delta",
                                            "text": delta.text,
                                        });
                                        writeln!(out, "{line}")?;
                                        out.flush()?;
                                    }
                                    OutputFormat::Json => {}
                                }
                            }
                        }
                        UiNotification::TurnCompleted(_) => {
                            completed = true;
                        }
                        UiNotification::TurnError(failed) => {
                            final_error = Some(failed.message);
                            completed = true;
                        }
                        UiNotification::ToolStarted(tool) if format == OutputFormat::Ndjson => {
                            let line = serde_json::json!({
                                "type": "tool_start",
                                "name": tool.tool_name,
                            });
                            writeln!(out, "{line}")?;
                            out.flush()?;
                        }
                        UiNotification::ToolCompleted(tool) if format == OutputFormat::Ndjson => {
                            let line = serde_json::json!({
                                "type": "tool_finish",
                                "name": tool.tool_name,
                                "ok": tool.success.unwrap_or(true),
                            });
                            writeln!(out, "{line}")?;
                            out.flush()?;
                        }
                        _ => {}
                    },
                    AppUiEvent::Error(err) => {
                        final_error = Some(err.message);
                        completed = true;
                    }
                    _ => {}
                },
                _ => {}
            }
            if completed {
                break;
            }
        }
        if completed {
            break;
        }
        if !saw_any {
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    if !completed {
        final_error = Some(format!(
            "headless turn timed out after {}s",
            timeout.as_secs()
        ));
    }

    let summary = HeadlessSummary {
        session_id: session_id
            .map(|s| s.to_string())
            .unwrap_or_else(|| "unknown".into()),
        status: if final_error.is_none() {
            "completed".into()
        } else {
            "error".into()
        },
        output: output.clone(),
        model: active_model,
        error: final_error.clone(),
        elapsed_ms: started.elapsed().as_millis() as u64,
    };

    match format {
        OutputFormat::Text => {
            if !output.ends_with('\n') && !output.is_empty() {
                writeln!(out)?;
            }
            if let Some(ref err) = final_error {
                writeln!(out, "error: {err}")?;
            }
            out.flush()?;
        }
        OutputFormat::Json => {
            writeln!(out, "{}", serde_json::to_string_pretty(&summary)?)?;
            out.flush()?;
        }
        OutputFormat::Ndjson => {
            let line = serde_json::json!({
                "type": "done",
                "summary": summary,
            });
            writeln!(out, "{line}")?;
            out.flush()?;
        }
    }

    Ok(if final_error.is_none() { 0 } else { 1 })
}

#[cfg(all(test, feature = "mock-backend"))]
mod tests {
    use super::*;
    use crate::transport::MockAppUiBackend;

    #[test]
    fn headless_runs_text_json_and_ndjson_against_mock_backend() {
        let mut mock = MockAppUiBackend::default();
        let mut buf = Vec::new();
        let code = run_with_backend(
            &mut mock,
            "Explain rust ownership briefly",
            OutputFormat::Text,
            None,
            Duration::from_secs(5),
            &mut buf,
        )
        .unwrap();
        assert_eq!(code, 0);
        let text = String::from_utf8(buf).unwrap();
        assert!(!text.trim().is_empty());

        let mut mock = MockAppUiBackend::default();
        let mut buf = Vec::new();
        let code = run_with_backend(
            &mut mock,
            "Hello JSON",
            OutputFormat::Json,
            Some("test-model"),
            Duration::from_secs(5),
            &mut buf,
        )
        .unwrap();
        assert_eq!(code, 0);
        let parsed: serde_json::Value = serde_json::from_slice(&buf).unwrap();
        assert_eq!(parsed["status"], "completed");
        assert_eq!(parsed["model"], "test-model");

        let mut mock = MockAppUiBackend::default();
        let mut buf = Vec::new();
        let code = run_with_backend(
            &mut mock,
            "Hello NDJSON",
            OutputFormat::Ndjson,
            None,
            Duration::from_secs(5),
            &mut buf,
        )
        .unwrap();
        assert_eq!(code, 0);
        let ndjson = String::from_utf8(buf).unwrap();
        let lines: Vec<serde_json::Value> = ndjson
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert!(lines.iter().any(|v| v["type"] == "session"));
        assert!(lines.iter().any(|v| v["type"] == "done"));
    }
}

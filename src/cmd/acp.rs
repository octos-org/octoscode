//! `octoscode acp` — Agent Client Protocol (ACP) JSON-RPC 2.0 stdio server.
//!
//! Bridges ACP-capable editors (Zed, VS Code, Neovim, JetBrains) to the `octos`
//! backend over Octos UI Protocol (OUP). Reads newline-delimited JSON-RPC 2.0
//! requests on stdin and writes responses plus streaming `session/update`
//! notifications on stdout.

use std::io::{BufRead, Write};
use std::time::{Duration, Instant};

use clap::Parser;
use eyre::Result;
use octos_core::SessionKey;
use octos_ui_protocol::app_ui::AppUiEvent;
use octos_ui_protocol::ui_protocol::{
    InputItem, TurnId, TurnInterruptParams, TurnStartParams, UiNotification,
};
use serde_json::{Value, json};

use crate::cli::{Cli, Mode};
use crate::client_event::ClientEvent;
use crate::model::AppUiCommand;
use crate::transport::AppUiBackend;

#[derive(Debug, Parser)]
#[command(
    name = "octoscode acp",
    about = "Run an Agent Client Protocol (ACP) JSON-RPC 2.0 stdio server for editor integration"
)]
pub struct AcpCli {
    /// Backend mode (`protocol` or `mock`).
    #[arg(long, value_enum, default_value = "protocol")]
    pub mode: Mode,
    /// Optional WebSocket endpoint for the octos server.
    #[arg(long = "endpoint", alias = "url")]
    pub endpoint: Option<String>,
    /// Optional profile id to bind sessions to.
    #[arg(long = "profile-id", alias = "profile")]
    pub profile_id: Option<String>,
}

/// Entrypoint for `octoscode acp`.
pub fn run(args: AcpCli) -> Result<i32> {
    let mut cli = Cli::try_parse_from(["octoscode"])?;
    cli.mode = args.mode;
    if let Some(ep) = args.endpoint {
        cli.base_url = Some(ep);
    }
    if let Some(pid) = args.profile_id {
        cli.profile_id = Some(pid);
    }
    let mut backend = crate::transport::build_backend(&cli);
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    serve_stdio(backend.as_mut(), stdin.lock(), stdout.lock())?;
    Ok(0)
}

/// Run the ACP JSON-RPC 2.0 loop over arbitrary `BufRead` / `Write` streams.
pub fn serve_stdio<R: BufRead, W: Write>(
    backend: &mut dyn AppUiBackend,
    mut reader: R,
    mut writer: W,
) -> Result<()> {
    let snapshot = backend.bootstrap()?;
    let mut active_session: Option<SessionKey> = snapshot.sessions.first().map(|s| s.id.clone());
    let mut active_turn_id: Option<TurnId> = None;
    let mut line = String::new();

    loop {
        line.clear();
        let read = reader.read_line(&mut line)?;
        if read == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(err) => {
                write_json_line(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": Value::Null,
                        "error": { "code": -32700, "message": format!("Parse error: {err}") }
                    }),
                )?;
                continue;
            }
        };

        let id = req.get("id").cloned();
        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
        let params = req.get("params").cloned().unwrap_or(Value::Null);

        match method {
            "initialize" => {
                if let Some(id) = id {
                    write_json_line(
                        &mut writer,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocolVersion": 1,
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "promptCapabilities": {
                                        "embeddedContext": true
                                    }
                                },
                                "agentInfo": {
                                    "name": "octoscode",
                                    "version": env!("CARGO_PKG_VERSION")
                                }
                            }
                        }),
                    )?;
                }
            }
            "session/new" => {
                let sid = active_session
                    .clone()
                    .unwrap_or_else(|| SessionKey::new("acp", &TurnId::new().0.to_string()));
                active_session = Some(sid.clone());
                if let Some(id) = id {
                    write_json_line(
                        &mut writer,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "sessionId": sid.to_string()
                            }
                        }),
                    )?;
                }
            }
            "session/prompt" => {
                let prompt_text = extract_acp_prompt_text(&params);
                let sid = active_session
                    .clone()
                    .unwrap_or_else(|| SessionKey::new("acp", "default"));
                active_session = Some(sid.clone());

                let stop_reason = if prompt_text.is_empty() {
                    "refusal"
                } else {
                    let turn_id = TurnId::new();
                    active_turn_id = Some(turn_id.clone());
                    drive_acp_prompt_turn(backend, &sid, turn_id, &prompt_text, &mut writer)?
                };
                if let Some(id) = id {
                    write_json_line(
                        &mut writer,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "stopReason": stop_reason
                            }
                        }),
                    )?;
                }
            }
            "session/cancel" => {
                if let (Some(sid), Some(turn_id)) = (active_session.clone(), active_turn_id.clone())
                {
                    let _ = backend.send(AppUiCommand::InterruptTurn(TurnInterruptParams {
                        session_id: sid,
                        turn_id,
                    }));
                }
                if let Some(id) = id {
                    write_json_line(
                        &mut writer,
                        &json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
                    )?;
                }
            }
            _ => {
                if let Some(id) = id {
                    write_json_line(
                        &mut writer,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {
                                "code": -32601,
                                "message": format!("Method not found: {method}")
                            }
                        }),
                    )?;
                }
            }
        }
    }
    Ok(())
}

fn extract_acp_prompt_text(params: &Value) -> String {
    if let Some(text) = params.get("text").and_then(Value::as_str) {
        return text.trim().to_string();
    }
    if let Some(blocks) = params.get("prompt").and_then(Value::as_array) {
        let mut parts = Vec::new();
        for block in blocks {
            if let Some(text) = block.get("text").and_then(Value::as_str) {
                parts.push(text.trim());
            }
        }
        return parts.join("\n");
    }
    String::new()
}

fn drive_acp_prompt_turn<W: Write>(
    backend: &mut dyn AppUiBackend,
    session_id: &SessionKey,
    turn_id: TurnId,
    prompt: &str,
    writer: &mut W,
) -> Result<&'static str> {
    backend.send(AppUiCommand::SubmitPrompt(TurnStartParams {
        origin: None,
        tool_context: None,
        session_id: session_id.clone(),
        turn_id,
        input: vec![InputItem::Text {
            text: prompt.to_string(),
        }],
        media: Vec::new(),
        topic: None,
        rewrite_for: None,
        reasoning_effort: None,
        live_video: false,
    }))?;

    let started = Instant::now();
    let timeout = Duration::from_secs(300);

    while started.elapsed() < timeout {
        let mut saw_any = false;
        while let Some(client_event) = backend.next_event()? {
            saw_any = true;
            match client_event {
                ClientEvent::RpcError(_) => return Ok("refusal"),
                ClientEvent::App(event) => match *event {
                    AppUiEvent::Protocol(UiNotification::MessageDelta(delta)) => {
                        if !delta.text.is_empty() {
                            write_json_line(
                                writer,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/update",
                                    "params": {
                                        "sessionId": session_id.to_string(),
                                        "update": {
                                            "sessionUpdate": "agent_message_chunk",
                                            "content": { "type": "text", "text": delta.text }
                                        }
                                    }
                                }),
                            )?;
                        }
                    }
                    AppUiEvent::Protocol(UiNotification::TurnCompleted(_)) => {
                        return Ok("end_turn");
                    }
                    AppUiEvent::Protocol(UiNotification::TurnError(_)) | AppUiEvent::Error(_) => {
                        return Ok("refusal");
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        if !saw_any {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    Ok("cancelled")
}

fn write_json_line<W: Write>(writer: &mut W, value: &Value) -> Result<()> {
    writeln!(writer, "{}", serde_json::to_string(value)?)?;
    writer.flush()?;
    Ok(())
}

#[cfg(all(test, feature = "mock-backend"))]
mod tests {
    use super::*;
    use crate::transport::MockAppUiBackend;
    use std::io::Cursor;

    #[test]
    fn acp_stdio_handles_initialize_session_prompt_and_errors() {
        let mut mock = MockAppUiBackend::default();
        let input = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"session/new\",\"params\":{}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"session/prompt\",\"params\":{\"prompt\":[{\"type\":\"text\",\"text\":\"Hello ACP\"}]}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"unknown/op\",\"params\":{}}\n",
            "{not-json}\n"
        );
        let mut out = Vec::new();
        serve_stdio(&mut mock, Cursor::new(input.as_bytes()), &mut out).unwrap();

        let text = String::from_utf8(out).unwrap();
        let msgs: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();

        assert_eq!(msgs[0]["id"], 1);
        assert_eq!(msgs[0]["result"]["agentInfo"]["name"], "octoscode");
        assert_eq!(msgs[1]["id"], 2);
        assert!(msgs[1]["result"]["sessionId"].as_str().is_some());
        assert!(
            msgs.iter()
                .any(|m| m.get("method").and_then(Value::as_str) == Some("session/update")),
            "expected streaming session/update notification"
        );
        assert!(
            msgs.iter()
                .any(|m| m.get("id") == Some(&json!(3)) && m["result"]["stopReason"] == "end_turn")
        );
        assert!(
            msgs.iter()
                .any(|m| m.get("id") == Some(&json!(4)) && m["error"]["code"] == -32601)
        );
        assert!(msgs.iter().any(|m| m["error"]["code"] == -32700));
    }
}

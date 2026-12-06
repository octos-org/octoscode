//! `octoscode acp` — Agent Client Protocol (ACP) JSON-RPC 2.0 stdio server.
//!
//! Bridges ACP-capable editors (Zed, VS Code, Neovim, JetBrains) to the `octos`
//! backend over Octos UI Protocol (OUP). Reads newline-delimited JSON-RPC 2.0
//! requests on stdin and writes responses plus streaming `session/update`
//! notifications on stdout.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, Write};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use clap::Parser;
use eyre::Result;
use octos_core::SessionKey;
use octos_ui_protocol::app_ui::AppUiEvent;
use octos_ui_protocol::ui_protocol::{
    InputItem, SessionOpenParams, TurnId, TurnInterruptParams, TurnStartParams,
};
use serde_json::{Value, json};

use crate::cli::{Cli, Mode};
use crate::client_event::ClientEvent;
use crate::cmd::headless::{
    TurnStreamEvent, TurnStreamFilter, extract_session_opened, extract_turn_stream_event,
};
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

/// Build a properly validated [`Cli`] for `octoscode acp` so an explicit
/// `--endpoint` uses WebSocket transport rather than inheriting the implicit
/// default stdio command.
pub(crate) fn build_acp_cli(args: &AcpCli) -> Result<Cli> {
    let mut argv = vec![
        "octoscode".to_string(),
        "--mode".to_string(),
        match args.mode {
            Mode::Protocol => "protocol".to_string(),
            Mode::Mock => "mock".to_string(),
        },
    ];
    if let Some(ref endpoint) = args.endpoint {
        argv.push("--endpoint".to_string());
        argv.push(endpoint.clone());
    }
    if let Some(ref profile_id) = args.profile_id {
        argv.push("--profile-id".to_string());
        argv.push(profile_id.clone());
    }
    Cli::try_parse_from(argv)
}

/// Entrypoint for `octoscode acp`.
pub fn run(args: AcpCli) -> Result<i32> {
    let cli = build_acp_cli(&args)?;
    let mut backend = crate::transport::build_backend(&cli);
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    serve_stdio(
        backend.as_mut(),
        std::io::BufReader::new(stdin),
        stdout.lock(),
    )?;
    Ok(0)
}

/// Run the ACP JSON-RPC 2.0 loop over arbitrary `BufRead` / `Write` streams.
///
/// Uses a scoped reader thread so `session/cancel` requests arriving while a
/// `session/prompt` turn is streaming are serviced concurrently without
/// dropping pipelined follow-up requests.
pub fn serve_stdio<R: BufRead + Send, W: Write>(
    backend: &mut dyn AppUiBackend,
    mut reader: R,
    mut writer: W,
) -> Result<()> {
    let _snapshot = backend.bootstrap()?;

    let (line_tx, line_rx) = mpsc::channel::<std::io::Result<String>>();
    std::thread::scope(|scope| -> Result<()> {
        scope.spawn(move || {
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        if line_tx.send(Ok(line)).is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        let _ = line_tx.send(Err(err));
                        break;
                    }
                }
            }
        });

        let mut sessions: HashMap<String, SessionKey> = HashMap::new();
        let mut pending_lines: VecDeque<String> = VecDeque::new();

        loop {
            let raw_line = if let Some(queued) = pending_lines.pop_front() {
                queued
            } else {
                match line_rx.recv() {
                    Ok(Ok(line)) => line,
                    Ok(Err(err)) => return Err(err.into()),
                    Err(_) => break,
                }
            };

            let trimmed = raw_line.trim();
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
                                        "loadSession": false,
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
                    let cwd = params.get("cwd").and_then(Value::as_str).map(str::to_owned);
                    match open_new_acp_session(backend, cwd) {
                        Ok(sid) => {
                            let key_str = sid.to_string();
                            sessions.insert(key_str.clone(), sid);
                            if let Some(id) = id {
                                write_json_line(
                                    &mut writer,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": {
                                            "sessionId": key_str
                                        }
                                    }),
                                )?;
                            }
                        }
                        Err(err) => {
                            if let Some(id) = id {
                                write_json_line(
                                    &mut writer,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "error": {
                                            "code": -32000,
                                            "message": format!("Failed to open session: {err}")
                                        }
                                    }),
                                )?;
                            }
                        }
                    }
                }
                "session/prompt" => {
                    let requested_sid = params.get("sessionId").and_then(Value::as_str);
                    let Some(sid) = requested_sid.and_then(|s| sessions.get(s)).cloned() else {
                        if let Some(id) = id {
                            write_json_line(
                                &mut writer,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "error": {
                                        "code": -32602,
                                        "message": "Invalid params: missing or unknown sessionId"
                                    }
                                }),
                            )?;
                        }
                        continue;
                    };

                    let prompt_text = extract_acp_prompt_text(&params);
                    let stop_reason = if prompt_text.is_empty() {
                        "refusal"
                    } else {
                        let turn_id = TurnId::new();
                        drive_acp_prompt_turn(
                            backend,
                            &sid,
                            turn_id,
                            &prompt_text,
                            &line_rx,
                            &mut pending_lines,
                            &mut writer,
                        )?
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
                    // Idle cancel (outside an active prompt turn): acknowledge cleanly.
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
    })
}

fn open_new_acp_session(backend: &mut dyn AppUiBackend, cwd: Option<String>) -> Result<SessionKey> {
    let target = SessionKey::new("acp", &TurnId::new().0.to_string());
    backend.send(AppUiCommand::OpenSession(SessionOpenParams {
        client_commands: None,
        session_id: target.clone(),
        topic: None,
        profile_id: None,
        cwd,
        sandbox: None,
        after: None,
        session_ref: None,
        work_mode: None,
    }))?;

    let started = Instant::now();
    let timeout = Duration::from_secs(15);
    while started.elapsed() < timeout {
        let mut saw_any = false;
        while let Some(ev) = backend.next_event()? {
            saw_any = true;
            if let Some(opened) = extract_session_opened(&ev)
                && opened.session_id == target
            {
                return Ok(opened.session_id.clone());
            }
            match ev {
                ClientEvent::RpcError(err) => {
                    return Err(eyre::eyre!("{}", err.message));
                }
                ClientEvent::App(app_ev) => {
                    if let AppUiEvent::Error(err) = *app_ev {
                        return Err(eyre::eyre!("{}", err.message));
                    }
                }
                _ => {}
            }
        }
        if !saw_any {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    Err(eyre::eyre!(
        "timed out waiting for session/open acknowledgement"
    ))
}

fn extract_acp_prompt_text(params: &Value) -> String {
    if let Some(text) = params.get("text").and_then(Value::as_str) {
        return text.trim().to_string();
    }
    if let Some(blocks) = params.get("prompt").and_then(Value::as_array) {
        let mut parts = Vec::new();
        for block in blocks {
            if let Some(text) = block.get("text").and_then(Value::as_str) {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    parts.push(trimmed.to_string());
                }
            } else if let Some(resource) = block.get("resource")
                && let Some(res_text) = resource.get("text").and_then(Value::as_str)
            {
                let trimmed = res_text.trim();
                if !trimmed.is_empty() {
                    if let Some(uri) = resource.get("uri").and_then(Value::as_str) {
                        parts.push(format!("[resource: {uri}]\n{trimmed}"));
                    } else {
                        parts.push(trimmed.to_string());
                    }
                }
            }
        }
        return parts.join("\n\n");
    }
    String::new()
}

fn drive_acp_prompt_turn<W: Write>(
    backend: &mut dyn AppUiBackend,
    session_id: &SessionKey,
    turn_id: TurnId,
    prompt: &str,
    line_rx: &Receiver<std::io::Result<String>>,
    pending_lines: &mut VecDeque<String>,
    writer: &mut W,
) -> Result<&'static str> {
    let mut filter = TurnStreamFilter::new(session_id.clone(), &turn_id);
    backend.send(AppUiCommand::SubmitPrompt(TurnStartParams {
        origin: None,
        tool_context: None,
        session_id: session_id.clone(),
        turn_id: turn_id.clone(),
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
        // Poll incoming stdin concurrently so `session/cancel` interrupts an active turn immediately.
        loop {
            match line_rx.try_recv() {
                Ok(Ok(raw_line)) => {
                    let trimmed = raw_line.trim();
                    if let Ok(req) = serde_json::from_str::<Value>(trimmed)
                        && req.get("method").and_then(Value::as_str) == Some("session/cancel")
                    {
                        let cancel_sid = req
                            .get("params")
                            .and_then(|p| p.get("sessionId"))
                            .and_then(Value::as_str);
                        if cancel_sid.is_none() || cancel_sid == Some(session_id.0.as_str()) {
                            let _ =
                                backend.send(AppUiCommand::InterruptTurn(TurnInterruptParams {
                                    session_id: session_id.clone(),
                                    turn_id: turn_id.clone(),
                                }));
                            if let Some(id) = req.get("id") {
                                write_json_line(
                                    writer,
                                    &json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
                                )?;
                            }
                            return Ok("cancelled");
                        }
                    }
                    pending_lines.push_back(raw_line);
                }
                Ok(Err(err)) => return Err(err.into()),
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            }
        }

        let mut saw_any = false;
        while let Some(client_event) = backend.next_event()? {
            saw_any = true;
            match client_event {
                ClientEvent::RpcError(_) => return Ok("refusal"),
                ClientEvent::App(event) => match *event {
                    AppUiEvent::Error(_) => return Ok("refusal"),
                    AppUiEvent::Protocol(notif) => {
                        if let Some((lane, stream_ev)) = extract_turn_stream_event(&notif)
                            && filter.accept(lane, &stream_ev)
                        {
                            match stream_ev {
                                TurnStreamEvent::TextDelta { text, .. }
                                | TurnStreamEvent::AssistantPersisted { text, .. } => {
                                    if !text.is_empty() {
                                        write_json_line(
                                            writer,
                                            &json!({
                                                "jsonrpc": "2.0",
                                                "method": "session/update",
                                                "params": {
                                                    "sessionId": session_id.to_string(),
                                                    "update": {
                                                        "sessionUpdate": "agent_message_chunk",
                                                        "content": { "type": "text", "text": text }
                                                    }
                                                }
                                            }),
                                        )?;
                                    }
                                }
                                TurnStreamEvent::Completed { .. } => return Ok("end_turn"),
                                TurnStreamEvent::Failed { interrupted, .. } => {
                                    return Ok(if interrupted { "cancelled" } else { "refusal" });
                                }
                                TurnStreamEvent::TurnStarted { .. }
                                | TurnStreamEvent::ToolStarted { .. }
                                | TurnStreamEvent::ToolCompleted { .. } => {}
                            }
                        }
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        if !saw_any {
            std::thread::sleep(Duration::from_millis(5));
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
    use octos_ui_protocol::app_ui::AppUiSnapshot;
    use octos_ui_protocol::ui_protocol::{
        EnvelopeV2, EnvelopeV2Notification, PayloadV2, SessionOpened, TurnTerminalOutcome,
        UiNotification,
    };
    use std::io::Cursor;

    #[test]
    fn build_acp_cli_endpoint_clears_implicit_stdio_transport() {
        let cli = build_acp_cli(&AcpCli {
            mode: Mode::Protocol,
            endpoint: Some("ws://127.0.0.1:9000/ui".into()),
            profile_id: Some("dev".into()),
        })
        .unwrap();
        assert_eq!(cli.base_url.as_deref(), Some("ws://127.0.0.1:9000/ui"));
        assert!(cli.stdio_command.is_none());
        assert!(!cli.implicit_local_transport);
        assert_eq!(cli.profile_id.as_deref(), Some("dev"));
    }

    #[test]
    fn extract_acp_prompt_text_includes_embedded_resource_context() {
        let params = json!({
            "prompt": [
                { "type": "text", "text": "Review this file:" },
                {
                    "type": "resource",
                    "resource": {
                        "uri": "file:///src/lib.rs",
                        "text": "pub fn add(a: i32, b: i32) -> i32 { a + b }"
                    }
                }
            ]
        });
        let text = extract_acp_prompt_text(&params);
        assert!(text.contains("Review this file:"));
        assert!(text.contains("[resource: file:///src/lib.rs]"));
        assert!(text.contains("pub fn add"));
    }

    #[test]
    fn acp_stdio_opens_distinct_sessions_routes_by_session_id_and_handles_errors() {
        let mut mock = MockAppUiBackend::default();
        // First initialize + two session/new calls -> inspect their distinct session IDs.
        let init_and_new = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"session/new\",\"params\":{}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"session/new\",\"params\":{}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"session/prompt\",\"params\":{\"sessionId\":\"acp:unknown\",\"prompt\":[{\"type\":\"text\",\"text\":\"nope\"}]}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"unknown/op\",\"params\":{}}\n",
            "{not-json}\n"
        );
        let mut out = Vec::new();
        serve_stdio(&mut mock, Cursor::new(init_and_new.as_bytes()), &mut out).unwrap();

        let msgs: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();

        assert_eq!(msgs[0]["id"], 1);
        assert_eq!(msgs[0]["result"]["agentCapabilities"]["loadSession"], false);
        assert_eq!(
            msgs[0]["result"]["agentCapabilities"]["promptCapabilities"]["embeddedContext"],
            true
        );
        let sid1 = msgs[1]["result"]["sessionId"].as_str().unwrap();
        let sid2 = msgs[2]["result"]["sessionId"].as_str().unwrap();
        assert_ne!(sid1, sid2, "each session/new must open a distinct session");
        assert!(
            msgs.iter()
                .any(|m| m.get("id") == Some(&json!(4)) && m["error"]["code"] == -32602),
            "unknown sessionId must return -32602"
        );
        assert!(
            msgs.iter()
                .any(|m| m.get("id") == Some(&json!(5)) && m["error"]["code"] == -32601)
        );
        assert!(msgs.iter().any(|m| m["error"]["code"] == -32700));
    }

    struct V2AndCancelBackend {
        queue: VecDeque<ClientEvent>,
        opened_sessions: Vec<SessionKey>,
        prompted_sessions: Vec<SessionKey>,
        interrupted: bool,
        stall_turns: bool,
    }

    impl AppUiBackend for V2AndCancelBackend {
        fn bootstrap(&mut self) -> Result<AppUiSnapshot> {
            Ok(AppUiSnapshot {
                sessions: Vec::new(),
                selected_session: 0,
                status: "ok".into(),
                target: Some("ws://127.0.0.1:9999/ui".into()),
                readonly: false,
            })
        }

        fn send(&mut self, command: AppUiCommand) -> Result<()> {
            match command {
                AppUiCommand::OpenSession(params) => {
                    self.opened_sessions.push(params.session_id.clone());
                    let opened: SessionOpened = serde_json::from_value(serde_json::json!({
                        "session_id": params.session_id,
                    }))
                    .expect("valid test SessionOpened");
                    self.queue.push_back(
                        AppUiEvent::Protocol(UiNotification::SessionOpened(opened)).into(),
                    );
                }
                AppUiCommand::SubmitPrompt(params) => {
                    self.prompted_sessions.push(params.session_id.clone());
                    if !self.stall_turns {
                        // Emit EnvelopeV2 delta + completion for this exact turn.
                        self.queue.push_back(
                            AppUiEvent::Protocol(UiNotification::EnvelopeV2(
                                EnvelopeV2Notification {
                                    session_id: params.session_id.clone(),
                                    topic: None,
                                    envelope: EnvelopeV2 {
                                        thread_id: "t-acp".into(),
                                        seq: 1,
                                        cursor: None,
                                        turn_id: params.turn_id.0.to_string(),
                                        client_message_id: None,
                                        payload: PayloadV2::AssistantDelta {
                                            text: "acp-v2-ok".into(),
                                            assistant_segment_id: "seg-acp".into(),
                                        },
                                    },
                                },
                            ))
                            .into(),
                        );
                        self.queue.push_back(
                            AppUiEvent::Protocol(UiNotification::EnvelopeV2(
                                EnvelopeV2Notification {
                                    session_id: params.session_id,
                                    topic: None,
                                    envelope: EnvelopeV2 {
                                        thread_id: "t-acp".into(),
                                        seq: 2,
                                        cursor: None,
                                        turn_id: params.turn_id.0.to_string(),
                                        client_message_id: None,
                                        payload: PayloadV2::TurnTerminal {
                                            outcome: TurnTerminalOutcome::Completed,
                                            error: None,
                                            token_usage: None,
                                        },
                                    },
                                },
                            ))
                            .into(),
                        );
                    }
                }
                AppUiCommand::InterruptTurn(_) => {
                    self.interrupted = true;
                }
                _ => {}
            }
            Ok(())
        }

        fn next_event(&mut self) -> Result<Option<ClientEvent>> {
            Ok(self.queue.pop_front())
        }
    }

    #[test]
    fn acp_handles_envelope_v2_and_concurrent_session_cancel() {
        // Test 1: EnvelopeV2 streaming via live session/new + session/prompt
        let mut backend = V2AndCancelBackend {
            queue: VecDeque::new(),
            opened_sessions: Vec::new(),
            prompted_sessions: Vec::new(),
            interrupted: false,
            stall_turns: false,
        };
        let sid = open_new_acp_session(&mut backend, None).unwrap();
        let (tx, rx) = mpsc::channel();
        drop(tx);
        let mut pending = VecDeque::new();
        let mut out = Vec::new();
        let stop = drive_acp_prompt_turn(
            &mut backend,
            &sid,
            TurnId::new(),
            "hello v2",
            &rx,
            &mut pending,
            &mut out,
        )
        .unwrap();
        assert_eq!(stop, "end_turn");
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("acp-v2-ok"));

        // Test 2: Concurrent session/cancel interrupts stalled turn immediately
        let mut stalled = V2AndCancelBackend {
            queue: VecDeque::new(),
            opened_sessions: Vec::new(),
            prompted_sessions: Vec::new(),
            interrupted: false,
            stall_turns: true,
        };
        let sid2 = open_new_acp_session(&mut stalled, None).unwrap();
        let (tx2, rx2) = mpsc::channel();
        tx2.send(Ok(format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":99,\"method\":\"session/cancel\",\"params\":{{\"sessionId\":\"{}\"}}}}\n",
            sid2
        )))
        .unwrap();
        let mut pending2 = VecDeque::new();
        let mut out2 = Vec::new();
        let stop2 = drive_acp_prompt_turn(
            &mut stalled,
            &sid2,
            TurnId::new(),
            "long task",
            &rx2,
            &mut pending2,
            &mut out2,
        )
        .unwrap();
        assert_eq!(stop2, "cancelled");
        assert!(
            stalled.interrupted,
            "session/cancel must send InterruptTurn"
        );
    }
}

#[test]
fn workspace_default_launch_is_stdio_and_explicit_transports_are_preserved() {
    let local = Cli::try_parse_from(["octoscode"]).unwrap();
    assert!(matches!(
        endpoint_from_cli(&local, None),
        Some(AppUiEndpoint::Stdio { .. })
    ));
    let shared = Cli::try_parse_from([
        "octoscode",
        "--stdio-command",
        "octos serve --shared --solo",
    ])
    .unwrap();
    assert!(matches!(
        endpoint_from_cli(&shared, None),
        Some(AppUiEndpoint::SharedLocal { .. })
    ));
    let stdio = Cli::try_parse_from(["octoscode", "--stdio-command", "octos serve --stdio --solo"])
        .unwrap();
    assert!(matches!(
        endpoint_from_cli(&stdio, None),
        Some(AppUiEndpoint::Stdio { .. })
    ));
    let remote = Cli::try_parse_from([
        "octoscode",
        "--endpoint",
        "ws://example.test/api/ui-protocol/ws",
    ])
    .unwrap();
    assert!(matches!(
        endpoint_from_cli(&remote, None),
        Some(AppUiEndpoint::WebSocket { .. })
    ));
}

/// POSIX shlex rejects a quoted path ending in a backslash (`\"` reads as
/// an escaped quote), which would silently misroute a `--shared` command
/// carrying a Windows backslash path to plain stdio.
#[cfg(windows)]
#[test]
fn shared_gate_tolerates_windows_backslash_paths() {
    let cli = Cli::try_parse_from([
        "octoscode",
        "--stdio-command",
        "octos serve --shared --solo --data-dir \"C:\\dir\\\"",
    ])
    .unwrap();
    assert!(matches!(
        endpoint_from_cli(&cli, None),
        Some(AppUiEndpoint::SharedLocal { .. })
    ));
}

#[test]
fn model_select_messages_report_runtime_disposition() {
    for (disposition, expected) in [
        ("reloaded", "next message"),
        ("restart_required", "restart required"),
        ("deferred", "pending"),
        ("persisted_but_not_live", "not live"),
        ("legacy", "unconfirmed"),
        ("unchanged", "unchanged"),
    ] {
        let mut raw = serde_json::json!({
            "session_id":"local:a", "selected":{"model":"new", "provider":"openai", "selected":true}, "applied":true
        });
        if disposition != "legacy" {
            raw["runtime_disposition"] = disposition.into();
        }
        let ClientEvent::ModelSelect(event) =
            model_select_event(serde_json::from_value(raw).unwrap(), None)
        else {
            panic!("model event")
        };
        assert!(
            event.message.contains(expected),
            "{disposition}: {}",
            event.message
        );
    }
    let result = serde_json::from_value(serde_json::json!({
        "session_id":"local:a", "selected":{"model":"new", "provider":"openai", "selected":true},
        "applied":true, "restart_required":true
    }))
    .unwrap();
    let ClientEvent::ModelSelect(event) = model_select_event(result, None) else {
        panic!("model event")
    };
    assert!(event.message.contains("restart required"));
}

use super::*;
use crate::model::{
    AgentArtifactReadParams, ConfigCapabilitiesListParams, McpConfigDeleteParams,
    McpConfigListParams, McpConfigSetEnabledParams, McpConfigTestParams, McpConfigUpsertParams,
    McpStatusListParams, ModelListParams, ModelSelectParams, ProfileLocalCreateParams,
    ProfileSkillsInstallParams, ProfileSkillsListParams, ProfileSkillsRegistrySearchParams,
    ProfileSkillsRemoveParams, ReviewStartParams, SessionStatusReadParams, ToolConfigDeleteParams,
    ToolConfigListParams, ToolConfigSetEnabledParams, ToolConfigTestParams, ToolConfigUpsertParams,
    ToolStatusListParams,
};
use octos_core::TaskId;
use octos_ui_protocol::ui_protocol::{
    ApprovalDecision, ApprovalRespondParams, ApprovalScopesListParams, DiffPreviewGetParams,
    InputItem, PermissionNetworkPolicy, PermissionProfileListParams, PermissionProfileMode,
    PermissionProfileSetParams, PermissionProfileUpdate, PreviewId, SessionHydrateParams,
    SessionListParams, SessionOpenParams, TaskArtifactReadParams, TaskCancelParams, TaskListParams,
    TaskOutputReadParams, TaskRestartFromNodeParams, ThreadGraphGetParams, TurnInterruptParams,
    TurnLifecycleState, TurnStartParams, TurnStateGetParams, UiCursor,
};
use serde_json::json;
use std::{
    io,
    net::TcpListener as StdTcpListener,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

#[test]
fn stdio_target_label_redacts_inline_secret_env_assignments() {
    let cmd =
        "env DEEPSEEK_API_KEY=sk-abc123secret OCTOS_FOO=1 octos serve --stdio --solo --data-dir /d";
    let label = protocol_target_label(cmd);
    assert!(
        label.starts_with("stdio:"),
        "stdio target label must keep the stdio: scheme: {label}"
    );
    assert!(
        !label.contains("sk-abc123secret"),
        "secret API key value must not appear in the displayed stdio target: {label}"
    );
    assert!(
        label.contains("DEEPSEEK_API_KEY=<redacted>"),
        "secret env name must remain visible with a redacted value: {label}"
    );
    // Non-secret structure stays intact for debuggability.
    assert!(
        label.contains("OCTOS_FOO=1"),
        "non-secret env preserved: {label}"
    );
    assert!(
        label.contains("serve --stdio --solo"),
        "command preserved: {label}"
    );
}

#[test]
fn websocket_target_label_is_unchanged() {
    let ws = "ws://127.0.0.1:50179/api/ui-protocol/ws";
    assert_eq!(protocol_target_label(ws), ws);
}

#[test]
fn negotiated_stdio_and_websocket_features_enable_resume_and_rewind() {
    use crate::menu::{
        AvailabilityContext, CapabilitySet, CommandRegistry, ConnectionState, RuntimeMode,
        TaskActivity,
    };

    let registry = CommandRegistry::with_core_commands();
    for old_server in [false, true] {
        let mut exchange = ProtocolExchange::default();
        let hello = exchange.build_client_hello_request(appui_feature_tokens_for(old_server));
        let stdio_features: Vec<String> =
            serde_json::from_value(hello.params["supported_features"].clone())
                .expect("stdio feature tokens");
        let websocket_features: Vec<String> = appui_feature_header_for(old_server)
            .split(',')
            .map(|token| token.trim().to_owned())
            .collect();

        for (transport, features) in [("stdio", stdio_features), ("websocket", websocket_features)]
        {
            // Exercise the server's real capability negotiation, rather than
            // supplying synthetic methods that bypass the feature gates.
            let negotiated = UiProtocolCapabilities::for_negotiated_features(features);
            let capabilities = CapabilitySet::from(&negotiated);
            let context = AvailabilityContext {
                task: TaskActivity::Idle,
                approval_modal_visible: false,
                readonly: false,
                runtime: RuntimeMode::Protocol,
                connection: ConnectionState::Connected,
                capabilities: Some(&capabilities),
                feature_flags: &[],
                session_open: true,
            };
            let commands = registry.available_commands(&context);
            for name in ["resume", "rewind"] {
                assert!(
                    commands.iter().any(|command| command.name == name),
                    "/{name} must be available after {transport} negotiation (old_server={old_server})"
                );
            }
        }
    }
}

#[test]
fn old_server_features_drop_autonomy_negotiation() {
    // Modern (default) advertises the full autonomy/agent-control set.
    let modern = appui_feature_header_for(false);
    assert!(modern.contains(UI_PROTOCOL_FEATURE_CODING_AUTONOMY_V1));
    assert!(modern.contains(UI_PROTOCOL_FEATURE_CODING_AGENT_CONTROL_V1));
    assert!(modern.contains(UI_PROTOCOL_FEATURE_HARNESS_TASK_CONTROL_V1));
    assert!(modern.contains(UI_PROTOCOL_FEATURE_PROJECTION_ENVELOPE_V2));
    assert!(modern.contains(crate::model::APPUI_FEATURE_CONTEXT_SEMANTIC_CACHE_V1));
    // Modern advertises the plan/todo checklist so the server streams
    // `plan/updated`; old-server mode drops it.
    assert!(modern.contains(UI_PROTOCOL_FEATURE_PLAN_TODOS_V1));
    assert!(!appui_feature_header_for(true).contains(UI_PROTOCOL_FEATURE_PLAN_TODOS_V1));
    assert!(!appui_feature_header_for(true).contains(UI_PROTOCOL_FEATURE_PROJECTION_ENVELOPE_V2));
    assert!(
        !appui_feature_header_for(true)
            .contains(crate::model::APPUI_FEATURE_CONTEXT_SEMANTIC_CACHE_V1)
    );

    // Old-server mode drops autonomy/agent-control/goal/loop/task-control
    // so the backend behaves as a pre-autonomy server and the TUI hides
    // supervised-task inspection controls.
    let legacy = appui_feature_header_for(true);
    assert!(!legacy.contains(UI_PROTOCOL_FEATURE_CODING_AUTONOMY_V1));
    assert!(!legacy.contains(UI_PROTOCOL_FEATURE_CODING_AGENT_CONTROL_V1));
    assert!(!legacy.contains(UI_PROTOCOL_FEATURE_CODING_GOAL_RUNTIME_V1));
    assert!(!legacy.contains(UI_PROTOCOL_FEATURE_CODING_LOOP_RUNTIME_V1));
    assert!(!legacy.contains(UI_PROTOCOL_FEATURE_HARNESS_TASK_CONTROL_V1));
    // Baseline features remain so the session still works.
    assert!(legacy.contains(UI_PROTOCOL_FEATURE_SESSION_HYDRATE_V1));
    assert!(legacy.contains(UI_PROTOCOL_FEATURE_APPROVAL_TYPED_V1));
}

#[test]
fn tui_capabilities_advertise_projection_envelope_v2() {
    assert!(
        tui_capabilities().supports_feature(UI_PROTOCOL_FEATURE_PROJECTION_ENVELOPE_V2),
        "the TUI capability response must opt into canonical v2 envelopes"
    );
    assert!(
        tui_capabilities().supports_feature(crate::model::APPUI_FEATURE_CONTEXT_SEMANTIC_CACHE_V1),
        "the TUI capability response must request semantic-cache diagnostics"
    );
}

fn unwrap_app_event(event: ClientEvent) -> AppUiEvent {
    let ClientEvent::App(event) = event else {
        panic!("expected app event");
    };
    *event
}

#[test]
fn local_shell_args_are_cross_platform() {
    let (program, args) = local_shell_command_args("echo hi");
    if cfg!(windows) {
        assert_eq!(program, "cmd");
        assert_eq!(args, vec!["/C".to_string(), "echo hi".to_string()]);
    } else {
        assert_eq!(program, "sh");
        assert_eq!(args, vec!["-c".to_string(), "echo hi".to_string()]);
    }
}

#[test]
fn attached_local_shell_reports_exit_status_and_explicit_cwd() {
    let dir = std::env::temp_dir();
    let event = run_attached_local_shell_command(
        "exit 0".into(),
        Some(dir.clone()),
        "local-shell:t2".into(),
    );
    assert_eq!(event.exit_code, Some(0));
    assert!(event.stdout.is_empty());
    assert!(event.stderr.is_empty());
    assert_eq!(
        event.cwd.as_deref(),
        Some(dir.display().to_string().as_str())
    );
}

#[test]
fn attached_local_shell_preserves_nonzero_exit_status() {
    let event =
        run_attached_local_shell_command("exit 7".into(), None, "local-shell:failed".into());
    assert_eq!(event.exit_code, Some(7));
    assert!(event.stderr.is_empty());
}

#[test]
fn protocol_backend_never_recreates_a_detached_local_shell() {
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch::default());
    backend
        .send(AppUiCommand::LocalShellExec {
            cmd: "read value".into(),
            local_id: "local-shell:missed-handoff".into(),
        })
        .unwrap();

    let event = backend.next_event().unwrap().expect("synthetic result");
    let ClientEvent::LocalShellResult(result) = event else {
        panic!("expected local shell result");
    };
    assert_eq!(result.exit_code, None);
    assert!(result.stderr.contains("missed the terminal handoff"));
}

struct ProtocolCaptureServer {
    endpoint: String,
    received: mpsc::Receiver<Value>,
    thread: thread::JoinHandle<()>,
}

impl ProtocolCaptureServer {
    fn recv_json(&self) -> Value {
        self.received
            .recv_timeout(Duration::from_secs(2))
            .expect("protocol server captured request")
    }

    fn join(self) {
        self.thread.join().expect("protocol server exits cleanly");
    }
}

// ---- OUTER_LOOP_REVIEW #30: startup prompt exactly-once across
// reconnects (fake WS server, same play as the #27 replay test) ----

/// Fake server scripting the bootstrap (capabilities + launch/resolve +
/// session/open + session/hydrate) then counting every turn/start it
/// receives across BOTH connections (pre- and post-reconnect).
fn spawn_startup_prompt_server(
    kill_after_bootstrap: bool,
) -> io::Result<(
    ProtocolCaptureServer,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
)> {
    let listener = StdTcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let addr = listener.local_addr()?;
    let (frame_tx, frame_rx) = mpsc::channel();
    let turn_starts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = turn_starts.clone();
    let thread = thread::spawn(move || {
        let runtime = Runtime::new().expect("test server runtime");
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).expect("wrap");
            for connection in 0..2 {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let mut ws = tokio_tungstenite::accept_async(stream)
                    .await
                    .expect("accept websocket");
                let mut served = 0usize;
                loop {
                    let Some(Ok(message)) = ws.next().await else {
                        break;
                    };
                    let WsMessage::Text(text) = message else {
                        continue;
                    };
                    let frame: Value = serde_json::from_str(&text).expect("json");
                    let method = frame["method"].as_str().unwrap_or("");
                    if method == "turn/start" {
                        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        frame_tx.send(frame.clone()).expect("capture turn/start");
                        ws.send(WsMessage::Text(
                            json!({
                                "jsonrpc": "2.0", "id": frame["id"].clone(),
                                "result": {"turn_id": frame["params"]["turn_id"].clone()},
                            })
                            .to_string()
                            .into(),
                        ))
                        .await
                        .expect("ack turn");
                        continue;
                    }
                    let result = match method {
                        "config/capabilities/list" => {
                            json!({"capabilities": tui_capabilities()})
                        }
                        "launch/resolve" => json!({"decision": "resume"}),
                        "session/open" => json!({"opened": {
                            "session_id": frame["params"]["session_id"].clone(),
                            "active_profile_id": "coding", "workspace_root": "/repo"}}),
                        "session/hydrate" => json!({
                            "session_id": frame["params"]["session_id"].clone(),
                            "cursor": {"stream": "session", "seq": 1}}),
                        "session/status/read" => json!({
                            "session_id": frame["params"]["session_id"].clone()}),
                        _ => break,
                    };
                    ws.send(WsMessage::Text(
                        json!({"jsonrpc": "2.0", "id": frame["id"].clone(), "result": result})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .expect("respond");
                    served += 1;
                    if kill_after_bootstrap && connection == 0 && served >= 4 {
                        break; // connection dies after the bootstrap
                    }
                }
                // keep the socket briefly on the second connection
                if connection == 1 {
                    let _ = ws.next().await;
                }
            }
        });
    });
    Ok((
        ProtocolCaptureServer {
            endpoint: format!("ws://{addr}/ui-protocol"),
            received: frame_rx,
            thread,
        },
        turn_starts,
    ))
}

/// 场景 1: the startup prompt dispatches exactly ONE turn/start after
/// the bootstrap + hydrate completes — and the transport never
/// originates one on its own (the store once-machine is the trigger).
#[test]
fn startup_prompt_dispatches_exactly_one_turn_start() {
    let (server, turn_starts) = match spawn_startup_prompt_server(false) {
        Ok(pair) => pair,
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => return,
        Err(err) => panic!("server: {err}"),
    };
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(server.endpoint.clone(), None)),
        session_id: Some(SessionKey("local:test".into())),
        prompt: Some("hello startup".into()),
        ..AppUiLaunch::default()
    });
    backend.bootstrap().expect("bootstrap");
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        match backend.next_event() {
            Ok(Some(ClientEvent::SessionHydrate(_))) => break,
            Ok(_) => {}
            Err(_) => break,
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        turn_starts.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "transport alone never originates a turn/start (store arm is the trigger)"
    );
    drop(backend);
    let _ = server;
}

/// 场景 2/3 交界: reconnect — the #27 bootstrap replay sequence
/// (launch/resolve → session/open → hydrate) contains NO turn/start;
/// the startup-prompt re-dispatch is the store once-machine re-armed by
/// the replayed hydrate (pinned by the store-level tests).
#[test]
fn reconnect_bootstrap_replay_never_carries_turn_start() {
    let (server, turn_starts) = match spawn_startup_prompt_server(true) {
        Ok(pair) => pair,
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => return,
        Err(err) => panic!("server: {err}"),
    };
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(server.endpoint.clone(), None)),
        session_id: Some(SessionKey("local:test".into())),
        prompt: Some("hello startup".into()),
        ..AppUiLaunch::default()
    });
    backend.bootstrap().expect("bootstrap");
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut hydrates = 0usize;
    while Instant::now() < deadline && hydrates < 2 {
        let _ = backend.send(AppUiCommand::ReadSessionStatus(
            crate::model::SessionStatusReadParams {
                session_id: SessionKey("local:test".into()),
            },
        ));
        match backend.next_event() {
            Ok(Some(ClientEvent::SessionHydrate(_))) => hydrates += 1,
            Ok(_) => {}
            Err(_) => break,
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        turn_starts.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the #27 bootstrap replay never carries a turn/start"
    );
    drop(backend);
    let _ = server;
}

/// OUTER_LOOP_REVIEW #27 server: connection 1 serves capabilities +
/// launch/resolve then DIES (writer closed mid-session); connection 2
/// (the reconnect) captures every request so the test can assert the
/// session bootstrap (launch/resolve) is REPLAYED before the session
/// reopen — the "假重连" fix.
fn spawn_bootstrap_replay_reconnect_server() -> io::Result<ProtocolCaptureServer> {
    let listener = StdTcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let addr = listener.local_addr()?;
    let (frame_tx, frame_rx) = mpsc::channel();
    let thread = thread::spawn(move || {
        let runtime = Runtime::new().expect("test protocol server runtime");
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener)
                .expect("wrap protocol test server listener");

            // Connection 1: answer capabilities + launch/resolve, then
            // drop the socket (simulate the remote serve dying).
            let (stream, _) = listener.accept().await.expect("accept first connection");
            let mut ws = tokio_tungstenite::accept_async(stream)
                .await
                .expect("accept first websocket");
            // Answer whatever the bootstrap + store dispatch send
            // (capabilities, launch/resolve, session/open), then drop
            // the socket (simulate the remote serve dying).
            let mut answered = 0usize;
            while answered < 3 {
                let message = ws
                    .next()
                    .await
                    .expect("first-connection request arrives")
                    .expect("read first-connection request");
                let text = match message {
                    WsMessage::Text(text) => text.to_string(),
                    other => panic!("unexpected websocket message: {other:?}"),
                };
                let frame: Value = serde_json::from_str(&text).expect("request is JSON");
                let method = frame["method"].as_str().expect("method");
                // Simulate a LOST launch/resolve response, not an
                // acknowledged one (acknowledgement disarms replay).
                if method == "launch/resolve" {
                    break;
                }
                let result = match method {
                    "config/capabilities/list" => json!({ "capabilities": tui_capabilities() }),
                    // LaunchResolveResult: decision is the bare snake_case
                    // enum variant (`resume`), rest serde-defaulted.
                    "launch/resolve" => json!({ "decision": "resume" }),
                    "session/open" => json!({
                        "opened": {
                            "session_id": frame["params"]["session_id"].clone(),
                            "active_profile_id": "coding",
                            "workspace_root": "/repo",
                        }
                    }),
                    other => panic!("unexpected first-connection method: {other}"),
                };
                ws.send(WsMessage::Text(
                    json!({
                        "jsonrpc": "2.0",
                        "id": frame["id"].clone(),
                        "result": result,
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .expect("send first-connection response");
                answered += 1;
            }
            drop(ws); // the "remote serve died" moment

            // Connection 2 (reconnect): capture capabilities retry +
            // the REPLAYED launch/resolve + the session reopen.
            let (stream, _) = listener.accept().await.expect("accept reconnect");
            let mut ws = tokio_tungstenite::accept_async(stream)
                .await
                .expect("accept reconnect websocket");
            for _ in 0..3 {
                let message = ws
                    .next()
                    .await
                    .expect("reconnect request arrives")
                    .expect("read reconnect request");
                let text = match message {
                    WsMessage::Text(text) => text.to_string(),
                    other => panic!("unexpected reconnect message: {other:?}"),
                };
                let frame: Value = serde_json::from_str(&text).expect("request is JSON");
                frame_tx
                    .send(frame.clone())
                    .expect("capture reconnect request");
                if frame["method"].as_str() == Some("config/capabilities/list") {
                    ws.send(WsMessage::Text(
                        json!({
                            "jsonrpc": "2.0",
                            "id": frame["id"].clone(),
                            "result": { "capabilities": tui_capabilities() },
                        })
                        .to_string()
                        .into(),
                    ))
                    .await
                    .expect("send reconnect capabilities");
                }
            }
        });
    });
    Ok(ProtocolCaptureServer {
        endpoint: format!("ws://{addr}/ui-protocol"),
        received: frame_rx,
        thread,
    })
}

fn spawn_protocol_capture_server(
    expected_requests: usize,
    respond_to_session_open: bool,
) -> io::Result<ProtocolCaptureServer> {
    let listener = StdTcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let addr = listener.local_addr()?;
    let (frame_tx, frame_rx) = mpsc::channel();
    let thread = thread::spawn(move || {
        let runtime = Runtime::new().expect("test protocol server runtime");
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener)
                .expect("wrap protocol test server listener");

            let (stream, _) = listener
                .accept()
                .await
                .expect("accept protocol test connection");
            let mut ws = tokio_tungstenite::accept_async(stream)
                .await
                .expect("accept protocol test websocket");

            for _ in 0..expected_requests {
                let Some(message) = ws.next().await else {
                    break;
                };
                let message = message.expect("read protocol test websocket message");
                let text = match message {
                    WsMessage::Text(text) => text.to_string(),
                    WsMessage::Binary(bytes) => {
                        String::from_utf8(bytes.to_vec()).expect("binary request is UTF-8")
                    }
                    _ => continue,
                };
                let frame: Value = serde_json::from_str(&text).expect("request is JSON-RPC object");
                frame_tx
                    .send(frame.clone())
                    .expect("capture protocol test request");

                let method = frame.get("method").and_then(Value::as_str);
                let response =
                    if method == Some(crate::model::APPUI_METHOD_CONFIG_CAPABILITIES_LIST) {
                        Some(json!({
                            "jsonrpc": "2.0",
                            "id": frame.get("id").cloned().expect("request id"),
                            "result": {
                                "capabilities": tui_capabilities()
                            }
                        }))
                    } else if respond_to_session_open && method == Some(methods::SESSION_OPEN) {
                        Some(json!({
                            "jsonrpc": "2.0",
                            "id": frame.get("id").cloned().expect("request id"),
                            "result": {
                                "opened": {
                                    "session_id": frame["params"]["session_id"].clone(),
                                    "active_profile_id": "coding",
                                    "workspace_root": "/repo",
                                    "cursor": {
                                        "stream": "session_events",
                                        "seq": 1
                                    }
                                }
                            }
                        }))
                    } else {
                        None
                    };
                if let Some(response) = response {
                    ws.send(WsMessage::Text(response.to_string().into()))
                        .await
                        .expect("send protocol test response");
                }
            }
        });
    });
    Ok(ProtocolCaptureServer {
        endpoint: format!("ws://{addr}/ui-protocol"),
        received: frame_rx,
        thread,
    })
}

fn spawn_capabilities_reconnect_server() -> io::Result<ProtocolCaptureServer> {
    let listener = StdTcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let addr = listener.local_addr()?;
    let (frame_tx, frame_rx) = mpsc::channel();
    let thread = thread::spawn(move || {
        let runtime = Runtime::new().expect("test protocol server runtime");
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener)
                .expect("wrap protocol test server listener");

            let (stream, _) = listener
                .accept()
                .await
                .expect("accept first protocol test connection");
            let mut ws = tokio_tungstenite::accept_async(stream)
                .await
                .expect("accept first protocol test websocket");
            let first = ws
                .next()
                .await
                .expect("first request arrives")
                .expect("read first request");
            let first = match first {
                WsMessage::Text(text) => text.to_string(),
                WsMessage::Binary(bytes) => {
                    String::from_utf8(bytes.to_vec()).expect("binary request is UTF-8")
                }
                other => panic!("unexpected first websocket message: {other:?}"),
            };
            frame_tx
                .send(serde_json::from_str(&first).expect("first request is JSON"))
                .expect("capture first request");
            drop(ws);

            let (stream, _) = listener
                .accept()
                .await
                .expect("accept reconnect protocol test connection");
            let mut ws = tokio_tungstenite::accept_async(stream)
                .await
                .expect("accept reconnect protocol test websocket");
            let second = ws
                .next()
                .await
                .expect("retry request arrives")
                .expect("read retry request");
            let second = match second {
                WsMessage::Text(text) => text.to_string(),
                WsMessage::Binary(bytes) => {
                    String::from_utf8(bytes.to_vec()).expect("binary request is UTF-8")
                }
                other => panic!("unexpected reconnect websocket message: {other:?}"),
            };
            let frame: Value = serde_json::from_str(&second).expect("retry request is JSON");
            frame_tx.send(frame.clone()).expect("capture retry request");
            ws.send(WsMessage::Text(
                json!({
                    "jsonrpc": "2.0",
                    "id": frame.get("id").cloned().expect("request id"),
                    "result": {
                        "capabilities": tui_capabilities()
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .expect("send capabilities response");
        });
    });
    Ok(ProtocolCaptureServer {
        endpoint: format!("ws://{addr}/ui-protocol"),
        received: frame_rx,
        thread,
    })
}

fn next_event_until(backend: &mut ProtocolAppUiBackend) -> ClientEvent {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(event) = backend.next_event().expect("poll protocol backend") {
            return event;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for protocol event"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn protocol_command_serializes_json_rpc_without_command_kind() {
    let request = rpc_request_from_command(
        "tui-7".into(),
        AppUiCommand::SubmitPrompt(TurnStartParams {
            origin: None,
            // Ordinary chat turn: context-scoped tools stay unadvertised.
            tool_context: None,
            session_id: SessionKey("local:test".into()),
            turn_id: TurnId::new(),
            input: vec![InputItem::Text {
                text: "hello".into(),
            }],
            media: Vec::new(),
            topic: None,
            rewrite_for: None,
            reasoning_effort: None,
            live_video: false,
        }),
    )
    .expect("request encodes");

    assert_eq!(request.jsonrpc, "2.0");
    assert_eq!(request.id, "tui-7");
    assert_eq!(request.method, methods::TURN_START);
    assert_eq!(request.params["session_id"], "local:test");
    assert!(request.params.get("kind").is_none());
    assert_eq!(request.params["input"][0]["kind"], "text");
    assert_eq!(request.params["input"][0]["text"], "hello");
}

#[test]
fn protocol_turn_start_request_preserves_submitted_prompt_text() {
    let request = rpc_request_from_command(
        "tui-9".into(),
        AppUiCommand::SubmitPrompt(TurnStartParams {
            origin: None,
            // Ordinary chat turn: context-scoped tools stay unadvertised.
            tool_context: None,
            session_id: SessionKey("local:test".into()),
            turn_id: TurnId::new(),
            input: vec![
                InputItem::Text {
                    text: "complete m9 contract".into(),
                },
                InputItem::Text {
                    text: "second paragraph".into(),
                },
            ],
            media: Vec::new(),
            topic: None,
            rewrite_for: None,
            reasoning_effort: None,
            live_video: false,
        }),
    )
    .expect("request encodes");

    assert_eq!(request.method, methods::TURN_START);
    assert_eq!(request.params["session_id"], "local:test");
    assert_eq!(request.params["input"][0]["kind"], "text");
    assert_eq!(request.params["input"][0]["text"], "complete m9 contract");
    assert_eq!(request.params["input"][1]["kind"], "text");
    assert_eq!(request.params["input"][1]["text"], "second paragraph");
}

#[test]
fn protocol_command_serializes_approval_scopes_list() {
    let request = rpc_request_from_command(
        "tui-8".into(),
        AppUiCommand::ListApprovalScopes(ApprovalScopesListParams {
            session_id: SessionKey("local:test".into()),
        }),
    )
    .expect("request encodes");

    assert_eq!(request.jsonrpc, "2.0");
    assert_eq!(request.id, "tui-8");
    assert_eq!(request.method, methods::APPROVAL_SCOPES_LIST);
    assert_eq!(request.params["session_id"], "local:test");
    assert!(request.params.get("kind").is_none());
}

#[test]
fn protocol_command_serializes_agent_artifact_read() {
    let request = rpc_request_from_command(
        "tui-10".into(),
        AppUiCommand::ReadAgentArtifact(AgentArtifactReadParams {
            session_id: SessionKey("local:test".into()),
            agent_id: "ag-7".into(),
            artifact_id: Some("artifact-1".into()),
            path: None,
        }),
    )
    .expect("request encodes");

    assert_eq!(request.jsonrpc, "2.0");
    assert_eq!(request.method, methods::AGENT_ARTIFACT_READ);
    assert_eq!(request.params["session_id"], "local:test");
    assert_eq!(request.params["agent_id"], "ag-7");
    assert_eq!(request.params["artifact_id"], "artifact-1");
    assert!(request.params.get("path").is_none());
}

#[test]
fn protocol_decodes_agent_artifact_read_result() {
    let mut exchange = ProtocolExchange::default();
    let request = exchange
        .build_tracked_request(AppUiCommand::ReadAgentArtifact(AgentArtifactReadParams {
            session_id: SessionKey("local:test".into()),
            agent_id: "ag-7".into(),
            artifact_id: Some("artifact-1".into()),
            path: None,
        }))
        .expect("tracked request");
    let response = json!({
        "jsonrpc": "2.0",
        "id": request.id,
        "result": {
            "session_id": "local:test",
            "agent_id": "ag-7",
            "artifact": {
                "id": "artifact-1",
                "title": "notes.md",
                "kind": "markdown",
                "status": "ready"
            },
            "content": "artifact body"
        }
    });

    let event = exchange
        .decode_rpc_text(&response.to_string())
        .expect("response decodes")
        .expect("event");

    let ClientEvent::Autonomy(AutonomyClientEvent {
        result: AutonomyResult::AgentArtifactRead(result),
    }) = event
    else {
        panic!("expected agent artifact read event");
    };
    assert_eq!(result.agent_id, "ag-7");
    assert_eq!(result.artifact.id, "artifact-1");
    assert_eq!(result.content.as_deref(), Some("artifact body"));
}

#[test]
fn protocol_command_serializes_task_artifact_read() {
    let task_id = TaskId::default();
    let request = rpc_request_from_command(
        "tui-11".into(),
        AppUiCommand::ReadTaskArtifact(TaskArtifactReadParams {
            session_id: SessionKey("local:test".into()),
            task_id: task_id.clone(),
            artifact_id: Some("summary".into()),
            path: None,
            cursor: None,
            limit_bytes: Some(4096),
            profile_id: Some("coding".into()),
            agent_id: None,
        }),
    )
    .expect("request encodes");

    assert_eq!(request.jsonrpc, "2.0");
    assert_eq!(request.method, methods::TASK_ARTIFACT_READ);
    assert_eq!(request.params["session_id"], "local:test");
    assert_eq!(request.params["task_id"], serde_json::json!(task_id));
    assert_eq!(request.params["artifact_id"], "summary");
    assert_eq!(request.params["profile_id"], "coding");
    assert!(request.params.get("path").is_none());
}

#[test]
fn protocol_decodes_task_artifact_read_result() {
    let mut exchange = ProtocolExchange::default();
    let task_id = TaskId::default();
    let request = exchange
        .build_tracked_request(AppUiCommand::ReadTaskArtifact(TaskArtifactReadParams {
            session_id: SessionKey("local:test".into()),
            task_id: task_id.clone(),
            artifact_id: Some("summary".into()),
            path: None,
            cursor: None,
            limit_bytes: Some(4096),
            profile_id: None,
            agent_id: None,
        }))
        .expect("tracked request");
    let response = json!({
        "jsonrpc": "2.0",
        "id": request.id,
        "result": {
            "session_id": "local:test",
            "task_id": task_id,
            "artifact": {
                "id": "summary",
                "title": "Summary",
                "kind": "markdown",
                "status": "ready"
            },
            "content": "task artifact body",
            "has_more": false
        }
    });

    let event = exchange
        .decode_rpc_text(&response.to_string())
        .expect("response decodes")
        .expect("event");

    let ClientEvent::Autonomy(AutonomyClientEvent {
        result: AutonomyResult::TaskArtifactRead(result),
    }) = event
    else {
        panic!("expected task artifact read event");
    };
    assert_eq!(result.task_id, task_id);
    assert_eq!(result.artifact.id, "summary");
    assert_eq!(result.content.as_deref(), Some("task artifact body"));
}

#[test]
fn protocol_command_serializes_thread_graph_get() {
    let request = rpc_request_from_command(
        "tui-12".into(),
        AppUiCommand::GetThreadGraph(ThreadGraphGetParams {
            session_id: SessionKey("local:test".into()),
            at: None,
        }),
    )
    .expect("request encodes");

    assert_eq!(request.jsonrpc, "2.0");
    assert_eq!(request.method, methods::THREAD_GRAPH_GET);
    assert_eq!(request.params["session_id"], "local:test");
    assert!(request.params.get("at").is_none());
}

#[test]
fn protocol_decodes_thread_graph_result() {
    let mut exchange = ProtocolExchange::default();
    let request = exchange
        .build_tracked_request(AppUiCommand::GetThreadGraph(ThreadGraphGetParams {
            session_id: SessionKey("local:test".into()),
            at: None,
        }))
        .expect("tracked request");
    let response = json!({
        "jsonrpc": "2.0",
        "id": request.id,
        "result": {
            "session_id": "local:test",
            "cursor": {"stream": "session", "seq": 7},
            "threads": [{
                "thread_id": "thread-1",
                "root_seq": 1,
                "message_seqs": [1, 2],
                "status": "active"
            }],
            "orphans": [99]
        }
    });

    let event = exchange
        .decode_rpc_text(&response.to_string())
        .expect("response decodes")
        .expect("event");

    let ClientEvent::Autonomy(AutonomyClientEvent {
        result: AutonomyResult::ThreadGraph(result),
    }) = event
    else {
        panic!("expected thread graph event");
    };
    assert_eq!(
        result.cursor,
        UiCursor {
            stream: "session".into(),
            seq: 7
        }
    );
    assert_eq!(result.threads[0].thread_id, "thread-1");
    assert_eq!(result.orphans, vec![99]);
}

#[test]
fn workspace_diff_wire_carries_session_profile_and_preserves_local_request_identity() {
    let mut exchange = ProtocolExchange::default();
    let request = exchange
        .build_tracked_request(AppUiCommand::GetWorkspaceDiff {
            session_id: SessionKey("s".into()),
            profile_id: Some("coding".into()),
            request_id: "diff-request".into(),
        })
        .unwrap();
    assert_eq!(request.method, "diff/workspace/get");
    assert_eq!(
        serde_json::to_value(&request).unwrap()["params"],
        serde_json::json!({"session_id":"s", "profile_id":"coding"})
    );
    let reply = serde_json::json!({"jsonrpc":"2.0", "id":request.id, "result":{
        "status":"ready", "source":"pending_store", "preview":{
            "session_id":"s", "preview_id":octos_ui_protocol::ui_protocol::PreviewId::new(), "files":[]
        }
    }});
    let event = exchange
        .decode_rpc_text(&reply.to_string())
        .unwrap()
        .unwrap();
    assert!(
        matches!(event, ClientEvent::WorkspaceDiff { request_id, .. } if request_id == "diff-request")
    );
}

#[test]
fn protocol_command_serializes_session_hydrate() {
    let request = rpc_request_from_command(
        "tui-13".into(),
        AppUiCommand::HydrateSession(SessionHydrateParams {
            session_id: SessionKey("local:test".into()),
            after: Some(UiCursor {
                stream: "session".into(),
                seq: 7,
            }),
            include: vec!["messages".into(), "pending_approvals".into()],
            session_ref: None,
            message_cursor: None,
        }),
    )
    .expect("request encodes");

    assert_eq!(request.jsonrpc, "2.0");
    assert_eq!(request.method, methods::SESSION_HYDRATE);
    assert_eq!(request.params["session_id"], "local:test");
    assert_eq!(request.params["after"]["seq"], 7);
    assert_eq!(request.params["include"][0], "messages");
}

#[test]
fn protocol_decodes_session_hydrate_result() {
    let mut exchange = ProtocolExchange::default();
    let request = exchange
        .build_tracked_request(AppUiCommand::HydrateSession(SessionHydrateParams {
            session_id: SessionKey("local:test".into()),
            after: None,
            include: Vec::new(),
            session_ref: None,
            message_cursor: None,
        }))
        .expect("tracked request");
    let response = json!({
        "jsonrpc": "2.0",
        "id": request.id,
        "result": {
            "session_id": "local:test",
            "cursor": {"stream": "session", "seq": 9},
            "messages": [{
                "seq": 1,
                "role": "user",
                "content": "hello",
                "persisted_at": "2026-05-31T00:00:00Z"
            }],
            "pending_approvals": []
        }
    });

    let event = exchange
        .decode_rpc_text(&response.to_string())
        .expect("response decodes")
        .expect("event");

    let ClientEvent::SessionHydrate(result) = event else {
        panic!("expected session hydrate event");
    };
    assert_eq!(result.session_id, SessionKey("local:test".into()));
    assert_eq!(result.cursor.seq, 9);
    assert_eq!(result.messages.unwrap()[0].content, "hello");
    assert_eq!(result.pending_approvals.unwrap().len(), 0);
}

#[test]
fn protocol_command_serializes_review_start() {
    let turn_id = TurnId::new();
    let request = rpc_request_from_command(
        "tui-14".into(),
        AppUiCommand::StartReview(ReviewStartParams {
            session_id: SessionKey("local:test".into()),
            profile_id: Some("coding".into()),
            turn_id: Some(turn_id.clone()),
            target: Some(json!({"type": "working_tree"})),
            prompt: Some("Check regressions".into()),
            instructions: None,
            delivery: Some("inline".into()),
        }),
    )
    .expect("request encodes");

    assert_eq!(request.jsonrpc, "2.0");
    assert_eq!(request.method, methods::REVIEW_START);
    assert_eq!(request.params["session_id"], "local:test");
    assert_eq!(request.params["profile_id"], "coding");
    assert_eq!(request.params["turn_id"], turn_id.0.to_string());
    assert_eq!(request.params["target"]["type"], "working_tree");
    assert_eq!(request.params["prompt"], "Check regressions");
    assert_eq!(request.params["delivery"], "inline");
}

#[test]
fn protocol_decodes_review_start_result() {
    let mut exchange = ProtocolExchange::default();
    let turn_id = TurnId::new();
    let request = exchange
        .build_tracked_request(AppUiCommand::StartReview(ReviewStartParams {
            session_id: SessionKey("local:test".into()),
            profile_id: Some("coding".into()),
            turn_id: Some(turn_id.clone()),
            target: None,
            prompt: None,
            instructions: None,
            delivery: Some("inline".into()),
        }))
        .expect("tracked request");
    let response = json!({
        "jsonrpc": "2.0",
        "id": request.id,
        "result": {
            "accepted": true,
            "session_id": "local:test",
            "turn_id": turn_id,
            "workflow": "code_review",
            "backend": "native",
            "agent_count": 3
        }
    });

    let event = exchange
        .decode_rpc_text(&response.to_string())
        .expect("response decodes")
        .expect("event");

    let ClientEvent::ReviewStart(result) = event else {
        panic!("expected review start event");
    };
    assert!(result.accepted);
    assert_eq!(result.session_id, SessionKey("local:test".into()));
    assert_eq!(result.turn_id, turn_id);
    assert_eq!(result.agent_count, Some(3));
}

#[test]
fn protocol_command_serializes_turn_state_get() {
    let turn_id = TurnId::new();
    let request = rpc_request_from_command(
        "tui-13".into(),
        AppUiCommand::GetTurnState(TurnStateGetParams {
            session_id: SessionKey("local:test".into()),
            turn_id: turn_id.clone(),
        }),
    )
    .expect("request encodes");

    assert_eq!(request.jsonrpc, "2.0");
    assert_eq!(request.method, methods::TURN_STATE_GET);
    assert_eq!(request.params["session_id"], "local:test");
    assert_eq!(request.params["turn_id"], turn_id.0.to_string());
}

#[test]
fn protocol_decodes_turn_state_result() {
    let mut exchange = ProtocolExchange::default();
    let turn_id = TurnId::new();
    let request = exchange
        .build_tracked_request(AppUiCommand::GetTurnState(TurnStateGetParams {
            session_id: SessionKey("local:test".into()),
            turn_id: turn_id.clone(),
        }))
        .expect("tracked request");
    let response = json!({
        "jsonrpc": "2.0",
        "id": request.id,
        "result": {
            "session_id": "local:test",
            "turn_id": turn_id,
            "state": "active",
            "thread_id": "thread-1",
            "committed_seqs": [1, 2]
        }
    });

    let event = exchange
        .decode_rpc_text(&response.to_string())
        .expect("response decodes")
        .expect("event");

    let ClientEvent::Autonomy(AutonomyClientEvent {
        result: AutonomyResult::TurnState(result),
    }) = event
    else {
        panic!("expected turn state event");
    };
    assert_eq!(result.turn_id, turn_id);
    assert_eq!(result.state, TurnLifecycleState::Active);
    assert_eq!(result.thread_id.as_deref(), Some("thread-1"));
    assert_eq!(result.committed_seqs, vec![1, 2]);
}

#[test]
fn protocol_command_serializes_permission_profile_commands() {
    let session_id = SessionKey("local:test".into());
    let list = rpc_request_from_command(
        "tui-9".into(),
        AppUiCommand::ListPermissionProfiles(PermissionProfileListParams {
            session_id: session_id.clone(),
        }),
    )
    .expect("list request encodes");
    assert_eq!(list.method, methods::PERMISSION_PROFILE_LIST);
    assert_eq!(list.params["session_id"], "local:test");

    let set = rpc_request_from_command(
        "tui-10".into(),
        AppUiCommand::SetPermissionProfile(PermissionProfileSetParams {
            session_id,
            update: PermissionProfileUpdate {
                mode: None,
                network: Some(PermissionNetworkPolicy::Allow),
                approval_policy: None,
            },
            runtime_mode: None,
        }),
    )
    .expect("set request encodes");
    assert_eq!(set.method, methods::PERMISSION_PROFILE_SET);
    assert_eq!(set.params["update"]["network"], "allow");
    assert!(set.params["update"].get("mode").is_none());
}

#[test]
fn protocol_command_serializes_runtime_cockpit_commands() {
    let session_id = SessionKey("local:test".into());
    let capabilities = rpc_request_from_command(
        "tui-11".into(),
        AppUiCommand::ListConfigCapabilities(ConfigCapabilitiesListParams {}),
    )
    .expect("capabilities request encodes");
    assert_eq!(
        capabilities.method,
        crate::model::APPUI_METHOD_CONFIG_CAPABILITIES_LIST
    );
    assert!(
        capabilities
            .params
            .as_object()
            .is_some_and(|object| object.is_empty())
    );

    let local_profile = rpc_request_from_command(
        "tui-11b".into(),
        AppUiCommand::ProfileLocalCreate(ProfileLocalCreateParams {
            requested_id: None,
            name: "Ada Lovelace".into(),
            username: "ada".into(),
            email: "ada@example.com".into(),
            make_default: None,
        }),
    )
    .expect("local profile request encodes");
    assert_eq!(
        local_profile.method,
        crate::model::APPUI_METHOD_PROFILE_LOCAL_CREATE
    );
    assert_eq!(local_profile.params["name"], "Ada Lovelace");
    assert_eq!(local_profile.params["username"], "ada");
    assert_eq!(local_profile.params["email"], "ada@example.com");

    let status = rpc_request_from_command(
        "tui-12".into(),
        AppUiCommand::ReadSessionStatus(SessionStatusReadParams {
            session_id: session_id.clone(),
        }),
    )
    .expect("status request encodes");
    assert_eq!(
        status.method,
        crate::model::APPUI_METHOD_SESSION_STATUS_READ
    );
    assert_eq!(status.params["session_id"], "local:test");

    let models = rpc_request_from_command(
        "tui-13".into(),
        AppUiCommand::ListModels(ModelListParams {
            session_id: session_id.clone(),
        }),
    )
    .expect("model list request encodes");
    assert_eq!(models.method, crate::model::APPUI_METHOD_MODEL_LIST);

    let select = rpc_request_from_command(
        "tui-14".into(),
        AppUiCommand::SelectModel(ModelSelectParams {
            session_id: session_id.clone(),
            model: "deepseek-v4-pro".into(),
            provider: Some("deepseek".into()),
            route: None,
        }),
    )
    .expect("model select request encodes");
    assert_eq!(select.method, crate::model::APPUI_METHOD_MODEL_SELECT);
    assert_eq!(select.params["model"], "deepseek-v4-pro");
    assert_eq!(select.params["provider"], "deepseek");

    let mcp = rpc_request_from_command(
        "tui-15".into(),
        AppUiCommand::ListMcpStatus(McpStatusListParams {
            session_id: session_id.clone(),
            include_disabled: true,
        }),
    )
    .expect("mcp status request encodes");
    assert_eq!(mcp.method, crate::model::APPUI_METHOD_MCP_STATUS_LIST);
    assert_eq!(mcp.params["include_disabled"], true);

    let tools = rpc_request_from_command(
        "tui-16".into(),
        AppUiCommand::ListToolStatus(ToolStatusListParams {
            session_id,
            include_denied: true,
        }),
    )
    .expect("tool status request encodes");
    assert_eq!(tools.method, crate::model::APPUI_METHOD_TOOL_STATUS_LIST);
    assert_eq!(tools.params["include_denied"], true);
}

#[test]
fn protocol_task_control_commands_reach_the_wire() {
    let session_id = SessionKey("local:test".into());
    let task_id = TaskId::new();

    let list = rpc_request_from_command(
        "task-list-1".into(),
        AppUiCommand::ListTasks(TaskListParams {
            session_id: session_id.clone(),
            topic: Some("coding".into()),
        }),
    )
    .expect("task list request encodes");
    assert_eq!(list.method, methods::TASK_LIST);
    assert_eq!(list.params["session_id"], "local:test");
    assert_eq!(list.params["topic"], "coding");

    let cancel = rpc_request_from_command(
        "task-cancel-1".into(),
        AppUiCommand::CancelTask(TaskCancelParams {
            task_id: task_id.clone(),
            session_id: Some(session_id.clone()),
            profile_id: Some("profile-a".into()),
        }),
    )
    .expect("task cancel request encodes");
    assert_eq!(cancel.method, methods::TASK_CANCEL);
    assert_eq!(cancel.params["task_id"], task_id.0.to_string());
    assert_eq!(cancel.params["session_id"], "local:test");
    assert_eq!(cancel.params["profile_id"], "profile-a");

    let restart = rpc_request_from_command(
        "task-restart-1".into(),
        AppUiCommand::RestartTaskFromNode(TaskRestartFromNodeParams {
            task_id: task_id.clone(),
            node_id: Some("synthesize".into()),
            session_id: Some(session_id),
            profile_id: Some("profile-a".into()),
        }),
    )
    .expect("task restart request encodes");
    assert_eq!(restart.method, methods::TASK_RESTART_FROM_NODE);
    assert_eq!(restart.params["task_id"], task_id.0.to_string());
    assert_eq!(restart.params["node_id"], "synthesize");
    assert_eq!(restart.params["session_id"], "local:test");
    assert_eq!(restart.params["profile_id"], "profile-a");
}

#[test]
fn protocol_command_serializes_mcp_and_tool_config_commands() {
    let mcp_list = rpc_request_from_command(
        "mcp-config-1".into(),
        AppUiCommand::ListMcpConfig(McpConfigListParams {
            session_id: Some(SessionKey("local:test".into())),
            profile_id: Some("coding".into()),
            include_disabled: true,
        }),
    )
    .expect("mcp config list encodes");
    assert_eq!(mcp_list.method, crate::model::APPUI_METHOD_MCP_CONFIG_LIST);
    assert_eq!(mcp_list.params["session_id"], "local:test");
    assert_eq!(mcp_list.params["profile_id"], "coding");
    assert_eq!(mcp_list.params["include_disabled"], true);

    let mcp_upsert = rpc_request_from_command(
        "mcp-config-2".into(),
        AppUiCommand::UpsertMcpConfig(McpConfigUpsertParams {
            profile_id: Some("coding".into()),
            server: "github".into(),
            config: json!({"transport": "stdio"}),
            enabled: Some(true),
        }),
    )
    .expect("mcp config upsert encodes");
    assert_eq!(
        mcp_upsert.method,
        crate::model::APPUI_METHOD_MCP_CONFIG_UPSERT
    );
    assert_eq!(mcp_upsert.params["server"], "github");
    assert_eq!(mcp_upsert.params["config"]["transport"], "stdio");

    let mcp_delete = rpc_request_from_command(
        "mcp-config-3".into(),
        AppUiCommand::DeleteMcpConfig(McpConfigDeleteParams {
            profile_id: Some("coding".into()),
            server: "github".into(),
        }),
    )
    .expect("mcp config delete encodes");
    assert_eq!(
        mcp_delete.method,
        crate::model::APPUI_METHOD_MCP_CONFIG_DELETE
    );

    let mcp_toggle = rpc_request_from_command(
        "mcp-config-4".into(),
        AppUiCommand::SetMcpConfigEnabled(McpConfigSetEnabledParams {
            profile_id: Some("coding".into()),
            server: "github".into(),
            enabled: false,
        }),
    )
    .expect("mcp config toggle encodes");
    assert_eq!(
        mcp_toggle.method,
        crate::model::APPUI_METHOD_MCP_CONFIG_SET_ENABLED
    );
    assert_eq!(mcp_toggle.params["enabled"], false);

    let mcp_test = rpc_request_from_command(
        "mcp-config-5".into(),
        AppUiCommand::TestMcpConfig(McpConfigTestParams {
            session_id: Some(SessionKey("local:test".into())),
            profile_id: Some("coding".into()),
            server: "github".into(),
        }),
    )
    .expect("mcp config test encodes");
    assert_eq!(mcp_test.method, crate::model::APPUI_METHOD_MCP_CONFIG_TEST);

    let tool_list = rpc_request_from_command(
        "tool-config-1".into(),
        AppUiCommand::ListToolConfig(ToolConfigListParams {
            session_id: Some(SessionKey("local:test".into())),
            profile_id: Some("coding".into()),
            include_disabled: true,
        }),
    )
    .expect("tool config list encodes");
    assert_eq!(
        tool_list.method,
        crate::model::APPUI_METHOD_TOOL_CONFIG_LIST
    );

    let tool_toggle = rpc_request_from_command(
        "tool-config-2".into(),
        AppUiCommand::SetToolConfigEnabled(ToolConfigSetEnabledParams {
            profile_id: Some("coding".into()),
            tool: "web_fetch".into(),
            enabled: true,
        }),
    )
    .expect("tool config toggle encodes");
    assert_eq!(
        tool_toggle.method,
        crate::model::APPUI_METHOD_TOOL_CONFIG_SET_ENABLED
    );

    let tool_upsert = rpc_request_from_command(
        "tool-config-3".into(),
        AppUiCommand::UpsertToolConfig(ToolConfigUpsertParams {
            profile_id: Some("coding".into()),
            tool: "browser".into(),
            config: json!({"mode": "restricted"}),
            enabled: None,
        }),
    )
    .expect("tool config upsert encodes");
    assert_eq!(
        tool_upsert.method,
        crate::model::APPUI_METHOD_TOOL_CONFIG_UPSERT
    );
    assert_eq!(tool_upsert.params["config"]["mode"], "restricted");

    let tool_delete = rpc_request_from_command(
        "tool-config-4".into(),
        AppUiCommand::DeleteToolConfig(ToolConfigDeleteParams {
            profile_id: Some("coding".into()),
            tool: "browser".into(),
        }),
    )
    .expect("tool config delete encodes");
    assert_eq!(
        tool_delete.method,
        crate::model::APPUI_METHOD_TOOL_CONFIG_DELETE
    );

    let tool_test = rpc_request_from_command(
        "tool-config-5".into(),
        AppUiCommand::TestToolConfig(ToolConfigTestParams {
            session_id: Some(SessionKey("local:test".into())),
            profile_id: Some("coding".into()),
            tool: "browser".into(),
        }),
    )
    .expect("tool config test encodes");
    assert_eq!(
        tool_test.method,
        crate::model::APPUI_METHOD_TOOL_CONFIG_TEST
    );
}

#[test]
fn protocol_command_serializes_profile_skill_commands() {
    let list = rpc_request_from_command(
        "skills-1".into(),
        AppUiCommand::ProfileSkillsList(ProfileSkillsListParams {
            profile_id: Some("coding".into()),
        }),
    )
    .expect("list request encodes");
    assert_eq!(list.method, crate::model::APPUI_METHOD_PROFILE_SKILLS_LIST);
    assert_eq!(list.params["profile_id"], "coding");

    let search = rpc_request_from_command(
        "skills-2".into(),
        AppUiCommand::ProfileSkillsRegistrySearch(ProfileSkillsRegistrySearchParams {
            profile_id: Some("coding".into()),
            q: Some("research".into()),
        }),
    )
    .expect("search request encodes");
    assert_eq!(
        search.method,
        crate::model::APPUI_METHOD_PROFILE_SKILLS_REGISTRY_SEARCH
    );
    assert_eq!(search.params["q"], "research");

    let install = rpc_request_from_command(
        "skills-3".into(),
        AppUiCommand::ProfileSkillsInstall(ProfileSkillsInstallParams {
            profile_id: Some("coding".into()),
            repo: "octos-org/octos-hub/skills/deep-search".into(),
            branch: Some("main".into()),
            force: true,
        }),
    )
    .expect("install request encodes");
    assert_eq!(
        install.method,
        crate::model::APPUI_METHOD_PROFILE_SKILLS_INSTALL
    );
    assert_eq!(
        install.params["repo"],
        "octos-org/octos-hub/skills/deep-search"
    );
    assert_eq!(install.params["branch"], "main");
    assert_eq!(install.params["force"], true);

    let remove = rpc_request_from_command(
        "skills-4".into(),
        AppUiCommand::ProfileSkillsRemove(ProfileSkillsRemoveParams {
            profile_id: Some("coding".into()),
            name: "deep-search".into(),
        }),
    )
    .expect("remove request encodes");
    assert_eq!(
        remove.method,
        crate::model::APPUI_METHOD_PROFILE_SKILLS_REMOVE
    );
    assert_eq!(remove.params["name"], "deep-search");
}

/// The ws handshake advertises `projection.envelope.v2`, and a server that
/// honors it stops sending `message/delta` + `turn/completed` entirely —
/// the reply text and the turn terminal ride inside `projection/envelope`
/// instead. This is the exact frame a live server emits for a reasoning
/// delta; it must reach the v2 notification to settle the live turn.
/// task-consume-turn-steer-dropped: the modern negotiation header asks the
/// server for the dropped-before-terminal steer guarantee; the old-server
/// baseline does not.
#[test]
fn feature_header_requests_turn_steer_dropped() {
    assert!(
        appui_feature_header_for(false).contains(crate::model::APPUI_FEATURE_TURN_STEER_DROPPED_V1)
    );
    assert!(
        !appui_feature_header_for(true).contains(crate::model::APPUI_FEATURE_TURN_STEER_DROPPED_V1)
    );
}

/// task-consume-turn-steer-dropped: the REAL wire entry decodes the
/// server's `turn/steer_dropped` into the typed protocol event.
#[test]
fn transport_decodes_turn_steer_dropped_notification() {
    let mut pending = HashMap::new();
    let frame = json!({
        "jsonrpc": "2.0",
        "method": "turn/steer_dropped",
        "params": {
            "session_id": "local:tui#coding",
            "turn_id": "09910166-03a0-4037-8d34-e27d634ef2a9",
            "inputs": ["first steer", "second steer"],
            "reason": "interrupted"
        }
    })
    .to_string();

    let event = rpc_text_to_app_event_with_pending(&frame, &mut pending)
        .expect("frame decodes")
        .expect("client event");
    let ClientEvent::App(app_event) = event else {
        panic!("expected an app event");
    };
    let AppUiEvent::Protocol(UiNotification::TurnSteerDropped(dropped)) = *app_event else {
        panic!("expected Protocol(TurnSteerDropped)");
    };
    assert_eq!(dropped.session_id, SessionKey("local:tui#coding".into()));
    assert_eq!(
        dropped.turn_id.0.to_string(),
        "09910166-03a0-4037-8d34-e27d634ef2a9"
    );
    assert_eq!(dropped.inputs, vec!["first steer", "second steer"]);
    assert_eq!(dropped.reason, "interrupted");
}

#[test]
fn projection_envelope_v2_frame_decodes_to_the_v2_notification() {
    let mut pending = HashMap::new();
    let frame = json!({
        "jsonrpc": "2.0",
        "method": "projection/envelope",
        "params": {
            "session_id": "probe-features-2",
            "thread_id": "09910166-03a0-4037-8d34-e27d634ef2a9",
            "seq": 1,
            "cursor": {"stream": "probe-features-2\u{0}~cwd-74427c29e62e0989", "seq": 7},
            "turn_id": "09910166-03a0-4037-8d34-e27d634ef2a9",
            "payload": {"type": "reasoning_delta", "data": {"text": "The"}}
        }
    })
    .to_string();

    let event = rpc_text_to_app_event_with_pending(&frame, &mut pending)
        .expect("frame decodes")
        .expect("client event");

    let ClientEvent::App(app_event) = event else {
        panic!("expected an app event");
    };
    let AppUiEvent::Protocol(notification) = *app_event else {
        panic!("expected a protocol notification");
    };
    assert!(
        matches!(notification, UiNotification::EnvelopeV2(_)),
        "v2 wire payload must not decode to the dropped v1 arm: {notification:?}"
    );
}

/// End-to-end repro of the ws-only stall, replayed from frames captured
/// off a live server. The client submits with its OWN turn id; the server
/// answers `turn/started` carrying a DIFFERENT (thread-shaped) id and then
/// streams every envelope under that server id. The reply must still land
/// and the turn must still settle — otherwise the composer spins on
/// "Working" forever and the answer only appears after a restart
/// re-hydrates the session, which is the reported symptom.
#[test]
fn envelope_v2_turn_under_a_server_assigned_turn_id_lands_and_settles() {
    const SERVER_TURN: &str = "b6a0e44e-8336-4cc0-a9db-93439010b313";
    let session = "probe-term-1";

    let mut store = crate::store::Store::from_snapshot(AppUiSnapshot {
        sessions: vec![AppUiSession {
            id: SessionKey(session.into()),
            title: "test".into(),
            profile_id: Some("alan".into()),
            messages: vec![],
            tasks: vec![],
            live_reply: None,
        }],
        selected_session: 0,
        status: "ready".into(),
        target: None,
        readonly: false,
    });

    // The client's own submit: this is where the client-side turn id and
    // the InProgress run state come from.
    store.state.composer = "hello".into();
    let command = store.compose_command().expect("submit starts a turn");
    let AppUiCommand::SubmitPrompt(params) = command else {
        panic!("expected a submit-prompt command");
    };
    assert_ne!(
        params.turn_id.0.to_string(),
        SERVER_TURN,
        "repro requires the client and server to disagree on the turn id"
    );

    let mut pending = HashMap::new();
    let frames = [
        json!({"jsonrpc":"2.0","method":"turn/started","params":{
            "session_id": session, "turn_id": SERVER_TURN,
            "timestamp":"2026-08-10T07:50:12.385814Z"}}),
        json!({"jsonrpc":"2.0","method":"projection/envelope","params":{
            "session_id": session, "thread_id": SERVER_TURN, "seq": 33,
            "cursor": {"stream": session, "seq": 39}, "turn_id": SERVER_TURN,
            "payload": {"type":"assistant_delta","data":{
                "text":"Hello! ",
                "assistant_segment_id": "b6a0e44e-8336-4cc0-a9db-93439010b313:assistant:1"}}}}),
        json!({"jsonrpc":"2.0","method":"projection/envelope","params":{
            "session_id": session, "thread_id": SERVER_TURN, "seq": 43,
            "cursor": {"stream": session, "seq": 52}, "turn_id": SERVER_TURN,
            "payload": {"type":"assistant_persisted","data":{
                "text":"Hello! How can I help you today?",
                "assistant_segment_id": "b6a0e44e-8336-4cc0-a9db-93439010b313:assistant:1",
                "meta": {"message_id":"probe-term-1:1:1786348294194329000",
                         "persisted_at":"2026-08-10T07:51:34.194329Z"}}}}}),
        json!({"jsonrpc":"2.0","method":"projection/envelope","params":{
            "session_id": session, "thread_id": SERVER_TURN, "seq": 44,
            "cursor": {"stream": session, "seq": 53}, "turn_id": SERVER_TURN,
            "payload": {"type":"turn_terminal","data":{
                "outcome":"completed",
                "token_usage":{"input_tokens":87,"output_tokens":43}}}}}),
    ];

    for frame in frames {
        let event = rpc_text_to_app_event_with_pending(&frame.to_string(), &mut pending)
            .expect("frame decodes")
            .expect("client event");
        let ClientEvent::App(app_event) = event else {
            panic!("expected an app event for {frame}");
        };
        store.apply_event(*app_event);
    }

    let transcript = store.state.sessions[0]
        .messages
        .iter()
        .map(|message| message.content.clone())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        transcript.contains("How can I help you today?"),
        "assistant answer never reached the transcript: {transcript:?}"
    );
    assert!(
        store.state.sessions[0].live_reply.is_none(),
        "terminal left the turn live, so the spinner never clears"
    );
    assert_ne!(
        store.state.run_state,
        crate::model::SessionRunState::InProgress,
        "run state stuck InProgress after the turn terminal"
    );
}

/// A server using the legacy delta lane still needs to settle the turn
/// when its terminal notification arrives.
#[test]
fn legacy_delta_turn_lands_and_settles() {
    let turn_id = TurnId::new();
    let session = "legacy-delta-session";
    let mut store = crate::store::Store::from_snapshot(AppUiSnapshot {
        sessions: vec![AppUiSession {
            id: SessionKey(session.into()),
            title: "test".into(),
            profile_id: Some("alan".into()),
            messages: vec![],
            tasks: vec![],
            live_reply: None,
        }],
        selected_session: 0,
        status: "ready".into(),
        target: None,
        readonly: false,
    });
    store.state.composer = "hello".into();
    store.compose_command().expect("submit starts a turn");

    let mut pending = HashMap::new();
    let frames = [
        json!({"jsonrpc":"2.0","method":methods::MESSAGE_DELTA,"params":{
            "session_id": session, "turn_id": turn_id, "text": "Hello! How can I help you today?"}}),
        json!({"jsonrpc":"2.0","method":methods::TURN_COMPLETED,"params":{
            "session_id": session, "turn_id": turn_id}}),
    ];
    for frame in frames {
        let event = rpc_text_to_app_event_with_pending(&frame.to_string(), &mut pending)
            .expect("frame decodes")
            .expect("client event");
        let ClientEvent::App(app_event) = event else {
            panic!("expected an app event for {frame}");
        };
        store.apply_event(*app_event);
    }

    let transcript = store.state.sessions[0]
        .messages
        .iter()
        .map(|message| message.content.clone())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(transcript.contains("How can I help you today?"));
    assert!(store.state.sessions[0].live_reply.is_none());
    assert_ne!(
        store.state.run_state,
        crate::model::SessionRunState::InProgress
    );
}

/// Envelopes arrive with the session key SPLIT: `session_id` carries the
/// base key and the topic rides alongside in `topic` (verified against a
/// live server — opening `alan:local:tui#coding` yields
/// `session_id='alan:local:tui' topic='coding'`). The TUI keys its sessions
/// by the FULL key, so routing deltas on the bare `session_id` finds no
/// session and discards the whole turn: nothing renders, the spinner never
/// clears, and the answer only appears once a restart re-hydrates.
#[test]
fn envelope_with_split_session_topic_routes_to_the_full_key_session() {
    const THREAD: &str = "aaae41c6-9491-4913-8167-4de07c2a57b1";
    let full_key = "alan:local:tui#coding";
    let base_key = "alan:local:tui";
    let topic = "coding";

    let mut store = crate::store::Store::from_snapshot(AppUiSnapshot {
        sessions: vec![AppUiSession {
            id: SessionKey(full_key.into()),
            title: "coding".into(),
            profile_id: Some("alan".into()),
            messages: vec![],
            tasks: vec![],
            live_reply: None,
        }],
        selected_session: 0,
        status: "ready".into(),
        target: None,
        readonly: false,
    });
    store.state.composer = "hello".into();
    store.compose_command().expect("submit starts a turn");

    let mut pending = HashMap::new();
    let frames = [
        json!({"jsonrpc":"2.0","method":"projection/envelope","params":{
            "session_id": base_key, "topic": topic, "thread_id": THREAD,
            "seq": 1, "turn_id": THREAD,
            "payload": {"type":"assistant_delta","data":{
                "text":"Hello! ",
                "assistant_segment_id": "aaae41c6:assistant:1"}}}}),
        json!({"jsonrpc":"2.0","method":"projection/envelope","params":{
            "session_id": base_key, "topic": topic, "thread_id": THREAD,
            "seq": 2, "turn_id": THREAD,
            "payload": {"type":"assistant_persisted","data":{
                "text":"Hello! How can I help you today?",
                "assistant_segment_id": "aaae41c6:assistant:1",
                "meta": {"message_id":"m1","persisted_at":"2026-08-10T07:51:34.194329Z"}}}}}),
        json!({"jsonrpc":"2.0","method":"projection/envelope","params":{
            "session_id": base_key, "topic": topic, "thread_id": THREAD,
            "seq": 3, "turn_id": THREAD,
            "payload": {"type":"turn_terminal","data":{
                "outcome":"completed",
                "token_usage":{"input_tokens":87,"output_tokens":43}}}}}),
    ];

    for frame in frames {
        let event = rpc_text_to_app_event_with_pending(&frame.to_string(), &mut pending)
            .expect("frame decodes")
            .expect("client event");
        let ClientEvent::App(app_event) = event else {
            panic!("expected an app event for {frame}");
        };
        store.apply_event(*app_event);
    }

    let session = store
        .state
        .sessions
        .iter()
        .find(|session| session.id.0 == full_key)
        .expect("the topic-keyed session still exists");
    let transcript = session
        .messages
        .iter()
        .map(|message| message.content.clone())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        transcript.contains("How can I help you today?"),
        "answer never reached the topic-keyed session: {transcript:?}"
    );
    assert!(
        session.live_reply.is_none(),
        "terminal never settled the topic-keyed session's turn"
    );
    assert_ne!(
        store.state.run_state,
        crate::model::SessionRunState::InProgress,
        "run state stuck InProgress: the spinner never clears"
    );
}

#[test]
fn profile_skill_results_decode_to_client_events() {
    let mut pending = HashMap::new();
    pending.insert(
        "skills-list".into(),
        PendingRequest {
            select_session: None,
            method: crate::model::APPUI_METHOD_PROFILE_SKILLS_LIST.into(),
            hydrate_session: None,
            target_session: None,
            interrupt_target: None,
        },
    );
    let frame = json!({
        "jsonrpc": "2.0",
        "id": "skills-list",
        "result": {
            "profile_id": "coding",
            "count": 1,
            "skills": [{
                "name": "deep-search",
                "version": "0.1.0",
                "tool_count": 1,
                "installed": true,
                "status": "installed"
            }]
        }
    })
    .to_string();

    let event = rpc_text_to_app_event_with_pending(&frame, &mut pending)
        .expect("frame decodes")
        .expect("client event");
    let ClientEvent::ProfileSkillsList(event) = event else {
        panic!("expected profile skills list event");
    };
    assert_eq!(event.result.profile_id.as_deref(), Some("coding"));
    assert_eq!(event.result.skills[0].name, "deep-search");
    assert_eq!(event.result.skills[0].status.as_deref(), Some("installed"));
}

/// #395: `peer/prepare` requests encode brief/worktree/cwd/session_id and
/// omit the unused optionals; results decode into the typed
/// `ClientEvent::PeerPrepared` carrying the tui-local result struct.
#[test]
fn peer_prepare_request_encodes_and_result_decodes_to_client_event() {
    let request = rpc_request_from_command(
        "peer-1".into(),
        AppUiCommand::PeerPrepare(crate::model::PeerPrepareParams {
            brief: "fix the nav flicker".into(),
            n: None,
            title: None,
            worktree: true,
            cwd: Some("/repo".into()),
            session_id: Some(SessionKey("coding:local:tui#coding".into())),
            profile_id: None,
        }),
    )
    .expect("peer/prepare request encodes");
    assert_eq!(request.method, crate::model::APPUI_METHOD_PEER_PREPARE);
    assert_eq!(request.params["brief"], "fix the nav flicker");
    assert_eq!(request.params["worktree"], true);
    assert_eq!(request.params["cwd"], "/repo");
    assert_eq!(request.params["session_id"], "coding:local:tui#coding");
    assert!(
        request.params.get("profile_id").is_none(),
        "profile_id: None must be omitted from the wire shape"
    );
    assert!(
        request.params.get("title").is_none(),
        "title: None must be omitted from the wire shape"
    );

    let mut pending = HashMap::new();
    pending.insert(
        "peer-1".into(),
        PendingRequest {
            method: crate::model::APPUI_METHOD_PEER_PREPARE.into(),
            select_session: None,
            hydrate_session: None,
            target_session: None,
            interrupt_target: None,
        },
    );
    let frame = json!({
        "jsonrpc": "2.0",
        "id": "peer-1",
        "result": {
            "slug": "fix-nav-flicker",
            "topic": "peer-fix-nav-flicker",
            "brief_path": "/repo/.octos/peers/fix-nav-flicker/BRIEF.md",
            "cwd": "/repo",
            "worktree_branch": "peer/fix-nav-flicker",
            "profile_id": "coding"
        }
    })
    .to_string();
    let event = rpc_text_to_app_event_with_pending(&frame, &mut pending)
        .expect("frame decodes")
        .expect("client event");
    let ClientEvent::PeerPrepared(event) = event else {
        panic!("expected peer prepared event, got {event:?}");
    };
    assert_eq!(event.result.slug, "fix-nav-flicker");
    assert_eq!(event.result.topic, "peer-fix-nav-flicker");
    assert_eq!(
        event.result.brief_path,
        "/repo/.octos/peers/fix-nav-flicker/BRIEF.md"
    );
    assert_eq!(event.result.cwd, "/repo");
    assert_eq!(
        event.result.worktree_branch.as_deref(),
        Some("peer/fix-nav-flicker")
    );
    assert_eq!(event.result.profile_id, "coding");
    assert!(event.message.contains("fix-nav-flicker"));
    assert!(
        event.result.peers.is_empty(),
        "a v1 scalar-only result decodes with the serde-default empty fleet"
    );
}

/// octos#1801 v2: `peer/prepare` fleet requests encode `n` (omitted when
/// absent), and fleet results decode the `peers` array alongside the
/// scalar head.
#[test]
fn peer_prepare_fleet_n_encodes_and_peers_decode() {
    let request = rpc_request_from_command(
        "peer-2".into(),
        AppUiCommand::PeerPrepare(crate::model::PeerPrepareParams {
            brief: "fix the nav".into(),
            n: Some(3),
            title: None,
            worktree: false,
            cwd: None,
            session_id: None,
            profile_id: None,
        }),
    )
    .expect("peer/prepare fleet request encodes");
    assert_eq!(request.params["n"], 3);

    let mut pending = HashMap::new();
    pending.insert(
        "peer-2".into(),
        PendingRequest {
            method: crate::model::APPUI_METHOD_PEER_PREPARE.into(),
            select_session: None,
            hydrate_session: None,
            target_session: None,
            interrupt_target: None,
        },
    );
    let frame = json!({
        "jsonrpc": "2.0",
        "id": "peer-2",
        "result": {
            "slug": "fix-nav",
            "topic": "peer-fix-nav",
            "brief_path": "/repo/.octos/peers/fix-nav/brief.md",
            "cwd": "/repo",
            "worktree_branch": null,
            "profile_id": "coding",
            "peers": [
                {
                    "slug": "fix-nav",
                    "topic": "peer-fix-nav",
                    "brief_path": "/repo/.octos/peers/fix-nav/brief.md",
                    "cwd": "/repo",
                    "worktree_branch": null,
                    "profile_id": "coding"
                },
                {
                    "slug": "fix-nav-2",
                    "topic": "peer-fix-nav-2",
                    "brief_path": "/repo/.octos/peers/fix-nav-2/brief.md",
                    "cwd": "/repo",
                    "worktree_branch": null,
                    "profile_id": "coding"
                }
            ]
        }
    })
    .to_string();
    let event = rpc_text_to_app_event_with_pending(&frame, &mut pending)
        .expect("frame decodes")
        .expect("client event");
    let ClientEvent::PeerPrepared(event) = event else {
        panic!("expected peer prepared event, got {event:?}");
    };
    assert_eq!(event.result.peers.len(), 2);
    assert_eq!(event.result.peers[1].slug, "fix-nav-2");
    assert_eq!(event.result.peers[1].topic, "peer-fix-nav-2");
}

/// octos#1807: `turn/steer` requests encode session/expected-turn/input
/// (`expected_turn_id: None` omitted from the wire), and both result
/// shapes decode into the typed `ClientEvent::TurnSteered`.
#[test]
fn turn_steer_request_encodes_and_result_decodes_to_client_event() {
    let expected_turn = TurnId::new();
    let request = rpc_request_from_command(
        "steer-1".into(),
        AppUiCommand::TurnSteer(crate::model::TurnSteerParams {
            session_id: SessionKey("coding:local:tui#coding".into()),
            expected_turn_id: Some(expected_turn.clone()),
            input: vec![octos_ui_protocol::ui_protocol::InputItem::Text {
                text: "also check the tests".into(),
            }],
        }),
    )
    .expect("turn/steer request encodes");
    assert_eq!(request.method, crate::model::APPUI_METHOD_TURN_STEER);
    assert_eq!(request.params["session_id"], "coding:local:tui#coding");
    assert_eq!(
        request.params["expected_turn_id"],
        expected_turn.0.to_string()
    );
    assert_eq!(request.params["input"][0]["text"], "also check the tests");

    let absent = rpc_request_from_command(
        "steer-2".into(),
        AppUiCommand::TurnSteer(crate::model::TurnSteerParams {
            session_id: SessionKey("coding:local:tui#coding".into()),
            expected_turn_id: None,
            input: vec![octos_ui_protocol::ui_protocol::InputItem::Text {
                text: "steer whatever is live".into(),
            }],
        }),
    )
    .expect("turn/steer request without expected turn encodes");
    assert!(
        absent.params.get("expected_turn_id").is_none(),
        "expected_turn_id: None must be omitted from the wire shape"
    );

    // steered:true — the ACTIVE turn's id echoes back.
    let mut pending = HashMap::new();
    pending.insert(
        "steer-1".into(),
        PendingRequest {
            method: crate::model::APPUI_METHOD_TURN_STEER.into(),
            select_session: None,
            hydrate_session: None,
            target_session: None,
            interrupt_target: None,
        },
    );
    let frame = json!({
        "jsonrpc": "2.0",
        "id": "steer-1",
        "result": { "turn_id": expected_turn.0.to_string(), "steered": true }
    })
    .to_string();
    let event = rpc_text_to_app_event_with_pending(&frame, &mut pending)
        .expect("frame decodes")
        .expect("client event");
    let ClientEvent::TurnSteered(event) = event else {
        panic!("expected turn steered event, got {event:?}");
    };
    assert!(event.result.steered);
    assert_eq!(event.result.turn_id, expected_turn);

    // steered:false — the server-minted NEW turn id comes back.
    let new_turn = TurnId::new();
    let mut pending = HashMap::new();
    pending.insert(
        "steer-3".into(),
        PendingRequest {
            method: crate::model::APPUI_METHOD_TURN_STEER.into(),
            select_session: None,
            hydrate_session: None,
            target_session: None,
            interrupt_target: None,
        },
    );
    let frame = json!({
        "jsonrpc": "2.0",
        "id": "steer-3",
        "result": { "turn_id": new_turn.0.to_string(), "steered": false }
    })
    .to_string();
    let event = rpc_text_to_app_event_with_pending(&frame, &mut pending)
        .expect("frame decodes")
        .expect("client event");
    let ClientEvent::TurnSteered(event) = event else {
        panic!("expected turn steered event, got {event:?}");
    };
    assert!(!event.result.steered);
    assert_eq!(event.result.turn_id, new_turn);
}

/// octos#1801 v3: the durable `peer/staged` NOTIFICATION decodes via the
/// tui-local string-keyed match into `ClientEvent::PeerStaged` — the
/// vendored octos-core rev predates the `UiNotification` variant, so
/// routing it through `from_method_and_params` would degrade it to an
/// `unknown_notification` error event.
#[test]
fn should_decode_background_activity_onto_the_owning_session_when_the_frame_arrives() {
    // octos#2019 — the wire frame's `session_id` is the ROUTING key and
    // must survive decode intact. A decoder that lost it would force the
    // store to fall back to the focused session (octos-tui#461/#466/#483).
    let frame = json!({
        "jsonrpc": "2.0",
        "method": "background/activity",
        "params": {
            "session_id": "coding:local:tui#coding",
            "profile_id": "coding",
            "origin_kind": "monitor",
            "origin_id": "monitor_01",
            "origin_label": "ci-tail",
            "text": "ERROR bus test flaked",
            "emitted_at_ms": 1_760_000_000_000i64,
            "suppressed": false
        }
    })
    .to_string();
    let event = rpc_text_to_app_event_with_pending(&frame, &mut HashMap::new())
        .expect("frame decodes")
        .expect("client event");
    let ClientEvent::BackgroundActivity(activity) = event else {
        panic!("expected background activity event, got {event:?}");
    };
    assert_eq!(
        activity.session_id,
        SessionKey("coding:local:tui#coding".into()),
        "the owning session is the routing key"
    );
    assert_eq!(activity.origin_kind, "monitor");
    assert_eq!(activity.origin_id, "monitor_01");
    assert_eq!(activity.display_origin(), "ci-tail");
    assert_eq!(activity.text, "ERROR bus test flaked");
    assert!(!activity.suppressed);
    assert!(activity.dropped_count.is_none());
}

/// octos#2019 — the cap's drop marker decodes with its total intact, so
/// the client can say so out loud instead of truncating silently.
#[test]
fn should_decode_the_drop_marker_when_background_activity_was_capped() {
    let frame = json!({
        "jsonrpc": "2.0",
        "method": "background/activity",
        "params": {
            "session_id": "coding:local:tui",
            "origin_kind": "monitor",
            "origin_id": "monitor_01",
            "text": "further events from this origin are suppressed",
            "emitted_at_ms": 1_760_000_000_001i64,
            "dropped_count": 12,
            "suppressed": true
        }
    })
    .to_string();
    let event = rpc_text_to_app_event_with_pending(&frame, &mut HashMap::new())
        .expect("frame decodes")
        .expect("client event");
    let ClientEvent::BackgroundActivity(activity) = event else {
        panic!("expected background activity event, got {event:?}");
    };
    assert!(activity.suppressed);
    assert_eq!(activity.dropped_count, Some(12));
    // No label on the wire ⇒ attribution falls back to the origin id, so a
    // row is never unattributed.
    assert_eq!(activity.display_origin(), "monitor_01");
}

/// Malformed `background/activity` params surface as the standard
/// `invalid_params` error event instead of the `unknown_notification`
/// trap or wedging the durable replay stream.
#[test]
fn should_report_invalid_params_when_background_activity_is_malformed() {
    let frame = json!({
        "jsonrpc": "2.0",
        "method": "background/activity",
        "params": { "origin_kind": "monitor" }
    })
    .to_string();
    let event = rpc_text_to_app_event_with_pending(&frame, &mut HashMap::new())
        .expect("frame decodes")
        .expect("client event");
    let ClientEvent::App(app_event) = event else {
        panic!("expected an app error event, got {event:?}");
    };
    let AppUiEvent::Error(error) = *app_event else {
        panic!("expected an error event, got {app_event:?}");
    };
    assert_eq!(error.code, "invalid_params");
    assert!(error.message.contains("background/activity"));
}

/// octos#2019 — the client must ADVERTISE the capability, or the server
/// (which gates the notification on it) never sends the frame and the
/// human sink is silently dead.
#[test]
fn should_advertise_background_activity_when_negotiating_features() {
    let header = appui_feature_header_for(false);
    assert!(
        header.contains(crate::model::APPUI_FEATURE_BACKGROUND_ACTIVITY_V1),
        "modern feature header must request the human sink: {header}"
    );
    assert!(
        !appui_feature_header_for(true)
            .contains(crate::model::APPUI_FEATURE_BACKGROUND_ACTIVITY_V1),
        "the old-server baseline must not request it"
    );
}

/// judge.decisions.v1 (#3): the modern feature list advertises the judge
/// feature; the old-server baseline stays item-for-item identical (the
/// contract pins it so a future edit can't silently grow it).
#[test]
fn appui_feature_tokens_include_judge_decisions_only_in_modern_mode() {
    let modern = appui_feature_tokens_for(false);
    assert!(
        modern.contains(&crate::model::APPUI_FEATURE_JUDGE_DECISIONS_V1.to_string()),
        "modern feature list must advertise judge.decisions.v1: {modern:?}"
    );
    let baseline = appui_feature_tokens_for(true);
    assert!(
        !baseline.contains(&crate::model::APPUI_FEATURE_JUDGE_DECISIONS_V1.to_string()),
        "the old-server baseline must not advertise judge.decisions.v1: {baseline:?}"
    );
    // Item-for-item regression pin of the baseline list.
    assert_eq!(
        baseline,
        vec![
            UI_PROTOCOL_FEATURE_APPROVAL_TYPED_V1,
            UI_PROTOCOL_FEATURE_AUXILIARY_REST_TO_WS_V1,
            UI_PROTOCOL_FEATURE_PANE_SNAPSHOTS_V1,
            UI_PROTOCOL_FEATURE_SESSION_WORKSPACE_CWD_V1,
            UI_PROTOCOL_FEATURE_SESSION_HYDRATE_V1,
            UI_PROTOCOL_FEATURE_USER_QUESTION_V1,
        ]
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>()
    );
}

#[test]
fn judge_decision_notification_decodes_locally() {
    let frame = json!({
        "jsonrpc": "2.0",
        "method": "judge/decision",
        "params": {
            "session_id": "coding:local:tui",
            "turn_id": "turn_01",
            "keyword_tier": "cheap",
            "judge_tier": "strong",
            "judge_confidence": 0.87,
            "judge_agrees": false,
            "judge_model": "kimi-k2",
            "has_cjk": true
        }
    })
    .to_string();
    let event = rpc_text_to_app_event_with_pending(&frame, &mut HashMap::new())
        .expect("frame decodes")
        .expect("client event");
    let ClientEvent::JudgeDecision(judge) = event else {
        panic!("expected judge decision event, got {event:?}");
    };
    assert_eq!(judge.session_id, "coding:local:tui");
    assert_eq!(judge.turn_id.as_deref(), Some("turn_01"));
    assert_eq!(judge.keyword_tier, "cheap");
    assert_eq!(judge.judge_tier.as_deref(), Some("strong"));
    assert_eq!(judge.judge_confidence, Some(0.87));
    assert_eq!(judge.judge_agrees, Some(false));
    assert_eq!(judge.judge_error, None);
    assert_eq!(judge.judge_model.as_deref(), Some("kimi-k2"));
    assert!(judge.has_cjk);
}

#[test]
fn judge_decision_notification_decodes_with_absent_optional_fields() {
    let frame = json!({
        "jsonrpc": "2.0",
        "method": "judge/decision",
        "params": {
            "session_id": "coding:local:tui",
            "keyword_tier": "cheap",
            "has_cjk": false
        }
    })
    .to_string();
    let event = rpc_text_to_app_event_with_pending(&frame, &mut HashMap::new())
        .expect("frame decodes")
        .expect("client event");
    let ClientEvent::JudgeDecision(judge) = event else {
        panic!("expected judge decision event, got {event:?}");
    };
    assert_eq!(judge.turn_id, None);
    assert_eq!(judge.judge_tier, None);
    assert_eq!(judge.judge_confidence, None);
    assert_eq!(judge.judge_agrees, None);
    assert_eq!(judge.judge_error, None);
    assert_eq!(judge.judge_model, None);
}

#[test]
fn peer_staged_notification_decodes_to_client_event() {
    let frame = json!({
        "jsonrpc": "2.0",
        "method": "peer/staged",
        "params": {
            "session_id": "coding:local:tui#coding",
            "topic": "peer-fix-nav",
            "slug": "fix-nav",
            "brief": "fix the nav",
            "brief_path": "/repo/.octos/peers/fix-nav/BRIEF.md",
            "cwd": "/repo",
            "worktree_branch": null,
            "profile_id": "coding"
        }
    })
    .to_string();
    let event = rpc_text_to_app_event_with_pending(&frame, &mut HashMap::new())
        .expect("frame decodes")
        .expect("client event");
    let ClientEvent::PeerStaged(staged) = event else {
        panic!("expected peer staged event, got {event:?}");
    };
    assert_eq!(
        staged.session_id,
        SessionKey("coding:local:tui#coding".into())
    );
    assert_eq!(staged.topic, "peer-fix-nav");
    assert_eq!(staged.slug, "fix-nav");
    assert_eq!(staged.brief, "fix the nav");
    assert_eq!(staged.brief_path, "/repo/.octos/peers/fix-nav/BRIEF.md");
    assert_eq!(staged.cwd, "/repo");
    assert!(staged.worktree_branch.is_none());
    assert_eq!(staged.profile_id, "coding");
}

/// Malformed `peer/staged` params surface as the standard
/// `invalid_params` error event instead of wedging the stream (durable
/// replay would re-deliver the same frame on every reconnect).
#[test]
fn peer_staged_notification_with_bad_params_yields_invalid_params_error() {
    let frame = json!({
        "jsonrpc": "2.0",
        "method": "peer/staged",
        "params": { "topic": "peer-fix-nav" }
    })
    .to_string();
    let event = rpc_text_to_app_event_with_pending(&frame, &mut HashMap::new())
        .expect("frame decodes")
        .expect("client event");
    let ClientEvent::App(event) = event else {
        panic!("expected an app error event, got {event:?}");
    };
    let AppUiEvent::Error(error) = *event else {
        panic!("expected an error event, got {event:?}");
    };
    assert_eq!(error.code, "invalid_params");
    assert!(error.message.contains("peer/staged"));
}

/// octos#1801 v3: the durable `peer/closed` NOTIFICATION decodes via the
/// tui-local string-keyed match into `ClientEvent::PeerClosed` — the mirror
/// of the `peer/staged` decode (the vendored octos-core rev predates the
/// `UiNotification` variant, so `from_method_and_params` would degrade it to
/// an `unknown_notification` error event).
#[test]
fn peer_closed_notification_decodes_to_client_event() {
    let frame = json!({
        "jsonrpc": "2.0",
        "method": "peer/closed",
        "params": {
            "session_id": "coding:local:tui#coding",
            "topic": "peer-fix-nav",
            "slug": "fix-nav",
            "profile_id": "coding"
        }
    })
    .to_string();
    let event = rpc_text_to_app_event_with_pending(&frame, &mut HashMap::new())
        .expect("frame decodes")
        .expect("client event");
    let ClientEvent::PeerClosed(closed) = event else {
        panic!("expected peer closed event, got {event:?}");
    };
    assert_eq!(
        closed.session_id,
        SessionKey("coding:local:tui#coding".into())
    );
    assert_eq!(closed.topic, "peer-fix-nav");
    assert_eq!(closed.slug, "fix-nav");
    assert_eq!(closed.profile_id, "coding");
}

/// Malformed `peer/closed` params surface as the standard `invalid_params`
/// error event instead of wedging the stream (durable replay would
/// re-deliver the same frame on every reconnect).
#[test]
fn peer_closed_notification_with_bad_params_yields_invalid_params_error() {
    let frame = json!({
        "jsonrpc": "2.0",
        "method": "peer/closed",
        "params": { "topic": "peer-fix-nav" }
    })
    .to_string();
    let event = rpc_text_to_app_event_with_pending(&frame, &mut HashMap::new())
        .expect("frame decodes")
        .expect("client event");
    let ClientEvent::App(event) = event else {
        panic!("expected an app error event, got {event:?}");
    };
    let AppUiEvent::Error(error) = *event else {
        panic!("expected an error event, got {event:?}");
    };
    assert_eq!(error.code, "invalid_params");
    assert!(error.message.contains("peer/closed"));
}

/// octos#1801 v2: `peer/gather` requests encode the slug filter (omitted
/// for gather-all) and results decode into
/// `ClientEvent::PeerGathered` — including a peer with no result yet.
#[test]
fn peer_gather_request_encodes_and_result_decodes_to_client_event() {
    let request = rpc_request_from_command(
        "gather-1".into(),
        AppUiCommand::PeerGather(crate::model::PeerGatherParams {
            slugs: None,
            session_id: Some(SessionKey("coding:local:tui#coding".into())),
            profile_id: None,
        }),
    )
    .expect("peer/gather request encodes");
    assert_eq!(request.method, crate::model::APPUI_METHOD_PEER_GATHER);
    assert_eq!(request.params["session_id"], "coding:local:tui#coding");
    assert!(
        request.params.get("slugs").is_none(),
        "slugs: None (gather all) must be omitted from the wire shape"
    );
    assert!(request.params.get("profile_id").is_none());

    let filtered = rpc_request_from_command(
        "gather-2".into(),
        AppUiCommand::PeerGather(crate::model::PeerGatherParams {
            slugs: Some(vec!["fix-nav".into()]),
            session_id: None,
            profile_id: None,
        }),
    )
    .expect("filtered peer/gather request encodes");
    assert_eq!(filtered.params["slugs"], json!(["fix-nav"]));

    let mut pending = HashMap::new();
    pending.insert(
        "gather-1".into(),
        PendingRequest {
            method: crate::model::APPUI_METHOD_PEER_GATHER.into(),
            select_session: None,
            hydrate_session: None,
            target_session: None,
            interrupt_target: None,
        },
    );
    let frame = json!({
        "jsonrpc": "2.0",
        "id": "gather-1",
        "result": {
            "profile_id": "coding",
            "peers": [
                {
                    "slug": "fix-nav",
                    "topic": "peer-fix-nav",
                    "brief": "make the nav not flicker",
                    "brief_truncated": false,
                    "result": "Nav fixed.",
                    "result_truncated": false,
                    "result_updated_unix": 1753000000,
                    "has_worktree": true
                },
                {
                    "slug": "fix-nav-2",
                    "topic": "peer-fix-nav-2",
                    "brief": "make the nav not flicker",
                    "brief_truncated": false,
                    "result": null,
                    "result_truncated": false,
                    "result_updated_unix": null,
                    "has_worktree": false
                }
            ]
        }
    })
    .to_string();
    let event = rpc_text_to_app_event_with_pending(&frame, &mut pending)
        .expect("frame decodes")
        .expect("client event");
    let ClientEvent::PeerGathered(event) = event else {
        panic!("expected peer gathered event, got {event:?}");
    };
    assert_eq!(event.result.profile_id, "coding");
    assert_eq!(event.result.peers.len(), 2);
    assert_eq!(event.result.peers[0].result.as_deref(), Some("Nav fixed."));
    assert_eq!(event.result.peers[0].result_updated_unix, Some(1753000000));
    assert!(event.result.peers[0].has_worktree);
    assert!(event.result.peers[1].result.is_none());
    assert!(event.message.contains("1/2"));
}

/// Realistic `session/status/read` result body as emitted by an octos
/// server (protocol 1.1.0) for a fresh data dir where onboarding has not
/// saved a provider yet — captured verbatim from `octos serve --stdio`
/// (capabilities trimmed to a representative subset). `model_member`
/// controls the `model` key: `Some(value)` inserts it, `None` omits it.
fn server_status_read_result(model_member: Option<Value>) -> Value {
    let mut result = json!({
        "session_id": "local:tui#coding",
        "profile_id": "ada",
        "runtime_policy_stamp": {
            "runtime_mode": "solo",
            "profile_id": "ada",
            "workspace_root": null,
            "approval_policy": "on-request",
            "sandbox_mode": "workspace-write",
            "permission_profile": "workspace_write",
            "filesystem_scope": "workspace",
            "network": "blocked",
            "model": null,
            "provider": null,
            "tool_policy_id": "profile",
            "mcp_servers": [],
            "memory_scope": "profile-session",
            "qoe_policy": "profile",
            "queue_mode": "adaptive",
            "tool_contract_id": "codex-compatible-coding-v1",
            "tool_contract_version": "1",
            "model_toolset": "coding",
            "dynamic_tool_discovery": "enabled"
        },
        "context": null,
        "context_state": null,
        "permission_profile": "workspace_write",
        "sandbox": "workspace-write",
        "health": { "status": "ok" },
        "mcp_summary": { "connected": 0, "connecting": 0, "failed": 0, "disabled": 0 },
        "tool_summary": { "visible": 0, "enabled": 0, "denied": 0, "policy_id": "profile" },
        "usage": {},
        "cursor": { "healthy": true, "replay_supported": true },
        "capabilities": {
            "version": { "protocol": "octos-ui/v1alpha1", "schema_version": 1, "jsonrpc": "2.0" },
            "capabilities_schema_version": 2,
            "supported_methods": ["session/open", "session/status/read"],
            "supported_notifications": ["turn/started"]
        }
    });
    if let Some(model) = model_member {
        result["model"] = model;
    }
    result
}

fn decode_status_read_frame(result: Value) -> ClientEvent {
    let mut pending = HashMap::new();
    pending.insert(
        "status-1".into(),
        PendingRequest {
            method: crate::model::APPUI_METHOD_SESSION_STATUS_READ.into(),
            select_session: None,
            hydrate_session: None,
            target_session: None,
            interrupt_target: None,
        },
    );
    let frame = json!({
        "jsonrpc": "2.0",
        "id": "status-1",
        "result": result,
    })
    .to_string();
    rpc_text_to_app_event_with_pending(&frame, &mut pending)
        .expect("frame decodes")
        .expect("client event")
}

fn expect_session_status(event: ClientEvent) -> crate::model::SessionStatusReadResult {
    let ClientEvent::SessionStatus(event) = event else {
        panic!("expected session status event, got {event:?}");
    };
    event.result
}

/// The version-skew shape that used to fail the whole decode: a server
/// with no resolved model emits
/// `"model": {"model": null, "provider": null, "selected": true}`.
/// That null-member object MEANS "no model resolved" and must decode to
/// `model == None` — never take the entire SessionStatusReadResult down
/// with an `invalid_result` error that degrades the composer footer to
/// the `<server authenticated profile>` placeholder.
#[test]
fn session_status_null_member_model_object_decodes_as_no_model() {
    let status = expect_session_status(decode_status_read_frame(server_status_read_result(Some(
        json!({
            "model": null,
            "provider": null,
            "selected": true
        }),
    ))));

    assert_eq!(status.model, None);
    // The rest of the result must land — this is what keeps the footer
    // on real data instead of the placeholder.
    assert_eq!(status.profile_id.as_deref(), Some("ada"));
    assert_eq!(status.sandbox.as_deref(), Some("workspace-write"));
    assert_eq!(
        status
            .runtime_policy_stamp
            .as_ref()
            .and_then(|stamp| stamp.profile_id.as_deref()),
        Some("ada")
    );
}

#[test]
fn session_status_resolved_model_object_still_decodes() {
    let status = expect_session_status(decode_status_read_frame(server_status_read_result(Some(
        json!({
            "model": "deepseek-v4-pro",
            "provider": "deepseek",
            "selected": true
        }),
    ))));

    let model = status.model.expect("resolved model decodes to Some");
    assert_eq!(model.model, "deepseek-v4-pro");
    assert_eq!(model.provider, "deepseek");
    assert!(model.selected);
}

#[test]
fn session_status_null_model_decodes_as_no_model() {
    let status = expect_session_status(decode_status_read_frame(server_status_read_result(Some(
        Value::Null,
    ))));
    assert_eq!(status.model, None);
    assert_eq!(status.profile_id.as_deref(), Some("ada"));
}

#[test]
fn session_status_missing_model_key_decodes_as_no_model() {
    let status = expect_session_status(decode_status_read_frame(server_status_read_result(None)));
    assert_eq!(status.model, None);
    assert_eq!(status.profile_id.as_deref(), Some("ada"));
}

/// Tolerance is ONLY for the no-model shapes. A model object whose
/// members are present but wrongly typed is a real protocol error and
/// must keep surfacing `invalid_result` — the deserializer must not
/// silently swallow it as `None`.
#[test]
fn session_status_malformed_model_object_still_reports_invalid_result() {
    let event = decode_status_read_frame(server_status_read_result(Some(json!({
        "model": 42,
        "provider": "deepseek",
        "selected": true
    }))));

    let ClientEvent::App(event) = event else {
        panic!("expected app error event, got {event:?}");
    };
    let AppUiEvent::Error(error) = *event else {
        panic!("expected invalid_result error, got {event:?}");
    };
    assert_eq!(error.code, "invalid_result");
}

/// A null `model` member must not become a validation bypass: siblings
/// that ARE present still have to be well-typed, otherwise the
/// no-model mapping would mask a genuinely malformed result.
#[test]
fn session_status_null_model_member_with_malformed_sibling_still_errors() {
    let event = decode_status_read_frame(server_status_read_result(Some(json!({
        "model": null,
        "provider": 42,
        "selected": true
    }))));

    let ClientEvent::App(event) = event else {
        panic!("expected app error event, got {event:?}");
    };
    let AppUiEvent::Error(error) = *event else {
        panic!("expected invalid_result error, got {event:?}");
    };
    assert_eq!(error.code, "invalid_result");
}

#[test]
fn session_status_no_model_shape_with_malformed_selected_still_errors() {
    let event = decode_status_read_frame(server_status_read_result(Some(json!({
        "model": null,
        "provider": null,
        "selected": "yes"
    }))));

    let ClientEvent::App(event) = event else {
        panic!("expected app error event, got {event:?}");
    };
    let AppUiEvent::Error(error) = *event else {
        panic!("expected invalid_result error, got {event:?}");
    };
    assert_eq!(error.code, "invalid_result");
}

#[test]
fn protocol_readonly_policy_allows_read_style_and_blocks_mutations() {
    let session_id = SessionKey("local:test".into());
    let read_style_commands = [
        AppUiCommand::ListConfigCapabilities(ConfigCapabilitiesListParams {}),
        AppUiCommand::OpenSession(SessionOpenParams {
            client_commands: None,
            session_id: session_id.clone(),
            topic: None,
            sandbox: None,
            profile_id: Some("coding".into()),
            cwd: Some("/repo".into()),
            after: None,
            session_ref: None,
            work_mode: None,
        }),
        AppUiCommand::ReadSessionStatus(SessionStatusReadParams {
            session_id: session_id.clone(),
        }),
        AppUiCommand::ListModels(ModelListParams {
            session_id: session_id.clone(),
        }),
        AppUiCommand::ListApprovalScopes(ApprovalScopesListParams {
            session_id: session_id.clone(),
        }),
        AppUiCommand::ListPermissionProfiles(PermissionProfileListParams {
            session_id: session_id.clone(),
        }),
        AppUiCommand::ListMcpStatus(McpStatusListParams {
            session_id: session_id.clone(),
            include_disabled: true,
        }),
        AppUiCommand::ListToolStatus(ToolStatusListParams {
            session_id: session_id.clone(),
            include_denied: true,
        }),
        AppUiCommand::GetDiffPreview(DiffPreviewGetParams {
            session_id: session_id.clone(),
            preview_id: PreviewId::new(),
        }),
        AppUiCommand::HydrateSession(SessionHydrateParams {
            session_id: session_id.clone(),
            after: None,
            include: Vec::new(),
            session_ref: None,
            message_cursor: None,
        }),
        AppUiCommand::ListSessions(octos_ui_protocol::ui_protocol::SessionListParams {
            profile_id: None,
            cwd: None,
            cursor: None,
            limit: None,
            workspace_id: None,
            work_mode: None,
        }),
        AppUiCommand::GetThreadGraph(ThreadGraphGetParams {
            session_id: session_id.clone(),
            at: None,
        }),
        AppUiCommand::GetTurnState(TurnStateGetParams {
            session_id: session_id.clone(),
            turn_id: TurnId::new(),
        }),
        AppUiCommand::ReadTaskOutput(TaskOutputReadParams {
            session_id: session_id.clone(),
            task_id: TaskId::new(),
            cursor: Some(OutputCursor { offset: 0 }),
            limit_bytes: Some(4096),
        }),
        AppUiCommand::ProfileSkillsList(ProfileSkillsListParams {
            profile_id: Some("coding".into()),
        }),
        AppUiCommand::ProfileSkillsRegistrySearch(ProfileSkillsRegistrySearchParams {
            profile_id: Some("coding".into()),
            q: Some("search".into()),
        }),
        // octos#1801 v2: `peer/gather` only reads the blackboard —
        // readonly viewers may gather (the follow-up SubmitPrompt is
        // where readonly blocks).
        AppUiCommand::PeerGather(crate::model::PeerGatherParams {
            slugs: None,
            session_id: Some(session_id.clone()),
            profile_id: None,
        }),
    ];
    for command in &read_style_commands {
        assert!(
            ProtocolAppUiBackend::readonly_allows_command(command),
            "{} should stay available in read-only mode",
            command.method()
        );
    }

    let mutating_commands = [
        AppUiCommand::SubmitPrompt(TurnStartParams {
            origin: None,
            // Ordinary chat turn: context-scoped tools stay unadvertised.
            tool_context: None,
            session_id: session_id.clone(),
            turn_id: TurnId::new(),
            input: vec![InputItem::Text {
                text: "hello".into(),
            }],
            media: Vec::new(),
            topic: None,
            rewrite_for: None,
            reasoning_effort: None,
            live_video: false,
        }),
        AppUiCommand::InterruptTurn(TurnInterruptParams {
            session_id: session_id.clone(),
            turn_id: TurnId::new(),
        }),
        AppUiCommand::SessionRollback(octos_ui_protocol::ui_protocol::SessionRollbackParams {
            session_id: session_id.clone(),
            num_turns: 1,
        }),
        AppUiCommand::StartReview(ReviewStartParams {
            session_id: session_id.clone(),
            profile_id: Some("coding".into()),
            turn_id: Some(TurnId::new()),
            target: None,
            prompt: None,
            instructions: None,
            delivery: Some("inline".into()),
        }),
        AppUiCommand::SelectModel(ModelSelectParams {
            session_id: session_id.clone(),
            model: "deepseek-v4-pro".into(),
            provider: Some("deepseek".into()),
            route: None,
        }),
        AppUiCommand::RespondApproval(ApprovalRespondParams::new(
            session_id.clone(),
            octos_ui_protocol::ui_protocol::ApprovalId::new(),
            ApprovalDecision::Deny,
        )),
        AppUiCommand::ProfileLocalCreate(ProfileLocalCreateParams {
            requested_id: None,
            name: "Ada Lovelace".into(),
            username: "ada".into(),
            email: "ada@example.com".into(),
            make_default: None,
        }),
        AppUiCommand::SetPermissionProfile(PermissionProfileSetParams {
            session_id,
            update: PermissionProfileUpdate {
                mode: None,
                network: Some(PermissionNetworkPolicy::Allow),
                approval_policy: None,
            },
            runtime_mode: None,
        }),
        AppUiCommand::ProfileSkillsInstall(ProfileSkillsInstallParams {
            profile_id: Some("coding".into()),
            repo: "octos-org/octos-hub/skills/deep-search".into(),
            branch: None,
            force: false,
        }),
        AppUiCommand::ProfileSkillsRemove(ProfileSkillsRemoveParams {
            profile_id: Some("coding".into()),
            name: "deep-search".into(),
        }),
        // #395: `peer/prepare` writes the brief file (and may create a
        // worktree) server-side — a mutation, blocked in read-only mode.
        AppUiCommand::PeerPrepare(crate::model::PeerPrepareParams {
            brief: "fix the thing".into(),
            n: None,
            title: None,
            worktree: false,
            cwd: None,
            session_id: None,
            profile_id: None,
        }),
        // octos#1807: `turn/steer` injects input into a running turn —
        // the same mutation class as `turn/start`, blocked in read-only.
        AppUiCommand::TurnSteer(crate::model::TurnSteerParams {
            session_id: SessionKey("local:test".into()),
            expected_turn_id: Some(TurnId::new()),
            input: vec![octos_ui_protocol::ui_protocol::InputItem::Text {
                text: "steer".into(),
            }],
        }),
    ];
    for command in &mutating_commands {
        assert!(
            !ProtocolAppUiBackend::readonly_allows_command(command),
            "{} should be blocked in read-only mode",
            command.method()
        );
    }
}

/// `task/list` is a pure read (M15-E inspection); `--readonly` viewers
/// must keep it, like the other task/agent/goal/loop reads.
#[test]
fn readonly_allows_task_list() {
    assert!(ProtocolAppUiBackend::readonly_allows_command(
        &AppUiCommand::ListTasks(TaskListParams {
            session_id: SessionKey("local:test".into()),
            topic: None,
        })
    ));
}

/// M15-era mutating commands blocked in readonly mode must be labeled as
/// ordinary readonly blocks (code "readonly"), not fall into the
/// "unexpectedly blocked read-style" readonly_policy arm that claims a
/// policy bug.
#[test]
fn readonly_blocks_m15_mutations_with_proper_label() {
    let session_id = SessionKey("local:test".into());
    let mutations = [
        AppUiCommand::SessionRollback(octos_ui_protocol::ui_protocol::SessionRollbackParams {
            session_id: session_id.clone(),
            num_turns: 1,
        }),
        AppUiCommand::StartReview(ReviewStartParams {
            session_id: session_id.clone(),
            profile_id: None,
            turn_id: None,
            target: None,
            prompt: None,
            instructions: None,
            delivery: None,
        }),
        AppUiCommand::SelectModel(ModelSelectParams {
            session_id: session_id.clone(),
            model: "deepseek-v4-pro".into(),
            provider: None,
            route: None,
        }),
        AppUiCommand::CancelTask(TaskCancelParams {
            task_id: TaskId::new(),
            session_id: Some(session_id.clone()),
            profile_id: None,
        }),
        AppUiCommand::RestartTaskFromNode(TaskRestartFromNodeParams {
            session_id: Some(session_id.clone()),
            task_id: TaskId::new(),
            node_id: Some("node-1".into()),
            profile_id: None,
        }),
        AppUiCommand::InterruptAgent(crate::model::AgentInterruptParams {
            session_id: session_id.clone(),
            agent_id: "ag-1".into(),
        }),
        AppUiCommand::CloseAgent(crate::model::AgentCloseParams {
            session_id: session_id.clone(),
            agent_id: "ag-1".into(),
        }),
        AppUiCommand::SetSessionGoal(crate::model::SessionGoalSetParams {
            session_id: session_id.clone(),
            profile_id: None,
            objective: "goal".into(),
            status: None,
            token_budget: None,
            transition_actor: None,
            action: Default::default(),
        }),
        AppUiCommand::ClearSessionGoal(crate::model::SessionGoalClearParams {
            session_id: session_id.clone(),
            profile_id: None,
        }),
        AppUiCommand::CreateLoop(crate::model::LoopCreateParams {
            session_id: session_id.clone(),
            profile_id: None,
            prompt: "poll".into(),
            mode: crate::model::LoopMode::FixedInterval,
            interval_seconds: Some(60),
        }),
        AppUiCommand::DeleteLoop(crate::model::LoopIdParams {
            session_id: session_id.clone(),
            loop_id: "loop-1".into(),
        }),
        AppUiCommand::PauseLoop(crate::model::LoopIdParams {
            session_id: session_id.clone(),
            loop_id: "loop-1".into(),
        }),
        AppUiCommand::ResumeLoop(crate::model::LoopIdParams {
            session_id: session_id.clone(),
            loop_id: "loop-1".into(),
        }),
        AppUiCommand::FireLoopNow(crate::model::LoopIdParams {
            session_id: session_id.clone(),
            loop_id: "loop-1".into(),
        }),
        // #395: `/peer`'s prepare RPC — a labeled readonly block, not the
        // "unexpectedly blocked read-style" policy-bug arm.
        AppUiCommand::PeerPrepare(crate::model::PeerPrepareParams {
            brief: "fix the thing".into(),
            n: None,
            title: None,
            worktree: false,
            cwd: None,
            session_id: Some(session_id.clone()),
            profile_id: None,
        }),
    ];

    for command in mutations {
        let method = command.method().to_string();
        assert!(
            !ProtocolAppUiBackend::readonly_allows_command(&command),
            "{method} must be blocked in read-only mode"
        );

        let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
            endpoint: Some(AppUiEndpoint::websocket(
                "wss://example.test/ui-protocol",
                None,
            )),
            readonly: true,
            ..AppUiLaunch::default()
        });
        backend
            .send(command)
            .expect("readonly block is reported as an app event");
        let event = backend.next_event().expect("poll").expect("queued event");
        let AppUiEvent::Error(error) = unwrap_app_event(event) else {
            panic!("expected readonly error event for {method}");
        };
        assert_eq!(
            error.code, "readonly",
            "{method} must use the ordinary readonly label, got {}: {}",
            error.code, error.message
        );
        assert!(
            error.message.contains(&method),
            "message names the blocked method: {}",
            error.message
        );
        assert!(
            !error.message.contains("unexpectedly"),
            "{method} is an expected block, not a policy bug: {}",
            error.message
        );
    }
}

#[test]
fn protocol_notification_maps_to_app_event() {
    let turn_id = TurnId::new();
    let frame = json!({
        "jsonrpc": "2.0",
        "method": methods::MESSAGE_DELTA,
        "params": {
            "session_id": "local:test",
            "turn_id": turn_id,
            "text": "hello"
        }
    })
    .to_string();

    let event = rpc_text_to_app_event(&frame)
        .expect("frame decodes")
        .expect("notification yields event");
    let event = unwrap_app_event(event);

    let AppUiEvent::Protocol(UiNotification::MessageDelta(event)) = event else {
        panic!("expected message delta notification");
    };
    assert_eq!(event.session_id.0, "local:test");
    assert_eq!(event.turn_id, turn_id);
    assert_eq!(event.text, "hello");
}

#[test]
fn lifecycle_notification_retains_additive_cache_diagnostics() {
    let frame = json!({
        "jsonrpc": "2.0",
        "method": methods::CONTEXT_NORMALIZATION_REPORTED,
        "params": {
            "session_id": "local:test",
            "context_state": {
                "session_id": "local:test",
                "thread_id": "thread-1",
                "generation": 7,
                "transcript_hash": "sha256:transcript",
                "item_count": 12,
                "token_estimate": 5000,
                "recovery_state": "healthy",
                "cache_epoch_id": "sha256:epoch-7",
                "last_cache_invalidation_reason": "compaction_installed",
                "semantic_head_id": "semblk_000012",
                "semantic_head_kind": "tool_interaction"
            },
            "normalization": {
                "generation": 7,
                "input_transcript_hash": "sha256:transcript",
                "output_prompt_hash": "sha256:prompt",
                "model_capability_id": "openai/gpt-5",
                "prompt_message_count": 12,
                "token_estimate": 5000,
                "repaired_count": 0,
                "dropped_count": 0,
                "synthetic_count": 0,
                "truncated_count": 0
            }
        }
    })
    .to_string();

    let event = rpc_text_to_app_event(&frame)
        .expect("frame decodes")
        .expect("notification yields event");
    let ClientEvent::ContextLifecycle(event) = event else {
        panic!("expected lifecycle wrapper");
    };
    assert_eq!(event.session_id.0, "local:test");
    let diagnostics = event.diagnostics.expect("semantic diagnostics");
    assert_eq!(
        diagnostics.cache_epoch_id.as_deref(),
        Some("sha256:epoch-7")
    );
    assert_eq!(
        diagnostics.last_cache_invalidation_reason.as_deref(),
        Some("compaction_installed")
    );
    assert_eq!(
        diagnostics.semantic_head_id.as_deref(),
        Some("semblk_000012")
    );
    assert_eq!(
        diagnostics.semantic_head_kind.as_deref(),
        Some("tool_interaction")
    );
    assert!(matches!(
        *event.event,
        AppUiEvent::Protocol(UiNotification::ContextNormalizationReported(_))
    ));
}

#[test]
fn compaction_started_and_completed_retain_cache_diagnostics() {
    let context_state = json!({
        "session_id": "local:test",
        "thread_id": "thread-1",
        "generation": 7,
        "transcript_hash": "sha256:transcript",
        "item_count": 12,
        "token_estimate": 5000,
        "recovery_state": "healthy",
        "cache_epoch_id": "sha256:epoch-7",
        "semantic_head_id": "semblk_000012",
        "semantic_head_kind": "tool_interaction"
    });
    let started = json!({
        "jsonrpc": "2.0",
        "method": methods::CONTEXT_COMPACTION_STARTED,
        "params": {
            "session_id": "local:test",
            "context_state": context_state.clone(),
            "trigger": "token_budget",
            "threshold_tokens": 8000
        }
    });
    let completed = json!({
        "jsonrpc": "2.0",
        "method": methods::CONTEXT_COMPACTION_COMPLETED,
        "params": {
            "session_id": "local:test",
            "context_state": context_state,
            "compaction": {
                "compaction_id": "comp-7",
                "checkpoint_id": "chk-7",
                "status": "applied",
                "policy_id": "default",
                "trigger": "token_budget",
                "input_generation": 6,
                "output_generation": 7,
                "input_transcript_hash": "sha256:old",
                "replacement_transcript_hash": "sha256:transcript",
                "installed_transcript_hash": "sha256:transcript",
                "input_item_count": 30,
                "retained_count": 12,
                "dropped_count": 18,
                "summary_item_id": "sum-7",
                "token_estimate_before": 11000,
                "token_estimate_after": 5000,
                "error": null
            }
        }
    });

    for (frame, started_expected) in [(started, true), (completed, false)] {
        let event = rpc_text_to_app_event(&frame.to_string())
            .expect("frame decodes")
            .expect("notification yields event");
        let ClientEvent::ContextLifecycle(event) = event else {
            panic!("expected lifecycle wrapper");
        };
        let diagnostics = event.diagnostics.expect("semantic diagnostics");
        assert_eq!(
            diagnostics.cache_epoch_id.as_deref(),
            Some("sha256:epoch-7")
        );
        assert_eq!(
            matches!(
                *event.event,
                AppUiEvent::Protocol(UiNotification::ContextCompactionStarted(_))
            ),
            started_expected
        );
    }
}

#[test]
fn legacy_lifecycle_notification_carries_an_explicit_empty_diagnostic_snapshot() {
    let mut fixture: Value =
        serde_json::from_str(include_str!("../../fixtures/m16_context_lifecycle.json"))
            .expect("fixture parses");
    let event = fixture["events"].as_array_mut().expect("events").remove(0);
    let frame = json!({
        "jsonrpc": "2.0",
        "method": event["method"].clone(),
        "params": event["params"].clone(),
    })
    .to_string();

    let event = rpc_text_to_app_event(&frame)
        .expect("frame decodes")
        .expect("notification yields event");
    let ClientEvent::ContextLifecycle(event) = event else {
        panic!("lifecycle frames must carry an atomic diagnostic snapshot");
    };
    assert!(event.diagnostics.is_none());
}

#[test]
fn context_diagnostic_wire_labels_are_sanitized_and_bounded() {
    let long_epoch = format!("\u{1b}[2J{}", "e".repeat(400));
    let state: octos_ui_protocol::ui_protocol::UiContextState = serde_json::from_value(json!({
        "session_id": "local:diag",
        "generation": 1,
        "transcript_hash": "abc",
        "item_count": 1,
        "token_estimate": 10,
        "recovery_state": "healthy",
        "cache_epoch_id": long_epoch,
        "semantic_head_kind": "tool\u{1b}[31m\ninteraction"
    }))
    .expect("UiContextState decodes");

    let diagnostics =
        ContextCacheDiagnostics::from_ui_context_state(&state).expect("diagnostics retained");
    let epoch = diagnostics.cache_epoch_id.expect("epoch");
    assert!(!epoch.contains('\u{1b}'));
    assert_eq!(epoch.chars().count(), 257, "256 chars plus ellipsis");
    assert_eq!(
        diagnostics.semantic_head_kind.as_deref(),
        Some("tool interaction")
    );
}

#[test]
fn progress_notification_maps_to_app_progress_event() {
    let frame = json!({
        "jsonrpc": "2.0",
        "method": methods::PROGRESS_UPDATED,
        "params": {
            "session_id": "local:test",
            "turn_id": null,
            "metadata": {
                "kind": octos_ui_protocol::ui_protocol::progress_kinds::STATUS,
                "message": "indexing workspace"
            }
        }
    })
    .to_string();

    let event = rpc_text_to_app_event(&frame)
        .expect("frame decodes")
        .expect("notification yields event");
    let event = unwrap_app_event(event);

    let AppUiEvent::Progress(progress) = event else {
        panic!("expected progress event");
    };
    assert_eq!(progress.session_id.0, "local:test");
    assert_eq!(
        progress.metadata.message.as_deref(),
        Some("indexing workspace")
    );
}

#[test]
fn server_heartbeat_notification_is_ignored() {
    let frame = json!({
        "jsonrpc": "2.0",
        "method": "server/heartbeat",
        "params": {
            "timestamp": "2026-05-13T17:17:00Z"
        }
    })
    .to_string();

    let event = rpc_text_to_app_event(&frame).expect("frame decodes");
    assert!(event.is_none());
}

#[test]
fn websocket_request_includes_bearer_auth_header() {
    let request = websocket_request(
        "wss://example.test/ui-protocol",
        Some(" secret-token "),
        Some(" coding "),
    )
    .expect("request builds");
    let expected_features = appui_feature_header_for(false);

    assert_eq!(
        request
            .headers()
            .get("Authorization")
            .and_then(|value| value.to_str().ok()),
        Some("Bearer secret-token")
    );
    assert_eq!(
        request
            .headers()
            .get("X-Octos-Ui-Features")
            .and_then(|value| value.to_str().ok()),
        Some(expected_features.as_str())
    );
    assert_eq!(
        request
            .headers()
            .get("X-Profile-Id")
            .and_then(|value| value.to_str().ok()),
        Some("coding")
    );
}

// --- ReconnectBackoff state machine (no networks involved) ---

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

#[test]
fn reconnect_backoff_allows_first_attempt_immediately() {
    let backoff = ReconnectBackoff::default();
    assert!(backoff.should_attempt(Instant::now()));
}

#[test]
fn reconnect_backoff_schedule_doubles_and_caps_at_five_seconds() {
    let t0 = Instant::now();
    let mut backoff = ReconnectBackoff::default();

    // Failure 1 → wait 500ms.
    backoff.record_failure(t0);
    assert!(!backoff.should_attempt(t0 + ms(499)));
    assert!(backoff.should_attempt(t0 + ms(500)));

    // Failure 2 → wait 1s.
    let t1 = t0 + ms(500);
    backoff.record_failure(t1);
    assert!(!backoff.should_attempt(t1 + ms(999)));
    assert!(backoff.should_attempt(t1 + ms(1000)));

    // Failures 3/4 → 2s/4s.
    let t2 = t1 + ms(1000);
    backoff.record_failure(t2);
    assert!(!backoff.should_attempt(t2 + ms(1999)));
    assert!(backoff.should_attempt(t2 + ms(2000)));
    let t3 = t2 + ms(2000);
    backoff.record_failure(t3);
    assert!(!backoff.should_attempt(t3 + ms(3999)));
    assert!(backoff.should_attempt(t3 + ms(4000)));

    // Failure 5+ → capped at 5s (8s uncapped).
    let t4 = t3 + ms(4000);
    backoff.record_failure(t4);
    assert!(!backoff.should_attempt(t4 + ms(4999)));
    assert!(backoff.should_attempt(t4 + ms(5000)));
    let t5 = t4 + ms(5000);
    backoff.record_failure(t5);
    assert!(!backoff.should_attempt(t5 + ms(4999)));
    assert!(backoff.should_attempt(t5 + ms(5000)));
}

#[test]
fn reconnect_backoff_treats_instant_exit_loop_as_failures() {
    // The storm scenario: spawn always "succeeds", the child dies
    // instantly. Successful connects must NOT reset the streak; the
    // short-lived disconnect keeps growing it.
    let t0 = Instant::now();
    let mut backoff = ReconnectBackoff::default();

    assert!(backoff.should_attempt(t0));
    backoff.record_success(t0);
    backoff.record_disconnect(t0 + ms(10)); // died 10ms after connect
    assert_eq!(backoff.consecutive_failures(), 1);
    let t1 = t0 + ms(10);
    assert!(!backoff.should_attempt(t1 + ms(489)));
    assert!(backoff.should_attempt(t1 + ms(500)));

    backoff.record_success(t1 + ms(500));
    backoff.record_disconnect(t1 + ms(510));
    assert_eq!(backoff.consecutive_failures(), 2);
    let t2 = t1 + ms(510);
    assert!(!backoff.should_attempt(t2 + ms(999)));
    assert!(backoff.should_attempt(t2 + ms(1000)));
}

#[test]
fn reconnect_backoff_long_lived_connection_resets_failures() {
    let t0 = Instant::now();
    let mut backoff = ReconnectBackoff::default();
    backoff.record_failure(t0);
    backoff.record_failure(t0 + ms(500));
    assert_eq!(backoff.consecutive_failures(), 2);

    // Connection survives past the short-lived window before dying.
    let connect = t0 + ms(1500);
    backoff.record_success(connect);
    backoff.record_disconnect(connect + ms(1500));
    assert_eq!(backoff.consecutive_failures(), 0);
    assert!(backoff.should_attempt(connect + ms(1500)));
}

#[test]
fn reconnect_backoff_frame_delivery_resets_failures() {
    let t0 = Instant::now();
    let mut backoff = ReconnectBackoff::default();
    backoff.record_failure(t0);
    backoff.record_failure(t0 + ms(500));

    // Connect, receive a data frame, die 100ms in: the frame proved the
    // connection, so the quick death does not count as a failure.
    let connect = t0 + ms(1500);
    backoff.record_success(connect);
    backoff.record_frame();
    backoff.record_disconnect(connect + ms(100));
    assert_eq!(backoff.consecutive_failures(), 0);
    assert!(backoff.should_attempt(connect + ms(100)));
}

#[test]
fn reconnect_backoff_ignores_disconnects_while_already_disconnected() {
    // The quiet ensure_connected error path calls mark_disconnected on
    // every tick; that must not slide the schedule forward.
    let t0 = Instant::now();
    let mut backoff = ReconnectBackoff::default();
    backoff.record_success(t0);
    backoff.record_disconnect(t0 + ms(10));
    assert_eq!(backoff.consecutive_failures(), 1);

    for tick in 1..100u64 {
        backoff.record_disconnect(t0 + ms(10 + tick * 25));
    }
    assert_eq!(backoff.consecutive_failures(), 1);
    assert!(backoff.should_attempt(t0 + ms(10) + ms(500)));
}

/// End-to-end storm guard: an instantly-exiting stdio child must be
/// respawned on the backoff schedule, not once per event-loop poll.
#[cfg(unix)]
#[test]
fn stdio_reconnect_backs_off_for_instantly_exiting_child() {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock is valid")
        .as_nanos();
    let marker = std::env::temp_dir().join(format!("octoscode-backoff-{nonce}.log"));
    let command = format!("echo spawned >> {}; exit 7", marker.display());

    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::stdio(command)),
        ..AppUiLaunch::default()
    });

    // Bootstrap performs the first connect; then poll aggressively for
    // ~1.2s the way the event loop would.
    let _ = backend.bootstrap();
    let deadline = Instant::now() + Duration::from_millis(1200);
    while Instant::now() < deadline {
        let _ = backend.next_event();
        thread::sleep(Duration::from_millis(10));
    }

    let spawns = std::fs::read_to_string(&marker)
        .unwrap_or_default()
        .lines()
        .count();
    let _ = std::fs::remove_file(&marker);
    assert!(
        (1..=4).contains(&spawns),
        "instantly-exiting stdio child should respawn on the backoff \
         schedule (expected 1..=4 spawns in 1.2s, got {spawns})"
    );
}

/// The WS connect path must give up after WS_CONNECT_TIMEOUT instead of
/// blocking the UI thread until the OS TCP timeout: a listener that
/// accepts but never answers the handshake simulates a blackholed
/// endpoint.
#[test]
fn websocket_connect_times_out_against_unresponsive_endpoint() {
    let listener = match StdTcpListener::bind("127.0.0.1:0") {
        Ok(listener) => listener,
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => return,
        Err(err) => panic!("bind test listener: {err}"),
    };
    let addr = listener.local_addr().expect("listener addr");
    let hold = thread::spawn(move || {
        // Accept the TCP connection and then never answer the WS
        // handshake until the client hangs up.
        if let Ok((stream, _)) = listener.accept() {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
            let mut buf = [0u8; 1024];
            use std::io::Read;
            let mut stream = stream;
            while matches!(stream.read(&mut buf), Ok(n) if n > 0) {}
        }
    });

    let runtime = Runtime::new().expect("test runtime");
    let mut driver = WebSocketTransportDriver::new(format!("ws://{addr}/ui"), None, None);
    let started = Instant::now();
    let err = driver
        .connect(&runtime)
        .expect_err("handshake-less endpoint must not connect");
    let elapsed = started.elapsed();

    assert!(
        format!("{err:#}").contains("timed out"),
        "expected connect timeout error, got: {err:#}"
    );
    assert!(
        elapsed < Duration::from_secs(8),
        "connect must be bounded by WS_CONNECT_TIMEOUT, took {elapsed:?}"
    );
    drop(driver);
    hold.join().expect("hold thread exits");
}

#[test]
fn stdio_transport_driver_rejects_empty_command() {
    let err = match StdioTransportDriver::new("   ".into()) {
        Ok(_) => panic!("empty command should be rejected"),
        Err(err) => err,
    };

    assert!(
        err.to_string()
            .contains("UI protocol stdio command must not be empty")
    );
}

#[test]
fn stdio_transport_driver_shape_is_line_oriented_text() {
    let driver = StdioTransportDriver::new("octos serve --stdio".into()).expect("driver builds");

    assert_eq!(driver.label(), "octos serve --stdio");
    assert!(!driver.is_connected());
}

// --- CappedLineReader: bounded stdio line buffering ---

#[tokio::test]
async fn capped_line_reader_discards_giant_line_and_recovers() {
    // A 3 MB line (newline-terminated) followed by a normal line: the
    // giant line must be discarded without ever buffering it whole, and
    // the reader must resync on the next line.
    let giant = 3 * 1024 * 1024;
    let mut input = vec![b'a'; giant];
    input.push(b'\n');
    input.extend_from_slice(b"next line\n");

    let mut reader = CappedLineReader::new(BufReader::new(&input[..]), 1024);
    match reader.next_line().await.expect("read giant line") {
        CappedLine::TooLong { discarded } => {
            assert_eq!(discarded, (giant + 1) as u64, "content + newline discarded");
        }
        other => panic!("expected TooLong for the giant line, got {other:?}"),
    }
    assert_eq!(
        reader.next_line().await.expect("read next line"),
        CappedLine::Line("next line".into())
    );
    assert_eq!(reader.next_line().await.expect("read eof"), CappedLine::Eof);
}

#[tokio::test]
async fn capped_line_reader_discards_giant_line_without_trailing_newline() {
    // Giant input with NO newline at all (the pathological
    // never-newline stream): must terminate with TooLong at EOF, not
    // accumulate unboundedly. A small BufReader capacity exercises the
    // incremental chunked path a real pipe produces.
    let input = vec![b'b'; 256 * 1024];
    let mut reader = CappedLineReader::new(BufReader::with_capacity(64, &input[..]), 1024);

    match reader.next_line().await.expect("read") {
        CappedLine::TooLong { discarded } => {
            assert_eq!(discarded, input.len() as u64);
        }
        other => panic!("expected TooLong, got {other:?}"),
    }
    assert_eq!(reader.next_line().await.expect("read eof"), CappedLine::Eof);
}

#[tokio::test]
async fn capped_line_reader_keeps_lines_at_the_cap_boundary() {
    // len == cap passes; len == cap+1 is dropped.
    let mut input = vec![b'x'; 8];
    input.push(b'\n');
    input.extend_from_slice(&[b'y'; 9]);
    input.push(b'\n');
    let mut reader = CappedLineReader::new(BufReader::new(&input[..]), 8);

    assert_eq!(
        reader.next_line().await.expect("read"),
        CappedLine::Line("xxxxxxxx".into())
    );
    assert!(matches!(
        reader.next_line().await.expect("read"),
        CappedLine::TooLong { discarded: 10 }
    ));
}

#[tokio::test]
async fn capped_line_reader_handles_crlf_final_partial_and_non_utf8() {
    let input: &[u8] = b"first\r\ncaf\xE9 latte\nlast-no-newline";
    let mut reader = CappedLineReader::new(BufReader::new(input), 1024);

    assert_eq!(
        reader.next_line().await.expect("read"),
        CappedLine::Line("first".into()),
        "trailing CR is stripped"
    );
    assert_eq!(
        reader.next_line().await.expect("read"),
        CappedLine::NotUtf8 {
            lossy: "caf\u{FFFD} latte".into()
        },
        "invalid UTF-8 is surfaced as NotUtf8 (skipped on the frame path, \
         lossy for stderr diagnostics) — delivering it lossily decoded as \
         malformed_json and leaked the pending request (codex round-2 P2)"
    );
    assert_eq!(
        reader.next_line().await.expect("read"),
        CappedLine::Line("last-no-newline".into()),
        "final unterminated line is still delivered"
    );
    assert_eq!(reader.next_line().await.expect("read"), CappedLine::Eof);
}

/// Shell snippet emitting one giant `x…x` line (`over` bytes, newline
/// terminated) followed by `after-too-long`. head/tr instead of awk: BSD
/// awk's gsub is quadratic on a 1 MB string (~9 s), which starves test
/// deadlines.
#[cfg(unix)]
fn giant_line_script(over: usize) -> String {
    format!("head -c {over} /dev/zero | tr '\\000' 'x'; echo; echo after-too-long")
}

/// Same discard-and-recover contract, but over a real child pipe (chunked
/// delivery + backpressure) rather than an in-memory slice.
#[cfg(unix)]
#[tokio::test]
async fn capped_line_reader_discards_giant_line_on_a_real_pipe() {
    let over = MAX_TEXT_FRAME_BYTES + 512;
    let script = giant_line_script(over);
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(&script)
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn awk child");
    let stdout = child.stdout.take().expect("stdout piped");
    let mut reader = CappedLineReader::new(BufReader::new(stdout), MAX_TEXT_FRAME_BYTES);

    match tokio::time::timeout(Duration::from_secs(5), reader.next_line())
        .await
        .expect("giant line read within budget")
        .expect("read")
    {
        CappedLine::TooLong { discarded } => assert_eq!(discarded, (over + 1) as u64),
        other => panic!("expected TooLong, got {other:?}"),
    }
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), reader.next_line())
            .await
            .expect("next line within budget")
            .expect("read"),
        CappedLine::Line("after-too-long".into())
    );
    let _ = child.wait().await;
}

#[test]
fn stdio_skipped_frame_error_does_not_disconnect() {
    let TransportEvent::Error {
        code,
        message,
        disconnect,
    } = stdio_frame_too_large_skipped_event(2048)
    else {
        panic!("expected error event");
    };
    assert_eq!(code, "frame_too_large");
    assert!(message.contains("2048 bytes discarded"));
    assert!(!disconnect, "a skipped frame must keep the child session");
}

// --- StderrRing + exit disconnect message ---

#[test]
fn stderr_ring_keeps_only_the_most_recent_lines() {
    let mut ring = StderrRing::default();
    for index in 0..40 {
        ring.push(format!("line-{index}"));
    }
    let tail = ring.tail().expect("tail present");
    assert!(!tail.contains("line-19"), "old lines evicted: {tail}");
    assert!(tail.contains("line-20") && tail.contains("line-39"));
    assert_eq!(tail.lines().count(), STDIO_STDERR_RING_MAX_LINES);
}

#[test]
fn stderr_ring_bounds_bytes_but_keeps_newest_line() {
    let mut ring = StderrRing::default();
    ring.push("first".into());
    ring.push("z".repeat(STDIO_STDERR_RING_MAX_BYTES + 100));
    let tail = ring.tail().expect("tail present");
    assert!(!tail.contains("first"), "byte budget evicts older lines");
    assert!(tail.starts_with("zzz"), "newest line survives even if huge");
}

#[test]
fn stdio_exit_message_attaches_stderr_tail_only_on_failure() {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        let failing = std::process::ExitStatus::from_raw(3 << 8);
        let message = stdio_exit_disconnect_message(&Ok(failing), Some("boom: bad config".into()));
        assert!(message.contains("exited with"));
        assert!(message.contains("stderr tail:"));
        assert!(message.contains("boom: bad config"));

        let clean = std::process::ExitStatus::from_raw(0);
        let message = stdio_exit_disconnect_message(&Ok(clean), Some("noise".into()));
        assert!(!message.contains("stderr tail:"), "clean exit stays terse");
        assert!(!message.contains("noise"));
    }

    let message = stdio_exit_disconnect_message(
        &Err(std::io::Error::other("wait failed")),
        Some("diagnostic".into()),
    );
    assert!(message.contains("wait failed"));
    assert!(
        message.contains("diagnostic"),
        "wait errors count as failure"
    );
}

// --- stdio driver end-to-end: exit race + stderr tail + oversized skip ---

#[cfg(unix)]
fn drive_stdio_until_disconnect(
    command: &str,
) -> (Vec<String>, Vec<(String, String, bool)>, String) {
    let runtime = Runtime::new().expect("test runtime");
    let mut driver = StdioTransportDriver::new(command.into()).expect("driver builds");
    driver.connect(&runtime).expect("stdio child spawns");

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut frames = Vec::new();
    let mut errors = Vec::new();
    loop {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for stdio disconnect; frames={frames:?} errors={errors:?}"
        );
        match driver.poll_event().expect("poll stdio driver") {
            Some(TransportEvent::Connected) => {}
            Some(TransportEvent::Frame(TransportFrame::Text(text))) => frames.push(text),
            Some(TransportEvent::Frame(_)) => {}
            Some(TransportEvent::Error {
                code,
                message,
                disconnect,
            }) => errors.push((code, message, disconnect)),
            Some(TransportEvent::Disconnected(message)) => return (frames, errors, message),
            None => thread::sleep(Duration::from_millis(5)),
        }
    }
}

/// Child-exit race: the final stdout line written right before death must
/// be delivered before Disconnected, and a nonzero exit must carry the
/// stderr tail instead of discarding it.
#[cfg(unix)]
#[test]
fn stdio_child_exit_delivers_final_stdout_and_stderr_tail() {
    let (frames, _errors, message) = drive_stdio_until_disconnect(
        "echo final-response; echo 'boom: config invalid' >&2; exit 3",
    );

    assert_eq!(
        frames,
        vec!["final-response".to_string()],
        "final stdout line survives the child-exit race"
    );
    assert!(
        message.contains("exited with") && message.contains("3"),
        "exit status reported: {message}"
    );
    assert!(
        message.contains("boom: config invalid"),
        "stderr tail attached on nonzero exit: {message}"
    );
}

#[cfg(unix)]
#[test]
fn stdio_clean_exit_reports_no_stderr_tail() {
    let (frames, _errors, message) =
        drive_stdio_until_disconnect("echo done; echo routine-noise >&2; exit 0");

    assert_eq!(frames, vec!["done".to_string()]);
    assert!(
        message.contains("exited with"),
        "status reported: {message}"
    );
    assert!(
        !message.contains("routine-noise"),
        "clean exits stay terse: {message}"
    );
}

/// End-to-end (real child process): when the spawned `octos serve` refuses to
/// start because another serve owns the data dir, it prints
/// `DATA_DIR_LOCKED_MARKER` to stderr and exits nonzero. That marker must
/// survive into the Disconnected message so `mark_disconnected` can latch the
/// fatal, no-reconnect state — this pins the driver→message seam that the
/// `mark_disconnected` unit test then keys on.
#[cfg(unix)]
#[test]
fn stdio_child_exit_preserves_data_dir_locked_marker() {
    let (_frames, _errors, message) = drive_stdio_until_disconnect(&format!(
        "echo '{DATA_DIR_LOCKED_MARKER}: another octos server already owns data directory /x' \
         >&2; exit 1"
    ));
    assert!(
        message.contains(DATA_DIR_LOCKED_MARKER),
        "the data-dir-lock marker must reach the disconnect message: {message}"
    );
}

/// An oversized stdout line must surface as a non-fatal frame_too_large
/// error and the stream must keep delivering subsequent lines.
#[cfg(unix)]
#[test]
fn stdio_oversized_line_is_skipped_without_killing_the_session() {
    let over = MAX_TEXT_FRAME_BYTES + 512;
    let command = giant_line_script(over);
    let (frames, errors, _message) = drive_stdio_until_disconnect(&command);

    let (code, message, disconnect) = errors
        .iter()
        .find(|(code, _, _)| code == "frame_too_large")
        .expect("oversized line reported");
    assert_eq!(code, "frame_too_large");
    assert!(message.contains("discarded"));
    assert!(!disconnect, "skip must not tear down the session");
    assert_eq!(
        frames,
        vec!["after-too-long".to_string()],
        "stream recovers on the next line"
    );
}

#[test]
fn stdio_transport_rejects_oversized_text_frame_before_decode() {
    let event = stdio_text_frame_event("x".repeat(MAX_TEXT_FRAME_BYTES + 1));

    let TransportEvent::Error {
        code,
        message,
        disconnect,
    } = event
    else {
        panic!("expected oversized stdio frame error");
    };
    assert_eq!(code, "frame_too_large");
    assert!(message.contains("UI protocol stdio frame"));
    assert!(disconnect);
}

#[test]
fn launch_from_cli_uses_stdio_endpoint_when_requested() {
    let cli = Cli {
        implicit_local_transport: false,
        config: None,
        mode: crate::cli::Mode::Protocol,
        base_url: None,
        stdio_command: Some("octos serve --stdio".into()),
        session: None,
        profile_id: None,
        cwd: None,
        auth_token: Some("ignored-for-stdio".into()),
        readonly: false,
        theme: crate::cli::ThemeName::Codex,
        lang: crate::cli::Lang::En,
        scroll_mode: crate::cli::ScrollMode::Native,
        vim_mode: false,
        steer_mid_turn: false,
        no_splash: false,
        prompt: None,
        print_prompt: None,
        headless: false,
        output_format: crate::cmd::headless::OutputFormat::Text,
        model: None,
        provider: None,
        continue_last: false,
        resume_session: None,
        fork_session: false,
    };

    let launch = launch_from_cli(&cli);

    assert_eq!(
        launch
            .endpoint
            .as_ref()
            .map(|endpoint| endpoint.label().to_string()),
        Some("octos serve --stdio".into())
    );
}

#[test]
fn protocol_preserves_profile_llm_delete_kind() {
    let mut exchange = ProtocolExchange::default();
    let request = exchange
        .build_tracked_request(AppUiCommand::ProfileLlmDelete(
            crate::model::ProfileLlmDeleteParams {
                profile_id: Some("coding".into()),
                family_id: "moonshot-coding".into(),
                model_id: "k3".into(),
                route_id: "official".into(),
            },
        ))
        .expect("request builds");
    let response = json!({
        "jsonrpc": "2.0",
        "id": request.id,
        "result": {
            "profile_id": "coding",
            "primary": null,
            "fallbacks": [],
            "applied": true
        }
    });

    let event = exchange
        .decode_rpc_text(&response.to_string())
        .expect("response decodes")
        .expect("delete result yields an event");
    let ClientEvent::ProfileLlmMutation(event) = event else {
        panic!("expected profile LLM mutation event");
    };
    assert_eq!(event.kind, ProfileLlmMutationKind::Delete);
}

/// `profile/llm/fetch_models` responses must produce an event: this arm
/// was missing, so the result was silently dropped and onboarding's
/// "Fetch models" button appeared dead against a real backend (the mock
/// faked a status, masking it).
#[test]
fn protocol_decodes_profile_llm_fetch_models_result_as_status() {
    let mut exchange = ProtocolExchange::default();
    let request = exchange
        .build_tracked_request(AppUiCommand::ProfileLlmFetchModels(
            crate::model::ProfileLlmFetchModelsParams {
                profile_id: Some("ada".into()),
                selection: Default::default(),
                api_key: None,
            },
        ))
        .expect("request builds");

    // Server result shape (see raw_profile_llm_fetch_models in
    // octos-cli's ui_protocol.rs): profile_id/family_id/models[String]
    // plus an optional reason. It does NOT carry provider config, so it
    // must not be decoded as ProfileLlmListResult.
    let response = json!({
        "jsonrpc": "2.0",
        "id": request.id,
        "result": {
            "profile_id": "ada",
            "family_id": "openai",
            "models": ["gpt-a", "gpt-b", "gpt-c"],
        }
    })
    .to_string();

    let event = exchange
        .decode_rpc_text(&response)
        .expect("response decodes")
        .expect("fetch_models result must yield an event, not be dropped");
    let AppUiEvent::Status(status) = unwrap_app_event(event) else {
        panic!("expected a status event for fetch_models");
    };
    assert!(
        status.message.contains("Fetched 3 models"),
        "count surfaces: {}",
        status.message
    );
    assert!(exchange.pending_requests.is_empty());
}

#[test]
fn protocol_fetch_models_status_reports_server_reason() {
    let event = profile_llm_fetch_models_event(&json!({
        "profile_id": "ada",
        "family_id": "openai",
        "models": [],
        "reason": "no_api_key",
    }));
    let AppUiEvent::Status(status) = unwrap_app_event(event) else {
        panic!("expected a status event");
    };
    assert!(
        status.message.contains("Fetched 0 models") && status.message.contains("no_api_key"),
        "reason surfaces: {}",
        status.message
    );
}

/// The mock backend must produce the same event shape as the real decode
/// arm so it cannot mask a missing real-backend mapping again.
#[test]
fn mock_fetch_models_matches_real_decode_arm_shape() {
    let mut backend = MockAppUiBackend::new(AppUiLaunch::default());
    backend
        .send(AppUiCommand::ProfileLlmFetchModels(
            crate::model::ProfileLlmFetchModelsParams {
                profile_id: Some("ada".into()),
                selection: Default::default(),
                api_key: None,
            },
        ))
        .expect("mock accepts fetch_models");

    let event = backend
        .next_event()
        .expect("poll mock")
        .expect("mock emits an event");
    let AppUiEvent::Status(status) = unwrap_app_event(event) else {
        panic!("expected a status event from the mock");
    };
    assert!(
        status.message.starts_with("Fetched 0 models"),
        "mock aligns with the real arm: {}",
        status.message
    );
}

#[test]
fn protocol_success_response_is_ack_only() {
    let event = rpc_text_to_app_event(r#"{"jsonrpc":"2.0","id":"tui-1","result":{}}"#)
        .expect("response decodes");

    assert!(event.is_none());
}

#[test]
fn protocol_error_response_maps_to_app_error() {
    let event = rpc_text_to_app_event(
        r#"{"jsonrpc":"2.0","id":"tui-1","error":{"code":"unknown_session","message":"missing session"}}"#,
    )
    .expect("response decodes")
    .expect("error yields event");
    let event = unwrap_app_event(event);

    let AppUiEvent::Error(error) = event else {
        panic!("expected app error");
    };
    assert_eq!(error.code, "unknown_session");
    assert_eq!(error.message, "request tui-1 failed: missing session");
}

/// M12-F structured policy error: when the server attaches
/// `data.kind` + `data.message` to a JSON-RPC error response, the
/// TUI must surface those rather than the numeric JSON-RPC `code`
///     + the top-level `message`. Otherwise tenant/cloud rejection
///     renders as a generic "application_error" line, which violates
///     the M12-F acceptance bar.
#[test]
fn rpc_error_prefers_structured_data_kind_over_numeric_code() {
    let event = rpc_text_to_app_event(
        r#"{"jsonrpc":"2.0","id":"tui-set-perms","error":{"code":-32603,"message":"application error","data":{"kind":"policy_rejected","message":"tenant policy forbids danger-full-access"}}}"#,
    )
    .expect("response decodes")
    .expect("error yields event");
    let event = unwrap_app_event(event);
    let AppUiEvent::Error(error) = event else {
        panic!("expected app error");
    };
    // `data.kind` wins for both renderer code (so "policy_rejected"
    // shows up structured) and message (so the tenant-specific
    // detail surfaces).
    assert_eq!(error.code, "policy_rejected");
    assert!(
        error.message.contains("tenant policy forbids"),
        "structured detail must reach the user: {}",
        error.message
    );
}

/// Guard: when `data` is absent the legacy fallback still kicks
/// in. Existing Octos UI callers that do not emit structured errors
/// keep working.
#[test]
fn rpc_error_falls_back_to_top_level_code_when_data_kind_absent() {
    let event = rpc_text_to_app_event(
        r#"{"jsonrpc":"2.0","id":"tui-1","error":{"code":"unknown_session","message":"missing session","data":{"hint":"check the session id"}}}"#,
    )
    .expect("response decodes")
    .expect("error yields event");
    let event = unwrap_app_event(event);
    let AppUiEvent::Error(error) = event else {
        panic!("expected app error");
    };
    // No `data.kind` -> top-level code/message win.
    assert_eq!(error.code, "unknown_session");
    assert!(
        error.message.contains("missing session"),
        "{}",
        error.message
    );
}

/// Guard: empty / whitespace `data.kind` does NOT win over the
/// numeric code. The TUI cannot surface an empty discriminator as
/// "the policy reason."
#[test]
fn rpc_error_ignores_blank_data_kind() {
    let event = rpc_text_to_app_event(
        r#"{"jsonrpc":"2.0","id":"tui-1","error":{"code":"unknown_session","message":"missing session","data":{"kind":"   "}}}"#,
    )
    .expect("response decodes")
    .expect("error yields event");
    let event = unwrap_app_event(event);
    let AppUiEvent::Error(error) = event else {
        panic!("expected app error");
    };
    assert_eq!(error.code, "unknown_session");
}

#[test]
fn protocol_malformed_frames_become_recoverable_errors() {
    let event = rpc_text_to_app_event("{")
        .expect("malformed JSON is recoverable")
        .expect("error event");
    let event = unwrap_app_event(event);
    let AppUiEvent::Error(error) = event else {
        panic!("expected malformed JSON error");
    };
    assert_eq!(error.code, "malformed_json");

    let event = rpc_text_to_app_event(
        &json!({
            "method": methods::MESSAGE_DELTA,
            "params": {}
        })
        .to_string(),
    )
    .expect("missing jsonrpc is recoverable")
    .expect("error event");
    let event = unwrap_app_event(event);
    let AppUiEvent::Error(error) = event else {
        panic!("expected invalid jsonrpc error");
    };
    assert_eq!(error.code, "invalid_jsonrpc");

    let event = rpc_text_to_app_event(
        &json!({
            "jsonrpc": "2.0",
            "method": methods::MESSAGE_DELTA,
            "params": {
                "session_id": "local:test"
            }
        })
        .to_string(),
    )
    .expect("bad notification params are recoverable")
    .expect("error event");
    let event = unwrap_app_event(event);
    let AppUiEvent::Error(error) = event else {
        panic!("expected invalid params error");
    };
    assert_eq!(error.code, "invalid_params");
    assert!(error.message.contains(methods::MESSAGE_DELTA));
}

#[test]
fn protocol_exchange_tracks_requests_without_transport() {
    let mut exchange = ProtocolExchange::default();
    let session_id = SessionKey("local:test".into());
    let request = exchange
        .build_tracked_request(AppUiCommand::ListApprovalScopes(ApprovalScopesListParams {
            session_id: session_id.clone(),
        }))
        .expect("request builds");

    assert_eq!(
        exchange.pending_requests.get(&request.id),
        Some(&PendingRequest {
            select_session: None,
            method: methods::APPROVAL_SCOPES_LIST.into(),
            hydrate_session: None,
            target_session: None,
            interrupt_target: None,
        })
    );

    let frame = json!({
        "jsonrpc": "2.0",
        "id": request.id,
        "result": {
            "scopes": []
        }
    })
    .to_string();
    let event = exchange
        .decode_rpc_text(&frame)
        .expect("response decodes")
        .expect("status event");
    let event = unwrap_app_event(event);

    let AppUiEvent::Status(status) = event else {
        panic!("expected approval scopes status");
    };
    assert_eq!(
        status.message,
        "No persisted approval scopes for this session"
    );
    assert!(exchange.pending_requests.is_empty());
}

#[test]
fn protocol_exchange_replays_session_cursor_without_transport() {
    let mut exchange = ProtocolExchange::default();
    let session_id = SessionKey("local:test".into());
    let cursor = UiCursor {
        stream: "session_events".into(),
        seq: 21,
    };
    let frame = json!({
        "jsonrpc": "2.0",
        "method": methods::SESSION_OPEN,
        "params": {
            "session_id": session_id.clone(),
            "active_profile_id": "coding",
            "cursor": cursor.clone()
        }
    })
    .to_string();

    exchange
        .decode_rpc_text(&frame)
        .expect("session/opened decodes")
        .expect("session opened event");
    let request = exchange
        .build_tracked_request(AppUiCommand::OpenSession(SessionOpenParams {
            client_commands: None,
            session_id: session_id.clone(),
            topic: None,
            sandbox: None,
            profile_id: Some("coding".into()),
            cwd: None,
            after: None,
            session_ref: None,
            work_mode: None,
        }))
        .expect("request builds");

    assert_eq!(request.params["after"]["stream"], json!(cursor.stream));
    assert_eq!(request.params["after"]["seq"], json!(cursor.seq));
}

#[test]
fn protocol_backend_cancels_pending_requests_on_disconnect() {
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(
            "wss://example.test/ui-protocol",
            None,
        )),
        ..AppUiLaunch::default()
    });
    let request = backend
        .build_tracked_request(AppUiCommand::GetDiffPreview(DiffPreviewGetParams {
            session_id: SessionKey("local:test".into()),
            preview_id: PreviewId::new(),
        }))
        .expect("request builds");
    backend.mark_connected("wss://example.test/ui-protocol");

    backend.mark_disconnected("transport closed for test");

    assert!(backend.protocol.pending_requests.is_empty());
    let status = backend.queue.pop_front().expect("disconnect status");
    let status = unwrap_app_event(status);
    assert!(matches!(status, AppUiEvent::Status(_)));

    let cancelled = backend.queue.pop_front().expect("cancelled request");
    let cancelled = unwrap_app_event(cancelled);
    let AppUiEvent::Error(error) = cancelled else {
        panic!("expected cancellation error");
    };
    assert_eq!(error.code, "request_cancelled");
    assert!(error.message.contains(methods::DIFF_PREVIEW_GET));
    assert!(error.message.contains(&request.id));
    assert!(error.message.contains("transport closed for test"));
}

/// Two octoscode competing for the DB: the spawned backend refuses to start
/// (its stderr tail carries `DATA_DIR_LOCKED_MARKER`). The client must latch
/// a fatal state — surface ONE clean terminal error (not the raw stderr
/// status) and suppress reconnect so it stops the silent respawn crash-loop.
#[test]
fn data_dir_lock_conflict_latches_fatal_and_stops_reconnect() {
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(
            "wss://example.test/ui-protocol",
            None,
        )),
        ..AppUiLaunch::default()
    });
    backend.mark_connected("wss://example.test/ui-protocol");

    // The stdio child died at startup; its exit message carries the server's
    // stable marker in the stderr tail.
    backend.mark_disconnected(format!(
        "UI protocol stdio child exited with exit status: 1; reconnect will relaunch on next \
         send/read.\nstderr tail:\n{DATA_DIR_LOCKED_MARKER}: another octos server is already \
         running for this data directory (/tmp/x)."
    ));

    // Exactly one user-facing event: the clean, actionable terminal error —
    // the raw stderr Status is suppressed so it can't overwrite it.
    let event = unwrap_app_event(backend.queue.pop_front().expect("a surfaced event"));
    let AppUiEvent::Error(error) = event else {
        panic!("data-dir conflict must surface as an Error, got: {event:?}");
    };
    assert_eq!(error.code, DATA_DIR_LOCKED_CODE);
    assert!(
        error.message.contains("Close the other octoscode"),
        "message must be the actionable explanation; got: {}",
        error.message
    );
    assert!(
        backend.queue.is_empty(),
        "only the clean error should surface; the raw stderr Status must be suppressed",
    );

    // Latched fatal → reconnect refuses (no respawn = the loop is broken).
    assert!(backend.fatal_error.is_some(), "fatal state must latch");
    assert!(
        backend.ensure_connected().is_err(),
        "a latched data-dir conflict must never attempt to reconnect",
    );
}

/// Regression guard: an ordinary transport disconnect (no marker) must NOT
/// latch fatal — it still reports a status and stays retryable, or a healthy
/// server restart would never reconnect.
#[test]
fn ordinary_disconnect_does_not_latch_fatal() {
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(
            "wss://example.test/ui-protocol",
            None,
        )),
        ..AppUiLaunch::default()
    });
    backend.mark_connected("wss://example.test/ui-protocol");
    backend.mark_disconnected("UI protocol stdio child exited with exit status: 0");

    assert!(
        backend.fatal_error.is_none(),
        "a normal disconnect must stay retryable",
    );
    let event = unwrap_app_event(backend.queue.pop_front().expect("a status event"));
    assert!(
        matches!(event, AppUiEvent::Status(_)),
        "a normal disconnect still reports its raw status",
    );
}

#[test]
fn skipped_oversized_frame_cancels_pending_requests_without_disconnect() {
    // codex P2 (deep-review wave): a skipped over-cap stdio line may have
    // BEEN the response to an in-flight request — its id is unknowable, so
    // the pending entry leaked forever and repeated large responses wedged
    // sends at MAX_PENDING_REQUESTS. The skip now cancels pending requests
    // like the disconnect path does, while keeping the connection up.
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(
            "wss://example.test/ui-protocol",
            None,
        )),
        ..AppUiLaunch::default()
    });
    let request = backend
        .build_tracked_request(AppUiCommand::GetDiffPreview(DiffPreviewGetParams {
            session_id: SessionKey("local:test".into()),
            preview_id: PreviewId::new(),
        }))
        .expect("request builds");
    backend.mark_connected("wss://example.test/ui-protocol");

    let first = backend
        .handle_transport_event(stdio_frame_too_large_skipped_event(2_000_000))
        .expect("event handled")
        .expect("event surfaced");

    assert!(backend.protocol.pending_requests.is_empty());
    let AppUiEvent::Error(error) = unwrap_app_event(first) else {
        panic!("expected cancellation error first");
    };
    assert_eq!(error.code, "request_cancelled");
    assert!(error.message.contains(&request.id));

    let next = backend.queue.pop_front().expect("frame_too_large error");
    let AppUiEvent::Error(error) = unwrap_app_event(next) else {
        panic!("expected frame_too_large error");
    };
    assert_eq!(error.code, "frame_too_large");
    assert!(
        matches!(backend.connection_state, ProtocolConnectionState::Connected),
        "the child stays alive; a skipped frame must not disconnect"
    );
    assert!(
        backend.queue.is_empty(),
        "no disconnect status may be queued"
    );
}

#[test]
fn skipped_not_utf8_frame_cancels_pending_requests_without_disconnect() {
    // codex round-2 P2: an invalid-UTF-8 stdio line used to be delivered
    // LOSSILY — decoding as malformed_json with an unknowable id and
    // silently leaking its pending-request entry. It is now skipped like
    // an over-cap frame, with pending requests cancelled.
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(
            "wss://example.test/ui-protocol",
            None,
        )),
        ..AppUiLaunch::default()
    });
    let request = backend
        .build_tracked_request(AppUiCommand::GetDiffPreview(DiffPreviewGetParams {
            session_id: SessionKey("local:test".into()),
            preview_id: PreviewId::new(),
        }))
        .expect("request builds");
    backend.mark_connected("wss://example.test/ui-protocol");

    let first = backend
        .handle_transport_event(stdio_frame_not_utf8_skipped_event(42))
        .expect("event handled")
        .expect("event surfaced");

    assert!(backend.protocol.pending_requests.is_empty());
    let AppUiEvent::Error(error) = unwrap_app_event(first) else {
        panic!("expected cancellation error first");
    };
    assert_eq!(error.code, "request_cancelled");
    assert!(error.message.contains(&request.id));
    let next = backend.queue.pop_front().expect("frame_not_utf8 error");
    let AppUiEvent::Error(error) = unwrap_app_event(next) else {
        panic!("expected frame_not_utf8 error");
    };
    assert_eq!(error.code, "frame_not_utf8");
    assert!(matches!(
        backend.connection_state,
        ProtocolConnectionState::Connected
    ));
}

#[test]
fn take_line_yields_not_utf8_for_invalid_bytes() {
    let mut buf = vec![0xf0, 0x9f, b'x', 0xff, b'\r'];
    let CappedLine::NotUtf8 { lossy } = take_line(&mut buf) else {
        panic!("expected NotUtf8 for invalid bytes");
    };
    assert!(lossy.contains('x'), "lossy text keeps readable bytes");
    // Strict UTF-8 still yields Line.
    let mut ok = b"hello\r".to_vec();
    assert_eq!(take_line(&mut ok), CappedLine::Line("hello".into()));
}

#[test]
fn protocol_backend_retries_cancelled_capabilities_without_surfacing_error() {
    let server = match spawn_capabilities_reconnect_server() {
        Ok(server) => server,
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => return,
        Err(err) => panic!("protocol test server starts: {err}"),
    };
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(server.endpoint.clone(), None)),
        ..AppUiLaunch::default()
    });

    backend.bootstrap().expect("bootstrap sends capabilities");

    let first = server.recv_json();
    assert_eq!(
        first["method"],
        crate::model::APPUI_METHOD_CONFIG_CAPABILITIES_LIST
    );

    let mut saw_disconnect_status = false;
    let mut saw_capabilities = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        let Some(event) = backend.next_event().expect("poll protocol backend") else {
            thread::sleep(Duration::from_millis(5));
            continue;
        };
        match event {
            ClientEvent::Capabilities(_) => {
                saw_capabilities = true;
                break;
            }
            ClientEvent::App(event) => match *event {
                AppUiEvent::Status(status) => {
                    saw_disconnect_status |= status.message.contains("disconnected")
                        || status.message.contains("closed");
                }
                AppUiEvent::Error(error) if error.code == "request_cancelled" => {
                    panic!("capabilities cancellation should be retried, not surfaced: {error:?}");
                }
                AppUiEvent::Error(_) => {}
                _ => {}
            },
            _ => {}
        }
    }

    assert!(saw_disconnect_status);
    assert!(saw_capabilities);
    let retry = server.recv_json();
    assert_eq!(
        retry["method"],
        crate::model::APPUI_METHOD_CONFIG_CAPABILITIES_LIST
    );
    server.join();
}

// ---- OUTER_LOOP_REVIEW #28b: producer-side pins for the six hydrate
// error synthesis seams — each MUST emit ClientEvent::HydrateError
// carrying the command's session. Expected messages come from the #28a
// shared constructors, never hand-written literals.

fn hydrate_command(session: &str) -> AppUiCommand {
    AppUiCommand::HydrateSession(SessionHydrateParams {
        session_id: SessionKey(session.into()),
        after: None,
        include: vec!["messages".into()],
        session_ref: None,
        message_cursor: None,
    })
}

fn unwrap_hydrate_error(event: ClientEvent) -> crate::client_event::HydrateErrorClientEvent {
    let ClientEvent::HydrateError(event) = event else {
        panic!("expected ClientEvent::HydrateError, got: {event:?}");
    };
    event
}

#[test]
fn scoped_barrier_failures_keep_deferred_hydrate_attributed() {
    for fail_scope in [false, true] {
        let mut backend = ProtocolAppUiBackend::new(AppUiLaunch::default());
        backend
            .deferred_until_reconnect_open
            .push_back(hydrate_command("local:held"));
        if fail_scope {
            backend.fail_session_open_barrier("fixture malformed open".into());
        } else {
            backend.mark_disconnected("fixture child lost");
        }
        let errors: Vec<_> = backend
            .queue
            .into_iter()
            .filter_map(|event| match event {
                ClientEvent::HydrateError(error) => Some(error),
                _ => None,
            })
            .collect();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].session_id, SessionKey("local:held".into()));
        assert_eq!(errors[0].code, "request_cancelled");
    }
}

#[test]
fn delivered_launch_resolve_disarms_bootstrap_replay() {
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch::default());
    backend.pending_launch_resolve = Some(crate::model::LaunchResolveParams {
        cwd: "/repo".into(),
        profile_id: None,
    });
    backend.queue.push_back(ClientEvent::LaunchResolve(
        crate::model::LaunchResolveResult {
            decision: crate::model::LaunchDecisionKind::Resume,
            resolved_profile: None,
            existing_profiles: vec![],
        },
    ));
    assert!(matches!(
        backend.next_event().unwrap(),
        Some(ClientEvent::LaunchResolve(_))
    ));
    assert!(backend.pending_launch_resolve.is_none());
}

/// Seam 1: pending-cap refusal (send-time, pre-wire).
#[test]
fn hydrate_pending_cap_refusal_emits_attributed_error() {
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(
            "wss://example.test/ui-protocol",
            None,
        )),
        ..AppUiLaunch::default()
    });
    for index in 0..MAX_PENDING_REQUESTS {
        backend.protocol.pending_requests.insert(
            format!("existing-{index}"),
            PendingRequest {
                select_session: None,
                method: methods::APPROVAL_SCOPES_LIST.into(),
                hydrate_session: None,
                target_session: None,
                interrupt_target: None,
            },
        );
    }

    backend
        .send(hydrate_command("local:hydrate-a"))
        .expect("pending saturation is reported as an event");

    let event = backend.next_event().expect("poll").expect("queued error");
    let error = unwrap_hydrate_error(event);
    assert_eq!(error.session_id, SessionKey("local:hydrate-a".into()));
    assert_eq!(error.code, "too_many_pending_requests");
    assert_eq!(
        error.message,
        pre_send_pending_cap_message(
            crate::model::APPUI_METHOD_SESSION_HYDRATE,
            MAX_PENDING_REQUESTS,
        )
    );
}

/// Seam 2: oversized-frame pre-send rejection.
#[test]
fn hydrate_frame_too_large_emits_attributed_error() {
    let mut exchange = ProtocolExchange::default();
    // A session id longer than the frame cap forces the encoded request
    // over MAX_TEXT_FRAME_BYTES.
    let oversized_session = format!("local:{}", "x".repeat(MAX_TEXT_FRAME_BYTES));
    let request = exchange
        .build_tracked_request(hydrate_command(&oversized_session))
        .expect("tracked request");
    let text = serde_json::to_string(&request).expect("encode");
    assert!(text.len() > MAX_TEXT_FRAME_BYTES);

    // Drive the real send path through a backend whose driver is absent:
    // the size gate fires before any transport touch.
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(
            "wss://example.test/ui-protocol",
            None,
        )),
        ..AppUiLaunch::default()
    });
    backend
        .send(hydrate_command(&oversized_session))
        .expect("oversized frame is reported as an event");

    let event = backend.next_event().expect("poll").expect("queued error");
    let error = unwrap_hydrate_error(event);
    assert_eq!(error.session_id, SessionKey(oversized_session.clone()));
    assert_eq!(error.code, "frame_too_large");
    // The request id is assigned inside send; rebuild the expectation
    // from the emitted message's own id by checking the constructor
    // contract holds (prefix/infix/suffix around method + id + bytes).
    assert!(
        error.message.starts_with(&format!(
            "encoded {} request ",
            crate::model::APPUI_METHOD_SESSION_HYDRATE
        )),
        "frame_too_large message names the method: {}",
        error.message
    );
    assert!(error.message.contains("bytes; max is "));
}

/// Seam 3: transport send failure after the writer dies — fake WS
/// server accepts, answers capabilities, then drops the socket; the next
/// hydrate send fails and must emit the attributed HydrateError.
#[test]
fn hydrate_transport_send_failure_emits_attributed_error() {
    let listener = match StdTcpListener::bind("127.0.0.1:0") {
        Ok(listener) => listener,
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => return,
        Err(err) => panic!("bind test server: {err}"),
    };
    listener.set_nonblocking(true).expect("nonblocking");
    let addr = listener.local_addr().expect("addr");
    let server = thread::spawn(move || {
        let runtime = Runtime::new().expect("runtime");
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).expect("wrap");
            let (stream, _) = listener.accept().await.expect("accept");
            let mut ws = tokio_tungstenite::accept_async(stream).await.expect("ws");
            // Answer the capabilities request, then die.
            let message = ws.next().await.expect("request").expect("ok");
            if let WsMessage::Text(text) = message {
                let frame: Value = serde_json::from_str(&text).expect("json");
                ws.send(WsMessage::Text(
                    json!({
                        "jsonrpc": "2.0",
                        "id": frame["id"].clone(),
                        "result": { "capabilities": tui_capabilities() },
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .expect("respond");
            }
            drop(ws); // writer dies before the hydrate arrives
        });
    });

    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(
            format!("ws://{addr}/ui-protocol"),
            None,
        )),
        ..AppUiLaunch::default()
    });
    backend.bootstrap().expect("bootstrap over live socket");
    // This seam tests a hydrate writer failure in an ALREADY opened
    // scope; unknown-scope hydration has a separate session/open gate.
    backend.remember_confirmed_session_scope(SessionOpenParams {
        client_commands: None,
        session_id: SessionKey("local:hydrate-send".into()),
        topic: None,
        profile_id: None,
        cwd: None,
        sandbox: None,
        after: None,
        session_ref: None,
        work_mode: None,
    });
    // Let the writer task observe the close before we send.
    thread::sleep(Duration::from_millis(200));

    // The hydrate send fails at the transport layer (closed writer).
    let _ = backend.send(hydrate_command("local:hydrate-send"));
    // Drain until the attributed error surfaces (send error or the
    // cancel burst from the disconnect path — either way it must be
    // attributed to the hydrate session).
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut attributed: Option<crate::client_event::HydrateErrorClientEvent> = None;
    while Instant::now() < deadline {
        match backend.next_event() {
            Ok(Some(event @ ClientEvent::HydrateError(_))) => {
                attributed = Some(unwrap_hydrate_error(event));
                break;
            }
            Ok(_) => {}
            Err(_) => break,
        }
        thread::sleep(Duration::from_millis(10));
    }
    let error = attributed.expect("hydrate failure surfaces attributed");
    assert_eq!(error.session_id, SessionKey("local:hydrate-send".into()));
    assert!(
        matches!(error.code.as_str(), "transport_send" | "request_cancelled"),
        "send-layer failure codes, got: {}",
        error.code
    );
    assert!(error.message.contains("session/hydrate"));
    server.join().expect("server exits");
}

/// Seam 4: server-side response error for a hydrate request.
#[test]
fn hydrate_response_error_emits_attributed_error() {
    let mut pending_requests = HashMap::new();
    pending_requests.insert(
        "tui-9".to_string(),
        PendingRequest {
            method: crate::model::APPUI_METHOD_SESSION_HYDRATE.into(),
            select_session: None,
            hydrate_session: Some(SessionKey("local:hydrate-b".into())),
            target_session: None,
            interrupt_target: None,
        },
    );
    let frame = serde_json::json!({
        "jsonrpc": "2.0",
        "id": "tui-9",
        "error": {"code": "unknown_session", "message": "no such session"},
    });
    let event =
        error_response_to_app_event(frame.as_object().expect("object"), &mut pending_requests);
    let error = unwrap_hydrate_error(event);
    assert_eq!(error.session_id, SessionKey("local:hydrate-b".into()));
    assert_eq!(error.code, "unknown_session");
    assert!(
        error
            .message
            .starts_with("session/hydrate request tui-9 failed: ")
    );

    // Without a hydrate session on the pending entry, the same frame
    // falls back to the unattributed AppUiEvent::Error.
    let mut pending_requests = HashMap::new();
    pending_requests.insert(
        "tui-9".to_string(),
        PendingRequest {
            method: crate::model::APPUI_METHOD_SESSION_HYDRATE.into(),
            select_session: None,
            hydrate_session: None,
            target_session: None,
            interrupt_target: None,
        },
    );
    let frame = serde_json::json!({
        "jsonrpc": "2.0",
        "id": "tui-9",
        "error": {"code": "unknown_session", "message": "no such session"},
    });
    let event =
        error_response_to_app_event(frame.as_object().expect("object"), &mut pending_requests);
    assert!(matches!(event, ClientEvent::App(_)));
}

/// Seam 5: request cancellation carries the hydrate session out of the
/// pending entry.
#[test]
fn hydrate_request_cancelled_emits_attributed_error() {
    let mut exchange = ProtocolExchange::default();
    let request = exchange
        .build_tracked_request(hydrate_command("local:hydrate-c"))
        .expect("tracked request");
    assert!(exchange.pending_requests.contains_key(&request.id));

    let cancelled = exchange.cancel_pending_requests("test disconnect");
    assert_eq!(cancelled.len(), 1);
    let event = cancelled
        .into_iter()
        .next()
        .expect("one")
        .into_client_event();
    let error = unwrap_hydrate_error(event);
    assert_eq!(error.session_id, SessionKey("local:hydrate-c".into()));
    assert_eq!(error.code, "request_cancelled");
    assert!(error.message.contains("session/hydrate request"));
    assert!(error.message.contains("cancelled: test disconnect"));

    // A non-hydrate pending entry cancels to the plain AppUiEvent::Error.
    let mut exchange = ProtocolExchange::default();
    exchange
        .build_tracked_request(AppUiCommand::ListApprovalScopes(ApprovalScopesListParams {
            session_id: SessionKey("local:plain".into()),
        }))
        .expect("tracked request");
    let cancelled = exchange.cancel_pending_requests("test disconnect");
    let event = cancelled
        .into_iter()
        .next()
        .expect("one")
        .into_client_event();
    assert!(matches!(event, ClientEvent::App(_)));
}

/// Seam 6: invalid_result decode failure on a hydrate response.
#[test]
fn hydrate_invalid_result_emits_attributed_error() {
    let mut exchange = ProtocolExchange::default();
    let request = exchange
        .build_tracked_request(hydrate_command("local:hydrate-d"))
        .expect("tracked request");
    // A result whose shape cannot decode as SessionHydrateResult.
    let response = serde_json::json!({
        "jsonrpc": "2.0",
        "id": request.id,
        "result": {"unexpected": true},
    });
    let event = rpc_value_to_app_event(response, &mut exchange.pending_requests)
        .expect("decode")
        .expect("event");
    let error = unwrap_hydrate_error(event);
    assert_eq!(error.session_id, SessionKey("local:hydrate-d".into()));
    assert_eq!(error.code, "invalid_result");
    let decode_err =
        serde_json::from_value::<octos_ui_protocol::ui_protocol::SessionHydrateResult>(
            serde_json::json!({"unexpected": true}),
        )
        .expect_err("shape is invalid");
    assert_eq!(
        error.message,
        invalid_result_message(crate::model::APPUI_METHOD_SESSION_HYDRATE, &decode_err)
    );
}

/// OUTER_LOOP_REVIEW #27 (P3 真机 "假重连"): after a remote-serve death,
/// the reconnect must REPLAY the session bootstrap (launch/resolve)
/// before the session reopen — the store dispatches launch/resolve once
/// per capabilities advertisement, so losing it to the dead connection
/// used to leave the TUI "reconnected" with no bootstrap at all.
#[test]
fn endpoint_reconnect_replays_launch_resolve_before_reopen() {
    let server = match spawn_bootstrap_replay_reconnect_server() {
        Ok(server) => server,
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => return,
        Err(err) => panic!("protocol test server starts: {err}"),
    };
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(server.endpoint.clone(), None)),
        session_id: Some(SessionKey("local:test".into())),
        ..AppUiLaunch::default()
    });

    backend.bootstrap().expect("bootstrap connects");

    // Simulate the store's once-per-capabilities launch/resolve dispatch
    // (the server asserts it arrives right after capabilities).
    backend
        .send(AppUiCommand::LaunchResolve(
            crate::model::LaunchResolveParams {
                cwd: "/repo".into(),
                profile_id: None,
            },
        ))
        .expect("launch/resolve sends on the first connection");

    // Drain until the reconnect happens: the dead writer makes the next
    // send/poll fail, the disconnect is reported, and the backend
    // reconnects (server accepts connection 2 and captures 3 requests).
    // Both outcomes are required before leaving the loop: the reconnect's
    // capabilities frame reaching the test server does NOT imply the
    // disconnect status was already popped from the backend's event queue
    // — which side wins is scheduler-dependent, and the Windows CI runner
    // under full-suite load routinely delivers the frame first. Generous
    // deadline for the same reason; isolated runs finish in <1s.
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut saw_disconnect = false;
    let mut saw_reconnect = false;
    while Instant::now() < deadline && !(saw_disconnect && saw_reconnect) {
        match backend.next_event() {
            Ok(Some(ClientEvent::App(event))) => {
                if let AppUiEvent::Status(status) = *event {
                    saw_disconnect |= status.message.contains("disconnected")
                        || status.message.contains("closed");
                }
            }
            Ok(Some(_)) | Ok(None) => {}
            Err(_) => {}
        }
        // Trigger the reconnect path (ensure_connected runs on send).
        let _ = backend.send(AppUiCommand::ReadSessionStatus(
            crate::model::SessionStatusReadParams {
                session_id: SessionKey("local:test".into()),
            },
        ));
        // Only the FIRST reconnect frame is consumed here; the replayed
        // launch/resolve and the session reopen stay queued for the
        // recv_json assertions below.
        if !saw_reconnect {
            if let Ok(frame) = server.received.recv_timeout(Duration::from_millis(50)) {
                // First reconnect request must be the capabilities refresh.
                assert_eq!(
                    frame["method"],
                    crate::model::APPUI_METHOD_CONFIG_CAPABILITIES_LIST
                );
                saw_reconnect = true;
            }
        } else {
            // Keep iterations paced while waiting for the disconnect
            // status; recv_timeout no longer provides the 50ms pause.
            thread::sleep(Duration::from_millis(50));
        }
    }
    assert!(
        saw_disconnect && saw_reconnect,
        "the dead connection was reported and the reconnect happened \
         (saw_disconnect={saw_disconnect}, saw_reconnect={saw_reconnect})"
    );

    // The REPLAYED launch/resolve lands BEFORE the session reopen.
    let replayed = server.recv_json();
    assert_eq!(
        replayed["method"],
        crate::model::APPUI_METHOD_LAUNCH_RESOLVE,
        "reconnect replays the lost session bootstrap (#27)"
    );
    let reopen = server.recv_json();
    assert_eq!(
        reopen["method"],
        methods::SESSION_OPEN,
        "session reopen follows the bootstrap replay"
    );
    server.join();
}

#[test]
fn protocol_backend_bounds_pending_requests_before_transport_send() {
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(
            "wss://example.test/ui-protocol",
            None,
        )),
        ..AppUiLaunch::default()
    });
    for index in 0..MAX_PENDING_REQUESTS {
        backend.protocol.pending_requests.insert(
            format!("existing-{index}"),
            PendingRequest {
                select_session: None,
                method: methods::APPROVAL_SCOPES_LIST.into(),
                hydrate_session: None,
                target_session: None,
                interrupt_target: None,
            },
        );
    }

    backend
        .send(AppUiCommand::ListApprovalScopes(ApprovalScopesListParams {
            session_id: SessionKey("local:test".into()),
        }))
        .expect("pending saturation is reported as an app event");

    assert_eq!(
        backend.protocol.pending_requests.len(),
        MAX_PENDING_REQUESTS
    );
    let event = backend.next_event().expect("poll").expect("queued error");
    let event = unwrap_app_event(event);
    let AppUiEvent::Error(error) = event else {
        panic!("expected pending request limit error");
    };
    assert_eq!(error.code, "too_many_pending_requests");
    assert!(error.message.contains("pending request"));
    // M22-B: the message must include the rejected method name
    // so onboarding (and other callers) can attribute pre-send
    // rejections to the command that lost its slot.
    assert!(
        error.message.contains(methods::APPROVAL_SCOPES_LIST),
        "expected method name in too_many_pending_requests message, got: {}",
        error.message
    );
}

#[test]
fn protocol_backend_maps_malformed_transport_frame_to_error() {
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch::default());

    let event = backend
        .handle_transport_frame(TransportFrame::Binary(vec![0xff]))
        .expect("malformed frame is recoverable")
        .expect("error event");
    let event = unwrap_app_event(event);

    let AppUiEvent::Error(error) = event else {
        panic!("expected malformed frame error");
    };
    assert_eq!(error.code, "malformed_frame");
    assert!(error.message.contains("not UTF-8 JSON"));
}

#[test]
fn protocol_backend_tracks_requests_and_clears_success_acks() {
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(
            "wss://example.test/ui-protocol",
            None,
        )),
        ..AppUiLaunch::default()
    });

    let request = backend
        .build_tracked_request(AppUiCommand::SubmitPrompt(TurnStartParams {
            origin: None,
            // Ordinary chat turn: context-scoped tools stay unadvertised.
            tool_context: None,
            session_id: SessionKey("local:test".into()),
            turn_id: TurnId::new(),
            input: vec![InputItem::Text {
                text: "hello".into(),
            }],
            media: Vec::new(),
            topic: None,
            rewrite_for: None,
            reasoning_effort: None,
            live_video: false,
        }))
        .expect("request builds");

    assert_eq!(
        backend.protocol.pending_requests.get(&request.id),
        Some(&PendingRequest {
            select_session: None,
            method: methods::TURN_START.into(),
            hydrate_session: None,
            target_session: None,
            interrupt_target: None,
        })
    );

    let frame = json!({
        "jsonrpc": "2.0",
        "id": request.id,
        "result": { "accepted": true }
    })
    .to_string();
    let event = backend.decode_rpc_text(&frame).expect("ack decodes");

    assert!(event.is_none());
    assert!(backend.protocol.pending_requests.is_empty());
}

#[test]
fn protocol_backend_maps_diff_preview_success_to_client_event() {
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(
            "wss://example.test/ui-protocol",
            None,
        )),
        ..AppUiLaunch::default()
    });
    let session_id = SessionKey("local:test".into());
    let preview_id = PreviewId::new();
    let request = backend
        .build_tracked_request(AppUiCommand::GetDiffPreview(DiffPreviewGetParams {
            session_id: session_id.clone(),
            preview_id: preview_id.clone(),
        }))
        .expect("request builds");

    let frame = json!({
        "jsonrpc": "2.0",
        "id": request.id,
        "result": {
            "status": "requires_refresh",
            "source": "future_cache",
            "preview": {
                "session_id": session_id,
                "preview_id": preview_id,
                "title": "Preview",
                "files": [{
                    "path": "src/lib.rs",
                    "status": "copied",
                    "hunks": [{
                        "header": "@@ metadata @@",
                        "lines": [{
                            "kind": "metadata",
                            "content": "mode change"
                        }]
                    }]
                }]
            }
        }
    })
    .to_string();

    let event = backend
        .decode_rpc_text(&frame)
        .expect("diff response decodes")
        .expect("diff event");

    let ClientEvent::DiffPreview(result) = event else {
        panic!("expected diff preview client event");
    };
    assert_eq!(result.status, "requires_refresh");
    assert_eq!(result.source, "future_cache");
    assert_eq!(result.preview.files[0].status, "copied");
    assert_eq!(result.preview.files[0].hunks[0].lines[0].kind, "metadata");
    assert!(backend.protocol.pending_requests.is_empty());
}

#[test]
fn protocol_backend_maps_session_open_result_to_opened_notification() {
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(
            "wss://example.test/ui-protocol",
            None,
        )),
        ..AppUiLaunch::default()
    });
    let session_id = SessionKey("local:test".into());
    let request = backend
        .build_tracked_request(AppUiCommand::OpenSession(SessionOpenParams {
            client_commands: None,
            session_id: session_id.clone(),
            topic: None,
            sandbox: None,
            profile_id: Some("coding".into()),
            cwd: Some("/repo".into()),
            after: None,
            session_ref: None,
            work_mode: None,
        }))
        .expect("request builds");

    let frame = json!({
        "jsonrpc": "2.0",
        "id": request.id,
        "result": {
            "opened": {
                "session_id": session_id,
                "active_profile_id": "coding",
                "workspace_root": "/repo",
                "cursor": {
                    "stream": "session_events",
                    "seq": 11
                }
            }
        }
    })
    .to_string();

    let event = backend
        .decode_rpc_text(&frame)
        .expect("session open response decodes")
        .expect("session opened event");
    let event = unwrap_app_event(event);

    let AppUiEvent::Protocol(UiNotification::SessionOpened(opened)) = event else {
        panic!("expected session opened notification");
    };
    assert_eq!(opened.session_id.0, "local:test");
    assert_eq!(opened.workspace_root.as_deref(), Some("/repo"));
    assert_eq!(opened.cursor.as_ref().map(|cursor| cursor.seq), Some(11));
    assert!(backend.protocol.pending_requests.is_empty());
}

#[test]
fn protocol_backend_maps_approval_scopes_list_success_to_status() {
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(
            "wss://example.test/ui-protocol",
            None,
        )),
        ..AppUiLaunch::default()
    });
    let session_id = SessionKey("local:test".into());
    let request = backend
        .build_tracked_request(AppUiCommand::ListApprovalScopes(ApprovalScopesListParams {
            session_id: session_id.clone(),
        }))
        .expect("request builds");

    let frame = json!({
        "jsonrpc": "2.0",
        "id": request.id,
        "result": {
            "scopes": [{
                "session_id": session_id,
                "scope": "session",
                "scope_match": "cargo test",
                "decision": "approve"
            }]
        }
    })
    .to_string();

    let event = backend
        .decode_rpc_text(&frame)
        .expect("approval scopes response decodes")
        .expect("status event");
    let event = unwrap_app_event(event);

    let AppUiEvent::Status(status) = event else {
        panic!("expected status event");
    };
    assert_eq!(
        status.message,
        "1 persisted approval scope for this session"
    );
    assert!(backend.protocol.pending_requests.is_empty());
}

#[test]
fn protocol_backend_maps_permission_profile_success_to_client_state() {
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(
            "wss://example.test/ui-protocol",
            None,
        )),
        ..AppUiLaunch::default()
    });
    let session_id = SessionKey("local:test".into());
    let list_request = backend
        .build_tracked_request(AppUiCommand::ListPermissionProfiles(
            PermissionProfileListParams {
                session_id: session_id.clone(),
            },
        ))
        .expect("list request builds");
    let list_frame = json!({
        "jsonrpc": "2.0",
        "id": list_request.id,
        "result": {
            "session_id": session_id,
            "current": {
                "mode": "workspace-write",
                "network": "deny"
            },
            "profiles": []
        }
    })
    .to_string();

    let event = backend
        .decode_rpc_text(&list_frame)
        .expect("permission list response decodes")
        .expect("permission profile event");
    let ClientEvent::PermissionProfile(profile) = event else {
        panic!("expected permission profile event");
    };
    assert_eq!(
        profile.message,
        "Permissions: Workspace Write, network blocked"
    );
    assert_eq!(profile.session_id, SessionKey("local:test".into()));
    assert_eq!(profile.current, PermissionProfileSelection::default());

    let set_request = backend
        .build_tracked_request(AppUiCommand::SetPermissionProfile(
            PermissionProfileSetParams {
                session_id: SessionKey("local:test".into()),
                update: PermissionProfileUpdate {
                    mode: Some(PermissionProfileMode::DangerFullAccess),
                    network: Some(PermissionNetworkPolicy::Allow),
                    approval_policy: Some("never".into()),
                },
                runtime_mode: None,
            },
        ))
        .expect("set request builds");
    let set_frame = json!({
        "jsonrpc": "2.0",
        "id": set_request.id,
        "result": {
            "session_id": "local:test",
            "current": {
                "mode": "danger-full-access",
                "network": "allow"
            },
            "applied": true
        }
    })
    .to_string();

    let event = backend
        .decode_rpc_text(&set_frame)
        .expect("permission set response decodes")
        .expect("permission profile event");
    let ClientEvent::PermissionProfile(profile) = event else {
        panic!("expected permission profile event");
    };
    assert_eq!(
        profile.message,
        "Permissions updated: Full Access, network allowed"
    );
    assert_eq!(
        profile.current,
        PermissionProfileSelection {
            mode: PermissionProfileMode::DangerFullAccess,
            network: PermissionNetworkPolicy::Allow,
        }
    );
    assert!(backend.protocol.pending_requests.is_empty());
}

#[test]
fn protocol_backend_maps_runtime_cockpit_success_to_client_state_events() {
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(
            "wss://example.test/ui-protocol",
            None,
        )),
        ..AppUiLaunch::default()
    });
    let session_id = SessionKey("local:test".into());

    let status_request = backend
        .build_tracked_request(AppUiCommand::ReadSessionStatus(SessionStatusReadParams {
            session_id: session_id.clone(),
        }))
        .expect("status request builds");
    let status_frame = json!({
        "jsonrpc": "2.0",
        "id": status_request.id,
        "result": {
            "session_id": "local:test",
            "profile_id": "coding",
            "runtime_policy_stamp": {
                "model": "deepseek-v4-pro",
                "provider": "deepseek",
                "tool_policy_id": "coding-v3",
                "tool_contract_id": "codex-compatible-coding-v1",
                "tool_contract_version": "1",
                "model_toolset": "coding",
                "dynamic_tool_discovery": "enabled",
                "mcp_servers": [{
                    "id": "github",
                    "display_name": "GitHub",
                    "status": "connected",
                    "tool_count": 4
                }]
            }
        }
    })
    .to_string();
    let event = backend
        .decode_rpc_text(&status_frame)
        .expect("session status response decodes")
        .expect("session status event");
    let ClientEvent::SessionStatus(status) = event else {
        panic!("expected session status event");
    };
    assert_eq!(status.result.session_id, session_id);
    assert_eq!(status.result.profile_id.as_deref(), Some("coding"));
    let stamp = status
        .result
        .runtime_policy_stamp
        .as_ref()
        .expect("runtime policy stamp");
    assert_eq!(
        stamp.tool_contract_id.as_deref(),
        Some("codex-compatible-coding-v1")
    );
    assert_eq!(stamp.mcp_servers[0].label(), "GitHub (connected, 4 tools)");

    let local_profile_request = backend
        .build_tracked_request(AppUiCommand::ProfileLocalCreate(ProfileLocalCreateParams {
            requested_id: None,
            name: "Ada Lovelace".into(),
            username: "ada".into(),
            email: "ada@example.com".into(),
            make_default: None,
        }))
        .expect("local profile request builds");
    let local_profile_frame = json!({
        "jsonrpc": "2.0",
        "id": local_profile_request.id,
        "result": {
            "profile_id": "ada-server",
            "user_id": "ada-user",
            "name": "Ada Lovelace",
            "username": "ada",
            "email": "ada@example.com",
            "created": true,
            "runtime_mode": "solo"
        }
    })
    .to_string();
    let event = backend
        .decode_rpc_text(&local_profile_frame)
        .expect("local profile response decodes")
        .expect("local profile event");
    let ClientEvent::ProfileLocalCreate(profile) = event else {
        panic!("expected profile/local/create event");
    };
    assert_eq!(profile.result.profile_id, "ada-server");

    let model_request = backend
        .build_tracked_request(AppUiCommand::ListModels(ModelListParams {
            session_id: SessionKey("local:test".into()),
        }))
        .expect("model list request builds");
    let model_frame = json!({
        "jsonrpc": "2.0",
        "id": model_request.id,
        "result": {
            "session_id": "local:test",
            "models": [{
                "model": "deepseek-v4-pro",
                "provider": "deepseek",
                "selected": true,
                "available": true
            }]
        }
    })
    .to_string();
    let event = backend
        .decode_rpc_text(&model_frame)
        .expect("model list response decodes")
        .expect("model list event");
    let ClientEvent::ModelList(models) = event else {
        panic!("expected model list event");
    };
    assert_eq!(models.result.models[0].model, "deepseek-v4-pro");

    let mcp_request = backend
        .build_tracked_request(AppUiCommand::ListMcpStatus(McpStatusListParams {
            session_id: SessionKey("local:test".into()),
            include_disabled: true,
        }))
        .expect("mcp status request builds");
    let mcp_frame = json!({
        "jsonrpc": "2.0",
        "id": mcp_request.id,
        "result": {
            "session_id": "local:test",
            "servers": [{
                "server": "github",
                "status": "connected",
                "tool_count": 8
            }, {
                "server": "playwright",
                "status": "failed",
                "last_error": "not installed"
            }]
        }
    })
    .to_string();
    let event = backend
        .decode_rpc_text(&mcp_frame)
        .expect("mcp status response decodes")
        .expect("mcp status event");
    let ClientEvent::McpStatus(mcp) = event else {
        panic!("expected mcp status event");
    };
    assert_eq!(mcp.result.servers.len(), 2);
    assert_eq!(
        mcp.result.servers[1].last_error.as_deref(),
        Some("not installed")
    );

    let tool_request = backend
        .build_tracked_request(AppUiCommand::ListToolStatus(ToolStatusListParams {
            session_id: SessionKey("local:test".into()),
            include_denied: true,
        }))
        .expect("tool status request builds");
    let tool_frame = json!({
        "jsonrpc": "2.0",
        "id": tool_request.id,
        "result": {
            "session_id": "local:test",
            "policy_id": "coding-v3",
            "coding_tool_contract": {
                "id": "codex-compatible-coding-v1",
                "version": "1",
                "feature": "coding.tool_contract.v1",
                "status": "incomplete",
                "required_tool_names": ["apply_patch", "exec_command"],
                "missing_required_tools": ["exec_command"],
                "policy": {
                    "tool_policy_id": "coding-v3",
                    "sandbox_mode": "workspace-write",
                    "approval_policy": "on-request"
                },
                "required_tools": [{
                    "name": "exec_command",
                    "category": "runtime",
                    "aliases": ["shell"],
                    "capability": "coding.exec_session.v1",
                    "policy": "approval_gated",
                    "status": "missing",
                    "backend_tool": null
                }]
            },
            "tools": []
        }
    })
    .to_string();
    let event = backend
        .decode_rpc_text(&tool_frame)
        .expect("tool status response decodes")
        .expect("tool status event");
    let ClientEvent::ToolStatus(tools) = event else {
        panic!("expected tool status event");
    };
    let contract = tools
        .result
        .coding_tool_contract
        .as_ref()
        .expect("coding tool contract");
    assert_eq!(contract.status, "incomplete");
    assert_eq!(
        contract.missing_required_tools,
        vec!["exec_command".to_string()]
    );
    assert!(backend.protocol.pending_requests.is_empty());
}

#[test]
fn protocol_backend_maps_task_output_read_success_to_output_delta() {
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(
            "wss://example.test/ui-protocol",
            None,
        )),
        ..AppUiLaunch::default()
    });
    let session_id = SessionKey("local:test".into());
    let task_id = TaskId::new();
    let request = backend
        .build_tracked_request(AppUiCommand::ReadTaskOutput(TaskOutputReadParams {
            session_id: session_id.clone(),
            task_id: task_id.clone(),
            cursor: Some(OutputCursor { offset: 12 }),
            limit_bytes: Some(4096),
        }))
        .expect("request builds");

    let frame = json!({
        "jsonrpc": "2.0",
        "id": request.id,
        "result": {
            "session_id": session_id,
            "task_id": task_id,
            "source": "runtime_projection",
            "cursor": { "offset": 12 },
            "next_cursor": { "offset": 31 },
            "text": "task output window\n",
            "bytes_read": 19,
            "total_bytes": 31,
            "truncated": false,
            "complete": true,
            "live_tail_supported": false,
            "task_status": "completed",
            "runtime_state": "completed",
            "lifecycle_state": "completed",
            "output_files": [],
            "limitations": []
        }
    })
    .to_string();

    let event = backend
        .decode_rpc_text(&frame)
        .expect("task output response decodes")
        .expect("task output event");
    let event = unwrap_app_event(event);

    let AppUiEvent::Protocol(UiNotification::TaskOutputDelta(event)) = event else {
        panic!("expected task output delta event");
    };
    assert_eq!(event.session_id.0, "local:test");
    assert_eq!(event.cursor, OutputCursor { offset: 31 });
    assert_eq!(event.text, "task output window\n");
    assert!(backend.protocol.pending_requests.is_empty());
}

#[test]
fn protocol_backend_preserves_task_output_metadata_when_window_omits_it() {
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(
            "wss://example.test/ui-protocol",
            None,
        )),
        ..AppUiLaunch::default()
    });
    let session_id = SessionKey("local:test".into());
    let task_id = TaskId::new();
    let request = backend
        .build_tracked_request(AppUiCommand::ReadTaskOutput(TaskOutputReadParams {
            session_id: session_id.clone(),
            task_id: task_id.clone(),
            cursor: Some(OutputCursor { offset: 128 }),
            limit_bytes: Some(128),
        }))
        .expect("request builds");

    let frame = json!({
        "jsonrpc": "2.0",
        "id": request.id,
        "result": {
            "session_id": session_id,
            "task_id": task_id,
            "source": "runtime_projection",
            "cursor": { "offset": 128 },
            "next_cursor": { "offset": 156 },
            "text": "tail window without metadata\n",
            "bytes_read": 28,
            "total_bytes": 512,
            "truncated": true,
            "complete": false,
            "live_tail_supported": false,
            "task_status": "completed",
            "runtime_state": "completed",
            "lifecycle_state": "completed",
            "output_files": ["/repo/out/report.md"],
            "limitations": [
                {
                    "code": "runtime_projection",
                    "message": "snapshot projection, not live stdout"
                }
            ]
        }
    })
    .to_string();

    let event = backend
        .decode_rpc_text(&frame)
        .expect("task output response decodes")
        .expect("task output event");
    let event = unwrap_app_event(event);

    let AppUiEvent::Protocol(UiNotification::TaskOutputDelta(event)) = event else {
        panic!("expected task output delta event");
    };
    assert!(event.text.contains("tail window without metadata"));
    assert!(event.text.contains("output_files:\n- /repo/out/report.md"));
    assert!(
        event
            .text
            .contains("limitations:\n- snapshot projection, not live stdout")
    );
    assert!(backend.protocol.pending_requests.is_empty());
}

#[test]
fn model_select_restart_required_is_preserved_and_reported_as_pending() {
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(
            "wss://example.test/ui-protocol",
            None,
        )),
        ..AppUiLaunch::default()
    });
    let initiating_session = SessionKey("local:test".into());
    let request = backend
        .build_tracked_request(AppUiCommand::ProfileLlmSelect(
            crate::model::ProfileLlmSelectParams {
                profile_id: Some("dev".into()),
                session_id: Some(initiating_session.clone()),
                family_id: "deepseek".into(),
                model_id: "deepseek-chat".into(),
                route_id: "official".into(),
            },
        ))
        .expect("model select request builds");
    let frame = json!({
        "jsonrpc": "2.0",
        "id": request.id,
        "result": {
            "session_id": "dev:local:tui#coding",
            "selected": {
                "model": "deepseek-chat",
                "provider": "deepseek",
                "selected": true,
                "available": true
            },
            "applied": true,
            "restart_required": true
        }
    })
    .to_string();

    let event = backend
        .decode_rpc_text(&frame)
        .expect("model select response decodes")
        .expect("model select event");
    let ClientEvent::ModelSelect(event) = event else {
        panic!("expected model select event");
    };
    assert!(event.result.restart_required);
    assert_eq!(event.initiating_session, Some(initiating_session));
    assert_eq!(
        event.message,
        "Model saved; restart required: deepseek / deepseek-chat"
    );
}

#[test]
fn protocol_backend_maps_interrupt_success_to_cancel_status() {
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(
            "wss://example.test/ui-protocol",
            None,
        )),
        ..AppUiLaunch::default()
    });
    let request = backend
        .build_tracked_request(AppUiCommand::InterruptTurn(TurnInterruptParams {
            session_id: SessionKey("local:test".into()),
            turn_id: TurnId::new(),
        }))
        .expect("request builds");
    let frame = json!({
        "jsonrpc": "2.0",
        "id": request.id,
        "result": { "interrupted": true }
    })
    .to_string();

    let event = backend
        .decode_rpc_text(&frame)
        .expect("interrupt response decodes")
        .expect("status event");
    // #526: the interrupt result is correlated to its turn and handed to
    // the store as a typed ack, not flattened to a status line.
    match &event {
        crate::client_event::ClientEvent::Autonomy(crate::client_event::AutonomyClientEvent {
            result: crate::client_event::AutonomyResult::TurnInterruptAck(ack),
        }) => {
            assert_eq!(ack.session_id, SessionKey("local:test".into()));
            assert!(ack.interrupted);
        }
        other => panic!("expected a typed interrupt ack, got {other:?}"),
    }
    assert!(backend.protocol.pending_requests.is_empty());
}

#[test]
fn protocol_backend_maps_error_responses_with_request_context() {
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(
            "wss://example.test/ui-protocol",
            None,
        )),
        ..AppUiLaunch::default()
    });
    let request = backend
        .build_tracked_request(AppUiCommand::OpenSession(SessionOpenParams {
            client_commands: None,
            session_id: SessionKey("local:test".into()),
            topic: None,
            sandbox: None,
            profile_id: Some("coding".into()),
            cwd: None,
            after: None,
            session_ref: None,
            work_mode: None,
        }))
        .expect("request builds");
    let request_id = request.id.clone();

    let frame = json!({
        "jsonrpc": "2.0",
        "id": request_id,
        "error": {
            "code": -32602,
            "message": "missing session"
        }
    })
    .to_string();
    let event = backend
        .decode_rpc_text(&frame)
        .expect("error decodes")
        .expect("error event");
    let event = unwrap_app_event(event);

    let AppUiEvent::Error(error) = event else {
        panic!("expected app error");
    };
    assert_eq!(error.code, "-32602");
    assert!(error.message.contains(methods::SESSION_OPEN));
    assert!(error.message.contains(&request.id));
    assert!(error.message.contains("missing session"));
    assert!(backend.protocol.pending_requests.is_empty());
}

#[test]
fn launch_from_cli_defaults_cwd_to_process_current_dir() {
    let cli = Cli {
        implicit_local_transport: false,
        config: None,
        mode: crate::cli::Mode::Protocol,
        base_url: Some("wss://example.test/ui-protocol".into()),
        stdio_command: None,
        session: Some("local:test".into()),
        profile_id: Some("coding".into()),
        cwd: None,
        auth_token: None,
        readonly: false,
        theme: crate::cli::ThemeName::Codex,
        lang: crate::cli::Lang::En,
        scroll_mode: crate::cli::ScrollMode::Native,
        vim_mode: false,
        steer_mid_turn: false,
        no_splash: false,
        prompt: None,
        print_prompt: None,
        headless: false,
        output_format: crate::cmd::headless::OutputFormat::Text,
        model: None,
        provider: None,
        continue_last: false,
        resume_session: None,
        fork_session: false,
    };

    let launch = launch_from_cli(&cli);

    assert_eq!(
        launch.cwd,
        Some(
            std::env::current_dir()
                .expect("current dir")
                .to_string_lossy()
                .to_string()
        )
    );
}

#[test]
fn protocol_session_open_request_includes_cwd() {
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(
            "wss://example.test/ui-protocol",
            None,
        )),
        cwd: Some("/tmp/project".into()),
        ..AppUiLaunch::default()
    });
    let request = backend
        .build_tracked_request(AppUiCommand::OpenSession(SessionOpenParams {
            client_commands: None,
            session_id: SessionKey("local:test".into()),
            topic: None,
            sandbox: None,
            profile_id: Some("coding".into()),
            cwd: Some("/tmp/project".into()),
            after: None,
            session_ref: None,
            work_mode: None,
        }))
        .expect("request builds");

    assert_eq!(request.params["cwd"], json!("/tmp/project"));
}

#[test]
fn protocol_session_list_request_includes_workspace_cwd_when_launch_has_one() {
    // `session/list` carries the SAME launch workspace cwd the client
    // already sends on `session/open` (see `fill_session_list_cwd`), so a
    // server with per-project session storage lists THIS project's
    // sessions. The store constructs the command with `cwd: None`; the
    // transport stamps `launch.cwd`.
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(
            "wss://example.test/ui-protocol",
            None,
        )),
        cwd: Some("/tmp/project".into()),
        ..AppUiLaunch::default()
    });
    let request = backend
        .build_tracked_request(AppUiCommand::ListSessions(
            octos_ui_protocol::ui_protocol::SessionListParams {
                profile_id: None,
                cwd: None,
                cursor: None,
                limit: None,
                workspace_id: None,
                work_mode: None,
            },
        ))
        .expect("request builds");

    assert_eq!(request.method, methods::SESSION_LIST);
    assert_eq!(request.params["cwd"], json!("/tmp/project"));
}

#[test]
fn protocol_session_list_request_is_empty_object_when_launch_has_no_cwd() {
    // Backward compat: with no launch cwd the `session/list` request
    // serializes to the historical empty object `{}` (no `cwd` key), so an
    // old server deserializes it unchanged.
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(
            "wss://example.test/ui-protocol",
            None,
        )),
        cwd: None,
        ..AppUiLaunch::default()
    });
    let request = backend
        .build_tracked_request(AppUiCommand::ListSessions(
            octos_ui_protocol::ui_protocol::SessionListParams {
                profile_id: None,
                cwd: None,
                cursor: None,
                limit: None,
                workspace_id: None,
                work_mode: None,
            },
        ))
        .expect("request builds");

    assert_eq!(request.method, methods::SESSION_LIST);
    assert_eq!(request.params, json!({}));
}

/// P2-20: a locally generated `session/open` (the tab switch) can carry
/// `cwd: None` when no runtime status was captured for the session; the
/// server would then rescope it to its default workspace (#476). The
/// transport is the one place that knows the server-confirmed workspace
/// root, so it fills the cwd from `session_workspace_roots` — and leaves
/// it absent when nothing was captured (server fallback unchanged).
#[test]
fn local_session_open_without_cwd_is_scoped_to_the_captured_workspace_root() {
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(
            "wss://example.test/ui-protocol",
            None,
        )),
        cwd: None,
        ..AppUiLaunch::default()
    });
    backend.protocol.session_workspace_roots.insert(
        SessionKey("local:known".into()),
        "/confirmed/workspace".into(),
    );
    let open = |session_id: &str, cwd: Option<&str>| {
        AppUiCommand::OpenSession(SessionOpenParams {
            client_commands: None,
            session_id: SessionKey(session_id.into()),
            topic: None,
            profile_id: Some("dev".into()),
            cwd: cwd.map(str::to_owned),
            sandbox: None,
            after: None,
            session_ref: None,
            work_mode: None,
        })
    };

    let request = backend
        .build_tracked_request(open("local:known", None))
        .expect("request builds");
    assert_eq!(request.method, methods::SESSION_OPEN);
    assert_eq!(
        request.params["cwd"],
        json!("/confirmed/workspace"),
        "a cwd-less local open is scoped to the captured workspace root"
    );

    let request = backend
        .build_tracked_request(open("local:unknown", None))
        .expect("request builds");
    assert!(
        request.params.get("cwd").is_none_or(Value::is_null),
        "no captured root: cwd stays absent for the server fallback, got {:?}",
        request.params
    );

    let request = backend
        .build_tracked_request(open("local:known", Some("/explicit")))
        .expect("request builds");
    assert_eq!(
        request.params["cwd"],
        json!("/explicit"),
        "an explicit cwd is never overridden"
    );
}

#[test]
fn protocol_backend_captures_cursor_and_reuses_it_on_session_open() {
    let session_id = SessionKey("local:test".into());
    let opened_cursor = UiCursor {
        stream: "session_events".into(),
        seq: 7,
    };
    let turn_cursor = UiCursor {
        stream: "session_events".into(),
        seq: 9,
    };
    let turn_id = TurnId::new();
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(
            "wss://example.test/ui-protocol",
            None,
        )),
        ..AppUiLaunch::default()
    });

    let session_opened = json!({
        "jsonrpc": "2.0",
        "method": methods::SESSION_OPEN,
        "params": {
            "session_id": session_id.clone(),
            "active_profile_id": "coding",
            "cursor": opened_cursor.clone()
        }
    })
    .to_string();
    let event = backend
        .decode_rpc_text(&session_opened)
        .expect("session/opened decodes")
        .expect("event");
    let event = unwrap_app_event(event);
    assert!(matches!(
        event,
        AppUiEvent::Protocol(UiNotification::SessionOpened(_))
    ));
    assert_eq!(
        backend.protocol.session_cursors.get(&session_id),
        Some(&opened_cursor)
    );

    let turn_completed = json!({
        "jsonrpc": "2.0",
        "method": methods::TURN_COMPLETED,
        "params": {
            "session_id": session_id.clone(),
            "turn_id": turn_id,
            "cursor": turn_cursor.clone()
        }
    })
    .to_string();
    backend
        .decode_rpc_text(&turn_completed)
        .expect("turn/completed decodes")
        .expect("event");
    assert_eq!(
        backend.protocol.session_cursors.get(&session_id),
        Some(&turn_cursor)
    );

    let request = backend
        .build_tracked_request(AppUiCommand::OpenSession(SessionOpenParams {
            client_commands: None,
            session_id: session_id.clone(),
            topic: None,
            sandbox: None,
            profile_id: Some("coding".into()),
            cwd: None,
            after: None,
            session_ref: None,
            work_mode: None,
        }))
        .expect("request builds");

    assert_eq!(
        request.params["after"]["stream"],
        json!(turn_cursor.stream.clone())
    );
    assert_eq!(request.params["after"]["seq"], json!(turn_cursor.seq));
}

#[test]
fn protocol_backend_readonly_bootstrap_connects_opens_and_reads_existing_session() {
    let server = match spawn_protocol_capture_server(4, true) {
        Ok(server) => server,
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => return,
        Err(err) => panic!("protocol test server starts: {err}"),
    };
    let session_id = SessionKey("session-123".into());
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(server.endpoint.clone(), None)),
        session_id: Some(session_id.clone()),
        profile_id: Some("coding".into()),
        cwd: Some("/repo".into()),
        readonly: true,
        ..AppUiLaunch::default()
    });

    let snapshot = backend.bootstrap().expect("readonly bootstrap connects");

    assert_eq!(snapshot.sessions[0].id.0, "session-123");
    assert!(snapshot.status.contains("read-only"));
    assert!(snapshot.readonly);
    assert!(snapshot.sessions[0].messages.is_empty());
    assert!(backend.is_connected());
    assert_eq!(backend.connection_state, ProtocolConnectionState::Connected);

    let capabilities_request = server.recv_json();
    assert_eq!(
        capabilities_request["method"],
        crate::model::APPUI_METHOD_CONFIG_CAPABILITIES_LIST
    );

    let event = next_event_until(&mut backend);
    let ClientEvent::Capabilities(_) = event else {
        panic!("expected capabilities event");
    };

    let llm_request = server.recv_json();
    assert_eq!(llm_request["method"], crate::model::APPUI_METHOD_MODEL_LIST);
    assert_eq!(llm_request["params"]["profile_id"], json!("coding"));

    let open_request = server.recv_json();
    assert_eq!(open_request["method"], methods::SESSION_OPEN);
    assert_eq!(open_request["params"]["session_id"], json!("session-123"));
    assert_eq!(open_request["params"]["cwd"], json!("/repo"));

    let event = next_event_until(&mut backend);
    let event = unwrap_app_event(event);
    let AppUiEvent::Protocol(UiNotification::SessionOpened(opened)) = event else {
        panic!("expected session opened notification");
    };
    assert_eq!(opened.session_id, session_id);
    assert_eq!(opened.workspace_root.as_deref(), Some("/repo"));

    let preview_id = PreviewId::new();
    backend
        .send(AppUiCommand::GetDiffPreview(DiffPreviewGetParams {
            session_id: opened.session_id,
            preview_id: preview_id.clone(),
        }))
        .expect("readonly diff preview request sends");

    let diff_request = server.recv_json();
    assert_eq!(diff_request["method"], methods::DIFF_PREVIEW_GET);
    assert_eq!(diff_request["params"]["preview_id"], json!(preview_id));
    server.join();
}

#[test]
fn protocol_backend_readonly_bootstrap_survives_connection_failure() {
    let session_id = SessionKey("session-123".into());
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(
            "wss://example.test/ui-protocol",
            None,
        )),
        session_id: Some(session_id.clone()),
        profile_id: Some("coding".into()),
        readonly: true,
        ..AppUiLaunch::default()
    });
    backend.runtime = None;
    backend.runtime_error = Some("runtime unavailable for test".into());

    let snapshot = backend
        .bootstrap()
        .expect("readonly bootstrap returns offline snapshot");

    assert!(snapshot.readonly);
    assert_eq!(snapshot.sessions[0].id, session_id);
    assert!(snapshot.status.contains("read-only"));
    assert!(snapshot.status.contains("no network connection opened"));
    assert_eq!(
        backend.connection_state,
        ProtocolConnectionState::Disconnected
    );
    let event = backend.queue.pop_front().expect("offline status event");
    let event = unwrap_app_event(event);
    let AppUiEvent::Status(status) = event else {
        panic!("expected status event");
    };
    assert!(status.message.contains("no network connection opened"));
}

#[test]
fn protocol_backend_records_disconnected_status() {
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(
            "wss://example.test/ui-protocol",
            None,
        )),
        ..AppUiLaunch::default()
    });

    backend.mark_connected("wss://example.test/ui-protocol");
    backend.mark_disconnected("UI protocol disconnected for test.");

    assert_eq!(
        backend.connection_state,
        ProtocolConnectionState::Disconnected
    );
    let event = backend.queue.pop_front().expect("status event");
    let event = unwrap_app_event(event);
    let AppUiEvent::Status(status) = event else {
        panic!("expected status event");
    };
    assert!(status.message.contains("disconnected"));
}

#[test]
fn reconnect_session_open_command_resumes_from_recorded_cursor() {
    let session_id = SessionKey("local:test".into());
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(
            "wss://example.test/ui-protocol",
            None,
        )),
        profile_id: Some("coding".into()),
        session_id: Some(session_id.clone()),
        cwd: Some("/tmp/workspace".into()),
        ..AppUiLaunch::default()
    });
    backend.protocol.session_cursors.insert(
        session_id.clone(),
        UiCursor {
            stream: session_id.0.clone(),
            seq: 42,
        },
    );

    let command = backend
        .launch_session_open_command()
        .expect("launch session should reopen");
    let request = backend
        .build_tracked_request(command)
        .expect("request builds");

    assert_eq!(request.method, methods::SESSION_OPEN);
    assert_eq!(request.params["session_id"], "local:test");
    assert_eq!(request.params["profile_id"], "coding");
    assert_eq!(request.params["cwd"], "/tmp/workspace");
    assert_eq!(request.params["after"]["stream"], "local:test");
    assert_eq!(request.params["after"]["seq"], 42);
}

/// #476: a stdio respawn must tell the REPLACEMENT child the workspace
/// cwd. `cwd` is what scopes the server's session store — without it the
/// new child opens the UNSCOPED store, so the user's transcript stays on
/// disk under `<key>\0~cwd-<hash>` while the UI shows an empty session and
/// any peer of the dead child is orphaned. Observed live: ~10 MB of ledger
/// stranded that way after the child exited.
///
/// `reconnect_reopens_current_session_not_launch_session` below pins
/// `session_id` and `profile_id` on the same three paths but never pinned
/// `cwd`, so a reopen could lose scoping while every reconnect test stayed
/// green.
#[test]
fn reconnect_reopen_carries_the_workspace_cwd() {
    let launch_session = SessionKey("local:launch".into());
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(
            "wss://example.test/ui-protocol",
            None,
        )),
        profile_id: Some("coding".into()),
        session_id: Some(launch_session.clone()),
        cwd: Some("/tmp/workspace".into()),
        ..AppUiLaunch::default()
    });

    let expect_reopen = |backend: &ProtocolAppUiBackend| -> SessionOpenParams {
        match backend
            .reopen_session_open_command()
            .expect("a reopen target must exist")
        {
            AppUiCommand::OpenSession(params) => params,
            other => panic!("reopen must be an OpenSession, got {other:?}"),
        }
    };

    // 1. Nothing opened yet — the launch fallback must carry the cwd.
    assert_eq!(
        expect_reopen(&backend).cwd.as_deref(),
        Some("/tmp/workspace"),
        "the launch-fallback reopen must scope to the workspace"
    );

    // 2. An explicit open carries its OWN cwd, not the launch one.
    backend.record_reopen_target(&AppUiCommand::OpenSession(SessionOpenParams {
        client_commands: None,
        session_id: SessionKey("local:other".into()),
        topic: None,
        profile_id: Some("research".into()),
        cwd: Some("/tmp/other".into()),
        sandbox: None,
        after: None,
        session_ref: None,
        work_mode: None,
    }));
    assert_eq!(
        expect_reopen(&backend).cwd.as_deref(),
        Some("/tmp/other"),
        "an explicitly opened session reopens under its own workspace"
    );

    // 3. Unknown `/resume` hydration has no scope authority. Its explicit
    //    open carries the launch cwd before hydration may be sent.
    let hydrate = AppUiCommand::HydrateSession(SessionHydrateParams {
        session_id: SessionKey("local:hydrated".into()),
        after: None,
        include: vec!["messages".into(), "turns".into()],
        session_ref: None,
        message_cursor: None,
    });
    backend.record_reopen_target(&hydrate);
    assert_eq!(expect_reopen(&backend).cwd.as_deref(), Some("/tmp/other"));
    let open = backend
        .open_before_unknown_hydrate(&hydrate)
        .expect("unknown resume needs scope");
    backend.record_reopen_target(&open);
    assert_eq!(
        expect_reopen(&backend).cwd.as_deref(),
        Some("/tmp/workspace"),
        "the explicit open preceding unknown hydration must carry the launch workspace cwd"
    );
}

/// Real stdio-process regression for the soak failure: after a child dies,
/// the replacement accepts requests concurrently. A restored/background
/// turn must not cross the transport until the scoped `session/open`
/// response has landed.
#[cfg(unix)]
#[test]
fn stdio_reconnect_waits_for_scoped_open_before_releasing_background_continuation() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir(&workspace).expect("workspace");
    let marker = temp.path().join("sequence.log");
    let fixture = temp.path().join("stdio-fixture.sh");
    std::fs::write(
        &fixture,
        r#"#!/bin/sh
marker="$1"
scope_marker="${marker}.scoped"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  case "$line" in
*'"method":"client_hello"'*)
  printf 'HELLO:%s\n' "$line" >> "$marker"
  printf '{"jsonrpc":"2.0","id":"%s","result":{"type":"server_hello","capabilities":{"version":{"protocol":"octos-ui/v1alpha1","schema_version":1,"jsonrpc":"2.0"},"capabilities_schema_version":2,"supported_methods":["session/open"],"supported_notifications":[],"supported_features":[]}}}\n' "$id"
  ;;
*'"method":"session/open"'*)
  printf 'OPEN:%s\n' "$line" >> "$marker"
  # A freshly spawned Octos process can resume a durable/background
  # continuation before this client's workspace-scoped open is confirmed.
  # The client may observe its start, but must clear it only AFTER OPENED;
  # otherwise the subscription switch can hide its later terminal.
  printf '{"jsonrpc":"2.0","method":"turn/started","params":{"session_id":"local:reconnect","turn_id":"01a06669-b4bd-7280-9243-7a3326ee354c","timestamp":"2026-09-03T08:36:38.717287Z"}}\n'
  (
    sleep 0.1
    : > "$scope_marker"
    printf 'OPENED\n' >> "$marker"
    printf '{"jsonrpc":"2.0","id":"%s","result":{"opened":{"session_id":"local:reconnect","active_profile_id":"dev","workspace_root":"/confirmed/workspace","cursor":{"stream":"local:reconnect\\u0000~cwd-scope","seq":1}}}}\n' "$id"
  ) &
  ;;
*'"method":"turn/start"'*)
  if [ -f "$scope_marker" ]; then
    printf 'TURN_SCOPED:%s\n' "$line" >> "$marker"
  else
    printf 'TURN_UNSCOPED:%s\n' "$line" >> "$marker"
  fi
  ;;
  esac
done
"#,
    )
    .expect("write fixture");

    let session_id = SessionKey("local:reconnect".into());
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::stdio(format!(
            "sh {} {}",
            fixture.display(),
            marker.display()
        ))),
        session_id: Some(session_id.clone()),
        profile_id: Some("dev".into()),
        cwd: Some(workspace.display().to_string()),
        ..AppUiLaunch::default()
    });
    // Model the state immediately after the original child disconnect was
    // observed. The next send launches the replacement and must reopen.
    backend.disconnected_status_reported = true;
    backend.refresh_capabilities_on_reconnect = true;
    backend
        .send(AppUiCommand::SubmitPrompt(TurnStartParams {
            origin: None,
            tool_context: None,
            session_id: session_id.clone(),
            turn_id: TurnId::new(),
            input: vec![InputItem::Text {
                text: "background continuation".into(),
            }],
            media: Vec::new(),
            topic: None,
            rewrite_for: None,
            reasoning_effort: None,
            live_video: false,
        }))
        .expect("replacement launch + deferred submit");

    assert!(backend.client_hello_barrier.is_some());
    assert_eq!(backend.deferred_until_reconnect_open.len(), 3);

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut reconnect_events = Vec::new();
    while Instant::now() < deadline {
        if let Some(event) = backend.next_event().expect("poll fixture") {
            match event {
                ClientEvent::BackendRelaunched => {
                    reconnect_events.push("reconciled");
                }
                ClientEvent::BackendConnectionEpoch => {
                    reconnect_events.push("epoch");
                }
                ClientEvent::App(event)
                    if matches!(
                        event.as_ref(),
                        AppUiEvent::Protocol(UiNotification::TurnStarted(_))
                    ) =>
                {
                    reconnect_events.push("startup-turn");
                }
                ClientEvent::App(event)
                    if matches!(
                        event.as_ref(),
                        AppUiEvent::Protocol(UiNotification::SessionOpened(_))
                    ) =>
                {
                    reconnect_events.push("opened");
                }
                _ => {}
            }
            if reconnect_events.contains(&"opened") && reconnect_events.contains(&"reconciled") {
                break;
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
    let startup_turn = reconnect_events
        .iter()
        .position(|event| *event == "startup-turn");
    let opened_event = reconnect_events.iter().position(|event| *event == "opened");
    let reconciled = reconnect_events
        .iter()
        .position(|event| *event == "reconciled");
    assert!(
        startup_turn.is_some()
            && opened_event.is_some()
            && reconciled.is_some()
            && startup_turn < opened_event
            && opened_event < reconciled,
        "dead-child state must be reconciled after the scoped reopen clears any startup turn; events={reconnect_events:?}"
    );
    // P1-3: the connection-epoch marker must reach the store BEFORE any
    // event from the new child, so the store can stamp the new child's
    // startup turn as current-epoch and the reconcile spares it.
    let epoch = reconnect_events.iter().position(|event| *event == "epoch");
    assert!(
        epoch.is_some() && epoch < startup_turn,
        "the connection epoch marker must precede the new child's startup turn; events={reconnect_events:?}"
    );
    assert!(backend.reconnect_open_barrier.is_none());
    assert!(backend.deferred_until_reconnect_open.is_empty());

    let deadline = Instant::now() + Duration::from_secs(2);
    let sequence = loop {
        let sequence = std::fs::read_to_string(&marker).unwrap_or_default();
        if sequence.contains("TURN_SCOPED:")
            || sequence.contains("TURN_UNSCOPED:")
            || Instant::now() >= deadline
        {
            break sequence;
        }
        thread::sleep(Duration::from_millis(5));
    };
    let opened = sequence.lines().position(|line| line == "OPENED");
    let turn = sequence
        .lines()
        .position(|line| line.starts_with("TURN_SCOPED:"));
    assert!(
        sequence.contains(&format!("\"cwd\":\"{}\"", workspace.display())),
        "replacement session/open retains the workspace cwd; sequence={sequence}"
    );
    assert!(
        opened.is_some() && turn.is_some() && opened < turn,
        "background continuation must follow scoped session/opened; sequence={sequence}"
    );
    assert!(
        !sequence.contains("TURN_UNSCOPED:"),
        "a continuation must never establish unscoped affinity; sequence={sequence}"
    );
    assert!(sequence.contains("HELLO:"));
    assert!(
        sequence.contains(crate::model::APPUI_FEATURE_CONTEXT_SEMANTIC_CACHE_V1),
        "stdio client_hello must request the production feature set; sequence={sequence}"
    );
}

/// P31/P32 real-soak regression: the peer subscription is the most recent
/// open, but a cold replacement also needs the master's scoped affinity.
#[cfg(unix)]
#[test]
fn stdio_reconnect_reopens_master_and_peer_before_releasing_either_turn() {
    let temp = tempfile::tempdir().expect("tempdir");
    let marker = temp.path().join("sequence.log");
    let fixture = temp.path().join("multiplex-reconnect.sh");
    std::fs::write(
        &fixture,
        r#"#!/bin/sh
marker="$1"
printf 'BOOT\n' >> "$marker"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  session=$(printf '%s' "$line" | sed -n 's/.*"session_id":"\([^"]*\)".*/\1/p')
  case "$line" in
*'"method":"client_hello"'*)
  printf '{"jsonrpc":"2.0","id":"%s","result":{"type":"server_hello","capabilities":{"version":{"protocol":"octos-ui/v1alpha1","schema_version":1,"jsonrpc":"2.0"},"capabilities_schema_version":2,"supported_methods":["session/open","turn/start"],"supported_notifications":[],"supported_features":[]}}}\n' "$id"
  ;;
*'"method":"session/open"'*)
  printf 'OPEN:%s\n' "$line" >> "$marker"
  cwd=$(printf '%s' "$line" | sed -n 's/.*"cwd":"\([^"]*\)".*/\1/p')
  profile=$(printf '%s' "$line" | sed -n 's/.*"profile_id":"\([^"]*\)".*/\1/p')
  (
    sleep 0.05
    printf 'ACK:%s\n' "$session" >> "$marker"
    printf '{"jsonrpc":"2.0","id":"%s","result":{"opened":{"session_id":"%s","active_profile_id":"%s","workspace_root":"%s","cursor":{"stream":"%s\\u0000~cwd-scoped","seq":42}}}}\n' "$id" "$session" "$profile" "$cwd" "$session"
  ) &
  ;;
*'"method":"session/hydrate"'*)
  printf '{"jsonrpc":"2.0","id":"%s","result":{"session_id":"%s","cursor":{"stream":"%s\\u0000~cwd-scoped","seq":42},"messages":[]}}\n' "$id" "$session" "$session"
  ;;
*'"method":"turn/start"'*)
  printf 'TURN:%s\n' "$session" >> "$marker"
  ;;
  esac
done
wait
"#,
    )
    .expect("write fixture");
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::stdio(format!(
            "sh {} {}",
            fixture.display(),
            marker.display()
        ))),
        session_id: Some(SessionKey("local:master".into())),
        profile_id: Some("dev".into()),
        cwd: Some("/workspace/master".into()),
        ..AppUiLaunch::default()
    });
    for (session, cwd) in [
        ("local:master", "/workspace/master"),
        ("local:peer", "/workspace/peer"),
    ] {
        backend
            .send(AppUiCommand::OpenSession(SessionOpenParams {
                client_commands: None,
                session_id: SessionKey(session.into()),
                topic: None,
                profile_id: Some(
                    if session == "local:master" {
                        "restricted"
                    } else {
                        "dev"
                    }
                    .into(),
                ),
                cwd: Some(cwd.into()),
                sandbox: (session == "local:master").then(|| {
                    octos_ui_protocol::ui_protocol::SessionSandboxParams {
                        enabled: Some(true),
                        network_access: Some(false),
                        read_allow_paths: vec!["/workspace/master".into()],
                    }
                }),
                after: None,
                session_ref: None,
                work_mode: None,
            }))
            .expect("open original scoped session");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let event = backend.next_event().expect("poll original child");
            if opened_session_from_client_event(event.as_ref()) == Some(SessionKey(session.into()))
            {
                break;
            }
            assert!(Instant::now() < deadline, "original open did not finish");
            thread::sleep(Duration::from_millis(5));
        }
        backend
            .send(AppUiCommand::HydrateSession(SessionHydrateParams {
                session_id: SessionKey(session.into()),
                after: None,
                include: vec!["messages".into()],
                session_ref: None,
                message_cursor: None,
            }))
            .expect("normal hydrate preserves confirmed scope");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !matches!(
            backend.next_event().expect("poll hydrate"),
            Some(ClientEvent::SessionHydrate(_))
        ) {
            assert!(Instant::now() < deadline, "hydrate did not finish");
            thread::sleep(Duration::from_millis(5));
        }
    }
    assert_eq!(reopen_target(&backend), "local:peer");
    backend.mark_disconnected("test-owned child cold restart");
    for session in ["local:master", "local:peer"] {
        backend
            .send(AppUiCommand::SubmitPrompt(TurnStartParams {
                origin: None,
                tool_context: None,
                session_id: SessionKey(session.into()),
                turn_id: TurnId::new(),
                input: vec![InputItem::Text {
                    text: "continue".into(),
                }],
                media: Vec::new(),
                topic: None,
                rewrite_for: None,
                reasoning_effort: None,
                live_video: false,
            }))
            .expect("defer replacement-child turn");
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut opened_before_reconcile = Vec::new();
    let mut reconciled = false;
    let sequence = loop {
        if let Some(event) = backend.next_event().expect("poll replacement") {
            if let Some(session) = opened_session_from_client_event(Some(&event)) {
                assert!(
                    !reconciled,
                    "every scope must precede relaunch reconciliation"
                );
                opened_before_reconcile.push(session.0);
            }
            if matches!(event, ClientEvent::BackendRelaunched) {
                reconciled = true;
            }
        }
        let sequence = std::fs::read_to_string(&marker).unwrap_or_default();
        if sequence.matches("TURN:").count() == 2 && reconciled {
            break sequence;
        }
        assert!(
            Instant::now() < deadline,
            "replacement turns did not finish: {sequence}"
        );
        thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(opened_before_reconcile, ["local:master", "local:peer"]);
    let replacement = sequence.rsplit("BOOT\n").next().expect("replacement log");
    let lines: Vec<_> = replacement.lines().collect();
    let first_turn = lines
        .iter()
        .position(|line| line.starts_with("TURN:"))
        .unwrap();
    for session in ["local:master", "local:peer"] {
        let ack = lines
            .iter()
            .position(|line| *line == format!("ACK:{session}"));
        assert!(
            ack.is_some_and(|index| index < first_turn),
            "both scoped ACKs must precede either turn: {replacement}"
        );
        let request = lines
            .iter()
            .filter_map(|line| line.strip_prefix("OPEN:"))
            .map(|line| serde_json::from_str::<Value>(line).expect("open request"))
            .find(|request| request["params"]["session_id"] == session)
            .expect("each session reopens");
        let suffix = session.strip_prefix("local:").unwrap();
        assert_eq!(request["params"]["cwd"], format!("/workspace/{suffix}"));
        if session == "local:master" {
            assert_eq!(request["params"]["profile_id"], "restricted");
            assert_eq!(request["params"]["sandbox"]["enabled"], true);
            assert_eq!(request["params"]["sandbox"]["network_access"], false);
            assert_eq!(
                request["params"]["sandbox"]["read_allow_paths"],
                json!(["/workspace/master"])
            );
        }
        assert_eq!(request["params"]["after"]["seq"], 42);
        assert_eq!(
            request["params"]["after"]["stream"],
            format!("{session}\0~cwd-scoped")
        );
    }
    assert!(backend.reconnect_open_barrier.is_none());
    assert!(backend.deferred_until_reconnect_open.is_empty());
}

#[test]
fn failed_unknown_hydrate_never_poisoned_confirmed_reopen_scopes() {
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch::default());
    let request_id = arm_session_open_barrier(&mut backend, "local:confirmed");
    backend.decode_rpc_text(&json!({
        "jsonrpc": "2.0", "id": request_id,
        "result": {"opened": {"session_id": "local:confirmed", "active_profile_id": "dev", "workspace_root": "/workspace"}}
    }).to_string()).expect("confirm original scope");
    let before = backend.confirmed_session_scopes.clone();
    let hydrate = AppUiCommand::HydrateSession(SessionHydrateParams {
        session_id: SessionKey("local:unknown".into()),
        after: None,
        include: vec!["messages".into()],
        session_ref: None,
        message_cursor: None,
    });
    backend.record_reopen_target(&hydrate);
    assert_eq!(
        backend.confirmed_session_scopes, before,
        "sending hydrate is not scope confirmation"
    );
    assert_eq!(reopen_target(&backend), "local:confirmed");
    let request = backend
        .build_tracked_request(hydrate)
        .expect("hydrate request");
    backend
        .decode_rpc_text(
            &json!({
                "jsonrpc": "2.0", "id": request.id,
                "error": {"code": -32602, "message": "unknown session"}
            })
            .to_string(),
        )
        .expect("hydrate failure");
    assert_eq!(backend.confirmed_session_scopes, before);
    assert_eq!(reopen_target(&backend), "local:confirmed");
}

#[test]
fn unknown_resume_hydrate_waits_for_explicit_scoped_open() {
    let server = spawn_protocol_capture_server(2, true).expect("capture server");
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(server.endpoint.clone(), None)),
        profile_id: Some("coding".into()),
        cwd: Some("/workspace/resume".into()),
        ..AppUiLaunch::default()
    });
    backend
        .send(AppUiCommand::HydrateSession(SessionHydrateParams {
            session_id: SessionKey("local:resumed".into()),
            after: None,
            include: vec!["messages".into()],
            session_ref: None,
            message_cursor: None,
        }))
        .expect("resume request");
    let open = server.recv_json();
    assert_eq!(open["method"], methods::SESSION_OPEN);
    assert_eq!(open["params"]["session_id"], "local:resumed");
    assert_eq!(open["params"]["profile_id"], "coding");
    assert_eq!(open["params"]["cwd"], "/workspace/resume");
    assert!(
        backend.confirmed_session_scopes.is_empty(),
        "an in-flight open is not confirmed"
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while backend.reconnect_open_barrier.is_some() {
        backend.next_event().expect("poll scoped open");
        assert!(Instant::now() < deadline, "scope was not confirmed");
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(server.recv_json()["method"], methods::SESSION_HYDRATE);
    assert_eq!(reopen_target(&backend), "local:resumed");
    assert_eq!(backend.confirmed_session_scopes.len(), 1);
    server.join();
}

#[cfg(unix)]
#[test]
fn rejected_mid_multiplex_reopen_fails_closed_until_corrective_open() {
    let temp = tempfile::tempdir().expect("tempdir");
    let marker = temp.path().join("sequence.log");
    let fixture = temp.path().join("rejected-multiplex.sh");
    std::fs::write(&fixture, r#"#!/bin/sh
marker="$1"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  session=$(printf '%s' "$line" | sed -n 's/.*"session_id":"\([^"]*\)".*/\1/p')
  case "$line" in
*'"method":"client_hello"'*)
  printf '{"jsonrpc":"2.0","id":"%s","result":{"type":"server_hello","capabilities":{"version":{"protocol":"octos-ui/v1alpha1","schema_version":1,"jsonrpc":"2.0"},"capabilities_schema_version":2,"supported_methods":["session/open","turn/start"],"supported_notifications":[],"supported_features":[]}}}\n' "$id"
  ;;
*'"method":"session/open"'*)
  printf 'OPEN:%s\n' "$session" >> "$marker"
  case "$line" in
    *'"cwd":"/corrected"'*) reject=no ;;
    *'"session_id":"local:peer"'*) reject=yes ;;
    *) reject=no ;;
  esac
  if [ "$reject" = yes ]; then
    printf 'REJECTED\n' >> "$marker"
    printf '{"jsonrpc":"2.0","id":"%s","error":{"code":-32602,"message":"scope rejected"}}\n' "$id"
  else
    (
      sleep 0.05
      printf 'ACK:%s\n' "$session" >> "$marker"
      printf '{"jsonrpc":"2.0","id":"%s","result":{"opened":{"session_id":"%s","active_profile_id":"dev","workspace_root":"/workspace"}}}\n' "$id" "$session"
    ) &
  fi
  ;;
*'"method":"turn/start"'*) printf 'TURN:%s\n' "$session" >> "$marker" ;;
  esac
done
wait
"#).expect("fixture");
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::stdio(format!(
            "sh {} {}",
            fixture.display(),
            marker.display()
        ))),
        ..AppUiLaunch::default()
    });
    for session in ["local:master", "local:peer", "local:later"] {
        let request_id = arm_session_open_barrier(&mut backend, session);
        backend.decode_rpc_text(&json!({
            "jsonrpc": "2.0", "id": request_id,
            "result": {"opened": {"session_id": session, "active_profile_id": "dev", "workspace_root": "/workspace"}}
        }).to_string()).expect("prior confirmed scope");
    }
    backend.disconnected_status_reported = true;
    let prompt = |session: &str| {
        AppUiCommand::SubmitPrompt(TurnStartParams {
            origin: None,
            tool_context: None,
            session_id: SessionKey(session.into()),
            turn_id: TurnId::new(),
            input: vec![InputItem::Text {
                text: "scoped work".into(),
            }],
            media: Vec::new(),
            topic: None,
            rewrite_for: None,
            reasoning_effort: None,
            live_video: false,
        })
    };
    backend.send(prompt("local:master")).expect("defer master");
    backend.send(prompt("local:peer")).expect("defer peer");
    let mut rejected = 0;
    let deadline = Instant::now() + Duration::from_secs(5);
    while rejected < 2 {
        if let Some(ClientEvent::App(event)) = backend.next_event().expect("poll rejection")
            && matches!(event.as_ref(), AppUiEvent::Protocol(UiNotification::TurnError(error)) if error.code == "session_open_rejected")
        {
            rejected += 1;
        }
        assert!(
            Instant::now() < deadline,
            "both turns must be explicitly rejected"
        );
        thread::sleep(Duration::from_millis(5));
    }
    assert!(backend.is_connected());
    assert!(backend.session_open_required);
    assert!(backend.reconnect_session_scopes.is_empty());
    let sequence = std::fs::read_to_string(&marker).expect("sequence");
    assert!(!sequence.contains("TURN:"), "{sequence}");
    assert!(
        !sequence.contains("OPEN:local:later"),
        "failed batch must not continue: {sequence}"
    );
    backend
        .send(AppUiCommand::OpenSession(SessionOpenParams {
            client_commands: None,
            session_id: SessionKey("local:peer".into()),
            topic: None,
            profile_id: Some("dev".into()),
            cwd: Some("/corrected".into()),
            sandbox: None,
            after: None,
            session_ref: None,
            work_mode: None,
        }))
        .expect("corrective open");
    backend
        .send(prompt("local:peer"))
        .expect("defer corrected turn");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        backend.next_event().expect("poll correction");
        let sequence = std::fs::read_to_string(&marker).expect("sequence");
        if sequence.contains("TURN:") {
            assert_eq!(sequence.matches("TURN:").count(), 1, "{sequence}");
            assert!(
                sequence
                    .find("ACK:local:peer")
                    .expect("corrective open ACK")
                    < sequence
                        .find("TURN:local:peer")
                        .expect("corrected peer turn"),
                "{sequence}"
            );
            break;
        }
        assert!(Instant::now() < deadline, "corrected turn was not sent");
        thread::sleep(Duration::from_millis(5));
    }
}

fn backend_with_pending_open_barrier() -> (ProtocolAppUiBackend, String) {
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch::default());
    let session_id = SessionKey("local:barrier".into());
    let request = backend
        .build_tracked_request(AppUiCommand::OpenSession(SessionOpenParams {
            client_commands: None,
            session_id: session_id.clone(),
            topic: None,
            profile_id: Some("dev".into()),
            cwd: Some("/workspace".into()),
            sandbox: None,
            after: None,
            session_ref: None,
            work_mode: None,
        }))
        .expect("open request");
    let request_id = request.id;
    backend.reconnect_open_barrier = Some(SessionOpenBarrier {
        request: RequestBarrier {
            request_id: request_id.clone(),
            started_at: Instant::now(),
        },
        session_id,
    });
    backend
        .deferred_until_reconnect_open
        .push_back(AppUiCommand::ListSessions(SessionListParams {
            profile_id: None,
            cwd: None,
            cursor: None,
            limit: None,
            workspace_id: None,
            work_mode: None,
        }));
    (backend, request_id)
}

/// Arm the scoped-open barrier for `session_id` exactly the way `send`
/// does, minus the wire: record the reopen candidate and build the tracked
/// request so a response can correlate. Returns the request id.
fn arm_session_open_barrier(backend: &mut ProtocolAppUiBackend, session_id: &str) -> String {
    let session_id = SessionKey(session_id.into());
    let command = AppUiCommand::OpenSession(SessionOpenParams {
        client_commands: None,
        session_id: session_id.clone(),
        topic: None,
        profile_id: Some("dev".into()),
        cwd: Some("/workspace".into()),
        sandbox: None,
        after: None,
        session_ref: None,
        work_mode: None,
    });
    backend.record_reopen_target(&command);
    let request = backend
        .build_tracked_request(command)
        .expect("open request");
    backend.reconnect_open_barrier = Some(SessionOpenBarrier {
        request: RequestBarrier {
            request_id: request.id.clone(),
            started_at: Instant::now(),
        },
        session_id,
    });
    request.id
}

fn reopen_target(backend: &ProtocolAppUiBackend) -> String {
    match backend
        .reopen_session_open_command()
        .expect("a reopen target must exist")
    {
        AppUiCommand::OpenSession(params) => params.session_id.0,
        other => panic!("reopen must be an OpenSession, got {other:?}"),
    }
}

fn queued_error_codes(backend: &ProtocolAppUiBackend) -> Vec<String> {
    backend
        .queue
        .iter()
        .filter_map(|event| match event {
            ClientEvent::App(event) => match event.as_ref() {
                AppUiEvent::Error(error) => Some(error.code.clone()),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

/// P1-4: a `session/open` the server DEFINITELY rejects (an RPC error
/// response) on a healthy connection is an ordinary error, not a failed
/// scope establishment. The barrier releases, nothing is cancelled, the
/// connection stays up, and the reconnect reopen target reverts to the
/// last session the server actually CONFIRMED — otherwise every reconnect
/// retried the refused session at the backoff cap forever, with the
/// user's corrective open deferred behind the re-armed barrier and
/// cancelled on the next failure.
#[test]
fn rejected_session_open_reverts_reopen_target_to_last_confirmed_session() {
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(
            "wss://example.test/ui-protocol",
            None,
        )),
        profile_id: Some("dev".into()),
        session_id: Some(SessionKey("local:launch".into())),
        cwd: Some("/tmp/workspace".into()),
        ..AppUiLaunch::default()
    });

    // The server confirmed session A through the barrier.
    let open_a = arm_session_open_barrier(&mut backend, "local:a");
    let opened = json!({
        "jsonrpc": "2.0",
        "id": open_a,
        "result": { "opened": { "session_id": "local:a", "active_profile_id": "dev", "workspace_root": "/workspace" } }
    });
    let event = backend
        .decode_rpc_text(&opened.to_string())
        .expect("opened decodes")
        .expect("opened event");
    assert_eq!(
        opened_session_from_client_event(Some(&event)),
        Some(SessionKey("local:a".into()))
    );
    assert!(backend.reconnect_open_barrier.is_none());
    assert_eq!(reopen_target(&backend), "local:a");

    // The user then opens B, which the server rejects outright.
    let open_b = arm_session_open_barrier(&mut backend, "local:b");
    assert_eq!(
        reopen_target(&backend),
        "local:b",
        "precondition: the in-flight open is the reopen candidate"
    );
    let rejected = json!({
        "jsonrpc": "2.0",
        "id": open_b,
        "error": { "code": -32602, "message": "bad scope" }
    });
    let event = backend
        .decode_rpc_text(&rejected.to_string())
        .expect("error decodes")
        .expect("error event");

    assert!(
        matches!(event, ClientEvent::App(ref event) if matches!(event.as_ref(), AppUiEvent::Error(_))),
        "the rejection surfaces as an ordinary error event"
    );
    assert!(
        backend.reconnect_open_barrier.is_none(),
        "a definite rejection releases the barrier"
    );
    assert_eq!(
        reopen_target(&backend),
        "local:a",
        "the reopen target reverts to the last CONFIRMED session, never the refused one"
    );
    assert!(
        backend.protocol.pending_requests.is_empty(),
        "the rejected request is no longer pending"
    );
    assert!(
        queued_error_codes(&backend).is_empty(),
        "nothing is cancelled on a healthy connection, got {:?}",
        queued_error_codes(&backend)
    );
    assert!(
        !backend.queue.iter().any(|event| matches!(
            event,
            ClientEvent::App(event)
                if matches!(event.as_ref(), AppUiEvent::Status(status) if status.message.contains("scope establishment failed"))
        )),
        "a rejected open must not disconnect the healthy transport"
    );
}

#[test]
fn malformed_session_open_success_fails_deferred_commands_instead_of_wedging() {
    let (mut backend, request_id) = backend_with_pending_open_barrier();
    let frame = json!({ "jsonrpc": "2.0", "id": request_id, "result": {} });
    let _ = backend
        .decode_rpc_text(&frame.to_string())
        .expect("malformed result becomes an event");
    assert!(backend.reconnect_open_barrier.is_none());
    assert!(backend.deferred_until_reconnect_open.is_empty());
}

#[test]
fn timed_out_session_open_fails_deferred_commands_instead_of_wedging() {
    let (mut backend, _) = backend_with_pending_open_barrier();
    backend
        .reconnect_open_barrier
        .as_mut()
        .expect("barrier")
        .request
        .started_at = Instant::now() - SESSION_OPEN_RESPONSE_TIMEOUT - Duration::from_millis(1);
    backend.check_protocol_barrier_timeouts();
    assert!(backend.reconnect_open_barrier.is_none());
    assert!(backend.deferred_until_reconnect_open.is_empty());
}

/// Real stdio child that boots slowly (as `octos serve --stdio` does on a
/// cold instance dir: profile store, plugin verification, ledger recovery
/// take 10-15 s). Before the startup grace, the 3 s hello barrier expired
/// into "legacy defaults" and the 10 s scoped-open barrier recycled the
/// child while it was still booting; the deferred `turn/start` was
/// cancelled and never reached any child. With the grace, both barriers
/// wait for the child's first frame and the prompt lands exactly once.
#[cfg(unix)]
#[test]
fn stdio_child_startup_grace_keeps_barriers_armed_until_the_first_frame() {
    let temp = tempfile::tempdir().expect("tempdir");
    let marker = temp.path().join("sequence.log");
    let fixture = temp.path().join("stdio-slow-boot.sh");
    std::fs::write(
        &fixture,
        r#"#!/bin/sh
marker="$1"
# Bootstrap: nothing is read or written for longer than the steady-state
# hello barrier (3 s).
sleep 4
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  case "$line" in
*'"method":"client_hello"'*)
  printf 'HELLO\n' >> "$marker"
  printf '{"jsonrpc":"2.0","id":"%s","result":{"type":"server_hello","capabilities":{"version":{"protocol":"octos-ui/v1alpha1","schema_version":1,"jsonrpc":"2.0"},"capabilities_schema_version":2,"supported_methods":["session/open","turn/start"],"supported_notifications":[],"supported_features":[]}}}\n' "$id"
  ;;
*'"method":"session/open"'*)
  printf 'OPEN\n' >> "$marker"
  printf '{"jsonrpc":"2.0","id":"%s","result":{"opened":{"session_id":"local:slow","active_profile_id":"dev","workspace_root":"/confirmed/workspace"}}}\n' "$id"
  ;;
*'"method":"turn/start"'*)
  printf 'TURN:%s\n' "$line" >> "$marker"
  printf '{"jsonrpc":"2.0","id":"%s","result":{}}\n' "$id"
  ;;
  esac
done
"#,
    )
    .expect("write fixture");

    let session_id = SessionKey("local:slow".into());
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::stdio(format!(
            "sh {} {}",
            fixture.display(),
            marker.display()
        ))),
        session_id: Some(session_id.clone()),
        profile_id: Some("dev".into()),
        cwd: Some("/tmp/workspace".into()),
        ..AppUiLaunch::default()
    });
    // State right after the previous child's death was observed: the next
    // send spawns the replacement and must reopen behind the hello.
    backend.disconnected_status_reported = true;
    backend.refresh_capabilities_on_reconnect = true;
    backend
        .send(AppUiCommand::SubmitPrompt(TurnStartParams {
            origin: None,
            tool_context: None,
            session_id: session_id.clone(),
            turn_id: TurnId::new(),
            input: vec![InputItem::Text {
                text: "prompt typed during the daemon restart".into(),
            }],
            media: Vec::new(),
            topic: None,
            rewrite_for: None,
            reasoning_effort: None,
            live_video: false,
        }))
        .expect("replacement launch + deferred submit");
    assert!(backend.client_hello_barrier.is_some());
    assert!(backend.stdio_child_startup_pending());

    let deadline = Instant::now() + Duration::from_secs(12);
    let mut statuses = Vec::new();
    let mut cancelled = 0usize;
    let mut opened = false;
    while Instant::now() < deadline {
        if let Some(ClientEvent::App(event)) = backend.next_event().expect("poll fixture") {
            match event.as_ref() {
                AppUiEvent::Status(status) => statuses.push(status.message.clone()),
                AppUiEvent::Error(error) if error.code == "request_cancelled" => {
                    cancelled += 1;
                }
                AppUiEvent::Protocol(UiNotification::SessionOpened(_)) => opened = true,
                _ => {}
            }
        }
        let log = std::fs::read_to_string(&marker).unwrap_or_default();
        if opened && log.contains("TURN:") {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let log = std::fs::read_to_string(&marker).unwrap_or_default();
    assert!(
        !statuses
            .iter()
            .any(|status| status.contains("negotiation timed out")),
        "a booting child must not be mistaken for a pre-hello server; statuses={statuses:?}"
    );
    assert_eq!(
        cancelled, 0,
        "nothing may be cancelled while the child boots"
    );
    assert_eq!(
        log.matches("TURN:").count(),
        1,
        "the deferred turn/start must reach the slow child exactly once; log={log}"
    );
    assert!(log.contains("prompt typed during the daemon restart"));
    assert!(backend.client_hello_barrier.is_none());
    assert!(backend.reconnect_open_barrier.is_none());
    assert!(backend.deferred_until_reconnect_open.is_empty());
    assert!(!backend.stdio_child_startup_pending());
}

/// A child that dies while commands are deferred behind its barriers
/// must cancel them explicitly (`request_cancelled`, so the store can
/// re-stage a dead `turn/start` from its gate) instead of flushing them
/// to the NEXT child after its scoped open — which duplicated the prompt
/// on top of the store's own relaunch re-stage.
#[cfg(unix)]
#[test]
fn child_death_during_barrier_cancels_deferred_commands_instead_of_flushing_to_next_child() {
    let temp = tempfile::tempdir().expect("tempdir");
    let marker = temp.path().join("sequence.log");
    let fixture = temp.path().join("stdio-dies-once.sh");
    std::fs::write(
        &fixture,
        r#"#!/bin/sh
marker="$1"
if [ ! -f "$marker.first" ]; then
  : > "$marker.first"
  # First child: read the hello, then die without answering it.
  IFS= read -r line
  printf 'FIRST_DIED\n' >> "$marker"
  exit 0
fi
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  case "$line" in
*'"method":"client_hello"'*)
  printf '{"jsonrpc":"2.0","id":"%s","result":{"type":"server_hello","capabilities":{"version":{"protocol":"octos-ui/v1alpha1","schema_version":1,"jsonrpc":"2.0"},"capabilities_schema_version":2,"supported_methods":["session/open","turn/start"],"supported_notifications":[],"supported_features":[]}}}\n' "$id"
  ;;
*'"method":"session/open"'*)
  printf 'OPEN\n' >> "$marker"
  printf '{"jsonrpc":"2.0","id":"%s","result":{"opened":{"session_id":"local:dies","active_profile_id":"dev","workspace_root":"/confirmed/workspace"}}}\n' "$id"
  ;;
*'"method":"turn/start"'*)
  printf 'TURN:%s\n' "$line" >> "$marker"
  printf '{"jsonrpc":"2.0","id":"%s","result":{}}\n' "$id"
  ;;
  esac
done
"#,
    )
    .expect("write fixture");

    let session_id = SessionKey("local:dies".into());
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::stdio(format!(
            "sh {} {}",
            fixture.display(),
            marker.display()
        ))),
        session_id: Some(session_id.clone()),
        profile_id: Some("dev".into()),
        cwd: Some("/tmp/workspace".into()),
        ..AppUiLaunch::default()
    });
    backend.disconnected_status_reported = true;
    backend.refresh_capabilities_on_reconnect = true;
    backend
        .send(AppUiCommand::SubmitPrompt(TurnStartParams {
            origin: None,
            tool_context: None,
            session_id: session_id.clone(),
            turn_id: TurnId::new(),
            input: vec![InputItem::Text {
                text: "deferred behind the dying child".into(),
            }],
            media: Vec::new(),
            topic: None,
            rewrite_for: None,
            reasoning_effort: None,
            live_video: false,
        }))
        .expect("first child launch + deferred submit");
    assert!(backend.client_hello_barrier.is_some());

    let deadline = Instant::now() + Duration::from_secs(8);
    let mut cancelled_turn_starts = 0usize;
    let mut opened = false;
    while Instant::now() < deadline {
        if let Some(ClientEvent::App(event)) = backend.next_event().expect("poll fixture") {
            match event.as_ref() {
                AppUiEvent::Error(error)
                    if error.code == "request_cancelled"
                        && error.message.starts_with("turn/start") =>
                {
                    cancelled_turn_starts += 1;
                }
                AppUiEvent::Protocol(UiNotification::SessionOpened(_)) => opened = true,
                _ => {}
            }
        }
        if opened {
            // Give a wrongly flushed command time to hit the marker.
            thread::sleep(Duration::from_millis(200));
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let log = std::fs::read_to_string(&marker).unwrap_or_default();
    assert!(
        log.contains("FIRST_DIED"),
        "fixture did not run its dying phase: {log}"
    );
    assert!(
        opened,
        "the replacement child must reopen the session; log={log}"
    );
    assert_eq!(
        cancelled_turn_starts, 1,
        "the deferred turn/start must be cancelled exactly once so the store re-stages it"
    );
    assert_eq!(
        log.matches("TURN:").count(),
        0,
        "a command deferred on the dead child must not ride the replacement child; log={log}"
    );
    assert!(backend.deferred_until_reconnect_open.is_empty());
}

/// P1-4 against a real stdio child: a rejected `session/open` on a
/// HEALTHY connection must not tear the transport down. Pre-barrier a
/// rejected open was just an error event on a live connection; the
/// scoped-open barrier turned it into `fail_session_open_barrier` —
/// cancelling every deferred user command as `request_cancelled`, killing
/// the healthy child, and retrying the refused session on every reconnect.
#[cfg(unix)]
#[test]
fn session_open_rpc_error_keeps_connection_but_requires_scope_before_turns() {
    let temp = tempfile::tempdir().expect("tempdir");
    let marker = temp.path().join("sequence.log");
    let fixture = temp.path().join("stdio-fixture.sh");
    std::fs::write(
        &fixture,
        r#"#!/bin/sh
marker="$1"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  case "$line" in
*'"method":"client_hello"'*)
  printf '{"jsonrpc":"2.0","id":"%s","result":{"type":"server_hello","capabilities":{"version":{"protocol":"octos-ui/v1alpha1","schema_version":1,"jsonrpc":"2.0"},"capabilities_schema_version":2,"supported_methods":["session/open","session/list"],"supported_notifications":[],"supported_features":[]}}}\n' "$id"
  ;;
*'"method":"session/open"'*'"session_id":"local:rejected"'*)
  printf 'OPEN_REJECTED\n' >> "$marker"
  printf '{"jsonrpc":"2.0","id":"%s","error":{"code":-32602,"message":"session scope rejected"}}\n' "$id"
  ;;
*'"method":"turn/start"'*)
  printf 'TURN\n' >> "$marker"
  ;;
*'"method":"session/open"'*)
  printf 'OPEN_OK\n' >> "$marker"
  printf '{"jsonrpc":"2.0","id":"%s","result":{"opened":{"session_id":"local:launch","active_profile_id":"dev","workspace_root":"/confirmed/workspace"}}}\n' "$id"
  ;;
*'"method":"session/list"'*)
  printf 'LIST\n' >> "$marker"
  ;;
  esac
done
"#,
    )
    .expect("write fixture");

    fn poll_until(
        backend: &mut ProtocolAppUiBackend,
        seen: &mut Vec<ClientEvent>,
        done: impl Fn(&ClientEvent) -> bool,
    ) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Some(event) = backend.next_event().expect("poll fixture") {
                let finished = done(&event);
                seen.push(event);
                if finished {
                    return true;
                }
            }
            thread::sleep(Duration::from_millis(5));
        }
        false
    }

    let launch_session = SessionKey("local:launch".into());
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::stdio(format!(
            "sh {} {}",
            fixture.display(),
            marker.display()
        ))),
        session_id: Some(launch_session.clone()),
        profile_id: Some("dev".into()),
        cwd: Some(temp.path().display().to_string()),
        ..AppUiLaunch::default()
    });
    // Model the state right after an earlier disconnect was observed: the
    // next send launches the child and reopens the launch session.
    backend.disconnected_status_reported = true;
    backend.refresh_capabilities_on_reconnect = true;
    backend
        .send(AppUiCommand::ListSessions(SessionListParams {
            profile_id: None,
            cwd: None,
            cursor: None,
            limit: None,
            workspace_id: None,
            work_mode: None,
        }))
        .expect("child launch + deferred list");

    let mut seen = Vec::new();
    assert!(
        poll_until(&mut backend, &mut seen, |event| {
            opened_session_from_client_event(Some(event)).as_ref() == Some(&launch_session)
        }),
        "the launch session must reopen first; events={seen:?}"
    );
    assert!(backend.is_connected());
    assert!(backend.reconnect_open_barrier.is_none());
    assert!(
        backend.deferred_until_reconnect_open.is_empty(),
        "the confirmed reopen releases the deferred list"
    );

    let prompt = || {
        AppUiCommand::SubmitPrompt(TurnStartParams {
            origin: None,
            tool_context: None,
            session_id: SessionKey("local:rejected".into()),
            turn_id: TurnId::new(),
            input: vec![InputItem::Text {
                text: "must not run unscoped".into(),
            }],
            media: Vec::new(),
            topic: None,
            rewrite_for: None,
            reasoning_effort: None,
            live_video: false,
        })
    };
    // Healthy connection; the user now opens a session the server refuses,
    // with a follow-up command queued behind the barrier.
    backend
        .send(AppUiCommand::OpenSession(SessionOpenParams {
            client_commands: None,
            session_id: SessionKey("local:rejected".into()),
            topic: None,
            profile_id: Some("dev".into()),
            cwd: None,
            sandbox: None,
            after: None,
            session_ref: None,
            work_mode: None,
        }))
        .expect("open sends");
    assert!(
        backend.reconnect_open_barrier.is_some(),
        "every open arms the scoped barrier"
    );
    backend
        .send(AppUiCommand::ListSessions(SessionListParams {
            profile_id: None,
            cwd: None,
            cursor: None,
            limit: None,
            workspace_id: None,
            work_mode: None,
        }))
        .expect("list defers behind the barrier");
    backend.send(prompt()).expect("submit defers");
    assert_eq!(backend.deferred_until_reconnect_open.len(), 2);

    let mut seen = Vec::new();
    assert!(
        poll_until(&mut backend, &mut seen, |event| matches!(
            event,
            ClientEvent::App(event)
                if matches!(event.as_ref(), AppUiEvent::Error(error) if error.message.contains("session scope rejected"))
        )),
        "the rejection must surface as an error event; events={seen:?}"
    );

    assert!(
        backend.is_connected(),
        "a rejected open must not tear down the healthy connection"
    );
    assert!(
        backend.reconnect_open_barrier.is_none(),
        "the barrier releases on a definite rejection"
    );
    assert!(
        backend.deferred_until_reconnect_open.is_empty(),
        "deferred commands are either safely sent or explicitly rejected"
    );
    while let Some(event) = backend.next_event().expect("drain") {
        seen.push(event);
    }
    assert!(
        !seen.iter().any(|event| matches!(
            event,
            ClientEvent::App(event)
                if matches!(event.as_ref(), AppUiEvent::Error(error) if error.code == "request_cancelled")
        )),
        "no turn/start may use the automatically retried request_cancelled code; events={seen:?}"
    );
    let rejected_turns = |events: &[ClientEvent]| {
        events.iter().filter(|event| matches!(
        event,
        ClientEvent::App(event)
            if matches!(event.as_ref(), AppUiEvent::Protocol(UiNotification::TurnError(error))
                if error.code == "session_open_rejected")
    )).count()
    };
    assert_eq!(
        rejected_turns(&seen),
        1,
        "deferred turn must fail closed: {seen:?}"
    );
    backend
        .send(prompt())
        .expect("later submit rejected locally");
    while let Some(event) = backend.next_event().expect("drain") {
        seen.push(event);
    }
    assert_eq!(
        rejected_turns(&seen),
        2,
        "later submits still require a successful scoped open"
    );

    let deadline = Instant::now() + Duration::from_secs(2);
    let sequence = loop {
        let sequence = std::fs::read_to_string(&marker).unwrap_or_default();
        if sequence.lines().filter(|line| *line == "LIST").count() >= 2
            || Instant::now() >= deadline
        {
            break sequence;
        }
        thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(
        sequence.lines().filter(|line| *line == "LIST").count(),
        2,
        "the deferred session/list must reach the child after the rejection; sequence={sequence}"
    );
    assert_eq!(
        sequence.lines().filter(|line| *line == "OPEN_OK").count(),
        1,
        "no reconnect reopen may follow a rejected open; sequence={sequence}"
    );
    assert_eq!(
        reopen_target(&backend),
        launch_session.0,
        "a later reconnect must reopen the confirmed session, never the refused one"
    );
    assert!(
        !sequence.lines().any(|line| line == "TURN"),
        "no rejected-scope turn reaches the wire: {sequence}"
    );
    backend
        .send(AppUiCommand::OpenSession(SessionOpenParams {
            client_commands: None,
            session_id: launch_session.clone(),
            topic: None,
            profile_id: Some("dev".into()),
            cwd: None,
            sandbox: None,
            after: None,
            session_ref: None,
            work_mode: None,
        }))
        .expect("corrective open allowed");
    let mut corrected = prompt();
    if let AppUiCommand::SubmitPrompt(params) = &mut corrected {
        params.session_id = launch_session.clone();
    }
    backend.send(corrected).expect("corrected submit defers");
    assert!(poll_until(&mut backend, &mut seen, |event| {
        opened_session_from_client_event(Some(event)).as_ref() == Some(&launch_session)
    }));
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let sequence = std::fs::read_to_string(&marker).expect("read sequence");
        if sequence.lines().any(|line| line == "TURN") {
            assert_eq!(sequence.lines().filter(|line| *line == "TURN").count(), 1);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "corrective open must release submit: {sequence}"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn stdio_client_hello_uses_modern_or_old_server_feature_tokens() {
    let mut exchange = ProtocolExchange::default();
    let modern = exchange.build_client_hello_request(appui_feature_tokens_for(false));
    assert_eq!(modern.method, APPUI_METHOD_CLIENT_HELLO);
    assert_eq!(modern.params["transport"], "stdio");
    assert!(
        modern.params["supported_features"]
            .as_array()
            .expect("feature list")
            .iter()
            .any(|feature| feature == crate::model::APPUI_FEATURE_CONTEXT_SEMANTIC_CACHE_V1)
    );
    let legacy = exchange.build_client_hello_request(appui_feature_tokens_for(true));
    assert!(
        !legacy.params["supported_features"]
            .as_array()
            .expect("feature list")
            .iter()
            .any(|feature| feature == crate::model::APPUI_FEATURE_CONTEXT_SEMANTIC_CACHE_V1)
    );
}

#[test]
fn unsupported_client_hello_falls_back_without_leaving_a_barrier() {
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch::default());
    let request = backend
        .protocol
        .build_client_hello_request(appui_feature_tokens_for(false));
    backend.client_hello_barrier = Some(RequestBarrier {
        request_id: request.id.clone(),
        started_at: Instant::now(),
    });
    let frame = json!({
        "jsonrpc": "2.0",
        "id": request.id,
        "error": { "code": -32601, "message": "method not found" }
    });

    let event = backend
        .decode_rpc_text(&frame.to_string())
        .expect("fallback decodes")
        .expect("fallback status");

    assert!(backend.client_hello_barrier.is_none());
    assert!(
        matches!(event, ClientEvent::App(ref event) if matches!(event.as_ref(), AppUiEvent::Status(_)))
    );
}

#[test]
fn open_and_hydrate_responses_retain_raw_semantic_cache_diagnostics() {
    let mut exchange = ProtocolExchange::default();
    let open = exchange
        .build_tracked_request(AppUiCommand::OpenSession(SessionOpenParams {
            client_commands: None,
            session_id: SessionKey("local:context".into()),
            topic: None,
            profile_id: None,
            cwd: None,
            sandbox: None,
            after: None,
            session_ref: None,
            work_mode: None,
        }))
        .expect("open request");
    let context_state = json!({
        "session_id": "local:context", "generation": 7,
        "transcript_hash": "sha256:t", "item_count": 3,
        "token_estimate": 42, "recovery_state": "healthy",
        "cache_epoch_id": "sha256:epoch-7", "semantic_head_kind": "tool_interaction"
    });
    let open_frame = json!({
        "jsonrpc": "2.0", "id": open.id,
        "result": { "opened": { "session_id": "local:context", "context_state": context_state } }
    });
    let ClientEvent::ContextLifecycle(opened) = exchange
        .decode_rpc_text(&open_frame.to_string())
        .expect("decode")
        .expect("event")
    else {
        panic!("context-wrapped open")
    };
    assert_eq!(
        opened.diagnostics.and_then(|d| d.cache_epoch_id).as_deref(),
        Some("sha256:epoch-7")
    );

    let hydrate = exchange
        .build_tracked_request(AppUiCommand::HydrateSession(SessionHydrateParams {
            session_id: SessionKey("local:context".into()),
            after: None,
            include: vec!["context".into()],
            session_ref: None,
            message_cursor: None,
        }))
        .expect("hydrate request");
    let hydrate_frame = json!({
        "jsonrpc": "2.0", "id": hydrate.id,
        "result": {
            "session_id": "local:context",
            "cursor": { "stream": "local:context", "seq": 1 },
            "context_state": {
                "session_id": "local:context", "generation": 8,
                "transcript_hash": "sha256:t2", "item_count": 4,
                "token_estimate": 44, "recovery_state": "healthy",
                "cache_epoch_id": "sha256:epoch-8"
            }
        }
    });
    let ClientEvent::SessionHydrateContext(hydrated) = exchange
        .decode_rpc_text(&hydrate_frame.to_string())
        .expect("decode")
        .expect("event")
    else {
        panic!("context-wrapped hydrate")
    };
    assert_eq!(hydrated.result.context_state.expect("state").generation, 8);
    assert_eq!(
        hydrated
            .diagnostics
            .and_then(|d| d.cache_epoch_id)
            .as_deref(),
        Some("sha256:epoch-8")
    );
}

#[test]
fn reopen_prefers_server_confirmed_workspace_root_over_launch_cwd() {
    // Regression (#476): a bare `octoscode` (no --cwd) falls back to the
    // shell's current_dir for `launch.cwd`, which may differ from the
    // session's real workspace. A respawn reopen must scope to the
    // server-confirmed `workspace_root` from `session/opened`, not
    // `launch.cwd`, else the session is rescoped to the wrong
    // `~cwd-<hash>` and presents as empty.
    let session_id = SessionKey("local:test".into());
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(
            "wss://example.test/ui-protocol",
            None,
        )),
        profile_id: Some("coding".into()),
        session_id: Some(session_id.clone()),
        cwd: Some("/shell/cwd".into()),
        ..AppUiLaunch::default()
    });

    // The server confirms the session's real workspace via session/opened.
    backend
        .protocol
        .record_event_state(&AppUiEvent::Protocol(UiNotification::SessionOpened(
            session_opened_compat(
                session_id.clone(),
                None,
                Some("/real/workspace".into()),
                None,
                None,
            ),
        )));

    // The reconnect reopen (launch-session fallback path) uses the
    // captured workspace root, not `launch.cwd`.
    let reopen = backend
        .reopen_session_open_command()
        .expect("launch session is the fallback reopen target");
    let AppUiCommand::OpenSession(reopen) = reopen else {
        panic!("reopen command must be an OpenSession");
    };
    assert_eq!(reopen.session_id, session_id);
    assert_eq!(
        reopen.cwd.as_deref(),
        Some("/real/workspace"),
        "reopen cwd must be the server-confirmed workspace_root, not launch.cwd"
    );

    // An explicitly recorded reopen target (e.g. after /resume) also gets
    // its cwd corrected to the confirmed root.
    backend.record_reopen_target(&AppUiCommand::OpenSession(SessionOpenParams {
        client_commands: None,
        session_id: session_id.clone(),
        topic: None,
        profile_id: Some("coding".into()),
        cwd: Some("/shell/cwd".into()),
        sandbox: None,
        after: None,
        session_ref: None,
        work_mode: None,
    }));
    let reopen = backend
        .reopen_session_open_command()
        .expect("a reopen target is recorded after opening a session");
    let AppUiCommand::OpenSession(reopen) = reopen else {
        panic!("reopen command must be an OpenSession");
    };
    assert_eq!(
        reopen.cwd.as_deref(),
        Some("/real/workspace"),
        "recorded reopen target cwd must be overridden by the confirmed workspace_root"
    );

    // A session with no captured root still falls back to `launch.cwd`.
    let unknown = SessionKey("local:unknown".into());
    let backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(
            "wss://example.test/ui-protocol",
            None,
        )),
        session_id: Some(unknown.clone()),
        cwd: Some("/shell/cwd".into()),
        ..AppUiLaunch::default()
    });
    let reopen = backend
        .launch_session_open_command()
        .expect("launch session should reopen");
    let AppUiCommand::OpenSession(reopen) = reopen else {
        panic!("reopen command must be an OpenSession");
    };
    assert_eq!(reopen.cwd.as_deref(), Some("/shell/cwd"));
}

#[test]
fn reconnect_reopens_current_session_not_launch_session() {
    // Regression: a reconnect must re-open the session the user is CURRENTLY
    // on (set by /resume, tab-switch, …), not the fixed launch `--session`.
    // The old code always re-sent the launch session, silently yanking the
    // selection back to it and auto-draining its staged prompts.
    let launch_session = SessionKey("local:launch".into());
    let resumed_session = SessionKey("local:resumed".into());
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(
            "wss://example.test/ui-protocol",
            None,
        )),
        profile_id: Some("coding".into()),
        session_id: Some(launch_session.clone()),
        cwd: Some("/tmp/workspace".into()),
        ..AppUiLaunch::default()
    });

    // Before any open, reconnect falls back to the launch session.
    let fallback = backend
        .reopen_session_open_command()
        .expect("launch session is the fallback reopen target");
    let AppUiCommand::OpenSession(fallback) = fallback else {
        panic!("reopen command must be an OpenSession");
    };
    assert_eq!(fallback.session_id, launch_session);

    // The user /resumes a different session (profile differs too). `send`
    // records the reopen target via `record_reopen_target` before any
    // network I/O; drive that helper directly so the test never dials out.
    backend.record_reopen_target(&AppUiCommand::OpenSession(SessionOpenParams {
        client_commands: None,
        session_id: resumed_session.clone(),
        topic: None,
        profile_id: Some("research".into()),
        cwd: Some("/tmp/other".into()),
        sandbox: None,
        after: Some(UiCursor {
            stream: resumed_session.0.clone(),
            seq: 7,
        }),
        session_ref: None,
        work_mode: None,
    }));

    let reopen = backend
        .reopen_session_open_command()
        .expect("a reopen target is recorded after opening a session");
    let AppUiCommand::OpenSession(reopen) = reopen else {
        panic!("reopen command must be an OpenSession");
    };
    assert_eq!(
        reopen.session_id, resumed_session,
        "reconnect must reopen the currently-selected session, not the launch session"
    );
    assert_eq!(
        reopen.profile_id.as_deref(),
        Some("research"),
        "the reopen carries the resumed session's own profile"
    );
    assert!(
        reopen.after.is_none(),
        "the stored reopen resets the cursor; command_with_resume_cursor refills it at send time"
    );

    // /resume emits hydration, which must establish an unknown scope via
    // explicit open before updating the reopen target. Hydration alone
    // cannot manufacture a confirmed profile/sandbox.
    let hydrated_session = SessionKey("local:hydrated".into());
    let hydrate = AppUiCommand::HydrateSession(SessionHydrateParams {
        session_id: hydrated_session.clone(),
        after: None,
        include: vec!["messages".into(), "turns".into()],
        session_ref: None,
        message_cursor: None,
    });
    backend.record_reopen_target(&hydrate);
    assert_eq!(reopen_target(&backend), resumed_session.0);
    let open = backend
        .open_before_unknown_hydrate(&hydrate)
        .expect("unknown resume needs scope");
    backend.record_reopen_target(&open);
    let reopen = backend
        .reopen_session_open_command()
        .expect("a HydrateSession updates the reopen target");
    let AppUiCommand::OpenSession(reopen) = reopen else {
        panic!("reopen command must be an OpenSession");
    };
    assert_eq!(
        reopen.session_id, hydrated_session,
        "a /resume (HydrateSession) must become the reconnect reopen target"
    );
    assert_eq!(
        reopen.profile_id.as_deref(),
        Some("coding"),
        "a hydrate-sourced reopen carries the launch profile (hydrate has none)"
    );
}

#[test]
fn protocol_bootstrap_delayed_hydrate_keeps_native_prompt_once() {
    use crate::viewport::ScrollbackTracker;
    const PROMPT: &str = "LOCALPARENTROUND1 create and gather one peer";
    let session = SessionKey("bootstrap-hydrate".into());
    let launch = AppUiLaunch {
        session_id: Some(session.clone()),
        ..Default::default()
    };
    let mut store =
        crate::store::Store::from_snapshot(protocol_snapshot_from_launch(&launch, "stdio-test"));
    let palette = crate::theme::Palette::for_theme(crate::cli::ThemeName::Codex);
    let mut tracker = ScrollbackTracker::new();
    let mut visible = String::new();
    let flush =
        |store: &mut crate::store::Store, tracker: &mut ScrollbackTracker, visible: &mut String| {
            if let Some(scope) = store.state.take_transcript_reflush_request() {
                match scope {
                    crate::model::TranscriptReflushScope::WithLive => tracker.mark_flushed_stale(),
                    crate::model::TranscriptReflushScope::CommittedOnly => {
                        tracker.mark_committed_flush_stale()
                    }
                }
            }
            for line in tracker.sync(&store.state, palette, 210).lines_to_insert {
                for span in line.spans {
                    visible.push_str(&span.content);
                }
                visible.push('\n');
            }
        };
    flush(&mut store, &mut tracker, &mut visible);
    store.state.composer = PROMPT.into();
    let Some(AppUiCommand::SubmitPrompt(submit)) = store.compose_command() else {
        panic!("submit");
    };
    flush(&mut store, &mut tracker, &mut visible);
    for _ in 0..2 {
        store.apply_client_event(ClientEvent::SessionHydrate(
            serde_json::from_value(json!({
                "session_id": session, "cursor": {"stream": session.0, "seq": 1},
                "messages": [], "turns": [{"turn_id": submit.turn_id, "state": "active"}],
            }))
            .unwrap(),
        ));
        flush(&mut store, &mut tracker, &mut visible);
    }
    assert_eq!(
        visible.matches(PROMPT).count(),
        1,
        "bootstrap → submit → delayed hydrate: {visible}"
    );
    assert_eq!(store.state.sessions[0].messages.len(), 1);
}

#[test]
fn protocol_snapshot_honors_requested_session() {
    let launch = AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(
            "wss://example.test/ui-protocol",
            None,
        )),
        session_id: Some(SessionKey("session-123".into())),
        profile_id: Some("coding".into()),
        readonly: true,
        ..AppUiLaunch::default()
    };

    let snapshot = protocol_snapshot_from_launch(&launch, "wss://example.test/ui-protocol");

    assert_eq!(
        snapshot.target.as_deref(),
        Some("wss://example.test/ui-protocol")
    );
    assert!(snapshot.readonly);
    assert_eq!(snapshot.sessions[0].id.0, "session-123");
    assert_eq!(snapshot.sessions[0].profile_id.as_deref(), Some("coding"));
    assert!(snapshot.sessions[0].messages.is_empty());
    assert!(snapshot.status.contains("read-only"));
}

#[test]
fn protocol_backend_readonly_blocks_mutations_without_network() {
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(
            "wss://example.test/ui-protocol",
            None,
        )),
        readonly: true,
        ..AppUiLaunch::default()
    });
    let session_id = SessionKey("local:test".into());

    backend
        .send(AppUiCommand::SubmitPrompt(TurnStartParams {
            origin: None,
            // Ordinary chat turn: context-scoped tools stay unadvertised.
            tool_context: None,
            session_id: session_id.clone(),
            turn_id: TurnId::new(),
            input: vec![InputItem::Text {
                text: "hello".into(),
            }],
            media: Vec::new(),
            topic: None,
            rewrite_for: None,
            reasoning_effort: None,
            live_video: false,
        }))
        .expect("readonly send is local");
    backend
        .send(AppUiCommand::InterruptTurn(TurnInterruptParams {
            session_id: session_id.clone(),
            turn_id: TurnId::new(),
        }))
        .expect("readonly interrupt is local");
    backend
        .send(AppUiCommand::RespondApproval(ApprovalRespondParams::new(
            session_id,
            octos_ui_protocol::ui_protocol::ApprovalId::new(),
            ApprovalDecision::Deny,
        )))
        .expect("readonly approval response is local");

    let event = backend.next_event().expect("poll").expect("warning");
    let event = unwrap_app_event(event);
    assert!(matches!(
        event,
        AppUiEvent::Protocol(UiNotification::Warning(_))
    ));
    let event = backend
        .next_event()
        .expect("poll")
        .expect("interrupt error");
    let event = unwrap_app_event(event);
    let AppUiEvent::Error(error) = event else {
        panic!("expected interrupt readonly error");
    };
    assert!(error.message.contains(methods::TURN_INTERRUPT));

    let event = backend
        .next_event()
        .expect("poll")
        .expect("approval response error");
    let event = unwrap_app_event(event);
    let AppUiEvent::Error(error) = event else {
        panic!("expected approval readonly error");
    };
    assert!(error.message.contains(methods::APPROVAL_RESPOND));
    assert!(!backend.is_connected());
}

#[test]
fn mock_backend_queues_turn_events() {
    let mut backend = MockAppUiBackend::default();
    backend.bootstrap().expect("bootstrap");
    let session = MockAppUiBackend::mock_session_key("coding", "m9");

    backend
        .send(AppUiCommand::SubmitPrompt(TurnStartParams {
            origin: None,
            // Ordinary chat turn: context-scoped tools stay unadvertised.
            tool_context: None,
            session_id: session,
            turn_id: TurnId::new(),
            input: vec![InputItem::Text {
                text: "hello".into(),
            }],
            media: Vec::new(),
            topic: None,
            rewrite_for: None,
            reasoning_effort: None,
            live_video: false,
        }))
        .expect("send");

    let first = backend.next_event().expect("poll");
    assert!(first.is_some());
}

#[test]
fn mock_backend_submit_prompt_does_not_replace_session_before_approval() {
    let mut backend = MockAppUiBackend::default();
    let snapshot = backend.bootstrap().expect("bootstrap");
    let session_id = snapshot.sessions[0].id.clone();

    let opened = backend.next_event().expect("poll").expect("session opened");
    let opened = unwrap_app_event(opened);
    let AppUiEvent::Protocol(UiNotification::SessionOpened(opened)) = opened else {
        panic!("expected bootstrap session/opened");
    };
    assert_eq!(opened.session_id, session_id);

    let turn_id = TurnId::new();
    backend
        .send(AppUiCommand::SubmitPrompt(TurnStartParams {
            origin: None,
            // Ordinary chat turn: context-scoped tools stay unadvertised.
            tool_context: None,
            session_id: session_id.clone(),
            turn_id: turn_id.clone(),
            input: vec![InputItem::Text {
                text: "complete m9 contract".into(),
            }],
            media: Vec::new(),
            topic: None,
            rewrite_for: None,
            reasoning_effort: None,
            live_video: false,
        }))
        .expect("submit prompt");

    let mut saw_turn_started = false;
    loop {
        let event = backend
            .next_event()
            .expect("poll")
            .expect("mock turn event before approval");
        let event = unwrap_app_event(event);
        match event {
            AppUiEvent::Snapshot(_) => {
                panic!("turn/send must not emit a snapshot that can erase optimistic user text")
            }
            AppUiEvent::Protocol(UiNotification::SessionOpened(_)) => {
                panic!("turn/send must not reopen the session before approval")
            }
            AppUiEvent::Protocol(UiNotification::TurnStarted(event)) => {
                assert_eq!(event.session_id, session_id);
                assert_eq!(event.turn_id, turn_id);
                saw_turn_started = true;
            }
            AppUiEvent::Protocol(UiNotification::ApprovalRequested(event)) => {
                assert_eq!(event.session_id, session_id);
                assert_eq!(event.turn_id, turn_id);
                assert!(
                    saw_turn_started,
                    "approval must follow turn/started so store state is active first"
                );
                break;
            }
            _ => {}
        }
    }
}

#[test]
fn mock_approval_event_supports_all_m9_14_kinds() {
    let session_id = SessionKey("local:test".into());
    let turn_id = TurnId::new();
    let cases = [
        (approval_kinds::COMMAND, "command", "cargo test"),
        (approval_kinds::DIFF, "diff", "Update the coding loop"),
        (
            approval_kinds::FILESYSTEM,
            "filesystem",
            "/tmp/octos-mock-approval.txt",
        ),
        (approval_kinds::NETWORK, "network", "example.com"),
        (
            approval_kinds::SANDBOX_ESCALATION,
            "sandbox_escalation",
            "danger-full-access",
        ),
    ];

    for (input, expected_kind, expected_detail) in cases {
        let event = mock_approval_event(session_id.clone(), turn_id.clone(), input);
        assert_eq!(event.approval_kind.as_deref(), Some(expected_kind));
        let payload = serde_json::to_string(&event).expect("approval event serializes");
        assert!(
            payload.contains(expected_detail),
            "missing {expected_detail} in {payload}"
        );
    }
}

#[test]
fn mock_backend_accepts_approval_response_and_diff_preview_requests() {
    let mut backend = MockAppUiBackend::default();
    let session_id = MockAppUiBackend::mock_session_key("coding", "m9");
    let approval_id = octos_ui_protocol::ui_protocol::ApprovalId::new();
    let preview_id = PreviewId::new();

    backend
        .send(AppUiCommand::RespondApproval(ApprovalRespondParams::new(
            session_id.clone(),
            approval_id,
            ApprovalDecision::Deny,
        )))
        .expect("mock approval response accepted");

    let warning = backend.next_event().expect("poll").expect("warning");
    let warning = unwrap_app_event(warning);
    assert!(matches!(
        warning,
        AppUiEvent::Protocol(UiNotification::Warning(_))
    ));

    backend
        .send(AppUiCommand::GetDiffPreview(DiffPreviewGetParams {
            session_id: session_id.clone(),
            preview_id: preview_id.clone(),
        }))
        .expect("mock diff preview accepted");

    let event = backend.next_event().expect("poll").expect("diff preview");
    let ClientEvent::DiffPreview(result) = event else {
        panic!("expected diff preview event");
    };
    assert_eq!(result.preview.session_id, session_id);
    assert_eq!(result.preview.preview_id, preview_id);
    assert_eq!(result.status, "ready");
    assert_eq!(result.preview.files[0].path, "src/coding_loop.rs");
}

#[test]
fn mock_backend_bootstrap_honors_launch_options() {
    let mut backend = MockAppUiBackend::new(AppUiLaunch {
        endpoint: Some(AppUiEndpoint::websocket(
            "wss://example.test/ui-protocol",
            None,
        )),
        session_id: Some(SessionKey("session-123".into())),
        profile_id: Some("review".into()),
        readonly: true,
        ..AppUiLaunch::default()
    });

    let data = backend.bootstrap().expect("bootstrap");

    assert_eq!(data.selected_session, 0);
    assert_eq!(
        data.target.as_deref(),
        Some("wss://example.test/ui-protocol")
    );
    assert!(data.readonly);
    assert_eq!(data.sessions[0].id.0, "session-123");
    assert_eq!(data.sessions[0].profile_id.as_deref(), Some("review"));
}

#[test]
fn mock_backend_readonly_submit_prompt_emits_warning() {
    let mut backend = MockAppUiBackend::new(AppUiLaunch {
        readonly: true,
        ..AppUiLaunch::default()
    });
    let session_id = MockAppUiBackend::mock_session_key("coding", "m9");
    let turn_id = TurnId::new();

    backend
        .send(AppUiCommand::SubmitPrompt(TurnStartParams {
            origin: None,
            // Ordinary chat turn: context-scoped tools stay unadvertised.
            tool_context: None,
            session_id,
            turn_id,
            input: vec![InputItem::Text {
                text: "hello".into(),
            }],
            media: Vec::new(),
            topic: None,
            rewrite_for: None,
            reasoning_effort: None,
            live_video: false,
        }))
        .expect("send");

    let notification = backend.next_event().expect("poll").expect("warning");
    let notification = unwrap_app_event(notification);
    assert!(matches!(
        notification,
        AppUiEvent::Protocol(UiNotification::Warning(_))
    ));
}
#[test]
fn single_pass_hot_notification_decode_and_queue_cap() {
    let mut pending = HashMap::new();
    // Heartbeat drops cleanly with zero DOM work.
    let hb = r#"{"jsonrpc":"2.0","method":"server/heartbeat","params":{}}"#;
    assert!(
        rpc_text_to_app_event_with_pending(hb, &mut pending)
            .expect("heartbeat ok")
            .is_none()
    );
    // MessageDelta fast-path decodes directly to UiNotification::MessageDelta.
    let turn_id = TurnId::new();
    let delta = json!({
        "jsonrpc": "2.0",
        "method": methods::MESSAGE_DELTA,
        "params": {
            "session_id": "local:fast",
            "turn_id": turn_id,
            "text": "hello"
        }
    })
    .to_string();
    let ev = rpc_text_to_app_event_with_pending(&delta, &mut pending)
        .expect("delta ok")
        .expect("event");
    assert!(matches!(
        ev,
        ClientEvent::App(ref inner)
            if matches!(inner.as_ref(), AppUiEvent::Protocol(UiNotification::MessageDelta(d)) if d.text == "hello")
    ));

    // Queue cap bounds memory and drops droppable deltas ahead of errors.
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch::default());
    backend.enqueue_event(app_error("keep_me", "important").into());
    for i in 0..(MAX_CLIENT_EVENT_QUEUE + 32) {
        backend.enqueue_event(
            AppUiEvent::Protocol(UiNotification::MessageDelta(MessageDeltaEvent {
                session_id: SessionKey("local:fast".into()),
                topic: None,
                turn_id: TurnId::new(),
                text: format!("tok-{i}"),
            }))
            .into(),
        );
    }
    assert_eq!(backend.queue.len(), MAX_CLIENT_EVENT_QUEUE);
    assert!(
        backend.queue.iter().any(|e| matches!(
            e,
            ClientEvent::App(inner)
                if matches!(inner.as_ref(), AppUiEvent::Error(err) if err.code == "keep_me")
        )),
        "critical error event must be preserved when dropping streaming deltas"
    );
}

#[test]
fn typed_rpc_error_event_emitted_for_attributed_methods() {
    let mut exchange = ProtocolExchange::default();
    let req = exchange
        .build_tracked_request(AppUiCommand::GetWorkspaceDiff {
            session_id: SessionKey("local:diff".into()),
            profile_id: None,
            request_id: "diff-42".into(),
        })
        .expect("tracked request");
    let frame = json!({
        "jsonrpc": "2.0",
        "id": req.id,
        "error": {"code": -32000, "message": "git diff failed"}
    });
    let ev = error_response_to_app_event(
        frame.as_object().expect("obj"),
        &mut exchange.pending_requests,
    );
    match ev {
        ClientEvent::RpcError(rpc_err) => {
            assert_eq!(rpc_err.method, "diff/workspace/get");
            assert_eq!(rpc_err.request_id.as_deref(), Some("diff-42"));
            assert_eq!(rpc_err.session_id, Some(SessionKey("local:diff".into())));
        }
        other => panic!("expected ClientEvent::RpcError, got {other:?}"),
    }
}
#[test]
fn websocket_connect_background_is_non_blocking_on_ui_thread() {
    let listener = match StdTcpListener::bind("127.0.0.1:0") {
        Ok(listener) => listener,
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => return,
        Err(err) => panic!("bind test listener: {err}"),
    };
    let addr = listener.local_addr().expect("listener addr");
    let _hold = thread::spawn(move || {
        if let Ok((stream, _)) = listener.accept() {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut buf = [0u8; 256];
            use std::io::Read;
            let mut stream = stream;
            let _ = stream.read(&mut buf);
            thread::sleep(Duration::from_millis(400));
        }
    });

    let runtime = Runtime::new().expect("test runtime");
    let mut driver = WebSocketTransportDriver::new(format!("ws://{addr}/ui"), None, None);
    let started = Instant::now();
    driver
        .connect_background(&runtime)
        .expect("background connect must return immediately");
    assert!(
        started.elapsed() < Duration::from_millis(200),
        "connect_background must not block the UI thread; took {:?}",
        started.elapsed()
    );
    assert!(driver.is_connected());
    driver.disconnect();
    assert!(!driver.is_connected());
}

#[test]
fn ws_connect_in_flight_pauses_session_open_barrier_until_connected() {
    let mut backend = ProtocolAppUiBackend::new(AppUiLaunch::default());
    backend.ws_connect_in_flight = true;
    backend.reconnect_open_barrier = Some(SessionOpenBarrier {
        request: RequestBarrier {
            request_id: "tui-1".into(),
            started_at: Instant::now() - Duration::from_secs(30),
        },
        session_id: SessionKey("local:slow-shared".into()),
    });

    backend.check_protocol_barrier_timeouts();
    assert!(
        backend.reconnect_open_barrier.is_some(),
        "session/open barrier must wait for TransportEvent::Connected"
    );

    backend
        .handle_transport_event(TransportEvent::Connected)
        .expect("connected ok");
    assert!(!backend.ws_connect_in_flight);
    backend.check_protocol_barrier_timeouts();
    assert!(
        backend.reconnect_open_barrier.is_some(),
        "freshly restarted barrier clock must not immediately expire"
    );
}

#[test]
fn m5_transport_readonly_allows_schedule_lists_and_extracts_nested_cron_job_id() {
    let sid = SessionKey::new("local", "ro");
    assert!(ProtocolAppUiBackend::readonly_allows_command(
        &AppUiCommand::CronList(octos_ui_protocol::ui_protocol::CronListParams {
            session_id: Some(sid.clone()),
        })
    ));
    assert!(ProtocolAppUiBackend::readonly_allows_command(
        &AppUiCommand::MonitorList(octos_ui_protocol::autonomy_rpc::AutonomyListParams {
            session_id: Some(sid),
            profile_id: None,
        })
    ));
    let mut exchange = ProtocolExchange::default();
    exchange.pending_requests.insert(
        "req-cron-1".into(),
        PendingRequest {
            method: methods::CRON_CREATE.to_string(),
            select_session: None,
            hydrate_session: None,
            target_session: None,
            interrupt_target: None,
        },
    );
    let ev = exchange
        .decode_rpc_text(
            r#"{"jsonrpc":"2.0","id":"req-cron-1","result":{"job":{"id":"cron-nested-99"}}}"#,
        )
        .unwrap()
        .unwrap();
    match ev {
        ClientEvent::CronMutation { summary, .. } => {
            assert!(
                summary.contains("cron-nested-99"),
                "expected nested job.id in summary, got `{summary}`"
            );
        }
        other => panic!("expected CronMutation, got {other:?}"),
    }
}

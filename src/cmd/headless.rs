//! Non-interactive headless CLI runner (`octoscode -p <PROMPT>` / piped stdin).
//!
//! Drives any [`AppUiBackend`] through bootstrap → session resolution/open
//! (supporting `--continue`, `--resume`, `--fork`, `--model`/`--provider`) →
//! `turn/start` → streaming event loop (supporting both legacy notifications
//! and negotiated `projection.envelope.v2` frames, strictly attributed to the
//! active `(session_id, turn_id)`), emitting `text`, `json`, or streaming
//! `ndjson` output to stdout with a scripting-ready exit code (`0` on
//! completion, `1` on error or timeout).

use std::io::{IsTerminal, Read, Write};
use std::time::{Duration, Instant};

use clap::ValueEnum;
use eyre::{Result, eyre};
use octos_core::SessionKey;
use octos_ui_protocol::app_ui::AppUiEvent;
use octos_ui_protocol::ui_protocol::{
    ApprovalId, EnvelopeToolEndStatus, InputItem, PayloadV2, QuestionId, SessionForkParams,
    SessionListParams, SessionOpenParams, SessionOpened, TurnId, TurnInterruptParams,
    TurnStartParams, TurnTerminalOutcome, UiNotification,
};
use serde::Deserialize;

use crate::cli::{Cli, Mode};
use crate::client_event::{AutonomyClientEvent, AutonomyResult, ClientEvent};
use crate::model::{AppUiCommand, ModelSelectParams, ResumeSessionRow};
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

/// Options controlling headless session lifecycle and output serialization.
#[derive(Debug, Clone)]
pub struct HeadlessOptions<'a> {
    pub prompt: &'a str,
    pub format: OutputFormat,
    pub requested_model: Option<&'a str>,
    pub requested_provider: Option<&'a str>,
    pub explicit_session: Option<&'a str>,
    /// True when `ProtocolAppUiBackend::bootstrap()` already sent `session/open`
    /// for `explicit_session` so we should wait for it rather than opening twice.
    pub bootstrap_opened_explicit: bool,
    pub continue_last: bool,
    pub fork_session: bool,
    pub profile_id: Option<&'a str>,
    pub cwd: Option<&'a str>,
    pub timeout: Duration,
}

/// Which protocol lane produced a normalized turn stream event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamLane {
    Legacy,
    EnvelopeV2,
}

/// Normalized turn-streaming events extracted from both legacy `UiNotification`
/// variants and negotiated `UiNotification::EnvelopeV2` frames.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TurnStreamEvent {
    TurnStarted {
        session_id: SessionKey,
        topic: Option<String>,
        turn_id: String,
    },
    TextDelta {
        session_id: SessionKey,
        topic: Option<String>,
        turn_id: String,
        text: String,
    },
    AssistantPersisted {
        session_id: SessionKey,
        topic: Option<String>,
        turn_id: String,
        text: String,
    },
    ToolStarted {
        session_id: SessionKey,
        topic: Option<String>,
        turn_id: String,
        name: String,
    },
    ToolCompleted {
        session_id: SessionKey,
        topic: Option<String>,
        turn_id: String,
        name: String,
        ok: bool,
    },
    Completed {
        session_id: SessionKey,
        topic: Option<String>,
        turn_id: String,
    },
    Failed {
        session_id: SessionKey,
        topic: Option<String>,
        turn_id: String,
        interrupted: bool,
        message: String,
    },
}

impl TurnStreamEvent {
    fn session_and_topic(&self) -> (&SessionKey, Option<&str>) {
        match self {
            Self::TurnStarted {
                session_id, topic, ..
            }
            | Self::TextDelta {
                session_id, topic, ..
            }
            | Self::AssistantPersisted {
                session_id, topic, ..
            }
            | Self::ToolStarted {
                session_id, topic, ..
            }
            | Self::ToolCompleted {
                session_id, topic, ..
            }
            | Self::Completed {
                session_id, topic, ..
            }
            | Self::Failed {
                session_id, topic, ..
            } => (session_id, topic.as_deref()),
        }
    }

    fn turn_id(&self) -> &str {
        match self {
            Self::TurnStarted { turn_id, .. }
            | Self::TextDelta { turn_id, .. }
            | Self::AssistantPersisted { turn_id, .. }
            | Self::ToolStarted { turn_id, .. }
            | Self::ToolCompleted { turn_id, .. }
            | Self::Completed { turn_id, .. }
            | Self::Failed { turn_id, .. } => turn_id,
        }
    }
}

enum Interaction {
    Approval(ApprovalId),
    Question(QuestionId),
}

impl Interaction {
    fn resolved_by(&self, event: &UiNotification) -> bool {
        match (self, event) {
            (Self::Approval(id), UiNotification::ApprovalDecided(ev)) => id == &ev.approval_id,
            (Self::Approval(id), UiNotification::ApprovalAutoResolved(ev)) => id == &ev.approval_id,
            (Self::Approval(id), UiNotification::ApprovalCancelled(ev)) => id == &ev.approval_id,
            (Self::Question(id), UiNotification::UserQuestionCancelled(ev)) => {
                id == &ev.question_id
            }
            _ => false,
        }
    }
}

/// Strictly attributes streaming turn notifications to a single `(session_id, turn_id)`
/// and prevents duplicate assistant output when a server emits both legacy and v2 lanes.
#[derive(Debug, Clone)]
pub(crate) struct TurnStreamFilter {
    target_session: SessionKey,
    submitted_turn_id: String,
    server_turn_id: Option<String>,
    claimed_text_lane: Option<StreamLane>,
    saw_text_delta: bool,
}

impl TurnStreamFilter {
    pub(crate) fn new(target_session: SessionKey, submitted_turn_id: &TurnId) -> Self {
        Self {
            target_session,
            submitted_turn_id: submitted_turn_id.0.to_string(),
            server_turn_id: None,
            claimed_text_lane: None,
            saw_text_delta: false,
        }
    }

    fn matches_session(&self, candidate: &SessionKey, topic: Option<&str>) -> bool {
        let Some(topic) = topic.map(str::trim).filter(|t| !t.is_empty()) else {
            return candidate == &self.target_session;
        };
        self.target_session.topic() == Some(topic)
            && (candidate == &self.target_session || candidate.0 == self.target_session.base_key())
    }

    fn matches_turn(&self, id: &str) -> bool {
        id == self.submitted_turn_id || self.server_turn_id.as_deref() == Some(id)
    }

    fn pending_interaction(
        &self,
        notif: &UiNotification,
    ) -> Option<(TurnInterruptParams, Interaction)> {
        let (session, topic, turn, reason) = match notif {
            UiNotification::ApprovalRequested(ev) => (
                &ev.session_id,
                ev.topic.as_deref(),
                &ev.turn_id,
                Interaction::Approval(ev.approval_id.clone()),
            ),
            UiNotification::UserQuestionRequested(ev) => (
                &ev.session_id,
                ev.topic.as_deref(),
                &ev.turn_id,
                Interaction::Question(ev.question_id.clone()),
            ),
            _ => return None,
        };
        if !self.matches_session(session, topic) || !self.matches_turn(&turn.0.to_string()) {
            return None;
        }
        Some((
            TurnInterruptParams {
                session_id: self.target_session.clone(),
                turn_id: turn.clone(),
            },
            reason,
        ))
    }

    /// Returns `true` if the event belongs to our active `(session_id, turn_id)`
    /// and should be processed by headless/ACP consumers.
    pub(crate) fn accept(&mut self, lane: StreamLane, event: &TurnStreamEvent) -> bool {
        let (sid, topic) = event.session_and_topic();
        if !self.matches_session(sid, topic) {
            return false;
        }
        let tid = event.turn_id();
        if matches!(event, TurnStreamEvent::TurnStarted { .. })
            && self.server_turn_id.is_none()
            && !tid.is_empty()
        {
            self.server_turn_id = Some(tid.to_string());
        }
        if !self.matches_turn(tid) {
            return false;
        }

        match event {
            TurnStreamEvent::TextDelta { .. } => {
                if let Some(claimed) = self.claimed_text_lane
                    && claimed != lane
                {
                    return false;
                }
                self.claimed_text_lane = Some(lane);
                self.saw_text_delta = true;
                true
            }
            TurnStreamEvent::AssistantPersisted { .. } => {
                if self.saw_text_delta {
                    return false;
                }
                if let Some(claimed) = self.claimed_text_lane
                    && claimed != lane
                {
                    return false;
                }
                self.claimed_text_lane = Some(lane);
                true
            }
            _ => true,
        }
    }
}

/// Extract a [`SessionOpened`] event whether delivered directly or wrapped in
/// [`ClientEvent::ContextLifecycle`].
pub(crate) fn extract_session_opened(event: &ClientEvent) -> Option<&SessionOpened> {
    match event {
        ClientEvent::App(app_ev) => match app_ev.as_ref() {
            AppUiEvent::Protocol(UiNotification::SessionOpened(opened)) => Some(opened),
            _ => None,
        },
        ClientEvent::ContextLifecycle(ctx) => match ctx.event.as_ref() {
            AppUiEvent::Protocol(UiNotification::SessionOpened(opened)) => Some(opened),
            _ => None,
        },
        _ => None,
    }
}

/// Normalize both legacy `UiNotification` turn events and `UiNotification::EnvelopeV2`
/// frames into a shared stream event enum.
pub(crate) fn extract_turn_stream_event(
    notif: &UiNotification,
) -> Option<(StreamLane, TurnStreamEvent)> {
    match notif {
        UiNotification::TurnStarted(ev) => Some((
            StreamLane::Legacy,
            TurnStreamEvent::TurnStarted {
                session_id: ev.session_id.clone(),
                topic: ev.topic.clone(),
                turn_id: ev.turn_id.0.to_string(),
            },
        )),
        UiNotification::MessageDelta(ev) => Some((
            StreamLane::Legacy,
            TurnStreamEvent::TextDelta {
                session_id: ev.session_id.clone(),
                topic: ev.topic.clone(),
                turn_id: ev.turn_id.0.to_string(),
                text: ev.text.clone(),
            },
        )),
        UiNotification::ToolStarted(ev) => Some((
            StreamLane::Legacy,
            TurnStreamEvent::ToolStarted {
                session_id: ev.session_id.clone(),
                topic: ev.topic.clone(),
                turn_id: ev.turn_id.0.to_string(),
                name: ev.tool_name.clone(),
            },
        )),
        UiNotification::ToolCompleted(ev) => Some((
            StreamLane::Legacy,
            TurnStreamEvent::ToolCompleted {
                session_id: ev.session_id.clone(),
                topic: ev.topic.clone(),
                turn_id: ev.turn_id.0.to_string(),
                name: ev.tool_name.clone(),
                ok: ev.success.unwrap_or(true),
            },
        )),
        UiNotification::TurnCompleted(ev) => Some((
            StreamLane::Legacy,
            TurnStreamEvent::Completed {
                session_id: ev.session_id.clone(),
                topic: ev.topic.clone(),
                turn_id: ev.turn_id.0.to_string(),
            },
        )),
        UiNotification::TurnError(ev) => Some((
            StreamLane::Legacy,
            TurnStreamEvent::Failed {
                session_id: ev.session_id.clone(),
                topic: ev.topic.clone(),
                turn_id: ev.turn_id.0.to_string(),
                interrupted: ev.code == "interrupted",
                message: ev.message.clone(),
            },
        )),
        UiNotification::EnvelopeV2(ev) => {
            let sid = ev.session_id.clone();
            let topic = ev.topic.clone();
            let tid = ev.envelope.turn_id.clone();
            match &ev.envelope.payload {
                PayloadV2::AssistantDelta { text, .. } => Some((
                    StreamLane::EnvelopeV2,
                    TurnStreamEvent::TextDelta {
                        session_id: sid,
                        topic,
                        turn_id: tid,
                        text: text.clone(),
                    },
                )),
                PayloadV2::AssistantPersisted { text, .. } => Some((
                    StreamLane::EnvelopeV2,
                    TurnStreamEvent::AssistantPersisted {
                        session_id: sid,
                        topic,
                        turn_id: tid,
                        text: text.clone(),
                    },
                )),
                PayloadV2::ToolStart { name, .. } => Some((
                    StreamLane::EnvelopeV2,
                    TurnStreamEvent::ToolStarted {
                        session_id: sid,
                        topic,
                        turn_id: tid,
                        name: name.clone(),
                    },
                )),
                PayloadV2::ToolEnd {
                    tool_call_id,
                    status,
                    ..
                } => Some((
                    StreamLane::EnvelopeV2,
                    TurnStreamEvent::ToolCompleted {
                        session_id: sid,
                        topic,
                        turn_id: tid,
                        name: tool_call_id.clone(),
                        ok: matches!(status, EnvelopeToolEndStatus::Complete),
                    },
                )),
                PayloadV2::TurnTerminal { outcome, error, .. } => match outcome {
                    TurnTerminalOutcome::Completed => Some((
                        StreamLane::EnvelopeV2,
                        TurnStreamEvent::Completed {
                            session_id: sid,
                            topic,
                            turn_id: tid,
                        },
                    )),
                    TurnTerminalOutcome::Interrupted => Some((
                        StreamLane::EnvelopeV2,
                        TurnStreamEvent::Failed {
                            session_id: sid,
                            topic,
                            turn_id: tid,
                            interrupted: true,
                            message: error
                                .as_ref()
                                .map(|e| e.message.clone())
                                .unwrap_or_else(|| "Turn interrupted.".into()),
                        },
                    )),
                    TurnTerminalOutcome::Errored | TurnTerminalOutcome::RateLimited => Some((
                        StreamLane::EnvelopeV2,
                        TurnStreamEvent::Failed {
                            session_id: sid,
                            topic,
                            turn_id: tid,
                            interrupted: false,
                            message: error
                                .as_ref()
                                .map(|e| e.message.clone())
                                .unwrap_or_else(|| "Turn failed.".into()),
                        },
                    )),
                },
                _ => None,
            }
        }
        _ => None,
    }
}

fn read_piped_with_readiness<R: Read + Send + 'static>(
    mut reader: R,
    first_byte_timeout: Option<Duration>,
) -> Result<Option<String>> {
    match first_byte_timeout {
        None => {
            let mut buf = String::new();
            reader.read_to_string(&mut buf)?;
            let trimmed = buf.trim().to_string();
            Ok((!trimmed.is_empty()).then_some(trimmed))
        }
        Some(timeout) => {
            let (first_tx, first_rx) =
                std::sync::mpsc::channel::<std::io::Result<Option<Vec<u8>>>>();
            let (rest_tx, rest_rx) = std::sync::mpsc::channel::<std::io::Result<Vec<u8>>>();
            std::thread::spawn(move || {
                let mut first = [0u8; 4096];
                match reader.read(&mut first) {
                    Ok(0) => {
                        let _ = first_tx.send(Ok(None));
                    }
                    Ok(n) => {
                        if first_tx.send(Ok(Some(first[..n].to_vec()))).is_err() {
                            return;
                        }
                        let mut rest = Vec::new();
                        let _ = rest_tx.send(reader.read_to_end(&mut rest).map(|_| rest));
                    }
                    Err(err) => {
                        let _ = first_tx.send(Err(err));
                    }
                }
            });

            match first_rx.recv_timeout(timeout) {
                Ok(Ok(Some(mut bytes))) => {
                    if let Ok(rest) = rest_rx.recv() {
                        bytes.extend_from_slice(&rest?);
                    }
                    let text = String::from_utf8_lossy(&bytes);
                    let trimmed = text.trim().to_string();
                    Ok((!trimmed.is_empty()).then_some(trimmed))
                }
                Ok(Ok(None)) => Ok(None),
                Ok(Err(err)) => Err(err.into()),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Ok(None),
            }
        }
    }
}

/// Combine an optional `-p/--print` prompt with piped stdin (when stdin is not a TTY).
///
/// When an explicit `-p <PROMPT>` is already supplied and stdin is an idle open
/// pipe (e.g., over `ssh`, `cron`, or CI harnesses that keep fd 0 open without
/// writing), a short first-byte readiness window prevents hanging indefinitely
/// while still reading full piped streams (`git diff | octoscode -p "review"`).
pub fn resolve_headless_prompt(explicit: Option<&str>) -> Result<String> {
    let explicit_clean = explicit.map(str::trim).filter(|s| !s.is_empty());
    let piped = if !std::io::stdin().is_terminal() {
        let timeout = explicit_clean.map(|_| Duration::from_millis(50));
        read_piped_with_readiness(std::io::stdin(), timeout)?
    } else {
        None
    };

    match (explicit_clean, piped) {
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
    let cwd_owned = cli
        .cwd
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned())
        .or_else(|| {
            std::env::current_dir()
                .ok()
                .map(|p| p.to_string_lossy().into_owned())
        });
    let opts = HeadlessOptions {
        prompt: &prompt,
        format: cli.output_format,
        requested_model: cli.model.as_deref(),
        requested_provider: cli.provider.as_deref(),
        explicit_session: cli.session.as_deref(),
        bootstrap_opened_explicit: cli.mode == Mode::Protocol && cli.session.is_some(),
        continue_last: cli.continue_last,
        fork_session: cli.fork_session,
        profile_id: cli.profile_id.as_deref(),
        cwd: cwd_owned.as_deref(),
        timeout: Duration::from_secs(600),
    };
    run_with_backend_options(backend.as_mut(), &opts, &mut stdout)
}

fn open_session_command(
    session_id: SessionKey,
    profile_id: Option<&str>,
    cwd: Option<&str>,
) -> AppUiCommand {
    AppUiCommand::OpenSession(SessionOpenParams {
        client_commands: None,
        session_id,
        topic: None,
        profile_id: profile_id.map(str::to_owned),
        cwd: cwd.map(str::to_owned),
        sandbox: None,
        after: None,
        session_ref: None,
        work_mode: None,
    })
}

fn start_turn_command(session_id: SessionKey, turn_id: TurnId, prompt: &str) -> AppUiCommand {
    AppUiCommand::SubmitPrompt(TurnStartParams {
        origin: None,
        tool_context: None,
        session_id,
        turn_id,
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

#[derive(Debug, Clone, PartialEq, Eq)]
enum HeadlessPhase {
    WaitSessionList,
    WaitSessionOpen { target: SessionKey },
    WaitFork,
    WaitForkOpen { target: SessionKey },
    WaitModelSelect,
    RunningTurn,
}

/// Convenience wrapper for simple tests driving a prompt without extra session flags.
pub fn run_with_backend<W: Write>(
    backend: &mut dyn AppUiBackend,
    prompt: &str,
    format: OutputFormat,
    requested_model: Option<&str>,
    timeout: Duration,
    out: &mut W,
) -> Result<i32> {
    let opts = HeadlessOptions {
        prompt,
        format,
        requested_model,
        requested_provider: None,
        explicit_session: None,
        bootstrap_opened_explicit: false,
        continue_last: false,
        fork_session: false,
        profile_id: None,
        cwd: None,
        timeout,
    };
    run_with_backend_options(backend, &opts, out)
}

/// Full testable headless runner supporting session open/continue/fork,
/// backend-confirmed model/provider selection, EnvelopeV2, and strict turn attribution.
pub fn run_with_backend_options<W: Write>(
    backend: &mut dyn AppUiBackend,
    opts: &HeadlessOptions<'_>,
    out: &mut W,
) -> Result<i32> {
    if opts.requested_provider.is_some() && opts.requested_model.is_none() {
        return Err(eyre!(
            "--provider requires --model so the backend can select a concrete model route"
        ));
    }

    let started = Instant::now();
    let snapshot = backend.bootstrap()?;

    let mut session_id: Option<SessionKey> = None;
    let mut active_model: Option<String> = None;
    let mut output = String::new();
    let mut final_error: Option<String> = None;
    let mut completed = false;
    let mut filter: Option<TurnStreamFilter> = None;

    let advance_after_session_ready = |backend: &mut dyn AppUiBackend,
                                       sid: &SessionKey,
                                       fork_pending: &mut bool,
                                       model_pending: &mut bool,
                                       filter: &mut Option<TurnStreamFilter>,
                                       out: &mut W|
     -> Result<HeadlessPhase> {
        if *fork_pending {
            *fork_pending = false;
            let short = TurnId::new().0.to_string();
            backend.send(AppUiCommand::SessionFork(SessionForkParams {
                session_id: sid.clone(),
                new_chat_id: format!("fork-{}", &short[..8.min(short.len())]),
                copy_messages: None,
            }))?;
            return Ok(HeadlessPhase::WaitFork);
        }
        if *model_pending {
            *model_pending = false;
            if let Some(model) = opts.requested_model {
                backend.send(AppUiCommand::SelectModel(ModelSelectParams {
                    session_id: sid.clone(),
                    model: model.to_string(),
                    provider: opts.requested_provider.map(str::to_owned),
                    route: None,
                }))?;
                return Ok(HeadlessPhase::WaitModelSelect);
            }
        }
        if opts.format == OutputFormat::Ndjson {
            let line = serde_json::json!({
                "type": "session",
                "session_id": sid.to_string(),
            });
            writeln!(out, "{line}")?;
            out.flush()?;
        }
        let turn_id = TurnId::new();
        *filter = Some(TurnStreamFilter::new(sid.clone(), &turn_id));
        backend.send(start_turn_command(sid.clone(), turn_id, opts.prompt))?;
        Ok(HeadlessPhase::RunningTurn)
    };

    let mut fork_pending = opts.fork_session;
    let mut model_pending = opts.requested_model.is_some();

    let mut phase = if opts.continue_last && opts.explicit_session.is_none() {
        backend.send(AppUiCommand::ListSessions(SessionListParams {
            cwd: opts.cwd.map(str::to_owned),
            profile_id: opts.profile_id.map(str::to_owned),
            workspace_id: None,
            cursor: None,
            limit: None,
            work_mode: None,
        }))?;
        HeadlessPhase::WaitSessionList
    } else if let Some(explicit) = opts.explicit_session {
        let target = SessionKey(explicit.to_string());
        if snapshot.sessions.iter().any(|s| s.id == target) {
            session_id = Some(target.clone());
            advance_after_session_ready(
                backend,
                &target,
                &mut fork_pending,
                &mut model_pending,
                &mut filter,
                out,
            )?
        } else {
            if !opts.bootstrap_opened_explicit {
                backend.send(open_session_command(
                    target.clone(),
                    opts.profile_id,
                    opts.cwd,
                ))?;
            }
            HeadlessPhase::WaitSessionOpen { target }
        }
    } else if let Some(first) = snapshot.sessions.first() {
        let sid = first.id.clone();
        session_id = Some(sid.clone());
        advance_after_session_ready(
            backend,
            &sid,
            &mut fork_pending,
            &mut model_pending,
            &mut filter,
            out,
        )?
    } else {
        let fresh = SessionKey::new("local", &format!("headless-{}", TurnId::new().0));
        backend.send(open_session_command(
            fresh.clone(),
            opts.profile_id,
            opts.cwd,
        ))?;
        HeadlessPhase::WaitSessionOpen { target: fresh }
    };

    let mut interrupt: Option<TurnInterruptParams> = None;
    let mut timeout = opts.timeout;
    while started.elapsed() < timeout && !completed {
        let mut saw_any = false;
        let mut pending = Vec::new();
        while let Some(client_event) = backend.next_event()? {
            saw_any = true;

            if let Some(opened) = extract_session_opened(&client_event) {
                let opened_id = opened.session_id.clone();
                match &phase {
                    HeadlessPhase::WaitSessionOpen { target }
                        if opened_id == *target || opts.explicit_session.is_none() =>
                    {
                        session_id = Some(opened_id.clone());
                        phase = advance_after_session_ready(
                            backend,
                            &opened_id,
                            &mut fork_pending,
                            &mut model_pending,
                            &mut filter,
                            out,
                        )?;
                        continue;
                    }
                    HeadlessPhase::WaitForkOpen { target } if opened_id == *target => {
                        session_id = Some(opened_id.clone());
                        phase = advance_after_session_ready(
                            backend,
                            &opened_id,
                            &mut fork_pending,
                            &mut model_pending,
                            &mut filter,
                            out,
                        )?;
                        continue;
                    }
                    _ => {}
                }
            }

            match client_event {
                ClientEvent::RpcError(err) => {
                    final_error = Some(err.message);
                    completed = true;
                }
                ClientEvent::SessionList(list) if phase == HeadlessPhase::WaitSessionList => {
                    let mut rows = serde_json::from_value::<Vec<ResumeSessionRow>>(list.sessions)
                        .unwrap_or_default();
                    rows.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
                    let target = rows
                        .into_iter()
                        .next()
                        .map(|r| SessionKey(r.id))
                        .unwrap_or_else(|| {
                            SessionKey::new("local", &format!("headless-{}", TurnId::new().0))
                        });
                    backend.send(open_session_command(
                        target.clone(),
                        opts.profile_id,
                        opts.cwd,
                    ))?;
                    phase = HeadlessPhase::WaitSessionOpen { target };
                }
                ClientEvent::SessionFork(forked) if phase == HeadlessPhase::WaitFork => {
                    let target = forked.new_session_id;
                    backend.send(open_session_command(
                        target.clone(),
                        opts.profile_id,
                        opts.cwd,
                    ))?;
                    phase = HeadlessPhase::WaitForkOpen { target };
                }
                ClientEvent::ModelSelect(ev) if phase == HeadlessPhase::WaitModelSelect => {
                    if !ev.result.applied || ev.result.runtime_error.is_some() {
                        let reason = ev
                            .result
                            .runtime_error
                            .unwrap_or_else(|| "backend rejected model selection".into());
                        final_error = Some(format!(
                            "failed to select model `{}`: {reason}",
                            ev.result.selected.model
                        ));
                        completed = true;
                    } else {
                        active_model = Some(ev.result.selected.model);
                        if let Some(sid) = session_id.clone() {
                            phase = advance_after_session_ready(
                                backend,
                                &sid,
                                &mut fork_pending,
                                &mut model_pending,
                                &mut filter,
                                out,
                            )?;
                        }
                    }
                }
                ClientEvent::Autonomy(AutonomyClientEvent {
                    result: AutonomyResult::TurnInterruptAck(ack),
                }) if interrupt.as_ref().is_some_and(|target| {
                    target.session_id == ack.session_id && target.turn_id == ack.turn_id
                }) =>
                {
                    completed = true;
                }
                ClientEvent::App(event) => match *event {
                    AppUiEvent::Error(err) => {
                        final_error = Some(err.message);
                        completed = true;
                    }
                    AppUiEvent::Protocol(notif) if phase == HeadlessPhase::RunningTurn => {
                        let Some(active_filter) = filter.as_mut() else {
                            continue;
                        };
                        if interrupt.is_none() {
                            if let Some(request) = active_filter.pending_interaction(&notif) {
                                pending.push(request);
                            } else {
                                pending.retain(|(_, request)| !request.resolved_by(&notif));
                            }
                        }
                        if let Some((lane, stream_ev)) = extract_turn_stream_event(&notif)
                            && active_filter.accept(lane, &stream_ev)
                        {
                            match stream_ev {
                                TurnStreamEvent::TextDelta { text, .. }
                                | TurnStreamEvent::AssistantPersisted { text, .. } => {
                                    if !text.is_empty() {
                                        output.push_str(&text);
                                        match opts.format {
                                            OutputFormat::Text => {
                                                write!(out, "{text}")?;
                                                out.flush()?;
                                            }
                                            OutputFormat::Ndjson => {
                                                let line = serde_json::json!({
                                                    "type": "delta",
                                                    "text": text,
                                                });
                                                writeln!(out, "{line}")?;
                                                out.flush()?;
                                            }
                                            OutputFormat::Json => {}
                                        }
                                    }
                                }
                                TurnStreamEvent::ToolStarted { name, .. }
                                    if opts.format == OutputFormat::Ndjson =>
                                {
                                    let line = serde_json::json!({
                                        "type": "tool_start",
                                        "name": name,
                                    });
                                    writeln!(out, "{line}")?;
                                    out.flush()?;
                                }
                                TurnStreamEvent::ToolCompleted { name, ok, .. }
                                    if opts.format == OutputFormat::Ndjson =>
                                {
                                    let line = serde_json::json!({
                                        "type": "tool_finish",
                                        "name": name,
                                        "ok": ok,
                                    });
                                    writeln!(out, "{line}")?;
                                    out.flush()?;
                                }
                                TurnStreamEvent::Completed { .. } => {
                                    completed = true;
                                }
                                TurnStreamEvent::Failed { message, .. } => {
                                    final_error.get_or_insert(message);
                                    completed = true;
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
            if completed {
                break;
            }
        }
        if completed {
            break;
        }
        // Drain any queued decisions and terminal events before interrupting a parked turn.
        if let Some((target, interaction)) = pending.pop() {
            let reason = match interaction {
                Interaction::Approval(_) => "tool approval",
                Interaction::Question(_) => "user input",
            };
            // Wait for an acknowledgement or terminal event before dropping the transport.
            backend.send(AppUiCommand::InterruptTurn(target.clone()))?;
            interrupt = Some(target);
            timeout = timeout.min(started.elapsed() + Duration::from_secs(3));
            final_error = Some(format!(
                "This turn needs {reason}. Run octoscode interactively without --print."
            ));
        }
        if !saw_any {
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    if !completed {
        if let Some(reason) = &mut final_error {
            reason.push_str(" The server did not confirm cancellation.");
        } else {
            final_error = Some(format!(
                "headless turn timed out after {}s",
                opts.timeout.as_secs()
            ));
        }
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

    match opts.format {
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
    use crate::client_event::{ContextLifecycleClientEvent, ModelSelectClientEvent};
    use crate::model::ModelStatus;
    use crate::transport::MockAppUiBackend;
    use octos_ui_protocol::app_ui::AppUiSnapshot;
    use octos_ui_protocol::ui_protocol::{
        EnvelopeV2, EnvelopeV2Notification, MessageDeltaEvent, SessionForkResult,
        SessionListResult, SessionOpened, TurnCompletedEvent,
    };
    use std::collections::VecDeque;

    struct ScriptedProtocolBackend {
        queue: VecDeque<ClientEvent>,
        sent_methods: Vec<&'static str>,
        emit_v2: bool,
        inject_foreign_noise: bool,
        reject_model_select: bool,
    }

    impl ScriptedProtocolBackend {
        fn new(emit_v2: bool, inject_foreign_noise: bool) -> Self {
            Self {
                queue: VecDeque::new(),
                sent_methods: Vec::new(),
                emit_v2,
                inject_foreign_noise,
                reject_model_select: false,
            }
        }
    }

    fn make_session_opened(session_id: SessionKey) -> SessionOpened {
        serde_json::from_value(serde_json::json!({
            "session_id": session_id,
        }))
        .expect("valid test SessionOpened")
    }

    impl AppUiBackend for ScriptedProtocolBackend {
        fn bootstrap(&mut self) -> Result<AppUiSnapshot> {
            // Simulate ProtocolAppUiBackend default launch: empty sessions list!
            Ok(AppUiSnapshot {
                sessions: Vec::new(),
                selected_session: 0,
                status: "connected".into(),
                target: Some("ws://127.0.0.1:9999/ui".into()),
                readonly: false,
            })
        }

        fn send(&mut self, command: AppUiCommand) -> Result<()> {
            self.sent_methods.push(command.method());
            match command {
                AppUiCommand::ListSessions(params) => {
                    assert!(
                        params.limit.is_none()
                            && params.cursor.is_none()
                            && params.workspace_id.is_none(),
                        "session/list must not send limit/cursor/workspace_id without negotiating workspace.session_refs.v1"
                    );
                    self.queue
                        .push_back(ClientEvent::SessionList(SessionListResult {
                            profile_id: None,
                            workspace_root: None,
                            sessions: serde_json::json!([
                                {
                                    "id": "local:older",
                                    "message_count": 2,
                                    "updated_at": "2026-01-01T00:00:00Z"
                                },
                                {
                                    "id": "local:newest",
                                    "message_count": 9,
                                    "updated_at": "2026-08-01T12:00:00Z"
                                }
                            ]),
                            next_cursor: None,
                            scope: None,
                            fork_origins_complete: false,
                            work_mode: None,
                        }));
                }
                AppUiCommand::OpenSession(params) => {
                    // Wrap inside ContextLifecycle just like real ProtocolAppUiBackend does when context_state is present.
                    let opened = make_session_opened(params.session_id.clone());
                    self.queue.push_back(ClientEvent::ContextLifecycle(
                        ContextLifecycleClientEvent {
                            event: Box::new(AppUiEvent::Protocol(UiNotification::SessionOpened(
                                opened,
                            ))),
                            session_id: params.session_id,
                            diagnostics: None,
                            semantic_cache_advertised: Some(true),
                        },
                    ));
                }
                AppUiCommand::SessionFork(params) => {
                    let forked_id = SessionKey::new("local", &params.new_chat_id);
                    self.queue
                        .push_back(ClientEvent::SessionFork(SessionForkResult {
                            new_session_id: forked_id,
                            parent_session_id: params.session_id,
                            copied_messages: 4,
                        }));
                }
                AppUiCommand::SelectModel(params) => {
                    self.queue
                        .push_back(ClientEvent::ModelSelect(ModelSelectClientEvent {
                            message: "ok".into(),
                            result: crate::model::ModelSelectResult {
                                session_id: params.session_id.clone(),
                                selected: ModelStatus {
                                    model: format!("confirmed:{}", params.model),
                                    provider: params.provider.unwrap_or_else(|| "oasp".into()),
                                    title: None,
                                    family: None,
                                    route: None,
                                    selected: true,
                                    available: Some(true),
                                    queue_mode: None,
                                    qoe_policy: None,
                                },
                                applied: !self.reject_model_select,
                                restart_required: false,
                                runtime_disposition: None,
                                runtime_error: self
                                    .reject_model_select
                                    .then(|| "model unavailable".into()),
                                runtime_policy_stamp: None,
                            },
                            initiating_session: Some(params.session_id),
                        }));
                }
                AppUiCommand::SubmitPrompt(params) => {
                    if self.inject_foreign_noise {
                        // Other session's reply + completion MUST be ignored
                        let other_sid = SessionKey::new("local", "unrelated-peer");
                        let other_tid = TurnId::new();
                        self.queue.push_back(
                            AppUiEvent::Protocol(UiNotification::MessageDelta(MessageDeltaEvent {
                                session_id: other_sid.clone(),
                                topic: None,
                                turn_id: other_tid.clone(),
                                text: "FOREIGN_NOISE".into(),
                            }))
                            .into(),
                        );
                        self.queue.push_back(
                            AppUiEvent::Protocol(UiNotification::TurnCompleted(
                                TurnCompletedEvent {
                                    session_id: other_sid,
                                    topic: None,
                                    turn_id: other_tid,
                                    cursor: None,
                                    tokens_in: None,
                                    tokens_out: None,
                                    session_result: None,
                                    token_usage: None,
                                },
                            ))
                            .into(),
                        );
                        // Stale turn on OUR session MUST also be ignored
                        let stale_tid = TurnId::new();
                        self.queue.push_back(
                            AppUiEvent::Protocol(UiNotification::MessageDelta(MessageDeltaEvent {
                                session_id: params.session_id.clone(),
                                topic: None,
                                turn_id: stale_tid.clone(),
                                text: "STALE_TURN".into(),
                            }))
                            .into(),
                        );
                        self.queue.push_back(
                            AppUiEvent::Protocol(UiNotification::TurnCompleted(
                                TurnCompletedEvent {
                                    session_id: params.session_id.clone(),
                                    topic: None,
                                    turn_id: stale_tid,
                                    cursor: None,
                                    tokens_in: None,
                                    tokens_out: None,
                                    session_result: None,
                                    token_usage: None,
                                },
                            ))
                            .into(),
                        );
                    }

                    if self.emit_v2 {
                        self.queue.push_back(
                            AppUiEvent::Protocol(UiNotification::EnvelopeV2(
                                EnvelopeV2Notification {
                                    session_id: params.session_id.clone(),
                                    topic: None,
                                    envelope: EnvelopeV2 {
                                        thread_id: "t1".into(),
                                        seq: 1,
                                        cursor: None,
                                        turn_id: params.turn_id.0.to_string(),
                                        client_message_id: None,
                                        payload: PayloadV2::AssistantDelta {
                                            text: "v2-answer".into(),
                                            assistant_segment_id: "seg-1".into(),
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
                                        thread_id: "t1".into(),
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
                    } else {
                        self.queue.push_back(
                            AppUiEvent::Protocol(UiNotification::MessageDelta(MessageDeltaEvent {
                                session_id: params.session_id.clone(),
                                topic: None,
                                turn_id: params.turn_id.clone(),
                                text: "legacy-answer".into(),
                            }))
                            .into(),
                        );
                        self.queue.push_back(
                            AppUiEvent::Protocol(UiNotification::TurnCompleted(
                                TurnCompletedEvent {
                                    session_id: params.session_id,
                                    topic: None,
                                    turn_id: params.turn_id,
                                    cursor: None,
                                    tokens_in: None,
                                    tokens_out: None,
                                    session_result: None,
                                    token_usage: None,
                                },
                            ))
                            .into(),
                        );
                    }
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

    #[test]
    fn headless_interrupts_only_its_own_pending_interaction() {
        use octos_ui_protocol::ui_protocol::{ApprovalRequestedEvent, UserQuestionRequestedEvent};

        let sid = SessionKey::new("local", "review");
        let tid = TurnId::new();
        let mut filter = TurnStreamFilter::new(sid.clone(), &tid);
        let approval = |session, turn| {
            UiNotification::ApprovalRequested(ApprovalRequestedEvent::generic(
                session,
                ApprovalId::new(),
                turn,
                "exec_command",
                "Run",
                "pwd",
            ))
        };
        assert!(
            filter
                .pending_interaction(&approval(SessionKey::new("local", "other"), tid.clone()))
                .is_none()
        );
        let stale = TurnId::new();
        let start = |id: &TurnId| TurnStreamEvent::TurnStarted {
            session_id: sid.clone(),
            topic: None,
            turn_id: id.0.to_string(),
        };
        assert!(filter.accept(StreamLane::Legacy, &start(&tid)));
        assert!(!filter.accept(StreamLane::Legacy, &start(&stale)));
        assert!(
            filter
                .pending_interaction(&approval(sid.clone(), stale))
                .is_none()
        );
        let (target, reason) = filter
            .pending_interaction(&approval(sid.clone(), tid.clone()))
            .unwrap();
        assert_eq!(target.session_id, sid);
        assert_eq!(target.turn_id, tid);
        let Interaction::Approval(id) = reason else {
            panic!("expected a tool approval");
        };
        let resolved = UiNotification::ApprovalCancelled(
            octos_ui_protocol::ui_protocol::ApprovalCancelledEvent::turn_interrupted(
                sid.clone(),
                id.clone(),
                tid.clone(),
            ),
        );
        assert!(Interaction::Approval(id).resolved_by(&resolved));
        assert!(!Interaction::Approval(ApprovalId::new()).resolved_by(&resolved));

        let mut question = UserQuestionRequestedEvent::new(
            sid.clone(),
            QuestionId::new(),
            tid.clone(),
            "Choose a chapter",
            "",
            vec![],
        );
        question.topic = Some("guide".into());
        let request = UiNotification::UserQuestionRequested(question);
        assert!(filter.pending_interaction(&request).is_none());
        let topic = SessionKey(format!("{sid}#guide"));
        let filter = TurnStreamFilter::new(topic.clone(), &tid);
        let (target, reason) = filter.pending_interaction(&request).unwrap();
        assert_eq!(target.session_id, topic);
        assert_eq!(target.turn_id, tid);
        assert!(matches!(reason, Interaction::Question(_)));
    }

    #[test]
    fn headless_opens_session_handles_envelope_v2_and_filters_foreign_and_stale_turns() {
        let mut backend = ScriptedProtocolBackend::new(true, true);
        let mut buf = Vec::new();
        let opts = HeadlessOptions {
            prompt: "check envelope v2",
            format: OutputFormat::Json,
            requested_model: Some("deepseek-v3"),
            requested_provider: Some("oasp"),
            explicit_session: None,
            bootstrap_opened_explicit: false,
            continue_last: false,
            fork_session: false,
            profile_id: None,
            cwd: Some("/tmp"),
            timeout: Duration::from_secs(5),
        };
        let code = run_with_backend_options(&mut backend, &opts, &mut buf).unwrap();
        assert_eq!(code, 0);
        assert!(backend.sent_methods.contains(&"session/open"));
        assert!(
            backend
                .sent_methods
                .contains(&crate::model::APPUI_METHOD_MODEL_SELECT)
        );
        assert!(backend.sent_methods.contains(&"turn/start"));
        let parsed: serde_json::Value = serde_json::from_slice(&buf).unwrap();
        assert_eq!(parsed["output"], "v2-answer");
        assert_eq!(parsed["model"], "confirmed:deepseek-v3");
    }

    #[test]
    fn headless_supports_continue_fork_and_fails_on_rejected_model_select() {
        let mut backend = ScriptedProtocolBackend::new(false, false);
        let mut buf = Vec::new();
        let opts = HeadlessOptions {
            prompt: "continue and fork",
            format: OutputFormat::Json,
            requested_model: None,
            requested_provider: None,
            explicit_session: None,
            bootstrap_opened_explicit: false,
            continue_last: true,
            fork_session: true,
            profile_id: None,
            cwd: None,
            timeout: Duration::from_secs(5),
        };
        let code = run_with_backend_options(&mut backend, &opts, &mut buf).unwrap();
        assert_eq!(code, 0);
        assert_eq!(
            backend.sent_methods,
            vec![
                "session/list",
                "session/open",
                "session/fork",
                "session/open",
                "turn/start"
            ]
        );
        let parsed: serde_json::Value = serde_json::from_slice(&buf).unwrap();
        assert!(
            parsed["session_id"]
                .as_str()
                .is_some_and(|s| s.starts_with("local:fork-")),
            "expected forked session id, got {:?}",
            parsed["session_id"]
        );

        let mut bad_backend = ScriptedProtocolBackend::new(false, false);
        bad_backend.reject_model_select = true;
        let mut err_buf = Vec::new();
        let bad_opts = HeadlessOptions {
            prompt: "should fail on model select",
            format: OutputFormat::Json,
            requested_model: Some("missing-model"),
            requested_provider: None,
            explicit_session: None,
            bootstrap_opened_explicit: false,
            continue_last: false,
            fork_session: false,
            profile_id: None,
            cwd: None,
            timeout: Duration::from_secs(5),
        };
        let bad_code = run_with_backend_options(&mut bad_backend, &bad_opts, &mut err_buf).unwrap();
        assert_eq!(bad_code, 1);
        let err_parsed: serde_json::Value = serde_json::from_slice(&err_buf).unwrap();
        assert_eq!(err_parsed["status"], "error");
        assert!(err_parsed["model"].is_null());
    }
    #[test]
    fn read_piped_with_readiness_reads_active_pipe_and_does_not_hang_on_idle_pipe() {
        let active = read_piped_with_readiness(
            std::io::Cursor::new(b"diff --git a/x b/x\n".to_vec()),
            Some(Duration::from_millis(100)),
        )
        .unwrap();
        assert_eq!(active.as_deref(), Some("diff --git a/x b/x"));

        struct BlockingReader;
        impl Read for BlockingReader {
            fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
                std::thread::sleep(Duration::from_secs(5));
                Ok(0)
            }
        }
        let idle =
            read_piped_with_readiness(BlockingReader, Some(Duration::from_millis(25))).unwrap();
        assert_eq!(
            idle, None,
            "idle open pipe must time out cleanly without hanging"
        );
    }
}

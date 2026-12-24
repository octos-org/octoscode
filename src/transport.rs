#![cfg_attr(not(any(test, feature = "mock-backend")), allow(unused_imports))]

use std::collections::{HashMap, VecDeque};

use chrono::Utc;
use eyre::{Result, WrapErr, eyre};
use futures::{SinkExt, StreamExt};
use octos_core::{Message, SessionKey, TaskId};
use octos_ui_protocol::app_ui::{
    AppUiError, AppUiEvent, AppUiSession, AppUiSnapshot, AppUiStatus, AppUiTask,
};
use octos_ui_protocol::ui_protocol::{
    ApprovalCommandDetails, ApprovalDiffDetails, ApprovalFilesystemDetails, ApprovalNetworkDetails,
    ApprovalRequestedEvent, ApprovalSandboxDetails, ApprovalSandboxEscalationDetails,
    ApprovalSandboxEscalationEndpoint, ApprovalScopesListResult, ApprovalTypedDetails,
    CronListResult, HydratedMessage, MessageDeltaEvent, OutputCursor, PermissionProfileListResult,
    PermissionProfileSelection, PermissionProfileSetResult, PreviewId, ProfileDeleteResult,
    ProfileListResult, ProfileSetDefaultResult, ProgressUpdatedEvent, SessionForkResult,
    SessionHydrateResult, SessionListResult, SessionOpenParams, SessionOpenResult, SessionOpened,
    SessionRollbackResult, TaskArtifactReadResult, TaskOutputDeltaEvent, TaskOutputReadResult,
    TaskRuntimeState, TaskUpdatedEvent, ThreadGraphGetResult, ToolCompletedEvent,
    ToolProgressEvent, ToolStartedEvent, TurnCompletedEvent, TurnId, TurnInterruptResult,
    TurnStartedEvent, TurnStateGetResult, UiCursor, UiMonitorRecord, UiNotification,
    UiPaneSnapshot, UiProtocolCapabilities, WarningEvent, approval_kinds, methods, rpc_error_codes,
};
use octos_ui_protocol::ui_protocol::{
    JSON_RPC_VERSION, MAX_TEXT_FRAME_BYTES, RpcRequest, UI_PROTOCOL_FEATURE_APPROVAL_TYPED_V1,
    UI_PROTOCOL_FEATURE_AUXILIARY_REST_TO_WS_V1, UI_PROTOCOL_FEATURE_CODING_AGENT_CONTROL_V1,
    UI_PROTOCOL_FEATURE_CODING_AUTONOMY_V1, UI_PROTOCOL_FEATURE_CODING_GOAL_RUNTIME_V1,
    UI_PROTOCOL_FEATURE_CODING_LOOP_RUNTIME_V1, UI_PROTOCOL_FEATURE_CONTEXT_LIFECYCLE_V1,
    UI_PROTOCOL_FEATURE_HARNESS_TASK_CONTROL_V1, UI_PROTOCOL_FEATURE_PANE_SNAPSHOTS_V1,
    UI_PROTOCOL_FEATURE_PLAN_TODOS_V1, UI_PROTOCOL_FEATURE_PROJECTION_ENVELOPE_V2,
    UI_PROTOCOL_FEATURE_SESSION_HYDRATE_V1, UI_PROTOCOL_FEATURE_SESSION_WORKSPACE_CWD_V1,
    UI_PROTOCOL_FEATURE_USER_QUESTION_V1,
};
use serde_json::Value;
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::{
    io::{AsyncWriteExt, BufReader},
    process::Command,
    runtime::Runtime,
    sync::mpsc,
};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{
        Message as WsMessage, client::IntoClientRequest, handshake::client::Request as WsRequest,
    },
};

use crate::{
    cli::{Cli, Mode},
    client_event::{
        AuthLogoutClientEvent, AuthMeClientEvent, AuthSendCodeClientEvent, AuthStatusClientEvent,
        AuthVerifyClientEvent, AutonomyClientEvent, AutonomyResult, CapabilitiesClientEvent,
        ClientEvent, ContextLifecycleClientEvent, LocalShellResultEvent, McpConfigListClientEvent,
        McpConfigMutationClientEvent, McpStatusClientEvent, ModelListClientEvent,
        ModelSelectClientEvent, PermissionProfileClientEvent, ProfileLlmCatalogClientEvent,
        ProfileLlmListClientEvent, ProfileLlmMutationClientEvent, ProfileLlmMutationKind,
        ProfileLocalCreateClientEvent, ProfileSkillsListClientEvent,
        ProfileSkillsMutationClientEvent, ProfileSkillsRegistrySearchClientEvent,
        SessionBtwClientEvent, SessionHydrateContextClientEvent, SessionStatusClientEvent,
        SubProvidersListClientEvent, SubProvidersMutationClientEvent, ToolConfigListClientEvent,
        ToolConfigMutationClientEvent, ToolStatusClientEvent,
    },
    model::{
        AppUiAuthToken, AppUiCommand, AuthLogoutResult, AuthMeResult, AuthSendCodeResult,
        AuthStatusResult, AuthVerifyResult, ConfigCapabilitiesListParams,
        ConfigCapabilitiesListResult, ContextCacheDiagnostics, DiffPreview, DiffPreviewFile,
        DiffPreviewGetResult, DiffPreviewHunk, DiffPreviewLine, McpConfigEntry,
        McpConfigListResult, McpConfigMutationResult, McpStatus, McpStatusListResult,
        McpStatusSummary, ModelListResult, ModelSelectResult, ModelStatus, ProfileLlmCatalogResult,
        ProfileLlmListParams, ProfileLlmListResult, ProfileLlmMutationResult,
        ProfileLocalCreateResult, ProfileSkillEntry, ProfileSkillRegistryPackage,
        ProfileSkillsListResult, ProfileSkillsMutationResult, ProfileSkillsRegistrySearchResult,
        ReviewStartResult, RuntimeHealthStatus, RuntimePolicyMcpServer, RuntimePolicyStamp,
        SessionStatusReadResult, SubProvidersListResult, SubProvidersMutationResult,
        ToolConfigEntry, ToolConfigListResult, ToolConfigMutationResult, ToolPolicyDenial,
        ToolStatus, ToolStatusListResult, ToolStatusSummary, auth_me_email, auth_me_profile_id,
    },
};

// Octos UI can emit large terminal bursts (`message/persisted`, tool summaries,
// replay/lifecycle frames) at turn completion. Keep the transport reader well
// ahead of rendering so stdio stdout does not back up into the backend writer.
const PROTOCOL_TRANSPORT_QUEUE_CAPACITY: usize = 4096;
const MAX_PENDING_REQUESTS: usize = 256;
const APPUI_METHOD_CLIENT_HELLO: &str = "client_hello";
/// A scoped open is a correctness barrier, not an unbounded wait. On timeout
/// queued commands are failed explicitly and the connection is recycled so a
/// later user action can retry the remembered scoped open safely.
const SESSION_OPEN_RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);
/// `client_hello` is a compatibility negotiation. A server that predates it
/// falls back to its stdio defaults after this bounded wait.
const CLIENT_HELLO_RESPONSE_TIMEOUT: Duration = Duration::from_secs(3);
/// `config/capabilities/list` detects whether the server speaks OUP v1 or OUP
/// v2 before follow-up bootstrap RPCs are serialized. A legacy/mock server that
/// never answers falls back to OUP v1 after this bounded wait.
const CAPABILITIES_RESPONSE_TIMEOUT: Duration = Duration::from_secs(3);
/// A freshly spawned stdio child serves nothing until its bootstrap finishes
/// (profile store, plugin verification, ledger recovery: ~10-15 s on a cold
/// instance dir). Until the child has produced its FIRST frame, the hello and
/// scoped-open barriers wait this long instead of their steady-state
/// deadlines; a child that exits early still fails fast through the reader.
/// Once any frame arrives the barrier clocks restart with the normal
/// deadlines, so a wedged server is still bounded.
const STDIO_CHILD_STARTUP_GRACE: Duration = Duration::from_secs(90);

// ---------------------------------------------------------------------------
// Pre-send error message contract (blackboard #28a)
//
// The transport SYNTHESIZES a small set of error messages for failures that
// happen before a request reaches the wire (pending-cap refusal, oversized
// frame, send failure, response-result decode failure). The store MATCHES
// those exact shapes to attribute the error back to the command that was
// lost (OUTER_LOOP_REVIEW #12/#20, #22b-r1). Historically both sides wrote
// the wording as independent string literals, so a wording drift on one side
// silently broke the other (same pathogen as the original #578 bug).
//
// This block is the SINGLE definition point: every producer below calls the
// `*_message` constructors, and every matcher in store.rs calls the
// `message_is_*` discriminators. The shared fragment constants below are the
// only place the literal wording exists.
const PRE_SEND_PENDING_CAP_PREFIX: &str = "UI protocol has ";
const PRE_SEND_PENDING_CAP_INFIX: &str = " pending request(s); refusing to enqueue ";
const PRE_SEND_PENDING_CAP_SUFFIX: &str = " request";
const FRAME_TOO_LARGE_PREFIX: &str = "encoded ";
const FRAME_TOO_LARGE_INFIX: &str = " request ";
const FRAME_TOO_LARGE_INFIX_BYTES: &str = " is ";
const FRAME_TOO_LARGE_SUFFIX_BYTES: &str = " bytes; max is ";
const TRANSPORT_SEND_PREFIX: &str = "failed to send ";
const TRANSPORT_SEND_INFIX: &str = " request ";
const INVALID_RESULT_PREFIX: &str = "failed to decode UI protocol result for ";
const INVALID_RESULT_INFIX: &str = ": ";

/// Pending-cap pre-send refusal (`too_many_pending_requests`): the message
/// names the rejected method in a fixed trailer so the store can attribute
/// the refusal back to the command that lost its queue slot.
pub(crate) fn pre_send_pending_cap_message(method: &str, pending_count: usize) -> String {
    format!(
        "{PRE_SEND_PENDING_CAP_PREFIX}{pending_count}{PRE_SEND_PENDING_CAP_INFIX}{method}{PRE_SEND_PENDING_CAP_SUFFIX}"
    )
}

/// Oversized-frame pre-send rejection (`frame_too_large`).
pub(crate) fn frame_too_large_message(method: &str, request_id: &str, bytes: usize) -> String {
    format!(
        "{FRAME_TOO_LARGE_PREFIX}{method}{FRAME_TOO_LARGE_INFIX}{request_id}{FRAME_TOO_LARGE_INFIX_BYTES}{bytes}{FRAME_TOO_LARGE_SUFFIX_BYTES}{MAX_TEXT_FRAME_BYTES}"
    )
}

/// Transport send failure (`transport_send`).
pub(crate) fn transport_send_message(method: &str, request_id: &str, err: &eyre::Report) -> String {
    format!(
        "{TRANSPORT_SEND_PREFIX}{method}{TRANSPORT_SEND_INFIX}{request_id}{INVALID_RESULT_INFIX}{err:#}"
    )
}

/// Response-result decode failure (`invalid_result`).
pub(crate) fn invalid_result_message(method: &str, err: &serde_json::Error) -> String {
    format!("{INVALID_RESULT_PREFIX}{method}{INVALID_RESULT_INFIX}{err}")
}

/// Discriminator for [`pre_send_pending_cap_message`]: the pending count is
/// dynamic, so match the fixed trailer that names the method (a bare
/// `ends_with` on the trailer alone would also match a same-trailer message
/// without the cap prefix, so gate on the prefix too).
pub(crate) fn message_is_pending_cap_for_method(message: &str, method: &str) -> bool {
    message.starts_with(PRE_SEND_PENDING_CAP_PREFIX)
        && message.ends_with(&format!("{method}{PRE_SEND_PENDING_CAP_SUFFIX}"))
        && message.contains(PRE_SEND_PENDING_CAP_INFIX)
}

/// Discriminator for [`frame_too_large_message`]: request id and byte count
/// are dynamic, so match the fixed prefix that names the method.
pub(crate) fn message_is_frame_too_large_for_method(message: &str, method: &str) -> bool {
    message.starts_with(&format!(
        "{FRAME_TOO_LARGE_PREFIX}{method}{FRAME_TOO_LARGE_INFIX}"
    ))
}

/// Discriminator for [`transport_send_message`]: request id and error are
/// dynamic, so match the fixed prefix that names the method.
pub(crate) fn message_is_transport_send_for_method(message: &str, method: &str) -> bool {
    message.starts_with(&format!(
        "{TRANSPORT_SEND_PREFIX}{method}{TRANSPORT_SEND_INFIX}"
    ))
}

/// Discriminator for [`invalid_result_message`]: the decode error is
/// dynamic, so match the fixed prefix that names the method.
pub(crate) fn message_is_invalid_result_for_method(message: &str, method: &str) -> bool {
    message.starts_with(&format!(
        "{INVALID_RESULT_PREFIX}{method}{INVALID_RESULT_INFIX}"
    ))
}

#[derive(Debug, Clone, Default)]
pub struct AppUiLaunch {
    pub endpoint: Option<AppUiEndpoint>,
    pub base_url: Option<String>,
    pub session_id: Option<SessionKey>,
    pub profile_id: Option<String>,
    pub cwd: Option<String>,
    pub auth_token: Option<String>,
    pub readonly: bool,
    /// OUTER_LOOP_REVIEW #30: startup prompt (`--prompt`). The store
    /// auto-submits it as ONE turn/start after the session bootstrap +
    /// hydrate completes; the exactly-once marker lives in the store state
    /// (separate from the #27 bootstrap replay).
    pub prompt: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppUiEndpoint {
    SharedLocal {
        command: String,
        cwd: std::path::PathBuf,
        profile_id: Option<String>,
    },
    WebSocket {
        url: String,
        auth_token: Option<String>,
        profile_id: Option<String>,
    },
    Stdio {
        command: String,
    },
}

impl AppUiEndpoint {
    pub fn websocket(url: impl Into<String>, auth_token: Option<String>) -> Self {
        Self::WebSocket {
            url: url.into(),
            auth_token,
            profile_id: None,
        }
    }

    pub fn websocket_with_profile(
        url: impl Into<String>,
        auth_token: Option<String>,
        profile_id: Option<String>,
    ) -> Self {
        Self::WebSocket {
            url: url.into(),
            auth_token,
            profile_id,
        }
    }

    pub fn stdio(command: impl Into<String>) -> Self {
        Self::Stdio {
            command: command.into(),
        }
    }

    pub fn label(&self) -> &str {
        match self {
            Self::WebSocket { url, .. } => url,
            Self::Stdio { command } | Self::SharedLocal { command, .. } => command,
        }
    }
}

/// Preserve locally-known hydrate attribution even when no RPC was admitted
/// (size gates and commands waiting behind a scoped-open barrier).
/// Methods whose errors drive typed control-flow in the store reducer
/// (diff preview loading state, `/btw` aside card failure, `turn/steer`
/// prompt restaging, profile create/default/delete recovery). Emitting
/// `ClientEvent::RpcError` for these avoids fragile error-message substring
/// parsing in `store.rs`.
fn is_typed_attributed_error_method(method: &str) -> bool {
    matches!(
        method,
        "diff/workspace/get"
            | octos_ui_protocol::ui_protocol::methods::SESSION_BTW
            | crate::model::APPUI_METHOD_TURN_STEER
            | crate::model::APPUI_METHOD_PROFILE_LOCAL_CREATE
            | octos_ui_protocol::ui_protocol::methods::PROFILE_LIST
            | octos_ui_protocol::ui_protocol::methods::PROFILE_SET_DEFAULT
            | octos_ui_protocol::ui_protocol::methods::PROFILE_DELETE
    )
}

fn command_target_session(command: &AppUiCommand) -> Option<SessionKey> {
    match command {
        AppUiCommand::HydrateSession(params) => Some(params.session_id.clone()),
        AppUiCommand::SessionBtw(params) => Some(params.session_id.clone()),
        AppUiCommand::TurnSteer(params) => Some(params.session_id.clone()),
        AppUiCommand::GetWorkspaceDiff { session_id, .. } => Some(session_id.clone()),
        AppUiCommand::ProfileLlmSelect(params) => params.session_id.clone(),
        _ => None,
    }
}

fn command_error_event(command: &AppUiCommand, code: &str, message: String) -> ClientEvent {
    if let AppUiCommand::HydrateSession(params) = command {
        ClientEvent::HydrateError(crate::client_event::HydrateErrorClientEvent {
            session_id: params.session_id.clone(),
            code: code.to_owned(),
            message,
        })
    } else if is_typed_attributed_error_method(command.method()) {
        let request_id = match command {
            AppUiCommand::GetWorkspaceDiff { request_id, .. } => Some(request_id.clone()),
            _ => None,
        };
        ClientEvent::RpcError(crate::client_event::RpcErrorClientEvent {
            code: code.to_owned(),
            message,
            method: command.method().to_owned(),
            request_id,
            session_id: command_target_session(command),
        })
    } else {
        app_error(code, message).into()
    }
}

pub trait AppUiBackend {
    fn bootstrap(&mut self) -> Result<AppUiSnapshot>;
    fn send(&mut self, command: AppUiCommand) -> Result<()>;
    fn next_event(&mut self) -> Result<Option<ClientEvent>>;
}

pub fn build_backend(cli: &Cli) -> Box<dyn AppUiBackend> {
    let launch = launch_from_cli(cli);
    match cli.mode {
        #[cfg(any(test, feature = "mock-backend"))]
        Mode::Mock => Box::new(MockAppUiBackend::new(launch)),
        #[cfg(not(any(test, feature = "mock-backend")))]
        Mode::Mock => {
            eprintln!(
                "octoscode: --mode mock requires building with `--features mock-backend`; falling back to protocol mode"
            );
            Box::new(ProtocolAppUiBackend::new(launch))
        }
        Mode::Protocol => Box::new(ProtocolAppUiBackend::new(launch)),
    }
}

fn launch_from_cli(cli: &Cli) -> AppUiLaunch {
    let auth_token = auth_token_from_cli(cli);
    AppUiLaunch {
        endpoint: endpoint_from_cli(cli, auth_token.clone()),
        base_url: cli.base_url.clone(),
        session_id: cli.session.clone().map(SessionKey),
        profile_id: cli.profile_id.clone(),
        cwd: launch_cwd_from_cli(cli),
        auth_token,
        readonly: cli.readonly,
        prompt: cli.prompt.clone(),
    }
}

fn endpoint_from_cli(cli: &Cli, auth_token: Option<String>) -> Option<AppUiEndpoint> {
    if let Some(command) = &cli.stdio_command {
        if crate::profiles::command_tokens(command)
            .iter()
            .any(|w| w == "--shared")
        {
            return Some(AppUiEndpoint::SharedLocal {
                command: command.clone(),
                cwd: cli
                    .cwd
                    .clone()
                    .or_else(|| std::env::current_dir().ok())
                    .unwrap_or_default(),
                profile_id: cli.profile_id.clone(),
            });
        }
        return Some(AppUiEndpoint::stdio(command.clone()));
    }

    cli.base_url
        .clone()
        .map(|url| AppUiEndpoint::websocket_with_profile(url, auth_token, cli.profile_id.clone()))
}

fn launch_cwd_from_cli(cli: &Cli) -> Option<String> {
    cli.cwd
        .clone()
        .or_else(|| std::env::current_dir().ok())
        .map(|path| path.to_string_lossy().to_string())
}

fn auth_token_from_cli(cli: &Cli) -> Option<String> {
    cli.auth_token
        .clone()
        .and_then(clean_auth_token)
        .or_else(|| {
            std::env::var("OCTOS_AUTH_TOKEN")
                .ok()
                .and_then(clean_auth_token)
        })
}

fn clean_auth_token(token: String) -> Option<String> {
    let token = token.trim();
    (!token.is_empty()).then(|| token.to_owned())
}

/// Stable marker the `octos serve` backend prints to stderr when it refuses to
/// start because another serve already owns the data directory (redb is
/// single-writer-single-process). We spawn `octos serve --stdio` as a child; on
/// its exit we grep the captured stderr for this token to recognize the conflict
/// and STOP relaunching — instead of respawning it in a silent crash-loop. MUST
/// match the server verbatim (octos `commands/serve.rs` DATA_DIR_LOCKED_MARKER).
const DATA_DIR_LOCKED_MARKER: &str = "OCTOS_DATA_DIR_LOCKED";

/// User-facing explanation shown (once, as an error) when [`DATA_DIR_LOCKED_MARKER`]
/// is seen — and the code the store keys on to render it terminally.
const DATA_DIR_LOCKED_CODE: &str = "data_dir_locked";

pub struct ProtocolAppUiBackend {
    launch: AppUiLaunch,
    runtime: Option<Runtime>,
    runtime_error: Option<String>,
    driver: Option<ProtocolTransportDriver>,
    connection_state: ProtocolConnectionState,
    reconnect: ReconnectBackoff,
    disconnected_status_reported: bool,
    /// Latched when the spawned backend refuses to start because another serve
    /// owns the data dir ([`DATA_DIR_LOCKED_MARKER`]). While set, reconnect is
    /// suppressed so we don't respawn a backend that will only crash again —
    /// the fix for the "two octoscode competing for the DB" silent crash-loop.
    fatal_error: Option<String>,
    /// The session to re-open after a reconnect: the MOST RECENTLY opened
    /// session, which tracks the user's current selection (set by `/resume`, a
    /// tab-switch, or the initial launch open) — NOT the fixed launch
    /// `--session`. Reopening the launch session instead silently yanked the
    /// selection back to it (and, with no launch `--session`, never re-opened
    /// the current session at all). Falls back to the launch session when
    /// nothing has been opened yet.
    ///
    /// An `OpenSession` is only a CANDIDATE here until its scoped
    /// `session/opened` lands; see [`Self::confirmed_reopen_session`].
    reopen_session: Option<SessionOpenParams>,
    /// OUTER_LOOP_REVIEW #27: endpoint mode (WS to a remote `octos serve`)
    /// reconnects the TRANSPORT but never replays the session bootstrap the
    /// store issued on the now-dead connection — `launch/resolve` above all:
    /// its result drives onboarding/routing, and the store only dispatches it
    /// once per capabilities advertisement, so a lost one leaves the TUI
    /// staring at "reconnected" with no bootstrap at all (the P3 "假重连":
    /// composer input silently goes nowhere). Cached when the command goes
    /// out; replayed BEFORE the session reopen on a real reconnect (a
    /// disconnect means its result died with the old connection); cleared
    /// when the result lands.
    pending_launch_resolve: Option<crate::model::LaunchResolveParams>,
    /// The most recent reopen target the server actually CONFIRMED (a
    /// matching `session/opened` through the scoped-open barrier). Hydrating
    /// a known session may select that already-confirmed scope. When the server
    /// definitively rejects an open, `reopen_session` reverts to this so a
    /// reconnect never retries a session the server refused.
    confirmed_reopen_session: Option<SessionOpenParams>,
    /// A connection multiplexes the master and peer subscriptions. Remember
    /// every confirmed scope, not only the last open (often an automatic peer
    /// subscription), so a replacement cannot receive work for an unopened
    /// master. The most recent target still reopens last.
    confirmed_session_scopes: Vec<SessionOpenParams>,
    /// Remaining scopes in this connection's serial reconnect handshake.
    /// Deferred work and relaunch reconciliation wait for the whole set.
    reconnect_session_scopes: VecDeque<AppUiCommand>,
    /// A replacement stdio child has accepted its transport, but has not yet
    /// confirmed the scoped `session/open`. Session-bound follow-ups must wait
    /// here; OUP handles requests concurrently, so wire order alone does not
    /// prevent a `turn/start` from establishing an unscoped affinity first.
    reconnect_open_barrier: Option<SessionOpenBarrier>,
    /// A rejected open leaves the requested workspace unconfirmed. Keep the
    /// healthy transport usable for correction, but fail session-bound work
    /// closed until an explicit/reconnect open succeeds (including TTL retries).
    session_open_required: bool,
    deferred_until_reconnect_open: VecDeque<AppUiCommand>,
    sending_reconnect_open: bool,
    /// A replacement stdio child is connected, but the store must not clear
    /// dead-child turn state until that child's scoped session reopen lands.
    /// Startup recovery can emit process-wide continuation notifications
    /// before `session/open`; reconciling at connect time lets one of those
    /// turns re-latch after the clear and then lose its terminal when the
    /// subscription switches to the scoped stream.
    backend_relaunch_reconcile_pending: bool,
    client_hello_barrier: Option<RequestBarrier>,
    capabilities_barrier: Option<RequestBarrier>,
    refresh_capabilities_on_reconnect: bool,
    /// The current stdio child has written at least one frame, i.e. its
    /// bootstrap is over and the steady-state barrier deadlines apply.
    stdio_child_served_frame: bool,
    /// True while an asynchronous WebSocket discovery/handshake is still in
    /// flight on the background task. Barrier deadlines (`session/open`, etc.)
    /// do not start ticking until `TransportEvent::Connected` arrives so a
    /// healthy 60s shared-server startup never trips the 10s open timeout.
    ws_connect_in_flight: bool,
    queue: VecDeque<ClientEvent>,
    protocol: ProtocolExchange,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProtocolConnectionState {
    Disconnected,
    Connected,
}

#[derive(Debug, Clone)]
struct RequestBarrier {
    request_id: String,
    started_at: Instant,
}

#[derive(Debug, Clone)]
struct SessionOpenBarrier {
    request: RequestBarrier,
    session_id: SessionKey,
}

/// Delay before the first reconnect retry; doubles per consecutive failure.
/// Upper bound on queued `ClientEvent`s waiting for the UI thread to drain.
/// Prevents unbounded memory growth if the TUI is suspended or stalled while a
/// busy server or multi-agent swarm streams output.
const MAX_CLIENT_EVENT_QUEUE: usize = 8_192;
const RECONNECT_BACKOFF_BASE: Duration = Duration::from_millis(500);
/// Ceiling for the exponential reconnect delay.
const RECONNECT_BACKOFF_CAP: Duration = Duration::from_secs(5);
/// A connection that dies within this window of connecting counts as a
/// failed attempt even though `connect()` itself succeeded — an instantly
/// exiting stdio child (typo'd `--stdio-command`, crash-looping server)
/// "connects" successfully every time, so a reset-on-connect policy would
/// never let the backoff grow.
const RECONNECT_SHORT_LIVED_WINDOW: Duration = Duration::from_secs(1);
/// Wall-clock budget for the WebSocket connect + handshake. Without it, a
/// blackholed endpoint blocks the UI thread for the OS TCP timeout on every
/// reconnect attempt.
const WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// Reconnect backoff state machine for the protocol transport.
///
/// `ensure_connected` runs on every event-loop tick (~25 ms) *and* on every
/// send, so without gating, a dead endpoint is re-dialed tens of times per
/// second forever. This struct schedules attempts at
/// `RECONNECT_BACKOFF_BASE * 2^(failures-1)` (capped at
/// `RECONNECT_BACKOFF_CAP`) after each consecutive failure.
///
/// Failure-reset choice (documented per review): failures are **not** reset
/// merely because `connect()` succeeded — a spawn that exits instantly still
/// "connects". Instead a connection proves itself by either
///  - delivering a data frame ([`Self::record_frame`]), or
///  - surviving at least [`RECONNECT_SHORT_LIVED_WINDOW`] before dying
///    (checked in [`Self::record_disconnect`]).
///
/// Until proven, a connection that dies young counts as one more consecutive
/// failure, so a spawn/exit crash-loop keeps backing off exponentially.
#[derive(Debug, Default)]
struct ReconnectBackoff {
    last_attempt: Option<Instant>,
    consecutive_failures: u32,
    connected_at: Option<Instant>,
}

impl ReconnectBackoff {
    /// Whether a reconnect may be attempted at `now`. Never blocks the first
    /// attempt; afterwards gates on the failure-scaled delay since the last
    /// attempt.
    fn should_attempt(&self, now: Instant) -> bool {
        match self.last_attempt {
            None => true,
            Some(last) => now.saturating_duration_since(last) >= self.current_delay(),
        }
    }

    /// Delay implied by the current consecutive-failure count.
    fn current_delay(&self) -> Duration {
        if self.consecutive_failures == 0 {
            return Duration::ZERO;
        }
        // Exponent is clamped so the shift cannot overflow; the cap keeps
        // the effective delay at RECONNECT_BACKOFF_CAP anyway.
        let exponent = self.consecutive_failures.saturating_sub(1).min(8);
        RECONNECT_BACKOFF_BASE
            .saturating_mul(1u32 << exponent)
            .min(RECONNECT_BACKOFF_CAP)
    }

    /// A connect attempt failed outright (spawn error, TCP/WS failure).
    fn record_failure(&mut self, now: Instant) {
        self.last_attempt = Some(now);
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        self.connected_at = None;
    }

    /// A connect attempt succeeded. Does NOT reset the failure count — see
    /// the type docs; the connection still has to prove itself.
    fn record_success(&mut self, now: Instant) {
        self.last_attempt = Some(now);
        self.connected_at = Some(now);
    }

    /// The connection delivered a data frame: it is proven good, so the
    /// failure streak resets and a later death is treated as fresh.
    fn record_frame(&mut self) {
        self.consecutive_failures = 0;
        self.connected_at = None;
    }

    /// An established connection dropped. Deaths within
    /// [`RECONNECT_SHORT_LIVED_WINDOW`] of the connect count as one more
    /// consecutive failure (crash-loop); longer-lived connections reset the
    /// streak so a healthy server restart reconnects immediately. Calls
    /// while already disconnected are no-ops, so the quiet backing-off
    /// `ensure_connected` error path cannot push the schedule forward.
    fn record_disconnect(&mut self, now: Instant) {
        let Some(connected_at) = self.connected_at.take() else {
            return;
        };
        if now.saturating_duration_since(connected_at) < RECONNECT_SHORT_LIVED_WINDOW {
            self.consecutive_failures = self.consecutive_failures.saturating_add(1);
            self.last_attempt = Some(now);
        } else {
            self.consecutive_failures = 0;
        }
    }

    fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingRequest {
    method: String,
    /// For `profile/llm/select`: the session that initiated the request, so
    /// the response updates exactly that session's caches — correlation by
    /// JSON-RPC request id, immune to reply reordering and queue drift.
    select_session: Option<SessionKey>,
    /// OUTER_LOOP_REVIEW #22b-r1: for `session/hydrate`, the session the
    /// request hydrates — so an error/cancel/invalid-result for THIS request
    /// releases only this session's in-flight marker (never a blanket clear
    /// that drops another session's genuinely in-flight hydrate). Same
    /// local-attribution mechanism as `select_session`; the wire schema is
    /// unchanged.
    hydrate_session: Option<SessionKey>,
    /// Target session for session-scoped RPCs (`session/btw`, `turn/steer`,
    /// `diff/workspace/get`, etc.), carried into typed `RpcErrorClientEvent`.
    target_session: Option<SessionKey>,
    /// For `turn/interrupt`: the turn the request interrupts (#526), so its
    /// result settles exactly that turn.
    interrupt_target: Option<(SessionKey, TurnId)>,
}

#[derive(Debug, Default)]
struct ProtocolExchange {
    pending_requests: HashMap<String, PendingRequest>,
    v2_pending_meta: HashMap<String, oup_v2::V2PendingMeta>,
    session_cursors: HashMap<SessionKey, UiCursor>,
    /// Server-confirmed `workspace_root` per session, captured from
    /// `session/opened` (see [`Self::record_event_state`]). Used by the
    /// reconnect/launch reopen to scope to the session's real workspace, not
    /// `launch.cwd` (#476).
    session_workspace_roots: HashMap<SessionKey, String>,
    wire: oup_v2::WireProtocol,
    v2: oup_v2::OupV2State,
    pending_followups: VecDeque<RpcRequest<Value>>,
    next_request_id: u64,
}

struct CancelledRequest {
    request_id: String,
    method: String,
    event: AppUiEvent,
    /// #22b-r1: hydrate session attribution carried from the pending entry —
    /// the store releases only this session's marker on cancel.
    hydrate_session: Option<SessionKey>,
    target_session: Option<SessionKey>,
}

impl CancelledRequest {
    fn is_capabilities_probe(&self) -> bool {
        self.method == crate::model::APPUI_METHOD_CONFIG_CAPABILITIES_LIST
    }

    fn into_client_event(self) -> ClientEvent {
        if let AppUiEvent::Error(error) = self.event {
            if let Some(session_id) = self.hydrate_session {
                return ClientEvent::HydrateError(crate::client_event::HydrateErrorClientEvent {
                    session_id,
                    code: error.code,
                    message: error.message,
                });
            }
            if is_typed_attributed_error_method(&self.method) {
                return ClientEvent::RpcError(crate::client_event::RpcErrorClientEvent {
                    code: error.code,
                    message: error.message,
                    method: self.method,
                    request_id: Some(self.request_id),
                    session_id: self.target_session,
                });
            }
            return AppUiEvent::Error(error).into();
        }
        self.event.into()
    }
}

enum ProtocolTransportDriver {
    WebSocket(WebSocketTransportDriver),
    Stdio(StdioTransportDriver),
}

impl ProtocolTransportDriver {
    /// True for the stdio child-process driver. A reconnect on this driver
    /// means the previous `serve --stdio` child is GONE (a new process was
    /// spawned), unlike a WebSocket reconnect where the server — and any
    /// in-flight turn — kept running across the socket drop.
    fn is_stdio_child(&self) -> bool {
        matches!(self, Self::Stdio(_))
    }
}

enum TransportCommand {
    Text(String),
    Pong(Vec<u8>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TransportFrame {
    Text(String),
    Binary(Vec<u8>),
    Ping(Vec<u8>),
    Pong,
    Close,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TransportEvent {
    Connected,
    Frame(TransportFrame),
    Disconnected(String),
    Error {
        code: String,
        message: String,
        disconnect: bool,
    },
}

struct WebSocketTransportDriver {
    shared: Option<crate::shared_instance::Launch>,
    endpoint: String,
    auth_token: Option<String>,
    profile_id: Option<String>,
    command_tx: Option<mpsc::Sender<TransportCommand>>,
    event_rx: Option<mpsc::Receiver<TransportEvent>>,
    task: Option<tokio::task::JoinHandle<()>>,
    connected: bool,
}

struct StdioTransportDriver {
    command: String,
    command_tx: Option<mpsc::Sender<TransportCommand>>,
    event_rx: Option<mpsc::Receiver<TransportEvent>>,
    task: Option<tokio::task::JoinHandle<()>>,
    connected: bool,
}

impl ProtocolExchange {
    fn next_request_id(&mut self) -> String {
        self.next_request_id += 1;
        format!("tui-{}", self.next_request_id)
    }

    fn build_tracked_request(
        &mut self,
        command: AppUiCommand,
    ) -> Result<RpcRequest<serde_json::Value>> {
        let command = self.command_with_resume_cursor(command);
        let method = command.method().to_string();
        let select_session = match &command {
            AppUiCommand::ProfileLlmSelect(params) => params.session_id.clone(),
            _ => None,
        };
        let hydrate_session = match &command {
            AppUiCommand::HydrateSession(params) => Some(params.session_id.clone()),
            _ => None,
        };
        let target_session = command_target_session(&command);
        let interrupt_target = match &command {
            AppUiCommand::InterruptTurn(params) => {
                Some((params.session_id.clone(), params.turn_id.clone()))
            }
            _ => None,
        };
        let request_id = match &command {
            AppUiCommand::GetWorkspaceDiff { request_id, .. } => request_id.clone(),
            _ => self.next_request_id(),
        };
        let (request, v2_meta) = if self.wire == oup_v2::WireProtocol::V2 {
            let translated = self.v2.translate_request(request_id.clone(), command)?;
            (translated.request, translated.meta)
        } else {
            (rpc_request_from_command(request_id.clone(), command)?, None)
        };

        if let Some(meta) = v2_meta {
            self.v2_pending_meta.insert(request_id.clone(), meta);
        }
        self.pending_requests.insert(
            request_id,
            PendingRequest {
                method,
                select_session,
                hydrate_session,
                target_session,
                interrupt_target,
            },
        );

        Ok(request)
    }

    fn remove_pending_request(&mut self, request_id: &str) -> Option<PendingRequest> {
        if let Some(meta) = self.v2_pending_meta.remove(request_id) {
            self.v2.on_request_failed(Some(&meta));
        }
        self.pending_requests.remove(request_id)
    }

    fn build_client_hello_request(
        &mut self,
        supported_features: Vec<String>,
    ) -> RpcRequest<serde_json::Value> {
        let request_id = self.next_request_id();
        self.pending_requests.insert(
            request_id.clone(),
            PendingRequest {
                method: APPUI_METHOD_CLIENT_HELLO.to_owned(),
                select_session: None,
                hydrate_session: None,
                target_session: None,
                interrupt_target: None,
            },
        );
        RpcRequest::new(
            request_id,
            APPUI_METHOD_CLIENT_HELLO,
            serde_json::json!({
                "transport": "stdio",
                "supported_features": supported_features,
                "client": { "name": "octoscode" },
            }),
        )
    }

    fn take_followup_requests(&mut self) -> Vec<RpcRequest<Value>> {
        self.pending_followups.drain(..).collect()
    }

    fn command_with_resume_cursor(&self, command: AppUiCommand) -> AppUiCommand {
        let AppUiCommand::OpenSession(mut params) = command else {
            return command;
        };

        if params.after.is_none() {
            params.after = self.session_cursors.get(&params.session_id).cloned();
        }

        AppUiCommand::OpenSession(params)
    }

    fn decode_rpc_text(&mut self, text: &str) -> Result<Option<ClientEvent>> {
        let event = self.decode_rpc_text_inner(text)?;
        match &event {
            Some(ClientEvent::App(event)) => self.record_event_state(event),
            Some(ClientEvent::ContextLifecycle(event)) => self.record_event_state(&event.event),
            _ => {}
        }
        Ok(event)
    }

    fn decode_rpc_text_inner(&mut self, text: &str) -> Result<Option<ClientEvent>> {
        if text.len() > MAX_TEXT_FRAME_BYTES {
            return Ok(Some(
                app_error(
                    "frame_too_large",
                    format!(
                        "UI protocol frame is {} bytes; max is {MAX_TEXT_FRAME_BYTES}",
                        text.len()
                    ),
                )
                .into(),
            ));
        }

        // Skip the v1 hot-notification fast path when speaking OUP v2 so every
        // push notification flows through `oup_v2::translate_notification()`.
        if self.wire != oup_v2::WireProtocol::V2
            && let Ok(env) = serde_json::from_str::<RawRpcEnvelope<'_>>(text)
            && env.jsonrpc.is_some_and(|v| v.get() == r#""2.0""#)
            && let Some(raw_method) = env.method
            && env.id.is_none()
            && env.result.is_none()
            && env.error.is_none()
            && let Ok(method) = serde_json::from_str::<&str>(raw_method.get())
        {
            if method == "server/heartbeat" {
                return Ok(None);
            }
            let raw_params = env.params.map(|p| p.get()).unwrap_or("null");
            if let Some(event) = decode_hot_notification_fast_path(method, raw_params) {
                return Ok(Some(event));
            }
        }

        let value: Value = match serde_json::from_str(text) {
            Ok(value) => value,
            Err(err) => {
                let preview: String = text.chars().take(80).collect();
                return Ok(Some(
                    app_error(
                        "malformed_json",
                        format!("UI protocol frame is not JSON: {err}; preview={preview:?}"),
                    )
                    .into(),
                ));
            }
        };

        let Value::Object(mut frame) = value else {
            return Ok(Some(
                app_error("malformed_frame", "UI protocol frame must be a JSON object").into(),
            ));
        };

        if let Some(error) = validate_jsonrpc_v2(&frame) {
            return Ok(Some(error.into()));
        }

        let has_method = frame.contains_key("method");
        let has_id = frame.contains_key("id");
        let has_result = frame.contains_key("result");
        let has_error = frame.contains_key("error");

        if has_method {
            if has_id || has_result || has_error {
                return Ok(Some(
                    app_error(
                        "malformed_frame",
                        "UI protocol notification must not include id, result, or error",
                    )
                    .into(),
                ));
            }
            let Some(method) = frame.remove("method").and_then(|v| match v {
                Value::String(s) => Some(s),
                _ => None,
            }) else {
                return Ok(Some(
                    app_error(
                        "malformed_frame",
                        "UI protocol notification method must be a string",
                    )
                    .into(),
                ));
            };
            let params = frame.remove("params").unwrap_or(Value::Null);
            if method == "server/heartbeat" {
                return Ok(None);
            }
            if self.wire == oup_v2::WireProtocol::V2 {
                return match self.v2.translate_notification(&method, params) {
                    Ok(event) => Ok(event),
                    Err(err) => Ok(Some(app_error("invalid_params", format!("{err:#}")).into())),
                };
            }
            if method == "peer/team/updated" {
                return Ok(Some(match serde_json::from_value(params) {
                    Ok(team) => ClientEvent::WorkspaceTeamUpdated(team),
                    Err(error) => app_error(
                        "invalid_params",
                        format!("invalid workspace team update: {error}"),
                    )
                    .into(),
                }));
            }
            if method == crate::model::APPUI_METHOD_PEER_STAGED {
                return Ok(Some(peer_staged_notification_to_client_event(params)));
            }
            if method == crate::model::APPUI_METHOD_PEER_CLOSED {
                return Ok(Some(peer_closed_notification_to_client_event(params)));
            }
            if method == crate::model::APPUI_METHOD_BACKGROUND_ACTIVITY {
                return Ok(Some(background_activity_notification_to_client_event(
                    params,
                )));
            }
            if method == crate::model::APPUI_METHOD_JUDGE_DECISION {
                return Ok(Some(judge_decision_notification_to_client_event(params)));
            }
            return Ok(Some(notification_to_client_event(&method, params)));
        }

        if has_result || has_error || has_id {
            if !has_id {
                return Ok(Some(
                    app_error("malformed_frame", "UI protocol response is missing id").into(),
                ));
            }
            if has_result == has_error {
                return Ok(Some(
                    app_error(
                        "malformed_frame",
                        "UI protocol response must include exactly one of result or error",
                    )
                    .into(),
                ));
            }

            if has_error {
                if let Ok(Some(req_id)) = response_id(&frame)
                    && let Some(meta) = self.v2_pending_meta.remove(&req_id)
                {
                    self.v2.on_request_failed(Some(&meta));
                }
                return Ok(Some(error_response_to_app_event(
                    &frame,
                    &mut self.pending_requests,
                )));
            }

            return self.decode_success_response(&mut frame);
        }

        Ok(Some(
            app_error(
                "malformed_frame",
                "unsupported UI protocol frame: expected JSON-RPC notification or response",
            )
            .into(),
        ))
    }

    fn decode_success_response(
        &mut self,
        frame: &mut serde_json::Map<String, Value>,
    ) -> Result<Option<ClientEvent>> {
        let id = match response_id(frame) {
            Ok(Some(id)) => id,
            Ok(None) => {
                return Ok(Some(
                    app_error(
                        "malformed_frame",
                        "UI protocol success response id must not be null",
                    )
                    .into(),
                ));
            }
            Err(event) => return Ok(Some((*event).into())),
        };

        let Some(result) = frame.remove("result") else {
            return Ok(Some(
                app_error(
                    "malformed_frame",
                    "UI protocol response is missing result field",
                )
                .into(),
            ));
        };

        let v2_meta = self.v2_pending_meta.remove(&id);
        let Some(pending_request) = self.pending_requests.remove(&id) else {
            return Ok(None);
        };

        if matches!(
            pending_request.method.as_str(),
            crate::model::APPUI_METHOD_CONFIG_CAPABILITIES_LIST | APPUI_METHOD_CLIENT_HELLO
        ) && let Some(detected) = oup_v2::detect_capabilities_wire_protocol(&result)
        {
            self.wire = detected;
            if detected == oup_v2::WireProtocol::V2 {
                return match self.v2.normalize_capabilities_result(result) {
                    Ok(normalized) => decode_success_result(id, pending_request, normalized),
                    Err(err) => Ok(Some(
                        app_error(
                            "invalid_result",
                            format!(
                                "failed to normalize OUP v2 capabilities for {}: {err:#}",
                                pending_request.method
                            ),
                        )
                        .into(),
                    )),
                };
            }
        }

        if self.wire == oup_v2::WireProtocol::V2
            && let Some(meta) = v2_meta
        {
            return match self.v2.translate_response(meta, result) {
                Ok(oup_v2::TranslatedResponse::Value(v1_result)) => {
                    decode_success_result(id, pending_request, v1_result)
                }
                Ok(oup_v2::TranslatedResponse::Silent) => Ok(None),
                Ok(oup_v2::TranslatedResponse::FollowUp(followup)) => {
                    let followup_id = self.next_request_id();
                    self.v2_pending_meta
                        .insert(followup_id.clone(), followup.meta);
                    self.pending_requests.insert(
                        followup_id.clone(),
                        PendingRequest {
                            method: followup.logical_method,
                            select_session: None,
                            hydrate_session: None,
                            target_session: None,
                            interrupt_target: None,
                        },
                    );
                    self.pending_followups.push_back(RpcRequest::new(
                        followup_id,
                        followup.wire_method,
                        followup.params,
                    ));
                    Ok(None)
                }
                Err(err) => Ok(Some(
                    app_error(
                        "invalid_result",
                        format!(
                            "failed to decode OUP v2 result for {}: {err:#}",
                            pending_request.method
                        ),
                    )
                    .into(),
                )),
            };
        }

        decode_success_result(id, pending_request, result)
    }

    fn record_event_state(&mut self, event: &AppUiEvent) {
        match event {
            AppUiEvent::Protocol(UiNotification::SessionOpened(opened)) => {
                if let Some(cursor) = &opened.cursor {
                    self.session_cursors
                        .insert(opened.session_id.clone(), cursor.clone());
                }
                // Capture the server-confirmed workspace root so a respawn
                // reopen scopes to the session's real workspace (#476), not
                // `launch.cwd` (the shell's dir for a bare `octoscode`).
                if let Some(root) = &opened.workspace_root {
                    self.session_workspace_roots
                        .insert(opened.session_id.clone(), root.clone());
                }
            }
            AppUiEvent::Protocol(UiNotification::TurnCompleted(completed)) => {
                if let Some(cursor) = &completed.cursor {
                    self.session_cursors
                        .insert(completed.session_id.clone(), cursor.clone());
                }
            }
            AppUiEvent::Snapshot(_)
            | AppUiEvent::Protocol(_)
            | AppUiEvent::Progress(_)
            | AppUiEvent::Status(_)
            | AppUiEvent::Error(_) => {}
        }
    }

    fn cancel_pending_requests(&mut self, reason: &str) -> Vec<CancelledRequest> {
        let mut pending_requests = self.pending_requests.drain().collect::<Vec<_>>();
        pending_requests.sort_by(|(left_id, _), (right_id, _)| left_id.cmp(right_id));

        pending_requests
            .into_iter()
            .map(|(id, request)| {
                if let Some(meta) = self.v2_pending_meta.remove(&id) {
                    self.v2.on_request_failed(Some(&meta));
                }
                let method = request.method;
                let event = app_error(
                    "request_cancelled",
                    format!("{method} request {id} cancelled: {reason}"),
                );
                CancelledRequest {
                    request_id: id,
                    method,
                    event,
                    hydrate_session: request.hydrate_session,
                    target_session: request.target_session,
                }
            })
            .collect()
    }
}

impl ProtocolTransportDriver {
    fn from_endpoint(endpoint: &AppUiEndpoint) -> Result<Self> {
        match endpoint {
            AppUiEndpoint::SharedLocal {
                command,
                cwd,
                profile_id,
            } => {
                let mut driver =
                    WebSocketTransportDriver::new(command.clone(), None, profile_id.clone());
                driver.shared = Some(crate::shared_instance::Launch {
                    command: command.clone(),
                    cwd: cwd.clone(),
                });
                Ok(Self::WebSocket(driver))
            }
            AppUiEndpoint::WebSocket {
                url,
                auth_token,
                profile_id,
            } if is_websocket_url(url) => Ok(Self::WebSocket(WebSocketTransportDriver::new(
                url.clone(),
                auth_token.clone(),
                profile_id.clone(),
            ))),
            AppUiEndpoint::WebSocket { .. } => Err(eyre!(
                "UI protocol endpoint must be a WebSocket URL starting with ws:// or wss://"
            )),
            AppUiEndpoint::Stdio { command, .. } => {
                Ok(Self::Stdio(StdioTransportDriver::new(command.clone())?))
            }
        }
    }

    fn label(&self) -> &str {
        match self {
            Self::WebSocket(driver) => driver.label(),
            Self::Stdio(driver) => driver.label(),
        }
    }

    fn is_connected(&self) -> bool {
        match self {
            Self::WebSocket(driver) => driver.is_connected(),
            Self::Stdio(driver) => driver.is_connected(),
        }
    }

    fn connect(&mut self, runtime: &Runtime) -> Result<()> {
        match self {
            Self::WebSocket(driver) => driver.connect_background(runtime),
            Self::Stdio(driver) => driver.connect(runtime),
        }
    }

    fn disconnect(&mut self) {
        match self {
            Self::WebSocket(driver) => driver.disconnect(),
            Self::Stdio(driver) => driver.disconnect(),
        }
    }

    fn send_text(&mut self, text: String) -> Result<()> {
        match self {
            Self::WebSocket(driver) => driver.send_text(text),
            Self::Stdio(driver) => driver.send_text(text),
        }
    }

    fn send_pong(&mut self, payload: Vec<u8>) -> Result<()> {
        match self {
            Self::WebSocket(driver) => driver.send_pong(payload),
            Self::Stdio(driver) => driver.send_pong(payload),
        }
    }

    fn poll_event(&mut self) -> Result<Option<TransportEvent>> {
        match self {
            Self::WebSocket(driver) => driver.poll_event(),
            Self::Stdio(driver) => driver.poll_event(),
        }
    }
}

impl WebSocketTransportDriver {
    fn new(endpoint: String, auth_token: Option<String>, profile_id: Option<String>) -> Self {
        Self {
            shared: None,
            endpoint,
            auth_token,
            profile_id,
            command_tx: None,
            event_rx: None,
            task: None,
            connected: false,
        }
    }

    fn label(&self) -> &str {
        &self.endpoint
    }

    fn is_connected(&self) -> bool {
        self.connected
    }

    /// Start WebSocket discovery + handshake asynchronously on `runtime` so
    /// the UI thread NEVER blocks for 5–60s during shared server startup or
    /// reconnect. Outbound commands queue in `command_tx` and flush the moment
    /// the socket opens; failures surface as `TransportEvent::Error { disconnect: true }`.
    fn connect_background(&mut self, runtime: &Runtime) -> Result<()> {
        if self.connected {
            return Ok(());
        }
        self.disconnect();

        // Validate non-shared WebSocket request headers eagerly before spawning
        // so malformed endpoints fail fast with a crisp error.
        let direct_request = if self.shared.is_none() {
            Some(websocket_request(
                &self.endpoint,
                self.auth_token.as_deref(),
                self.profile_id.as_deref(),
            )?)
        } else {
            None
        };

        let shared = self.shared.clone();
        let endpoint = self.endpoint.clone();
        let profile_id = self.profile_id.clone();
        let ui_features = appui_feature_header_value();
        let (command_tx, mut command_rx) = mpsc::channel(PROTOCOL_TRANSPORT_QUEUE_CAPACITY);
        let (event_tx, event_rx) = mpsc::channel(PROTOCOL_TRANSPORT_QUEUE_CAPACITY);

        let task = runtime.spawn(async move {
            let connect_res: Result<(crate::shared_instance::SharedWsStream, Vec<String>)> =
                if let Some(shared) = shared {
                    crate::shared_instance::discover_and_connect(
                        &shared,
                        profile_id.as_deref(),
                        Some(ui_features.as_str()),
                    )
                    .await
                    .map(|verified| (verified.stream, verified.buffered_frames))
                } else {
                    let request = direct_request.expect("non-shared request built");
                    tokio::time::timeout(WS_CONNECT_TIMEOUT, connect_async(request))
                        .await
                        .map_err(|_| {
                            eyre!("connect timed out after {}s", WS_CONNECT_TIMEOUT.as_secs())
                        })
                        .and_then(|res| res.map_err(eyre::Report::from))
                        .map(|(stream, _)| (stream, Vec::new()))
                };

            let (stream, buffered_frames) = match connect_res {
                Ok(pair) => pair,
                Err(err) => {
                    let _ = event_tx
                        .send(TransportEvent::Error {
                            code: "transport_connect".into(),
                            message: format!(
                                "failed to connect UI protocol endpoint {endpoint}: {err:#}"
                            ),
                            disconnect: true,
                        })
                        .await;
                    return;
                }
            };

            if event_tx.send(TransportEvent::Connected).await.is_err() {
                return;
            }
            let (mut sink, mut stream) = stream.split();
            for text in buffered_frames {
                if event_tx
                    .send(TransportEvent::Frame(TransportFrame::Text(text)))
                    .await
                    .is_err()
                {
                    return;
                }
            }
            loop {
                tokio::select! {
                    command = command_rx.recv() => {
                        let Some(command) = command else {
                            break;
                        };
                        let result = match command {
                            TransportCommand::Text(text) => {
                                sink.send(WsMessage::Text(text.into())).await
                            }
                            TransportCommand::Pong(payload) => {
                                sink.send(WsMessage::Pong(payload.into())).await
                            }
                        };

                        if let Err(err) = result {
                            let _ = event_tx.send(TransportEvent::Error {
                                code: "transport_send".into(),
                                message: format!("failed to send UI protocol WebSocket message: {err}"),
                                disconnect: true,
                            }).await;
                            break;
                        }
                    }
                    message = stream.next() => {
                        let Some(message) = message else {
                            let _ = event_tx.send(TransportEvent::Disconnected(
                                "UI protocol WebSocket closed; reconnect will retry on next send/read.".into(),
                            )).await;
                            break;
                        };

                        match message {
                            Ok(WsMessage::Text(text)) => {
                                if event_tx
                                    .send(TransportEvent::Frame(TransportFrame::Text(text.to_string())))
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            Ok(WsMessage::Binary(bytes)) => {
                                if event_tx
                                    .send(TransportEvent::Frame(TransportFrame::Binary(bytes.to_vec())))
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            Ok(WsMessage::Ping(payload)) => {
                                if event_tx
                                    .send(TransportEvent::Frame(TransportFrame::Ping(payload.to_vec())))
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            Ok(WsMessage::Pong(_)) => {
                                if event_tx
                                    .send(TransportEvent::Frame(TransportFrame::Pong))
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            Ok(WsMessage::Close(_)) => {
                                let _ = event_tx
                                    .send(TransportEvent::Frame(TransportFrame::Close))
                                    .await;
                                break;
                            }
                            Ok(WsMessage::Frame(_)) => {}
                            Err(err) => {
                                let _ = event_tx
                                    .send(TransportEvent::Error {
                                        code: "transport_read".into(),
                                        message: format!(
                                            "UI protocol WebSocket read error: {err}"
                                        ),
                                        disconnect: true,
                                    })
                                    .await;
                                break;
                            }
                        }
                    }
                }
            }
        });

        self.command_tx = Some(command_tx);
        self.event_rx = Some(event_rx);
        self.task = Some(task);
        self.connected = true;
        Ok(())
    }

    #[cfg(test)]
    fn connect(&mut self, runtime: &Runtime) -> Result<()> {
        if self.connected {
            return Ok(());
        }

        self.disconnect();

        let (stream, buffered_frames) = if let Some(shared) = &self.shared {
            let ui_features = appui_feature_header_value();
            let verified = runtime.block_on(crate::shared_instance::discover_and_connect(
                shared,
                self.profile_id.as_deref(),
                Some(ui_features.as_str()),
            ))?;
            self.endpoint = verified.instance.endpoint;
            self.auth_token = Some(verified.instance.auth_token);
            (verified.stream, verified.buffered_frames)
        } else {
            let request = websocket_request(
                &self.endpoint,
                self.auth_token.as_deref(),
                self.profile_id.as_deref(),
            )?;
            // `connect` runs on the UI thread (block_on), so the TCP connect +
            // WS handshake must be time-bounded: a blackholed endpoint would
            // otherwise freeze the interface for the OS TCP timeout.
            let (stream, _) = runtime
                .block_on(async {
                    tokio::time::timeout(WS_CONNECT_TIMEOUT, connect_async(request))
                        .await
                        .map_err(|_| {
                            eyre!("connect timed out after {}s", WS_CONNECT_TIMEOUT.as_secs())
                        })?
                        .map_err(eyre::Report::from)
                })
                .wrap_err_with(|| {
                    format!("failed to connect UI protocol endpoint {}", self.endpoint)
                })?;
            (stream, Vec::new())
        };
        let (mut sink, mut stream) = stream.split();
        let (command_tx, mut command_rx) = mpsc::channel(PROTOCOL_TRANSPORT_QUEUE_CAPACITY);
        let (event_tx, event_rx) = mpsc::channel(PROTOCOL_TRANSPORT_QUEUE_CAPACITY);

        let task = runtime.spawn(async move {
            for text in buffered_frames {
                if event_tx
                    .send(TransportEvent::Frame(TransportFrame::Text(text)))
                    .await
                    .is_err()
                {
                    return;
                }
            }
            loop {
                tokio::select! {
                    command = command_rx.recv() => {
                        let Some(command) = command else {
                            break;
                        };
                        let result = match command {
                            TransportCommand::Text(text) => {
                                sink.send(WsMessage::Text(text.into())).await
                            }
                            TransportCommand::Pong(payload) => {
                                sink.send(WsMessage::Pong(payload.into())).await
                            }
                        };

                        if let Err(err) = result {
                            let _ = event_tx.send(TransportEvent::Error {
                                code: "transport_send".into(),
                                message: format!("failed to send UI protocol WebSocket message: {err}"),
                                disconnect: true,
                            }).await;
                            break;
                        }
                    }
                    message = stream.next() => {
                        let Some(message) = message else {
                            let _ = event_tx.send(TransportEvent::Disconnected(
                                "UI protocol WebSocket closed; reconnect will retry on next send/read.".into(),
                            )).await;
                            break;
                        };

                        match message {
                            Ok(WsMessage::Text(text)) => {
                                if event_tx
                                    .send(TransportEvent::Frame(TransportFrame::Text(text.to_string())))
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            Ok(WsMessage::Binary(bytes)) => {
                                if event_tx
                                    .send(TransportEvent::Frame(TransportFrame::Binary(bytes.to_vec())))
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            Ok(WsMessage::Ping(payload)) => {
                                if event_tx
                                    .send(TransportEvent::Frame(TransportFrame::Ping(payload.to_vec())))
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            Ok(WsMessage::Pong(_)) => {
                                if event_tx
                                    .send(TransportEvent::Frame(TransportFrame::Pong))
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            Ok(WsMessage::Close(_)) => {
                                let _ = event_tx.send(TransportEvent::Frame(TransportFrame::Close)).await;
                                break;
                            }
                            Ok(WsMessage::Frame(_)) => {}
                            Err(err) => {
                                let _ = event_tx.send(TransportEvent::Error {
                                    code: "transport_read".into(),
                                    message: format!("failed to read UI protocol WebSocket message: {err}"),
                                    disconnect: true,
                                }).await;
                                break;
                            }
                        }
                    }
                }
            }
        });

        self.command_tx = Some(command_tx);
        self.event_rx = Some(event_rx);
        self.task = Some(task);
        self.connected = true;
        Ok(())
    }

    fn disconnect(&mut self) {
        self.command_tx = None;
        self.event_rx = None;
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.connected = false;
    }

    fn send_text(&mut self, text: String) -> Result<()> {
        self.command_tx
            .as_ref()
            .filter(|_| self.connected)
            .ok_or_else(|| eyre!("UI protocol WebSocket is not connected"))?
            .try_send(TransportCommand::Text(text))
            .map_err(|err| bounded_send_error("UI protocol WebSocket writer", err))
    }

    fn send_pong(&mut self, payload: Vec<u8>) -> Result<()> {
        self.command_tx
            .as_ref()
            .filter(|_| self.connected)
            .ok_or_else(|| eyre!("UI protocol WebSocket is not connected"))?
            .try_send(TransportCommand::Pong(payload))
            .map_err(|err| bounded_send_error("UI protocol WebSocket writer", err))
    }

    fn poll_event(&mut self) -> Result<Option<TransportEvent>> {
        let Some(event_rx) = self.event_rx.as_mut() else {
            return Ok(None);
        };

        match event_rx.try_recv() {
            Ok(event) => {
                if matches!(
                    event,
                    TransportEvent::Disconnected(_)
                        | TransportEvent::Error {
                            disconnect: true,
                            ..
                        }
                        | TransportEvent::Frame(TransportFrame::Close)
                ) {
                    self.connected = false;
                }
                Ok(Some(event))
            }
            Err(mpsc::error::TryRecvError::Empty) => Ok(None),
            Err(mpsc::error::TryRecvError::Disconnected) => {
                self.connected = false;
                Ok(Some(TransportEvent::Disconnected(
                    "UI protocol WebSocket driver stopped; reconnect will retry on next send/read."
                        .into(),
                )))
            }
        }
    }
}

impl StdioTransportDriver {
    fn new(command: String) -> Result<Self> {
        let command = command.trim().to_string();
        if command.is_empty() {
            return Err(eyre!("UI protocol stdio command must not be empty"));
        }

        Ok(Self {
            command,
            command_tx: None,
            event_rx: None,
            task: None,
            connected: false,
        })
    }

    fn label(&self) -> &str {
        &self.command
    }

    fn is_connected(&self) -> bool {
        self.connected
    }

    fn connect(&mut self, runtime: &Runtime) -> Result<()> {
        if self.connected {
            return Ok(());
        }

        self.disconnect();

        let mut child = runtime
            .block_on(async {
                let mut command = shell_command(&self.command);
                // Multi-instance stdio: isolate this window's runtime (redb
                // stores, sessions, goals, the serve flock) under a per-cwd
                // instance dir so several octoscode windows can run at once
                // while sharing one profile registry. No-op for explicit
                // --data-dir launches, remote launches, or when opted out via
                // OCTOSCODE_SHARED_INSTANCE. Re-spawns (reconnects) resolve to
                // the same dir, so a reconnect re-attaches, not forks.
                let process_cwd = std::env::current_dir().unwrap_or_default();
                if let Some(instance_dir) =
                    crate::profiles::instance_data_dir_for_launch(Some(&self.command), &process_cwd)
                {
                    command.env("OCTOS_INSTANCE_DATA_DIR", &instance_dir);
                    let has_explicit_data_dir = std::env::var_os("OCTOS_DATA_DIR")
                        .is_some_and(|value| !value.is_empty())
                        || crate::profiles::command_tokens(&self.command)
                            .iter()
                            .any(|token| token.starts_with("OCTOS_DATA_DIR="));
                    if !has_explicit_data_dir {
                        command.env("OCTOS_DATA_DIR", &instance_dir);
                    }
                }
                command
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .kill_on_drop(true)
                    .spawn()
            })
            .wrap_err_with(|| {
                format!(
                    "failed to launch UI protocol stdio command {}",
                    self.command
                )
            })?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| eyre!("UI protocol stdio child stdin was not piped"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| eyre!("UI protocol stdio child stdout was not piped"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| eyre!("UI protocol stdio child stderr was not piped"))?;
        let mut stdin = stdin;
        // Capped line readers instead of `lines()`: `next_line()` accumulates
        // a whole line in memory before any size check can run, so a single
        // giant (or endless, never-newline) stdout line would balloon the
        // process before the MAX_TEXT_FRAME_BYTES check ever saw it.
        let mut stdout_lines = CappedLineReader::new(BufReader::new(stdout), MAX_TEXT_FRAME_BYTES);
        let mut stderr_lines = CappedLineReader::new(BufReader::new(stderr), STDIO_STDERR_LINE_CAP);
        let mut stderr_open = true;
        let mut stderr_ring = StderrRing::default();
        let (command_tx, mut command_rx) = mpsc::channel(PROTOCOL_TRANSPORT_QUEUE_CAPACITY);
        let (event_tx, event_rx) = mpsc::channel(PROTOCOL_TRANSPORT_QUEUE_CAPACITY);

        let task = runtime.spawn(async move {
            loop {
                tokio::select! {
                    command = command_rx.recv() => {
                        let Some(command) = command else {
                            break;
                        };
                        let result: std::io::Result<()> = match command {
                            TransportCommand::Text(text) => {
                                async {
                                    stdin.write_all(text.as_bytes()).await?;
                                    stdin.write_all(b"\n").await?;
                                    stdin.flush().await?;
                                    Ok(())
                                }
                                .await
                            }
                            TransportCommand::Pong(_) => Ok(()),
                        };

                        if let Err(err) = result {
                            let _ = event_tx.send(TransportEvent::Error {
                                code: "transport_send".into(),
                                message: format!("failed to write UI protocol stdio request: {err}"),
                                disconnect: true,
                            }).await;
                            break;
                        }
                    }
                    line = stdout_lines.next_line() => {
                        match line {
                            Ok(CappedLine::Line(text)) => {
                                if event_tx.send(stdio_text_frame_event(text)).await.is_err() {
                                    break;
                                }
                            }
                            Ok(CappedLine::TooLong { discarded }) => {
                                // One oversized frame is dropped, not fatal: a
                                // stdio disconnect respawns a FRESH server and
                                // loses all session state, which is strictly
                                // worse than skipping a single frame.
                                if event_tx
                                    .send(stdio_frame_too_large_skipped_event(discarded))
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            Ok(CappedLine::NotUtf8 { lossy }) => {
                                // A mangled frame's request id is unknowable;
                                // forwarding the lossy text would just decode
                                // as malformed_json and silently leak its
                                // pending-request entry. Skip it like TooLong
                                // (the backend cancels pending requests).
                                if event_tx
                                    .send(stdio_frame_not_utf8_skipped_event(lossy.len()))
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            Ok(CappedLine::Eof) => {
                                // stdout closed: the child is usually exiting.
                                // Reap it (bounded) so the disconnect message
                                // carries exit status + stderr tail instead of
                                // a bare "closed".
                                let status =
                                    tokio::time::timeout(STDIO_EXIT_DRAIN_BUDGET, child.wait())
                                        .await;
                                if stderr_open {
                                    drain_stderr_to_eof(&mut stderr_lines, &mut stderr_ring).await;
                                }
                                let message = match status {
                                    Ok(status) => stdio_exit_disconnect_message(
                                        &status,
                                        stderr_ring.tail(),
                                    ),
                                    Err(_) => "UI protocol stdio stdout closed; reconnect will relaunch on next send/read.".to_string(),
                                };
                                let _ = event_tx.send(TransportEvent::Disconnected(message)).await;
                                break;
                            }
                            Err(err) => {
                                let _ = event_tx.send(TransportEvent::Error {
                                    code: "transport_read".into(),
                                    message: format!("failed to read UI protocol stdio response: {err}"),
                                    disconnect: true,
                                }).await;
                                break;
                            }
                        }
                    }
                    line = stderr_lines.next_line(), if stderr_open => {
                        match line {
                            Ok(CappedLine::Line(text)) => {
                                stderr_ring.push(text);
                            }
                            Ok(CappedLine::TooLong { discarded }) => {
                                stderr_ring.push(format!("[stderr line dropped: {discarded} bytes]"));
                            }
                            Ok(CappedLine::NotUtf8 { lossy }) => {
                                // Diagnostics keep best-effort text.
                                stderr_ring.push(lossy);
                            }
                            Ok(CappedLine::Eof) => {
                                stderr_open = false;
                            }
                            Err(err) => {
                                stderr_open = false;
                                let _ = event_tx.send(TransportEvent::Error {
                                    code: "transport_stderr".into(),
                                    message: format!("failed to drain UI protocol stdio stderr: {err}"),
                                    disconnect: false,
                                }).await;
                            }
                        }
                    }
                    status = child.wait() => {
                        // Pipe contents survive child death: drain buffered
                        // stdout to EOF first (bounded) so final responses are
                        // delivered before the disconnect, then collect the
                        // stderr tail for the exit report.
                        drain_stdout_to_eof(&mut stdout_lines, &event_tx).await;
                        if stderr_open {
                            drain_stderr_to_eof(&mut stderr_lines, &mut stderr_ring).await;
                        }
                        let _ = event_tx.send(TransportEvent::Disconnected(
                            stdio_exit_disconnect_message(&status, stderr_ring.tail()),
                        )).await;
                        break;
                    }
                }
            }
        });

        self.command_tx = Some(command_tx);
        self.event_rx = Some(event_rx);
        self.task = Some(task);
        self.connected = true;
        Ok(())
    }

    fn disconnect(&mut self) {
        self.command_tx = None;
        self.event_rx = None;
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.connected = false;
    }

    fn send_text(&mut self, text: String) -> Result<()> {
        self.command_tx
            .as_ref()
            .filter(|_| self.connected)
            .ok_or_else(|| eyre!("UI protocol stdio transport is not connected"))?
            .try_send(TransportCommand::Text(text))
            .map_err(|err| bounded_send_error("UI protocol stdio writer", err))
    }

    fn send_pong(&mut self, _payload: Vec<u8>) -> Result<()> {
        Ok(())
    }

    fn poll_event(&mut self) -> Result<Option<TransportEvent>> {
        let Some(event_rx) = self.event_rx.as_mut() else {
            return Ok(None);
        };

        match event_rx.try_recv() {
            Ok(event) => {
                if matches!(
                    event,
                    TransportEvent::Disconnected(_)
                        | TransportEvent::Error {
                            disconnect: true,
                            ..
                        }
                ) {
                    self.connected = false;
                }
                Ok(Some(event))
            }
            Err(mpsc::error::TryRecvError::Empty) => Ok(None),
            Err(mpsc::error::TryRecvError::Disconnected) => {
                self.connected = false;
                Ok(Some(TransportEvent::Disconnected(
                    "UI protocol stdio driver stopped; reconnect will relaunch on next send/read."
                        .into(),
                )))
            }
        }
    }
}

fn stdio_text_frame_event(text: String) -> TransportEvent {
    if text.len() > MAX_TEXT_FRAME_BYTES {
        return TransportEvent::Error {
            code: "frame_too_large".into(),
            message: format!(
                "UI protocol stdio frame is {} bytes; max is {MAX_TEXT_FRAME_BYTES}",
                text.len()
            ),
            disconnect: true,
        };
    }
    TransportEvent::Frame(TransportFrame::Text(text))
}

/// Per-line cap for child stderr: diagnostics only, so a small bound is fine.
const STDIO_STDERR_LINE_CAP: usize = 8 * 1024;
/// Ring bounds for retained child stderr (most recent wins).
const STDIO_STDERR_RING_MAX_LINES: usize = 20;
const STDIO_STDERR_RING_MAX_BYTES: usize = 8 * 1024;
/// Wall-clock budget for post-exit pipe drains and the bounded `child.wait()`
/// reap. Pipe data survives child death, but a grandchild inheriting the
/// write end could keep the pipe open forever — the budget guarantees the
/// Disconnected event is still emitted promptly.
const STDIO_EXIT_DRAIN_BUDGET: Duration = Duration::from_secs(2);

/// Outcome of reading one line through [`CappedLineReader`].
#[derive(Debug, PartialEq, Eq)]
enum CappedLine {
    /// A complete line (newline / trailing `\r` stripped, strict UTF-8).
    Line(String),
    /// The line exceeded the cap and was discarded up to (and including) its
    /// terminating newline; `discarded` counts the dropped bytes.
    TooLong { discarded: u64 },
    /// A complete line whose bytes were not valid UTF-8. Carries the lossy
    /// decoding for DIAGNOSTIC consumers (the stderr ring); the stdout frame
    /// path must NOT forward it as a frame — a mangled response's id is
    /// untrustworthy, so it is skipped with pending requests cancelled
    /// (same treatment as `TooLong`, codex round-2 P2).
    NotUtf8 { lossy: String },
    /// End of stream.
    Eof,
}

/// Line reader that never buffers more than `cap` bytes for a single line,
/// unlike `AsyncBufReadExt::lines()`, which accumulates the entire line in
/// memory before any size check can run. Once a line crosses the cap the
/// remainder is discarded (streamed, not buffered) until the next newline
/// and reported as [`CappedLine::TooLong`], so the reader recovers on the
/// following line.
///
/// Cancel-safe by construction: partial-line state lives in the struct, not
/// the future, so dropping a `next_line` future at a `select!` never loses
/// consumed bytes — the same guarantee `tokio::io::Lines` documents.
///
/// Non-UTF-8 bytes are decoded lossily (U+FFFD) instead of erroring the
/// transport down: one bad byte in a frame surfaces as a JSON decode error
/// for that frame rather than killing the child session.
struct CappedLineReader<R> {
    reader: R,
    cap: usize,
    buf: Vec<u8>,
    /// `Some(bytes_discarded_so_far)` while skipping an over-cap line to its
    /// terminating newline.
    discarding: Option<u64>,
}

impl<R: tokio::io::AsyncBufRead + Unpin> CappedLineReader<R> {
    fn new(reader: R, cap: usize) -> Self {
        Self {
            reader,
            cap,
            buf: Vec::new(),
            discarding: None,
        }
    }

    async fn next_line(&mut self) -> std::io::Result<CappedLine> {
        use tokio::io::AsyncBufReadExt;

        loop {
            let available = self.reader.fill_buf().await?;
            if available.is_empty() {
                // EOF: flush discard state, then any final unterminated line.
                if let Some(discarded) = self.discarding.take() {
                    return Ok(CappedLine::TooLong { discarded });
                }
                if self.buf.is_empty() {
                    return Ok(CappedLine::Eof);
                }
                return Ok(take_line(&mut self.buf));
            }

            let newline = available.iter().position(|&byte| byte == b'\n');
            match (self.discarding.is_some(), newline) {
                (true, Some(pos)) => {
                    let discarded = self.discarding.take().unwrap_or(0) + (pos as u64) + 1;
                    self.reader.consume(pos + 1);
                    return Ok(CappedLine::TooLong { discarded });
                }
                (true, None) => {
                    let chunk = available.len();
                    if let Some(discarded) = self.discarding.as_mut() {
                        *discarded += chunk as u64;
                    }
                    self.reader.consume(chunk);
                }
                (false, Some(pos)) => {
                    if self.buf.len() + pos > self.cap {
                        // Complete line, but over cap: drop it without ever
                        // materializing the full copy.
                        let discarded = (self.buf.len() + pos + 1) as u64;
                        self.buf = Vec::new();
                        self.reader.consume(pos + 1);
                        return Ok(CappedLine::TooLong { discarded });
                    }
                    self.buf.extend_from_slice(&available[..pos]);
                    self.reader.consume(pos + 1);
                    return Ok(take_line(&mut self.buf));
                }
                (false, None) => {
                    let chunk = available.len();
                    if self.buf.len() + chunk > self.cap {
                        // Crossed the cap mid-line: release the partial buffer
                        // and stream-discard until the newline.
                        self.discarding = Some((self.buf.len() + chunk) as u64);
                        self.buf = Vec::new();
                    } else {
                        self.buf.extend_from_slice(available);
                    }
                    self.reader.consume(chunk);
                }
            }
        }
    }
}

/// Take the accumulated line bytes: strips one trailing `\r` (CRLF input).
/// Strict UTF-8 yields [`CappedLine::Line`]; invalid bytes yield
/// [`CappedLine::NotUtf8`] with a lossy decoding for diagnostic consumers —
/// forwarding a lossily-mangled frame would decode as `malformed_json` with
/// an unknowable request id, silently leaking its pending-request entry.
fn take_line(buf: &mut Vec<u8>) -> CappedLine {
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    let bytes = std::mem::take(buf);
    match String::from_utf8(bytes) {
        Ok(line) => CappedLine::Line(line),
        Err(err) => CappedLine::NotUtf8 {
            lossy: String::from_utf8_lossy(err.as_bytes()).into_owned(),
        },
    }
}

/// Error event for a skipped over-cap stdio line. `disconnect: false` on
/// purpose: the child stays alive and the reader has already resynced to the
/// next line.
fn stdio_frame_too_large_skipped_event(discarded: u64) -> TransportEvent {
    TransportEvent::Error {
        code: "frame_too_large".into(),
        message: format!(
            "UI protocol stdio frame exceeded {MAX_TEXT_FRAME_BYTES} bytes ({discarded} bytes discarded); skipped to next line"
        ),
        disconnect: false,
    }
}

/// Error event for a skipped invalid-UTF-8 stdio line. Same non-fatal
/// semantics as [`stdio_frame_too_large_skipped_event`], and the same
/// pending-request cancellation in the backend: the frame may have been a
/// response whose id is now unknowable.
fn stdio_frame_not_utf8_skipped_event(lossy_len: usize) -> TransportEvent {
    TransportEvent::Error {
        code: "frame_not_utf8".into(),
        message: format!(
            "UI protocol stdio frame was not valid UTF-8 (~{lossy_len} bytes); skipped to next line"
        ),
        disconnect: false,
    }
}

/// Bounded ring of the most recent child stderr lines, kept so a nonzero
/// exit can report *why* the child died (previously stderr was read and
/// dropped).
#[derive(Debug, Default)]
struct StderrRing {
    lines: VecDeque<String>,
    bytes: usize,
}

impl StderrRing {
    fn push(&mut self, line: String) {
        self.bytes += line.len();
        self.lines.push_back(line);
        // Always keep at least the newest line, even if it alone exceeds the
        // byte budget.
        while self.lines.len() > 1
            && (self.lines.len() > STDIO_STDERR_RING_MAX_LINES
                || self.bytes > STDIO_STDERR_RING_MAX_BYTES)
        {
            if let Some(evicted) = self.lines.pop_front() {
                self.bytes -= evicted.len();
            }
        }
    }

    fn tail(&self) -> Option<String> {
        (!self.lines.is_empty()).then(|| {
            self.lines
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join("\n")
        })
    }
}

/// Disconnect message for a reaped stdio child: exit status plus, on failure,
/// the retained stderr tail (the actionable part of "my server won't start").
fn stdio_exit_disconnect_message(
    status: &std::io::Result<std::process::ExitStatus>,
    stderr_tail: Option<String>,
) -> String {
    let (base, failed) = match status {
        Ok(status) => (
            format!(
                "UI protocol stdio child exited with {status}; reconnect will relaunch on next send/read."
            ),
            !status.success(),
        ),
        Err(err) => (
            format!(
                "failed to wait for UI protocol stdio child: {err}; reconnect will relaunch on next send/read."
            ),
            true,
        ),
    };
    match stderr_tail {
        Some(tail) if failed => format!("{base}\nstderr tail:\n{tail}"),
        _ => base,
    }
}

/// Drain remaining stdout lines to EOF after child exit, forwarding them as
/// frames so responses already written to the pipe are not dropped. Bounded
/// by [`STDIO_EXIT_DRAIN_BUDGET`].
async fn drain_stdout_to_eof<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut CappedLineReader<R>,
    event_tx: &mpsc::Sender<TransportEvent>,
) {
    let _ = tokio::time::timeout(STDIO_EXIT_DRAIN_BUDGET, async {
        loop {
            match reader.next_line().await {
                Ok(CappedLine::Line(text)) => {
                    if event_tx.send(stdio_text_frame_event(text)).await.is_err() {
                        break;
                    }
                }
                Ok(CappedLine::TooLong { discarded }) => {
                    if event_tx
                        .send(stdio_frame_too_large_skipped_event(discarded))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Ok(CappedLine::NotUtf8 { lossy }) => {
                    if event_tx
                        .send(stdio_frame_not_utf8_skipped_event(lossy.len()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Ok(CappedLine::Eof) | Err(_) => break,
            }
        }
    })
    .await;
}

/// Drain remaining stderr lines to EOF into the ring after child exit so the
/// final error output (written just before death) reaches the disconnect
/// message. Bounded by [`STDIO_EXIT_DRAIN_BUDGET`].
async fn drain_stderr_to_eof<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut CappedLineReader<R>,
    ring: &mut StderrRing,
) {
    let _ = tokio::time::timeout(STDIO_EXIT_DRAIN_BUDGET, async {
        loop {
            match reader.next_line().await {
                Ok(CappedLine::Line(text)) => ring.push(text),
                Ok(CappedLine::TooLong { discarded }) => {
                    ring.push(format!("[stderr line dropped: {discarded} bytes]"));
                }
                Ok(CappedLine::NotUtf8 { lossy }) => ring.push(lossy),
                Ok(CappedLine::Eof) | Err(_) => break,
            }
        }
    })
    .await;
}

fn bounded_send_error(
    label: &str,
    err: mpsc::error::TrySendError<TransportCommand>,
) -> eyre::Report {
    match err {
        mpsc::error::TrySendError::Full(_) => {
            eyre!("{label} queue is full; reconnect will retry on next send/read")
        }
        mpsc::error::TrySendError::Closed(_) => eyre!("{label} is closed"),
    }
}

fn shell_command(command: &str) -> Command {
    // `cfg!(windows)` (runtime) rather than `#[cfg(windows)]` so BOTH branches
    // type-check on every host — the Windows path can't be cross-compiled from
    // macOS/Linux, so keeping it compiled everywhere is our only static check.
    if cfg!(windows) {
        let mut process = Command::new("cmd");
        process.arg("/C").arg(command);
        // Prepend the auto-installer's dir (`~\.octos\bin`) to the CHILD's PATH
        // so a bare `octos` in `command` resolves to the exe `backend_ensure`
        // dropped there — WITHOUT embedding a path in the command string, which
        // `cmd /C` + Rust arg-quoting mangle (that was the exit-1 launch bug).
        // Setting the child's env is not `unsafe` and never touches our own PATH.
        if let Some(bin) = crate::backend_ensure::install_bin_dir() {
            let mut path = bin.into_os_string();
            if let Some(existing) = std::env::var_os("PATH") {
                path.push(";"); // Windows PATH separator (this branch is Windows-only at runtime)
                path.push(existing);
            }
            process.env("PATH", path);
        }
        process
    } else {
        let mut process = Command::new("sh");
        process.arg("-c").arg(command);
        process
    }
}

impl ProtocolAppUiBackend {
    pub fn new(launch: AppUiLaunch) -> Self {
        let (runtime, runtime_error) = match Runtime::new() {
            Ok(runtime) => (Some(runtime), None),
            Err(err) => (None, Some(err.to_string())),
        };

        Self {
            launch,
            runtime,
            runtime_error,
            driver: None,
            connection_state: ProtocolConnectionState::Disconnected,
            reconnect: ReconnectBackoff::default(),
            disconnected_status_reported: false,
            fatal_error: None,
            reopen_session: None,
            pending_launch_resolve: None,
            confirmed_reopen_session: None,
            confirmed_session_scopes: Vec::new(),
            reconnect_session_scopes: VecDeque::new(),
            reconnect_open_barrier: None,
            session_open_required: false,
            deferred_until_reconnect_open: VecDeque::new(),
            sending_reconnect_open: false,
            backend_relaunch_reconcile_pending: false,
            client_hello_barrier: None,
            capabilities_barrier: None,
            stdio_child_served_frame: false,
            ws_connect_in_flight: false,
            refresh_capabilities_on_reconnect: false,
            queue: VecDeque::new(),
            protocol: ProtocolExchange::default(),
        }
    }

    /// Enqueue a `ClientEvent` while enforcing `MAX_CLIENT_EVENT_QUEUE`.
    /// When at capacity, drops the oldest coalescable low-priority streaming
    /// event so control/terminal/error events are preserved and memory stays
    /// strictly bounded.
    fn enqueue_event(&mut self, event: ClientEvent) {
        if self.queue.len() >= MAX_CLIENT_EVENT_QUEUE {
            let drop_pos = self.queue.iter().position(Self::is_droppable_delta);
            if let Some(idx) = drop_pos {
                self.queue.remove(idx);
            } else {
                self.queue.pop_front();
            }
        }
        self.queue.push_back(event);
    }

    fn is_droppable_delta(event: &ClientEvent) -> bool {
        matches!(
            event,
            ClientEvent::App(inner)
                if matches!(
                    inner.as_ref(),
                    AppUiEvent::Progress(_)
                        | AppUiEvent::Protocol(
                            UiNotification::MessageDelta(_)
                                | UiNotification::ReasoningDelta(_)
                                | UiNotification::TaskOutputDelta(_)
                                | UiNotification::AgentOutputDelta(_)
                                | UiNotification::ToolProgress(_)
                        )
                )
        )
    }

    fn endpoint_label(&self) -> Result<String> {
        self.launch
            .endpoint
            .as_ref()
            .map(|endpoint| endpoint.label().to_string())
            .ok_or_else(|| eyre!("--mode protocol requires --endpoint <ws://...|wss://...> or --stdio-command <CMD>"))
    }

    fn ensure_driver(&mut self) -> Result<()> {
        if self.driver.is_none() {
            let endpoint =
                self.launch.endpoint.as_ref().ok_or_else(|| {
                    eyre!("--mode protocol requires --endpoint <ws://...|wss://...> or --stdio-command <CMD>")
                })?;
            self.driver = Some(ProtocolTransportDriver::from_endpoint(endpoint)?);
        }
        Ok(())
    }

    fn ensure_connected(&mut self) -> Result<()> {
        if self
            .driver
            .as_ref()
            .is_some_and(ProtocolTransportDriver::is_connected)
        {
            return Ok(());
        }

        // Fatal, non-retryable: the backend refused to start because another
        // serve owns the data dir. Never respawn — that was the crash-loop. The
        // user-facing error was already emitted once in `mark_disconnected`; keep
        // this return quiet (like the backoff gate below).
        if let Some(reason) = &self.fatal_error {
            return Err(eyre!("{reason}"));
        }

        // Backoff gate: `ensure_connected` runs on every event-loop tick and
        // every send, so a dead endpoint must not be re-dialed each time —
        // return a quiet error without attempting until the schedule allows.
        let now = Instant::now();
        if !self.reconnect.should_attempt(now) {
            return Err(eyre!(
                "reconnect is backing off after {} consecutive failure(s)",
                self.reconnect.consecutive_failures()
            ));
        }

        self.ensure_driver()?;
        // Compute the reconnect reopen target BEFORE borrowing `driver` mutably
        // (and before `mark_connected` clears `disconnected_status_reported`).
        let mut reopen_commands = if self.disconnected_status_reported {
            self.reopen_session_open_commands()
        } else {
            VecDeque::new()
        };
        let runtime = self
            .runtime
            .as_ref()
            .ok_or_else(|| runtime_unavailable(self.runtime_error.as_deref()))?;
        let driver = self
            .driver
            .as_mut()
            .ok_or_else(|| eyre!("UI protocol transport driver is not initialized"))?;

        if let Err(err) = driver.connect(runtime) {
            self.reconnect.record_failure(now);
            return Err(err);
        }
        let reconnected_stdio_child = driver.is_stdio_child();
        // A new child (or socket) has not served anything yet.
        self.stdio_child_served_frame = false;
        self.ws_connect_in_flight = !reconnected_stdio_child;
        if reconnected_stdio_child {
            self.reconnect.record_success(now);
        }
        let endpoint = driver.label().to_string();
        self.mark_connected(&endpoint);
        if reconnected_stdio_child {
            self.start_stdio_client_hello()?;
        }
        self.refresh_capabilities_after_reconnect()?;
        // #27: replay the session bootstrap BEFORE the session reopen — the
        // store's launch/resolve went out on the now-dead connection, its
        // result died with it, and the store only dispatches it once per
        // capabilities advertisement, so without the replay the TUI shows
        // "reconnected" while onboarding/routing never re-runs (the P3
        // "假重连": composer input silently went nowhere).
        // `reopen_command.is_some()` marks a REAL reconnect (it is computed
        // only when a disconnect was reported) — replay the cached bootstrap
        // only then, never on the first connect of `bootstrap` itself.
        if !reopen_commands.is_empty()
            && let Some(params) = self.pending_launch_resolve.clone()
        {
            self.send(AppUiCommand::LaunchResolve(params))?;
        }
        if let Some(command) = reopen_commands.pop_front() {
            self.reconnect_session_scopes = reopen_commands;
            self.sending_reconnect_open = true;
            let result = self.send(command);
            self.sending_reconnect_open = false;
            result?;
        } else {
            // No session scope exists to establish. Reconcile immediately;
            // the scoped path queues this only after its `session/opened`.
            self.queue_pending_backend_relaunch_reconcile();
        }
        Ok(())
    }

    fn start_stdio_client_hello(&mut self) -> Result<()> {
        let request = self
            .protocol
            .build_client_hello_request(appui_feature_tokens_for(old_server_features_requested()));
        let request_id = request.id.clone();
        let text = serde_json::to_string(&request)
            .wrap_err("failed to encode stdio client_hello request")?;
        self.client_hello_barrier = Some(RequestBarrier {
            request_id: request_id.clone(),
            started_at: Instant::now(),
        });
        let send_result = self
            .driver
            .as_mut()
            .ok_or_else(|| eyre!("UI protocol transport driver is not initialized"))?
            .send_text(text);
        if let Err(err) = send_result {
            self.client_hello_barrier = None;
            self.protocol.pending_requests.remove(&request_id);
            self.mark_disconnected(
                "UI protocol disconnected during stdio feature negotiation; reconnect will retry.",
            );
            return Err(err).wrap_err("failed to send stdio client_hello request");
        }
        Ok(())
    }

    #[cfg(test)]
    fn is_connected(&self) -> bool {
        self.driver
            .as_ref()
            .is_some_and(ProtocolTransportDriver::is_connected)
    }

    fn mark_connected(&mut self, endpoint: &str) {
        let should_report_reconnect = self.disconnected_status_reported;
        self.connection_state = ProtocolConnectionState::Connected;
        self.disconnected_status_reported = false;

        if should_report_reconnect {
            self.enqueue_event(
                AppUiEvent::Status(AppUiStatus {
                    message: format!("UI protocol reconnected to {endpoint}."),
                })
                .into(),
            );
            // A stdio reconnect spawned a NEW child process: none of the old
            // client's turns can still be in flight there, but the app may
            // still show one as live from the dead child. The new daemon may
            // also emit its own recovered continuation before scoped reopen,
            // so latch the reconcile here and deliver it only after scope is
            // established (or immediately when there is no reopen target).
            if self
                .driver
                .as_ref()
                .is_some_and(ProtocolTransportDriver::is_stdio_child)
            {
                self.backend_relaunch_reconcile_pending = true;
                // Stamp the connection epoch BEFORE any frame of the
                // replacement child can be read (`next_event` drains this
                // queue first), so the store can tell the dead child's
                // latched turns from turns the new child starts itself
                // (a resumed continuation announced before the scoped open).
                self.enqueue_event(ClientEvent::BackendConnectionEpoch);
            }
        }
    }

    fn queue_pending_backend_relaunch_reconcile(&mut self) {
        if std::mem::take(&mut self.backend_relaunch_reconcile_pending) {
            self.enqueue_event(ClientEvent::BackendRelaunched);
        }
    }

    fn mark_disconnected(&mut self, message: impl Into<String>) {
        let message = message.into();

        // The backend refused to start because another octos serve already owns
        // this data directory (redb single-writer). Respawning it would only
        // crash again — the silent ~5s loop the user hit with two octoscode
        // windows. Latch a fatal state (suppresses reconnect in
        // `ensure_connected`) and surface one clear, terminal error INSTEAD OF
        // the raw stderr status (suppressed below). Latch once so a
        // backoff-driven repeat is quiet.
        let is_fatal_conflict = message.contains(DATA_DIR_LOCKED_MARKER);
        if is_fatal_conflict && self.fatal_error.is_none() {
            let explanation =
                "Another octoscode is already running and using this data directory, so this \
                 window can't start its own backend (the database allows only one at a time). \
                 Close the other octoscode window (or any `octos serve`), then restart this one. \
                 To run two at once, start this one in a workspace with its own data directory."
                    .to_string();
            self.fatal_error = Some(explanation.clone());
            self.enqueue_event(
                AppUiEvent::Error(AppUiError {
                    code: DATA_DIR_LOCKED_CODE.to_string(),
                    message: explanation,
                })
                .into(),
            );
        }

        if let Some(driver) = self.driver.as_mut() {
            driver.disconnect();
        }
        // No-op when there was no live connection, so the repeated
        // mark_disconnected calls made while backing off cannot push the
        // reconnect schedule forward.
        self.reconnect.record_disconnect(Instant::now());
        self.refresh_capabilities_on_reconnect = true;
        self.client_hello_barrier = None;
        self.capabilities_barrier = None;
        self.reconnect_open_barrier = None;
        self.reconnect_session_scopes.clear();
        // A command deferred behind this connection's barriers never crosses
        // to the replacement child: it has no pending entry (so it would be
        // flushed silently after the NEXT scoped open, on top of the store's
        // own relaunch re-stage — a duplicate `turn/start`) or, worse, it
        // would ride an unrelated child. Cancel it explicitly like a timed-out
        // barrier does; the store re-stages a dead `turn/start` from its gate.
        let deferred: Vec<_> = self.deferred_until_reconnect_open.drain(..).collect();
        for command in deferred {
            self.enqueue_event(command_error_event(
                &command,
                "request_cancelled",
                format!(
                    "{} request cancelled because the connection was lost before the scoped session opened: {message}",
                    command.method()
                ),
            ));
        }
        let cancelled_requests = self.protocol.cancel_pending_requests(&message);

        let should_report = self.connection_state != ProtocolConnectionState::Disconnected
            || !self.disconnected_status_reported;
        self.connection_state = ProtocolConnectionState::Disconnected;
        self.ws_connect_in_flight = false;

        if should_report {
            // Suppress the raw stderr-tail status for the fatal-conflict case:
            // the clean, actionable error above is what the user should read, and
            // a following Status would overwrite it in the status line.
            if !is_fatal_conflict {
                self.queue
                    .push_back(AppUiEvent::Status(AppUiStatus { message }).into());
            }
            self.disconnected_status_reported = true;
        }
        self.queue
            .extend(cancelled_requests.into_iter().filter_map(|cancelled| {
                (!cancelled.is_capabilities_probe()).then_some(cancelled.into_client_event())
            }));
    }

    fn launch_session_open_command(&self) -> Option<AppUiCommand> {
        self.launch.session_id.clone().map(|session_id| {
            // Same workspace-root precedence as the reconnect reopen: prefer
            // the session's server-confirmed root over `launch.cwd` so a
            // relaunch from a different shell directory does not rescope the
            // launch session (#476).
            let cwd = self
                .protocol
                .session_workspace_roots
                .get(&session_id)
                .cloned()
                .or_else(|| self.launch.cwd.clone());
            AppUiCommand::OpenSession(SessionOpenParams {
                client_commands: None,
                session_id,
                topic: None,
                profile_id: self.launch.profile_id.clone(),
                cwd,
                sandbox: None,
                after: None,
                session_ref: None,
                work_mode: None,
            })
        })
    }

    /// Record the reconnect reopen target from an outgoing command so a
    /// reconnect re-opens the user's CURRENT session, not the fixed launch
    /// `--session`.
    ///
    /// Both `OpenSession` (initial launch open, explicit open) and
    /// `HydrateSession` (the `/resume` path — store.rs returns a
    /// `HydrateSession`, never an `OpenSession`) mark the session the user has
    /// switched their attention to. Hydration has no scope authority: for a
    /// known session it reuses the full confirmed open, including sandbox
    /// narrowing. `send` scopes an unknown hydrate through an explicit open
    /// barrier before it reaches this helper.
    ///
    /// The resume cursor is reset — `command_with_resume_cursor` refills it from
    /// `session_cursors` at reopen time so we resume from the latest seq rather
    /// than a stale one captured here.
    ///
    /// Purely-local session-pane switches are surfaced by the store as an
    /// explicit `OpenSession`, so this target also follows tab navigation.
    ///
    /// An `OpenSession` becomes only the CANDIDATE: it is promoted to
    /// [`Self::confirmed_reopen_session`] when its scoped `session/opened`
    /// lands, and reverted to the previous confirmed target if the server
    /// rejects it. A `HydrateSession` must never invent a confirmed scope from
    /// launch defaults or overwrite the restrictions of an existing one.
    fn record_reopen_target(&mut self, command: &AppUiCommand) {
        let params = match command {
            AppUiCommand::OpenSession(params) => SessionOpenParams {
                after: None,
                ..params.clone()
            },
            AppUiCommand::HydrateSession(params) => {
                let Some(params) = self
                    .confirmed_session_scopes
                    .iter()
                    .find(|scope| scope.session_id == params.session_id)
                    .cloned()
                else {
                    return;
                };
                self.confirmed_reopen_session = Some(params.clone());
                params
            }
            _ => return,
        };
        self.reopen_session = Some(params);
    }

    fn open_before_unknown_hydrate(&self, command: &AppUiCommand) -> Option<AppUiCommand> {
        let AppUiCommand::HydrateSession(params) = command else {
            return None;
        };
        if self
            .confirmed_session_scopes
            .iter()
            .any(|scope| scope.session_id == params.session_id)
        {
            return None;
        }
        Some(AppUiCommand::OpenSession(SessionOpenParams {
            client_commands: None,
            session_id: params.session_id.clone(),
            topic: None,
            profile_id: self.launch.profile_id.clone(),
            cwd: self
                .protocol
                .session_workspace_roots
                .get(&params.session_id)
                .cloned()
                .or_else(|| self.launch.cwd.clone()),
            sandbox: None,
            after: None,
            session_ref: None,
            work_mode: None,
        }))
    }

    fn remember_confirmed_session_scope(&mut self, params: SessionOpenParams) {
        self.confirmed_session_scopes
            .retain(|known| known.session_id != params.session_id);
        self.confirmed_session_scopes.push(params);
    }

    fn reopen_session_open_commands(&self) -> VecDeque<AppUiCommand> {
        let current = self.reopen_session_open_command();
        let current_session = current.as_ref().and_then(|command| match command {
            AppUiCommand::OpenSession(params) => Some(&params.session_id),
            _ => None,
        });
        let mut commands: VecDeque<_> = self
            .confirmed_session_scopes
            .iter()
            .filter(|params| Some(&params.session_id) != current_session)
            .map(|params| {
                let mut params = params.clone();
                if let Some(root) = self
                    .protocol
                    .session_workspace_roots
                    .get(&params.session_id)
                {
                    params.cwd = Some(root.clone());
                }
                AppUiCommand::OpenSession(params)
            })
            .collect();
        commands.extend(current);
        commands
    }

    /// The session to re-open after a reconnect: the most recently opened
    /// session (tracks the current selection), falling back to the launch
    /// `--session` when nothing has been opened yet.
    fn reopen_session_open_command(&self) -> Option<AppUiCommand> {
        // Prefer the session's server-confirmed workspace root for the reopen
        // cwd: a bare `octoscode` (no --cwd) falls back to the shell's
        // current_dir for `launch.cwd`, which may differ from the session's
        // workspace. Reopening with the shell's cwd rescopes the session to
        // the wrong `~cwd-<hash>` and presents an empty session (#476). The
        // captured root is the authoritative scope; `launch.cwd` is only the
        // launch-time request and must not override it.
        self.reopen_session
            .clone()
            .map(|mut params| {
                if let Some(root) = self
                    .protocol
                    .session_workspace_roots
                    .get(&params.session_id)
                {
                    params.cwd = Some(root.clone());
                }
                AppUiCommand::OpenSession(params)
            })
            .or_else(|| self.launch_session_open_command())
    }

    fn send_capabilities_request(&mut self) -> Result<()> {
        self.send(AppUiCommand::ListConfigCapabilities(
            ConfigCapabilitiesListParams {},
        ))
    }

    fn refresh_capabilities_after_reconnect(&mut self) -> Result<()> {
        if !self.refresh_capabilities_on_reconnect {
            return Ok(());
        }
        self.refresh_capabilities_on_reconnect = false;
        if let Err(err) = self.send_capabilities_request() {
            self.refresh_capabilities_on_reconnect = true;
            return Err(err);
        }
        Ok(())
    }

    fn build_tracked_request(
        &mut self,
        command: AppUiCommand,
    ) -> Result<RpcRequest<serde_json::Value>> {
        let command = self.fill_session_list_cwd(command);
        let command = self.fill_session_open_cwd(command);
        self.protocol.build_tracked_request(command)
    }

    /// Scope an outgoing `session/open` that carries no `cwd` to the session's
    /// server-confirmed workspace root, when one was captured from an earlier
    /// `session/opened` (#476). The store's local tab-switch open takes its
    /// cwd only from the per-session runtime status, which may not exist yet;
    /// a cwd-less open would let the server rescope the session to its
    /// default workspace. Mirrors [`Self::fill_session_list_cwd`]: only fills
    /// when the caller left `cwd` unset (an explicit cwd — reconnect reopen,
    /// launch open, a test — is preserved) and leaves it absent when no root
    /// is known, so the server fallback is unchanged.
    fn fill_session_open_cwd(&self, command: AppUiCommand) -> AppUiCommand {
        let AppUiCommand::OpenSession(mut params) = command else {
            return command;
        };
        if params.cwd.is_none() {
            params.cwd = self
                .protocol
                .session_workspace_roots
                .get(&params.session_id)
                .cloned();
        }
        AppUiCommand::OpenSession(params)
    }

    /// Stamp the launch workspace cwd onto an outgoing `session/list` request
    /// so a server with per-project session storage (`appui.sessions_in_cwd`)
    /// lists THIS project's sessions rather than the global/per-profile store.
    ///
    /// Reuses the exact same `self.launch.cwd` the client already sends on
    /// `session/open` (see [`Self::launch_session_open_command`] and
    /// `bootstrap`), so `/resume` and the `/sessions` picker scope to the
    /// current project. Only fills when the caller left `cwd` unset — the
    /// store always constructs `SessionListParams { cwd: None, work_mode: None }`, and an
    /// explicit cwd (e.g. a test) is preserved.
    ///
    /// Backward compatible with old servers: when `launch.cwd` is `None` the
    /// params still serialize to the historical empty object `{}`, and a
    /// server without the `appui.sessions_in_cwd` flag (or one that never
    /// negotiated `session.workspace_cwd.v1`) simply ignores the field. This
    /// mirrors how `session/open` already sends `cwd` unconditionally from
    /// this layer — the transport does not track the negotiated capability
    /// set (the store does), and sending an ignored `cwd` is harmless.
    fn fill_session_list_cwd(&self, command: AppUiCommand) -> AppUiCommand {
        let AppUiCommand::ListSessions(mut params) = command else {
            return command;
        };
        if params.cwd.is_none() {
            params.cwd = self.launch.cwd.clone();
        }
        AppUiCommand::ListSessions(params)
    }

    fn decode_rpc_text(&mut self, text: &str) -> Result<Option<ClientEvent>> {
        let response_request = response_request_id(text).and_then(|request_id| {
            self.protocol
                .pending_requests
                .get(&request_id)
                .cloned()
                .map(|pending| (request_id, pending))
        });
        let event = self.protocol.decode_rpc_text(text)?;
        for followup in self.protocol.take_followup_requests() {
            let followup_id = followup.id.clone();
            let followup_method = followup.method.clone();
            let encoded = serde_json::to_string(&followup)
                .wrap_err("failed to encode internal follow-up JSON-RPC request")?;
            if let Err(err) = self.send_text(encoded) {
                self.protocol.remove_pending_request(&followup_id);
                self.mark_disconnected(format!(
                    "UI protocol disconnected while sending {followup_method} follow-up: {err:#}"
                ));
                return Ok(self.queue.pop_front());
            }
        }
        let Some((request_id, pending)) = response_request else {
            return Ok(event);
        };

        if pending.method == APPUI_METHOD_CLIENT_HELLO
            && self
                .client_hello_barrier
                .as_ref()
                .is_some_and(|barrier| barrier.request_id == request_id)
        {
            self.client_hello_barrier = None;
            self.protocol.pending_requests.remove(&request_id);
            let negotiated = matches!(event, Some(ClientEvent::Capabilities(_)));
            if !negotiated {
                self.enqueue_event(
                    AppUiEvent::Status(AppUiStatus {
                        message: "Server does not support stdio client feature negotiation; using legacy defaults."
                            .into(),
                    })
                    .into(),
                );
            }
            self.flush_deferred_after_protocol_barrier();
            return if negotiated {
                Ok(event)
            } else {
                Ok(self.queue.pop_front())
            };
        }

        if pending.method == crate::model::APPUI_METHOD_CONFIG_CAPABILITIES_LIST
            && self
                .capabilities_barrier
                .as_ref()
                .is_some_and(|barrier| barrier.request_id == request_id)
        {
            self.capabilities_barrier = None;
            if self.protocol.wire == oup_v2::WireProtocol::Unknown {
                self.protocol.wire = oup_v2::WireProtocol::V1;
            }
            self.flush_deferred_after_protocol_barrier();
        }

        if pending.method == methods::SESSION_OPEN
            && self
                .reconnect_open_barrier
                .as_ref()
                .is_some_and(|barrier| barrier.request.request_id == request_id)
        {
            let expected_session = self
                .reconnect_open_barrier
                .as_ref()
                .map(|barrier| barrier.session_id.clone());
            let opened_session = opened_session_from_client_event(event.as_ref());
            let matches_expected = opened_session == expected_session
                || (self.protocol.wire == oup_v2::WireProtocol::V2
                    && expected_session.as_ref().is_some_and(SessionKey::is_empty)
                    && opened_session.as_ref().is_some_and(|sid| !sid.is_empty()));
            if matches_expected {
                if expected_session.as_ref().is_some_and(SessionKey::is_empty)
                    && let (Some(reopen), Some(assigned)) =
                        (self.reopen_session.as_mut(), opened_session)
                {
                    reopen.session_id = assigned;
                }
                self.reconnect_open_barrier = None;
                self.session_open_required = false;
                // The server confirmed this scope: promote the candidate so a
                // later rejected open has a known-good target to fall back to.
                self.confirmed_reopen_session = self.reopen_session.clone();
                if let Some(params) = self.confirmed_reopen_session.clone() {
                    self.remember_confirmed_session_scope(params);
                }
                // Queue the clear BEFORE releasing deferred session commands.
                // `next_event` drains this queue before reading their replies,
                // so the store sees: stray startup events -> session/opened ->
                // relaunch reconcile -> any newly submitted scoped turn.
                if let Some(command) = self.reconnect_session_scopes.pop_front() {
                    self.sending_reconnect_open = true;
                    let result = self.send(command);
                    self.sending_reconnect_open = false;
                    result?;
                } else {
                    self.queue_pending_backend_relaunch_reconcile();
                    self.flush_deferred_after_protocol_barrier();
                }
            } else if response_is_rpc_error(text) {
                // The transport is healthy, but the requested scope was NOT
                // established. Keep global discovery/corrective opens usable;
                // reject scoped follow-ups rather than letting turn/start
                // establish an unscoped affinity. A queued corrective open
                // re-arms the barrier before its own follow-ups are sent.
                self.reconnect_open_barrier = None;
                self.session_open_required = true;
                self.reconnect_session_scopes.clear();
                self.reopen_session = self.confirmed_reopen_session.clone();
                self.queue_pending_backend_relaunch_reconcile();
                self.flush_deferred_after_protocol_barrier();
            } else {
                // Ambiguous: a success response that did not name the expected
                // session (mismatched id, malformed `opened`). The server may
                // have scoped the connection to something we did not ask for,
                // so tearing the transport down and reopening the remembered
                // session is the only way back to a known scope.
                self.fail_session_open_barrier(format!(
                    "session/open request {request_id} did not return the expected scoped session"
                ));
            }
        }
        Ok(event)
    }

    fn defer_until_protocol_barrier(
        &mut self,
        command: AppUiCommand,
        waiting_on: &str,
    ) -> Result<()> {
        if self.deferred_until_reconnect_open.len() >= MAX_PENDING_REQUESTS {
            self.enqueue_event(
                command_error_event(&command,
                    "protocol_barrier_queue_full",
                    format!(
                        "{waiting_on} is still pending; refusing to queue {} after {MAX_PENDING_REQUESTS} deferred request(s)",
                        command.method()
                    ),
                ),
            );
        } else {
            self.deferred_until_reconnect_open.push_back(command);
        }
        Ok(())
    }

    fn flush_deferred_after_protocol_barrier(&mut self) {
        while let Some(command) = self.deferred_until_reconnect_open.pop_front() {
            if let Err(error) = self.send(command.clone()) {
                self.deferred_until_reconnect_open.push_front(command);
                self.enqueue_event(
                    AppUiEvent::Error(AppUiError {
                        code: "reconnect_followup_deferred".into(),
                        message: format!(
                            "session reopened, but a deferred follow-up is still waiting: {error:#}"
                        ),
                    })
                    .into(),
                );
                break;
            }
            if self.client_hello_barrier.is_some()
                || self.capabilities_barrier.is_some()
                || self.reconnect_open_barrier.is_some()
            {
                break;
            }
        }
    }

    fn reject_command_without_confirmed_open(&mut self, command: AppUiCommand) {
        let message = format!(
            "{} was not sent because session/open was rejected; open the intended session successfully before retrying",
            command.method()
        );
        if matches!(command, AppUiCommand::HydrateSession(_)) {
            self.enqueue_event(command_error_event(
                &command,
                "session_open_rejected",
                message,
            ));
            return;
        }
        let event = match command {
            // A generic request_cancelled automatically re-stages turn/start
            // in the store. Use its typed terminal to settle exactly this
            // submission, retain its prompt/error, and avoid a retry loop.
            AppUiCommand::SubmitPrompt(params) => AppUiEvent::Protocol(UiNotification::TurnError(
                octos_ui_protocol::ui_protocol::TurnErrorEvent {
                    token_usage: None,
                    partial_result: None,
                    session_id: params.session_id,
                    topic: params.topic,
                    turn_id: params.turn_id,
                    code: "session_open_rejected".into(),
                    message,
                },
            )),
            _ => app_error("session_open_rejected", message),
        };
        self.enqueue_event(event.into());
    }

    /// Tear down the scoped-open barrier when scope establishment is
    /// AMBIGUOUS — a success response naming a different session, a malformed
    /// `opened`, or no response at all (timeout). A definite RPC rejection is
    /// NOT routed here (see `decode_rpc_text`): the server answered on a live
    /// connection, so the transport stays up but scoped work fails closed.
    fn fail_session_open_barrier(&mut self, reason: String) {
        let request_id = self
            .reconnect_open_barrier
            .take()
            .map(|barrier| barrier.request.request_id);
        if let Some(request_id) = request_id {
            self.protocol.pending_requests.remove(&request_id);
        }
        let deferred: Vec<_> = self.deferred_until_reconnect_open.drain(..).collect();
        for command in deferred {
            self.enqueue_event(command_error_event(
                &command,
                "request_cancelled",
                format!(
                    "{} request cancelled because the scoped session did not open: {reason}",
                    command.method()
                ),
            ));
        }
        self.mark_disconnected(format!(
            "UI protocol scope establishment failed: {reason}; reconnect will retry the remembered session."
        ));
    }

    /// The first frame from a connection ends its startup grace: restart the
    /// clocks of any armed barrier so the steady-state deadlines count from
    /// the moment the server is demonstrably serving, not from spawn.
    fn note_connection_served_frame(&mut self) {
        if self.stdio_child_served_frame {
            return;
        }
        self.stdio_child_served_frame = true;
        let now = Instant::now();
        if let Some(barrier) = self.client_hello_barrier.as_mut() {
            barrier.started_at = now;
        }
        if let Some(barrier) = self.capabilities_barrier.as_mut() {
            barrier.started_at = now;
        }
        if let Some(barrier) = self.reconnect_open_barrier.as_mut() {
            barrier.request.started_at = now;
        }
    }

    /// True while a stdio child is connected but has not produced a frame:
    /// its bootstrap is still running and barrier deadlines use the startup
    /// grace instead of the steady-state values.
    fn stdio_child_startup_pending(&self) -> bool {
        self.driver
            .as_ref()
            .is_some_and(ProtocolTransportDriver::is_stdio_child)
            && !self.stdio_child_served_frame
    }

    fn check_protocol_barrier_timeouts(&mut self) {
        if self.ws_connect_in_flight {
            return;
        }
        let now = Instant::now();
        let startup_pending = self.stdio_child_startup_pending();
        let hello_deadline = if startup_pending {
            STDIO_CHILD_STARTUP_GRACE
        } else {
            CLIENT_HELLO_RESPONSE_TIMEOUT
        };
        let capabilities_deadline = if startup_pending {
            STDIO_CHILD_STARTUP_GRACE
        } else {
            CAPABILITIES_RESPONSE_TIMEOUT
        };
        let open_deadline = if startup_pending {
            STDIO_CHILD_STARTUP_GRACE
        } else {
            SESSION_OPEN_RESPONSE_TIMEOUT
        };
        if self.client_hello_barrier.as_ref().is_some_and(|barrier| {
            now.saturating_duration_since(barrier.started_at) >= hello_deadline
        }) {
            if let Some(barrier) = self.client_hello_barrier.take() {
                self.protocol.pending_requests.remove(&barrier.request_id);
            }
            self.enqueue_event(
                AppUiEvent::Status(AppUiStatus {
                    message: "Stdio feature negotiation timed out; using legacy server defaults."
                        .into(),
                })
                .into(),
            );
            self.flush_deferred_after_protocol_barrier();
        }
        if self.capabilities_barrier.as_ref().is_some_and(|barrier| {
            now.saturating_duration_since(barrier.started_at) >= capabilities_deadline
        }) {
            if let Some(barrier) = self.capabilities_barrier.take() {
                self.protocol.pending_requests.remove(&barrier.request_id);
            }
            if self.protocol.wire == oup_v2::WireProtocol::Unknown {
                self.protocol.wire = oup_v2::WireProtocol::V1;
            }
            self.flush_deferred_after_protocol_barrier();
        }
        if self.reconnect_open_barrier.as_ref().is_some_and(|barrier| {
            now.saturating_duration_since(barrier.request.started_at) >= open_deadline
        }) {
            self.fail_session_open_barrier("session/open response timed out".into());
        }
    }

    fn readonly_allows_command(command: &AppUiCommand) -> bool {
        matches!(
            command,
            AppUiCommand::ListConfigCapabilities(_)
                | AppUiCommand::OpenSession(_)
                | AppUiCommand::ReadSessionStatus(_)
                | AppUiCommand::SessionBtw(_)
                | AppUiCommand::ListModels(_)
                | AppUiCommand::ListApprovalScopes(_)
                | AppUiCommand::ListPermissionProfiles(_)
                | AppUiCommand::ListMcpStatus(_)
                | AppUiCommand::ListToolStatus(_)
                | AppUiCommand::ListMcpConfig(_)
                | AppUiCommand::ListToolConfig(_)
                | AppUiCommand::GetDiffPreview(_)
                | AppUiCommand::GetWorkspaceDiff { .. }
                | AppUiCommand::ReadTaskOutput(_)
                | AppUiCommand::ReadTaskArtifact(_)
                | AppUiCommand::HydrateSession(_)
                | AppUiCommand::ListSessions(_)
                | AppUiCommand::ProfileList(_)
                | AppUiCommand::LaunchResolve(_)
                | AppUiCommand::ListTasks(_)
                | AppUiCommand::GetThreadGraph(_)
                | AppUiCommand::GetTurnState(_)
                | AppUiCommand::AuthStatus(_)
                | AppUiCommand::AuthMe(_)
                | AppUiCommand::ProfileLlmCatalog(_)
                | AppUiCommand::ProfileLlmList(_)
                | AppUiCommand::ProfileLlmFetchModels(_)
                | AppUiCommand::ProfileSubProvidersList(_)
                | AppUiCommand::SnapshotList(_)
                | AppUiCommand::CronList(_)
                | AppUiCommand::MonitorList(_)
                // octos#1801 v2: `peer/gather` only reads brief/result files
                // off the peer blackboard — readonly viewers may gather.
                | AppUiCommand::PeerGather(_)
                | AppUiCommand::ProfileSkillsList(_)
                | AppUiCommand::ProfileSkillsRegistrySearch(_)
                // M15-E read-only autonomy inspection. Reconnect
                // hydration depends on these, and `--readonly` users
                // still want to see backend agent/goal/loop state.
                | AppUiCommand::ListAgents(_)
                | AppUiCommand::WorkspaceTeam(crate::workspace_team::Command::List { .. })
                | AppUiCommand::ReadAgentStatus(_)
                | AppUiCommand::ReadAgentOutput(_)
                | AppUiCommand::ListAgentArtifacts(_)
                | AppUiCommand::ReadAgentArtifact(_)
                | AppUiCommand::GetSessionGoal(_)
                | AppUiCommand::ListLoops(_)
        )
    }

    fn send_text(&mut self, text: String) -> Result<()> {
        self.ensure_connected()?;
        let send_result = self
            .driver
            .as_mut()
            .ok_or_else(|| eyre!("UI protocol transport driver is not initialized"))?
            .send_text(text);

        match send_result {
            Ok(()) => Ok(()),
            Err(err) => {
                self.mark_disconnected(
                    "UI protocol disconnected while sending; reconnect will retry on next send/read.",
                );
                Err(err).wrap_err("failed to send UI protocol request")
            }
        }
    }

    fn read_next_transport_event(&mut self) -> Result<Option<TransportEvent>> {
        if let Err(err) = self.ensure_connected() {
            self.mark_disconnected(format!(
                "UI protocol disconnected; reconnect will retry on next send/read: {err:#}"
            ));
            return Ok(None);
        }

        let read_result = self
            .driver
            .as_mut()
            .ok_or_else(|| eyre!("UI protocol transport driver is not initialized"))?
            .poll_event();

        match read_result {
            Ok(event) => {
                // A delivered data frame proves the connection is real, so
                // the reconnect failure streak resets (control frames such as
                // WS Close don't count — a connect/close loop must still back
                // off).
                if matches!(
                    event,
                    Some(TransportEvent::Frame(
                        TransportFrame::Text(_) | TransportFrame::Binary(_)
                    ))
                ) {
                    self.reconnect.record_frame();
                    self.note_connection_served_frame();
                }
                Ok(event)
            }
            Err(err) => {
                self.mark_disconnected(
                    "UI protocol disconnected while reading; reconnect will retry on next send/read.",
                );
                self.enqueue_event(
                    AppUiEvent::Error(AppUiError {
                        code: "transport_read".into(),
                        message: format!("failed to read UI protocol transport message: {err}"),
                    })
                    .into(),
                );
                Ok(None)
            }
        }
    }

    fn handle_transport_event(&mut self, event: TransportEvent) -> Result<Option<ClientEvent>> {
        match event {
            TransportEvent::Connected => {
                self.ws_connect_in_flight = false;
                let now = Instant::now();
                self.reconnect.record_success(now);
                if let Some(barrier) = &mut self.client_hello_barrier {
                    barrier.started_at = now;
                }
                if let Some(barrier) = &mut self.capabilities_barrier {
                    barrier.started_at = now;
                }
                if let Some(barrier) = &mut self.reconnect_open_barrier {
                    barrier.request.started_at = now;
                }
                Ok(None)
            }
            TransportEvent::Frame(frame) => self.handle_transport_frame(frame),
            TransportEvent::Disconnected(message) => {
                self.mark_disconnected(message);
                Ok(self.queue.pop_front())
            }
            TransportEvent::Error {
                code,
                message,
                disconnect,
            } => {
                if disconnect {
                    self.mark_disconnected(
                        "UI protocol disconnected; reconnect will retry on next send/read.",
                    );
                } else if code == "frame_too_large" || code == "frame_not_utf8" {
                    // A skipped stdio line (over-cap, or invalid UTF-8) may
                    // have BEEN the response to an in-flight request — its id
                    // is unknowable (the frame was discarded before decode),
                    // so the matching `pending_requests` entry would otherwise
                    // leak forever and repeated bad responses would wedge
                    // sends at MAX_PENDING_REQUESTS. Cancel pending requests
                    // like the disconnect path does, but keep the connection
                    // up.
                    let reason = if code == "frame_not_utf8" {
                        "response may have been discarded (frame was not valid UTF-8)"
                    } else {
                        "response may have been discarded (frame too large)"
                    };
                    let cancelled = self.protocol.cancel_pending_requests(reason);
                    self.queue
                        .extend(cancelled.into_iter().filter_map(|cancelled| {
                            (!cancelled.is_capabilities_probe())
                                .then_some(cancelled.into_client_event())
                        }));
                }
                self.queue
                    .push_back(AppUiEvent::Error(AppUiError { code, message }).into());
                Ok(self.queue.pop_front())
            }
        }
    }

    fn handle_transport_frame(&mut self, frame: TransportFrame) -> Result<Option<ClientEvent>> {
        match frame {
            TransportFrame::Text(text) => self.decode_rpc_text(&text),
            TransportFrame::Binary(bytes) => {
                let text = match String::from_utf8(bytes) {
                    Ok(text) => text,
                    Err(err) => {
                        return Ok(Some(
                            AppUiEvent::Error(AppUiError {
                                code: "malformed_frame".into(),
                                message: format!(
                                    "UI protocol binary frame was not UTF-8 JSON: {err}"
                                ),
                            })
                            .into(),
                        ));
                    }
                };
                self.decode_rpc_text(&text)
            }
            TransportFrame::Ping(payload) => {
                let pong_result = self
                    .driver
                    .as_mut()
                    .ok_or_else(|| eyre!("UI protocol transport driver is not initialized"))?
                    .send_pong(payload);
                if let Err(err) = pong_result {
                    self.mark_disconnected(
                        "UI protocol disconnected while sending pong; reconnect will retry on next send/read.",
                    );
                    self.enqueue_event(
                        AppUiEvent::Error(AppUiError {
                            code: "transport_send".into(),
                            message: format!("failed to send UI protocol pong: {err}"),
                        })
                        .into(),
                    );
                    return Ok(self.queue.pop_front());
                }
                Ok(None)
            }
            TransportFrame::Pong => Ok(None),
            TransportFrame::Close => {
                self.mark_disconnected(
                    "UI protocol WebSocket closed; reconnect will retry on next send/read.",
                );
                Ok(self.queue.pop_front())
            }
        }
    }

    #[allow(unreachable_patterns)]
    fn enqueue_readonly_blocked_response(&mut self, command: AppUiCommand) {
        let method = command.method().to_string();
        match command {
            AppUiCommand::SubmitPrompt(params) => {
                self.enqueue_event(
                    AppUiEvent::Protocol(UiNotification::Warning(WarningEvent {
                        session_id: params.session_id,
                        turn_id: Some(params.turn_id),
                        code: "readonly".into(),
                        message: "Read-only mode blocks turn/start; no network request was sent."
                            .into(),
                    }))
                    .into(),
                );
            }
            AppUiCommand::InterruptTurn(_)
            | AppUiCommand::RespondApproval(_)
            | AppUiCommand::RespondUserQuestion(_)
            | AppUiCommand::SetPermissionProfile(_)
            | AppUiCommand::AuthSendCode(_)
            | AppUiCommand::AuthVerify(_)
            | AppUiCommand::AuthLogout(_)
            | AppUiCommand::ProfileLocalCreate(_)
            | AppUiCommand::ProfileSetDefault(_)
            | AppUiCommand::ProfileDelete(_)
            | AppUiCommand::ProfileLlmUpsert(_)
            | AppUiCommand::ProfileLlmDelete(_)
            | AppUiCommand::SnapshotRestore(_)
            | AppUiCommand::SessionFork(_)
            | AppUiCommand::GoalOperatorTransition(_)
            | AppUiCommand::CronCreate(_)
            | AppUiCommand::CronToggle(_)
            | AppUiCommand::CronDelete(_)
            | AppUiCommand::CronRunNow(_)
            | AppUiCommand::MonitorCreate(_)
            | AppUiCommand::MonitorPause(_)
            | AppUiCommand::MonitorResume(_)
            | AppUiCommand::MonitorDelete(_)
            | AppUiCommand::PeerPrepare(_)
            | AppUiCommand::TurnSteer(_)
            | AppUiCommand::ProfileSubProvidersUpsert(_)
            | AppUiCommand::ProfileSubProvidersRemove(_)
            | AppUiCommand::ProfileLlmSelect(_)
            | AppUiCommand::ProfileLlmTest(_)
            | AppUiCommand::ProfileSkillsInstall(_)
            | AppUiCommand::ProfileSkillsRemove(_)
            | AppUiCommand::UpsertMcpConfig(_)
            | AppUiCommand::DeleteMcpConfig(_)
            | AppUiCommand::SetMcpConfigEnabled(_)
            | AppUiCommand::TestMcpConfig(_)
            | AppUiCommand::SetToolConfigEnabled(_)
            | AppUiCommand::UpsertToolConfig(_)
            | AppUiCommand::DeleteToolConfig(_)
            | AppUiCommand::TestToolConfig(_)
            // M15-era + session/review/model mutations: expected readonly
            // blocks, labeled like the set above. Without these arms they
            // fell into the `_` fallback, which mislabels the block as an
            // "unexpectedly blocked read-style" readonly_policy bug.
            | AppUiCommand::SessionRollback(_)
            | AppUiCommand::StartReview(_)
            | AppUiCommand::WorkspaceTeam(_)
            | AppUiCommand::SelectModel(_)
            | AppUiCommand::CancelTask(_)
            | AppUiCommand::RestartTaskFromNode(_)
            | AppUiCommand::InterruptAgent(_)
            | AppUiCommand::CloseAgent(_)
            | AppUiCommand::SetSessionGoal(_)
            | AppUiCommand::ClearSessionGoal(_)
            | AppUiCommand::CreateLoop(_)
            | AppUiCommand::DeleteLoop(_)
            | AppUiCommand::PauseLoop(_)
            | AppUiCommand::ResumeLoop(_)
            | AppUiCommand::FireLoopNow(_)
            | AppUiCommand::CompactContext(_)
            | AppUiCommand::SetCompactionMode(_) => {
                self.enqueue_event(
                    AppUiEvent::Error(AppUiError {
                        code: "readonly".into(),
                        message: format!(
                            "Read-only mode blocks {method}; no network request was sent."
                        ),
                    })
                    .into(),
                );
            }
            _ => {
                self.enqueue_event(
                    AppUiEvent::Error(AppUiError {
                        code: "readonly_policy".into(),
                        message: format!(
                            "Read-only mode unexpectedly blocked read-style {method}; no network request was sent."
                        ),
                    })
                    .into(),
                );
            }
        };
    }
}

impl AppUiBackend for ProtocolAppUiBackend {
    fn bootstrap(&mut self) -> Result<AppUiSnapshot> {
        let endpoint = self.endpoint_label()?;
        if let Err(err) = self.ensure_connected() {
            if self.launch.readonly {
                let message =
                    format!("Protocol backend read-only; no network connection opened: {err:#}");
                self.mark_disconnected(message.clone());
                return Ok(protocol_readonly_offline_snapshot_from_launch(
                    &self.launch,
                    &endpoint,
                    message,
                ));
            }
            return Err(err);
        }

        self.send_capabilities_request()?;
        if let Some(profile_id) = self.launch.profile_id.clone() {
            self.send(AppUiCommand::ProfileLlmList(ProfileLlmListParams {
                profile_id: Some(profile_id),
            }))?;
        }

        if let Some(session_id) = self.launch.session_id.clone() {
            self.send(AppUiCommand::OpenSession(
                octos_ui_protocol::ui_protocol::SessionOpenParams {
                    client_commands: None,
                    session_id,
                    topic: None,
                    profile_id: self.launch.profile_id.clone(),
                    cwd: self.launch.cwd.clone(),
                    sandbox: None,
                    after: None,
                    session_ref: None,
                    work_mode: None,
                },
            ))?;
        }

        Ok(protocol_snapshot_from_launch(&self.launch, &endpoint))
    }

    fn send(&mut self, command: AppUiCommand) -> Result<()> {
        self.check_protocol_barrier_timeouts();
        // `!`-bang local exec is a client-local action, not a backend turn:
        // intercept it before the readonly gate and before any JSON-RPC
        // encoding. The real event loop consumes it first because only that
        // layer can safely hand the controlling terminal to the child.
        if let AppUiCommand::LocalShellExec { cmd, local_id } = command {
            // The event loop normally consumes this variant before it can
            // reach the transport because only that layer owns the TUI's
            // raw-mode and alternate-screen state. Fail closed if a future
            // call site bypasses the handoff instead of silently recreating
            // the detached-stdin hang this mode exists to prevent.
            self.queue
                .push_back(ClientEvent::LocalShellResult(LocalShellResultEvent {
                    local_id,
                    cmdline: cmd,
                    cwd: std::env::current_dir()
                        .ok()
                        .map(|path| path.display().to_string()),
                    stdout: String::new(),
                    stderr: t!("status.bang_terminal_handoff_missed").into_owned(),
                    exit_code: None,
                    duration_ms: 0,
                    truncated: false,
                }));
            return Ok(());
        }

        if self.launch.readonly && !Self::readonly_allows_command(&command) {
            self.enqueue_readonly_blocked_response(command);
            return Ok(());
        }

        if self.protocol.pending_requests.len() >= MAX_PENDING_REQUESTS {
            // M22-B: include the rejected method in the error
            // message so onboarding (and any future callers) can
            // attribute pre-send rejections back to the command
            // that was just blocked. Without this the store cannot
            // tell which command lost its slot in the queue.
            let method = command.method();
            // #28a: the wording lives in the shared contract above — the
            // store's matcher discriminates the SAME constants.
            let message =
                pre_send_pending_cap_message(method, self.protocol.pending_requests.len());
            // #22b-r1: a hydrate refusal is attributable LOCALLY from the
            // in-hand command — emit the attributed event so the store
            // releases only that session's marker.
            let event: ClientEvent = if let AppUiCommand::HydrateSession(params) = &command {
                ClientEvent::HydrateError(crate::client_event::HydrateErrorClientEvent {
                    session_id: params.session_id.clone(),
                    code: "too_many_pending_requests".into(),
                    message,
                })
            } else {
                AppUiEvent::Error(AppUiError {
                    code: "too_many_pending_requests".into(),
                    message,
                })
                .into()
            };
            self.enqueue_event(event);
            return Ok(());
        }

        // Only run the pre-connect oversize preflight when disconnected or
        // behind a handshake/reconnect barrier (so an intrinsically oversized
        // payload never triggers a reconnect or sits in a barrier queue). On
        // the steady-state connected path, the tracked-wire serialization
        // below enforces MAX_TEXT_FRAME_BYTES in a single pass with zero
        // double serialization.
        let needs_preflight = self.connection_state != ProtocolConnectionState::Connected
            || self.client_hello_barrier.is_some()
            || self.capabilities_barrier.is_some()
            || self.reconnect_open_barrier.is_some();
        if needs_preflight {
            let preview_id = format!("tui-{}", self.protocol.next_request_id.saturating_add(1));
            let preview_command =
                self.fill_session_open_cwd(self.fill_session_list_cwd(command.clone()));
            let preview = rpc_request_from_command(preview_id.clone(), preview_command)?;
            let preview_bytes = serde_json::to_vec(&preview)
                .wrap_err("failed to encode JSON-RPC request preflight")?
                .len();
            if preview_bytes > MAX_TEXT_FRAME_BYTES {
                self.enqueue_event(command_error_event(
                    &command,
                    "frame_too_large",
                    frame_too_large_message(command.method(), &preview_id, preview_bytes),
                ));
                return Ok(());
            }
        }

        // A fresh stdio connection first negotiates its feature set through
        // the server-supported `client_hello` RPC. Hold all public commands
        // until that response (or compatibility fallback) so concurrent OUP
        // handlers cannot observe a pre-negotiation session/open.
        self.ensure_connected()?;
        if self.client_hello_barrier.is_some() {
            self.defer_until_protocol_barrier(command, "stdio client feature negotiation")?;
            return Ok(());
        }

        // Wait for the initial `config/capabilities/list` response before
        // serializing follow-up bootstrap commands so OUP v2 servers receive
        // translated wire payloads from the very first RPC.
        if self.capabilities_barrier.is_some()
            && !matches!(command, AppUiCommand::ListConfigCapabilities(_))
        {
            self.defer_until_protocol_barrier(command, "config/capabilities/list")?;
            return Ok(());
        }

        // Every session/open — reconnect-generated or locally selected — is a
        // scoped affinity barrier. Wire order is insufficient because OUP
        // dispatches requests concurrently.
        let may_cross_reconnect_barrier = self.sending_reconnect_open
            || matches!(command, AppUiCommand::ListConfigCapabilities(_));
        if self.reconnect_open_barrier.is_some() && !may_cross_reconnect_barrier {
            self.defer_until_protocol_barrier(command, "session/open")?;
            return Ok(());
        }

        if self.session_open_required
            && !matches!(
                command,
                AppUiCommand::OpenSession(_)
                    | AppUiCommand::ListSessions(_)
                    | AppUiCommand::ListConfigCapabilities(_)
                    | AppUiCommand::LaunchResolve(_)
            )
            && !command.method().starts_with("profile/")
            && !command.method().starts_with("auth/")
        {
            self.reject_command_without_confirmed_open(command);
            return Ok(());
        }

        if let Some(open) = self.open_before_unknown_hydrate(&command) {
            self.send(open)?;
            if self.reconnect_open_barrier.is_some()
                && self.deferred_until_reconnect_open.len() < MAX_PENDING_REQUESTS
            {
                // This expands the current FIFO item in place: hydration must
                // still precede the commands that were queued after it.
                self.deferred_until_reconnect_open.push_front(command);
            } else {
                self.reject_command_without_confirmed_open(command);
            }
            return Ok(());
        }

        // Record the reconnect reopen target AFTER the readonly/pending-cap
        // gates (so a genuinely-rejected command never becomes the reopen
        // target) and before `build_tracked_request` consumes `command`.
        self.record_reopen_target(&command);
        // #27: cache the session bootstrap dispatch for replay after a
        // reconnect — see the field doc. Same gate placement: a genuinely
        // rejected command (readonly / pending-cap) never enters the cache.
        if let AppUiCommand::LaunchResolve(params) = &command {
            self.pending_launch_resolve = Some(params.clone());
        }

        let arming_capabilities_barrier =
            matches!(command, AppUiCommand::ListConfigCapabilities(_))
                && self.protocol.wire == oup_v2::WireProtocol::Unknown
                && self.capabilities_barrier.is_none();
        let opening_session = match &command {
            AppUiCommand::OpenSession(params) => Some(params.session_id.clone()),
            _ => None,
        };
        let request = self.build_tracked_request(command)?;
        let request_id = request.id.clone();
        let method = request.method.clone();
        let text = serde_json::to_string(&request).wrap_err("failed to encode JSON-RPC request")?;
        if text.len() > MAX_TEXT_FRAME_BYTES {
            // #22b-r1: recover the hydrate session attribution before dropping
            // the pending entry.
            let removed = self.protocol.remove_pending_request(&request_id);
            let hydrate_session = removed.as_ref().and_then(|p| p.hydrate_session.clone());
            let target_session = removed.and_then(|p| p.target_session);
            let message = frame_too_large_message(method.as_str(), &request_id, text.len());
            let event: ClientEvent = if let Some(session_id) = hydrate_session {
                ClientEvent::HydrateError(crate::client_event::HydrateErrorClientEvent {
                    session_id,
                    code: "frame_too_large".into(),
                    message,
                })
            } else if is_typed_attributed_error_method(method.as_str()) {
                ClientEvent::RpcError(crate::client_event::RpcErrorClientEvent {
                    code: "frame_too_large".into(),
                    message,
                    method: method.clone(),
                    request_id: Some(request_id),
                    session_id: target_session,
                })
            } else {
                AppUiEvent::Error(AppUiError {
                    code: "frame_too_large".into(),
                    message,
                })
                .into()
            };
            self.enqueue_event(event);
            return Ok(());
        }

        if arming_capabilities_barrier {
            self.capabilities_barrier = Some(RequestBarrier {
                request_id: request_id.clone(),
                started_at: Instant::now(),
            });
        }
        if let Some(session_id) = opening_session {
            self.reconnect_open_barrier = Some(SessionOpenBarrier {
                request: RequestBarrier {
                    request_id: request_id.clone(),
                    started_at: Instant::now(),
                },
                session_id,
            });
        }

        if let Err(err) = self.send_text(text) {
            // Remove the pending entry before mark_disconnected so that
            // cancel_pending_requests does not emit a duplicate "cancelled"
            // event for this request on top of the transport_send error below.
            // #22b-r1: recover the hydrate session attribution (see above).
            let hydrate_session = self
                .protocol
                .remove_pending_request(&request_id)
                .and_then(|pending| pending.hydrate_session);
            self.mark_disconnected(format!(
                "UI protocol disconnected; reconnect will retry on next send/read: {err:#}"
            ));
            let message = transport_send_message(method.as_str(), &request_id, &err);
            let event: ClientEvent = match hydrate_session {
                Some(session_id) => {
                    ClientEvent::HydrateError(crate::client_event::HydrateErrorClientEvent {
                        session_id,
                        code: "transport_send".into(),
                        message,
                    })
                }
                None => AppUiEvent::Error(AppUiError {
                    code: "transport_send".into(),
                    message,
                })
                .into(),
            };
            self.enqueue_event(event);
        }

        Ok(())
    }

    fn next_event(&mut self) -> Result<Option<ClientEvent>> {
        self.check_protocol_barrier_timeouts();
        let event = if let Some(event) = self.queue.pop_front() {
            Some(event)
        } else {
            loop {
                let Some(event) = self.read_next_transport_event()? else {
                    break self.queue.pop_front();
                };

                if let Some(event) = self.handle_transport_event(event)? {
                    break Some(event);
                }
            }
        };
        // #27: a delivered launch/resolve result answers the cached bootstrap
        // dispatch — drop the replay copy so a LATER reconnect does not
        // re-issue an already-answered resolve. (Error/cancel paths leave the
        // cache armed: the store treats those as terminal for this connection,
        // but a subsequent reconnect still needs the resolve re-issued.)
        if matches!(event, Some(ClientEvent::LaunchResolve(_))) {
            self.pending_launch_resolve = None;
        }
        Ok(event)
    }
}

fn runtime_unavailable(error: Option<&str>) -> eyre::Report {
    eyre!(
        "failed to create tokio runtime for UI protocol backend: {}",
        error.unwrap_or("unknown runtime initialization error")
    )
}

/// Build the cross-platform `(program, args)` for running `cmd` through the
/// system shell, mirroring octos conventions: `sh -c <cmd>` on unix,
/// `cmd /C <cmd>` on windows. The command string is passed as a single
/// argument so the shell — not us — does the word splitting.
fn local_shell_command_args(cmd: &str) -> (&'static str, Vec<String>) {
    if cfg!(windows) {
        ("cmd", vec!["/C".to_string(), cmd.to_string()])
    } else {
        ("sh", vec!["-c".to_string(), cmd.to_string()])
    }
}

/// Install a process-lifetime parent signal shield for terminal-generated
/// cancellation while a `!` child is in the foreground process group. In TUI
/// raw mode Ctrl+C is delivered as a key event, so keeping this handler for the
/// rest of the process does not change the normal double-Ctrl+C / Ctrl+Q UX.
/// A spawned shell resets caught signals to their defaults on exec and still
/// terminates normally. `signal-hook` provides the equivalent SIGINT handling
/// on Windows consoles; SIGQUIT only exists on Unix.
pub(crate) fn install_local_shell_parent_signal_shield() -> std::io::Result<()> {
    use std::sync::{Arc, OnceLock, atomic::AtomicBool};

    static INSTALL_ERROR: OnceLock<Option<String>> = OnceLock::new();
    let error = INSTALL_ERROR.get_or_init(|| {
        let intercepted = Arc::new(AtomicBool::new(false));
        let sigint_error = signal_hook::flag::register(
            signal_hook::consts::signal::SIGINT,
            Arc::clone(&intercepted),
        )
        .err()
        .map(|err| format!("failed to shield parent from SIGINT: {err}"));
        if sigint_error.is_some() {
            return sigint_error;
        }

        #[cfg(not(windows))]
        {
            signal_hook::flag::register(signal_hook::consts::signal::SIGQUIT, intercepted)
                .err()
                .map(|err| format!("failed to shield parent from SIGQUIT: {err}"))
        }
        #[cfg(windows)]
        {
            None
        }
    });

    match error {
        Some(error) => Err(std::io::Error::other(error.clone())),
        None => Ok(()),
    }
}

/// Run a terminal-attached `!` command synchronously with all three standard
/// streams inherited from octoscode. The event loop disables raw mode and
/// clears/reserves its inline viewport around this call, so prompts,
/// device-login selectors, editors, and password input see a real controlling
/// terminal while child output remains in normal-screen scrollback.
/// There is intentionally no timeout: once the terminal is handed to the child,
/// cancellation belongs to that child (normally Ctrl+C) just as it does in a
/// regular shell.
pub(crate) fn run_attached_local_shell_command(
    cmd: String,
    cwd: Option<std::path::PathBuf>,
    local_id: String,
) -> LocalShellResultEvent {
    let started = std::time::Instant::now();
    let cwd_display = cwd
        .as_ref()
        .map(|path| path.display().to_string())
        .or_else(|| {
            std::env::current_dir()
                .ok()
                .map(|path| path.display().to_string())
        });
    let (program, args) = local_shell_command_args(&cmd);
    let mut builder = std::process::Command::new(program);
    builder
        .args(&args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    if let Some(cwd) = cwd {
        builder.current_dir(cwd);
    }

    if let Err(err) = install_local_shell_parent_signal_shield() {
        return LocalShellResultEvent {
            local_id,
            cmdline: cmd,
            cwd: cwd_display,
            stdout: String::new(),
            stderr: t!("status.bang_terminal_prepare_failed", error = err).into_owned(),
            exit_code: None,
            duration_ms: started.elapsed().as_millis() as u64,
            truncated: false,
        };
    }

    match builder.status() {
        Ok(status) => LocalShellResultEvent {
            local_id,
            cmdline: cmd,
            cwd: cwd_display,
            stdout: String::new(),
            stderr: if status.code().is_none() {
                t!("status.bang_terminal_signalled").into_owned()
            } else {
                String::new()
            },
            exit_code: status.code(),
            duration_ms: started.elapsed().as_millis() as u64,
            truncated: false,
        },
        Err(err) => LocalShellResultEvent {
            local_id,
            cmdline: cmd,
            cwd: cwd_display,
            stdout: String::new(),
            stderr: t!("status.bang_terminal_spawn_failed", error = err).into_owned(),
            exit_code: None,
            duration_ms: started.elapsed().as_millis() as u64,
            truncated: false,
        },
    }
}

fn websocket_request(
    endpoint: &str,
    auth_token: Option<&str>,
    profile_id: Option<&str>,
) -> Result<WsRequest> {
    let mut request = endpoint
        .into_client_request()
        .wrap_err("failed to build UI protocol WebSocket request")?;

    if let Some(token) = auth_token.map(str::trim).filter(|token| !token.is_empty()) {
        let value = format!("Bearer {token}")
            .parse()
            .wrap_err("failed to build UI protocol Authorization header")?;
        request.headers_mut().insert("Authorization", value);
    }
    if let Some(profile_id) = profile_id
        .map(str::trim)
        .filter(|profile| !profile.is_empty())
    {
        let value = profile_id
            .parse()
            .wrap_err("failed to build UI protocol X-Profile-Id header")?;
        request.headers_mut().insert("X-Profile-Id", value);
    }
    request.headers_mut().insert(
        "X-Octos-Ui-Features",
        appui_feature_header_value()
            .parse()
            .wrap_err("failed to build UI protocol feature header")?,
    );

    Ok(request)
}

/// Build the `X-Octos-Ui-Features` negotiation value.
///
/// Normally the TUI advertises the full modern feature set. When
/// `OCTOSCODE_OLD_SERVER_FEATURES=1` is set it advertises only the
/// pre-autonomy baseline, dropping the coding autonomy / agent-control /
/// goal / loop / harness-task-control features. This lets the onboarding
/// soak exercise the genuine old-server fallback path (header-negotiated):
/// a backend that never advertises supervised-task inspection, so the TUI
/// must hide those controls and never probe `review/start`, `task/list`,
/// or `task/artifact/*`.
fn appui_feature_header_value() -> String {
    appui_feature_header_for(old_server_features_requested())
}

fn old_server_features_requested() -> bool {
    std::env::var("OCTOSCODE_OLD_SERVER_FEATURES").as_deref() == Ok("1")
}

fn appui_feature_header_for(old_server: bool) -> String {
    appui_feature_tokens_for(old_server).join(", ")
}

fn appui_feature_tokens_for(old_server: bool) -> Vec<String> {
    let baseline = [
        UI_PROTOCOL_FEATURE_APPROVAL_TYPED_V1,
        UI_PROTOCOL_FEATURE_AUXILIARY_REST_TO_WS_V1,
        UI_PROTOCOL_FEATURE_PANE_SNAPSHOTS_V1,
        UI_PROTOCOL_FEATURE_SESSION_WORKSPACE_CWD_V1,
        UI_PROTOCOL_FEATURE_SESSION_HYDRATE_V1,
        UI_PROTOCOL_FEATURE_USER_QUESTION_V1,
    ];
    if old_server {
        return baseline.into_iter().map(str::to_owned).collect();
    }
    [
        UI_PROTOCOL_FEATURE_APPROVAL_TYPED_V1,
        // session/list (and therefore /resume) is gated by this feature on
        // both transports, including servers using the compatibility baseline.
        UI_PROTOCOL_FEATURE_AUXILIARY_REST_TO_WS_V1,
        UI_PROTOCOL_FEATURE_PANE_SNAPSHOTS_V1,
        UI_PROTOCOL_FEATURE_SESSION_WORKSPACE_CWD_V1,
        UI_PROTOCOL_FEATURE_CODING_AUTONOMY_V1,
        UI_PROTOCOL_FEATURE_CODING_AGENT_CONTROL_V1,
        UI_PROTOCOL_FEATURE_CODING_GOAL_RUNTIME_V1,
        UI_PROTOCOL_FEATURE_CODING_LOOP_RUNTIME_V1,
        UI_PROTOCOL_FEATURE_HARNESS_TASK_CONTROL_V1,
        UI_PROTOCOL_FEATURE_SESSION_HYDRATE_V1,
        UI_PROTOCOL_FEATURE_USER_QUESTION_V1,
        UI_PROTOCOL_FEATURE_CONTEXT_LIFECYCLE_V1,
        UI_PROTOCOL_FEATURE_PLAN_TODOS_V1,
        crate::model::APPUI_FEATURE_BACKGROUND_ACTIVITY_V1,
        UI_PROTOCOL_FEATURE_PROJECTION_ENVELOPE_V2,
        crate::model::APPUI_FEATURE_TURN_STEER_DROPPED_V1,
        crate::model::APPUI_FEATURE_CONTEXT_SEMANTIC_CACHE_V1,
        crate::model::APPUI_FEATURE_JUDGE_DECISIONS_V1,
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}

fn protocol_snapshot_from_launch(launch: &AppUiLaunch, endpoint: &str) -> AppUiSnapshot {
    let sessions = launch
        .session_id
        .clone()
        .map(|session_id| AppUiSession {
            id: session_id,
            title: "Protocol session".into(),
            profile_id: launch.profile_id.clone(),
            // Connection/read-only state belongs to snapshot.status below,
            // not canonical conversation history. An invisible local system
            // placeholder shifts the committed prefix and makes the first
            // hydrate re-flush a user prompt already in native scrollback.
            messages: Vec::new(),
            tasks: vec![],
            live_reply: None,
        })
        .into_iter()
        .collect();

    AppUiSnapshot {
        sessions,
        selected_session: 0,
        status: if launch.readonly && launch.session_id.is_some() {
            "Protocol backend connected read-only; session/open sent.".into()
        } else if launch.readonly {
            "Protocol backend connected read-only. Pass --session to open an existing session."
                .into()
        } else if launch.session_id.is_some() {
            "Protocol backend connected; session/open sent.".into()
        } else {
            "Protocol backend connected. Pass --session to open an interactive session.".into()
        },
        target: Some(protocol_target_label(endpoint)),
        readonly: launch.readonly,
    }
}

fn protocol_target_label(endpoint: &str) -> String {
    if is_websocket_url(endpoint) {
        endpoint.into()
    } else {
        format!("stdio:{}", redact_secret_assignments(endpoint))
    }
}

/// Redact secret-bearing `NAME=VALUE` assignments inside a displayed
/// stdio backend command. A `--stdio-command` may carry an inline
/// `env DEEPSEEK_API_KEY=sk-...` prefix; the raw value must never reach
/// a rendered status pane (it ends up in tmux/screen captures and soak
/// artifacts). Only the value of an assignment whose name looks like a
/// credential (`*KEY`, `*TOKEN`, `*SECRET`, `*PASSWORD`, `*_API_KEY`) is
/// masked — the command structure stays visible for debugging.
fn redact_secret_assignments(command: &str) -> String {
    command
        .split(' ')
        .map(|token| match token.split_once('=') {
            Some((name, value)) if !value.is_empty() && is_secret_env_name(name) => {
                format!("{name}=<redacted>")
            }
            _ => token.to_string(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_secret_env_name(name: &str) -> bool {
    let upper = name.trim().to_ascii_uppercase();
    upper.ends_with("KEY")
        || upper.ends_with("TOKEN")
        || upper.ends_with("SECRET")
        || upper.ends_with("PASSWORD")
        || upper.contains("API_KEY")
}

#[cfg(any(test, feature = "mock-backend"))]
fn tui_capabilities() -> UiProtocolCapabilities {
    let mut capabilities = UiProtocolCapabilities::first_server_slice();
    if !capabilities
        .supported_features
        .iter()
        .any(|feature| feature == UI_PROTOCOL_FEATURE_PROJECTION_ENVELOPE_V2)
    {
        capabilities
            .supported_features
            .push(UI_PROTOCOL_FEATURE_PROJECTION_ENVELOPE_V2.into());
    }
    if !capabilities.supports_feature(crate::model::APPUI_FEATURE_CONTEXT_SEMANTIC_CACHE_V1) {
        capabilities
            .supported_features
            .push(crate::model::APPUI_FEATURE_CONTEXT_SEMANTIC_CACHE_V1.into());
    }
    for method in [
        crate::model::APPUI_METHOD_CONFIG_CAPABILITIES_LIST,
        crate::model::APPUI_METHOD_SESSION_STATUS_READ,
        crate::model::APPUI_METHOD_MODEL_LIST,
        crate::model::APPUI_METHOD_MODEL_SELECT,
        crate::model::APPUI_METHOD_MCP_STATUS_LIST,
        crate::model::APPUI_METHOD_TOOL_STATUS_LIST,
        crate::model::APPUI_METHOD_AUTH_STATUS,
        crate::model::APPUI_METHOD_AUTH_SEND_CODE,
        crate::model::APPUI_METHOD_AUTH_VERIFY,
        crate::model::APPUI_METHOD_AUTH_ME,
        crate::model::APPUI_METHOD_AUTH_LOGOUT,
        crate::model::APPUI_METHOD_PROFILE_LOCAL_CREATE,
        methods::PROFILE_LIST,
        methods::PROFILE_SET_DEFAULT,
        methods::PROFILE_DELETE,
        crate::model::APPUI_METHOD_PROFILE_LLM_CATALOG,
        crate::model::APPUI_METHOD_PROFILE_LLM_UPSERT,
        crate::model::APPUI_METHOD_PROFILE_LLM_DELETE,
        crate::model::APPUI_METHOD_PROFILE_LLM_TEST,
        crate::model::APPUI_METHOD_PROFILE_LLM_FETCH_MODELS,
        crate::model::APPUI_METHOD_PROFILE_SKILLS_LIST,
        crate::model::APPUI_METHOD_PROFILE_SKILLS_REGISTRY_SEARCH,
        crate::model::APPUI_METHOD_PROFILE_SKILLS_INSTALL,
        crate::model::APPUI_METHOD_PROFILE_SKILLS_REMOVE,
    ] {
        if !capabilities
            .supported_methods
            .iter()
            .any(|existing| existing == method)
        {
            capabilities.supported_methods.push(method.into());
        }
    }
    capabilities
}

fn protocol_readonly_offline_snapshot_from_launch(
    launch: &AppUiLaunch,
    endpoint: &str,
    status: String,
) -> AppUiSnapshot {
    let mut snapshot = protocol_snapshot_from_launch(launch, endpoint);
    snapshot.status = status;
    snapshot
}

#[allow(unreachable_patterns)]
fn rpc_request_from_command(
    id: String,
    command: AppUiCommand,
) -> Result<RpcRequest<serde_json::Value>> {
    let method = command.method().to_string();
    let params = match command {
        AppUiCommand::OpenSession(params) => serde_json::to_value(params),
        AppUiCommand::ListConfigCapabilities(params) => serde_json::to_value(params),
        AppUiCommand::ReadSessionStatus(params) => serde_json::to_value(params),
        AppUiCommand::SessionBtw(params) => serde_json::to_value(params),
        AppUiCommand::CompactContext(params) => serde_json::to_value(params),
        AppUiCommand::SetCompactionMode(params) => serde_json::to_value(params),
        AppUiCommand::SubmitPrompt(params) => serde_json::to_value(params),
        AppUiCommand::InterruptTurn(params) => serde_json::to_value(params),
        AppUiCommand::ListModels(params) => serde_json::to_value(params),
        AppUiCommand::SelectModel(params) => serde_json::to_value(params),
        AppUiCommand::RespondApproval(params) => serde_json::to_value(params),
        AppUiCommand::RespondUserQuestion(params) => serde_json::to_value(params),
        AppUiCommand::ListApprovalScopes(params) => serde_json::to_value(params),
        AppUiCommand::ListPermissionProfiles(params) => serde_json::to_value(params),
        AppUiCommand::SetPermissionProfile(params) => serde_json::to_value(params),
        AppUiCommand::ListMcpStatus(params) => serde_json::to_value(params),
        AppUiCommand::ListToolStatus(params) => serde_json::to_value(params),
        AppUiCommand::ListMcpConfig(params) => serde_json::to_value(params),
        AppUiCommand::UpsertMcpConfig(params) => serde_json::to_value(params),
        AppUiCommand::DeleteMcpConfig(params) => serde_json::to_value(params),
        AppUiCommand::SetMcpConfigEnabled(params) => serde_json::to_value(params),
        AppUiCommand::TestMcpConfig(params) => serde_json::to_value(params),
        AppUiCommand::ListToolConfig(params) => serde_json::to_value(params),
        AppUiCommand::SetToolConfigEnabled(params) => serde_json::to_value(params),
        AppUiCommand::UpsertToolConfig(params) => serde_json::to_value(params),
        AppUiCommand::DeleteToolConfig(params) => serde_json::to_value(params),
        AppUiCommand::TestToolConfig(params) => serde_json::to_value(params),
        AppUiCommand::GetDiffPreview(params) => serde_json::to_value(params),
        AppUiCommand::GetWorkspaceDiff {
            session_id,
            profile_id,
            ..
        } => Ok(serde_json::json!({"session_id": session_id, "profile_id": profile_id})),
        AppUiCommand::ListTasks(params) => serde_json::to_value(params),
        AppUiCommand::CancelTask(params) => serde_json::to_value(params),
        AppUiCommand::RestartTaskFromNode(params) => serde_json::to_value(params),
        AppUiCommand::ReadTaskOutput(params) => serde_json::to_value(params),
        AppUiCommand::ReadTaskArtifact(params) => serde_json::to_value(params),
        AppUiCommand::HydrateSession(params) => serde_json::to_value(params),
        AppUiCommand::ListSessions(params) => serde_json::to_value(params),
        AppUiCommand::SessionRollback(params) => serde_json::to_value(params),
        AppUiCommand::GetThreadGraph(params) => serde_json::to_value(params),
        AppUiCommand::GetTurnState(params) => serde_json::to_value(params),
        AppUiCommand::StartReview(params) => serde_json::to_value(params),
        AppUiCommand::AuthStatus(params) => serde_json::to_value(params),
        AppUiCommand::AuthSendCode(params) => serde_json::to_value(params),
        AppUiCommand::AuthVerify(params) => serde_json::to_value(params),
        AppUiCommand::AuthMe(params) => serde_json::to_value(params),
        AppUiCommand::AuthLogout(params) => serde_json::to_value(params),
        AppUiCommand::ProfileLocalCreate(params) => serde_json::to_value(params),
        AppUiCommand::ProfileList(params) => serde_json::to_value(params),
        AppUiCommand::ProfileSetDefault(params) => serde_json::to_value(params),
        AppUiCommand::ProfileDelete(params) => serde_json::to_value(params),
        AppUiCommand::LaunchResolve(params) => serde_json::to_value(params),
        AppUiCommand::ProfileLlmCatalog(params) => serde_json::to_value(params),
        AppUiCommand::ProfileLlmList(params) => serde_json::to_value(params),
        AppUiCommand::ProfileLlmUpsert(params) => serde_json::to_value(params),
        AppUiCommand::ProfileLlmDelete(params) => serde_json::to_value(params),
        AppUiCommand::ProfileSubProvidersList(params) => serde_json::to_value(params),
        AppUiCommand::SnapshotList(params) => serde_json::to_value(params),
        AppUiCommand::SnapshotRestore(params) => serde_json::to_value(params),
        AppUiCommand::SessionFork(params) => serde_json::to_value(params),
        AppUiCommand::GoalOperatorTransition(params) => serde_json::to_value(params),
        AppUiCommand::CronList(params) => serde_json::to_value(params),
        AppUiCommand::CronCreate(params) => serde_json::to_value(params),
        AppUiCommand::CronToggle(params) => serde_json::to_value(params),
        AppUiCommand::CronDelete(params) => serde_json::to_value(params),
        AppUiCommand::CronRunNow(params) => serde_json::to_value(params),
        AppUiCommand::MonitorList(params) => serde_json::to_value(params),
        AppUiCommand::MonitorCreate(params) => serde_json::to_value(params),
        AppUiCommand::MonitorPause(params) => serde_json::to_value(params),
        AppUiCommand::MonitorResume(params) => serde_json::to_value(params),
        AppUiCommand::MonitorDelete(params) => serde_json::to_value(params),
        AppUiCommand::PeerPrepare(params) => serde_json::to_value(params),
        AppUiCommand::TurnSteer(params) => serde_json::to_value(params),
        AppUiCommand::PeerGather(params) => serde_json::to_value(params),
        AppUiCommand::ProfileSubProvidersUpsert(params) => serde_json::to_value(params),
        AppUiCommand::ProfileSubProvidersRemove(params) => serde_json::to_value(params),
        AppUiCommand::ProfileLlmSelect(params) => serde_json::to_value(params),
        AppUiCommand::ProfileLlmTest(params) => serde_json::to_value(params),
        AppUiCommand::ProfileLlmFetchModels(params) => serde_json::to_value(params),
        AppUiCommand::ProfileSkillsList(params) => serde_json::to_value(params),
        AppUiCommand::ProfileSkillsRegistrySearch(params) => serde_json::to_value(params),
        AppUiCommand::ProfileSkillsInstall(params) => serde_json::to_value(params),
        AppUiCommand::ProfileSkillsRemove(params) => serde_json::to_value(params),
        AppUiCommand::ListAgents(params) => serde_json::to_value(params),
        AppUiCommand::WorkspaceTeam(params) => serde_json::to_value(params),
        AppUiCommand::ReadAgentStatus(params) => serde_json::to_value(params),
        AppUiCommand::ReadAgentOutput(params) => serde_json::to_value(params),
        AppUiCommand::ListAgentArtifacts(params) => serde_json::to_value(params),
        AppUiCommand::ReadAgentArtifact(params) => serde_json::to_value(params),
        AppUiCommand::InterruptAgent(params) => serde_json::to_value(params),
        AppUiCommand::CloseAgent(params) => serde_json::to_value(params),
        AppUiCommand::GetSessionGoal(params) => serde_json::to_value(params),
        AppUiCommand::SetSessionGoal(params) => serde_json::to_value(params),
        AppUiCommand::ClearSessionGoal(params) => serde_json::to_value(params),
        AppUiCommand::CreateLoop(params) => serde_json::to_value(params),
        AppUiCommand::ListLoops(params) => serde_json::to_value(params),
        AppUiCommand::DeleteLoop(params)
        | AppUiCommand::PauseLoop(params)
        | AppUiCommand::ResumeLoop(params)
        | AppUiCommand::FireLoopNow(params) => serde_json::to_value(params),
        _ => {
            return Err(eyre!(
                "unsupported Octos UI command for first-server transport: {method}"
            ));
        }
    }
    .wrap_err_with(|| format!("failed to encode params for {method}"))?;

    Ok(RpcRequest {
        jsonrpc: JSON_RPC_VERSION.into(),
        id,
        method,
        params,
    })
}

#[cfg(test)]
fn rpc_text_to_app_event(text: &str) -> Result<Option<ClientEvent>> {
    let mut pending_requests = HashMap::new();
    rpc_text_to_app_event_with_pending(text, &mut pending_requests)
}

#[derive(serde::Deserialize)]
struct RawRpcEnvelope<'a> {
    #[serde(borrow, default)]
    jsonrpc: Option<&'a serde_json::value::RawValue>,
    #[serde(borrow, default)]
    id: Option<&'a serde_json::value::RawValue>,
    #[serde(borrow, default)]
    method: Option<&'a serde_json::value::RawValue>,
    #[serde(borrow, default)]
    params: Option<&'a serde_json::value::RawValue>,
    #[serde(borrow, default)]
    result: Option<&'a serde_json::value::RawValue>,
    #[serde(borrow, default)]
    error: Option<&'a serde_json::value::RawValue>,
}

/// Fast-path single-pass decoder for high-frequency streaming notifications.
/// Deserializes straight from the borrowed raw JSON slice into the typed OUP
/// event without building or cloning an intermediate `serde_json::Value` DOM.
fn decode_hot_notification_fast_path(method: &str, raw_params: &str) -> Option<ClientEvent> {
    use octos_ui_protocol::ui_protocol::{
        AgentOutputDeltaEvent, EnvelopeV2, EnvelopeV2Notification, ReasoningDeltaEvent,
    };

    #[derive(serde::Deserialize)]
    struct EnvelopeWireV2Mirror {
        #[serde(default = "empty_session_key")]
        session_id: SessionKey,
        #[serde(default)]
        topic: Option<String>,
        #[serde(flatten)]
        envelope: EnvelopeV2,
    }
    fn empty_session_key() -> SessionKey {
        SessionKey(String::new())
    }

    let decode_err = |err: serde_json::Error| -> ClientEvent {
        app_error(
            "invalid_params",
            format!("failed to decode UI protocol params for {method}: {err}"),
        )
        .into()
    };

    match method {
        methods::PROJECTION_ENVELOPE => Some(
            match serde_json::from_str::<EnvelopeWireV2Mirror>(raw_params) {
                Ok(wire) => {
                    AppUiEvent::Protocol(UiNotification::EnvelopeV2(EnvelopeV2Notification {
                        session_id: wire.session_id,
                        topic: wire.topic,
                        envelope: wire.envelope,
                    }))
                    .into()
                }
                Err(err) => decode_err(err),
            },
        ),
        methods::MESSAGE_DELTA => Some(
            match serde_json::from_str::<MessageDeltaEvent>(raw_params) {
                Ok(ev) => AppUiEvent::Protocol(UiNotification::MessageDelta(ev)).into(),
                Err(err) => decode_err(err),
            },
        ),
        methods::MESSAGE_REASONING_DELTA => Some(
            match serde_json::from_str::<ReasoningDeltaEvent>(raw_params) {
                Ok(ev) => AppUiEvent::Protocol(UiNotification::ReasoningDelta(ev)).into(),
                Err(err) => decode_err(err),
            },
        ),
        methods::TOOL_PROGRESS => Some(
            match serde_json::from_str::<ToolProgressEvent>(raw_params) {
                Ok(ev) => AppUiEvent::Protocol(UiNotification::ToolProgress(ev)).into(),
                Err(err) => decode_err(err),
            },
        ),
        methods::TASK_OUTPUT_DELTA => Some(
            match serde_json::from_str::<TaskOutputDeltaEvent>(raw_params) {
                Ok(ev) => AppUiEvent::Protocol(UiNotification::TaskOutputDelta(ev)).into(),
                Err(err) => decode_err(err),
            },
        ),
        methods::AGENT_OUTPUT_DELTA => Some(
            match serde_json::from_str::<AgentOutputDeltaEvent>(raw_params) {
                Ok(ev) => AppUiEvent::Protocol(UiNotification::AgentOutputDelta(ev)).into(),
                Err(err) => decode_err(err),
            },
        ),
        methods::PROGRESS_UPDATED => Some(
            match serde_json::from_str::<ProgressUpdatedEvent>(raw_params) {
                Ok(ev) => AppUiEvent::Progress(ev).into(),
                Err(err) => decode_err(err),
            },
        ),
        _ => None,
    }
}

#[cfg(test)]
fn rpc_text_to_app_event_with_pending(
    text: &str,
    pending_requests: &mut HashMap<String, PendingRequest>,
) -> Result<Option<ClientEvent>> {
    if text.len() > MAX_TEXT_FRAME_BYTES {
        return Ok(Some(
            app_error(
                "frame_too_large",
                format!(
                    "UI protocol frame is {} bytes; max is {MAX_TEXT_FRAME_BYTES}",
                    text.len()
                ),
            )
            .into(),
        ));
    }

    // Try single-pass borrowed RawValue envelope first for notifications on
    // the hot streaming path (avoids building a full `serde_json::Value` DOM
    // on every token/envelope delta).
    if let Ok(env) = serde_json::from_str::<RawRpcEnvelope<'_>>(text)
        && env.jsonrpc.is_some_and(|v| v.get() == r#""2.0""#)
        && let Some(raw_method) = env.method
        && env.id.is_none()
        && env.result.is_none()
        && env.error.is_none()
        && let Ok(method) = serde_json::from_str::<&str>(raw_method.get())
    {
        if method == "server/heartbeat" {
            return Ok(None);
        }
        let raw_params = env.params.map(|p| p.get()).unwrap_or("null");
        if let Some(event) = decode_hot_notification_fast_path(method, raw_params) {
            return Ok(Some(event));
        }
    }

    let value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(err) => {
            let preview: String = text.chars().take(80).collect();
            return Ok(Some(
                app_error(
                    "malformed_json",
                    format!("UI protocol frame is not JSON: {err}; preview={preview:?}"),
                )
                .into(),
            ));
        }
    };

    rpc_value_to_app_event(value, pending_requests)
}

#[cfg(test)]
fn rpc_value_to_app_event(
    value: Value,
    pending_requests: &mut HashMap<String, PendingRequest>,
) -> Result<Option<ClientEvent>> {
    let Value::Object(mut frame) = value else {
        return Ok(Some(
            app_error("malformed_frame", "UI protocol frame must be a JSON object").into(),
        ));
    };

    if let Some(error) = validate_jsonrpc_v2(&frame) {
        return Ok(Some(error.into()));
    }

    let has_method = frame.contains_key("method");
    let has_id = frame.contains_key("id");
    let has_result = frame.contains_key("result");
    let has_error = frame.contains_key("error");

    if has_method {
        if has_id || has_result || has_error {
            return Ok(Some(
                app_error(
                    "malformed_frame",
                    "UI protocol notification must not include id, result, or error",
                )
                .into(),
            ));
        }

        let Some(method) = frame.remove("method").and_then(|v| match v {
            Value::String(s) => Some(s),
            _ => None,
        }) else {
            return Ok(Some(
                app_error(
                    "malformed_frame",
                    "UI protocol notification method must be a string",
                )
                .into(),
            ));
        };

        let params = frame.remove("params").unwrap_or(Value::Null);
        if method == "peer/team/updated" {
            return Ok(Some(match serde_json::from_value(params) {
                Ok(team) => ClientEvent::WorkspaceTeamUpdated(team),
                Err(error) => app_error(
                    "invalid_params",
                    format!("invalid workspace team update: {error}"),
                )
                .into(),
            }));
        }
        if method == "server/heartbeat" {
            return Ok(None);
        }
        // octos#1801 v3: `peer/staged` is decoded tui-locally BEFORE the
        // vendored `UiNotification::from_method_and_params` — the pinned
        // octos-core rev predates the variant, so routing it through the
        // vendored decoder would degrade it to an `unknown_notification`
        // error event.
        if method == crate::model::APPUI_METHOD_PEER_STAGED {
            return Ok(Some(peer_staged_notification_to_client_event(params)));
        }
        if method == crate::model::APPUI_METHOD_PEER_CLOSED {
            return Ok(Some(peer_closed_notification_to_client_event(params)));
        }
        // octos#2019: `background/activity` is decoded tui-locally for the same
        // reason — the pinned octos-core rev predates the variant, so the
        // vendored decoder would degrade it to an `unknown_notification` error.
        if method == crate::model::APPUI_METHOD_BACKGROUND_ACTIVITY {
            return Ok(Some(background_activity_notification_to_client_event(
                params,
            )));
        }
        // judge.decisions.v1 (#3): `judge/decision` is decoded tui-locally for
        // the same reason — the pinned octos-core rev predates the variant, so
        // the vendored decoder would degrade it to an `unknown_notification`.
        if method == crate::model::APPUI_METHOD_JUDGE_DECISION {
            return Ok(Some(judge_decision_notification_to_client_event(params)));
        }
        return Ok(Some(notification_to_client_event(&method, params)));
    }

    if has_result || has_error || has_id {
        if !has_id {
            return Ok(Some(
                app_error("malformed_frame", "UI protocol response is missing id").into(),
            ));
        }
        if has_result == has_error {
            return Ok(Some(
                app_error(
                    "malformed_frame",
                    "UI protocol response must include exactly one of result or error",
                )
                .into(),
            ));
        }

        return if has_error {
            Ok(Some(error_response_to_app_event(&frame, pending_requests)))
        } else {
            success_response_to_app_event(&mut frame, pending_requests)
        };
    }

    Ok(Some(
        app_error(
            "malformed_frame",
            "unsupported UI protocol frame: expected JSON-RPC notification or response",
        )
        .into(),
    ))
}

fn validate_jsonrpc_v2(frame: &serde_json::Map<String, Value>) -> Option<AppUiEvent> {
    match frame.get("jsonrpc") {
        Some(Value::String(version)) if version == JSON_RPC_VERSION => None,
        Some(Value::String(version)) => Some(app_error(
            "invalid_jsonrpc",
            format!("unsupported JSON-RPC version: {version}"),
        )),
        Some(_) => Some(app_error(
            "invalid_jsonrpc",
            "UI protocol frame jsonrpc field must be \"2.0\"",
        )),
        None => Some(app_error(
            "invalid_jsonrpc",
            "UI protocol frame is missing jsonrpc \"2.0\"",
        )),
    }
}

#[cfg(test)]
fn success_response_to_app_event(
    frame: &mut serde_json::Map<String, Value>,
    pending_requests: &mut HashMap<String, PendingRequest>,
) -> Result<Option<ClientEvent>> {
    let id = match response_id(frame) {
        Ok(Some(id)) => id,
        Ok(None) => {
            return Ok(Some(
                app_error(
                    "malformed_frame",
                    "UI protocol success response id must not be null",
                )
                .into(),
            ));
        }
        Err(event) => return Ok(Some((*event).into())),
    };

    let Some(result) = frame.remove("result") else {
        return Ok(Some(
            app_error(
                "malformed_frame",
                "UI protocol response is missing result field",
            )
            .into(),
        ));
    };

    let pending_request = pending_requests.remove(&id);
    let Some(pending_request) = pending_request else {
        return Ok(None);
    };

    decode_success_result(id, pending_request, result)
}

fn decode_success_result(
    id: String,
    pending_request: PendingRequest,
    result: Value,
) -> Result<Option<ClientEvent>> {
    match pending_request.method.as_str() {
        APPUI_METHOD_CLIENT_HELLO => {
            match serde_json::from_value::<ConfigCapabilitiesListResult>(result) {
                Ok(result) => Ok(Some(capabilities_event(result))),
                Err(err) => Ok(Some(
                    app_error(
                        "invalid_result",
                        format!(
                            "failed to decode UI protocol result for {APPUI_METHOD_CLIENT_HELLO}: {err}"
                        ),
                    )
                    .into(),
                )),
            }
        }
        crate::model::APPUI_METHOD_CONFIG_CAPABILITIES_LIST => {
            match serde_json::from_value::<ConfigCapabilitiesListResult>(result) {
                Ok(result) => Ok(Some(capabilities_event(result))),
                Err(err) => Ok(Some(
                    app_error(
                        "invalid_result",
                        format!(
                            "failed to decode UI protocol result for {}: {err}",
                            crate::model::APPUI_METHOD_CONFIG_CAPABILITIES_LIST
                        ),
                    )
                    .into(),
                )),
            }
        }
        methods::SESSION_OPEN => {
            let has_explicit_features = result
                .get("opened")
                .and_then(|opened| opened.get("capabilities"))
                .and_then(|capabilities| capabilities.get("supported_features"))
                .and_then(Value::as_array)
                .is_some();
            match serde_json::from_value::<SessionOpenResult>(result) {
                Ok(result) => {
                    let session_id = result.opened.session_id.clone();
                    let has_context_state = result.opened.context_state.is_some();
                    let diagnostics = result
                        .opened
                        .context_state
                        .as_ref()
                        .and_then(ContextCacheDiagnostics::from_ui_context_state);
                    let semantic_cache_advertised = has_explicit_features.then(|| {
                        result
                            .opened
                            .capabilities
                            .supports_feature(crate::model::APPUI_FEATURE_CONTEXT_SEMANTIC_CACHE_V1)
                    });
                    let event = AppUiEvent::Protocol(UiNotification::SessionOpened(result.opened));
                    if has_context_state {
                        Ok(Some(ClientEvent::ContextLifecycle(
                            ContextLifecycleClientEvent {
                                event: Box::new(event),
                                session_id,
                                diagnostics,
                                semantic_cache_advertised,
                            },
                        )))
                    } else {
                        Ok(Some(event.into()))
                    }
                }
                Err(err) => Ok(Some(
                    app_error(
                        "invalid_result",
                        format!(
                            "failed to decode UI protocol result for {}: {err}",
                            methods::SESSION_OPEN
                        ),
                    )
                    .into(),
                )),
            }
        }
        crate::model::APPUI_METHOD_SESSION_STATUS_READ => {
            match serde_json::from_value::<SessionStatusReadResult>(result) {
                Ok(result) => Ok(Some(session_status_event(result))),
                Err(err) => Ok(Some(
                    app_error(
                        "invalid_result",
                        format!(
                            "failed to decode UI protocol result for {}: {err}",
                            crate::model::APPUI_METHOD_SESSION_STATUS_READ
                        ),
                    )
                    .into(),
                )),
            }
        }
        octos_ui_protocol::ui_protocol::methods::SESSION_BTW => {
            match serde_json::from_value::<octos_ui_protocol::ui_protocol::SessionBtwResult>(result)
            {
                Ok(result) => Ok(Some(ClientEvent::SessionBtw(SessionBtwClientEvent {
                    result,
                }))),
                Err(err) => Ok(Some(
                    app_error(
                        "invalid_result",
                        invalid_result_message(
                            octos_ui_protocol::ui_protocol::methods::SESSION_BTW,
                            &err,
                        ),
                    )
                    .into(),
                )),
            }
        }
        crate::model::APPUI_METHOD_MODEL_LIST => {
            if result.get("models").is_none()
                && let Ok(result) = serde_json::from_value::<ProfileLlmListResult>(result.clone())
            {
                Ok(Some(profile_llm_list_event(result)))
            } else {
                match serde_json::from_value::<ModelListResult>(result) {
                    Ok(result) => Ok(Some(model_list_event(result))),
                    Err(err) => Ok(Some(
                        app_error(
                            "invalid_result",
                            format!(
                                "failed to decode UI protocol result for {}: {err}",
                                crate::model::APPUI_METHOD_MODEL_LIST
                            ),
                        )
                        .into(),
                    )),
                }
            }
        }
        crate::model::APPUI_METHOD_MODEL_SELECT => {
            match serde_json::from_value::<ModelSelectResult>(result) {
                Ok(result) => Ok(Some(model_select_event(
                    result,
                    pending_request.select_session.clone(),
                ))),
                Err(err) => Ok(Some(
                    app_error(
                        "invalid_result",
                        format!(
                            "failed to decode UI protocol result for {}: {err}",
                            crate::model::APPUI_METHOD_MODEL_SELECT
                        ),
                    )
                    .into(),
                )),
            }
        }
        crate::model::APPUI_METHOD_AUTH_STATUS => {
            match serde_json::from_value::<AuthStatusResult>(result) {
                Ok(result) => Ok(Some(auth_status_event(result))),
                Err(err) => Ok(Some(
                    app_error(
                        "invalid_result",
                        format!("failed to decode UI protocol result for auth/status: {err}"),
                    )
                    .into(),
                )),
            }
        }
        crate::model::APPUI_METHOD_AUTH_ME => {
            match serde_json::from_value::<AuthMeResult>(result) {
                Ok(result) => Ok(Some(auth_me_event(result))),
                Err(err) => Ok(Some(
                    app_error(
                        "invalid_result",
                        format!("failed to decode UI protocol result for auth/me: {err}"),
                    )
                    .into(),
                )),
            }
        }
        crate::model::APPUI_METHOD_AUTH_SEND_CODE => {
            match serde_json::from_value::<AuthSendCodeResult>(result) {
                Ok(result) => Ok(Some(auth_send_code_event(result))),
                Err(err) => Ok(Some(
                    app_error(
                        "invalid_result",
                        format!("failed to decode UI protocol result for auth/send_code: {err}"),
                    )
                    .into(),
                )),
            }
        }
        crate::model::APPUI_METHOD_AUTH_VERIFY => {
            match serde_json::from_value::<AuthVerifyResult>(result) {
                Ok(result) => Ok(Some(auth_verify_event(result))),
                Err(err) => Ok(Some(
                    app_error(
                        "invalid_result",
                        format!("failed to decode UI protocol result for auth/verify: {err}"),
                    )
                    .into(),
                )),
            }
        }
        crate::model::APPUI_METHOD_AUTH_LOGOUT => {
            match serde_json::from_value::<AuthLogoutResult>(result) {
                Ok(result) => Ok(Some(auth_logout_event(result))),
                Err(err) => Ok(Some(
                    app_error(
                        "invalid_result",
                        format!("failed to decode UI protocol result for auth/logout: {err}"),
                    )
                    .into(),
                )),
            }
        }
        crate::model::APPUI_METHOD_PROFILE_LOCAL_CREATE => {
            match serde_json::from_value::<ProfileLocalCreateResult>(result) {
                Ok(result) => Ok(Some(profile_local_create_event(result))),
                Err(err) => Ok(Some(ClientEvent::RpcError(
                    crate::client_event::RpcErrorClientEvent {
                        code: "invalid_result".into(),
                        message: format!(
                            "failed to decode UI protocol result for {}: {err}",
                            crate::model::APPUI_METHOD_PROFILE_LOCAL_CREATE
                        ),
                        method: crate::model::APPUI_METHOD_PROFILE_LOCAL_CREATE.into(),
                        request_id: Some(id),
                        session_id: pending_request.target_session,
                    },
                ))),
            }
        }
        methods::PROFILE_LIST => match serde_json::from_value::<ProfileListResult>(result) {
            Ok(result) => Ok(Some(ClientEvent::ProfileList(result))),
            Err(err) => Ok(Some(ClientEvent::RpcError(
                crate::client_event::RpcErrorClientEvent {
                    code: "invalid_result".into(),
                    message: format!(
                        "failed to decode UI protocol result for {}: {err}",
                        methods::PROFILE_LIST
                    ),
                    method: methods::PROFILE_LIST.into(),
                    request_id: Some(id),
                    session_id: pending_request.target_session,
                },
            ))),
        },
        methods::PROFILE_SET_DEFAULT => {
            match serde_json::from_value::<ProfileSetDefaultResult>(result) {
                Ok(result) => Ok(Some(ClientEvent::ProfileSetDefault(result))),
                Err(err) => Ok(Some(ClientEvent::RpcError(
                    crate::client_event::RpcErrorClientEvent {
                        code: "invalid_result".into(),
                        message: format!(
                            "failed to decode UI protocol result for {}: {err}",
                            methods::PROFILE_SET_DEFAULT
                        ),
                        method: methods::PROFILE_SET_DEFAULT.into(),
                        request_id: Some(id),
                        session_id: pending_request.target_session,
                    },
                ))),
            }
        }
        methods::PROFILE_DELETE => match serde_json::from_value::<ProfileDeleteResult>(result) {
            Ok(result) => Ok(Some(ClientEvent::ProfileDelete(result))),
            Err(err) => Ok(Some(ClientEvent::RpcError(
                crate::client_event::RpcErrorClientEvent {
                    code: "invalid_result".into(),
                    message: format!(
                        "failed to decode UI protocol result for {}: {err}",
                        methods::PROFILE_DELETE
                    ),
                    method: methods::PROFILE_DELETE.into(),
                    request_id: Some(id),
                    session_id: pending_request.target_session,
                },
            ))),
        },
        crate::model::APPUI_METHOD_LAUNCH_RESOLVE => {
            match serde_json::from_value::<crate::model::LaunchResolveResult>(result) {
                Ok(result) => Ok(Some(ClientEvent::LaunchResolve(result))),
                Err(err) => Ok(Some(
                    app_error(
                        "invalid_result",
                        format!(
                            "failed to decode UI protocol result for {}: {err}",
                            crate::model::APPUI_METHOD_LAUNCH_RESOLVE
                        ),
                    )
                    .into(),
                )),
            }
        }
        crate::model::APPUI_METHOD_PROFILE_LLM_CATALOG => {
            match serde_json::from_value::<ProfileLlmCatalogResult>(result) {
                Ok(result) => Ok(Some(profile_llm_catalog_event(result))),
                Err(err) => Ok(Some(
                    app_error(
                        "invalid_result",
                        format!(
                            "failed to decode UI protocol result for profile/llm/catalog: {err}"
                        ),
                    )
                    .into(),
                )),
            }
        }
        method @ (crate::model::APPUI_METHOD_PROFILE_LLM_UPSERT
        | crate::model::APPUI_METHOD_PROFILE_LLM_DELETE
        | crate::model::APPUI_METHOD_PROFILE_LLM_TEST) => {
            match serde_json::from_value::<ProfileLlmMutationResult>(result) {
                Ok(result) => Ok(Some(profile_llm_mutation_event(method, result))),
                Err(err) => Ok(Some(
                    app_error(
                        "invalid_result",
                        format!(
                            "failed to decode UI protocol result for profile/llm mutation: {err}"
                        ),
                    )
                    .into(),
                )),
            }
        }
        crate::model::APPUI_METHOD_SNAPSHOT_LIST | crate::model::APPUI_METHOD_SNAPSHOT_RESTORE => {
            match serde_json::from_value::<crate::model::SnapshotListResult>(result) {
                Ok(result) => Ok(Some(snapshot_list_event(result))),
                Err(err) => Ok(Some(
                    app_error(
                        "invalid_result",
                        format!(
                            "failed to decode UI protocol result for snapshot list/restore: {err}"
                        ),
                    )
                    .into(),
                )),
            }
        }
        crate::model::APPUI_METHOD_PEER_PREPARE => {
            match serde_json::from_value::<crate::model::PeerPrepareResult>(result) {
                Ok(result) => Ok(Some(peer_prepare_event(result))),
                Err(err) => Ok(Some(
                    app_error(
                        "invalid_result",
                        format!(
                            "failed to decode UI protocol result for {}: {err}",
                            crate::model::APPUI_METHOD_PEER_PREPARE
                        ),
                    )
                    .into(),
                )),
            }
        }
        crate::model::APPUI_METHOD_PEER_GATHER => {
            match serde_json::from_value::<crate::model::PeerGatherResult>(result) {
                Ok(result) => Ok(Some(peer_gather_event(result))),
                Err(err) => Ok(Some(
                    app_error(
                        "invalid_result",
                        format!(
                            "failed to decode UI protocol result for {}: {err}",
                            crate::model::APPUI_METHOD_PEER_GATHER
                        ),
                    )
                    .into(),
                )),
            }
        }
        crate::model::APPUI_METHOD_TURN_STEER => {
            match serde_json::from_value::<crate::model::TurnSteerResult>(result) {
                Ok(result) => Ok(Some(turn_steered_event(result))),
                Err(err) => Ok(Some(
                    app_error(
                        "invalid_result",
                        invalid_result_message(crate::model::APPUI_METHOD_TURN_STEER, &err),
                    )
                    .into(),
                )),
            }
        }
        crate::model::APPUI_METHOD_PROFILE_SUB_PROVIDERS_LIST => {
            match serde_json::from_value::<SubProvidersListResult>(result) {
                Ok(result) => Ok(Some(sub_providers_list_event(result))),
                Err(err) => Ok(Some(
                    app_error(
                        "invalid_result",
                        format!(
                            "failed to decode UI protocol result for profile/sub_providers/list: {err}"
                        ),
                    )
                    .into(),
                )),
            }
        }
        crate::model::APPUI_METHOD_PROFILE_SUB_PROVIDERS_UPSERT
        | crate::model::APPUI_METHOD_PROFILE_SUB_PROVIDERS_REMOVE => {
            match serde_json::from_value::<SubProvidersMutationResult>(result) {
                Ok(result) => Ok(Some(sub_providers_mutation_event(result))),
                Err(err) => Ok(Some(
                    app_error(
                        "invalid_result",
                        format!(
                            "failed to decode UI protocol result for profile/sub_providers mutation: {err}"
                        ),
                    )
                    .into(),
                )),
            }
        }
        crate::model::APPUI_METHOD_PROFILE_SKILLS_LIST => {
            match serde_json::from_value::<ProfileSkillsListResult>(result) {
                Ok(result) => Ok(Some(profile_skills_list_event(result))),
                Err(err) => Ok(Some(
                    app_error(
                        "invalid_result",
                        format!(
                            "failed to decode UI protocol result for profile/skills/list: {err}"
                        ),
                    )
                    .into(),
                )),
            }
        }
        crate::model::APPUI_METHOD_PROFILE_SKILLS_REGISTRY_SEARCH => {
            match serde_json::from_value::<ProfileSkillsRegistrySearchResult>(result) {
                Ok(result) => Ok(Some(profile_skills_registry_search_event(result))),
                Err(err) => Ok(Some(
                    app_error(
                        "invalid_result",
                        format!(
                            "failed to decode UI protocol result for profile/skills/registry/search: {err}"
                        ),
                    )
                    .into(),
                )),
            }
        }
        crate::model::APPUI_METHOD_PROFILE_SKILLS_INSTALL
        | crate::model::APPUI_METHOD_PROFILE_SKILLS_REMOVE => {
            match serde_json::from_value::<ProfileSkillsMutationResult>(result) {
                Ok(result) => Ok(Some(profile_skills_mutation_event(result))),
                Err(err) => Ok(Some(
                    app_error(
                        "invalid_result",
                        format!(
                            "failed to decode UI protocol result for profile/skills mutation: {err}"
                        ),
                    )
                    .into(),
                )),
            }
        }
        "diff/workspace/get" => match serde_json::from_value::<DiffPreviewGetResult>(result) {
            Ok(result) => Ok(Some(ClientEvent::WorkspaceDiff {
                request_id: id,
                result,
            })),
            Err(err) => Ok(Some(
                app_error(
                    "invalid_result",
                    format!("diff/workspace/get request {id}: {err}"),
                )
                .into(),
            )),
        },
        methods::DIFF_PREVIEW_GET => match serde_json::from_value::<DiffPreviewGetResult>(result) {
            Ok(result) => Ok(Some(ClientEvent::DiffPreview(result))),
            Err(err) => Ok(Some(
                app_error(
                    "invalid_result",
                    format!(
                        "failed to decode UI protocol result for {}: {err}",
                        methods::DIFF_PREVIEW_GET
                    ),
                )
                .into(),
            )),
        },
        methods::TASK_OUTPUT_READ => match decode_task_output_read_result(result) {
            Ok(result) => {
                let text = task_output_display_text(&result);
                Ok(Some(
                    AppUiEvent::Protocol(UiNotification::TaskOutputDelta(TaskOutputDeltaEvent {
                        session_id: result.session_id,
                        topic: None,
                        task_id: result.task_id,
                        cursor: result.next_cursor,
                        text,
                    }))
                    .into(),
                ))
            }
            Err(err) => Ok(Some(
                app_error(
                    "invalid_result",
                    format!(
                        "failed to decode UI protocol result for {}: {err}",
                        methods::TASK_OUTPUT_READ
                    ),
                )
                .into(),
            )),
        },
        methods::TASK_ARTIFACT_READ => {
            match serde_json::from_value::<TaskArtifactReadResult>(result) {
                Ok(result) => Ok(Some(autonomy_event(AutonomyResult::TaskArtifactRead(
                    result,
                )))),
                Err(err) => Ok(Some(autonomy_decode_error(
                    methods::TASK_ARTIFACT_READ,
                    err,
                ))),
            }
        }
        methods::SESSION_HYDRATE => {
            match serde_json::from_value::<SessionHydrateResult>(result) {
                Ok(result) if result.context_state.is_some() => {
                    let diagnostics = result
                        .context_state
                        .as_ref()
                        .and_then(ContextCacheDiagnostics::from_ui_context_state);
                    Ok(Some(ClientEvent::SessionHydrateContext(
                        SessionHydrateContextClientEvent {
                            result,
                            diagnostics,
                        },
                    )))
                }
                Ok(result) => Ok(Some(ClientEvent::SessionHydrate(result))),
                Err(err) => {
                    // #22b-r1: decode failure is attributable LOCALLY via the
                    // pending entry — release only that session's marker.
                    let message = invalid_result_message(methods::SESSION_HYDRATE, &err);
                    Ok(Some(match pending_request.hydrate_session.clone() {
                        Some(session_id) => ClientEvent::HydrateError(
                            crate::client_event::HydrateErrorClientEvent {
                                session_id,
                                code: "invalid_result".into(),
                                message,
                            },
                        ),
                        None => app_error("invalid_result", message).into(),
                    }))
                }
            }
        }
        methods::SESSION_LIST => match serde_json::from_value::<SessionListResult>(result) {
            Ok(result) => Ok(Some(ClientEvent::SessionList(result))),
            Err(err) => Ok(Some(autonomy_decode_error(methods::SESSION_LIST, err))),
        },
        methods::SESSION_FORK => match serde_json::from_value::<SessionForkResult>(result) {
            Ok(result) => Ok(Some(ClientEvent::SessionFork(result))),
            Err(err) => Ok(Some(autonomy_decode_error(methods::SESSION_FORK, err))),
        },
        methods::SESSION_GOAL_OPERATOR_TRANSITION => {
            Ok(Some(ClientEvent::GoalOperatorTransition(result)))
        }
        methods::CRON_LIST => match serde_json::from_value::<CronListResult>(result) {
            Ok(result) => Ok(Some(ClientEvent::CronList(result))),
            Err(err) => Ok(Some(autonomy_decode_error(methods::CRON_LIST, err))),
        },
        method @ (methods::CRON_CREATE
        | methods::CRON_TOGGLE
        | methods::CRON_DELETE
        | methods::CRON_RUN_NOW) => {
            let job_id = result
                .get("job")
                .and_then(|job| job.get("id"))
                .or_else(|| result.get("job_id"))
                .or_else(|| result.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("ok");
            Ok(Some(ClientEvent::CronMutation {
                method: method.to_string(),
                summary: format!("{method}: {job_id}"),
            }))
        }
        methods::MONITOR_LIST => {
            let raw_list = result
                .get("monitors")
                .cloned()
                .unwrap_or_else(|| result.clone());
            match serde_json::from_value::<Vec<UiMonitorRecord>>(raw_list) {
                Ok(monitors) => Ok(Some(ClientEvent::MonitorList(monitors))),
                Err(err) => Ok(Some(autonomy_decode_error(methods::MONITOR_LIST, err))),
            }
        }
        method @ (methods::MONITOR_CREATE
        | methods::MONITOR_PAUSE
        | methods::MONITOR_RESUME
        | methods::MONITOR_DELETE) => {
            let monitor = result
                .get("monitor")
                .cloned()
                .and_then(|v| serde_json::from_value::<UiMonitorRecord>(v).ok())
                .or_else(|| serde_json::from_value::<UiMonitorRecord>(result).ok());
            Ok(Some(ClientEvent::MonitorMutation {
                method: method.to_string(),
                monitor,
            }))
        }
        methods::SESSION_ROLLBACK => {
            match serde_json::from_value::<SessionRollbackResult>(result) {
                Ok(result) => Ok(Some(ClientEvent::SessionRollback(result))),
                Err(err) => Ok(Some(autonomy_decode_error(methods::SESSION_ROLLBACK, err))),
            }
        }
        methods::THREAD_GRAPH_GET => match serde_json::from_value::<ThreadGraphGetResult>(result) {
            Ok(result) => Ok(Some(autonomy_event(AutonomyResult::ThreadGraph(result)))),
            Err(err) => Ok(Some(autonomy_decode_error(methods::THREAD_GRAPH_GET, err))),
        },
        methods::TURN_STATE_GET => match serde_json::from_value::<TurnStateGetResult>(result) {
            Ok(result) => Ok(Some(autonomy_event(AutonomyResult::TurnState(result)))),
            Err(err) => Ok(Some(autonomy_decode_error(methods::TURN_STATE_GET, err))),
        },
        methods::REVIEW_START => match serde_json::from_value::<ReviewStartResult>(result) {
            Ok(result) => Ok(Some(ClientEvent::ReviewStart(result))),
            Err(err) => Ok(Some(autonomy_decode_error(methods::REVIEW_START, err))),
        },
        methods::TURN_INTERRUPT => match serde_json::from_value::<TurnInterruptResult>(result) {
            Ok(result) => {
                let Some((session_id, turn_id)) = pending_request.interrupt_target else {
                    return Ok(Some(
                        AppUiEvent::Status(AppUiStatus {
                            message: match result.interrupted {
                                true => "Interrupt acknowledged; active turn cancelled".into(),
                                false => "Interrupt acknowledged; turn was already idle".into(),
                            },
                        })
                        .into(),
                    ));
                };
                Ok(Some(autonomy_event(AutonomyResult::TurnInterruptAck(
                    crate::model::TurnInterruptAckResult {
                        session_id,
                        turn_id,
                        interrupted: result.interrupted,
                        reason: result.reason,
                        terminal_state: result.terminal_state,
                        ack_timeout: result.ack_timeout.unwrap_or(false),
                    },
                ))))
            }
            Err(err) => Ok(Some(autonomy_decode_error(methods::TURN_INTERRUPT, err))),
        },
        methods::APPROVAL_RESPOND => Ok(Some(
            AppUiEvent::Status(AppUiStatus {
                message: "Approval response acknowledged".into(),
            })
            .into(),
        )),
        methods::APPROVAL_SCOPES_LIST => {
            match serde_json::from_value::<ApprovalScopesListResult>(result) {
                Ok(result) => Ok(Some(
                    AppUiEvent::Status(AppUiStatus {
                        message: approval_scopes_status(&result),
                    })
                    .into(),
                )),
                Err(err) => Ok(Some(
                    app_error(
                        "invalid_result",
                        format!(
                            "failed to decode UI protocol result for {}: {err}",
                            methods::APPROVAL_SCOPES_LIST
                        ),
                    )
                    .into(),
                )),
            }
        }
        methods::PERMISSION_PROFILE_LIST => {
            match serde_json::from_value::<PermissionProfileListResult>(result) {
                Ok(result) => Ok(Some(permission_profile_list_event(result))),
                Err(err) => Ok(Some(
                    app_error(
                        "invalid_result",
                        format!(
                            "failed to decode UI protocol result for {}: {err}",
                            methods::PERMISSION_PROFILE_LIST
                        ),
                    )
                    .into(),
                )),
            }
        }
        methods::PERMISSION_PROFILE_SET => {
            match serde_json::from_value::<PermissionProfileSetResult>(result) {
                Ok(result) => Ok(Some(permission_profile_set_event(result))),
                Err(err) => Ok(Some(
                    app_error(
                        "invalid_result",
                        format!(
                            "failed to decode UI protocol result for {}: {err}",
                            methods::PERMISSION_PROFILE_SET
                        ),
                    )
                    .into(),
                )),
            }
        }
        crate::model::APPUI_METHOD_MCP_CONFIG_LIST => {
            match serde_json::from_value::<McpConfigListResult>(result) {
                Ok(result) => Ok(Some(mcp_config_list_event(result))),
                Err(err) => Ok(Some(
                    app_error(
                        "invalid_result",
                        format!(
                            "failed to decode UI protocol result for {}: {err}",
                            crate::model::APPUI_METHOD_MCP_CONFIG_LIST
                        ),
                    )
                    .into(),
                )),
            }
        }
        crate::model::APPUI_METHOD_MCP_CONFIG_UPSERT
        | crate::model::APPUI_METHOD_MCP_CONFIG_DELETE
        | crate::model::APPUI_METHOD_MCP_CONFIG_SET_ENABLED
        | crate::model::APPUI_METHOD_MCP_CONFIG_TEST => {
            match serde_json::from_value::<McpConfigMutationResult>(result) {
                Ok(result) => Ok(Some(mcp_config_mutation_event(result))),
                Err(err) => Ok(Some(
                    app_error(
                        "invalid_result",
                        format!(
                            "failed to decode UI protocol result for mcp/config mutation: {err}"
                        ),
                    )
                    .into(),
                )),
            }
        }
        crate::model::APPUI_METHOD_MCP_STATUS_LIST => {
            match serde_json::from_value::<McpStatusListResult>(result) {
                Ok(result) => Ok(Some(mcp_status_event(result))),
                Err(err) => Ok(Some(
                    app_error(
                        "invalid_result",
                        format!(
                            "failed to decode UI protocol result for {}: {err}",
                            crate::model::APPUI_METHOD_MCP_STATUS_LIST
                        ),
                    )
                    .into(),
                )),
            }
        }
        crate::model::APPUI_METHOD_TOOL_CONFIG_LIST => {
            match serde_json::from_value::<ToolConfigListResult>(result) {
                Ok(result) => Ok(Some(tool_config_list_event(result))),
                Err(err) => Ok(Some(
                    app_error(
                        "invalid_result",
                        format!(
                            "failed to decode UI protocol result for {}: {err}",
                            crate::model::APPUI_METHOD_TOOL_CONFIG_LIST
                        ),
                    )
                    .into(),
                )),
            }
        }
        crate::model::APPUI_METHOD_TOOL_CONFIG_SET_ENABLED
        | crate::model::APPUI_METHOD_TOOL_CONFIG_UPSERT
        | crate::model::APPUI_METHOD_TOOL_CONFIG_DELETE
        | crate::model::APPUI_METHOD_TOOL_CONFIG_TEST => {
            match serde_json::from_value::<ToolConfigMutationResult>(result) {
                Ok(result) => Ok(Some(tool_config_mutation_event(result))),
                Err(err) => Ok(Some(
                    app_error(
                        "invalid_result",
                        format!(
                            "failed to decode UI protocol result for tool/config mutation: {err}"
                        ),
                    )
                    .into(),
                )),
            }
        }
        crate::model::APPUI_METHOD_TOOL_STATUS_LIST => {
            match serde_json::from_value::<ToolStatusListResult>(result) {
                Ok(result) => Ok(Some(tool_status_event(result))),
                Err(err) => Ok(Some(
                    app_error(
                        "invalid_result",
                        format!(
                            "failed to decode UI protocol result for {}: {err}",
                            crate::model::APPUI_METHOD_TOOL_STATUS_LIST
                        ),
                    )
                    .into(),
                )),
            }
        }
        // M15-E autonomy results. We decode and forward as
        // ClientEvent::Autonomy so the store can update the per-session
        // mirror.
        crate::workspace_team::LIST | crate::workspace_team::LEADER => {
            match serde_json::from_value::<crate::workspace_team::Snapshot>(result) {
                Ok(team) => Ok(Some(ClientEvent::WorkspaceTeam(team))),
                Err(error) => Ok(Some(
                    app_error("invalid_result", format!("invalid workspace team: {error}")).into(),
                )),
            }
        }
        crate::workspace_team::MESSAGE => {
            match serde_json::from_value::<crate::workspace_team::MessageResult>(result) {
                Ok(receipt) => Ok(Some(ClientEvent::WorkspaceMessage(receipt))),
                Err(error) => Ok(Some(
                    app_error(
                        "invalid_result",
                        format!("invalid peer message receipt: {error}"),
                    )
                    .into(),
                )),
            }
        }
        crate::model::APPUI_METHOD_AGENT_LIST => {
            match serde_json::from_value::<crate::model::AgentListResult>(result) {
                Ok(result) => Ok(Some(autonomy_event(AutonomyResult::AgentList(result)))),
                Err(err) => Ok(Some(autonomy_decode_error(
                    crate::model::APPUI_METHOD_AGENT_LIST,
                    err,
                ))),
            }
        }
        crate::model::APPUI_METHOD_AGENT_STATUS_READ => {
            match serde_json::from_value::<crate::model::AgentStatusReadResult>(result) {
                Ok(result) => Ok(Some(autonomy_event(AutonomyResult::AgentStatus(result)))),
                Err(err) => Ok(Some(autonomy_decode_error(
                    crate::model::APPUI_METHOD_AGENT_STATUS_READ,
                    err,
                ))),
            }
        }
        crate::model::APPUI_METHOD_AGENT_OUTPUT_READ => {
            match serde_json::from_value::<crate::model::AgentOutputReadResult>(result) {
                Ok(result) => Ok(Some(autonomy_event(AutonomyResult::AgentOutput(result)))),
                Err(err) => Ok(Some(autonomy_decode_error(
                    crate::model::APPUI_METHOD_AGENT_OUTPUT_READ,
                    err,
                ))),
            }
        }
        crate::model::APPUI_METHOD_AGENT_ARTIFACT_LIST => {
            match serde_json::from_value::<crate::model::AgentArtifactListResult>(result) {
                Ok(result) => Ok(Some(autonomy_event(AutonomyResult::AgentArtifacts(result)))),
                Err(err) => Ok(Some(autonomy_decode_error(
                    crate::model::APPUI_METHOD_AGENT_ARTIFACT_LIST,
                    err,
                ))),
            }
        }
        crate::model::APPUI_METHOD_AGENT_ARTIFACT_READ => {
            match serde_json::from_value::<crate::model::AgentArtifactReadResult>(result) {
                Ok(result) => Ok(Some(autonomy_event(AutonomyResult::AgentArtifactRead(
                    result,
                )))),
                Err(err) => Ok(Some(autonomy_decode_error(
                    crate::model::APPUI_METHOD_AGENT_ARTIFACT_READ,
                    err,
                ))),
            }
        }
        crate::model::APPUI_METHOD_AGENT_INTERRUPT => {
            match serde_json::from_value::<crate::model::AgentInterruptResult>(result) {
                Ok(result) => Ok(Some(autonomy_event(AutonomyResult::AgentInterrupt(result)))),
                Err(err) => Ok(Some(autonomy_decode_error(
                    crate::model::APPUI_METHOD_AGENT_INTERRUPT,
                    err,
                ))),
            }
        }
        crate::model::APPUI_METHOD_AGENT_CLOSE => {
            match serde_json::from_value::<crate::model::AgentCloseResult>(result) {
                Ok(result) => Ok(Some(autonomy_event(AutonomyResult::AgentClose(result)))),
                Err(err) => Ok(Some(autonomy_decode_error(
                    crate::model::APPUI_METHOD_AGENT_CLOSE,
                    err,
                ))),
            }
        }
        crate::model::APPUI_METHOD_SESSION_GOAL_GET => {
            match serde_json::from_value::<crate::model::SessionGoalGetResult>(result) {
                Ok(result) => Ok(Some(autonomy_event(AutonomyResult::GoalGet(result)))),
                Err(err) => Ok(Some(autonomy_decode_error(
                    crate::model::APPUI_METHOD_SESSION_GOAL_GET,
                    err,
                ))),
            }
        }
        crate::model::APPUI_METHOD_SESSION_GOAL_SET => {
            match serde_json::from_value::<crate::model::SessionGoalSetResult>(result) {
                Ok(result) => Ok(Some(autonomy_event(AutonomyResult::GoalSet(result)))),
                Err(err) => Ok(Some(autonomy_decode_error(
                    crate::model::APPUI_METHOD_SESSION_GOAL_SET,
                    err,
                ))),
            }
        }
        crate::model::APPUI_METHOD_SESSION_GOAL_CLEAR => {
            match serde_json::from_value::<crate::model::SessionGoalClearResult>(result) {
                Ok(result) => Ok(Some(autonomy_event(AutonomyResult::GoalClear(result)))),
                Err(err) => Ok(Some(autonomy_decode_error(
                    crate::model::APPUI_METHOD_SESSION_GOAL_CLEAR,
                    err,
                ))),
            }
        }
        crate::model::APPUI_METHOD_LOOP_CREATE => {
            match serde_json::from_value::<crate::model::LoopCreateResult>(result) {
                Ok(result) => Ok(Some(autonomy_event(AutonomyResult::LoopCreate(result)))),
                Err(err) => Ok(Some(autonomy_decode_error(
                    crate::model::APPUI_METHOD_LOOP_CREATE,
                    err,
                ))),
            }
        }
        crate::model::APPUI_METHOD_LOOP_LIST => {
            match serde_json::from_value::<crate::model::LoopListResult>(result) {
                Ok(result) => Ok(Some(autonomy_event(AutonomyResult::LoopList(result)))),
                Err(err) => Ok(Some(autonomy_decode_error(
                    crate::model::APPUI_METHOD_LOOP_LIST,
                    err,
                ))),
            }
        }
        crate::model::APPUI_METHOD_LOOP_DELETE
        | crate::model::APPUI_METHOD_LOOP_PAUSE
        | crate::model::APPUI_METHOD_LOOP_RESUME
        | crate::model::APPUI_METHOD_LOOP_FIRE_NOW => {
            match serde_json::from_value::<crate::model::LoopMutationResult>(result) {
                Ok(result) => Ok(Some(autonomy_event(AutonomyResult::LoopMutation {
                    method: pending_request.method.clone(),
                    result,
                }))),
                Err(err) => Ok(Some(autonomy_decode_error(
                    pending_request.method.as_str(),
                    err,
                ))),
            }
        }
        crate::model::APPUI_METHOD_PROFILE_LLM_FETCH_MODELS => {
            Ok(Some(profile_llm_fetch_models_event(&result)))
        }
        _ => Ok(None),
    }
}

/// `profile/llm/fetch_models` result → status event.
///
/// The server result (`{profile_id, family_id, models: [String], reason?}` —
/// see `raw_profile_llm_fetch_models` in octos-cli's `ui_protocol.rs`)
/// carries a plain model-id list, not the provider configuration
/// `ProfileLlmListResult` describes, and this client cannot add new
/// `ClientEvent` variants, so the outcome surfaces as a status line the way
/// `approval/respond` acks do. Without this arm the response was silently
/// dropped and onboarding's "Fetch models" button looked dead on a real
/// backend.
fn profile_llm_fetch_models_event(result: &Value) -> ClientEvent {
    let count = result
        .get("models")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let message = match result.get("reason").and_then(Value::as_str) {
        Some(reason) => format!("Fetched {count} models ({reason})"),
        None => format!("Fetched {count} models"),
    };
    AppUiEvent::Status(AppUiStatus { message }).into()
}

fn autonomy_event(result: AutonomyResult) -> ClientEvent {
    ClientEvent::Autonomy(AutonomyClientEvent { result })
}

fn autonomy_decode_error(method: &str, err: serde_json::Error) -> ClientEvent {
    app_error(
        "invalid_result",
        format!("failed to decode UI protocol result for {method}: {err}"),
    )
    .into()
}

fn decode_task_output_read_result(mut result: Value) -> serde_json::Result<TaskOutputReadResult> {
    if let Some(object) = result.as_object_mut() {
        object
            .entry("is_snapshot_projection")
            .or_insert(Value::Bool(false));
    }
    serde_json::from_value(result)
}

fn capabilities_event(result: ConfigCapabilitiesListResult) -> ClientEvent {
    let message = format!(
        "Octos UI capabilities refreshed: {} methods",
        result.capabilities.supported_methods.len()
    );
    ClientEvent::Capabilities(CapabilitiesClientEvent { result, message })
}

fn session_status_event(result: SessionStatusReadResult) -> ClientEvent {
    // The active model is shown persistently on the composer's bottom
    // border (bottom-right) since #257; repeating it in this transient
    // status line duplicated the model one row away. Keep the message
    // model-free — `result` still carries the model data that refreshes
    // the composer footer.
    ClientEvent::SessionStatus(SessionStatusClientEvent {
        message: "Runtime status refreshed".to_string(),
        result,
    })
}

fn model_list_event(result: ModelListResult) -> ClientEvent {
    let count = result.models.len();
    ClientEvent::ModelList(ModelListClientEvent {
        message: match count {
            0 => "Model list refreshed: no models".into(),
            1 => "Model list refreshed: 1 model".into(),
            _ => format!("Model list refreshed: {count} models"),
        },
        result,
    })
}

fn model_select_event(
    result: ModelSelectResult,
    initiating_session: Option<SessionKey>,
) -> ClientEvent {
    let prefix = if result.restart_required {
        "Model saved; restart required"
    } else {
        match result.runtime_disposition.as_deref() {
            Some("reloaded") => "Model saved. Your next message uses",
            Some("restart_required") => "Model saved; restart required",
            Some("deferred") => "Model saved; runtime activation pending",
            Some("persisted_but_not_live") => "Model saved, but not live",
            Some("unchanged") => "Model unchanged",
            _ if result.applied => "Model saved; runtime activation unconfirmed",
            _ => "Model unchanged",
        }
    };
    ClientEvent::ModelSelect(ModelSelectClientEvent {
        message: format!(
            "{prefix}: {} / {}",
            result.selected.provider, result.selected.model
        ),
        result,
        initiating_session,
    })
}

fn profile_llm_catalog_event(result: ProfileLlmCatalogResult) -> ClientEvent {
    let count = result.families.len();
    ClientEvent::ProfileLlmCatalog(ProfileLlmCatalogClientEvent {
        message: format!("Provider catalog refreshed: {count} family(s)"),
        result,
    })
}

fn profile_llm_list_event(result: ProfileLlmListResult) -> ClientEvent {
    let count = result.primary.iter().count() + result.fallbacks.len();
    ClientEvent::ProfileLlmList(ProfileLlmListClientEvent {
        message: match count {
            0 => "Configured providers refreshed: none".into(),
            1 => "Configured providers refreshed: 1 provider".into(),
            _ => format!("Configured providers refreshed: {count} providers"),
        },
        result,
    })
}

fn profile_llm_mutation_event(method: &str, result: ProfileLlmMutationResult) -> ClientEvent {
    let kind = match method {
        crate::model::APPUI_METHOD_PROFILE_LLM_UPSERT => ProfileLlmMutationKind::Upsert,
        crate::model::APPUI_METHOD_PROFILE_LLM_DELETE => ProfileLlmMutationKind::Delete,
        crate::model::APPUI_METHOD_PROFILE_LLM_TEST => ProfileLlmMutationKind::Test,
        _ => unreachable!("not a profile/llm mutation method: {method}"),
    };
    let count = result.models().len();
    let message = match (
        result.applied,
        result.message.as_deref(),
        result.error.as_deref(),
    ) {
        (false, Some(message), Some(error)) => format!("{message}: {error}"),
        (_, Some(message), _) => message.to_owned(),
        (false, None, Some(error)) => format!("Provider operation failed: {error}"),
        _ => format!("Provider profile updated: {count} configured provider(s)"),
    };
    ClientEvent::ProfileLlmMutation(ProfileLlmMutationClientEvent {
        kind,
        message,
        result,
    })
}

fn snapshot_list_event(result: crate::model::SnapshotListResult) -> ClientEvent {
    let count = result.snapshots.len();
    let message = if let Some(restored) = result.restored.as_deref() {
        format!(
            "Workspace restored to snapshot {}",
            &restored[..restored.len().min(8)]
        )
    } else if !result.available {
        "Snapshots unavailable for this session".into()
    } else {
        match count {
            0 => "No snapshots yet".into(),
            1 => "1 snapshot".into(),
            _ => format!("{count} snapshots"),
        }
    };
    ClientEvent::SnapshotList(crate::client_event::SnapshotListClientEvent { message, result })
}

fn peer_prepare_event(result: crate::model::PeerPrepareResult) -> ClientEvent {
    let message = format!("Peer session prepared: {}", result.slug);
    ClientEvent::PeerPrepared(crate::client_event::PeerPreparedClientEvent { message, result })
}

/// octos#1807: decode a `turn/steer` result into the typed
/// [`ClientEvent::TurnSteered`]. The store owns the user-facing status line;
/// this message is diagnostic.
fn turn_steered_event(result: crate::model::TurnSteerResult) -> ClientEvent {
    let message = if result.steered {
        format!("Steered into active turn {}", result.turn_id.0)
    } else {
        format!("No active turn; started turn {}", result.turn_id.0)
    };
    ClientEvent::TurnSteered(crate::client_event::TurnSteeredClientEvent { message, result })
}

fn peer_gather_event(result: crate::model::PeerGatherResult) -> ClientEvent {
    let with_results = result
        .peers
        .iter()
        .filter(|peer| peer.result.is_some())
        .count();
    let message = match result.peers.len() {
        0 => "No peers staged on the blackboard".into(),
        total => format!("Gathered {with_results}/{total} peer result(s)"),
    };
    ClientEvent::PeerGathered(crate::client_event::PeerGatheredClientEvent { message, result })
}

fn sub_providers_list_event(result: SubProvidersListResult) -> ClientEvent {
    let count = result.sub_providers.len();
    ClientEvent::SubProvidersList(SubProvidersListClientEvent {
        message: match count {
            0 => "Research lanes refreshed: none configured".into(),
            1 => "Research lanes refreshed: 1 lane".into(),
            _ => format!("Research lanes refreshed: {count} lanes"),
        },
        result,
    })
}

fn sub_providers_mutation_event(result: SubProvidersMutationResult) -> ClientEvent {
    let count = result.sub_providers.len();
    let message = if result.applied {
        format!("Research lanes updated: {count} configured — restart to apply")
    } else {
        "Research lane unchanged".into()
    };
    ClientEvent::SubProvidersMutation(SubProvidersMutationClientEvent { message, result })
}

fn profile_skills_list_event(result: ProfileSkillsListResult) -> ClientEvent {
    let count = result.skills.len();
    ClientEvent::ProfileSkillsList(ProfileSkillsListClientEvent {
        message: match count {
            0 => "Profile skills refreshed: none installed".into(),
            1 => "Profile skills refreshed: 1 installed skill".into(),
            _ => format!("Profile skills refreshed: {count} installed skills"),
        },
        result,
    })
}

fn profile_skills_registry_search_event(result: ProfileSkillsRegistrySearchResult) -> ClientEvent {
    let count = result.packages.len();
    ClientEvent::ProfileSkillsRegistrySearch(ProfileSkillsRegistrySearchClientEvent {
        message: match count {
            0 => "Skill registry search returned no packages".into(),
            1 => "Skill registry search returned 1 package".into(),
            _ => format!("Skill registry search returned {count} packages"),
        },
        result,
    })
}

fn profile_skills_mutation_event(result: ProfileSkillsMutationResult) -> ClientEvent {
    let message = if !result.ok {
        result
            .message
            .clone()
            .unwrap_or_else(|| "Skill operation failed".into())
    } else if let Some(removed) = &result.removed {
        format!("Removed skill: {removed}")
    } else if !result.installed.is_empty() {
        format!("Installed skill(s): {}", result.installed.join(", "))
    } else if !result.skipped.is_empty() {
        format!("Skill install skipped: {}", result.skipped.join(", "))
    } else {
        result
            .message
            .clone()
            .unwrap_or_else(|| "Skill operation completed".into())
    };
    ClientEvent::ProfileSkillsMutation(ProfileSkillsMutationClientEvent { message, result })
}

fn auth_status_event(result: AuthStatusResult) -> ClientEvent {
    ClientEvent::AuthStatus(AuthStatusClientEvent {
        message: auth_status_message(&result),
        result,
    })
}

fn auth_send_code_event(result: AuthSendCodeResult) -> ClientEvent {
    let message = result
        .message
        .clone()
        .unwrap_or_else(|| "OTP send acknowledged".into());
    ClientEvent::AuthSendCode(AuthSendCodeClientEvent { result, message })
}

fn auth_verify_event(result: AuthVerifyResult) -> ClientEvent {
    let message = result.message.clone().unwrap_or_else(|| {
        if result.ok {
            "OTP verified"
        } else {
            "OTP verify failed"
        }
        .into()
    });
    ClientEvent::AuthVerify(AuthVerifyClientEvent { result, message })
}

fn auth_me_event(result: AuthMeResult) -> ClientEvent {
    ClientEvent::AuthMe(AuthMeClientEvent {
        message: auth_me_message(&result),
        result,
    })
}

fn auth_logout_event(result: AuthLogoutResult) -> ClientEvent {
    let message = result.message.clone().unwrap_or_else(|| {
        if result.ok {
            "Logged out"
        } else {
            "Logout failed"
        }
        .into()
    });
    ClientEvent::AuthLogout(AuthLogoutClientEvent { result, message })
}

fn profile_local_create_event(result: ProfileLocalCreateResult) -> ClientEvent {
    let action = if result.created { "created" } else { "loaded" };
    // Surface the server-assigned final id (it may be collision-suffixed, e.g.
    // `glm-2`). The email suffix is only shown when present — the nameable
    // (requested_id) flow sends no email, so the message reads cleanly as
    // "Local solo profile created: glm-2" instead of a dangling "( )".
    let message = if result.email.trim().is_empty() {
        format!("Local solo profile {action}: {}", result.profile_id)
    } else {
        format!(
            "Local solo profile {action}: {} ({})",
            result.profile_id, result.email
        )
    };
    ClientEvent::ProfileLocalCreate(ProfileLocalCreateClientEvent { message, result })
}

fn auth_status_message(result: &AuthStatusResult) -> String {
    if let Some(profile) = result.scoped_profile.as_ref() {
        format!("Authenticated for profile {}", profile.id)
    } else if result.authenticated {
        format!(
            "Authenticated{}",
            result
                .profile_id
                .as_deref()
                .map(|profile| format!(" for profile {profile}"))
                .unwrap_or_default()
        )
    } else if result.email_login_enabled || result.email_otp {
        "Not authenticated; email OTP is available".into()
    } else {
        "Not authenticated".into()
    }
}

fn auth_me_message(result: &AuthMeResult) -> String {
    let email = auth_me_email(result).unwrap_or("unknown account");
    let profile = auth_me_profile_id(result).unwrap_or("no profile");
    format!("Authenticated account: {email} ({profile})")
}

fn mcp_status_event(result: McpStatusListResult) -> ClientEvent {
    let connected = result
        .servers
        .iter()
        .filter(|server| server.status == "connected")
        .count();
    let failed = result
        .servers
        .iter()
        .filter(|server| server.status == "failed")
        .count();
    ClientEvent::McpStatus(McpStatusClientEvent {
        message: format!(
            "MCP status refreshed: {} server(s), {connected} connected, {failed} failed",
            result.servers.len()
        ),
        result,
    })
}

fn mcp_config_list_event(result: McpConfigListResult) -> ClientEvent {
    let enabled = result
        .servers
        .iter()
        .filter(|server| server.enabled)
        .count();
    ClientEvent::McpConfigList(McpConfigListClientEvent {
        message: format!(
            "MCP config refreshed: {} server(s), {enabled} enabled",
            result.servers.len()
        ),
        result,
    })
}

fn mcp_config_mutation_event(result: McpConfigMutationResult) -> ClientEvent {
    let subject = result
        .server
        .as_deref()
        .or_else(|| result.entry.as_ref().map(|entry| entry.name.as_str()))
        .unwrap_or("server");
    let status = if result.applied || result.ok {
        "applied"
    } else {
        "completed"
    };
    let message = result
        .message
        .clone()
        .unwrap_or_else(|| format!("MCP config {status}: {subject}"));
    ClientEvent::McpConfigMutation(McpConfigMutationClientEvent { message, result })
}

fn tool_status_event(result: ToolStatusListResult) -> ClientEvent {
    let visible = result.tools.iter().filter(|tool| tool.visible).count();
    let denied = result
        .tools
        .iter()
        .filter(|tool| tool.denial.is_some())
        .count();
    ClientEvent::ToolStatus(ToolStatusClientEvent {
        message: format!(
            "Tool status refreshed: {visible} visible, {denied} denied under {}",
            result.policy_id.as_deref().unwrap_or("server policy")
        ),
        result,
    })
}

fn tool_config_list_event(result: ToolConfigListResult) -> ClientEvent {
    let enabled = result.tools.iter().filter(|tool| tool.enabled).count();
    ClientEvent::ToolConfigList(ToolConfigListClientEvent {
        message: format!(
            "Tool config refreshed: {} tool(s), {enabled} enabled",
            result.tools.len()
        ),
        result,
    })
}

fn tool_config_mutation_event(result: ToolConfigMutationResult) -> ClientEvent {
    let subject = result
        .tool
        .as_deref()
        .or_else(|| result.entry.as_ref().map(|entry| entry.tool.as_str()))
        .unwrap_or("tool");
    let status = if result.applied || result.ok {
        "applied"
    } else {
        "completed"
    };
    let message = result
        .message
        .clone()
        .unwrap_or_else(|| format!("Tool config {status}: {subject}"));
    ClientEvent::ToolConfigMutation(ToolConfigMutationClientEvent { message, result })
}

fn approval_scopes_status(result: &ApprovalScopesListResult) -> String {
    let count = result.scopes.len();
    match count {
        0 => "No persisted approval scopes for this session".into(),
        1 => "1 persisted approval scope for this session".into(),
        _ => format!("{count} persisted approval scopes for this session"),
    }
}

fn permission_profile_list_status(result: &PermissionProfileListResult) -> String {
    format!("Permissions: {}", result.current.summary())
}

fn permission_profile_list_event(result: PermissionProfileListResult) -> ClientEvent {
    ClientEvent::PermissionProfile(PermissionProfileClientEvent {
        message: permission_profile_list_status(&result),
        session_id: result.session_id,
        current: result.current,
    })
}

fn permission_profile_set_status(result: &PermissionProfileSetResult) -> String {
    let prefix = if result.applied {
        "Permissions updated"
    } else {
        "Permissions unchanged"
    };
    format!("{prefix}: {}", result.current.summary())
}

fn permission_profile_set_event(result: PermissionProfileSetResult) -> ClientEvent {
    ClientEvent::PermissionProfile(PermissionProfileClientEvent {
        message: permission_profile_set_status(&result),
        session_id: result.session_id,
        current: result.current,
    })
}

fn task_output_display_text(result: &TaskOutputReadResult) -> String {
    let mut text = result.text.clone();
    if !result.output_files.is_empty() && !text.contains("output_files:") {
        append_metadata_section(
            &mut text,
            "output_files",
            result.output_files.iter().map(String::as_str),
        );
    }
    if !result.limitations.is_empty() && !text.contains("limitations:") {
        append_metadata_section(
            &mut text,
            "limitations",
            result
                .limitations
                .iter()
                .map(|limitation| limitation.message.as_str()),
        );
    }
    text
}

fn append_metadata_section<'a>(
    text: &mut String,
    title: &str,
    items: impl IntoIterator<Item = &'a str>,
) {
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(title);
    text.push_str(":\n");
    for item in items {
        text.push_str("- ");
        text.push_str(item);
        text.push('\n');
    }
}

fn error_response_to_app_event(
    frame: &serde_json::Map<String, Value>,
    pending_requests: &mut HashMap<String, PendingRequest>,
) -> ClientEvent {
    let request_id = match response_id(frame) {
        Ok(request_id) => request_id,
        Err(event) => return (*event).into(),
    };
    let Some(error) = frame.get("error") else {
        return app_error(
            "malformed_frame",
            "UI protocol response is missing error field",
        )
        .into();
    };
    if !error.is_object() {
        return app_error(
            "malformed_frame",
            "UI protocol error response error field must be an object",
        )
        .into();
    }

    let pending_request = request_id
        .as_ref()
        .and_then(|id| pending_requests.remove(id));
    let code = rpc_error_code(error);
    let message = rpc_error_message(error);
    // #22b-r1: a hydrate failure is attributable LOCALLY via the pending
    // entry — emit the attributed event so the store releases only that
    // session's in-flight marker.
    let hydrate_session = pending_request
        .as_ref()
        .and_then(|request| request.hydrate_session.clone());
    let attributed_method = pending_request
        .as_ref()
        .filter(|request| is_typed_attributed_error_method(&request.method))
        .map(|request| (request.method.clone(), request.target_session.clone()));
    let message = match (&pending_request, &request_id) {
        (Some(request), Some(id)) => {
            format!("{} request {id} failed: {message}", request.method)
        }
        (None, Some(id)) => format!("request {id} failed: {message}"),
        (_, None) => message,
    };

    if let Some(session_id) = hydrate_session {
        ClientEvent::HydrateError(crate::client_event::HydrateErrorClientEvent {
            session_id,
            code,
            message,
        })
    } else if let Some((method, session_id)) = attributed_method {
        ClientEvent::RpcError(crate::client_event::RpcErrorClientEvent {
            code,
            message,
            method,
            request_id,
            session_id,
        })
    } else {
        app_error(code, message).into()
    }
}

fn response_id(
    frame: &serde_json::Map<String, Value>,
) -> std::result::Result<Option<String>, Box<AppUiEvent>> {
    let Some(id) = frame.get("id") else {
        return Err(Box::new(app_error(
            "malformed_frame",
            "UI protocol response is missing id",
        )));
    };

    match id {
        Value::Null => Ok(None),
        Value::String(value) => Ok(Some(value.clone())),
        Value::Number(value) if value.is_i64() || value.is_u64() => Ok(Some(value.to_string())),
        _ => Err(Box::new(app_error(
            "malformed_frame",
            "UI protocol response id must be a string, integer, or null",
        ))),
    }
}

fn response_request_id(text: &str) -> Option<String> {
    let frame = serde_json::from_str::<Value>(text).ok()?;
    let frame = frame.as_object()?;
    (frame.contains_key("result") || frame.contains_key("error"))
        .then(|| response_id(frame).ok().flatten())
        .flatten()
}

/// True for a JSON-RPC response frame that carries an `error` member (and no
/// `result`): the server DEFINITELY rejected the request, as opposed to a
/// success response whose shape could not be interpreted.
fn response_is_rpc_error(text: &str) -> bool {
    serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|frame| {
            frame
                .as_object()
                .map(|frame| frame.contains_key("error") && !frame.contains_key("result"))
        })
        .unwrap_or(false)
}

fn opened_session_from_client_event(event: Option<&ClientEvent>) -> Option<SessionKey> {
    let app_event = match event? {
        ClientEvent::App(event) => event.as_ref(),
        ClientEvent::ContextLifecycle(event) => event.event.as_ref(),
        _ => return None,
    };
    match app_event {
        AppUiEvent::Protocol(UiNotification::SessionOpened(opened)) => {
            Some(opened.session_id.clone())
        }
        _ => None,
    }
}

/// octos#1801 v3: decodes the durable `peer/staged` notification into the
/// typed [`ClientEvent::PeerStaged`] via the tui-local
/// [`crate::model::PeerStagedParams`] mirror (the vendored octos-core rev has
/// no `UiNotification` variant for it yet). Malformed params surface as the
/// standard `invalid_params` error event rather than wedging the stream.
fn peer_staged_notification_to_client_event(params: Value) -> ClientEvent {
    match serde_json::from_value::<crate::model::PeerStagedParams>(params) {
        Ok(staged) => ClientEvent::PeerStaged(staged),
        Err(err) => app_error(
            "invalid_params",
            format!(
                "failed to decode UI protocol params for {}: {err}",
                crate::model::APPUI_METHOD_PEER_STAGED
            ),
        )
        .into(),
    }
}

/// octos#2019: decodes the durable `background/activity` notification into the
/// typed [`ClientEvent::BackgroundActivity`] via the tui-local
/// [`crate::model::BackgroundActivityParams`] mirror (the vendored octos-core
/// rev has no `UiNotification` variant for it yet). Malformed params surface as
/// the standard `invalid_params` error event rather than wedging the stream.
fn background_activity_notification_to_client_event(params: Value) -> ClientEvent {
    match serde_json::from_value::<crate::model::BackgroundActivityParams>(params) {
        Ok(event) => ClientEvent::BackgroundActivity(event),
        Err(err) => app_error(
            "invalid_params",
            format!(
                "failed to decode UI protocol params for {}: {err}",
                crate::model::APPUI_METHOD_BACKGROUND_ACTIVITY
            ),
        )
        .into(),
    }
}

/// judge.decisions.v1 (#3): decodes the per-turn `judge/decision`
/// notification into the typed [`ClientEvent::JudgeDecision`] via the
/// tui-local [`crate::model::JudgeDecisionParams`] mirror (the vendored
/// octos-core rev has no `UiNotification` variant for it yet). Malformed
/// params surface as the standard `invalid_params` error event rather than
/// wedging the stream. Mirror of
/// [`background_activity_notification_to_client_event`].
fn judge_decision_notification_to_client_event(params: Value) -> ClientEvent {
    match serde_json::from_value::<crate::model::JudgeDecisionParams>(params) {
        Ok(event) => ClientEvent::JudgeDecision(event),
        Err(err) => app_error(
            "invalid_params",
            format!(
                "failed to decode UI protocol params for {}: {err}",
                crate::model::APPUI_METHOD_JUDGE_DECISION
            ),
        )
        .into(),
    }
}

/// octos#1801 v3: decodes the durable `peer/closed` notification into the
/// typed [`ClientEvent::PeerClosed`] via the tui-local
/// [`crate::model::PeerClosedParams`] mirror (the vendored octos-core rev has
/// no `UiNotification` variant for it yet). Mirror of
/// [`peer_staged_notification_to_client_event`]: malformed params surface as
/// the standard `invalid_params` error event rather than wedging the stream.
fn peer_closed_notification_to_client_event(params: Value) -> ClientEvent {
    match serde_json::from_value::<crate::model::PeerClosedParams>(params) {
        Ok(closed) => ClientEvent::PeerClosed(closed),
        Err(err) => app_error(
            "invalid_params",
            format!(
                "failed to decode UI protocol params for {}: {err}",
                crate::model::APPUI_METHOD_PEER_CLOSED
            ),
        )
        .into(),
    }
}

fn notification_to_app_event(method: &str, params: Value) -> AppUiEvent {
    match UiNotification::from_method_and_params(method, params) {
        Ok(UiNotification::ProgressUpdated(progress)) => AppUiEvent::Progress(progress),
        Ok(notification) => AppUiEvent::Protocol(notification),
        Err(err) if err.code == rpc_error_codes::METHOD_NOT_FOUND => app_error(
            "unknown_notification",
            format!("unknown UI protocol notification: {method}"),
        ),
        Err(err) => app_error(
            "invalid_params",
            format!(
                "failed to decode UI protocol params for {method}: {}",
                err.message
            ),
        ),
    }
}

/// Decode a notification through the pinned protocol crate, while retaining
/// additive semantic-cache fields that this OctosCode revision does not yet
/// know about. Lifecycle notifications always use the wrapper, including for
/// an old server with no fields, so a new lifecycle generation can atomically
/// clear diagnostics from the prior generation.
/// Decode a notification through `octos-ui-protocol` and extract display-only
/// semantic-cache diagnostics directly from the typed `UiContextState` fields.
fn notification_to_client_event(method: &str, params: Value) -> ClientEvent {
    let event = notification_to_app_event(method, params);
    let context_info = match &event {
        AppUiEvent::Protocol(UiNotification::ContextCompactionStarted(event)) => Some((
            event.session_id.clone(),
            ContextCacheDiagnostics::from_ui_context_state(&event.context_state),
        )),
        AppUiEvent::Protocol(UiNotification::ContextCompactionCompleted(event)) => Some((
            event.session_id.clone(),
            ContextCacheDiagnostics::from_ui_context_state(&event.context_state),
        )),
        AppUiEvent::Protocol(UiNotification::ContextNormalizationReported(event)) => Some((
            event.session_id.clone(),
            ContextCacheDiagnostics::from_ui_context_state(&event.context_state),
        )),
        _ => None,
    };

    match context_info {
        Some((session_id, diagnostics)) => {
            ClientEvent::ContextLifecycle(ContextLifecycleClientEvent {
                event: Box::new(event),
                session_id,
                diagnostics,
                semantic_cache_advertised: None,
            })
        }
        None => event.into(),
    }
}

fn rpc_error_code(error: &Value) -> String {
    // Prefer the structured `data.kind` discriminator the M12-F /
    // mcp/profile/tool error families publish (`policy_rejected`,
    // `tenant_restriction`, `cloud_restriction`, `mcp_invalid_config`,
    // `tool_not_found`, `profile_not_found`, `readonly_profile`, …).
    // The numeric JSON-RPC `code` is the fallback because it collapses
    // every server-side rejection into the same generic
    // `application_error` integer and would otherwise hide the policy
    // reason from the structured error renderer.
    if let Some(kind) = error
        .get("data")
        .and_then(|data| data.get("kind"))
        .and_then(Value::as_str)
        .filter(|kind| !kind.trim().is_empty())
    {
        return kind.to_owned();
    }
    error
        .get("code")
        .map(|code| {
            code.as_str()
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| code.to_string())
        })
        .unwrap_or_else(|| "json_rpc_error".into())
}

fn rpc_error_message(error: &Value) -> String {
    // Prefer `data.message` when present (the structured-error family
    // uses it for the human-readable variant of `data.kind`). Fall
    // back to the top-level JSON-RPC `message`.
    if let Some(message) = error
        .get("data")
        .and_then(|data| data.get("message"))
        .and_then(Value::as_str)
        .filter(|message| !message.trim().is_empty())
    {
        return message.to_owned();
    }
    error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("JSON-RPC error")
        .to_string()
}

fn app_error(code: impl Into<String>, message: impl Into<String>) -> AppUiEvent {
    AppUiEvent::Error(AppUiError {
        code: code.into(),
        message: message.into(),
    })
}

fn is_websocket_url(value: &str) -> bool {
    let value = value.trim_start();
    value
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("ws://"))
        || value
            .get(..6)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("wss://"))
}

#[cfg(any(test, feature = "mock-backend"))]
fn session_opened_compat(
    session_id: SessionKey,
    active_profile_id: Option<String>,
    workspace_root: Option<String>,
    cursor: Option<UiCursor>,
    panes: Option<UiPaneSnapshot>,
) -> SessionOpened {
    serde_json::from_value(serde_json::json!({
        "session_id": session_id,
        "active_profile_id": active_profile_id,
        "workspace_root": workspace_root,
        "cursor": cursor,
        "panes": panes,
    }))
    .expect("mock session/opened payload must match octos-core")
}

#[path = "transport/oup_v2.rs"]
mod oup_v2;

#[cfg(any(test, feature = "mock-backend"))]
#[path = "transport/mock.rs"]
mod mock;
#[cfg(any(test, feature = "mock-backend"))]
pub use mock::MockAppUiBackend;
#[cfg(test)]
use mock::*;

#[cfg(test)]
#[path = "transport/tests.rs"]
mod tests;

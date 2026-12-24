use std::collections::BTreeSet;

use octos_core::{Message, MessageRole, SessionKey, TaskId, ThreadId};
use octos_ui_protocol::app_ui::{AppUiError, AppUiEvent, AppUiSnapshot};
use octos_ui_protocol::ui_protocol::{
    ApprovalAutoResolvedEvent, ApprovalCancelledEvent, ApprovalDecidedEvent, ApprovalId,
    ApprovalRespondParams, DiffPreviewGetParams, EnvelopeToolEndStatus, EnvelopeV2,
    EnvelopeV2Notification, HydratedMessage, InputItem, MessageDeltaEvent, PayloadV2,
    ReplayLossyEvent, SessionHydrateParams, SessionHydrateResult, SessionListParams,
    SessionListResult, SessionOpenParams, SessionRollbackParams, SessionRollbackResult,
    TaskArtifactReadParams, TaskOutputDeltaEvent, TaskOutputReadParams, TaskRuntimeState,
    TaskUpdatedEvent, ThreadGraphGetParams, TurnCompletedEvent, TurnErrorEvent, TurnId,
    TurnInterruptParams, TurnLifecycleState, TurnStartParams, TurnStateGetParams,
    TurnTerminalOutcome, UiContextState, UiNotification, UiProgressEvent,
    UserQuestionRequestedEvent,
};
use serde_json::Value;

use crate::{
    client_event::{
        CapabilitiesClientEvent, ClientEvent, McpConfigListClientEvent,
        McpConfigMutationClientEvent, McpStatusClientEvent, ModelListClientEvent,
        ModelSelectClientEvent, PermissionProfileClientEvent, ProfileLlmCatalogClientEvent,
        ProfileLlmListClientEvent, ProfileLlmMutationClientEvent, ProfileLlmMutationKind,
        ProfileSkillsListClientEvent, ProfileSkillsMutationClientEvent,
        ProfileSkillsRegistrySearchClientEvent, SessionStatusClientEvent,
        SubProvidersListClientEvent, SubProvidersMutationClientEvent, ToolConfigListClientEvent,
        ToolConfigMutationClientEvent, ToolStatusClientEvent,
    },
    menu::{
        CommandEntry, CommandRegistry, CommandResolution, LocalAction, MenuAction, MenuAppSnapshot,
        MenuBuildResult, MenuContext, MenuId, TerminalSize, providers::core_menu_registry,
    },
    model::{
        ActivityItem, ActivityKind, AppState, AppUiCommand, ApprovalModalAction,
        ApprovalModalState, AssistantProjectionLane, AuthSendCodeParams, AuthVerifyParams,
        DiffHunkContext, DiffPreviewGetResult, FocusPane, LiveReply, LlmRouteConfig,
        LlmSelectionConfig, McpConfigDeleteParams, McpConfigListParams, McpConfigSetEnabledParams,
        McpConfigTestParams, McpConfigUpsertParams, OnboardingAction, OnboardingProviderPending,
        OnboardingProviderSaveTarget, ProfileLlmCatalogParams, ProfileLlmListParams,
        ProfileLlmListResult, ProfileLocalCreateParams, ProfileSkillsInstallParams,
        ProfileSkillsListParams, ProfileSkillsRegistrySearchParams, ProfileSkillsRemoveParams,
        ResumeSessionRow, ReviewStartParams, ReviewStartResult, RewindTurnRow, SecretString,
        SessionMcpCatalog, SessionModelCatalog, SessionRuntimeStatus, SessionToolCatalog,
        SessionView, StagedSubmitGate, SubProviderView, SubProvidersListParams,
        SubProvidersRemoveParams, SubProvidersUpsertParams, TaskView, ToolConfigDeleteParams,
        ToolConfigListParams, ToolConfigSetEnabledParams, ToolConfigTestParams,
        ToolConfigUpsertParams, UserQuestionPickerState, V2AssistantSegment,
        complete_plan_steps_in_text, task_state_label, terminal_task_state_from_agent_status,
    },
    transport::{
        message_is_frame_too_large_for_method, message_is_invalid_result_for_method,
        message_is_pending_cap_for_method, message_is_transport_send_for_method,
    },
};

const TASK_OUTPUT_TAIL_BYTES: usize = 600;
const TASK_OUTPUT_READ_LIMIT_BYTES: u64 = 4096;
const TASK_ARTIFACT_READ_LIMIT_BYTES: u64 = 4096;
/// How long a finished/failed sub-agent chip lingers in the agent strip
/// before the tick sweep removes it (the next submit removes it sooner).
/// Long enough to read the outcome; short enough not to clutter idle
/// sessions. See `Store::sweep_terminal_agents`.
const AGENT_TERMINAL_LINGER: std::time::Duration = std::time::Duration::from_secs(60);
/// How long a staged provider Test/Save/Fetch may stay pending with no
/// response before the tick sweep clears it. A lost/withheld RPC response
/// used to leave `provider_pending` set FOREVER — the staged model-config
/// surface froze on "Testing connection…" with every edit and re-dispatch
/// blocked. Generous: a real `profile/llm/test` does one provider roundtrip.
const PROVIDER_PENDING_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// The server's RUNTIME profile identity when no profile is scoped
/// (`MAIN_PROFILE_ID` on the server side). It is a valid thing to run under and
/// to report in `profile/llm/list`, but NOT a persistable profile: the server's
/// own slug validator accepts only `[a-z0-9-]`, so the leading underscore makes
/// every write naming it fail with an opaque `-32603`. Treat it as "no profile
/// to save into" at any persistence boundary.
const MAIN_RUNTIME_PROFILE_ID: &str = "_main";

/// True when `profile_id` is one the server's profile store can actually
/// persist. Mirrors its slug rule — lowercase ASCII, digits and hyphens only —
/// which is what rejects [`MAIN_RUNTIME_PROFILE_ID`] and any other
/// underscore-prefixed runtime identity. An id failing this can be run under
/// but never saved into, so a write naming it is refused client-side with an
/// actionable message instead of an opaque `-32603` from the server.
fn is_persistable_profile_id(profile_id: &str) -> bool {
    !profile_id.is_empty()
        && profile_id != MAIN_RUNTIME_PROFILE_ID
        && profile_id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}
/// How long a staged-submit FIFO gate stays authoritative without its
/// turn/started or terminal arriving. Past this, `submit_next_pending_if_idle`
/// treats the marker as stale (the in-flight turn/start died in some way the
/// wire errors couldn't attribute) — the backstop that keeps a staged queue
/// from wedging behind an unattributable transport death, without an
/// ever-growing error-code taxonomy. A turn/started normally arrives well
/// under a second after submit; 10s is far outside that while still short
/// enough that a stuck queue self-heals promptly.
pub(crate) const STAGED_SUBMIT_GATE_TTL: std::time::Duration = std::time::Duration::from_secs(10);

/// Staleness threshold for a gate whose submit is still IN FLIGHT (turn/start
/// enqueued, no `turn/started` yet). It must exceed the transport's stdio
/// child startup grace (`STDIO_CHILD_STARTUP_GRACE`, 90 s): a prompt typed
/// while the daemon restarts is deferred behind the replacement child's
/// hello/scoped-open barriers for as long as the child needs to boot, and a
/// shorter threshold re-staged and resubmitted it while the original was
/// still waiting — the same prompt ran twice once the child came up. Every
/// transport-level death of an in-flight submit is reported explicitly
/// (`request_cancelled` on disconnect and on a failed barrier, `send_failed`
/// on a refused send), so this backstop only covers a server that silently
/// drops a `turn/start`. Backoff-only gates keep the short
/// [`STAGED_SUBMIT_GATE_TTL`] retry cadence.
pub(crate) const STAGED_SUBMIT_IN_FLIGHT_TTL: std::time::Duration =
    std::time::Duration::from_secs(120);

/// Whether a staged-submit gate has outlived its threshold: the long
/// in-flight threshold while a prompt awaits its `turn/started`, the short
/// backoff cadence once it has been re-staged.
pub(crate) fn staged_submit_gate_is_stale(gate: &StagedSubmitGate) -> bool {
    let ttl = if gate.in_flight.is_some() {
        STAGED_SUBMIT_IN_FLIGHT_TTL
    } else {
        STAGED_SUBMIT_GATE_TTL
    };
    gate.submitted_at.elapsed() >= ttl
}

/// task-stuck-run-state-watchdog: how long a session may sit in the phantom
/// `InProgress` shape (run-state active, no live reply, no pre-token marker,
/// no staged gate) before the tick watchdog ACTS — reset on server terminal
/// evidence, or one `session/hydrate` probe when there is none. Elapsed time
/// alone never resets the state (see the spec's Forbidden list).
pub(crate) const PHANTOM_RUN_STATE_PROBE_SECS: u64 = 10;

#[derive(Default)]
struct TurnActivitySummary {
    action_count: usize,
    failures: Vec<String>,
}

/// Largest byte index ≤ `cap` that lands on a `char` boundary of `text`
/// (std's `floor_char_boundary` is unstable). Used to truncate `/gather`
/// result bodies without splitting a multi-byte char.
fn floor_char_boundary(text: &str, cap: usize) -> usize {
    if cap >= text.len() {
        return text.len();
    }
    let mut cut = cap;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    cut
}

fn compact_first_line(value: &str, max_chars: usize) -> String {
    let line = value
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    let mut out = String::new();
    for ch in line.chars().take(max_chars) {
        out.push(ch);
    }
    if line.chars().count() > max_chars {
        out.push_str("...");
    }
    out
}

/// The topic segment (after `#`) of a canonical `channel:profile:base#topic`
/// session id, or `None` when the id carries no topic. This is the
/// human-facing `/resume <id>` handle (`short_session_id` shows it), matched
/// exactly by `resolve_resume_session`.
pub(crate) fn session_topic(id: &str) -> Option<&str> {
    id.rsplit_once('#')
        .map(|(_, topic)| topic)
        .filter(|topic| !topic.is_empty())
}

/// Render an RFC3339 timestamp as a compact, codex-style relative time for menu
/// rows: `"just now"` (< 1 min), `"5m ago"`, `"2h ago"`, `"3d ago"`, and
/// anything a week or older falls back to the calendar date (`YYYY-MM-DD`).
/// Unparseable input is returned verbatim (best-effort display — never panics).
/// The time-dependent `Utc::now()` lookup is isolated here so the pure
/// [`relative_time_from`] can be unit-tested deterministically.
pub(crate) fn relative_time(rfc3339: &str) -> String {
    relative_time_from(rfc3339, chrono::Utc::now())
}

/// Pure core of [`relative_time`]: bucket `rfc3339`'s age relative to `now`.
/// Split out so tests can pin `now` and exercise every bucket without a clock.
/// Future/clock-skewed timestamps read as `"just now"` rather than a negative
/// age.
fn relative_time_from(rfc3339: &str, now: chrono::DateTime<chrono::Utc>) -> String {
    let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(rfc3339) else {
        return rfc3339.to_string();
    };
    let then = parsed.with_timezone(&chrono::Utc);
    let secs = now.signed_duration_since(then).num_seconds();
    if secs < 60 {
        "just now".to_string()
    } else if secs < 3_600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86_400 {
        format!("{}h ago", secs / 3_600)
    } else if secs < 7 * 86_400 {
        format!("{}d ago", secs / 86_400)
    } else {
        then.format("%Y-%m-%d").to_string()
    }
}

/// Outcome of resolving a `/resume <query>` argument against the fetched
/// session list. Separating "ambiguous" from "no match" lets the dispatcher
/// tell the user to disambiguate (rather than silently picking one, or
/// dead-ending as if nothing matched).
enum ResumeResolution {
    /// Exactly one session resolved — switch to it.
    Resolved(String),
    /// A prefix matched more than one session id — list them so the user can
    /// type a longer id.
    Ambiguous(Vec<String>),
    /// Nothing matched.
    NoMatch,
}

/// Compact token-count for the compaction activity notice: `31200` -> `31.2k`,
/// `2_000_000` -> `2.0M`, small counts verbatim. Delegates to the crate's one
/// implementation — this was a byte-identical copy of it, and so inherited the
/// same `k`-is-the-ceiling bug independently.
fn humanize_token_count(tokens: usize) -> String {
    crate::app::humanize_token_count(tokens as u64)
}

fn push_unique_summary(values: &mut Vec<String>, value: String) {
    if value.is_empty() || values.iter().any(|existing| existing == &value) {
        return;
    }
    values.push(value);
}

fn format_limited_list(values: &[String], empty: &str) -> String {
    if values.is_empty() {
        return empty.to_string();
    }
    let mut rendered = values
        .iter()
        .take(3)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if values.len() > 3 {
        rendered.push_str(&t!("status.list_more", count = values.len() - 3));
    }
    rendered
}

/// Finalize the accumulated `live_reply` text into the assistant message body
/// without inventing missing text or guessing completeness from punctuation.
fn finalize_live_reply_text(text: String, complete_live_plan: bool) -> String {
    if complete_live_plan {
        complete_plan_steps_in_text(&text)
    } else {
        text
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) struct SlashCommandMatch {
    pub name: String,
    pub description: String,
    pub available: bool,
}

pub struct Store {
    pub state: AppState,
}

/// Outcome of dispatching a `/`-prefixed slash command.
///
/// Threaded through the single-caller slash-dispatch chain
/// ([`Store::dispatch_slash_command`] → [`Store::dispatch_command_entry`] /
/// [`Store::dispatch_autonomy_slash`] → [`Store::dispatch_local_action`]) so
/// that [`Store::compose_command`] can record command history ONLY after the
/// dispatcher actually accepts (ran) the command. A command can resolve to a
/// known, history-safe verb yet still be rejected at dispatch time — readonly
/// mode blocking a mutating method (e.g. bare `/loop`), an unwired AppUI
/// action, no active turn for `/turn`/`/stop`, or an autonomy parse error.
/// Those rejected commands must NOT persist to history (fail-closed: when
/// unsure, [`Rejected`](SlashDispatchOutcome::Rejected)).
///
/// `Accepted` carries the optional [`AppUiCommand`] the dispatcher produced (it
/// is `None` for accepted pure-client commands like `/theme`, `/ps`, `/copy`,
/// `OpenMenu`), so acceptance is decoupled from "produced a backend command".
/// The command is boxed (as elsewhere in this crate, e.g.
/// [`crate::menu::types::MenuAction::SendAppUi`]) to keep the enum small —
/// `AppUiCommand` is a large variant and `Rejected` carries no data.
#[derive(Debug)]
pub(crate) enum SlashDispatchOutcome {
    /// The dispatcher ran the command. The inner `Option` is the backend
    /// command to emit (`None` for client-only commands).
    Accepted(Option<Box<AppUiCommand>>),
    /// The dispatcher rejected the command (unavailable, readonly-blocked,
    /// unwired, no active turn, parse error, …). Never recorded.
    Rejected,
}

impl SlashDispatchOutcome {
    /// Build an `Accepted` from the `Option<AppUiCommand>` a dispatcher
    /// produced, boxing the command if present.
    fn accepted(command: Option<AppUiCommand>) -> Self {
        SlashDispatchOutcome::Accepted(command.map(Box::new))
    }

    /// Collapse to the backend command to emit: the inner (unboxed) command when
    /// `Accepted`, `None` when `Rejected`.
    fn into_command(self) -> Option<AppUiCommand> {
        match self {
            SlashDispatchOutcome::Accepted(command) => command.map(|boxed| *boxed),
            SlashDispatchOutcome::Rejected => None,
        }
    }
}

/// Whether `prompt` may be persisted to the plaintext command-history file (and
/// recalled with Up).
///
/// - Plain chat prompts are recorded (the primary recall target).
/// - `!`-bang local-shell commands are skipped for v1: their text is
///   unstructured and may carry tokens / `KEY=value` env assignments.
/// - Slash commands are resolved through [`CommandRegistry`] and recorded only
///   when the resolved command is [`CommandSpec::history_safe`].
///
/// FAIL-CLOSED: an unknown / newly added slash command, and the auth/credential
/// families (`onboard`/`login`/`provider` and their aliases), are never
/// recorded — so a sensitive command cannot leak a secret/OTP/PII to history
/// until it is explicitly classified safe. Resolution is alias-aware, which is
/// exactly what the earlier raw-token denylist missed (`/auth`=`/login`,
/// `/setup`=`/onboard`).
/// Parsed quota-exhaustion details (spec task-quota-exhausted-card).
struct QuotaFailure {
    /// `provider@route/model` chip parsed from the message's `(…)` segment.
    provider_model: Option<String>,
    /// First `http(s)://…` URL in the message (the provider's top-up link).
    link: Option<String>,
}

/// Classify a turn failure as quota exhaustion: terminal code `rate_limited`
/// or `quota`, or a message carrying "quota exhausted" (case-insensitive).
/// Everything else keeps the legacy error rendering.
fn classify_quota_failure(code: &str, message: &str) -> Option<QuotaFailure> {
    let is_quota = matches!(code, "rate_limited" | "quota")
        || message.to_lowercase().contains("quota exhausted");
    if !is_quota {
        return None;
    }
    let provider_model = message.split_once('(').and_then(|(_, rest)| {
        let inner = rest.split_once(')')?.0;
        // Only accept a provider-ish chip (has @ or /), never arbitrary text.
        (inner.contains('@') || inner.contains('/')).then(|| inner.to_string())
    });
    let link = message
        .find("http://")
        .or_else(|| message.find("https://"))
        .map(|start| {
            message[start..]
                .split(|ch: char| ch.is_whitespace() || ch == '"' || ch == '}' || ch == ')')
                .next()
                .unwrap_or("")
                .trim_end_matches(['.', ','])
                .to_string()
        })
        .filter(|url| !url.is_empty());
    Some(QuotaFailure {
        provider_model,
        link,
    })
}

fn should_record_in_history(prompt: &str) -> bool {
    if prompt.is_empty() || prompt.starts_with('!') {
        return false;
    }
    match CommandRegistry::with_core_commands().resolve(prompt) {
        CommandResolution::NotCommand => true,
        // A slash command is recorded only if it is history-safe AND the user
        // typed NO trailing args. The spec's arg-mode isn't enough: a no-arg
        // command with stray text (e.g. `/theme sk-...`, `/copy token`) still
        // resolves to Found and the dispatcher ignores the extra text, but
        // recording the raw prompt would persist a secret. Gating on the actual
        // invocation args also keeps arg-bearing commands out (their args could
        // be rejected); recording those needs a safe-args classifier (follow-up).
        CommandResolution::Found {
            command,
            invocation,
        } => command.history_safe() && invocation.args.trim().is_empty(),
        CommandResolution::Unknown { .. } | CommandResolution::EmptyCommand => false,
    }
}

/// Outcome of the shared onboarding empty-key gate
/// ([`Store::onboarding_require_api_key`]): proceed, or stop dispatch —
/// optionally substituting a command (the catalog fetch) for the blocked one.
enum OnboardingKeyGate {
    Satisfied,
    // Boxed: AppUiCommand is large and Satisfied is the hot variant.
    Blocked(Option<Box<AppUiCommand>>),
}

impl Store {
    pub fn from_snapshot(snapshot: AppUiSnapshot) -> Self {
        let mut state = AppState::from_snapshot(snapshot);
        state.messages_revision_tracked = true;
        Self { state }
    }

    /// Seed the first-launch onboarding workspace candidate from the launch
    /// `--cwd`, when explicitly provided.
    ///
    /// The onboarding workspace probe resolves its target via
    /// [`OnboardingWizardState::workspace_target`], which prefers
    /// `workspace_candidate` over `workspace.root`. For a stdio launch,
    /// `workspace.root` is seeded from the transport target LABEL (e.g.
    /// `stdio:octos serve --stdio --solo --data-dir ...`), not from `--cwd` —
    /// so without this the probe can only validate a `--cwd` that the user
    /// also embedded inside the `--stdio-command` string. The top-level
    /// `--cwd` is otherwise wired only into `session/open`; the onboarding
    /// probe never sees it, so `/onboard finish` stays blocked on
    /// "workspace not validated" and the profile runtime never bootstraps.
    ///
    /// Seeding the candidate from the explicit `--cwd` (the same path
    /// `session/open` uses) lets the probe validate it. `get_or_insert` keeps
    /// a later explicit `/onboard workspace <path>` authoritative.
    ///
    /// UX2 (#1377 follow-up): when no `--cwd` is supplied the candidate now
    /// falls back to the process working directory (the `octoscode --cwd`
    /// default the help text already documents), so the documented launch
    /// `octos serve --stdio --solo` — which carries NO `--cwd` and whose
    /// transport label resolves to `"stdio"`/empty — still validates a genuine
    /// directory out of the box instead of dead-ending on
    /// "no usable workspace cwd". The fallback is skipped for remote/WS
    /// transports, where the workspace root lives on the server and the local
    /// cwd would be wrong.
    pub fn seed_onboarding_workspace_cwd(&mut self, cwd: Option<String>) {
        let resolved =
            resolve_launch_workspace_cwd(cwd, !self.is_remote_transport_target(), || {
                std::env::current_dir()
                    .ok()
                    .map(|path| path.to_string_lossy().into_owned())
            });
        if let Some(resolved) = resolved {
            self.state
                .onboarding
                .workspace_candidate
                .get_or_insert(resolved);
        }
    }

    pub fn active_session(&self) -> Option<&SessionView> {
        self.state.active_session()
    }

    pub fn compose_command(&mut self) -> Option<AppUiCommand> {
        self.compose_with_delivery(false)
    }

    pub fn queue_composer_command(&mut self) -> Option<AppUiCommand> {
        self.compose_with_delivery(true)
    }

    fn compose_with_delivery(&mut self, queue_only: bool) -> Option<AppUiCommand> {
        let prompt = self.state.composer.trim().to_string();
        // `looks_like_slash_command`, not `starts_with('/')`: a prompt that
        // merely BEGINS with a path (`/Users/me/Downloads/notes.md is broken,
        // fix it`) parsed as the command `Users/me/Downloads/notes.md`,
        // resolved to Unknown, and was Rejected — and Rejected yields no
        // command, so the prompt was silently DISCARDED. Falling through here
        // sends it as ordinary prose, which is what the user meant.
        if crate::menu::registry::looks_like_slash_command(&prompt) {
            // Record a history-safe, no-arg slash command ONLY after the
            // dispatcher ACCEPTS (ran) it. Acceptance is the Outcome — a known
            // history-safe verb can still be rejected at dispatch time
            // (readonly-mutating, unwired AppUI, no active turn, parse error),
            // and those must NOT persist. Fail-closed (Rejected ⇒ never
            // recorded). `should_record_in_history` still gates history_safe +
            // empty args so an arg-bearing/secret-carrying form is excluded.
            let outcome = self.dispatch_slash_command(&prompt);
            if matches!(outcome, SlashDispatchOutcome::Accepted(_))
                && should_record_in_history(&prompt)
            {
                #[cfg(test)]
                self.state.composer_history.record(&prompt);
                #[cfg(not(test))]
                self.state.composer_history.record_async(&prompt);
            }
            return outcome.into_command();
        }

        // `!`-bang client-local shell (Claude Code's `!` model). Intercepted
        // before the backend/empty/readonly path: it runs on the local
        // machine, not the server, and is allowed even during an active turn.
        if let Some(cmd) = prompt.strip_prefix('!') {
            return self.dispatch_bang_command(cmd.trim());
        }

        if self.state.readonly {
            self.state.status = t!("status.readonly_turn_disabled").into_owned();
            self.state.clear_current_composer_draft();
            return None;
        }

        if prompt.is_empty() {
            return None;
        }

        if self.active_session().is_none() {
            self.state.status = t!("status.no_session_send_prompt").into_owned();
            self.state.focus = FocusPane::Composer;
            return None;
        }

        // A focused peer is a read-only WATCH surface: plain prompts are refused
        // (the operator steers peers from the master via `peer_send_input`), and
        // the draft is KEPT (not cleared) so the text isn't lost when the user
        // switches back to the master to send it. Slash/bang were handled above,
        // so client-local commands (`/resume`, `!ls`, …) still work on a peer.
        if self.state.focused_session_is_peer() {
            self.state.status = t!("status.peer_session_read_only").into_owned();
            return None;
        }

        self.state.clear_current_composer_draft();
        // Accepted plain prompt — record before staging/sending. Slash/bang
        // returned above; readonly/empty/no-session were rejected above, so only
        // genuinely-submitted prompts reach here (rejected ones never persist).
        if should_record_in_history(&prompt) {
            #[cfg(test)]
            self.state.composer_history.record(&prompt);
            #[cfg(not(test))]
            self.state.composer_history.record_async(&prompt);
        }
        if let Some(session_id) = self.active_session().map(|session| session.id.clone()) {
            // A settled `/btw` aside is ephemeral — the next prompt dismisses
            // it (an answering one stays; its result may still land).
            self.state.clear_settled_btw_aside(&session_id);
        }
        let effective_prompt = match self.state.coding_mode.prompt_prefix() {
            Some(prefix) => format!("{prefix}{prompt}"),
            None => prompt,
        };
        if queue_only && self.turn_in_progress() {
            self.state.pending_messages.push(effective_prompt);
            self.state.status = t!("status.message_staged").into_owned();
            return None;
        }
        self.queue_or_start_prompt_turn(
            effective_prompt,
            t!("status.queued_turn_start").into_owned(),
        )
    }

    /// Insert a typed character into the composer, running the composer's
    /// prefix triggers (the store-level twin of the event loop's plain
    /// `KeyCode::Char` arm so the trigger decisions are store-testable):
    ///
    /// * `/` on an EMPTY composer opens the slash-command popup;
    /// * `!` on an EMPTY composer enters shell-escape mode (#364) — the mode
    ///   itself is derived from the draft (see [`Self::shell_escape_mode_active`]),
    ///   this only surfaces the entry hint with the cwd the command will run in;
    /// * `@` at a word boundary opens the workspace file picker (#363). The
    ///   `@` is inserted first so Esc can restore the composer exactly by
    ///   deleting it; mid-word `@` (emails, handles) inserts plainly.
    pub fn handle_composer_char_input(&mut self, ch: char) {
        let composer_was_empty = self.state.composer.is_empty();
        let opens_slash_popup = ch == '/' && composer_was_empty;
        let enters_shell_escape = ch == '!' && composer_was_empty;
        let opens_file_picker = ch == '@' && self.composer_at_file_picker_boundary();
        self.state.insert_composer_char(ch);
        self.state.focus = FocusPane::Composer;
        if opens_slash_popup {
            self.open_menu(MenuId::from(crate::menu::registry::MENU_HELP));
        } else if enters_shell_escape {
            let cwd = local_shell_cwd_display().unwrap_or_else(|| "?".into());
            self.state.status = t!("status.bang_mode_hint", cwd = cwd).into_owned();
        } else if opens_file_picker {
            self.open_composer_file_picker();
        }
    }

    /// Whether the cursor sits at a word boundary (composer start or after
    /// whitespace), the only place a typed `@` opens the file picker — so
    /// emails/handles (`user@host`) never trigger it mid-word.
    fn composer_at_file_picker_boundary(&self) -> bool {
        let cursor = self.state.composer_cursor_index();
        self.state.composer[..cursor]
            .chars()
            .next_back()
            .is_none_or(char::is_whitespace)
    }

    /// Whether the composer holds a `!` shell-escape draft (#364). The mode is
    /// DERIVED from the draft text — exactly the prefix [`Self::compose_command`]
    /// intercepts on Enter — so it can never desync from what submit would do.
    pub fn shell_escape_mode_active(&self) -> bool {
        self.state.composer.trim_start().starts_with('!')
    }

    /// Esc in shell-escape mode: discard the `!` draft and return to the plain
    /// composer WITHOUT running anything (#364). Returns false (and touches
    /// nothing) when the composer is not a shell-escape draft, so the caller
    /// falls through to the ordinary Esc semantics (interrupt etc.).
    pub fn cancel_shell_escape_mode(&mut self) -> bool {
        if !self.shell_escape_mode_active() {
            return false;
        }
        self.state.clear_current_composer_draft();
        self.state.status = t!("status.bang_mode_cancelled").into_owned();
        true
    }

    /// Open the `@` composer file picker (#363): scan the workspace root NOW
    /// (bounded — see [`crate::file_picker`]) and open the searchable
    /// `file-picker` menu over the result. Rescanned on every open so the
    /// picker never serves a stale tree.
    pub fn open_composer_file_picker(&mut self) {
        let picker = match self.file_picker_scan_root() {
            Some(root) => crate::file_picker::FilePickerState::scan(&root),
            None => crate::file_picker::FilePickerState {
                root: String::new(),
                files: Vec::new(),
                truncated: false,
            },
        };
        self.state.file_picker = Some(picker);
        self.open_menu(MenuId::from(crate::menu::registry::MENU_FILE_PICKER));
    }

    /// Esc/Backspace-out of the `@` file picker: close it WITHOUT inserting a
    /// path and remove the auto-typed `@` trigger so the composer is restored
    /// to exactly what it was before `@` was pressed. (While the picker owns
    /// the keyboard the composer is frozen, so the char before the cursor is
    /// still that `@` — checked defensively anyway.)
    pub fn cancel_composer_file_picker(&mut self) {
        let cursor = self.state.composer_cursor_index();
        if self.state.composer[..cursor].ends_with('@') {
            self.state.delete_composer_prev_char();
        }
        self.state.file_picker = None;
        self.close_menu();
        self.state.status = t!("status.file_picker_closed").into_owned();
    }

    /// A session switch must not carry the `@` file picker across (#363
    /// review): the picker lists the OUTGOING session's workspace, and its
    /// Esc-restore contract (delete the trigger `@`) applies to the OUTGOING
    /// draft. Cancel it — restoring that draft — BEFORE the switch persists
    /// drafts, so the incoming session never inherits a stale file listing
    /// and the outgoing draft is stored in its pre-`@` shape.
    fn close_file_picker_for_session_switch(&mut self) {
        if self.state.file_picker.is_some() {
            self.cancel_composer_file_picker();
        }
    }

    /// The directory the `@` picker scans: the ACTIVE session's server-reported
    /// workspace root (when it exists on THIS machine — local/stdio launches),
    /// else the workspace pane root, else the process cwd. Remote workspaces
    /// whose roots don't exist locally fall through to the local cwd — v1 of
    /// the picker is a client-local feature by design (no protocol traffic).
    pub fn effective_workspace_root(&self) -> Option<std::path::PathBuf> {
        self.state.effective_workspace_root()
    }

    fn file_picker_scan_root(&self) -> Option<std::path::PathBuf> {
        self.effective_workspace_root()
    }

    /// True when a turn is running on the active session, whether or not it has
    /// streamed its first token yet. `active_turn()` requires a `live_reply`,
    /// which only exists once the first assistant delta arrives — so in the
    /// window between turn-start and the first token (model thinking, or a tool
    /// call before any text) it returns `None` even though a turn IS running.
    /// The run-state is set to `InProgress` at turn-start (before any delta), so
    /// combining both gives the correct "is a turn active" answer for the whole
    /// turn lifecycle. Use this for staging/idle decisions; using `active_turn()`
    /// alone would start a SECOND concurrent turn when a prompt arrives early.
    fn turn_in_progress(&self) -> bool {
        self.state.active_turn().is_some() || self.state.run_state.is_active()
    }

    /// Mid-turn staging chokepoint for every prompt submission (composer,
    /// menu `SubmitPrompt`, `PromptTemplate`): an active turn stages the
    /// prompt FIFO onto the session's queue (each staged prompt drains as
    /// its OWN turn at turn-end, preserving order), unless steering is
    /// opted in (`steer_mid_turn`) AND the server supports `turn/steer`
    /// (octos#1807) — then the prompt is injected into the live turn —
    /// starting a SECOND `turn/start` concurrently with the live turn
    /// corrupts run-state bookkeeping and races the server — while an idle
    /// session starts the turn. Slash/bang inputs never reach here: the
    /// composer dispatches them BEFORE this chokepoint (see
    /// [`Self::compose_command`]), so they can never be steered as plain
    /// text.
    fn queue_or_start_prompt_turn(
        &mut self,
        prompt: String,
        queued_status: String,
    ) -> Option<AppUiCommand> {
        if self.turn_in_progress() {
            if let Some(command) = self.try_steer_live_turn(&prompt) {
                return Some(command);
            }
            self.state.pending_messages.push(prompt);
            self.state.status = t!("status.message_staged").into_owned();
            self.state.scroll_transcript_to_latest();
            return None;
        }

        let command = self.start_prompt_turn(prompt.clone(), queued_status);
        if let Some(AppUiCommand::SubmitPrompt(params)) = &command {
            // Arm the in-flight gate exactly like the staged drain does. A
            // transport-level death of this `turn/start` — the stdio child
            // restarting, a failed scoped-open barrier — is reported as
            // `request_cancelled`/`send_failed`, and the gate is the only
            // path that re-stages the prompt. Without it a prompt typed
            // during a daemon restart left its optimistic bubble in the
            // transcript and never ran (2026-09-04 soak: T24-style prompt
            // silently lost).
            self.state.staged_submit_in_flight.insert(
                params.session_id.clone(),
                StagedSubmitGate::in_flight(params.turn_id.clone(), prompt),
            );
        }
        command
    }

    /// octos#1807: steer a mid-turn prompt into the ACTIVE turn instead of
    /// staging it. Returns the `turn/steer` command, or `None` to fall back
    /// to EXACTLY today's staging path (every gate below is silent — no
    /// status noise — so an old server stays byte-identical):
    ///
    /// * capability — the server must advertise `turn/steer`;
    /// * read-only mode never steers (mirrors the `turn/start` block);
    /// * FIFO — a non-empty staged queue means earlier text is still waiting
    ///   for turn-end; steering the newer text PAST it would reorder the
    ///   user's messages, so it stages behind them instead;
    /// * a LIVE turn only (`active_turn()`, i.e. `live_reply` bound — which
    ///   `TurnStarted` does for every turn, ours or server-initiated). In
    ///   the pre-`TurnStarted` window after our own submit the turn is not
    ///   admitted server-side yet: a steer there races the in-flight
    ///   `turn/start` and can START a second real turn (the server's
    ///   no-active-turn fallback), inverting submit order — so that window
    ///   stages like today. This also makes `expected_turn_id` always
    ///   known, never `None`.
    ///
    /// On steer: the optimistic transcript echo is recorded exactly like a
    /// normal submit (the drain-time persisted `UserMessage` envelope echo
    /// reconciles it — see [`AppState::apply_user_row_echo`]), and the
    /// prompt is stashed FIFO in `pending_turn_steers` so an attributed
    /// steer failure can re-stage it (the text must never be lost).
    fn try_steer_live_turn(&mut self, prompt: &str) -> Option<AppUiCommand> {
        // Enter steers by default; Tab explicitly queues. Unsupported servers
        // retain FIFO behavior, and a saved /steer off preference is respected.
        if !self.state.steer_mid_turn || !Self::image_media_from_prompt(prompt).is_empty() {
            return None;
        }
        if self.state.readonly {
            return None;
        }
        if !self
            .state
            .capabilities
            .as_ref()
            .is_some_and(|capabilities| {
                capabilities.supports_method(crate::model::APPUI_METHOD_TURN_STEER)
            })
        {
            return None;
        }
        if !self.state.pending_messages.is_empty() {
            return None;
        }
        let (session_id, turn_id) = self
            .state
            .active_turn()
            .map(|(session_id, turn_id)| (session_id.clone(), turn_id.clone()))?;
        // The user just Esc'd THIS turn. `live_reply` stays bound through the
        // optimistic-idle freeze, so `active_turn()` is still `Some` and the
        // gates above all pass — but the turn is being torn down. The server
        // counts `Interrupting` as still-live and ACCEPTS the steer, then
        // aborts the turn without draining its input buffer, so the prompt is
        // dropped with only a server-side warning. Because the RPC succeeded,
        // `pending_turn_steers` is popped with no attributed failure and the
        // text is never re-staged — while the transcript already shows it as
        // sent. Stage instead: `queue_or_start_prompt_turn` pushes to
        // `pending_messages`, which drains into the NEXT turn.
        //
        // This is exactly the window the optimistic idle invites: the chip
        // reads Idle after Esc, so typing the corrected prompt immediately is
        // the natural next gesture.
        if self.state.turn_locally_interrupted(&session_id, &turn_id) {
            return None;
        }
        self.state.record_submitted_user_prompt(
            session_id.clone(),
            turn_id.clone(),
            prompt.to_owned(),
        );
        self.state.scroll_transcript_to_latest();
        self.state.status = t!("status.steered_into_turn").into_owned();
        self.state
            .pending_turn_steers
            .push_back(crate::model::PendingTurnSteer {
                session_id: session_id.clone(),
                turn_id: turn_id.clone(),
                prompt: prompt.to_owned(),
            });
        Some(AppUiCommand::TurnSteer(crate::model::TurnSteerParams {
            session_id,
            expected_turn_id: Some(turn_id),
            input: vec![InputItem::Text {
                text: prompt.to_owned(),
            }],
        }))
    }

    #[allow(dead_code)]
    pub(crate) fn slash_command_matches(&self, query: &str) -> Vec<SlashCommandMatch> {
        let registry = CommandRegistry::with_core_commands();
        let query = query.trim().trim_start_matches('/').to_ascii_lowercase();
        let ctx = self.state.availability_context();
        let mut matches = registry
            .visible_commands(&ctx)
            .into_iter()
            .filter_map(|visible| {
                let command = visible.command;
                let names = std::iter::once(command.name).chain(command.aliases.iter().copied());
                let exact_match = names
                    .clone()
                    .any(|name| name.eq_ignore_ascii_case(query.as_str()));
                let rank = if query.is_empty() || exact_match {
                    Some(0)
                } else if names
                    .clone()
                    .any(|name| name.to_ascii_lowercase().starts_with(&query))
                {
                    Some(1)
                } else if names
                    .clone()
                    .any(|name| name.to_ascii_lowercase().contains(&query))
                    || t!(command.description)
                        .to_ascii_lowercase()
                        .contains(&query)
                {
                    Some(2)
                } else {
                    None
                }?;
                Some((
                    rank,
                    SlashCommandMatch {
                        name: command.slash_name(),
                        description: t!(command.description).into_owned(),
                        available: visible.availability.is_available(),
                    },
                ))
            })
            .collect::<Vec<_>>();
        matches.sort_by_key(|(rank, command)| (*rank, command.name.clone()));
        matches.into_iter().map(|(_, command)| command).collect()
    }

    fn dispatch_slash_command(&mut self, draft: &str) -> SlashDispatchOutcome {
        let registry = CommandRegistry::with_core_commands();
        let resolution = registry.resolve(draft);
        self.state.clear_current_composer_draft();

        match resolution {
            CommandResolution::Found {
                command,
                invocation,
            } => {
                // `/peer clear` is a purely client-side dock tidy (prune finished
                // peers). It must stay reachable even when the server lost the
                // peer/prepare capability — which is exactly when orphan peers
                // from an earlier connection pile up. Route it before the
                // capability gate below; every other `/peer …` verb still gates.
                if matches!(
                    &command.entry,
                    crate::menu::types::CommandEntry::LocalAction(
                        crate::menu::types::LocalAction::Custom("peer"),
                    )
                ) && draft.trim().strip_prefix("/peer").map(str::trim) == Some("clear")
                {
                    return self.dispatch_peer_slash(draft);
                }
                let availability = registry.evaluate(command, &self.state.availability_context());
                if !availability.is_available() {
                    let command_name = command.slash_name();
                    let fallback_reason = t!("status.command_unavailable");
                    self.show_unavailable_slash_command(
                        &command_name,
                        availability.reason.as_deref().unwrap_or(&fallback_reason),
                    );
                    return SlashDispatchOutcome::Rejected;
                }
                // M15-E autonomy commands need richer-than-verb parsing
                // (intervals, multi-word objectives). The registry's
                // job here is purely capability gating + menu visibility;
                // the parser owns syntax.
                if matches!(
                    &command.entry,
                    crate::menu::types::CommandEntry::LocalAction(
                        crate::menu::types::LocalAction::Custom("autonomy"),
                    )
                ) {
                    return self.dispatch_autonomy_slash(draft);
                }
                if matches!(
                    &command.entry,
                    crate::menu::types::CommandEntry::LocalAction(
                        crate::menu::types::LocalAction::Custom("research"),
                    )
                ) {
                    return self.dispatch_research_slash(draft);
                }
                if matches!(
                    &command.entry,
                    crate::menu::types::CommandEntry::LocalAction(
                        crate::menu::types::LocalAction::Custom("undo"),
                    )
                ) {
                    return self.dispatch_undo_slash();
                }
                if let crate::menu::types::CommandEntry::LocalAction(
                    crate::menu::types::LocalAction::Custom(custom_name),
                ) = &command.entry
                {
                    match *custom_name {
                        "redo" => return self.dispatch_redo_slash(),
                        "fork" => return self.dispatch_fork_slash(invocation.args),
                        "mode" => return self.dispatch_mode_slash(invocation.args),
                        "diagnostics" => return self.dispatch_diagnostics_slash(),
                        "init" => return self.dispatch_init_slash(invocation.args),
                        "local" => return self.dispatch_local_probe_slash(),
                        "rules" | "hooks" | "plugins" => {
                            return self.dispatch_extensibility_inspect_slash(custom_name);
                        }
                        "swarm" => return self.dispatch_swarm_slash(invocation.args),
                        "artifact" => return self.dispatch_artifact_slash(),
                        "plan" => return self.dispatch_plan_slash(invocation.args),
                        "grill-me" => return self.dispatch_grill_me_slash(invocation.args),
                        "boost" => return self.dispatch_boost_slash(invocation.args),
                        "schedule" => return self.dispatch_schedule_slash(invocation.args),
                        _ => {}
                    }
                }
                if matches!(
                    &command.entry,
                    crate::menu::types::CommandEntry::LocalAction(
                        crate::menu::types::LocalAction::Custom("peer"),
                    )
                ) {
                    return self.dispatch_peer_slash(draft);
                }
                if matches!(
                    &command.entry,
                    crate::menu::types::CommandEntry::LocalAction(
                        crate::menu::types::LocalAction::Custom("gather"),
                    )
                ) {
                    return self.dispatch_gather_slash(draft);
                }
                self.dispatch_command_entry(&command.entry, Some(invocation.args))
            }
            CommandResolution::EmptyCommand => {
                self.open_menu(MenuId::from(crate::menu::registry::MENU_HELP));
                SlashDispatchOutcome::Rejected
            }
            CommandResolution::Unknown { invocation } => {
                if let Some(cwd) = self.effective_workspace_root()
                    && let Some(custom) =
                        crate::custom_commands::find_custom_command(&cwd, invocation.name)
                {
                    if self.state.readonly {
                        self.state.status = t!("status.readonly_turn_disabled").into_owned();
                        return SlashDispatchOutcome::Rejected;
                    }
                    let expanded =
                        crate::custom_commands::expand_template(&custom.template, invocation.args);
                    let effective = match self.state.coding_mode.prompt_prefix() {
                        Some(prefix) => format!("{prefix}{expanded}"),
                        None => expanded,
                    };
                    let cmd = self.queue_or_start_prompt_turn(
                        effective,
                        format!("Ran custom command /{}", custom.name),
                    );
                    return SlashDispatchOutcome::accepted(cmd);
                }
                self.show_unknown_slash_command(&format!("/{}", invocation.name), draft);
                // Keep the draft: a typo ("/heelp") should be correctable in
                // place, not silently discarded along with the warning.
                self.state.set_composer_text(draft);
                SlashDispatchOutcome::Rejected
            }
            CommandResolution::NotCommand => SlashDispatchOutcome::Rejected,
        }
    }

    /// M15-E: parse `/agents`, `/goal`, `/loop` through
    /// [`crate::autonomy::parse_autonomy_slash`] and dispatch one
    /// Octos UI command per parsed intent. Capability checks are enforced
    /// at the dispatch site (and via the registry's
    /// `coding.autonomy.v1` gate), so old servers see the slash
    /// command rendered as `Unsupported` rather than getting probed.
    pub(crate) fn dispatch_autonomy_slash(&mut self, draft: &str) -> SlashDispatchOutcome {
        // Each `dispatch_*_command` produces a single `Option<AppUiCommand>`:
        // `Some` when it accepts (every accepted autonomy intent emits a
        // command), `None` when it rejects (missing session, capability gate,
        // readonly-mutating block, bad id, no active turn). Map that Option by
        // `is_some` to Accepted/Rejected. Parse errors and `Ok(None)` (no
        // intent, e.g. bare `/turn`) are rejected — fail-closed, never recorded.
        if let Some(rest) = draft.trim().strip_prefix("/goal") {
            let trimmed = rest.trim();
            if let Some(op_rest) = trimmed.strip_prefix("operator") {
                return self.dispatch_goal_operator_slash(op_rest.trim());
            }
        }
        let produced = match crate::autonomy::parse_autonomy_slash(draft) {
            Ok(Some(crate::autonomy::AutonomyCommand::Agents(cmd))) => {
                self.dispatch_agents_command(cmd)
            }
            Ok(Some(crate::autonomy::AutonomyCommand::Task(cmd))) => {
                self.dispatch_task_command(cmd)
            }
            Ok(Some(crate::autonomy::AutonomyCommand::Thread(cmd))) => {
                self.dispatch_thread_command(cmd)
            }
            Ok(Some(crate::autonomy::AutonomyCommand::Turn(cmd))) => {
                self.dispatch_turn_command(cmd)
            }
            Ok(Some(crate::autonomy::AutonomyCommand::Goal(cmd))) => {
                self.dispatch_goal_command(cmd)
            }
            Ok(Some(crate::autonomy::AutonomyCommand::Loop(cmd))) => {
                self.dispatch_loop_command(cmd)
            }
            Ok(None) => return SlashDispatchOutcome::Rejected,
            Err(err) => {
                self.state.status = match err {
                    crate::autonomy::AutonomyParseError::SpawnCountTooLarge { count, max } => {
                        t!("status.spawn_count_too_large", count = count, max = max).into_owned()
                    }
                    other => other.to_string(),
                };
                // Keep the draft: one mistyped digit must not lose a long prompt.
                self.state.set_composer_text(draft);
                return SlashDispatchOutcome::Rejected;
            }
        };
        match produced {
            Some(command) => SlashDispatchOutcome::accepted(Some(command)),
            None => {
                // A refused command (read-only peer, cap, active turn, …)
                // keeps the draft, like the plain-prompt peer guard does.
                self.state.set_composer_text(draft);
                SlashDispatchOutcome::Rejected
            }
        }
    }

    /// `/research` — manage the named provider lanes (`sub_providers`) that back
    /// the isolated deep_research pipeline router (Stage 1). Bare `/research`
    /// opens the lanes menu and refreshes it; `add`/`rm` mutate a lane inline.
    /// Changes are RESTART-to-apply on a pinned solo profile (the router builds
    /// at ProfileRuntime bootstrap) — the mutation status says so.
    /// `/undo` (#1768): open the snapshot picker and refresh it for the
    /// ACTIVE session.
    pub fn cycle_coding_mode(&mut self) {
        self.state.coding_mode = self.state.coding_mode.cycle();
        self.state.status = format!(
            "Coding mode: {} (Shift+Tab or /mode to switch)",
            self.state.coding_mode.badge()
        );
    }

    fn dispatch_mode_slash(&mut self, args: &str) -> SlashDispatchOutcome {
        let trimmed = args.trim();
        if trimmed.is_empty() {
            self.cycle_coding_mode();
            return SlashDispatchOutcome::accepted(None);
        }
        match crate::model::CodingMode::from_str_loose(trimmed) {
            Some(mode) => {
                self.state.coding_mode = mode;
                self.state.status = format!("Coding mode set to {}", mode.badge());
                SlashDispatchOutcome::accepted(None)
            }
            None => {
                self.state.status = "Usage: /mode [build|plan|review] (or press Shift+Tab)".into();
                SlashDispatchOutcome::Rejected
            }
        }
    }

    fn dispatch_redo_slash(&mut self) -> SlashDispatchOutcome {
        let Some(session_id) = self.active_session().map(|s| s.id.clone()) else {
            self.state.status = "No active session to redo snapshot.".into();
            return SlashDispatchOutcome::Rejected;
        };
        let Some(snapshot_id) = self
            .state
            .snapshot_redo_by_session
            .get(&session_id)
            .and_then(|stack| stack.last())
            .cloned()
        else {
            self.state.status = "Nothing to redo (run /undo first).".into();
            return SlashDispatchOutcome::Rejected;
        };
        let previous_snapshot_ids = self
            .state
            .snapshots_state
            .as_ref()
            .map(|s| s.snapshots.iter().map(|row| row.id.clone()).collect())
            .unwrap_or_default();
        self.state.pending_snapshot_restore = Some(crate::model::PendingSnapshotRestore {
            session_id: session_id.clone(),
            target_snapshot_id: snapshot_id.clone(),
            is_redo: true,
            previous_snapshot_ids,
        });
        self.state.status = format!("Redoing workspace to snapshot {snapshot_id}…");
        SlashDispatchOutcome::accepted(Some(AppUiCommand::SnapshotRestore(
            crate::model::SnapshotRestoreParams {
                session_id,
                snapshot_id,
            },
        )))
    }

    fn dispatch_fork_slash(&mut self, args: &str) -> SlashDispatchOutcome {
        let Some(session_id) = self.active_session().map(|s| s.id.clone()) else {
            self.state.status = "No active session to fork.".into();
            return SlashDispatchOutcome::Rejected;
        };
        let suffix = args.trim();
        let new_chat_id = if suffix.is_empty() {
            let id = octos_ui_protocol::ui_protocol::TurnId::new().0.to_string();
            format!("fork-{}", &id[..8.min(id.len())])
        } else {
            suffix
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                        c
                    } else {
                        '-'
                    }
                })
                .collect()
        };
        self.state.status = format!("Forking session into `{new_chat_id}`…");
        SlashDispatchOutcome::accepted(Some(AppUiCommand::SessionFork(
            octos_ui_protocol::ui_protocol::SessionForkParams {
                session_id,
                new_chat_id,
                copy_messages: None,
            },
        )))
    }

    fn dispatch_diagnostics_slash(&mut self) -> SlashDispatchOutcome {
        self.state.pending_diagnostics_scan = true;
        if let Some(ref diag) = self.state.workspace_diagnostics {
            if let Some(ref err) = diag.scan_error {
                self.state.status =
                    format!("Refreshing diagnostics (last {} failed: {err})…", diag.tool);
            } else {
                self.state.status = format!(
                    "Refreshing diagnostics (last {}: {} errors, {} warnings)…",
                    diag.tool, diag.errors, diag.warnings
                );
            }
        } else {
            self.state.status = "Scanning workspace toolchain diagnostics…".into();
        }
        SlashDispatchOutcome::accepted(None)
    }

    fn dispatch_init_slash(&mut self, args: &str) -> SlashDispatchOutcome {
        let force = args
            .split_whitespace()
            .any(|tok| tok == "--force" || tok == "-f");
        let Some(cwd) = self.effective_workspace_root() else {
            self.state.status = "Cannot resolve workspace directory for /init.".into();
            return SlashDispatchOutcome::Rejected;
        };
        match crate::lsp_diag::scaffold_agents_md(&cwd, force) {
            Ok(path) => {
                self.state.status = format!("Created {}", path.display());
                SlashDispatchOutcome::accepted(None)
            }
            Err(err) => {
                self.state.status = format!("/init: {err}");
                SlashDispatchOutcome::Rejected
            }
        }
    }

    fn dispatch_local_probe_slash(&mut self) -> SlashDispatchOutcome {
        let endpoints = crate::local_probe::probe_local_endpoints();
        let oasp_presets = crate::local_probe::discover_oasp_presets();
        let mut live: Vec<String> = endpoints
            .iter()
            .filter(|e| e.reachable)
            .map(|e| e.label.to_string())
            .collect();
        for preset in oasp_presets.iter().filter(|p| p.reachable) {
            if !live.iter().any(|l| l == &preset.label) {
                live.push(preset.label.clone());
            }
        }
        let env_keys = crate::local_probe::detect_env_api_keys();
        let env_names: Vec<&str> = env_keys.iter().map(|e| e.env_var).collect();
        let ep_summary = if live.is_empty() {
            "none reachable on localhost".to_string()
        } else {
            live.join(", ")
        };
        let env_summary = if env_names.is_empty() {
            "none detected".to_string()
        } else {
            env_names.join(", ")
        };
        self.state.status = format!("Local endpoints: {ep_summary} | Env keys: {env_summary}");
        SlashDispatchOutcome::accepted(None)
    }

    pub fn open_swarm_cockpit(&mut self) {
        let root = self.effective_workspace_root();
        let worktrees = crate::swarm_cockpit::discover_peer_worktrees(
            root.as_deref(),
            &self.state.peer_session_meta,
        );
        self.state.swarm_cockpit.open(worktrees);
        self.state.status =
            "Swarm Cockpit opened (1=Workers · 2=Board · 3=Worktrees · Esc close)".into();
    }

    pub fn open_artifact_picker(&mut self) {
        let root = self.effective_workspace_root();
        let entries = crate::artifacts_view::collect_artifacts(&self.state, root.as_deref());
        let count = entries.len();
        self.state.artifact_picker.open(entries);
        self.state.status = format!("Artifact Picker opened ({count} deliverables)");
    }

    fn dispatch_swarm_slash(&mut self, args: &str) -> SlashDispatchOutcome {
        let shards = crate::workflows::parse_swarm_shards(args);
        if shards.is_empty() {
            self.open_swarm_cockpit();
            return SlashDispatchOutcome::accepted(None);
        }
        let Some(session_id) = self.active_session().map(|s| s.id.clone()) else {
            self.state.status = "No active session to dispatch swarm tasks.".into();
            return SlashDispatchOutcome::Rejected;
        };
        if !self.require_mutating_appui_method(crate::model::APPUI_METHOD_PEER_PREPARE) {
            return SlashDispatchOutcome::Rejected;
        }
        if self
            .state
            .pending_peer_prepare
            .as_ref()
            .is_some_and(|p| p.created.elapsed() < crate::model::PEER_PREPARE_TTL)
        {
            self.state.status = "A peer/swarm preparation is already in flight.".into();
            return SlashDispatchOutcome::Rejected;
        }
        let brief = shards
            .iter()
            .enumerate()
            .map(|(i, task)| format!("Shard {}: {task}", i + 1))
            .collect::<Vec<_>>()
            .join("\n");
        let profile_id = self.active_session_profile_id();
        self.state.pending_peer_prepare = Some(crate::model::PendingPeerPrepare {
            brief: brief.clone(),
            go: false,
            created: std::time::Instant::now(),
        });
        self.state.status = format!("Preparing {} swarm worker(s)…", shards.len());
        SlashDispatchOutcome::accepted(Some(AppUiCommand::PeerPrepare(
            crate::model::PeerPrepareParams {
                brief,
                n: Some(shards.len() as u32),
                worktree: true,
                cwd: self
                    .effective_workspace_root()
                    .map(|p| p.to_string_lossy().into_owned()),
                title: Some("swarm".into()),
                session_id: Some(session_id),
                profile_id,
            },
        )))
    }

    fn dispatch_artifact_slash(&mut self) -> SlashDispatchOutcome {
        self.open_artifact_picker();
        SlashDispatchOutcome::accepted(None)
    }

    fn dispatch_plan_slash(&mut self, args: &str) -> SlashDispatchOutcome {
        let trimmed = args.trim();
        if trimmed.eq_ignore_ascii_case("hud") {
            self.state.plan_hud_collapsed = !self.state.plan_hud_collapsed;
            self.state.status = if self.state.plan_hud_collapsed {
                "Plan checklist HUD collapsed".into()
            } else {
                "Plan checklist HUD expanded".into()
            };
            return SlashDispatchOutcome::accepted(None);
        }
        self.state.coding_mode = crate::model::CodingMode::Plan;
        if trimmed.is_empty() {
            self.state.status = "Coding mode set to PLAN (read-only exploration)".into();
            return SlashDispatchOutcome::accepted(None);
        }
        let prompt = crate::workflows::build_plan_prompt(trimmed);
        let effective = match self.state.coding_mode.prompt_prefix() {
            Some(prefix) => format!("{prefix}{prompt}"),
            None => prompt,
        };
        SlashDispatchOutcome::accepted(
            self.queue_or_start_prompt_turn(effective, "Starting structured Plan turn…".into()),
        )
    }

    fn dispatch_grill_me_slash(&mut self, args: &str) -> SlashDispatchOutcome {
        let prompt = crate::workflows::build_grill_me_prompt(args);
        let effective = match self.state.coding_mode.prompt_prefix() {
            Some(prefix) => format!("{prefix}{prompt}"),
            None => prompt,
        };
        SlashDispatchOutcome::accepted(self.queue_or_start_prompt_turn(
            effective,
            "Starting /grill-me interactive design interview…".into(),
        ))
    }

    fn dispatch_boost_slash(&mut self, args: &str) -> SlashDispatchOutcome {
        let prompt = crate::workflows::build_boost_prompt(args);
        let effective = match self.state.coding_mode.prompt_prefix() {
            Some(prefix) => format!("{prefix}{prompt}"),
            None => prompt,
        };
        SlashDispatchOutcome::accepted(self.queue_or_start_prompt_turn(
            effective,
            "Starting /boost deep analysis & verification turn…".into(),
        ))
    }

    fn dispatch_schedule_slash(&mut self, args: &str) -> SlashDispatchOutcome {
        let Some(session_id) = self.active_session().map(|s| s.id.clone()) else {
            self.state.status = "No active session for /schedule.".into();
            return SlashDispatchOutcome::Rejected;
        };
        let profile_id = self.active_session_profile_id();
        match crate::workflows::parse_schedule_args(args) {
            Ok(action) => {
                let cmd =
                    crate::workflows::schedule_action_to_command(action, session_id, profile_id);
                let method = cmd.method();
                let is_read = matches!(
                    cmd,
                    AppUiCommand::CronList(_) | AppUiCommand::MonitorList(_)
                );
                if !is_read && self.state.readonly {
                    self.state.status = format!("{method} is disabled in read-only mode.");
                    return SlashDispatchOutcome::Rejected;
                }
                self.state.status = format!("Dispatching {method}…");
                SlashDispatchOutcome::accepted(Some(cmd))
            }
            Err(err) => {
                self.state.status = err;
                SlashDispatchOutcome::Rejected
            }
        }
    }

    fn dispatch_goal_operator_slash(&mut self, args: &str) -> SlashDispatchOutcome {
        let Some(session_id) = self.active_autonomy_session_id() else {
            self.state.status = "No active session for /goal operator.".into();
            return SlashDispatchOutcome::Rejected;
        };
        if self.state.readonly {
            self.state.status = "Goal operator transitions are disabled in read-only mode.".into();
            return SlashDispatchOutcome::Rejected;
        }
        let mut parts = args.splitn(2, char::is_whitespace);
        let Some(raw_action) = parts.next().map(str::trim).filter(|s| !s.is_empty()) else {
            self.state.status =
                "Usage: /goal operator <reopen|archive> [reason] (use /goal pause|resume|stop for active lifecycle)"
                    .into();
            return SlashDispatchOutcome::Rejected;
        };
        let action = match crate::workflows::validate_goal_operator_action(raw_action) {
            Ok(valid) => valid,
            Err(err) => {
                self.state.status = err;
                return SlashDispatchOutcome::Rejected;
            }
        };
        let reason = parts.next().unwrap_or("");
        let goal_id = self
            .state
            .session_autonomy_for(&session_id)
            .and_then(|a| a.goal.as_ref())
            .map(|g| g.goal_id.clone())
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| "active".into());
        let profile_id = self.active_session_profile_id();
        self.state.status = format!("Sending goal operator transition `{action}`…");
        SlashDispatchOutcome::accepted(Some(crate::workflows::build_goal_operator_transition(
            session_id, profile_id, goal_id, action, reason,
        )))
    }

    fn dispatch_extensibility_inspect_slash(&mut self, kind: &str) -> SlashDispatchOutcome {
        let mut found = Vec::new();
        let mut roots = Vec::new();
        if let Some(cwd) = self.effective_workspace_root() {
            roots.push(cwd.join(".octos").join(kind));
        }
        if let Some(home) = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(std::path::PathBuf::from)
        {
            roots.push(home.join(".octos").join(kind));
        }
        for dir in roots {
            if let Ok(entries) = std::fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    if let Some(name) = entry.file_name().to_str() {
                        found.push(name.to_string());
                    }
                }
            }
        }
        found.sort();
        found.dedup();
        if found.is_empty() {
            self.state.status =
                format!("No {kind} configured under .octos/{kind} or ~/.octos/{kind}");
        } else {
            self.state.status = format!("{kind} ({}): {}", found.len(), found.join(", "));
        }
        SlashDispatchOutcome::accepted(None)
    }

    pub(crate) fn dispatch_undo_slash(&mut self) -> SlashDispatchOutcome {
        let Some(session_id) = self
            .state
            .active_session()
            .map(|session| session.id.clone())
        else {
            self.state.status = t!("status.undo_no_session").into_owned();
            return SlashDispatchOutcome::Rejected;
        };
        self.open_menu(MenuId::from(crate::menu::registry::MENU_UNDO));
        SlashDispatchOutcome::accepted(Some(AppUiCommand::SnapshotList(
            crate::model::SnapshotListParams { session_id },
        )))
    }

    /// `/peer <brief…>` (#395): spin off a peer agent session seeded with a
    /// durable brief. Grammar: `--` flags before the first non-flag token
    /// (`--go` switch focus once opened, `--worktree`, `--cwd <path>` which
    /// consumes the next token); everything from the first non-flag token on
    /// is the brief VERBATIM. Unknown flags, a `--cwd` with no value, and an
    /// empty brief after flags all reject with the usage status. Bare `/peer`
    /// prefills the composer for argument typing (the same
    /// `LocalAction::EditComposer` treatment the `/research` menu rows use).
    /// `/peer clear`: prune DONE peers (finished — not live, not blocked) from
    /// the dock roster. Never removes a running or waiting peer. Client-side
    /// only; `peer_session_meta` is otherwise insert-only, so this is how a user
    /// tidies completed/orphaned peers left over from earlier work.
    fn clear_finished_peers(&mut self) -> SlashDispatchOutcome {
        let done: Vec<SessionKey> = self
            .state
            .peer_session_meta
            .keys()
            .filter(|sid| self.state.peer_is_done(sid))
            .cloned()
            .collect();
        for sid in &done {
            self.state.peer_session_meta.remove(sid);
        }
        self.state.status = if done.is_empty() {
            t!("status.peer_clear_none").into_owned()
        } else {
            t!("status.peer_clear_removed", n = done.len().to_string()).into_owned()
        };
        SlashDispatchOutcome::accepted(None)
    }

    pub(crate) fn dispatch_peer_slash(&mut self, draft: &str) -> SlashDispatchOutcome {
        let rest = draft.trim();
        let rest = rest.strip_prefix("/peer").unwrap_or(rest).trim_start();
        // `/peer clear` tidies the dock by pruning FINISHED peers — a purely
        // client-side roster edit (no server call), so it runs BEFORE the
        // peer/prepare capability gate below.
        if rest == "clear" {
            return self.clear_finished_peers();
        }
        // Mutating gate (readonly + capability): the transport would block the
        // emitted command anyway, but rejecting here keeps the stash from
        // being armed by a dispatch that can never complete (K3 review).
        if !self.require_mutating_appui_method(crate::model::APPUI_METHOD_PEER_PREPARE) {
            return SlashDispatchOutcome::Rejected;
        }
        if rest.is_empty() {
            // Bare `/peer`: drop the verb back into the composer so the user
            // types the brief inline (mirrors the EditComposer prefill rows).
            self.state.set_composer_text("/peer ");
            self.state.focus = FocusPane::Composer;
            self.state.status = t!("status.edit_field_prompt").into_owned();
            return SlashDispatchOutcome::accepted(None);
        }

        let mut go = false;
        let mut worktree = false;
        let mut cwd: Option<String> = None;
        let mut n: Option<u32> = None;
        let mut cursor = rest;
        loop {
            let token_end = cursor.find(char::is_whitespace).unwrap_or(cursor.len());
            let token = &cursor[..token_end];
            if !token.starts_with("--") {
                break;
            }
            cursor = cursor[token_end..].trim_start();
            match token {
                "--go" => go = true,
                "--worktree" => worktree = true,
                "--cwd" => {
                    let value_end = cursor.find(char::is_whitespace).unwrap_or(cursor.len());
                    let value = &cursor[..value_end];
                    if value.is_empty() {
                        self.state.status = t!("status.peer_usage").into_owned();
                        return SlashDispatchOutcome::Rejected;
                    }
                    cwd = Some(value.to_owned());
                    cursor = cursor[value_end..].trim_start();
                }
                // octos#1801 v2: `--n <K>` stages a fleet of K peers from this
                // ONE brief. 2..=8 client-side — `--n 1` is just `/peer` (and
                // `--n 0`/oversized are nonsense), so anything else rejects
                // with the usage line rather than shipping it to the server.
                "--n" => {
                    let value_end = cursor.find(char::is_whitespace).unwrap_or(cursor.len());
                    let value = &cursor[..value_end];
                    match value.parse::<u32>() {
                        Ok(count) if (2..=8).contains(&count) => {
                            n = Some(count);
                            cursor = cursor[value_end..].trim_start();
                        }
                        _ => {
                            self.state.status = t!("status.peer_usage").into_owned();
                            return SlashDispatchOutcome::Rejected;
                        }
                    }
                }
                _ => {
                    self.state.status = t!("status.peer_usage").into_owned();
                    return SlashDispatchOutcome::Rejected;
                }
            }
        }
        // The brief is the remainder verbatim (internal whitespace preserved);
        // only the flag prefix was consumed. Empty after flags → usage.
        let brief = cursor.trim_end();
        if brief.is_empty() {
            self.state.status = t!("status.peer_usage").into_owned();
            return SlashDispatchOutcome::Rejected;
        }

        // Single-slot stash ⇒ single in-flight prepare (K3 review, high): a
        // second `/peer` overwriting the stash would hand the FIRST result the
        // SECOND brief — the first peer's session would run the wrong task and
        // the second prepare's staged brief would be orphaned server-side.
        // Refuse while a fresh prepare is in flight; a stale one (lost
        // response) is replaced past [`PEER_PREPARE_TTL`].
        if self
            .state
            .pending_peer_prepare
            .as_ref()
            .is_some_and(|pending| pending.created.elapsed() < crate::model::PEER_PREPARE_TTL)
        {
            self.state.status = t!("status.peer_prepare_in_flight").into_owned();
            return SlashDispatchOutcome::Rejected;
        }

        // The ACTIVE session rides along so the server can default the
        // workspace root and scope the peer to this profile.
        let session_id = self
            .state
            .active_session()
            .map(|session| session.id.clone());
        // The result does not echo the brief, and `go` never crosses the
        // wire — stash both for the `PeerPrepared` apply to consume.
        self.state.pending_peer_prepare = Some(crate::model::PendingPeerPrepare {
            brief: brief.to_owned(),
            go,
            created: std::time::Instant::now(),
        });
        self.state.status = t!("status.peer_preparing").into_owned();
        SlashDispatchOutcome::accepted(Some(AppUiCommand::PeerPrepare(
            crate::model::PeerPrepareParams {
                brief: brief.to_owned(),
                n,
                title: None,
                worktree,
                cwd,
                session_id,
                profile_id: None,
            },
        )))
    }

    /// The kickoff prompt submitted into a freshly opened peer session
    /// (#395). Names the durable brief file so the peer can re-read it after
    /// context compaction.
    fn peer_kickoff_prompt(brief: &str, brief_path: &str) -> String {
        format!(
            "You are a peer agent. Your brief:\n\n{brief}\n\n(The durable copy of this brief is at {brief_path} — re-read it if your context is compacted.)"
        )
    }

    /// A session's display title for status-line hints (tui#398), falling
    /// back to the raw key for sessions not (yet) in `state.sessions`.
    fn session_title_for_hint(&self, session_id: &SessionKey) -> String {
        self.state
            .sessions
            .iter()
            .find(|session| &session.id == session_id)
            .map(|session| session.title.clone())
            .unwrap_or_else(|| session_id.0.clone())
    }

    /// The peer slug for a minted peer session key: the key's topic is
    /// `peer-<slug>` by construction, so strip the prefix (fall back to the
    /// full topic, then the raw key, for defensive rendering).
    fn peer_slug_for_key(&self, session_id: &SessionKey) -> String {
        if let Some(meta) = self.state.peer_session_meta.get(session_id) {
            return meta.slug.clone();
        }
        let slug = session_id
            .topic()
            .map(|topic| topic.strip_prefix("peer-").unwrap_or(topic))
            .unwrap_or(session_id.0.as_str());
        crate::model::peer_slug_for_display(slug)
    }

    /// The local peer runtime persists an optional operator-facing name next
    /// to `brief.md`. `peer/staged` predates that metadata and only carries an
    /// opaque routing slug for agent-created peers, so recover the name when
    /// both client and runtime share the local filesystem. Remote or older
    /// runtimes simply retain the decoded slug.
    fn peer_display_name(brief_path: &str, slug: &str) -> String {
        let fallback = crate::model::peer_slug_for_display(slug);
        let Some(peer_dir) = std::path::Path::new(brief_path).parent() else {
            return fallback;
        };
        std::fs::read_to_string(peer_dir.join("name"))
            .ok()
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty())
            .unwrap_or(fallback)
    }

    /// `turn/steer` result (octos#1807). `steered:true` — the text joined
    /// the ACTIVE turn: status only; run-state and the pre-token marker are
    /// deliberately untouched (the turn was already live and keeps
    /// streaming), and the drain-time persisted `UserMessage` envelope echo
    /// reconciles the optimistic row. `steered:false` — no active turn
    /// existed server-side (the expected turn settled in flight) and the
    /// server started a NEW REAL turn with the input: arm this client the
    /// way a normal submit does post-dispatch (pre-token marker + run-state
    /// in-progress) so the strip/gauge behave as if the user had submitted
    /// normally, and re-key the optimistic row onto the returned turn id.
    fn apply_turn_steered_event(
        &mut self,
        event: crate::client_event::TurnSteeredClientEvent,
    ) -> Option<AppUiCommand> {
        let pending = self.state.pending_turn_steers.pop_front();
        if event.result.steered {
            // task-steer-retained-until-echo: accepted, not yet confirmed —
            // keep the text until its UserMessage echo lands, or the turn's
            // terminal re-stages it.
            if let Some(pending) = pending {
                let prior_matching_user_count = self
                    .state
                    .optimistic_user_messages
                    .iter()
                    .rev()
                    .find(|optimistic| {
                        optimistic.session_id == pending.session_id
                            && optimistic.turn_id == pending.turn_id
                            && optimistic.content == pending.prompt
                    })
                    .map(|optimistic| optimistic.prior_matching_user_count)
                    .unwrap_or_else(|| {
                        // No optimistic entry survived: count every matching
                        // row present now, so only a NEW canonical row can
                        // settle the steer (fail-safe: never under-count).
                        self.find_session(&pending.session_id)
                            .map(|session| {
                                crate::model::matching_user_message_count(session, &pending.prompt)
                            })
                            .unwrap_or(0)
                    });
                self.state
                    .retained_steers
                    .push(crate::model::RetainedSteer {
                        session_id: pending.session_id,
                        turn_id: pending.turn_id,
                        prompt: pending.prompt,
                        prior_matching_user_count,
                    });
            }
            self.state.status = t!("status.steered_into_turn").into_owned();
            return None;
        }
        let Some(session_id) = pending
            .as_ref()
            .map(|pending| pending.session_id.clone())
            .or_else(|| {
                self.state
                    .active_session()
                    .map(|session| session.id.clone())
            })
        else {
            self.state.status = t!("status.queued_turn_start").into_owned();
            return None;
        };
        if let Some(pending) = pending.as_ref() {
            self.state.rekey_turn_prompt_records(
                &session_id,
                &pending.turn_id,
                &pending.prompt,
                &event.result.turn_id,
            );
        }
        // Pre-first-token marker for the server-minted turn (mirrors
        // `start_prompt_turn`): keyed per-session; `TurnStarted` clears it.
        self.state
            .pre_token_turns
            .insert(session_id.clone(), std::time::Instant::now());
        // The chip is global — only arm it when the steered session is the
        // one on screen (a background session's new turn must not repaint
        // the foreground chip; its `TurnStarted` handles its own strip row).
        if self.event_targets_active_session(&session_id) {
            self.state.set_run_state_in_progress();
        }
        self.state.status = t!("status.queued_turn_start").into_owned();
        None
    }

    /// `peer/prepare` result (#395): mint the peer session key from the
    /// server's `profile_id` + `topic` (the same
    /// `with_profile_topic(id, "local", "tui", …)` shape
    /// [`Self::dispatch_switch_to_profile`] builds), stash the kickoff for
    /// the `session/opened` that follows, and open the session. An
    /// unsolicited result (no pending `/peer` — e.g. a stale reply after a
    /// snapshot replay dropped nothing but the user moved on) opens nothing:
    /// without the brief there is no kickoff to run.
    fn apply_peer_prepared_event(
        &mut self,
        event: crate::client_event::PeerPreparedClientEvent,
    ) -> Option<AppUiCommand> {
        let Some(pending) = self.state.pending_peer_prepare.take() else {
            self.state.status = event.message;
            return None;
        };
        // A result landing past the prepare TTL is as good as unsolicited
        // (K3 review): the user has moved on, and a lost-then-recovered
        // response minutes later must not pop a session open + an unprompted
        // kickoff turn.
        if pending.created.elapsed() >= crate::model::PEER_PREPARE_TTL {
            self.state.status = event.message;
            return None;
        }
        let result = event.result;
        // octos#1801 v2 fleet: >1 staged peers → mint EVERY session key, stash
        // a per-member kickoff (the ONE shared brief suffixed with the member
        // lens), open the FIRST session via this apply's return value and ride
        // the remaining opens on the generic bounded follow-up queue
        // (`pending_autonomy_hydration`, drained by the event loop right after
        // this apply; fleet max 8 < queue cap 16). `--go` follows the FIRST
        // peer only. A scalar/one-entry result (v1 server via the serde
        // default, or n absent) takes the single-peer path below unchanged.
        if result.peers.len() > 1 {
            self.state.prune_stale_peer_kickoffs();
            let total = result.peers.len();
            let mut first_open: Option<AppUiCommand> = None;
            for (index, entry) in result.peers.iter().enumerate() {
                let session_id = octos_core::SessionKey::with_profile_topic(
                    &entry.profile_id,
                    "local",
                    "tui",
                    &entry.topic,
                );
                let member = index + 1;
                let brief = format!(
                    "{brief}\n\n(You are fleet member {member} of {total} — peers were given \
                     this same brief; differentiate your angle.)",
                    brief = pending.brief,
                );
                self.state.pending_peer_kickoffs.insert(
                    session_id.clone(),
                    crate::model::PeerKickoff {
                        slug: entry.slug.clone(),
                        brief,
                        brief_path: entry.brief_path.clone(),
                        go: pending.go && index == 0,
                        agent_staged: false,
                        created: std::time::Instant::now(),
                    },
                );
                let open =
                    AppUiCommand::OpenSession(octos_ui_protocol::ui_protocol::SessionOpenParams {
                        client_commands: None,
                        session_id,
                        topic: None,
                        profile_id: Some(entry.profile_id.clone()),
                        cwd: Some(entry.cwd.clone()),
                        sandbox: None,
                        after: None,
                        session_ref: None,
                        work_mode: None,
                    });
                if first_open.is_none() {
                    first_open = Some(open);
                } else {
                    self.state.enqueue_autonomy_hydration(open);
                }
            }
            self.state.status = t!(
                "status.peer_fleet_opening",
                n = total,
                slug = crate::model::peer_slug_for_display(&result.slug)
            )
            .into_owned();
            return first_open;
        }
        let session_id = octos_core::SessionKey::with_profile_topic(
            &result.profile_id,
            "local",
            "tui",
            &result.topic,
        );
        self.state.prune_stale_peer_kickoffs();
        self.state.pending_peer_kickoffs.insert(
            session_id.clone(),
            crate::model::PeerKickoff {
                slug: result.slug.clone(),
                brief: pending.brief,
                brief_path: result.brief_path,
                go: pending.go,
                agent_staged: false,
                created: std::time::Instant::now(),
            },
        );
        self.state.status = t!(
            "status.peer_opening",
            slug = crate::model::peer_slug_for_display(&result.slug)
        )
        .into_owned();
        Some(AppUiCommand::OpenSession(
            octos_ui_protocol::ui_protocol::SessionOpenParams {
                client_commands: None,
                session_id,
                topic: None,
                profile_id: Some(result.profile_id),
                cwd: Some(result.cwd),
                sandbox: None,
                after: None,
                session_ref: None,
                work_mode: None,
            },
        ))
    }

    /// Durable `peer/staged` notification (octos#1801 v3): a server-side
    /// agent staged a peer via its `peer_spawn` tool — auto-open it in the
    /// background by riding the exact `/peer` flow: stash a go-less
    /// [`crate::model::PeerKickoff`] under the minted peer key and emit
    /// `session/open`; the `session/opened` arm then pops the stash and
    /// fires the kickoff TO THE PEER KEY without touching focus (#401).
    ///
    /// Durable ⇒ REPLAYED on reconnect (and deliverable twice), so this is
    /// idempotent: a peer whose session already exists — or whose kickoff is
    /// already stashed (open still in flight) — sets no state and emits no
    /// command, just a low-key status. Stale stashes are pruned FIRST
    /// (mirrors [`Self::apply_peer_prepared_event`]) so a dead open past
    /// [`crate::model::PEER_KICKOFF_TTL`] cannot block a fresh staging.
    fn apply_peer_staged_event(
        &mut self,
        event: crate::model::PeerStagedParams,
    ) -> Option<AppUiCommand> {
        let display_name = Self::peer_display_name(&event.brief_path, &event.slug);
        let session_id = octos_core::SessionKey::with_profile_topic(
            &event.profile_id,
            "local",
            "tui",
            &event.topic,
        );
        self.state.prune_stale_peer_kickoffs();
        let session_exists = self
            .state
            .sessions
            .iter()
            .any(|session| session.id == session_id);
        let open_in_flight = self.state.pending_peer_kickoffs.contains_key(&session_id);
        if session_exists || open_in_flight {
            self.state.status = t!("status.peer_staged_known", slug = display_name).into_owned();
            return None;
        }
        // A slug legitimately REUSED after a `peer/closed` restages here: clear
        // any lingering close-stamp so this peer's own `session/opened` is not
        // swallowed by the Bug 2 guard (the stamp only defends against a stale
        // open from the PREVIOUS peer that shared this key).
        self.state.recently_closed_peers.remove(&session_id);
        self.state.pending_peer_kickoffs.insert(
            session_id.clone(),
            crate::model::PeerKickoff {
                slug: display_name.clone(),
                brief: event.brief,
                brief_path: event.brief_path,
                go: false,
                agent_staged: true,
                created: std::time::Instant::now(),
            },
        );
        self.state.status = t!("status.peer_staged_by_agent", slug = display_name).into_owned();
        Some(AppUiCommand::OpenSession(
            octos_ui_protocol::ui_protocol::SessionOpenParams {
                client_commands: None,
                session_id,
                topic: None,
                profile_id: Some(event.profile_id),
                cwd: Some(event.cwd),
                sandbox: None,
                after: None,
                session_ref: None,
                work_mode: None,
            },
        ))
    }

    /// Window after a `peer/closed` during which a `session/opened` for the same
    /// key is treated as a stale in-flight open and swallowed (Bug 2). Generous
    /// enough to cover a delayed/replayed open, far below any real slug-reuse gap.
    const RECENTLY_CLOSED_PEER_TTL: std::time::Duration = std::time::Duration::from_secs(30);

    /// Durable `peer/closed` notification (octos#1801 v3): a peer session the
    /// server tore down must vanish from the peer dock (Ctrl+L) and the session
    /// switcher (Ctrl+S). Mirror of [`Self::apply_peer_staged_event`]'s
    /// tui-local decode path — the vendored octos-core rev predates the
    /// `UiNotification` variant, so the transport decodes the method string into
    /// [`crate::model::PeerClosedParams`] directly.
    ///
    /// Identity is the EXACT key `apply_peer_staged_event` mints —
    /// `with_profile_topic(profile_id, "local", "tui", topic)` — so a session
    /// matches only when BOTH its profile AND topic agree (plain key equality
    /// encodes both). A same-topic peer in another profile, or a `peer-*` topic
    /// lookalike never opened as a peer (absent from the durable
    /// `opened_peer_sessions` identity set), is left untouched.
    ///
    /// Durable ⇒ REPLAYED on reconnect and deliverable twice — possibly BEFORE
    /// the peer's `session/opened` lands — so the IDENTITY teardown
    /// (`pending_peer_kickoffs`, `opened_peer_sessions`, `peer_session_meta`)
    /// runs UNCONDITIONALLY and idempotently. Dropping the stashed kickoff stops
    /// a late `session/opened` from re-FIRING it; a stamp in
    /// `recently_closed_peers` additionally makes that stale open a no-op so it
    /// cannot land as a generic focused row (Bug 2). The `sessions` row removal,
    /// the focus switch, AND the transient-state teardown are all gated on the
    /// row + identity being present — a lookalike / wrong-profile / never-opened
    /// key keeps its draft, stashed decisions, and modal.
    ///
    /// Focus: when the CLOSED peer was the FOCUSED session, refocus the master
    /// (first non-`peer-` session, else index 0) THROUGH the shared
    /// [`AppState::switch_selected_session`] bundle so the master's run-state,
    /// composer draft / staged queue, and any stashed pending decision all load.
    /// The switch runs WHILE the peer row is still present — keeping the Vec
    /// consistent so the bundle's outgoing-draft persist targets the peer, not a
    /// row that would shift under an earlier removal — and the row is removed
    /// immediately after. The peer's transient state (composer draft — which the
    /// read-only composer RETAINS on refused input, so it can be non-empty —
    /// plus stashed decisions) is then cleared, AFTER the switch's draft-persist
    /// has re-written it. A GLOBAL approval/question modal still pointing at the
    /// closed peer is torn down too (the switch only overwrites it when the
    /// master has its own).
    fn apply_peer_closed_event(
        &mut self,
        event: crate::model::PeerClosedParams,
    ) -> Option<AppUiCommand> {
        // The peer key is minted EXACTLY as `apply_peer_staged_event` does, so
        // profile + topic are both pinned by plain key equality below.
        let peer_key = octos_core::SessionKey::with_profile_topic(
            &event.profile_id,
            "local",
            "tui",
            &event.topic,
        );
        // Capture the durable peer identity BEFORE the teardown empties the set:
        // the row AND its transient foreground state (draft / stashed decisions /
        // global modal) are torn down only for a session that really WAS an
        // opened peer (guards a topic lookalike sharing the minted key).
        let was_opened_peer = self.state.opened_peer_sessions.contains(&peer_key);

        // Bug 2: stamp the retired key so a `session/opened` racing BEHIND this
        // close (its kickoff dropped just below) is swallowed by the guard in
        // `SessionOpened` rather than resurrected as a generic focused row.
        // Pruned on access so it stays bounded even when no stale open follows.
        self.state
            .recently_closed_peers
            .retain(|_, closed_at| closed_at.elapsed() < Self::RECENTLY_CLOSED_PEER_TTL);
        self.state
            .recently_closed_peers
            .insert(peer_key.clone(), std::time::Instant::now());

        // Bug 2: UNCONDITIONAL, idempotent teardown of the durable IDENTITY maps
        // — runs even when no `sessions` row exists yet (durable replay /
        // close-before-open), so the stashed kickoff is dropped and a later open
        // cannot re-fire it. All peer-keyed, so a lookalike (never in these maps)
        // is untouched regardless.
        self.state.pending_peer_kickoffs.remove(&peer_key);
        self.state.opened_peer_sessions.remove(&peer_key);
        self.state.peer_session_meta.remove(&peer_key);

        // Bug 1: the `sessions` row — and the transient foreground teardown at
        // the tail — apply ONLY to a session that is the exact minted key AND a
        // real opened peer. Absent ⇒ the identity teardown above was the whole
        // job (durable replay / close-before-open / a lookalike or wrong-profile
        // session whose draft / decisions / modal must NOT be touched).
        let idx = self
            .state
            .sessions
            .iter()
            .position(|session| session.id == peer_key)
            .filter(|_| was_opened_peer)?;

        let was_focused = idx == self.state.selected_session;
        if was_focused {
            // Refocus the master THROUGH the switch bundle WHILE the peer row is
            // still present (so the bundle's outgoing-draft persist targets the
            // peer — cleared at the tail — not a row an earlier removal would
            // shift under it). Master = first non-`peer-` session, else index 0.
            let master = self
                .state
                .sessions
                .iter()
                .position(|session| {
                    session.id != peer_key && !self.state.is_peer_session(&session.id)
                })
                .unwrap_or(0);
            self.state.switch_selected_session(master);
        }

        // Remove the row, then repair the selection for the shift: any row at or
        // before the current selection shifts it down by one. Bug 4: an empty
        // `sessions` (a sole-row removal that should never happen — the master
        // always exists) clamps to a safe 0 rather than dangling past the end.
        self.state.sessions.remove(idx);
        self.state.prune_background_completion_rows();
        if idx < self.state.selected_session {
            self.state.selected_session -= 1;
        }
        let max_index = self.state.sessions.len().saturating_sub(1);
        if self.state.selected_session > max_index {
            self.state.selected_session = max_index;
        }

        // Bug 3: tear down ALL per-session state AFTER the switch — the switch
        // bundle's `persist_composer_draft_for_selected_session` re-writes the
        // outgoing peer's draft, so purging after the switch guarantees zero
        // leaked drafts, usage, catalogs, autonomy, or turn maps.
        self.state.purge_session_state(&peer_key);
        self.state.bump_messages_revision();
        // A GLOBAL approval/question modal is the FOCUSED session's; after the
        // switch it is the master's (promoted from its stash) or — when the
        // master had none — still the closed peer's. Tear it down only in the
        // latter case (guarded by id), so a master-owned modal is preserved.
        if self
            .state
            .approval
            .as_ref()
            .is_some_and(|approval| approval.session_id == peer_key)
        {
            self.state.approval = None;
        }
        if self
            .state
            .user_question
            .as_ref()
            .is_some_and(|picker| picker.session_id == peer_key)
        {
            self.state.user_question = None;
        }

        None
    }

    /// A peer session's `session/opened` landed with `go: false` (#395): land
    /// the [`SessionView`] WITHOUT the focus-switch bundle (no
    /// `switch_selected_session`, no global workspace/pane mutation — the
    /// user stays where they are; the peer announces itself via the session
    /// strip's live/unread markers) and submit the kickoff turn TO THE PEER
    /// KEY. The direct `TurnStartParams` build mirrors
    /// [`Self::start_prompt_turn`] minus its active-session coupling: the
    /// optimistic prompt echo and the pre-token live marker are keyed to the
    /// peer session, and the GLOBAL run state is left alone.
    fn open_peer_session_in_background(
        &mut self,
        session_id: SessionKey,
        profile_id: Option<String>,
        kickoff: crate::model::PeerKickoff,
    ) -> Option<AppUiCommand> {
        if let Some(index) = self
            .state
            .sessions
            .iter()
            .position(|session| session.id == session_id)
        {
            self.state.sessions[index].profile_id = profile_id;
        } else {
            self.state.sessions.push(SessionView {
                id: session_id.clone(),
                // The topic (`peer-<slug>`) is a far better strip label than
                // the raw profiled key.
                title: session_id
                    .topic()
                    .map(str::to_owned)
                    .unwrap_or_else(|| session_id.0.clone()),
                profile_id,
                messages: Vec::new(),
                tasks: Vec::new(),
                live_reply: None,
            });
        }
        let prompt = Self::peer_kickoff_prompt(&kickoff.brief, &kickoff.brief_path);
        let turn_id = octos_ui_protocol::ui_protocol::TurnId::new();
        self.state.record_submitted_user_prompt(
            session_id.clone(),
            turn_id.clone(),
            prompt.clone(),
        );
        // Live marker for the strip (`session_turn_live`) — NOT the global
        // run_state, which belongs to the focused session.
        self.state
            .pre_token_turns
            .insert(session_id.clone(), std::time::Instant::now());
        let slug = self.peer_slug_for_key(&session_id);
        self.state.status = t!("status.peer_started", slug = slug).into_owned();
        Some(AppUiCommand::SubmitPrompt(TurnStartParams {
            origin: None,
            // Ordinary chat turn: context-scoped tools stay unadvertised.
            tool_context: None,
            session_id,
            turn_id,
            input: vec![InputItem::Text { text: prompt }],
            media: Vec::new(),
            topic: None,
            rewrite_for: None,
            reasoning_effort: None,
            live_video: false,
        }))
    }

    /// octos#1801 v2: byte cap for the composed `/gather` synthesis prompt.
    /// The server caps each result at 48 KiB, but 8 fleet peers of those would
    /// compose to ~384 KiB — far past a sane single-turn injection.
    const GATHER_PROMPT_MAX_BYTES: usize = 64 * 1024;

    /// Compose the `/gather` synthesis prompt from the blackboard rows: a
    /// header, then one section per peer — status-ish label, the brief's first
    /// 200 chars, and the latest result (or a still-running marker). When the
    /// full composition exceeds [`Self::GATHER_PROMPT_MAX_BYTES`], the
    /// per-peer RESULT bodies are truncated evenly (the scaffolding and brief
    /// heads are small by construction) and each cut section says so.
    fn compose_gather_prompt(result: &crate::model::PeerGatherResult) -> String {
        const BRIEF_HEAD_CHARS: usize = 200;
        const TRUNCATION_NOTE: &str = "\n[…result truncated to fit the gather prompt cap]";
        let build = |result_budget: Option<usize>| -> String {
            let mut out = String::from("Peer results gathered from the blackboard:\n");
            for peer in &result.peers {
                let status = if peer.result.is_some() {
                    "done"
                } else {
                    "no result yet"
                };
                let brief_head: String = peer.brief.chars().take(BRIEF_HEAD_CHARS).collect();
                out.push_str(&format!(
                    "\n## peer {slug} ({status})\nBrief: {brief_head}\n\n",
                    slug = peer.slug,
                ));
                match peer.result.as_deref() {
                    Some(body) => {
                        let cut = result_budget
                            .map(|budget| floor_char_boundary(body, budget))
                            .unwrap_or(body.len());
                        if cut < body.len() {
                            out.push_str(&body[..cut]);
                            out.push_str(TRUNCATION_NOTE);
                        } else {
                            out.push_str(body);
                        }
                        out.push('\n');
                    }
                    None => out.push_str("(still running — no result file yet)\n"),
                }
            }
            out
        };
        let full = build(None);
        if full.len() <= Self::GATHER_PROMPT_MAX_BYTES {
            return full;
        }
        // Over cap: split what the fixed scaffolding (header, section heads,
        // brief heads, truncation notes — measured by a zero-budget build)
        // leaves EVENLY across the peers that have results.
        let with_results = result
            .peers
            .iter()
            .filter(|peer| peer.result.is_some())
            .count()
            .max(1);
        let overhead = build(Some(0)).len();
        let per_result = Self::GATHER_PROMPT_MAX_BYTES.saturating_sub(overhead) / with_results;
        build(Some(per_result))
    }

    /// `/gather [all | <slug> …]` (octos#1801 v2): read the peer blackboard
    /// and synthesize the briefs + results into the CURRENT session as a
    /// prompt turn. Bare `/gather` (or `all`) gathers every staged peer;
    /// naming slugs filters server-side. The RPC is a READ — allowed in
    /// read-only mode (the follow-up SubmitPrompt is blocked there like any
    /// other prompt, with the standard warning).
    pub(crate) fn dispatch_gather_slash(&mut self, draft: &str) -> SlashDispatchOutcome {
        if !self.require_mutating_appui_method(crate::model::APPUI_METHOD_PEER_GATHER) {
            return SlashDispatchOutcome::Rejected;
        }
        let rest = draft.trim();
        let rest = rest.strip_prefix("/gather").unwrap_or(rest).trim();
        let slugs = if rest.is_empty() || rest.eq_ignore_ascii_case("all") {
            None
        } else {
            Some(
                rest.split_whitespace()
                    .map(str::to_owned)
                    .collect::<Vec<_>>(),
            )
        };
        // The ACTIVE session rides along so the server scopes the profile
        // (mirrors `peer/prepare`); profile_id stays None in the TUI flow.
        let session_id = self
            .state
            .active_session()
            .map(|session| session.id.clone());
        self.state.status = t!("status.gather_requesting").into_owned();
        SlashDispatchOutcome::accepted(Some(AppUiCommand::PeerGather(
            crate::model::PeerGatherParams {
                slugs,
                session_id,
                profile_id: None,
            },
        )))
    }

    /// `peer/gather` result (octos#1801 v2): compose the blackboard rows into
    /// the synthesis prompt and submit it into the CURRENT session through the
    /// staging-aware chokepoint — a live turn STAGES it (like any typed input
    /// mid-turn) instead of racing a second `turn/start`. No staged peers at
    /// all → a status line only, no turn.
    fn apply_peer_gathered_event(
        &mut self,
        event: crate::client_event::PeerGatheredClientEvent,
    ) -> Option<AppUiCommand> {
        if event.result.peers.is_empty() {
            self.state.status = t!("status.gather_no_peers").into_owned();
            return None;
        }
        let prompt = Self::compose_gather_prompt(&event.result);
        let queued_status =
            t!("status.gather_submitted", n = event.result.peers.len()).into_owned();
        self.queue_or_start_prompt_turn(prompt, queued_status)
    }

    pub(crate) fn dispatch_research_slash(&mut self, draft: &str) -> SlashDispatchOutcome {
        // Target the ACTIVE profile — the same value the /research menu resolves
        // (`active_profile_id`), NOT the last list's cached profile and NOT the
        // connection default. Reading the active profile (rather than the mutable
        // lane cache) means a background list response for another profile can't
        // retarget an `rm` the user already staged, and it can't delete a lane
        // from a different profile than the one on screen.
        let profile_id = self.active_profile_id();

        let rest = draft.trim().strip_prefix("/research").unwrap_or("").trim();
        let mut tokens = rest.split_whitespace();
        match tokens.next() {
            None => {
                self.open_menu(MenuId::from(crate::menu::registry::MENU_RESEARCH));
                SlashDispatchOutcome::accepted(Some(AppUiCommand::ProfileSubProvidersList(
                    SubProvidersListParams { profile_id },
                )))
            }
            Some("add") | Some("set") => {
                // Bare `/research add` (no args) opens the model-setting wizard
                // (the same flow as /model add-model) targeted at a research
                // lane, instead of the terse inline form. Set the PERSISTENT
                // lane intent (survives wizard edits) rather than the transient
                // provider_save_target, which the dirty-marking paths clear.
                if tokens.clone().next().is_none() {
                    // Codex PR384 review (F4): gate on lane UPSERT, not just the
                    // wizard. On a lane-list-only server the wizard couldn't save,
                    // so block here with the friendly capability message instead.
                    if !self.require_appui_method(
                        crate::model::APPUI_METHOD_PROFILE_SUB_PROVIDERS_UPSERT,
                    ) {
                        return SlashDispatchOutcome::Rejected;
                    }
                    self.state.onboarding.research_lane_intent = true;
                    self.open_menu(MenuId::from(crate::menu::registry::MENU_ONBOARD));
                    // Prefetch the lane list (when the server can list) so the
                    // Save-time key picker shows current cheap/strong occupancy
                    // instead of a cold cache.
                    let can_list = self
                        .state
                        .capabilities
                        .as_ref()
                        .is_some_and(|capabilities| {
                            capabilities.supports_method(
                                crate::model::APPUI_METHOD_PROFILE_SUB_PROVIDERS_LIST,
                            )
                        });
                    return SlashDispatchOutcome::accepted(can_list.then_some(
                        AppUiCommand::ProfileSubProvidersList(SubProvidersListParams {
                            profile_id,
                        }),
                    ));
                }
                // Require key + provider + MODEL (a dropped model used to save a
                // lane with no model), and reject trailing junk.
                let (key, provider, model) = (tokens.next(), tokens.next(), tokens.next());
                let base_url = tokens.next().map(str::to_string);
                let api_key_env = tokens.next().map(str::to_string);
                let (Some(key), Some(provider), Some(model)) = (key, provider, model) else {
                    self.state.status = t!("status.research_add_usage").into_owned();
                    return SlashDispatchOutcome::Rejected;
                };
                if tokens.next().is_some() {
                    self.state.status = t!("status.research_add_usage").into_owned();
                    return SlashDispatchOutcome::Rejected;
                }
                // Gate per verb (the menu gates Add on this method too) so a
                // capability-stripped server that advertises list-but-not-upsert
                // gets a friendly block instead of a rejected mutation round-trip.
                if !self
                    .require_appui_method(crate::model::APPUI_METHOD_PROFILE_SUB_PROVIDERS_UPSERT)
                {
                    return SlashDispatchOutcome::Rejected;
                }
                // Refuse to mutate when the active profile is unresolved: a
                // `profile_id: None` upsert would land on the server's DEFAULT
                // profile, not the one the user means. Wait for it to resolve.
                if profile_id.is_none() {
                    self.state.status = t!("status.research_profile_unresolved").into_owned();
                    return SlashDispatchOutcome::Rejected;
                }
                SlashDispatchOutcome::accepted(Some(AppUiCommand::ProfileSubProvidersUpsert(
                    SubProvidersUpsertParams {
                        profile_id,
                        sub_provider: SubProviderView {
                            key: key.to_string(),
                            provider: Some(provider.to_string()),
                            model: Some(model.to_string()),
                            base_url,
                            api_key_env,
                            ..Default::default()
                        },
                        api_key: None,
                    },
                )))
            }
            Some("rm") | Some("remove") | Some("delete") => {
                let Some(key) = tokens.next() else {
                    self.state.status = t!("status.research_rm_usage").into_owned();
                    return SlashDispatchOutcome::Rejected;
                };
                // Reject trailing junk so `/research rm cheap typo` doesn't
                // silently delete `cheap`.
                if tokens.next().is_some() {
                    self.state.status = t!("status.research_rm_usage").into_owned();
                    return SlashDispatchOutcome::Rejected;
                }
                if !self
                    .require_appui_method(crate::model::APPUI_METHOD_PROFILE_SUB_PROVIDERS_REMOVE)
                {
                    return SlashDispatchOutcome::Rejected;
                }
                // Refuse to delete against an unresolved profile: `None` would
                // resolve to the server default and could delete a same-named
                // lane (`cheap`/`strong`) from the wrong profile.
                if profile_id.is_none() {
                    self.state.status = t!("status.research_profile_unresolved").into_owned();
                    return SlashDispatchOutcome::Rejected;
                }
                SlashDispatchOutcome::accepted(Some(AppUiCommand::ProfileSubProvidersRemove(
                    SubProvidersRemoveParams {
                        profile_id,
                        key: key.to_string(),
                    },
                )))
            }
            Some(_) => {
                self.state.status = t!("status.research_usage").into_owned();
                SlashDispatchOutcome::Rejected
            }
        }
    }

    fn dispatch_task_command(&mut self, cmd: crate::autonomy::TaskCommand) -> Option<AppUiCommand> {
        use crate::autonomy::TaskCommand;
        let session_id = self.active_autonomy_session_id()?;
        let profile_id = self
            .state
            .active_session()
            .and_then(|session| session.profile_id.clone());
        match cmd {
            TaskCommand::ArtifactRead { task_id, selector } => {
                if !self.require_appui_feature(crate::model::APPUI_FEATURE_TASK_ARTIFACTS_V1) {
                    return None;
                }
                if !self.require_appui_method(crate::model::APPUI_METHOD_TASK_ARTIFACT_READ) {
                    return None;
                }
                let Ok(task_id) = task_id.parse::<TaskId>() else {
                    self.state.status = t!("status.invalid_task_id", id = task_id).into_owned();
                    return None;
                };
                let (artifact_id, path, label) = match selector {
                    crate::autonomy::TaskArtifactSelector::Id(id) => {
                        let label = id.clone();
                        (Some(id), None, label)
                    }
                    crate::autonomy::TaskArtifactSelector::Path(path) => {
                        let label = path.clone();
                        (None, Some(path), label)
                    }
                };
                self.state.status =
                    t!("status.reading_task_artifact", label = label, id = task_id).into_owned();
                Some(AppUiCommand::ReadTaskArtifact(TaskArtifactReadParams {
                    session_id,
                    task_id,
                    artifact_id,
                    path,
                    cursor: None,
                    limit_bytes: Some(TASK_ARTIFACT_READ_LIMIT_BYTES),
                    profile_id,
                    agent_id: None,
                }))
            }
        }
    }

    fn dispatch_thread_command(
        &mut self,
        cmd: crate::autonomy::ThreadCommand,
    ) -> Option<AppUiCommand> {
        use crate::autonomy::ThreadCommand;
        let session_id = self.active_autonomy_session_id()?;
        match cmd {
            ThreadCommand::Graph => {
                if !self.require_appui_feature(crate::model::APPUI_FEATURE_THREAD_GRAPH_V1) {
                    return None;
                }
                if !self.require_appui_method(crate::model::APPUI_METHOD_THREAD_GRAPH_GET) {
                    return None;
                }
                self.state.status = t!("status.reading_thread_graph").into_owned();
                Some(AppUiCommand::GetThreadGraph(ThreadGraphGetParams {
                    session_id,
                    at: None,
                }))
            }
        }
    }

    fn dispatch_turn_command(&mut self, cmd: crate::autonomy::TurnCommand) -> Option<AppUiCommand> {
        use crate::autonomy::TurnCommand;
        let session_id = self.active_autonomy_session_id()?;
        match cmd {
            TurnCommand::State(turn_id_raw) => {
                if !self.require_appui_feature(crate::model::APPUI_FEATURE_TURN_STATE_GET_V1) {
                    return None;
                }
                if !self.require_appui_method(crate::model::APPUI_METHOD_TURN_STATE_GET) {
                    return None;
                }
                let turn_id = match turn_id_raw {
                    Some(raw) => match serde_json::from_value::<TurnId>(Value::String(raw.clone()))
                    {
                        Ok(turn_id) => turn_id,
                        Err(_) => {
                            self.state.status = t!("status.invalid_turn_id", id = raw).into_owned();
                            return None;
                        }
                    },
                    None => match self.state.active_turn().map(|(_, turn_id)| turn_id.clone()) {
                        Some(turn_id) => turn_id,
                        None => {
                            self.state.status = t!("status.no_active_turn_inspect").into_owned();
                            return None;
                        }
                    },
                };
                self.state.status = t!(
                    "status.reading_turn_state",
                    id = short_id(&turn_id.0.to_string())
                )
                .into_owned();
                Some(AppUiCommand::GetTurnState(TurnStateGetParams {
                    session_id,
                    turn_id,
                }))
            }
        }
    }

    /// #334 (Phase 2): when a sub-agent detail view (peek) opens or switches,
    /// pull the child's FULL output via `agent/output/read` so the detail view
    /// renders the real `final_output`. A background child streams nothing, so
    /// without this the peek shows only the "no output" placeholder even though
    /// the server has the full body (fed from `BackgroundTask.final_output`).
    /// The result lands via `set_agent_output` and `active_agent_output_or_tail`
    /// then prefers it over the bounded `output_tail`. Returns `None` when the
    /// active view is not a sub-agent, the method is unavailable, or there is no
    /// autonomy session.
    pub(crate) fn agent_view_output_fetch_command(&mut self) -> Option<AppUiCommand> {
        let crate::model::ChatViewTarget::Agent(agent_id) = self.state.chat_view.clone() else {
            return None;
        };
        if !self.require_appui_method(crate::model::APPUI_METHOD_AGENT_OUTPUT_READ) {
            return None;
        }
        let session_id = self.active_autonomy_session_id()?;
        Some(AppUiCommand::ReadAgentOutput(
            crate::model::AgentOutputReadParams {
                session_id,
                agent_id,
                cursor: None,
            },
        ))
    }

    /// #335 (Phase 3): cancel the sub-agent currently shown in the detail view
    /// (peek) via `agent/interrupt`. Returns `None` when the active view is not
    /// a sub-agent, the agent is already terminal, the mutating method is
    /// unavailable, or there is no autonomy session — so a stray `x` never
    /// fires a spurious interrupt.
    pub(crate) fn interrupt_viewed_agent_command(&mut self) -> Option<AppUiCommand> {
        let crate::model::ChatViewTarget::Agent(agent_id) = self.state.chat_view.clone() else {
            return None;
        };
        // Only a running child can be interrupted.
        let is_terminal = self
            .state
            .active_agent_record(&agent_id)
            .map(|agent| crate::model::agent_status_is_terminal(&agent.status))
            .unwrap_or(true);
        if is_terminal {
            return None;
        }
        if !self.require_mutating_appui_method(crate::model::APPUI_METHOD_AGENT_INTERRUPT) {
            return None;
        }
        let session_id = self.active_autonomy_session_id()?;
        self.state.status = t!("status.interrupt_requested_for", id = agent_id).into_owned();
        Some(AppUiCommand::InterruptAgent(
            crate::model::AgentInterruptParams {
                session_id,
                agent_id,
            },
        ))
    }

    fn dispatch_agents_command(
        &mut self,
        cmd: crate::autonomy::AgentsCommand,
    ) -> Option<AppUiCommand> {
        use crate::autonomy::AgentsCommand;
        let session_id = self.active_autonomy_session_id()?;
        match cmd {
            AgentsCommand::Leader(agent_id) => {
                if !self.require_mutating_appui_method(crate::workspace_team::LEADER) {
                    return None;
                }
                let Some(team) = self.state.workspace_teams.get(&session_id) else {
                    self.state.status = t!("workspace_team.list_first").into_owned();
                    return None;
                };
                Some(AppUiCommand::WorkspaceTeam(
                    crate::workspace_team::Command::Leader {
                        session_id,
                        agent_id,
                        expected_revision: team.revision,
                    },
                ))
            }
            AgentsCommand::Message { agent_id, text } => {
                if !self.require_mutating_appui_method(crate::workspace_team::MESSAGE) {
                    return None;
                }
                Some(AppUiCommand::WorkspaceTeam(
                    crate::workspace_team::Command::Message {
                        session_id,
                        agent_id: Some(agent_id),
                        message: text,
                        broadcast: false,
                        occurrence_id: crate::workspace_team::occurrence(),
                    },
                ))
            }
            AgentsCommand::Broadcast(text) => {
                if !self.require_mutating_appui_method(crate::workspace_team::MESSAGE) {
                    return None;
                }
                Some(AppUiCommand::WorkspaceTeam(
                    crate::workspace_team::Command::Message {
                        session_id,
                        agent_id: None,
                        message: text,
                        broadcast: true,
                        occurrence_id: crate::workspace_team::occurrence(),
                    },
                ))
            }
            AgentsCommand::List => {
                if self
                    .state
                    .capabilities
                    .as_ref()
                    .is_some_and(|caps| caps.supports_method(crate::workspace_team::LIST))
                {
                    return Some(AppUiCommand::WorkspaceTeam(
                        crate::workspace_team::Command::List { session_id },
                    ));
                }
                if !self.require_appui_method(crate::model::APPUI_METHOD_AGENT_LIST) {
                    return None;
                }
                self.state.status = t!("status.refreshing_agent_list").into_owned();
                Some(AppUiCommand::ListAgents(crate::model::AgentListParams {
                    session_id,
                    parent_agent_id: None,
                }))
            }
            AgentsCommand::Status(maybe_id) => match maybe_id {
                Some(agent_id) => {
                    if !self.require_appui_method(crate::model::APPUI_METHOD_AGENT_STATUS_READ) {
                        return None;
                    }
                    self.state.status =
                        t!("status.reading_agent_status", id = agent_id).into_owned();
                    Some(AppUiCommand::ReadAgentStatus(
                        crate::model::AgentStatusReadParams {
                            session_id,
                            agent_id,
                        },
                    ))
                }
                None => {
                    if !self.require_appui_method(crate::model::APPUI_METHOD_AGENT_LIST) {
                        return None;
                    }
                    self.state.status = t!("status.refreshing_agent_list").into_owned();
                    Some(AppUiCommand::ListAgents(crate::model::AgentListParams {
                        session_id,
                        parent_agent_id: None,
                    }))
                }
            },
            AgentsCommand::Output(agent_id) => {
                if !self.require_appui_method(crate::model::APPUI_METHOD_AGENT_OUTPUT_READ) {
                    return None;
                }
                self.state.status = t!("status.reading_agent_output", id = agent_id).into_owned();
                Some(AppUiCommand::ReadAgentOutput(
                    crate::model::AgentOutputReadParams {
                        session_id,
                        agent_id,
                        cursor: None,
                    },
                ))
            }
            AgentsCommand::Artifacts(agent_id) => {
                if !self.require_appui_method(crate::model::APPUI_METHOD_AGENT_ARTIFACT_LIST) {
                    return None;
                }
                self.state.status =
                    t!("status.listing_agent_artifacts", id = agent_id).into_owned();
                Some(AppUiCommand::ListAgentArtifacts(
                    crate::model::AgentArtifactListParams {
                        session_id,
                        agent_id,
                    },
                ))
            }
            AgentsCommand::ArtifactRead { agent_id, selector } => {
                if !self.require_appui_method(crate::model::APPUI_METHOD_AGENT_ARTIFACT_READ) {
                    return None;
                }
                let (artifact_id, path, label) = match selector {
                    crate::autonomy::AgentArtifactSelector::Id(id) => {
                        let label = id.clone();
                        (Some(id), None, label)
                    }
                    crate::autonomy::AgentArtifactSelector::Path(path) => {
                        let label = path.clone();
                        (None, Some(path), label)
                    }
                };
                self.state.status = t!(
                    "status.reading_agent_artifact",
                    label = label,
                    id = agent_id
                )
                .into_owned();
                Some(AppUiCommand::ReadAgentArtifact(
                    crate::model::AgentArtifactReadParams {
                        session_id,
                        agent_id,
                        artifact_id,
                        path,
                    },
                ))
            }
            AgentsCommand::Interrupt(agent_id) => {
                if !self.require_mutating_appui_method(crate::model::APPUI_METHOD_AGENT_INTERRUPT) {
                    return None;
                }
                self.state.status =
                    t!("status.interrupt_requested_for", id = agent_id).into_owned();
                Some(AppUiCommand::InterruptAgent(
                    crate::model::AgentInterruptParams {
                        session_id,
                        agent_id,
                    },
                ))
            }
            AgentsCommand::Close(agent_id) => {
                if !self.require_mutating_appui_method(crate::model::APPUI_METHOD_AGENT_CLOSE) {
                    return None;
                }
                self.state.status = t!("status.close_requested_for", id = agent_id).into_owned();
                Some(AppUiCommand::CloseAgent(crate::model::AgentCloseParams {
                    session_id,
                    agent_id,
                }))
            }
            AgentsCommand::Spawn { count, prompt } => {
                if self.state.active_turn().is_some() {
                    self.state.status = t!("status.cannot_spawn_active_turn").into_owned();
                    return None;
                }
                if !self.require_mutating_appui_method(crate::model::APPUI_METHOD_AGENT_LIST) {
                    return None;
                }
                // The server's cap is per PARENT and counts live children:
                // check it here so a batch never poisons the parent.
                let live = self
                    .state
                    .session_autonomy_for(&session_id)
                    .map(|autonomy| {
                        autonomy
                            .agents
                            .iter()
                            .filter(|agent| !crate::model::agent_status_is_terminal(&agent.status))
                            .count()
                    })
                    .unwrap_or(0);
                let max = crate::autonomy::max_children_per_parent() as usize;
                if live.saturating_add(count as usize) > max {
                    self.state.status = t!(
                        "status.spawn_cap_exceeded",
                        live = live,
                        requested = count,
                        max = max
                    )
                    .into_owned();
                    return None;
                }
                let text =
                    t!("status.spawn_agents_turn", count = count, prompt = prompt).into_owned();
                let status =
                    t!("status.spawning_agents", count = count, prompt = prompt).into_owned();
                self.start_prompt_turn(text, status)
            }
        }
    }

    fn dispatch_goal_command(&mut self, cmd: crate::autonomy::GoalCommand) -> Option<AppUiCommand> {
        use crate::autonomy::GoalCommand;
        let session_id = self.active_autonomy_session_id()?;
        let profile_id = self.active_session_profile_id();
        match cmd {
            GoalCommand::Show => {
                if !self.require_appui_method(crate::model::APPUI_METHOD_SESSION_GOAL_GET) {
                    return None;
                }
                self.state.status = t!("status.refreshing_goal").into_owned();
                Some(AppUiCommand::GetSessionGoal(
                    crate::model::SessionGoalGetParams {
                        session_id,
                        profile_id,
                    },
                ))
            }
            GoalCommand::Set {
                objective,
                token_budget,
            } => {
                let objective = objective.trim().to_string();
                if objective.is_empty() {
                    self.state.status = t!("status.goal_objective_empty").into_owned();
                    return None;
                }
                if !self.require_mutating_appui_method(crate::model::APPUI_METHOD_SESSION_GOAL_SET)
                {
                    return None;
                }
                self.state.status = t!("status.setting_goal", objective = objective).into_owned();
                Some(AppUiCommand::SetSessionGoal(
                    crate::model::SessionGoalSetParams {
                        session_id,
                        profile_id,
                        objective,
                        // status=active makes this both create a fresh
                        // goal and re-activate a budget_limited one, so
                        // `/goal <obj> --budget N` resumes a capped goal.
                        status: Some("active".into()),
                        token_budget,
                        transition_actor: Some("user".into()),
                        action: crate::model::SessionGoalSetAction::Set,
                    },
                ))
            }
            GoalCommand::Pause => self.start_goal_transition(
                session_id,
                profile_id,
                "paused",
                crate::model::SessionGoalSetAction::Pause,
                "pause",
            ),
            GoalCommand::Resume => self.start_goal_transition(
                session_id,
                profile_id,
                "active",
                crate::model::SessionGoalSetAction::Resume,
                "resume",
            ),
            GoalCommand::Stop => self.start_goal_transition(
                session_id,
                profile_id,
                "complete",
                crate::model::SessionGoalSetAction::Stop,
                "stop",
            ),
            GoalCommand::Clear => {
                if !self
                    .require_mutating_appui_method(crate::model::APPUI_METHOD_SESSION_GOAL_CLEAR)
                {
                    return None;
                }
                self.state.status = t!("status.clearing_goal").into_owned();
                Some(AppUiCommand::ClearSessionGoal(
                    crate::model::SessionGoalClearParams {
                        session_id,
                        profile_id,
                    },
                ))
            }
        }
    }

    fn dispatch_loop_command(&mut self, cmd: crate::autonomy::LoopCommand) -> Option<AppUiCommand> {
        use crate::autonomy::{LoopCadence, LoopCommand};

        // `/loop list` 是全局查询，不需要绑定到当前 session。
        // 如果没有活跃 session，session_id 为 None，服务端会返回所有 loop。
        if matches!(cmd, LoopCommand::List) {
            if !self.require_appui_method(crate::model::APPUI_METHOD_LOOP_LIST) {
                return None;
            }
            self.state.status = t!("status.listing_loops").into_owned();
            let session_id = self.active_session().map(|session| session.id.clone());
            // Only a USER-dispatched list may pop the loops menu when its
            // matching result lands in the same active session — hydration
            // fires the same RPC silently, including for other sessions.
            self.state.pending_loop_list_menu = session_id.clone();
            // Without a session there is no session profile to read, and the
            // server would fall back to the `main` profile — filtering out
            // every loop under the user's actual profile. Fall back to the
            // launch profile instead (spec task-loop-list-global-decode).
            let profile_id = self
                .active_session_profile_id()
                .or_else(|| self.state.onboarding.launch_profile_id.clone());
            return Some(AppUiCommand::ListLoops(crate::model::LoopListParams {
                session_id,
                profile_id,
            }));
        }

        // 其他 loop 命令（create/delete/pause/resume/fire-now）需要活跃 session。
        let session_id = self.active_autonomy_session_id()?;
        let profile_id = self.active_session_profile_id();
        match cmd {
            LoopCommand::List => {
                // 已在上方处理，此处不会到达
                None
            }
            LoopCommand::Create { prompt, cadence } => {
                if !self.require_mutating_appui_method(crate::model::APPUI_METHOD_LOOP_CREATE) {
                    return None;
                }
                let (mode, interval_seconds) = match cadence {
                    LoopCadence::SelfPaced => (crate::model::LoopMode::SelfPaced, None),
                    LoopCadence::Every(duration) => {
                        let secs = duration.as_secs();
                        if secs == 0 {
                            self.state.status = t!("status.loop_interval_min").into_owned();
                            return None;
                        }
                        (crate::model::LoopMode::FixedInterval, Some(secs))
                    }
                    LoopCadence::Maintenance => (crate::model::LoopMode::Maintenance, None),
                };
                self.state.status = t!("status.creating_loop").into_owned();
                Some(AppUiCommand::CreateLoop(crate::model::LoopCreateParams {
                    session_id,
                    profile_id,
                    prompt,
                    mode,
                    interval_seconds,
                }))
            }
            LoopCommand::Delete(loop_id) => {
                if !self.require_mutating_appui_method(crate::model::APPUI_METHOD_LOOP_DELETE) {
                    return None;
                }
                self.state.status = t!("status.deleting_loop", id = loop_id).into_owned();
                Some(AppUiCommand::DeleteLoop(crate::model::LoopIdParams {
                    session_id,
                    loop_id,
                }))
            }
            LoopCommand::Pause(loop_id) => {
                if !self.require_mutating_appui_method(crate::model::APPUI_METHOD_LOOP_PAUSE) {
                    return None;
                }
                self.state.status = t!("status.pausing_loop", id = loop_id).into_owned();
                Some(AppUiCommand::PauseLoop(crate::model::LoopIdParams {
                    session_id,
                    loop_id,
                }))
            }
            LoopCommand::Resume(loop_id) => {
                if !self.require_mutating_appui_method(crate::model::APPUI_METHOD_LOOP_RESUME) {
                    return None;
                }
                self.state.status = t!("status.resuming_loop", id = loop_id).into_owned();
                Some(AppUiCommand::ResumeLoop(crate::model::LoopIdParams {
                    session_id,
                    loop_id,
                }))
            }
            LoopCommand::FireNow(loop_id) => {
                if !self.require_mutating_appui_method(crate::model::APPUI_METHOD_LOOP_FIRE_NOW) {
                    return None;
                }
                self.state.status = t!("status.firing_loop", id = loop_id).into_owned();
                Some(AppUiCommand::FireLoopNow(crate::model::LoopIdParams {
                    session_id,
                    loop_id,
                }))
            }
        }
    }

    /// Returns the session id every autonomy command targets — the
    /// currently selected session. None when no session is open; the
    /// caller updates `status` and bails.
    fn active_autonomy_session_id(&mut self) -> Option<SessionKey> {
        match self.active_session() {
            Some(session) => Some(session.id.clone()),
            None => {
                self.state.status = t!("status.no_session_runtime").into_owned();
                self.state.focus = FocusPane::Composer;
                None
            }
        }
    }

    fn active_session_profile_id(&self) -> Option<String> {
        self.active_session()
            .and_then(|session| session.profile_id.clone())
    }

    /// Profile to stamp on a freshly created [`SessionView`] for `session_id`
    /// when no server-supplied `active_profile_id` is available (the resume /
    /// hydrate paths). A profiled key (`{profile}:{channel}:{chat}`) carries
    /// its own immutable profile dimension — that IS the session's profile,
    /// regardless of which session is currently active; only profile-less
    /// keys fall back to the active session's profile.
    fn profile_stamp_for_session_key(&self, session_id: &SessionKey) -> Option<String> {
        session_id
            .profile_id()
            .map(str::to_owned)
            .or_else(|| self.active_session_profile_id())
    }

    /// Returns the cached goal record IFF the goal is in a state the
    /// TUI is allowed to transition. Per UPCR-2026-021 the model owns
    /// the `complete` transition — the TUI must not reactivate a
    /// completed goal via pause/resume. Returns `Err(status)` when a
    /// goal is cached but not in a TUI-transitionable state, so the
    /// caller can surface a precise message.
    fn cached_goal_for_transition(
        &self,
        session_id: &SessionKey,
    ) -> Result<octos_ui_protocol::ui_protocol::UiGoalRecord, Option<String>> {
        let goal = self
            .state
            .session_autonomy_for(session_id)
            .and_then(|entry| entry.goal.as_ref())
            .ok_or(None)?
            .clone();
        match goal.status.as_str() {
            // `blocked` (#1693 circuit breaker) is user-recoverable:
            // resume forgives the failure streak, stop completes it.
            "active" | "paused" | "budget_limited" | "blocked" => Ok(goal),
            other => Err(Some(other.to_string())),
        }
    }

    /// Shared `/goal pause` / `/goal resume` entry. To avoid sending a
    /// stale cached objective on transition (the cached mirror can drift
    /// between explicit refreshes), this stages the desired status in
    /// `pending_goal_transition` and emits a `session/goal/get`. When
    /// the `GoalGet` response arrives, [`Self::apply_autonomy_result`]
    /// emits the follow-up `session/goal/set` with the freshly-fetched
    /// objective + staged status. The model-owned `complete` guard is
    /// still enforced up front using the cached mirror so the TUI fails
    /// fast on a clearly invalid transition without a round-trip.
    fn start_goal_transition(
        &mut self,
        session_id: SessionKey,
        profile_id: Option<String>,
        status: &'static str,
        action: crate::model::SessionGoalSetAction,
        verb: &str,
    ) -> Option<AppUiCommand> {
        if !self.require_mutating_appui_method(crate::model::APPUI_METHOD_SESSION_GOAL_SET) {
            return None;
        }
        match self.cached_goal_for_transition(&session_id) {
            Ok(_) => {}
            Err(None) => {
                self.state.status =
                    t!("status.cannot_verb_no_goal_cached", verb = verb).into_owned();
                return None;
            }
            Err(Some(state)) => {
                self.state.status =
                    t!("status.cannot_verb_goal_state", verb = verb, state = state).into_owned();
                return None;
            }
        }
        // `session/goal/get` is the precondition for the follow-up set.
        // If the server advertised set but not get, the TUI cannot do
        // the refresh dance — fall back to "no transition" and let the
        // user re-issue `/goal <objective>` explicitly.
        if !self.require_appui_method(crate::model::APPUI_METHOD_SESSION_GOAL_GET) {
            self.state.status = t!("status.cannot_verb_no_goal_get", verb = verb).into_owned();
            return None;
        }
        self.state.pending_goal_transition = Some(crate::model::PendingGoalTransition {
            session_id: session_id.clone(),
            profile_id: profile_id.clone(),
            status,
            action,
        });
        self.state.status = t!("status.refreshing_goal_before", verb = verb).into_owned();
        Some(AppUiCommand::GetSessionGoal(
            crate::model::SessionGoalGetParams {
                session_id,
                profile_id,
            },
        ))
    }

    fn dispatch_command_entry(
        &mut self,
        entry: &CommandEntry,
        inline_args: Option<&str>,
    ) -> SlashDispatchOutcome {
        match entry {
            CommandEntry::OpenMenu(id) => {
                // Pure-client: always runs. Returns no backend command.
                self.open_menu(id.clone());
                SlashDispatchOutcome::accepted(None)
            }
            CommandEntry::LocalAction(action) => {
                self.dispatch_local_action(action.clone(), inline_args)
            }
            CommandEntry::AppUiAction(crate::menu::types::AppUiActionKind::ReviewStart) => {
                // ReviewStart rejects (returns None) when there is an active
                // turn or the mutating method is gated/readonly-blocked.
                match self.review_start_command(inline_args.unwrap_or_default()) {
                    Some(command) => SlashDispatchOutcome::accepted(Some(command)),
                    None => SlashDispatchOutcome::Rejected,
                }
            }
            CommandEntry::AppUiAction(action) => {
                // Unwired AppUI action: status-only, nothing ran. Reject.
                self.state.status =
                    t!("status.appui_not_wired", method = action.method()).into_owned();
                SlashDispatchOutcome::Rejected
            }
            CommandEntry::PromptTemplate(template) => {
                // Submits a turn. Rejected only when there is no active
                // session (nothing ran — fail-closed); a mid-turn STAGE is an
                // accepted client-side run (no backend command yet, the
                // staged drain submits it when the live turn settles).
                if self.active_session().is_none() {
                    SlashDispatchOutcome::Rejected
                } else {
                    SlashDispatchOutcome::accepted(self.queue_or_start_prompt_turn(
                        (*template).to_string(),
                        t!("status.queued_prompt_template").into_owned(),
                    ))
                }
            }
        }
    }

    fn dispatch_local_action(
        &mut self,
        action: LocalAction,
        inline_args: Option<&str>,
    ) -> SlashDispatchOutcome {
        // `/stop` is the one local action that can REJECT: with no active turn
        // `interrupt_command()` returns `None` and nothing is sent to the
        // backend, so it must not be recorded (fail-closed). Handle it first so
        // every other arm below is unconditionally Accepted (the dispatcher ran
        // it — a no-op success like `/copy` with nothing to copy or
        // `/saveconfig` with no change still counts as accepted).
        if let LocalAction::StopActiveTurn = action {
            let had_active_turn = self.state.active_turn().is_some();
            let command = self.interrupt_command();
            if !had_active_turn {
                self.push_local_activity(
                    ActivityKind::Warning,
                    t!("status.local_stop").into_owned(),
                    t!("status.no_active_turn").into_owned(),
                    Some(t!("status.nothing_sent_to_backend").into_owned()),
                );
            }
            return match command {
                Some(command) => SlashDispatchOutcome::accepted(Some(command)),
                None => SlashDispatchOutcome::Rejected,
            };
        }

        let command = match action {
            LocalAction::ShowProcessStatus => {
                self.show_local_process_status();
                None
            }
            LocalAction::ActivityNavigator => {
                self.close_all_menus();
                self.state.activity_navigator.open();
                self.state.status = t!("status.activity_navigator_opened").into_owned();
                None
            }
            LocalAction::StopActiveTurn => {
                // Handled above with an early return; unreachable here.
                None
            }
            LocalAction::Exit => {
                self.state.exit_requested = true;
                None
            }
            LocalAction::ShowHelp => {
                self.open_menu(MenuId::from(crate::menu::registry::MENU_HELP));
                None
            }
            LocalAction::OpenExternalEditor => {
                self.close_all_menus();
                self.state.pending_external_editor = true;
                self.state.status = "Opening composer in external editor…".into();
                None
            }
            LocalAction::CopyLastCodeBlock => {
                self.close_all_menus();
                self.copy_last_code_block();
                None
            }
            LocalAction::OpenTranscriptSearch => {
                self.close_all_menus();
                self.open_transcript_search();
                None
            }
            LocalAction::OpenHistorySearch => {
                self.close_all_menus();
                self.open_history_search();
                None
            }
            LocalAction::SwitchChatView(target) => {
                // `/agents` picker row (#323): jump the main pane to a
                // sub-agent's live view, or back to the session transcript.
                self.state.set_chat_view(match target {
                    Some(agent_id) => crate::model::ChatViewTarget::Agent(agent_id),
                    None => crate::model::ChatViewTarget::Main,
                });
                // #334 (Phase 2): fetch the child's full output on open so the
                // detail view renders its `final_output`, not just the tail.
                self.agent_view_output_fetch_command()
            }
            LocalAction::ToggleAgentDock => {
                self.state.agent_dock_collapsed = !self.state.agent_dock_collapsed;
                None
            }
            LocalAction::SetTheme(theme) => {
                match crate::cli::ThemeName::from_id(&theme) {
                    Some(name) => {
                        self.state.theme = name;
                        // Repaint the open menu so the `*` current marker moves
                        // to the just-selected theme; the palette itself updates
                        // on the next frame (event loop reads `state.theme`).
                        self.refresh_active_menu_if_open();
                        self.state.status = t!("status.theme_set", theme = theme).into_owned();
                    }
                    None => {
                        self.state.status = t!("status.theme_unknown", theme = theme).into_owned();
                    }
                }
                None
            }
            // Honesty over a false success: nothing applies these layouts —
            // the menu checkboxes are build-time constants and no Space/
            // reorder handling exists — so mirror SaveKeymap's explicit
            // not-wired wording instead of claiming "layout selected".
            LocalAction::SaveStatusLine(_) => {
                self.state.status = t!("status.statusline_save_not_wired").into_owned();
                None
            }
            LocalAction::SaveTerminalTitle(_) => {
                self.state.status = t!("status.terminal_title_save_not_wired").into_owned();
                None
            }
            LocalAction::SaveKeymap => {
                self.state.status = t!("status.keymap_save_not_wired").into_owned();
                None
            }
            LocalAction::RefreshMenu(id) => {
                self.open_menu(id);
                None
            }
            LocalAction::EditComposer(draft) => {
                self.state.set_composer_text(draft);
                self.state.focus = FocusPane::Composer;
                self.state.status = t!("status.edit_field_prompt").into_owned();
                None
            }
            LocalAction::InsertComposerText(text) => {
                // `@` file picker row (#363): insert at the CURSOR (the draft
                // around it survives), then let the accept path's default
                // close-all dismiss the picker.
                self.state.insert_composer_text(&text);
                self.state.focus = FocusPane::Composer;
                self.state.status =
                    t!("status.inserted_at_cursor", text = text.trim_end()).into_owned();
                None
            }
            LocalAction::OpenLoopActions(loop_id) => {
                self.state.loop_actions_target = Some(loop_id);
                self.open_menu(MenuId::from(crate::menu::registry::MENU_LOOP_ACTIONS));
                None
            }
            LocalAction::QuickLoopToggle(loop_id) => {
                // Status is read at KEYPRESS time from the mirror: active
                // pauses, paused resumes, anything else no-ops. The menu is
                // deliberately left open — the mutation result refreshes the
                // mirror and the row flips in place.
                let status = self
                    .state
                    .active_session_loops()
                    .iter()
                    .find(|record| record.loop_id == loop_id)
                    .map(|record| record.status.clone());
                match status.as_deref() {
                    Some("active") => {
                        self.dispatch_loop_command(crate::autonomy::LoopCommand::Pause(loop_id))
                    }
                    Some("paused") => {
                        self.dispatch_loop_command(crate::autonomy::LoopCommand::Resume(loop_id))
                    }
                    _ => None,
                }
            }
            LocalAction::RequestDeleteLoop(request) => {
                if self.require_mutating_appui_method(crate::model::APPUI_METHOD_LOOP_DELETE) {
                    self.state.pending_loop_delete = Some(request);
                    self.open_menu(MenuId::from(
                        crate::menu::registry::MENU_LOOP_DELETE_CONFIRM,
                    ));
                }
                None
            }
            LocalAction::ConfirmDeleteLoop(request) => {
                if !self.require_mutating_appui_method(crate::model::APPUI_METHOD_LOOP_DELETE) {
                    None
                } else {
                    self.state.pending_loop_delete = None;
                    self.state.status =
                        t!("status.deleting_loop", id = request.loop_id).into_owned();
                    Some(AppUiCommand::DeleteLoop(request))
                }
            }
            LocalAction::RunSlashCommand(draft) => {
                // Codex Enter semantics: run the highlighted command NOW.
                // Close the popup first so a command that opens its own menu
                // (its "command page") lands on a clean stack, then execute
                // the draft through the same path a composer submit takes.
                self.close_menu();
                self.state.set_composer_text(draft);
                self.state.focus = FocusPane::Composer;
                self.compose_command()
            }
            LocalAction::Onboarding(action) => self.dispatch_onboarding_action(action, inline_args),
            LocalAction::Skills => self.dispatch_skills_inline(inline_args.unwrap_or_default()),
            LocalAction::McpConfig => self.dispatch_mcp_inline(inline_args.unwrap_or_default()),
            LocalAction::ToolConfig => self.dispatch_tools_inline(inline_args.unwrap_or_default()),
            LocalAction::SetLanguage => self.dispatch_set_language(inline_args.unwrap_or_default()),
            LocalAction::SetLanguageCode(lang) => self.dispatch_set_language_code(lang),
            LocalAction::SetThinking => self.dispatch_set_thinking(inline_args.unwrap_or_default()),
            LocalAction::Btw => self.dispatch_btw(inline_args.unwrap_or_default()),
            LocalAction::OpenProfilesSurface => {
                let cmd = self.refresh_profiles();
                self.open_menu(MenuId::from(crate::menu::registry::MENU_PROFILE_PICKER));
                cmd
            }
            LocalAction::CreateNewProfile => {
                self.reset_onboarding_for_new_profile();
                self.open_menu(MenuId::from(crate::menu::registry::MENU_ONBOARD));
                None
            }
            LocalAction::SelectProfileForActions(id) => {
                self.state.onboarding.selected_profile = Some(id);
                self.open_menu(MenuId::from(crate::menu::registry::MENU_PROFILE_ACTIONS));
                None
            }
            LocalAction::SetProfileDefault(id) => self.dispatch_set_profile_default(&id),
            LocalAction::SwitchToProfile(id) => self.dispatch_switch_to_profile(&id),
            LocalAction::RequestDeleteProfile(id) => {
                self.state.onboarding.selected_profile = Some(id);
                self.open_menu(MenuId::from(
                    crate::menu::registry::MENU_PROFILE_DELETE_CONFIRM,
                ));
                None
            }
            LocalAction::ConfirmDeleteProfile(id) => self.dispatch_delete_profile(&id),
            LocalAction::RequestRemoveModel(request) => {
                self.state.onboarding.pending_model_removal = Some(*request);
                self.open_menu(MenuId::from(
                    crate::menu::registry::MENU_MODEL_REMOVE_CONFIRM,
                ));
                None
            }
            LocalAction::RequestRemoveResearchLane(request) => {
                self.state.onboarding.pending_research_lane_removal = Some(*request);
                self.open_menu(MenuId::from(
                    crate::menu::registry::MENU_RESEARCH_REMOVE_CONFIRM,
                ));
                None
            }
            LocalAction::SaveResearchLaneAs(key) => self.dispatch_save_research_lane_as(&key),
            LocalAction::RequestRestoreSnapshot(request) => {
                self.state.onboarding.pending_snapshot_restore = Some(*request);
                self.open_menu(MenuId::from(crate::menu::registry::MENU_UNDO_CONFIRM));
                None
            }
            LocalAction::SetScrollMode => {
                self.dispatch_set_scrollmode(inline_args.unwrap_or_default());
                // Executing from the slash popup must close it: the toggle's
                // only visible feedback is the status row, and a popup that
                // stays open reads as "Enter did nothing".
                self.close_all_menus();
                None
            }
            LocalAction::SaveConfig => {
                self.dispatch_save_config();
                self.close_all_menus();
                None
            }
            LocalAction::ToggleVimMode => {
                self.dispatch_toggle_vim_mode();
                self.close_all_menus();
                None
            }
            LocalAction::SetSteerMidTurn => {
                self.dispatch_set_steer_mid_turn(inline_args.unwrap_or_default());
                self.close_all_menus();
                None
            }
            LocalAction::SetThinkingLevel(level) => self.dispatch_set_thinking_level(level),
            LocalAction::ToggleReasoningDisplay => self.dispatch_toggle_reasoning_display(),
            LocalAction::CopyLastReply => {
                self.copy_last_reply();
                None
            }
            LocalAction::OpenResumePicker => {
                let arg = inline_args.unwrap_or_default().trim();
                if arg.is_empty() {
                    // Open the picker (it renders `Loading` until data lands)
                    // and fetch the session list; the `SessionList` result
                    // refreshes the open menu into `Ready` rows.
                    self.open_menu(MenuId::from(crate::menu::registry::MENU_RESUME));
                    // `cwd: None` here; the transport stamps the launch
                    // workspace cwd onto the request (see
                    // `ProtocolAppUiBackend::fill_session_list_cwd`) so a
                    // server with per-project session storage scopes the
                    // listing to this project.
                    Some(AppUiCommand::ListSessions(SessionListParams {
                        profile_id: None,
                        cwd: None,
                        cursor: None,
                        limit: None,
                        workspace_id: None,
                        work_mode: None,
                    }))
                } else if !self.state.resume_list_loaded {
                    // `/resume <query>` before the list ever loaded: the local
                    // resolve below would ALWAYS fail (`resume_sessions` is only
                    // populated by a fetch). Fetch-then-filter instead: open the
                    // picker with the query pre-seeded as its search filter and
                    // request the list — when the `SessionList` result lands it
                    // refreshes the open menu already narrowed to the query.
                    self.open_menu(MenuId::from(crate::menu::registry::MENU_RESUME));
                    if let Some(frame) = self.state.menu_stack.active_mut() {
                        frame.search_query = arg.to_owned();
                    }
                    self.refresh_active_menu();
                    // `cwd: None` here; the transport stamps the launch
                    // workspace cwd onto the request (see
                    // `ProtocolAppUiBackend::fill_session_list_cwd`) so a
                    // server with per-project session storage scopes the
                    // listing to this project.
                    Some(AppUiCommand::ListSessions(SessionListParams {
                        profile_id: None,
                        cwd: None,
                        cursor: None,
                        limit: None,
                        workspace_id: None,
                        work_mode: None,
                    }))
                } else {
                    // `/resume <query>` shortcut: resolve to a session id
                    // (exact / prefix / substring) and switch directly, reusing
                    // the same guard + hydrate path as a picker pick.
                    match self.resolve_resume_session(arg) {
                        ResumeResolution::Resolved(id) => self.resume_session_command(id),
                        ResumeResolution::Ambiguous(ids) => {
                            self.state.status = t!(
                                "status.resume_ambiguous",
                                query = arg,
                                count = ids.len(),
                                ids = ids.join(", ")
                            )
                            .into_owned();
                            None
                        }
                        ResumeResolution::NoMatch => {
                            self.state.status =
                                t!("status.resume_no_match", query = arg).into_owned();
                            None
                        }
                    }
                }
            }
            LocalAction::ResumeSession(id) => self.resume_session_command(id),
            LocalAction::OpenRewindPicker => {
                let arg = inline_args.unwrap_or_default().trim();
                // Guard: rewinding mid-turn would drop turns out from under a
                // streaming reply (same guard as `/resume`). Refuse with a
                // status line and open no menu — covers both the picker and the
                // `/rewind <n>` inline shortcut.
                if self.state.active_turn().is_some() {
                    self.state.status = t!("status.rewind_active_turn").into_owned();
                    None
                } else if arg.is_empty() {
                    // No fetch needed: the user turns are already in the local
                    // transcript. Snapshot them (newest-first) and open the
                    // picker, which renders `Ready` immediately (or
                    // `Unavailable` when there are none).
                    self.state.rewind_turns = self.collect_rewind_turns();
                    self.open_menu(MenuId::from(crate::menu::registry::MENU_REWIND));
                    None
                } else {
                    // `/rewind <n>` shortcut: roll back to checkpoint `n`
                    // directly, reusing the same validate + dispatch path as
                    // picking that row.
                    self.rewind_inline_command(arg)
                }
            }
            LocalAction::RewindToTurn {
                session_id,
                num_turns,
                prefill,
            } => self.rewind_to_turn_command(session_id, num_turns, prefill),
            LocalAction::Custom("diff") => {
                self.open_changes_command(inline_args.unwrap_or_default())
            }
            LocalAction::Custom(name) => {
                self.state.status = t!("status.local_action_not_wired", name = name).into_owned();
                None
            }
        };
        // Every non-`/stop` local action ran (the dispatcher accepted it),
        // regardless of whether it produced a backend command.
        SlashDispatchOutcome::accepted(command)
    }

    /// Reset the onboarding wizard to a clean create slate for "Create a new
    /// profile": clears the create/provider fields (so it opens at "Name this
    /// profile" instead of resuming the ACTIVE profile's already-configured
    /// setup mid-session), while preserving the profiles-surface data and the
    /// validated workspace so the fresh profile can still activate this folder.
    fn reset_onboarding_for_new_profile(&mut self) {
        let available = std::mem::take(&mut self.state.onboarding.available_profiles);
        let default_profile = self.state.onboarding.default_profile.take();
        let data_dir = self.state.onboarding.profiles_data_dir.take();
        let workspace = self.state.onboarding.workspace_candidate.take();
        let validation = self.state.onboarding.workspace_validation.clone();
        let auth = self.state.onboarding.auth_email_enabled;
        self.state.onboarding = crate::model::OnboardingWizardState {
            available_profiles: available,
            default_profile,
            profiles_data_dir: data_dir,
            workspace_candidate: workspace,
            workspace_validation: validation,
            auth_email_enabled: auth,
            // Force the create step even though a session may be active.
            creating_new_profile: true,
            ..crate::model::OnboardingWizardState::default()
        };
    }

    /// Enter the local-profile creation step for a profile id that launch
    /// resolution selected but the on-disk registry does not contain. This is
    /// the recovery path for stale project-local `active-profile` pointers and
    /// new names passed through `--profile-id`.
    fn begin_missing_local_profile_creation(&mut self, requested_id: String) {
        self.reset_onboarding_for_new_profile();
        self.state.onboarding.requested_id = requested_id;
        self.close_all_menus();
        self.open_menu(MenuId::from(crate::menu::registry::MENU_ONBOARD));
    }

    /// `Some(true)` means the locally-visible profile registry definitively
    /// lacks `profile_id`; `None` means this is a remote launch or an OUP v2
    /// server (which owns profiles in SQLite rather than legacy disk JSON),
    /// where the client must not infer server-side profile existence from an
    /// empty local list.
    fn local_profile_is_missing(&self, profile_id: &str) -> Option<bool> {
        if self.is_oup_v2_server() {
            return None;
        }
        self.state.onboarding.profiles_data_dir.as_ref()?;
        Some(
            !self
                .state
                .onboarding
                .available_profiles
                .iter()
                .any(|candidate| candidate.trim() == profile_id.trim()),
        )
    }

    fn is_oup_v2_server(&self) -> bool {
        self.state
            .capabilities
            .as_ref()
            .is_some_and(crate::menu::CapabilitySet::is_oup_v2)
    }

    fn server_supports_method(&self, method: &str) -> bool {
        self.state
            .capabilities
            .as_ref()
            .is_some_and(|caps| caps.supports_method(method))
    }

    /// Refresh profile ids + default pointer. When the connected server
    /// advertises OUP `profile/list`, also emits `AppUiCommand::ProfileList`
    /// so remote and local servers both converge on server-owned truth; falls
    /// back cleanly to local disk enumeration on legacy servers.
    fn refresh_profiles(&mut self) -> Option<AppUiCommand> {
        self.state.onboarding.creating_new_profile = false;
        if let Some(data_dir) = self.state.onboarding.profiles_data_dir.clone() {
            let data_dir = std::path::Path::new(&data_dir);
            self.state.onboarding.available_profiles =
                crate::profiles::enumerate_profile_ids(&data_dir.join("profiles"));
            self.state.onboarding.default_profile = crate::profiles::read_default_profile(data_dir);
        }
        if self.server_supports_method(octos_ui_protocol::ui_protocol::methods::PROFILE_LIST) {
            Some(AppUiCommand::ProfileList(
                octos_ui_protocol::ui_protocol::ProfileListParams {
                    include_sub_accounts: false,
                },
            ))
        } else {
            None
        }
    }

    /// "Use this profile" from the profiles surface: switch the active session to
    /// `id` by opening (or resuming) its session in the current folder. Sessions
    /// are keyed per-profile, so this makes that profile's session active; the
    /// previous profile's session is left intact. `None` cwd (remote launch)
    /// still opens the session — the server resolves the folder.
    fn dispatch_switch_to_profile(&mut self, id: &str) -> Option<AppUiCommand> {
        self.close_all_menus();
        self.state.onboarding.selected_profile = None;
        // Keep the target available if `session/open` reports that this known
        // profile still needs a model; the error event carries only the error
        // kind/message, not the request's profile id.
        self.state.onboarding.profile_id = Some(id.to_owned());
        let cwd = self.current_switch_cwd();
        let session_id = octos_core::SessionKey::with_profile_topic(
            id,
            "local",
            "tui",
            self.workspace_launch_topic(),
        );
        self.state.status = t!("status.switching_profile", profile = id.to_string()).into_owned();
        Some(AppUiCommand::OpenSession(
            octos_ui_protocol::ui_protocol::SessionOpenParams {
                client_commands: None,
                session_id,
                topic: None,
                profile_id: Some(id.to_owned()),
                cwd,
                sandbox: None,
                after: None,
                session_ref: None,
                work_mode: None,
            },
        ))
    }

    /// The folder to open a switched-to profile's session in: the active
    /// session's workspace, falling back to the launch cwd.
    fn current_switch_cwd(&self) -> Option<String> {
        self.active_session()
            .and_then(|session| self.state.runtime_status_for(&session.id))
            .and_then(|status| status.workspace_root.as_deref().or(status.cwd.as_deref()))
            .filter(|cwd| !cwd.trim().is_empty())
            .map(str::to_owned)
            .or_else(|| self.launch_workspace_cwd())
    }

    /// Set the given profile as the default via OUP `profile/set_default` when
    /// advertised by the server, falling back to local disk on legacy servers.
    fn dispatch_set_profile_default(&mut self, id: &str) -> Option<AppUiCommand> {
        if self.server_supports_method(octos_ui_protocol::ui_protocol::methods::PROFILE_SET_DEFAULT)
        {
            self.state.onboarding.selected_profile = None;
            self.close_all_menus();
            self.open_menu(MenuId::from(crate::menu::registry::MENU_PROFILE_PICKER));
            return Some(AppUiCommand::ProfileSetDefault(
                octos_ui_protocol::ui_protocol::ProfileSetDefaultParams {
                    profile_id: id.to_owned(),
                },
            ));
        }
        let Some(data_dir) = self.state.onboarding.profiles_data_dir.clone() else {
            self.state.status = t!("status.profiles_no_data_dir").into_owned();
            return None;
        };
        let data_dir_path = std::path::Path::new(&data_dir);
        if !crate::profiles::enumerate_profile_ids(&data_dir_path.join("profiles"))
            .iter()
            .any(|existing| existing == id)
        {
            self.state.status =
                t!("status.profile_default_failed", error = id.to_string()).into_owned();
            let _ = self.refresh_profiles();
            self.state.onboarding.selected_profile = None;
            self.close_all_menus();
            self.open_menu(MenuId::from(crate::menu::registry::MENU_PROFILE_PICKER));
            return None;
        }
        match crate::profiles::set_default_profile(data_dir_path, id) {
            Ok(()) => {
                self.state.status =
                    t!("status.profile_default_set", profile = id.to_string()).into_owned();
            }
            Err(error) => {
                self.state.status =
                    t!("status.profile_default_failed", error = error.to_string()).into_owned();
            }
        }
        let _ = self.refresh_profiles();
        self.state.onboarding.selected_profile = None;
        self.close_all_menus();
        self.open_menu(MenuId::from(crate::menu::registry::MENU_PROFILE_PICKER));
        None
    }

    /// Delete the given profile (guarding any profile with an open session)
    /// via OUP `profile/delete` when advertised, else legacy local disk.
    fn dispatch_delete_profile(&mut self, id: &str) -> Option<AppUiCommand> {
        if self.profile_has_open_session(id) {
            self.state.status = t!(
                "status.profile_delete_active_blocked",
                profile = id.to_string()
            )
            .into_owned();
            self.state.onboarding.selected_profile = None;
            self.close_all_menus();
            self.open_menu(MenuId::from(crate::menu::registry::MENU_PROFILE_PICKER));
            return None;
        }
        if self.server_supports_method(octos_ui_protocol::ui_protocol::methods::PROFILE_DELETE) {
            self.state.onboarding.selected_profile = None;
            self.close_all_menus();
            self.open_menu(MenuId::from(crate::menu::registry::MENU_PROFILE_PICKER));
            return Some(AppUiCommand::ProfileDelete(
                octos_ui_protocol::ui_protocol::ProfileDeleteParams {
                    profile_id: id.to_owned(),
                },
            ));
        }
        let Some(data_dir) = self.state.onboarding.profiles_data_dir.clone() else {
            self.state.status = t!("status.profiles_no_data_dir").into_owned();
            return None;
        };
        match crate::profiles::delete_profile(std::path::Path::new(&data_dir), id) {
            Ok(()) => {
                self.state.status =
                    t!("status.profile_deleted", profile = id.to_string()).into_owned();
            }
            Err(error) => {
                self.state.status =
                    t!("status.profile_delete_failed", error = error.to_string()).into_owned();
            }
        }
        let _ = self.refresh_profiles();
        self.state.onboarding.selected_profile = None;
        self.close_all_menus();
        self.open_menu(MenuId::from(crate::menu::registry::MENU_PROFILE_PICKER));
        None
    }

    /// Resolve a `/resume <query>` argument to a known session id, in priority
    /// order: (a) an exact session-id match, (b) a session-id PREFIX match (so
    /// the short id shown in a picker row resolves; >1 prefix hit is ambiguous
    /// and reported rather than guessed), then (c) a case-insensitive substring
    /// over the id / title / last prompt (fuzzy fallback, first hit wins).
    /// Scans `resume_sessions` in its current (newest-first) order.
    fn resolve_resume_session(&self, query: &str) -> ResumeResolution {
        // (a) Exact id — an unambiguous win regardless of any looser matches.
        if let Some(row) = self
            .state
            .resume_sessions
            .iter()
            .find(|row| row.id == query)
        {
            return ResumeResolution::Resolved(row.id.clone());
        }
        // (b) Exact TOPIC — the row handle shown to the user is the session
        // topic (`…#<topic>`, see `short_session_id`), so `/resume <topic>`
        // lands here. Unique per base; >1 (same topic, different base) is
        // ambiguous and reported rather than guessed.
        let topic_hits: Vec<String> = self
            .state
            .resume_sessions
            .iter()
            .filter(|row| session_topic(&row.id) == Some(query))
            .map(|row| row.id.clone())
            .collect();
        match topic_hits.len() {
            0 => {}
            1 => return ResumeResolution::Resolved(topic_hits.into_iter().next().unwrap()),
            _ => return ResumeResolution::Ambiguous(topic_hits),
        }
        // (c) Id prefix — a raw id prefix (e.g. pasting the head of a full id).
        // One hit resolves; more than one is ambiguous (list the candidates
        // instead of silently picking one).
        let prefix_hits: Vec<String> = self
            .state
            .resume_sessions
            .iter()
            .filter(|row| row.id.starts_with(query))
            .map(|row| row.id.clone())
            .collect();
        match prefix_hits.len() {
            0 => {}
            1 => return ResumeResolution::Resolved(prefix_hits.into_iter().next().unwrap()),
            _ => return ResumeResolution::Ambiguous(prefix_hits),
        }
        // (c) Case-insensitive substring over id / title / last prompt.
        let needle = query.to_lowercase();
        self.state
            .resume_sessions
            .iter()
            .find(|row| {
                row.id.to_lowercase().contains(&needle)
                    || row
                        .title
                        .as_deref()
                        .is_some_and(|title| title.to_lowercase().contains(&needle))
                    || row
                        .last_prompt
                        .as_deref()
                        .is_some_and(|prompt| prompt.to_lowercase().contains(&needle))
            })
            .map(|row| ResumeResolution::Resolved(row.id.clone()))
            .unwrap_or(ResumeResolution::NoMatch)
    }

    /// Switch the active session to `session_id` and hydrate its transcript via
    /// the existing `session/hydrate` render path. Shared by the `/resume`
    /// picker selection and the `/resume <query>` inline shortcut.
    ///
    /// Switching the VIEW must NOT require the current turn to end: background
    /// peers stream concurrently on their own `SessionView`, so an active
    /// `live_reply` on the outgoing session is not a reason to refuse — it keeps
    /// streaming after the switch. `switch_selected_session` stashes the
    /// outgoing composer draft/queue and refreshes the incoming run-state; the
    /// menu-close scrollback re-hydration handles the transcript swap.
    fn resume_session_command(&mut self, session_id: String) -> Option<AppUiCommand> {
        let session_id = SessionKey(session_id);
        // Select the existing SessionView, or create a placeholder so the
        // switch is immediate; `apply_session_hydrate_result` also
        // find-or-creates when the hydrate result lands and fills in the real
        // transcript. Both branches run the full switch bundle
        // (`switch_selected_session`) — assigning `selected_session` directly
        // would silently delete the outgoing session's composer draft and
        // strand/misdeliver its staged messages.
        self.close_file_picker_for_session_switch();
        if let Some(index) = self
            .state
            .sessions
            .iter()
            .position(|session| session.id == session_id)
        {
            self.state.switch_selected_session(index);
        } else {
            let profile_id = self.profile_stamp_for_session_key(&session_id);
            self.state.sessions.push(SessionView {
                id: session_id.clone(),
                title: session_id.0.clone(),
                profile_id,
                messages: Vec::new(),
                tasks: Vec::new(),
                live_reply: None,
            });
            self.state
                .switch_selected_session(self.state.sessions.len().saturating_sub(1));
        }
        // The incoming session may be idle with staged messages waiting (they
        // were left queued when a terminal fired while another session was
        // active) — drain them now that it is active again.
        self.enqueue_staged_drain_after_switch();
        self.state.status =
            t!("status.resuming_session", session = session_id.0.clone()).into_owned();
        // OUTER_LOOP_REVIEW #12: an in-flight hydrate (e.g. the `session/opened`
        // dispatch) already fetches this same transcript — skip the duplicate.
        if !self.state.hydrate_in_flight.insert(session_id.clone()) {
            return None;
        }
        Some(AppUiCommand::HydrateSession(SessionHydrateParams {
            session_id,
            after: None,
            // Identical to the open path's include (see
            // `hydrate_session_state_command`): the dedupe above makes the
            // FIRST dispatch win and either producer can be first, so a
            // section only one of them asks for is lost whenever the other
            // wins the race.
            include: vec![
                octos_ui_protocol::ui_protocol::hydrate_sections::MESSAGES.into(),
                octos_ui_protocol::ui_protocol::hydrate_sections::THREADS.into(),
                octos_ui_protocol::ui_protocol::hydrate_sections::TURNS.into(),
                octos_ui_protocol::ui_protocol::hydrate_sections::PENDING_APPROVALS.into(),
                "pending_questions".into(),
            ],
            session_ref: None,
            message_cursor: None,
        }))
    }

    /// Snapshot the ACTIVE session's user messages into `/rewind` picker rows,
    /// newest-first. `preview` is the first line of the message truncated for
    /// the row label; `prefill` is the full text (put back in the composer after
    /// the rewind); `num_turns` is how many trailing user turns
    /// `session/rollback` drops to reach this one — the newest user message is
    /// `1` (drop the last exchange and re-edit it), the next-oldest `2`, and so
    /// on. Returns an empty vec when there is no active session or no user
    /// messages, which makes `rewind_menu` render `Unavailable`.
    fn collect_rewind_turns(&self) -> Vec<RewindTurnRow> {
        let Some(session) = self.state.active_session() else {
            return Vec::new();
        };
        session
            .messages
            .iter()
            .filter(|message| message.role.as_str() == "user")
            .rev()
            .enumerate()
            .map(|(index, message)| {
                let num_turns = (index as u32) + 1;
                RewindTurnRow {
                    // `compact_first_line` = first non-empty line, trimmed and
                    // char-truncated (UTF-8 safe) for the row label.
                    preview: compact_first_line(&message.content, 60),
                    num_turns,
                    prefill: message.content.clone(),
                    // Checkpoint ordinal shown as `#N` equals `num_turns`.
                    checkpoint: num_turns,
                    // octos-core `Message` always carries a `timestamp`; render
                    // it as the row's relative-time description.
                    timestamp: Some(message.timestamp.to_rfc3339()),
                }
            })
            .collect()
    }

    /// Handle a `/rewind` pick: drop the last `num_turns` user turns from the
    /// active session via `session/rollback`, stashing `prefill` (keyed by the
    /// session) so the chosen message can be restored to the composer once the
    /// rollback result lands (rewind-and-edit). Guards, in order:
    /// - a live turn means refuse with a status line and no command (same
    ///   guard as `/resume`);
    /// - `picked_session_id` (the session the picker rows were built from)
    ///   must still be the active session — the user may have switched
    ///   sessions while the picker was open, and a stale pick must never roll
    ///   back the wrong session;
    /// - the pick must still match the CURRENT transcript: the picker rows are
    ///   a snapshot, so if the transcript changed underneath (hydrate, another
    ///   rollback, new turns) the carried `num_turns`/`prefill` pair may now
    ///   point at a different turn. Recompute and require an exact match.
    fn rewind_to_turn_command(
        &mut self,
        picked_session_id: String,
        num_turns: u32,
        prefill: String,
    ) -> Option<AppUiCommand> {
        if self.state.active_turn().is_some() {
            self.state.status = t!("status.rewind_active_turn").into_owned();
            return None;
        }
        let Some(session_id) = self
            .state
            .active_session()
            .map(|session| session.id.clone())
        else {
            self.state.status = t!("status.rewind_no_active_session").into_owned();
            return None;
        };
        if session_id.0 != picked_session_id {
            self.state.status = t!("status.rewind_wrong_session").into_owned();
            return None;
        }
        let fresh_rows = self.collect_rewind_turns();
        let pick_is_current = fresh_rows
            .get((num_turns as usize).saturating_sub(1))
            .is_some_and(|row| row.prefill == prefill);
        if !pick_is_current {
            self.state.status = t!("status.rewind_transcript_changed").into_owned();
            return None;
        }
        self.state.pending_rewind_prefill = Some((session_id.clone(), prefill));
        self.state.status = t!("status.rewinding", count = num_turns).into_owned();
        Some(AppUiCommand::SessionRollback(SessionRollbackParams {
            session_id,
            num_turns,
        }))
    }

    /// Handle `/rewind <n>` (the inline shortcut for picking checkpoint `n`).
    /// The active-turn guard has already run in the dispatcher. `n` is the
    /// checkpoint ordinal (`= num_turns`): it must parse as a positive integer
    /// and index a checkpoint in the CURRENT transcript (`1..=turn_count`). A
    /// non-integer, `0`, or out-of-range `n` reports a status line and rolls
    /// back nothing; a valid `n` dispatches through `rewind_to_turn_command`
    /// (the exact same path as a picker pick, so its guards apply too).
    fn rewind_inline_command(&mut self, arg: &str) -> Option<AppUiCommand> {
        let Ok(n) = arg.parse::<u32>() else {
            self.state.status = t!("status.rewind_invalid_checkpoint", value = arg).into_owned();
            return None;
        };
        if n == 0 {
            self.state.status = t!("status.rewind_checkpoint_min").into_owned();
            return None;
        }
        // Validate against the CURRENT transcript, not a stale snapshot.
        let rows = self.collect_rewind_turns();
        let turn_count = rows.len();
        let Some(row) = rows.get((n as usize) - 1) else {
            self.state.status = t!(
                "status.rewind_checkpoint_out_of_range",
                checkpoint = n,
                count = turn_count
            )
            .into_owned();
            return None;
        };
        let num_turns = row.num_turns;
        let prefill = row.prefill.clone();
        let Some(session_id) = self
            .state
            .active_session()
            .map(|session| session.id.0.clone())
        else {
            self.state.status = t!("status.rewind_no_active_session").into_owned();
            return None;
        };
        self.rewind_to_turn_command(session_id, num_turns, prefill)
    }

    /// `/lang <code>` — switch the UI display language at runtime. Empty arg
    /// shows the current locale + usage; an unknown code is reported without
    /// changing the locale. On success `rust_i18n::set_locale` flips the
    /// process-global locale and the next render repaints the UI; the
    /// confirmation is itself rendered in the newly-selected language.
    /// `/lang` with no arg opens the language selection menu; with an arg
    /// (`en`/`zh`/a `LANG`-style value) it sets the locale inline as a shortcut.
    fn dispatch_set_language(&mut self, inline_args: &str) -> Option<AppUiCommand> {
        let arg = inline_args.trim();
        if arg.is_empty() {
            self.open_menu(MenuId::from(crate::menu::registry::MENU_LANG));
            return None;
        }
        match crate::cli::Lang::from_env_value(arg) {
            Some(lang) => self.dispatch_set_language_code(lang),
            None => {
                self.state.status = t!("lang.unknown", value = arg.to_string()).to_string();
                None
            }
        }
    }

    /// Apply a specific UI language. Shared by the inline `/lang <code>` shortcut
    /// and the `/lang` selection menu.
    fn dispatch_set_language_code(&mut self, lang: crate::cli::Lang) -> Option<AppUiCommand> {
        rust_i18n::set_locale(lang.code());
        // A language pick is a confirmation: hop back to the parent rather than
        // stranding the user on the language list needing an extra Esc. Inside
        // the onboarding wizard the language list is a CHILD of the wizard step,
        // and the wizard is exempt from the caller's dismiss-on-select collapse
        // (it owns its own flow), so pop the child here to return to the wizard
        // — mirroring how the family/model/route leaves hand control back.
        // `close_menu` refreshes the now-active parent, so it repaints in the
        // new language. The standalone `/lang` menu is collapsed by the caller's
        // dismiss-on-select path, and an inline `/lang <code>` has no menu open;
        // both are handled by the `else` refresh (rebuild so the open menu — if
        // any — repaints under the new locale).
        if self.active_menu_id_is(crate::menu::registry::MENU_ONBOARD_LANGUAGE) {
            self.close_menu();
        } else {
            self.refresh_active_menu_if_open();
        }
        self.state.status = t!("lang.switched").to_string();
        None
    }

    /// `/thinking <low|medium|high|max|default>` — set the per-session reasoning
    /// effort attached to every turn/start, or `default` to clear the override
    /// (server gateway/profile default applies). No-op for models without a
    /// reasoning style; the server decides whether the effort is honored.
    /// `/thinking` with no arg opens the selection menu; with an arg
    /// (`low|medium|high|max|default`) it sets the level inline as a shortcut.
    /// `/saveconfig` — persist the runtime UI settings (theme/lang/scroll-mode)
    /// back to the launch config file (or the default path when launched without
    /// `--config`), merging so transport/unknown keys survive. Status-row only.
    fn dispatch_save_config(&mut self) {
        let path = self
            .state
            .config_path
            .clone()
            .or_else(crate::cli::default_config_path);
        let Some(path) = path else {
            self.state.status = t!("saveconfig.no_path").into_owned();
            return;
        };
        let scroll_mode = self.state.scroll_mode;
        let lang =
            crate::cli::Lang::from_env_value(&rust_i18n::locale()).unwrap_or(crate::cli::Lang::En);
        match crate::cli::save_ui_settings(
            &path,
            self.state.theme,
            lang,
            scroll_mode,
            self.state.vim_mode,
            self.state.steer_mid_turn,
        ) {
            Ok(()) => {
                self.state.status =
                    t!("saveconfig.saved", path = path.display().to_string()).into_owned();
            }
            Err(err) => {
                self.state.status = t!("saveconfig.failed", error = err.to_string()).into_owned();
            }
        }
    }

    /// `/vimmode` — toggle Vim modal editing at runtime. Resets the composer to
    /// Insert so typing works immediately after enabling; clears any pending
    /// operator. Status-row only (persist with `/saveconfig`).
    fn dispatch_toggle_vim_mode(&mut self) {
        self.state.vim_mode = !self.state.vim_mode;
        self.state.composer_mode = crate::model::ComposerMode::Insert;
        self.state.composer_vim_pending = None;
        self.state.status = if self.state.vim_mode {
            t!("vimmode.enabled").into_owned()
        } else {
            t!("vimmode.disabled").into_owned()
        };
    }

    /// `/steer` — runtime switch for what Enter means while a turn is
    /// running. Bare command toggles; `on`/`off` set explicitly. On: a
    /// mid-turn prompt is INJECTED into the running turn (`turn/steer`) and
    /// the model pivots to it. Off (the default): mid-turn prompts queue
    /// FIFO and each runs as its OWN turn, in the order typed. Status-row
    /// only (persist with `/saveconfig`).
    fn dispatch_set_steer_mid_turn(&mut self, inline_args: &str) {
        let arg = inline_args.trim().to_ascii_lowercase();
        let steer = match arg.as_str() {
            "" => !self.state.steer_mid_turn,
            "on" | "true" | "enable" | "enabled" => true,
            "off" | "false" | "disable" | "disabled" => false,
            other => {
                self.state.status = t!("steer.unknown", value = other.to_string()).into_owned();
                return;
            }
        };
        self.state.steer_mid_turn = steer;
        self.state.status = if steer {
            let supported = self
                .state
                .capabilities
                .as_ref()
                .is_some_and(|capabilities| {
                    capabilities.supports_method(crate::model::APPUI_METHOD_TURN_STEER)
                });
            if supported {
                t!("steer.enabled").into_owned()
            } else {
                // Honest status: the flag is set, but THIS server cannot
                // steer — prompts keep queueing until a capable server is
                // connected (the flag then engages without re-toggling).
                t!("steer.enabled_unsupported").into_owned()
            }
        } else {
            t!("steer.disabled").into_owned()
        };
    }

    /// `/scrollmode` — runtime switch of the wheel-scroll model. Bare command
    /// toggles sticky/native; all three modes can be set explicitly. Mouse
    /// capture follows on the next frame (re-synced by `wants_mouse_capture`).
    fn dispatch_set_scrollmode(&mut self, inline_args: &str) {
        let arg = inline_args.trim().to_ascii_lowercase();
        use crate::cli::ScrollMode;
        let mode = match arg.as_str() {
            "" if self.state.scroll_mode == ScrollMode::Native => ScrollMode::Sticky,
            "" | "native" => ScrollMode::Native,
            "pinned" | "pin" => ScrollMode::Pinned,
            "sticky" => ScrollMode::Sticky,
            "default" => ScrollMode::default(),
            other => {
                self.state.status =
                    t!("scrollmode.unknown", value = other.to_string()).into_owned();
                return;
            }
        };
        self.state.scroll_mode = mode;
        self.state.exit_transcript_pager();
        self.state.question_detail = Default::default();
        self.state.status = match mode {
            ScrollMode::Pinned => t!("scrollmode.set_pinned").into_owned(),
            ScrollMode::Native => t!("scrollmode.set_native").into_owned(),
            ScrollMode::Sticky => t!("scrollmode.set_sticky").into_owned(),
        };
    }

    /// `/btw <question>` — ask a quick aside while the current turn keeps
    /// working. Slash commands bypass mid-turn staging, so this fires
    /// immediately; the server answers out-of-band with NO tools and the
    /// exchange stays ephemeral (it never joins the session history).
    fn dispatch_btw(&mut self, args: &str) -> Option<AppUiCommand> {
        let question = args.trim().to_owned();
        let Some(session_id) = self.active_session().map(|session| session.id.clone()) else {
            self.state.status = t!("status.no_session_send_prompt").into_owned();
            return None;
        };
        if question.is_empty() {
            self.state.status = t!("status.btw_usage").into_owned();
            return None;
        }
        if self
            .state
            .btw_aside_for(&session_id)
            .is_some_and(|aside| aside.state == crate::model::BtwAsideState::Answering)
        {
            self.state.status = t!("status.btw_busy").into_owned();
            return None;
        }
        self.state.set_btw_answering(&session_id, question.clone());
        self.state.status = t!("status.btw_answering").into_owned();
        self.state.scroll_transcript_to_latest();
        Some(AppUiCommand::SessionBtw(
            octos_ui_protocol::ui_protocol::SessionBtwParams {
                session_id,
                topic: None,
                question,
            },
        ))
    }

    fn dispatch_set_thinking(&mut self, inline_args: &str) -> Option<AppUiCommand> {
        use octos_ui_protocol::ui_protocol::ReasoningEffortLevel as L;
        let arg = inline_args.trim().to_ascii_lowercase();
        if arg.is_empty() {
            self.open_menu(MenuId::from(crate::menu::registry::MENU_THINKING));
            return None;
        }
        let level = match arg.as_str() {
            "low" => Some(L::Low),
            "medium" | "med" => Some(L::Medium),
            "high" => Some(L::High),
            "max" => Some(L::Max),
            "default" | "reset" => None,
            other => {
                self.state.status = t!("thinking.unknown", value = other.to_string()).to_string();
                return None;
            }
        };
        self.dispatch_set_thinking_level(level)
    }

    /// Set the active session's reasoning effort to `level` (`None` clears the
    /// override). Shared by the inline `/thinking <level>` shortcut and the
    /// `/thinking` selection menu.
    fn dispatch_set_thinking_level(
        &mut self,
        level: Option<octos_ui_protocol::ui_protocol::ReasoningEffortLevel>,
    ) -> Option<AppUiCommand> {
        use octos_ui_protocol::ui_protocol::ReasoningEffortLevel as L;
        let Some(session_id) = self.active_session().map(|s| s.id.clone()) else {
            self.state.status = t!("thinking.no_session").to_string();
            return None;
        };
        match level {
            Some(l) => {
                self.state.session_reasoning_effort.insert(session_id, l);
                let name = match l {
                    L::Low => "low",
                    L::Medium => "medium",
                    L::High => "high",
                    L::Max => "max",
                };
                self.state.status = t!("thinking.set", level = name).to_string();
            }
            None => {
                self.state.session_reasoning_effort.remove(&session_id);
                self.state.status = t!("thinking.cleared").to_string();
            }
        }
        // Rebuild the open /thinking menu so its `*` active-marker jumps to the
        // just-selected level immediately. The marker is computed from
        // session_reasoning_effort at menu-build time (menu_app_snapshot), so
        // without a refresh it stays on the previous level until the next rebuild.
        self.refresh_active_menu();
        None
    }

    fn dispatch_toggle_reasoning_display(&mut self) -> Option<AppUiCommand> {
        let Some(session_id) = self.active_session().map(|s| s.id.clone()) else {
            self.state.status = t!("thinking.no_session").to_string();
            return None;
        };
        let now_on = if self.state.session_reasoning_display.remove(&session_id) {
            false
        } else {
            self.state.session_reasoning_display.insert(session_id);
            true
        };
        self.state.status = if now_on {
            t!("thinking.display_on").to_string()
        } else {
            t!("thinking.display_off").to_string()
        };
        // Rebuild the open /thinking menu so the display row's label + marker
        // flip on Enter — mirrors dispatch_set_thinking_level. Without this
        // the row only updates on the next rebuild (e.g. when the cursor
        // moves), which reads as a dead toggle.
        self.refresh_active_menu();
        None
    }

    fn dispatch_mcp_inline(&mut self, inline_args: &str) -> Option<AppUiCommand> {
        let args = inline_args.trim();
        if args.is_empty() {
            self.open_menu(MenuId::from(crate::menu::registry::MENU_MCP));
            return None;
        }

        let (verb, rest) = split_first_word(args);
        match verb {
            "list" | "refresh" | "config" => self.mcp_config_list_command(),
            "status" => self.mcp_status_list_command(),
            "enable" => self.mcp_config_set_enabled_command(rest, true),
            "disable" => self.mcp_config_set_enabled_command(rest, false),
            "test" => self.mcp_config_test_command(rest),
            "delete" | "remove" | "rm" => self.mcp_config_delete_command(rest),
            "upsert" | "add" | "set" => self.mcp_config_upsert_command(rest),
            "help" => {
                self.state.status = mcp_usage();
                self.open_menu(MenuId::from(crate::menu::registry::MENU_MCP));
                None
            }
            _ => {
                self.state.status = mcp_usage();
                None
            }
        }
    }

    fn dispatch_tools_inline(&mut self, inline_args: &str) -> Option<AppUiCommand> {
        let args = inline_args.trim();
        if args.is_empty() {
            self.open_menu(MenuId::from(crate::menu::registry::MENU_TOOL_SETTINGS));
            return None;
        }

        let (verb, rest) = split_first_word(args);
        match verb {
            "list" | "refresh" | "config" => self.tool_config_list_command(),
            "status" => self.tool_status_list_command(),
            "enable" => self.tool_config_set_enabled_command(rest, true),
            "disable" => self.tool_config_set_enabled_command(rest, false),
            "test" => self.tool_config_test_command(rest),
            "delete" | "remove" | "rm" => self.tool_config_delete_command(rest),
            "upsert" | "add" | "set" => self.tool_config_upsert_command(rest),
            "help" => {
                self.state.status = tools_usage();
                self.open_menu(MenuId::from(crate::menu::registry::MENU_TOOL_SETTINGS));
                None
            }
            _ => {
                self.state.status = tools_usage();
                None
            }
        }
    }

    fn dispatch_skills_inline(&mut self, inline_args: &str) -> Option<AppUiCommand> {
        let args = inline_args.trim();
        if args.is_empty() {
            self.open_menu(MenuId::from(crate::menu::registry::MENU_SKILLS));
            return None;
        }

        let (verb, rest) = split_first_word(args);
        match verb {
            "list" | "installed" | "refresh" => self.profile_skills_list_command(),
            "search" | "registry" => {
                let query = rest.trim();
                if query.is_empty() {
                    self.state.status = skills_usage();
                    return None;
                }
                self.profile_skills_registry_search_command(query.to_owned())
            }
            "install" | "add" => match parse_skill_install_args(rest) {
                Ok((repo, branch, force)) => {
                    self.profile_skills_install_command(repo, branch, force)
                }
                Err(message) => {
                    self.state.status = message;
                    None
                }
            },
            "remove" | "rm" | "uninstall" => {
                let (name, trailing) = split_first_word(rest);
                if name.is_empty() || !trailing.trim().is_empty() {
                    self.state.status = t!("status.usage_skills_remove").into_owned();
                    return None;
                }
                self.profile_skills_remove_command(name.to_owned())
            }
            "help" => {
                self.state.status = skills_usage();
                self.open_menu(MenuId::from(crate::menu::registry::MENU_SKILLS));
                None
            }
            _ => {
                self.state.status = skills_usage();
                None
            }
        }
    }

    fn profile_skills_list_command(&mut self) -> Option<AppUiCommand> {
        if !self.require_appui_method(crate::model::APPUI_METHOD_PROFILE_SKILLS_LIST) {
            return None;
        }
        self.state.status = t!("status.refreshing_profile_skills").into_owned();
        Some(AppUiCommand::ProfileSkillsList(ProfileSkillsListParams {
            profile_id: self.current_profile_for_onboarding(),
        }))
    }

    fn profile_skills_registry_search_command(&mut self, query: String) -> Option<AppUiCommand> {
        if !self.require_appui_method(crate::model::APPUI_METHOD_PROFILE_SKILLS_REGISTRY_SEARCH) {
            return None;
        }
        self.state.status = t!("status.searching_skill_registry", query = query).into_owned();
        Some(AppUiCommand::ProfileSkillsRegistrySearch(
            ProfileSkillsRegistrySearchParams {
                profile_id: self.current_profile_for_onboarding(),
                q: Some(query),
            },
        ))
    }

    fn profile_skills_install_command(
        &mut self,
        repo: String,
        branch: Option<String>,
        force: bool,
    ) -> Option<AppUiCommand> {
        if !self.require_appui_method(crate::model::APPUI_METHOD_PROFILE_SKILLS_INSTALL) {
            return None;
        }
        if self.state.readonly {
            self.state.status = t!("status.readonly_skills_install").into_owned();
            return None;
        }
        self.state.status = t!("status.installing_profile_skill", repo = repo).into_owned();
        Some(AppUiCommand::ProfileSkillsInstall(
            ProfileSkillsInstallParams {
                profile_id: self.current_profile_for_onboarding(),
                repo,
                branch,
                force,
            },
        ))
    }

    fn profile_skills_remove_command(&mut self, name: String) -> Option<AppUiCommand> {
        if !self.require_appui_method(crate::model::APPUI_METHOD_PROFILE_SKILLS_REMOVE) {
            return None;
        }
        if self.state.readonly {
            self.state.status = t!("status.readonly_skills_remove").into_owned();
            return None;
        }
        self.state.status = t!("status.removing_profile_skill", name = name).into_owned();
        Some(AppUiCommand::ProfileSkillsRemove(
            ProfileSkillsRemoveParams {
                profile_id: self.current_profile_for_onboarding(),
                name,
            },
        ))
    }

    fn mcp_config_list_command(&mut self) -> Option<AppUiCommand> {
        if !self.require_appui_method(crate::model::APPUI_METHOD_MCP_CONFIG_LIST) {
            return None;
        }
        self.state.status = t!("status.refreshing_mcp_config").into_owned();
        Some(AppUiCommand::ListMcpConfig(McpConfigListParams {
            session_id: self.active_session().map(|session| session.id.clone()),
            profile_id: self.current_profile_for_onboarding(),
            include_disabled: true,
        }))
    }

    fn mcp_status_list_command(&mut self) -> Option<AppUiCommand> {
        if !self.require_appui_method(crate::model::APPUI_METHOD_MCP_STATUS_LIST) {
            return None;
        }
        let Some(session_id) = self.active_session().map(|session| session.id.clone()) else {
            self.state.status = t!("status.mcp_status_requires_session").into_owned();
            return None;
        };
        self.state.status = t!("status.refreshing_mcp_status").into_owned();
        Some(AppUiCommand::ListMcpStatus(
            crate::model::McpStatusListParams {
                session_id,
                include_disabled: true,
            },
        ))
    }

    fn mcp_config_set_enabled_command(
        &mut self,
        rest: &str,
        enabled: bool,
    ) -> Option<AppUiCommand> {
        if !self.require_mutating_appui_method(crate::model::APPUI_METHOD_MCP_CONFIG_SET_ENABLED) {
            return None;
        }
        let usage = t!("status.usage_mcp_enable").into_owned();
        let Some(server) = parse_single_name(rest, &usage) else {
            self.state.status = usage;
            return None;
        };
        self.state.status = if enabled {
            t!("status.enabling_mcp_config", server = server).into_owned()
        } else {
            t!("status.disabling_mcp_config", server = server).into_owned()
        };
        Some(AppUiCommand::SetMcpConfigEnabled(
            McpConfigSetEnabledParams {
                profile_id: self.current_profile_for_onboarding(),
                server,
                enabled,
            },
        ))
    }

    fn mcp_config_test_command(&mut self, rest: &str) -> Option<AppUiCommand> {
        if !self.require_mutating_appui_method(crate::model::APPUI_METHOD_MCP_CONFIG_TEST) {
            return None;
        }
        let usage = t!("status.usage_mcp_test").into_owned();
        let Some(server) = parse_single_name(rest, &usage) else {
            self.state.status = usage;
            return None;
        };
        self.state.status = t!("status.testing_mcp_config", server = server).into_owned();
        Some(AppUiCommand::TestMcpConfig(McpConfigTestParams {
            session_id: self.active_session().map(|session| session.id.clone()),
            profile_id: self.current_profile_for_onboarding(),
            server,
        }))
    }

    fn mcp_config_delete_command(&mut self, rest: &str) -> Option<AppUiCommand> {
        if !self.require_mutating_appui_method(crate::model::APPUI_METHOD_MCP_CONFIG_DELETE) {
            return None;
        }
        let usage = t!("status.usage_mcp_delete").into_owned();
        let Some(server) = parse_single_name(rest, &usage) else {
            self.state.status = usage;
            return None;
        };
        self.state.status = t!("status.deleting_mcp_config", server = server).into_owned();
        Some(AppUiCommand::DeleteMcpConfig(McpConfigDeleteParams {
            profile_id: self.current_profile_for_onboarding(),
            server,
        }))
    }

    fn mcp_config_upsert_command(&mut self, rest: &str) -> Option<AppUiCommand> {
        if !self.require_mutating_appui_method(crate::model::APPUI_METHOD_MCP_CONFIG_UPSERT) {
            return None;
        }
        let Ok((server, config)) = parse_name_and_json(rest, mcp_usage()) else {
            self.state.status = mcp_usage();
            return None;
        };
        self.state.status = t!("status.upserting_mcp_config", server = server).into_owned();
        Some(AppUiCommand::UpsertMcpConfig(McpConfigUpsertParams {
            profile_id: self.current_profile_for_onboarding(),
            server,
            config,
            enabled: None,
        }))
    }

    fn tool_config_list_command(&mut self) -> Option<AppUiCommand> {
        if !self.require_appui_method(crate::model::APPUI_METHOD_TOOL_CONFIG_LIST) {
            return None;
        }
        self.state.status = t!("status.refreshing_tool_config").into_owned();
        Some(AppUiCommand::ListToolConfig(ToolConfigListParams {
            session_id: self.active_session().map(|session| session.id.clone()),
            profile_id: self.current_profile_for_onboarding(),
            include_disabled: true,
        }))
    }

    fn tool_status_list_command(&mut self) -> Option<AppUiCommand> {
        if !self.require_appui_method(crate::model::APPUI_METHOD_TOOL_STATUS_LIST) {
            return None;
        }
        let Some(session_id) = self.active_session().map(|session| session.id.clone()) else {
            self.state.status = t!("status.tool_status_requires_session").into_owned();
            return None;
        };
        self.state.status = t!("status.refreshing_tool_status").into_owned();
        Some(AppUiCommand::ListToolStatus(
            crate::model::ToolStatusListParams {
                session_id,
                include_denied: true,
            },
        ))
    }

    fn tool_config_set_enabled_command(
        &mut self,
        rest: &str,
        enabled: bool,
    ) -> Option<AppUiCommand> {
        if !self.require_mutating_appui_method(crate::model::APPUI_METHOD_TOOL_CONFIG_SET_ENABLED) {
            return None;
        }
        let usage = t!("status.usage_tools_enable").into_owned();
        let Some(tool) = parse_single_name(rest, &usage) else {
            self.state.status = usage;
            return None;
        };
        self.state.status = if enabled {
            t!("status.enabling_tool_config", tool = tool).into_owned()
        } else {
            t!("status.disabling_tool_config", tool = tool).into_owned()
        };
        Some(AppUiCommand::SetToolConfigEnabled(
            ToolConfigSetEnabledParams {
                profile_id: self.current_profile_for_onboarding(),
                tool,
                enabled,
            },
        ))
    }

    fn tool_config_test_command(&mut self, rest: &str) -> Option<AppUiCommand> {
        if !self.require_mutating_appui_method(crate::model::APPUI_METHOD_TOOL_CONFIG_TEST) {
            return None;
        }
        let usage = t!("status.usage_tools_test").into_owned();
        let Some(tool) = parse_single_name(rest, &usage) else {
            self.state.status = usage;
            return None;
        };
        self.state.status = t!("status.testing_tool_config", tool = tool).into_owned();
        Some(AppUiCommand::TestToolConfig(ToolConfigTestParams {
            session_id: self.active_session().map(|session| session.id.clone()),
            profile_id: self.current_profile_for_onboarding(),
            tool,
        }))
    }

    fn tool_config_delete_command(&mut self, rest: &str) -> Option<AppUiCommand> {
        if !self.require_mutating_appui_method(crate::model::APPUI_METHOD_TOOL_CONFIG_DELETE) {
            return None;
        }
        let usage = t!("status.usage_tools_delete").into_owned();
        let Some(tool) = parse_single_name(rest, &usage) else {
            self.state.status = usage;
            return None;
        };
        self.state.status = t!("status.deleting_tool_config", tool = tool).into_owned();
        Some(AppUiCommand::DeleteToolConfig(ToolConfigDeleteParams {
            profile_id: self.current_profile_for_onboarding(),
            tool,
        }))
    }

    fn tool_config_upsert_command(&mut self, rest: &str) -> Option<AppUiCommand> {
        if !self.require_mutating_appui_method(crate::model::APPUI_METHOD_TOOL_CONFIG_UPSERT) {
            return None;
        }
        let Ok((tool, config)) = parse_name_and_json(rest, tools_usage()) else {
            self.state.status = tools_usage();
            return None;
        };
        self.state.status = t!("status.upserting_tool_config", tool = tool).into_owned();
        Some(AppUiCommand::UpsertToolConfig(ToolConfigUpsertParams {
            profile_id: self.current_profile_for_onboarding(),
            tool,
            config,
            enabled: None,
        }))
    }

    fn dispatch_onboarding_action(
        &mut self,
        action: OnboardingAction,
        inline_args: Option<&str>,
    ) -> Option<AppUiCommand> {
        if matches!(action, OnboardingAction::Open)
            && inline_args.is_some_and(|args| !args.trim().is_empty())
        {
            return self.dispatch_onboarding_inline(inline_args.unwrap_or_default());
        }

        match action {
            OnboardingAction::Open => {
                // Any onboarding open that is NOT the profiles-surface "Create a
                // new profile" path (which sets this flag then opens the wizard
                // directly, bypassing this handler) must clear a stale force-
                // create intent — otherwise `/onboard` after Esc-ing out of a
                // create wizard would wrongly render the create step.
                self.state.onboarding.creating_new_profile = false;
                // Same stale-intent class for the research-lane flag (PR384
                // review P1-a): `/onboard` is a PROVIDER save flow — a lane
                // intent left over from an abandoned `/research add` must not
                // silently reroute its Save into a sub-provider lane.
                self.state.onboarding.research_lane_intent = false;
                // From the Phase 3 startup picker's "Create a new profile" row,
                // replace the picker rather than stacking onboarding over it.
                if self.active_menu_id_is(crate::menu::registry::MENU_PROFILE_PICKER) {
                    self.close_all_menus();
                }
                self.open_menu(MenuId::from(crate::menu::registry::MENU_ONBOARD));
                // A profile that already has a saved provider must not read as
                // "not set" — fetch the server-saved LLM state for display.
                self.onboarding_hydrate_saved_provider_command()
            }
            OnboardingAction::OpenLogin => {
                if inline_args.is_some_and(|args| !args.trim().is_empty()) {
                    self.dispatch_login_inline(inline_args.unwrap_or_default())
                } else {
                    self.open_menu(MenuId::from(crate::menu::registry::MENU_LOGIN));
                    None
                }
            }
            OnboardingAction::OpenProvider => {
                if inline_args.is_some_and(|args| !args.trim().is_empty()) {
                    self.dispatch_provider_inline(inline_args.unwrap_or_default())
                } else {
                    self.open_model_config_surface();
                    None
                }
            }
            OnboardingAction::SetName(name) => {
                self.state.onboarding.name = name.trim().to_owned();
                self.state.onboarding.local_profile_created = false;
                self.state.onboarding.clear_local_profile_recovery();
                self.state.onboarding.last_message = Some(t!("status.name_updated").into_owned());
                self.state.status = t!("status.onboarding_name_updated").into_owned();
                self.refresh_active_menu_and_advance();
                None
            }
            OnboardingAction::SetUsername(username) => {
                self.state.onboarding.username = username.trim().to_owned();
                self.state.onboarding.local_profile_created = false;
                self.state.onboarding.profile_id = None;
                self.state.onboarding.clear_local_profile_recovery();
                self.state.onboarding.last_message =
                    Some(t!("status.username_updated").into_owned());
                self.state.status = t!("status.onboarding_username_updated").into_owned();
                self.refresh_active_menu_and_advance();
                None
            }
            OnboardingAction::SetEmail(email) => {
                self.state.onboarding.email = email.trim().to_owned();
                self.state.onboarding.local_profile_created = false;
                self.state.onboarding.auth_code_sent = false;
                self.state.onboarding.auth_verified = false;
                self.state.onboarding.clear_local_profile_recovery();
                self.state.onboarding.last_message = Some(t!("status.email_updated").into_owned());
                self.state.status = t!("status.onboarding_email_updated").into_owned();
                self.refresh_active_menu_and_advance();
                None
            }
            OnboardingAction::SetOtpCode(code) => {
                self.state.onboarding.otp_code = code.trim().to_owned();
                self.state.onboarding.last_message =
                    Some(t!("status.otp_code_updated").into_owned());
                self.state.status = t!("status.onboarding_otp_code_updated").into_owned();
                self.refresh_active_menu_and_advance();
                None
            }
            OnboardingAction::SetRequestedId(requested_id) => {
                self.state.onboarding.requested_id = requested_id.trim().to_owned();
                self.state.onboarding.local_profile_created = false;
                self.state.onboarding.clear_local_profile_recovery();
                self.state.onboarding.last_message =
                    Some(t!("status.profile_name_updated").into_owned());
                self.state.status = t!("status.onboarding_profile_name_updated").into_owned();
                self.refresh_active_menu_and_advance();
                None
            }
            OnboardingAction::SetMakeDefault(make_default) => {
                self.state.onboarding.make_default = make_default;
                self.state.onboarding.last_message =
                    Some(t!("status.make_default_updated").into_owned());
                self.state.status = t!("status.make_default_updated").into_owned();
                // A toggle stays on the same step — refresh in place, don't
                // advance the wizard.
                self.refresh_active_menu_if_open();
                None
            }
            OnboardingAction::SetProfileId(profile_id) => {
                self.state.onboarding.profile_id = non_empty_string(profile_id);
                self.state.onboarding.last_message =
                    Some(t!("status.profile_updated").into_owned());
                self.state.status = t!("status.onboarding_profile_updated").into_owned();
                // Setting the profile id can swap the wizard from the
                // local-profile step to the provider (LLM config) step IN
                // PLACE on the same menu frame — the same transition the
                // ProfileLocalCreate result path handles. A blind advance
                // would leave the stale row index pointing at an arbitrary
                // provider row (e.g. API key), so anchor the cursor on the
                // provider start row like that path does; when the rebuilt
                // menu has no provider rows (no step swap happened), keep the
                // wizard's usual advance-to-next-row behavior.
                if self.active_menu_id_is(crate::menu::registry::MENU_PROFILE_PICKER) {
                    // Attaching from the Phase 3 startup picker: leave the
                    // picker entirely and enter that profile's onboarding
                    // (provider setup), so Esc does not fall back into the
                    // picker mid-setup.
                    self.close_all_menus();
                    self.open_menu(MenuId::from(crate::menu::registry::MENU_ONBOARD));
                    self.focus_provider_start_row();
                } else if self.state.menu_stack.is_active() {
                    self.refresh_active_menu();
                    if !self.focus_provider_start_row() {
                        self.advance_active_menu_selection();
                    }
                }
                // The wizard just advanced to provider setup for this profile;
                // hydrate its saved provider so the rows reflect server truth.
                self.onboarding_hydrate_saved_provider_command()
            }
            OnboardingAction::SetProviderSelection(selection) => {
                if self.block_onboarding_provider_edit_if_pending() {
                    return None;
                }
                self.state.onboarding.apply_selection(*selection);
                self.state.status = t!("status.provider_route_selected").into_owned();
                if self.active_menu_id_is(crate::menu::registry::MENU_ONBOARD_ROUTE) {
                    // Route picked from the staged chain: land on whichever
                    // config surface the chain was entered from. A stack that
                    // contains the wizard root returns to the wizard's
                    // provider step; otherwise the chain was entered from
                    // `/model` → "Add a model" (or `/add-model`) and lands on
                    // the mid-session model-config surface.
                    if self.menu_stack_contains_onboard() {
                        // Preserve the research-lane intent across this transient
                        // wizard rebuild — see
                        // `reopen_onboard_root_preserving_lane_intent`.
                        self.reopen_onboard_root_preserving_lane_intent();
                    } else {
                        self.open_model_config_surface();
                    }
                    // Keyless selections skip the key-row focus — landing the
                    // cursor on a field the flow doesn't need contradicts the
                    // enabled Test/Save rows beside it.
                    if !self.onboarding_selected_family_is_keyless() {
                        self.focus_provider_api_key_row();
                    }
                } else {
                    self.refresh_active_menu_if_open();
                    if !self.onboarding_selected_family_is_keyless() {
                        self.focus_provider_api_key_row();
                    }
                }
                None
            }
            OnboardingAction::SetFamilyId(value) => {
                if self.block_onboarding_provider_edit_if_pending() {
                    return None;
                }
                let from_family_menu =
                    self.active_menu_id_is(crate::menu::registry::MENU_ONBOARD_FAMILY);
                let new_family = value.trim().to_owned();
                // A staged key belongs to the family it was pasted for —
                // switching families must not let it ride along to a
                // different endpoint (security pass, octoscode#562).
                if !self
                    .state
                    .onboarding
                    .provider
                    .family_id
                    .eq_ignore_ascii_case(&new_family)
                {
                    self.state.onboarding.api_key = None;
                }
                self.state.onboarding.provider.family_id = new_family;
                self.state.onboarding.provider.model_id.clear();
                self.state.onboarding.provider.route = LlmRouteConfig {
                    api_type: Some("openai".into()),
                    ..LlmRouteConfig::default()
                };
                self.mark_onboarding_provider_dirty(
                    t!("status.provider_family_updated").into_owned(),
                );
                if from_family_menu {
                    if self.current_profile_for_onboarding().is_none()
                        && self.menu_stack_contains_onboard()
                    {
                        // Phase 2 nameable flow: no profile exists yet, so the
                        // family was chosen only to seed the "Name this profile"
                        // suggestion — return to the profile step (with the
                        // suggestion now reflecting the family) rather than
                        // diving into model/route setup, which belongs to
                        // post-create provider configuration. Only applies
                        // inside the wizard: entered from `/model` → "Add a
                        // model" the chain always advances to the model step.
                        self.reopen_onboard_root_preserving_lane_intent();
                    } else {
                        self.open_menu(MenuId::from(crate::menu::registry::MENU_ONBOARD_MODEL));
                    }
                }
                None
            }
            OnboardingAction::SetModelId(value) => {
                if self.block_onboarding_provider_edit_if_pending() {
                    return None;
                }
                let from_model_menu =
                    self.active_menu_id_is(crate::menu::registry::MENU_ONBOARD_MODEL);
                self.state.onboarding.provider.model_id = value.trim().to_owned();
                self.state.onboarding.provider.route = LlmRouteConfig {
                    api_type: Some("openai".into()),
                    ..LlmRouteConfig::default()
                };
                self.mark_onboarding_provider_dirty(
                    t!("status.provider_model_updated").into_owned(),
                );
                if from_model_menu {
                    self.open_menu(MenuId::from(crate::menu::registry::MENU_ONBOARD_ROUTE));
                }
                None
            }
            OnboardingAction::SetRouteId(value) => {
                if self.block_onboarding_provider_edit_if_pending() {
                    return None;
                }
                self.state.onboarding.provider.route.route_id = value.trim().to_owned();
                self.mark_onboarding_provider_dirty(
                    t!("status.provider_route_updated").into_owned(),
                )
            }
            OnboardingAction::SetRouteLabel(value) => {
                if self.block_onboarding_provider_edit_if_pending() {
                    return None;
                }
                self.state.onboarding.provider.route.label = non_empty_string(value);
                self.mark_onboarding_provider_dirty(
                    t!("status.provider_route_label_updated").into_owned(),
                )
            }
            OnboardingAction::SetBaseUrl(value) => {
                if self.block_onboarding_provider_edit_if_pending() {
                    return None;
                }
                self.state.onboarding.provider.route.base_url = non_empty_string(value);
                self.mark_onboarding_provider_dirty(
                    t!("status.provider_base_url_updated").into_owned(),
                )
            }
            OnboardingAction::SetApiKeyEnv(value) => {
                if self.block_onboarding_provider_edit_if_pending() {
                    return None;
                }
                self.state.onboarding.provider.route.api_key_env = non_empty_string(value);
                self.mark_onboarding_provider_dirty(
                    t!("status.provider_api_key_env_updated").into_owned(),
                )
            }
            OnboardingAction::SetApiType(value) => {
                if self.block_onboarding_provider_edit_if_pending() {
                    return None;
                }
                self.state.onboarding.provider.route.api_type = non_empty_string(value);
                self.mark_onboarding_provider_dirty(
                    t!("status.provider_api_type_updated").into_owned(),
                )
            }
            OnboardingAction::SetApiKey(value) => {
                if self.block_onboarding_provider_edit_if_pending() {
                    return None;
                }
                self.state.onboarding.api_key = Some(value);
                self.state.onboarding.provider_tested = false;
                self.state.onboarding.provider_pending = None;
                self.state.onboarding.provider_save_target = None;
                // M22-E: a new key invalidates the prior test
                // failure — the user is implicitly retrying.
                self.state.onboarding.provider_test_failure_reason = None;
                self.state.onboarding.last_message =
                    Some(t!("status.api_key_updated").into_owned());
                self.state.status = t!("status.onboarding_api_key_updated").into_owned();
                self.refresh_active_menu_and_advance();
                None
            }
            OnboardingAction::ClearApiKey => {
                if self.block_onboarding_provider_edit_if_pending() {
                    return None;
                }
                self.state.onboarding.api_key = None;
                self.state.onboarding.provider_tested = false;
                self.state.onboarding.provider_pending = None;
                self.state.onboarding.provider_save_target = None;
                self.state.onboarding.provider_test_failure_reason = None;
                self.state.onboarding.last_message =
                    Some(t!("status.api_key_cleared").into_owned());
                self.state.status = t!("status.onboarding_api_key_cleared").into_owned();
                self.refresh_active_menu_and_advance();
                None
            }
            OnboardingAction::SendCode => self.onboarding_send_code_command(),
            OnboardingAction::VerifyCode => self.onboarding_verify_code_command(),
            OnboardingAction::CreateLocalProfile => {
                self.onboarding_create_local_profile_command(false)
            }
            OnboardingAction::RefreshCatalog => self.onboarding_refresh_catalog_command(),
            OnboardingAction::RefreshProviders => self.onboarding_refresh_providers_command(),
            OnboardingAction::FetchModels => self.onboarding_fetch_models_command(),
            OnboardingAction::SaveProvider => self.onboarding_save_provider_command(),
            OnboardingAction::SaveProviderFallback => {
                self.onboarding_save_provider_fallback_command()
            }
            OnboardingAction::TestProvider => self.onboarding_test_provider_command(),
            OnboardingAction::SetWorkspace(path) => {
                let path = path.trim().to_owned();
                if path.is_empty() {
                    self.state.onboarding.workspace_candidate = None;
                    self.state.status = t!("status.workspace_candidate_cleared").into_owned();
                } else {
                    self.state.onboarding.workspace_candidate = Some(path);
                    self.state.status = t!("status.workspace_candidate_staged").into_owned();
                }
                self.state.onboarding.workspace_validation =
                    crate::model::OnboardingWorkspaceValidation::Unvalidated;
                self.refresh_active_menu_if_open();
                None
            }
            OnboardingAction::ValidateWorkspace => {
                self.onboarding_validate_workspace();
                None
            }
            OnboardingAction::ResetWorkspace => {
                self.state.onboarding.workspace_candidate = None;
                self.state.onboarding.workspace_validation =
                    crate::model::OnboardingWorkspaceValidation::Unvalidated;
                self.state.status = t!("status.workspace_selection_reset").into_owned();
                self.refresh_active_menu_if_open();
                None
            }
            OnboardingAction::StagePermissionProfile(update) => {
                self.state.onboarding.staged_permission_profile = update.clone();
                self.state.onboarding.permission_profile_mismatch = None;
                self.state.status = match update {
                    Some(update) => {
                        let unchanged_mode = t!("status.unchanged_mode").into_owned();
                        let unchanged_approval = t!("status.unchanged_approval").into_owned();
                        let unchanged_network = t!("status.unchanged_network").into_owned();
                        let mode = update
                            .mode
                            .map(|m| m.label().to_string())
                            .unwrap_or(unchanged_mode);
                        let approval = update.approval_policy.clone().unwrap_or(unchanged_approval);
                        let network = update
                            .network
                            .map(|n| n.label().to_string())
                            .unwrap_or(unchanged_network);
                        t!(
                            "status.permission_profile_staged",
                            mode = mode,
                            approval = approval,
                            network = network
                        )
                        .into_owned()
                    }
                    None => t!("status.permission_profile_staging_cleared").into_owned(),
                };
                self.refresh_active_menu_if_open();
                None
            }
            OnboardingAction::Doctor => {
                self.run_onboarding_doctor();
                None
            }
            OnboardingAction::Finish => self.onboarding_finish_command(),
            OnboardingAction::Reset => {
                self.state.onboarding = Default::default();
                self.state.status = t!("status.onboarding_wizard_reset").into_owned();
                self.refresh_active_menu_if_open();
                None
            }
        }
    }

    fn dispatch_onboarding_inline(&mut self, args: &str) -> Option<AppUiCommand> {
        let (verb, rest) = split_first_word(args);
        let rest = rest.trim();
        match verb {
            "" | "open" | "status" => self.dispatch_onboarding_action(OnboardingAction::Open, None),
            "name" | "display-name" => {
                self.dispatch_onboarding_action(OnboardingAction::SetName(rest.to_owned()), None)
            }
            "username" | "user" => self
                .dispatch_onboarding_action(OnboardingAction::SetUsername(rest.to_owned()), None),
            "email" => {
                self.dispatch_onboarding_action(OnboardingAction::SetEmail(rest.to_owned()), None)
            }
            "code" | "otp" => {
                self.dispatch_onboarding_action(OnboardingAction::SetOtpCode(rest.to_owned()), None)
            }
            "profile-name" | "name-profile" | "id" => self.dispatch_onboarding_action(
                OnboardingAction::SetRequestedId(rest.to_owned()),
                None,
            ),
            "profile" | "profile-id" => self
                .dispatch_onboarding_action(OnboardingAction::SetProfileId(rest.to_owned()), None),
            "family" | "family-id" => self
                .dispatch_onboarding_action(OnboardingAction::SetFamilyId(rest.to_owned()), None),
            "model" | "model-id" => {
                self.dispatch_onboarding_action(OnboardingAction::SetModelId(rest.to_owned()), None)
            }
            "route" | "route-id" => {
                self.dispatch_onboarding_action(OnboardingAction::SetRouteId(rest.to_owned()), None)
            }
            "label" | "route-label" => self
                .dispatch_onboarding_action(OnboardingAction::SetRouteLabel(rest.to_owned()), None),
            "base-url" | "url" => {
                self.dispatch_onboarding_action(OnboardingAction::SetBaseUrl(rest.to_owned()), None)
            }
            "api-key-env" | "env" => self
                .dispatch_onboarding_action(OnboardingAction::SetApiKeyEnv(rest.to_owned()), None),
            "api-type" => {
                self.dispatch_onboarding_action(OnboardingAction::SetApiType(rest.to_owned()), None)
            }
            "key" | "api-key" => self.dispatch_onboarding_action(
                OnboardingAction::SetApiKey(SecretString::new(rest)),
                None,
            ),
            "clear-key" => self.dispatch_onboarding_action(OnboardingAction::ClearApiKey, None),
            "select" => self.onboarding_select_inline(rest),
            "send-code" | "send" => {
                self.dispatch_onboarding_action(OnboardingAction::SendCode, None)
            }
            "verify" => self.dispatch_onboarding_action(OnboardingAction::VerifyCode, None),
            "create-profile" | "create-local" | "local-profile" => {
                self.dispatch_onboarding_action(OnboardingAction::CreateLocalProfile, None)
            }
            "catalog" | "refresh-catalog" => {
                self.dispatch_onboarding_action(OnboardingAction::RefreshCatalog, None)
            }
            "providers" | "list" => {
                self.dispatch_onboarding_action(OnboardingAction::RefreshProviders, None)
            }
            "fetch-models" => self.dispatch_onboarding_action(OnboardingAction::FetchModels, None),
            "save" => self.dispatch_onboarding_action(OnboardingAction::SaveProvider, None),
            "test" => self.dispatch_onboarding_action(OnboardingAction::TestProvider, None),
            "workspace" | "cwd" | "dir" => self
                .dispatch_onboarding_action(OnboardingAction::SetWorkspace(rest.to_owned()), None),
            "workspace-validate" | "validate-workspace" => {
                self.dispatch_onboarding_action(OnboardingAction::ValidateWorkspace, None)
            }
            "workspace-reset" | "reset-workspace" => {
                self.dispatch_onboarding_action(OnboardingAction::ResetWorkspace, None)
            }
            "permissions" | "permission" => {
                let update = match parse_onboarding_permission_mode(rest) {
                    Ok(update) => update,
                    Err(reason) => {
                        self.state.status = reason;
                        self.refresh_active_menu_if_open();
                        return None;
                    }
                };
                self.dispatch_onboarding_action(
                    OnboardingAction::StagePermissionProfile(update),
                    None,
                )
            }
            "doctor" | "check" => self.dispatch_onboarding_action(OnboardingAction::Doctor, None),
            "finish" | "open-session" => {
                self.dispatch_onboarding_action(OnboardingAction::Finish, None)
            }
            "reset" => self.dispatch_onboarding_action(OnboardingAction::Reset, None),
            _ => {
                self.state.status = onboarding_usage();
                self.push_local_activity(
                    ActivityKind::Warning,
                    "onboarding",
                    t!("status.unknown_onboarding_command").into_owned(),
                    Some(onboarding_usage()),
                );
                self.open_menu(MenuId::from(crate::menu::registry::MENU_ONBOARD));
                None
            }
        }
    }

    fn dispatch_login_inline(&mut self, args: &str) -> Option<AppUiCommand> {
        let (verb, rest) = split_first_word(args);
        let rest = rest.trim();
        match verb {
            "" | "open" => {
                self.open_menu(MenuId::from(crate::menu::registry::MENU_LOGIN));
                None
            }
            "status" => Some(AppUiCommand::AuthStatus(Default::default())),
            "email" => {
                self.dispatch_onboarding_action(OnboardingAction::SetEmail(rest.to_owned()), None)
            }
            "code" | "otp" => {
                self.dispatch_onboarding_action(OnboardingAction::SetOtpCode(rest.to_owned()), None)
            }
            "send" | "send-code" => {
                if !rest.is_empty() {
                    self.dispatch_onboarding_action(
                        OnboardingAction::SetEmail(rest.to_owned()),
                        None,
                    );
                }
                self.dispatch_onboarding_action(OnboardingAction::SendCode, None)
            }
            "verify" => {
                if !rest.is_empty() {
                    self.dispatch_onboarding_action(
                        OnboardingAction::SetOtpCode(rest.to_owned()),
                        None,
                    );
                }
                self.dispatch_onboarding_action(OnboardingAction::VerifyCode, None)
            }
            "me" | "account" => Some(AppUiCommand::AuthMe(crate::model::AuthMeParams {
                token: self.state.onboarding.auth_token.clone(),
            })),
            "logout" => Some(AppUiCommand::AuthLogout(crate::model::AuthLogoutParams {
                token: self.state.onboarding.auth_token.clone(),
            })),
            _ => {
                self.state.status = login_usage();
                self.push_local_activity(
                    ActivityKind::Warning,
                    "login",
                    t!("status.unknown_login_command").into_owned(),
                    Some(login_usage()),
                );
                self.open_menu(MenuId::from(crate::menu::registry::MENU_LOGIN));
                None
            }
        }
    }

    fn dispatch_provider_inline(&mut self, args: &str) -> Option<AppUiCommand> {
        let (verb, rest) = split_first_word(args);
        let rest = rest.trim();
        match verb {
            "" | "open" => {
                self.open_model_config_surface();
                None
            }
            "catalog" | "refresh-catalog" => {
                self.dispatch_onboarding_action(OnboardingAction::RefreshCatalog, None)
            }
            "providers" | "list" => {
                self.dispatch_onboarding_action(OnboardingAction::RefreshProviders, None)
            }
            "select" => self.onboarding_select_inline(rest),
            "family" | "family-id" => self
                .dispatch_onboarding_action(OnboardingAction::SetFamilyId(rest.to_owned()), None),
            "model" | "model-id" => {
                self.dispatch_onboarding_action(OnboardingAction::SetModelId(rest.to_owned()), None)
            }
            "route" | "route-id" => {
                self.dispatch_onboarding_action(OnboardingAction::SetRouteId(rest.to_owned()), None)
            }
            "label" | "route-label" => self
                .dispatch_onboarding_action(OnboardingAction::SetRouteLabel(rest.to_owned()), None),
            "base-url" | "url" => {
                self.dispatch_onboarding_action(OnboardingAction::SetBaseUrl(rest.to_owned()), None)
            }
            "api-key-env" | "env" => self
                .dispatch_onboarding_action(OnboardingAction::SetApiKeyEnv(rest.to_owned()), None),
            "api-type" => {
                self.dispatch_onboarding_action(OnboardingAction::SetApiType(rest.to_owned()), None)
            }
            "key" | "api-key" => self.dispatch_onboarding_action(
                OnboardingAction::SetApiKey(SecretString::new(rest)),
                None,
            ),
            "clear-key" => self.dispatch_onboarding_action(OnboardingAction::ClearApiKey, None),
            "fetch-models" => self.dispatch_onboarding_action(OnboardingAction::FetchModels, None),
            "test" => self.dispatch_onboarding_action(OnboardingAction::TestProvider, None),
            "save" => self.dispatch_onboarding_action(OnboardingAction::SaveProvider, None),
            "fallback" | "save-fallback" | "add-fallback" => {
                self.dispatch_onboarding_action(OnboardingAction::SaveProviderFallback, None)
            }
            _ => {
                self.state.status = provider_usage();
                self.push_local_activity(
                    ActivityKind::Warning,
                    "provider",
                    t!("status.unknown_provider_command").into_owned(),
                    Some(provider_usage()),
                );
                self.open_model_config_surface();
                None
            }
        }
    }

    fn onboarding_select_inline(&mut self, args: &str) -> Option<AppUiCommand> {
        let parts = args.split_whitespace().collect::<Vec<_>>();
        if parts.len() < 3 {
            self.state.status = t!("status.usage_onboard_select").into_owned();
            return None;
        }
        let selection = LlmSelectionConfig {
            family_id: parts[0].to_owned(),
            model_id: parts[1].to_owned(),
            route: LlmRouteConfig {
                route_id: parts[2].to_owned(),
                label: None,
                base_url: parts.get(3).map(|value| (*value).to_owned()),
                api_key_env: parts.get(4).map(|value| (*value).to_owned()),
                api_type: Some("openai".into()),
            },
            ..LlmSelectionConfig::default()
        };
        self.dispatch_onboarding_action(
            OnboardingAction::SetProviderSelection(Box::new(selection)),
            None,
        )
    }

    fn mark_onboarding_provider_dirty(
        &mut self,
        message: impl Into<String>,
    ) -> Option<AppUiCommand> {
        self.state.onboarding.provider_tested = false;
        self.state.onboarding.provider_pending = None;
        self.state.onboarding.provider_save_target = None;
        // M22-E: any staged-input edit invalidates the last test
        // failure — the reason was tied to the old selection/key.
        self.state.onboarding.provider_test_failure_reason = None;
        let message = message.into();
        self.state.onboarding.last_message = Some(message.clone());
        self.state.status = message;
        self.refresh_active_menu_if_open();
        None
    }

    fn block_onboarding_provider_edit_if_pending(&mut self) -> bool {
        let Some(pending) = self.state.onboarding.provider_pending else {
            return false;
        };
        self.state.status = onboarding_pending_status(pending);
        self.refresh_active_menu_if_open();
        true
    }

    fn onboarding_send_code_command(&mut self) -> Option<AppUiCommand> {
        if self.local_profile_create_supported() {
            self.state.status = t!("status.local_onboarding_otp_send_hidden").into_owned();
            return None;
        }
        if !self.require_appui_method(crate::model::APPUI_METHOD_AUTH_SEND_CODE) {
            return None;
        }
        if !self.state.onboarding.has_email() {
            self.state.status = t!("status.onboarding_email_empty").into_owned();
            return None;
        }
        self.state.onboarding.last_message = Some(t!("status.sending_otp_code").into_owned());
        Some(AppUiCommand::AuthSendCode(AuthSendCodeParams {
            email: self.state.onboarding.email.clone(),
        }))
    }

    fn onboarding_verify_code_command(&mut self) -> Option<AppUiCommand> {
        if self.local_profile_create_supported() {
            self.state.status = t!("status.local_onboarding_otp_verify_hidden").into_owned();
            return None;
        }
        if !self.require_appui_method(crate::model::APPUI_METHOD_AUTH_VERIFY) {
            return None;
        }
        if !self.state.onboarding.has_email() || !self.state.onboarding.has_otp_code() {
            self.state.status = t!("status.onboarding_email_or_otp_empty").into_owned();
            return None;
        }
        self.state.onboarding.last_message = Some(t!("status.verifying_otp_code").into_owned());
        Some(AppUiCommand::AuthVerify(AuthVerifyParams {
            email: self.state.onboarding.email.clone(),
            code: self.state.onboarding.otp_code.clone(),
        }))
    }

    fn onboarding_create_local_profile_command(
        &mut self,
        open_session_after_create: bool,
    ) -> Option<AppUiCommand> {
        if !self.require_appui_method(crate::model::APPUI_METHOD_PROFILE_LOCAL_CREATE) {
            return None;
        }
        // M22-B: block overlapping local-profile creates. If a
        // create is already in flight, do NOT overwrite the
        // pending-username snapshot or fire another RPC — the late
        // response from the first request would otherwise be
        // attributed to the new snapshot, blaming the wrong
        // username, and the backend would receive a duplicate.
        if self.state.onboarding.local_profile_create_pending {
            self.state.status = t!("status.local_profile_create_in_progress").into_owned();
            return None;
        }
        // Phase 2: when the server advertises nameable profiles, the Profile
        // step is a single "Name this profile" prompt sent as `requested_id`;
        // otherwise fall back to the legacy name/username/email create so the
        // TUI keeps working against older servers.
        let use_requested_id = self.local_profile_requested_id_supported();
        // Client-side pre-flight validation catches obvious bad fields before a
        // backend round-trip; surfaces typed recovery instead of a generic
        // "incomplete" status. Each flow validates only the fields it sends.
        let validation = if use_requested_id {
            self.state.onboarding.validate_local_profile_requested_id()
        } else {
            self.state.onboarding.validate_local_profile()
        };
        if let Err(recovery) = validation {
            self.state.status = recovery.message.clone();
            self.state.onboarding.last_message = Some(recovery.message.clone());
            let focus_field = recovery.focus_field;
            self.state.onboarding.local_profile_recovery = Some(recovery);
            self.refresh_active_menu_if_open();
            // M22-B: drop the keyboard user onto the offending row so
            // they can edit it immediately — applies to both pre-flight
            // validation and server-side typed errors.
            self.focus_local_profile_field(focus_field);
            return None;
        }
        self.state.onboarding.open_session_after_profile_create = open_session_after_create;
        self.state.onboarding.local_profile_create_pending = true;
        // The collision-recovery snapshot names whichever id was submitted:
        // the requested profile id in the nameable flow, the username legacy.
        self.state.onboarding.local_profile_create_pending_username = Some(if use_requested_id {
            self.state.onboarding.effective_requested_id()
        } else {
            self.state.onboarding.username.clone()
        });
        self.state.onboarding.local_profile_recovery = None;
        self.state.onboarding.last_message = Some(t!("status.creating_local_profile").into_owned());
        // Only send `make_default` when the server advertises the feature and
        // the user toggled it on; otherwise omit it (older-server-compatible).
        let make_default = self.onboarding_make_default_flag();
        let params = if use_requested_id {
            // Send ONLY requested_id; leave name/username/email empty so the
            // server derives display metadata from the id. `skip_serializing_if`
            // keeps the other fields out of the way of the server's defaults.
            ProfileLocalCreateParams {
                requested_id: Some(self.state.onboarding.effective_requested_id()),
                make_default,
                ..ProfileLocalCreateParams::default()
            }
        } else {
            ProfileLocalCreateParams {
                requested_id: None,
                name: self.state.onboarding.name.clone(),
                username: self.state.onboarding.username.clone(),
                email: self.state.onboarding.email.clone(),
                make_default,
            }
        };
        Some(AppUiCommand::ProfileLocalCreate(params))
    }

    fn onboarding_refresh_catalog_command(&mut self) -> Option<AppUiCommand> {
        if !self.require_appui_method(crate::model::APPUI_METHOD_PROFILE_LLM_CATALOG) {
            return None;
        }
        Some(AppUiCommand::ProfileLlmCatalog(
            ProfileLlmCatalogParams::default(),
        ))
    }

    fn onboarding_refresh_providers_command(&mut self) -> Option<AppUiCommand> {
        if !self.require_appui_method(crate::model::APPUI_METHOD_MODEL_LIST) {
            return None;
        }
        Some(AppUiCommand::ProfileLlmList(ProfileLlmListParams {
            profile_id: self.current_profile_for_onboarding(),
        }))
    }

    /// Hydrate the wizard's saved-provider view from server truth: when a
    /// profile is resolved (or on an OUP v2 server whose solo profile lives in
    /// SQLite) and `profile_llm_state` is missing (or belongs to a different
    /// profile), fetch `profile/llm/list` so the provider-setup step shows
    /// what is already saved instead of "not set" — and so OUP v2 first-launch
    /// can auto-open a session when a primary provider is already configured.
    /// Quiet and idempotent — no status noise, no re-request once the state
    /// matches.
    fn onboarding_hydrate_saved_provider_command(&self) -> Option<AppUiCommand> {
        let supported = self
            .state
            .capabilities
            .as_ref()
            .is_some_and(|caps| caps.supports_method(crate::model::APPUI_METHOD_MODEL_LIST));
        if !supported {
            return None;
        }
        let profile_id = match self.current_profile_for_onboarding() {
            Some(profile_id) => Some(profile_id),
            None if self.is_oup_v2_server() => None,
            None => return None,
        };
        let stale = match profile_id.as_deref() {
            Some(profile_id) => self
                .state
                .profile_llm_state
                .as_ref()
                .is_none_or(|llm| llm.profile_id.as_deref() != Some(profile_id)),
            None => self.state.profile_llm_state.is_none(),
        };
        stale.then_some(AppUiCommand::ProfileLlmList(ProfileLlmListParams {
            profile_id,
        }))
    }

    /// On OUP v2 (`octos 3.0`), `launch/resolve` is absent and profiles/routes
    /// live in server-owned SQLite (`octos.db`). When first-launch onboarding
    /// hydrates `profile/llm/list` and discovers an already-configured primary
    /// provider, leave onboarding and open the profile's workspace session
    /// directly instead of trapping the user in the setup wizard.
    fn maybe_open_oup_v2_session_after_provider_hydration(&mut self) -> Option<AppUiCommand> {
        if !self.is_oup_v2_server()
            || !self.state.sessions.is_empty()
            || !self.active_menu_is_onboarding()
            || self.state.onboarding.creating_new_profile
            || self.state.onboarding.research_lane_intent
        {
            return None;
        }
        let llm_state = self.state.profile_llm_state.as_ref()?;
        llm_state.primary_provider()?;
        let profile_id = self
            .state
            .onboarding
            .effective_profile_id(None)
            .or_else(|| llm_state.profile_id.clone())?;
        self.close_all_menus();
        self.state.focus = FocusPane::Composer;
        self.open_resolved_launch_session(profile_id)
    }

    fn onboarding_fetch_models_command(&mut self) -> Option<AppUiCommand> {
        if !self.require_appui_method(crate::model::APPUI_METHOD_PROFILE_LLM_FETCH_MODELS) {
            return None;
        }
        if let Some(pending) = self.state.onboarding.provider_pending {
            self.state.status = onboarding_pending_status(pending);
            self.refresh_active_menu_if_open();
            return None;
        }
        let Some(params) = self
            .state
            .onboarding
            .build_fetch_models_params(self.current_profile_for_onboarding().as_deref())
        else {
            self.state.status = t!("status.onboarding_provider_route_incomplete").into_owned();
            return None;
        };
        Some(AppUiCommand::ProfileLlmFetchModels(params))
    }

    /// Gate every provider SAVE on a resolved profile id.
    ///
    /// `profile_id` is `skip_serializing_if = "Option::is_none"`, so an
    /// unresolved profile drops the field off the wire entirely. The server
    /// then defaults it to `MAIN_PROFILE_ID` (`_main`) — an id its own profile
    /// store cannot persist, because the slug validator accepts only
    /// `[a-z0-9-]` and the leading underscore fails it. The save comes back as
    /// `-32603 … profile ID must contain only lowercase letters, digits, and
    /// hyphens`, which names nothing the operator can act on, and onboarding is
    /// stuck: "Continue to Workspace" is gated on a saved provider.
    ///
    /// Test/fetch_models deliberately are NOT gated: they never reach the
    /// profile store, so they work unscoped and are useful before a profile
    /// exists.
    ///
    /// Presence is NOT sufficient. `profile/llm/list` reports the server's
    /// RUNTIME identity, so a response naming `_main` seeds the onboarding
    /// cache and `current_profile_for_onboarding` starts returning
    /// `Some("_main")`. That is a real thing to run under but not a persistable
    /// profile, and a write naming it fails the same slug validator as the
    /// omitted-field case. Gate on persistability at the write boundary.
    fn onboarding_profile_id_is_resolved(&mut self, profile_id: Option<&str>) -> bool {
        if profile_id.is_some_and(is_persistable_profile_id) {
            return true;
        }
        let message = t!("status.onboarding_profile_unresolved").into_owned();
        self.state.onboarding.last_message = Some(message.clone());
        self.state.status = message;
        self.refresh_active_menu_if_open();
        false
    }

    fn onboarding_save_provider_command(&mut self) -> Option<AppUiCommand> {
        // Route on the PERSISTENT lane intent: bare `/research add` sets
        // `research_lane_intent`, which survives staged-input edits (unlike the
        // transient provider_save_target). A lane save goes to
        // `profile/sub_providers/upsert`, not the profile's primary provider.
        if self.state.onboarding.research_lane_intent {
            return self.onboarding_save_research_lane_command();
        }
        if !self.require_appui_method(crate::model::APPUI_METHOD_PROFILE_LLM_UPSERT) {
            return None;
        }
        if let Some(pending) = self.state.onboarding.provider_pending {
            self.state.status = onboarding_pending_status(pending);
            self.refresh_active_menu_if_open();
            return None;
        }
        let current_profile = self.current_profile_for_onboarding();
        let Some(params) = self
            .state
            .onboarding
            .build_upsert_params(current_profile.as_deref())
        else {
            self.state.status = t!("status.onboarding_provider_selection_incomplete").into_owned();
            return None;
        };
        if !self.onboarding_profile_id_is_resolved(params.profile_id.as_deref()) {
            return None;
        }
        if let OnboardingKeyGate::Blocked(command) =
            self.onboarding_require_api_key("status.onboarding_api_key_empty_onboard")
        {
            return command.map(|command| *command);
        }
        self.state.onboarding.last_message = Some(t!("status.saving_provider").into_owned());
        self.state.onboarding.provider_pending = Some(OnboardingProviderPending::Save);
        self.state.onboarding.provider_save_target = Some(OnboardingProviderSaveTarget::Primary);
        self.state.status = t!("status.saving_provider_config").into_owned();
        self.refresh_active_menu_if_open();
        Some(AppUiCommand::ProfileLlmUpsert(params))
    }

    /// Save the wizard's staged provider as a research sub-provider lane (the
    /// `/research` add flow). Validates the staged selection, then opens the
    /// lane-KEY picker (`MENU_RESEARCH_LANE_KEY`) instead of dispatching: the
    /// deep_research palette requests lanes by the literal keys
    /// `cheap`/`strong`, so the user must land the save on one of those — a
    /// family-id key would produce a lane the router never selects (PR384
    /// review P1-b). The picker row fires [`Self::dispatch_save_research_lane_as`].
    fn onboarding_save_research_lane_command(&mut self) -> Option<AppUiCommand> {
        if !self.require_appui_method(crate::model::APPUI_METHOD_PROFILE_SUB_PROVIDERS_UPSERT) {
            return None;
        }
        if let Some(pending) = self.state.onboarding.provider_pending {
            self.state.status = onboarding_pending_status(pending);
            self.refresh_active_menu_if_open();
            return None;
        }
        let profile_id = self.active_profile_id();
        // Codex PR384 review (F3): use the RESOLVED active profile directly, not
        // `effective_profile_id` (which prefers a stale `onboarding.profile_id`).
        // Refuse to save when no active profile is resolved rather than silently
        // targeting the server default.
        if profile_id.is_none() {
            self.state.status = t!("status.research_profile_unresolved").into_owned();
            return None;
        }
        // Validate the staged selection BEFORE the picker so it never opens on
        // an incomplete wizard (the key itself is chosen in the picker).
        if self
            .state
            .onboarding
            .build_research_lane_params(profile_id.as_deref(), "cheap")
            .is_none()
        {
            self.state.status = t!("status.onboarding_provider_selection_incomplete").into_owned();
            return None;
        }
        self.open_menu(MenuId::from(crate::menu::registry::MENU_RESEARCH_LANE_KEY));
        None
    }

    /// `MENU_RESEARCH_LANE_KEY` row fired: dispatch the staged wizard selection
    /// as the research lane `key` ("cheap"/"strong"). Re-runs the save gates —
    /// the picker sat open, so re-checking costs nothing and keeps this path
    /// safe even if a future surface reaches it directly.
    fn dispatch_save_research_lane_as(&mut self, key: &str) -> Option<AppUiCommand> {
        if !self.require_appui_method(crate::model::APPUI_METHOD_PROFILE_SUB_PROVIDERS_UPSERT) {
            return None;
        }
        if let Some(pending) = self.state.onboarding.provider_pending {
            self.state.status = onboarding_pending_status(pending);
            self.refresh_active_menu_if_open();
            return None;
        }
        let profile_id = self.active_profile_id();
        if profile_id.is_none() {
            self.state.status = t!("status.research_profile_unresolved").into_owned();
            return None;
        }
        let Some(params) = self
            .state
            .onboarding
            .build_research_lane_params(profile_id.as_deref(), key)
        else {
            self.state.status = t!("status.onboarding_provider_selection_incomplete").into_owned();
            return None;
        };
        // `profile/sub_providers/upsert` resolves its profile through the same
        // server-side `_main` default and ends in the same `save_with_merge`,
        // so an unresolved profile fails identically here.
        if !self.onboarding_profile_id_is_resolved(params.profile_id.as_deref()) {
            return None;
        }
        // Pop the picker so the wizard beneath shows the pending save spinner.
        self.close_menu();
        self.state.onboarding.last_message = Some(t!("status.saving_provider").into_owned());
        self.state.onboarding.provider_pending = Some(OnboardingProviderPending::Save);
        self.state.onboarding.provider_save_target =
            Some(OnboardingProviderSaveTarget::ResearchLane);
        self.state.onboarding.pending_research_lane_key = Some(params.sub_provider.key.clone());
        self.state.status = t!("status.saving_provider_config").into_owned();
        self.refresh_active_menu_if_open();
        Some(AppUiCommand::ProfileSubProvidersUpsert(params))
    }

    fn onboarding_save_provider_fallback_command(&mut self) -> Option<AppUiCommand> {
        if !self.require_appui_method(crate::model::APPUI_METHOD_PROFILE_LLM_UPSERT) {
            return None;
        }
        if let Some(pending) = self.state.onboarding.provider_pending {
            self.state.status = onboarding_pending_status(pending);
            self.refresh_active_menu_if_open();
            return None;
        }
        let current_profile = self.current_profile_for_onboarding();
        let Some(params) = self
            .state
            .onboarding
            .build_fallback_upsert_params(current_profile.as_deref())
        else {
            self.state.status = t!("status.onboarding_fallback_selection_incomplete").into_owned();
            return None;
        };
        if !self.onboarding_profile_id_is_resolved(params.profile_id.as_deref()) {
            return None;
        }
        if let OnboardingKeyGate::Blocked(command) =
            self.onboarding_require_api_key("status.onboarding_api_key_empty_provider")
        {
            return command.map(|command| *command);
        }
        self.state.onboarding.last_message =
            Some(t!("status.saving_fallback_provider").into_owned());
        self.state.onboarding.provider_pending = Some(OnboardingProviderPending::Save);
        self.state.onboarding.provider_save_target = Some(OnboardingProviderSaveTarget::Fallback);
        self.state.status = t!("status.saving_fallback_provider_config").into_owned();
        self.refresh_active_menu_if_open();
        Some(AppUiCommand::ProfileLlmUpsert(params))
    }

    /// Whether the family currently selected in onboarding is keyless per the
    /// fetched provider catalog (empty key-env — local/ollama/vllm), with the
    /// staged route's own key-env overriding toward keyed. Gates that
    /// normally require an API key are skipped for these selections.
    fn onboarding_selected_family_is_keyless(&self) -> bool {
        self.state
            .onboarding
            .selection_is_keyless(self.state.profile_llm_catalog.as_ref())
    }

    /// The single key-satisfaction predicate for onboarding dispatch gates:
    /// a non-empty key is staged, or the selection is catalog-keyless.
    fn onboarding_api_key_satisfied(&self) -> bool {
        self.state.onboarding.has_api_key() || self.onboarding_selected_family_is_keyless()
    }

    /// Shared empty-key gate for the test/save commands. When no key is staged
    /// and the catalog was never fetched (command-driven flows skip the menu
    /// auto-fetch), the selection might be keyless — fetch the catalog and say
    /// so instead of mis-reporting "API key is empty" (adversarial pass,
    /// octoscode#562). `Blocked(Some(cmd))` = dispatch `cmd` (the fetch).
    fn onboarding_require_api_key(&mut self, empty_status: &str) -> OnboardingKeyGate {
        if self.onboarding_api_key_satisfied() {
            return OnboardingKeyGate::Satisfied;
        }
        if self.state.profile_llm_catalog.is_none() && self.profile_llm_catalog_supported() {
            self.state.status = t!("status.onboarding_loading_catalog").into_owned();
            self.refresh_active_menu_if_open();
            return OnboardingKeyGate::Blocked(Some(Box::new(AppUiCommand::ProfileLlmCatalog(
                ProfileLlmCatalogParams::default(),
            ))));
        }
        self.state.status = t!(empty_status).into_owned();
        OnboardingKeyGate::Blocked(None)
    }

    fn onboarding_test_provider_command(&mut self) -> Option<AppUiCommand> {
        if !self.require_appui_method(crate::model::APPUI_METHOD_PROFILE_LLM_TEST) {
            return None;
        }
        if let Some(pending) = self.state.onboarding.provider_pending {
            self.state.status = onboarding_pending_status(pending);
            self.refresh_active_menu_if_open();
            return None;
        }
        let current_profile = self.current_profile_for_onboarding();
        let Some(params) = self
            .state
            .onboarding
            .build_test_params(current_profile.as_deref())
        else {
            self.state.status = t!("status.onboarding_provider_selection_incomplete").into_owned();
            return None;
        };
        if let OnboardingKeyGate::Blocked(command) =
            self.onboarding_require_api_key("status.onboarding_api_key_empty_onboard")
        {
            return command.map(|command| *command);
        }
        self.state.onboarding.last_message = Some(t!("status.testing_provider").into_owned());
        self.state.onboarding.provider_pending = Some(OnboardingProviderPending::Test);
        self.state.status = t!("status.testing_provider_connection").into_owned();
        self.refresh_active_menu_if_open();
        Some(AppUiCommand::ProfileLlmTest(params))
    }

    fn onboarding_finish_command(&mut self) -> Option<AppUiCommand> {
        if let Some(pending) = self.state.onboarding.provider_pending {
            self.state.status = onboarding_pending_status(pending);
            self.refresh_active_menu_if_open();
            return None;
        }
        if self.local_profile_create_supported()
            && self.state.onboarding.profile_id.is_none()
            && !self.state.onboarding.local_profile_created
            && self.state.onboarding.local_profile_ready()
        {
            return self.onboarding_create_local_profile_command(true);
        }

        let Some(profile_id) = self.current_profile_for_onboarding() else {
            if self.local_profile_create_supported() {
                return self.onboarding_create_local_profile_command(true);
            }
            self.state.status = t!("status.cannot_open_profile_unresolved").into_owned();
            return None;
        };
        if let Some(reason) = self.open_session_provider_block_reason(&profile_id) {
            self.state.status = reason;
            self.refresh_active_menu_if_open();
            return None;
        }
        // M22-C: refuse `session/open` unless the workspace is
        // validated. If the user has not yet pressed
        // `/onboard workspace-validate`, kick off the probe here so
        // pressing finish is enough — otherwise the user would have
        // to type two commands for the happy path.
        if self.state.onboarding.workspace_validation.is_unvalidated() {
            self.onboarding_validate_workspace();
        }
        if !self.state.onboarding.workspace_ready_for_finish() {
            let reason = match &self.state.onboarding.workspace_validation {
                crate::model::OnboardingWorkspaceValidation::Invalid { reason } => {
                    t!("status.cannot_open_workspace_invalid", reason = reason).into_owned()
                }
                crate::model::OnboardingWorkspaceValidation::Validating => {
                    t!("status.workspace_validation_in_progress").into_owned()
                }
                _ => t!("status.cannot_open_workspace_not_validated").into_owned(),
            };
            self.state.status = reason;
            self.refresh_active_menu_if_open();
            return None;
        }
        // M22-C: promote the validated CANONICAL path (not the raw
        // candidate) so `session/open` sends exactly what the probe
        // verified. A user typing `/onboard workspace .` would
        // otherwise have the raw "." reach the server even though
        // the probe canonicalised it — breaking the validation
        // boundary.
        if let crate::model::OnboardingWorkspaceValidation::Valid { canonical, .. } =
            &self.state.onboarding.workspace_validation
        {
            self.state.workspace.root = canonical.clone();
        }
        let topic = self.workspace_launch_topic();
        let session_id =
            octos_core::SessionKey::with_profile_topic(&profile_id, "local", "tui", topic);
        self.state.status = t!("status.opening_coding_session", profile = profile_id).into_owned();
        Some(AppUiCommand::OpenSession(SessionOpenParams {
            client_commands: None,
            session_id,
            topic: None,
            profile_id: Some(profile_id),
            cwd: onboarding_workspace_cwd(&self.state.workspace.root),
            sandbox: None,
            after: None,
            session_ref: None,
            work_mode: None,
        }))
    }

    /// M22-C: true when the Octos UI target is a non-local network
    /// transport (e.g. `wss://remote.example/...`). Local stdio
    /// and `ws://localhost` are treated as same-host, so the
    /// filesystem probe is meaningful.
    fn is_remote_transport_target(&self) -> bool {
        let target = match self.state.target.as_deref() {
            Some(value) => value,
            None => return false,
        };
        if target.starts_with("stdio:") || target == "stdio" {
            return false;
        }
        if let Some(rest) = target
            .strip_prefix("ws://")
            .or_else(|| target.strip_prefix("wss://"))
        {
            // host:port/... — extract the host part.
            let host = rest.split([':', '/']).next().unwrap_or("");
            return !matches!(host, "" | "localhost" | "127.0.0.1" | "::1" | "[::1]");
        }
        false
    }

    /// M22-C: workspace probe used when the TUI is transport-local
    /// (stdio or local `ws://localhost`). Remote-only transports
    /// put the workspace on the SERVER host, so the client cannot
    /// stat it; in that case the probe falls back to a shape-only
    /// `Valid` status and trusts the server to validate on
    /// `session/open`. When the backend gains a `workspace/probe`
    /// RPC (out of scope per slice-0), the caller can swap this
    /// for an outbound command and keep the same
    /// `OnboardingWorkspaceValidation` consumer.
    fn onboarding_validate_workspace(&mut self) {
        let active = self.state.workspace.root.clone();
        let raw_target = self.state.onboarding.workspace_target(&active).to_owned();
        // M22-C: a stdio launch label like
        // `stdio:octos serve --stdio --cwd /tmp/project` carries
        // the cwd inside the command string. Run the existing
        // extractor first so the user does not have to retype.
        let target = onboarding_workspace_cwd(&raw_target).unwrap_or_else(|| raw_target.clone());
        if target.is_empty()
            || target == "unknown"
            || target == "not supplied"
            || target == "stdio"
            || target.starts_with("ws://")
            || target.starts_with("wss://")
        {
            self.state.onboarding.workspace_validation =
                crate::model::OnboardingWorkspaceValidation::Invalid {
                    reason: t!("status.no_usable_workspace_cwd", target = raw_target).into_owned(),
                };
            self.state.status = t!("status.workspace_cwd_invalid").into_owned();
            self.refresh_active_menu_if_open();
            return;
        }
        // M22-C: remote-only transports (non-local WebSocket) put
        // the workspace on the SERVER host. Skip the client
        // filesystem probe and trust that the server will validate
        // on `session/open` — but still record a typed `Valid`
        // status with the staged path so finish is unblocked and
        // the user can see what cwd will be sent.
        if self.is_remote_transport_target() {
            self.state.onboarding.workspace_validation =
                crate::model::OnboardingWorkspaceValidation::Valid {
                    canonical: target.clone(),
                    writable: true,
                    has_workspace_toml: false,
                };
            self.state.status = t!("status.workspace_staged_remote", target = target).into_owned();
            self.refresh_active_menu_if_open();
            return;
        }
        let path = std::path::PathBuf::from(&target);
        let metadata = match std::fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(err) => {
                self.state.onboarding.workspace_validation =
                    crate::model::OnboardingWorkspaceValidation::Invalid {
                        reason: t!("status.path_not_accessible", target = target, err = err)
                            .into_owned(),
                    };
                self.state.status =
                    t!("status.workspace_not_accessible", target = target).into_owned();
                self.refresh_active_menu_if_open();
                return;
            }
        };
        if !metadata.is_dir() {
            self.state.onboarding.workspace_validation =
                crate::model::OnboardingWorkspaceValidation::Invalid {
                    reason: t!("status.path_not_directory", target = target).into_owned(),
                };
            self.state.status = t!("status.workspace_not_directory", target = target).into_owned();
            self.refresh_active_menu_if_open();
            return;
        }
        let canonical_path = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        let canonical = canonical_path.to_string_lossy().into_owned();
        // Reject filesystem roots structurally instead of comparing with `/`:
        // Windows canonicalizes a drive root to a path such as `\\?\C:\`.
        // The backend will re-validate, but the TUI should reject this broad
        // scope up front on every supported platform.
        if canonical_path.as_os_str().is_empty() || canonical_path.parent().is_none() {
            self.state.onboarding.workspace_validation =
                crate::model::OnboardingWorkspaceValidation::Invalid {
                    reason: t!("status.workspace_cannot_be_root").into_owned(),
                };
            self.state.status = t!("status.workspace_cannot_be_root_status").into_owned();
            self.refresh_active_menu_if_open();
            return;
        }
        let writable = !metadata.permissions().readonly();
        let has_workspace_toml = path.join(".octos-workspace.toml").is_file();
        self.state.onboarding.workspace_validation =
            crate::model::OnboardingWorkspaceValidation::Valid {
                canonical: canonical.clone(),
                writable,
                has_workspace_toml,
            };
        let writable_label = if writable {
            t!("status.workspace_writable").into_owned()
        } else {
            t!("status.workspace_read_only").into_owned()
        };
        let toml_label = if has_workspace_toml {
            t!("status.workspace_has_toml").into_owned()
        } else {
            String::new()
        };
        self.state.status = t!(
            "status.workspace_ok",
            canonical = canonical,
            writable = writable_label,
            toml = toml_label
        )
        .into_owned();
        self.refresh_active_menu_if_open();
    }

    /// True when `id` is the profile of ANY open session — not just the active
    /// one. Sessions accumulate across profile switches ("Open a session here"
    /// pushes a new one and leaves the previous open), and the backend may still
    /// have them loaded, so deleting the profile of ANY of them would pull its
    /// on-disk data out from under a live session. Narrow per session: the
    /// runtime status's profile, falling back to the session's own profile id
    /// (NOT the broad loaded-data resolver).
    fn profile_has_open_session(&self, id: &str) -> bool {
        self.state.sessions.iter().any(|session| {
            let profile = self
                .state
                .runtime_status_for(&session.id)
                .and_then(|status| status.profile_id.as_deref())
                .or(session.profile_id.as_deref());
            profile == Some(id)
        })
    }

    fn current_profile_for_onboarding(&self) -> Option<String> {
        let runtime_profile = self.active_session().and_then(|session| {
            self.state
                .runtime_status_for(&session.id)
                .and_then(|status| status.profile_id.as_deref())
                .or(session.profile_id.as_deref())
        });
        self.state
            .onboarding
            .effective_profile_id(runtime_profile)
            .or_else(|| {
                self.state
                    .profile_llm_state
                    .as_ref()
                    .and_then(|state| non_empty_string(state.profile_id.as_deref()?.to_owned()))
            })
            .or_else(|| {
                self.state
                    .profile_skills
                    .as_ref()
                    .and_then(|state| non_empty_string(state.profile_id.as_deref()?.to_owned()))
            })
            .or_else(|| {
                self.state
                    .profile_skill_registry
                    .as_ref()
                    .and_then(|state| non_empty_string(state.profile_id.as_deref()?.to_owned()))
            })
    }

    /// The profile the ACTIVE session runs under: runtime status first, then the
    /// session record, then the onboarding/llm/skills caches. This is the single
    /// source of truth for "which profile do config mutations target".
    ///
    /// It MUST stay identical to the menu snapshot's `current_profile`
    /// (`menu_app_snapshot`) — the `/research` dispatcher resolves the target this
    /// way and the menu resolves it that way, and if the two diverged an inline
    /// `/research rm` and a menu Refresh could hit different profiles. (This is the
    /// owned-`String` twin; the snapshot needs a borrow, which is why the logic is
    /// mirrored rather than shared.) It deliberately does NOT consult
    /// `current_profile_for_onboarding`, which prefers the onboarding profile over
    /// the active session.
    fn active_profile_id(&self) -> Option<String> {
        let selected_session = self.state.active_session();
        let runtime_status =
            selected_session.and_then(|session| self.state.runtime_status_for(&session.id));
        runtime_status
            .and_then(|status| {
                status.profile_id.as_deref().or_else(|| {
                    status
                        .runtime_policy_stamp
                        .as_ref()
                        .and_then(|stamp| stamp.profile_id.as_deref())
                })
            })
            .or_else(|| selected_session.and_then(|session| session.profile_id.as_deref()))
            .or(self.state.onboarding.profile_id.as_deref())
            .or_else(|| {
                self.state
                    .profile_llm_state
                    .as_ref()
                    .and_then(|state| state.profile_id.as_deref())
            })
            .or_else(|| {
                self.state
                    .profile_skills
                    .as_ref()
                    .and_then(|state| state.profile_id.as_deref())
            })
            .map(str::to_owned)
    }

    fn open_session_provider_block_reason(&self, profile_id: &str) -> Option<String> {
        if let Some(pending) = self.state.onboarding.provider_pending {
            return Some(onboarding_pending_status(pending));
        }
        if self.profile_has_saved_primary_provider(profile_id) {
            return None;
        }
        Some(t!("status.cannot_open_save_primary_first").into_owned())
    }

    fn profile_has_saved_primary_provider(&self, profile_id: &str) -> bool {
        self.state.onboarding.provider_saved
            || self
                .state
                .profile_llm_state
                .as_ref()
                .filter(|state| {
                    state
                        .profile_id
                        .as_deref()
                        .is_none_or(|state_profile| state_profile == profile_id)
                })
                .and_then(|state| state.primary_provider())
                // key_satisfied, not has_api_key: a rehydrated keyless
                // primary (local/ollama/vllm) publishes has_api_key=false and
                // must still unblock session open after a TUI restart
                // (red-team pass, octoscode#562).
                .is_some_and(|provider| provider.key_satisfied())
    }

    fn local_profile_create_supported(&self) -> bool {
        self.state
            .capabilities
            .as_ref()
            .is_some_and(|capabilities| {
                capabilities.supports_method(crate::model::APPUI_METHOD_PROFILE_LOCAL_CREATE)
            })
    }

    /// Phase 2 capability negotiation: `true` only when the connected server
    /// advertises the nameable-profiles feature. Gates the slimmed single-prompt
    /// Profile step + the `requested_id` wire field; when `false` the TUI keeps
    /// the legacy name/username/email create so it works against older servers.
    fn local_profile_requested_id_supported(&self) -> bool {
        self.state
            .capabilities
            .as_ref()
            .is_some_and(|capabilities| {
                capabilities.supports_feature(
                    crate::model::APPUI_FEATURE_PROFILE_LOCAL_CREATE_REQUESTED_ID_V1,
                )
            })
    }

    fn local_profile_make_default_supported(&self) -> bool {
        self.state
            .capabilities
            .as_ref()
            .is_some_and(|capabilities| {
                capabilities
                    .supports_feature(crate::model::APPUI_FEATURE_PROFILE_LOCAL_CREATE_DEFAULT_V1)
            })
    }

    /// The `make_default` flag to send on `profile/local/create`: `Some(true)`
    /// only when the server supports the feature AND the user toggled it on;
    /// `None` otherwise so the wire stays minimal and older-server-compatible.
    fn onboarding_make_default_flag(&self) -> Option<bool> {
        (self.local_profile_make_default_supported() && self.state.onboarding.make_default)
            .then_some(true)
    }

    fn profile_llm_catalog_supported(&self) -> bool {
        self.state
            .capabilities
            .as_ref()
            .is_some_and(|capabilities| {
                capabilities.supports_method(crate::model::APPUI_METHOD_PROFILE_LLM_CATALOG)
            })
    }

    fn active_menu_id_is(&self, id: &str) -> bool {
        self.state
            .menu_stack
            .active()
            .is_some_and(|frame| frame.id.as_str() == id)
    }

    /// True when the onboarding wizard root is anywhere on the menu stack —
    /// the family/model/route chain uses this to decide where a route pick
    /// should land: back on the wizard's provider step (`MENU_ONBOARD`), or on
    /// the mid-session `MENU_MODEL_CONFIG` surface when the chain was entered
    /// from `/model` → "Add a model" (no wizard beneath it).
    fn menu_stack_contains_onboard(&self) -> bool {
        self.state
            .menu_stack
            .path()
            .iter()
            .any(|id| id.as_str() == crate::menu::registry::MENU_ONBOARD)
    }

    /// Open the mid-session staged model-config surface as `[model,
    /// model-config]` so Esc pops back to the `/model` list. Entry point for
    /// the (menu-hidden) `/add-model` command and its inline open/unknown
    /// verbs; the `/model` → "Add a model" row reaches the same surface via
    /// the family→model→route chain (whose route pick also lands here).
    fn open_model_config_surface(&mut self) {
        // `/model` → Add a model / `/add-model` is a PROVIDER save flow: a
        // research-lane intent left over from an abandoned `/research add`
        // must not hijack this surface's Save into a lane upsert (PR384
        // review P1-a — same stale-intent class as `creating_new_profile`).
        self.state.onboarding.research_lane_intent = false;
        // The mid-session surface operates on the ACTIVE session's profile. A
        // staged wizard `profile_id` left over from an earlier create/onboard
        // outranks `current_profile` in `effective_profile_id`, so Test/Save
        // would carry a profile the connection is NOT authenticated for and
        // the server rejects with `auth_scope_violation` ("profile_id is
        // outside the authenticated profile" — mini4). Align it on entry.
        if let Some(active) = self.active_session_profile_id() {
            let staged = self.state.onboarding.profile_id.as_deref();
            if staged.is_some_and(|staged| staged != active.as_str()) {
                self.state.onboarding.profile_id = Some(active);
            }
        }
        self.close_all_menus();
        self.open_menu(MenuId::from(crate::menu::registry::MENU_MODEL));
        self.open_menu(MenuId::from(crate::menu::registry::MENU_MODEL_CONFIG));
    }

    /// True when any onboarding wizard menu (welcome / provider setup / its
    /// family/model/route children) is the active surface. Used to decide
    /// whether opening a session should tear the wizard down (issue #4).
    fn active_menu_is_onboarding(&self) -> bool {
        self.state.menu_stack.active().is_some_and(|frame| {
            matches!(
                frame.id.as_str(),
                crate::menu::registry::MENU_ONBOARD
                    | crate::menu::registry::MENU_PROFILE_PICKER
                    | crate::menu::registry::MENU_ONBOARD_FAMILY
                    | crate::menu::registry::MENU_ONBOARD_MODEL
                    | crate::menu::registry::MENU_ONBOARD_ROUTE
                    // UX2 B.2: Activate now lives on the workspace step screen,
                    // so pressing it there must also tear the wizard down (drop
                    // the user into the coding surface), not leave the workspace
                    // menu stacked over the chat.
                    | crate::menu::registry::MENU_ONBOARD_WORKSPACE
                    // Model A launch-flow terminal screen (launch instructions):
                    // treated as onboarding so Esc/Exit tears the wizard down.
                    | crate::menu::registry::MENU_ONBOARD_DONE
            )
        })
    }

    fn require_appui_method(&mut self, method: &'static str) -> bool {
        if self
            .state
            .capabilities
            .as_ref()
            .is_some_and(|capabilities| capabilities.supports_method(method))
        {
            return true;
        }
        self.state.status = t!("status.appui_method_not_advertised", method = method).into_owned();
        false
    }

    /// Gate a capability-negotiated AppUI *feature* (vs. a JSON-RPC method).
    /// Returns `true` when the backend advertised it; otherwise sets a status
    /// line explaining it isn't available and returns `false`.
    fn require_appui_feature(&mut self, feature: &'static str) -> bool {
        if self
            .state
            .capabilities
            .as_ref()
            .is_some_and(|capabilities| capabilities.supports_feature(feature))
        {
            return true;
        }
        self.state.status =
            t!("status.appui_feature_not_advertised", feature = feature).into_owned();
        false
    }

    fn require_mutating_appui_method(&mut self, method: &'static str) -> bool {
        // #488: a focused peer is a read-only WATCH surface — every
        // server-mutating command (`/agents spawn`, `/review`, `/goal`,
        // `/loop`, `/gather`, …) is refused with the same message.
        if self.state.focused_session_is_peer() {
            self.state.status = t!("status.peer_session_read_only").into_owned();
            return false;
        }
        if self.state.readonly {
            self.state.status = t!("status.readonly_method_disabled", method = method).into_owned();
            return false;
        }
        self.require_appui_method(method)
    }

    pub fn open_menu(&mut self, id: MenuId) {
        self.state.menu_stack.open(id);
        self.refresh_active_menu();
        // A freshly opened menu defaults its cursor to index 0, but that row can
        // be a non-selectable status/instruction line (e.g. the onboarding
        // "done" screen leads with a relaunch hint). Advance to the first
        // selectable row so the cursor never starts parked on a dead row.
        let len = active_menu_item_len(self.state.active_menu.as_ref());
        if len > 0 && !active_menu_index_selectable(self.state.active_menu.as_ref(), 0) {
            if let Some(first) =
                (0..len).find(|&i| active_menu_index_selectable(self.state.active_menu.as_ref(), i))
            {
                if let Some(frame) = self.state.menu_stack.active_mut() {
                    frame.selected_index = first;
                }
            }
        }
        if let Some(frame) = self.state.menu_stack.active() {
            self.state.status = t!("status.menu_label", id = frame.id.to_string()).into_owned();
        }
    }

    pub fn close_menu(&mut self) -> bool {
        if self.state.menu_stack.close().is_some() {
            self.refresh_active_menu();
            if let Some(frame) = self.state.menu_stack.active() {
                self.state.status = t!("status.menu_label", id = frame.id.to_string()).into_owned();
            }
            // The stack may just have emptied — apply a restore whose
            // terminal was deferred by the open menu.
            self.apply_settled_interrupt_restore_after_menu_close();
            self.clear_research_lane_intent_if_wizard_closed();
            return true;
        }
        false
    }

    /// The research-lane intent (bare `/research add`) lives exactly as long
    /// as the wizard surface it was set for: once `MENU_ONBOARD` is no longer
    /// anywhere in the menu stack, the flow was abandoned and the intent must
    /// die with it — otherwise a LATER `/model` → Add-model Save would be
    /// silently rerouted into a lane upsert (PR384 review P1-a; the same
    /// Esc-lifecycle rule `creating_new_profile` follows). Child menus (family
    /// / model / route pickers, the lane-key picker) stack OVER `MENU_ONBOARD`,
    /// so popping one keeps the intent alive.
    fn clear_research_lane_intent_if_wizard_closed(&mut self) {
        if self.state.onboarding.research_lane_intent
            && !self
                .state
                .menu_stack
                .frames()
                .iter()
                .any(|frame| frame.id.as_str() == crate::menu::registry::MENU_ONBOARD)
        {
            self.state.onboarding.research_lane_intent = false;
        }
    }

    /// Rebuild the wizard root after a staged-chain edit (route / family pick)
    /// WITHOUT tripping [`Self::clear_research_lane_intent_if_wizard_closed`].
    /// `close_all_menus` empties the stack — momentarily removing `MENU_ONBOARD`
    /// — which the abandon-guard reads as "wizard abandoned" and clears the
    /// research-lane intent mid-flight. That silently rerouted a `/research add`
    /// Save from the sub-provider LANE upsert down to the profile's PRIMARY
    /// `profile/llm/upsert`, so a wizard-added lane never persisted as a lane
    /// (it showed as "No research lanes configured" and never opened the
    /// cheap/strong picker). Capture the intent across the transient collapse
    /// and restore it; real abandon-detection (Esc / genuine close) still runs
    /// on the guard's own paths.
    fn reopen_onboard_root_preserving_lane_intent(&mut self) {
        let lane_intent = self.state.onboarding.research_lane_intent;
        self.close_all_menus();
        self.open_menu(MenuId::from(crate::menu::registry::MENU_ONBOARD));
        self.state.onboarding.research_lane_intent = lane_intent;
    }

    /// True while the first-launch onboarding wizard is still in progress: the
    /// wizard auto-opens only when there is no session yet, and finishing it
    /// opens a profile-scoped session. So "no session" == "onboarding not yet
    /// complete" for the purpose of the Esc trap below.
    fn onboarding_in_progress(&self) -> bool {
        self.state.sessions.is_empty()
    }

    /// Handle Esc on the active menu. Mirrors `close_menu` for every menu EXCEPT
    /// the *root* onboarding step (`MENU_ONBOARD`) while onboarding is still in
    /// progress: that wizard is only ever auto-opened on first launch (issue #5),
    /// so closing it would strand the user with no way back. Esc on a child
    /// onboarding step (family/model/route/workspace) still pops back to the
    /// parent wizard step — that is just `close_menu`. Returns true when a menu
    /// was actually closed.
    pub fn handle_menu_escape(&mut self) -> bool {
        if self.onboarding_in_progress()
            && (self.active_menu_id_is(crate::menu::registry::MENU_ONBOARD)
                || self.active_menu_id_is(crate::menu::registry::MENU_PROFILE_PICKER))
        {
            // No-op: keep the root onboarding wizard / startup profile picker
            // open. Both auto-open on first launch, so closing them would strand
            // the user on a blank screen; each offers explicit Exit rows.
            return false;
        }
        self.close_menu()
    }

    pub fn close_all_menus(&mut self) -> bool {
        if self.state.menu_stack.is_empty() {
            return false;
        }
        self.state.menu_stack.close_all();
        self.state.active_menu = None;
        // Apply a restore whose terminal was deferred by the open menu.
        self.apply_settled_interrupt_restore_after_menu_close();
        self.clear_research_lane_intent_if_wizard_closed();
        true
    }

    pub fn select_next_menu_item(&mut self) -> bool {
        let Some(frame) = self.state.menu_stack.active_mut() else {
            return false;
        };
        let len = active_menu_item_len(self.state.active_menu.as_ref());
        if len == 0 {
            return true;
        }
        let mut candidate = (frame.selected_index + 1) % len;
        let mut found = None;
        for _ in 0..len {
            if active_menu_index_selectable(self.state.active_menu.as_ref(), candidate) {
                found = Some(candidate);
                break;
            }
            candidate = (candidate + 1) % len;
        }
        // Only move focus if a selectable row exists; an all-non-selectable
        // menu leaves the cursor put rather than landing on a divider.
        if let (Some(next), Some(frame)) = (found, self.state.menu_stack.active_mut()) {
            frame.selected_index = next;
        }
        self.refresh_active_menu();
        true
    }

    pub fn select_prev_menu_item(&mut self) -> bool {
        let Some(frame) = self.state.menu_stack.active_mut() else {
            return false;
        };
        let len = active_menu_item_len(self.state.active_menu.as_ref());
        if len == 0 {
            return true;
        }
        let mut candidate = if frame.selected_index == 0 {
            len - 1
        } else {
            frame.selected_index - 1
        };
        let mut found = None;
        for _ in 0..len {
            if active_menu_index_selectable(self.state.active_menu.as_ref(), candidate) {
                found = Some(candidate);
                break;
            }
            candidate = if candidate == 0 {
                len - 1
            } else {
                candidate - 1
            };
        }
        if let (Some(prev), Some(frame)) = (found, self.state.menu_stack.active_mut()) {
            frame.selected_index = prev;
        }
        self.refresh_active_menu();
        true
    }

    fn advance_active_menu_selection(&mut self) -> bool {
        let len = active_menu_item_len(self.state.active_menu.as_ref());
        let Some(frame) = self.state.menu_stack.active_mut() else {
            return false;
        };
        if len == 0 {
            return false;
        }
        let next_index = (frame.selected_index + 1).min(len.saturating_sub(1));
        if next_index == frame.selected_index {
            return false;
        }
        frame.selected_index = next_index;
        self.refresh_active_menu();
        true
    }

    fn select_active_menu_item_by_id(&mut self, item_id: &str) -> bool {
        let Some(index) = self.state.active_menu.as_ref().and_then(|menu| match menu {
            MenuBuildResult::Ready(spec) => spec.items.iter().position(|item| item.id == item_id),
            MenuBuildResult::Loading(_)
            | MenuBuildResult::Unavailable(_)
            | MenuBuildResult::Error(_) => None,
        }) else {
            return false;
        };
        let Some(frame) = self.state.menu_stack.active_mut() else {
            return false;
        };
        frame.selected_index = index;
        self.refresh_active_menu();
        true
    }

    /// M22-F: produce the onboarding doctor report. Each check is
    /// a typed projection of existing wizard / app state, so the
    /// doctor surface itself is read-only — recovery is delegated
    /// back to the existing `/onboard <step>` actions via the
    /// per-check `recovery` strings.
    pub fn onboarding_doctor_report(&self) -> crate::model::OnboardingDoctorReport {
        use crate::model::{
            OnboardingDoctorCheck, OnboardingDoctorOutcome, OnboardingDoctorReport,
        };
        let onboarding = &self.state.onboarding;
        let capabilities = self.state.capabilities.as_ref();
        let supports = |method: &str| -> bool {
            capabilities.is_some_and(|caps| caps.supports_method(method))
        };
        let local_create_supported = supports(crate::model::APPUI_METHOD_PROFILE_LOCAL_CREATE);

        // M22-F: use the same resolved-profile source as
        // `onboarding_finish_command` so the doctor recognises a
        // profile that the server has already published (active
        // session, runtime status, profile_llm_state, …) even
        // when the local `onboarding.profile_id` is still blank.
        let resolved_profile = self.current_profile_for_onboarding();
        let profile_check = if onboarding.local_profile_created || resolved_profile.is_some() {
            let label = resolved_profile
                .clone()
                .or_else(|| onboarding.profile_id.clone())
                .unwrap_or_else(|| onboarding.username.clone());
            OnboardingDoctorOutcome::Pass {
                detail: t!("status.doctor_profile_id", label = label).into_owned(),
            }
        } else if local_create_supported {
            OnboardingDoctorOutcome::Fail {
                reason: t!("status.doctor_no_local_profile").into_owned(),
                recovery: t!("status.doctor_no_local_profile_recovery").into_owned(),
            }
        } else {
            OnboardingDoctorOutcome::Skipped {
                detail: t!("status.doctor_local_create_unadvertised").into_owned(),
            }
        };

        // M22-F: accept a server-published primary provider — the
        // `/onboard finish` open-session path already trusts
        // `profile_llm_state.primary_provider().has_api_key`, so
        // the doctor must too. Falls back to the local wizard
        // checks (selection + key staged, etc.) when the server
        // has not yet published a primary.
        let published_primary = self
            .state
            .profile_llm_state
            .as_ref()
            .and_then(|llm| llm.primary_provider())
            .filter(|provider| provider.has_api_key);
        let provider_check = if let Some(provider) = published_primary {
            OnboardingDoctorOutcome::Pass {
                detail: t!(
                    "status.doctor_server_primary",
                    family = provider
                        .family_id
                        .clone()
                        .unwrap_or_else(|| provider.provider.clone()),
                    model = provider
                        .model_id
                        .clone()
                        .unwrap_or_else(|| provider.model.clone())
                )
                .into_owned(),
            }
        } else if onboarding.provider_saved {
            OnboardingDoctorOutcome::Pass {
                detail: t!(
                    "status.doctor_saved_primary",
                    label = onboarding
                        .saved_primary_provider_label
                        .clone()
                        .unwrap_or_else(|| onboarding.provider_label())
                )
                .into_owned(),
            }
        } else if onboarding.selection_ready()
            && (onboarding.has_api_key() || self.onboarding_selected_family_is_keyless())
        {
            OnboardingDoctorOutcome::Warn {
                reason: t!("status.doctor_provider_unsaved").into_owned(),
                recovery: t!("status.doctor_provider_unsaved_recovery").into_owned(),
            }
        } else if onboarding.selection_ready() {
            OnboardingDoctorOutcome::Warn {
                reason: t!("status.doctor_provider_no_key").into_owned(),
                recovery: t!("status.doctor_provider_no_key_recovery").into_owned(),
            }
        } else {
            OnboardingDoctorOutcome::Fail {
                reason: t!("status.doctor_no_provider").into_owned(),
                recovery: t!("status.doctor_no_provider_recovery").into_owned(),
            }
        };

        // Workspace check.
        let workspace_check = if onboarding_workspace_cwd(&self.state.workspace.root).is_some() {
            OnboardingDoctorOutcome::Pass {
                detail: t!(
                    "status.doctor_workspace_resolvable",
                    root = self.state.workspace.root
                )
                .into_owned(),
            }
        } else {
            OnboardingDoctorOutcome::Fail {
                reason: t!(
                    "status.doctor_workspace_unusable",
                    root = self.state.workspace.root
                )
                .into_owned(),
                recovery: t!("status.doctor_workspace_unusable_recovery").into_owned(),
            }
        };

        // Capability check.
        let capability_check = if let Some(caps) = capabilities {
            // Probe known onboarding-relevant methods to summarize.
            let known = [
                crate::model::APPUI_METHOD_PROFILE_LOCAL_CREATE,
                crate::model::APPUI_METHOD_PROFILE_LLM_CATALOG,
                crate::model::APPUI_METHOD_PROFILE_LLM_UPSERT,
                crate::model::APPUI_METHOD_PROFILE_LLM_TEST,
                crate::model::APPUI_METHOD_MODEL_LIST,
                crate::model::APPUI_METHOD_SESSION_STATUS_READ,
                crate::menu::registry::APPUI_METHOD_PERMISSION_PROFILE_SET,
            ];
            let advertised = known
                .iter()
                .filter(|method| caps.supports_method(method))
                .count();
            OnboardingDoctorOutcome::Pass {
                detail: t!(
                    "status.doctor_methods_advertised",
                    advertised = advertised,
                    total = known.len()
                )
                .into_owned(),
            }
        } else {
            OnboardingDoctorOutcome::Fail {
                reason: t!("status.doctor_caps_not_received").into_owned(),
                recovery: t!("status.doctor_caps_not_received_recovery").into_owned(),
            }
        };

        // Transport check.
        let transport_check = match self.state.target.as_deref() {
            Some(target) if !target.is_empty() => OnboardingDoctorOutcome::Pass {
                detail: t!("status.doctor_appui_target", target = target).into_owned(),
            },
            _ => OnboardingDoctorOutcome::Fail {
                reason: t!("status.doctor_no_transport").into_owned(),
                recovery: t!("status.doctor_no_transport_recovery").into_owned(),
            },
        };

        OnboardingDoctorReport {
            checks: vec![
                OnboardingDoctorCheck {
                    id: "transport",
                    title: "Octos UI transport",
                    outcome: transport_check,
                },
                OnboardingDoctorCheck {
                    id: "capabilities",
                    title: "Server capabilities",
                    outcome: capability_check,
                },
                OnboardingDoctorCheck {
                    id: "profile",
                    title: "Local profile",
                    outcome: profile_check,
                },
                OnboardingDoctorCheck {
                    id: "workspace",
                    title: "Workspace cwd",
                    outcome: workspace_check,
                },
                OnboardingDoctorCheck {
                    id: "provider",
                    title: "LLM provider",
                    outcome: provider_check,
                },
            ],
        }
    }

    fn run_onboarding_doctor(&mut self) {
        let report = self.onboarding_doctor_report();
        let outcome_label = |outcome: &crate::model::OnboardingDoctorOutcome| match outcome {
            crate::model::OnboardingDoctorOutcome::Pass { .. } => {
                t!("status.doctor_outcome.pass").into_owned()
            }
            crate::model::OnboardingDoctorOutcome::Warn { .. } => {
                t!("status.doctor_outcome.warn").into_owned()
            }
            crate::model::OnboardingDoctorOutcome::Fail { .. } => {
                t!("status.doctor_outcome.fail").into_owned()
            }
            crate::model::OnboardingDoctorOutcome::Skipped { .. } => {
                t!("status.doctor_outcome.skip").into_owned()
            }
        };
        let summary_line = report
            .checks
            .iter()
            .map(|check| format!("{}: {}", check.id, outcome_label(&check.outcome)))
            .collect::<Vec<_>>()
            .join(" · ");
        self.state.status =
            t!("status.onboarding_doctor_summary", summary = summary_line).into_owned();
        for check in &report.checks {
            let detail = match &check.outcome {
                crate::model::OnboardingDoctorOutcome::Pass { detail }
                | crate::model::OnboardingDoctorOutcome::Skipped { detail } => detail.clone(),
                crate::model::OnboardingDoctorOutcome::Warn { reason, recovery } => {
                    format!("{reason} → {recovery}")
                }
                crate::model::OnboardingDoctorOutcome::Fail { reason, recovery } => {
                    format!("{reason} → {recovery}")
                }
            };
            let kind = match check.outcome {
                crate::model::OnboardingDoctorOutcome::Pass { .. }
                | crate::model::OnboardingDoctorOutcome::Skipped { .. } => ActivityKind::Progress,
                crate::model::OnboardingDoctorOutcome::Warn { .. } => ActivityKind::Warning,
                crate::model::OnboardingDoctorOutcome::Fail { .. } => ActivityKind::Error,
            };
            self.state.push_activity(
                ActivityItem::new(kind, check.id, outcome_label(&check.outcome))
                    .with_detail(detail),
            );
        }
        self.refresh_active_menu_if_open();
    }

    fn focus_provider_api_key_row(&mut self) -> bool {
        self.select_active_menu_item_by_id("onboard.provider.key")
            || self.select_active_menu_item_by_id("provider.key")
    }

    /// M22-B: focus the local-profile field row identified by the
    /// recovery state so the user is dropped on the offending field
    /// after a typed `profile/local/create` error or pre-flight
    /// validation rejection.
    fn focus_local_profile_field(
        &mut self,
        field: crate::model::OnboardingLocalProfileField,
    ) -> bool {
        let row_id = match field {
            crate::model::OnboardingLocalProfileField::Name => "onboard.local.name",
            crate::model::OnboardingLocalProfileField::Username => "onboard.local.username",
            crate::model::OnboardingLocalProfileField::Email => "onboard.local.email",
            crate::model::OnboardingLocalProfileField::RequestedId => "onboard.local.requested_id",
        };
        self.select_active_menu_item_by_id(row_id)
    }

    fn focus_provider_start_row(&mut self) -> bool {
        // The provider step is collapsed to a single "Add a model" entry until a
        // model is being configured, when it expands to the Model family row.
        // Anchor the cursor on whichever is the current start row so a stale
        // index carried over from the local-profile step's Continue button never
        // lands on a destructive row (API key / Save).
        self.select_active_menu_item_by_id("onboard.provider.add_model")
            || self.select_active_menu_item_by_id("onboard.provider.family")
            || self.select_active_menu_item_by_id("provider.current")
    }

    /// RIGHT-arrow secondary action: dispatch the selected row's
    /// `right_action` if it declares one. Unlike Enter's accept path this
    /// never closes the menu — quick verbs act in place.
    pub fn trigger_menu_right_action(&mut self) -> Option<AppUiCommand> {
        let action = match self.state.active_menu.as_ref() {
            Some(crate::menu::MenuBuildResult::Ready(spec)) => self
                .state
                .menu_stack
                .active()
                .and_then(|frame| spec.items.get(frame.selected_index))
                .and_then(|item| item.right_action.clone()),
            _ => None,
        }?;
        self.dispatch_menu_action(action)
    }

    pub fn accept_active_menu_item(&mut self) -> Option<AppUiCommand> {
        let selected_index = self
            .state
            .menu_stack
            .active()
            .map(|frame| frame.selected_index)
            .unwrap_or(0);
        if !active_menu_index_selectable(self.state.active_menu.as_ref(), selected_index) {
            return None;
        }
        let action = self
            .state
            .active_menu
            .as_ref()
            .and_then(|menu| active_menu_selected_action(menu, selected_index))?;
        // Codex `dismiss_on_select` semantics: a LEAF selection closes the
        // WHOLE menu stack — one pick = done, no Esc-chording back out of
        // multi-level menus. Exempt are actions that manage the menu surface
        // themselves:
        //  * navigation — detected by the stack CHANGING under dispatch
        //    (OpenMenu/ReplaceMenu/Close/..., or a local action that opens
        //    its own page),
        //  * RefreshMenu — the explicit stay-open mechanism for toggle rows,
        //  * Onboarding actions + any selection while the wizard is in the
        //    stack (the wizard owns its flow; its language step reuses the
        //    same SetLanguageCode leaf and must return to the wizard),
        //  * EditComposer — keeps the slash popup up for argument typing.
        let path_before = self.state.menu_stack.path();
        let keep_open = matches!(
            &action,
            MenuAction::Noop
                | MenuAction::Local(LocalAction::RefreshMenu(_))
                | MenuAction::Local(LocalAction::Onboarding(_))
                | MenuAction::Local(LocalAction::EditComposer(_))
        ) || path_before
            .iter()
            .any(|id| id.as_str().starts_with(crate::menu::registry::MENU_ONBOARD));
        let command = self.dispatch_menu_action(action);
        if !keep_open && self.state.menu_stack.path() == path_before {
            self.close_all_menus();
        }
        command
    }

    /// Catalog-backed menus load their data on OPEN: the onboarding
    /// family/model steps previously dead-ended on "load the provider catalog
    /// first" unless the user had pressed the manual load row — the reason
    /// "/onboard only offers the saved provider" reads as a hard limit.
    fn auto_fetch_for_menu(&mut self, id: &crate::menu::MenuId) -> Option<AppUiCommand> {
        let is_catalog_menu = *id
            == crate::menu::MenuId::from(crate::menu::registry::MENU_ONBOARD_FAMILY)
            || *id == crate::menu::MenuId::from(crate::menu::registry::MENU_ONBOARD_MODEL);
        (is_catalog_menu
            && self.state.profile_llm_catalog.is_none()
            && self.profile_llm_catalog_supported())
        .then(|| AppUiCommand::ProfileLlmCatalog(ProfileLlmCatalogParams::default()))
    }

    pub(crate) fn dispatch_menu_action(&mut self, action: MenuAction) -> Option<AppUiCommand> {
        match action {
            MenuAction::OpenMenu(id) => {
                let fetch = self.auto_fetch_for_menu(&id);
                self.open_menu(id);
                fetch
            }
            MenuAction::ReplaceMenu(id) => {
                let fetch = self.auto_fetch_for_menu(&id);
                self.state.menu_stack.replace(id);
                self.refresh_active_menu();
                if let Some(frame) = self.state.menu_stack.active() {
                    self.state.status =
                        t!("status.menu_label", id = frame.id.to_string()).into_owned();
                }
                // A replace can swap MENU_ONBOARD itself out without a pop —
                // the wizard-exit sweep must see that departure too (no
                // production row does this today; latent-path hardening).
                self.clear_research_lane_intent_if_wizard_closed();
                fetch
            }
            MenuAction::Close => {
                self.close_menu();
                None
            }
            MenuAction::CloseAll => {
                self.close_all_menus();
                None
            }
            MenuAction::Local(action) => {
                // Menu-driven local action: history recording is only for the
                // typed-slash path in `compose_command`, so collapse the
                // dispatch outcome to its backend command here.
                self.dispatch_local_action(action, None).into_command()
            }
            MenuAction::SendAppUi(mut command) => {
                if let AppUiCommand::SnapshotRestore(ref restore_params) = *command {
                    let previous_snapshot_ids = self
                        .state
                        .snapshots_state
                        .as_ref()
                        .map(|s| s.snapshots.iter().map(|row| row.id.clone()).collect())
                        .unwrap_or_default();
                    self.state.pending_snapshot_restore =
                        Some(crate::model::PendingSnapshotRestore {
                            session_id: restore_params.session_id.clone(),
                            target_snapshot_id: restore_params.snapshot_id.clone(),
                            is_redo: false,
                            previous_snapshot_ids,
                        });
                }
                // A select without an explicit session targets the ACTIVE
                // session: stamp it on the request itself so the transport's
                // request-id correlation always carries attribution (the
                // store drops unattributed results rather than guessing).
                if let AppUiCommand::ProfileLlmSelect(params) = command.as_mut() {
                    if params.session_id.is_none() {
                        params.session_id = self.active_session().map(|session| session.id.clone());
                    }
                }
                // Launch-prompt rows send `session/open` directly from the
                // menu. Remember their target so a `profile_unconfigured`
                // response can route into model setup for the right profile.
                if let AppUiCommand::OpenSession(params) = command.as_ref()
                    && let Some(profile_id) = params.profile_id.as_deref()
                {
                    self.state.onboarding.profile_id = Some(profile_id.to_owned());
                }
                Some(*command)
            }
            MenuAction::SubmitPrompt(prompt) => {
                // Mid-turn a menu prompt STAGES (like a composer submit)
                // instead of racing a second `turn/start` under the live turn.
                self.queue_or_start_prompt_turn(
                    prompt,
                    t!("status.queued_menu_prompt").into_owned(),
                )
            }
            MenuAction::Noop => None,
        }
    }

    pub fn refresh_active_menu(&mut self) {
        let Some(frame) = self.state.menu_stack.active().cloned() else {
            self.state.active_menu = None;
            return;
        };
        // The `/rewind` rows are a transcript snapshot taken at picker open;
        // any refresh while the picker is up (session switch, hydrate landing,
        // rollback result) must recompute them from the CURRENT active
        // transcript so the menu never offers rows for turns that no longer
        // exist (dispatch re-validates too, but stale rows should not render).
        if frame.id.as_str() == crate::menu::registry::MENU_REWIND {
            self.state.rewind_turns = self.collect_rewind_turns();
        }
        // The cursor is positional, but an async refresh (a list reload chasing
        // an mcp/tools/skills mutation) can shift rows underneath it — landing
        // it on a DIFFERENT row, worst case an unconfirmed destructive one.
        // Capture the selected item's ID from the outgoing build (only when it
        // is a build of the SAME menu — on open/replace the outgoing build
        // belongs to another menu whose row ids must not anchor this one) and
        // re-anchor to it after the rebuild; fall back to the positional clamp
        // when the item vanished.
        let previous_selected_id = self.state.active_menu.as_ref().and_then(|menu| match menu {
            MenuBuildResult::Ready(spec) if spec.id == frame.id => spec
                .items
                .get(frame.selected_index)
                .map(|item| item.id.clone()),
            _ => None,
        });
        let path = self.state.menu_stack.path();
        let app = self.menu_app_snapshot();
        let availability = self.state.availability_context();
        let ctx = MenuContext {
            availability,
            app,
            terminal: TerminalSize::default(),
            theme_name: Some(self.state.theme.as_str()),
            selected_path: &path,
        };
        let build = if frame.id.as_str() == crate::workspace_team::MENU {
            self.state
                .active_session()
                .and_then(|session| self.state.workspace_teams.get(&session.id))
                .map(|team| crate::workspace_team::menu(team, self.state.readonly))
                .unwrap_or_else(|| {
                    MenuBuildResult::Unavailable(crate::menu::MenuStatusSpec::new(
                        crate::workspace_team::MENU,
                        "Workspace agents",
                        "Run /agents to refresh this session's team.",
                    ))
                })
        } else {
            core_menu_registry().build(&frame.id, &ctx)
        };
        let result = filter_menu_result_for_search(build, &frame.search_query);
        let len = active_menu_item_len(Some(&result));
        if len > 0
            && let Some(frame) = self.state.menu_stack.active_mut()
        {
            let re_anchored = previous_selected_id.and_then(|prev_id| match &result {
                MenuBuildResult::Ready(spec) => {
                    spec.items.iter().position(|item| item.id == prev_id)
                }
                _ => None,
            });
            frame.selected_index = re_anchored
                .unwrap_or(frame.selected_index)
                .min(len.saturating_sub(1));
        }
        self.state.active_menu = Some(result);
    }

    fn refresh_active_menu_if_open(&mut self) {
        if self.state.menu_stack.is_active() {
            self.refresh_active_menu();
        }
    }

    fn refresh_active_menu_and_advance(&mut self) {
        if self.state.menu_stack.is_active() {
            self.refresh_active_menu();
            self.advance_active_menu_selection();
        }
    }

    fn menu_app_snapshot(&self) -> MenuAppSnapshot<'_> {
        let selected_session = self.state.active_session();
        let selected_task = self.state.active_task();
        let runtime_status =
            selected_session.and_then(|session| self.state.runtime_status_for(&session.id));
        let model_catalog =
            selected_session.and_then(|session| self.state.model_catalog_for(&session.id));
        let mcp_catalog =
            selected_session.and_then(|session| self.state.mcp_catalog_for(&session.id));
        let tool_catalog =
            selected_session.and_then(|session| self.state.tool_catalog_for(&session.id));
        let current_model = runtime_status.and_then(|status| {
            status
                .model
                .as_ref()
                .map(|model| model.model.as_str())
                .or_else(|| {
                    status
                        .runtime_policy_stamp
                        .as_ref()
                        .and_then(|stamp| stamp.model.as_deref())
                })
        });
        let current_profile = runtime_status
            .and_then(|status| {
                status.profile_id.as_deref().or_else(|| {
                    status
                        .runtime_policy_stamp
                        .as_ref()
                        .and_then(|stamp| stamp.profile_id.as_deref())
                })
            })
            .or_else(|| selected_session.and_then(|session| session.profile_id.as_deref()))
            .or(self.state.onboarding.profile_id.as_deref())
            .or_else(|| {
                self.state
                    .profile_llm_state
                    .as_ref()
                    .and_then(|state| state.profile_id.as_deref())
            })
            .or_else(|| {
                self.state
                    .profile_skills
                    .as_ref()
                    .and_then(|state| state.profile_id.as_deref())
            });
        let cwd = runtime_status
            .and_then(|status| status.workspace_root.as_deref().or(status.cwd.as_deref()))
            .or_else(|| {
                let root = self.state.workspace.root.as_str();
                (!root.is_empty()).then_some(root)
            })
            .or_else(|| self.state.launch_cwd.as_deref().and_then(|p| p.to_str()))
            .or(Some(self.state.workspace.root.as_str()));
        MenuAppSnapshot {
            status: Some(self.state.status.as_str()),
            target: self.state.target.as_deref(),
            cwd,
            current_model,
            current_profile,
            reasoning_effort: selected_session.and_then(|session| {
                self.state
                    .session_reasoning_effort
                    .get(&session.id)
                    .copied()
            }),
            reasoning_display: selected_session
                .is_some_and(|session| self.state.reasoning_display_enabled(&session.id)),
            permission_profile: selected_session
                .and_then(|session| self.state.permission_profile_for(&session.id)),
            runtime_status,
            oasp_telemetry: selected_session
                .and_then(|session| self.state.oasp_telemetry.get(&session.id)),
            model_catalog,
            profile_llm_catalog: self.state.profile_llm_catalog.as_ref(),
            profile_llm_state: self.state.profile_llm_state.as_ref(),
            sub_providers_state: self.state.sub_providers_state.as_ref(),
            snapshots_state: self.state.snapshots_state.as_ref(),
            session_chips: self
                .state
                .sessions
                .iter()
                .enumerate()
                .map(|(idx, session)| crate::model::SessionChipView {
                    session_id: session.id.clone(),
                    title: session.title.clone(),
                    focused: idx == self.state.selected_session,
                    live: self.state.session_turn_live(&session.id),
                    unread: self
                        .state
                        .unread_turns
                        .get(&session.id)
                        .copied()
                        .unwrap_or(0),
                    blocked: self.state.session_blocked_reason(&session.id).is_some(),
                    is_peer: self.state.peer_session_meta.contains_key(&session.id),
                    activity: self.state.session_activity_line(&session.id),
                })
                .collect(),
            profile_skills: self.state.profile_skills.as_ref(),
            profile_skill_registry: self.state.profile_skill_registry.as_ref(),
            mcp_catalog,
            tool_catalog,
            mcp_config_catalog: self.state.mcp_config_catalog.as_ref(),
            tool_config_catalog: self.state.tool_config_catalog.as_ref(),
            onboarding: Some(&self.state.onboarding),
            workspace_launch_topic: Some(self.workspace_launch_topic()),
            selected_session_id: selected_session.map(|session| &session.id),
            selected_session_title: selected_session.map(|session| session.title.as_str()),
            selected_task_title: selected_task.map(|task| task.title.as_str()),
            background_task_count: self
                .state
                .sessions
                .iter()
                .flat_map(|session| session.tasks.iter())
                .filter(|task| {
                    matches!(
                        task.state,
                        TaskRuntimeState::Pending | TaskRuntimeState::Running
                    )
                })
                .count(),
            scroll_mode: self.state.scroll_mode,
            resume_sessions: &self.state.resume_sessions,
            resume_list_loaded: self.state.resume_list_loaded,
            rewind_turns: &self.state.rewind_turns,
            context_window_usage: selected_session
                .and_then(|session| crate::app::context_window_usage(&self.state, &session.id)),
            context_cache_diagnostics: selected_session.and_then(|session| {
                self.state
                    .context_lifecycle_for(&session.id)
                    .and_then(|lifecycle| lifecycle.cache_diagnostics.as_ref())
            }),
            agents: self.state.active_session_agents(),
            loops: self.state.active_session_loops(),
            loop_actions_target: self.state.loop_actions_target.as_deref(),
            pending_loop_delete: self.state.pending_loop_delete.as_ref(),
            now_ms: i64::try_from(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis())
                    .unwrap_or_default(),
            )
            .ok(),
            unseen_agent_ids: self.state.active_session_unseen_agents(),
            chat_view_agent_id: match &self.state.chat_view {
                crate::model::ChatViewTarget::Agent(id) => Some(id.as_str()),
                _ => None,
            },
            agent_dock_collapsed: self.state.agent_dock_collapsed,
            file_picker: self.state.file_picker.as_ref(),
        }
    }

    fn show_local_process_status(&mut self) {
        let counts = count_tasks(self);
        let turn = self
            .state
            .active_turn()
            .map(|(_, turn_id)| {
                t!(
                    "status.ps_active_turn",
                    id = short_id(&turn_id.0.to_string())
                )
                .into_owned()
            })
            .unwrap_or_else(|| t!("status.ps_idle").into_owned());
        let selected_task = self
            .state
            .active_task()
            .map(|task| {
                t!(
                    "status.ps_selected_task",
                    title = task.title,
                    state = task_state_label(task.state)
                )
                .into_owned()
            })
            .unwrap_or_else(|| t!("status.ps_selected_task_none").into_owned());
        let staged = self.state.pending_messages.len();
        let status = t!(
            "status.ps_summary",
            turn = turn,
            total = counts.total,
            running = counts.running,
            pending = counts.pending,
            done = counts.done,
            failed = counts.failed,
            staged = staged
        )
        .into_owned();
        let detail = t!(
            "status.ps_detail",
            state = self.state.run_state.label(),
            selected_task = selected_task,
            activity = self.state.activity.len()
        )
        .into_owned();

        self.state.focus = FocusPane::Tasks;
        // #335 (Phase 3): the dock shows every sub-agent's outcome, so opening it
        // counts as "seen" — clear the unseen set so completed chips that
        // finished off-screen can be retired by the terminal sweep instead of
        // lingering until the next Tab.
        self.state.mark_active_session_agents_seen();
        self.state.status = status.clone();
        self.state.scroll_transcript_to_latest();
        self.push_local_activity(
            ActivityKind::Progress,
            t!("status.local_ps").into_owned(),
            status,
            Some(detail),
        );
    }

    fn show_unknown_slash_command(&mut self, command: &str, draft: &str) {
        let ctx = self.state.availability_context();
        let status = t!(
            "status.unknown_slash_command",
            command = command,
            hint = slash_command_try_hint(&ctx)
        )
        .into_owned();
        self.state.status = status.clone();
        self.push_local_activity(
            ActivityKind::Warning,
            t!("status.local_slash_command").into_owned(),
            status,
            Some(t!("status.ignored_input", draft = draft).into_owned()),
        );
    }

    fn show_unavailable_slash_command(&mut self, command: &str, reason: &str) {
        let status = t!(
            "status.command_unavailable_reason",
            command = command,
            reason = reason
        )
        .into_owned();
        self.state.status = status.clone();
        self.push_local_activity(
            ActivityKind::Warning,
            t!("status.local_slash_command").into_owned(),
            status,
            Some(t!("status.command_gate_failed").into_owned()),
        );
    }

    fn push_local_activity(
        &mut self,
        kind: ActivityKind,
        title: impl Into<String>,
        status: impl Into<String>,
        detail: Option<impl Into<String>>,
    ) {
        let mut item = ActivityItem::new(kind, title, status);
        if let Some(detail) = detail {
            item = item.with_detail(detail);
        }
        self.state.push_activity(item);
    }

    /// Dispatch a `!`-bang client-local shell command (Claude Code's `!`
    /// model). Pushes a "running" Tool activity chip immediately — stamped
    /// with a process-unique `local_id` so the completion event can find it —
    /// clears the composer draft, and returns the [`AppUiCommand::LocalShellExec`]
    /// the event loop runs locally while the TUI lends its terminal to the
    /// child. An empty `!` is a usage warning with no exec.
    ///
    /// The command runs on the machine octoscode runs on, NOT the agent's
    /// sandboxed server `shell` tool. Its output stays in local terminal
    /// scrollback and is never injected into the next turn's context.
    fn dispatch_bang_command(&mut self, cmd: &str) -> Option<AppUiCommand> {
        self.state.clear_current_composer_draft();

        if cmd.is_empty() {
            let usage = t!("status.bang_usage").into_owned();
            self.state.status = usage.clone();
            self.push_local_activity(
                ActivityKind::Warning,
                "!",
                usage,
                Some(t!("status.bang_usage").into_owned()),
            );
            return None;
        }

        // Process-unique local id (a fresh UUID via TurnId) so the completion
        // result reconciles against the right chip even with concurrent bangs.
        let local_id = format!("local-shell:{}", TurnId::new().0);
        let running = t!("status.bang_running").into_owned();
        // Label the card with the cwd the command runs in (#364): the child
        // inherits THIS process's working directory (see
        // `run_attached_local_shell_command`), so the running chip can already
        // say where.
        // `cmd`/cwd are terminal-tainted input for the transcript — sanitize
        // at composition (codex on #513: output was sanitized, labels not).
        let clean_cmd = crate::sanitize::strip_terminal_controls(cmd).into_owned();
        let detail = local_shell_card_detail(&clean_cmd, local_shell_cwd_display().as_deref());
        let clean_detail = crate::sanitize::strip_terminal_controls(&detail).into_owned();
        // The bang is a REPORT for its WHOLE lifecycle (running → settled),
        // not a Tool chip (codex round on #513). Reports are the
        // turn-independent client-local output surface: they render idle AND
        // mid-turn unconditionally, and they are excluded from turn-flow
        // activity, turn archival, and agent-task action counts — a Tool
        // chip was invisible idle (turn flow never shows), and attaching it
        // to the live turn corrupted turn-terminal capture in both orderings
        // (running chip archived as "interrupted" with the result orphaned;
        // settled report swept out of live activity by terminal capture).
        let mut chip = ActivityItem::new(ActivityKind::Report, format!("! {clean_cmd}"), running)
            .with_detail(clean_detail)
            .with_tool_call(local_id.clone())
            // Sticky: a busy turn's tool flood must not evict the chip before
            // its result lands (same rationale as the compaction notice).
            .with_sticky();
        // Stamp the session so the report stays out of OTHER sessions'
        // transcripts; deliberately NO turn attachment (see above).
        if let Some(session) = self.active_session() {
            chip = chip.with_session(session.id.clone());
        }
        self.state.push_activity(chip);
        // Keep the composer focused: the old dispatch parked focus on the
        // Tasks dock, which shows "No tasks yet" for a bang (it is an
        // activity chip, not a task) — an empty pane where the user expected
        // output.
        self.state.status = format!("! {cmd}");
        self.state.scroll_transcript_to_latest();

        Some(AppUiCommand::LocalShellExec {
            cmd: cmd.to_string(),
            local_id,
        })
    }

    /// Fold a completed `!`-bang local shell result back into its "running"
    /// activity chip after the child-terminal handoff finishes.
    fn apply_local_shell_result(&mut self, event: crate::client_event::LocalShellResultEvent) {
        let success = matches!(event.exit_code, Some(0));
        let status = if success {
            t!("status.bang_complete").into_owned()
        } else {
            t!("status.bang_failed").into_owned()
        };

        let output = local_shell_output_preview(&event);
        // The completed card keeps the cwd label (#364): prefer the cwd the
        // transport ACTUALLY ran in (carried on the event); fall back to this
        // process's cwd — same process, so the same directory — when unset.
        let cwd = event.cwd.clone().or_else(local_shell_cwd_display);
        // cmdline/cwd are terminal-tainted; sanitize at composition like the
        // output (codex on #513).
        let clean_cmd = crate::sanitize::strip_terminal_controls(&event.cmdline).into_owned();
        let detail = local_shell_card_detail(&clean_cmd, cwd.as_deref());
        let clean_detail = crate::sanitize::strip_terminal_controls(&detail).into_owned();
        let sanitized_output = crate::sanitize::strip_terminal_controls(&output).into_owned();
        let report_title = format!("! {clean_cmd}");
        let report_detail = format!("{clean_detail}\n{sanitized_output}");

        // Settle the running report IN PLACE — or, when its chip is gone
        // (evicted by the activity cap, or dropped by a snapshot rebuild
        // mid-run — codex on #513), push a FALLBACK report so the output is
        // never silently lost.
        let settled_session = if let Some(item) = self
            .state
            .activity
            .iter_mut()
            .rev()
            .find(|item| item.tool_call_id.as_deref() == Some(event.local_id.as_str()))
        {
            item.status = status.clone();
            item.success = Some(success);
            item.duration_ms = Some(event.duration_ms);
            item.title = report_title;
            item.detail = Some(report_detail);
            item.output_preview = Some(sanitized_output);
            item.session_id.clone()
        } else {
            let mut fallback =
                ActivityItem::new(ActivityKind::Report, report_title, status.clone())
                    .with_detail(report_detail)
                    .with_tool_call(event.local_id.clone())
                    .with_sticky();
            let session_id = self.active_session().map(|session| session.id.clone());
            if let Some(session_id) = session_id.clone() {
                fallback = fallback.with_session(session_id);
            }
            fallback.success = Some(success);
            fallback.duration_ms = Some(event.duration_ms);
            self.state.push_activity(fallback);
            session_id
        };

        // Retention: keep only the LATEST SETTLED bang report PER SESSION so
        // repeated commands don't pin an unbounded stack of output blocks
        // into the live tail. Codex on #513 refuted the first cut here:
        // pruning ran BEFORE the completing chip was located (a late result
        // for an evicted chip deleted another bang's report and produced
        // nothing), it was global (a background session's completion deleted
        // the FOCUSED session's report), and it matched on kind alone.
        // Now: runs after settle, scoped to the completing report's session,
        // and spares in-flight reports structurally (`success.is_none()` —
        // never a localized status-string match).
        self.state.activity.retain(|item| {
            let is_other_settled_bang_report = item.kind == ActivityKind::Report
                && item.success.is_some()
                && item
                    .tool_call_id
                    .as_deref()
                    .is_some_and(|id| id.starts_with("local-shell:"))
                && item.tool_call_id.as_deref() != Some(event.local_id.as_str());
            !(is_other_settled_bang_report && item.session_id == settled_session)
        });
        self.state.status = format!("! {clean_cmd} ({status})");
        self.state.scroll_transcript_to_latest();
    }

    /// Detect image-file references in a submitted prompt and stage them as
    /// turn media. Terminals cannot deliver pasted image BYTES (bracketed
    /// paste is text-only), so the PATH is the paste surface: drag-drop into
    /// the terminal, a pasted path, and the `@` file picker all leave an
    /// image path in the prompt text. The server's vision pipeline consumes
    /// these directly — a plain filesystem path passes
    /// `materialize_turn_uploads` unchanged (Passthrough), lands on
    /// `Message.media`, and the provider encoders turn it into image parts.
    ///
    /// Extension set mirrors the server's `vision::is_image` — attaching
    /// anything else would be silently dropped by the vision filter.
    fn image_media_from_prompt(prompt: &str) -> Vec<octos_ui_protocol::ui_protocol::FileRef> {
        /// Bound the attach count so a payload cannot balloon.
        const MAX_TURN_IMAGES: usize = 4;
        /// Bound the candidate scan independently of successes: a prompt with
        /// thousands of `@…png` tokens must not run thousands of stat syscalls
        /// on the UI thread.
        const MAX_CANDIDATES: usize = 32;
        /// Per-file byte ceiling. The server reads+base64s the whole file
        /// synchronously in `vision::encode_image`; a multi-hundred-MB file
        /// would block the executor and blow the wire payload. 20 MB comfortably
        /// covers real screenshots/photos.
        const MAX_IMAGE_BYTES: u64 = 20 * 1024 * 1024;
        fn image_mime(path: &str) -> Option<&'static str> {
            let lower = path.to_ascii_lowercase();
            if lower.ends_with(".png") {
                Some("image/png")
            } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
                Some("image/jpeg")
            } else if lower.ends_with(".gif") {
                Some("image/gif")
            } else if lower.ends_with(".webp") {
                Some("image/webp")
            } else {
                None
            }
        }
        let mut seen = std::collections::HashSet::new();
        let mut media = Vec::new();
        let mut candidates = 0usize;
        for raw in prompt.split_whitespace() {
            // INTENT SIGNAL (codex security review): only an EXPLICIT `@path`
            // attaches — a bare filename that merely happens to exist in cwd
            // stays text. Without this, `rename foo.png to bar.png` would ship
            // both files, a `@`-less peer result routed through `/gather` could
            // egress a client-local file with no user action, and a symlink
            // named `x.png` could exfiltrate its target. The `@` picker inserts
            // exactly this form; a user typing `@` is asserting intent.
            let trimmed = raw.trim_matches(|c| {
                matches!(c, '"' | '\'' | '`' | ',' | ';' | '(' | ')' | '[' | ']')
            });
            let Some(token) = trimmed.strip_prefix('@') else {
                continue;
            };
            if token.is_empty() {
                continue;
            }
            let Some(mime) = image_mime(token) else {
                continue;
            };
            candidates += 1;
            if candidates > MAX_CANDIDATES {
                break;
            }
            let path = std::path::Path::new(token);
            let abs = if path.is_absolute() {
                path.to_path_buf()
            } else {
                // The TUI process cwd — the directory `!`-bang commands run in
                // and, for a local `--stdio --solo` serve, the same filesystem
                // the server reads. (Remote/hosted serves cannot read a
                // client-local path; upload support is a follow-up.)
                match std::env::current_dir() {
                    Ok(cwd) => cwd.join(path),
                    Err(_) => continue,
                }
            };
            // NO-FOLLOW: reject a symlink outright rather than reading its
            // target. `@screenshot.png` pointing at `~/.ssh/id_ed25519` must
            // not egress the key to the model (codex security review).
            let Ok(meta) = std::fs::symlink_metadata(&abs) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.is_file() {
                continue;
            }
            if meta.len() == 0 || meta.len() > MAX_IMAGE_BYTES {
                continue;
            }
            // Dedupe on the CANONICAL path so `@a.png` and `@./a.png` are one.
            let canonical = std::fs::canonicalize(&abs).unwrap_or(abs);
            let abs_str = canonical.to_string_lossy().into_owned();
            if !seen.insert(abs_str.clone()) {
                continue;
            }
            media.push(octos_ui_protocol::ui_protocol::FileRef {
                path: abs_str,
                mime: mime.to_owned(),
                size_bytes: meta.len(),
            });
            if media.len() >= MAX_TURN_IMAGES {
                break;
            }
        }
        media
    }

    fn start_prompt_turn(
        &mut self,
        prompt: String,
        status: impl Into<String>,
    ) -> Option<AppUiCommand> {
        let session_id = self.active_session()?.id.clone();
        // A new submit (typed, menu-driven, or the staged drain) supersedes a
        // pending interrupt-restore FOR THIS SESSION: the user moved on here,
        // and restoring the old prompt under the new turn would re-block the
        // `/` slash popup. Scoped to the submitting session (codex P2) — a
        // submit in session B says nothing about session A's pending restore,
        // which lands in A's saved draft when A's terminal arrives.
        self.state
            .pending_interrupt_restores
            .retain(|pending| pending.session_id != session_id);
        // Same "the user moved on" signal clears the previous task's
        // finished/failed sub-agent chips right away (the linger sweep would
        // get them within AGENT_TERMINAL_LINGER anyway).
        self.prune_terminal_agents_on_submit(&session_id);
        let turn_id = octos_ui_protocol::ui_protocol::TurnId::new();
        self.state.record_submitted_user_prompt(
            session_id.clone(),
            turn_id.clone(),
            prompt.clone(),
        );
        self.state.scroll_transcript_to_latest();
        self.state.status = status.into();
        self.state.set_run_state_in_progress();
        // Pre-first-token marker (#379 review F3): survives a session switch
        // round-trip, unlike the global run_state re-derived on switch.
        self.state
            .pre_token_turns
            .insert(session_id.clone(), std::time::Instant::now());
        let reasoning_effort = self
            .state
            .session_reasoning_effort
            .get(&session_id)
            .copied();
        // Route-1 image attach: existing image paths in the prompt (pasted,
        // drag-dropped, or `@`-picked) ride the turn as media so the vision
        // pipeline sees them. Text keeps the reference readable either way.
        let media = Self::image_media_from_prompt(&prompt);
        if !media.is_empty() {
            self.state.status = t!("status.images_attached", count = media.len()).into_owned();
        }
        Some(AppUiCommand::SubmitPrompt(TurnStartParams {
            origin: None,
            // Ordinary chat turn: context-scoped tools stay unadvertised.
            tool_context: None,
            session_id,
            turn_id,
            input: vec![InputItem::Text { text: prompt }],
            media,
            topic: None,
            rewrite_for: None,
            reasoning_effort,
            live_video: false,
        }))
    }

    fn review_start_command(&mut self, inline_args: &str) -> Option<AppUiCommand> {
        if self.state.active_turn().is_some() {
            self.state.status = t!("status.cannot_start_review_active_turn").into_owned();
            return None;
        }
        if !self.require_appui_feature(crate::model::APPUI_FEATURE_REVIEW_START_V1) {
            return None;
        }
        if !self.require_mutating_appui_method(crate::model::APPUI_METHOD_REVIEW_START) {
            return None;
        }
        let session = self.active_session()?;
        let session_id = session.id.clone();
        let profile_id = session.profile_id.clone();
        let prompt = inline_args.trim();
        let prompt = (!prompt.is_empty()).then(|| prompt.to_owned());
        let turn_id = TurnId::new();
        self.state.status = t!("status.starting_code_review").into_owned();
        self.state.set_run_state_in_progress();
        self.state.push_activity(
            ActivityItem::new(
                ActivityKind::Progress,
                t!("status.activity_code_review").into_owned(),
                t!("status.review_requested").into_owned(),
            )
            .with_turn(turn_id.clone()),
        );
        Some(AppUiCommand::StartReview(ReviewStartParams {
            session_id,
            profile_id,
            turn_id: Some(turn_id),
            target: None,
            prompt,
            instructions: None,
            delivery: Some("inline".into()),
        }))
    }

    pub fn interrupt_staged_command(&mut self) -> Option<AppUiCommand> {
        if !self.state.has_pending_messages() {
            self.state.status = t!("status.no_staged_message").into_owned();
            return None;
        }

        self.send_pending_now_command()
    }

    pub fn send_pending_now_command(&mut self) -> Option<AppUiCommand> {
        let (session_id, turn_id) = self.state.active_turn()?;
        if self.state.turn_locally_interrupted(session_id, turn_id)
            || self
                .state
                .pending_turn_steers
                .iter()
                .any(|s| &s.session_id == session_id)
            || !(self.state.has_pending_messages()
                || self
                    .state
                    .retained_steers
                    .iter()
                    .any(|s| &s.session_id == session_id && &s.turn_id == turn_id))
        {
            return None;
        }
        let command = self.interrupt_with_restore(false);
        if command.is_some() {
            self.state.status = t!("status.interrupt_staged_submit").into_owned();
        }
        command
    }

    pub fn interrupt_command(&mut self) -> Option<AppUiCommand> {
        self.interrupt_with_restore(true)
    }

    fn interrupt_with_restore(&mut self, restore_prompt: bool) -> Option<AppUiCommand> {
        let Some((session_id, turn_id)) = self
            .state
            .active_turn()
            .map(|(session_id, turn_id)| (session_id.clone(), turn_id.clone()))
        else {
            // task-esc-reconciles-phantom-turn: no live turn, but the chip
            // says Working and inputs are queueing — give Esc an exit instead
            // of a dead-end status line. Evidence-first, then one probe, then
            // the user's repeated request counts as the decision.
            if let Some(command) = self.reconcile_phantom_on_user_interrupt() {
                return command;
            }
            self.state.status = t!("status.no_active_turn_interrupt").into_owned();
            return None;
        };

        if !restore_prompt {
            self.state
                .pending_interrupt_restores
                .retain(|pending| pending.session_id != session_id || pending.turn_id != turn_id);
        }

        // A user Esc/Ctrl+C is a "stop and let me edit/resend" gesture, so the
        // interrupted turn's prompt comes back to the composer — but only once
        // the turn actually SETTLES (its terminal arrives), not here at
        // request time. The interrupt is async: the turn may keep streaming
        // for a while (or forever, when it is wedged), and filling the
        // composer while it is still live silently blocked the `/` slash
        // popup (it only opens on an EMPTY composer) — typing the status
        // line's own "/stop" guidance then STAGED "old prompt/stop" as a chat
        // message. Stash the prompt instead; `commit_live_reply` /
        // `fail_live_reply` apply it when this turn's terminal lands. Armed
        // only from an empty composer — never clobber text the user has since
        // typed (the apply site re-checks). This is the single user-initiated
        // interrupt chokepoint (both Esc and Ctrl+C route here), so the stash
        // is always user-driven; genuine turn errors never arm it.
        if restore_prompt
            && self.state.composer.is_empty()
            && let Some(prompt) = self.state.submitted_prompt_for_turn(&session_id, &turn_id)
            && !prompt.trim().is_empty()
        {
            // One pending entry per session: a re-Esc on the same session
            // re-arms it; other sessions' entries are untouched (codex
            // round-2 P2 — a single global slot lost A's prompt when B was
            // interrupted too).
            self.state
                .pending_interrupt_restores
                .retain(|pending| pending.session_id != session_id);
            self.state
                .pending_interrupt_restores
                .push(crate::model::PendingInterruptRestore {
                    session_id: session_id.clone(),
                    turn_id: turn_id.clone(),
                    prompt,
                    settled: false,
                });
        }

        // Optimistic idle: stop the spinner and freeze the live reply NOW,
        // without waiting for the server's terminal to round-trip back (the
        // server interrupt is cooperative and can lag seconds). `interrupted_turns`
        // keeps this turn idle + frozen until the terminal reconciles.
        self.state
            .mark_turn_interrupted(session_id.clone(), turn_id.clone());
        // Drop the whole-job "Working"/octopus indicator too. `run_state` alone
        // does NOT control it: `harness_status_active` is
        // `orchestration[session].active || run_state == InProgress`, so on any
        // ORCHESTRATING session (sub-agents, continuations — precisely the long
        // turns people interrupt) idling the run-state left the harness line and
        // its spinner on screen, and the optimistic idle silenced only the run
        // chip. Worse, the event loop drives its animation tick off
        // `run_state.is_active()`, so that still-visible spinner froze
        // mid-glyph instead of disappearing.
        //
        // `fail_live_reply` already does exactly this on the terminal, for the
        // same reason (the server sends orchestration `active:false` late or not
        // at all) — this just stops waiting for the round-trip, matching the
        // run-state above. Safe if the interrupt never lands: the periodic
        // `session/orchestration` tick re-inserts any session that is genuinely
        // still active.
        self.state.orchestration.remove(&session_id);
        // Only downgrade an actively-STREAMING (spinning) turn. A turn parked on
        // an approval/question is Blocked (no spinner) — leave its state so the
        // chip keeps showing the pending decision until the terminal (review P3).
        if matches!(
            self.state.run_state,
            crate::model::SessionRunState::InProgress
        ) {
            self.state.set_run_state_idle();
        }
        self.state.status = t!("status.interrupt_requested_active_turn").into_owned();
        Some(AppUiCommand::InterruptTurn(TurnInterruptParams {
            session_id,
            turn_id,
        }))
    }

    /// Interrupt the turn parked on the active session's pending decision — a
    /// tool approval or an `AskUserQuestion` picker. A single Esc (or Ctrl+C) on a
    /// parked turn cancels it here; the server-side interrupt drops the parked
    /// approval / question waiter guard (→ `approval/cancelled` / turn terminal),
    /// so the pending decision is torn down with no zombie.
    ///
    /// Prefers [`Self::interrupt_command`] when a live turn is reported (it also
    /// arms the Esc/Ctrl+C prompt-restore). But a decision can park a turn BEFORE
    /// any reply streams, so `active_turn()` — which keys off `live_reply` — is
    /// `None` in exactly that case; then the interrupt is built from the
    /// decision's own session/turn id, which is authoritative for the parked turn.
    pub fn interrupt_active_decision_command(&mut self) -> Option<AppUiCommand> {
        if self.state.active_turn().is_some() {
            return self.interrupt_command();
        }
        let (session_id, turn_id) = crate::app::active_session_pending_decision_turn(&self.state)?;
        self.state.status = t!("status.interrupt_requested_active_turn").into_owned();
        Some(AppUiCommand::InterruptTurn(TurnInterruptParams {
            session_id,
            turn_id,
        }))
    }

    /// Watchdog escalation for a turn parked on an operator decision: once it has
    /// been pending for `PARKED_DECISION_ESCALATE_SECS` (a prominent banner has
    /// also appeared), re-show the modal if the user hid it, so the prompt is back
    /// on screen with the keyboard. It NEVER auto-answers or auto-interrupts — a
    /// human-approval gate must wait for the human. Idempotent: once the modal is
    /// visible, `show_pending_*` are no-ops. Returns true when it changed visible
    /// state so the caller redraws. Driven off the same monotonic elapsed clock as
    /// the status bar, so it fires deterministically.
    pub fn escalate_parked_decision_if_due(&mut self) -> bool {
        if crate::app::parked_decision_escalation_secs(&self.state).is_none() {
            return false;
        }
        // Bring a hidden prompt back — question first, mirroring the Ctrl+R/Alt+A
        // recovery precedence in `handle_key`.
        if self
            .state
            .user_question
            .as_ref()
            .is_some_and(|picker| !picker.visible)
        {
            return self.show_pending_user_question();
        }
        if self
            .state
            .approval
            .as_ref()
            .is_some_and(|approval| !approval.visible)
        {
            return self.show_pending_approval();
        }
        false
    }

    /// Apply (or drop) the deferred Esc/Ctrl+C prompt restore when the
    /// interrupted turn's terminal lands (see `interrupt_command`). The prompt
    /// goes into the live composer only when the session is still active, the
    /// composer is still empty, and no menu is open (filling the composer
    /// under the slash popup would flip its key routing into composer-edit
    /// mid-browse). A switched-away session receives it as its saved composer
    /// draft instead — the `pending_rewind_prefill` convention. Staged
    /// messages waiting for the turn slot win outright: their drain submits
    /// next, and the old prompt stays reachable through composer history.
    fn restore_interrupted_prompt_on_settle(&mut self, session_id: &SessionKey, turn_id: &TurnId) {
        let Some(index) = self
            .state
            .pending_interrupt_restores
            .iter()
            .position(|pending| pending.session_id == *session_id && pending.turn_id == *turn_id)
        else {
            return;
        };
        let pending_is_active = self
            .state
            .active_session()
            .is_some_and(|session| session.id == *session_id);
        // A menu is up in the pending's own session (e.g. the user is
        // browsing the slash popup when the terminal lands): filling the
        // composer under it would flip the popup's key routing into
        // composer-edit mid-browse — but CONSUMING the entry here lost the
        // prompt permanently (codex round-3 P2). Mark it settled and keep
        // it; the menu-close path applies it.
        if pending_is_active && self.state.menu_stack.is_active() {
            self.state.pending_interrupt_restores[index].settled = true;
            return;
        }
        let pending = self.state.pending_interrupt_restores.remove(index);
        self.apply_interrupt_restore(pending, pending_is_active);
    }

    /// Apply a consumed pending restore: into the live composer (active
    /// session, still-empty composer), or into the session's saved draft when
    /// the user switched away. Staged messages waiting for the session's turn
    /// slot win outright — their drain submits next and the prompt stays
    /// reachable through composer history.
    fn apply_interrupt_restore(
        &mut self,
        pending: crate::model::PendingInterruptRestore,
        pending_is_active: bool,
    ) {
        let staged_for_session = if pending_is_active {
            !self.state.pending_messages.is_empty()
        } else {
            self.state
                .pending_messages_by_session
                .get(&pending.session_id)
                .is_some_and(|queue| !queue.is_empty())
        };
        if staged_for_session {
            return;
        }
        if pending_is_active {
            if self.state.composer.is_empty() {
                // Same composer-set mechanism as the rewind prefill.
                self.state.set_composer_text(pending.prompt);
                self.state.focus = FocusPane::Composer;
            }
        } else if let Some(draft) = self
            .state
            .composer_drafts
            .iter_mut()
            .find(|draft| draft.session_id == pending.session_id)
        {
            if draft.text.is_empty() {
                draft.text = pending.prompt;
            }
        } else {
            self.state
                .composer_drafts
                .push(crate::model::ComposerDraft {
                    session_id: pending.session_id,
                    text: pending.prompt,
                });
        }
    }

    /// A newer turn in `session_id` supersedes that session's pending
    /// interrupt-restore: restoring the old prompt while the successor streams
    /// would re-block the `/` slash popup (a non-empty composer). Fires from
    /// BOTH the `TurnStarted` arm and the delta-first lazy-bind path, so a
    /// successor whose `TurnStarted` never reached this client still supersedes.
    /// The entry for the SAME turn (a terminal that already settled it) is kept.
    fn supersede_pending_interrupt_restore(&mut self, session_id: &SessionKey, turn_id: &TurnId) {
        self.state
            .pending_interrupt_restores
            .retain(|pending| pending.session_id != *session_id || pending.turn_id == *turn_id);
    }

    /// Menu-close hook for a restore whose terminal arrived WHILE a menu was
    /// open (see `restore_interrupted_prompt_on_settle`): once the stack is
    /// empty, apply the active session's settled entry into the live composer.
    /// A non-empty composer (e.g. a dispatch just completed a slash draft into
    /// it) leaves the active entry for a later close — never clobber, never
    /// lose.
    fn apply_settled_interrupt_restore_after_menu_close(&mut self) {
        if self.state.menu_stack.is_active() {
            return;
        }
        let active_id = self
            .state
            .active_session()
            .map(|session| session.id.clone());
        // Active session's settled entry → live composer, only while it is
        // still empty (a completed dispatch may have filled it; then the
        // entry waits for a later close).
        if let Some(active_id) = active_id.as_ref()
            && self.state.composer.is_empty()
            && let Some(index) = self
                .state
                .pending_interrupt_restores
                .iter()
                .position(|pending| pending.settled && pending.session_id == *active_id)
        {
            let pending = self.state.pending_interrupt_restores.remove(index);
            self.apply_interrupt_restore(pending, true);
        }
        // Settled entries whose session is NO LONGER active were orphaned when
        // the user switched selection while the menu was open (codex round-4):
        // the active-session lookup above can never reach them and no later
        // event re-triggers them. Flush each into its own session's saved
        // draft now — a non-active entry can only ever route to a draft, so
        // this is the same terminal disposition it would have gotten had the
        // menu closed before the switch.
        let orphaned: Vec<usize> = self
            .state
            .pending_interrupt_restores
            .iter()
            .enumerate()
            .filter(|(_, pending)| {
                pending.settled && active_id.as_ref() != Some(&pending.session_id)
            })
            .map(|(index, _)| index)
            .collect();
        for index in orphaned.into_iter().rev() {
            let pending = self.state.pending_interrupt_restores.remove(index);
            self.apply_interrupt_restore(pending, false);
        }
    }

    pub fn respond_approval_command(
        &mut self,
        action: ApprovalModalAction,
    ) -> Option<AppUiCommand> {
        let Some(approval) = self.state.approval.take() else {
            self.state.status = t!("status.no_active_approval").into_owned();
            return None;
        };

        self.state.status = t!(
            "status.approval_action",
            action = action.status_label(),
            title = approval.title
        )
        .into_owned();
        if self.state.active_turn().is_some() {
            self.state.set_run_state_in_progress();
        } else if self.state.run_state.is_active() {
            self.state.set_run_state_success();
        }
        self.state.approval_auto_open = true;

        let mut params = ApprovalRespondParams::new(
            approval.session_id,
            approval.approval_id,
            action.decision(),
        );
        params.approval_scope = Some(action.approval_scope().into());

        Some(AppUiCommand::RespondApproval(params))
    }

    /// Sibling of [`Self::respond_approval_command`] for a BACKGROUND peer's
    /// stashed approval (Peer Dock approve/deny): answer it WITHOUT switching to
    /// the peer. Removes the entry from `pending_session_approvals` and builds
    /// the SAME session-addressed [`ApprovalRespondParams`] — addressed to the
    /// peer's OWN `session_id`/`approval_id`, exactly like the global path — so
    /// the server routes the decision to that peer. No protocol change. Returns
    /// `None` (with a status line) when the peer no longer has a pending
    /// approval (already answered / raced).
    pub fn respond_peer_approval_command(
        &mut self,
        session: &SessionKey,
        action: ApprovalModalAction,
    ) -> Option<AppUiCommand> {
        let Some(approval) = self.state.pending_session_approvals.remove(session) else {
            self.state.status = t!("status.no_active_approval").into_owned();
            return None;
        };

        self.state.status = t!(
            "status.approval_action",
            action = action.status_label(),
            title = approval.title
        )
        .into_owned();

        let mut params = ApprovalRespondParams::new(
            approval.session_id,
            approval.approval_id,
            action.decision(),
        );
        params.approval_scope = Some(action.approval_scope().into());

        Some(AppUiCommand::RespondApproval(params))
    }

    pub fn clear_composer_or_staged_messages(&mut self) {
        if !self.state.pending_messages.is_empty() {
            let cleared = self.state.pending_messages.len();
            self.state.pending_messages.clear();
            self.state.status = t!("status.cleared_staged_messages", count = cleared).into_owned();
            return;
        }

        if !self.state.composer.is_empty() {
            self.state.clear_current_composer_draft();
            self.state.status = t!("status.cleared_composer_draft").into_owned();
            return;
        }

        self.state.status = t!("status.nothing_to_clear").into_owned();
    }

    /// `/copy` (and the `Ctrl+Y` keybinding): stage the last assistant reply
    /// for a clipboard write. The store can't touch the terminal, so it parks
    /// the text on `state.pending_clipboard`; the event loop drains it and
    /// emits the OSC 52 escape sequence on the next tick. OSC 52 is used (vs a
    /// local clipboard crate) because the TUI commonly runs over SSH against
    /// the fleet minis — the copy must reach the *operator's* clipboard, not
    /// the remote host's.
    pub fn copy_last_reply(&mut self) {
        match crate::clipboard::copyable_assistant_text(&self.state) {
            Some(text) => {
                let chars = text.chars().count();
                // OSC 52 payloads are capped at emit time (terminal limits);
                // don't claim a full copy when only the head will reach the
                // clipboard (codex P2 on the OSC 52 cap).
                let status = match crate::clipboard::osc52_truncated_chars(&text) {
                    Some(kept) => {
                        format!("Copied first {kept} of {chars} chars (terminal clipboard cap)")
                    }
                    None => t!("status.copied_last_reply", chars = chars).into_owned(),
                };
                self.state.pending_clipboard = Some(text);
                self.state.status = status;
            }
            None => {
                self.state.status = t!("status.nothing_to_copy").into_owned();
            }
        }
    }

    /// Stage the most recent fenced code block from the active session's
    /// assistant replies for clipboard copy (`Ctrl+X y`).
    pub fn copy_last_code_block(&mut self) {
        match crate::clipboard::copyable_last_code_block(&self.state) {
            Some(code) => {
                let lines = code.lines().count().max(1);
                let chars = code.chars().count();
                self.state.pending_clipboard = Some(code);
                self.state.status =
                    format!("Copied last code block ({lines} lines, {chars} chars)");
            }
            None => {
                self.state.status = "No code block found in recent assistant replies".into();
            }
        }
    }

    pub fn open_transcript_search(&mut self) {
        self.state.history_search.close();
        self.state.transcript_search.active = true;
        self.state.transcript_search.query.clear();
        self.state.transcript_search.matches.clear();
        self.state.transcript_search.selected = 0;
        self.update_transcript_search_matches();
    }

    pub fn update_transcript_search_matches(&mut self) {
        let query = self
            .state
            .transcript_search
            .query
            .trim()
            .to_ascii_lowercase();
        self.state.transcript_search.matches.clear();
        self.state.transcript_search.selected = 0;
        if query.is_empty() {
            return;
        }
        let Some(session) = self.active_session() else {
            return;
        };
        let mut found = Vec::new();
        for (idx, msg) in session.messages.iter().enumerate() {
            let text = &msg.content;
            let lower = text.to_ascii_lowercase();
            if let Some(pos) = lower.find(&query) {
                let start = crate::composer::clamp_char_boundary(text, pos.saturating_sub(24));
                let end = crate::composer::clamp_char_boundary(
                    text,
                    (pos + query.len() + 48).min(text.len()),
                );
                let excerpt = text[start..end].replace(['\n', '\r'], " ");
                found.push((idx, excerpt));
            }
        }
        self.state.transcript_search.matches = found;
    }

    pub fn open_history_search(&mut self) {
        self.state.transcript_search.close();
        let stashed = self.state.composer.clone();
        self.state.history_search = crate::model::HistorySearchState {
            active: true,
            query: String::new(),
            stashed_draft: stashed,
            matches: Vec::new(),
            selected: 0,
        };
        self.refresh_history_search_matches();
    }

    pub fn refresh_history_search_matches(&mut self) {
        let query = self.state.history_search.query.clone();
        self.state.history_search.matches = self
            .state
            .composer_history
            .fuzzy_search(&query)
            .into_iter()
            .take(8)
            .map(|(_, entry, _)| entry.to_owned())
            .collect();
        self.state.history_search.selected = 0;
    }

    pub fn accept_history_search(&mut self) {
        if let Some(entry) = self
            .state
            .history_search
            .selected_entry()
            .map(str::to_owned)
        {
            self.state.record_composer_undo_snapshot();
            self.state.set_composer_text(entry);
            self.state.composer_cursor = Some(self.state.composer.len());
        }
        self.state.history_search.close();
    }

    pub fn cancel_history_search(&mut self) {
        let stashed = std::mem::take(&mut self.state.history_search.stashed_draft);
        self.state.history_search.close();
        self.state.set_composer_text(stashed);
        self.state.composer_cursor = Some(self.state.composer.len());
    }

    /// A decision taking keyboard focus must also enter the visible pane.
    fn reveal_pending_decision(&mut self) {
        self.state.diff_preview.expanded = false;
        self.state.swarm_cockpit.close();
        self.state.artifact_picker.close();
        if self.state.scroll_mode == crate::cli::ScrollMode::Sticky {
            self.state.scroll_transcript_to_latest();
        }
    }

    pub fn show_pending_approval(&mut self) -> bool {
        let title = {
            let Some(approval) = self.state.approval.as_mut() else {
                self.state.status = t!("status.no_pending_approval").into_owned();
                return false;
            };

            approval.visible = true;
            approval.title.clone()
        };

        // The approval prompt renders in the transcript, UNDER the detail
        // overlays, yet takes key priority over all of them — an expanded
        // diff overlay left up would cover the very dialog now receiving
        // approve/deny keys. Collapse it (keep the preview open inline).
        self.reveal_pending_decision();
        self.state.approval_auto_open = true;
        self.state.focus = FocusPane::Composer;
        self.state.status = t!("status.approval_shown", title = title).into_owned();
        true
    }

    // ── UPCR-2026-023 AskUserQuestion picker driving ──────────────────
    // Mirrors the approval picker driving above: option toggle/navigation,
    // free-text capture, stepping through 1–4 questions, and submit.

    /// Move the highlighted row down within the active question.
    pub fn user_question_cursor_down(&mut self) {
        if let Some(entry) = self
            .state
            .user_question
            .as_mut()
            .and_then(UserQuestionPickerState::active_question_mut)
        {
            entry.move_cursor_down();
        }
    }

    /// Move the highlighted row up within the active question.
    pub fn user_question_cursor_up(&mut self) {
        if let Some(entry) = self
            .state
            .user_question
            .as_mut()
            .and_then(UserQuestionPickerState::active_question_mut)
        {
            entry.move_cursor_up();
        }
    }

    /// Toggle the highlighted option (or enter free-text editing on "Other").
    pub fn user_question_toggle(&mut self) {
        if let Some(entry) = self
            .state
            .user_question
            .as_mut()
            .and_then(UserQuestionPickerState::active_question_mut)
        {
            entry.toggle_cursor();
        }
    }

    /// Enter behavior: navigate + Enter must CHOOSE the highlighted option, not
    /// merely submit. Only Space toggled a selection, so an arrow-key highlight
    /// followed by Enter (the natural "confirm") sent an EMPTY answer — the tool
    /// result carried `answers:[{}]` and the model saw no selection (mini5 bug:
    /// "llm questions can not get user inputs"). If the active question has no
    /// answer yet and the highlight is on a real option row (not the free-text
    /// "Other" row), select it here. A question already answered via Space or
    /// free text is left untouched. Returns whether the active question is now
    /// answered, so the caller can refuse to submit an unanswered question
    /// rather than send an empty answer.
    pub fn user_question_commit_highlight(&mut self) -> bool {
        let Some(entry) = self
            .state
            .user_question
            .as_mut()
            .and_then(UserQuestionPickerState::active_question_mut)
        else {
            return false;
        };
        if !entry.has_answer() && entry.cursor < entry.free_text_row() {
            entry.toggle_cursor();
        }
        entry.has_answer()
    }

    /// Append a character into the active question's free-text "Other" box.
    pub fn user_question_push_free_text(&mut self, ch: char) {
        if let Some(entry) = self
            .state
            .user_question
            .as_mut()
            .and_then(UserQuestionPickerState::active_question_mut)
        {
            entry.editing_free_text = true;
            entry.cursor = entry.free_text_row();
            entry.free_text.push(ch);
        }
    }

    /// Delete the last character from the active question's free-text box.
    pub fn user_question_pop_free_text(&mut self) {
        if let Some(entry) = self
            .state
            .user_question
            .as_mut()
            .and_then(UserQuestionPickerState::active_question_mut)
        {
            entry.free_text.pop();
        }
    }

    /// True while the active question's "Other" box is capturing keystrokes.
    pub fn user_question_editing_free_text(&self) -> bool {
        self.state
            .user_question
            .as_ref()
            .and_then(UserQuestionPickerState::active_question)
            .is_some_and(|entry| entry.editing_free_text)
    }

    /// Step to the next question (Enter on a non-final question), or report that
    /// the picker is ready to submit when on the final question. Returns `true`
    /// when there are no more questions to step through (caller may submit).
    pub fn user_question_advance(&mut self) -> bool {
        let Some(picker) = self.state.user_question.as_mut() else {
            return false;
        };
        if let Some(entry) = picker.active_question_mut() {
            entry.editing_free_text = false;
        }
        if picker.is_last_question() {
            true
        } else {
            picker.focus_next_question();
            let active = picker.active + 1;
            let total = picker.questions.len();
            self.state.status =
                t!("status.question_progress", active = active, total = total).into_owned();
            false
        }
    }

    /// Step back to the previous question.
    pub fn user_question_back(&mut self) {
        if let Some(picker) = self.state.user_question.as_mut() {
            if let Some(entry) = picker.active_question_mut() {
                entry.editing_free_text = false;
            }
            picker.focus_prev_question();
        }
    }

    /// Build and consume the `user_question/respond` command for the pending
    /// picker, mirroring [`Self::respond_approval_command`]. Clears the picker
    /// and unblocks the run state.
    pub fn respond_user_question_command(&mut self) -> Option<AppUiCommand> {
        // A garbled/protocol-violation event with NO structured questions is not
        // submittable: any respond we form would either be rejected by the
        // backend validator (answers.len() must equal questions.len()) or carry
        // no answers at all. Refuse to submit WITHOUT consuming the picker so it
        // stays Esc-dismissible and recoverable (DO-NOT-SHIP #1/#2). The user
        // dismisses it via Esc; the turn is unblocked by the server-side
        // terminal, not a TUI respond.
        if self
            .state
            .user_question
            .as_ref()
            .is_some_and(|picker| picker.questions.is_empty())
        {
            self.state.status = t!("status.question_no_options").into_owned();
            return None;
        }

        let Some(picker) = self.state.user_question.take() else {
            self.state.status = t!("status.no_active_question").into_owned();
            return None;
        };

        let params = picker.to_respond_params();
        self.state.status = t!("status.answered_question", title = picker.title).into_owned();
        if self.state.active_turn().is_some() {
            self.state.set_run_state_in_progress();
        } else if self.state.run_state.is_active() {
            self.state.set_run_state_success();
        }
        self.state.user_question_auto_open = true;

        Some(AppUiCommand::RespondUserQuestion(params))
    }

    pub fn show_pending_user_question(&mut self) -> bool {
        let title = {
            let Some(picker) = self.state.user_question.as_mut() else {
                self.state.status = t!("status.no_pending_question").into_owned();
                return false;
            };
            picker.visible = true;
            picker.title.clone()
        };

        // Same as `show_pending_approval`: the picker takes key priority over
        // the expanded diff overlay but renders beneath it — collapse the
        // overlay so the user answers a dialog they can actually see.
        self.reveal_pending_decision();
        self.state.user_question_auto_open = true;
        self.state.focus = FocusPane::Composer;
        self.state.status = t!("status.question_shown", title = title).into_owned();
        true
    }

    pub fn read_task_output_command(&mut self) -> Option<AppUiCommand> {
        let Some(task) = self.state.active_task_context() else {
            self.state.status = t!("status.no_task_output_to_read").into_owned();
            return None;
        };

        let cursor = self
            .state
            .task_output_cursor(&task.session_id, &task.task_id);
        self.state.task_output.open(
            task.session_id.clone(),
            task.task_id.clone(),
            task.title.clone(),
            task.output_tail.clone(),
            cursor,
        );
        self.state.status = t!("status.requested_task_output", title = task.title).into_owned();

        Some(AppUiCommand::ReadTaskOutput(TaskOutputReadParams {
            session_id: task.session_id,
            task_id: task.task_id,
            cursor,
            limit_bytes: Some(TASK_OUTPUT_READ_LIMIT_BYTES),
        }))
    }

    /// Cancel the currently selected background task. Gives the task dock a
    /// user affordance (`x`) that sends `task/cancel`. The task-control command
    /// surface is gated on `harness.task_control.v1`, which the TUI now
    /// negotiates (see the `X-Octos-Ui-Features` header in `transport.rs`).
    /// Only Pending/Running tasks are cancellable; the resulting terminal state
    /// arrives via the `task/updated` notification.
    pub fn cancel_task_command(&mut self) -> Option<AppUiCommand> {
        // `x` in the Tasks pane: cancel the SELECTED task.
        let Some(task) = self.state.active_task() else {
            self.state.status = t!("status.no_task_to_cancel").into_owned();
            return None;
        };
        let (task_id, title, state) = (task.id.clone(), task.title.clone(), task.state);
        self.cancel_task_command_inner(task_id, title, state)
    }

    /// Esc with no live turn: cancel the first cancellable (Pending/Running)
    /// background task in the active session, regardless of the Tasks-pane
    /// selection — which may point at an older completed task after newer tasks
    /// were appended (`apply_task_update` pushes without moving the selection),
    /// so keying off the selected row alone would miss the running task. Returns
    /// `None` silently when nothing is cancellable, so plain Esc still just
    /// refocuses the composer.
    pub fn cancel_running_background_task_command(&mut self) -> Option<AppUiCommand> {
        let (task_id, title, state) = self.state.active_session().and_then(|session| {
            session
                .tasks
                .iter()
                .find(|task| {
                    matches!(
                        task.state,
                        TaskRuntimeState::Pending | TaskRuntimeState::Running
                    )
                })
                .map(|task| (task.id.clone(), task.title.clone(), task.state))
        })?;
        self.cancel_task_command_inner(task_id, title, state)
    }

    /// Shared body for `cancel_task_command` (`x`, selected task) and
    /// `cancel_running_background_task_command` (Esc, first running task): gate
    /// on cancellable state + the negotiated `harness.task_control.v1`
    /// capability, then emit `task/cancel`.
    fn cancel_task_command_inner(
        &mut self,
        task_id: TaskId,
        title: String,
        state: TaskRuntimeState,
    ) -> Option<AppUiCommand> {
        if !matches!(state, TaskRuntimeState::Pending | TaskRuntimeState::Running) {
            self.state.status = t!(
                "status.task_already_terminal",
                title = title,
                state = task_state_label(state)
            )
            .into_owned();
            return None;
        }
        // octos#1380: only send task/cancel when the server actually advertises
        // task control. Capabilities arrive via the authoritative
        // config/capabilities/list response (negotiated through the
        // X-Octos-Ui-Features header); until that lands, or against a server
        // that doesn't advertise harness.task_control.v1, the method is
        // unsupported — so disable the affordance with a clear status rather
        // than send a doomed RPC. We deliberately do NOT trust the in-band
        // session/opened slice, which serde-defaults to the full first-server
        // surface when the field is absent and would re-enable cancel against a
        // non-negotiating server (codex P1).
        let task_control_supported = self
            .state
            .capabilities
            .as_ref()
            .is_some_and(|capabilities| {
                capabilities.supports_method(octos_ui_protocol::ui_protocol::methods::TASK_CANCEL)
            });
        if !task_control_supported {
            self.state.status = t!("status.task_control_unavailable").into_owned();
            return None;
        }
        let session_id = self
            .state
            .active_session()
            .map(|session| session.id.clone());
        self.state.status = t!("status.requested_cancel", title = title).into_owned();
        Some(AppUiCommand::CancelTask(
            octos_ui_protocol::ui_protocol::TaskCancelParams {
                task_id,
                session_id,
                profile_id: None,
            },
        ))
    }

    /// Explicit Changes browser. Workspace reads never acquire a turn identity.
    pub fn open_changes_command(&mut self, scope: &str) -> Option<AppUiCommand> {
        if !matches!(scope.trim(), "" | "turn" | "workspace") {
            self.state.status = "/diff [turn|workspace]".into();
            return None;
        }
        let session_id = self.active_session()?.id.clone();
        let has_preview = self
            .state
            .approval
            .as_ref()
            .and_then(ApprovalModalState::diff_preview_id)
            .or_else(|| self.state.active_diff_preview_id())
            .is_some();
        let workspace = scope.trim() == "workspace" || (scope.trim().is_empty() && !has_preview);
        if !workspace && !has_preview {
            self.state.diff_preview = crate::model::DiffPreviewPaneState {
                active: true,
                expanded: true,
                browsing: true,
                files_open: true,
                error: Some(t!("status.no_diff_preview_id").into_owned()),
                ..Default::default()
            };
            self.state.focus = FocusPane::Transcript;
            return None;
        }
        let command = if workspace {
            if !self
                .state
                .capabilities
                .as_ref()
                .is_some_and(|c| c.supports_method("diff/workspace/get"))
            {
                self.state.status = t!("status.workspace_diff_unavailable").into_owned();
                self.state.diff_preview = crate::model::DiffPreviewPaneState {
                    active: true,
                    expanded: true,
                    browsing: true,
                    files_open: true,
                    workspace: true,
                    error: Some(self.state.status.clone()),
                    ..Default::default()
                };
                self.state.focus = FocusPane::Transcript;
                return None;
            }
            let request_id = format!(
                "diff-{}",
                octos_ui_protocol::ui_protocol::PreviewId::new().0
            );
            self.state.diff_preview = crate::model::DiffPreviewPaneState {
                active: true,
                loading: true,
                workspace: true,
                workspace_request_id: Some(request_id.clone()),
                ..Default::default()
            };
            AppUiCommand::GetWorkspaceDiff {
                session_id,
                profile_id: self.active_session_profile_id(),
                request_id,
            }
        } else {
            self.read_diff_preview_command()?
        };
        self.close_all_menus();
        self.state.diff_preview.expanded = true;
        self.state.diff_preview.browsing = true;
        self.state.diff_preview.files_open = true;
        self.state.focus = FocusPane::Transcript;
        Some(command)
    }

    pub fn read_diff_preview_command(&mut self) -> Option<AppUiCommand> {
        let Some(session_id) = self.active_session().map(|session| session.id.clone()) else {
            self.state.status = t!("status.no_session_for_diff").into_owned();
            return None;
        };
        let preview_id = self
            .state
            .approval
            .as_ref()
            .and_then(ApprovalModalState::diff_preview_id)
            .or_else(|| self.state.active_diff_preview_id());
        let Some(preview_id) = preview_id else {
            self.state.status = t!("status.no_diff_preview_id").into_owned();
            return None;
        };

        self.state.diff_preview.open_loading(preview_id.clone());
        // Move focus out of the composer so the diff-view keys
        // (`[`/`]`/`c`/`v`) become active — they are gated on
        // `focus != FocusPane::Composer` to preserve text input.
        // Esc (close_modal) restores focus to Composer.
        self.state.focus = FocusPane::Transcript;
        self.state.status = t!("status.requested_diff_preview").into_owned();
        Some(AppUiCommand::GetDiffPreview(DiffPreviewGetParams {
            session_id,
            preview_id,
        }))
    }

    pub fn close_modal(&mut self) -> bool {
        if let Some(approval) = self.state.approval.as_mut()
            && approval.visible
        {
            approval.visible = false;
            self.state.approval_auto_open = false;
            self.state.status = t!("status.approval_pane_hidden").into_owned();
            return true;
        }

        if let Some(picker) = self.state.user_question.as_mut()
            && picker.visible
        {
            picker.visible = false;
            self.state.user_question_auto_open = false;
            self.state.status = t!("status.question_pane_hidden").into_owned();
            return true;
        }

        if self.state.task_output.active {
            self.state.task_output.close();
            self.state.status = t!("status.closed_task_output").into_owned();
            return true;
        }

        if self.state.artifact_detail.active {
            self.state.artifact_detail.close();
            self.state.status = t!("status.closed_artifact_detail").into_owned();
            return true;
        }

        if self.state.thread_graph_detail.active {
            self.state.thread_graph_detail.close();
            self.state.status = t!("status.closed_thread_graph").into_owned();
            return true;
        }

        if self.state.turn_state_detail.active {
            self.state.turn_state_detail.close();
            self.state.status = t!("status.closed_turn_state").into_owned();
            return true;
        }

        if self.state.diff_preview.active {
            self.state.diff_preview.close();
            self.state.status = t!("status.closed_inline_diff").into_owned();
            return true;
        }

        false
    }

    pub fn show_diff_preview_placeholder(&mut self) {
        self.state.status = t!("status.diff_preview_unavailable").into_owned();
    }

    pub fn select_next_diff_hunk(&mut self) {
        self.state.diff_preview.select_next_hunk();
        if let Some(context) = self.state.diff_preview.selected_hunk_context() {
            self.state.status = t!(
                "status.selected_diff_hunk",
                path = context.path,
                header = context.hunk_header
            )
            .into_owned();
        } else {
            self.state.status = t!("status.no_diff_hunk").into_owned();
        }
    }

    pub fn select_prev_diff_hunk(&mut self) {
        self.state.diff_preview.select_prev_hunk();
        if let Some(context) = self.state.diff_preview.selected_hunk_context() {
            self.state.status = t!(
                "status.selected_diff_hunk",
                path = context.path,
                header = context.hunk_header
            )
            .into_owned();
        } else {
            self.state.status = t!("status.no_diff_hunk").into_owned();
        }
    }

    /// `v` while the inline diff preview is open: toggle unified <->
    /// side-by-side. Gated on the last drawn width — below the side-by-side
    /// minimum the renderer falls back to unified anyway, so the toggle stays
    /// a no-op with an explanatory status instead of arming an invisible mode.
    pub fn toggle_diff_view_mode(&mut self) {
        if !self.state.diff_preview.active {
            return;
        }
        if !self.state.diff_side_by_side_toggle_enabled() {
            self.state.status = t!(
                "status.diff_view_too_narrow",
                min = crate::model::DIFF_SIDE_BY_SIDE_MIN_WIDTH
            )
            .into_owned();
            return;
        }
        self.state.diff_preview.toggle_view_mode();
        // Unified and side-by-side layouts can have different physical line
        // counts. Keep the current from-bottom position when it is still
        // reachable, but never retain an offset above the new layout's top.
        let max_scroll = crate::app::diff_preview_overlay_max_scroll(
            &self.state,
            crate::theme::Palette::for_theme(self.state.theme),
        );
        self.state.diff_preview.scroll = self.state.diff_preview.scroll.min(max_scroll);
        self.state.status = if self.state.diff_preview.side_by_side {
            t!("status.diff_view_side_by_side").into_owned()
        } else {
            t!("status.diff_view_unified").into_owned()
        };
    }

    pub fn stage_selected_diff_context(&mut self) {
        let Some(context) = self.state.diff_preview.selected_hunk_context() else {
            self.state.status = t!("status.no_diff_hunk_context").into_owned();
            return;
        };
        let path = context.path.clone();
        let prompt = diff_hunk_context_prompt(&context);

        if !self.state.composer.trim().is_empty() {
            self.state.composer_cursor = None;
            self.state.insert_composer_text("\n\n");
        }
        self.state.insert_composer_text(&prompt);
        self.state.status = t!("status.added_diff_context", path = path).into_owned();

        self.state.focus = FocusPane::Composer;
        self.state.scroll_transcript_to_latest();
    }

    /// Error handling with the hydrate arm removed — used by the
    /// `ClientEvent::HydrateError` path (#22b-r1), where attribution was
    /// already resolved by the transport and the per-session marker released;
    /// re-running the hydrate matcher would take the unattributed clear-all
    /// fallback on the re-emitted message.
    fn apply_non_hydrate_error(&mut self, code: String, message: String) -> Option<AppUiCommand> {
        self.apply_attributed_error(code, message, None, None)
    }

    fn apply_attributed_error(
        &mut self,
        code: String,
        message: String,
        attributed_method: Option<&str>,
        attributed_request_id: Option<&str>,
    ) -> Option<AppUiCommand> {
        let is_workspace_diff_error = match attributed_method {
            Some("diff/workspace/get") => {
                attributed_request_id.is_none()
                    || self
                        .state
                        .diff_preview
                        .workspace_request_id
                        .as_deref()
                        .is_none_or(|id| attributed_request_id == Some(id))
            }
            Some(_) => false,
            None => {
                message.contains("diff/workspace/get")
                    && (!message.contains(" request ")
                        || self
                            .state
                            .diff_preview
                            .workspace_request_id
                            .as_ref()
                            .is_some_and(|id| message.contains(id)))
            }
        };
        if self.state.diff_preview.workspace
            && self.state.diff_preview.loading
            && is_workspace_diff_error
        {
            self.state.diff_preview.loading = false;
            self.state.diff_preview.error = Some(message.clone());
        }
        if matches!(
            attributed_method,
            Some(octos_ui_protocol::ui_protocol::methods::PROFILE_SET_DEFAULT)
        ) {
            self.state.status =
                t!("status.profile_default_failed", error = message.clone()).into_owned();
            self.refresh_active_menu_if_open();
            return None;
        }
        if matches!(
            attributed_method,
            Some(octos_ui_protocol::ui_protocol::methods::PROFILE_DELETE)
        ) {
            self.state.status =
                t!("status.profile_delete_failed", error = message.clone()).into_owned();
            self.refresh_active_menu_if_open();
            return None;
        }
        if matches!(
            attributed_method,
            Some(crate::model::APPUI_METHOD_SNAPSHOT_RESTORE)
        ) {
            self.state.pending_snapshot_restore = None;
        }
        if let Some(sid) = self.active_session().map(|s| s.id.clone()) {
            self.state
                .oasp_telemetry
                .entry(sid)
                .or_default()
                .record_error_if_eviction(&code, &message);
        }
        let error = AppUiError { code, message };
        match AppUiEvent::Error(error) {
            AppUiEvent::Error(error) => {
                // OUTER_LOOP_REVIEW #12: an attributed `session/hydrate`
                // failure/cancellation answers the in-flight request — clear
                // every session's marker so a later resume/reconnect can
                // re-dispatch. Errors carry no session attribution (same
                // discipline as the `/btw` arm below); concurrent in-flight
                // hydrates across sessions fail together, which is the safe
                // direction (a spurious clear only re-permits a cheap probe).
                //
                // #20 (ymote P1): the marker latches forever when the command
                // never gets an answer — match the FULL set of shapes the
                // transport produces for this method, mirroring the `/btw` and
                // `turn/steer` exhaustiveness discipline immediately below:
                //   - response error/cancel formats the method FIRST
                //     ("session/hydrate …"),
                //   - pre-send rejections name the method in fixed trailers
                //     (pending-cap refusal) or prefixes (oversized frame,
                //     send failure, result decode).
                //
                // `/btw` failure/cancellation. Match ONLY the two shapes the
                // transport actually produces for an aside — the response
                // error/cancel ("{method} request {id} …" formats the method
                // FIRST) and the pre-send pending-cap rejection (its fixed
                // trailer names the method) — never a bare substring: an
                // unrelated error merely echoing "session/btw" (e.g. inside a
                // session key) must fall through to the normal error handling
                // below, not be swallowed by this early return. Errors carry
                // no session attribution; with concurrent asides across
                // sessions all answering cards fail together (rare; each card
                // invites a retry). CRUCIALLY: an aside failure is NOT a
                // turn/transport failure — return before the generic path
                // below flips the run state to error for a perfectly healthy
                // main turn.
                let is_btw_error = match attributed_method {
                    Some(octos_ui_protocol::ui_protocol::methods::SESSION_BTW) => true,
                    Some(_) => false,
                    None => {
                        error.message.starts_with("session/btw ")
                            || (error.code == "too_many_pending_requests"
                                && message_is_pending_cap_for_method(
                                    &error.message,
                                    octos_ui_protocol::ui_protocol::methods::SESSION_BTW,
                                ))
                            || (error.code == "invalid_result"
                                && message_is_invalid_result_for_method(
                                    &error.message,
                                    octos_ui_protocol::ui_protocol::methods::SESSION_BTW,
                                ))
                            || (error.code == "frame_too_large"
                                && message_is_frame_too_large_for_method(
                                    &error.message,
                                    octos_ui_protocol::ui_protocol::methods::SESSION_BTW,
                                ))
                    }
                };
                if is_btw_error && self.state.fail_btw_answering(&error.message) > 0 {
                    self.state.status = t!("status.btw_failed").into_owned();
                    return None;
                }
                // octos#1807: a dead `turn/steer` falls back to STAGING its
                // prompt so the typed text is never lost. Same
                // attribution discipline as `/btw` above — match ONLY the
                // shapes the transport actually produces for this method
                // (response error/cancel formats the method FIRST; the
                // pre-send rejections carry fixed method-naming trailers) —
                // and, crucially, EARLY-RETURN: a steer failing says nothing
                // about the MAIN turn, which is still streaming; falling
                // through would flip the run state to Error under a healthy
                // turn. `invalid_result` means the response ARRIVED (the
                // server acted — steered or started a turn) but did not
                // decode: re-staging would submit the text twice, so only
                // the stash entry is consumed (the optimistic row + the
                // server's own echo keep the transcript truthful).
                let is_steer_error = match attributed_method {
                    Some(crate::model::APPUI_METHOD_TURN_STEER) => true,
                    Some(_) => false,
                    None => {
                        error.message.starts_with("turn/steer ")
                            || (error.code == "too_many_pending_requests"
                                && message_is_pending_cap_for_method(
                                    &error.message,
                                    crate::model::APPUI_METHOD_TURN_STEER,
                                ))
                            || (error.code == "frame_too_large"
                                && message_is_frame_too_large_for_method(
                                    &error.message,
                                    crate::model::APPUI_METHOD_TURN_STEER,
                                ))
                            || (error.code == "transport_send"
                                && message_is_transport_send_for_method(
                                    &error.message,
                                    crate::model::APPUI_METHOD_TURN_STEER,
                                ))
                            || (error.code == "invalid_result"
                                && message_is_invalid_result_for_method(
                                    &error.message,
                                    crate::model::APPUI_METHOD_TURN_STEER,
                                ))
                    }
                };
                if is_steer_error {
                    if let Some(pending) = self.state.pending_turn_steers.pop_front() {
                        if error.code != "invalid_result" {
                            self.state.withdraw_steered_user_prompt(
                                &pending.session_id,
                                &pending.turn_id,
                                &pending.prompt,
                            );
                            self.state
                                .stage_prompt_back(&pending.session_id, pending.prompt);
                            self.state.status = t!("status.message_staged").into_owned();
                            return None;
                        }
                    }
                    self.state.status = t!(
                        "status.error_code_message",
                        code = error.code,
                        message = error.message
                    )
                    .into_owned();
                    return None;
                }
                // A configured local profile may still lack its required LLM
                // selection (for example immediately after profile creation).
                // `session/open` reports that as the structured
                // `profile_unconfigured` kind. Treat it as a setup transition,
                // not a terminal session error: open the provider step for the
                // remembered target profile and leave the UI idle/usable.
                let is_unconfigured_session_open = error.code == "profile_unconfigured"
                    && error.message.starts_with("session/open ");
                if is_unconfigured_session_open
                    && let Some(profile_id) = self.current_profile_for_onboarding()
                {
                    self.state.onboarding.profile_id = Some(profile_id.clone());
                    self.state.onboarding.creating_new_profile = false;
                    self.close_all_menus();
                    self.open_menu(MenuId::from(crate::menu::registry::MENU_ONBOARD));
                    self.state.status =
                        t!("status.profile_model_setup_required", profile = profile_id)
                            .into_owned();
                    self.state.push_activity(
                        ActivityItem::new(ActivityKind::Warning, error.code, error.message)
                            .with_detail("opened model setup"),
                    );
                    self.state.set_run_state_idle();
                    return None;
                }
                // A staged-drain SubmitPrompt can die at the TRANSPORT layer —
                // no turn/started or terminal will ever arrive for it, so the
                // FIFO in-flight gate would wedge the session's remaining
                // staged queue (codex P2 on the gate). Release PRECISELY
                // (codex round-3: an over-broad clear drops gates whose
                // turn/start is still alive → concurrent submits), and
                // RE-STAGE the dead submit's prompt from the gate (P2 tri-repo
                // #246: the drain already pulled it off the queue, so a bare
                // release LOST it — "queue 3 prompts, hit a reconnect burst →
                // the drained one vanishes"):
                //
                // * `request_cancelled` carries "{method} request {id}
                //   cancelled: {reason}" — only a dead `turn/start` affects
                //   the gate, and cancellation is cancel-ALL (disconnect /
                //   skipped frame), so every in-flight turn/start died with
                //   it: re-stage every gate's prompt into its own session.
                // * send-layer refusals (`send_failed`,
                //   `too_many_pending_requests`, `transport_send`) carry no
                //   method attribution; the staged submit rides the ACTIVE
                //   session's follow-up queue, so release that gate only.
                // * recoverable parser noise (`malformed_frame`, skipped
                //   frames themselves) cancels nothing — their pending
                //   requests emit their own `request_cancelled` events.
                //
                // Each re-stage leaves a BACKOFF-only gate and deliberately
                // does NOT wake the drain: the transport just failed, so an
                // immediate resubmit would spin submit→fail→re-stage at
                // event-loop speed (and a repeat wire error before the retry
                // must not re-stage the same prompt twice). The per-tick
                // `drain_staged_backstop` retries on the gate-TTL cadence.
                let restaged = match error.code.as_str() {
                    "request_cancelled"
                        if error
                            .message
                            .starts_with(octos_ui_protocol::ui_protocol::methods::TURN_START) =>
                    {
                        let gates: Vec<(SessionKey, StagedSubmitGate)> =
                            self.state.staged_submit_in_flight.drain().collect();
                        let mut restaged = false;
                        for (session_id, gate) in gates {
                            restaged |= self.restage_dead_staged_submit(&session_id, gate);
                            // EVERY drained gate comes back as a FRESH backoff
                            // — including backoff-only ones (codex fold: a
                            // repeat error must extend the backoff, not strip
                            // it and let the tick backstop retry immediately).
                            self.state
                                .staged_submit_in_flight
                                .insert(session_id, StagedSubmitGate::backoff());
                        }
                        restaged
                    }
                    "send_failed" | "too_many_pending_requests" | "transport_send" => {
                        let active = self
                            .state
                            .active_session()
                            .map(|session| session.id.clone());
                        if let Some(session_id) = active
                            && let Some(gate) =
                                self.state.staged_submit_in_flight.remove(&session_id)
                        {
                            let restaged = self.restage_dead_staged_submit(&session_id, gate);
                            // Fresh backoff for BOTH gate kinds (see above).
                            self.state
                                .staged_submit_in_flight
                                .insert(session_id, StagedSubmitGate::backoff());
                            restaged
                        } else {
                            false
                        }
                    }
                    _ => false,
                };
                // M22-B: route `profile/local/create` failures back
                // into the onboarding step so the user lands on a
                // typed recovery instead of a generic status line.
                //
                // Order matters here:
                //
                // 1. Transport-level codes (`transport_read`,
                //    `transport_send`, `malformed_frame`) take
                //    PRECEDENCE: even if the message text mentions
                //    `profile/local/create`, the failure is a wire-
                //    level event, not a profile rejection. Clear the
                //    pending flag so the user can retry without
                //    pretending the username was at fault.
                // 2. Otherwise attribution requires a POSITIVE
                //    signal — a known local-create error code or an
                //    explicit method-prefixed error message
                //    (`profile/local/create request tui-N failed: …`,
                //    see `error_response_to_app_event`). The bare
                //    `local_profile_create_pending` boolean is NOT
                //    enough on its own because an unrelated RPC
                //    failing during the pending window would
                //    otherwise be misclassified.
                // Codes the client raises that are NOT profile-
                // level rejections. The substring check below MUST
                // NOT route these through profile recovery even
                // when the message names `profile/local/create` —
                // the wire/policy/cancellation failure is not a
                // field problem.
                let is_client_synth_error = matches!(
                    error.code.as_str(),
                    "transport_read"
                        | "transport_send"
                        | "malformed_frame"
                        | "malformed_json"
                        | "frame_too_large"
                        | "readonly"
                        | "too_many_pending_requests"
                        | "request_cancelled"
                );
                let attribute_to_local_create = !is_client_synth_error
                    && (attributed_method == Some(crate::model::APPUI_METHOD_PROFILE_LOCAL_CREATE)
                        || (attributed_method.is_none()
                            && (is_local_create_error_code(&error.code)
                                || error.message.contains("profile/local/create"))));

                // Of those, only the codes that DEFINITIVELY end the
                // in-flight local-create request should clear the
                // pending snapshot. Generic `too_many_pending_requests`,
                // `frame_too_large`, and `malformed_json` can fire
                // on OTHER commands while the local-create response
                // is still on its way; clearing the snapshot in
                // that case would let a second create dispatch
                // (the overlapping-create finding) and could
                // misattribute the eventual response to a stale
                // pending tracker.
                //
                // The conservative set is:
                //   - `transport_read`/`transport_send`: wire-level
                //     break → no response will arrive for ANY in-
                //     flight request including the local-create.
                //   - Other client-synth codes (`request_cancelled`,
                //     `readonly`, `frame_too_large`,
                //     `too_many_pending_requests`) when the message
                //     names `profile/local/create`: the rejection
                //     is attributed to the local-create RPC itself
                //     (cancellation, pre-send policy/encoding/queue
                //     gate) so the request is GONE.
                //
                // `malformed_frame` and `malformed_json` are
                // recoverable parser errors — the transport stays
                // connected and `pending_requests` is not drained,
                // so the original `profile/local/create` response
                // can still arrive. Clearing the pending flag for
                // those would allow a duplicate create and
                // misattribute the eventual response.
                let names_local_create = error.message.contains("profile/local/create");
                let cancels_in_flight_create =
                    matches!(error.code.as_str(), "transport_read" | "transport_send")
                        || (matches!(
                            error.code.as_str(),
                            "request_cancelled"
                                | "readonly"
                                | "frame_too_large"
                                | "too_many_pending_requests"
                        ) && names_local_create);
                let is_transport_error = matches!(
                    error.code.as_str(),
                    "transport_read" | "transport_send" | "malformed_frame"
                );
                // Same attribution scheme for the staged provider RPCs
                // (Test / Save / Fetch models): the error format is
                // "{method} request tui-N failed: …", so a message naming
                // the method positively identifies the dead request; a
                // wire-level break kills every in-flight request including
                // this one. Clearing `provider_pending` here is what
                // un-wedges the staged model-config surface — the flag gates
                // re-dispatch AND every staged edit, so a failed test used
                // to freeze the whole menu on "Testing connection…" forever
                // (mini4: profile/llm/test rejected with auth_scope_violation
                // → stuck spinner + "provider test already in progress").
                let names_provider_rpc = [
                    crate::model::APPUI_METHOD_PROFILE_LLM_TEST,
                    crate::model::APPUI_METHOD_PROFILE_LLM_UPSERT,
                    crate::model::APPUI_METHOD_PROFILE_LLM_FETCH_MODELS,
                    // A research-lane save is a staged-wizard RPC too (PR384
                    // review P2-c): without this, a rejected lane upsert (e.g.
                    // the #1775 api_key-without-env rule on manual providers)
                    // freezes the wizard for the full 30s sweep and then shows
                    // a misleading "timeout" instead of the server's reason.
                    crate::model::APPUI_METHOD_PROFILE_SUB_PROVIDERS_UPSERT,
                ]
                .iter()
                .any(|method| error.message.contains(method));
                let cancels_in_flight_provider = self.state.onboarding.provider_pending.is_some()
                    && (names_provider_rpc
                        || matches!(error.code.as_str(), "transport_read" | "transport_send"));
                if cancels_in_flight_provider {
                    self.state.onboarding.provider_pending = None;
                    self.state.onboarding.provider_pending_since = None;
                    self.state.onboarding.pending_research_lane_key = None;
                    self.state.onboarding.last_message = Some(
                        t!("status.provider_request_failed", message = error.message).into_owned(),
                    );
                    self.refresh_active_menu_if_open();
                }
                if cancels_in_flight_create && self.state.onboarding.local_profile_create_pending {
                    self.state.onboarding.local_profile_create_pending = false;
                    self.state.onboarding.local_profile_create_pending_username = None;
                    self.state.status = if is_transport_error {
                        t!(
                            "status.local_create_cancelled_transport",
                            code = error.code,
                            message = error.message
                        )
                        .into_owned()
                    } else {
                        t!(
                            "status.local_create_cancelled",
                            code = error.code,
                            message = error.message
                        )
                        .into_owned()
                    };
                } else if error.code == "frame_too_large" {
                    // Recoverable pre-send rejection: the frame (e.g. a large
                    // inline turn input or paste) exceeded the 1 MB UI-protocol
                    // cap. The connection + session are fine — surface an
                    // actionable message rather than a raw "Error [...]" and do
                    // NOT wedge the session in Error (mini5: a 1.1 MB inline send
                    // left the session stuck in Error, unrecoverable). The
                    // local-create attribution above runs first so the wizard's
                    // pending-clear is preserved.
                    self.state.status =
                        t!("status.message_too_large", message = error.message).into_owned();
                } else if is_client_synth_error {
                    // Surfaced for the user but does NOT touch the
                    // local-create pending state.
                    self.state.status = t!(
                        "status.error_code_message",
                        code = error.code,
                        message = error.message
                    )
                    .into_owned();
                } else if attribute_to_local_create {
                    self.state
                        .onboarding
                        .apply_local_profile_error(&error.code, &error.message);
                    let recovery_message_and_focus = self
                        .state
                        .onboarding
                        .local_profile_recovery
                        .as_ref()
                        .map(|recovery| (recovery.message.clone(), recovery.focus_field));
                    if let Some((message, focus_field)) = recovery_message_and_focus {
                        self.state.status =
                            t!("status.local_profile_setup_blocked", message = message)
                                .into_owned();
                        self.refresh_active_menu_if_open();
                        self.focus_local_profile_field(focus_field);
                    } else {
                        self.state.status = t!(
                            "status.error_code_message",
                            code = error.code,
                            message = error.message
                        )
                        .into_owned();
                    }
                } else {
                    self.state.status = t!(
                        "status.error_code_message",
                        code = error.code,
                        message = error.message
                    )
                    .into_owned();
                }
                self.state.push_activity(
                    ActivityItem::new(
                        ActivityKind::Error,
                        error.code.clone(),
                        error.message.clone(),
                    )
                    .with_detail("app-ui error"),
                );
                // Written LAST so the re-queue outcome is what the user reads
                // (the raw error stays visible on the activity feed and the
                // run-state chip below).
                if restaged {
                    self.state.status = t!("status.staged_submit_requeued").into_owned();
                }
                if error.code == "frame_too_large" {
                    // Recoverable — keep the session usable (idle) instead of
                    // wedging it in Error on an oversized inline send.
                    self.state.set_run_state_idle();
                } else {
                    self.state.set_run_state_error(error.message);
                }
                None
            }
            _ => unreachable!("constructed as Error above"),
        }
    }

    pub fn apply_client_event(&mut self, event: ClientEvent) -> Option<AppUiCommand> {
        if !matches!(event, ClientEvent::App(_)) {
            self.state.bump_messages_revision();
        }
        if matches!(
            event,
            ClientEvent::SessionHydrate(_) | ClientEvent::SessionHydrateContext(_)
        ) {
            self.state.prune_bounded_turn_caches();
        }
        match event {
            ClientEvent::App(event) => self.apply_event(*event),
            // #22b-r1: transport-attributed hydrate failure — release ONLY
            // this session's marker, then surface the original error shape.
            // The message re-emit bypasses `apply_event`'s hydrate arm (its
            // five-shape matcher would take the unattributed clear-all
            // fallback), because attribution was already resolved here.
            ClientEvent::HydrateError(event) => {
                self.state.hydrate_in_flight.remove(&event.session_id);
                self.apply_non_hydrate_error(event.code, event.message)
            }
            ClientEvent::RpcError(event) => self.apply_attributed_error(
                event.code,
                event.message,
                Some(&event.method),
                event.request_id.as_deref(),
            ),
            ClientEvent::ProfileList(result) => {
                self.state.onboarding.available_profiles =
                    result.profiles.into_iter().map(|p| p.profile_id).collect();
                self.state.onboarding.default_profile = result.default_profile_id;
                self.refresh_active_menu_if_open();
                None
            }
            ClientEvent::ProfileSetDefault(result) => {
                self.state.onboarding.default_profile = Some(result.default_profile_id.clone());
                self.state.status =
                    t!("status.profile_default_set", profile = result.profile_id).into_owned();
                self.refresh_active_menu_if_open();
                self.refresh_profiles()
            }
            ClientEvent::ProfileDelete(result) => {
                if let Some(default_id) = result.default_profile_id {
                    self.state.onboarding.default_profile = Some(default_id);
                }
                self.state
                    .onboarding
                    .available_profiles
                    .retain(|id| id != &result.profile_id);
                self.state.status =
                    t!("status.profile_deleted", profile = result.profile_id).into_owned();
                self.refresh_active_menu_if_open();
                self.refresh_profiles()
            }
            ClientEvent::ContextLifecycle(event) => {
                // First run the ordinary typed lifecycle reducer, then overlay
                // the additive raw fields discarded by the pinned octos-core.
                // Diagnostics are display-only and never enter the transcript
                // or feed policy back to OUP.
                let command = self.apply_event(*event.event);
                let semantic_cache_advertised =
                    event.semantic_cache_advertised.unwrap_or_else(|| {
                        self.state
                            .capabilities
                            .as_ref()
                            .is_some_and(|capabilities| {
                                capabilities.supports_feature(
                                    crate::model::APPUI_FEATURE_CONTEXT_SEMANTIC_CACHE_V1,
                                )
                            })
                    });
                let diagnostics = semantic_cache_advertised
                    .then_some(event.diagnostics)
                    .flatten();
                if let Some(ref diag) = diagnostics {
                    self.state
                        .oasp_telemetry
                        .entry(event.session_id.clone())
                        .or_default()
                        .record_cache_diagnostics(
                            diag.cache_epoch_id.as_deref(),
                            diag.last_cache_invalidation_reason.as_deref(),
                        );
                }
                self.state
                    .context_lifecycle_mut(&event.session_id)
                    .cache_diagnostics = diagnostics;
                self.refresh_active_menu_if_open();
                command
            }
            ClientEvent::BackendRelaunched => self.reconcile_after_backend_relaunch(),
            ClientEvent::BackendConnectionEpoch => {
                // Queued by the stdio transport BEFORE any frame of the
                // replacement child is read: from here on, every live-reply
                // latch belongs to the new process; everything stamped earlier
                // is the dead child's and `BackendRelaunched` will fail it.
                self.state.bump_connection_epoch();
                None
            }
            ClientEvent::Capabilities(event) => {
                let follow_up = self.apply_capabilities_event(event);
                self.refresh_active_menu_if_open();
                follow_up
            }
            ClientEvent::LaunchResolve(result) => {
                let follow_up = self.apply_launch_resolve_event(result);
                self.refresh_active_menu_if_open();
                follow_up
            }
            ClientEvent::WorkspaceDiff { request_id, result } => {
                if self.state.diff_preview.workspace_request_id.as_ref() == Some(&request_id)
                    && self
                        .active_session()
                        .is_some_and(|s| s.id == result.preview.session_id)
                {
                    self.state.diff_preview.apply_result(result);
                    self.state.diff_preview.scroll = usize::MAX;
                }
                None
            }
            ClientEvent::DiffPreview(result) => {
                self.apply_diff_preview_result(result);
                None
            }
            ClientEvent::ModelList(event) => {
                self.apply_model_list_event(event);
                self.refresh_active_menu_if_open();
                None
            }
            ClientEvent::ModelSelect(event) => {
                let target_session = event.result.session_id.clone();
                self.apply_model_select_event(event);
                self.refresh_active_menu_if_open();
                self.take_startup_prompt_command(&target_session)
            }
            ClientEvent::McpStatus(event) => {
                self.apply_mcp_status_event(event);
                self.refresh_active_menu_if_open();
                None
            }
            ClientEvent::McpConfigList(event) => {
                self.apply_mcp_config_list_event(event);
                self.refresh_active_menu_if_open();
                None
            }
            ClientEvent::McpConfigMutation(event) => {
                self.apply_mcp_config_mutation_event(event);
                self.refresh_active_menu_if_open();
                self.mcp_config_list_command()
            }
            ClientEvent::PermissionProfile(event) => {
                // M22-D: if we just applied a staged onboarding
                // permission profile and `session/status/read` is
                // advertised, refresh status so the runtime policy
                // stamp arrives and the mismatch validator runs.
                // `PermissionProfileSetResult` itself does not carry
                // the stamp, so without this refresh the user would
                // never see a clamp warning.
                let session_id = event.session_id.clone();
                self.apply_permission_profile_event(event);
                self.refresh_active_menu_if_open();
                if self.state.onboarding.staged_permission_profile.is_some()
                    && self.state.capabilities.as_ref().is_some_and(|caps| {
                        caps.supports_method(crate::model::APPUI_METHOD_SESSION_STATUS_READ)
                    })
                {
                    return Some(AppUiCommand::ReadSessionStatus(
                        crate::model::SessionStatusReadParams { session_id },
                    ));
                }
                None
            }
            ClientEvent::SessionHydrate(result) => {
                if let Some(turn) = self.hydrate_predates_observed_terminal(&result) {
                    return self.refresh_stale_hydrate_once(&result.session_id, turn);
                }
                let drain = self.apply_session_hydrate_result(result);
                self.refresh_active_menu_if_open();
                drain
            }
            ClientEvent::SessionHydrateContext(event) => {
                if let Some(turn) = self.hydrate_predates_observed_terminal(&event.result) {
                    return self.refresh_stale_hydrate_once(&event.result.session_id, turn);
                }
                let session_id = event.result.session_id.clone();
                let drain = self.apply_session_hydrate_result(event.result);
                let diagnostics = self
                    .state
                    .capabilities
                    .as_ref()
                    .is_some_and(|capabilities| {
                        capabilities
                            .supports_feature(crate::model::APPUI_FEATURE_CONTEXT_SEMANTIC_CACHE_V1)
                    })
                    .then_some(event.diagnostics)
                    .flatten();
                self.state
                    .context_lifecycle_mut(&session_id)
                    .cache_diagnostics = diagnostics;
                self.refresh_active_menu_if_open();
                drain
            }
            ClientEvent::SessionList(result) => {
                self.apply_session_list_result(result);
                self.refresh_active_menu_if_open();
                if self.state.startup_continue_last {
                    self.state.startup_continue_last = false;
                    if let Some(latest) = self.state.resume_sessions.first().cloned() {
                        let cwd = self
                            .effective_workspace_root()
                            .map(|p| p.to_string_lossy().into_owned());
                        let profile_id = self.state.onboarding.launch_profile_id.clone();
                        self.state.status =
                            format!("Continuing most recent session {}…", latest.id);
                        return Some(AppUiCommand::OpenSession(
                            octos_ui_protocol::ui_protocol::SessionOpenParams {
                                client_commands: None,
                                session_id: octos_core::SessionKey(latest.id),
                                topic: None,
                                profile_id,
                                cwd,
                                sandbox: None,
                                after: None,
                                session_ref: None,
                                work_mode: None,
                            },
                        ));
                    }
                }
                None
            }
            ClientEvent::GoalOperatorTransition(val) => {
                let action = val
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or("transition");
                self.state.status = format!("Goal operator transition `{action}` applied.");
                None
            }
            ClientEvent::CronList(result) => {
                self.state.cron_jobs_count = Some(result.count);
                let gw = if result.gateway_running {
                    "gateway running"
                } else {
                    "gateway idle"
                };
                let mut lines = Vec::new();
                if let Some(arr) = result.jobs.as_array() {
                    for job in arr {
                        let id = job.get("id").and_then(Value::as_str).unwrap_or("?");
                        let enabled = job.get("enabled").and_then(Value::as_bool).unwrap_or(true);
                        let sched = job
                            .get("schedule")
                            .map(|s| s.to_string())
                            .unwrap_or_else(|| "?".into());
                        let msg = job
                            .get("message")
                            .or_else(|| job.get("name"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        lines.push(format!(
                            "- `{id}` [{}] {sched} — {msg}",
                            if enabled { "enabled" } else { "paused" }
                        ));
                    }
                }
                let body = if lines.is_empty() {
                    "No scheduled cron jobs configured.\nUse `/schedule cron \"*/5 * * * *\" <prompt>` to add one."
                        .to_string()
                } else {
                    lines.join("\n")
                };
                self.state.artifact_detail = crate::model::ArtifactDetailState {
                    active: true,
                    title: format!("Scheduled Jobs ({})", result.count),
                    subtitle: format!(
                        "{gw}{}",
                        if result.truncated {
                            " · truncated"
                        } else {
                            ""
                        }
                    ),
                    content: body,
                    scroll: 0,
                };
                self.state.status = format!(
                    "Scheduled jobs: {} ({gw}{})",
                    result.count,
                    if result.truncated { ", truncated" } else { "" }
                );
                None
            }
            ClientEvent::CronMutation { summary, .. } => {
                self.state.status = format!("Schedule updated: {summary}");
                None
            }
            ClientEvent::MonitorList(monitors) => {
                let count = monitors.len();
                let mut lines = Vec::new();
                for m in &monitors {
                    let interval = m
                        .interval_seconds
                        .map(|s| format!(" every {s}s"))
                        .unwrap_or_default();
                    let cmd = m.argv.join(" ");
                    lines.push(format!(
                        "- `{}` ({}) [{}] {}{interval} — `{cmd}`",
                        m.monitor_id, m.name, m.status, m.mode
                    ));
                }
                let body = if lines.is_empty() {
                    "No active zero-token monitors.\nUse `/schedule watch <name> -- <cmd args...>` to create one."
                        .to_string()
                } else {
                    lines.join("\n")
                };
                self.state.monitors = monitors;
                self.state.artifact_detail = crate::model::ArtifactDetailState {
                    active: true,
                    title: format!("Active Monitors ({count})"),
                    subtitle: "Zero-token process/file watchers".into(),
                    content: body,
                    scroll: 0,
                };
                self.state.status = format!("Active monitors: {count}");
                None
            }
            ClientEvent::MonitorMutation { method, monitor } => {
                if let Some(rec) = monitor {
                    if let Some(existing) = self
                        .state
                        .monitors
                        .iter_mut()
                        .find(|m| m.monitor_id == rec.monitor_id)
                    {
                        *existing = rec.clone();
                    } else {
                        self.state.monitors.push(rec.clone());
                    }
                    self.state.status = format!(
                        "Monitor `{}` ({}) -> {}",
                        rec.name, rec.monitor_id, rec.status
                    );
                } else {
                    self.state.status = format!("Monitor command `{method}` completed.");
                }
                None
            }
            ClientEvent::SessionFork(result) => {
                let profile_id = self
                    .active_session()
                    .and_then(|s| s.profile_id.clone())
                    .or_else(|| self.state.onboarding.launch_profile_id.clone());
                let cwd = self
                    .effective_workspace_root()
                    .map(|p| p.to_string_lossy().into_owned());
                self.state.status = format!(
                    "Forked session into {} ({} messages copied); opening branch…",
                    result.new_session_id, result.copied_messages
                );
                self.refresh_active_menu_if_open();
                Some(AppUiCommand::OpenSession(
                    octos_ui_protocol::ui_protocol::SessionOpenParams {
                        client_commands: None,
                        session_id: result.new_session_id,
                        topic: None,
                        profile_id,
                        cwd,
                        sandbox: None,
                        after: None,
                        session_ref: None,
                        work_mode: None,
                    },
                ))
            }
            ClientEvent::SessionRollback(result) => {
                self.apply_session_rollback_result(result);
                self.refresh_active_menu_if_open();
                None
            }
            ClientEvent::ReviewStart(result) => {
                self.apply_review_start_result(result);
                self.refresh_active_menu_if_open();
                None
            }
            ClientEvent::AuthStatus(event) => {
                self.state.onboarding.apply_auth_status(&event.result);
                self.state.push_activity(ActivityItem::new(
                    ActivityKind::Progress,
                    "auth",
                    event.message.clone(),
                ));
                self.state.onboarding.last_message = Some(event.message.clone());
                self.state.status = event.message;
                self.refresh_active_menu_if_open();
                None
            }
            ClientEvent::AuthSendCode(event) => {
                self.state.onboarding.auth_code_sent = event.result.ok;
                self.state.onboarding.last_message = Some(event.message.clone());
                self.state.push_activity(ActivityItem::new(
                    ActivityKind::Progress,
                    "auth",
                    event.message.clone(),
                ));
                self.state.status = event.message;
                self.refresh_active_menu_if_open();
                None
            }
            ClientEvent::AuthVerify(event) => {
                self.state.onboarding.apply_auth_verify(&event.result);
                let follow_up = event.result.ok.then(|| {
                    AppUiCommand::AuthMe(crate::model::AuthMeParams {
                        token: self.state.onboarding.auth_token.clone(),
                    })
                });
                self.state.onboarding.last_message = Some(event.message.clone());
                self.state.push_activity(ActivityItem::new(
                    ActivityKind::Progress,
                    "auth",
                    event.message.clone(),
                ));
                self.state.status = event.message;
                self.refresh_active_menu_if_open();
                follow_up
            }
            ClientEvent::AuthMe(event) => {
                self.state.onboarding.apply_auth_me(&event.result);
                self.state.onboarding.last_message = Some(event.message.clone());
                self.state.push_activity(ActivityItem::new(
                    ActivityKind::Progress,
                    "auth",
                    event.message.clone(),
                ));
                self.state.status = event.message;
                self.refresh_active_menu_if_open();
                None
            }
            ClientEvent::AuthLogout(event) => {
                if event.result.ok {
                    self.state.onboarding.auth_verified = false;
                    self.state.onboarding.auth_token = None;
                }
                self.state.onboarding.last_message = Some(event.message.clone());
                self.state.push_activity(ActivityItem::new(
                    ActivityKind::Progress,
                    "auth",
                    event.message.clone(),
                ));
                self.state.status = event.message;
                self.refresh_active_menu_if_open();
                None
            }
            ClientEvent::ProfileLocalCreate(event) => {
                self.state
                    .onboarding
                    .apply_profile_local_create(&event.result);
                // The new profile now exists, so the wizard should advance to
                // setting up its model — clear the force-create intent.
                self.state.onboarding.creating_new_profile = false;
                let open_session = self.state.onboarding.open_session_after_profile_create;
                self.state.onboarding.open_session_after_profile_create = false;
                self.state.onboarding.last_message = Some(event.message.clone());
                self.state.push_activity(ActivityItem::new(
                    ActivityKind::Progress,
                    t!("status.activity_local_profile").into_owned(),
                    event.message.clone(),
                ));
                self.state.status = event.message;
                self.refresh_active_menu_if_open();
                // Creating the profile flips the wizard from the local-profile
                // (Step 1) screen to the provider (LLM config) step, which is
                // rebuilt in place on the SAME menu frame. The frame still holds
                // the `selected_index` of the local-profile "Continue" row, and
                // that index lines up with "API key" in the provider menu — so
                // without repositioning, the fresh provider step would open with
                // the cursor on API key instead of the first config row. Drop
                // the cursor onto the Model family row (the first thing the user
                // fills in here). A no-op when the menu didn't transition (e.g.
                // the auto-finish open-session path below), since the row id is
                // absent there.
                self.focus_provider_start_row();
                let follow_up = open_session
                    .then(|| self.onboarding_finish_command())
                    .flatten();
                follow_up.or_else(|| {
                    self.profile_llm_catalog_supported().then(|| {
                        AppUiCommand::ProfileLlmCatalog(ProfileLlmCatalogParams::default())
                    })
                })
            }
            ClientEvent::ProfileLlmCatalog(event) => {
                self.apply_profile_llm_catalog_event(event);
                self.refresh_active_menu_if_open();
                None
            }
            ClientEvent::ProfileLlmList(event) => {
                self.apply_profile_llm_list_event(event);
                if let Some(command) = self.maybe_open_oup_v2_session_after_provider_hydration() {
                    return Some(command);
                }
                self.refresh_active_menu_if_open();
                None
            }
            ClientEvent::ProfileLlmMutation(event) => {
                self.apply_profile_llm_mutation_event(event);
                self.refresh_active_menu_if_open();
                None
            }
            ClientEvent::SubProvidersList(event) => {
                self.apply_sub_providers_list_event(event);
                self.refresh_active_menu_if_open();
                None
            }
            ClientEvent::SnapshotList(event) => {
                if let Some(restored_id) = event.result.restored.as_deref() {
                    let pending = self.state.pending_snapshot_restore.take();
                    let target_session = event
                        .result
                        .session_id
                        .clone()
                        .or_else(|| pending.as_ref().map(|p| p.session_id.clone()))
                        .or_else(|| self.active_session().map(|s| s.id.clone()));
                    if let Some(sid) = target_session {
                        if pending.as_ref().is_some_and(|p| p.is_redo) {
                            if let Some(stack) = self.state.snapshot_redo_by_session.get_mut(&sid)
                                && stack.last().map(String::as_str) == Some(restored_id)
                            {
                                stack.pop();
                            }
                        } else {
                            let prev_ids = pending
                                .as_ref()
                                .map(|p| p.previous_snapshot_ids.as_slice())
                                .unwrap_or(&[]);
                            let pre_restore_id = event
                                .result
                                .snapshots
                                .iter()
                                .find(|row| {
                                    row.label == "pre-restore"
                                        && row.id != restored_id
                                        && !prev_ids.iter().any(|prev| prev == &row.id)
                                })
                                .or_else(|| {
                                    event.result.snapshots.iter().find(|row| {
                                        row.label == "pre-restore" && row.id != restored_id
                                    })
                                })
                                .map(|row| row.id.clone());
                            if let Some(redo_id) = pre_restore_id {
                                let stack =
                                    self.state.snapshot_redo_by_session.entry(sid).or_default();
                                if stack.last().map(String::as_str) != Some(redo_id.as_str()) {
                                    stack.push(redo_id);
                                    if stack.len() > 64 {
                                        let drop_n = stack.len() - 64;
                                        stack.drain(0..drop_n);
                                    }
                                }
                            }
                        }
                    }
                }
                self.state.snapshots_state = Some(event.result);
                self.state.status = event.message;
                self.refresh_active_menu_if_open();
                None
            }
            ClientEvent::PeerPrepared(event) => self.apply_peer_prepared_event(event),
            ClientEvent::TurnSteered(event) => self.apply_turn_steered_event(event),
            ClientEvent::PeerStaged(event) => self.apply_peer_staged_event(event),
            // octos#2019: file the background event under the session that OWNS
            // its emitter. No fallback to the focused session — an unroutable
            // row is dropped by `push_background_activity` rather than
            // misattributed (octos-tui#461 / #466 / #483).
            ClientEvent::BackgroundActivity(event) => {
                self.state.push_background_activity(event);
                None
            }
            // judge.decisions.v1 (#3): latch the per-turn verdict into the
            // session's autonomy mirror for the status-row marker. Display
            // only — nothing branches on the verdict.
            ClientEvent::JudgeDecision(event) => {
                self.state.set_session_judge(event);
                None
            }
            ClientEvent::PeerClosed(e) => self.apply_peer_closed_event(e),
            ClientEvent::PeerGathered(event) => self.apply_peer_gathered_event(event),
            ClientEvent::SubProvidersMutation(event) => {
                self.apply_sub_providers_mutation_event(event);
                self.refresh_active_menu_if_open();
                None
            }
            ClientEvent::ProfileSkillsList(event) => {
                self.apply_profile_skills_list_event(event);
                self.refresh_active_menu_if_open();
                None
            }
            ClientEvent::ProfileSkillsRegistrySearch(event) => {
                self.apply_profile_skills_registry_search_event(event);
                self.refresh_active_menu_if_open();
                None
            }
            ClientEvent::ProfileSkillsMutation(event) => {
                self.apply_profile_skills_mutation_event(event);
                self.refresh_active_menu_if_open();
                self.profile_skills_list_command()
            }
            ClientEvent::SessionStatus(event) => {
                self.apply_session_status_event(event);
                self.refresh_active_menu_if_open();
                None
            }
            ClientEvent::SessionBtw(event) => {
                // Resolve the answering aside; a stale answer (aside replaced
                // or dismissed meanwhile) is dropped, not resurrected. Only an
                // ACTIVE-session answer may touch the shared status/scroll — a
                // background session's aside resolving must not yank the view
                // the user is currently reading.
                let session_id = event.result.session_id.clone();
                if self
                    .state
                    .resolve_btw_answer(&session_id, event.result.answer)
                    && self.event_targets_active_session(&session_id)
                {
                    self.state.status = t!("status.btw_answered").into_owned();
                    self.state.scroll_transcript_to_latest();
                }
                None
            }
            ClientEvent::ToolStatus(event) => {
                self.apply_tool_status_event(event);
                self.refresh_active_menu_if_open();
                None
            }
            ClientEvent::ToolConfigList(event) => {
                self.apply_tool_config_list_event(event);
                self.refresh_active_menu_if_open();
                None
            }
            ClientEvent::ToolConfigMutation(event) => {
                self.apply_tool_config_mutation_event(event);
                self.refresh_active_menu_if_open();
                self.tool_config_list_command()
            }
            ClientEvent::WorkspaceTeamUpdated(team) => {
                self.state
                    .workspace_teams
                    .insert(team.session_id.clone(), team);
                self.refresh_active_menu_if_open();
                None
            }
            ClientEvent::WorkspaceTeam(team) => {
                let active = self
                    .state
                    .active_session()
                    .is_some_and(|s| s.id == team.session_id);
                self.state
                    .workspace_teams
                    .insert(team.session_id.clone(), team);
                if active {
                    self.open_menu(MenuId::from(crate::workspace_team::MENU));
                }
                None
            }
            ClientEvent::WorkspaceMessage(result) => {
                self.state.status = result
                    .receipts
                    .iter()
                    .map(|r| {
                        format!(
                            "{}: {}{}",
                            r.agent_id,
                            r.status,
                            r.error
                                .as_ref()
                                .map(|e| format!(" ({e})"))
                                .unwrap_or_default()
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("; ");
                None
            }
            ClientEvent::Autonomy(event) => self.apply_autonomy_result(event),
            ClientEvent::LocalShellResult(event) => {
                self.apply_local_shell_result(event);
                None
            }
        }
    }

    /// M15-E: fold an autonomy RPC result into the per-session mirror
    /// and emit a status line. This is the dual of the matching
    /// notification handler in [`Self::apply_notification`]; the
    /// mirror stays consistent whether updates arrive as a response
    /// or as a server-pushed notification.
    ///
    /// Returns an optional follow-up command. Today only the `GoalGet`
    /// branch produces one — when a pause/resume is pending (see
    /// [`Self::start_goal_transition`]), the freshly-fetched goal
    /// objective is forwarded as a `session/goal/set` so the backend
    /// receives server truth, not a possibly-stale cached mirror.
    fn apply_autonomy_result(
        &mut self,
        event: crate::client_event::AutonomyClientEvent,
    ) -> Option<AppUiCommand> {
        use crate::client_event::AutonomyResult;
        match event.result {
            AutonomyResult::AgentList(result) => {
                // Stuck-chip reconnect safety net: on session reopen the
                // `agent/list` snapshot carries the authoritative terminal
                // status for each background agent. Reconcile any stale
                // running `session.tasks` entry against it so a chip that was
                // pinned on "Orchestrating…" before the reconnect flips even
                // if the live terminal `agent/updated` was missed while
                // disconnected.
                for agent in &result.agents {
                    self.reconcile_task_from_agent_record(&result.session_id, agent);
                }
                // Count only non-terminal agents so the reported count goes to
                // 0 once all spawned agents complete (rather than staying at N
                // forever because terminal agents are still in the list).
                //
                // NOTE: deliberately NO per-agent activity chip here. `agent/list`
                // is auto-fired by `hydrate_autonomy_state_commands` on every
                // session open/reconnect, and `push_activity` is an append with
                // no dedup behind an 80-item cap — so pushing one chip per agent
                // per result floods the feed and evicts meaningful rows. The
                // `AgentUpdated` arm already emits exactly this chip as each
                // agent reports in; that is the single producer.
                let count = result
                    .agents
                    .iter()
                    .filter(|a| {
                        crate::model::terminal_task_state_from_agent_status(&a.status).is_none()
                    })
                    .count();
                self.state
                    .set_session_agents(&result.session_id, result.agents);
                self.state.status = t!("status.agent_list_refreshed", count = count).into_owned();
            }
            AutonomyResult::AgentStatus(result) => {
                let agent_id = result.agent.agent_id.clone();
                self.reconcile_task_from_agent_record(&result.session_id, &result.agent);
                self.state
                    .upsert_session_agent(&result.session_id, result.agent);
                self.state.status = t!("status.agent_status_updated", id = agent_id).into_owned();
            }
            AutonomyResult::AgentOutput(result) => {
                let bytes = result.text.len();
                self.state.set_agent_output(
                    &result.session_id,
                    &result.agent_id,
                    result.text.clone(),
                    result.cursor,
                );
                self.state.status = t!(
                    "status.agent_output_bytes",
                    id = result.agent_id,
                    bytes = bytes
                )
                .into_owned();
            }
            AutonomyResult::AgentArtifacts(result) => {
                let count = result.artifacts.len();
                let agent_id = result.agent_id.clone();
                self.state
                    .set_agent_artifacts(&result.session_id, &agent_id, result.artifacts);
                self.state.status =
                    t!("status.agent_artifacts_count", id = agent_id, count = count).into_owned();
            }
            AutonomyResult::AgentArtifactRead(result) => {
                let title = result.artifact.title.clone();
                self.state.artifact_detail.open_agent_artifact(
                    &result.agent_id,
                    &result.artifact,
                    result.content,
                );
                self.state.status = t!(
                    "status.agent_artifact_loaded",
                    id = result.agent_id,
                    title = title
                )
                .into_owned();
            }
            AutonomyResult::TaskArtifactRead(result) => {
                let title = result.artifact.title.clone();
                self.state.artifact_detail.open_task_artifact(
                    &result.task_id,
                    &result.artifact,
                    result.content,
                );
                self.state.status = t!(
                    "status.task_artifact_loaded",
                    id = result.task_id,
                    title = title
                )
                .into_owned();
            }
            AutonomyResult::ThreadGraph(result) => {
                let count = result.threads.len();
                self.state.thread_graph_detail.open(&result);
                self.state.status = t!("status.thread_graph_loaded", count = count).into_owned();
            }
            AutonomyResult::TurnState(result) => {
                let state = result.state.as_str();
                self.state.turn_state_detail.open(&result);
                self.state.status = t!(
                    "status.turn_state",
                    id = short_id(&result.turn_id.0.to_string()),
                    state = state
                )
                .into_owned();
            }
            AutonomyResult::TurnInterruptAck(ack) => {
                return self.apply_turn_interrupt_ack(ack);
            }
            AutonomyResult::AgentInterrupt(result) => {
                if let Some(agent) = result.agent.clone() {
                    self.state.upsert_session_agent(&result.session_id, agent);
                }
                let outcome = if result.ok {
                    t!("status.accepted")
                } else {
                    t!("status.rejected")
                };
                self.state.status = t!(
                    "status.agent_interrupt",
                    id = result.agent_id,
                    outcome = outcome
                )
                .into_owned();
            }
            AutonomyResult::AgentClose(result) => {
                if let Some(agent) = result.agent.clone() {
                    self.state.upsert_session_agent(&result.session_id, agent);
                }
                let outcome = if result.ok {
                    t!("status.accepted")
                } else {
                    t!("status.rejected")
                };
                self.state.status = t!(
                    "status.agent_close",
                    id = result.agent_id,
                    outcome = outcome
                )
                .into_owned();
            }
            AutonomyResult::GoalGet(result) => {
                let session_id = result.session_id.clone();
                let summary = match result.goal.as_ref() {
                    Some(goal) => t!(
                        "status.goal_summary",
                        status = goal.status,
                        objective = goal.objective
                    )
                    .into_owned(),
                    None => t!("status.no_active_goal").into_owned(),
                };
                let fresh_goal = result.goal.clone();
                self.state.set_session_goal(&session_id, result.goal, None);
                self.state.status = summary;
                // Pause/resume staged a transition before the refresh.
                // Consume it now with the freshly-fetched objective so
                // the backend never receives a stale cached mirror.
                return self.consume_pending_goal_transition(&session_id, fresh_goal.as_ref());
            }
            AutonomyResult::GoalSet(result) => {
                let session_id = result.session_id.clone();
                let summary = match result.goal.as_ref() {
                    Some(goal) => t!(
                        "status.goal_summary",
                        status = goal.status,
                        objective = goal.objective
                    )
                    .into_owned(),
                    None if result.ok => t!("status.goal_accepted_no_record").into_owned(),
                    None => t!("status.goal_set_rejected").into_owned(),
                };
                self.state
                    .set_session_goal(&session_id, result.goal, result.transition_actor);
                self.state.status = summary;
            }
            AutonomyResult::GoalClear(result) => {
                if result.cleared {
                    self.state
                        .set_session_goal(&result.session_id, None, result.transition_actor);
                    self.state.status = t!("status.goal_cleared").into_owned();
                } else {
                    self.state.status = t!("status.goal_clear_rejected").into_owned();
                }
                // Goal cleared / clear-rejected: a previously-staged
                // pause/resume against this session no longer makes
                // sense. Drop it so a later `/goal pause` cannot fire
                // an orphan transition.
                self.discard_pending_goal_transition_for(&result.session_id);
            }
            AutonomyResult::LoopCreate(result) => {
                let loop_id = result.loop_state.loop_id.clone();
                let mode = result.loop_state.mode.clone();
                self.state
                    .upsert_session_loop(&result.session_id, result.loop_state);
                self.state.status =
                    t!("status.loop_created", id = loop_id, mode = mode).into_owned();
            }
            AutonomyResult::LoopList(result) => {
                // Count the RETAINED loops (tombstones dropped by
                // `set_session_loops`), not the raw response length —
                // otherwise the acknowledgment can claim "N loop(s)"
                // while the indicator shows fewer (codex P2).
                // Spec task-loop-list-transcript: render the list INTO the
                // transcript — a bare status-bar count left loop ids
                // unobtainable, so every id-taking verb was unusable.
                let block =
                    crate::app::format_loop_list_block(&result.loops, result.session_id.is_none());
                let report_session_id = result.session_id.clone();
                // Spec task-loop-list-global-decode: a SCOPED query is
                // authoritative for its one session (replace wholesale); a
                // GLOBAL query returns loops from many sessions, so each
                // record lands in ITS OWN session's mirror. Sessions absent
                // from a global response keep their loops — the response is
                // profile-filtered and therefore not authoritative for them.
                let scoped = result.session_id.is_some();
                let count = match result.session_id.as_ref() {
                    Some(session_id) => self.state.set_session_loops(session_id, result.loops),
                    None => {
                        // A global response is authoritative for the profile
                        // the server RESOLVED — and only that profile. Clear
                        // those mirrors first so deletions/expiries actually
                        // disappear; without this the indicator row kept
                        // showing loops the server no longer reports, while
                        // the status bar claimed "0 loop(s)".
                        if let Some(scope) = result.profile_id.as_deref() {
                            for entry in self.state.session_autonomy.iter_mut() {
                                if entry.session_id.profile_id() == Some(scope) {
                                    entry.loops.clear();
                                }
                            }
                        }
                        let mut grouped: std::collections::HashMap<
                            SessionKey,
                            Vec<octos_ui_protocol::ui_protocol::UiLoopRecord>,
                        > = std::collections::HashMap::new();
                        for record in result.loops {
                            grouped
                                .entry(record.session_id.clone())
                                .or_default()
                                .push(record);
                        }
                        grouped
                            .into_iter()
                            .map(|(session_id, loops)| {
                                self.state.set_session_loops(&session_id, loops)
                            })
                            .sum()
                    }
                };
                // Only the response to an explicit request for THIS session
                // may open the menu, and only while that session is still
                // active. An unrelated hydration response must not consume the
                // pending request; a matching but now-stale response consumes
                // it without changing focus or status.
                let user_requested = match (
                    result.session_id.as_ref(),
                    self.state.pending_loop_list_menu.as_ref(),
                ) {
                    (Some(result_session), Some(requested_session)) => {
                        result_session == requested_session
                    }
                    _ => false,
                };
                if user_requested {
                    self.state.pending_loop_list_menu = None;
                }
                let open_loop_menu = user_requested
                    && self
                        .active_session()
                        .is_some_and(|session| result.session_id.as_ref() == Some(&session.id));
                // Menu-first (user feedback 2026-08-08): the menu is LIVE
                // (rebuilt from the mirror on every refresh) while a transcript
                // report is a frozen snapshot — showing both lets them drift
                // apart after any mutation. A scoped user query gets ONLY the
                // menu; the transcript report below is reserved for GLOBAL
                // (no-session) queries. Hydration and stale responses update
                // only the mirror and leave the existing UI untouched.
                if open_loop_menu {
                    self.open_menu(MenuId::from(crate::menu::registry::MENU_LOOPS));
                    // `open_menu` overwrites status with the menu label, so the
                    // explicit query's acknowledgment must be set afterwards.
                    self.state.status =
                        t!("status.loop_list_refreshed", count = count).into_owned();
                }
                // A loop list is a local transcript REPORT, not runtime/tool
                // activity. Report rendering bypasses agent-task grouping,
                // settled collapse, and Tool preview limits so every id remains
                // visible in the default UI.
                if scoped {
                    return None;
                }
                self.state.status = t!("status.loop_list_refreshed", count = count).into_owned();
                let title = t!("status.loop_list_title").into_owned();
                // A list is a snapshot of CURRENT state, not a log: drop any
                // earlier loop-list report (scoped or global) so exactly one —
                // the latest — remains pinned in the transcript.
                self.state
                    .activity
                    .retain(|item| !(item.kind == ActivityKind::Report && item.title == title));
                let mut report = ActivityItem::new(
                    ActivityKind::Report,
                    title,
                    t!("status.loop_list_refreshed", count = count).into_owned(),
                )
                .with_detail(block);
                if let Some(session_id) = report_session_id {
                    report = report.with_session(session_id);
                }
                self.state.push_activity(report);
            }
            AutonomyResult::LoopMutation { method, result } => {
                let loop_id = result.loop_id.clone();
                let session_id = result.session_id.clone();
                // Only mutate the mirror when the backend accepted the
                // request. A rejected `loop/delete` (policy denial,
                // backend pause-and-deny, etc.) must NOT remove a still
                // active loop from local state — that would hide it
                // until the next full hydration.
                if result.ok {
                    if method == crate::model::APPUI_METHOD_LOOP_DELETE {
                        self.state.remove_session_loop(&session_id, &loop_id);
                    } else if let Some(loop_state) = result.loop_state {
                        self.state.upsert_session_loop(&session_id, loop_state);
                    }
                } else if let Some(loop_state) = result.loop_state {
                    // Even on rejection, the backend may echo the
                    // current loop record (status="paused" etc.) — keep
                    // the mirror consistent without dropping the entry.
                    self.state.upsert_session_loop(&session_id, loop_state);
                }
                let verb = match method.as_str() {
                    "loop/delete" => "delete",
                    "loop/pause" => "pause",
                    "loop/resume" => "resume",
                    "loop/fire_now" => "fire_now",
                    _ => "mutation",
                };
                let outcome = if result.ok {
                    t!("status.accepted")
                } else {
                    t!("status.rejected")
                };
                self.state.status = t!(
                    "status.loop_mutation",
                    id = loop_id,
                    verb = verb,
                    outcome = outcome
                )
                .into_owned();
            }
        }
        None
    }

    /// Consume a staged pause/resume transition with the freshly-fetched
    /// goal record. Returns the follow-up `session/goal/set` command, or
    /// `None` if there is no matching pending transition, if the goal
    /// vanished server-side, or if the fresh goal status is no longer
    /// transitionable (e.g. the model marked it complete between dispatch
    /// and refresh).
    fn consume_pending_goal_transition(
        &mut self,
        session_id: &SessionKey,
        fresh_goal: Option<&octos_ui_protocol::ui_protocol::UiGoalRecord>,
    ) -> Option<AppUiCommand> {
        let pending = self.state.pending_goal_transition.as_ref()?;
        if &pending.session_id != session_id {
            return None;
        }
        let pending = self.state.pending_goal_transition.take()?;
        let goal = match fresh_goal {
            Some(goal) => goal,
            None => {
                self.state.status = t!("status.cannot_transition_no_goal").into_owned();
                return None;
            }
        };
        if !matches!(
            goal.status.as_str(),
            "active" | "paused" | "budget_limited" | "blocked"
        ) {
            self.state.status =
                t!("status.cannot_transition_goal_state", state = goal.status).into_owned();
            return None;
        }
        let verb = match pending.action {
            crate::model::SessionGoalSetAction::Pause => t!("status.goal_verb_pausing"),
            crate::model::SessionGoalSetAction::Resume => t!("status.goal_verb_resuming"),
            crate::model::SessionGoalSetAction::Stop => t!("status.goal_verb_stopping"),
            crate::model::SessionGoalSetAction::Set => t!("status.goal_verb_updating"),
        };
        self.state.status = t!("status.verb_goal", verb = verb).into_owned();
        // Resuming a goal that is still over its budget re-activates it but
        // the scheduler will never fire (token gate) — tell the user how to
        // actually un-freeze it instead of leaving a silently idle goal.
        if matches!(pending.action, crate::model::SessionGoalSetAction::Resume)
            && goal.token_budget > 0
            && goal.tokens_used >= goal.token_budget
        {
            self.state.status = t!(
                "status.goal_resume_over_budget",
                objective = goal.objective.clone()
            )
            .into_owned();
        }
        Some(AppUiCommand::SetSessionGoal(
            crate::model::SessionGoalSetParams {
                session_id: pending.session_id,
                profile_id: pending.profile_id,
                objective: goal.objective.clone(),
                status: Some(pending.status.into()),
                token_budget: None,
                transition_actor: Some("user".into()),
                action: pending.action,
            },
        ))
    }

    /// Drop any staged pause/resume that targeted the given session.
    /// Used when the goal is cleared (so a stale transition cannot fire
    /// against a non-existent goal).
    fn discard_pending_goal_transition_for(&mut self, session_id: &SessionKey) {
        if self
            .state
            .pending_goal_transition
            .as_ref()
            .is_some_and(|pending| &pending.session_id == session_id)
        {
            self.state.pending_goal_transition = None;
        }
    }

    /// M15-E reconnect-hydration: re-request the autonomy mirror from
    /// the backend after a session opens (or reopens). The TUI must
    /// never construct agent/goal/loop state from local config — this
    /// is the canonical "ask the server" hook. Each follow-up is
    /// gated on the matching method advertisement so old servers see
    /// nothing.
    ///
    /// The current public surface only emits ONE command per call
    /// (matching the rest of `apply_event`/`apply_client_event`); the
    /// caller can chain `hydrate_autonomy_state_next()` to walk all
    /// three. The lowest-priority follow-up (loops) is dispatched last.
    pub fn hydrate_autonomy_state_commands(&self, session_id: &SessionKey) -> Vec<AppUiCommand> {
        let mut commands = Vec::new();
        let capabilities = match self.state.capabilities.as_ref() {
            Some(caps) => caps,
            None => return commands,
        };
        if !capabilities.supports_feature(crate::model::APPUI_FEATURE_CODING_AUTONOMY_V1) {
            return commands;
        }
        let profile_id = self
            .state
            .active_session()
            .and_then(|session| session.profile_id.clone());
        if capabilities.supports_method(crate::model::APPUI_METHOD_AGENT_LIST) {
            commands.push(AppUiCommand::ListAgents(crate::model::AgentListParams {
                session_id: session_id.clone(),
                parent_agent_id: None,
            }));
        }
        if capabilities.supports_method(crate::model::APPUI_METHOD_SESSION_GOAL_GET) {
            commands.push(AppUiCommand::GetSessionGoal(
                crate::model::SessionGoalGetParams {
                    session_id: session_id.clone(),
                    profile_id: profile_id.clone(),
                },
            ));
        }
        if capabilities.supports_method(crate::model::APPUI_METHOD_LOOP_LIST) {
            commands.push(AppUiCommand::ListLoops(crate::model::LoopListParams {
                session_id: Some(session_id.clone()),
                profile_id,
            }));
        }
        commands
    }

    pub fn hydrate_session_state_command(
        &mut self,
        session_id: &SessionKey,
    ) -> Option<AppUiCommand> {
        let capabilities = self.state.capabilities.as_ref()?;
        if !capabilities.supports_feature(crate::model::APPUI_FEATURE_SESSION_HYDRATE_V1)
            || !capabilities.supports_method(crate::model::APPUI_METHOD_SESSION_HYDRATE)
        {
            return None;
        }
        // OUTER_LOOP_REVIEW #12: never dispatch a second hydrate while one is
        // already in flight for this session — the duplicate doubles serve
        // busy time and re-inserts the whole history into native scrollback.
        if !self.state.hydrate_in_flight.insert(session_id.clone()) {
            return None;
        }
        Some(AppUiCommand::HydrateSession(SessionHydrateParams {
            session_id: session_id.clone(),
            after: None,
            include: vec![
                octos_ui_protocol::ui_protocol::hydrate_sections::MESSAGES.into(),
                octos_ui_protocol::ui_protocol::hydrate_sections::THREADS.into(),
                octos_ui_protocol::ui_protocol::hydrate_sections::TURNS.into(),
                octos_ui_protocol::ui_protocol::hydrate_sections::PENDING_APPROVALS.into(),
                // OUTER_LOOP_REVIEW #12 re-review: the dedupe makes the FIRST
                // dispatch win, and the open path usually wins — so it must
                // also carry pending_questions, or a parked question (e.g. a
                // peer's question escalation) silently loses its modal after
                // a restart. No hydrate_sections constant exists upstream;
                // the literal matches the resume path's include.
                "pending_questions".into(),
            ],
            session_ref: None,
            message_cursor: None,
        }))
    }

    fn event_may_mutate_committed_messages(event: &AppUiEvent) -> bool {
        !matches!(
            event,
            AppUiEvent::Progress(_)
                | AppUiEvent::Protocol(
                    UiNotification::MessageDelta(_)
                        | UiNotification::ReasoningDelta(_)
                        | UiNotification::ToolProgress(_)
                        | UiNotification::TaskOutputDelta(_)
                        | UiNotification::AgentOutputDelta(_)
                        | UiNotification::ProgressUpdated(_)
                        | UiNotification::QueueState(_)
                        | UiNotification::VoiceAudioChunk(_)
                )
        )
    }

    pub fn apply_event(&mut self, event: AppUiEvent) -> Option<AppUiCommand> {
        if Self::event_may_mutate_committed_messages(&event) {
            self.state.bump_messages_revision();
        }
        if matches!(
            event,
            AppUiEvent::Protocol(UiNotification::TurnCompleted(_) | UiNotification::TurnError(_))
        ) {
            self.state.prune_bounded_turn_caches();
        }
        let command = match event {
            AppUiEvent::Snapshot(snapshot) => {
                self.state.apply_snapshot_in_place(snapshot);
                None
            }
            AppUiEvent::Protocol(notification) => self.apply_notification(notification),
            AppUiEvent::Progress(progress) => self.apply_progress(progress),
            AppUiEvent::Status(status) => {
                self.state.push_activity(ActivityItem::new(
                    ActivityKind::Progress,
                    "status",
                    status.message.clone(),
                ));
                self.state.status = status.message;
                None
            }
            AppUiEvent::Error(error) => {
                // OUTER_LOOP_REVIEW #12: an attributed `session/hydrate`
                // failure/cancellation answers the in-flight request — clear
                // every session's marker so a later resume/reconnect can
                // re-dispatch. Errors carry no session attribution (same
                // discipline as the `/btw` arm below); concurrent in-flight
                // hydrates across sessions fail together, which is the safe
                // direction (a spurious clear only re-permits a cheap probe).
                //
                // #20 (ymote P1): the marker latches forever when the command
                // never gets an answer — match the FULL set of shapes the
                // transport produces for this method, mirroring the `/btw` and
                // `turn/steer` exhaustiveness discipline immediately below:
                //   - response error/cancel formats the method FIRST
                //     ("session/hydrate …"),
                //   - pre-send rejections name the method in fixed trailers
                //     (pending-cap refusal) or prefixes (oversized frame,
                //     send failure, result decode).
                //
                // #22b-r1 (codex round-2, 外环(claude) 让步): hydrate errors
                // now arrive ATTRIBUTED via `ClientEvent::HydrateError`
                // (transport resolves the session from `PendingRequest.
                // hydrate_session` or the in-hand command — same mechanism as
                // `select_session`; wire schema unchanged) and release only
                // that session's marker at the `apply_client_event` arm
                // above. This `.clear()` remains ONLY as a defensive fallback
                // for a hydrate error that somehow still arrives WITHOUT
                // attribution (a legacy-shaped `AppUiEvent::Error` from a
                // path outside the five transport synthesis points — none is
                // known today): a spurious clear merely re-permits a cheap
                // probe, the safe direction.
                // #28a: the wording contract lives in transport.rs — match
                // via the shared discriminators so a wording drift on the
                // producer side cannot silently desync this arm.
                let is_hydrate_error = error.message.starts_with("session/hydrate ")
                    || (error.code == "too_many_pending_requests"
                        && message_is_pending_cap_for_method(
                            &error.message,
                            crate::model::APPUI_METHOD_SESSION_HYDRATE,
                        ))
                    || (error.code == "frame_too_large"
                        && message_is_frame_too_large_for_method(
                            &error.message,
                            crate::model::APPUI_METHOD_SESSION_HYDRATE,
                        ))
                    || (error.code == "transport_send"
                        && message_is_transport_send_for_method(
                            &error.message,
                            crate::model::APPUI_METHOD_SESSION_HYDRATE,
                        ))
                    || (error.code == "invalid_result"
                        && message_is_invalid_result_for_method(
                            &error.message,
                            crate::model::APPUI_METHOD_SESSION_HYDRATE,
                        ));
                if is_hydrate_error {
                    self.state.hydrate_in_flight.clear();
                    // #22b-r1: the marker is released; the remaining error
                    // handling (status surface, btw/turn arms) still applies.
                    return self.apply_non_hydrate_error(error.code, error.message);
                }
                // `/btw` failure/cancellation. Match ONLY the two shapes the
                // transport actually produces for an aside — the response
                // error/cancel ("{method} request {id} …" formats the method
                // FIRST) and the pre-send pending-cap rejection (its fixed
                // trailer names the method) — never a bare substring: an
                // unrelated error merely echoing "session/btw" (e.g. inside a
                // session key) must fall through to the normal error handling
                // below, not be swallowed by this early return. Errors carry
                // no session attribution; with concurrent asides across
                // sessions all answering cards fail together (rare; each card
                // invites a retry). CRUCIALLY: an aside failure is NOT a
                // turn/transport failure — return before the generic path
                // below flips the run state to error for a perfectly healthy
                // main turn.
                let is_btw_error = error.message.starts_with("session/btw ")
                    || (error.code == "too_many_pending_requests"
                        && message_is_pending_cap_for_method(
                            &error.message,
                            octos_ui_protocol::ui_protocol::methods::SESSION_BTW,
                        ))
                    || (error.code == "invalid_result"
                        && message_is_invalid_result_for_method(
                            &error.message,
                            octos_ui_protocol::ui_protocol::methods::SESSION_BTW,
                        ))
                    || (error.code == "frame_too_large"
                        && message_is_frame_too_large_for_method(
                            &error.message,
                            octos_ui_protocol::ui_protocol::methods::SESSION_BTW,
                        ));
                if is_btw_error && self.state.fail_btw_answering(&error.message) > 0 {
                    self.state.status = t!("status.btw_failed").into_owned();
                    return None;
                }
                // octos#1807: a dead `turn/steer` falls back to STAGING its
                // prompt so the typed text is never lost. Same
                // attribution discipline as `/btw` above — match ONLY the
                // shapes the transport actually produces for this method
                // (response error/cancel formats the method FIRST; the
                // pre-send rejections carry fixed method-naming trailers) —
                // and, crucially, EARLY-RETURN: a steer failing says nothing
                // about the MAIN turn, which is still streaming; falling
                // through would flip the run state to Error under a healthy
                // turn. `invalid_result` means the response ARRIVED (the
                // server acted — steered or started a turn) but did not
                // decode: re-staging would submit the text twice, so only
                // the stash entry is consumed (the optimistic row + the
                // server's own echo keep the transcript truthful).
                let is_steer_error = error.message.starts_with("turn/steer ")
                    || (error.code == "too_many_pending_requests"
                        && message_is_pending_cap_for_method(
                            &error.message,
                            crate::model::APPUI_METHOD_TURN_STEER,
                        ))
                    || (error.code == "frame_too_large"
                        && message_is_frame_too_large_for_method(
                            &error.message,
                            crate::model::APPUI_METHOD_TURN_STEER,
                        ))
                    || (error.code == "transport_send"
                        && message_is_transport_send_for_method(
                            &error.message,
                            crate::model::APPUI_METHOD_TURN_STEER,
                        ))
                    || (error.code == "invalid_result"
                        && message_is_invalid_result_for_method(
                            &error.message,
                            crate::model::APPUI_METHOD_TURN_STEER,
                        ));
                if is_steer_error {
                    if let Some(pending) = self.state.pending_turn_steers.pop_front() {
                        if error.code != "invalid_result" {
                            self.state.withdraw_steered_user_prompt(
                                &pending.session_id,
                                &pending.turn_id,
                                &pending.prompt,
                            );
                            self.state
                                .stage_prompt_back(&pending.session_id, pending.prompt);
                            self.state.status = t!("status.message_staged").into_owned();
                            return None;
                        }
                    }
                    self.state.status = t!(
                        "status.error_code_message",
                        code = error.code,
                        message = error.message
                    )
                    .into_owned();
                    return None;
                }
                // A configured local profile may still lack its required LLM
                // selection (for example immediately after profile creation).
                // `session/open` reports that as the structured
                // `profile_unconfigured` kind. Treat it as a setup transition,
                // not a terminal session error: open the provider step for the
                // remembered target profile and leave the UI idle/usable.
                let is_unconfigured_session_open = error.code == "profile_unconfigured"
                    && error.message.starts_with("session/open ");
                if is_unconfigured_session_open
                    && let Some(profile_id) = self.current_profile_for_onboarding()
                {
                    self.state.onboarding.profile_id = Some(profile_id.clone());
                    self.state.onboarding.creating_new_profile = false;
                    self.close_all_menus();
                    self.open_menu(MenuId::from(crate::menu::registry::MENU_ONBOARD));
                    self.state.status =
                        t!("status.profile_model_setup_required", profile = profile_id)
                            .into_owned();
                    self.state.push_activity(
                        ActivityItem::new(ActivityKind::Warning, error.code, error.message)
                            .with_detail("opened model setup"),
                    );
                    self.state.set_run_state_idle();
                    return None;
                }
                // A staged-drain SubmitPrompt can die at the TRANSPORT layer —
                // no turn/started or terminal will ever arrive for it, so the
                // FIFO in-flight gate would wedge the session's remaining
                // staged queue (codex P2 on the gate). Release PRECISELY
                // (codex round-3: an over-broad clear drops gates whose
                // turn/start is still alive → concurrent submits), and
                // RE-STAGE the dead submit's prompt from the gate (P2 tri-repo
                // #246: the drain already pulled it off the queue, so a bare
                // release LOST it — "queue 3 prompts, hit a reconnect burst →
                // the drained one vanishes"):
                //
                // * `request_cancelled` carries "{method} request {id}
                //   cancelled: {reason}" — only a dead `turn/start` affects
                //   the gate, and cancellation is cancel-ALL (disconnect /
                //   skipped frame), so every in-flight turn/start died with
                //   it: re-stage every gate's prompt into its own session.
                // * send-layer refusals (`send_failed`,
                //   `too_many_pending_requests`, `transport_send`) carry no
                //   method attribution; the staged submit rides the ACTIVE
                //   session's follow-up queue, so release that gate only.
                // * recoverable parser noise (`malformed_frame`, skipped
                //   frames themselves) cancels nothing — their pending
                //   requests emit their own `request_cancelled` events.
                //
                // Each re-stage leaves a BACKOFF-only gate and deliberately
                // does NOT wake the drain: the transport just failed, so an
                // immediate resubmit would spin submit→fail→re-stage at
                // event-loop speed (and a repeat wire error before the retry
                // must not re-stage the same prompt twice). The per-tick
                // `drain_staged_backstop` retries on the gate-TTL cadence.
                let restaged = match error.code.as_str() {
                    "request_cancelled"
                        if error
                            .message
                            .starts_with(octos_ui_protocol::ui_protocol::methods::TURN_START) =>
                    {
                        let gates: Vec<(SessionKey, StagedSubmitGate)> =
                            self.state.staged_submit_in_flight.drain().collect();
                        let mut restaged = false;
                        for (session_id, gate) in gates {
                            restaged |= self.restage_dead_staged_submit(&session_id, gate);
                            // EVERY drained gate comes back as a FRESH backoff
                            // — including backoff-only ones (codex fold: a
                            // repeat error must extend the backoff, not strip
                            // it and let the tick backstop retry immediately).
                            self.state
                                .staged_submit_in_flight
                                .insert(session_id, StagedSubmitGate::backoff());
                        }
                        restaged
                    }
                    "send_failed" | "too_many_pending_requests" | "transport_send" => {
                        let active = self
                            .state
                            .active_session()
                            .map(|session| session.id.clone());
                        if let Some(session_id) = active
                            && let Some(gate) =
                                self.state.staged_submit_in_flight.remove(&session_id)
                        {
                            let restaged = self.restage_dead_staged_submit(&session_id, gate);
                            // Fresh backoff for BOTH gate kinds (see above).
                            self.state
                                .staged_submit_in_flight
                                .insert(session_id, StagedSubmitGate::backoff());
                            restaged
                        } else {
                            false
                        }
                    }
                    _ => false,
                };
                // M22-B: route `profile/local/create` failures back
                // into the onboarding step so the user lands on a
                // typed recovery instead of a generic status line.
                //
                // Order matters here:
                //
                // 1. Transport-level codes (`transport_read`,
                //    `transport_send`, `malformed_frame`) take
                //    PRECEDENCE: even if the message text mentions
                //    `profile/local/create`, the failure is a wire-
                //    level event, not a profile rejection. Clear the
                //    pending flag so the user can retry without
                //    pretending the username was at fault.
                // 2. Otherwise attribution requires a POSITIVE
                //    signal — a known local-create error code or an
                //    explicit method-prefixed error message
                //    (`profile/local/create request tui-N failed: …`,
                //    see `error_response_to_app_event`). The bare
                //    `local_profile_create_pending` boolean is NOT
                //    enough on its own because an unrelated RPC
                //    failing during the pending window would
                //    otherwise be misclassified.
                // Codes the client raises that are NOT profile-
                // level rejections. The substring check below MUST
                // NOT route these through profile recovery even
                // when the message names `profile/local/create` —
                // the wire/policy/cancellation failure is not a
                // field problem.
                let is_client_synth_error = matches!(
                    error.code.as_str(),
                    "transport_read"
                        | "transport_send"
                        | "malformed_frame"
                        | "malformed_json"
                        | "frame_too_large"
                        | "readonly"
                        | "too_many_pending_requests"
                        | "request_cancelled"
                );
                let attribute_to_local_create = !is_client_synth_error
                    && (is_local_create_error_code(&error.code)
                        || error.message.contains("profile/local/create"));

                // Of those, only the codes that DEFINITIVELY end the
                // in-flight local-create request should clear the
                // pending snapshot. Generic `too_many_pending_requests`,
                // `frame_too_large`, and `malformed_json` can fire
                // on OTHER commands while the local-create response
                // is still on its way; clearing the snapshot in
                // that case would let a second create dispatch
                // (the overlapping-create finding) and could
                // misattribute the eventual response to a stale
                // pending tracker.
                //
                // The conservative set is:
                //   - `transport_read`/`transport_send`: wire-level
                //     break → no response will arrive for ANY in-
                //     flight request including the local-create.
                //   - Other client-synth codes (`request_cancelled`,
                //     `readonly`, `frame_too_large`,
                //     `too_many_pending_requests`) when the message
                //     names `profile/local/create`: the rejection
                //     is attributed to the local-create RPC itself
                //     (cancellation, pre-send policy/encoding/queue
                //     gate) so the request is GONE.
                //
                // `malformed_frame` and `malformed_json` are
                // recoverable parser errors — the transport stays
                // connected and `pending_requests` is not drained,
                // so the original `profile/local/create` response
                // can still arrive. Clearing the pending flag for
                // those would allow a duplicate create and
                // misattribute the eventual response.
                let names_local_create = error.message.contains("profile/local/create");
                let cancels_in_flight_create =
                    matches!(error.code.as_str(), "transport_read" | "transport_send")
                        || (matches!(
                            error.code.as_str(),
                            "request_cancelled"
                                | "readonly"
                                | "frame_too_large"
                                | "too_many_pending_requests"
                        ) && names_local_create);
                let is_transport_error = matches!(
                    error.code.as_str(),
                    "transport_read" | "transport_send" | "malformed_frame"
                );
                // Same attribution scheme for the staged provider RPCs
                // (Test / Save / Fetch models): the error format is
                // "{method} request tui-N failed: …", so a message naming
                // the method positively identifies the dead request; a
                // wire-level break kills every in-flight request including
                // this one. Clearing `provider_pending` here is what
                // un-wedges the staged model-config surface — the flag gates
                // re-dispatch AND every staged edit, so a failed test used
                // to freeze the whole menu on "Testing connection…" forever
                // (mini4: profile/llm/test rejected with auth_scope_violation
                // → stuck spinner + "provider test already in progress").
                let names_provider_rpc = [
                    crate::model::APPUI_METHOD_PROFILE_LLM_TEST,
                    crate::model::APPUI_METHOD_PROFILE_LLM_UPSERT,
                    crate::model::APPUI_METHOD_PROFILE_LLM_FETCH_MODELS,
                    // A research-lane save is a staged-wizard RPC too (PR384
                    // review P2-c): without this, a rejected lane upsert (e.g.
                    // the #1775 api_key-without-env rule on manual providers)
                    // freezes the wizard for the full 30s sweep and then shows
                    // a misleading "timeout" instead of the server's reason.
                    crate::model::APPUI_METHOD_PROFILE_SUB_PROVIDERS_UPSERT,
                ]
                .iter()
                .any(|method| error.message.contains(method));
                let cancels_in_flight_provider = self.state.onboarding.provider_pending.is_some()
                    && (names_provider_rpc
                        || matches!(error.code.as_str(), "transport_read" | "transport_send"));
                if cancels_in_flight_provider {
                    self.state.onboarding.provider_pending = None;
                    self.state.onboarding.provider_pending_since = None;
                    self.state.onboarding.pending_research_lane_key = None;
                    self.state.onboarding.last_message = Some(
                        t!("status.provider_request_failed", message = error.message).into_owned(),
                    );
                    self.refresh_active_menu_if_open();
                }
                if cancels_in_flight_create && self.state.onboarding.local_profile_create_pending {
                    self.state.onboarding.local_profile_create_pending = false;
                    self.state.onboarding.local_profile_create_pending_username = None;
                    self.state.status = if is_transport_error {
                        t!(
                            "status.local_create_cancelled_transport",
                            code = error.code,
                            message = error.message
                        )
                        .into_owned()
                    } else {
                        t!(
                            "status.local_create_cancelled",
                            code = error.code,
                            message = error.message
                        )
                        .into_owned()
                    };
                } else if error.code == "frame_too_large" {
                    // Recoverable pre-send rejection: the frame (e.g. a large
                    // inline turn input or paste) exceeded the 1 MB UI-protocol
                    // cap. The connection + session are fine — surface an
                    // actionable message rather than a raw "Error [...]" and do
                    // NOT wedge the session in Error (mini5: a 1.1 MB inline send
                    // left the session stuck in Error, unrecoverable). The
                    // local-create attribution above runs first so the wizard's
                    // pending-clear is preserved.
                    self.state.status =
                        t!("status.message_too_large", message = error.message).into_owned();
                } else if is_client_synth_error {
                    // Surfaced for the user but does NOT touch the
                    // local-create pending state.
                    self.state.status = t!(
                        "status.error_code_message",
                        code = error.code,
                        message = error.message
                    )
                    .into_owned();
                } else if attribute_to_local_create {
                    self.state
                        .onboarding
                        .apply_local_profile_error(&error.code, &error.message);
                    let recovery_message_and_focus = self
                        .state
                        .onboarding
                        .local_profile_recovery
                        .as_ref()
                        .map(|recovery| (recovery.message.clone(), recovery.focus_field));
                    if let Some((message, focus_field)) = recovery_message_and_focus {
                        self.state.status =
                            t!("status.local_profile_setup_blocked", message = message)
                                .into_owned();
                        self.refresh_active_menu_if_open();
                        self.focus_local_profile_field(focus_field);
                    } else {
                        self.state.status = t!(
                            "status.error_code_message",
                            code = error.code,
                            message = error.message
                        )
                        .into_owned();
                    }
                } else {
                    self.state.status = t!(
                        "status.error_code_message",
                        code = error.code,
                        message = error.message
                    )
                    .into_owned();
                }
                self.state.push_activity(
                    ActivityItem::new(
                        ActivityKind::Error,
                        error.code.clone(),
                        error.message.clone(),
                    )
                    .with_detail("app-ui error"),
                );
                // Written LAST so the re-queue outcome is what the user reads
                // (the raw error stays visible on the activity feed and the
                // run-state chip below).
                if restaged {
                    self.state.status = t!("status.staged_submit_requeued").into_owned();
                }
                if error.code == "frame_too_large" {
                    // Recoverable — keep the session usable (idle) instead of
                    // wedging it in Error on an oversized inline send.
                    self.state.set_run_state_idle();
                } else {
                    self.state.set_run_state_error(error.message);
                }
                None
            }
        };
        self.refresh_active_menu_if_open();
        command
    }

    pub fn apply_diff_preview_result(&mut self, result: DiffPreviewGetResult) {
        if self.state.diff_preview.workspace
            || (self.state.diff_preview.browsing
                && self.state.diff_preview.requested_preview_id.as_ref()
                    != Some(&result.preview.preview_id))
        {
            return;
        }
        let title = result.preview.title.clone().unwrap_or_else(|| {
            t!("status.file_diff_count", count = result.preview.files.len()).into_owned()
        });
        let status = result.status.clone();
        let file_count = result.preview.files.len();
        self.state.diff_preview.apply_result(result);
        self.state.status = t!(
            "status.diff_preview_result",
            status = status,
            title = title,
            file_count = file_count
        )
        .into_owned();
    }

    fn apply_capabilities_event(&mut self, event: CapabilitiesClientEvent) -> Option<AppUiCommand> {
        self.state.set_capabilities(event.result.capabilities);
        // `session/opened` can validly land BEFORE this capabilities response
        // (restored and server-initiated opens race the handshake), and the
        // open-time status probe is capability-gated. Now that the method set
        // is known, probe the active session if it still lacks a status —
        // otherwise the composer footer's model stays blank until the user
        // opens a status/model menu. (Sessions-pane switches probe the rest
        // lazily — `switch_selected_session` runs the same probe.)
        self.state.probe_active_session_status_if_missing();
        self.state.push_activity(ActivityItem::new(
            ActivityKind::Progress,
            "capabilities",
            event.message.clone(),
        ));
        self.state.status = event.message;
        // Per-project launch decision (Model A). When the backend advertises
        // `session.workspace_cwd.v1` + `launch/resolve` and this is a clean
        // first launch, resolve the folder's brain BEFORE falling into
        // onboarding: `launch/resolve` tells us whether to resume the sticky
        // profile, prompt to activate an empty folder, offer a cross-profile
        // switch, or onboard. Older servers (no feature) fall through unchanged.
        if let Some(command) = self.maybe_resolve_launch_on_first_launch() {
            return Some(command);
        }
        self.maybe_open_onboarding_on_first_launch();
        // When the wizard auto-opened (e.g. launched with --profile-id but no
        // session yet), hydrate the saved provider for the resolved profile so
        // the provider-setup step shows server truth instead of "not set".
        if self.active_menu_is_onboarding() {
            self.onboarding_hydrate_saved_provider_command()
        } else {
            None
        }
    }

    /// Resolve the cwd for the per-project launch flow — the `launch/resolve`
    /// probe and the session/prompt its decision drives. Prefers the seeded
    /// `workspace_candidate` (the launch `--cwd`, or the process working
    /// directory for a transport-local launch) over the plain-path
    /// `workspace.root`: a stdio launch's root is the spawn command
    /// ("stdio:octos serve …"), which carries no cwd, so relying on it alone
    /// dead-ends the flow into the onboarding wizard even though the real cwd
    /// was captured at startup by `seed_onboarding_workspace_cwd`. Every launch
    /// consumer (resolve probe, Activate/CrossProfile prompt, Resume open) must
    /// route through this so they agree on the folder. `None` for a remote/ws
    /// launch with no local cwd.
    fn launch_workspace_cwd(&self) -> Option<String> {
        self.state
            .onboarding
            .workspace_candidate
            .clone()
            .or_else(|| onboarding_workspace_cwd(&self.state.workspace.root))
    }

    /// First-launch hook for the per-project launch flow. Emits `launch/resolve`
    /// to learn the folder's launch decision when the backend supports it and we
    /// are on a clean first launch (no session, no menu, a local cwd). Returns
    /// `None` to fall through to the legacy onboarding path — for an older
    /// server, a remote transport with no local cwd, or a launch that already
    /// has a session or an open menu.
    fn maybe_resolve_launch_on_first_launch(&mut self) -> Option<AppUiCommand> {
        if !self.state.sessions.is_empty() || self.state.menu_stack.is_active() {
            return None;
        }
        let supports = self.state.capabilities.as_ref().is_some_and(|caps| {
            caps.supports_feature(crate::model::APPUI_FEATURE_SESSION_WORKSPACE_CWD_V1)
                && caps.supports_method(crate::model::APPUI_METHOD_LAUNCH_RESOLVE)
        });
        if !supports {
            return None;
        }
        // None → remote launch with no local cwd, so there is no per-project
        // decision to make; fall through to the legacy onboarding path.
        let cwd = self.launch_workspace_cwd()?;
        let profile_id = self.state.onboarding.launch_profile_id.clone();
        Some(AppUiCommand::LaunchResolve(
            crate::model::LaunchResolveParams { cwd, profile_id },
        ))
    }

    fn maybe_open_onboarding_on_first_launch(&mut self) {
        if !self.state.sessions.is_empty() || self.state.menu_stack.is_active() {
            return;
        }

        // M22-A: only auto-open onboarding when the backend advertises a
        // *profile-creation* surface (local solo no-OTP, or legacy email
        // OTP). Provider/model-only catalogs do NOT trigger onboarding
        // on first launch because there is nothing to onboard into.
        let Some(capabilities) = self.state.capabilities.as_ref() else {
            return;
        };
        let supports_local_solo = crate::menu::registry::APPUI_FIRST_LAUNCH_LOCAL_SOLO_METHODS
            .iter()
            .any(|method| capabilities.supports_method(method));
        let supports_legacy_auth = crate::menu::registry::APPUI_FIRST_LAUNCH_LEGACY_AUTH_METHODS
            .iter()
            .all(|method| capabilities.supports_method(method));
        if !(supports_local_solo || supports_legacy_auth) {
            return;
        }

        // Phase 3 startup picker. Only a legacy local-solo backend has nameable
        // on-disk profiles to attach (OUP v2 servers own profiles in SQLite, so
        // ignore any leftover legacy `profiles/*.json` files on disk); a pinned
        // `--profile-id`, a first-ever run, or a legacy-auth server all fall
        // through to the pre-existing single onboarding entry.
        let disk_profiles: &[String] = if self.is_oup_v2_server() {
            &[]
        } else {
            &self.state.onboarding.available_profiles
        };
        let decision = crate::model::StartupProfileDecision::decide(
            self.state.onboarding.launch_profile_id.as_deref(),
            disk_profiles,
        );
        match decision {
            // >1 profile, nothing pinned: let the user choose which to attach.
            crate::model::StartupProfileDecision::Pick(_) if supports_local_solo => {
                self.open_menu(MenuId::from(crate::menu::registry::MENU_PROFILE_PICKER));
            }
            // Exactly one profile, nothing pinned: attach it silently and drop
            // into that profile's setup instead of re-running create.
            crate::model::StartupProfileDecision::Attach(profile_id) if supports_local_solo => {
                self.state.status =
                    t!("status.attached_profile", profile = profile_id.clone()).into_owned();
                self.state.onboarding.profile_id = Some(profile_id);
                self.open_menu(MenuId::from(crate::menu::registry::MENU_ONBOARD));
            }
            // Pinned `--profile-id` on a LOCAL-SOLO server: honor it. This
            // launch has no snapshot session or resolved current profile yet, so
            // WITHOUT attaching the wizard would route to `profile/local/create`
            // and ignore the pin. Seed the pinned id as the resolved profile so
            // the wizard scopes to it (provider setup + hydration) instead of
            // creating a new one. Gated on local-solo (same surface as the picker
            // / requested_id path): on a legacy OTP server, pre-resolving the
            // profile would make `onboarding_menu` render provider setup and skip
            // the send_code/verify rows, leaving no way to authenticate — so a
            // legacy `--profile-id` launch falls through to the OTP path below.
            crate::model::StartupProfileDecision::Pinned(profile_id) if supports_local_solo => {
                if self.local_profile_is_missing(&profile_id) == Some(true) {
                    self.begin_missing_local_profile_creation(profile_id);
                } else {
                    if self.state.onboarding.effective_profile_id(None).is_none() {
                        self.state.onboarding.profile_id = Some(profile_id);
                    }
                    self.open_menu(MenuId::from(crate::menu::registry::MENU_ONBOARD));
                }
            }
            // A first-ever run with no profiles, a legacy-auth server (incl. a
            // legacy `--profile-id` launch), or a non-solo Pick/Attach:
            // unchanged behavior — open onboarding (OTP path intact).
            _ => {
                self.open_menu(MenuId::from(crate::menu::registry::MENU_ONBOARD));
            }
        }
    }

    /// Apply a `launch/resolve` decision (Model A). Resume opens the folder's
    /// resolved brain straight away — a bare launch resumes the profile last
    /// used in this folder. Activate ("this folder has no conversation yet") and
    /// CrossProfile ("this folder belongs to another brain") stage the launch
    /// prompt and open its menu, whose items emit the `session/open` follow-up.
    /// NoProfile (or a decision with no resolvable profile / cwd) falls through
    /// to the legacy onboarding path.
    fn apply_launch_resolve_event(
        &mut self,
        result: crate::model::LaunchResolveResult,
    ) -> Option<AppUiCommand> {
        use crate::model::{LaunchDecisionKind, LaunchPromptState};
        // The project-local sticky pointer and `--profile-id` are launch hints,
        // not proof that a local profile exists. Route a missing id into the
        // create step before showing an activation prompt or issuing the doomed
        // `session/open` that produced `profile_unresolved`.
        if let Some(profile_id) = result.resolved_profile.as_deref()
            && self.local_profile_create_supported()
            && self.local_profile_is_missing(profile_id) == Some(true)
        {
            self.begin_missing_local_profile_creation(profile_id.to_owned());
            return None;
        }
        match result.decision {
            LaunchDecisionKind::Resume => match result.resolved_profile {
                Some(profile_id) => self.open_resolved_launch_session(profile_id),
                None => {
                    self.maybe_open_onboarding_on_first_launch();
                    None
                }
            },
            LaunchDecisionKind::Activate | LaunchDecisionKind::CrossProfile => {
                let (Some(resolved_profile), Some(cwd)) =
                    (result.resolved_profile, self.launch_workspace_cwd())
                else {
                    // No resolvable profile or local cwd — fall back to
                    // onboarding rather than opening an empty prompt.
                    self.maybe_open_onboarding_on_first_launch();
                    return None;
                };
                self.state.onboarding.launch_prompt = Some(LaunchPromptState {
                    decision: result.decision,
                    resolved_profile,
                    existing_profiles: result.existing_profiles,
                    cwd,
                });
                self.open_menu(MenuId::from(crate::menu::registry::MENU_LAUNCH_PROMPT));
                None
            }
            LaunchDecisionKind::NoProfile => {
                self.maybe_open_onboarding_on_first_launch();
                None
            }
        }
    }

    /// Every fresh launch route shares the same per-client conversation identity.
    /// Explicit history/resume targets bypass this choice.
    fn workspace_launch_topic(&self) -> &str {
        if self
            .state
            .capabilities
            .as_ref()
            .is_some_and(|caps| caps.supports_method(crate::workspace_team::LIST))
        {
            self.state.workspace_launch_topic.as_str()
        } else {
            "coding"
        }
    }

    /// Build the `session/open` command for a launch-resolved profile, attaching
    /// the workspace cwd so the session lands in this folder's per-project store.
    fn open_resolved_launch_session(&mut self, profile_id: String) -> Option<AppUiCommand> {
        let topic = self.workspace_launch_topic();
        let session_id =
            octos_core::SessionKey::with_profile_topic(&profile_id, "local", "tui", topic);
        // Preserve the target across a rejected `session/open`; AppUiError does
        // not carry request params, and profile-unconfigured recovery needs the
        // id to open model setup for the correct profile.
        self.state.onboarding.profile_id = Some(profile_id.clone());
        self.state.status = t!(
            "status.opening_coding_session",
            profile = profile_id.clone()
        )
        .into_owned();
        Some(AppUiCommand::OpenSession(
            octos_ui_protocol::ui_protocol::SessionOpenParams {
                client_commands: None,
                session_id,
                topic: None,
                profile_id: Some(profile_id),
                cwd: self.launch_workspace_cwd(),
                sandbox: None,
                after: None,
                session_ref: None,
                work_mode: None,
            },
        ))
    }

    fn apply_model_list_event(&mut self, event: ModelListClientEvent) {
        let result = event.result;
        self.state.set_model_catalog(SessionModelCatalog {
            session_id: result.session_id,
            models: result.models,
        });
        self.state.push_activity(ActivityItem::new(
            ActivityKind::Progress,
            "models",
            event.message.clone(),
        ));
        self.state.status = event.message;
    }

    fn apply_model_select_event(&mut self, event: ModelSelectClientEvent) {
        let result = event.result;
        // The transport correlates each select response with its request by
        // JSON-RPC id and hands us the INITIATING session — immune to reply
        // reordering, queue drift, and pre-send rejections. The echoed result
        // key is deliberately never used for targeting (legacy servers echo a
        // synthetic `profile:local:tui#coding` that can collide with a real
        // session); an event without attribution is ignored, not guessed at.
        let Some(session_id) = event.initiating_session else {
            return;
        };
        if let Some(status) = self
            .state
            .session_runtime_statuses
            .iter_mut()
            .find(|status| status.session_id == session_id)
        {
            // Persistence alone does not mean the runtime changed. Older
            // servers may save the default but keep serving the boot model.
            if !result.restart_required && result.runtime_disposition.as_deref() == Some("reloaded")
            {
                status.model = Some(result.selected.clone());
                if let Some(stamp) = result.runtime_policy_stamp.clone() {
                    status.runtime_policy_stamp = Some(stamp);
                }
            }
        }
        if !result.restart_required
            && result.runtime_disposition.as_deref() != Some("restart_required")
            && let Some(catalog) = self
                .state
                .session_model_catalogs
                .iter_mut()
                .find(|catalog| catalog.session_id == session_id)
        {
            for model in &mut catalog.models {
                model.selected = model.model == result.selected.model
                    && model.provider == result.selected.provider
                    && model.route == result.selected.route;
            }
            if !catalog.models.iter().any(|model| {
                model.model == result.selected.model
                    && model.provider == result.selected.provider
                    && model.route == result.selected.route
            }) {
                catalog.models.push(result.selected);
            }
        }
        self.state.push_activity(ActivityItem::new(
            ActivityKind::Progress,
            "model",
            event.message.clone(),
        ));
        self.state.status = event.message;
    }

    fn apply_mcp_status_event(&mut self, event: McpStatusClientEvent) {
        let result = event.result;
        self.state.set_mcp_catalog(SessionMcpCatalog {
            session_id: result.session_id,
            servers: result.servers,
        });
        self.state.push_activity(ActivityItem::new(
            ActivityKind::Progress,
            "mcp",
            event.message.clone(),
        ));
        self.state.status = event.message;
    }

    fn apply_mcp_config_list_event(&mut self, event: McpConfigListClientEvent) {
        self.state.mcp_config_catalog = Some(event.result);
        self.state.push_activity(ActivityItem::new(
            ActivityKind::Progress,
            t!("status.activity_mcp_config").into_owned(),
            event.message.clone(),
        ));
        self.state.status = event.message;
    }

    fn apply_mcp_config_mutation_event(&mut self, event: McpConfigMutationClientEvent) {
        self.state.push_activity(ActivityItem::new(
            ActivityKind::Progress,
            t!("status.activity_mcp_config").into_owned(),
            event.message.clone(),
        ));
        self.state.status = event.message;
    }

    fn apply_permission_profile_event(&mut self, event: PermissionProfileClientEvent) {
        self.state
            .set_permission_profile(event.session_id, event.current);
        self.state.push_activity(ActivityItem::new(
            ActivityKind::Progress,
            "permissions",
            event.message.clone(),
        ));
        self.state.status = event.message;
    }

    /// Fold a `session/list` result into `resume_sessions` (newest-first) for
    /// the `/resume` picker, then let any open menu repaint. Tolerant of missing
    /// fields: each entry parses as a [`ResumeSessionRow`] whose non-`id` fields
    /// default, so a short/legacy `SessionInfo` still lands. A payload that is
    /// not an array of objects leaves the previous list untouched and records a
    /// status line rather than clearing the picker.
    fn apply_session_list_result(&mut self, result: SessionListResult) {
        // A `session/list` result has now landed, so the `/resume` picker must
        // stop showing `Loading`: mark the list loaded whether it parses or not
        // (a malformed payload still ends the in-flight fetch — the picker then
        // renders "No sessions" with the parse-error status, not `Loading`
        // forever).
        self.state.resume_list_loaded = true;
        match serde_json::from_value::<Vec<ResumeSessionRow>>(result.sessions) {
            Ok(mut rows) => {
                // Stable sort by `updated_at` DESC. `Option<String>` orders
                // `None` below `Some`, so `b.cmp(a)` puts the most-recent first
                // and pushes timestamp-less rows to the end while preserving
                // their server order (the documented fallback).
                rows.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
                let count = rows.len();
                self.state.resume_sessions = rows;
                self.state.status = t!("status.resume_loaded", count = count).into_owned();
            }
            Err(err) => {
                self.state.status =
                    t!("status.resume_parse_failed", error = err.to_string()).into_owned();
            }
        }
    }

    /// Apply a `session/rollback` result (`/rewind`): re-render the trimmed
    /// transcript through the exact same path `session/hydrate` uses, then
    /// restore the chosen user message (the stashed, session-keyed
    /// `pending_rewind_prefill`) so the user can edit and resend it. The stash
    /// is cleared and the status reports how many turns were dropped.
    fn apply_session_rollback_result(&mut self, result: SessionRollbackResult) {
        let dropped = result.dropped_turns;
        let rolled_session = result.thread.session_id.clone();
        // Unlike an unsolicited hydrate, an explicit rollback deliberately
        // withdraws this session's unconfirmed transcript rows.
        self.state
            .optimistic_user_messages
            .retain(|optimistic| optimistic.session_id != rolled_session);
        // The server returns the trimmed session as a `SessionHydrateResult`, so
        // reuse the hydrate render path verbatim to repaint the transcript. A
        // deliberate rollback must NOT auto-submit a stale staged prompt into the
        // just-trimmed session, so the drain command is discarded here (the stale
        // live_reply is still cleared, which is what matters for the repaint).
        let _ = self.apply_session_hydrate_result(result.thread);
        // Rebuild the `/rewind` picker rows from the now-trimmed transcript. The
        // snapshot taken when the picker opened still lists the just-dropped
        // turns; if the picker is still open (the caller then calls
        // `refresh_active_menu_if_open`) it would otherwise offer already-dropped
        // turns. Recomputing keeps `rewind_turns` consistent with the transcript.
        self.state.rewind_turns = self.collect_rewind_turns();
        // Rewind-and-edit: only the rollback we actually stashed for may consume
        // the stash (a result for a DIFFERENT session leaves it in place for the
        // matching result). The prefill lands in the LIVE composer only when the
        // rewound session is still the active one — if the user switched
        // sessions while the rollback was in flight it becomes that session's
        // composer draft (restored on switch-back) instead of clobbering the
        // composer of whatever session is active now.
        if self
            .state
            .pending_rewind_prefill
            .as_ref()
            .is_some_and(|(key, _)| key == &rolled_session)
        {
            let (key, prefill) = self
                .state
                .pending_rewind_prefill
                .take()
                .expect("checked above");
            let key_is_active = self
                .state
                .active_session()
                .is_some_and(|session| session.id == key);
            if key_is_active {
                // Same composer-set mechanism as `LocalAction::EditComposer`.
                self.state.set_composer_text(prefill);
                self.state.focus = FocusPane::Composer;
            } else if let Some(draft) = self
                .state
                .composer_drafts
                .iter_mut()
                .find(|draft| draft.session_id == key)
            {
                draft.text = prefill;
            } else if !prefill.is_empty() {
                self.state
                    .composer_drafts
                    .push(crate::model::ComposerDraft {
                        session_id: key,
                        text: prefill,
                    });
            }
        }
        self.state.status = t!("status.rewind_complete", count = dropped).into_owned();
    }

    /// Finalize a hydrated turn the server reports TERMINAL that is still latched
    /// locally as the session's `live_reply` (the backend-restart wedge).
    ///
    /// The GAP-1 reconcile deliberately skips the live turn — correct for a
    /// transient mid-stream reconnect where `live_reply` is genuinely still
    /// streaming. But when the authoritative hydrate snapshot says that very turn
    /// is already `Completed`/`Errored`/`Interrupted`, the local `live_reply` is
    /// STALE: the backend died mid-stream and will never send the rest of the
    /// deltas or a terminal event. Left latched, `active_turn()` reports a phantom
    /// in-flight turn forever and every new prompt stages instead of starting a
    /// turn (the composer wedges).
    ///
    /// Drop the stale `live_reply` (its committed answer, if any, is already in
    /// the authoritative `messages` the hydrate just installed — re-committing it
    /// here would duplicate the card), run the same terminal cleanup the live
    /// `TurnCompleted`/`TurnError` chokepoint does, and mark the turn terminal so
    /// a late delta cannot resurrect it. Returns the staged-queue drain command so
    /// a prompt queued behind the dead turn is released.
    fn finalize_stale_hydrated_live_turn(
        &mut self,
        session_id: &SessionKey,
        turn_id: &TurnId,
    ) -> Option<AppUiCommand> {
        let session = self.find_session_mut(session_id)?;
        match session.live_reply.as_ref() {
            Some(live) if &live.turn_id == turn_id => session.live_reply = None,
            // Not the live turn (or already cleared, e.g. by a prior
            // `reconcile_after_backend_relaunch`) — nothing to finalize here.
            _ => return None,
        }
        // Peer-dock lifecycle: a hydrate-reported terminal (the backend died
        // mid-stream, so no live `TurnCompleted`/`TurnError` will ever arrive) is
        // still this peer's turn ending — stamp it, or the peer reverts to a
        // stale `○ idle` after reconnect and `/peer clear` can't prune it.
        self.state.mark_peer_finished(session_id);
        // This IS the interrupted turn's settle when the backend restarted
        // under it (no `turn/completed`/`turn/error` will ever arrive) — the
        // deferred Esc/Ctrl+C prompt restore applies here too (codex P2), or
        // the prompt is silently lost after Esc + reconnect.
        self.restore_interrupted_prompt_on_settle(session_id, turn_id);
        self.state
            .live_reasoning
            .remove(&(session_id.clone(), turn_id.clone()));
        self.state
            .clear_live_reply_segment_boundaries(session_id, turn_id);
        self.state
            .v2_live_assistant_segments
            .remove(&(session_id.clone(), turn_id.clone()));
        self.state
            .assistant_projection_lanes
            .remove(&(session_id.clone(), turn_id.clone()));
        self.release_staged_gate_for_turn(session_id, turn_id);
        self.state.mark_turn_completed(session_id, turn_id);
        self.state
            .reconcile_terminal_turn_running_activity(session_id, turn_id);
        // A pending approval/question for the dead turn is stale.
        if self.state.approval.as_ref().is_some_and(|approval| {
            &approval.session_id == session_id && &approval.turn_id == turn_id
        }) {
            self.state.approval = None;
        }
        self.clear_question_for_turn(session_id, turn_id);
        self.submit_next_pending_if_idle()
    }

    /// A delayed snapshot that still calls an observed-terminal turn active
    /// cannot replace newer committed output or revive its pending decisions.
    /// Request a fresh snapshot instead. Cursors are deliberately not compared:
    /// hydrate head cursors are non-atomic lower bounds and may use other scopes.
    fn hydrate_predates_observed_terminal(&self, result: &SessionHydrateResult) -> Option<TurnId> {
        result
            .turns
            .as_deref()
            .unwrap_or_default()
            .iter()
            .find(|turn| {
                matches!(
                    turn.state,
                    TurnLifecycleState::Active | TurnLifecycleState::Interrupting
                ) && (self
                    .state
                    .is_turn_completed(&result.session_id, &turn.turn_id)
                    || turn.thread_id.as_ref().is_some_and(|thread| {
                        self.state
                            .v2_turn_ids
                            .get(&(result.session_id.clone(), thread.clone()))
                            .is_some_and(|id| self.state.is_turn_completed(&result.session_id, id))
                    }))
            })
            .map(|turn| turn.turn_id.clone())
    }

    fn refresh_stale_hydrate_once(
        &mut self,
        session: &SessionKey,
        turn: TurnId,
    ) -> Option<AppUiCommand> {
        // The stale reply answers the in-flight hydrate (dispatch is deduped
        // per session, so at most one is outstanding), but this branch
        // early-returns before `apply_session_hydrate_result` clears its
        // marker — release it here. While it stays armed, the refresh below
        // (and every later hydrate on this connection) is dedup-rejected and
        // the session strands until an unrelated path clears the set.
        self.state.hydrate_in_flight.remove(session);
        let command = self.hydrate_session_state_command(session)?;
        let epoch = self.state.connection_epoch;
        self.state
            .stale_hydrate_refreshes
            .retain(|(_, _, recorded_epoch)| *recorded_epoch == epoch);
        if !self
            .state
            .stale_hydrate_refreshes
            .insert((session.clone(), turn, epoch))
        {
            // The once-guard already fired for this turn: drop the duplicate
            // refresh and the marker it just armed.
            self.state.hydrate_in_flight.remove(session);
            return None;
        }
        Some(command)
    }

    fn apply_session_hydrate_result(
        &mut self,
        result: SessionHydrateResult,
    ) -> Option<AppUiCommand> {
        let session_id = result.session_id.clone();
        // OUTER_LOOP_REVIEW #12: the in-flight hydrate is answered — the next
        // producer (resume, reconnect, phantom probe) may dispatch again.
        self.state.hydrate_in_flight.remove(&session_id);
        // Staged-queue drain released when a stale live turn is finalized below.
        let mut drain: Option<AppUiCommand> = None;
        let existing = self
            .find_session(&session_id)
            .map(|session| session.messages.as_slice())
            .unwrap_or_default();
        let projected_messages = project_hydrated_messages(&result, existing);
        let message_count = projected_messages
            .as_ref()
            .map_or(0, |projection| projection.messages.len());
        let thread_count = result.threads.as_ref().map_or(0, Vec::len);
        let turn_count = result.turns.as_ref().map_or(0, Vec::len);
        let pending_approvals_present = result.pending_approvals.is_some();
        let approval_count = result.pending_approvals.as_ref().map_or(0, Vec::len);

        if let Some(projection) = projected_messages {
            // Rebuild only this authoritative session. Register positions
            // before optimistic rows are restored: that insertion path shifts
            // ownership structurally alongside the actual messages.
            self.state
                .background_completion_rows
                .retain(|(owner_session, _), _| owner_session != &session_id);
            self.state.background_completion_rows.extend(
                projection
                    .background_rows
                    .into_iter()
                    .map(|(id, row)| ((session_id.clone(), id), row)),
            );
            let messages = projection.messages;
            let mut turn_anchors = projection.turn_anchors;
            let (replaced_existing, rendered_history_changed) =
                if let Some(session) = self.find_session_mut(&session_id) {
                    let previous_messages = std::mem::replace(&mut session.messages, messages);
                    // task-steer-retained-until-echo: reconcile retained steers
                    // against the authoritative history (see the snapshot path).
                    self.state
                        .settle_retained_steers_reflected_by_history(&session_id);
                    self.state.optimistic_user_messages.retain(|optimistic| {
                        optimistic.session_id != session_id
                            || !result
                                .turns
                                .as_deref()
                                .unwrap_or_default()
                                .iter()
                                .any(|turn| {
                                    turn.turn_id == optimistic.turn_id
                                        && matches!(
                                            turn.state,
                                            TurnLifecycleState::Completed
                                                | TurnLifecycleState::Errored
                                                | TurnLifecycleState::Interrupted
                                        )
                                })
                    });
                    // A delayed boot hydrate may predate a submitted prompt.
                    // Restore only this session's unconfirmed local rows BEFORE
                    // comparing the immutable scrollback prefix. Confirmation
                    // must inspect canonical rows, not our restored inserts.
                    let inserted = self
                        .state
                        .restore_hydrated_optimistic_user_messages(&session_id, &previous_messages);
                    // Canonical indices were measured after display projection,
                    // before local optimistic restoration. Rebase through the
                    // actual insertions, never locate an equal-text user row.
                    for inserted_at in inserted {
                        for (_, index) in &mut turn_anchors {
                            if *index >= inserted_at {
                                *index += 1;
                            }
                        }
                    }
                    // #651: a mid-turn backend recycle fails the latched turn
                    // with a locally synthesized failure card (a replayed
                    // `orphaned_by_restart` terminal, or the relaunch
                    // reconcile's own `backend_relaunched` one), but the
                    // server records that terminal as a ledger EVENT, not a
                    // transcript row — this projection has no trace of it and
                    // the wholesale replace above just wiped the card.
                    // Restore it alongside the optimistic user rows — without
                    // it an unattended pane shows a clean transcript with no
                    // record of the lost turn. The match below also carries
                    // switch-finalized partial text committed under the same
                    // turn thread; keeping it is deliberate. Bounded by the
                    // `errored_turns` per-session FIFO cap, like every other
                    // consumer of that set.
                    let lost_errored_turn_rows = previous_messages
                        .iter()
                        .filter(|message| {
                            message.role == MessageRole::Assistant
                                && message.thread_id.as_deref().is_some_and(|thread| {
                                    self.state
                                        .is_turn_errored_by_wire_ids(&session_id.0, thread)
                                })
                        })
                        .cloned()
                        .collect::<Vec<_>>();
                    if !lost_errored_turn_rows.is_empty() {
                        let hydrated = self
                            .find_session_mut(&session_id)
                            .expect("hydrated session exists");
                        for card in lost_errored_turn_rows {
                            // Suppress only an identical row: a projected row
                            // may legitimately share the turn's thread (a
                            // partial assistant row committed before the child
                            // died) — that is not the failure card, and the
                            // card must still be restored next to it.
                            if !hydrated.messages.iter().any(|message| {
                                message.role == MessageRole::Assistant
                                    && message.thread_id == card.thread_id
                                    && message.content == card.content
                            }) {
                                hydrated.messages.push(card);
                            }
                        }
                    }
                    let rendered_history_changed = !hydrated_history_preserves_rendered_prefix(
                        &previous_messages,
                        &self
                            .find_session(&session_id)
                            .expect("hydrated session exists")
                            .messages,
                    );
                    // codex P1: do NOT clear `live_reply` here. The hydrate result
                    // is COMMITTED history only; `live_reply` holds the turn that is
                    // still streaming. On a mid-turn reconnect, clearing it silently
                    // dropped the rest of that turn's deltas (the turn froze). Keep
                    // it — subsequent deltas keep appending and `TurnCompleted` still
                    // commits it normally.
                    (true, rendered_history_changed)
                } else {
                    self.state.sessions.push(SessionView {
                        id: session_id.clone(),
                        title: session_id.0.clone(),
                        profile_id: self.profile_stamp_for_session_key(&session_id),
                        messages,
                        tasks: Vec::new(),
                        live_reply: None,
                    });
                    // Full switch bundle (draft + staged-queue housekeeping), not a
                    // bare `selected_session` assignment — see `switch_selected_session`.
                    self.close_file_picker_for_session_switch();
                    self.state
                        .switch_selected_session(self.state.sessions.len().saturating_sub(1));
                    (false, false)
                };
            self.state.scroll_transcript_to_latest();
            // Only a NON-PREFIX replacement needs a full re-flush. A reconnect
            // normally hydrates the exact same committed history already in
            // immutable native scrollback; forcing a re-flush in that case is
            // itself visible duplication (the real soak showed the exact
            // "Fleet Synthesis Report" twice). Append-only hydration is also
            // safe: ScrollbackTracker emits the suffix naturally. Keep the
            // explicit re-flush for a genuine rewrite, which is the partial-peer
            // history case this seam originally fixed.
            if replaced_existing
                && rendered_history_changed
                && self
                    .state
                    .active_session()
                    .is_some_and(|active| active.id == session_id)
            {
                self.state.request_transcript_reflush(&session_id);
            }
            // Restore ownership before archived tool replay. A cold client has
            // no local submit anchors; canonical metadata is its only proof.
            for (turn, index) in turn_anchors {
                self.state
                    .restore_hydrated_turn_prompt_anchor(&session_id, &turn, index);
            }
        }

        if let Some(context_state) = result.context_state.as_ref() {
            self.state.context_lifecycle_mut(&session_id).state =
                Some(context_lifecycle_state_from_ui(context_state));
        }

        if let Some(threads) = result.threads.as_ref()
            && self.state.thread_graph_detail.active
        {
            self.state.thread_graph_detail.open(
                &octos_ui_protocol::ui_protocol::ThreadGraphGetResult {
                    session_id: session_id.clone(),
                    cursor: result.cursor.clone(),
                    threads: threads.clone(),
                    orphans: Vec::new(),
                },
            );
        }

        // Re-apply the server's canonical v2 tool projection envelopes so
        // archived turn groups regain their per-action rows after a restart,
        // rather than rendering a bare "N action(s)" header with no children.
        // This is idempotent via `applied_hydrate_tool_envelopes`.
        if let Some(envelopes) = result.replayed_tool_envelopes.as_deref() {
            let hydrated_turns = result.turns.as_deref().unwrap_or(&[]);
            // Tool-call ids whose ToolStart THIS pass created — Progress/End
            // envelopes only mutate rows this replay owns (or upgrade a
            // still-running row), never a richer live-streamed terminal row.
            let mut created = std::collections::HashSet::new();
            for envelope in envelopes {
                self.apply_replayed_tool_envelope(
                    &session_id,
                    envelope,
                    hydrated_turns,
                    &mut created,
                );
            }
            // Archive replayed rows of already-terminal turns so they render
            // as completed turn groups (children under the summary chip)
            // rather than lingering in the live activity strip. Never capture
            // the currently-streaming turn.
            let live_turn = self
                .state
                .sessions
                .iter()
                .find(|session| session.id == session_id)
                .and_then(|session| session.live_reply.as_ref())
                .map(|live_reply| live_reply.turn_id.clone());
            for turn in result.turns.iter().flatten() {
                let is_terminal = matches!(
                    turn.state,
                    TurnLifecycleState::Completed
                        | TurnLifecycleState::Errored
                        | TurnLifecycleState::Interrupted
                );
                if is_terminal && live_turn.as_ref() != Some(&turn.turn_id) {
                    self.state
                        .capture_completed_turn_activity(&session_id, &turn.turn_id);
                }
            }
        }

        if let Some(turns) = result.turns.as_ref() {
            // GAP 1: orphan activity-chip self-heal on the rehydrate path. A
            // client rehydrating a session whose turn is already TERMINAL
            // (Completed/Errored/Interrupted) but that still carries a stranded
            // running-status activity item (a `ToolStarted` whose `ToolCompleted`
            // never arrived) would otherwise pin "Orchestrating…" forever after
            // reconnect — the hydrate path never ran the terminal reconcile that
            // the live `TurnCompleted`/`TurnError` chokepoint does. Reconcile each
            // genuinely-terminal hydrated turn here, sharing the exact same sweep.
            //
            // The session's currently-live turn is special: for a transient
            // mid-stream reconnect its running work is legitimately in-flight and
            // must NOT be reconciled. But when the AUTHORITATIVE snapshot reports
            // that very turn terminal, the backend died mid-stream and the local
            // `live_reply` is stale — finalize it (drop the latch, drain the
            // staged queue) so the composer un-wedges instead of latching a
            // phantom active turn forever.
            let live_turn_id = self
                .state
                .sessions
                .iter()
                .find(|session| session.id == session_id)
                .and_then(|session| session.live_reply.as_ref())
                .map(|live_reply| live_reply.turn_id.clone());
            for turn in turns {
                let is_terminal = matches!(
                    turn.state,
                    TurnLifecycleState::Completed
                        | TurnLifecycleState::Errored
                        | TurnLifecycleState::Interrupted
                );
                if !is_terminal {
                    continue;
                }
                if live_turn_id.as_ref() == Some(&turn.turn_id) {
                    let command =
                        self.finalize_stale_hydrated_live_turn(&session_id, &turn.turn_id);
                    drain = drain.or(command);
                } else {
                    self.state
                        .reconcile_terminal_turn_running_activity(&session_id, &turn.turn_id);
                }
            }

            if self.state.turn_state_detail.active
                && let Some(active_turn) = turns.last()
            {
                self.state.turn_state_detail.open(
                    &octos_ui_protocol::ui_protocol::TurnStateGetResult {
                        session_id: session_id.clone(),
                        turn_id: active_turn.turn_id.clone(),
                        state: active_turn.state,
                        context: result.context.clone(),
                        context_state: result.context_state.clone(),
                        started_at: active_turn.started_at,
                        completed_at: active_turn.completed_at,
                        thread_id: active_turn.thread_id.clone(),
                        committed_seqs: Vec::new(),
                        running: None,
                        completed_at_durable: None,
                    },
                );
            }
        }

        if let Some(approvals) = result.pending_approvals {
            self.apply_hydrated_pending_approvals(&session_id, approvals);
        }

        if let Some(questions) = result.pending_questions {
            self.apply_hydrated_pending_questions(&session_id, questions);
        }

        let mut sections = Vec::new();
        if result.messages.is_some() {
            sections.push(t!("status.message_count", count = message_count).into_owned());
        }
        if result.threads.is_some() {
            sections.push(t!("status.thread_count", count = thread_count).into_owned());
        }
        if result.turns.is_some() {
            sections.push(t!("status.turn_count", count = turn_count).into_owned());
        }
        if approval_count > 0 || pending_approvals_present {
            sections.push(t!("status.pending_approval_count", count = approval_count).into_owned());
        }
        let summary = if sections.is_empty() {
            t!("status.session_state").into_owned()
        } else {
            sections.join(", ")
        };
        self.state.status = t!("status.session_hydrated", summary = summary).into_owned();
        // task-stuck-run-state-watchdog: an authoritative `turns` answer with
        // NO Active/Interrupting entry is server evidence that nothing is
        // live. If the local state is still the phantom InProgress shape (no
        // live reply, no pre-token marker, no staged gate), reset it and drain
        // the queue — the anti-wedge that `finalize_stale_hydrated_live_turn`
        // provides for a latched live reply, extended to the run-state.
        if let Some(turns) = result.turns.as_ref()
            && !turns.iter().any(|turn| {
                matches!(
                    turn.state,
                    TurnLifecycleState::Active | TurnLifecycleState::Interrupting
                )
            })
            && self.phantom_in_progress(&session_id)
        {
            let status = t!("status.phantom_turn_reconciled").into_owned();
            let command = self.reset_phantom_run_state(&session_id, status);
            drain = drain.or(command);
        }
        // A `SessionHydrateResult` carries a bare `UiCursor` (stream + seq) and
        // no health at all, and the only other probe on this path
        // (`probe_active_session_status_if_missing`) fires solely when NO status
        // is cached. So the client kept rendering the PRE-reconnect health
        // forever: the operator followed the unhealthy-cursor warning's own
        // remedy — "reconnect to rehydrate" — and nothing ever confirmed the
        // stream recovered, or that it hadn't. Re-read status here; the probe
        // deduplicates against one already queued.
        if self.state.capabilities.as_ref().is_some_and(|caps| {
            caps.supports_method(crate::model::APPUI_METHOD_SESSION_STATUS_READ)
        }) {
            self.state.enqueue_session_status_probe(session_id.clone());
        }
        // OUTER_LOOP_REVIEW #30: the session bootstrap + hydrate is complete
        // — if a startup prompt is armed (and not yet dispatched), emit its
        // single turn/start now. The arm survives reconnects (the #27
        // replay drives a fresh hydrate, which lands here again) until
        // dispatch; once emitted the arm clears and `startup_prompt_dispatched`
        // latches, so a post-dispatch reconnect's re-hydrate never re-sends.
        if self.state.startup_fork_session && !self.state.readonly {
            self.state.startup_fork_session = false;
            let short = TurnId::new().0.to_string();
            let fork_cmd =
                AppUiCommand::SessionFork(octos_ui_protocol::ui_protocol::SessionForkParams {
                    session_id: session_id.clone(),
                    new_chat_id: format!("fork-{}", &short[..8.min(short.len())]),
                    copy_messages: None,
                });
            return drain.or(Some(fork_cmd));
        }
        if let Some((model, provider)) = self.state.startup_model_override.take() {
            let select_cmd = AppUiCommand::SelectModel(crate::model::ModelSelectParams {
                session_id: session_id.clone(),
                model,
                provider,
                route: None,
            });
            return drain.or(Some(select_cmd));
        }
        if let Some(prompt_command) = self.take_startup_prompt_command(&session_id) {
            drain = drain.or(Some(prompt_command));
        }
        drain
    }

    fn take_startup_prompt_command(&mut self, session_id: &SessionKey) -> Option<AppUiCommand> {
        if self.state.startup_prompt_pending.is_some()
            && !self.state.startup_prompt_dispatched
            && !self.state.readonly
        {
            let text = self
                .state
                .startup_prompt_pending
                .take()
                .expect("checked is_some");
            self.state.startup_prompt_dispatched = true;
            let turn_id = TurnId::new();
            return Some(AppUiCommand::SubmitPrompt(TurnStartParams {
                origin: None,
                tool_context: None,
                session_id: session_id.clone(),
                turn_id,
                input: vec![InputItem::Text { text }],
                media: Vec::new(),
                topic: None,
                rewrite_for: None,
                reasoning_effort: None,
                live_video: false,
            }));
        }
        None
    }

    /// Apply one hydrate-replayed tool envelope (#1515) quietly: transcript
    /// activity effects only — no run-state flips, no status-bar writes (the
    /// replayed turn is history, not live work).
    fn apply_replayed_tool_envelope(
        &mut self,
        session_id: &SessionKey,
        envelope: &EnvelopeV2,
        hydrated_turns: &[octos_ui_protocol::ui_protocol::HydratedTurn],
        created: &mut std::collections::HashSet<(Option<TurnId>, String)>,
    ) {
        let key = (
            session_id.0.clone(),
            envelope.thread_id.clone(),
            envelope.seq,
        );
        if !self
            .state
            .applied_hydrate_tool_envelopes
            .insert(key.clone())
        {
            return;
        }
        // V2 carries an explicit turn id. The hydrated-turn lookup keeps the
        // Stage-3 compatibility alias working if a replayed v2 record uses a
        // thread-shaped id while the snapshot has the canonical UUID.
        let turn_id = hydrated_turns
            .iter()
            .find(|turn| {
                turn.turn_id.0.to_string() == envelope.turn_id
                    || turn.thread_id.as_deref() == Some(envelope.turn_id.as_str())
            })
            .map(|turn| turn.turn_id.clone())
            .or_else(|| serde_json::from_value(Value::String(envelope.turn_id.clone())).ok());
        if turn_id.is_none() {
            // Unknown ownership is not a shared "None" turn. A later hydrate
            // may supply the compatibility mapping, so keep it retryable.
            self.state.applied_hydrate_tool_envelopes.remove(&key);
            return;
        }
        match &envelope.payload {
            PayloadV2::ToolStart {
                tool_call_id,
                name,
                arguments_preview,
                write_path: _,
            } => {
                // A live-streamed row (or a prior replay already archived into
                // the turn log) covers this call — never double-render it.
                let in_live = self.state.activity.iter().any(|item| {
                    item.kind == ActivityKind::Tool
                        && item.session_id.as_ref() == Some(session_id)
                        && item.tool_call_id.as_deref() == Some(tool_call_id.as_str())
                        && item.turn_id.as_ref() == turn_id.as_ref()
                });
                let in_archive = turn_id.as_ref().is_some_and(|turn| {
                    self.state.turn_activity_logs.iter().any(|log| {
                        &log.session_id == session_id
                            && &log.turn_id == turn
                            && log.items.iter().any(|item| {
                                item.kind == ActivityKind::Tool
                                    && item.tool_call_id.as_deref() == Some(tool_call_id.as_str())
                            })
                    })
                });
                if in_live || in_archive {
                    return;
                }
                created.insert((turn_id.clone(), tool_call_id.clone()));
                let mut item = ActivityItem::new(ActivityKind::Tool, name.clone(), "running")
                    .with_tool_call(tool_call_id.clone())
                    .with_session(session_id.clone());
                if let Some(turn_id) = turn_id {
                    item = item.with_turn(turn_id);
                }
                if let Some(preview) = arguments_preview.clone() {
                    item = item.with_detail(preview);
                }
                self.state.push_activity(item);
            }
            PayloadV2::ToolProgress {
                tool_call_id,
                message,
            } => {
                if !created.contains(&(turn_id.clone(), tool_call_id.clone())) {
                    return;
                }
                // Archived rows keep the invocation echo in `detail`; the
                // latest progress line rides as the interim result excerpt
                // (ToolEnd's real excerpt replaces it when present).
                self.state.update_tool_activity(
                    (session_id, turn_id.as_ref(), tool_call_id),
                    "running",
                    None,
                    Some(message.clone()),
                    None,
                    None,
                );
            }
            PayloadV2::ToolEnd {
                tool_call_id,
                status,
                error,
                reason,
                output_preview,
                duration_ms,
            } => {
                // Apply when this replay created the row, or upgrade a row
                // that is still "running" (its Start was applied by an earlier
                // hydrate whose ledger already holds the Start seq). Never
                // touch a terminal row — a live-streamed completion may carry
                // richer output than the envelope.
                let upgradeable = created.contains(&(turn_id.clone(), tool_call_id.clone()))
                    || self.state.activity.iter().any(|item| {
                        item.kind == ActivityKind::Tool
                            && item.session_id.as_ref() == Some(session_id)
                            && item.turn_id.as_ref() == turn_id.as_ref()
                            && item.tool_call_id.as_deref() == Some(tool_call_id.as_str())
                            && item.status == "running"
                    });
                if !upgradeable {
                    return;
                }
                let (label, success) = match status {
                    EnvelopeToolEndStatus::Complete => ("complete", Some(true)),
                    EnvelopeToolEndStatus::Error => ("failed", Some(false)),
                    EnvelopeToolEndStatus::Skipped => ("skipped", None),
                    EnvelopeToolEndStatus::Aborted => ("aborted", Some(false)),
                };
                // Same layout as the live arm: keep the invocation echo in
                // `detail`; the failure text is the result excerpt.
                let failure_text = error.clone().or_else(|| reason.clone());
                self.state.update_tool_activity(
                    (session_id, turn_id.as_ref(), tool_call_id),
                    label,
                    None,
                    output_preview.clone().or(failure_text),
                    success,
                    *duration_ms,
                );
            }
            _ => {}
        }
    }

    fn apply_review_start_result(&mut self, result: ReviewStartResult) {
        let workflow = result.workflow.as_deref().unwrap_or("code_review");
        let backend = result.backend.as_deref().unwrap_or("backend");
        let agent_count = result.agent_count.unwrap_or_default();
        let status = if result.accepted {
            t!(
                "status.review_started",
                count = agent_count,
                backend = backend
            )
            .into_owned()
        } else {
            t!("status.review_not_accepted").into_owned()
        };
        self.state.push_activity(
            ActivityItem::new(
                ActivityKind::Progress,
                t!("status.activity_code_review").into_owned(),
                status.clone(),
            )
            .with_turn(result.turn_id.clone())
            .with_detail(format!(
                "workflow={workflow}, session={}",
                result.session_id
            )),
        );
        if result.accepted && self.event_targets_active_session(&result.session_id) {
            self.state.set_run_state_in_progress();
        }
        self.state.status = status;
    }

    fn apply_hydrated_pending_approvals(
        &mut self,
        session_id: &SessionKey,
        approvals: Vec<octos_ui_protocol::ui_protocol::ApprovalRequestedEvent>,
    ) {
        let count = approvals.len();
        let Some(event) = approvals.into_iter().last() else {
            if self
                .state
                .approval
                .as_ref()
                .is_some_and(|approval| &approval.session_id == session_id)
            {
                self.state.approval = None;
                if self.event_targets_active_session(session_id) {
                    if self.state.active_turn().is_some() {
                        self.state.set_run_state_in_progress();
                    } else if self.state.run_state.is_active() {
                        self.state.set_run_state_idle();
                    }
                }
            }
            // tui#398: an empty hydrate is the reconnect-truth "nothing
            // pending" for this session — clear its background stash too.
            self.state.pending_session_approvals.remove(session_id);
            return;
        };
        // tui#398: hydrate for a NON-focused session routes to the stash
        // (chip ⚠), exactly like the live event — not the global modal.
        if !self
            .state
            .active_session()
            .is_some_and(|session| &session.id == session_id)
        {
            let approval = ApprovalModalState::from_event(event);
            self.state
                .pending_session_approvals
                .insert(session_id.clone(), approval);
            return;
        }
        let title = event.title.clone();
        self.state.push_activity(
            ActivityItem::new(
                ActivityKind::Approval,
                t!("status.activity_pending_approvals").into_owned(),
                t!("status.pending_approval_count", count = count).into_owned(),
            )
            .with_turn(event.turn_id.clone())
            .with_detail(title.clone()),
        );
        let mut approval = ApprovalModalState::from_event(event);
        approval.visible = self.state.approval_auto_open;
        if approval.visible {
            // A visible approval takes key priority over the expanded diff
            // overlay but renders beneath it — collapse the overlay so the
            // dialog receiving approve/deny keys is on screen.
            self.reveal_pending_decision();
        }
        self.state.approval = Some(approval);
        self.state.focus = FocusPane::Composer;
        self.state.set_run_state_blocked(title);
    }

    /// UPCR-2026-023 reconnect path: re-render a still-pending AskUserQuestion
    /// from `session/hydrate`, mirroring [`Self::apply_hydrated_pending_approvals`].
    fn apply_hydrated_pending_questions(
        &mut self,
        session_id: &SessionKey,
        questions: Vec<UserQuestionRequestedEvent>,
    ) {
        let Some(event) = questions.into_iter().last() else {
            if self
                .state
                .user_question
                .as_ref()
                .is_some_and(|picker| &picker.session_id == session_id)
            {
                self.state.user_question = None;
                if self.event_targets_active_session(session_id) {
                    if self.state.active_turn().is_some() {
                        self.state.set_run_state_in_progress();
                    } else if self.state.run_state.is_active() {
                        self.state.set_run_state_idle();
                    }
                }
            }
            // tui#398: reconnect-truth clear for the background stash too.
            self.state.pending_session_questions.remove(session_id);
            return;
        };
        // tui#398: hydrate for a NON-focused session routes to the stash.
        if !self
            .state
            .active_session()
            .is_some_and(|session| &session.id == session_id)
        {
            let picker = UserQuestionPickerState::from_event(event);
            self.state
                .pending_session_questions
                .insert(session_id.clone(), picker);
            return;
        }
        let title = event.title.clone();
        self.state.push_activity(
            ActivityItem::new(
                ActivityKind::Approval,
                t!("status.activity_pending_question").into_owned(),
                title.clone(),
            )
            .with_turn(event.turn_id.clone()),
        );
        let mut picker = UserQuestionPickerState::from_event(event);
        picker.visible = self.state.user_question_auto_open;
        if picker.visible {
            // A visible question owns the keyboard before the expanded diff
            // overlay, but renders below it. Collapse the overlay so hydrate
            // cannot leave the user answering an invisible dialog.
            self.reveal_pending_decision();
        }
        self.state.user_question = Some(picker);
        self.state.focus = FocusPane::Composer;
        self.state.set_run_state_blocked(title);
    }

    fn apply_profile_llm_catalog_event(&mut self, event: ProfileLlmCatalogClientEvent) {
        self.state.profile_llm_catalog = Some(event.result);
        self.state.push_activity(ActivityItem::new(
            ActivityKind::Progress,
            t!("status.activity_provider_catalog").into_owned(),
            event.message.clone(),
        ));
        self.state.status = event.message;
    }

    /// True while first-launch onboarding is resolving the profile through
    /// legacy email-OTP (`send_code`/`verify`/`me`) and auth is NOT yet done:
    /// no session, no local-solo support, legacy auth advertised, and the
    /// profile still unresolved (auth not verified). While this holds, a
    /// pre-auth startup reply (`profile/llm/list` / skills) must be IGNORED —
    /// not just for the `onboarding.profile_id` seed but for `profile_llm_state`
    /// / `profile_skills` too, since `current_profile_for_onboarding` derives the
    /// resolved profile from any of them and would flip the menu to provider
    /// setup, dropping the OTP rows. Once OTP auth resolves the profile
    /// (`apply_auth_me` sets `profile_id` + `auth_verified`), this is false and
    /// hydration proceeds normally.
    fn legacy_otp_first_launch_active(&self) -> bool {
        if !self.state.sessions.is_empty()
            || self.local_profile_create_supported()
            || self.state.onboarding.profile_id.is_some()
            || self.state.onboarding.auth_verified
        {
            return false;
        }
        self.state
            .capabilities
            .as_ref()
            .is_some_and(|capabilities| {
                crate::menu::registry::APPUI_FIRST_LAUNCH_LEGACY_AUTH_METHODS
                    .iter()
                    .all(|method| capabilities.supports_method(method))
            })
    }

    /// Pre-resolve `onboarding.profile_id` from a startup reply that echoes a
    /// profile id (e.g. a `--profile-id` launch's bootstrap `profile/llm/list`),
    /// when it is not already resolved. Callers gate the legacy-OTP case via
    /// [`Self::legacy_otp_first_launch_active`] before invoking this.
    fn maybe_seed_onboarding_profile_id(&mut self, reply_profile_id: Option<&str>) {
        if self.state.onboarding.profile_id.is_some() {
            return;
        }
        if let Some(profile_id) =
            reply_profile_id.and_then(|profile_id| non_empty_string(profile_id.to_owned()))
        {
            self.state.onboarding.profile_id = Some(profile_id);
        }
    }

    fn apply_profile_llm_list_event(&mut self, event: ProfileLlmListClientEvent) {
        // Legacy email-OTP first-launch: ignore a pre-auth reply entirely so the
        // profile stays unresolved (both the seed AND profile_llm_state, which
        // resolves it via current_profile_for_onboarding) and the OTP rows
        // survive until auth completes. Re-fetched post-auth via the hydrate
        // command once the profile legitimately resolves.
        if self.legacy_otp_first_launch_active() {
            return;
        }
        self.maybe_seed_onboarding_profile_id(event.result.profile_id.as_deref());
        self.state.profile_llm_state = Some(event.result.clone());
        if let Some(session_id) = self.active_session().map(|session| session.id.clone()) {
            self.state.set_model_catalog(SessionModelCatalog {
                session_id,
                models: event.result.models(),
            });
        }
        self.state.push_activity(ActivityItem::new(
            ActivityKind::Progress,
            "providers",
            event.message.clone(),
        ));
        self.state.status = event.message;
    }

    fn apply_sub_providers_list_event(&mut self, event: SubProvidersListClientEvent) {
        self.state.sub_providers_state = Some(event.result);
        self.state.push_activity(ActivityItem::new(
            ActivityKind::Progress,
            "research",
            event.message.clone(),
        ));
        self.state.status = event.message;
    }

    fn apply_sub_providers_mutation_event(&mut self, event: SubProvidersMutationClientEvent) {
        // The staged removal is a one-shot: once any sub_providers mutation
        // round-trips, drop the pending intent so a re-opened confirm can't
        // re-fire it (it survives snapshot replay along with the rest of
        // `onboarding`).
        self.state.onboarding.pending_research_lane_removal = None;
        let mut lane_save_completed = false;
        if event.result.applied {
            self.state.sub_providers_state = Some(event.result.to_list_result());
            // Codex PR384 review (F2): a lane SAVE round-trip must complete the
            // wizard's pending save, not just refresh the lanes cache — otherwise
            // the wizard wedges in `Saving(ResearchLane)` until the 30s timeout.
            // Scope the consume to the wizard's OWN lane save (pending Save +
            // ResearchLane target): an unrelated applied sub_providers mutation
            // (inline `/research add`, a lane remove) must NOT swallow a pending
            // Test/primary Save — that would drop the real response into the
            // legacy `None` arm and falsely mark the provider saved (PR384
            // review P2-d). On consume, finish like the fallback save does:
            // reset the staged selection and record what was saved (P3-f).
            let lane_save_in_flight = matches!(
                self.state.onboarding.provider_pending,
                Some(OnboardingProviderPending::Save)
            ) && matches!(
                self.state.onboarding.provider_save_target,
                Some(OnboardingProviderSaveTarget::ResearchLane)
            );
            // Mutation events carry no request id (transport correlates by
            // method only), so also require the echoed lane list to CONTAIN
            // the key we saved: a concurrent unrelated mutation (inline add of
            // another key, a lane remove) echoes a list without our key and is
            // provably not our save's completion. An EMPTY echo can't disprove
            // it, so it still consumes (a server that echoes no rows must not
            // wedge the wizard for 30s).
            let echo_matches_pending_key =
                match self.state.onboarding.pending_research_lane_key.as_deref() {
                    Some(key) => {
                        event.result.sub_providers.is_empty()
                            || event
                                .result
                                .sub_providers
                                .iter()
                                .any(|lane| lane.key == key)
                    }
                    None => true,
                };
            if lane_save_in_flight && echo_matches_pending_key {
                let staged_provider_label = self.state.onboarding.provider_label();
                let lane_key = self.state.onboarding.pending_research_lane_key.take();
                self.state.onboarding.provider_pending = None;
                self.state.onboarding.provider_pending_since = None;
                self.state.onboarding.provider_save_target = None;
                self.state.onboarding.provider_tested = false;
                self.state.onboarding.provider_test_failure_reason = None;
                self.state.onboarding.last_saved_provider_label =
                    Some(staged_provider_label.clone());
                self.state.onboarding.last_saved_provider_target =
                    Some(OnboardingProviderSaveTarget::ResearchLane);
                // Do NOT clear `research_lane_intent` here. A completed lane save
                // leaves the wizard OPEN and re-focuses "Add another model" (see
                // `focus_provider_start_row` below), so the flag must stay true —
                // else the NEXT lane added in the same wizard loses its intent and
                // Saves as the profile's PRIMARY provider (no fast/strong picker,
                // lane not persisted, onboarding-completion rows appear). The
                // wizard-close guard (`clear_research_lane_intent_if_wizard_closed`)
                // owns the flag's death when the user finally Escs/closes.
                self.state.onboarding.reset_staged_provider();
                // Post-save hint (P1-b UX): name the lane key so the user knows
                // which routing slot deep_research will pick up.
                self.state.onboarding.last_message = Some(
                    t!(
                        "status.research_lane_saved",
                        key = lane_key.as_deref().unwrap_or("?"),
                        label = staged_provider_label
                    )
                    .into_owned(),
                );
                lane_save_completed = true;
            }
        }
        // A persisted lane is NOT live until the server restarts, and the
        // wizard path is the only one that said so (`status.research_lane_saved`
        // carries "restart to apply"). An inline `/research add` fell through to
        // the bare server message, so the lane looked active while
        // deep_research kept resolving `cheap`/`strong` to the coding provider.
        // Say it on every applied mutation the wizard did not already announce.
        let message = if event.result.restart_required && !lane_save_completed {
            t!(
                "status.sub_provider_restart_required",
                message = event.message
            )
            .into_owned()
        } else {
            event.message.clone()
        };
        self.state.push_activity(ActivityItem::new(
            ActivityKind::Progress,
            "research",
            message.clone(),
        ));
        self.state.status = message;
        if lane_save_completed {
            self.refresh_active_menu_if_open();
            self.focus_provider_start_row();
        }
    }

    fn apply_profile_llm_mutation_event(&mut self, event: ProfileLlmMutationClientEvent) {
        let is_model_removal = event.kind == ProfileLlmMutationKind::Delete;
        // Delete is an independent operation: do not consume a staged Test/Save
        // if responses ever cross. Its explicit transport-level kind also means
        // cancellation leftovers cannot make a later upsert look like a delete.
        let pending = (!is_model_removal)
            .then(|| self.state.onboarding.provider_pending.take())
            .flatten();
        let save_target = (!is_model_removal)
            .then(|| self.state.onboarding.provider_save_target.take())
            .flatten();
        if is_model_removal {
            self.state.onboarding.pending_model_removal = None;
        }
        let staged_provider_label = self.state.onboarding.provider_label();
        let mut reset_staged_provider = false;
        if event.result.applied {
            let list_result = event.result.to_list_result();
            let primary_remains = list_result.primary_provider().is_some();
            // Test responses may omit the provider list, so the ordinary path
            // preserves the prior cache when the echo is empty. Delete results
            // are authoritative even when the last model was removed and the
            // returned list is empty.
            if is_model_removal || profile_llm_list_has_provider_state(&list_result) {
                self.state.profile_llm_state = Some(list_result);
            }
            if is_model_removal {
                // Server truth now owns whether a primary still exists. Drop
                // local "last saved" hints when the primary was removed so
                // re-adding its family/model/route is treated as a fresh draft.
                // When a primary remains (for example after deleting a
                // fallback), its server record remains authoritative.
                self.state.onboarding.provider_saved = primary_remains;
                self.state.onboarding.provider_tested = false;
                if !primary_remains {
                    self.state.onboarding.saved_primary_provider_label = None;
                    self.state.onboarding.last_saved_provider_label = None;
                    self.state.onboarding.last_saved_provider_target = None;
                }
                self.state.onboarding.provider_test_failure_reason = None;
            } else {
                match pending {
                    Some(OnboardingProviderPending::Test) => {
                        self.state.onboarding.provider_tested = true;
                        // M22-E: a successful test clears any prior
                        // failure reason so the menu does not surface
                        // a stale "test failed" recovery line.
                        self.state.onboarding.provider_test_failure_reason = None;
                    }
                    Some(OnboardingProviderPending::Save) => {
                        match save_target.unwrap_or(OnboardingProviderSaveTarget::Primary) {
                            OnboardingProviderSaveTarget::Primary => {
                                self.state.onboarding.provider_saved = true;
                                self.state.onboarding.provider_tested = true;
                                self.state.onboarding.saved_primary_provider_label =
                                    Some(staged_provider_label.clone());
                            }
                            OnboardingProviderSaveTarget::Fallback
                            | OnboardingProviderSaveTarget::ResearchLane => {
                                self.state.onboarding.provider_tested = false;
                                reset_staged_provider = true;
                            }
                        }
                        self.state.onboarding.last_saved_provider_label =
                            Some(staged_provider_label.clone());
                        self.state.onboarding.last_saved_provider_target =
                            Some(save_target.unwrap_or(OnboardingProviderSaveTarget::Primary));
                        self.state.onboarding.provider_test_failure_reason = None;
                    }
                    None => {
                        self.state.onboarding.provider_saved = true;
                        self.state.onboarding.provider_tested = true;
                        self.state.onboarding.saved_primary_provider_label =
                            Some(staged_provider_label.clone());
                        self.state.onboarding.last_saved_provider_label =
                            Some(staged_provider_label.clone());
                        self.state.onboarding.last_saved_provider_target =
                            Some(OnboardingProviderSaveTarget::Primary);
                        self.state.onboarding.provider_test_failure_reason = None;
                    }
                }
            }
            if reset_staged_provider {
                self.state.onboarding.reset_staged_provider();
            }
            self.state.onboarding.last_message = Some(event.message.clone());
        } else if pending.is_some() {
            // M22-E: a failed `profile/llm/test` (or save) must
            // NOT mark the provider as ready. Record the typed
            // failure reason from the server so the menu shows a
            // recovery line — `provider_tested` stays false and
            // `provider_status()` reports `TestFailed`.
            if matches!(pending, Some(OnboardingProviderPending::Test)) {
                self.state.onboarding.provider_tested = false;
                let staged_secret = self.state.onboarding.api_key.clone();
                self.state.onboarding.provider_test_failure_reason =
                    Some(provider_failure_reason(&event, staged_secret.as_ref()));
            }
            self.state.onboarding.last_message = Some(event.message.clone());
        }
        if let Some(session_id) = self.active_session().map(|session| session.id.clone()) {
            let models = event.result.models();
            self.state
                .set_model_catalog(SessionModelCatalog { session_id, models });
        }
        self.state.push_activity(ActivityItem::new(
            ActivityKind::Progress,
            "providers",
            event.message.clone(),
        ));
        self.state.status = event.message;
        if reset_staged_provider {
            self.refresh_active_menu_if_open();
            self.focus_provider_start_row();
        } else if event.result.applied && pending.is_some() {
            self.refresh_active_menu_and_advance();
        } else {
            self.refresh_active_menu_if_open();
        }
    }

    fn apply_profile_skills_list_event(&mut self, event: ProfileSkillsListClientEvent) {
        // See `apply_profile_llm_list_event`: ignore a pre-auth reply during
        // legacy email-OTP first-launch so it does not resolve the profile
        // (`profile_skills` also feeds `current_profile_for_onboarding`).
        if self.legacy_otp_first_launch_active() {
            return;
        }
        self.maybe_seed_onboarding_profile_id(event.result.profile_id.as_deref());
        self.state.profile_skills = Some(event.result);
        self.state.push_activity(ActivityItem::new(
            ActivityKind::Progress,
            "skills",
            event.message.clone(),
        ));
        self.state.status = event.message;
    }

    fn apply_profile_skills_registry_search_event(
        &mut self,
        event: ProfileSkillsRegistrySearchClientEvent,
    ) {
        // See `apply_profile_llm_list_event`: ignore a pre-auth reply during
        // legacy email-OTP first-launch (it also feeds
        // `current_profile_for_onboarding` via `profile_skill_registry`).
        if self.legacy_otp_first_launch_active() {
            return;
        }
        self.maybe_seed_onboarding_profile_id(event.result.profile_id.as_deref());
        self.state.profile_skill_registry = Some(event.result);
        self.state.push_activity(ActivityItem::new(
            ActivityKind::Progress,
            t!("status.activity_skill_registry").into_owned(),
            event.message.clone(),
        ));
        self.state.status = event.message;
    }

    fn apply_profile_skills_mutation_event(&mut self, event: ProfileSkillsMutationClientEvent) {
        self.state.push_activity(ActivityItem::new(
            ActivityKind::Progress,
            "skills",
            event.message.clone(),
        ));
        self.state.status = event.message;
    }

    fn apply_session_status_event(&mut self, event: SessionStatusClientEvent) {
        if let Some(capabilities) = event.result.capabilities.clone() {
            self.state.set_capabilities(capabilities);
        }
        if let Some(profile_id) = event.result.profile_id.as_deref() {
            if let Some(session) = self
                .state
                .sessions
                .iter_mut()
                .find(|session| session.id == event.result.session_id)
            {
                session.profile_id = Some(profile_id.to_owned());
            }
        }
        // M22-D: snapshot the stamp BEFORE consuming the result so
        // we can compare it against the staged permission profile.
        let stamp = event.result.runtime_policy_stamp.clone();
        let effective_model = event.result.model.clone();
        // Same reason: `set_runtime_status` consumes the result below.
        let session_id = event.result.session_id.clone();
        let cursor_healthy = event.result.cursor.as_ref().map(|cursor| cursor.healthy);
        let message = event.message;
        self.state
            .set_runtime_status(SessionRuntimeStatus::from(event.result));
        if let Some(effective_model) = effective_model.as_ref() {
            self.state
                .reconcile_model_catalog_with_effective(&session_id, effective_model);
        }
        if let (Some(staged), Some(stamp)) = (
            self.state.onboarding.staged_permission_profile.clone(),
            stamp,
        ) {
            let mismatch = permission_profile_stamp_mismatch(&staged, &stamp);
            self.state.onboarding.permission_profile_mismatch = mismatch.clone();
            if let Some(reason) = mismatch {
                self.state.push_activity(
                    ActivityItem::new(
                        ActivityKind::Warning,
                        t!("status.activity_permission_profile_mismatch").into_owned(),
                        reason.clone(),
                    )
                    .with_detail(t!("status.server_clamped_onboarding_choice").into_owned())
                    .with_session(session_id.clone()),
                );
            }
        }
        self.state.push_activity(
            ActivityItem::new(
                ActivityKind::Progress,
                t!("status.activity_runtime_status").into_owned(),
                message.clone(),
            )
            .with_session(session_id.clone()),
        );
        self.state.status = message;
        self.warn_on_unhealthy_cursor(&session_id, cursor_healthy);
    }

    /// Surface `cursor.healthy: false` — the server's warning that stream
    /// replay may drop events.
    ///
    /// Until now it was decoded onto the status model and never read, so a
    /// broken stream was indistinguishable from a slow agent: the turn simply
    /// sat there. This is the predictive signal; `protocol/replay_lossy` is the
    /// after-the-fact one, and both point the operator at the same remedy.
    ///
    /// `session/status/read` is POLLED, so the warning fires on the transition
    /// into unhealthy, not on every refresh — otherwise a persistently degraded
    /// stream would bury the activity feed under identical rows.
    fn warn_on_unhealthy_cursor(&mut self, session_id: &SessionKey, healthy: Option<bool>) {
        match healthy {
            Some(false) => {
                if !self.state.unhealthy_cursors.insert(session_id.clone()) {
                    return;
                }
                let message = t!("status.cursor_unhealthy").into_owned();
                self.state.push_activity(
                    ActivityItem::new(
                        ActivityKind::Warning,
                        t!("status.activity_cursor_unhealthy").into_owned(),
                        message.clone(),
                    )
                    .with_session(session_id.clone()),
                );
                self.state.status = message;
            }
            // Recovered, or a server that reports no cursor block at all: clear
            // the latch so a later relapse warns again.
            _ => {
                self.state.unhealthy_cursors.remove(session_id);
            }
        }
    }

    fn apply_tool_status_event(&mut self, event: ToolStatusClientEvent) {
        let result = event.result;
        let session_id = result.session_id.clone();
        self.state.set_tool_catalog(SessionToolCatalog {
            session_id: result.session_id,
            policy_id: result.policy_id,
            coding_tool_contract: result.coding_tool_contract,
            tools: result.tools,
        });
        self.state.push_activity(
            ActivityItem::new(ActivityKind::Progress, "tools", event.message.clone())
                .with_session(session_id),
        );
        self.state.status = event.message;
    }

    fn apply_tool_config_list_event(&mut self, event: ToolConfigListClientEvent) {
        self.state.tool_config_catalog = Some(event.result);
        self.state.push_activity(ActivityItem::new(
            ActivityKind::Progress,
            t!("status.activity_tool_config").into_owned(),
            event.message.clone(),
        ));
        self.state.status = event.message;
    }

    fn apply_tool_config_mutation_event(&mut self, event: ToolConfigMutationClientEvent) {
        self.state.push_activity(ActivityItem::new(
            ActivityKind::Progress,
            t!("status.activity_tool_config").into_owned(),
            event.message.clone(),
        ));
        self.state.status = event.message;
    }

    fn apply_progress(&mut self, event: UiProgressEvent) -> Option<AppUiCommand> {
        // Retain the latest cumulative usage (tokens + session cost) per session
        // for the whole-job indicator. Merge so a partial update (only cost, or
        // only tokens) doesn't wipe the other field.
        if let Some(token_cost) = event.metadata.token_cost.as_ref() {
            let entry = self
                .state
                .session_usage
                .entry(event.session_id.clone())
                .or_insert((None, None, None));
            if token_cost.input_tokens.is_some() {
                entry.0 = token_cost.input_tokens;
            }
            if token_cost.output_tokens.is_some() {
                entry.1 = token_cost.output_tokens;
            }
            if token_cost.session_cost.is_some() {
                entry.2 = token_cost.session_cost;
            }
            // Real per-model context window for an honest ctx-fill gauge.
            if let Some(window) = token_cost.context_window {
                self.state
                    .session_context_window
                    .insert(event.session_id.clone(), window);
            }
            self.state
                .oasp_telemetry
                .entry(event.session_id.clone())
                .or_default()
                .record_token_cost(token_cost);
        }
        // Gap 2 fix #3: surface the `UiRetryBackoff` carried on
        // `metadata.retry` (previously ignored) so the harness status row can
        // render "retrying (attempt N)". A non-retry progress event clears the
        // stale entry so a settled turn doesn't linger as "retrying".
        if let Some(retry) = event.metadata.retry.as_ref() {
            self.state
                .session_retry
                .insert(event.session_id.clone(), retry.clone());
        } else {
            self.state.session_retry.remove(&event.session_id);
        }
        // Turn terminals are monotonic (mirror `ToolStarted`/`ToolProgress`):
        // an aborted tool process can still emit `progress/updated` frames
        // after `turn/error`, and by then the interrupt marker and live reply
        // have been reconciled, so the generic in-progress guard cannot see
        // the dead turn. Consult the turn-scoped terminal tombstone before
        // recording an activity row or touching the run-state. Session-level
        // bookkeeping above (usage, retry) is turn-agnostic and stays.
        if event
            .turn_id
            .as_ref()
            .is_some_and(|turn_id| self.state.is_turn_completed(&event.session_id, turn_id))
        {
            return None;
        }
        let status = progress_status(&event);
        let record_activity = should_record_progress_activity(&event);
        let diff_preview_request = event.metadata.file_mutation.as_ref().and_then(|notice| {
            notice
                .preview_id
                .clone()
                .map(|preview_id| (notice.operation.clone(), notice.path.clone(), preview_id))
        });
        let mutation_detail = event.metadata.file_mutation.as_ref().map(|notice| {
            let preview = if notice.preview_id.is_some() {
                " | diff preview ready"
            } else {
                ""
            };
            format!("{} {}{preview}", notice.operation, notice.path)
        });
        if record_activity {
            let mut item = ActivityItem::new(
                ActivityKind::Progress,
                event
                    .metadata
                    .label
                    .clone()
                    .unwrap_or_else(|| event.metadata.kind.clone()),
                status.clone(),
            )
            // Session attribution: a background session's progress rows must
            // not drift the active transcript's scroll (see push_activity).
            .with_session(event.session_id.clone());
            if let Some(turn_id) = event.turn_id.clone() {
                item = item.with_turn(turn_id);
            }
            if let Some(detail) = event.metadata.detail.clone().or(mutation_detail) {
                item = item.with_detail(detail);
            }
            self.state.push_activity(item);
        }
        if event.turn_id.is_some() && self.event_targets_active_session(&event.session_id) {
            self.state.set_run_state_in_progress();
        }

        // A whimsical persona status word (`progress/updated{kind:"status_word"}`,
        // rotated server-side ~every 8s) drives the harness gradient line above
        // the composer. Store it keyed with the event's turn so the render can
        // ignore a word left over from a prior turn (a stale word never shows).
        // A word with an empty label clears it (falls back to the phase). An
        // event without a turn_id can't be attributed, so it is skipped.
        // A whimsical persona status word drives the harness gradient line.
        // Store it ONLY for the session's CURRENT turn (its live_reply turn) —
        // a delayed/replayed event for any other turn is ignored, so it can
        // never clobber the current word (and no TurnId ordering is assumed,
        // which is not guaranteed across client/server id generators — codex).
        if event.metadata.kind == octos_ui_protocol::ui_protocol::progress_kinds::STATUS_WORD {
            let current_turn = self
                .find_session(&event.session_id)
                .and_then(|session| session.live_reply.as_ref())
                .map(|live_reply| live_reply.turn_id.clone());
            if let (Some(turn_id), Some(current_turn)) = (event.turn_id.clone(), current_turn) {
                if turn_id == current_turn {
                    // The word normally arrives in `label` (the pinned
                    // server's rotator shape); accept `message` as fallback
                    // so a message-only status_word is stored rather than
                    // silently dropped (codex on #512: with the status-line
                    // gate, a message-only word had NO surface at all).
                    match event
                        .metadata
                        .label
                        .as_deref()
                        .or(event.metadata.message.as_deref())
                        .map(str::trim)
                        .filter(|word| !word.is_empty())
                    {
                        Some(word) => {
                            self.state.session_status_word.insert(
                                event.session_id.clone(),
                                (
                                    turn_id,
                                    word.to_owned(),
                                    // Fresh word ⇒ the harness line replays
                                    // the decrypt entrance from now.
                                    std::time::Instant::now(),
                                ),
                            );
                        }
                        None => {
                            self.state.session_status_word.remove(&event.session_id);
                        }
                    }
                }
            }
        }

        if let Some((operation, path, preview_id)) = diff_preview_request {
            if self.state.diff_preview.overlay_active() {
                return None;
            }
            let request_already_in_flight = self.state.diff_preview.loading
                && self.state.diff_preview.requested_preview_id.as_ref() == Some(&preview_id);
            self.state
                .diff_preview
                .open_loading_for_turn(preview_id.clone(), event.turn_id.clone());
            self.state.status = t!(
                "status.opening_diff_preview",
                operation = operation,
                path = path
            )
            .into_owned();
            if !request_already_in_flight {
                return Some(AppUiCommand::GetDiffPreview(DiffPreviewGetParams {
                    session_id: event.session_id,
                    preview_id,
                }));
            }
            return None;
        }

        // The persona status word's home is the HARNESS line (stored in
        // `session_status_word` above, where it replaces the Working phase).
        // It carries its word in `label`, so it is not bare-kind — exclude it
        // here explicitly or the same word renders on two lines at once.
        let is_status_word =
            event.metadata.kind == octos_ui_protocol::ui_protocol::progress_kinds::STATUS_WORD;
        if !is_status_word
            && !is_noisy_progress_status(&status)
            && !progress_metadata_is_bare_kind(&event.metadata)
        {
            self.state.status = status;
        }
        None
    }

    fn apply_notification(&mut self, notification: UiNotification) -> Option<AppUiCommand> {
        match notification {
            // #1477 voice rich-output visual lifecycle. octoscode does not yet
            // render generated visuals (a separate feature); ignore gracefully
            // so newer servers that emit these don't wedge the client.
            UiNotification::VisualGenerating(_)
            | UiNotification::VisualSucceeded(_)
            | UiNotification::VisualFailed(_) => None,
            // Streamed voice audio (#1504) — the TUI has no audio surface;
            // ignore gracefully so newer servers don't wedge the client.
            UiNotification::VoiceAudioChunk(_) => None,
            // #1801 v3: against an rc.13+ core the `peer/staged` frame decodes
            // to this typed variant. (Older cores lacked it, so #405 routes
            // the raw frame through a transport string-intercept →
            // `ClientEvent::PeerStaged`.) Route both to the one handler; the
            // dual idempotency in `apply_peer_staged_event` makes any overlap
            // a no-op — an already-open peer session is never re-kicked.
            UiNotification::PeerStaged(event) => {
                self.apply_peer_staged_event(crate::model::PeerStagedParams {
                    session_id: event.session_id,
                    topic: event.topic,
                    slug: event.slug,
                    brief: event.brief,
                    brief_path: event.brief_path,
                    cwd: event.cwd,
                    worktree_branch: event.worktree_branch,
                    profile_id: event.profile_id,
                })
            }
            // Core 34d971d7: `peer/closed` decodes to this typed variant on
            // newer cores. Route to the same handler the raw-frame intercept
            // uses (mirror of the PeerStaged dual path above).
            UiNotification::PeerClosed(event) => {
                self.apply_peer_closed_event(crate::model::PeerClosedParams {
                    session_id: event.session_id,
                    topic: event.topic,
                    slug: event.slug,
                    profile_id: event.profile_id,
                })
            }
            UiNotification::PeerUpdated(event) => {
                if event.status == "closed" {
                    self.apply_peer_closed_event(crate::model::PeerClosedParams {
                        session_id: event.peer_session_id,
                        topic: event.topic,
                        slug: event.slug,
                        profile_id: event.profile_id,
                    })
                } else {
                    let display_name = Self::peer_display_name(&event.brief_path, &event.slug);
                    let detail = event
                        .detail
                        .as_deref()
                        .map(|d| format!(" — {d}"))
                        .unwrap_or_default();
                    let summary = format!("peer `{display_name}`: {}{detail}", event.status);
                    self.state.push_activity(
                        ActivityItem::new(ActivityKind::Progress, "peer/updated", summary.clone())
                            .with_session(event.peer_session_id.clone()),
                    );
                    self.state.swarm_cockpit.push_board_message(
                        crate::swarm_cockpit::SwarmBoardMessage {
                            sender: display_name,
                            recipient: "swarm".into(),
                            body: summary.clone(),
                            kind: "status".into(),
                        },
                    );
                    self.state.status = summary;
                    None
                }
            }
            UiNotification::PeerTeamMessageReceived(event) => {
                let sender = if event.peer_message.from_agent.trim().is_empty() {
                    "peer"
                } else {
                    event.peer_message.from_agent.trim()
                };
                let body = event.peer_message.text.trim();
                let preview: String = body.chars().take(120).collect();
                let summary = format!("peer message from {sender}: {preview}");
                self.state.push_activity(
                    ActivityItem::new(
                        ActivityKind::Progress,
                        "peer/team/message_received",
                        summary.clone(),
                    )
                    .with_session(event.session_id.clone()),
                );
                self.state.swarm_cockpit.push_board_message(
                    crate::swarm_cockpit::SwarmBoardMessage {
                        sender: sender.to_string(),
                        recipient: event.session_id.to_string(),
                        body: body.to_string(),
                        kind: "team".into(),
                    },
                );
                self.state.status = summary;
                None
            }
            UiNotification::SessionOpened(event) => {
                let session_id = event.session_id.clone();
                // `session/open` is a lifecycle snapshot as well as a routing
                // acknowledgement. Install its typed state before applying
                // the raw semantic-cache overlay carried by
                // `ClientEvent::ContextLifecycle`, keeping generation and
                // cache epoch from the same response.
                if let Some(context_state) = event.context_state.as_ref() {
                    self.state.context_lifecycle_mut(&session_id).state =
                        Some(context_lifecycle_state_from_ui(context_state));
                }
                // Bug 2: a `session/opened` for a peer we JUST closed (its
                // kickoff already dropped) would otherwise fall through to the
                // generic open path below and resurrect it as a focused generic
                // row. Swallow it within the close window; a legitimate slug
                // REUSE either restages past the TTL or was un-stamped on restage
                // (`apply_peer_staged_event`), so it is never suppressed. Pruned
                // on access to stay bounded.
                self.state
                    .recently_closed_peers
                    .retain(|_, closed_at| closed_at.elapsed() < Self::RECENTLY_CLOSED_PEER_TTL);
                if self
                    .state
                    .recently_closed_peers
                    .remove(&session_id)
                    .is_some()
                {
                    return None;
                }
                // #395: a `/peer`-prepared session landing. Popped BEFORE the
                // switch bundle so a `--go`-less peer never steals focus (and
                // never clobbers the foreground workspace/pane state below).
                // Stale entries (>TTL, dead open) were pruned by the take — a
                // late open then degrades to a normal focused session open.
                let mut peer_kickoff = self.state.take_pending_peer_kickoff(&session_id);
                // Restore the server-persisted per-session reasoning effort so
                // /thinking + its menu reflect it after a full restart (the server
                // is the source of truth; `None` means no override is stored).
                match event.reasoning_effort {
                    Some(level) => {
                        self.state
                            .session_reasoning_effort
                            .insert(session_id.clone(), level);
                    }
                    None => {
                        self.state.session_reasoning_effort.remove(&session_id);
                    }
                }
                if let Some(kickoff) = peer_kickoff.take_if(|kickoff| !kickoff.go) {
                    // Background peer (default): land the session + fire the
                    // kickoff without touching focus, panes, or the global
                    // workspace root.
                    return self.open_peer_session_in_background(
                        session_id,
                        event.active_profile_id,
                        kickoff,
                    );
                }
                // A kickoff-LESS `session/opened` for a PEER must NOT steal focus
                // — it is a BACKGROUND peer re-open (e.g. a second open after the
                // kickoff was already consumed on the first) NOT a user switch.
                // The only opens that focus here are `--go` peers (kickoff still
                // `Some(go=true)`, so `peer_kickoff.is_none()` is false) and
                // genuine non-peer sessions. Land/refresh the row silently and
                // leave the master focused. Mirror of the Bug-2 closed-peer guard.
                let is_peer_open = session_id
                    .topic()
                    .is_some_and(|topic| topic.starts_with("peer-"))
                    || self.state.opened_peer_sessions.contains(&session_id);
                if peer_kickoff.is_none() && is_peer_open {
                    if let Some(index) = self
                        .state
                        .sessions
                        .iter()
                        .position(|session| session.id == session_id)
                    {
                        self.state.sessions[index].profile_id = event.active_profile_id.clone();
                    } else {
                        self.state.sessions.push(SessionView {
                            id: session_id.clone(),
                            title: session_id
                                .topic()
                                .map(str::to_owned)
                                .unwrap_or_else(|| session_id.0.clone()),
                            profile_id: event.active_profile_id.clone(),
                            messages: Vec::new(),
                            tasks: Vec::new(),
                            live_reply: None,
                        });
                    }
                    return None;
                }
                if let Some(panes) = event.panes {
                    self.state.apply_pane_snapshot(panes);
                }
                if let Some(workspace_root) = event.workspace_root {
                    self.state.workspace.root = workspace_root;
                }
                // Both branches run the full switch bundle
                // (`switch_selected_session`) so the outgoing session's
                // composer draft is persisted (not silently deleted or
                // attributed to the incoming session) and staged messages
                // stay bound to the session they were staged in.
                self.close_file_picker_for_session_switch();
                if let Some(index) = self
                    .state
                    .sessions
                    .iter()
                    .position(|session| session.id == session_id)
                {
                    self.state.switch_selected_session(index);
                    self.state.sessions[index].profile_id = event.active_profile_id.clone();
                } else {
                    self.state.sessions.push(SessionView {
                        id: session_id.clone(),
                        title: session_id.0.clone(),
                        profile_id: event.active_profile_id.clone(),
                        messages: Vec::new(),
                        tasks: Vec::new(),
                        live_reply: None,
                    });
                    self.state
                        .switch_selected_session(self.state.sessions.len().saturating_sub(1));
                }
                if self.state.active_turn().is_none() {
                    self.state.set_run_state_idle();
                }
                // Idle incoming session with staged messages → drain them now
                // that it is active again (queued on the follow-up queue; this
                // arm has its own return value). After the idle reset above so
                // a drained submit's in-progress run state is not clobbered.
                self.enqueue_staged_drain_after_switch();
                // Issue #4: finishing the setup wizard must drop the user into a
                // clean, ready coding surface — not leave the onboarding menu
                // stacked over the chat. When a session opens while an
                // onboarding menu is active, tear the wizard down so the
                // composer is focused and the transcript is the active surface.
                if self.active_menu_is_onboarding() {
                    self.close_all_menus();
                    self.state.focus = FocusPane::Composer;
                }
                self.state.status =
                    format!("Opened {} on {}", session_id.0, self.state.protocol_version);
                if let Some(command) = self.hydrate_session_state_command(&session_id) {
                    self.state.enqueue_autonomy_hydration(command);
                }
                // M15-E: queue autonomy hydration follow-ups so the
                // local mirror reflects backend truth on session open
                // and after reconnect. Gated on
                // `coding.autonomy.v1` — old servers receive no probe.
                let hydration = self.hydrate_autonomy_state_commands(&session_id);
                for command in hydration {
                    self.state.enqueue_autonomy_hydration(command);
                }
                // The composer footer shows the current model, which lives on
                // the per-session runtime status. That status is only ever
                // created by a `session/status/read`, so probe for it on open
                // (when advertised) — otherwise the model never appears until
                // the user happens to open a status/model menu. Cheap,
                // idempotent, gated on the capability so older servers that do
                // not advertise it are left untouched, and DEDUPED — the switch
                // bundle above usually queued this probe already.
                if self.state.capabilities.as_ref().is_some_and(|caps| {
                    caps.supports_method(crate::model::APPUI_METHOD_SESSION_STATUS_READ)
                }) {
                    self.state.enqueue_session_status_probe(session_id.clone());
                }
                // #395 `--go`: the switch bundle above made the peer session
                // ACTIVE, so the standard submit path (optimistic echo, run
                // state, pre-token marker, gate housekeeping) targets it —
                // submit the kickoff through it.
                if let Some(kickoff) = peer_kickoff {
                    let slug = self.peer_slug_for_key(&session_id);
                    let prompt = Self::peer_kickoff_prompt(&kickoff.brief, &kickoff.brief_path);
                    // Staging-aware submit (K3 review): a reused peer topic
                    // whose session already has a live turn must STAGE the
                    // kickoff like any other input-while-busy, not fire a
                    // second turn/start into it.
                    return self.queue_or_start_prompt_turn(
                        prompt,
                        t!("status.peer_switched", slug = slug).into_owned(),
                    );
                }
                // M22-D: if the user staged a permission profile in
                // onboarding, apply it now that we have a session id.
                // Server authority is preserved — the follow-up RPC
                // is only emitted when `permission/profile/set` is
                // advertised, and the runtime policy stamp returned
                // afterward is the source of truth.
                if let Some(update) = self.state.onboarding.staged_permission_profile.clone() {
                    if self.state.capabilities.as_ref().is_some_and(|caps| {
                        caps.supports_method(
                            crate::menu::registry::APPUI_METHOD_PERMISSION_PROFILE_SET,
                        )
                    }) {
                        return Some(AppUiCommand::SetPermissionProfile(
                            octos_ui_protocol::ui_protocol::PermissionProfileSetParams {
                                session_id,
                                update,
                                runtime_mode: None,
                            },
                        ));
                    }
                }
                None
            }
            UiNotification::TurnStarted(event) => {
                // Turn terminals are monotonic (mirror `ToolStarted`): a
                // replayed `turn/started` for a turn that already reached its
                // terminal — a reconnect replay, or a startup continuation the
                // relaunch reconcile already closed — must not re-latch
                // `live_reply` past the tombstone nor re-arm the Working chip;
                // no terminal will ever arrive to clear it again.
                if self
                    .state
                    .is_turn_completed(&event.session_id, &event.turn_id)
                {
                    return None;
                }
                // task-stuck-run-state-watchdog: remember the newest server-
                // started turn; its tombstone is the turn-scoped evidence the
                // phantom watchdog may act on.
                self.state
                    .last_started_turn
                    .insert(event.session_id.clone(), event.turn_id.clone());
                // The staged-drain submit (if any) has materialized into a
                // real turn; from here live_reply gates further drains. Match
                // on turn so a stale/continuation TurnStarted for a DIFFERENT
                // turn cannot drop a newer staged submit's gate.
                self.release_staged_gate_for_turn(&event.session_id, &event.turn_id);
                // Spec task-loop-liveness-indicator: an armed loop fire claims
                // THIS turn, so its activity group renders the ↻ attribution.
                if self
                    .state
                    .pending_loop_attribution
                    .remove(&event.session_id)
                {
                    self.state
                        .loop_attributed_turns
                        .insert((event.session_id.clone(), event.turn_id.clone()));
                }
                // judge.decisions.v1 (#3): a new turn retires the previous
                // round's status-row judge marker — the verdict described the
                // round that just ended and must not read as this one's.
                self.state.clear_session_judge(&event.session_id);
                // The pre-first-token window is over for this session — the
                // live_reply bound below carries the in-progress signal now.
                self.state.pre_token_turns.remove(&event.session_id);
                // A NEWER turn in this session supersedes its pending
                // interrupt-restore: restoring the old prompt while the
                // successor streams would re-block the `/` slash popup
                // (non-empty composer), which is exactly what the deferral
                // exists to prevent. Other sessions' entries are untouched.
                self.supersede_pending_interrupt_restore(&event.session_id, &event.turn_id);
                // A new turn for the active session starts a fresh live_reply
                // UNCONDITIONALLY — server-INITIATED master-continuation turns
                // (reason=child_completed / scatter_join_complete) carry no
                // client-side handle, yet their assistant stream must render.
                // If a prior turn's live_reply is still bound (its TurnCompleted
                // was missed or this turn started before it committed), commit
                // the prior answer first so it is neither lost nor merged.
                // (No-op when the bound buffer is for the SAME turn — that case
                // is the lazy-bind/replay race handled just below.)
                self.commit_pending_live_reply_for_turn_switch(&event.session_id, &event.turn_id);
                self.state
                    .record_turn_prompt_anchor_from_latest_user(&event.session_id, &event.turn_id);
                // Per-turn wall clock for the committed status report — the
                // global run-state clock resets on session switches, so the
                // report times the turn itself, not the current visit to it.
                self.state
                    .note_turn_started(&event.session_id, &event.turn_id);
                // Adopt turnless sticky notices (context-compaction rows
                // reported before this turn started, e.g. via the
                // connection-independent drain) into this turn: a turnless
                // row is hidden by the turn-flow filter while any turn is
                // active and is never archived at turn end — adopting it
                // makes it render in the flow and archive with the turn.
                for item in self.state.activity.iter_mut() {
                    if item.sticky
                        && item.turn_id.is_none()
                        && item.session_id.as_ref() == Some(&event.session_id)
                    {
                        item.turn_id = Some(event.turn_id.clone());
                    }
                }
                let targets_active = self.event_targets_active_session(&event.session_id);
                if let Some(session) = self.find_session_mut(&event.session_id) {
                    // Out-of-order lifecycle (nit 1): a MessageDelta may have
                    // already lazy-bound THIS turn before its TurnStarted was
                    // delivered/replayed. Replacing the buffer unconditionally
                    // would wipe the accumulated text, so preserve a buffer that
                    // is already bound to the same turn; only bind a fresh empty
                    // one when there is no buffer (the prior turn was committed/
                    // dropped above for the different-turn case).
                    let same_turn_already_bound = session
                        .live_reply
                        .as_ref()
                        .is_some_and(|live_reply| live_reply.turn_id == event.turn_id);
                    if !same_turn_already_bound {
                        session.live_reply = Some(LiveReply {
                            turn_id: event.turn_id,
                            text: String::new(),
                        });
                    }
                    self.state.status =
                        t!("status.turn_started_in", session = session.title.clone()).into_owned();
                    // The connected child just vouched for this turn: stamp
                    // the latch with the current connection epoch so a later
                    // relaunch reconcile can tell it from a dead child's.
                    self.state.stamp_live_reply_epoch(&event.session_id);
                    // The chip is global — only the ACTIVE session's turn
                    // drives it (the status line above stays: it names the
                    // session, so it is not ambiguous cross-session).
                    if targets_active {
                        self.state.set_run_state_in_progress();
                    }
                }
                None
            }
            UiNotification::MessageDelta(MessageDeltaEvent {
                session_id,
                turn_id,
                text,
                ..
            }) => {
                if self.claim_assistant_projection_lane(
                    &session_id,
                    &turn_id,
                    AssistantProjectionLane::V1,
                ) {
                    self.append_live_reply_delta(&session_id, &turn_id, &text);
                }
                None
            }
            UiNotification::ToolStarted(event) => {
                // Turn terminals are monotonic. An aborted tool process can
                // emit lifecycle frames after `turn/error`; by then the
                // interrupt marker and live reply have been reconciled, so the
                // generic in-progress guard cannot identify the dead turn.
                // Consult the turn-scoped terminal tombstone before creating a
                // new running row or changing any global UI state.
                if self
                    .state
                    .is_turn_completed(&event.session_id, &event.turn_id)
                {
                    return None;
                }
                self.state
                    .record_turn_prompt_anchor_from_latest_user(&event.session_id, &event.turn_id);
                // A tool call starting means the current assistant CONTENT segment
                // just ended (the next content streams after the tool result). Record
                // the live-reply length NOW as a segment boundary, with the correct
                // per-segment offset, so the live-delta renderer starts a fresh
                // markdown block for the next segment instead of gluing
                // "...skeleton." onto the next "### Step N". A terminal signal
                // would arrive too late, with the full text length.
                self.finalize_live_reply_segment(&event.session_id, &event.turn_id);
                let mut item =
                    ActivityItem::new(ActivityKind::Tool, event.tool_name.clone(), "running")
                        // Session attribution keeps a BACKGROUND session's tool
                        // rows from drifting the active transcript's scroll
                        // (push_activity / update_tool_activity gate on it).
                        .with_session(event.session_id.clone())
                        .with_turn(event.turn_id)
                        .with_tool_call(event.tool_call_id.clone());
                if let Some(arguments) = event.arguments {
                    if let Some(detail) = tool_invocation_detail(&event.tool_name, &arguments) {
                        item = item.with_detail(detail);
                    }
                    item = item.with_arguments(arguments);
                }
                self.state.push_activity(item);
                if self.event_targets_active_session(&event.session_id) {
                    self.state.set_run_state_in_progress();
                }
                self.state.status = t!(
                    "status.tool_started",
                    name = event.tool_name,
                    id = event.tool_call_id
                )
                .into_owned();
                None
            }
            UiNotification::ToolProgress(event) => {
                // Mirror ToolStarted: progress from a terminal turn cannot
                // update activity/status or resurrect the run-state.
                if self
                    .state
                    .is_turn_completed(&event.session_id, &event.turn_id)
                {
                    return None;
                }
                let status = event
                    .progress_pct
                    .map(|pct| format!("{pct:.0}%"))
                    .unwrap_or_else(|| "running".into());
                self.state.update_tool_activity(
                    (&event.session_id, Some(&event.turn_id), &event.tool_call_id),
                    status,
                    event.message.clone(),
                    None,
                    None,
                    None,
                );
                if self.event_targets_active_session(&event.session_id) {
                    self.state.set_run_state_in_progress();
                }
                self.state.status = event
                    .message
                    .unwrap_or_else(|| format!("Tool progress {}", event.tool_call_id));
                None
            }
            UiNotification::ToolCompleted(event) => {
                self.state
                    .record_turn_prompt_anchor_from_latest_user(&event.session_id, &event.turn_id);
                let status = match event.success {
                    Some(false) => "failed",
                    _ => "complete",
                };
                let output_preview = event.output_preview.clone();
                self.state.update_tool_activity(
                    (&event.session_id, Some(&event.turn_id), &event.tool_call_id),
                    status,
                    None,
                    event.output_preview,
                    event.success,
                    event.duration_ms,
                );
                if event.success == Some(false) {
                    if let Some(recovery) =
                        tool_failure_recovery_hint(&event.tool_name, output_preview.as_deref())
                    {
                        self.state.push_activity(
                            ActivityItem::new(
                                ActivityKind::Warning,
                                t!("status.activity_recovery_suggestion").into_owned(),
                                recovery.clone(),
                            )
                            .with_turn(event.turn_id)
                            .with_tool_call(event.tool_call_id),
                        );
                        self.state.status = recovery;
                    } else {
                        self.state.status =
                            t!("status.tool_failed", tool = event.tool_name.clone()).into_owned();
                    }
                } else {
                    self.state.status =
                        t!("status.tool_completed", tool = event.tool_name.clone()).into_owned();
                }
                None
            }
            UiNotification::ApprovalRequested(event) => {
                let title = event.title.clone();
                let session_id = event.session_id.clone();
                self.state
                    .record_turn_prompt_anchor_from_latest_user(&session_id, &event.turn_id);
                self.state.push_activity(
                    ActivityItem::new(
                        ActivityKind::Approval,
                        event.tool_name.clone(),
                        title.clone(),
                    )
                    .with_turn(event.turn_id.clone())
                    .with_detail(
                        event
                            .approval_kind
                            .clone()
                            .unwrap_or_else(|| "generic".into()),
                    ),
                );
                // tui#398: a BACKGROUND session's approval must not hijack the
                // foreground — no global modal, no focus steal, no run-state
                // block. Stash it (latest wins, like the hydrate replay),
                // flag the strip chip ⚠, and hint in the status line; it is
                // promoted when the session is focused.
                if !self
                    .state
                    .active_session()
                    .is_some_and(|session| session.id == session_id)
                {
                    let approval = ApprovalModalState::from_event(event);
                    let session_title = self.session_title_for_hint(&session_id);
                    self.state
                        .pending_session_approvals
                        .insert(session_id, approval);
                    self.state.status = t!(
                        "status.session_blocked_hint",
                        session = session_title,
                        reason = title
                    )
                    .into_owned();
                    return None;
                }
                let mut approval = ApprovalModalState::from_event(event);
                approval.visible = self.state.approval_auto_open;
                if approval.visible {
                    // A visible approval takes key priority over the expanded
                    // diff overlay but renders beneath it — collapse the
                    // overlay so approve/deny keys act on a visible dialog.
                    self.reveal_pending_decision();
                }
                let diff_preview_id = approval.diff_preview_id();
                let diff_preview_turn_id = approval.turn_id.clone();
                self.state.approval = Some(approval);
                // Salience (spec task-approval-ux-salience): a live decision
                // arrival rings the terminal bell once via the event loop.
                self.state.pending_decision_bell = true;
                self.state.focus = FocusPane::Composer;
                self.state.set_run_state_blocked(title.clone());
                self.state.status = t!("status.approval_requested", title = title).into_owned();
                if let Some(preview_id) = diff_preview_id {
                    if self.state.diff_preview.overlay_active() {
                        return None;
                    }
                    let request_already_in_flight = self.state.diff_preview.loading
                        && self.state.diff_preview.requested_preview_id.as_ref()
                            == Some(&preview_id);
                    self.state
                        .diff_preview
                        .open_loading_for_turn(preview_id.clone(), Some(diff_preview_turn_id));
                    self.state.status =
                        t!("status.opening_inline_diff_preview", title = title).into_owned();
                    if !request_already_in_flight {
                        return Some(AppUiCommand::GetDiffPreview(DiffPreviewGetParams {
                            session_id,
                            preview_id,
                        }));
                    }
                }
                None
            }
            UiNotification::UserQuestionRequested(event) => {
                self.apply_user_question_requested(event)
            }
            UiNotification::TaskUpdated(event) => {
                self.apply_task_update(event);
                None
            }
            UiNotification::TaskOutputDelta(event) => {
                self.apply_task_output(event);
                None
            }
            UiNotification::Warning(event) => {
                self.state.push_activity(
                    ActivityItem::new(
                        ActivityKind::Warning,
                        event.code.clone(),
                        event.message.clone(),
                    )
                    .with_detail("protocol warning")
                    .with_session(event.session_id.clone()),
                );
                self.state.status = t!(
                    "status.warning_code_message",
                    code = event.code,
                    message = event.message
                )
                .into_owned();
                None
            }
            UiNotification::ReasoningDelta(event) => {
                // Accumulate streamed reasoning fragments for this turn. The
                // committed message picks them up in commit_live_reply as
                // reasoning_content, rendered as a "· reasoning" block above the
                // answer. Keyed per-turn exactly like MessageDelta's live_reply.
                self.state
                    .live_reasoning
                    .entry((event.session_id, event.turn_id))
                    .or_default()
                    .push_str(&event.text);
                None
            }
            UiNotification::TurnCompleted(event) => self.commit_live_reply(event),
            UiNotification::TurnError(event) => self.fail_live_reply(event),
            UiNotification::ApprovalAutoResolved(event) => self.apply_approval_auto_resolved(event),
            UiNotification::ApprovalDecided(event) => self.apply_approval_decided(event),
            UiNotification::ApprovalCancelled(event) => self.apply_approval_cancelled(event),
            // octos #1492: a durable `user_question/cancelled` frame. The
            // picker is already cleared when the turn that asked the question
            // ends or fails, so until it consumes this event directly, ignore
            // it gracefully rather than wedge on the unknown variant.
            UiNotification::UserQuestionCancelled(_) => None,
            UiNotification::ProgressUpdated(event) => self.apply_progress(event),
            UiNotification::ReplayLossy(event) => self.apply_replay_lossy(event),
            UiNotification::TurnSpawnComplete(event) => self.apply_turn_spawn_complete(event),
            UiNotification::FileAttached(event) => self.apply_file_attached(event),
            // Added by octos-core v2.0.3-rc.1; no client surface yet, so
            // drop it rather than guess at a rendering. (PeerClosed, added in
            // the same core rev, IS handled above by the peer console.)
            UiNotification::SkillActionJobUpdated(_) => None,
            UiNotification::EnvelopeV2(event) => {
                self.apply_envelope_v2(event, AssistantProjectionLane::V2)
            }
            UiNotification::SessionEventBridged(event) => self.apply_session_event_bridged(event),
            UiNotification::RouterStatus(event) => {
                self.state.status = t!(
                    "status.router_status",
                    mode = event.mode,
                    provider = event.provider_name,
                    session = event.session_id.0
                )
                .into_owned();
                None
            }
            UiNotification::RouterFailover(event) => {
                self.state.push_activity(
                    ActivityItem::new(ActivityKind::Warning, "Router failover", event.reason)
                        .with_detail(format!(
                            "{} -> {} in {}ms",
                            event.from_provider, event.to_provider, event.elapsed_ms
                        ))
                        .with_session(event.session_id.clone()),
                );
                self.state.status =
                    t!("status.router_failover", provider = event.to_provider).into_owned();
                None
            }
            UiNotification::QueueState(event) => {
                self.state.status = if event.pending_count == 0 {
                    t!("status.queue_empty").into_owned()
                } else {
                    t!("status.queue_pending", count = event.pending_count).into_owned()
                };
                None
            }
            UiNotification::AgentUpdated(event) => {
                let title = event
                    .agent
                    .title
                    .clone()
                    .unwrap_or_else(|| event.agent.nickname.clone());
                let detail = event
                    .agent
                    .summary
                    .clone()
                    .or_else(|| event.agent.last_task.clone())
                    .unwrap_or_else(|| event.agent.role.clone());
                let status_label = event.agent.status.clone();
                self.state
                    .upsert_session_agent(&event.session_id, event.agent.clone());
                // Stuck-chip safety net: a spawn_only background task that
                // outlives its spawning turn goes terminal only AFTER the
                // per-turn task-progress channel was torn down, so the
                // terminal `task/updated` never arrives and `session.tasks`
                // stays "running" — pinning the chip on "Orchestrating…". The
                // DURABLE terminal `agent/updated` (delivered via the ledger)
                // carries `task_id` + a terminal status, so reconcile the
                // matching task's state from the agent record. Only terminal
                // statuses flip the task — a "running" record must never
                // resurrect a task the client already saw go terminal.
                self.reconcile_task_from_agent_record(&event.session_id, &event.agent);
                // Stamp the OWNING session: `agent/updated` arrives for
                // background sessions too, and an unstamped chip renders in
                // whichever session is focused.
                self.state.push_activity(
                    ActivityItem::new(ActivityKind::Progress, title, status_label)
                        .with_detail(detail)
                        .with_session(event.session_id.clone()),
                );
                // Don't churn the status bar with "Agent status refreshed: …" on
                // every agent-status event — during a multi-agent turn that floods
                // the bottom line. The activity item above already surfaces it; the
                // status bar is reserved for low-frequency, meaningful state.
                //
                // #334 (Phase 2 live fix): the detail view fetches output once on
                // open, but a just-completed background child's full output lands
                // on the server AFTER the peek opened (the mirror runs on the
                // terminal transition). Without a re-fetch the detail view stays
                // on the "no output" placeholder. When an `agent/updated` arrives
                // for the agent CURRENTLY shown in the peek, re-issue
                // `agent/output/read` so its final output appears. Scoped to the
                // viewed agent, so this never churns during a multi-agent turn.
                if matches!(
                    &self.state.chat_view,
                    crate::model::ChatViewTarget::Agent(viewed) if viewed == &event.agent.agent_id
                ) {
                    return self.agent_view_output_fetch_command();
                }
                None
            }
            UiNotification::AgentOutputDelta(event) => {
                let bytes = event.text.len();
                self.state.append_agent_output(
                    &event.session_id,
                    &event.agent_id,
                    event.cursor,
                    &event.text,
                );
                self.state.push_activity(
                    ActivityItem::new(
                        ActivityKind::Progress,
                        t!("status.activity_agent_output").into_owned(),
                        format!("Agent output refreshed: {} ({bytes} bytes)", event.agent_id),
                    )
                    .with_detail(compact_preview(&event.text))
                    .with_session(event.session_id.clone()),
                );
                None
            }
            UiNotification::AgentArtifactUpdated(event) => {
                let count = event.artifacts.len();
                self.state.set_agent_artifacts(
                    &event.session_id,
                    &event.agent_id,
                    event.artifacts.clone(),
                );
                self.state.push_activity(
                    ActivityItem::new(
                        ActivityKind::Tool,
                        t!("status.activity_agent_artifacts").into_owned(),
                        format!("{count} artifact(s) refreshed for {}", event.agent_id),
                    )
                    .with_session(event.session_id.clone()),
                );
                None
            }
            UiNotification::PlanUpdated(event) => {
                let count = event.plan.items.len();
                let done = event
                    .plan
                    .items
                    .iter()
                    .filter(|item| {
                        item.status == octos_ui_protocol::ui_protocol::PlanItemStatus::Completed
                    })
                    .count();
                self.state.set_session_plan(
                    &event.session_id,
                    Some(event.plan.clone()),
                    event.turn_id.clone(),
                );
                self.state.status =
                    t!("status.plan_updated", done = done, count = count).into_owned();
                None
            }
            UiNotification::SessionGoalUpdated(event) => {
                // #1959 — drop a stale/out-of-order goal update so it can't
                // resurrect a chip a newer clear/update already superseded.
                if !self
                    .state
                    .goal_event_generation_admits(&event.session_id, event.generation)
                {
                    return None;
                }
                let objective = event.goal.objective.clone();
                let status_label = event.goal.status.clone();
                // Toast every STATUS TRANSITION distinctly — the chip
                // repaints silently, so without this the user never learns
                // the goal was frozen/blocked until they look (#329).
                let previous_status = self
                    .state
                    .session_autonomy_for(&event.session_id)
                    .and_then(|entry| entry.goal.as_ref())
                    .map(|goal| goal.status.clone());
                self.state.set_session_goal(
                    &event.session_id,
                    Some(event.goal.clone()),
                    Some(event.transition_actor.clone()),
                );
                self.state.push_or_replace_goal_activity(
                    ActivityItem::new(
                        ActivityKind::Progress,
                        t!("status.activity_session_goal").into_owned(),
                        status_label.clone(),
                    )
                    // Hidden stable identity so transitions replace ONE row
                    // regardless of locale/label (see push_or_replace_goal_activity).
                    .with_tool_call(format!(
                        "session_goal:{}:{}",
                        event.session_id.0, event.goal.goal_id
                    ))
                    .with_session(event.session_id.clone()),
                );
                let transitioned = previous_status.as_deref() != Some(status_label.as_str());
                self.state.status = if transitioned {
                    match status_label.as_str() {
                        "blocked" => t!("status.goal_now_blocked").into_owned(),
                        "budget_limited" => {
                            t!("status.goal_now_budget_limited", objective = objective).into_owned()
                        }
                        "paused" => t!("status.goal_now_paused").into_owned(),
                        "complete" => t!("status.goal_now_complete").into_owned(),
                        "active" => t!("status.goal_now_active").into_owned(),
                        other => t!("status.goal_now_status", status = other).into_owned(),
                    }
                } else {
                    format!("Goal updated: {objective}")
                };
                None
            }
            UiNotification::SessionGoalCleared(event) => {
                // #1959 — order the clear against updates by generation too, so
                // a stale update arriving after this clear is dropped (its
                // generation is lower). A clear carries a generation strictly
                // above any update it supersedes.
                if !self
                    .state
                    .goal_event_generation_admits(&event.session_id, event.generation)
                {
                    return None;
                }
                let actor = event.transition_actor.clone();
                if event.cleared {
                    self.state
                        .set_session_goal(&event.session_id, None, Some(actor));
                }
                self.state.status = if event.cleared {
                    t!("status.goal_cleared").into_owned()
                } else {
                    t!("status.goal_clear_requested").into_owned()
                };
                None
            }
            UiNotification::LoopUpdated(event) => {
                let status = event
                    .status
                    .clone()
                    .unwrap_or_else(|| event.loop_state.status.clone());
                let loop_id = event.loop_state.loop_id.clone();
                if event.deleted == Some(true) || event.loop_state.status == "deleted" {
                    self.state.remove_session_loop(&event.session_id, &loop_id);
                } else {
                    self.state
                        .upsert_session_loop(&event.session_id, event.loop_state.clone());
                }
                self.state.push_activity(
                    ActivityItem::new(ActivityKind::Progress, loop_id, status)
                        .with_session(event.session_id.clone()),
                );
                None
            }
            UiNotification::LoopFired(event) => {
                let status = event.status.clone().unwrap_or_else(|| {
                    event
                        .fire
                        .as_ref()
                        .map(|fire| if fire.queued { "queued" } else { "fired" })
                        .unwrap_or("fired")
                        .into()
                });
                if let Some(loop_state) = event.loop_state.clone() {
                    self.state
                        .upsert_session_loop(&event.session_id, loop_state);
                }
                // Spec task-loop-liveness-indicator: count the fire (the
                // server keeps no such counter) and arm attribution so the
                // turn this fire starts is marked as loop-driven.
                *self
                    .state
                    .loop_fire_counts
                    .entry((event.session_id.clone(), event.loop_id.clone()))
                    .or_insert(0) += 1;
                self.state
                    .pending_loop_attribution
                    .insert(event.session_id.clone());
                self.state.push_activity(
                    ActivityItem::new(ActivityKind::Progress, event.loop_id, status)
                        .with_session(event.session_id.clone()),
                );
                None
            }
            UiNotification::ContextCompactionStarted(event) => {
                // UPCR-2026-026: in-progress compaction state. The serve
                // pass is synchronous today, so completed arrives in the
                // SAME drain batch and draws only follow the batch — the
                // completed handler therefore settles the block in place
                // (rather than removing it) and the renderer dwells on the
                // settled state for a short window; the durable notice
                // still records the outcome permanently.
                let turn_id = self
                    .find_session_mut(&event.session_id)
                    .and_then(|session| {
                        session.live_reply.as_ref().map(|live| live.turn_id.clone())
                    });
                self.state.live_compaction.insert(
                    event.session_id.clone(),
                    crate::model::LiveCompaction {
                        started_at: std::time::Instant::now(),
                        completed_at: None,
                        token_estimate_after: None,
                        token_estimate_before: event.context_state.token_estimate as u64,
                        threshold_tokens: event.threshold_tokens as u64,
                        trigger: event.trigger.clone(),
                        turn_id,
                    },
                );
                self.state.status = t!("status.compacting_context").into_owned();
                None
            }
            UiNotification::ContextCompactionCompleted(event) => {
                let session_id = event.session_id.clone();
                // Settle the live block IN PLACE instead of removing it:
                // started+completed land in one drain batch (synchronous
                // server pass) and draws only follow the batch, so removal
                // here meant the "Compacting…" block painted ZERO frames.
                // The renderer dwells on the settled state for a short
                // window; turn-terminal sweeps and the next Started insert
                // still bound the entry's lifetime. ERRORED completions keep
                // main's behavior — drop the block outright: the settled
                // dwell renders a success reduction (`✶ … X → Y tokens`) and
                // must stay gated on `error.is_none()` like the durable
                // notice below (codex P2 on the main-reconcile merge).
                let live_compaction = if event.compaction.error.is_none() {
                    let live_compaction = self.state.live_compaction.get(&session_id).cloned();
                    if let Some(live) = self.state.live_compaction.get_mut(&session_id) {
                        live.completed_at = Some(std::time::Instant::now());
                        live.token_estimate_after =
                            event.compaction.token_estimate_after.map(|v| v as u64);
                    }
                    live_compaction
                } else {
                    self.state.live_compaction.remove(&session_id)
                };
                let state = crate::model::ContextLifecycleState {
                    session_id: event.context_state.session_id.clone(),
                    thread_id: event.context_state.thread_id.clone(),
                    generation: event.context_state.generation,
                    transcript_hash: event.context_state.transcript_hash.clone(),
                    item_count: event.context_state.item_count,
                    token_estimate: event.context_state.token_estimate,
                    recovery_state: event.context_state.recovery_state.clone(),
                    last_checkpoint_id: event.context_state.last_checkpoint_id.clone(),
                    last_compaction_id: event.context_state.last_compaction_id.clone(),
                };
                let compaction = crate::model::ContextCompactionSummary {
                    compaction_id: event.compaction.compaction_id.clone(),
                    status: event.compaction.status.clone(),
                    trigger: event.compaction.trigger.clone(),
                    input_generation: event.compaction.input_generation,
                    output_generation: event.compaction.output_generation,
                    retained_count: event.compaction.retained_count,
                    dropped_count: event.compaction.dropped_count,
                    token_estimate_before: event.compaction.token_estimate_before,
                    token_estimate_after: event.compaction.token_estimate_after,
                    error: event.compaction.error.clone(),
                };
                let compaction_id = event.compaction.compaction_id.clone();
                let compaction_status = event.compaction.status.clone();
                self.state
                    .context_lifecycle_mut(&session_id)
                    .apply_compaction(state, compaction);
                self.state.status =
                    format!("Context compaction {compaction_id}: {compaction_status}");
                // Codex-style surface: also leave a PERSISTENT activity row so
                // the user actually sees that context was compacted. The
                // `status` line above is a shared single-line string that the
                // per-turn `context/normalization_reported` (and the next user
                // action) immediately overwrites, so on its own it is
                // effectively invisible. A successful compaction is an
                // infrequent, notable event worth a durable notice.
                if event.compaction.error.is_none() {
                    let before = event.compaction.token_estimate_before;
                    let after = event.compaction.token_estimate_after.unwrap_or(before);
                    // codex P2: stamp the notice with the session's in-flight
                    // turn. Compaction is reported DURING the turn that
                    // triggered it (after `TurnStarted` set `live_reply`), and
                    // the renderer suppresses turnless activities while a turn
                    // is active + `capture_completed_turn_activity` only
                    // archives turn-scoped items. A turnless notice would be
                    // hidden exactly when it fires and never persisted; attach
                    // it to the live turn so it shows and is archived with the
                    // turn. (Falls back to turnless only if no turn is live —
                    // e.g. the connection-independent drain.)
                    let turn_id = self.find_session_mut(&session_id).and_then(|session| {
                        session.live_reply.as_ref().map(|live| live.turn_id.clone())
                    });
                    // Sticky: survives the activity cap's oldest-first
                    // eviction (a busy turn's tool flood otherwise dropped
                    // the notice before it could be archived) and, when
                    // turnless, is adopted by the session's next TurnStarted.
                    let mut notice = ActivityItem::new(
                        ActivityKind::Progress,
                        t!("status.activity_context_compacted").into_owned(),
                        format!(
                            "{} → {} tokens",
                            humanize_token_count(before),
                            humanize_token_count(after)
                        ),
                    )
                    .with_sticky();
                    // Mockup-style honest fullness bar: after-size over the
                    // session's REAL context window when known; else the
                    // started event's threshold (labeled as such); else no
                    // bar — dividing by the before-size lies whenever a
                    // tiny-threshold compaction grows the estimate.
                    // Activity detail renders as ONE line.
                    let window = self
                        .state
                        .session_context_window
                        .get(&session_id)
                        .copied()
                        .filter(|w| *w > 0);
                    let threshold = live_compaction
                        .as_ref()
                        .map(|live| live.threshold_tokens)
                        .filter(|t| *t > 0);
                    let bar = match (window, threshold) {
                        (Some(window), _) => {
                            let frac = (after as f64 / window as f64).clamp(0.0, 1.0);
                            let pct = if frac > 0.0 && frac < 0.01 {
                                "<1%".to_string()
                            } else {
                                format!("{}%", (frac * 100.0).round() as u64)
                            };
                            format!(
                                "{} {} of context — ",
                                crate::app::progress_bar(frac, 24),
                                pct
                            )
                        }
                        (None, Some(threshold)) => {
                            let frac = (after as f64 / threshold as f64).clamp(0.0, 1.0);
                            format!(
                                "{} {}% of compact threshold — ",
                                crate::app::progress_bar(frac, 24),
                                (frac * 100.0).round() as u64
                            )
                        }
                        (None, None) => String::new(),
                    };
                    notice.detail = Some(format!(
                        "{}kept {} message(s), dropped {} (trigger: {})",
                        bar,
                        event.compaction.retained_count,
                        event.compaction.dropped_count,
                        event.compaction.trigger,
                    ));
                    notice.success = Some(true);
                    if let Some(turn_id) = turn_id {
                        notice = notice.with_turn(turn_id);
                    } else {
                        // No live turn (e.g. connection-independent drain, or
                        // an emitter that reports before TurnStarted): stamp
                        // the session so the next TurnStarted for THIS
                        // session can adopt the notice into its turn — a
                        // turnless row is hidden by the turn-flow filter for
                        // the whole turn and never archived.
                        notice = notice.with_session(session_id.clone());
                    }
                    self.state.push_activity(notice);
                }
                None
            }
            UiNotification::ContextNormalizationReported(event) => {
                let session_id = event.session_id.clone();
                let state = crate::model::ContextLifecycleState {
                    session_id: event.context_state.session_id.clone(),
                    thread_id: event.context_state.thread_id.clone(),
                    generation: event.context_state.generation,
                    transcript_hash: event.context_state.transcript_hash.clone(),
                    item_count: event.context_state.item_count,
                    token_estimate: event.context_state.token_estimate,
                    recovery_state: event.context_state.recovery_state.clone(),
                    last_checkpoint_id: event.context_state.last_checkpoint_id.clone(),
                    last_compaction_id: event.context_state.last_compaction_id.clone(),
                };
                let normalization = crate::model::ContextNormalizationSummary {
                    generation: event.normalization.generation,
                    model_capability_id: event.normalization.model_capability_id.clone(),
                    prompt_message_count: event.normalization.prompt_message_count,
                    token_estimate: event.normalization.token_estimate,
                    repaired_count: event.normalization.repaired_count,
                    dropped_count: event.normalization.dropped_count,
                    synthetic_count: event.normalization.synthetic_count,
                    truncated_count: event.normalization.truncated_count,
                };
                self.state
                    .context_lifecycle_mut(&session_id)
                    .apply_normalization(state, normalization);
                // Gap 2 fix #4: do NOT write the shared status line here.
                // Normalization is a background lifecycle signal that fires
                // every turn; clobbering `status` overwrote meaningful state
                // (e.g. "compacting…"). The report still lands in the
                // per-session lifecycle ledger above for the inspector.
                None
            }
            UiNotification::SessionOrchestration(event) => {
                // Whole-job status for the composer top-border indicator. Keep
                // it only while active; drop on the terminal active:false so the
                // indicator hides when the job (turn + sub-agents +
                // continuations) is fully done.
                if event.active {
                    self.state
                        .orchestration
                        .insert(event.session_id.clone(), event);
                } else {
                    // Blocking bug 2 (belt-and-suspenders): the whole job is
                    // done — drop the indicator AND any stale retry so it cannot
                    // linger across the terminal orchestration boundary.
                    // (task-stuck-run-state-watchdog: NOT recorded as terminal
                    // evidence — this frame carries no turn identity and may be
                    // a late frame from an older turn.)
                    self.state.orchestration.remove(&event.session_id);
                    self.state.session_retry.remove(&event.session_id);
                }
                None
            }
            // UPCR-2026-025 voice-exit intent: a voice-turn "goodbye/mute"
            // signal. This terminal client renders no voice UI, so there is
            // nothing to do — ignore it. (Pre-existing drift: the path-overridden
            // octos-core is ahead of this crate and added `VoiceExit`; handling
            // it here keeps the match exhaustive so the workspace compiles.)
            UiNotification::VoiceExit(_) => None,
            // The TUI does not negotiate context.state.v1. Accept unsolicited
            // progress snapshots without treating them as compaction events.
            UiNotification::ContextStateReported(_) => None,
            // task-consume-turn-steer-dropped: the server hands back `turn/steer`
            // inputs it accepted but never drained. Only a matching retained
            // steer earns a re-stage — whoever consumes it first (this arm or
            // the terminal fallback) owns the re-queue; the other is a no-op.
            UiNotification::TurnSteerDropped(event) => self.apply_turn_steer_dropped(event),
            // New in the octos-core rev pinned by task-consume-turn-steer-dropped
            // (monitor runtime + background activity feed). This client renders
            // no UI for them yet — ignore explicitly so the match stays
            // exhaustive without changing any state.
            UiNotification::MonitorUpdated(event) => {
                let rec = event.monitor_state;
                if event.deleted.unwrap_or(false) {
                    self.state
                        .monitors
                        .retain(|m| m.monitor_id != rec.monitor_id);
                } else if let Some(existing) = self
                    .state
                    .monitors
                    .iter_mut()
                    .find(|m| m.monitor_id == rec.monitor_id)
                {
                    *existing = rec;
                } else {
                    self.state.monitors.push(rec);
                }
                None
            }
            UiNotification::MonitorFired(event) => {
                let name = event.name.as_deref().unwrap_or(&event.monitor_id);
                let lines = event.line_count.unwrap_or(1);
                let msg = format!("Monitor `{name}` fired ({lines} line(s))");
                self.state.push_activity(
                    ActivityItem::new(ActivityKind::Progress, "monitor/fired", msg)
                        .with_session(event.session_id),
                );
                None
            }
            UiNotification::MonitorExpired(event) => {
                self.state
                    .monitors
                    .retain(|m| m.monitor_id != event.monitor_id);
                None
            }
            UiNotification::BackgroundActivity(_) => None,
        }
    }

    /// task-consume-turn-steer-dropped: consume a server `turn/steer_dropped`.
    /// For each returned text, in order, reap ONE retained steer of that
    /// `(session, turn, text)` (count-exact, FIFO — never a set), withdraw its
    /// optimistic transcript row and re-stage it at the front of ITS session's
    /// queue. Texts with no retained match are ignored: the server never
    /// injects text into the local queue without a local record. Idempotent
    /// under replay (nothing left to reap). No submit happens here — the turn
    /// terminal's drain (or the idle backstop) sends the re-staged prompt.
    fn apply_turn_steer_dropped(
        &mut self,
        event: octos_ui_protocol::ui_protocol::TurnSteerDroppedEvent,
    ) -> Option<AppUiCommand> {
        let session_id = event.session_id.clone();
        let mut restaged: Vec<String> = Vec::new();
        let mut unmatched = 0usize;
        for text in event.inputs {
            let position = self.state.retained_steers.iter().position(|steer| {
                steer.session_id == session_id
                    && steer.turn_id == event.turn_id
                    && steer.prompt == text
            });
            match position {
                Some(index) => {
                    let steer = self.state.retained_steers.remove(index);
                    self.state.withdraw_steered_user_prompt(
                        &session_id,
                        &event.turn_id,
                        &steer.prompt,
                    );
                    restaged.push(steer.prompt);
                }
                None => unmatched += 1,
            }
        }
        if !restaged.is_empty() {
            let count = restaged.len();
            // Back-to-front so the FIRST returned text ends up at the very
            // front of the queue (they were typed before anything staged after).
            for prompt in restaged.into_iter().rev() {
                self.state.restage_staged_prompt_front(&session_id, prompt);
            }
            self.state.status = t!(
                "status.steer_returned_by_server",
                count = count,
                reason = event.reason
            )
            .into_owned();
        } else if unmatched > 0 {
            self.state.status =
                t!("status.steer_returned_unmatched", count = unmatched).into_owned();
        }
        None
    }

    /// Shared live-delta path for legacy `message/delta` and canonical v2
    /// `assistant_delta`. Both protocol families must bind, stream, scroll,
    /// and set the working state identically; only v2's segment identity is
    /// tracked by its caller.
    fn append_live_reply_delta(
        &mut self,
        session_id: &SessionKey,
        turn_id: &TurnId,
        text: &str,
    ) -> Option<usize> {
        // A late delta for an already-terminal turn (e.g. background
        // spawn_only tokens re-streamed under the dead foreground turn id)
        // must not re-bind `live_reply` and wedge the composer.
        if self.state.is_turn_completed(session_id, turn_id) {
            return None;
        }
        // The user locally interrupted this turn (Esc/Ctrl+C): freeze the reply
        // at what already streamed. Dropping trailing deltas keeps the turn from
        // visibly "resuming" after Esc while the server winds down; the terminal
        // reconciles and clears `interrupted_turns`.
        if self.state.turn_locally_interrupted(session_id, turn_id) {
            // Remember that content was actually withheld, so a turn that then
            // completes NORMALLY can say its committed answer is incomplete.
            if !text.is_empty() {
                self.state
                    .mark_interrupt_dropped_output(session_id, turn_id);
            }
            return None;
        }
        let targets_active = self.event_targets_active_session(session_id);
        let follow_tail = self.state.transcript_scroll == 0;
        // Lazy-bind a delta-first continuation, first committing any prior
        // turn so its answer is never merged into the successor.
        let needs_bind = self
            .find_session(session_id)
            .and_then(|session| session.live_reply.as_ref())
            .map(|live_reply| &live_reply.turn_id != turn_id)
            .unwrap_or(true);
        if needs_bind {
            self.commit_pending_live_reply_for_turn_switch(session_id, turn_id);
            self.state
                .record_turn_prompt_anchor_from_latest_user(session_id, turn_id);
            self.supersede_pending_interrupt_restore(session_id, turn_id);
        }

        let mut end_offset = None;
        if let Some(session) = self.find_session_mut(session_id) {
            let live_reply = session.live_reply.get_or_insert_with(|| LiveReply {
                turn_id: turn_id.clone(),
                text: String::new(),
            });
            if &live_reply.turn_id == turn_id {
                // Server text can quote raw tool output (dev servers, vite,
                // npm) — strip escape/control sequences before the styled
                // transcript renderer sees it.
                live_reply
                    .text
                    .push_str(&crate::sanitize::strip_terminal_controls(text));
                end_offset = Some(live_reply.text.len());
            }
        }

        if needs_bind && end_offset.is_some() {
            // The delta latched this turn on the CURRENT connection: stamp the
            // connection epoch so the relaunch reconcile spares it.
            self.state.stamp_live_reply_epoch(session_id);
        }
        if needs_bind && end_offset.is_some() && targets_active {
            // A delta-first continuation is genuinely streaming even when its
            // `TurnStarted` was not delivered on this connection.
            self.state.set_run_state_in_progress();
        }
        if end_offset.is_some() && targets_active {
            if follow_tail {
                self.state.scroll_transcript_to_latest();
            } else {
                self.state.preserve_transcript_position_after_append(
                    text.lines().count().saturating_sub(1),
                );
            }
        }
        end_offset
    }

    /// The boundary operation for canonical v2 assistant and tool segments.
    fn finalize_live_reply_segment(&mut self, session_id: &SessionKey, turn_id: &TurnId) -> bool {
        self.discard_whitespace_only_native_segment(session_id, turn_id);
        self.state
            .record_live_reply_segment_boundary(session_id, turn_id)
    }

    /// A closed native iteration with no visible text has no canonical chat
    /// row. Remove only that exact segment's suffix, not whitespace belonging
    /// to a meaningful answer. In-flight indentation is retained until the
    /// segment closes; the native renderer withholds unfinalized bytes, so
    /// this cannot rewrite already-flushed visible output.
    fn discard_whitespace_only_native_segment(
        &mut self,
        session_id: &SessionKey,
        turn_id: &TurnId,
    ) {
        let key = (session_id.clone(), turn_id.clone());
        // Compatibility v1 can reuse one id across tool phases. Only native
        // v2 gives the semantic identity needed to close this empty iteration.
        if self.state.assistant_projection_lanes.get(&key) != Some(&AssistantProjectionLane::V2) {
            return;
        }
        let Some(segment) = self
            .state
            .v2_live_assistant_segments
            .get(&key)
            .and_then(|segments| segments.last())
            .cloned()
        else {
            return;
        };
        let Some(live) = self
            .find_session_mut(session_id)
            .and_then(|session| session.live_reply.as_mut())
            .filter(|live| &live.turn_id == turn_id)
        else {
            return;
        };
        if !live
            .text
            .get(segment.start_offset..)
            .is_some_and(|text| text.trim().is_empty())
        {
            return;
        }
        live.text.truncate(segment.start_offset);
        // Retain its pending zero-byte identity. A later canonical row may
        // recover text missing from the stream; the tool boundary is NOT an
        // acknowledgement of canonical persistence. Until then this pending
        // segment still holds later native output behind the commit barrier.
        if let Some(boundaries) = self.state.live_reply_segment_boundaries.get_mut(&key) {
            boundaries.retain(|offset| *offset <= segment.start_offset);
        }
    }

    /// Resolve v2's string wire identity into the typed turn id used by the
    /// established TUI lifecycle. Native v2 producers may use UUIDs, while the
    /// Stage-1 compatibility projection can use a non-UUID stream id; retaining
    /// this map lets either shape drive the same `LiveReply`/terminal reducer.
    ///
    /// Stage 1 projects legacy envelope content with its old thread-shaped id,
    /// but projects the richer terminal/file events with the canonical turn
    /// UUID. `may_alias_active_turn` joins that terminal/file UUID to the sole
    /// current v2 live reply, then caches the alias so terminal replay stays
    /// idempotent. Normal content events never make that inference: a new
    /// content id must still open a new reply segment/turn.
    fn resolve_v2_turn_id(
        &mut self,
        session_id: &SessionKey,
        wire_turn_id: &str,
        may_alias_active_turn: bool,
    ) -> TurnId {
        let key = (session_id.clone(), wire_turn_id.to_owned());
        if let Some(turn_id) = self.state.v2_turn_ids.get(&key) {
            return turn_id.clone();
        }

        let matching_live_turn = self
            .find_session(session_id)
            .and_then(|session| session.live_reply.as_ref())
            .filter(|live_reply| live_reply.turn_id.0.to_string() == wire_turn_id)
            .map(|live_reply| live_reply.turn_id.clone());
        let parsed_turn_id = serde_json::from_value(Value::String(wire_turn_id.to_owned())).ok();
        let active_v2_turn = may_alias_active_turn
            .then(|| {
                self.find_session(session_id)
                    .and_then(|session| session.live_reply.as_ref())
                    .map(|live_reply| live_reply.turn_id.clone())
                    // Bind a divergent-id terminal (Stage-1 projects terminals
                    // under the canonical turn UUID while content keeps a
                    // thread-shaped id) to the session's sole live turn. This was
                    // gated on a v2 assistant segment existing, which excluded
                    // legacy- / reasoning-only- / hydrated live turns (they never
                    // call `apply_v2_assistant_*`): their `TurnTerminal` fell
                    // through to a mismatched parsed id, hit `commit_live_reply`'s
                    // stale arm, and left `live_reply` set forever — a done peer
                    // stuck at "· 1 live" in the Peer Dock. The live turn is by
                    // definition not yet completed, so this is same-turn
                    // resolution; `is_turn_completed` keeps a genuinely later
                    // terminal from re-binding a finished turn, and the
                    // `v2_turn_ids` cache + `matching_live_turn` above already
                    // claim any terminal whose id was seen on the content lane.
                    .filter(|turn_id| !self.state.is_turn_completed(session_id, turn_id))
            })
            .flatten();
        let turn_id = matching_live_turn
            .or(active_v2_turn)
            .or(parsed_turn_id)
            .unwrap_or_default();
        self.state.v2_turn_ids.insert(key, turn_id.clone());
        turn_id
    }

    fn apply_v2_assistant_delta(
        &mut self,
        session_id: &SessionKey,
        turn_id: &TurnId,
        assistant_segment_id: String,
        text: String,
    ) {
        let key = (session_id.clone(), turn_id.clone());
        let known_segment = self
            .state
            .v2_live_assistant_segments
            .get(&key)
            .and_then(|segments| {
                segments
                    .iter()
                    .find(|segment| segment.id == assistant_segment_id)
                    .cloned()
            });
        if known_segment
            .as_ref()
            .is_some_and(|segment| segment.finalized)
        {
            // Replayed deltas for an already-persisted segment must never
            // re-open it or append duplicate content after a later segment.
            return;
        }
        if known_segment.as_ref().is_some_and(|_| {
            self.state
                .v2_live_assistant_segments
                .get(&key)
                .and_then(|segments| segments.last())
                .is_none_or(|segment| segment.id != assistant_segment_id)
        }) {
            // Out-of-order content for an older in-flight segment cannot be
            // safely spliced into a later one. The canonical sequence order
            // makes this defensive no-op preferable to overwriting content.
            return;
        }

        if known_segment.is_none()
            && self
                .find_session(session_id)
                .and_then(|session| session.live_reply.as_ref())
                .is_some_and(|live_reply| {
                    &live_reply.turn_id == turn_id && !live_reply.text.is_empty()
                })
        {
            // A new canonical id starts a new segment even if a producer
            // omitted a prior persisted event. The normal persisted path uses
            // the exact same helper below, and duplicate boundaries are
            // suppressed by AppState.
            self.finalize_live_reply_segment(session_id, turn_id);
        }

        let sanitized = crate::sanitize::strip_terminal_controls(&text).into_owned();
        let end_offset = self.append_live_reply_delta(session_id, turn_id, &sanitized);
        if known_segment.is_none()
            && let Some(end_offset) = end_offset
        {
            let start_offset = end_offset.saturating_sub(sanitized.len());
            self.state
                .v2_live_assistant_segments
                .entry(key)
                .or_default()
                .push(V2AssistantSegment {
                    id: assistant_segment_id,
                    start_offset,
                    finalized: false,
                });
        }
    }

    fn apply_v2_assistant_persisted(
        &mut self,
        session_id: &SessionKey,
        turn_id: &TurnId,
        assistant_segment_id: String,
        text: String,
    ) {
        // A user-interrupted turn is frozen at what already streamed (optimistic
        // idle). Do NOT reconcile it against a late canonical/persisted frame:
        // the clear + re-seed below would WIPE it (the re-seed is dropped by the
        // freeze in `append_live_reply_delta`) and the v2 segment-replace would
        // un-freeze it. Keep exactly what the user saw at Esc; the terminal
        // commits that. (review P2)
        if self.state.turn_locally_interrupted(session_id, turn_id) {
            // The canonical text is the server's full answer for this turn. We
            // deliberately keep showing the frozen partial instead — but record
            // that the fuller text was withheld, so a natural completion can be
            // committed with an "incomplete" marker rather than a clean ✓.
            let frozen = self
                .find_session(session_id)
                .and_then(|session| session.live_reply.as_ref())
                .filter(|live| &live.turn_id == turn_id)
                .map(|live| live.text.clone())
                .unwrap_or_default();
            if crate::sanitize::strip_terminal_controls(&text).trim() != frozen.trim() {
                self.state
                    .mark_interrupt_dropped_output(session_id, turn_id);
            }
            return;
        }
        let key = (session_id.clone(), turn_id.clone());
        let known_segment = self
            .state
            .v2_live_assistant_segments
            .get(&key)
            .and_then(|segments| {
                segments
                    .iter()
                    .find(|segment| segment.id == assistant_segment_id)
                    .cloned()
            });
        // Containment guard (#471): a canonical row replayed AFTER the whole
        // turn already streamed over the legacy lane, whose text the live
        // buffer already contains verbatim. Keep the buffer and record the
        // segment as satisfied — do NOT clear + re-seed.
        //
        // The rebuild is not harmless even when the content is identical: a
        // tool-using turn persists multiple segments (preamble, final answer)
        // and re-seeding joins them WITHOUT the glue the legacy stream carried
        // ("…first:\n\nHere…" became "…first:Here…"). That is a NON-PREFIX
        // rewrite of a buffer whose stable prefix the inline viewport may have
        // already flushed into immutable native scrollback. The flush
        // watermark then (correctly) freezes, commit-time coverage (correctly)
        // fails to match the committed message against the flushed text, and
        // the committed block re-renders everything the user already read —
        // the answer on screen twice. The store cannot see the watermark
        // (viewport-owned), but containment makes that unnecessary: keeping
        // the buffer byte-identical is prefix-safe by construction, and the
        // canonical content is verbatim on screen already. The next hydrate
        // still replaces committed history with the server projection.
        if known_segment.is_none() {
            let sanitized = crate::sanitize::strip_terminal_controls(&text);
            if !sanitized.trim().is_empty()
                && let Some(start_offset) = self
                    .find_session(session_id)
                    .and_then(|session| session.live_reply.as_ref())
                    .filter(|live_reply| &live_reply.turn_id == turn_id)
                    .and_then(|live_reply| live_reply.text.find(sanitized.as_ref()))
            {
                self.state
                    .v2_live_assistant_segments
                    .entry(key.clone())
                    .or_default()
                    .push(V2AssistantSegment {
                        id: assistant_segment_id,
                        start_offset,
                        finalized: true,
                    });
                return;
            }
        }
        // Double-render fix (#379 review F1): on stdio the turn streams over
        // the LEGACY lane, so the live reply already holds this very text but
        // NO v2 segment was ever recorded. This persisted row is the CANONICAL
        // copy of that same content — replace the legacy-fed text instead of
        // seeding an append after it (which rendered the answer twice).
        if known_segment.is_none()
            && self
                .state
                .v2_live_assistant_segments
                .get(&key)
                .is_none_or(|segments| segments.is_empty())
            && let Some(live_reply) = self
                .find_session_mut(session_id)
                .and_then(|session| session.live_reply.as_mut())
            && live_reply.turn_id == *turn_id
            && !live_reply.text.is_empty()
        {
            live_reply.text.clear();
        }
        if known_segment.is_none() {
            // A persisted row may be the first frame observed after replay.
            // Seed it through the SAME delta path, then replace only that
            // segment below rather than replacing the whole live reply.
            self.apply_v2_assistant_delta(
                session_id,
                turn_id,
                assistant_segment_id.clone(),
                text.clone(),
            );
        }
        let Some(segment) = self
            .state
            .v2_live_assistant_segments
            .get(&key)
            .and_then(|segments| {
                segments
                    .iter()
                    .find(|segment| segment.id == assistant_segment_id)
                    .cloned()
            })
        else {
            return;
        };
        let next_segment_start =
            self.state
                .v2_live_assistant_segments
                .get(&key)
                .and_then(|segments| {
                    segments
                        .iter()
                        .position(|item| item.id == assistant_segment_id)
                        .and_then(|index| segments.get(index + 1))
                        .map(|next| next.start_offset)
                });
        // Usually only the latest segment can replace its provisional suffix.
        // A closed whitespace-only native iteration is the one safe older
        // exception: its exact empty range is known, and its unfinalized flag
        // has withheld every later native byte from immutable scrollback.
        let restores_empty_native_segment = next_segment_start == Some(segment.start_offset)
            && self.state.assistant_projection_lanes.get(&key)
                == Some(&AssistantProjectionLane::V2);
        if segment.finalized || (next_segment_start.is_some() && !restores_empty_native_segment) {
            return;
        }

        let mut sanitized = crate::sanitize::strip_terminal_controls(&text).into_owned();
        if self.state.assistant_projection_lanes.get(&key) == Some(&AssistantProjectionLane::V2)
            && sanitized.trim().is_empty()
        {
            sanitized.clear();
        }
        let targets_active = self.event_targets_active_session(session_id);
        let follow_tail = self.state.transcript_scroll == 0;
        let mut replaced = false;
        if let Some(session) = self.find_session_mut(session_id)
            && let Some(live_reply) = session.live_reply.as_mut()
            && &live_reply.turn_id == turn_id
            && segment.start_offset <= live_reply.text.len()
            && live_reply.text.is_char_boundary(segment.start_offset)
            && next_segment_start.is_none_or(|end| {
                end <= live_reply.text.len() && live_reply.text.is_char_boundary(end)
            })
        {
            live_reply.text.replace_range(
                segment.start_offset..next_segment_start.unwrap_or(live_reply.text.len()),
                &sanitized,
            );
            replaced = true;
        }
        if !replaced {
            return;
        }

        if let Some(segments) = self.state.v2_live_assistant_segments.get_mut(&key) {
            let mut follows_target = false;
            for item in segments {
                if follows_target && restores_empty_native_segment {
                    item.start_offset += sanitized.len();
                }
                if item.id == assistant_segment_id {
                    item.finalized = true;
                    follows_target = true;
                }
            }
        }
        if restores_empty_native_segment {
            // A boundary at the insertion point still belongs to the prior
            // segment. Move only later boundaries, then add this segment end.
            if let Some(boundaries) = self.state.live_reply_segment_boundaries.get_mut(&key) {
                for boundary in boundaries.iter_mut() {
                    if *boundary > segment.start_offset {
                        *boundary += sanitized.len();
                    }
                }
            }
            self.state.record_live_reply_segment_boundary_at(
                session_id,
                turn_id,
                segment.start_offset + sanitized.len(),
            );
        }
        if next_segment_start.is_none() {
            self.finalize_live_reply_segment(session_id, turn_id);
        }
        if targets_active {
            if follow_tail {
                self.state.scroll_transcript_to_latest();
            } else {
                self.state.preserve_transcript_position_after_append(
                    sanitized.lines().count().saturating_sub(1),
                );
            }
        }
    }

    /// Rejoin an envelope's split session key.
    ///
    /// Envelopes carry `session_id` stripped to its base plus a separate
    /// `topic`; the TUI keys sessions by the full `base#topic`. Recompose only
    /// when it resolves to a session that actually exists, so a server that
    /// sends the full key already (or a genuinely topic-less session) keeps
    /// routing exactly as before rather than being sent to a fabricated key.
    fn envelope_session_key(&self, session_id: SessionKey, topic: Option<&str>) -> SessionKey {
        let Some(topic) = topic.map(str::trim).filter(|topic| !topic.is_empty()) else {
            return session_id;
        };
        if session_id.topic().is_some() {
            return session_id;
        }
        let composed = SessionKey(format!("{}#{topic}", session_id.0));
        if self.find_session(&composed).is_some() {
            composed
        } else {
            session_id
        }
    }

    fn claim_assistant_projection_lane(
        &mut self,
        session_id: &SessionKey,
        turn_id: &TurnId,
        lane: AssistantProjectionLane,
    ) -> bool {
        if self.state.is_turn_completed(session_id, turn_id) {
            return false;
        }
        let selected = self
            .state
            .assistant_projection_lanes
            .entry((session_id.clone(), turn_id.clone()))
            .or_insert(lane);
        *selected == lane
    }

    /// A canonical v2 persisted row may arrive after compatibility-v1 deltas
    /// already opened the live reply. Those deltas are deliberately kept out
    /// of native scrollback (see `canonical_v2_reply_prefix_len`), so it is safe
    /// for the persisted lane to take ownership and rebuild from canonical
    /// text. This is the reconciliation the old first-lane-wins rule could not
    /// perform after provisional bytes had become irreversible.
    fn claim_persisted_assistant_projection_lane(
        &mut self,
        session_id: &SessionKey,
        turn_id: &TurnId,
        lane: AssistantProjectionLane,
    ) -> bool {
        if self.claim_assistant_projection_lane(session_id, turn_id, lane) {
            return true;
        }
        let key = (session_id.clone(), turn_id.clone());
        let can_take_over = lane == AssistantProjectionLane::V2
            && self.state.assistant_projection_lanes.get(&key)
                == Some(&AssistantProjectionLane::V1);
        if !can_take_over {
            return false;
        }

        self.state
            .assistant_projection_lanes
            .insert(key.clone(), AssistantProjectionLane::V2);
        self.state.v2_live_assistant_segments.remove(&key);
        self.state.live_reply_segment_boundaries.remove(&key);
        if let Some(live_reply) = self
            .find_session_mut(session_id)
            .and_then(|session| session.live_reply.as_mut())
            .filter(|live_reply| &live_reply.turn_id == turn_id)
        {
            live_reply.text.clear();
        }
        true
    }

    fn apply_envelope_v2(
        &mut self,
        event: EnvelopeV2Notification,
        projection_lane: AssistantProjectionLane,
    ) -> Option<AppUiCommand> {
        let EnvelopeV2Notification {
            session_id,
            topic,
            envelope,
        } = event;
        // The envelope lane delivers the session key SPLIT — `session_id` holds
        // the base key and the topic rides in `topic` — while the TUI keys its
        // sessions by the full `base#topic`. Routing on the bare key finds no
        // session, so every delta AND the terminal were discarded: nothing
        // rendered, the spinner never cleared, and the answer showed up only
        // once a restart re-hydrated the session. Recompose once here, so all
        // the arms below (including `commit_live_reply`, which routes purely on
        // `session_id`) address the session the user is actually looking at.
        let session_id = self.envelope_session_key(session_id, topic.as_deref());
        let thread_id = envelope.thread_id;
        let cursor = envelope.cursor;
        let wire_turn_id = envelope.turn_id;

        match envelope.payload {
            PayloadV2::UserMessage { text, files } => {
                let _ = self.resolve_v2_turn_id(&session_id, &wire_turn_id, false);
                // Thread-id replay dedup + optimistic-row promotion
                // (octos#1807: the `turn/steer` drain-time echo must
                // reconcile with the client's own optimistic row — the
                // normal submit path's echo reconciles identically).
                self.state.apply_user_row_echo(
                    &session_id,
                    thread_id,
                    text,
                    files.into_iter().map(|file| file.path).collect(),
                );
                None
            }
            PayloadV2::AssistantDelta {
                text,
                assistant_segment_id,
            } => {
                let turn_id = self.resolve_v2_turn_id(&session_id, &wire_turn_id, false);
                if !self.claim_assistant_projection_lane(&session_id, &turn_id, projection_lane) {
                    return None;
                }
                self.apply_v2_assistant_delta(&session_id, &turn_id, assistant_segment_id, text);
                None
            }
            PayloadV2::ReasoningDelta { text } => {
                let turn_id = self.resolve_v2_turn_id(&session_id, &wire_turn_id, false);
                self.state
                    .live_reasoning
                    .entry((session_id, turn_id))
                    .or_default()
                    .push_str(&text);
                None
            }
            PayloadV2::AssistantPersisted {
                text,
                assistant_segment_id,
                meta: _,
            } => {
                let turn_id = self.resolve_v2_turn_id(&session_id, &wire_turn_id, false);
                if !self.claim_persisted_assistant_projection_lane(
                    &session_id,
                    &turn_id,
                    projection_lane,
                ) {
                    return None;
                }
                self.apply_v2_assistant_persisted(
                    &session_id,
                    &turn_id,
                    assistant_segment_id,
                    text,
                );
                None
            }
            PayloadV2::ToolStart {
                tool_call_id,
                name,
                arguments_preview,
                write_path: _,
            } => {
                let turn_id = self.resolve_v2_turn_id(&session_id, &wire_turn_id, false);
                // Terminal tombstone (mirror `UiNotification::ToolStarted`): a
                // late envelope frame for a terminated turn must not create a
                // running row or resurrect the run-state.
                if self.state.is_turn_completed(&session_id, &turn_id) {
                    return None;
                }
                self.state
                    .record_turn_prompt_anchor_from_latest_user(&session_id, &turn_id);
                self.finalize_live_reply_segment(&session_id, &turn_id);
                let mut item = ActivityItem::new(ActivityKind::Tool, name.clone(), "running")
                    .with_session(session_id.clone())
                    .with_turn(turn_id.clone())
                    .with_tool_call(tool_call_id.clone());
                if let Some(arguments_preview) = arguments_preview {
                    item = item.with_arguments(Value::String(arguments_preview));
                }
                self.state.push_activity(item);
                if self.event_targets_active_session(&session_id) {
                    self.state.set_run_state_in_progress();
                }
                self.state.status =
                    t!("status.tool_started", name = name, id = tool_call_id).into_owned();
                None
            }
            PayloadV2::ToolProgress {
                tool_call_id,
                message,
            } => {
                let turn_id = self.resolve_v2_turn_id(&session_id, &wire_turn_id, false);
                // Terminal tombstone (mirror `UiNotification::ToolProgress`).
                if self.state.is_turn_completed(&session_id, &turn_id) {
                    return None;
                }
                self.state.update_tool_activity(
                    (&session_id, Some(&turn_id), &tool_call_id),
                    "running",
                    Some(message.clone()),
                    None,
                    None,
                    None,
                );
                if self.event_targets_active_session(&session_id) {
                    self.state.set_run_state_in_progress();
                }
                self.state.status = message;
                None
            }
            PayloadV2::ToolEnd {
                tool_call_id,
                status,
                error,
                reason,
                output_preview,
                duration_ms,
            } => {
                let turn_id = self.resolve_v2_turn_id(&session_id, &wire_turn_id, false);
                let (label, success) = match status {
                    EnvelopeToolEndStatus::Complete => ("complete", Some(true)),
                    EnvelopeToolEndStatus::Error => ("failed", Some(false)),
                    EnvelopeToolEndStatus::Skipped => ("skipped", None),
                    EnvelopeToolEndStatus::Aborted => ("aborted", Some(false)),
                };
                self.state.update_tool_activity(
                    (&session_id, Some(&turn_id), &tool_call_id),
                    label,
                    None,
                    output_preview.or(error).or(reason),
                    success,
                    duration_ms,
                );
                self.state.status = t!(
                    "status.tool_lifecycle",
                    state = label,
                    id = tool_call_id.clone()
                )
                .into_owned();
                None
            }
            PayloadV2::FileAttached {
                path,
                mime,
                size_bytes,
                attachment_owner,
            } => {
                let turn_id = self.resolve_v2_turn_id(&session_id, &wire_turn_id, true);
                let mut detail = format!("{mime}, {size_bytes} bytes");
                if let Some(assistant_segment_id) = attachment_owner.assistant_segment_id {
                    detail.push_str(&format!("; assistant segment {assistant_segment_id}"));
                }
                let mut item = ActivityItem::new(ActivityKind::Tool, path.clone(), "attached")
                    .with_session(session_id.clone())
                    .with_turn(turn_id)
                    .with_detail(detail);
                if let Some(tool_call_id) = attachment_owner.tool_call_id {
                    item = item.with_tool_call(tool_call_id);
                }
                self.state.push_activity(item);
                self.state.status = t!("status.file_attached", path = path).into_owned();
                None
            }
            PayloadV2::TurnTerminal {
                outcome,
                error,
                token_usage,
            } => {
                let turn_id = self.resolve_v2_turn_id(&session_id, &wire_turn_id, true);
                let command = match outcome {
                    TurnTerminalOutcome::Completed => {
                        let (tokens_in, tokens_out) = token_usage
                            .as_ref()
                            .map(|usage| {
                                (
                                    u32::try_from(usage.input_tokens).ok(),
                                    u32::try_from(usage.output_tokens).ok(),
                                )
                            })
                            .unwrap_or((None, None));
                        self.commit_live_reply(TurnCompletedEvent {
                            token_usage,
                            session_id: session_id.clone(),
                            topic,
                            turn_id: turn_id.clone(),
                            cursor,
                            tokens_in,
                            tokens_out,
                            session_result: None,
                        })
                    }
                    // RateLimited (octos-core v2.0.3-rc.1) is a terminal
                    // FAILURE: the turn ended with no answer, so it must
                    // settle the live reply like Errored — never be left
                    // unhandled, which would pin "Working" forever.
                    TurnTerminalOutcome::Errored
                    | TurnTerminalOutcome::RateLimited
                    | TurnTerminalOutcome::Interrupted => {
                        let is_interrupted = outcome == TurnTerminalOutcome::Interrupted;
                        let error = error.unwrap_or_else(|| {
                            let (code, message) = if is_interrupted {
                                ("interrupted", "Turn interrupted.")
                            } else if outcome == TurnTerminalOutcome::RateLimited {
                                ("rate_limited", "Provider rate limited the turn.")
                            } else {
                                ("turn_errored", "Turn errored.")
                            };
                            octos_ui_protocol::ui_protocol::TurnTerminalError {
                                code: code.into(),
                                message: message.into(),
                                data: None,
                            }
                        });
                        let message = error.message.clone();
                        let command = self.fail_live_reply(TurnErrorEvent {
                            token_usage: None,
                            partial_result: None,
                            session_id: session_id.clone(),
                            topic,
                            turn_id: turn_id.clone(),
                            code: if is_interrupted {
                                "interrupted".into()
                            } else {
                                error.code
                            },
                            message: message.clone(),
                        });
                        if is_interrupted {
                            // The shared legacy error finalizer intentionally
                            // keeps interrupted turns terse. V2 still carries a
                            // canonical error payload, so retain its text in the
                            // status surface after the common cleanup finishes.
                            self.state.status =
                                t!("status.turn_interrupted_reason", message = message)
                                    .into_owned();
                        }
                        command
                    }
                };
                self.state
                    .v2_live_assistant_segments
                    .remove(&(session_id, turn_id));
                command
            }
            PayloadV2::BackgroundChildCompleted {
                parent_turn_id,
                task_id,
                content,
                tool_call_id,
                message_id,
                source,
                media,
                persisted_at,
                ..
            } => {
                let mut message = Message::assistant_with_thread(content, ThreadId::new(thread_id));
                message.media = media;
                message.timestamp = persisted_at;
                if !self.append_background_completion_message(&session_id, &message_id, message) {
                    return None;
                }
                let _ = self.resolve_v2_turn_id(&session_id, &wire_turn_id, false);
                let parent_turn_id = self.resolve_v2_turn_id(&session_id, &parent_turn_id, true);
                let mut item = ActivityItem::new(ActivityKind::Progress, task_id, "completed")
                    .with_canonical_activity_id(message_id.clone())
                    .with_detail(source)
                    .with_session(session_id.clone())
                    .with_turn(parent_turn_id);
                if let Some(tool_call_id) = tool_call_id {
                    item = item.with_tool_call(tool_call_id);
                }
                self.state.push_activity(item);
                self.state.status =
                    t!("status.background_completion_persisted", id = message_id).into_owned();
                None
            }
        }
    }

    fn apply_turn_spawn_complete(
        &mut self,
        event: octos_ui_protocol::ui_protocol::TurnSpawnCompleteEvent,
    ) -> Option<AppUiCommand> {
        let session_id =
            self.envelope_session_key(event.session_id.clone(), event.topic.as_deref());
        let mut message = Message::assistant(event.content.clone());
        message.media = event.media;
        message.thread_id = event.thread_id;
        message.timestamp = event.persisted_at;
        if !self.append_background_completion_message(&session_id, &event.message_id, message) {
            return None;
        }
        self.state.push_activity(
            ActivityItem::new(ActivityKind::Progress, event.task_id.clone(), "completed")
                .with_canonical_activity_id(event.message_id.clone())
                .with_detail(event.source)
                .with_session(session_id),
        );
        self.state.status = t!(
            "status.background_completion_persisted",
            id = event.message_id
        )
        .into_owned();
        None
    }

    fn append_background_completion_message(
        &mut self,
        session_id: &SessionKey,
        message_id: &str,
        mut message: Message,
    ) -> bool {
        self.state.prune_background_completion_rows();
        let key = (session_id.clone(), message_id.to_owned());
        if !message_id.is_empty() && self.state.background_completion_rows.contains_key(&key) {
            return false;
        }
        let Some(session) = self.find_session_mut(session_id) else {
            return false;
        };
        message.content = crate::sanitize::strip_terminal_controls(&message.content).into_owned();
        let owner = crate::model::BackgroundCompletionRow::new(session.messages.len(), &message);
        session.messages.push(message);
        if !message_id.is_empty() {
            self.state.background_completion_rows.insert(key, owner);
        }
        true
    }

    fn apply_file_attached(
        &mut self,
        event: octos_ui_protocol::ui_protocol::FileAttachedEvent,
    ) -> Option<AppUiCommand> {
        self.state.push_activity(
            ActivityItem::new(ActivityKind::Tool, event.path.clone(), "attached")
                .with_turn(event.turn_id)
                .with_detail(event.mime.unwrap_or_else(|| "artifact".into())),
        );
        self.state.status = t!("status.file_attached", path = event.path).into_owned();
        None
    }

    fn apply_session_event_bridged(
        &mut self,
        event: octos_ui_protocol::ui_protocol::SessionEventBridgedEvent,
    ) -> Option<AppUiCommand> {
        self.state.push_activity(
            ActivityItem::new(ActivityKind::Progress, event.kind.clone(), "bridged")
                .with_detail("legacy session event")
                .with_session(event.session_id.clone()),
        );
        self.state.status = t!("status.session_event", kind = event.kind).into_owned();
        None
    }

    /// Settle the run-state after a parked decision clears.
    ///
    /// Normally the turn resumes, so the chip goes back to in-progress. But when
    /// the user has interrupted this turn, `set_run_state_in_progress` is a
    /// no-op under the optimistic-idle guard — which stranded the chip on the
    /// stale `Blocked{…}` of a decision that had just been torn down, with no
    /// way out until the terminal landed (a re-Esc could not clear it either:
    /// `interrupt_command` only downgrades an InProgress turn). A user stop
    /// settles to Idle, matching every other interrupt path.
    fn resume_run_state_after_decision(&mut self, session_id: &SessionKey) {
        if !self.event_targets_active_session(session_id) {
            return;
        }
        if self.state.active_live_turn_interrupted() {
            self.state.set_run_state_idle();
            return;
        }
        self.state.set_run_state_in_progress();
    }

    fn apply_approval_auto_resolved(
        &mut self,
        event: ApprovalAutoResolvedEvent,
    ) -> Option<AppUiCommand> {
        let decision = event.decision.as_wire_str().to_owned();
        let scope = event.scope.clone();
        let scope_match = event.scope_match.clone();
        let tool_name = event.tool_name.clone();
        let cleared = self.clear_matching_approval(&event.approval_id);
        self.state.push_activity(
            ActivityItem::new(
                ActivityKind::Approval,
                tool_name,
                format!("auto-resolved {decision}"),
            )
            .with_turn(event.turn_id)
            .with_detail(format!("scope={scope} match={scope_match}")),
        );
        if let Some(session_id) = cleared.as_ref() {
            self.resume_run_state_after_decision(session_id);
        }
        self.state.status = t!("status.approval_auto_resolved", decision = decision).into_owned();
        None
    }

    fn apply_approval_decided(&mut self, event: ApprovalDecidedEvent) -> Option<AppUiCommand> {
        let decision = event.decision.as_wire_str().to_owned();
        let detail = if event.auto_resolved {
            format!("auto-resolved by {}", event.decided_by)
        } else {
            format!("decided by {}", event.decided_by)
        };
        let cleared = self.clear_matching_approval(&event.approval_id);
        self.state.push_activity(
            ActivityItem::new(ActivityKind::Approval, "decision", decision.clone())
                .with_turn(event.turn_id)
                .with_detail(detail.clone()),
        );
        if let Some(session_id) = cleared.as_ref() {
            self.resume_run_state_after_decision(session_id);
        }
        self.state.status = t!(
            "status.approval_decided",
            decision = decision,
            detail = detail
        )
        .into_owned();
        None
    }

    fn apply_approval_cancelled(&mut self, event: ApprovalCancelledEvent) -> Option<AppUiCommand> {
        let reason = event.reason.clone();
        let cleared = self.clear_matching_approval(&event.approval_id);
        self.state.push_activity(
            ActivityItem::new(ActivityKind::Approval, "cancelled", reason.clone())
                .with_turn(event.turn_id),
        );
        if let Some(session_id) = cleared.as_ref() {
            self.resume_run_state_after_decision(session_id);
        }
        self.state.status = t!("status.approval_cancelled", reason = reason).into_owned();
        None
    }

    /// UPCR-2026-023: surface a `user_question/requested` as an open picker,
    /// mirroring [`Self::apply_notification`]'s `ApprovalRequested` handling. A
    /// garbled/empty event still renders via the mandatory `title`/`body`.
    fn apply_user_question_requested(
        &mut self,
        event: UserQuestionRequestedEvent,
    ) -> Option<AppUiCommand> {
        let title = event.title.clone();
        self.state
            .record_turn_prompt_anchor_from_latest_user(&event.session_id, &event.turn_id);
        let detail = if event.questions.is_empty() {
            "free text".to_string()
        } else {
            format!("{} question(s)", event.questions.len())
        };
        self.state.push_activity(
            ActivityItem::new(ActivityKind::Approval, "ask_user_question", title.clone())
                .with_turn(event.turn_id.clone())
                .with_detail(detail),
        );
        // tui#398: a question from a BACKGROUND session waits in the stash
        // (chip ⚠ + status hint) instead of hijacking the foreground picker —
        // the hard-visibility rule below applies when the session is FOCUSED
        // (now, or at promotion time in `switch_selected_session`).
        if !self
            .state
            .active_session()
            .is_some_and(|session| session.id == event.session_id)
        {
            let session_id = event.session_id.clone();
            let picker = UserQuestionPickerState::from_event(event);
            let session_title = self.session_title_for_hint(&session_id);
            self.state
                .pending_session_questions
                .insert(session_id, picker);
            self.state.status = t!(
                "status.session_blocked_hint",
                session = session_title,
                reason = title
            )
            .into_owned();
            return None;
        }
        let mut picker = UserQuestionPickerState::from_event(event);
        // A newly-arriving question is a HARD block: the turn is paused at the
        // tool boundary until it's answered, so it must be immediately visible
        // and answerable. Previously `visible` tracked `user_question_auto_open`,
        // so a question could arrive HIDDEN — and if the user was viewing a
        // sub-agent (Tab peek), the peek owned the keyboard and swallowed every
        // key except the obscure Ctrl+R/Alt+A recovery, so the user could not answer
        // and their answers never reached the model. Force it visible and mark
        // auto-open so the peek yields to it.
        picker.visible = true;
        // The picker takes key priority over the expanded diff overlay but
        // renders beneath it — collapse the overlay so the question is
        // answered on a visible dialog.
        self.reveal_pending_decision();
        self.state.user_question_auto_open = true;
        self.state.user_question = Some(picker);
        // Salience (spec task-approval-ux-salience): a live decision arrival
        // rings the terminal bell once via the event loop.
        self.state.pending_decision_bell = true;
        // A mid-turn question must interrupt whatever the main pane is showing:
        // exit any sub-agent peek so the picker owns the screen and its keys
        // reach `handle_user_question_key`, not `handle_agent_peek_key`.
        if matches!(self.state.chat_view, crate::model::ChatViewTarget::Agent(_)) {
            self.state.set_chat_view(crate::model::ChatViewTarget::Main);
        }
        self.state.focus = FocusPane::Composer;
        self.state.set_run_state_blocked(title.clone());
        self.state.status = t!("status.question_asked", title = title).into_owned();
        None
    }

    fn apply_replay_lossy(&mut self, event: ReplayLossyEvent) -> Option<AppUiCommand> {
        let cursor_hint = event
            .last_durable_cursor
            .as_ref()
            .map(|cursor| format!(" (last durable seq {})", cursor.seq))
            .unwrap_or_default();
        // Atomically clear any stale pre-gap live reply AND its segment
        // boundary/v2 metadata so subsequent deltas on the same turn rebuild
        // from byte offset 0 cleanly without invalidating offset guards.
        if let Some(session) = self.find_session_mut(&event.session_id) {
            session.live_reply = None;
        }
        self.state.live_reply_epochs.remove(&event.session_id);
        self.state
            .live_reply_segment_boundaries
            .retain(|(sid, _), _| sid != &event.session_id);
        self.state
            .v2_live_assistant_segments
            .retain(|(sid, _), _| sid != &event.session_id);
        self.state
            .live_reasoning
            .retain(|(sid, _), _| sid != &event.session_id);
        let rehydrate_cmd = self.hydrate_session_state_command(&event.session_id);
        let message = if rehydrate_cmd.is_some() {
            format!(
                "Replay lossy: {} dropped{cursor_hint}; rehydrating session…",
                event.dropped_count,
            )
        } else {
            format!(
                "Replay lossy: {} dropped{cursor_hint}; reconnect to rehydrate",
                event.dropped_count,
            )
        };
        self.state.push_activity(
            ActivityItem::new(ActivityKind::Warning, "replay_lossy", message.clone())
                .with_detail("durable cursor diverged")
                .with_session(event.session_id.clone()),
        );
        self.state.status = message;
        rehydrate_cmd
    }

    /// Reconcile a `session.tasks` entry's lifecycle state from a durable
    /// `agent/updated` record. See the call site in the `AgentUpdated` arm for
    /// why this exists (terminal flip for a task whose per-turn task-progress
    /// channel was already gone). Only TERMINAL agent statuses flip a task that
    /// is still pending/running — a non-terminal record never overwrites a task
    /// the client already saw settle, and a record with no `task_id` is a no-op.
    fn reconcile_task_from_agent_record(
        &mut self,
        session_id: &SessionKey,
        agent: &octos_ui_protocol::ui_protocol::UiAgentRecord,
    ) {
        let Some(terminal_state) = terminal_task_state_from_agent_status(&agent.status) else {
            return;
        };
        let Some(task_id) = agent
            .task_id
            .as_deref()
            .and_then(|id| id.parse::<TaskId>().ok())
        else {
            return;
        };
        let Some(session) = self.find_session_mut(session_id) else {
            return;
        };
        if let Some(task) = session.tasks.iter_mut().find(|task| task.id == task_id) {
            if matches!(task_state_label(task.state), "pending" | "running") {
                task.state = terminal_state;
            }
        }
    }

    fn apply_task_update(&mut self, event: TaskUpdatedEvent) {
        // First-seen clock for the sub-agent chip's elapsed display (spec
        // task-approval-ux-salience). Recorded before the session borrow.
        if matches!(task_state_label(event.state), "pending" | "running") {
            self.state
                .task_first_seen
                .entry(event.task_id.clone())
                .or_insert_with(std::time::Instant::now);
        }
        let Some(session) = self.find_session_mut(&event.session_id) else {
            return;
        };

        if let Some(task) = session
            .tasks
            .iter_mut()
            .find(|task| task.id == event.task_id)
        {
            task.state = event.state;
            task.runtime_detail = event.runtime_detail;
            // C5: keep the originating turn so the chip can attribute this task
            // per-turn. Never clobber a known turn with a later turn-less update
            // (synthetic / replay emitters send `turn_id: None`).
            if event.turn_id.is_some() {
                task.turn_id = event.turn_id;
            }
        } else {
            session.tasks.push(TaskView {
                id: event.task_id,
                title: event.title,
                state: event.state,
                runtime_detail: event.runtime_detail,
                output_tail: String::new(),
                turn_id: event.turn_id,
            });
        }
    }

    fn apply_task_output(&mut self, event: TaskOutputDeltaEvent) {
        let TaskOutputDeltaEvent {
            session_id,
            task_id,
            cursor,
            text,
            ..
        } = event;

        // A `task/output/delta` can arrive before the task's first
        // `task/updated` (a background / spawn child streams output the moment
        // it starts). Dropping it here left the per-task `output_tail` empty, so
        // the sub-agent peek — whose only live source for a RUNNING child is this
        // tail — rendered the empty placeholder even as tokens climbed.
        // Materialize a minimal Running row so the output accumulates; the first
        // `task/updated` fills in the real title / state / turn.
        if self.find_task_mut(&session_id, &task_id).is_none() {
            let Some(session) = self.find_session_mut(&session_id) else {
                return;
            };
            session.tasks.push(TaskView {
                id: task_id.clone(),
                title: String::new(),
                state: octos_ui_protocol::ui_protocol::TaskRuntimeState::Running,
                runtime_detail: None,
                output_tail: String::new(),
                turn_id: None,
            });
        }
        let Some(task) = self.find_task_mut(&session_id, &task_id) else {
            return;
        };

        task.output_tail.push_str(&text);
        if task.output_tail.len() > TASK_OUTPUT_TAIL_BYTES {
            let mut split_at = task.output_tail.len() - TASK_OUTPUT_TAIL_BYTES;
            while !task.output_tail.is_char_boundary(split_at) {
                split_at += 1;
            }
            task.output_tail = task.output_tail.split_off(split_at);
        }

        self.state
            .set_task_output_cursor(session_id.clone(), task_id.clone(), cursor);
        if self.state.task_output.is_for(&session_id, &task_id) {
            self.state.task_output.append_output(&text, cursor);
        }
        self.state.status = t!("status.task_output_cursor", offset = cursor.offset).into_owned();
    }

    fn commit_live_reply(&mut self, event: TurnCompletedEvent) -> Option<AppUiCommand> {
        self.state.pre_token_turns.remove(&event.session_id);
        self.discard_whitespace_only_native_segment(&event.session_id, &event.turn_id);
        self.state
            .assistant_projection_lanes
            .remove(&(event.session_id.clone(), event.turn_id.clone()));
        // A NORMAL completion for a turn the user interrupted means the
        // interrupt never took effect — declined, blocked before it was sent
        // (read-only mode), or simply beaten by the completion. The freeze
        // dropped everything that arrived after the Esc, so the frozen
        // `live_reply` is a truncated view of an answer the server finished in
        // full. Committing that as a clean success made the loss invisible and
        // left the transcript permanently disagreeing with persisted history.
        //
        // Flagged only when content was ACTUALLY withheld, so an Esc at 99% —
        // where nothing further arrived — still commits clean.
        let lost_output_to_interrupt = self
            .state
            .take_interrupt_dropped_output(&event.session_id, &event.turn_id);
        // The turn reached its terminal — drop THIS turn's optimistic-idle
        // interrupt marker. Turn-matched: a stale / duplicate / reconnect-
        // replayed terminal for an OLD turn must not clear a newer interrupted
        // turn's marker on this session (review P2).
        self.state
            .clear_interrupted_turn(&event.session_id, &event.turn_id);
        self.bump_unread_for_background_terminal(&event.session_id);
        // tui#398: a terminal for this session settles any stashed
        // background approval/question — the server resolved or cancelled it
        // (an unanswered block never produces a terminal), so drop the ⚠.
        self.state
            .pending_session_approvals
            .remove(&event.session_id);
        self.state
            .pending_session_questions
            .remove(&event.session_id);
        // The turn the user interrupted has settled — its deferred prompt
        // restore applies now (before the duplicate-terminal early returns:
        // any first terminal for the armed turn consumes the stash).
        self.restore_interrupted_prompt_on_settle(&event.session_id, &event.turn_id);
        // Hang safety (the #218 lesson): a compaction block must never
        // outlive ITS turn — but a stale/duplicate terminal for an older
        // turn must not clear a newer turn's block.
        if self
            .state
            .live_compaction
            .get(&event.session_id)
            .is_some_and(|live| {
                live.turn_id.is_none() || live.turn_id.as_ref() == Some(&event.turn_id)
            })
        {
            self.state.live_compaction.remove(&event.session_id);
        }
        // The staged-drain submit for THIS turn has settled — allow the tail
        // drain below to submit the NEXT staged prompt (FIFO, one per settled
        // turn). Match on turn so a late/duplicate terminal for an already-
        // finished earlier turn cannot drop a newer staged submit's gate.
        self.release_staged_gate_for_turn(&event.session_id, &event.turn_id);
        // task-steer-retained-until-echo: steers the server accepted for THIS
        // turn but never echoed did not enter the conversation — withdraw
        // their optimistic rows and re-stage them (front, in dispatch order)
        // so the tail drain below submits them as their own turns.
        let steer_restaged = self.restage_unconfirmed_steers(&event.session_id, &event.turn_id);
        // Idempotence vs a turn-switch: if this turn was ALREADY finalized
        // (committed or dropped) by `commit_pending_live_reply_for_turn_switch`,
        // its late terminal is a no-op. Without this the late terminal would hit
        // the `None` arm (when its successor already completed) and emit a FALSE
        // "did not receive a final assistant answer" fallback for a turn that
        // committed cleanly, or be swallowed by the `Some(mismatched)` arm —
        // either way mishandling the already-closed turn. Consume the marker so
        // a genuine future terminal for the same turn id is unaffected.
        //
        // A pending AskUserQuestion picker for this terminal turn is now stale —
        // clear it BEFORE the finalized-by-switch early return, so a late
        // terminal for an already-finalized turn still dismisses the picker
        // instead of leaving it wedged (nit).
        self.clear_question_for_turn(&event.session_id, &event.turn_id);
        // The plan/todo checklist is per-turn working state — drop it once its
        // authoring turn completes so a finished checklist doesn't stay sticky
        // (and keep it turn-matched so a stale/replayed terminal for a different
        // turn can't clear a newer plan). Runs before the duplicate-terminal
        // early return so a session-open `turn/completed` replay clears it too.
        self.state
            .clear_session_plan_for_turn(&event.session_id, &event.turn_id);
        // Idempotence vs a DUPLICATE terminal (e.g. a replayed turn/completed
        // after reconnect): the turn already went through a terminal handler,
        // so its card/fallback and run-state transition already happened.
        // Without this guard the replay hits the `None` arm (the live reply was
        // consumed by the first terminal) and pushes a FALSE "completed with no
        // final answer" card. Safe cleanup (the picker clear above) still ran;
        // everything else is a no-op. The staged-message drain stays: it is
        // idle-guarded and must not miss a wake-up.
        if self
            .state
            .is_turn_completed(&event.session_id, &event.turn_id)
        {
            return self.drain_after_terminal(steer_restaged);
        }
        // Mark this turn terminal so a late delta for it is dropped rather than
        // resurrecting it into `live_reply` (the wedge fix). Done before the
        // finalized-by-switch early return so it always records.
        self.state
            .mark_turn_completed(&event.session_id, &event.turn_id);
        if let Some(ref usage) = event.token_usage {
            self.state
                .oasp_telemetry
                .entry(event.session_id.clone())
                .or_default()
                .record_turn_usage(&event.turn_id, usage);
        }
        // Consume the per-turn clock unconditionally (even on the early return
        // below) so a finished turn never leaves a stale start behind.
        let per_turn_elapsed = self
            .state
            .take_turn_elapsed_secs(&event.session_id, &event.turn_id);
        // Do NOT clear live_reply_segment_boundaries on completion: after the turn
        // settles the committed-path render (finalized_history_lines_range_dedup_live)
        // still needs them to split a concatenated live-reply commit into discrete
        // segments. Clearing here left the committed message glued ("…html.Step 2:")
        // because the render ran with no boundaries. They are per-turn capped and the
        // prior-turn clear on the next turn-switch reaps them once the message is
        // safely in native scrollback.
        if self
            .state
            .take_turn_finalized_by_switch(&event.session_id, &event.turn_id)
        {
            return None;
        }
        // Peer-dock lifecycle: this terminal ends the peer's LIVE turn iff the
        // current `live_reply` is for exactly this turn — computed BEFORE the
        // match below consumes it. ONLY a live-turn terminal stamps `finished_at`
        // (done + frozen elapsed): a stale / duplicate / switch-finalized /
        // empty-`None`-arm terminal for a SUPERSEDED turn must not, or it would
        // freeze the wrong time or mark a still-running peer done (codex review).
        // Deliberate trade-off: this UNDER-stamps the rare turn that terminates
        // before any delta binds `live_reply` (it stays `○ idle`, which is
        // honest) rather than risk stale-stamping a running peer — the safe
        // direction. Fully closing that needs turn-scoped run tracking.
        let terminates_live_turn = self
            .find_session(&event.session_id)
            .and_then(|session| session.live_reply.as_ref())
            .is_some_and(|live_reply| live_reply.turn_id == event.turn_id);
        // Streamed reasoning for this turn (legacy ReasoningDelta accumulator)
        // becomes the committed message's reasoning_content — the transcript
        // renders it as a separate "· reasoning" block above the answer.
        let reasoning = self
            .state
            .live_reasoning
            .remove(&(event.session_id.clone(), event.turn_id.clone()))
            .filter(|reasoning| !reasoning.trim().is_empty());
        let seq = event.cursor.map(|cursor| cursor.seq).unwrap_or(0);
        // Global chip + scroll belong to the ACTIVE session; a background
        // session's terminal commits into its own transcript below without
        // repainting them.
        let targets_active = self.event_targets_active_session(&event.session_id);
        let follow_tail = self.state.transcript_scroll == 0;
        let complete_live_plan = self.turn_had_completion_activity(&event.turn_id);
        let answer_observed =
            self.find_session(&event.session_id).is_some_and(|session| {
                session.live_reply.as_ref().is_some_and(|live| {
                    live.turn_id == event.turn_id && !live.text.trim().is_empty()
                }) || session.messages.iter().any(|message| {
                    message.role.as_str() == "assistant"
                        && message
                            .thread_id
                            .as_ref()
                            .is_some_and(|thread| thread.as_str() == event.turn_id.0.to_string())
                        && !message.content.trim().is_empty()
                })
            });
        let fleet_wait =
            crate::app::master_fleet_wait(&self.state, &event.session_id).map(|fleet| {
                t!(
                    "status.turn_waiting_on_fleet",
                    landed = fleet.landed,
                    total = fleet.total,
                    peers = fleet.outstanding_label()
                )
                .into_owned()
            });
        let interrupt_truncation_note =
            lost_output_to_interrupt.then(|| t!("status.turn_interrupted_truncated").into_owned());
        let (status, reset_scroll, completed_current_turn, restore_reasoning) = {
            let session = self.find_session_mut(&event.session_id)?;
            let title = session.title.clone();
            match session.live_reply.take() {
                Some(live_reply) if live_reply.turn_id == event.turn_id => {
                    let text = finalize_live_reply_text(live_reply.text, complete_live_plan);
                    // The freeze withheld part of this answer — say so on the
                    // committed row rather than passing it off as the whole one.
                    let text = match &interrupt_truncation_note {
                        Some(note) => format!("{}\n\n{note}", text.trim_end()),
                        None => text,
                    };
                    let mut message = Message::assistant_with_thread(
                        text,
                        ThreadId::new(event.turn_id.0.to_string()),
                    );
                    message.reasoning_content = reasoning;
                    if !message.content.trim().is_empty() || message.reasoning_content.is_some() {
                        session.messages.push(message);
                    }
                    (
                        t!("status.turn_completed", title = title, seq = seq).into_owned(),
                        true,
                        true,
                        None,
                    )
                }
                Some(live_reply) => {
                    // Stale terminal (a different turn's reply is live): this turn
                    // did not commit here, so preserve its reasoning for the real
                    // terminal rather than dropping it.
                    session.live_reply = Some(live_reply);
                    (
                        t!("status.turn_completed_stale", title = title).into_owned(),
                        false,
                        false,
                        reasoning,
                    )
                }
                None => {
                    // A terminal is not an assistant answer. Existing canonical
                    // rows remain intact; empty turns get a status diagnostic.
                    if reasoning.is_some() {
                        let mut message = Message::assistant_with_thread(
                            String::new(),
                            ThreadId::new(event.turn_id.0.to_string()),
                        );
                        message.reasoning_content = reasoning;
                        session.messages.push(message);
                    }
                    (
                        t!("status.turn_completed", title = title, seq = seq).into_owned(),
                        true,
                        true,
                        None,
                    )
                }
            }
        };
        if let Some(reasoning) = restore_reasoning {
            self.state
                .live_reasoning
                .insert((event.session_id.clone(), event.turn_id.clone()), reasoning);
        }
        if reset_scroll && targets_active {
            if follow_tail {
                self.state.scroll_transcript_to_latest();
            } else {
                self.state.preserve_transcript_position_after_append(3);
            }
        }
        if targets_active {
            self.state.status = if completed_current_turn && !answer_observed {
                fleet_wait
                    .clone()
                    .unwrap_or_else(|| t!("status.turn_missing_answer").into_owned())
            } else {
                status
            };
        }
        if terminates_live_turn {
            // Peer-dock lifecycle: the peer's live turn just ended → `✓ done` +
            // frozen elapsed.
            self.state.mark_peer_finished(&event.session_id);
        }
        if completed_current_turn {
            // Blocking bug 2: terminal completion clears any stale retry/backoff
            // for the session. `session_retry` was only cleared on the next
            // non-retry PROGRESS event, so a retry immediately followed by
            // `TurnCompleted` left a stale entry that could render "retrying" on
            // a LATER active orchestration. Terminal = no retry in flight.
            //
            // Over-clear fix: only clear when this terminal applies to the LIVE
            // turn. A STALE `TurnCompleted` (mismatched turn_id) preserves the
            // live reply above, so it must also preserve the live turn's retry.
            self.state.session_retry.remove(&event.session_id);
            self.state
                .capture_completed_turn_activity(&event.session_id, &event.turn_id);
            // Committed status report: prefer the per-turn clock (immune to the
            // selection switches that reset the global run-state clock, and
            // present for background sessions). The run-state clock only
            // backstops turns whose `TurnStarted` this client never saw, and
            // only when it actually timed THIS turn (`targets_active`) — read
            // BEFORE `set_run_state_success` clears it.
            let elapsed = per_turn_elapsed.or_else(|| {
                targets_active
                    .then(|| self.state.run_state_elapsed_secs())
                    .flatten()
            });
            if let Some(elapsed_secs) = elapsed {
                let background_tasks = self.state.running_background_task_count(&event.session_id);
                self.state.attach_turn_summary(
                    &event.session_id,
                    &event.turn_id,
                    elapsed_secs,
                    background_tasks,
                );
            }
            if targets_active {
                if lost_output_to_interrupt {
                    // A user stop that swallowed part of the answer is not a
                    // success — a ✓ next to truncated text is the misreport.
                    self.state.set_run_state_idle();
                } else if !answer_observed {
                    if fleet_wait.is_some() {
                        self.state.set_run_state_idle();
                    } else {
                        self.state
                            .set_run_state_error(t!("status.turn_missing_answer").into_owned());
                    }
                } else {
                    self.state.set_run_state_success();
                }
            }
        }
        self.drain_after_terminal(steer_restaged)
    }

    /// The `turn/interrupt` RPC result (#526): the server DID finish the
    /// interrupt when `interrupted` or `terminal_state` is set — even when
    /// the wire-side `TurnError` never arrives (`ack_timeout`). Settle the
    /// turn through the ordinary interrupted-terminal path so the partial
    /// answer is committed, the deferred prompt restore applies, and the
    /// ordinary drain serves Esc, Ctrl+C, Ctrl+X and `/stop` alike, in
    /// order, without racing the server's own turn slot.
    fn apply_turn_interrupt_ack(
        &mut self,
        ack: crate::model::TurnInterruptAckResult,
    ) -> Option<AppUiCommand> {
        let server_finished = ack.interrupted || ack.terminal_state.is_some();
        if !server_finished {
            self.state.status = match ack.reason.as_deref() {
                Some(reason) => format!("Interrupt refused: {reason}"),
                None => "Interrupt refused: the turn was not running".into(),
            };
            return None;
        }
        // The turn still unsettled? Settle it as its interrupted terminal.
        // (The wire `TurnError` may beat the ack; the settled-turn set then
        // keeps the late event from pushing a duplicate note.)
        let unsettled = self
            .find_session(&ack.session_id)
            .and_then(|session| session.live_reply.as_ref())
            .is_some_and(|live| live.turn_id == ack.turn_id);
        if !unsettled {
            return None;
        }
        // Mirror the request-time optimistic idle (an ack can arrive for a
        // turn interrupted without it): a settled turn never stays
        // InProgress, or the drain below would see a phantom live turn.
        if matches!(
            self.state.run_state,
            crate::model::SessionRunState::InProgress
        ) {
            self.state.set_run_state_idle();
        }
        let settled = self.fail_live_reply(TurnErrorEvent {
            session_id: ack.session_id.clone(),
            topic: None,
            turn_id: ack.turn_id.clone(),
            code: "interrupted".into(),
            message: if ack.ack_timeout {
                "turn interrupted (terminal event not confirmed)".into()
            } else {
                "turn interrupted".into()
            },
            token_usage: None,
            partial_result: None,
        });
        // Mark AFTER the settle: the ack's own synthesized terminal must run
        // the full path; only the late wire `TurnError` is a duplicate.
        self.state
            .interrupt_ack_settled
            .insert((ack.session_id.clone(), ack.turn_id.clone()));
        settled
    }

    fn fail_live_reply(&mut self, event: TurnErrorEvent) -> Option<AppUiCommand> {
        // Spec task-quota-exhausted-card: mark quota terminals so the status
        // bar renders the amber Quota state instead of the generic Error.
        if classify_quota_failure(&event.code, &event.message).is_some() {
            self.state.quota_exhausted = true;
        }
        self.state.pre_token_turns.remove(&event.session_id);
        self.state
            .assistant_projection_lanes
            .remove(&(event.session_id.clone(), event.turn_id.clone()));
        // The interrupt landed (this IS its terminal), so the withheld-output
        // flag has done its job — drop it so it can never outlive the turn. No
        // marker is needed here: `turn_interrupted_note` below already says the
        // turn was stopped.
        self.state
            .take_interrupt_dropped_output(&event.session_id, &event.turn_id);
        // The turn reached its terminal — drop THIS turn's optimistic-idle
        // interrupt marker. Turn-matched: a stale / duplicate / reconnect-
        // replayed terminal for an OLD turn must not clear a newer interrupted
        // turn's marker on this session (review P2).
        self.state
            .clear_interrupted_turn(&event.session_id, &event.turn_id);
        self.bump_unread_for_background_terminal(&event.session_id);
        // tui#398: a terminal for this session settles any stashed
        // background approval/question — the server resolved or cancelled it
        // (an unanswered block never produces a terminal), so drop the ⚠.
        self.state
            .pending_session_approvals
            .remove(&event.session_id);
        self.state
            .pending_session_questions
            .remove(&event.session_id);
        // The interrupted turn has settled (an Esc/Ctrl+C typically lands here
        // as the server's `code == "interrupted"` terminal) — apply the
        // deferred prompt restore (mirror of `commit_live_reply`).
        self.restore_interrupted_prompt_on_settle(&event.session_id, &event.turn_id);
        if self
            .state
            .live_compaction
            .get(&event.session_id)
            .is_some_and(|live| {
                live.turn_id.is_none() || live.turn_id.as_ref() == Some(&event.turn_id)
            })
        {
            self.state.live_compaction.remove(&event.session_id);
        }
        // The staged-drain submit for THIS turn has settled (error terminal) —
        // release the FIFO gate (see `commit_live_reply`). Match on turn so a
        // stale/duplicate error for an earlier turn cannot drop a newer staged
        // submit's gate.
        self.release_staged_gate_for_turn(&event.session_id, &event.turn_id);
        // task-steer-retained-until-echo: steers the server accepted for THIS
        // turn but never echoed did not enter the conversation — withdraw
        // their optimistic rows and re-stage them (front, in dispatch order)
        // so the tail drain below submits them as their own turns.
        let steer_restaged = self.restage_unconfirmed_steers(&event.session_id, &event.turn_id);
        // An errored turn gets no status report; just drop its per-turn clock.
        self.state
            .take_turn_elapsed_secs(&event.session_id, &event.turn_id);
        // Idempotence vs a turn-switch (see `commit_live_reply`): the
        // finalized-by-switch marker suppresses only a false COMPLETION
        // fallback — it must NEVER hide a real ERROR. A turn finalized at a
        // switch boundary (its text already committed, or it was an empty turn
        // that was dropped) can still genuinely ERROR afterwards, and that
        // failure must be surfaced (failure card + run-state Error), even though
        // its partial text may already stand. So we CONSUME the marker for
        // cleanup (so it cannot leak and mishandle a later same-id event) but
        // then FALL THROUGH to the normal fail-path arms rather than
        // early-returning `None`. Both orderings are handled below: B already
        // completed (live_reply == None → the `None` arm pushes the failure
        // card) and B still live (the `Some(mismatched)` arm preserves B's
        // live_reply but still surfaces A's failure via the run-state error).
        // A turn error cancels any pending AskUserQuestion picker for this turn
        // (design §4.2: the turn-interrupt/error path is Phase-1's cancellation).
        self.clear_question_for_turn(&event.session_id, &event.turn_id);
        // Mirror `commit_live_reply`: a plan/todo checklist is per-turn state, so
        // an errored/interrupted turn must drop its panel too (turn-matched, and
        // before the duplicate-terminal return so a replayed error clears it).
        self.state
            .clear_session_plan_for_turn(&event.session_id, &event.turn_id);
        // Idempotence vs a DUPLICATE terminal (mirror `commit_live_reply`): the
        // turn already terminated through a terminal handler (completed OR
        // errored), so a late/replayed error for it must not push a second
        // failure card or flip the run state of whatever is active now. This is
        // distinct from the finalized-BY-SWITCH case below (a switch commits
        // the text but is NOT a terminal — a genuine first error afterwards
        // must still surface). Safe cleanup (the picker clear above) still ran.
        if self
            .state
            .is_turn_completed(&event.session_id, &event.turn_id)
        {
            return self.drain_after_terminal(steer_restaged);
        }
        let was_finalized_by_switch = self
            .state
            .take_turn_finalized_by_switch(&event.session_id, &event.turn_id);
        // Mark this turn terminal so a late delta for it is dropped rather than
        // resurrecting it into `live_reply` (the wedge fix).
        self.state
            .mark_turn_completed(&event.session_id, &event.turn_id);
        self.state
            .clear_live_reply_segment_boundaries(&event.session_id, &event.turn_id);
        // Streamed reasoning for this turn leaves the accumulator on the error
        // terminal too (mirror `commit_live_reply`): it attaches to the failure
        // card below so the "· reasoning" block renders above the error, and
        // the entry cannot leak. The stale arm restores it (the errored turn
        // did not close here).
        let reasoning = self
            .state
            .live_reasoning
            .remove(&(event.session_id.clone(), event.turn_id.clone()))
            .filter(|reasoning| !reasoning.trim().is_empty());
        // Global chip + scroll belong to the ACTIVE session (mirror
        // `commit_live_reply`) — a background session's failure card renders
        // in its own transcript without repainting them.
        let targets_active = self.event_targets_active_session(&event.session_id);
        let follow_tail = self.state.transcript_scroll == 0;
        // Peer-dock lifecycle: this error/interrupt ends the peer's LIVE turn iff
        // the current live_reply is for exactly this turn (computed before the
        // match below consumes it) — see `commit_live_reply`.
        let terminates_live_turn = self
            .find_session(&event.session_id)
            .and_then(|session| session.live_reply.as_ref())
            .is_some_and(|live_reply| live_reply.turn_id == event.turn_id);
        let fallback_summary =
            self.turn_error_fallback_message(&event.turn_id, &event.code, &event.message);
        // A user-initiated interrupt (Esc/Ctrl+C → server `TurnError` with code
        // "interrupted") is a STOP, not a failure. It suppresses the verbose
        // Session-Summary card (bug 3), reads as idle rather than a red error
        // (bug 1), and drops the whole-job "Working"/octopus indicator (bug 1).
        let is_interrupt = event.code == "interrupted";
        // A genuine error commits a failure card, not the streamed text, so a
        // live coverage archived for this turn must never dedup a later
        // same-prefix reply (see `AppState::errored_turns`). An interrupt
        // commits the partial text itself and keeps ordinary dedup.
        if !is_interrupt {
            self.state
                .mark_turn_errored(&event.session_id, &event.turn_id);
        }
        let turn_interrupted_note = t!("status.turn_interrupted").into_owned();
        // #526: the interrupt's RPC ack already settled this turn through
        // this same path — its late wire `TurnError` is a duplicate: drain
        // only, no second note.
        if event.code == "interrupted"
            && self
                .state
                .interrupt_ack_settled
                .remove(&(event.session_id.clone(), event.turn_id.clone()))
        {
            return self.drain_after_terminal(false);
        }
        let session = self.find_session_mut(&event.session_id)?;
        let title = session.title.clone();
        // `failed_current_turn`: this error terminates the LIVE turn — it owns
        // the retry-clear and the live-turn run-state transition.
        // `surfaced_failure`: a failure card was pushed for this error. These
        // coincide except for a switch-finalized turn whose error arrives while
        // a DIFFERENT successor turn is still live: there we surface the failure
        // (card + error run-state) without disturbing the live successor.
        let (status, failed_current_turn, surfaced_failure, restore_reasoning) =
            match session.live_reply.take() {
                Some(live_reply) if live_reply.turn_id == event.turn_id => {
                    let (text, status) = if is_interrupt {
                        // Bug 3: keep the partial answer the user already saw as
                        // a normal (if incomplete) reply, and drop the verbose
                        // Session-Summary card. When nothing streamed yet, a
                        // terse note stands in so the stopped turn is not a
                        // silent void.
                        let text = if live_reply.text.trim().is_empty() {
                            turn_interrupted_note.clone()
                        } else {
                            live_reply.text.clone()
                        };
                        (text, turn_interrupted_note.clone())
                    } else {
                        let partial = compact_first_line(&live_reply.text, 120);
                        let text = if partial.is_empty() {
                            fallback_summary
                        } else {
                            format!("{fallback_summary}\n- Partial response: {partial}")
                        };
                        (
                            text,
                            format!("Turn error {}: {}", event.code, event.message),
                        )
                    };
                    let mut message = Message::assistant_with_thread(
                        text,
                        ThreadId::new(event.turn_id.0.to_string()),
                    );
                    message.reasoning_content = reasoning;
                    session.messages.push(message);
                    (status, true, true, None)
                }
                Some(live_reply) if was_finalized_by_switch => {
                    // A switch-finalized turn (A) errors while a different successor
                    // turn (B) is still live: surface A's failure card but PRESERVE
                    // B's in-flight live_reply untouched — the error is A's, not B's.
                    // A's (partial) text was already committed at switch time, so
                    // the card is the bare error summary (no partial-response tail
                    // here; that tail belongs to the live-turn arm above). Any
                    // reasoning that accumulated for A AFTER the switch drained it
                    // still surfaces on this card.
                    let mut message = Message::assistant_with_thread(
                        fallback_summary,
                        ThreadId::new(event.turn_id.0.to_string()),
                    );
                    message.reasoning_content = reasoning;
                    session.messages.push(message);
                    session.live_reply = Some(live_reply);
                    (
                        format!("Turn error {}: {}", event.code, event.message),
                        false,
                        true,
                        None,
                    )
                }
                Some(live_reply) => {
                    // Stale terminal (a different turn's reply is live): this turn
                    // did not close here, so preserve its reasoning for the real
                    // terminal rather than dropping it (mirror `commit_live_reply`).
                    session.live_reply = Some(live_reply);
                    (
                        format!("Ignored stale turn error in {title}: {}", event.code),
                        false,
                        false,
                        reasoning,
                    )
                }
                None => {
                    // No live reply (already committed or empty). A user
                    // interrupt still drops the verbose card (bug 3); a terse
                    // note stands in.
                    let (text, status) = if is_interrupt {
                        (turn_interrupted_note.clone(), turn_interrupted_note.clone())
                    } else {
                        (
                            fallback_summary,
                            format!("Turn error {}: {}", event.code, event.message),
                        )
                    };
                    let mut message = Message::assistant_with_thread(
                        text,
                        ThreadId::new(event.turn_id.0.to_string()),
                    );
                    message.reasoning_content = reasoning;
                    session.messages.push(message);
                    (status, true, true, None)
                }
            };
        if let Some(reasoning) = restore_reasoning {
            self.state
                .live_reasoning
                .insert((event.session_id.clone(), event.turn_id.clone()), reasoning);
        }
        if surfaced_failure {
            if targets_active {
                if follow_tail {
                    self.state.scroll_transcript_to_latest();
                } else {
                    self.state.preserve_transcript_position_after_append(3);
                }
            }
            self.state
                .capture_completed_turn_activity(&event.session_id, &event.turn_id);
        }
        self.state.status = status;
        if terminates_live_turn {
            // Peer-dock lifecycle: the peer's live turn just errored/interrupted
            // → `✓ done` + frozen elapsed.
            self.state.mark_peer_finished(&event.session_id);
        }
        if failed_current_turn {
            // Blocking bug 2: terminal error also clears any stale retry/backoff
            // for the session (see `commit_live_reply`) so it can never linger
            // and render on a later orchestration.
            //
            // Over-clear fix: only clear when this terminal applies to the LIVE
            // turn. A STALE `TurnError` (mismatched turn_id) preserves the live
            // reply above, so it must also preserve the live turn's retry. A
            // switch-finalized turn's late error that surfaces while a different
            // turn is live (`!failed_current_turn`) likewise leaves the live
            // turn's retry alone.
            self.state.session_retry.remove(&event.session_id);
            // Bug 1: a user interrupt terminates the live turn as a STOP — drop
            // the whole-job "Working"/octopus indicator now. The server may send
            // orchestration `active:false` late or not at all, so the harness
            // line + status-bar spinner would otherwise linger past the Esc.
            // Gated on `failed_current_turn` so a stale/duplicate interrupt for
            // an already-finished turn cannot clear the indicator of whatever is
            // live in this session now.
            if is_interrupt {
                self.state.orchestration.remove(&event.session_id);
            }
        }
        if surfaced_failure && targets_active {
            if is_interrupt && failed_current_turn {
                // Bug 1: an interrupt is a user stop, not a failure — it reads
                // idle (no red error state, no lingering spinner), which also
                // takes `harness_status_active` false so the "Working" line
                // hides. A stale/switch-finalized interrupt that did not fail
                // the live turn falls through to the error branch (it should not
                // silently blank an unrelated live turn's run-state).
                self.state.set_run_state_idle();
            } else {
                self.state
                    .set_run_state_error(format!("{}: {}", event.code, event.message));
            }
        }
        self.drain_after_terminal(steer_restaged)
    }

    /// After an explicit session switch the incoming session may be idle with
    /// staged messages waiting (they were left queued when its terminal fired
    /// while another session was active). The switch sites return their own
    /// command, so a drained submit is enqueued on the follow-up queue the
    /// event loop drains next tick.
    fn enqueue_staged_drain_after_switch(&mut self) {
        if let Some(command) = self.submit_next_pending_if_idle() {
            self.state.enqueue_autonomy_hydration(command);
        }
    }

    /// Perform a user-driven local tab switch and announce the new affinity to
    /// OUP before any restored staged prompt can run. `session/open` is pushed
    /// to the FRONT because the state switch may already have queued a status
    /// probe; the transport then holds every following request behind the
    /// matching open response.
    pub fn switch_selected_session_locally(&mut self, index: usize) -> bool {
        if index >= self.state.sessions.len() || index == self.state.selected_session {
            return false;
        }
        self.close_file_picker_for_session_switch();
        self.state.switch_selected_session(index);
        let Some(session) = self.state.active_session() else {
            return false;
        };
        let session_id = session.id.clone();
        let profile_id = session.profile_id.clone();
        let runtime = self.state.runtime_status_for(&session_id);
        let cwd =
            runtime.and_then(|status| status.workspace_root.clone().or_else(|| status.cwd.clone()));
        self.state
            .enqueue_local_session_open_front(AppUiCommand::OpenSession(SessionOpenParams {
                client_commands: None,
                session_id,
                topic: None,
                profile_id,
                cwd,
                sandbox: None,
                after: None,
                session_ref: None,
                work_mode: None,
            }));
        self.enqueue_staged_drain_after_switch();
        true
    }

    /// Release the staged-submit gate for `session_id` ONLY when it guards
    /// `turn_id` — i.e. the lifecycle event is the one for the very turn this
    /// gate is holding open. Since the gate now carries the ONLY copy of a
    /// drained staged prompt, a session-keyed clear on a STALE or duplicate
    /// terminal for an already-finished EARLIER turn (arriving after the
    /// staged submit was enqueued but before its own `TurnStarted`) would drop
    /// the guard — letting a successor submit concurrently and, if the
    /// original send later dies, leaving nothing to re-stage (codex squash
    /// review). Backoff-only gates (`in_flight == None`, awaiting a TTL
    /// re-stage) never match a live turn and are left for the TTL path.
    /// Returns true when a gate was released.
    /// task-steer-retained-until-echo: on a turn's terminal, move every
    /// retained (accepted-but-unconfirmed) steer of that turn back into the
    /// queue FRONT in dispatch order, withdrawing the optimistic transcript
    /// row so the re-submit renders once. Idempotent: entries are consumed.
    fn restage_unconfirmed_steers(&mut self, session_id: &SessionKey, turn_id: &TurnId) -> bool {
        // task-consume-turn-steer-dropped (v2): a server that advertises
        // `event.turn_steer_dropped.v1` returns every accepted-but-undrained
        // steer as `turn/steer_dropped` BEFORE this terminal (and
        // `apply_turn_steer_dropped` already re-staged those). Whatever is
        // still retained here was therefore CONSUMED — its echo may merely be
        // late or lost — so re-staging it would resubmit text the server
        // already ran. Settle it as consumed and leave the queue alone.
        if self.server_settles_steers_before_terminal() {
            self.state
                .retained_steers
                .retain(|steer| !(&steer.session_id == session_id && &steer.turn_id == turn_id));
            return false;
        }
        let mut unconfirmed = Vec::new();
        self.state.retained_steers.retain(|steer| {
            if &steer.session_id == session_id && &steer.turn_id == turn_id {
                unconfirmed.push(steer.prompt.clone());
                false
            } else {
                true
            }
        });
        if unconfirmed.is_empty() {
            return false;
        }
        for prompt in &unconfirmed {
            self.state
                .withdraw_steered_user_prompt(session_id, turn_id, prompt);
        }
        // Re-stage back-to-front so the FIRST typed steer ends up at the very
        // front of the queue.
        for prompt in unconfirmed.into_iter().rev() {
            self.state.restage_staged_prompt_front(session_id, prompt);
        }
        true
    }

    /// task-consume-turn-steer-dropped: whether the connected server settles
    /// `turn/steer` input before the terminal (`event.turn_steer_dropped.v1`).
    fn server_settles_steers_before_terminal(&self) -> bool {
        self.state
            .capabilities
            .as_ref()
            .is_some_and(|capabilities| {
                capabilities.supports_feature(crate::model::APPUI_FEATURE_TURN_STEER_DROPPED_V1)
            })
    }

    /// Terminal tail drain that lets a steer re-stage notice outrank the
    /// drain's generic "submitted staged message" status line.
    fn drain_after_terminal(&mut self, steer_restaged: bool) -> Option<AppUiCommand> {
        let command = self.submit_next_pending_if_idle();
        if steer_restaged {
            self.state.status = t!("status.steer_restaged_after_turn_end").into_owned();
        }
        command
    }

    fn release_staged_gate_for_turn(&mut self, session_id: &SessionKey, turn_id: &TurnId) -> bool {
        let matches = self
            .state
            .staged_submit_in_flight
            .get(session_id)
            .and_then(|gate| gate.in_flight.as_ref())
            .is_some_and(|in_flight| &in_flight.turn_id == turn_id);
        if matches {
            self.state.staged_submit_in_flight.remove(session_id);
        }
        matches
    }

    /// Submit the ACTIVE session's next staged prompt when it is idle.
    /// `pending_messages` holds the active session's queue only (other
    /// sessions' queues are stashed per-session and reloaded on switch), so a
    /// terminal firing here can never submit another session's staged prompt
    /// into this one.
    fn submit_next_pending_if_idle(&mut self) -> Option<AppUiCommand> {
        // A streaming turn (live_reply present) always blocks the drain.
        if self.state.active_turn().is_some() {
            return None;
        }
        let session_id = self
            .state
            .active_session()
            .map(|session| session.id.clone())?;
        // Pre-first-token window: run_state is InProgress from turn-start but
        // no delta has arrived, so active_turn() is None. Draining here would
        // start a SECOND concurrent turn (codex PR371 review) — UNLESS the
        // in-flight staged gate has gone stale, which means the submit died
        // unattributably and run_state is stuck: fall through to the stale
        // re-stage below so the TTL self-heal stays reachable (#379 review
        // F2 — the original gate ordering made the TTL dead code exactly in
        // its target scenario).
        if self.state.run_state.is_active() {
            // A Blocked wait (approval/question pending) is a LIVE turn no
            // matter how old the gate is — recovery here would flatten the
            // wait and double-drain into it (K3 review). And an InProgress
            // that this session's dead submit did NOT arm (e.g. /review, an
            // approval re-arm) is someone else's live turn: only recover when
            // the pre-token marker says the stuck state came from our submit.
            let blocked = matches!(
                self.state.run_state,
                crate::model::SessionRunState::Blocked { .. }
            );
            let stale_gate = self
                .state
                .staged_submit_in_flight
                .get(&session_id)
                .is_some_and(staged_submit_gate_is_stale);
            let ours = self.state.pre_token_turns.contains_key(&session_id);
            if blocked || !stale_gate || !ours {
                return None;
            }
        }
        // A staged submit is already in flight for this session but its
        // turn/started has not arrived — the session LOOKS idle, yet draining
        // again here would submit a second prompt concurrently instead of
        // FIFO-after-each-turn (codex P2: rapid switch-away-and-back inside
        // that window). The marker clears on turn/started or any terminal —
        // and, as a STRUCTURAL backstop, a marker older than
        // [`STAGED_SUBMIT_GATE_TTL`] is treated as stale: transport-level
        // deaths of the in-flight turn/start are only partially attributable
        // from wire errors, so any missed release self-heals here instead of
        // wedging the queue behind an ever-growing error-code taxonomy.
        match self.state.staged_submit_in_flight.get(&session_id) {
            Some(gate) if !staged_submit_gate_is_stale(gate) => return None,
            Some(_) => {
                // The dead in-flight turn left run_state stuck InProgress —
                // reset it (and its pre-token marker) so this drain and the
                // status chip reflect the recovery instead of a phantom turn.
                // (The guard above already refused Blocked / foreign turns.)
                self.state.pre_token_turns.remove(&session_id);
                if matches!(
                    self.state.run_state,
                    crate::model::SessionRunState::InProgress
                ) {
                    self.state.set_run_state_idle();
                }
                // Stale gate: the in-flight death was UNATTRIBUTABLE (no wire
                // error matched a release arm). If the gate still carries its
                // prompt, that is the ONLY surviving copy — re-stage it at the
                // queue front so THIS drain retries it (FIFO), instead of
                // treating the gate as a bare timestamp and letting the next
                // submit overwrite it (prompt lost; codex fold). Runs BEFORE
                // the emptiness check so an empty queue cannot strand it.
                if let Some(gate) = self.state.staged_submit_in_flight.remove(&session_id) {
                    self.restage_dead_staged_submit(&session_id, gate);
                }
            }
            None => {}
        }
        if self.state.pending_messages.is_empty() {
            return None;
        }

        let prompt = self.state.pending_messages.remove(0);
        let mut remaining_pending = std::mem::take(&mut self.state.pending_messages);
        let command = self.start_prompt_turn(
            prompt.clone(),
            t!("status.submitted_staged_message").into_owned(),
        );
        match &command {
            // The gate carries the prompt + its optimistic turn id so a
            // transport-level death of this submit can RE-STAGE it — the
            // queue no longer holds it, so the gate is the only surviving
            // copy of the text (P2 tri-repo #246).
            Some(AppUiCommand::SubmitPrompt(params)) => {
                self.state.staged_submit_in_flight.insert(
                    session_id,
                    StagedSubmitGate::in_flight(params.turn_id.clone(), prompt),
                );
            }
            // `start_prompt_turn` only builds SubmitPrompt; any other shape
            // has no turn to gate on — leave the gate unarmed.
            Some(_) => {}
            None => {
                remaining_pending.insert(0, prompt);
            }
        }
        self.state.pending_messages = remaining_pending;
        command
    }

    /// A staged-drain submit died at the TRANSPORT layer (send failure,
    /// cancel-all, backend relaunch): its `turn/started` will never arrive,
    /// and the drain already pulled the prompt off the queue — the gate holds
    /// the only surviving copy. Re-stage it at the FRONT of its session's
    /// queue (FIFO order survives the retry) and withdraw the optimistic
    /// transcript row so the re-submit cannot render a duplicate. Returns
    /// true when a prompt was re-staged (false for a backoff-only gate).
    /// #324: a turn reaching its terminal in a NON-focused session bumps
    /// that session's unread badge (strip + Ctrl+S/Alt+S popup). Focused sessions
    /// never count — the user is watching.
    fn bump_unread_for_background_terminal(&mut self, session_id: &SessionKey) {
        let is_active = self
            .state
            .active_session()
            .is_some_and(|session| &session.id == session_id);
        if !is_active {
            *self
                .state
                .unread_turns
                .entry(session_id.clone())
                .or_insert(0) += 1;
        }
    }

    fn restage_dead_staged_submit(
        &mut self,
        session_id: &SessionKey,
        gate: StagedSubmitGate,
    ) -> bool {
        // The submit is dead: its pre-token marker must not keep re-arming a
        // phantom InProgress (which would gate the very drain that retries
        // the restaged prompt — K3 review: gate-less restage + stuck
        // run_state = staging wedge until manual action). Only the marker's
        // own InProgress is reset; a Blocked wait or a foreign live turn is
        // left alone.
        if self.state.pre_token_turns.remove(session_id).is_some()
            && matches!(
                self.state.run_state,
                crate::model::SessionRunState::InProgress
            )
            && self
                .state
                .active_session()
                .is_some_and(|session| &session.id == session_id && session.live_reply.is_none())
        {
            self.state.set_run_state_idle();
        }
        let Some(in_flight) = gate.in_flight else {
            return false;
        };
        self.state
            .withdraw_optimistic_user_prompt(session_id, &in_flight.turn_id);
        self.state
            .restage_staged_prompt_front(session_id, in_flight.prompt);
        true
    }

    /// Per-tick backstop for the staged drain (P2 tri-repo #246). The
    /// enumerated wake sites (turn events, switches, relaunch reconcile)
    /// cover the common paths, but a transport-death re-stage deliberately
    /// does NOT wake the drain — with the transport still down that would
    /// spin submit→fail→re-stage at event-loop speed. This tick-driven drain
    /// retries on the gate-TTL cadence instead, and structurally closes any
    /// remaining wake-site gap (idle active session + staged prompt always
    /// flows within a tick). O(1) when there is nothing to do.
    /// task-stuck-run-state-watchdog: the incident's "phantom InProgress"
    /// shape — the run-state says a turn is active, but nothing local backs
    /// it: no live reply, no pre-token marker for our own submit, no staged
    /// gate. `Blocked` is excluded on purpose (an approval/question wait is a
    /// live turn no matter how long it sits).
    pub fn phantom_in_progress(&self, session_id: &SessionKey) -> bool {
        if !matches!(
            self.state.run_state,
            crate::model::SessionRunState::InProgress
        ) {
            return false;
        }
        if !self
            .state
            .active_session()
            .is_some_and(|session| &session.id == session_id)
        {
            return false;
        }
        if self.state.active_turn().is_some() {
            return false;
        }
        if self
            .state
            .pre_token_turns
            .get(session_id)
            .is_some_and(|armed| armed.elapsed() < crate::model::PRE_TOKEN_TURN_TTL)
        {
            return false;
        }
        if self.state.staged_submit_in_flight.contains_key(session_id) {
            return false;
        }
        true
    }

    /// The active session is in the phantom InProgress shape (event-loop
    /// convenience over [`Self::phantom_in_progress`]).
    pub fn active_session_phantom_in_progress(&self) -> bool {
        self.state
            .active_session()
            .map(|session| session.id.clone())
            .is_some_and(|session_id| self.phantom_in_progress(&session_id))
    }

    /// Turn-scoped server terminal evidence for a phantom session: the most
    /// recent turn the server started (`last_started_turn`) has reached its
    /// terminal (tombstoned in `completed_turns`) and nothing started since.
    /// A session with no known started turn has no evidence.
    fn phantom_terminal_evidence(&self, session_id: &SessionKey) -> bool {
        self.state
            .last_started_turn
            .get(session_id)
            .is_some_and(|turn_id| self.state.is_turn_completed(session_id, turn_id))
    }

    /// Reset a phantom InProgress session to Idle and drain its queue. Shared
    /// by the tick watchdog (evidence path), the hydrate applier (all-terminal
    /// turns) and the Esc exit (task-esc-reconciles-phantom-turn). Returns the
    /// staged submit to send, if any. Never called without evidence or an
    /// explicit user action — see the callers.
    pub(crate) fn reset_phantom_run_state(
        &mut self,
        session_id: &SessionKey,
        status: String,
    ) -> Option<AppUiCommand> {
        self.state.phantom_probe_sent.remove(session_id);
        self.state.pre_token_turns.remove(session_id);
        self.state.set_run_state_idle();
        let command = self.submit_next_pending_if_idle();
        // The reason for the reset outranks the drain's generic "submitted
        // staged message" line — the user needs to know WHY the chip flipped.
        self.state.status = status;
        command
    }

    /// task-esc-reconciles-phantom-turn: Esc/Ctrl+C while the active session
    /// is phantom InProgress. Returns `Some(command)` when the phantom path
    /// handled the key (the inner `Option` is the command to send, if any);
    /// `None` when the session is not phantom and the caller should fall back
    /// to today's "no active turn" report.
    ///
    /// Order: server terminal evidence → reset + drain; no evidence and
    /// `session/hydrate` advertised and not yet probed this episode → probe;
    /// otherwise (probe already sent, or no hydrate) the user's explicit
    /// request is the decision → reset + drain. The tick watchdog never takes
    /// that last step on its own.
    fn reconcile_phantom_on_user_interrupt(&mut self) -> Option<Option<AppUiCommand>> {
        let session_id = self
            .state
            .active_session()
            .map(|session| session.id.clone())?;
        if !self.phantom_in_progress(&session_id) {
            return None;
        }
        if self.phantom_terminal_evidence(&session_id) {
            let status = t!("status.phantom_turn_reconciled").into_owned();
            return Some(self.reset_phantom_run_state(&session_id, status));
        }
        if !self.state.phantom_probe_sent.contains(&session_id)
            && let Some(command) = self.hydrate_session_state_command(&session_id)
        {
            self.state.phantom_probe_sent.insert(session_id);
            self.state.status = t!("status.phantom_turn_probing").into_owned();
            return Some(Some(command));
        }
        let status = t!("status.phantom_turn_reset_by_user").into_owned();
        Some(self.reset_phantom_run_state(&session_id, status))
    }

    /// Tick-driven phantom-state watchdog (task-stuck-run-state-watchdog).
    /// Acts only once the phantom shape has persisted for
    /// [`PHANTOM_RUN_STATE_PROBE_SECS`]:
    /// * server terminal evidence present → reset + drain (command goes to the
    ///   follow-up queue, sent by the event loop this tick);
    /// * no evidence, `session/hydrate` advertised → ONE probe per episode; the
    ///   hydrate applier resets on an all-terminal `turns` answer;
    /// * no evidence, no hydrate → status hint only. Elapsed time alone never
    ///   flips the state.
    ///
    /// Returns true when it changed anything visible.
    pub fn reconcile_phantom_run_state(&mut self, _now: std::time::Instant) -> bool {
        let Some(session_id) = self
            .state
            .active_session()
            .map(|session| session.id.clone())
        else {
            return false;
        };
        if !self.phantom_in_progress(&session_id) {
            // Episode over (a turn is genuinely live, or we're idle): the next
            // phantom episode earns its own probe.
            self.state.phantom_probe_sent.remove(&session_id);
            return false;
        }
        let elapsed = self.state.run_state_elapsed_secs().unwrap_or(0);
        if elapsed < PHANTOM_RUN_STATE_PROBE_SECS {
            return false;
        }
        if self.phantom_terminal_evidence(&session_id) {
            let status = t!("status.phantom_turn_reconciled").into_owned();
            if let Some(command) = self.reset_phantom_run_state(&session_id, status) {
                self.state.enqueue_autonomy_hydration(command);
            }
            return true;
        }
        if self.state.phantom_probe_sent.contains(&session_id) {
            return false;
        }
        if let Some(command) = self.hydrate_session_state_command(&session_id) {
            self.state.phantom_probe_sent.insert(session_id.clone());
            self.state.enqueue_autonomy_hydration(command);
            self.state.status = t!("status.phantom_turn_probing").into_owned();
            return true;
        }
        // No evidence and no way to ask: surface the contradiction so the
        // user can Esc (task-esc-reconciles-phantom-turn), but do not guess.
        let hint = t!("status.phantom_turn_hint").into_owned();
        if self.state.status != hint {
            self.state.status = hint;
            return true;
        }
        false
    }

    pub fn drain_staged_backstop(&mut self) -> bool {
        if let Some(command) = self.submit_next_pending_if_idle() {
            self.state.enqueue_autonomy_hydration(command);
            return true;
        }
        false
    }

    /// The currently peeked sub-agent, if the main pane is showing one. Both
    /// terminal-chip prune paths protect it — yanking the pane out from under
    /// the user mid-read would be hostile; it goes on the next sweep/submit
    /// after they tab away.
    fn peeked_agent_id(&self) -> Option<String> {
        match &self.state.chat_view {
            crate::model::ChatViewTarget::Agent(id) => Some(id.clone()),
            _ => None,
        }
    }

    /// Tick-driven linger sweep for the agent strip: a finished/failed/
    /// interrupted sub-agent chip stays readable for
    /// [`AGENT_TERMINAL_LINGER`], then leaves the strip (roster + output/
    /// artifact caches). Stamps are LOCAL `Instant`s recorded lazily here the
    /// first time an agent is observed terminal — never the server's
    /// `updated_at_ms` (remote clock skew) — and self-heal: a stamp is dropped
    /// when its agent resurrects or vanishes. Returns true when anything was
    /// pruned (the caller marks the frame dirty).
    pub fn sweep_terminal_agents(&mut self, now: std::time::Instant) -> bool {
        let protect = self.peeked_agent_id();
        let mut to_prune: Vec<(SessionKey, Vec<String>)> = Vec::new();
        for autonomy in &mut self.state.session_autonomy {
            let agents = &autonomy.agents;
            autonomy.terminal_seen.retain(|(agent_id, _)| {
                agents.iter().any(|agent| {
                    agent.agent_id == *agent_id
                        && crate::model::agent_status_is_terminal(&agent.status)
                })
            });
            for agent in &autonomy.agents {
                if crate::model::agent_status_is_terminal(&agent.status)
                    && !autonomy
                        .terminal_seen
                        .iter()
                        .any(|(agent_id, _)| agent_id == &agent.agent_id)
                {
                    autonomy.terminal_seen.push((agent.agent_id.clone(), now));
                }
            }
            let expired: Vec<String> = autonomy
                .terminal_seen
                .iter()
                .filter(|(agent_id, seen)| {
                    now.duration_since(*seen) >= AGENT_TERMINAL_LINGER
                        && protect.as_deref() != Some(agent_id.as_str())
                        // Agent Dock unread (#323): a result nobody looked at
                        // must not silently vanish on the timer. Peeking it
                        // clears the badge (and the peek itself protects it);
                        // once seen and tabbed away, the normal linger prune
                        // applies — and the next submit prunes regardless.
                        && !autonomy.unseen.iter().any(|id| id == agent_id)
                })
                .map(|(agent_id, _)| agent_id.clone())
                .collect();
            if !expired.is_empty() {
                to_prune.push((autonomy.session_id.clone(), expired));
            }
        }
        let mut pruned = false;
        for (session_id, agent_ids) in to_prune {
            pruned |= self
                .state
                .prune_session_agents_by_ids(&session_id, &agent_ids);
        }
        pruned
    }

    /// Tick-driven timeout for the staged provider RPCs: when Test/Save/Fetch
    /// stays pending past [`PROVIDER_PENDING_TIMEOUT`] with no response (lost
    /// frame, hung provider, silently dropped request), clear the flag so the
    /// staged surface un-freezes. The stamp is LOCAL and owned entirely by
    /// this sweep — recorded the first tick the pending flag is observed,
    /// dropped whenever the flag clears through any normal path (result,
    /// error attribution). Returns true when it cleared a stuck flag.
    pub fn sweep_provider_pending(&mut self, now: std::time::Instant) -> bool {
        if self.state.onboarding.provider_pending.is_none() {
            self.state.onboarding.provider_pending_since = None;
            return false;
        }
        let since = *self
            .state
            .onboarding
            .provider_pending_since
            .get_or_insert(now);
        if now.duration_since(since) < PROVIDER_PENDING_TIMEOUT {
            return false;
        }
        self.state.onboarding.provider_pending = None;
        self.state.onboarding.provider_pending_since = None;
        self.state.onboarding.pending_research_lane_key = None;
        self.state.onboarding.last_message =
            Some(t!("status.provider_request_timeout").into_owned());
        self.state.status = t!("status.provider_request_timeout").into_owned();
        self.refresh_active_menu_if_open();
        true
    }

    /// A new submit means the user moved on: drop the submitting session's
    /// terminal sub-agent chips immediately instead of waiting out the linger
    /// sweep. Running agents and the currently peeked one are untouched.
    fn prune_terminal_agents_on_submit(&mut self, session_id: &SessionKey) {
        let protect = self.peeked_agent_id();
        let Some(autonomy) = self
            .state
            .session_autonomy
            .iter()
            .find(|autonomy| &autonomy.session_id == session_id)
        else {
            return;
        };
        let agent_ids: Vec<String> = autonomy
            .agents
            .iter()
            .filter(|agent| crate::model::agent_status_is_terminal(&agent.status))
            .filter(|agent| protect.as_deref() != Some(agent.agent_id.as_str()))
            .map(|agent| agent.agent_id.clone())
            .collect();
        self.state
            .prune_session_agents_by_ids(session_id, &agent_ids);
    }

    /// The stdio transport relaunched its `serve --stdio` child. The new
    /// process has no in-flight turns, so any `live_reply` still latched
    /// belongs to the dead child and its terminal event will never arrive.
    /// Fail each latched turn through the normal turn-error path — that
    /// preserves the partially streamed text on a failure card, releases the
    /// staged-submit FIFO gate, and marks the turn terminal so a late delta
    /// cannot resurrect it — then wake the staged drain so queued prompts
    /// flow to the new child instead of wedging forever.
    pub fn reconcile_after_backend_relaunch(&mut self) -> Option<AppUiCommand> {
        // The old child's whole-job orchestration signals died with it. The
        // NEW child never knew these sessions, so it will never emit their
        // terminal `active:false` — a stale entry would pin the "Working"
        // indicator forever (its only other clears are a live-turn interrupt
        // or that terminal event). Drop them all; the new child's first
        // orchestration tick re-asserts any session that is genuinely active.
        self.state.orchestration.clear();
        self.state.session_retry.clear();
        // OUTER_LOOP_REVIEW #12: in-flight `session/hydrate` requests died with
        // the old child (its transport is gone), so their markers must not
        // suppress the re-hydration the new child's `session/opened` triggers.
        self.state.hydrate_in_flight.clear();
        self.state.phantom_probe_sent.clear();
        self.state.unhealthy_cursors.clear();
        self.state.live_compaction.clear();
        // Preserve segment/reasoning metadata for turns already latched under
        // the CURRENT connection epoch (replacement child resumed a turn before
        // `BackendRelaunched` landed), and drop only dead-epoch entries after
        // dead-turn failure handlers below consume what they need.
        let current_epoch_live_turns: std::collections::HashSet<(SessionKey, TurnId)> = self
            .state
            .sessions
            .iter()
            .filter(|session| {
                !self
                    .state
                    .live_reply_latched_under_dead_connection(&session.id)
            })
            .filter_map(|session| {
                session
                    .live_reply
                    .as_ref()
                    .map(|live| (session.id.clone(), live.turn_id.clone()))
            })
            .collect();
        self.state.bump_messages_revision();
        // Model catalogs describe the dead process's startup-pinned profile.
        // Drop them now; the reopened session/status establishes the effective
        // model and `/model` refetches the replacement process's choices.
        self.state.session_model_catalogs.clear();
        // Optimistic-idle interrupt bookkeeping dies with the old child for the
        // same reason: the NEW child never knew these turns and will never emit
        // their terminals, so a marker for a turn that never latched a
        // `live_reply` (the loop below only reconciles latched ones) would pin
        // the freeze forever. Both maps are cleared together so they can never
        // drift apart.
        self.state.interrupted_turns.clear();
        self.state.interrupt_dropped_output.clear();
        // The old child's spawned sub-agents died with it too. The NEW child
        // will never emit their terminal `agent/updated`, so keeping the
        // roster would pin dead chips on "running"/"spawned" forever (the
        // roster is upsert-only — nothing else removes entries). Drop it and
        // the per-agent streamed-output caches; the `session/opened`
        // re-hydration fetches a fresh `agent/list` from the new child, which
        // re-adds anything genuinely alive. Then normalize the chat view so a
        // peeked dead-agent pane falls back to Main instead of a blank pane.
        for autonomy in &mut self.state.session_autonomy {
            autonomy.agents.clear();
            autonomy.agent_outputs.clear();
            autonomy.agent_artifacts.clear();
            autonomy.terminal_seen.clear();
        }
        self.state.normalize_chat_view();
        let latched: Vec<(octos_core::SessionKey, TurnId)> = self
            .state
            .sessions
            .iter()
            // Only latches from BEFORE the replacement child connected belong
            // to the dead process. A turn the NEW child started itself — a
            // resumed durable continuation whose process-wide `turn/started`
            // preceded the scoped open — is alive: its deltas and terminal are
            // still coming, and failing it here would tombstone a live turn
            // (dropped deltas, an unconsumed terminal, a phantom Working chip).
            .filter(|session| {
                self.state
                    .live_reply_latched_under_dead_connection(&session.id)
            })
            .filter_map(|session| {
                session
                    .live_reply
                    .as_ref()
                    .map(|live_reply| (session.id.clone(), live_reply.turn_id.clone()))
            })
            .collect();
        // In-flight `turn/start` submits died with the old child too. RE-STAGE
        // their prompts (P2 tri-repo #246: the queue is the only path back to
        // the NEW child — these turns never latched a live_reply, so the
        // failure cards below cannot cover them) and DROP the gates entirely
        // (no backoff marker): the fresh child's transport is healthy by
        // construction, so the drain at the end resubmits immediately.
        let dead_gates: Vec<(SessionKey, StagedSubmitGate)> =
            self.state.staged_submit_in_flight.drain().collect();
        for (session_id, gate) in dead_gates {
            self.restage_dead_staged_submit(&session_id, gate);
        }
        let mut follow_up = None;
        for (session_id, turn_id) in latched {
            // An approval modal for the dead turn will never receive its
            // cancellation event from the new child — clear it here.
            if self.state.approval.as_ref().is_some_and(|approval| {
                approval.session_id == session_id && approval.turn_id == turn_id
            }) {
                self.state.approval = None;
            }
            let command = self.fail_live_reply(TurnErrorEvent {
                token_usage: None,
                partial_result: None,
                session_id,
                topic: None,
                turn_id,
                code: "backend_relaunched".to_owned(),
                message: t!("status.backend_relaunched_turn_lost").into_owned(),
            });
            follow_up = follow_up.or(command);
        }
        // A turn that died between submit and its first latched delta left
        // run_state in-progress with nothing above to fail it — settle the
        // chip so the status bar cannot read "Working" against a dead child.
        // ONLY when the reconcile produced no replacement work: a follow-up
        // command (auto-retry / restaged resubmit from fail_live_reply) has
        // already re-armed the run state for a prompt genuinely in flight,
        // and settling here would clobber it (codex P2). The or_else drain
        // below arms its own run state inside start_prompt_turn, so settling
        // before it is safe — an idle chip is exactly what lets it drain.
        if follow_up.is_none()
            && self.state.run_state.is_active()
            && self.state.active_turn().is_none()
        {
            self.state.set_run_state_idle();
        }
        self.state
            .v2_live_assistant_segments
            .retain(|key, _| current_epoch_live_turns.contains(key));
        self.state
            .live_reply_segment_boundaries
            .retain(|key, _| current_epoch_live_turns.contains(key));
        self.state
            .live_reasoning
            .retain(|key, _| current_epoch_live_turns.contains(key));
        follow_up.or_else(|| self.submit_next_pending_if_idle())
    }

    /// True when `session_id` is the ACTIVE (selected) session — the only
    /// session whose events may drive the GLOBAL run-state chip and the
    /// transcript scroll offset. Background sessions' events still update
    /// their own session's transcript and bookkeeping, but must not repaint
    /// state the user is looking at for a different session (P2 tri-repo
    /// #246: run_state/scroll bleed after a fast mid-turn switch). Switch
    /// paths re-derive the chip via `refresh_run_state_from_selection`, so
    /// gating here cannot strand a stale chip when the user switches INTO a
    /// streaming session.
    fn event_targets_active_session(&self, session_id: &SessionKey) -> bool {
        self.state
            .active_session()
            .is_some_and(|session| &session.id == session_id)
    }

    fn find_session_mut(
        &mut self,
        session_id: &octos_core::SessionKey,
    ) -> Option<&mut SessionView> {
        self.state
            .sessions
            .iter_mut()
            .find(|session| &session.id == session_id)
    }

    fn find_session(&self, session_id: &octos_core::SessionKey) -> Option<&SessionView> {
        self.state
            .sessions
            .iter()
            .find(|session| &session.id == session_id)
    }

    /// Before binding a fresh `live_reply` for `new_turn`, commit any currently
    /// bound live_reply that belongs to a DIFFERENT turn. This is the
    /// turn-switch boundary for the lazy-bind path: when a session's turns run
    /// sequentially (an original user turn followed by server-initiated
    /// master-continuation turns), each turn must produce its OWN assistant
    /// message — the prior turn's accumulated answer is neither lost nor merged
    /// into the next turn. A prior turn that streamed NO text is dropped
    /// silently (its eventual `TurnCompleted`, if any, is handled by the
    /// fallback path); we only persist a prior turn that actually produced a
    /// visible answer.
    ///
    /// Activity vs. assistant-message decision (DO-NOT-SHIP #2): the assistant
    /// MESSAGE and the tool ACTIVITY are two independent artifacts. A
    /// switch-dropped EMPTY continuation turn produces NO assistant message and
    /// NO "did not receive a final assistant answer" fallback card by design (it
    /// was superseded by `new_turn`). But its tool activity must NOT be lost: we
    /// capture it into `turn_activity_logs` (the chip source) on BOTH the
    /// non-empty and the empty-drop path, identically to the live commit path.
    /// `capture_completed_turn_activity` archives the turn's items out of the
    /// live `activity` flow (which is filtered to the *active* turn, so once
    /// `new_turn` is live the prior turn's items would otherwise be orphaned —
    /// invisible — until a late terminal that, being a no-op for a marked turn,
    /// never captures them). Capturing here keeps the dropped-empty turn's
    /// activity chip visible without re-introducing the false-completion card.
    fn commit_pending_live_reply_for_turn_switch(
        &mut self,
        session_id: &octos_core::SessionKey,
        new_turn: &TurnId,
    ) {
        let prior_turn = match self.find_session(session_id).and_then(|session| {
            session
                .live_reply
                .as_ref()
                .filter(|live_reply| &live_reply.turn_id != new_turn)
                .map(|live_reply| live_reply.turn_id.clone())
        }) {
            Some(turn_id) => turn_id,
            None => return,
        };
        // The switch finalizes the prior turn here (committed if non-empty,
        // dropped if empty). Record it so its OWN late `TurnCompleted`/
        // `TurnError` — which may still arrive on an out-of-order stream — is
        // recognized as already-handled and no-ops instead of emitting a false
        // fallback card or mishandling the dropped-empty case.
        self.state
            .mark_turn_finalized_by_switch(session_id, &prior_turn);
        // A successor turn is becoming this session's live turn — through
        // `TurnStarted` OR a delta-first lazy bind whose TurnStarted was never
        // delivered (codex round-3 P1). Either way the prior turn's pending
        // interrupt-restore is superseded: its late terminal must not fill
        // the composer while the successor streams (that would re-block the
        // `/` popup, the exact bug the deferral exists to prevent).
        self.state
            .pending_interrupt_restores
            .retain(|pending| pending.session_id != *session_id || pending.turn_id == *new_turn);
        // The switch finalizes the prior turn WITHOUT a terminal — a
        // compaction block owned by that turn would otherwise strand (its
        // completed may also have been missed, and later terminals carry
        // the NEW turn's id).
        if self
            .state
            .live_compaction
            .get(session_id)
            .is_some_and(|live| {
                live.turn_id.is_none() || live.turn_id.as_ref() == Some(&prior_turn)
            })
        {
            self.state.live_compaction.remove(session_id);
        }
        self.discard_whitespace_only_native_segment(session_id, &prior_turn);
        self.state
            .clear_live_reply_segment_boundaries(session_id, &prior_turn);
        self.state
            .v2_live_assistant_segments
            .remove(&(session_id.clone(), prior_turn.clone()));
        self.state
            .assistant_projection_lanes
            .remove(&(session_id.clone(), prior_turn.clone()));
        // The prior turn's streamed reasoning commits with its message below (or is
        // dropped with an empty turn); either way it must leave the accumulator,
        // since this switch finalizes the turn and its own late TurnCompleted
        // early-returns without draining it (otherwise reasoning is lost + stale).
        let prior_reasoning = self
            .state
            .live_reasoning
            .remove(&(session_id.clone(), prior_turn.clone()))
            .filter(|reasoning| !reasoning.trim().is_empty());
        let complete_live_plan = self.turn_had_completion_activity(&prior_turn);
        let follow_tail = self.state.transcript_scroll == 0;
        let mut committed = false;
        if let Some(session) = self.find_session_mut(session_id) {
            // Drop a prior turn that streamed NO visible text: its eventual
            // terminal event (if it arrives) handles the empty/fallback case;
            // only persist a prior turn that produced a real answer.
            if let Some(live_reply) = session
                .live_reply
                .take()
                .filter(|live_reply| !live_reply.text.trim().is_empty())
            {
                let text = finalize_live_reply_text(live_reply.text, complete_live_plan);
                let mut message =
                    Message::assistant_with_thread(text, ThreadId::new(prior_turn.0.to_string()));
                message.reasoning_content = prior_reasoning;
                session.messages.push(message);
                committed = true;
            }
        }
        // Capture the prior turn's tool activity on BOTH paths (committed
        // non-empty AND dropped empty) so a switch-dropped empty turn's chip
        // stays visible — see the method doc. This is a no-op when the turn ran
        // no activity (`capture_completed_turn_activity` returns early), so the
        // genuinely-empty no-activity case is unaffected.
        self.state
            .capture_completed_turn_activity(session_id, &prior_turn);
        // Scroll belongs to the ACTIVE transcript: a turn-switch commit for a
        // BACKGROUND session (continuation delta / TurnStarted arriving while
        // another session is selected) lands in that session's own transcript
        // and must not move the active read position (P2 tri-repo #246 fold).
        if committed && self.event_targets_active_session(session_id) {
            if follow_tail {
                self.state.scroll_transcript_to_latest();
            } else {
                self.state.preserve_transcript_position_after_append(3);
            }
        }
    }

    fn turn_error_fallback_message(&self, turn_id: &TurnId, code: &str, message: &str) -> String {
        // Spec task-quota-exhausted-card: quota exhaustion is an expected
        // resource state, not a crash — render the friendly card (provider
        // chip + top-up link + next actions) instead of the raw error dump.
        if let Some(quota) = classify_quota_failure(code, message) {
            let provider = quota
                .provider_model
                .unwrap_or_else(|| t!("status.quota_card_provider_unknown").into_owned());
            let link = quota.link.map(|url| format!("  {url}")).unwrap_or_default();
            return t!("status.quota_card", provider = provider, link = link).into_owned();
        }
        let summary = self.summarize_turn_activity(turn_id);
        let failed = format_limited_list(&summary.failures, &t!("status.summary_none_recorded"));
        t!(
            "status.summary_failed",
            code = code,
            message = message,
            count = summary.action_count,
            failed = failed,
        )
        .into_owned()
    }

    fn summarize_turn_activity(&self, turn_id: &TurnId) -> TurnActivitySummary {
        let mut summary = TurnActivitySummary::default();
        // Count from where the turn's items actually live. A switch-finalized
        // turn has ALREADY had `capture_completed_turn_activity` move its items
        // out of the live `state.activity` into `turn_activity_logs`, so the
        // live set is empty for it — summarizing live would report "0 action(s)"
        // for a turn that genuinely ran N. Prefer the archived log when present;
        // otherwise fall back to live activity (the normal in-turn path, whose
        // items have NOT yet been archived, is therefore unchanged).
        let archived = self
            .state
            .turn_activity_logs
            .iter()
            .find(|log| &log.turn_id == turn_id);
        let items: &[ActivityItem] = match archived {
            Some(log) => &log.items,
            None => &self.state.activity,
        };
        for activity in items
            .iter()
            .filter(|activity| activity.turn_id.as_ref() == Some(turn_id))
        {
            match activity.kind {
                ActivityKind::Tool => {
                    summary.action_count += 1;
                    let detail = activity
                        .detail
                        .as_deref()
                        .filter(|detail| !detail.trim().is_empty())
                        .unwrap_or(activity.title.as_str());
                    if activity.success == Some(false) || activity.status == "failed" {
                        push_unique_summary(&mut summary.failures, compact_first_line(detail, 96));
                    }
                }
                ActivityKind::Progress
                | ActivityKind::Report
                | ActivityKind::Approval
                | ActivityKind::Warning
                | ActivityKind::Error => {}
            }
        }
        summary
    }

    fn turn_had_completion_activity(
        &self,
        turn_id: &octos_ui_protocol::ui_protocol::TurnId,
    ) -> bool {
        self.state.activity.iter().any(|activity| {
            activity.turn_id.as_ref() == Some(turn_id)
                && match activity.kind {
                    ActivityKind::Tool => {
                        activity.status == "complete" && activity.success != Some(false)
                    }
                    ActivityKind::Progress => {
                        activity.title
                            == octos_ui_protocol::ui_protocol::progress_kinds::FILE_MUTATION
                            || activity
                                .detail
                                .as_deref()
                                .is_some_and(|detail| detail.contains("diff preview ready"))
                    }
                    ActivityKind::Report
                    | ActivityKind::Approval
                    | ActivityKind::Warning
                    | ActivityKind::Error => false,
                }
        })
    }

    /// Clear the pending approval modal when it matches `approval_id`.
    /// Returns the cleared approval's session so callers can gate the global
    /// run-state transition on it (a background session's approval resolving
    /// must not repaint the ACTIVE session's chip).
    fn clear_matching_approval(&mut self, approval_id: &ApprovalId) -> Option<SessionKey> {
        let matches = self
            .state
            .approval
            .as_ref()
            .is_some_and(|approval| &approval.approval_id == approval_id);
        if matches {
            return self
                .state
                .approval
                .take()
                .map(|approval| approval.session_id);
        }
        None
    }

    /// Phase-1 AskUserQuestion has no dedicated `user_question/cancelled`
    /// notification: a turn interrupt/error that terminates the paused turn is
    /// the cancellation signal (design §4.2). When a turn terminates we drop any
    /// pending picker bound to that turn so a stale question never wedges the UI.
    fn clear_question_for_turn(&mut self, session_id: &SessionKey, turn_id: &TurnId) -> bool {
        let matches =
            self.state.user_question.as_ref().is_some_and(|picker| {
                &picker.session_id == session_id && &picker.turn_id == turn_id
            });
        if matches {
            self.state.user_question = None;
        }
        matches
    }

    fn find_task_mut(
        &mut self,
        session_id: &octos_core::SessionKey,
        task_id: &TaskId,
    ) -> Option<&mut TaskView> {
        self.find_session_mut(session_id)?
            .tasks
            .iter_mut()
            .find(|task| &task.id == task_id)
    }
}

/// Display form of the directory a `!`-bang command runs in — the TUI process
/// cwd, which is exactly what the attached shell runner hands the child (same
/// process). Used to label the RUNNING chip; the completion event then carries
/// the authoritative cwd back from the runner.
fn local_shell_cwd_display() -> Option<String> {
    std::env::current_dir()
        .ok()
        .map(|path| path.display().to_string())
}

/// The one-line label for a `!`-bang activity card: the command plus the cwd
/// it runs in (#364 — the card must say WHERE the local command executed).
fn local_shell_card_detail(cmd: &str, cwd: Option<&str>) -> String {
    match cwd {
        Some(cwd) if !cwd.is_empty() => {
            format!("{cmd} · {}", t!("status.bang_cwd", cwd = cwd))
        }
        _ => cmd.to_string(),
    }
}

/// Compose the displayed result for a completed `!`-bang shell handoff:
/// completion note first, then any spawn/signal error. Empty data renders a
/// `(no output)` fallback so the chip still reads as complete rather than blank.
fn local_shell_output_preview(event: &crate::client_event::LocalShellResultEvent) -> String {
    let mut parts: Vec<&str> = Vec::new();
    if !event.stdout.is_empty() {
        parts.push(event.stdout.as_str());
    }
    if !event.stderr.is_empty() {
        parts.push(event.stderr.as_str());
    }
    if parts.is_empty() {
        return t!("status.bang_no_output").into_owned();
    }
    parts.join("\n")
}

fn slash_command_try_hint(ctx: &crate::menu::AvailabilityContext<'_>) -> String {
    let registry = CommandRegistry::with_core_commands();
    let names = registry
        .visible_commands(ctx)
        .iter()
        .take(3)
        .map(|visible| visible.command.slash_name())
        .collect::<Vec<_>>();
    match names.len() {
        0 => t!("status.hint_registered_command").into_owned(),
        1 => names[0].clone(),
        2 => format!("{} or {}", names[0], names[1]),
        _ => {
            let last = names.last().expect("non-empty command names");
            format!("{}, or {last}", names[..names.len() - 1].join(", "))
        }
    }
}

/// M22-E: extract a user-facing failure reason from a failed
/// provider mutation event (test or save). Prefers
/// `result.error.message` when the server provides structured
/// detail; falls back to the bare message otherwise. The reason
/// MUST NOT include the raw API key — `ProfileLlmMutationResult`
/// is already redacted by the server but we double-check here by
/// stripping any value that matches the staged secret.
fn provider_failure_reason(
    event: &ProfileLlmMutationClientEvent,
    staged_secret: Option<&crate::model::SecretString>,
) -> String {
    let raw = event
        .result
        .error
        .as_deref()
        .map(str::trim)
        .filter(|err| !err.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            event
                .result
                .message
                .as_deref()
                .map(str::trim)
                .filter(|msg| !msg.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| event.message.clone());
    // M22-E: belt-and-suspenders for the redaction contract.
    // Even though `ProfileLlmMutationResult` is server-redacted,
    // a misbehaving or future-regressing backend could echo the
    // staged key. Strip any literal match before storing.
    match staged_secret {
        Some(secret) if !secret.is_empty() => {
            let exposed = secret.expose_for_transport();
            if raw.contains(exposed) {
                raw.replace(exposed, "********")
            } else {
                raw
            }
        }
        _ => raw,
    }
}

/// M22-D: parse a `/onboard permissions <mode>` token into a typed
/// `PermissionProfileUpdate`. Accepted modes mirror the labels in
/// `permission_profile_items` so the onboarding step and the
/// `/permissions` menu speak the same vocabulary. Returns `Ok(None)`
/// when the user passed `clear`/`reset`/empty to drop the staged
/// choice.
fn parse_onboarding_permission_mode(
    raw: &str,
) -> Result<Option<octos_ui_protocol::ui_protocol::PermissionProfileUpdate>, String> {
    use octos_ui_protocol::ui_protocol::{
        PermissionNetworkPolicy, PermissionProfileMode, PermissionProfileUpdate,
    };
    let token = raw.trim().to_ascii_lowercase();
    if token.is_empty() || matches!(token.as_str(), "clear" | "reset" | "none") {
        return Ok(None);
    }
    let update = match token.as_str() {
        "default" => PermissionProfileUpdate {
            mode: Some(PermissionProfileMode::WorkspaceWrite),
            network: Some(PermissionNetworkPolicy::Deny),
            approval_policy: Some("on-request".into()),
        },
        "read-only" | "read_only" | "readonly" => PermissionProfileUpdate {
            mode: Some(PermissionProfileMode::ReadOnly),
            network: None,
            approval_policy: Some("on-request".into()),
        },
        "workspace-write" | "workspace_write" | "ws-write" => PermissionProfileUpdate {
            mode: Some(PermissionProfileMode::WorkspaceWrite),
            network: None,
            approval_policy: Some("on-request".into()),
        },
        "workspace-write-never" | "workspace_write_never" | "ws-write-never" => {
            PermissionProfileUpdate {
                mode: Some(PermissionProfileMode::WorkspaceWrite),
                network: Some(PermissionNetworkPolicy::Deny),
                approval_policy: Some("never".into()),
            }
        }
        "danger-full-access" | "danger_full_access" | "full-access" | "full_access" => {
            PermissionProfileUpdate {
                mode: Some(PermissionProfileMode::DangerFullAccess),
                network: Some(PermissionNetworkPolicy::Allow),
                approval_policy: Some("never".into()),
            }
        }
        other => {
            return Err(t!("status.unknown_permission_profile_mode", mode = other).into_owned());
        }
    };
    Ok(Some(update))
}

/// M22-D: compare a `PermissionProfileUpdate` against the server-
/// effective fields in a `RuntimePolicyStamp`. Returns a typed
/// mismatch reason when the server clamped or rejected the staged
/// choice, `None` when the stamp matches what the user asked for.
fn permission_profile_stamp_mismatch(
    staged: &octos_ui_protocol::ui_protocol::PermissionProfileUpdate,
    stamp: &crate::model::RuntimePolicyStamp,
) -> Option<String> {
    use octos_ui_protocol::ui_protocol::PermissionProfileMode;
    let mut mismatches: Vec<String> = Vec::new();
    if let Some(mode) = staged.mode {
        let expected = match mode {
            PermissionProfileMode::ReadOnly => "read_only",
            PermissionProfileMode::WorkspaceWrite => "workspace_write",
            PermissionProfileMode::DangerFullAccess => "danger_full_access",
        };
        let actual = stamp.permission_profile.as_deref().unwrap_or("");
        // Tolerate aliasing (server may publish kebab-case).
        let actual_normalized = actual.replace('-', "_");
        if !actual_normalized.eq_ignore_ascii_case(expected) {
            mismatches.push(format!(
                "permission_profile: staged {expected}, server effective {}",
                if actual.is_empty() { "(unset)" } else { actual }
            ));
        }
    }
    if let Some(approval) = staged.approval_policy.as_deref() {
        let actual = stamp.approval_policy.as_deref().unwrap_or("");
        let staged_norm = approval.replace('_', "-");
        let actual_norm = actual.replace('_', "-");
        if !actual_norm.eq_ignore_ascii_case(&staged_norm) {
            mismatches.push(format!(
                "approval_policy: staged {approval}, server effective {}",
                if actual.is_empty() { "(unset)" } else { actual }
            ));
        }
    }
    if let Some(network) = staged.network {
        // Backend publishes `allowed`/`blocked` (past-tense) in
        // the stamp, while the request shape uses `allow`/`deny`.
        // Accept both spellings so a correctly-applied policy
        // never reads as clamped.
        let expected_aliases: &[&str] = match network {
            octos_ui_protocol::ui_protocol::PermissionNetworkPolicy::Allow => {
                &["allow", "allowed", "network_allowed", "network-allowed"]
            }
            octos_ui_protocol::ui_protocol::PermissionNetworkPolicy::Deny => &[
                "deny",
                "denied",
                "blocked",
                "network_blocked",
                "network-blocked",
            ],
        };
        let actual = stamp.network.as_deref().unwrap_or("");
        if !actual.is_empty()
            && !expected_aliases
                .iter()
                .any(|alias| actual.eq_ignore_ascii_case(alias))
        {
            mismatches.push(format!(
                "network: staged {}, server effective {actual}",
                expected_aliases[0]
            ));
        }
    }
    if mismatches.is_empty() {
        None
    } else {
        Some(mismatches.join("; "))
    }
}

fn onboarding_pending_status(pending: OnboardingProviderPending) -> String {
    match pending {
        OnboardingProviderPending::Test => t!("status.provider_test_in_progress").into_owned(),
        OnboardingProviderPending::Save => t!("status.provider_save_in_progress").into_owned(),
    }
}

/// M22-B: structured error codes the backend may publish for a
/// failing `profile/local/create`. The transport layer surfaces these
/// via `AppUiError::code` (preferring `data.kind` over the numeric
/// JSON-RPC code) so the TUI can attribute them back to the profile
/// step. `apply_local_profile_error` maps each one to the offending
/// field and a typed recovery message.
fn is_local_create_error_code(code: &str) -> bool {
    matches!(
        code,
        "profile_local_collision"
            | "profile_local_unsupported"
            | "profile_local_invalid_name"
            | "profile_local_invalid_username"
            | "profile_local_invalid_email"
    )
}

fn split_first_word(input: &str) -> (&str, &str) {
    let input = input.trim();
    let Some(split_at) = input.find(char::is_whitespace) else {
        return (input, "");
    };
    let (head, rest) = input.split_at(split_at);
    (head, rest.trim_start())
}

fn non_empty_string(value: String) -> Option<String> {
    let value = value.trim().to_owned();
    (!value.is_empty()).then_some(value)
}

/// Resolve the workspace cwd to seed the onboarding candidate from at launch.
///
/// Precedence:
///   1. an explicit, non-empty `--cwd` (always wins, including remote launches
///      where the user named a server-side path on purpose);
///   2. otherwise — only for transport-local launches (stdio / `ws://localhost`),
///      gated by `allow_process_cwd_fallback` — the process working directory
///      via `process_cwd`.
///
/// Returns `None` when neither yields a non-empty path (e.g. a remote launch
/// with no `--cwd`), preserving the prior label/root-based behavior for
/// remote/WS workspaces whose root lives on the server. `process_cwd` is
/// injected so the fallback is deterministic under test.
fn resolve_launch_workspace_cwd(
    explicit: Option<String>,
    allow_process_cwd_fallback: bool,
    process_cwd: impl FnOnce() -> Option<String>,
) -> Option<String> {
    if let Some(explicit) = explicit {
        if !explicit.trim().is_empty() {
            return Some(explicit);
        }
    }
    if !allow_process_cwd_fallback {
        return None;
    }
    process_cwd().filter(|cwd| !cwd.trim().is_empty())
}

fn onboarding_workspace_cwd(value: &str) -> Option<String> {
    let value = value.trim();
    if let Some(command) = value.strip_prefix("stdio:") {
        return stdio_command_cwd(command);
    }
    if value.is_empty()
        || value.starts_with("ws://")
        || value.starts_with("wss://")
        || value == "stdio"
        || value == "unknown"
        || value == "not supplied"
    {
        None
    } else {
        Some(value.to_owned())
    }
}

fn stdio_command_cwd(command: &str) -> Option<String> {
    let parsed_parts = shlex::split(command);
    let fallback_parts;
    let parts = if let Some(parts) = parsed_parts.as_ref() {
        parts
    } else {
        fallback_parts = command
            .split_whitespace()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        &fallback_parts
    };
    let mut parts = parts.iter().map(String::as_str);
    while let Some(part) = parts.next() {
        if part == "--cwd" {
            return parts.next().and_then(|cwd| non_empty_string(cwd.into()));
        }
        if let Some(cwd) = part.strip_prefix("--cwd=") {
            return non_empty_string(cwd.into());
        }
    }
    None
}

fn onboarding_usage() -> String {
    t!("status.usage_onboard").into_owned()
}

fn login_usage() -> String {
    t!("status.usage_login").into_owned()
}

fn provider_usage() -> String {
    t!("status.usage_provider").into_owned()
}

fn skills_usage() -> String {
    t!("status.usage_skills").into_owned()
}

fn mcp_usage() -> String {
    t!("status.usage_mcp").into_owned()
}

fn tools_usage() -> String {
    t!("status.usage_tools").into_owned()
}

fn parse_single_name(input: &str, _usage: &str) -> Option<String> {
    let (name, trailing) = split_first_word(input);
    if name.is_empty() || !trailing.trim().is_empty() {
        return None;
    }
    non_empty_string(name.to_owned())
}

fn parse_name_and_json(input: &str, usage: String) -> Result<(String, Value), String> {
    let (name, rest) = split_first_word(input);
    let Some(name) = non_empty_string(name.to_owned()) else {
        return Err(usage);
    };
    let rest = rest.trim();
    let config = if rest.is_empty() {
        Value::Object(Default::default())
    } else {
        serde_json::from_str(rest).map_err(|err| format!("{usage}; invalid JSON: {err}"))?
    };
    Ok((name, config))
}

fn parse_skill_install_args(input: &str) -> Result<(String, Option<String>, bool), String> {
    let mut repo = None;
    let mut branch = None;
    let mut force = false;
    let mut parts = input.split_whitespace();

    while let Some(part) = parts.next() {
        if part == "--force" || part == "-f" {
            force = true;
        } else if part == "--branch" || part == "-b" {
            let Some(value) = parts
                .next()
                .and_then(|value| non_empty_string(value.to_owned()))
            else {
                return Err(t!("status.usage_skills_install").into_owned());
            };
            branch = Some(value);
        } else if let Some(value) = part.strip_prefix("--branch=") {
            let Some(value) = non_empty_string(value.to_owned()) else {
                return Err(t!("status.usage_skills_install").into_owned());
            };
            branch = Some(value);
        } else if part.starts_with('-') {
            return Err(t!("status.unknown_skills_install_flag", flag = part).into_owned());
        } else if repo.is_none() {
            repo = Some(part.to_owned());
        } else {
            return Err(t!("status.usage_skills_install").into_owned());
        }
    }

    let Some(repo) = repo.and_then(non_empty_string) else {
        return Err(t!("status.usage_skills_install").into_owned());
    };
    Ok((repo, branch, force))
}

fn active_menu_item_len(menu: Option<&MenuBuildResult>) -> usize {
    match menu {
        Some(MenuBuildResult::Ready(spec)) => spec.items.len(),
        Some(MenuBuildResult::Loading(_))
        | Some(MenuBuildResult::Unavailable(_))
        | Some(MenuBuildResult::Error(_))
        | None => 0,
    }
}

fn filter_menu_result_for_search(mut result: MenuBuildResult, query: &str) -> MenuBuildResult {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return result;
    }

    if let MenuBuildResult::Ready(spec) = &mut result
        && spec.searchable
    {
        let menu_id = spec.id.as_str();
        if menu_id == crate::menu::registry::MENU_FILE_PICKER {
            let (path_query, line_suffix) = crate::file_picker::parse_file_mention_query(trimmed);
            let mut scored: Vec<(i32, crate::menu::MenuItem)> = Vec::new();
            for mut item in std::mem::take(&mut spec.items) {
                if item.state.non_selectable || !item.is_enabled() {
                    continue;
                }
                let score = if path_query.is_empty() {
                    Some(0)
                } else {
                    crate::fuzzy::fuzzy_match(path_query, &item.label).map(|m| m.score)
                };
                if let Some(score) = score {
                    if let Some(suffix) = line_suffix
                        && let MenuAction::Local(LocalAction::InsertComposerText(ref mut text)) =
                            item.action
                    {
                        let base = text.trim_end();
                        *text = format!("{base}#{suffix} ");
                    }
                    scored.push((score, item));
                }
            }
            scored.sort_by(|a, b| {
                b.0.cmp(&a.0)
                    .then_with(|| a.1.label.len().cmp(&b.1.label.len()))
            });
            spec.items = scored.into_iter().map(|(_, item)| item).collect();
            return result;
        }
        if menu_id == crate::menu::registry::MENU_COMMAND_PALETTE {
            let mut scored: Vec<(i32, crate::menu::MenuItem)> = Vec::new();
            for item in std::mem::take(&mut spec.items) {
                let haystack = format!(
                    "{} {}",
                    item.label,
                    item.description.as_deref().unwrap_or_default()
                );
                if let Some(m) = crate::fuzzy::fuzzy_match(trimmed, &haystack) {
                    scored.push((m.score, item));
                }
            }
            scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.label.cmp(&b.1.label)));
            spec.items = scored.into_iter().map(|(_, item)| item).collect();
            return result;
        }

        let tokens = trimmed
            .split_whitespace()
            .map(str::to_ascii_lowercase)
            .filter(|token| !token.is_empty())
            .collect::<Vec<_>>();
        spec.items
            .retain(|item| menu_item_matches_search_tokens(item, &tokens));
    }
    result
}

fn menu_item_matches_search_tokens(item: &crate::menu::MenuItem, tokens: &[String]) -> bool {
    let haystack = format!(
        "{} {} {}",
        item.id,
        item.label,
        item.description.as_deref().unwrap_or_default()
    )
    .to_ascii_lowercase();
    tokens.iter().all(|token| haystack.contains(token))
}

/// Whether the menu item at `index` accepts navigation focus. Non-selectable
/// rows (dividers/headers) are rendered but skipped by Up/Down and inert on
/// Enter.
fn active_menu_index_selectable(menu: Option<&MenuBuildResult>, index: usize) -> bool {
    match menu {
        Some(MenuBuildResult::Ready(spec)) => spec
            .items
            .get(index)
            .map(|item| !item.state.non_selectable)
            .unwrap_or(true),
        _ => true,
    }
}

fn active_menu_selected_action(
    menu: &MenuBuildResult,
    selected_index: usize,
) -> Option<MenuAction> {
    match menu {
        MenuBuildResult::Ready(spec) => spec
            .items
            .get(selected_index)
            .filter(|item| item.is_enabled())
            .map(|item| item.action.clone()),
        MenuBuildResult::Loading(_)
        | MenuBuildResult::Unavailable(_)
        | MenuBuildResult::Error(_) => None,
    }
}

fn profile_llm_list_has_provider_state(result: &ProfileLlmListResult) -> bool {
    result.primary_provider().is_some() || !result.fallback_providers().is_empty()
}

#[derive(Default)]
struct TaskCounts {
    total: usize,
    pending: usize,
    running: usize,
    done: usize,
    failed: usize,
}

fn count_tasks(store: &Store) -> TaskCounts {
    let mut counts = TaskCounts::default();
    for task in store
        .state
        .sessions
        .iter()
        .flat_map(|session| session.tasks.iter())
    {
        counts.total += 1;
        match task_state_label(task.state) {
            "pending" => counts.pending += 1,
            "running" => counts.running += 1,
            "done" => counts.done += 1,
            "failed" | "cancelled" => counts.failed += 1,
            _ => {}
        }
    }
    counts
}

fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

enum HydratedProjection {
    Message(HydratedMessage),
    BackgroundChildCompleted {
        envelope: EnvelopeV2,
        message_seq: Option<u64>,
    },
}

impl HydratedProjection {
    fn message_order(&self) -> (bool, u64) {
        match self {
            Self::Message(message) => (false, message.seq),
            Self::BackgroundChildCompleted {
                message_seq: Some(seq),
                ..
            } => (false, *seq),
            // Without a matching canonical identity there is no comparable
            // message index. Retain these after the rows, in received order.
            Self::BackgroundChildCompleted {
                message_seq: None, ..
            } => (true, 0),
        }
    }
}

struct HydratedMessageProjection {
    messages: Vec<Message>,
    background_rows: std::collections::HashMap<String, crate::model::BackgroundCompletionRow>,
    turn_anchors: Vec<(TurnId, usize)>,
}

fn hydrated_user_turn_id(result: &SessionHydrateResult, row: &HydratedMessage) -> Option<TurnId> {
    if row.role != "user" || row.source.is_some() {
        return None;
    }
    let thread = row.thread_id.as_deref().filter(|id| !id.is_empty());
    let turns = result.turns.as_deref().unwrap_or_default();
    let mapped = turns
        .iter()
        .filter(|turn| thread.is_some() && turn.thread_id.as_deref() == thread)
        .map(|turn| turn.turn_id.clone())
        .collect::<std::collections::HashSet<_>>();
    if mapped.len() > 1 {
        return None;
    }
    let resolved = row
        .turn_id
        .clone()
        .or_else(|| mapped.iter().next().cloned())?;
    // Validate both directions after resolving either source. A unique
    // thread -> turn candidate is not proof if that same turn is also
    // attributed to a different thread elsewhere in this snapshot.
    if mapped.iter().any(|mapped| mapped != &resolved)
        || turns.iter().any(|turn| {
            turn.turn_id == resolved
                && thread.is_some()
                && turn
                    .thread_id
                    .as_deref()
                    .is_some_and(|owned| Some(owned) != thread)
        })
    {
        return None;
    }
    Some(resolved)
}

#[cfg(test)]
fn hydrated_projection_messages(
    result: &SessionHydrateResult,
    existing: &[Message],
) -> Option<Vec<Message>> {
    project_hydrated_messages(result, existing).map(|projection| projection.messages)
}

fn project_hydrated_messages(
    result: &SessionHydrateResult,
    existing: &[Message],
) -> Option<HydratedMessageProjection> {
    let rows = result.messages.as_ref()?;
    let envelopes = result.replayed_envelopes.as_deref().unwrap_or_default();
    let envelope_message_ids = envelopes
        .iter()
        .filter_map(|envelope| match &envelope.payload {
            PayloadV2::BackgroundChildCompleted { message_id, .. } if !message_id.is_empty() => {
                Some(message_id.clone())
            }
            _ => None,
        })
        .collect::<BTreeSet<_>>();
    let message_positions = rows
        .iter()
        .filter_map(|row| {
            row.message_id
                .as_deref()
                .filter(|id| !id.is_empty())
                .map(|id| (id, row.seq))
        })
        .collect::<std::collections::BTreeMap<_, _>>();

    let mut projections = rows
        .iter()
        .filter(|row| !hydrated_row_is_covered_by_envelope(row, &envelope_message_ids))
        .filter(|row| hydrated_row_is_displayable(row))
        .cloned()
        .map(HydratedProjection::Message)
        .collect::<Vec<_>>();
    let mut projected_background_ids = BTreeSet::new();
    projections.extend(
        envelopes
            .iter()
            .filter(|envelope| {
                matches!(
                    &envelope.payload,
                    PayloadV2::BackgroundChildCompleted { message_id, .. }
                        if message_id.is_empty() || projected_background_ids.insert(message_id.clone())
                )
            })
            .cloned()
            .map(|envelope| {
                let PayloadV2::BackgroundChildCompleted { message_id, .. } = &envelope.payload
                else {
                    unreachable!("only background-child envelopes are projected here")
                };
                // HydratedMessage.seq is a SESSION MESSAGE INDEX. Envelope.seq
                // is per-thread, and cursor.seq is a ledger event offset;
                // neither is comparable. Replace exactly the owned row at its
                // canonical position instead of moving a child seq=1 to T01.
                let message_seq = message_positions.get(message_id.as_str()).copied();
                HydratedProjection::BackgroundChildCompleted {
                    envelope,
                    message_seq,
                }
            }),
    );
    projections.sort_by_key(HydratedProjection::message_order);
    let mut messages = Vec::new();
    let mut background_rows = std::collections::HashMap::new();
    let mut turn_anchors = Vec::new();
    let mut projections = projections.into_iter().peekable();
    while let Some(projection) = projections.next() {
        let HydratedProjection::Message(row) = projection else {
            let HydratedProjection::BackgroundChildCompleted { envelope, .. } = projection else {
                unreachable!()
            };
            let message_id = match &envelope.payload {
                PayloadV2::BackgroundChildCompleted { message_id, .. } => message_id.clone(),
                _ => unreachable!(),
            };
            let message = background_child_completed_to_message(envelope);
            if !message_id.is_empty() {
                background_rows.insert(
                    message_id,
                    crate::model::BackgroundCompletionRow::new(messages.len(), &message),
                );
            }
            messages.push(message);
            continue;
        };
        if let Some(turn) = hydrated_user_turn_id(result, &row) {
            turn_anchors.push((turn, messages.len()));
        }
        let mut run = vec![hydrated_row_to_message(row.clone())];
        if row.source.as_deref() == Some("background")
            && let Some(id) = row.message_id.as_ref().filter(|id| !id.is_empty())
        {
            background_rows.insert(
                id.clone(),
                crate::model::BackgroundCompletionRow::new(messages.len(), &run[0]),
            );
        }
        if row.role == "assistant"
            && row.source.is_none()
            && row
                .thread_id
                .as_deref()
                .is_some_and(|thread| !thread.is_empty())
        {
            while projections.peek().is_some_and(|next| {
                matches!(next, HydratedProjection::Message(next)
                    if next.role == "assistant" && next.source.is_none()
                        && next.thread_id == row.thread_id && next.turn_id == row.turn_id)
            }) {
                let Some(HydratedProjection::Message(next)) = projections.next() else {
                    unreachable!()
                };
                run.push(hydrated_row_to_message(next));
            }
        }
        // Live completion commits one concatenated message per turn; canonical
        // history stores one row per model iteration. Preserve an already
        // rendered aggregate ONLY when the same identity at the same history
        // position is exactly accounted for by this whole canonical run. This
        // is structural reconciliation, not text dedupe: equal iterations are
        // retained, and user/steer, source/background and turn boundaries stop
        // the run. Fresh hydrates keep their own row layout and attachments.
        let aggregate_content: String =
            run.iter().map(|message| message.content.as_str()).collect();
        let matches_existing_aggregate = run.len() > 1
            && existing.get(messages.len()).is_some_and(|old| {
                old.role.as_str() == "assistant"
                    && old.thread_id == row.thread_id
                    && old.content == aggregate_content
            });
        if matches_existing_aggregate {
            let mut aggregate = run.remove(0);
            aggregate.content = aggregate_content;
            for next in run {
                aggregate.media.extend(next.media);
                if let Some(reasoning) = next.reasoning_content {
                    aggregate
                        .reasoning_content
                        .get_or_insert_default()
                        .push_str(&reasoning);
                }
            }
            messages.push(aggregate);
        } else {
            messages.extend(run);
        }
    }
    // Multiple user/steer rows for one owner do not identify an initiating
    // prompt by themselves. Stay unanchored rather than choosing latest text.
    let mut counts = std::collections::HashMap::new();
    for (turn, _) in &turn_anchors {
        *counts.entry(turn.clone()).or_insert(0usize) += 1;
    }
    turn_anchors.retain(|(turn, _)| counts[turn] == 1);
    Some(HydratedMessageProjection {
        messages,
        background_rows,
        turn_anchors,
    })
}

/// Compare the portion of hydrated history that may already be immutable in
/// terminal scrollback. Keep this aligned with the dialogue prefix hashes:
/// persistence/correlation/media metadata and reasoning are not part of the
/// immutable committed fingerprint, so they may differ across a reconnect
/// without forcing the user-visible transcript to be emitted again.
fn hydrated_history_preserves_rendered_prefix(existing: &[Message], incoming: &[Message]) -> bool {
    existing.len() <= incoming.len()
        && existing.iter().zip(incoming).all(|(left, right)| {
            left.role == right.role
                && left.content == right.content
                && left.tool_call_id == right.tool_call_id
        })
}

/// Whether a hydrated message row should render as a transcript bubble. The
/// live transcript only commits user + assistant *answer* messages; the
/// intermediate turn machinery — tool-result rows and tool-call-only assistant
/// rows (empty text) — is surfaced as activity chips, not chat bubbles. Hydrate
/// must match, otherwise a reconnect double-renders the turn (e.g. a tool's raw
/// output bubble AND the assistant's formatted answer — the "repeat" bug seen on
/// the mini5 soak: a tool turn went 2 live msgs -> 4 on reconnect).
fn hydrated_row_is_displayable(row: &HydratedMessage) -> bool {
    match row.role.as_str() {
        "tool" => false,
        "assistant" => !row.content.trim().is_empty(),
        _ => true,
    }
}

fn hydrated_row_is_covered_by_envelope(
    row: &HydratedMessage,
    envelope_message_ids: &BTreeSet<String>,
) -> bool {
    // Shared text, source, or thread is not ownership. In particular, do not
    // compare a message index with the envelope's unrelated per-thread seq.
    row.message_id
        .as_ref()
        .is_some_and(|id| envelope_message_ids.contains(id))
}

fn hydrated_row_to_message(row: HydratedMessage) -> Message {
    Message {
        role: hydrated_role(&row.role),
        content: crate::sanitize::strip_terminal_controls(&row.content).into_owned(),
        media: row.media,
        tool_calls: None,
        tool_call_id: None,
        // Persisted thinking text — mapping it here is what makes the
        // "· reasoning" block survive a client restart (the server surfaces
        // it on negotiated hydrates; older servers simply omit the field).
        reasoning_content: row
            .reasoning_content
            .map(|reasoning| crate::sanitize::strip_terminal_controls(&reasoning).into_owned()),
        client_message_id: row.client_message_id,
        thread_id: row.thread_id,
        timestamp: row.persisted_at,
        participant: None,
        source: None,
    }
}

fn background_child_completed_to_message(envelope: EnvelopeV2) -> Message {
    let EnvelopeV2 {
        thread_id, payload, ..
    } = envelope;
    let PayloadV2::BackgroundChildCompleted {
        content,
        media,
        persisted_at,
        ..
    } = payload
    else {
        unreachable!("only background-child envelopes are converted during hydrate")
    };
    let content = crate::sanitize::strip_terminal_controls(&content).into_owned();
    let mut message = Message::assistant_with_thread(content, ThreadId::new(thread_id));
    message.media = media;
    message.timestamp = persisted_at;
    message
}

fn hydrated_role(role: &str) -> MessageRole {
    match role {
        "user" => MessageRole::User,
        "assistant" => MessageRole::Assistant,
        "tool" => MessageRole::Tool,
        "system" => MessageRole::System,
        _ => MessageRole::System,
    }
}

fn context_lifecycle_state_from_ui(state: &UiContextState) -> crate::model::ContextLifecycleState {
    crate::model::ContextLifecycleState {
        session_id: state.session_id.clone(),
        thread_id: state.thread_id.clone(),
        generation: state.generation,
        transcript_hash: state.transcript_hash.clone(),
        item_count: state.item_count,
        token_estimate: state.token_estimate,
        recovery_state: state.recovery_state.clone(),
        last_checkpoint_id: state.last_checkpoint_id.clone(),
        last_compaction_id: state.last_compaction_id.clone(),
    }
}

fn tool_invocation_detail(tool_name: &str, arguments: &Value) -> Option<String> {
    fn str_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
        value
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
    }

    let detail = match tool_name {
        // Shell-family tools all run a command string: shell/exec/exec_command
        // carry it in `command`, the codex-style `bash` tool in `cmd` (falling
        // back to `command`). `str_field` skips empty fields, so
        // `{"cmd":"","command":…}` still falls back to the real command.
        name if crate::app::is_shell_family_tool(name) => str_field(arguments, "cmd")
            .or_else(|| str_field(arguments, "command"))?
            .to_string(),
        "read_file" => {
            let path = str_field(arguments, "path")?;
            let start = arguments.get("start_line").and_then(Value::as_u64);
            let end = arguments.get("end_line").and_then(Value::as_u64);
            match (start, end) {
                (Some(start), Some(end)) => format!("{path}:{start}-{end}"),
                (Some(start), None) => format!("{path}:{start}-"),
                _ => path.to_string(),
            }
        }
        "write_file" => {
            let path = str_field(arguments, "path").unwrap_or(".");
            let content = str_field(arguments, "content")
                .map(compact_preview)
                .unwrap_or_default();
            if content.is_empty() {
                path.to_string()
            } else {
                format!("{path} <= {content}")
            }
        }
        "edit_file" => {
            let path = str_field(arguments, "path").unwrap_or(".");
            let old = str_field(arguments, "old_string")
                .map(compact_preview)
                .unwrap_or_default();
            let new = str_field(arguments, "new_string")
                .map(compact_preview)
                .unwrap_or_default();
            format!("{path}: {old} -> {new}")
        }
        "diff_edit" => {
            let path = str_field(arguments, "path").unwrap_or(".");
            let diff = str_field(arguments, "diff")
                .map(compact_preview)
                .unwrap_or_default();
            if diff.is_empty() {
                path.to_string()
            } else {
                format!("{path} {diff}")
            }
        }
        "list_dir" => str_field(arguments, "path").unwrap_or(".").to_string(),
        "grep" | "grep_tool" => {
            let pattern = str_field(arguments, "pattern")
                .or_else(|| str_field(arguments, "query"))
                .unwrap_or("");
            let path = str_field(arguments, "path").unwrap_or(".");
            format!("{pattern} in {path}")
        }
        "glob" | "glob_tool" => str_field(arguments, "pattern")
            .or_else(|| str_field(arguments, "glob"))
            .unwrap_or("*")
            .to_string(),
        // spawn carries the delegated task text (not mode/limits) — show that,
        // never the raw `{"mode":…,"task":…}` JSON.
        "spawn" => str_field(arguments, "task")
            .or_else(|| str_field(arguments, "prompt"))?
            .to_string(),
        _ => serde_json::to_string(arguments).ok()?,
    };

    Some(detail)
}

fn tool_failure_recovery_hint(tool_name: &str, output_preview: Option<&str>) -> Option<String> {
    let output = output_preview?.to_ascii_lowercase();
    if output.contains("enotfound") && output.contains("registry.npmjs.org") {
        return Some(t!("status.recovery_npm_dns").into_owned());
    }

    if output.contains("command timed out") {
        return Some(t!("status.recovery_command_timeout").into_owned());
    }

    if output.contains("permission denied")
        || output.contains("operation not permitted")
        || output.contains("eacces")
    {
        return Some(t!("status.recovery_permission_blocked").into_owned());
    }

    if output.contains("could not resolve host")
        || output.contains("network is unreachable")
        || output.contains("network request")
        || output.contains("timeout")
    {
        return Some(t!("status.recovery_network_failed").into_owned());
    }

    if matches!(tool_name, "web_search" | "web_fetch" | "deep_search")
        && (output.contains("restricted") || output.contains("not configured"))
    {
        return Some(t!("status.recovery_search_restricted").into_owned());
    }

    None
}

fn compact_preview(value: &str) -> String {
    const MAX_CHARS: usize = 160;
    let mut preview = value
        .lines()
        .take(4)
        .collect::<Vec<_>>()
        .join("\\n")
        .trim()
        .to_string();
    if preview.chars().count() > MAX_CHARS {
        preview = preview.chars().take(MAX_CHARS).collect::<String>();
        preview.push_str("...");
    }
    preview
}

fn diff_hunk_context_prompt(context: &DiffHunkContext) -> String {
    let path = match &context.old_path {
        Some(old_path) if old_path != &context.path => format!("{old_path} -> {}", context.path),
        _ => context.path.clone(),
    };
    let mut text = t!(
        "status.diff_hunk_prompt",
        path = path,
        status = context.file_status,
        hunk = context.hunk_header
    )
    .into_owned();
    for line in &context.lines {
        text.push_str(diff_context_line_prefix(&line.kind));
        text.push_str(&line.content);
        text.push('\n');
    }
    text.push_str("```");
    text
}

fn diff_context_line_prefix(kind: &str) -> &'static str {
    match kind {
        "added" | "add" | "addition" => "+",
        "removed" | "delete" | "deleted" | "deletion" => "-",
        _ => " ",
    }
}

fn progress_status(event: &UiProgressEvent) -> String {
    let metadata = &event.metadata;
    if let Some(message) = metadata
        .message
        .as_deref()
        .filter(|message| !message.is_empty())
    {
        return message.to_owned();
    }

    if let Some(retry) = &metadata.retry {
        let attempt = retry
            .attempt
            .map(|attempt| attempt.to_string())
            .unwrap_or_else(|| "?".into());
        let max_attempts = retry
            .max_attempts
            .map(|max| format!("/{max}"))
            .unwrap_or_default();
        let reason = retry
            .reason
            .as_deref()
            .filter(|reason| !reason.is_empty())
            .unwrap_or("transient failure");
        return match retry.backoff_ms {
            Some(backoff_ms) => {
                format!("Retrying attempt {attempt}{max_attempts} after {backoff_ms}ms: {reason}")
            }
            None => format!("Retrying attempt {attempt}{max_attempts}: {reason}"),
        };
    }

    if let Some(file_mutation) = &metadata.file_mutation {
        return format!(
            "File mutation: {} {}",
            file_mutation.operation, file_mutation.path
        );
    }

    if let Some(token_cost) = &metadata.token_cost {
        if let Some(total_tokens) = token_cost.total_tokens {
            return format!("Token/cost update: {total_tokens} tokens");
        }
        return "Token/cost update".into();
    }

    if let Some(label) = metadata.label.as_deref().filter(|label| !label.is_empty()) {
        if let Some(detail) = metadata
            .detail
            .as_deref()
            .filter(|detail| !detail.is_empty())
        {
            return format!("{label}: {detail}");
        }
        return label.to_owned();
    }

    format!("Progress: {}", metadata.kind)
}

/// True when a progress event's metadata carries nothing but its `kind` —
/// i.e. `progress_status` would hit its `Progress: {kind}` fallback. The
/// status LINE only shows progress with user-facing content: a bare kind echo
/// ("Progress: thinking") next to the Working spinner is double narration.
/// The fallback string still titles activity-log rows for kinds that record
/// activity, so this gates only the status-line assignment. Mirrors the
/// branch order of [`progress_status`].
fn progress_metadata_is_bare_kind(
    metadata: &octos_ui_protocol::ui_protocol::UiProgressMetadata,
) -> bool {
    metadata.message.as_deref().is_none_or(str::is_empty)
        && metadata.retry.is_none()
        && metadata.file_mutation.is_none()
        && metadata.token_cost.is_none()
        && metadata.label.as_deref().is_none_or(str::is_empty)
}

fn is_noisy_progress_status(status: &str) -> bool {
    let normalized = status.trim().to_ascii_lowercase().replace([' ', '-'], "_");
    status.contains("[progress]")
        || normalized.contains("token/cost_update")
        || normalized.contains("token_cost_update")
        || normalized == "token_cost"
}

fn should_record_progress_activity(event: &UiProgressEvent) -> bool {
    let metadata = &event.metadata;
    if metadata.file_mutation.is_some() || metadata.retry.is_some() {
        return true;
    }

    !is_low_value_progress_metadata(metadata)
}

fn is_low_value_progress_metadata(
    metadata: &octos_ui_protocol::ui_protocol::UiProgressMetadata,
) -> bool {
    metadata.token_cost.is_some()
        || is_agent_step_telemetry(metadata)
        || is_low_value_progress_name(&metadata.kind)
        || metadata
            .label
            .as_deref()
            .is_some_and(is_low_value_progress_name)
}

/// Long-running Codex-style turns report live step/token/time telemetry as a
/// dedicated additive progress kind. Keep its message visible in the status
/// line, but do not turn every LLM step or private reflection checkpoint into
/// a counted Activity row.
fn is_agent_step_telemetry(metadata: &octos_ui_protocol::ui_protocol::UiProgressMetadata) -> bool {
    metadata.kind == "agent_progress"
}

fn is_low_value_progress_name(value: &str) -> bool {
    let normalized = value.trim().to_ascii_lowercase().replace([' ', '-'], "_");
    matches!(
        normalized.as_str(),
        // Persona spinner words (`progress/updated{kind:"status_word"}`,
        // octos-core progress_kinds::STATUS_WORD) belong in the status line, not
        // the activity log. The words themselves are dynamic (LLM-generated), so
        // filter on the stable `kind`, never the word — otherwise the chip counts
        // "Composing/Contemplating/…" as fake "active actions" with no real work.
        "status_word"
            | "thinking"
            | "response"
            | "stream_start"
            | "stream_end"
            | "token_cost"
            | "token_cost_update"
            | "cost_update"
            | "token_usage"
            | "token_usage_update"
            | "tokens"
            | "tool_started"
            | "tool_progress"
            | "tool_completed"
            | "turn_completed"
    )
}

#[cfg(test)]
#[path = "store/tests.rs"]
mod tests;

#[cfg(test)]
#[path = "store/activity_tests.rs"]
mod activity_line_width_tests;

//! OUP v2 (`octos-ui/v2`, Octos 3.0) wire-translation layer.
//!
//! Keeps OctosCode's internal model, store, and OUP v1 (`octos-ui/v1alpha1`)
//! transport path untouched while translating outbound requests, inbound
//! responses, and push notifications when connected to an Octos 3.0 server.

use std::collections::{BTreeMap, HashMap, VecDeque};

use chrono::{DateTime, Utc};
use eyre::{Result, WrapErr};
use octos_core::SessionKey;
use octos_ui_protocol::app_ui::{AppUiEvent, AppUiStatus};
use octos_ui_protocol::ui_protocol::{
    ApprovalAutoResolvedEvent, ApprovalCancelledEvent, ApprovalCommandDetails,
    ApprovalDecidedEvent, ApprovalDecision, ApprovalId, ApprovalRequestedEvent, ApprovalScopeEntry,
    ApprovalScopesListResult, ApprovalTypedDetails, EnvelopeTokenUsage, FileAttachedEvent,
    HydratedMessage, HydratedToolCall, HydratedTurn, InputItem, MessageDeltaEvent,
    PermissionNetworkPolicy, PermissionProfileListResult, PermissionProfileMode,
    PermissionProfileSelection, PermissionProfileSetResult, PlanItemStatus, PlanUpdatedEvent,
    PreviewId, ProgressUpdatedEvent, QuestionId, ReasoningDeltaEvent, ReasoningEffortLevel,
    ReplayLossyEvent, RpcRequest, SessionForkResult, SessionHydrateResult, SessionListResult,
    SessionOpenResult, SessionOpened, SessionRollbackResult, ToolCompletedEvent, ToolProgressEvent,
    ToolStartedEvent, TurnCompletedEvent, TurnErrorEvent, TurnId, TurnInterruptResult,
    TurnLifecycleState, TurnStartedEvent, TurnStateGetResult, UiCursor, UiNotification, UiPlanItem,
    UiPlanRecord, UiProgressMetadata, UiProtocolCapabilities, UiProtocolVersion, UserQuestion,
    UserQuestionAnswer, UserQuestionCancelledEvent, UserQuestionOption, UserQuestionRequestedEvent,
    WarningEvent, approval_kinds, methods,
};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::client_event::ClientEvent;
use crate::model::{
    APPUI_METHOD_CONFIG_CAPABILITIES_LIST, APPUI_METHOD_MCP_CONFIG_DELETE,
    APPUI_METHOD_MCP_CONFIG_LIST, APPUI_METHOD_MCP_CONFIG_SET_ENABLED,
    APPUI_METHOD_MCP_CONFIG_TEST, APPUI_METHOD_MCP_CONFIG_UPSERT, APPUI_METHOD_MCP_STATUS_LIST,
    APPUI_METHOD_PROFILE_SKILLS_INSTALL, APPUI_METHOD_PROFILE_SKILLS_LIST,
    APPUI_METHOD_PROFILE_SKILLS_REMOVE, AppUiCommand, ConfigCapabilitiesListResult, DiffPreview,
    DiffPreviewFile, DiffPreviewGetResult, DiffPreviewHunk, DiffPreviewLine, LlmRouteConfig,
    McpConfigEntry, McpConfigListResult, McpConfigMutationResult, McpStatus, McpStatusListResult,
    ModelSelectResult, ModelStatus, ProfileLocalCreateResult, ProfileSkillEntry,
    ProfileSkillsListResult, ProfileSkillsMutationResult, SessionStatusReadResult, ToolStatus,
    ToolStatusListResult,
};

pub(super) const UI_PROTOCOL_V2: &str = "octos-ui/v2";

/// Active wire protocol detected from `config/capabilities/list` (or
/// `client_hello` on v1 stdio servers).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum WireProtocol {
    #[default]
    Unknown,
    V1,
    V2,
}

/// Outbound translated OUP v2 JSON-RPC request plus pending metadata needed to
/// translate its inbound reply back to v1 shapes.
#[derive(Debug, Clone)]
pub(super) struct TranslatedRequest {
    pub(super) request: RpcRequest<Value>,
    pub(super) meta: Option<V2PendingMeta>,
}

/// Follow-up JSON-RPC request emitted internally when a single v1 RPC maps to
/// two sequential v2 RPCs (e.g. `session/rollback` followed by `session/hydrate`).
#[derive(Debug, Clone)]
pub(super) struct FollowUpRequest {
    pub(super) wire_method: String,
    pub(super) logical_method: String,
    pub(super) params: Value,
    pub(super) meta: V2PendingMeta,
}

/// Outcome of translating an inbound OUP v2 RPC response payload.
#[derive(Debug)]
pub(super) enum TranslatedResponse {
    /// Translated v1 JSON `result` ready for the normal response decoder.
    Value(Value),
    /// Response handled completely with no client event (e.g. `turn/start` ack).
    Silent,
    /// Multi-step translation requires sending an internal follow-up RPC first.
    FollowUp(FollowUpRequest),
}

/// Per-request context carried on `PendingRequest` while speaking OUP v2.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum V2PendingMeta {
    Capabilities,
    SessionOpen,
    SessionHydrate {
        session_id: SessionKey,
        is_incremental: bool,
    },
    SessionList {
        workspace_root: Option<String>,
    },
    SessionRollback {
        session_id: SessionKey,
        dropped_turns: u32,
    },
    SessionRollbackHydrate {
        session_id: SessionKey,
        dropped_turns: u32,
    },
    SessionFork {
        parent_session_id: SessionKey,
    },
    SessionStatusRead {
        session_id: SessionKey,
    },
    TurnStateGet {
        session_id: SessionKey,
        turn_id: TurnId,
    },
    DiffGet {
        session_id: SessionKey,
        preview_id: PreviewId,
    },
    TurnStart {
        session_id: SessionKey,
        turn_id: TurnId,
    },
    TurnInterrupt,
    ApprovalScopesList {
        session_id: SessionKey,
    },
    PermissionProfileList {
        session_id: SessionKey,
    },
    PermissionProfileSet {
        session_id: SessionKey,
    },
    ProfileLocalCreate,
    ProfileLlmCatalog,
    ProfileLlmList {
        profile_id: Option<String>,
    },
    ProfileLlmUpsert {
        profile_id: Option<String>,
        model: String,
        set_primary: bool,
    },
    ProfileLlmDelete {
        profile_id: Option<String>,
        route_id: String,
    },
    ProfileLlmSelect {
        session_id: SessionKey,
        provider: Option<String>,
        model: String,
        route_id: Option<String>,
    },
    ProfileLlmTest {
        profile_id: Option<String>,
    },
    ProfileLlmFetchModels,
    McpStatusList {
        session_id: SessionKey,
        include_disabled: bool,
    },
    McpConfigList {
        session_id: Option<SessionKey>,
        profile_id: Option<String>,
        include_disabled: bool,
    },
    McpConfigUpsert {
        profile_id: Option<String>,
        server: String,
    },
    McpConfigDelete {
        profile_id: Option<String>,
        server: String,
    },
    McpConfigSetEnabled {
        profile_id: Option<String>,
        server: String,
        enabled: bool,
    },
    McpConfigTest {
        session_id: Option<SessionKey>,
        profile_id: Option<String>,
        server: String,
    },
    ToolStatusList {
        session_id: SessionKey,
    },
    ProfileSkillsList {
        profile_id: Option<String>,
    },
    ProfileSkillsInstall {
        profile_id: Option<String>,
    },
    ProfileSkillsRemove {
        profile_id: Option<String>,
    },
}

/// Stateful bijective ID mappings and cached summaries for an OUP v2 connection.
#[derive(Debug, Default)]
pub(super) struct OupV2State {
    cached_capabilities: Option<UiProtocolCapabilities>,
    active_session_id: Option<SessionKey>,
    sessions: HashMap<SessionKey, V2SessionSummary>,
    user_message_seqs: HashMap<SessionKey, Vec<i64>>,
    last_message_seq: HashMap<SessionKey, i64>,
    server_to_client_turn: HashMap<String, TurnId>,
    client_to_server_turn: HashMap<TurnId, String>,
    pending_turn_starts: HashMap<SessionKey, VecDeque<TurnId>>,
    server_to_client_approval: HashMap<String, ApprovalId>,
    client_to_server_approval: HashMap<ApprovalId, String>,
    server_to_client_question: HashMap<String, QuestionId>,
    client_to_server_question: HashMap<QuestionId, String>,
    question_item_ids: HashMap<QuestionId, Vec<String>>,
    llm_routes: Vec<V2LlmRouteConfig>,
    llm_default_model: Option<String>,
    mcp_connector_ids: HashMap<String, String>,
    mcp_connectors: HashMap<String, V2McpConnectorConfig>,
}

// ---------------------------------------------------------------------------
// Minimal wire mirror structs for Octos 3.0 (`octos-ui/v2`) JSON payloads
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
struct V2SessionSummary {
    session_id: String,
    #[serde(default)]
    profile_id: String,
    #[serde(default)]
    workspace_root: String,
    #[serde(default)]
    title: String,
    #[serde(default = "default_permission_profile")]
    permission_profile: String,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<String>,
    #[serde(default)]
    message_count: usize,
    #[serde(default)]
    updated_at: Option<DateTime<Utc>>,
}

fn default_permission_profile() -> String {
    "sandbox".into()
}

#[derive(Debug, Clone, Deserialize)]
struct V2SessionOpenResult {
    session: V2SessionSummary,
    #[serde(default)]
    created: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct V2MediaAttachment {
    handle: String,
    #[serde(default)]
    #[allow(dead_code)]
    filename: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct V2TurnUsage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    #[serde(default)]
    cache_read_tokens: u64,
    #[serde(default)]
    cache_write_tokens: u64,
}

#[derive(Debug, Clone, Deserialize)]
struct V2ToolCallRecord {
    tool_call_id: String,
    name: String,
    #[serde(default)]
    output: Option<String>,
    #[serde(default)]
    is_error: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct V2MessageRecord {
    id: String,
    #[serde(default)]
    seq: i64,
    #[serde(default)]
    turn_id: Option<String>,
    role: String,
    #[serde(default)]
    content: String,
    #[serde(default)]
    reasoning: Option<String>,
    #[serde(default)]
    tool_calls: Vec<V2ToolCallRecord>,
    #[serde(default)]
    media: Vec<V2MediaAttachment>,
    #[serde(default = "Utc::now")]
    created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Deserialize)]
struct V2PendingApproval {
    request_id: String,
    session_id: String,
    turn_id: String,
    tool_name: String,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    input: Value,
}

#[derive(Debug, Clone, Deserialize)]
struct V2UserQuestionItem {
    id: String,
    question: String,
    #[serde(default)]
    options: Vec<String>,
    #[serde(default)]
    multi_select: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct V2PendingUserQuestion {
    request_id: String,
    session_id: String,
    turn_id: String,
    #[serde(default)]
    questions: Vec<V2UserQuestionItem>,
}

#[derive(Debug, Clone, Deserialize)]
struct V2TurnStateSnapshot {
    #[serde(default)]
    session_id: String,
    #[serde(default)]
    running: bool,
    #[serde(default)]
    active_turn_id: Option<String>,
    #[serde(default)]
    started_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pending_approvals: Vec<V2PendingApproval>,
    #[serde(default)]
    pending_questions: Vec<V2PendingUserQuestion>,
}

#[derive(Debug, Clone, Deserialize)]
struct V2SessionHydrateResult {
    session: V2SessionSummary,
    #[serde(default)]
    messages: Vec<V2MessageRecord>,
    turn_state: V2TurnStateSnapshot,
}

#[derive(Debug, Clone, Deserialize)]
struct V2SessionListResult {
    #[serde(default)]
    sessions: Vec<V2SessionSummary>,
}

#[derive(Debug, Clone, Deserialize)]
struct V2SessionRollbackAck {
    #[serde(default)]
    ok: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct V2SessionForkResult {
    session: V2SessionSummary,
}

#[derive(Debug, Clone, Deserialize)]
struct V2DiffResult {
    #[serde(default)]
    diff: String,
    #[serde(default)]
    files_changed: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct V2TurnStartResult {
    session_id: String,
    turn_id: String,
}

#[derive(Debug, Clone, Deserialize)]
struct V2TurnInterruptResult {
    #[serde(default)]
    interrupted: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct V2ApprovalScope {
    scope: String,
}

#[derive(Debug, Clone, Deserialize)]
struct V2ApprovalScopesListResult {
    #[serde(default)]
    scopes: Vec<V2ApprovalScope>,
}

#[derive(Debug, Clone, Deserialize)]
struct V2PermissionProfileListResult {
    #[serde(default)]
    current_profile: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct V2PermissionProfileSetResult {
    #[serde(default)]
    ok: bool,
    #[serde(default = "default_permission_profile")]
    profile: String,
}

#[derive(Debug, Clone, Deserialize)]
struct V2ProfileSummary {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    default_model: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct V2UserRecord {
    id: String,
    #[serde(default)]
    email: String,
    #[serde(default)]
    name: String,
}

#[derive(Debug, Clone, Deserialize)]
struct V2ProfileLocalCreateResult {
    profile: V2ProfileSummary,
    user: V2UserRecord,
    #[serde(default)]
    created: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct V2LlmProviderCatalogItem {
    provider: String,
    display_name: String,
    #[serde(default)]
    default_base_url: String,
    #[serde(default)]
    default_models: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct V2LlmCatalogResult {
    #[serde(default)]
    providers: Vec<V2LlmProviderCatalogItem>,
}

#[derive(Debug, Clone, Deserialize)]
struct V2LlmRouteConfig {
    id: String,
    #[serde(default)]
    profile_id: String,
    provider: String,
    #[serde(default)]
    label: String,
    #[serde(default)]
    base_url: String,
    #[serde(default)]
    has_api_key: bool,
    #[serde(default)]
    models: Vec<String>,
    #[serde(default)]
    is_default: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct V2LlmListResult {
    #[serde(default)]
    routes: Vec<V2LlmRouteConfig>,
    #[serde(default)]
    default_model: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct V2LlmUpsertResult {
    route: V2LlmRouteConfig,
}

#[derive(Debug, Clone, Deserialize)]
struct V2LlmDeleteResult {
    #[serde(default)]
    ok: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct V2LlmSelectResult {
    profile: V2ProfileSummary,
}

#[derive(Debug, Clone, Deserialize)]
struct V2LlmTestResult {
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    status_code: Option<u16>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    models: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum V2McpTransport {
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
    },
    Http {
        url: String,
        #[serde(default)]
        #[allow(dead_code)]
        headers: BTreeMap<String, String>,
    },
}

#[derive(Debug, Clone, Deserialize)]
struct V2McpConnectorConfig {
    id: String,
    #[serde(default)]
    profile_id: String,
    name: String,
    transport: V2McpTransport,
    #[serde(default)]
    enabled: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct V2McpConnectorStatus {
    connector: V2McpConnectorConfig,
    #[serde(default)]
    state: String,
    #[serde(default)]
    tools: Vec<Value>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct V2McpStatusListResult {
    #[serde(default)]
    connectors: Vec<V2McpConnectorStatus>,
}

#[derive(Debug, Clone, Deserialize)]
struct V2McpConnectorSingleResult {
    connector: V2McpConnectorConfig,
}

#[derive(Debug, Clone, Deserialize)]
struct V2McpOkResult {
    #[serde(default)]
    ok: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct V2McpReconnectResult {
    status: V2McpConnectorStatus,
}

#[derive(Debug, Clone, Deserialize)]
struct V2ToolStatusItem {
    name: String,
    #[serde(default)]
    source: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    enabled: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct V2ToolStatusListResult {
    #[serde(default)]
    tools: Vec<V2ToolStatusItem>,
}

#[derive(Debug, Clone, Deserialize)]
struct V2SkillSummary {
    name: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    description: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct V2SkillListResult {
    #[serde(default)]
    skills: Vec<V2SkillSummary>,
}

#[derive(Debug, Clone, Deserialize)]
struct V2SkillInstallResult {
    skill: V2SkillSummary,
}

#[derive(Debug, Clone, Deserialize)]
struct V2SkillRemoveResult {
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    name: String,
}

#[derive(Debug, Clone, Deserialize)]
struct V2EventEnvelope {
    session_id: String,
    #[serde(default)]
    turn_id: Option<String>,
    #[serde(default)]
    event_seq: u64,
    #[serde(default)]
    event_type: String,
    #[serde(default)]
    payload: Value,
}

#[derive(Debug, Clone, Deserialize)]
struct V2PlanStep {
    id: String,
    title: String,
    #[serde(default)]
    status: String,
}

// ---------------------------------------------------------------------------
// Capabilities detection & normalization
// ---------------------------------------------------------------------------

/// Inspect a `config/capabilities/list` (or `client_hello`) `result` JSON value
/// and determine whether the peer speaks OUP v2 or OUP v1.
pub(super) fn detect_capabilities_wire_protocol(result: &Value) -> Option<WireProtocol> {
    let caps = result.get("capabilities")?;
    let nested_protocol = caps
        .get("version")
        .and_then(|v| v.get("protocol"))
        .and_then(Value::as_str);
    let top_protocol = caps.get("protocol").and_then(Value::as_str);
    let nested_schema = caps
        .get("version")
        .and_then(|v| v.get("schema_version"))
        .and_then(Value::as_u64);
    let top_schema = caps.get("schema_version").and_then(Value::as_u64);

    if nested_protocol == Some(UI_PROTOCOL_V2)
        || top_protocol == Some(UI_PROTOCOL_V2)
        || nested_schema.is_some_and(|v| v >= 2)
        || top_schema.is_some_and(|v| v >= 2)
    {
        return Some(WireProtocol::V2);
    }
    if nested_protocol.is_some_and(|p| !p.trim().is_empty())
        || top_protocol.is_some_and(|p| !p.trim().is_empty())
    {
        return Some(WireProtocol::V1);
    }
    None
}

fn push_unique(list: &mut Vec<String>, item: &str) {
    if !list.iter().any(|existing| existing == item) {
        list.push(item.to_owned());
    }
}

fn parse_prefixed_uuid<T: DeserializeOwned>(raw: &str, prefix: &str) -> Option<T> {
    let trimmed = raw.trim();
    let candidate = trimmed.strip_prefix(prefix).unwrap_or(trimmed);
    if candidate.len() == 32 && candidate.bytes().all(|b| b.is_ascii_hexdigit()) {
        let hyphenated = format!(
            "{}-{}-{}-{}-{}",
            &candidate[0..8],
            &candidate[8..12],
            &candidate[12..16],
            &candidate[16..20],
            &candidate[20..32]
        );
        serde_json::from_value(Value::String(hyphenated)).ok()
    } else {
        serde_json::from_value(Value::String(candidate.to_owned())).ok()
    }
}

fn non_empty_trimmed(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn is_keyless_provider(provider: &str) -> bool {
    matches!(
        provider.trim().to_ascii_lowercase().as_str(),
        "openai_compatible" | "oasp" | "ollama" | "local" | "vllm"
    )
}

fn default_env_for_provider(provider: &str) -> String {
    if is_keyless_provider(provider) {
        return String::new();
    }
    match provider.trim().to_ascii_lowercase().as_str() {
        "openai" | "openai-responses" | "openai_responses" => "OPENAI_API_KEY".into(),
        "anthropic" => "ANTHROPIC_API_KEY".into(),
        "gemini" => "GEMINI_API_KEY".into(),
        "vertex" | "vertex-anthropic" | "vertex_anthropic" => "VERTEX_SA_JSON".into(),
        other => format!(
            "{}_API_KEY",
            other.to_ascii_uppercase().replace(['-', '.'], "_")
        ),
    }
}

fn map_effort_v2_to_v1(effort: Option<&str>) -> Option<ReasoningEffortLevel> {
    match effort?.trim().to_ascii_lowercase().as_str() {
        "low" => Some(ReasoningEffortLevel::Low),
        "medium" => Some(ReasoningEffortLevel::Medium),
        "high" => Some(ReasoningEffortLevel::High),
        "max" => Some(ReasoningEffortLevel::Max),
        _ => None,
    }
}

fn map_effort_v1_to_v2(effort: ReasoningEffortLevel) -> &'static str {
    match effort {
        ReasoningEffortLevel::Low => "low",
        ReasoningEffortLevel::Medium => "medium",
        ReasoningEffortLevel::High => "high",
        ReasoningEffortLevel::Max => "max",
    }
}

fn map_permission_v2_to_v1(profile: &str) -> PermissionProfileSelection {
    match profile.trim().to_ascii_lowercase().as_str() {
        "read_only" | "readonly" | "read-only" => PermissionProfileSelection {
            mode: PermissionProfileMode::ReadOnly,
            network: PermissionNetworkPolicy::Deny,
        },
        "full" | "full_access" | "danger_full_access" | "danger-full-access" => {
            PermissionProfileSelection {
                mode: PermissionProfileMode::DangerFullAccess,
                network: PermissionNetworkPolicy::Allow,
            }
        }
        _ => PermissionProfileSelection {
            mode: PermissionProfileMode::WorkspaceWrite,
            network: PermissionNetworkPolicy::Deny,
        },
    }
}

fn map_permission_v2_to_status_label(profile: &str) -> &'static str {
    match profile.trim().to_ascii_lowercase().as_str() {
        "read_only" | "readonly" | "read-only" => "read-only",
        "full" | "full_access" | "danger_full_access" | "danger-full-access" => {
            "danger-full-access"
        }
        _ => "workspace-write",
    }
}

fn map_permission_v1_mode_to_v2(mode: PermissionProfileMode) -> &'static str {
    match mode {
        PermissionProfileMode::ReadOnly => "read_only",
        PermissionProfileMode::WorkspaceWrite => "sandbox",
        PermissionProfileMode::DangerFullAccess => "full",
    }
}

fn map_mcp_state(state: &str) -> String {
    match state.trim().to_ascii_lowercase().as_str() {
        "error" => "failed".into(),
        other if !other.is_empty() => other.to_owned(),
        _ => "disconnected".into(),
    }
}

fn map_v2_usage(usage: Option<&V2TurnUsage>) -> Option<EnvelopeTokenUsage> {
    let u = usage?;
    Some(EnvelopeTokenUsage {
        input_tokens: u.input_tokens,
        output_tokens: u.output_tokens,
        reasoning_tokens: 0,
        cache_read_tokens: u.cache_read_tokens,
        cache_write_tokens: u.cache_write_tokens,
    })
}

fn basename_of_path(path: &str) -> String {
    std::path::Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("attachment")
        .to_owned()
}

fn v2_transport_summary(transport: &V2McpTransport) -> (String, Option<String>) {
    match transport {
        V2McpTransport::Stdio { command, .. } => ("stdio".into(), Some(command.clone())),
        V2McpTransport::Http { url, .. } => ("http".into(), Some(url.clone())),
    }
}

fn v2_connector_to_config_entry(
    connector: &V2McpConnectorConfig,
    status: Option<String>,
    tool_count: Option<u32>,
    last_error: Option<String>,
) -> McpConfigEntry {
    match &connector.transport {
        V2McpTransport::Stdio { command, args, env } => McpConfigEntry {
            name: connector.name.clone(),
            enabled: connector.enabled,
            transport: Some("stdio".into()),
            endpoint: None,
            command: Some(command.clone()),
            args: args.clone(),
            env_keys: env.keys().cloned().collect(),
            status,
            tool_count,
            detail: None,
            last_error,
        },
        V2McpTransport::Http { url, .. } => McpConfigEntry {
            name: connector.name.clone(),
            enabled: connector.enabled,
            transport: Some("http".into()),
            endpoint: Some(url.clone()),
            command: None,
            args: Vec::new(),
            env_keys: Vec::new(),
            status,
            tool_count,
            detail: None,
            last_error,
        },
    }
}

fn mcp_config_value_to_v2_transport(config: &Value) -> Value {
    if let Some(obj) = config.as_object() {
        if let Some(cmd) = obj
            .get("command")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            let args = obj
                .get("args")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let env = obj
                .get("env")
                .and_then(Value::as_object)
                .map(|map| {
                    map.iter()
                        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                        .collect::<BTreeMap<String, String>>()
                })
                .unwrap_or_default();
            return json!({
                "type": "stdio",
                "command": cmd,
                "args": args,
                "env": env,
            });
        }
        let url = obj
            .get("url")
            .or_else(|| obj.get("endpoint"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let headers = obj
            .get("headers")
            .and_then(Value::as_object)
            .map(|map| {
                map.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                    .collect::<BTreeMap<String, String>>()
            })
            .unwrap_or_default();
        return json!({
            "type": "http",
            "url": url,
            "headers": headers,
        });
    }
    json!({
        "type": "http",
        "url": "",
        "headers": {},
    })
}

fn v2_route_to_configured_provider_json(
    route: &V2LlmRouteConfig,
    model_id: &str,
    selected: bool,
) -> Value {
    let env = default_env_for_provider(&route.provider);
    let api_key_env = (!env.is_empty()).then_some(env);
    let base_url = non_empty_trimmed(&route.base_url);
    let mut obj = serde_json::Map::new();
    obj.insert("provider".into(), Value::String(route.provider.clone()));
    obj.insert("model".into(), Value::String(model_id.to_owned()));
    obj.insert("family_id".into(), Value::String(route.provider.clone()));
    obj.insert("model_id".into(), Value::String(model_id.to_owned()));
    obj.insert("route_id".into(), Value::String(route.id.clone()));
    obj.insert(
        "route".into(),
        serde_json::to_value(LlmRouteConfig {
            route_id: route.id.clone(),
            label: non_empty_trimmed(&route.label),
            base_url: base_url.clone(),
            api_key_env: api_key_env.clone(),
            api_type: Some(route.provider.clone()),
        })
        .unwrap_or(Value::Null),
    );
    if let Some(url) = base_url {
        obj.insert("base_url".into(), Value::String(url));
    }
    if let Some(env) = api_key_env {
        obj.insert("api_key_env".into(), Value::String(env));
    }
    obj.insert("has_api_key".into(), Value::Bool(route.has_api_key));
    obj.insert("selected".into(), Value::Bool(selected));
    obj.insert("available".into(), Value::Bool(true));
    Value::Object(obj)
}

fn split_routes_primary_and_fallbacks_json(
    routes: &[V2LlmRouteConfig],
    default_model: Option<&str>,
) -> (Option<Value>, Vec<Value>) {
    let mut entries: Vec<(Value, String)> = Vec::new();
    let mut primary_index: Option<usize> = None;

    for route in routes {
        if route.models.is_empty() {
            let model = default_model
                .filter(|_| route.is_default)
                .unwrap_or("default");
            let idx = entries.len();
            if route.is_default && primary_index.is_none() {
                primary_index = Some(idx);
            }
            entries.push((
                v2_route_to_configured_provider_json(route, model, false),
                model.to_owned(),
            ));
        } else {
            for model in &route.models {
                let idx = entries.len();
                let matches_default_model = default_model
                    .is_some_and(|dm| !dm.trim().is_empty() && dm.trim() == model.trim());
                if route.is_default && (matches_default_model || primary_index.is_none()) {
                    primary_index = Some(idx);
                }
                entries.push((
                    v2_route_to_configured_provider_json(route, model, false),
                    model.clone(),
                ));
            }
        }
    }

    if primary_index.is_none() && !entries.is_empty() {
        primary_index = default_model
            .and_then(|dm| {
                entries
                    .iter()
                    .position(|(_, model)| model.trim() == dm.trim())
            })
            .or(Some(0));
    }

    let primary = primary_index.map(|idx| {
        let (mut p, _) = entries.remove(idx);
        if let Some(map) = p.as_object_mut() {
            map.insert("selected".into(), Value::Bool(true));
        }
        p
    });
    let fallbacks = entries.into_iter().map(|(v, _)| v).collect();
    (primary, fallbacks)
}

/// Parse a unified `git diff` string into structured `DiffPreviewFile` entries.
pub(super) fn parse_unified_git_diff(diff: &str, files_changed: &[String]) -> Vec<DiffPreviewFile> {
    let mut files: Vec<DiffPreviewFile> = Vec::new();
    let mut current: Option<DiffPreviewFile> = None;
    let mut current_hunk: Option<DiffPreviewHunk> = None;
    let mut old_line: u32 = 0;
    let mut new_line: u32 = 0;

    let flush_hunk = |file: &mut Option<DiffPreviewFile>, hunk: &mut Option<DiffPreviewHunk>| {
        if let (Some(f), Some(h)) = (file.as_mut(), hunk.take()) {
            f.hunks.push(h);
        }
    };
    let flush_file = |out: &mut Vec<DiffPreviewFile>,
                      file: &mut Option<DiffPreviewFile>,
                      hunk: &mut Option<DiffPreviewHunk>| {
        flush_hunk(file, hunk);
        if let Some(f) = file.take() {
            out.push(f);
        }
    };

    for raw_line in diff.lines() {
        if let Some(rest) = raw_line.strip_prefix("diff --git ") {
            flush_file(&mut files, &mut current, &mut current_hunk);
            let (old_p, new_p) = parse_diff_git_paths(rest);
            current = Some(DiffPreviewFile {
                path: new_p,
                old_path: None,
                status: "modified".into(),
                hunks: Vec::new(),
            });
            if let Some(file) = current.as_mut()
                && old_p != file.path
                && !old_p.is_empty()
            {
                file.old_path = Some(old_p);
            }
            continue;
        }

        let Some(file) = current.as_mut() else {
            continue;
        };

        if raw_line.starts_with("new file mode") {
            file.status = "added".into();
            continue;
        }
        if raw_line.starts_with("deleted file mode") {
            file.status = "deleted".into();
            continue;
        }
        if let Some(from) = raw_line.strip_prefix("rename from ") {
            file.status = "renamed".into();
            file.old_path = Some(from.trim().to_owned());
            continue;
        }
        if let Some(to) = raw_line.strip_prefix("rename to ") {
            file.status = "renamed".into();
            file.path = to.trim().to_owned();
            continue;
        }
        if let Some(from) = raw_line.strip_prefix("--- ") {
            if from.trim() == "/dev/null" {
                file.status = "added".into();
            }
            continue;
        }
        if let Some(to) = raw_line.strip_prefix("+++ ") {
            let trimmed = to.trim();
            if trimmed == "/dev/null" {
                file.status = "deleted".into();
            } else {
                let cleaned = trimmed.strip_prefix("b/").unwrap_or(trimmed);
                if !cleaned.is_empty() {
                    file.path = cleaned.to_owned();
                }
            }
            continue;
        }
        if raw_line.starts_with("@@ ") {
            flush_hunk(&mut current, &mut current_hunk);
            let (o_start, n_start) = parse_hunk_header_starts(raw_line);
            old_line = o_start;
            new_line = n_start;
            current_hunk = Some(DiffPreviewHunk {
                header: raw_line.to_owned(),
                lines: Vec::new(),
            });
            continue;
        }

        if let Some(hunk) = current_hunk.as_mut() {
            if let Some(added) = raw_line.strip_prefix('+') {
                hunk.lines.push(DiffPreviewLine {
                    kind: "add".into(),
                    content: added.to_owned(),
                    old_line: None,
                    new_line: Some(new_line),
                });
                new_line = new_line.saturating_add(1);
            } else if let Some(removed) = raw_line.strip_prefix('-') {
                hunk.lines.push(DiffPreviewLine {
                    kind: "remove".into(),
                    content: removed.to_owned(),
                    old_line: Some(old_line),
                    new_line: None,
                });
                old_line = old_line.saturating_add(1);
            } else if let Some(ctx) = raw_line.strip_prefix(' ') {
                hunk.lines.push(DiffPreviewLine {
                    kind: "context".into(),
                    content: ctx.to_owned(),
                    old_line: Some(old_line),
                    new_line: Some(new_line),
                });
                old_line = old_line.saturating_add(1);
                new_line = new_line.saturating_add(1);
            } else if raw_line.starts_with('\\') {
                hunk.lines.push(DiffPreviewLine {
                    kind: "context".into(),
                    content: raw_line.to_owned(),
                    old_line: None,
                    new_line: None,
                });
            }
        }
    }

    flush_file(&mut files, &mut current, &mut current_hunk);

    // If git diff had binary/stat-only files listed in `files_changed` without
    // patch headers, include stub entries so the file list stays complete.
    for changed in files_changed {
        let trimmed = changed.trim();
        if !trimmed.is_empty() && !files.iter().any(|f| f.path == trimmed) {
            files.push(DiffPreviewFile {
                path: trimmed.to_owned(),
                old_path: None,
                status: "modified".into(),
                hunks: Vec::new(),
            });
        }
    }

    files
}

fn parse_diff_git_paths(rest: &str) -> (String, String) {
    if let Some((left, right)) = rest.split_once(" b/") {
        let old_path = left.trim().strip_prefix("a/").unwrap_or(left.trim());
        return (old_path.to_owned(), right.trim().to_owned());
    }
    let mut parts = rest.split_whitespace();
    let old_raw = parts.next().unwrap_or_default();
    let new_raw = parts.next().unwrap_or(old_raw);
    (
        old_raw.strip_prefix("a/").unwrap_or(old_raw).to_owned(),
        new_raw.strip_prefix("b/").unwrap_or(new_raw).to_owned(),
    )
}

fn parse_hunk_header_starts(header: &str) -> (u32, u32) {
    let mut old_start = 1u32;
    let mut new_start = 1u32;
    for token in header.split_whitespace() {
        if let Some(rest) = token.strip_prefix('-') {
            if let Some(n) = rest.split(',').next().and_then(|s| s.parse::<u32>().ok()) {
                old_start = n;
            }
        } else if let Some(rest) = token.strip_prefix('+')
            && let Some(n) = rest.split(',').next().and_then(|s| s.parse::<u32>().ok())
        {
            new_start = n;
        }
    }
    (old_start, new_start)
}

impl OupV2State {
    fn cached_capabilities_or_default(&self) -> UiProtocolCapabilities {
        self.cached_capabilities.clone().unwrap_or_else(|| {
            let mut caps = UiProtocolCapabilities {
                version: UiProtocolVersion {
                    protocol: UI_PROTOCOL_V2.to_owned(),
                    schema_version: 2,
                    jsonrpc: "2.0".to_owned(),
                },
                capabilities_schema_version: 2,
                supported_methods: Vec::new(),
                supported_notifications: Vec::new(),
                supported_features: Vec::new(),
                unsupported: Vec::new(),
            };
            ensure_normalized_v2_features(&mut caps.supported_features);
            caps
        })
    }

    /// Normalize an OUP v2 `config/capabilities/list` result into a v1-compatible
    /// `ConfigCapabilitiesListResult` and cache it for subsequent `session/open`
    /// and `session/status/read` replies.
    pub(super) fn normalize_capabilities_result(&mut self, result: Value) -> Result<Value> {
        let caps_val = result
            .get("capabilities")
            .cloned()
            .unwrap_or_else(|| result.clone());
        let protocol = caps_val
            .get("version")
            .and_then(|v| v.get("protocol"))
            .and_then(Value::as_str)
            .or_else(|| caps_val.get("protocol").and_then(Value::as_str))
            .unwrap_or(UI_PROTOCOL_V2)
            .to_owned();
        let schema_version = caps_val
            .get("version")
            .and_then(|v| v.get("schema_version"))
            .and_then(Value::as_u64)
            .or_else(|| caps_val.get("schema_version").and_then(Value::as_u64))
            .unwrap_or(2) as u32;
        let jsonrpc = caps_val
            .get("version")
            .and_then(|v| v.get("jsonrpc"))
            .and_then(Value::as_str)
            .unwrap_or("2.0")
            .to_owned();
        let capabilities_schema_version = caps_val
            .get("capabilities_schema_version")
            .and_then(Value::as_u64)
            .unwrap_or(2) as u32;

        let mut supported_methods: Vec<String> = caps_val
            .get("supported_methods")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let supported_notifications: Vec<String> = caps_val
            .get("supported_notifications")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let mut supported_features: Vec<String> = caps_val
            .get("supported_features")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();

        if supported_methods
            .iter()
            .any(|m| m == "mcp/connector/create" || m == APPUI_METHOD_MCP_STATUS_LIST)
        {
            for alias in [
                APPUI_METHOD_MCP_CONFIG_LIST,
                APPUI_METHOD_MCP_CONFIG_UPSERT,
                APPUI_METHOD_MCP_CONFIG_DELETE,
                APPUI_METHOD_MCP_CONFIG_SET_ENABLED,
                APPUI_METHOD_MCP_CONFIG_TEST,
            ] {
                push_unique(&mut supported_methods, alias);
            }
        }
        if supported_methods.iter().any(|m| m == "skill/list") {
            for alias in [
                APPUI_METHOD_PROFILE_SKILLS_LIST,
                APPUI_METHOD_PROFILE_SKILLS_INSTALL,
                APPUI_METHOD_PROFILE_SKILLS_REMOVE,
            ] {
                push_unique(&mut supported_methods, alias);
            }
        }

        ensure_normalized_v2_features(&mut supported_features);

        let capabilities = UiProtocolCapabilities {
            version: UiProtocolVersion {
                protocol,
                schema_version,
                jsonrpc,
            },
            capabilities_schema_version,
            supported_methods,
            supported_notifications,
            supported_features,
            unsupported: Vec::new(),
        };
        self.cached_capabilities = Some(capabilities.clone());
        serde_json::to_value(ConfigCapabilitiesListResult { capabilities })
            .wrap_err("failed to encode normalized OUP v2 capabilities")
    }

    // -----------------------------------------------------------------------
    // Bijective ID maps
    // -----------------------------------------------------------------------

    fn bind_turn_pair(&mut self, server_id: &str, client_id: TurnId) {
        self.server_to_client_turn
            .insert(server_id.to_owned(), client_id.clone());
        self.client_to_server_turn
            .insert(client_id, server_id.to_owned());
    }

    fn resolve_server_turn_id(&mut self, session_id: &SessionKey, server_id: &str) -> TurnId {
        if let Some(existing) = self.server_to_client_turn.get(server_id) {
            return existing.clone();
        }
        if let Some(pending) = self
            .pending_turn_starts
            .get_mut(session_id)
            .and_then(VecDeque::pop_front)
        {
            self.bind_turn_pair(server_id, pending.clone());
            return pending;
        }
        let client_id = parse_prefixed_uuid::<TurnId>(server_id, "trn_").unwrap_or_default();
        self.bind_turn_pair(server_id, client_id.clone());
        client_id
    }

    fn complete_turn_start(
        &mut self,
        session_id: &SessionKey,
        client_id: &TurnId,
        server_id: &str,
    ) {
        if let Some(queue) = self.pending_turn_starts.get_mut(session_id)
            && let Some(pos) = queue.iter().position(|id| id == client_id)
        {
            queue.remove(pos);
        }
        if !self.server_to_client_turn.contains_key(server_id) {
            self.bind_turn_pair(server_id, client_id.clone());
        }
    }

    pub(super) fn on_request_failed(&mut self, meta: Option<&V2PendingMeta>) {
        if let Some(V2PendingMeta::TurnStart {
            session_id,
            turn_id,
        }) = meta
            && let Some(queue) = self.pending_turn_starts.get_mut(session_id)
            && let Some(pos) = queue.iter().position(|id| id == turn_id)
        {
            queue.remove(pos);
        }
    }

    fn lookup_server_turn_id(&self, client_id: &TurnId) -> Option<String> {
        self.client_to_server_turn.get(client_id).cloned()
    }

    fn resolve_server_approval_id(&mut self, server_id: &str) -> ApprovalId {
        if let Some(existing) = self.server_to_client_approval.get(server_id) {
            return existing.clone();
        }
        let client_id = parse_prefixed_uuid::<ApprovalId>(server_id, "apr_").unwrap_or_default();
        self.server_to_client_approval
            .insert(server_id.to_owned(), client_id.clone());
        self.client_to_server_approval
            .insert(client_id.clone(), server_id.to_owned());
        client_id
    }

    fn lookup_server_approval_id(&self, client_id: &ApprovalId) -> String {
        self.client_to_server_approval
            .get(client_id)
            .cloned()
            .unwrap_or_else(|| client_id.0.to_string())
    }

    fn resolve_server_question_id(&mut self, server_id: &str) -> QuestionId {
        if let Some(existing) = self.server_to_client_question.get(server_id) {
            return existing.clone();
        }
        let client_id = parse_prefixed_uuid::<QuestionId>(server_id, "qst_").unwrap_or_default();
        self.server_to_client_question
            .insert(server_id.to_owned(), client_id.clone());
        self.client_to_server_question
            .insert(client_id.clone(), server_id.to_owned());
        client_id
    }

    fn lookup_server_question_id(&self, client_id: &QuestionId) -> String {
        self.client_to_server_question
            .get(client_id)
            .cloned()
            .unwrap_or_else(|| client_id.0.to_string())
    }

    fn find_cached_llm_route_id(
        &self,
        route_hint: Option<&str>,
        provider: Option<&str>,
        base_url: Option<&str>,
        model: Option<&str>,
    ) -> Option<String> {
        if let Some(hint) = route_hint.and_then(non_empty_trimmed)
            && let Some(found) = self.llm_routes.iter().find(|r| r.id == hint)
        {
            return Some(found.id.clone());
        }
        if let (Some(prov), Some(url)) = (
            provider.and_then(non_empty_trimmed),
            base_url.and_then(non_empty_trimmed),
        ) && let Some(found) = self.llm_routes.iter().find(|r| {
            r.provider.eq_ignore_ascii_case(&prov)
                && r.base_url.trim_end_matches('/') == url.trim_end_matches('/')
        }) {
            return Some(found.id.clone());
        }
        if let (Some(prov), Some(m)) = (
            provider.and_then(non_empty_trimmed),
            model.and_then(non_empty_trimmed),
        ) && let Some(found) = self.llm_routes.iter().find(|r| {
            r.provider.eq_ignore_ascii_case(&prov) && r.models.iter().any(|item| item.trim() == m)
        }) {
            return Some(found.id.clone());
        }
        if let Some(m) = model.and_then(non_empty_trimmed)
            && let Some(found) = self
                .llm_routes
                .iter()
                .find(|r| r.models.iter().any(|item| item.trim() == m))
        {
            return Some(found.id.clone());
        }
        if let Some(prov) = provider.and_then(non_empty_trimmed)
            && let Some(found) = self
                .llm_routes
                .iter()
                .find(|r| r.provider.eq_ignore_ascii_case(&prov))
        {
            return Some(found.id.clone());
        }
        None
    }

    fn compute_rollback_target(&self, session_id: &SessionKey, num_turns: u32) -> (i64, u32) {
        if num_turns == 0 {
            let keep = self.last_message_seq.get(session_id).copied().unwrap_or(0);
            return (keep, 0);
        }
        let Some(seqs) = self.user_message_seqs.get(session_id) else {
            return (0, 0);
        };
        if seqs.is_empty() {
            return (0, 0);
        }
        let dropped = (num_turns as usize).min(seqs.len());
        let drop_from = seqs[seqs.len() - dropped];
        ((drop_from - 1).max(0), dropped as u32)
    }

    // -----------------------------------------------------------------------
    // Outbound command translation (v1 AppUiCommand -> v2 RpcRequest)
    // -----------------------------------------------------------------------

    pub(super) fn translate_request(
        &mut self,
        request_id: String,
        command: AppUiCommand,
    ) -> Result<TranslatedRequest> {
        let make = |wire_method: &str, params: Value, meta: Option<V2PendingMeta>| {
            Ok(TranslatedRequest {
                request: RpcRequest::new(request_id.clone(), wire_method, params),
                meta,
            })
        };

        match command {
            AppUiCommand::ListConfigCapabilities(_) => make(
                APPUI_METHOD_CONFIG_CAPABILITIES_LIST,
                json!({}),
                Some(V2PendingMeta::Capabilities),
            ),
            AppUiCommand::OpenSession(params) => {
                let mut obj = serde_json::Map::new();
                if let Some(sid) = non_empty_trimmed(&params.session_id.0) {
                    obj.insert("session_id".into(), Value::String(sid));
                }
                if let Some(profile_id) = params.profile_id.as_deref().and_then(non_empty_trimmed) {
                    obj.insert("profile_id".into(), Value::String(profile_id));
                }
                if let Some(cwd) = params.cwd.as_deref().and_then(non_empty_trimmed) {
                    obj.insert("workspace_root".into(), Value::String(cwd));
                }
                if let Some(title) = params.topic.as_deref().and_then(non_empty_trimmed) {
                    obj.insert("title".into(), Value::String(title));
                }
                make(
                    methods::SESSION_OPEN,
                    Value::Object(obj),
                    Some(V2PendingMeta::SessionOpen),
                )
            }
            AppUiCommand::HydrateSession(params) => {
                let is_incremental = params.after.as_ref().is_some_and(|c| c.seq > 0);
                let mut obj = serde_json::Map::new();
                obj.insert(
                    "session_id".into(),
                    Value::String(params.session_id.0.clone()),
                );
                if let Some(after) = params.after {
                    obj.insert("after_seq".into(), json!(after.seq as i64));
                }
                make(
                    methods::SESSION_HYDRATE,
                    Value::Object(obj),
                    Some(V2PendingMeta::SessionHydrate {
                        session_id: params.session_id,
                        is_incremental,
                    }),
                )
            }
            AppUiCommand::ListSessions(params) => {
                let mut obj = serde_json::Map::new();
                let workspace_root = params.cwd.as_deref().and_then(non_empty_trimmed);
                if let Some(ref ws) = workspace_root {
                    obj.insert("workspace_root".into(), Value::String(ws.clone()));
                }
                make(
                    methods::SESSION_LIST,
                    Value::Object(obj),
                    Some(V2PendingMeta::SessionList { workspace_root }),
                )
            }
            AppUiCommand::SessionRollback(params) => {
                let (to_seq, dropped_turns) =
                    self.compute_rollback_target(&params.session_id, params.num_turns);
                make(
                    methods::SESSION_ROLLBACK,
                    json!({
                        "session_id": params.session_id.0,
                        "to_seq": to_seq,
                    }),
                    Some(V2PendingMeta::SessionRollback {
                        session_id: params.session_id,
                        dropped_turns,
                    }),
                )
            }
            AppUiCommand::SessionFork(params) => {
                let mut obj = serde_json::Map::new();
                obj.insert(
                    "session_id".into(),
                    Value::String(params.session_id.0.clone()),
                );
                if let Some(title) = non_empty_trimmed(&params.new_chat_id) {
                    obj.insert("title".into(), Value::String(title));
                }
                make(
                    methods::SESSION_FORK,
                    Value::Object(obj),
                    Some(V2PendingMeta::SessionFork {
                        parent_session_id: params.session_id,
                    }),
                )
            }
            AppUiCommand::ReadSessionStatus(params) => make(
                "session/status/read",
                json!({ "session_id": params.session_id.0 }),
                Some(V2PendingMeta::SessionStatusRead {
                    session_id: params.session_id,
                }),
            ),
            AppUiCommand::GetTurnState(params) => make(
                "turn/state/get",
                json!({ "session_id": params.session_id.0 }),
                Some(V2PendingMeta::TurnStateGet {
                    session_id: params.session_id,
                    turn_id: params.turn_id,
                }),
            ),
            AppUiCommand::GetWorkspaceDiff { session_id, .. } => make(
                "diff/workspace/get",
                json!({ "session_id": session_id.0 }),
                Some(V2PendingMeta::DiffGet {
                    session_id,
                    preview_id: PreviewId::new(),
                }),
            ),
            AppUiCommand::GetDiffPreview(params) => make(
                methods::DIFF_PREVIEW_GET,
                json!({ "session_id": params.session_id.0 }),
                Some(V2PendingMeta::DiffGet {
                    session_id: params.session_id,
                    preview_id: params.preview_id,
                }),
            ),
            AppUiCommand::SubmitPrompt(params) => {
                let input = params
                    .input
                    .iter()
                    .filter_map(|item| match item {
                        InputItem::Text { text } => Some(text.as_str()),
                        InputItem::Unknown => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let mut obj = serde_json::Map::new();
                obj.insert(
                    "session_id".into(),
                    Value::String(params.session_id.0.clone()),
                );
                obj.insert("input".into(), Value::String(input));
                if !params.media.is_empty() {
                    let media: Vec<Value> = params
                        .media
                        .iter()
                        .map(|f| {
                            let mut m = serde_json::Map::new();
                            m.insert("handle".into(), Value::String(f.path.clone()));
                            m.insert("filename".into(), Value::String(basename_of_path(&f.path)));
                            if let Some(mime) = non_empty_trimmed(&f.mime) {
                                m.insert("mime_type".into(), Value::String(mime));
                            }
                            if f.size_bytes > 0 {
                                m.insert("size_bytes".into(), json!(f.size_bytes));
                            }
                            Value::Object(m)
                        })
                        .collect();
                    obj.insert("media".into(), Value::Array(media));
                }
                if let Some(effort) = params.reasoning_effort {
                    obj.insert(
                        "effort".into(),
                        Value::String(map_effort_v1_to_v2(effort).into()),
                    );
                }
                self.pending_turn_starts
                    .entry(params.session_id.clone())
                    .or_default()
                    .push_back(params.turn_id.clone());
                make(
                    methods::TURN_START,
                    Value::Object(obj),
                    Some(V2PendingMeta::TurnStart {
                        session_id: params.session_id,
                        turn_id: params.turn_id,
                    }),
                )
            }
            AppUiCommand::InterruptTurn(params) => {
                let mut obj = serde_json::Map::new();
                obj.insert("session_id".into(), Value::String(params.session_id.0));
                if let Some(server_tid) = self.lookup_server_turn_id(&params.turn_id) {
                    obj.insert("turn_id".into(), Value::String(server_tid));
                }
                make(
                    methods::TURN_INTERRUPT,
                    Value::Object(obj),
                    Some(V2PendingMeta::TurnInterrupt),
                )
            }
            AppUiCommand::RespondApproval(params) => {
                let request_id_wire = self.lookup_server_approval_id(&params.approval_id);
                let scope_lower = params
                    .approval_scope
                    .as_deref()
                    .map(|s| s.trim().to_ascii_lowercase());
                let decision = match &params.decision {
                    ApprovalDecision::Approve => {
                        if matches!(scope_lower.as_deref(), Some("session" | "tool" | "always")) {
                            "allow_session"
                        } else {
                            "allow_once"
                        }
                    }
                    ApprovalDecision::Deny => "deny",
                    ApprovalDecision::Unknown(raw) => raw.as_str(),
                };
                let mut obj = serde_json::Map::new();
                obj.insert("session_id".into(), Value::String(params.session_id.0));
                obj.insert("request_id".into(), Value::String(request_id_wire));
                obj.insert("decision".into(), Value::String(decision.to_owned()));
                if decision == "allow_session"
                    && let Some(scope) =
                        params.approval_scope.as_deref().and_then(non_empty_trimmed)
                    && !matches!(
                        scope.to_ascii_lowercase().as_str(),
                        "session" | "turn" | "once" | "always" | "tool"
                    )
                {
                    obj.insert("scope".into(), Value::String(scope));
                }
                make(methods::APPROVAL_RESPOND, Value::Object(obj), None)
            }
            AppUiCommand::ListApprovalScopes(params) => make(
                methods::APPROVAL_SCOPES_LIST,
                json!({ "session_id": params.session_id.0 }),
                Some(V2PendingMeta::ApprovalScopesList {
                    session_id: params.session_id,
                }),
            ),
            AppUiCommand::ListPermissionProfiles(params) => make(
                methods::PERMISSION_PROFILE_LIST,
                json!({ "session_id": params.session_id.0 }),
                Some(V2PendingMeta::PermissionProfileList {
                    session_id: params.session_id,
                }),
            ),
            AppUiCommand::SetPermissionProfile(params) => {
                let v2_profile = if let Some(mode) = params.update.mode {
                    map_permission_v1_mode_to_v2(mode).to_owned()
                } else {
                    self.sessions
                        .get(&params.session_id)
                        .map(|s| s.permission_profile.clone())
                        .unwrap_or_else(default_permission_profile)
                };
                make(
                    methods::PERMISSION_PROFILE_SET,
                    json!({
                        "session_id": params.session_id.0,
                        "profile": v2_profile,
                    }),
                    Some(V2PendingMeta::PermissionProfileSet {
                        session_id: params.session_id,
                    }),
                )
            }
            AppUiCommand::RespondUserQuestion(params) => {
                let request_id_wire = self.lookup_server_question_id(&params.question_id);
                let item_ids = self
                    .question_item_ids
                    .remove(&params.question_id)
                    .unwrap_or_default();
                let answers = format_user_question_answers(&item_ids, &params.answers);
                make(
                    methods::USER_QUESTION_RESPOND,
                    json!({
                        "session_id": params.session_id.0,
                        "request_id": request_id_wire,
                        "answers": answers,
                    }),
                    None,
                )
            }
            AppUiCommand::ProfileLocalCreate(params) => {
                let name = params
                    .requested_id
                    .as_deref()
                    .and_then(non_empty_trimmed)
                    .or_else(|| non_empty_trimmed(&params.name))
                    .or_else(|| non_empty_trimmed(&params.username));
                let mut obj = serde_json::Map::new();
                if let Some(name) = name {
                    obj.insert("name".into(), Value::String(name));
                }
                make(
                    "profile/local/create",
                    Value::Object(obj),
                    Some(V2PendingMeta::ProfileLocalCreate),
                )
            }
            AppUiCommand::ProfileLlmCatalog(_) => make(
                "profile/llm/catalog",
                json!({}),
                Some(V2PendingMeta::ProfileLlmCatalog),
            ),
            AppUiCommand::ProfileLlmList(params) => {
                let mut obj = serde_json::Map::new();
                if let Some(pid) = params.profile_id.as_deref().and_then(non_empty_trimmed) {
                    obj.insert("profile_id".into(), Value::String(pid));
                }
                make(
                    "profile/llm/list",
                    Value::Object(obj),
                    Some(V2PendingMeta::ProfileLlmList {
                        profile_id: params.profile_id,
                    }),
                )
            }
            AppUiCommand::ListModels(_) => make(
                "profile/llm/list",
                json!({}),
                Some(V2PendingMeta::ProfileLlmList { profile_id: None }),
            ),
            AppUiCommand::ProfileLlmUpsert(params) => {
                let provider = params.selection.family_id.trim().to_owned();
                let model = params.selection.model_id.trim().to_owned();
                let base_url = params
                    .selection
                    .route
                    .base_url
                    .as_deref()
                    .and_then(non_empty_trimmed);
                let existing_id = self.find_cached_llm_route_id(
                    Some(params.selection.route.route_id.as_str()),
                    Some(&provider),
                    base_url.as_deref(),
                    None,
                );
                let mut models = existing_id
                    .as_deref()
                    .and_then(|id| self.llm_routes.iter().find(|r| r.id == id))
                    .map(|r| r.models.clone())
                    .unwrap_or_default();
                if !model.is_empty() && !models.iter().any(|m| m == &model) {
                    models.insert(0, model.clone());
                }
                let mut obj = serde_json::Map::new();
                if let Some(id) = existing_id {
                    obj.insert("id".into(), Value::String(id));
                }
                if let Some(pid) = params.profile_id.as_deref().and_then(non_empty_trimmed) {
                    obj.insert("profile_id".into(), Value::String(pid));
                }
                obj.insert("provider".into(), Value::String(provider));
                if let Some(label) = params
                    .selection
                    .route
                    .label
                    .as_deref()
                    .and_then(non_empty_trimmed)
                {
                    obj.insert("label".into(), Value::String(label));
                }
                if let Some(url) = base_url {
                    obj.insert("base_url".into(), Value::String(url));
                }
                if let Some(key) = params.api_key {
                    let raw = key.expose_for_transport().trim();
                    if !raw.is_empty() {
                        obj.insert("api_key".into(), Value::String(raw.to_owned()));
                    }
                }
                obj.insert("models".into(), json!(models));
                obj.insert("is_default".into(), Value::Bool(params.set_primary));
                make(
                    "profile/llm/upsert",
                    Value::Object(obj),
                    Some(V2PendingMeta::ProfileLlmUpsert {
                        profile_id: params.profile_id,
                        model,
                        set_primary: params.set_primary,
                    }),
                )
            }
            AppUiCommand::ProfileLlmDelete(params) => {
                let resolved_id = self
                    .find_cached_llm_route_id(
                        Some(&params.route_id),
                        Some(&params.family_id),
                        None,
                        Some(&params.model_id),
                    )
                    .unwrap_or_else(|| params.route_id.clone());
                let mut obj = serde_json::Map::new();
                obj.insert("id".into(), Value::String(resolved_id.clone()));
                if let Some(pid) = params.profile_id.as_deref().and_then(non_empty_trimmed) {
                    obj.insert("profile_id".into(), Value::String(pid));
                }
                make(
                    "profile/llm/delete",
                    Value::Object(obj),
                    Some(V2PendingMeta::ProfileLlmDelete {
                        profile_id: params.profile_id,
                        route_id: resolved_id,
                    }),
                )
            }
            AppUiCommand::ProfileLlmSelect(params) => {
                let resolved_route_id = self.find_cached_llm_route_id(
                    Some(&params.route_id),
                    Some(&params.family_id),
                    None,
                    Some(&params.model_id),
                );
                let session_id = params
                    .session_id
                    .or_else(|| self.active_session_id.clone())
                    .unwrap_or_else(|| SessionKey("default".into()));
                let mut obj = serde_json::Map::new();
                if let Some(pid) = params.profile_id.as_deref().and_then(non_empty_trimmed) {
                    obj.insert("profile_id".into(), Value::String(pid));
                }
                obj.insert("model".into(), Value::String(params.model_id.clone()));
                if let Some(ref rid) = resolved_route_id {
                    obj.insert("route_id".into(), Value::String(rid.clone()));
                }
                make(
                    "profile/llm/select",
                    Value::Object(obj),
                    Some(V2PendingMeta::ProfileLlmSelect {
                        session_id,
                        provider: non_empty_trimmed(&params.family_id),
                        model: params.model_id,
                        route_id: resolved_route_id.or_else(|| non_empty_trimmed(&params.route_id)),
                    }),
                )
            }
            AppUiCommand::SelectModel(params) => {
                let resolved_route_id = self.find_cached_llm_route_id(
                    params.route.as_deref(),
                    params.provider.as_deref(),
                    None,
                    Some(&params.model),
                );
                let mut obj = serde_json::Map::new();
                obj.insert("model".into(), Value::String(params.model.clone()));
                if let Some(ref rid) = resolved_route_id {
                    obj.insert("route_id".into(), Value::String(rid.clone()));
                }
                make(
                    "profile/llm/select",
                    Value::Object(obj),
                    Some(V2PendingMeta::ProfileLlmSelect {
                        session_id: params.session_id,
                        provider: params.provider,
                        model: params.model,
                        route_id: resolved_route_id.or(params.route),
                    }),
                )
            }
            AppUiCommand::ProfileLlmTest(params) => {
                let wire_params = self.build_llm_test_params(
                    params.profile_id.as_deref(),
                    &params.selection,
                    params.api_key.as_ref(),
                );
                make(
                    "profile/llm/test",
                    wire_params,
                    Some(V2PendingMeta::ProfileLlmTest {
                        profile_id: params.profile_id,
                    }),
                )
            }
            AppUiCommand::ProfileLlmFetchModels(params) => {
                let wire_params = self.build_llm_test_params(
                    params.profile_id.as_deref(),
                    &params.selection,
                    params.api_key.as_ref(),
                );
                make(
                    "profile/llm/fetch_models",
                    wire_params,
                    Some(V2PendingMeta::ProfileLlmFetchModels),
                )
            }
            AppUiCommand::ListMcpStatus(params) => make(
                APPUI_METHOD_MCP_STATUS_LIST,
                json!({}),
                Some(V2PendingMeta::McpStatusList {
                    session_id: params.session_id,
                    include_disabled: params.include_disabled,
                }),
            ),
            AppUiCommand::ListMcpConfig(params) => {
                let mut obj = serde_json::Map::new();
                if let Some(pid) = params.profile_id.as_deref().and_then(non_empty_trimmed) {
                    obj.insert("profile_id".into(), Value::String(pid));
                }
                make(
                    APPUI_METHOD_MCP_STATUS_LIST,
                    Value::Object(obj),
                    Some(V2PendingMeta::McpConfigList {
                        session_id: params.session_id,
                        profile_id: params.profile_id,
                        include_disabled: params.include_disabled,
                    }),
                )
            }
            AppUiCommand::UpsertMcpConfig(params) => {
                let transport = mcp_config_value_to_v2_transport(&params.config);
                if let Some(existing_id) = self.mcp_connector_ids.get(&params.server).cloned() {
                    let mut obj = serde_json::Map::new();
                    obj.insert("id".into(), Value::String(existing_id));
                    obj.insert("name".into(), Value::String(params.server.clone()));
                    obj.insert("transport".into(), transport);
                    if let Some(enabled) = params.enabled {
                        obj.insert("enabled".into(), Value::Bool(enabled));
                    }
                    make(
                        "mcp/connector/update",
                        Value::Object(obj),
                        Some(V2PendingMeta::McpConfigUpsert {
                            profile_id: params.profile_id,
                            server: params.server,
                        }),
                    )
                } else {
                    let mut obj = serde_json::Map::new();
                    if let Some(pid) = params.profile_id.as_deref().and_then(non_empty_trimmed) {
                        obj.insert("profile_id".into(), Value::String(pid));
                    }
                    obj.insert("name".into(), Value::String(params.server.clone()));
                    obj.insert("transport".into(), transport);
                    obj.insert(
                        "enabled".into(),
                        Value::Bool(params.enabled.unwrap_or(true)),
                    );
                    make(
                        "mcp/connector/create",
                        Value::Object(obj),
                        Some(V2PendingMeta::McpConfigUpsert {
                            profile_id: params.profile_id,
                            server: params.server,
                        }),
                    )
                }
            }
            AppUiCommand::DeleteMcpConfig(params) => {
                let id = self
                    .mcp_connector_ids
                    .get(&params.server)
                    .cloned()
                    .unwrap_or_else(|| params.server.clone());
                make(
                    "mcp/connector/delete",
                    json!({ "id": id }),
                    Some(V2PendingMeta::McpConfigDelete {
                        profile_id: params.profile_id,
                        server: params.server,
                    }),
                )
            }
            AppUiCommand::SetMcpConfigEnabled(params) => {
                let id = self
                    .mcp_connector_ids
                    .get(&params.server)
                    .cloned()
                    .unwrap_or_else(|| params.server.clone());
                make(
                    "mcp/connector/set_enabled",
                    json!({ "id": id, "enabled": params.enabled }),
                    Some(V2PendingMeta::McpConfigSetEnabled {
                        profile_id: params.profile_id,
                        server: params.server,
                        enabled: params.enabled,
                    }),
                )
            }
            AppUiCommand::TestMcpConfig(params) => {
                let id = self
                    .mcp_connector_ids
                    .get(&params.server)
                    .cloned()
                    .unwrap_or_else(|| params.server.clone());
                make(
                    "mcp/connector/reconnect",
                    json!({ "id": id }),
                    Some(V2PendingMeta::McpConfigTest {
                        session_id: params.session_id,
                        profile_id: params.profile_id,
                        server: params.server,
                    }),
                )
            }
            AppUiCommand::ListToolStatus(params) => make(
                "tool/status/list",
                json!({}),
                Some(V2PendingMeta::ToolStatusList {
                    session_id: params.session_id,
                }),
            ),
            AppUiCommand::ProfileSkillsList(params) => {
                let mut obj = serde_json::Map::new();
                if let Some(pid) = params.profile_id.as_deref().and_then(non_empty_trimmed) {
                    obj.insert("profile_id".into(), Value::String(pid));
                }
                make(
                    "skill/list",
                    Value::Object(obj),
                    Some(V2PendingMeta::ProfileSkillsList {
                        profile_id: params.profile_id,
                    }),
                )
            }
            AppUiCommand::ProfileSkillsInstall(params) => make(
                "skill/install",
                json!({ "source": params.repo }),
                Some(V2PendingMeta::ProfileSkillsInstall {
                    profile_id: params.profile_id,
                }),
            ),
            AppUiCommand::ProfileSkillsRemove(params) => make(
                "skill/remove",
                json!({ "name": params.name }),
                Some(V2PendingMeta::ProfileSkillsRemove {
                    profile_id: params.profile_id,
                }),
            ),
            other => {
                let request = super::rpc_request_from_command(request_id, other)?;
                Ok(TranslatedRequest {
                    request,
                    meta: None,
                })
            }
        }
    }

    fn build_llm_test_params(
        &self,
        profile_id: Option<&str>,
        selection: &crate::model::LlmSelectionConfig,
        api_key: Option<&crate::model::SecretString>,
    ) -> Value {
        let provider = non_empty_trimmed(&selection.family_id);
        let base_url = selection
            .route
            .base_url
            .as_deref()
            .and_then(non_empty_trimmed);
        let existing_id = self.find_cached_llm_route_id(
            Some(selection.route.route_id.as_str()),
            provider.as_deref(),
            base_url.as_deref(),
            None,
        );
        let mut obj = serde_json::Map::new();
        if let Some(id) = existing_id {
            obj.insert("id".into(), Value::String(id));
        }
        if let Some(pid) = profile_id.and_then(non_empty_trimmed) {
            obj.insert("profile_id".into(), Value::String(pid));
        }
        if let Some(prov) = provider {
            obj.insert("provider".into(), Value::String(prov));
        }
        if let Some(url) = base_url {
            obj.insert("base_url".into(), Value::String(url));
        }
        if let Some(key) = api_key {
            let raw = key.expose_for_transport().trim();
            if !raw.is_empty() {
                obj.insert("api_key".into(), Value::String(raw.to_owned()));
            }
        }
        Value::Object(obj)
    }

    // -----------------------------------------------------------------------
    // Inbound response translation (v2 RPC result -> v1 RPC result / follow-up)
    // -----------------------------------------------------------------------

    pub(super) fn translate_response(
        &mut self,
        meta: V2PendingMeta,
        result: Value,
    ) -> Result<TranslatedResponse> {
        match meta {
            V2PendingMeta::Capabilities => Ok(TranslatedResponse::Value(
                self.normalize_capabilities_result(result)?,
            )),
            V2PendingMeta::SessionOpen => {
                let v2: V2SessionOpenResult =
                    serde_json::from_value(result).wrap_err("invalid v2 session/open result")?;
                let sid = SessionKey(v2.session.session_id.clone());
                self.active_session_id = Some(sid.clone());
                self.last_message_seq
                    .entry(sid.clone())
                    .or_insert(v2.session.message_count as i64);
                let opened = SessionOpened {
                    session_id: sid.clone(),
                    active_profile_id: non_empty_trimmed(&v2.session.profile_id),
                    workspace_root: non_empty_trimmed(&v2.session.workspace_root),
                    context: None,
                    context_state: None,
                    cursor: Some(UiCursor {
                        stream: v2.session.session_id.clone(),
                        seq: v2.session.message_count as u64,
                    }),
                    panes: None,
                    capabilities: self.cached_capabilities_or_default(),
                    reasoning_effort: map_effort_v2_to_v1(v2.session.effort.as_deref()),
                    accepted_client_commands: None,
                    work_mode: None,
                };
                self.sessions.insert(sid, v2.session);
                let out = SessionOpenResult {
                    opened,
                    session_ref: None,
                    created: Some(v2.created),
                };
                Ok(TranslatedResponse::Value(serde_json::to_value(out)?))
            }
            V2PendingMeta::SessionHydrate {
                session_id,
                is_incremental,
            } => {
                let hydrated =
                    self.translate_hydrate_result(&session_id, is_incremental, result)?;
                Ok(TranslatedResponse::Value(serde_json::to_value(hydrated)?))
            }
            V2PendingMeta::SessionList { workspace_root } => {
                let v2: V2SessionListResult =
                    serde_json::from_value(result).wrap_err("invalid v2 session/list result")?;
                let mut rows = Vec::with_capacity(v2.sessions.len());
                let mut first_profile_id = None;
                for s in v2.sessions {
                    if first_profile_id.is_none() {
                        first_profile_id = non_empty_trimmed(&s.profile_id);
                    }
                    rows.push(json!({
                        "id": s.session_id,
                        "title": s.title,
                        "message_count": s.message_count,
                        "updated_at": s.updated_at,
                        "workspace_root": s.workspace_root,
                        "profile_id": s.profile_id,
                    }));
                    self.sessions.insert(SessionKey(s.session_id.clone()), s);
                }
                let mut out = serde_json::Map::new();
                out.insert("sessions".into(), Value::Array(rows));
                if let Some(ws) = workspace_root {
                    out.insert("workspace_root".into(), Value::String(ws));
                    if let Some(pid) = first_profile_id {
                        out.insert("profile_id".into(), Value::String(pid));
                    }
                }
                // Validate that our shape decodes into v1 `SessionListResult`.
                let typed: SessionListResult = serde_json::from_value(Value::Object(out))?;
                Ok(TranslatedResponse::Value(serde_json::to_value(typed)?))
            }
            V2PendingMeta::SessionRollback {
                session_id,
                dropped_turns,
            } => {
                let ack: V2SessionRollbackAck = serde_json::from_value(result)
                    .wrap_err("invalid v2 session/rollback result")?;
                let effective_dropped = if ack.ok { dropped_turns } else { 0 };
                Ok(TranslatedResponse::FollowUp(FollowUpRequest {
                    wire_method: methods::SESSION_HYDRATE.to_owned(),
                    logical_method: methods::SESSION_ROLLBACK.to_owned(),
                    params: json!({ "session_id": session_id.0 }),
                    meta: V2PendingMeta::SessionRollbackHydrate {
                        session_id,
                        dropped_turns: effective_dropped,
                    },
                }))
            }
            V2PendingMeta::SessionRollbackHydrate {
                session_id,
                dropped_turns,
            } => {
                let thread = self.translate_hydrate_result(&session_id, false, result)?;
                let out = SessionRollbackResult {
                    dropped_turns,
                    thread,
                };
                Ok(TranslatedResponse::Value(serde_json::to_value(out)?))
            }
            V2PendingMeta::SessionFork { parent_session_id } => {
                let v2: V2SessionForkResult =
                    serde_json::from_value(result).wrap_err("invalid v2 session/fork result")?;
                let new_sid = SessionKey(v2.session.session_id.clone());
                let copied_messages = v2.session.message_count as u32;
                self.sessions.insert(new_sid.clone(), v2.session);
                let out = SessionForkResult {
                    new_session_id: new_sid,
                    parent_session_id,
                    copied_messages,
                };
                Ok(TranslatedResponse::Value(serde_json::to_value(out)?))
            }
            V2PendingMeta::SessionStatusRead { session_id } => {
                let snap: V2TurnStateSnapshot = serde_json::from_value(result)
                    .wrap_err("invalid v2 session/status/read result")?;
                let sid = if snap.session_id.is_empty() {
                    session_id
                } else {
                    SessionKey(snap.session_id.clone())
                };
                let active_turn_id = if snap.running {
                    snap.active_turn_id
                        .as_deref()
                        .map(|tid| self.resolve_server_turn_id(&sid, tid))
                } else {
                    None
                };
                let cached = self.sessions.get(&sid).cloned();
                let model_name = cached
                    .as_ref()
                    .and_then(|s| s.model.clone())
                    .or_else(|| self.llm_default_model.clone());
                let model = model_name.map(|m| {
                    let route = self
                        .llm_routes
                        .iter()
                        .find(|r| r.models.iter().any(|rm| rm.trim() == m.trim()))
                        .or_else(|| self.llm_routes.iter().find(|r| r.is_default));
                    let provider = route
                        .map(|r| r.provider.clone())
                        .unwrap_or_else(|| "default".into());
                    ModelStatus {
                        model: m.clone(),
                        provider: provider.clone(),
                        title: Some(format!("{provider} / {m}")),
                        family: Some(provider),
                        route: route.map(|r| r.id.clone()),
                        selected: true,
                        available: Some(true),
                        queue_mode: None,
                        qoe_policy: None,
                    }
                });
                let perm_label = cached
                    .as_ref()
                    .map(|s| map_permission_v2_to_status_label(&s.permission_profile).to_owned());
                let network = cached.as_ref().map(|s| {
                    if s.permission_profile.eq_ignore_ascii_case("full") {
                        "allow".into()
                    } else {
                        "deny".into()
                    }
                });
                let workspace_root = cached
                    .as_ref()
                    .and_then(|s| non_empty_trimmed(&s.workspace_root));
                let out = SessionStatusReadResult {
                    session_id: sid,
                    runtime_mode: Some("solo".into()),
                    profile_id: cached
                        .as_ref()
                        .and_then(|s| non_empty_trimmed(&s.profile_id)),
                    cwd: workspace_root.clone(),
                    workspace_root,
                    active_turn_id,
                    runtime_policy_stamp: None,
                    model,
                    permission_profile: perm_label.clone(),
                    approval_policy: None,
                    sandbox_mode: perm_label,
                    sandbox: None,
                    filesystem_scope: None,
                    network,
                    tool_policy_id: None,
                    mcp_servers: Vec::new(),
                    memory_scope: None,
                    health: None,
                    mcp_summary: None,
                    tool_summary: None,
                    usage: None,
                    cursor: None,
                    capabilities: self.cached_capabilities.clone(),
                };
                Ok(TranslatedResponse::Value(serde_json::to_value(out)?))
            }
            V2PendingMeta::TurnStateGet {
                session_id,
                turn_id,
            } => {
                let snap: V2TurnStateSnapshot =
                    serde_json::from_value(result).wrap_err("invalid v2 turn/state/get result")?;
                let active_match = snap.running
                    && snap
                        .active_turn_id
                        .as_deref()
                        .map(|tid| self.resolve_server_turn_id(&session_id, tid))
                        .is_some_and(|resolved| resolved == turn_id);
                let out = TurnStateGetResult {
                    session_id,
                    turn_id,
                    state: if active_match {
                        TurnLifecycleState::Active
                    } else {
                        TurnLifecycleState::Unknown
                    },
                    context: None,
                    context_state: None,
                    started_at: if active_match { snap.started_at } else { None },
                    completed_at: None,
                    completed_at_durable: None,
                    thread_id: None,
                    committed_seqs: Vec::new(),
                    running: Some(active_match),
                };
                Ok(TranslatedResponse::Value(serde_json::to_value(out)?))
            }
            V2PendingMeta::DiffGet {
                session_id,
                preview_id,
            } => {
                let v2: V2DiffResult =
                    serde_json::from_value(result).wrap_err("invalid v2 diff result")?;
                let files = parse_unified_git_diff(&v2.diff, &v2.files_changed);
                let out = DiffPreviewGetResult {
                    status: "ready".into(),
                    source: "git_diff".into(),
                    preview: DiffPreview {
                        session_id,
                        preview_id,
                        title: Some("Workspace diff".into()),
                        files,
                    },
                };
                Ok(TranslatedResponse::Value(serde_json::to_value(out)?))
            }
            V2PendingMeta::TurnStart {
                session_id,
                turn_id,
            } => {
                let v2: V2TurnStartResult =
                    serde_json::from_value(result).wrap_err("invalid v2 turn/start result")?;
                let sid = if v2.session_id.is_empty() {
                    session_id
                } else {
                    SessionKey(v2.session_id)
                };
                self.complete_turn_start(&sid, &turn_id, &v2.turn_id);
                let next_seq = self.last_message_seq.get(&sid).copied().unwrap_or(0) + 1;
                self.last_message_seq.insert(sid.clone(), next_seq);
                self.user_message_seqs
                    .entry(sid)
                    .or_default()
                    .push(next_seq);
                Ok(TranslatedResponse::Silent)
            }
            V2PendingMeta::TurnInterrupt => {
                let v2: V2TurnInterruptResult =
                    serde_json::from_value(result).wrap_err("invalid v2 turn/interrupt result")?;
                let out = TurnInterruptResult {
                    interrupted: v2.interrupted,
                    reason: None,
                    terminal_state: None,
                    ack_timeout: None,
                };
                Ok(TranslatedResponse::Value(serde_json::to_value(out)?))
            }
            V2PendingMeta::ApprovalScopesList { session_id } => {
                let v2: V2ApprovalScopesListResult = serde_json::from_value(result)
                    .wrap_err("invalid v2 approval/scopes/list result")?;
                let out = ApprovalScopesListResult {
                    scopes: v2
                        .scopes
                        .into_iter()
                        .map(|s| ApprovalScopeEntry {
                            session_id: session_id.clone(),
                            scope: "session".into(),
                            scope_match: s.scope,
                            decision: ApprovalDecision::Approve,
                            turn_id: None,
                        })
                        .collect(),
                };
                Ok(TranslatedResponse::Value(serde_json::to_value(out)?))
            }
            V2PendingMeta::PermissionProfileList { session_id } => {
                let v2: V2PermissionProfileListResult = serde_json::from_value(result)
                    .wrap_err("invalid v2 permission/profile/list result")?;
                let current_raw = v2
                    .current_profile
                    .clone()
                    .or_else(|| {
                        self.sessions
                            .get(&session_id)
                            .map(|s| s.permission_profile.clone())
                    })
                    .unwrap_or_else(default_permission_profile);
                if let Some(cached) = self.sessions.get_mut(&session_id) {
                    cached.permission_profile = current_raw.clone();
                }
                let out = PermissionProfileListResult {
                    session_id,
                    current: map_permission_v2_to_v1(&current_raw),
                    profiles: vec![
                        map_permission_v2_to_v1("read_only"),
                        map_permission_v2_to_v1("sandbox"),
                        map_permission_v2_to_v1("full"),
                    ],
                };
                Ok(TranslatedResponse::Value(serde_json::to_value(out)?))
            }
            V2PendingMeta::PermissionProfileSet { session_id } => {
                let v2: V2PermissionProfileSetResult = serde_json::from_value(result)
                    .wrap_err("invalid v2 permission/profile/set result")?;
                if v2.ok
                    && let Some(cached) = self.sessions.get_mut(&session_id)
                {
                    cached.permission_profile = v2.profile.clone();
                }
                let out = PermissionProfileSetResult {
                    session_id,
                    current: map_permission_v2_to_v1(&v2.profile),
                    applied: v2.ok,
                };
                Ok(TranslatedResponse::Value(serde_json::to_value(out)?))
            }
            V2PendingMeta::ProfileLocalCreate => {
                let v2: V2ProfileLocalCreateResult = serde_json::from_value(result)
                    .wrap_err("invalid v2 profile/local/create result")?;
                let name = non_empty_trimmed(&v2.user.name).unwrap_or(v2.profile.name);
                let out = ProfileLocalCreateResult {
                    profile_id: v2.profile.id,
                    user_id: v2.user.id.clone(),
                    name,
                    username: v2.user.id,
                    email: v2.user.email,
                    created: v2.created,
                    runtime_mode: "solo".into(),
                };
                Ok(TranslatedResponse::Value(serde_json::to_value(out)?))
            }
            V2PendingMeta::ProfileLlmCatalog => {
                let v2: V2LlmCatalogResult = serde_json::from_value(result)
                    .wrap_err("invalid v2 profile/llm/catalog result")?;
                let mut families = serde_json::Map::new();
                for item in v2.providers {
                    let env = default_env_for_provider(&item.provider);
                    let models: Vec<Value> = item
                        .default_models
                        .iter()
                        .map(|model_id| {
                            json!({
                                "id": model_id,
                                "endpoints": [{
                                    "id": item.provider,
                                    "label": item.display_name,
                                    "base_url": item.default_base_url,
                                    "api_key_env": env,
                                    "api_type": item.provider,
                                }],
                            })
                        })
                        .collect();
                    families.insert(
                        item.provider.clone(),
                        json!({
                            "label": item.display_name,
                            "env": env,
                            "api_type": item.provider,
                            "base_url": item.default_base_url,
                            "models": models,
                        }),
                    );
                }
                Ok(TranslatedResponse::Value(json!({ "families": families })))
            }
            V2PendingMeta::ProfileLlmList { profile_id } => {
                let v2: V2LlmListResult = serde_json::from_value(result)
                    .wrap_err("invalid v2 profile/llm/list result")?;
                self.llm_routes = v2.routes;
                self.llm_default_model = v2.default_model;
                let resolved_profile = profile_id.or_else(|| {
                    self.llm_routes
                        .first()
                        .and_then(|r| non_empty_trimmed(&r.profile_id))
                });
                let (primary, fallbacks) = split_routes_primary_and_fallbacks_json(
                    &self.llm_routes,
                    self.llm_default_model.as_deref(),
                );
                let mut out = serde_json::Map::new();
                if let Some(pid) = resolved_profile {
                    out.insert("profile_id".into(), Value::String(pid));
                }
                if let Some(p) = primary {
                    out.insert("primary".into(), p);
                }
                out.insert("fallbacks".into(), Value::Array(fallbacks));
                Ok(TranslatedResponse::Value(Value::Object(out)))
            }
            V2PendingMeta::ProfileLlmUpsert {
                profile_id,
                model,
                set_primary,
            } => {
                let v2: V2LlmUpsertResult = serde_json::from_value(result)
                    .wrap_err("invalid v2 profile/llm/upsert result")?;
                if v2.route.is_default {
                    for route in &mut self.llm_routes {
                        route.is_default = false;
                    }
                }
                if let Some(slot) = self.llm_routes.iter_mut().find(|r| r.id == v2.route.id) {
                    *slot = v2.route.clone();
                } else {
                    self.llm_routes.push(v2.route.clone());
                }
                if set_primary && !model.is_empty() {
                    self.llm_default_model = Some(model);
                }
                let (primary, fallbacks) = split_routes_primary_and_fallbacks_json(
                    &self.llm_routes,
                    self.llm_default_model.as_deref(),
                );
                let mut out = serde_json::Map::new();
                if let Some(pid) = profile_id.or_else(|| non_empty_trimmed(&v2.route.profile_id)) {
                    out.insert("profile_id".into(), Value::String(pid));
                }
                if let Some(p) = primary {
                    out.insert("primary".into(), p);
                }
                out.insert("fallbacks".into(), Value::Array(fallbacks));
                out.insert("applied".into(), Value::Bool(true));
                out.insert(
                    "message".into(),
                    Value::String(format!("Saved provider route {}", v2.route.provider)),
                );
                Ok(TranslatedResponse::Value(Value::Object(out)))
            }
            V2PendingMeta::ProfileLlmDelete {
                profile_id,
                route_id,
            } => {
                let v2: V2LlmDeleteResult = serde_json::from_value(result)
                    .wrap_err("invalid v2 profile/llm/delete result")?;
                if v2.ok {
                    self.llm_routes.retain(|r| r.id != route_id);
                }
                let (primary, fallbacks) = split_routes_primary_and_fallbacks_json(
                    &self.llm_routes,
                    self.llm_default_model.as_deref(),
                );
                let mut out = serde_json::Map::new();
                if let Some(pid) = profile_id {
                    out.insert("profile_id".into(), Value::String(pid));
                }
                if let Some(p) = primary {
                    out.insert("primary".into(), p);
                }
                out.insert("fallbacks".into(), Value::Array(fallbacks));
                out.insert("applied".into(), Value::Bool(v2.ok));
                out.insert(
                    "message".into(),
                    Value::String(if v2.ok {
                        "Removed provider route".into()
                    } else {
                        "Provider route not found".into()
                    }),
                );
                Ok(TranslatedResponse::Value(Value::Object(out)))
            }
            V2PendingMeta::ProfileLlmSelect {
                session_id,
                provider,
                model,
                route_id,
            } => {
                let v2: V2LlmSelectResult = serde_json::from_value(result)
                    .wrap_err("invalid v2 profile/llm/select result")?;
                let selected_model = v2.profile.default_model.unwrap_or(model);
                self.llm_default_model = Some(selected_model.clone());
                if let Some(ref rid) = route_id {
                    for route in &mut self.llm_routes {
                        route.is_default = route.id == *rid;
                    }
                }
                if let Some(cached) = self.sessions.get_mut(&session_id) {
                    cached.model = Some(selected_model.clone());
                }
                let resolved_provider = provider
                    .or_else(|| {
                        route_id.as_deref().and_then(|rid| {
                            self.llm_routes
                                .iter()
                                .find(|r| r.id == rid)
                                .map(|r| r.provider.clone())
                        })
                    })
                    .or_else(|| {
                        self.llm_routes
                            .iter()
                            .find(|r| r.models.iter().any(|m| m.trim() == selected_model.trim()))
                            .map(|r| r.provider.clone())
                    })
                    .unwrap_or_else(|| "default".into());
                let out = ModelSelectResult {
                    session_id,
                    selected: ModelStatus {
                        model: selected_model.clone(),
                        provider: resolved_provider.clone(),
                        title: Some(format!("{resolved_provider} / {selected_model}")),
                        family: Some(resolved_provider),
                        route: route_id,
                        selected: true,
                        available: Some(true),
                        queue_mode: None,
                        qoe_policy: None,
                    },
                    applied: true,
                    restart_required: false,
                    runtime_disposition: Some("reloaded".into()),
                    runtime_error: None,
                    runtime_policy_stamp: None,
                };
                Ok(TranslatedResponse::Value(serde_json::to_value(out)?))
            }
            V2PendingMeta::ProfileLlmTest { profile_id } => {
                let v2: V2LlmTestResult = serde_json::from_value(result)
                    .wrap_err("invalid v2 profile/llm/test result")?;
                let (primary, fallbacks) = split_routes_primary_and_fallbacks_json(
                    &self.llm_routes,
                    self.llm_default_model.as_deref(),
                );
                let mut out = serde_json::Map::new();
                if let Some(pid) = profile_id {
                    out.insert("profile_id".into(), Value::String(pid));
                }
                if let Some(p) = primary {
                    out.insert("primary".into(), p);
                }
                out.insert("fallbacks".into(), Value::Array(fallbacks));
                out.insert("applied".into(), Value::Bool(v2.ok));
                if v2.ok {
                    out.insert(
                        "message".into(),
                        Value::String(
                            v2.message
                                .unwrap_or_else(|| "Provider connection verified".into()),
                        ),
                    );
                } else {
                    out.insert(
                        "error".into(),
                        Value::String(v2.message.unwrap_or_else(|| match v2.status_code {
                            Some(code) => format!("Provider test failed (HTTP {code})"),
                            None => "Provider test failed".into(),
                        })),
                    );
                }
                Ok(TranslatedResponse::Value(Value::Object(out)))
            }
            V2PendingMeta::ProfileLlmFetchModels => {
                let v2: V2LlmTestResult = serde_json::from_value(result)
                    .wrap_err("invalid v2 profile/llm/fetch_models result")?;
                let mut obj = serde_json::Map::new();
                obj.insert("models".into(), json!(v2.models));
                if let Some(msg) = v2.message {
                    obj.insert("reason".into(), Value::String(msg));
                }
                Ok(TranslatedResponse::Value(Value::Object(obj)))
            }
            V2PendingMeta::McpStatusList {
                session_id,
                include_disabled,
            } => {
                let v2: V2McpStatusListResult =
                    serde_json::from_value(result).wrap_err("invalid v2 mcp/status/list result")?;
                let mut servers = Vec::new();
                for item in v2.connectors {
                    self.mcp_connector_ids
                        .insert(item.connector.name.clone(), item.connector.id.clone());
                    self.mcp_connectors
                        .insert(item.connector.name.clone(), item.connector.clone());
                    if !include_disabled && !item.connector.enabled {
                        continue;
                    }
                    let (transport, endpoint) = v2_transport_summary(&item.connector.transport);
                    servers.push(McpStatus {
                        server: item.connector.name,
                        status: map_mcp_state(&item.state),
                        transport: Some(transport),
                        endpoint,
                        tool_count: Some(item.tools.len() as u32),
                        detail: None,
                        last_error: item.error,
                    });
                }
                let out = McpStatusListResult {
                    session_id,
                    servers,
                };
                Ok(TranslatedResponse::Value(serde_json::to_value(out)?))
            }
            V2PendingMeta::McpConfigList {
                session_id,
                profile_id,
                include_disabled,
            } => {
                let v2: V2McpStatusListResult = serde_json::from_value(result)
                    .wrap_err("invalid v2 mcp/status/list result for config list")?;
                let mut servers = Vec::new();
                for item in v2.connectors {
                    self.mcp_connector_ids
                        .insert(item.connector.name.clone(), item.connector.id.clone());
                    self.mcp_connectors
                        .insert(item.connector.name.clone(), item.connector.clone());
                    if !include_disabled && !item.connector.enabled {
                        continue;
                    }
                    servers.push(v2_connector_to_config_entry(
                        &item.connector,
                        Some(map_mcp_state(&item.state)),
                        Some(item.tools.len() as u32),
                        item.error,
                    ));
                }
                let out = McpConfigListResult {
                    session_id,
                    profile_id,
                    servers,
                };
                Ok(TranslatedResponse::Value(serde_json::to_value(out)?))
            }
            V2PendingMeta::McpConfigUpsert { profile_id, server } => {
                let v2: V2McpConnectorSingleResult = serde_json::from_value(result)
                    .wrap_err("invalid v2 mcp/connector upsert result")?;
                self.mcp_connector_ids
                    .insert(v2.connector.name.clone(), v2.connector.id.clone());
                self.mcp_connectors
                    .insert(v2.connector.name.clone(), v2.connector.clone());
                let entry = v2_connector_to_config_entry(&v2.connector, None, None, None);
                let out = McpConfigMutationResult {
                    session_id: None,
                    profile_id: profile_id.or_else(|| non_empty_trimmed(&v2.connector.profile_id)),
                    ok: true,
                    applied: true,
                    server: Some(if v2.connector.name.is_empty() {
                        server
                    } else {
                        v2.connector.name
                    }),
                    entry: Some(entry),
                    message: Some("MCP connector saved".into()),
                };
                Ok(TranslatedResponse::Value(serde_json::to_value(out)?))
            }
            V2PendingMeta::McpConfigDelete { profile_id, server } => {
                let v2: V2McpOkResult = serde_json::from_value(result)
                    .wrap_err("invalid v2 mcp/connector/delete result")?;
                if v2.ok {
                    self.mcp_connector_ids.remove(&server);
                    self.mcp_connectors.remove(&server);
                }
                let out = McpConfigMutationResult {
                    session_id: None,
                    profile_id,
                    ok: v2.ok,
                    applied: v2.ok,
                    server: Some(server),
                    entry: None,
                    message: Some(if v2.ok {
                        "MCP connector deleted".into()
                    } else {
                        "MCP connector not found".into()
                    }),
                };
                Ok(TranslatedResponse::Value(serde_json::to_value(out)?))
            }
            V2PendingMeta::McpConfigSetEnabled {
                profile_id,
                server,
                enabled,
            } => {
                let v2: V2McpOkResult = serde_json::from_value(result)
                    .wrap_err("invalid v2 mcp/connector/set_enabled result")?;
                let entry = if v2.ok {
                    if let Some(conn) = self.mcp_connectors.get_mut(&server) {
                        conn.enabled = enabled;
                        Some(v2_connector_to_config_entry(conn, None, None, None))
                    } else {
                        None
                    }
                } else {
                    None
                };
                let out = McpConfigMutationResult {
                    session_id: None,
                    profile_id,
                    ok: v2.ok,
                    applied: v2.ok,
                    server: Some(server),
                    entry,
                    message: Some(if v2.ok {
                        if enabled {
                            "MCP connector enabled".into()
                        } else {
                            "MCP connector disabled".into()
                        }
                    } else {
                        "MCP connector not found".into()
                    }),
                };
                Ok(TranslatedResponse::Value(serde_json::to_value(out)?))
            }
            V2PendingMeta::McpConfigTest {
                session_id,
                profile_id,
                server,
            } => {
                let v2: V2McpReconnectResult = serde_json::from_value(result)
                    .wrap_err("invalid v2 mcp/connector/reconnect result")?;
                self.mcp_connector_ids.insert(
                    v2.status.connector.name.clone(),
                    v2.status.connector.id.clone(),
                );
                self.mcp_connectors.insert(
                    v2.status.connector.name.clone(),
                    v2.status.connector.clone(),
                );
                let ok = v2.status.state.eq_ignore_ascii_case("connected");
                let state = map_mcp_state(&v2.status.state);
                let entry = v2_connector_to_config_entry(
                    &v2.status.connector,
                    Some(state.clone()),
                    Some(v2.status.tools.len() as u32),
                    v2.status.error.clone(),
                );
                let out = McpConfigMutationResult {
                    session_id,
                    profile_id,
                    ok,
                    applied: false,
                    server: Some(if v2.status.connector.name.is_empty() {
                        server
                    } else {
                        v2.status.connector.name
                    }),
                    entry: Some(entry),
                    message: v2
                        .status
                        .error
                        .or_else(|| Some(format!("MCP connector {state}"))),
                };
                Ok(TranslatedResponse::Value(serde_json::to_value(out)?))
            }
            V2PendingMeta::ToolStatusList { session_id } => {
                let v2: V2ToolStatusListResult = serde_json::from_value(result)
                    .wrap_err("invalid v2 tool/status/list result")?;
                let tools = v2
                    .tools
                    .into_iter()
                    .map(|t| ToolStatus {
                        tool: t.name,
                        title: t.description,
                        source: non_empty_trimmed(&t.source),
                        enabled: t.enabled,
                        visible: t.enabled,
                        tags: Vec::new(),
                        risk: None,
                        policy_id: None,
                        denial: None,
                    })
                    .collect();
                let out = ToolStatusListResult {
                    session_id,
                    policy_id: None,
                    coding_tool_contract: None,
                    tools,
                };
                Ok(TranslatedResponse::Value(serde_json::to_value(out)?))
            }
            V2PendingMeta::ProfileSkillsList { profile_id } => {
                let v2: V2SkillListResult =
                    serde_json::from_value(result).wrap_err("invalid v2 skill/list result")?;
                let skills: Vec<ProfileSkillEntry> = v2
                    .skills
                    .into_iter()
                    .map(|s| ProfileSkillEntry {
                        name: s.name,
                        version: None,
                        tool_count: 0,
                        source_repo: non_empty_trimmed(&s.path),
                        installed: true,
                        status: s.description.or_else(|| Some("installed".into())),
                    })
                    .collect();
                let out = ProfileSkillsListResult {
                    profile_id,
                    count: skills.len(),
                    skills,
                };
                Ok(TranslatedResponse::Value(serde_json::to_value(out)?))
            }
            V2PendingMeta::ProfileSkillsInstall { profile_id } => {
                let v2: V2SkillInstallResult =
                    serde_json::from_value(result).wrap_err("invalid v2 skill/install result")?;
                let out = ProfileSkillsMutationResult {
                    profile_id,
                    ok: true,
                    installed: vec![v2.skill.name.clone()],
                    skipped: Vec::new(),
                    deps_installed: Vec::new(),
                    removed: None,
                    message: Some(format!("Installed skill {}", v2.skill.name)),
                };
                Ok(TranslatedResponse::Value(serde_json::to_value(out)?))
            }
            V2PendingMeta::ProfileSkillsRemove { profile_id } => {
                let v2: V2SkillRemoveResult =
                    serde_json::from_value(result).wrap_err("invalid v2 skill/remove result")?;
                let out = ProfileSkillsMutationResult {
                    profile_id,
                    ok: v2.ok,
                    installed: Vec::new(),
                    skipped: Vec::new(),
                    deps_installed: Vec::new(),
                    removed: v2.ok.then_some(v2.name),
                    message: Some(if v2.ok {
                        "Removed skill".into()
                    } else {
                        "Skill not found".into()
                    }),
                };
                Ok(TranslatedResponse::Value(serde_json::to_value(out)?))
            }
        }
    }

    fn translate_hydrate_result(
        &mut self,
        requested_session_id: &SessionKey,
        is_incremental: bool,
        result: Value,
    ) -> Result<SessionHydrateResult> {
        let v2: V2SessionHydrateResult =
            serde_json::from_value(result).wrap_err("invalid v2 session/hydrate result")?;
        let sid = if v2.session.session_id.is_empty() {
            requested_session_id.clone()
        } else {
            SessionKey(v2.session.session_id.clone())
        };
        self.active_session_id = Some(sid.clone());

        let max_msg_seq = v2
            .messages
            .iter()
            .map(|m| m.seq)
            .max()
            .unwrap_or(v2.session.message_count as i64);
        if !is_incremental {
            let user_seqs = v2
                .messages
                .iter()
                .filter(|m| m.role == "user")
                .map(|m| m.seq)
                .collect();
            self.user_message_seqs.insert(sid.clone(), user_seqs);
            self.last_message_seq.insert(sid.clone(), max_msg_seq);
        } else {
            let entry = self.user_message_seqs.entry(sid.clone()).or_default();
            let last_user = entry.last().copied().unwrap_or(0);
            for m in &v2.messages {
                if m.role == "user" && m.seq > last_user {
                    entry.push(m.seq);
                }
            }
            let prev_max = self.last_message_seq.get(&sid).copied().unwrap_or(0);
            self.last_message_seq
                .insert(sid.clone(), prev_max.max(max_msg_seq));
        }

        let mut hydrated_messages = Vec::with_capacity(v2.messages.len());
        for m in v2.messages {
            let seq = m.seq.max(0) as u64;
            let turn_id = m
                .turn_id
                .as_deref()
                .map(|tid| self.resolve_server_turn_id(&sid, tid));
            let media: Vec<String> = m.media.into_iter().map(|a| a.handle).collect();
            let hydrated_tool_calls: Vec<HydratedToolCall> = if m.role == "assistant" {
                m.tool_calls
                    .iter()
                    .map(|tc| HydratedToolCall {
                        tool_call_id: tc.tool_call_id.clone(),
                        tool_name: tc.name.clone(),
                    })
                    .collect()
            } else {
                Vec::new()
            };
            let synthetic_tools = if m.role == "assistant" {
                m.tool_calls
            } else {
                Vec::new()
            };
            hydrated_messages.push(HydratedMessage {
                seq,
                role: m.role,
                content: m.content,
                turn_id: turn_id.clone(),
                thread_id: None,
                client_message_id: None,
                persisted_at: m.created_at,
                reasoning_content: m.reasoning,
                message_id: Some(m.id),
                source: None,
                media,
                tool_call_id: None,
                tool_name: None,
                tool_calls: hydrated_tool_calls,
                is_error: None,
                peer_message: None,
            });
            for tc in synthetic_tools {
                hydrated_messages.push(HydratedMessage {
                    seq,
                    role: "tool".into(),
                    content: tc.output.unwrap_or_default(),
                    turn_id: turn_id.clone(),
                    thread_id: None,
                    client_message_id: None,
                    persisted_at: m.created_at,
                    reasoning_content: None,
                    message_id: None,
                    source: None,
                    media: Vec::new(),
                    tool_call_id: Some(tc.tool_call_id),
                    tool_name: Some(tc.name),
                    tool_calls: Vec::new(),
                    is_error: Some(tc.is_error),
                    peer_message: None,
                });
            }
        }

        let turns = if v2.turn_state.running
            && let Some(active_tid) = v2.turn_state.active_turn_id.as_deref()
        {
            let turn_id = self.resolve_server_turn_id(&sid, active_tid);
            vec![HydratedTurn {
                turn_id,
                state: TurnLifecycleState::Active,
                started_at: v2.turn_state.started_at,
                completed_at: None,
                completed_at_durable: None,
                thread_id: None,
            }]
        } else {
            Vec::new()
        };

        let pending_approvals = v2
            .turn_state
            .pending_approvals
            .into_iter()
            .map(|pa| self.translate_pending_approval(pa))
            .collect();
        let pending_questions = v2
            .turn_state
            .pending_questions
            .into_iter()
            .map(|pq| self.translate_pending_question(pq))
            .collect();

        let cursor_seq = self
            .last_message_seq
            .get(&sid)
            .copied()
            .unwrap_or(v2.session.message_count as i64)
            .max(0) as u64;
        self.sessions.insert(sid.clone(), v2.session);

        Ok(SessionHydrateResult {
            session_id: sid.clone(),
            cursor: UiCursor {
                stream: sid.0,
                seq: cursor_seq,
            },
            message_chunk: None,
            context: None,
            context_state: None,
            messages: Some(hydrated_messages),
            threads: Some(Vec::new()),
            turns: Some(turns),
            pending_approvals: Some(pending_approvals),
            pending_questions: Some(pending_questions),
            replayed_envelopes: None,
            replayed_tool_envelopes: None,
            file_mutations: None,
            replayed_projection_envelopes: None,
            projection_thread_sequences: None,
            work_mode: None,
        })
    }

    fn translate_pending_approval(&mut self, pa: V2PendingApproval) -> ApprovalRequestedEvent {
        let sid = SessionKey(pa.session_id);
        let approval_id = self.resolve_server_approval_id(&pa.request_id);
        let turn_id = self.resolve_server_turn_id(&sid, &pa.turn_id);
        let title =
            non_empty_trimmed(&pa.summary).unwrap_or_else(|| format!("Approve {}", pa.tool_name));
        let body = if !pa.input.is_null()
            && !pa.input.as_object().is_some_and(serde_json::Map::is_empty)
        {
            format!("{title}\n{}", pa.input)
        } else {
            title.clone()
        };
        let (approval_kind, typed_details) = if let Some(cmd) = pa
            .input
            .get("command")
            .and_then(Value::as_str)
            .and_then(non_empty_trimmed)
        {
            let cwd = pa
                .input
                .get("cwd")
                .and_then(Value::as_str)
                .and_then(non_empty_trimmed);
            (
                Some(approval_kinds::COMMAND.to_owned()),
                Some(ApprovalTypedDetails::command(
                    ApprovalCommandDetails {
                        argv: Vec::new(),
                        command_line: Some(cmd),
                        cwd,
                        env_keys: Vec::new(),
                        tool_call_id: None,
                    },
                    None,
                )),
            )
        } else {
            (None, None)
        };
        ApprovalRequestedEvent {
            session_id: sid,
            topic: None,
            approval_id,
            turn_id,
            tool_name: pa.tool_name,
            title,
            body,
            approval_kind,
            risk: None,
            typed_details,
            render_hints: None,
        }
    }

    fn translate_pending_question(
        &mut self,
        pq: V2PendingUserQuestion,
    ) -> UserQuestionRequestedEvent {
        let sid = SessionKey(pq.session_id);
        let question_id = self.resolve_server_question_id(&pq.request_id);
        let turn_id = self.resolve_server_turn_id(&sid, &pq.turn_id);
        let item_ids: Vec<String> = pq.questions.iter().map(|q| q.id.clone()).collect();
        self.question_item_ids.insert(question_id.clone(), item_ids);

        let title = pq
            .questions
            .first()
            .map(|q| q.question.clone())
            .unwrap_or_else(|| "Agent question".into());
        let body = pq
            .questions
            .iter()
            .map(|q| q.question.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let questions = pq
            .questions
            .into_iter()
            .enumerate()
            .map(|(idx, item)| UserQuestion {
                header: non_empty_trimmed(&item.id).unwrap_or_else(|| format!("Q{}", idx + 1)),
                question: item.question,
                options: item
                    .options
                    .into_iter()
                    .map(|label| UserQuestionOption {
                        label,
                        description: String::new(),
                    })
                    .collect(),
                multi_select: item.multi_select,
                allow_free_text: true,
            })
            .collect();

        UserQuestionRequestedEvent {
            session_id: sid,
            topic: None,
            question_id,
            turn_id,
            title,
            body,
            questions,
        }
    }

    // -----------------------------------------------------------------------
    // Push notification translation (v2 EventEnvelope / raw -> ClientEvent)
    // -----------------------------------------------------------------------

    pub(super) fn translate_notification(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<Option<ClientEvent>> {
        // Unwrapped notifications & v2-only notifications cleanly absorbed.
        match method {
            "model/response" | "user_question/answered" | "goal/updated" | "team/grant/revoked" => {
                return Ok(None);
            }
            "protocol/replay_lossy" => {
                let dropped_count = params
                    .get("skipped")
                    .or_else(|| params.get("dropped_count"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let session_id = params
                    .get("session_id")
                    .and_then(Value::as_str)
                    .and_then(non_empty_trimmed)
                    .map(SessionKey)
                    .or_else(|| self.active_session_id.clone())
                    .unwrap_or_else(|| SessionKey("default".into()));
                return Ok(Some(
                    AppUiEvent::Protocol(UiNotification::ReplayLossy(ReplayLossyEvent {
                        session_id,
                        dropped_count,
                        last_durable_cursor: None,
                    }))
                    .into(),
                ));
            }
            _ => {}
        }

        // Unwrap OUP v2 `EventEnvelope { session_id, turn_id, event_seq, event_type, payload }`.
        let env: V2EventEnvelope = serde_json::from_value(params)
            .wrap_err_with(|| format!("invalid OUP v2 notification envelope for {method}"))?;
        let event_type = if env.event_type.is_empty() {
            method
        } else {
            env.event_type.as_str()
        };
        let sid = SessionKey(env.session_id.clone());
        let turn_id = env
            .turn_id
            .as_deref()
            .map(|tid| self.resolve_server_turn_id(&sid, tid));
        let payload = env.payload;

        match event_type {
            "model/response" | "user_question/answered" | "goal/updated" | "team/grant/revoked" => {
                Ok(None)
            }
            methods::TURN_STARTED => {
                let turn_id = turn_id.unwrap_or_default();
                Ok(Some(
                    AppUiEvent::Protocol(UiNotification::TurnStarted(TurnStartedEvent {
                        session_id: sid,
                        turn_id,
                        timestamp: Utc::now(),
                        topic: None,
                    }))
                    .into(),
                ))
            }
            methods::MESSAGE_DELTA => {
                let text = payload
                    .get("delta")
                    .or_else(|| payload.get("text"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let turn_id = turn_id.unwrap_or_default();
                Ok(Some(
                    AppUiEvent::Protocol(UiNotification::MessageDelta(MessageDeltaEvent {
                        session_id: sid,
                        topic: None,
                        turn_id,
                        text,
                    }))
                    .into(),
                ))
            }
            methods::MESSAGE_REASONING_DELTA => {
                let text = payload
                    .get("delta")
                    .or_else(|| payload.get("text"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let turn_id = turn_id.unwrap_or_default();
                Ok(Some(
                    AppUiEvent::Protocol(UiNotification::ReasoningDelta(ReasoningDeltaEvent {
                        session_id: sid,
                        topic: None,
                        turn_id,
                        text,
                    }))
                    .into(),
                ))
            }
            methods::TOOL_STARTED => {
                let turn_id = turn_id.unwrap_or_default();
                let tool_call_id = payload
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let tool_name = payload
                    .get("name")
                    .or_else(|| payload.get("tool_name"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let arguments = payload.get("arguments").cloned();
                Ok(Some(
                    AppUiEvent::Protocol(UiNotification::ToolStarted(ToolStartedEvent {
                        session_id: sid,
                        topic: None,
                        turn_id,
                        tool_call_id,
                        tool_name,
                        arguments,
                    }))
                    .into(),
                ))
            }
            methods::TOOL_PROGRESS => {
                let turn_id = turn_id.unwrap_or_default();
                let tool_call_id = payload
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let message = payload
                    .get("output")
                    .or_else(|| payload.get("message"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                Ok(Some(
                    AppUiEvent::Protocol(UiNotification::ToolProgress(ToolProgressEvent {
                        session_id: sid,
                        topic: None,
                        turn_id,
                        tool_call_id,
                        message,
                        progress_pct: None,
                    }))
                    .into(),
                ))
            }
            methods::TOOL_COMPLETED => {
                let turn_id = turn_id.unwrap_or_default();
                let tool_call_id = payload
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let tool_name = payload
                    .get("name")
                    .or_else(|| payload.get("tool_name"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let is_error = payload
                    .get("is_error")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let output_preview = payload
                    .get("output")
                    .or_else(|| payload.get("output_preview"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                Ok(Some(
                    AppUiEvent::Protocol(UiNotification::ToolCompleted(ToolCompletedEvent {
                        session_id: sid,
                        topic: None,
                        turn_id,
                        tool_call_id,
                        tool_name,
                        success: Some(!is_error),
                        output_preview,
                        duration_ms: None,
                    }))
                    .into(),
                ))
            }
            methods::TURN_COMPLETED => {
                let turn_id = turn_id.unwrap_or_default();
                let usage: Option<V2TurnUsage> = payload
                    .get("usage")
                    .and_then(|v| serde_json::from_value(v.clone()).ok());
                let token_usage = map_v2_usage(usage.as_ref());
                let tokens_in = usage
                    .as_ref()
                    .map(|u| u.input_tokens.min(u32::MAX as u64) as u32);
                let tokens_out = usage
                    .as_ref()
                    .map(|u| u.output_tokens.min(u32::MAX as u64) as u32);
                let next_seq = self.last_message_seq.get(&sid).copied().unwrap_or(0) + 1;
                self.last_message_seq.insert(sid.clone(), next_seq);
                Ok(Some(
                    AppUiEvent::Protocol(UiNotification::TurnCompleted(TurnCompletedEvent {
                        session_id: sid.clone(),
                        topic: None,
                        turn_id,
                        cursor: Some(UiCursor {
                            stream: sid.0,
                            seq: env.event_seq.max(next_seq.max(0) as u64),
                        }),
                        tokens_in,
                        tokens_out,
                        session_result: None,
                        token_usage,
                    }))
                    .into(),
                ))
            }
            methods::TURN_ERROR => {
                let turn_id = turn_id.unwrap_or_default();
                let message = payload
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("turn failed")
                    .to_owned();
                let usage: Option<V2TurnUsage> = payload
                    .get("usage")
                    .and_then(|v| serde_json::from_value(v.clone()).ok());
                Ok(Some(
                    AppUiEvent::Protocol(UiNotification::TurnError(TurnErrorEvent {
                        session_id: sid,
                        topic: None,
                        turn_id,
                        code: "turn_error".into(),
                        message,
                        token_usage: map_v2_usage(usage.as_ref()),
                        partial_result: None,
                    }))
                    .into(),
                ))
            }
            methods::FILE_ATTACHED => {
                let turn_id = turn_id.unwrap_or_default();
                let path = payload
                    .get("handle")
                    .or_else(|| payload.get("filename"))
                    .or_else(|| payload.get("path"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let mime = payload
                    .get("mime_type")
                    .or_else(|| payload.get("mime"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                Ok(Some(
                    AppUiEvent::Protocol(UiNotification::FileAttached(FileAttachedEvent {
                        session_id: sid,
                        topic: None,
                        turn_id,
                        path,
                        tool_call_id: None,
                        attachment_owner: None,
                        mime,
                    }))
                    .into(),
                ))
            }
            methods::PLAN_UPDATED => {
                let steps: Vec<V2PlanStep> = payload
                    .get("steps")
                    .cloned()
                    .and_then(|v| serde_json::from_value(v).ok())
                    .unwrap_or_default();
                let items = steps
                    .into_iter()
                    .map(|step| {
                        let status = match step.status.trim().to_ascii_lowercase().as_str() {
                            "in_progress" | "in-progress" => PlanItemStatus::InProgress,
                            "completed" | "done" => PlanItemStatus::Completed,
                            // v1 PlanItemStatus has Pending | InProgress | Completed only;
                            // coerce "failed" or unknown states safely to Pending.
                            _ => PlanItemStatus::Pending,
                        };
                        UiPlanItem {
                            id: step.id,
                            title: step.title,
                            status,
                            priority: None,
                        }
                    })
                    .collect();
                Ok(Some(
                    AppUiEvent::Protocol(UiNotification::PlanUpdated(PlanUpdatedEvent {
                        session_id: sid,
                        topic: None,
                        turn_id,
                        plan: UiPlanRecord {
                            items,
                            title: None,
                            updated_at_ms: Utc::now().timestamp_millis(),
                        },
                    }))
                    .into(),
                ))
            }
            methods::PROGRESS_UPDATED => {
                let message = payload
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let progress_pct = payload
                    .get("percent")
                    .or_else(|| payload.get("progress_pct"))
                    .and_then(Value::as_f64)
                    .map(|p| p as f32);
                let mut metadata = UiProgressMetadata::new("status");
                metadata.message = message;
                metadata.progress_pct = progress_pct;
                Ok(Some(
                    AppUiEvent::Progress(ProgressUpdatedEvent {
                        session_id: sid,
                        turn_id,
                        metadata,
                    })
                    .into(),
                ))
            }
            methods::WARNING => {
                let message = payload
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                Ok(Some(
                    AppUiEvent::Protocol(UiNotification::Warning(WarningEvent {
                        session_id: sid,
                        turn_id,
                        code: "warning".into(),
                        message,
                    }))
                    .into(),
                ))
            }
            methods::APPROVAL_REQUESTED => {
                let mut pa: V2PendingApproval = serde_json::from_value(payload)
                    .wrap_err("invalid v2 approval/requested payload")?;
                if pa.session_id.is_empty() {
                    pa.session_id = env.session_id;
                }
                if pa.turn_id.is_empty()
                    && let Some(raw_tid) = env.turn_id
                {
                    pa.turn_id = raw_tid;
                }
                Ok(Some(
                    AppUiEvent::Protocol(UiNotification::ApprovalRequested(
                        self.translate_pending_approval(pa),
                    ))
                    .into(),
                ))
            }
            methods::APPROVAL_DECIDED => {
                let req_id = payload
                    .get("request_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let approval_id = self.resolve_server_approval_id(req_id);
                let turn_id = turn_id.unwrap_or_default();
                let decision_raw = payload
                    .get("decision")
                    .and_then(Value::as_str)
                    .unwrap_or("deny");
                let (decision, scope) = match decision_raw {
                    "allow_session" => (ApprovalDecision::Approve, Some("session".into())),
                    "allow_once" | "approve" => (ApprovalDecision::Approve, None),
                    "deny" => (ApprovalDecision::Deny, None),
                    other => (ApprovalDecision::Unknown(other.to_owned()), None),
                };
                Ok(Some(
                    AppUiEvent::Protocol(UiNotification::ApprovalDecided(ApprovalDecidedEvent {
                        session_id: sid,
                        topic: None,
                        approval_id,
                        turn_id,
                        decision,
                        scope,
                        decided_at: Utc::now(),
                        decided_by: "user".into(),
                        auto_resolved: false,
                        policy_id: None,
                        client_note: None,
                    }))
                    .into(),
                ))
            }
            methods::APPROVAL_AUTO_RESOLVED => {
                let req_id = payload
                    .get("request_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let approval_id = self.resolve_server_approval_id(req_id);
                let turn_id = turn_id.unwrap_or_default();
                let scope_match = payload
                    .get("scope")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                Ok(Some(
                    AppUiEvent::Protocol(UiNotification::ApprovalAutoResolved(
                        ApprovalAutoResolvedEvent {
                            session_id: sid,
                            topic: None,
                            approval_id,
                            turn_id,
                            tool_name: scope_match.clone(),
                            scope: "session".into(),
                            scope_match,
                            decision: ApprovalDecision::Approve,
                        },
                    ))
                    .into(),
                ))
            }
            methods::APPROVAL_CANCELLED => {
                let req_id = payload
                    .get("request_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let approval_id = self.resolve_server_approval_id(req_id);
                let turn_id = turn_id.unwrap_or_default();
                Ok(Some(
                    AppUiEvent::Protocol(UiNotification::ApprovalCancelled(
                        ApprovalCancelledEvent {
                            session_id: sid,
                            topic: None,
                            approval_id,
                            turn_id,
                            reason: "cancelled".into(),
                        },
                    ))
                    .into(),
                ))
            }
            methods::USER_QUESTION_REQUESTED => {
                let mut pq: V2PendingUserQuestion = serde_json::from_value(payload)
                    .wrap_err("invalid v2 user_question/requested payload")?;
                if pq.session_id.is_empty() {
                    pq.session_id = env.session_id;
                }
                if pq.turn_id.is_empty()
                    && let Some(raw_tid) = env.turn_id
                {
                    pq.turn_id = raw_tid;
                }
                Ok(Some(
                    AppUiEvent::Protocol(UiNotification::UserQuestionRequested(
                        self.translate_pending_question(pq),
                    ))
                    .into(),
                ))
            }
            methods::USER_QUESTION_CANCELLED => {
                let req_id = payload
                    .get("request_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let question_id = self.resolve_server_question_id(req_id);
                self.question_item_ids.remove(&question_id);
                let turn_id = turn_id.unwrap_or_default();
                Ok(Some(
                    AppUiEvent::Protocol(UiNotification::UserQuestionCancelled(
                        UserQuestionCancelledEvent {
                            session_id: sid,
                            topic: None,
                            question_id,
                            turn_id,
                            reason: "cancelled".into(),
                        },
                    ))
                    .into(),
                ))
            }
            other => Ok(Some(
                AppUiEvent::Status(AppUiStatus {
                    message: format!("Ignored OUP v2 notification: {other}"),
                })
                .into(),
            )),
        }
    }
}

fn ensure_normalized_v2_features(features: &mut Vec<String>) {
    for feature in [
        "approval.typed.v1",
        "session.workspace_cwd.v1",
        "state.session_hydrate.v1",
        "session.hydrate.v1",
        "state.turn_state_get.v1",
        "turn.state.v1",
        "user_question.v1",
        "permission_profile.v1",
        "diff.preview.v1",
        "auxiliary.rest_to_ws.v1",
        "plan.todos.v1",
    ] {
        push_unique(features, feature);
    }
}

fn format_user_question_answers(item_ids: &[String], answers: &[UserQuestionAnswer]) -> Value {
    let mut map = serde_json::Map::new();
    for (idx, answer) in answers.iter().enumerate() {
        let key = item_ids
            .get(idx)
            .cloned()
            .unwrap_or_else(|| format!("q{}", idx + 1));
        let free = answer.free_text.as_deref().and_then(non_empty_trimmed);
        let value = match (answer.selected_labels.as_slice(), free) {
            ([], Some(text)) => Value::String(text),
            ([single], None) => Value::String(single.clone()),
            ([], None) => Value::String(String::new()),
            (labels, extra) => {
                let mut combined = labels.to_vec();
                if let Some(text) = extra {
                    combined.push(text);
                }
                json!(combined)
            }
        };
        map.insert(key, value);
    }
    Value::Object(map)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{
        LlmSelectionConfig, McpConfigDeleteParams, McpConfigListParams, McpConfigSetEnabledParams,
        McpConfigTestParams, McpConfigUpsertParams, McpStatusListParams, ProfileLlmCatalogParams,
        ProfileLlmDeleteParams, ProfileLlmFetchModelsParams, ProfileLlmListParams,
        ProfileLlmListResult, ProfileLlmMutationResult, ProfileLlmSelectParams,
        ProfileLlmTestParams, ProfileLlmUpsertParams, ProfileLocalCreateParams,
        ProfileSkillsInstallParams, ProfileSkillsListParams, ProfileSkillsRemoveParams,
        SecretString, SessionStatusReadParams, ToolStatusListParams,
    };
    use octos_ui_protocol::ui_protocol::{
        ApprovalRespondParams, ApprovalScopesListParams, DiffPreviewGetParams, FileRef,
        PermissionProfileListParams, PermissionProfileSetParams, PermissionProfileUpdate,
        SessionForkParams, SessionHydrateParams, SessionListParams, SessionOpenParams,
        SessionRollbackParams, TurnInterruptParams, TurnStartParams, TurnStateGetParams,
        UserQuestionRespondParams,
    };

    #[test]
    fn detects_and_normalizes_v2_capabilities() {
        let raw = json!({
            "capabilities": {
                "protocol": "octos-ui/v2",
                "schema_version": 2,
                "version": {
                    "protocol": "octos-ui/v2",
                    "schema_version": 2,
                    "jsonrpc": "2.0"
                },
                "capabilities_schema_version": 2,
                "supported_methods": [
                    "config/capabilities/list",
                    "session/open",
                    "mcp/status/list",
                    "mcp/connector/create",
                    "skill/list"
                ],
                "supported_notifications": ["turn/started", "message/delta"],
                "supported_features": ["approval.typed.v1", "session.workspace_cwd.v1"]
            }
        });
        assert_eq!(
            detect_capabilities_wire_protocol(&raw),
            Some(WireProtocol::V2)
        );
        let v1_raw = json!({
            "capabilities": {
                "version": { "protocol": "octos-ui/v1alpha1", "schema_version": 1, "jsonrpc": "2.0" }
            }
        });
        assert_eq!(
            detect_capabilities_wire_protocol(&v1_raw),
            Some(WireProtocol::V1)
        );

        let mut state = OupV2State::default();
        let normalized_val = state.normalize_capabilities_result(raw).unwrap();
        let caps: ConfigCapabilitiesListResult = serde_json::from_value(normalized_val).unwrap();
        assert_eq!(caps.capabilities.version.protocol, "octos-ui/v2");
        assert_eq!(caps.capabilities.version.schema_version, 2);
        for feature in [
            "session.workspace_cwd.v1",
            "session.hydrate.v1",
            "state.session_hydrate.v1",
            "turn.state.v1",
            "state.turn_state_get.v1",
            "user_question.v1",
            "permission_profile.v1",
            "diff.preview.v1",
        ] {
            assert!(
                caps.capabilities.supports_feature(feature),
                "missing normalized feature {feature}"
            );
        }
        for method in [
            "mcp/config/list",
            "mcp/config/upsert",
            "mcp/config/delete",
            "mcp/config/set_enabled",
            "mcp/config/test",
            "profile/skills/list",
            "profile/skills/install",
            "profile/skills/remove",
        ] {
            assert!(
                caps.capabilities
                    .supported_methods
                    .iter()
                    .any(|m| m == method),
                "missing aliased method {method}"
            );
        }
    }

    #[test]
    fn translates_session_open_and_caches_summary_for_status_read() {
        let mut state = OupV2State::default();
        let tx = state
            .translate_request(
                "r1".into(),
                AppUiCommand::OpenSession(SessionOpenParams {
                    session_id: SessionKey("ses_demo".into()),
                    session_ref: None,
                    topic: Some("My Session".into()),
                    profile_id: Some("solo".into()),
                    cwd: Some("/tmp/repo".into()),
                    sandbox: None,
                    after: None,
                    client_commands: None,
                    work_mode: None,
                }),
            )
            .unwrap();
        assert_eq!(tx.request.method, "session/open");
        assert_eq!(tx.request.params["workspace_root"], json!("/tmp/repo"));
        assert_eq!(tx.request.params["title"], json!("My Session"));
        assert!(tx.request.params.get("cwd").is_none());

        let v2_reply = json!({
            "session": {
                "session_id": "ses_demo",
                "owner_user_id": "usr_1",
                "profile_id": "solo",
                "workspace_root": "/tmp/repo",
                "title": "My Session",
                "permission_profile": "full",
                "model": "gpt-5",
                "effort": "high",
                "message_count": 4,
                "created_at": "2026-12-20T00:00:00Z",
                "updated_at": "2026-12-20T00:00:00Z"
            },
            "created": true
        });
        let TranslatedResponse::Value(v1_val) = state
            .translate_response(tx.meta.unwrap(), v2_reply)
            .unwrap()
        else {
            panic!("expected Value");
        };
        let open_res: SessionOpenResult = serde_json::from_value(v1_val).unwrap();
        assert_eq!(open_res.opened.session_id.0, "ses_demo");
        assert_eq!(open_res.opened.workspace_root.as_deref(), Some("/tmp/repo"));
        assert_eq!(open_res.opened.active_profile_id.as_deref(), Some("solo"));
        assert_eq!(
            open_res.opened.reasoning_effort,
            Some(ReasoningEffortLevel::High)
        );
        assert_eq!(open_res.created, Some(true));

        let status_tx = state
            .translate_request(
                "r2".into(),
                AppUiCommand::ReadSessionStatus(SessionStatusReadParams {
                    session_id: SessionKey("ses_demo".into()),
                }),
            )
            .unwrap();
        let status_reply = json!({
            "session_id": "ses_demo",
            "running": true,
            "active_turn_id": "trn_01937c6d8e1a70008000123456789abc",
            "started_at": "2026-12-20T00:01:00Z",
            "pending_approvals": [],
            "pending_questions": []
        });
        let TranslatedResponse::Value(status_val) = state
            .translate_response(status_tx.meta.unwrap(), status_reply)
            .unwrap()
        else {
            panic!("expected Value");
        };
        let status: SessionStatusReadResult = serde_json::from_value(status_val).unwrap();
        assert_eq!(status.workspace_root.as_deref(), Some("/tmp/repo"));
        assert_eq!(
            status.permission_profile.as_deref(),
            Some("danger-full-access")
        );
        assert_eq!(status.network.as_deref(), Some("allow"));
        assert_eq!(
            status.model.as_ref().map(|m| m.model.as_str()),
            Some("gpt-5")
        );
        assert!(status.active_turn_id.is_some());
    }

    #[test]
    fn translates_hydrate_with_tool_calls_approvals_questions_and_rollback() {
        let mut state = OupV2State::default();
        let sid = SessionKey("ses_1".into());
        let tx = state
            .translate_request(
                "h1".into(),
                AppUiCommand::HydrateSession(SessionHydrateParams {
                    session_id: sid.clone(),
                    after: Some(UiCursor {
                        stream: "ses_1".into(),
                        seq: 0,
                    }),
                    include: vec![],
                    session_ref: None,
                    message_cursor: None,
                }),
            )
            .unwrap();
        assert_eq!(tx.request.params["after_seq"], json!(0));

        let v2_hydrate = json!({
            "session": {
                "session_id": "ses_1",
                "profile_id": "solo",
                "workspace_root": "/repo",
                "title": "Demo",
                "permission_profile": "sandbox",
                "message_count": 4
            },
            "messages": [
                {
                    "id": "msg_1",
                    "session_id": "ses_1",
                    "seq": 1,
                    "turn_id": "trn_00000000000000000000000000000001",
                    "role": "user",
                    "content": "first question",
                    "media": [{"handle": "uploads/a.png", "filename": "a.png"}],
                    "created_at": "2026-12-20T00:00:01Z"
                },
                {
                    "id": "msg_2",
                    "session_id": "ses_1",
                    "seq": 2,
                    "turn_id": "trn_00000000000000000000000000000001",
                    "role": "assistant",
                    "content": "ran check",
                    "reasoning": "thinking...",
                    "tool_calls": [
                        {
                            "tool_call_id": "tc_1",
                            "name": "shell",
                            "arguments": {"command": "ls"},
                            "output": "Cargo.toml",
                            "is_error": false
                        }
                    ],
                    "created_at": "2026-12-20T00:00:02Z"
                },
                {
                    "id": "msg_3",
                    "session_id": "ses_1",
                    "seq": 3,
                    "turn_id": "trn_00000000000000000000000000000002",
                    "role": "user",
                    "content": "second question",
                    "created_at": "2026-12-20T00:00:03Z"
                },
                {
                    "id": "msg_4",
                    "session_id": "ses_1",
                    "seq": 4,
                    "turn_id": "trn_00000000000000000000000000000002",
                    "role": "assistant",
                    "content": "second answer",
                    "created_at": "2026-12-20T00:00:04Z"
                }
            ],
            "turn_state": {
                "session_id": "ses_1",
                "running": true,
                "active_turn_id": "trn_00000000000000000000000000000002",
                "started_at": "2026-12-20T00:00:03Z",
                "pending_approvals": [
                    {
                        "request_id": "apr_000000000000000000000000000000aa",
                        "session_id": "ses_1",
                        "turn_id": "trn_00000000000000000000000000000002",
                        "tool_name": "shell",
                        "summary": "Run cargo test",
                        "input": {"command": "cargo test"}
                    }
                ],
                "pending_questions": [
                    {
                        "request_id": "qst_000000000000000000000000000000bb",
                        "session_id": "ses_1",
                        "turn_id": "trn_00000000000000000000000000000002",
                        "questions": [
                            {
                                "id": "env_choice",
                                "question": "Target environment?",
                                "options": ["staging", "prod"],
                                "multi_select": false
                            }
                        ]
                    }
                ]
            },
            "approval_scopes": []
        });
        let TranslatedResponse::Value(v1_val) = state
            .translate_response(tx.meta.unwrap(), v2_hydrate)
            .unwrap()
        else {
            panic!("expected Value");
        };
        let hydrated: SessionHydrateResult = serde_json::from_value(v1_val).unwrap();
        let msgs = hydrated.messages.as_ref().unwrap();
        assert_eq!(
            msgs.len(),
            5,
            "assistant tool_calls expanded to synthetic tool row"
        );
        assert_eq!(msgs[0].media, vec!["uploads/a.png"]);
        assert_eq!(msgs[1].reasoning_content.as_deref(), Some("thinking..."));
        assert_eq!(msgs[1].tool_calls.len(), 1);
        assert_eq!(msgs[1].tool_calls[0].tool_name, "shell");
        assert_eq!(msgs[2].role, "tool");
        assert_eq!(msgs[2].tool_call_id.as_deref(), Some("tc_1"));
        assert_eq!(msgs[2].content, "Cargo.toml");
        assert_eq!(msgs[2].is_error, Some(false));
        assert_eq!(hydrated.turns.as_ref().unwrap().len(), 1);
        assert_eq!(
            hydrated.turns.as_ref().unwrap()[0].state,
            TurnLifecycleState::Active
        );
        let apr = &hydrated.pending_approvals.as_ref().unwrap()[0];
        assert_eq!(apr.tool_name, "shell");
        assert_eq!(apr.approval_kind.as_deref(), Some(approval_kinds::COMMAND));
        let qst = &hydrated.pending_questions.as_ref().unwrap()[0];
        assert_eq!(qst.questions[0].header, "env_choice");

        // Roundtrip approval/respond & user_question/respond using hydrated UUIDs.
        let apr_tx = state
            .translate_request(
                "a1".into(),
                AppUiCommand::RespondApproval(ApprovalRespondParams {
                    session_id: sid.clone(),
                    approval_id: apr.approval_id.clone(),
                    decision: ApprovalDecision::Approve,
                    approval_scope: Some("session".into()),
                    client_note: None,
                    notification_event_id: None,
                }),
            )
            .unwrap();
        assert_eq!(
            apr_tx.request.params["request_id"],
            json!("apr_000000000000000000000000000000aa")
        );
        assert_eq!(apr_tx.request.params["decision"], json!("allow_session"));
        assert!(apr_tx.request.params.get("scope").is_none());

        let qst_tx = state
            .translate_request(
                "q1".into(),
                AppUiCommand::RespondUserQuestion(UserQuestionRespondParams {
                    session_id: sid.clone(),
                    question_id: qst.question_id.clone(),
                    answers: vec![UserQuestionAnswer {
                        selected_labels: vec!["staging".into()],
                        free_text: None,
                    }],
                    client_note: None,
                }),
            )
            .unwrap();
        assert_eq!(
            qst_tx.request.params["request_id"],
            json!("qst_000000000000000000000000000000bb")
        );
        assert_eq!(
            qst_tx.request.params["answers"],
            json!({ "env_choice": "staging" })
        );

        // Rollback 1 turn -> to_seq = 2 (keeps seq 1..=2, drops user msg seq 3 + reply seq 4).
        let rb_tx = state
            .translate_request(
                "rb1".into(),
                AppUiCommand::SessionRollback(SessionRollbackParams {
                    session_id: sid.clone(),
                    num_turns: 1,
                }),
            )
            .unwrap();
        assert_eq!(rb_tx.request.params["to_seq"], json!(2));
        let TranslatedResponse::FollowUp(followup) = state
            .translate_response(
                rb_tx.meta.unwrap(),
                json!({ "ok": true, "deleted_messages": 2 }),
            )
            .unwrap()
        else {
            panic!("expected follow-up hydrate");
        };
        assert_eq!(followup.wire_method, "session/hydrate");
        assert_eq!(followup.logical_method, "session/rollback");

        let TranslatedResponse::Value(rb_final) = state
            .translate_response(
                followup.meta,
                json!({
                    "session": {
                        "session_id": "ses_1",
                        "profile_id": "solo",
                        "workspace_root": "/repo",
                        "title": "Demo",
                        "permission_profile": "sandbox",
                        "message_count": 2
                    },
                    "messages": [
                        {
                            "id": "msg_1",
                            "seq": 1,
                            "role": "user",
                            "content": "first question",
                            "created_at": "2026-12-20T00:00:01Z"
                        }
                    ],
                    "turn_state": {
                        "session_id": "ses_1",
                        "running": false,
                        "pending_approvals": [],
                        "pending_questions": []
                    }
                }),
            )
            .unwrap()
        else {
            panic!("expected rollback result");
        };
        let rollback: SessionRollbackResult = serde_json::from_value(rb_final).unwrap();
        assert_eq!(rollback.dropped_turns, 1);
        assert_eq!(rollback.thread.messages.as_ref().unwrap().len(), 1);
    }

    #[test]
    fn turn_start_handles_early_turn_started_notification_race() {
        let mut state = OupV2State::default();
        let sid = SessionKey("ses_race".into());
        let client_tid = TurnId::new();
        let tx = state
            .translate_request(
                "t1".into(),
                AppUiCommand::SubmitPrompt(TurnStartParams {
                    session_id: sid.clone(),
                    turn_id: client_tid.clone(),
                    input: vec![
                        InputItem::Text {
                            text: "line 1".into(),
                        },
                        InputItem::Text {
                            text: "line 2".into(),
                        },
                    ],
                    media: vec![FileRef {
                        path: "/tmp/pic.png".into(),
                        mime: "image/png".into(),
                        size_bytes: 42,
                    }],
                    topic: None,
                    rewrite_for: None,
                    reasoning_effort: Some(ReasoningEffortLevel::Medium),
                    tool_context: None,
                    live_video: false,
                    origin: None,
                }),
            )
            .unwrap();
        assert_eq!(tx.request.params["input"], json!("line 1\nline 2"));
        assert_eq!(tx.request.params["effort"], json!("medium"));
        assert_eq!(
            tx.request.params["media"][0]["handle"],
            json!("/tmp/pic.png")
        );
        assert_eq!(tx.request.params["media"][0]["filename"], json!("pic.png"));

        // Early `turn/started` arrives BEFORE `turn/start` RPC reply!
        let ev = state
            .translate_notification(
                "turn/started",
                json!({
                    "session_id": "ses_race",
                    "turn_id": "trn_abcdef0123456789abcdef0123456789",
                    "event_seq": 1,
                    "event_type": "turn/started",
                    "payload": {}
                }),
            )
            .unwrap()
            .expect("turn/started event");
        match ev {
            ClientEvent::App(inner) => match *inner {
                AppUiEvent::Protocol(UiNotification::TurnStarted(started)) => {
                    assert_eq!(started.turn_id, client_tid);
                }
                other => panic!("unexpected app event: {other:?}"),
            },
            other => panic!("unexpected event: {other:?}"),
        }

        // Now `turn/start` RPC reply arrives and keeps the same binding.
        let reply = state
            .translate_response(
                tx.meta.unwrap(),
                json!({
                    "session_id": "ses_race",
                    "turn_id": "trn_abcdef0123456789abcdef0123456789"
                }),
            )
            .unwrap();
        assert!(matches!(reply, TranslatedResponse::Silent));

        // Interrupt uses the mapped server `"trn_..."` id.
        let int_tx = state
            .translate_request(
                "i1".into(),
                AppUiCommand::InterruptTurn(TurnInterruptParams {
                    session_id: sid.clone(),
                    turn_id: client_tid.clone(),
                }),
            )
            .unwrap();
        assert_eq!(
            int_tx.request.params["turn_id"],
            json!("trn_abcdef0123456789abcdef0123456789")
        );

        // turn/state/get reports Active for that exact client_tid.
        let ts_tx = state
            .translate_request(
                "ts1".into(),
                AppUiCommand::GetTurnState(TurnStateGetParams {
                    session_id: sid,
                    turn_id: client_tid.clone(),
                }),
            )
            .unwrap();
        assert!(ts_tx.request.params.get("turn_id").is_none());
        let TranslatedResponse::Value(ts_val) = state
            .translate_response(
                ts_tx.meta.unwrap(),
                json!({
                    "session_id": "ses_race",
                    "running": true,
                    "active_turn_id": "trn_abcdef0123456789abcdef0123456789",
                    "pending_approvals": [],
                    "pending_questions": []
                }),
            )
            .unwrap()
        else {
            panic!("expected Value");
        };
        let ts: TurnStateGetResult = serde_json::from_value(ts_val).unwrap();
        assert_eq!(ts.turn_id, client_tid);
        assert_eq!(ts.state, TurnLifecycleState::Active);
        assert_eq!(ts.running, Some(true));
    }

    #[test]
    fn parses_unified_git_diff_into_diff_preview_files() {
        let raw_diff = "\
diff --git a/src/lib.rs b/src/lib.rs
index 1111111..2222222 100644
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -10,3 +10,4 @@ fn demo() {
 context_line
-old_line
+new_line_1
+new_line_2
diff --git a/new.txt b/new.txt
new file mode 100644
--- /dev/null
+++ b/new.txt
@@ -0,0 +1,1 @@
+hello
";
        let files = parse_unified_git_diff(raw_diff, &["src/lib.rs".into(), "bin.dat".into()]);
        assert_eq!(files.len(), 3);
        assert_eq!(files[0].path, "src/lib.rs");
        assert_eq!(files[0].status, "modified");
        assert_eq!(files[0].hunks.len(), 1);
        assert_eq!(files[0].hunks[0].lines.len(), 4);
        assert_eq!(files[0].hunks[0].lines[0].kind, "context");
        assert_eq!(files[0].hunks[0].lines[0].old_line, Some(10));
        assert_eq!(files[0].hunks[0].lines[0].new_line, Some(10));
        assert_eq!(files[0].hunks[0].lines[1].kind, "remove");
        assert_eq!(files[0].hunks[0].lines[1].old_line, Some(11));
        assert_eq!(files[0].hunks[0].lines[2].kind, "add");
        assert_eq!(files[0].hunks[0].lines[2].new_line, Some(11));
        assert_eq!(files[0].hunks[0].lines[3].new_line, Some(12));
        assert_eq!(files[1].path, "new.txt");
        assert_eq!(files[1].status, "added");
        assert_eq!(files[2].path, "bin.dat");

        let mut state = OupV2State::default();
        let pid = PreviewId::new();
        let tx = state
            .translate_request(
                "d1".into(),
                AppUiCommand::GetDiffPreview(DiffPreviewGetParams {
                    session_id: SessionKey("s1".into()),
                    preview_id: pid.clone(),
                }),
            )
            .unwrap();
        let TranslatedResponse::Value(v1) = state
            .translate_response(
                tx.meta.unwrap(),
                json!({ "diff": raw_diff, "files_changed": ["src/lib.rs"] }),
            )
            .unwrap()
        else {
            panic!("expected Value");
        };
        let preview: DiffPreviewGetResult = serde_json::from_value(v1).unwrap();
        assert_eq!(preview.preview.preview_id, pid);
        assert_eq!(preview.preview.files.len(), 2);
    }

    #[test]
    fn translates_streaming_notifications_and_absorbs_v2_only_events() {
        let mut state = OupV2State {
            active_session_id: Some(SessionKey("s1".into())),
            ..Default::default()
        };

        // Absorbed notifications return Ok(None) without error.
        for ignored in [
            "model/response",
            "user_question/answered",
            "goal/updated",
            "team/grant/revoked",
        ] {
            assert!(
                state
                    .translate_notification(ignored, json!({}))
                    .unwrap()
                    .is_none(),
                "{ignored} must be cleanly absorbed"
            );
        }

        // Unwrapped protocol/replay_lossy
        let lossy = state
            .translate_notification(
                "protocol/replay_lossy",
                json!({ "skipped": 7, "action": "session/hydrate" }),
            )
            .unwrap()
            .expect("replay_lossy event");
        match lossy {
            ClientEvent::App(ev) => match *ev {
                AppUiEvent::Protocol(UiNotification::ReplayLossy(r)) => {
                    assert_eq!(r.session_id.0, "s1");
                    assert_eq!(r.dropped_count, 7);
                }
                other => panic!("unexpected {other:?}"),
            },
            other => panic!("unexpected {other:?}"),
        }

        // message/delta, message/reasoning_delta, tool/*, plan/updated ("failed" coerced),
        // progress/updated, file/attached, warning, turn/completed, turn/error.
        let delta = state
            .translate_notification(
                "message/delta",
                json!({
                    "session_id": "s1",
                    "turn_id": "trn_00000000000000000000000000000010",
                    "event_seq": 2,
                    "event_type": "message/delta",
                    "payload": { "delta": "hello " }
                }),
            )
            .unwrap()
            .unwrap();
        assert!(matches!(
            delta,
            ClientEvent::App(ref ev) if matches!(
                ev.as_ref(),
                AppUiEvent::Protocol(UiNotification::MessageDelta(d)) if d.text == "hello "
            )
        ));

        let plan = state
            .translate_notification(
                "plan/updated",
                json!({
                    "session_id": "s1",
                    "turn_id": "trn_00000000000000000000000000000010",
                    "event_seq": 3,
                    "event_type": "plan/updated",
                    "payload": {
                        "steps": [
                            { "id": "1", "title": "done", "status": "completed" },
                            { "id": "2", "title": "active", "status": "in_progress" },
                            { "id": "3", "title": "oops", "status": "failed" }
                        ]
                    }
                }),
            )
            .unwrap()
            .unwrap();
        match plan {
            ClientEvent::App(ev) => match *ev {
                AppUiEvent::Protocol(UiNotification::PlanUpdated(p)) => {
                    assert_eq!(p.plan.items.len(), 3);
                    assert_eq!(p.plan.items[0].status, PlanItemStatus::Completed);
                    assert_eq!(p.plan.items[1].status, PlanItemStatus::InProgress);
                    assert_eq!(p.plan.items[2].status, PlanItemStatus::Pending);
                }
                other => panic!("unexpected {other:?}"),
            },
            other => panic!("unexpected {other:?}"),
        }

        let completed = state
            .translate_notification(
                "turn/completed",
                json!({
                    "session_id": "s1",
                    "turn_id": "trn_00000000000000000000000000000010",
                    "event_seq": 9,
                    "event_type": "turn/completed",
                    "payload": {
                        "usage": {
                            "input_tokens": 120,
                            "output_tokens": 45,
                            "cache_read_tokens": 30,
                            "cache_write_tokens": 10
                        }
                    }
                }),
            )
            .unwrap()
            .unwrap();
        match completed {
            ClientEvent::App(ev) => match *ev {
                AppUiEvent::Protocol(UiNotification::TurnCompleted(c)) => {
                    assert_eq!(c.tokens_in, Some(120));
                    assert_eq!(c.tokens_out, Some(45));
                    assert_eq!(c.cursor.as_ref().map(|cur| cur.seq), Some(9));
                    assert_eq!(
                        c.token_usage.as_ref().map(|u| u.cache_read_tokens),
                        Some(30)
                    );
                }
                other => panic!("unexpected {other:?}"),
            },
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn translates_llm_catalog_routes_select_mcp_tools_skills_and_fork() {
        let mut state = OupV2State {
            active_session_id: Some(SessionKey("s1".into())),
            ..Default::default()
        };

        // Catalog marks openai_compatible keyless (env: "")
        let cat_tx = state
            .translate_request(
                "c1".into(),
                AppUiCommand::ProfileLlmCatalog(ProfileLlmCatalogParams {}),
            )
            .unwrap();
        let TranslatedResponse::Value(cat_val) = state
            .translate_response(
                cat_tx.meta.unwrap(),
                json!({
                    "providers": [
                        {
                            "provider": "openai",
                            "display_name": "OpenAI",
                            "default_base_url": "https://api.openai.com/v1",
                            "default_models": ["gpt-5"],
                            "supports_effort": true
                        },
                        {
                            "provider": "openai_compatible",
                            "display_name": "OpenAI Compatible",
                            "default_base_url": "http://127.0.0.1:8000/v1",
                            "default_models": [],
                            "supports_effort": true
                        }
                    ]
                }),
            )
            .unwrap()
        else {
            panic!("expected catalog value");
        };
        let catalog: crate::model::ProfileLlmCatalogResult =
            serde_json::from_value(cat_val).unwrap();
        assert!(catalog.family_is_keyless("openai_compatible"));
        assert!(!catalog.family_is_keyless("openai"));

        // LLM list caches route id and select sends route_id.
        let list_tx = state
            .translate_request(
                "l1".into(),
                AppUiCommand::ProfileLlmList(ProfileLlmListParams {
                    profile_id: Some("solo".into()),
                }),
            )
            .unwrap();
        let TranslatedResponse::Value(list_val) = state
            .translate_response(
                list_tx.meta.unwrap(),
                json!({
                    "routes": [{
                        "id": "rte_123",
                        "profile_id": "solo",
                        "provider": "openai",
                        "label": "OpenAI",
                        "base_url": "https://api.openai.com/v1",
                        "has_api_key": true,
                        "models": ["gpt-5", "gpt-4.1"],
                        "is_default": true
                    }],
                    "default_model": "gpt-5"
                }),
            )
            .unwrap()
        else {
            panic!("expected llm list value");
        };
        let list_res: ProfileLlmListResult = serde_json::from_value(list_val).unwrap();
        assert_eq!(list_res.primary.as_ref().unwrap().model, "gpt-5");
        assert_eq!(list_res.fallbacks.len(), 1);

        let sel_tx = state
            .translate_request(
                "s1".into(),
                AppUiCommand::ProfileLlmSelect(ProfileLlmSelectParams {
                    profile_id: Some("solo".into()),
                    session_id: Some(SessionKey("s1".into())),
                    family_id: "openai".into(),
                    model_id: "gpt-4.1".into(),
                    route_id: "rte_123".into(),
                }),
            )
            .unwrap();
        assert_eq!(sel_tx.request.params["route_id"], json!("rte_123"));
        let TranslatedResponse::Value(sel_val) = state
            .translate_response(
                sel_tx.meta.unwrap(),
                json!({ "profile": { "id": "solo", "name": "Solo", "default_model": "gpt-4.1" } }),
            )
            .unwrap()
        else {
            panic!("expected select value");
        };
        let sel_res: ModelSelectResult = serde_json::from_value(sel_val).unwrap();
        assert_eq!(sel_res.selected.model, "gpt-4.1");
        assert!(sel_res.applied);

        // Upsert reuses cached route id by (provider, base_url).
        let up_tx = state
            .translate_request(
                "u1".into(),
                AppUiCommand::ProfileLlmUpsert(ProfileLlmUpsertParams {
                    profile_id: Some("solo".into()),
                    selection: LlmSelectionConfig {
                        family_id: "openai".into(),
                        model_id: "o4-mini".into(),
                        route: LlmRouteConfig {
                            route_id: "openai".into(),
                            label: Some("OpenAI".into()),
                            base_url: Some("https://api.openai.com/v1".into()),
                            api_key_env: Some("OPENAI_API_KEY".into()),
                            api_type: Some("openai".into()),
                        },
                        ..LlmSelectionConfig::default()
                    },
                    api_key: Some(SecretString::new("sk-test")),
                    set_primary: true,
                }),
            )
            .unwrap();
        assert_eq!(up_tx.request.params["id"], json!("rte_123"));

        // Test & fetch_models
        let test_tx = state
            .translate_request(
                "t1".into(),
                AppUiCommand::ProfileLlmTest(ProfileLlmTestParams {
                    profile_id: Some("solo".into()),
                    selection: LlmSelectionConfig {
                        family_id: "openai".into(),
                        model_id: "gpt-5".into(),
                        ..LlmSelectionConfig::default()
                    },
                    api_key: None,
                }),
            )
            .unwrap();
        let TranslatedResponse::Value(test_val) = state
            .translate_response(
                test_tx.meta.unwrap(),
                json!({ "ok": true, "status_code": 200, "message": "OK", "models": ["gpt-5"] }),
            )
            .unwrap()
        else {
            panic!("expected test value");
        };
        let test_res: ProfileLlmMutationResult = serde_json::from_value(test_val).unwrap();
        assert!(test_res.applied);

        let fetch_tx = state
            .translate_request(
                "f1".into(),
                AppUiCommand::ProfileLlmFetchModels(ProfileLlmFetchModelsParams {
                    profile_id: Some("solo".into()),
                    selection: LlmSelectionConfig::default(),
                    api_key: None,
                }),
            )
            .unwrap();
        let TranslatedResponse::Value(fetch_val) = state
            .translate_response(
                fetch_tx.meta.unwrap(),
                json!({ "ok": true, "models": ["m1", "m2"], "message": "ok" }),
            )
            .unwrap()
        else {
            panic!("expected fetch value");
        };
        assert_eq!(fetch_val["models"], json!(["m1", "m2"]));

        // Delete resolves route id
        let del_tx = state
            .translate_request(
                "d1".into(),
                AppUiCommand::ProfileLlmDelete(ProfileLlmDeleteParams {
                    profile_id: Some("solo".into()),
                    family_id: "openai".into(),
                    model_id: "gpt-5".into(),
                    route_id: "rte_123".into(),
                }),
            )
            .unwrap();
        assert_eq!(del_tx.request.params["id"], json!("rte_123"));

        // MCP status/config/upsert/set_enabled/test/delete
        let mcp_tx = state
            .translate_request(
                "m1".into(),
                AppUiCommand::ListMcpStatus(McpStatusListParams {
                    session_id: SessionKey("s1".into()),
                    include_disabled: true,
                }),
            )
            .unwrap();
        let TranslatedResponse::Value(mcp_val) = state
            .translate_response(
                mcp_tx.meta.unwrap(),
                json!({
                    "connectors": [{
                        "connector": {
                            "id": "mcp_99",
                            "profile_id": "solo",
                            "name": "fs",
                            "transport": { "type": "stdio", "command": "npx", "args": ["-y", "fs"], "env": {} },
                            "enabled": true
                        },
                        "state": "error",
                        "tools": [{ "name": "read" }],
                        "error": "boom"
                    }]
                }),
            )
            .unwrap()
        else {
            panic!("expected mcp status");
        };
        let mcp_res: McpStatusListResult = serde_json::from_value(mcp_val).unwrap();
        assert_eq!(mcp_res.servers[0].server, "fs");
        assert_eq!(mcp_res.servers[0].status, "failed");

        let mcp_cfg_list = state
            .translate_request(
                "mc0".into(),
                AppUiCommand::ListMcpConfig(McpConfigListParams::default()),
            )
            .unwrap();
        assert_eq!(mcp_cfg_list.request.method, "mcp/status/list");

        let mcp_up = state
            .translate_request(
                "mc1".into(),
                AppUiCommand::UpsertMcpConfig(McpConfigUpsertParams {
                    profile_id: None,
                    server: "fs".into(),
                    config: json!({ "command": "npx", "args": [] }),
                    enabled: Some(true),
                }),
            )
            .unwrap();
        assert_eq!(mcp_up.request.method, "mcp/connector/update");
        assert_eq!(mcp_up.request.params["id"], json!("mcp_99"));

        let mcp_en = state
            .translate_request(
                "mc2".into(),
                AppUiCommand::SetMcpConfigEnabled(McpConfigSetEnabledParams {
                    profile_id: None,
                    server: "fs".into(),
                    enabled: false,
                }),
            )
            .unwrap();
        assert_eq!(mcp_en.request.method, "mcp/connector/set_enabled");
        assert_eq!(mcp_en.request.params["id"], json!("mcp_99"));

        let mcp_test = state
            .translate_request(
                "mc3".into(),
                AppUiCommand::TestMcpConfig(McpConfigTestParams {
                    session_id: None,
                    profile_id: None,
                    server: "fs".into(),
                }),
            )
            .unwrap();
        assert_eq!(mcp_test.request.method, "mcp/connector/reconnect");
        assert_eq!(mcp_test.request.params["id"], json!("mcp_99"));

        let mcp_del = state
            .translate_request(
                "mc4".into(),
                AppUiCommand::DeleteMcpConfig(McpConfigDeleteParams {
                    profile_id: None,
                    server: "fs".into(),
                }),
            )
            .unwrap();
        assert_eq!(mcp_del.request.method, "mcp/connector/delete");
        assert_eq!(mcp_del.request.params["id"], json!("mcp_99"));

        // Tools
        let tool_tx = state
            .translate_request(
                "tl1".into(),
                AppUiCommand::ListToolStatus(ToolStatusListParams {
                    session_id: SessionKey("s1".into()),
                    include_denied: true,
                }),
            )
            .unwrap();
        let TranslatedResponse::Value(tool_val) = state
            .translate_response(
                tool_tx.meta.unwrap(),
                json!({
                    "tools": [{
                        "name": "bash",
                        "source": "builtin",
                        "description": "Run shell commands",
                        "enabled": true
                    }]
                }),
            )
            .unwrap()
        else {
            panic!("expected tools");
        };
        let tools: ToolStatusListResult = serde_json::from_value(tool_val).unwrap();
        assert_eq!(tools.session_id.0, "s1");
        assert_eq!(tools.tools[0].tool, "bash");
        assert_eq!(tools.tools[0].title.as_deref(), Some("Run shell commands"));
        assert!(tools.tools[0].visible);

        // Skills
        let sk_list = state
            .translate_request(
                "sk1".into(),
                AppUiCommand::ProfileSkillsList(ProfileSkillsListParams::default()),
            )
            .unwrap();
        assert_eq!(sk_list.request.method, "skill/list");
        let TranslatedResponse::Value(sk_val) = state
            .translate_response(
                sk_list.meta.unwrap(),
                json!({ "skills": [{ "name": "rust-dev", "path": "/skills/rust-dev", "description": "Rust" }] }),
            )
            .unwrap()
        else {
            panic!("expected skills");
        };
        let sk_res: ProfileSkillsListResult = serde_json::from_value(sk_val).unwrap();
        assert_eq!(sk_res.count, 1);
        assert_eq!(sk_res.skills[0].name, "rust-dev");

        let sk_inst = state
            .translate_request(
                "sk2".into(),
                AppUiCommand::ProfileSkillsInstall(ProfileSkillsInstallParams {
                    profile_id: None,
                    repo: "https://example.com/skill".into(),
                    branch: None,
                    force: false,
                }),
            )
            .unwrap();
        assert_eq!(sk_inst.request.method, "skill/install");
        assert_eq!(
            sk_inst.request.params["source"],
            json!("https://example.com/skill")
        );

        let sk_rm = state
            .translate_request(
                "sk3".into(),
                AppUiCommand::ProfileSkillsRemove(ProfileSkillsRemoveParams {
                    profile_id: None,
                    name: "rust-dev".into(),
                }),
            )
            .unwrap();
        assert_eq!(sk_rm.request.method, "skill/remove");

        // Fork, SessionList, PermissionProfile, ApprovalScopes, ProfileLocalCreate
        let fk_tx = state
            .translate_request(
                "fk1".into(),
                AppUiCommand::SessionFork(SessionForkParams {
                    session_id: SessionKey("s1".into()),
                    new_chat_id: "branch-a".into(),
                    copy_messages: None,
                }),
            )
            .unwrap();
        assert_eq!(fk_tx.request.params["title"], json!("branch-a"));
        let TranslatedResponse::Value(fk_val) = state
            .translate_response(
                fk_tx.meta.unwrap(),
                json!({ "session": { "session_id": "ses_child", "message_count": 3 } }),
            )
            .unwrap()
        else {
            panic!("expected fork");
        };
        let fk_res: SessionForkResult = serde_json::from_value(fk_val).unwrap();
        assert_eq!(fk_res.new_session_id.0, "ses_child");
        assert_eq!(fk_res.parent_session_id.0, "s1");
        assert_eq!(fk_res.copied_messages, 3);

        let sl_tx = state
            .translate_request(
                "sl1".into(),
                AppUiCommand::ListSessions(SessionListParams {
                    cwd: Some("/repo".into()),
                    profile_id: None,
                    work_mode: None,
                    cursor: None,
                    limit: None,
                    workspace_id: None,
                }),
            )
            .unwrap();
        assert_eq!(sl_tx.request.params["workspace_root"], json!("/repo"));
        let TranslatedResponse::Value(sl_val) = state
            .translate_response(
                sl_tx.meta.unwrap(),
                json!({ "sessions": [{ "session_id": "s1", "title": "Main", "message_count": 2, "workspace_root": "/repo", "profile_id": "solo" }] }),
            )
            .unwrap()
        else {
            panic!("expected session list");
        };
        let sl_res: SessionListResult = serde_json::from_value(sl_val).unwrap();
        assert_eq!(sl_res.sessions[0]["id"], json!("s1"));

        let perm_list = state
            .translate_request(
                "p1".into(),
                AppUiCommand::ListPermissionProfiles(PermissionProfileListParams {
                    session_id: SessionKey("s1".into()),
                }),
            )
            .unwrap();
        let TranslatedResponse::Value(pl_val) = state
            .translate_response(
                perm_list.meta.unwrap(),
                json!({ "current_profile": "read_only" }),
            )
            .unwrap()
        else {
            panic!("expected perm list");
        };
        let pl_res: PermissionProfileListResult = serde_json::from_value(pl_val).unwrap();
        assert_eq!(pl_res.current.mode, PermissionProfileMode::ReadOnly);

        let perm_set = state
            .translate_request(
                "p2".into(),
                AppUiCommand::SetPermissionProfile(PermissionProfileSetParams {
                    session_id: SessionKey("s1".into()),
                    update: PermissionProfileUpdate {
                        mode: Some(PermissionProfileMode::DangerFullAccess),
                        network: None,
                        approval_policy: None,
                    },
                    runtime_mode: None,
                }),
            )
            .unwrap();
        assert_eq!(perm_set.request.params["profile"], json!("full"));

        let scopes_tx = state
            .translate_request(
                "sc1".into(),
                AppUiCommand::ListApprovalScopes(ApprovalScopesListParams {
                    session_id: SessionKey("s1".into()),
                }),
            )
            .unwrap();
        let TranslatedResponse::Value(sc_val) = state
            .translate_response(
                scopes_tx.meta.unwrap(),
                json!({ "scopes": [{ "scope": "shell", "granted_at": "2026-12-20T00:00:00Z" }] }),
            )
            .unwrap()
        else {
            panic!("expected scopes");
        };
        let sc_res: ApprovalScopesListResult = serde_json::from_value(sc_val).unwrap();
        assert_eq!(sc_res.scopes[0].scope_match, "shell");

        let plc_tx = state
            .translate_request(
                "plc1".into(),
                AppUiCommand::ProfileLocalCreate(ProfileLocalCreateParams {
                    requested_id: Some("dev".into()),
                    ..Default::default()
                }),
            )
            .unwrap();
        assert_eq!(plc_tx.request.params["name"], json!("dev"));
        let TranslatedResponse::Value(plc_val) = state
            .translate_response(
                plc_tx.meta.unwrap(),
                json!({
                    "profile": { "id": "solo", "name": "dev" },
                    "user": { "id": "usr_solo", "email": "solo@localhost", "name": "Dev" },
                    "created": true
                }),
            )
            .unwrap()
        else {
            panic!("expected profile local create");
        };
        let plc_res: ProfileLocalCreateResult = serde_json::from_value(plc_val).unwrap();
        assert_eq!(plc_res.profile_id, "solo");
        assert_eq!(plc_res.user_id, "usr_solo");
        assert!(plc_res.created);
    }

    #[test]
    fn protocol_exchange_switches_to_v2_and_runs_rollback_followup() {
        let mut exchange = super::super::ProtocolExchange::default();
        assert_eq!(exchange.wire, WireProtocol::Unknown);

        let cap_req = exchange
            .build_tracked_request(AppUiCommand::ListConfigCapabilities(
                crate::model::ConfigCapabilitiesListParams {},
            ))
            .unwrap();
        let cap_resp = json!({
            "jsonrpc": "2.0",
            "id": cap_req.id,
            "result": {
                "capabilities": {
                    "protocol": "octos-ui/v2",
                    "schema_version": 2,
                    "version": { "protocol": "octos-ui/v2", "schema_version": 2, "jsonrpc": "2.0" },
                    "capabilities_schema_version": 2,
                    "supported_methods": ["config/capabilities/list", "session/open", "session/hydrate", "session/rollback"],
                    "supported_notifications": ["turn/started", "message/delta"],
                    "supported_features": ["approval.typed.v1", "session.workspace_cwd.v1"]
                }
            }
        });
        let ev = exchange.decode_rpc_text(&cap_resp.to_string()).unwrap();
        assert!(matches!(ev, Some(ClientEvent::Capabilities(_))));
        assert_eq!(exchange.wire, WireProtocol::V2);

        // Next outbound request is automatically translated to OUP v2.
        let open_req = exchange
            .build_tracked_request(AppUiCommand::OpenSession(SessionOpenParams {
                session_id: SessionKey("ses_x".into()),
                session_ref: None,
                topic: None,
                profile_id: None,
                cwd: Some("/work".into()),
                sandbox: None,
                after: None,
                client_commands: None,
                work_mode: None,
            }))
            .unwrap();
        assert_eq!(open_req.params["workspace_root"], json!("/work"));
        assert!(open_req.params.get("cwd").is_none());

        // Rollback queues an internal follow-up `session/hydrate` request.
        let rb_req = exchange
            .build_tracked_request(AppUiCommand::SessionRollback(SessionRollbackParams {
                session_id: SessionKey("ses_x".into()),
                num_turns: 1,
            }))
            .unwrap();
        assert_eq!(rb_req.method, "session/rollback");
        let rb_ack = json!({
            "jsonrpc": "2.0",
            "id": rb_req.id,
            "result": { "ok": true, "deleted_messages": 2 }
        });
        let intermediate = exchange.decode_rpc_text(&rb_ack.to_string()).unwrap();
        assert!(intermediate.is_none());

        let followups = exchange.take_followup_requests();
        assert_eq!(followups.len(), 1);
        assert_eq!(followups[0].method, "session/hydrate");

        let hydrate_reply = json!({
            "jsonrpc": "2.0",
            "id": followups[0].id,
            "result": {
                "session": {
                    "session_id": "ses_x",
                    "profile_id": "solo",
                    "workspace_root": "/work",
                    "title": "X",
                    "permission_profile": "sandbox",
                    "message_count": 0
                },
                "messages": [],
                "turn_state": {
                    "session_id": "ses_x",
                    "running": false,
                    "pending_approvals": [],
                    "pending_questions": []
                }
            }
        });
        let rb_ev = exchange
            .decode_rpc_text(&hydrate_reply.to_string())
            .unwrap();
        assert!(matches!(rb_ev, Some(ClientEvent::SessionRollback(_))));

        // V2 hot-path notifications (`message/delta`) are NOT consumed by v1 fast path.
        let delta_frame = json!({
            "jsonrpc": "2.0",
            "method": "message/delta",
            "params": {
                "session_id": "ses_x",
                "turn_id": "trn_00000000000000000000000000000005",
                "event_seq": 1,
                "event_type": "message/delta",
                "payload": { "delta": "hi from v2" }
            }
        });
        let delta_ev = exchange.decode_rpc_text(&delta_frame.to_string()).unwrap();
        assert!(matches!(
            delta_ev,
            Some(ClientEvent::App(ref ev)) if matches!(
                ev.as_ref(),
                AppUiEvent::Protocol(UiNotification::MessageDelta(d)) if d.text == "hi from v2"
            )
        ));
    }

    #[test]
    fn capabilities_barrier_timeout_falls_back_to_v1_without_hanging() {
        use std::time::{Duration, Instant};

        let mut backend = super::super::ProtocolAppUiBackend::new(super::super::AppUiLaunch {
            endpoint: Some(super::super::AppUiEndpoint::websocket(
                "ws://127.0.0.1:1/ui-protocol",
                None,
            )),
            ..Default::default()
        });
        backend.capabilities_barrier = Some(super::super::RequestBarrier {
            request_id: "tui-1".into(),
            started_at: Instant::now() - Duration::from_secs(10),
        });
        backend.protocol.pending_requests.insert(
            "tui-1".into(),
            super::super::PendingRequest {
                method: APPUI_METHOD_CONFIG_CAPABILITIES_LIST.into(),
                select_session: None,
                hydrate_session: None,
                target_session: None,
                interrupt_target: None,
            },
        );
        backend.check_protocol_barrier_timeouts();
        assert!(backend.capabilities_barrier.is_none());
        assert_eq!(backend.protocol.wire, WireProtocol::V1);
        assert!(!backend.protocol.pending_requests.contains_key("tui-1"));
    }

    #[test]
    fn capabilities_barrier_holds_bootstrap_open_until_v2_negotiated() {
        use super::super::AppUiBackend;
        use futures::{SinkExt, StreamExt};
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        let listener = match std::net::TcpListener::bind("127.0.0.1:0") {
            Ok(l) => l,
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => return,
            Err(err) => panic!("bind test listener: {err}"),
        };
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::channel::<Value>();

        let server = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let (stream, _) = listener.accept().unwrap();
                stream.set_nonblocking(true).unwrap();
                let stream = tokio::net::TcpStream::from_std(stream).unwrap();
                let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();

                // First frame MUST be `config/capabilities/list`; while we delay
                // answering, `session/open` must stay buffered behind the barrier.
                let first = ws.next().await.unwrap().unwrap();
                let req: Value = serde_json::from_str(first.to_text().unwrap()).unwrap();
                let _ = tx.send(req.clone());
                assert_eq!(req["method"], "config/capabilities/list");
                assert!(
                    tokio::time::timeout(Duration::from_millis(80), ws.next())
                        .await
                        .is_err(),
                    "session/open must wait behind capabilities_barrier before capabilities reply"
                );

                let cap_reply = json!({
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "result": {
                        "capabilities": {
                            "protocol": "octos-ui/v2",
                            "schema_version": 2,
                            "version": { "protocol": "octos-ui/v2", "schema_version": 2, "jsonrpc": "2.0" },
                            "capabilities_schema_version": 2,
                            "supported_methods": ["config/capabilities/list", "session/open"],
                            "supported_notifications": ["turn/started"],
                            "supported_features": ["approval.typed.v1", "session.workspace_cwd.v1", "state.session_hydrate.v1", "user_question.v1"]
                        }
                    }
                });
                ws.send(tokio_tungstenite::tungstenite::Message::Text(
                    cap_reply.to_string().into(),
                ))
                .await
                .unwrap();

                let second = ws.next().await.unwrap().unwrap();
                let open_req: Value = serde_json::from_str(second.to_text().unwrap()).unwrap();
                let _ = tx.send(open_req.clone());
                let open_reply = json!({
                    "jsonrpc": "2.0",
                    "id": open_req["id"],
                    "result": {
                        "session": {
                            "session_id": open_req["params"]["session_id"],
                            "profile_id": "solo",
                            "workspace_root": open_req["params"]["workspace_root"],
                            "title": "Demo",
                            "permission_profile": "sandbox",
                            "message_count": 0
                        },
                        "created": true
                    }
                });
                ws.send(tokio_tungstenite::tungstenite::Message::Text(
                    open_reply.to_string().into(),
                ))
                .await
                .unwrap();
            });
        });

        let mut backend = super::super::ProtocolAppUiBackend::new(super::super::AppUiLaunch {
            endpoint: Some(super::super::AppUiEndpoint::websocket(
                format!("ws://{addr}/api/ui-protocol/ws"),
                None,
            )),
            session_id: Some(SessionKey("ses_barrier".into())),
            cwd: Some("/tmp/v2-proj".into()),
            ..Default::default()
        });
        backend.bootstrap().expect("bootstrap");

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_caps = false;
        let mut saw_open = false;
        while Instant::now() < deadline && (!saw_caps || !saw_open) {
            if let Some(ev) = backend.next_event().unwrap() {
                match ev {
                    ClientEvent::Capabilities(c) => {
                        assert_eq!(c.result.capabilities.version.protocol, "octos-ui/v2");
                        saw_caps = true;
                    }
                    ClientEvent::App(inner) => {
                        if let AppUiEvent::Protocol(UiNotification::SessionOpened(o)) = *inner {
                            assert_eq!(o.session_id.0, "ses_barrier");
                            assert_eq!(o.workspace_root.as_deref(), Some("/tmp/v2-proj"));
                            saw_open = true;
                        }
                    }
                    _ => {}
                }
            } else {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        assert!(
            saw_caps && saw_open,
            "saw_caps={saw_caps} saw_open={saw_open}"
        );

        let _cap_req = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let open_req = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(open_req["method"], "session/open");
        assert_eq!(open_req["params"]["workspace_root"], json!("/tmp/v2-proj"));
        assert!(
            open_req["params"].get("cwd").is_none(),
            "session/open must be serialized as OUP v2 after capabilities_barrier releases"
        );
        server.join().unwrap();
    }

    fn exercise_live_octos_v3_backend(
        backend: &mut super::super::ProtocolAppUiBackend,
        ws_dir: &std::path::Path,
        label: &str,
    ) {
        use super::super::AppUiBackend;
        use std::time::{Duration, Instant};

        fn poll_until<F, T>(
            backend: &mut super::super::ProtocolAppUiBackend,
            label: &str,
            step: &str,
            mut pred: F,
        ) -> T
        where
            F: FnMut(ClientEvent) -> Option<T>,
        {
            let deadline = Instant::now() + Duration::from_secs(15);
            let mut seen = Vec::new();
            while Instant::now() < deadline {
                if let Some(ev) = backend.next_event().expect("poll backend") {
                    if let ClientEvent::App(ref inner) = ev
                        && let AppUiEvent::Error(err) = inner.as_ref()
                    {
                        panic!("[{label}/{step}] unexpected error event: {err:?} (seen: {seen:?})");
                    }
                    let dbg = format!("{ev:?}");
                    if let Some(matched) = pred(ev) {
                        return matched;
                    }
                    seen.push(dbg);
                } else {
                    std::thread::sleep(Duration::from_millis(15));
                }
            }
            panic!("[{label}/{step}] timed out waiting for event; seen: {seen:?}");
        }

        let _snapshot = backend.bootstrap().expect("bootstrap connects");
        let caps = poll_until(backend, label, "capabilities", |ev| match ev {
            ClientEvent::Capabilities(c) => Some(c),
            _ => None,
        });
        assert_eq!(caps.result.capabilities.version.protocol, "octos-ui/v2");
        assert_eq!(backend.protocol.wire, WireProtocol::V2);
        assert_eq!(
            crate::cmd::doctor::compare_against_server(&caps.result.capabilities).status,
            crate::cmd::doctor::CheckStatus::Pass
        );
        assert!(
            caps.result
                .capabilities
                .supports_feature("session.workspace_cwd.v1")
        );

        let opened = poll_until(backend, label, "session/open", |ev| match ev {
            ClientEvent::App(inner) => match *inner {
                AppUiEvent::Protocol(UiNotification::SessionOpened(o)) => Some(o),
                _ => None,
            },
            _ => None,
        });
        let sid = opened.session_id.clone();
        assert_eq!(
            opened.workspace_root.as_deref(),
            Some(ws_dir.to_string_lossy().as_ref())
        );

        // session/hydrate
        backend
            .send(AppUiCommand::HydrateSession(SessionHydrateParams {
                session_id: sid.clone(),
                after: None,
                include: vec![],
                session_ref: None,
                message_cursor: None,
            }))
            .unwrap();
        let hydrated = poll_until(backend, label, "session/hydrate", |ev| match ev {
            ClientEvent::SessionHydrate(h) => Some(h),
            _ => None,
        });
        assert_eq!(hydrated.session_id, sid);

        // session/list
        backend
            .send(AppUiCommand::ListSessions(SessionListParams {
                cwd: Some(ws_dir.to_string_lossy().into_owned()),
                profile_id: None,
                work_mode: None,
                cursor: None,
                limit: None,
                workspace_id: None,
            }))
            .unwrap();
        let listed = poll_until(backend, label, "session/list", |ev| match ev {
            ClientEvent::SessionList(l) => Some(l),
            _ => None,
        });
        let rows = listed.sessions.as_array().expect("sessions array");
        assert!(
            rows.iter()
                .any(|r| r.get("id").and_then(Value::as_str) == Some(sid.0.as_str())),
            "expected opened session in session/list: {rows:?}"
        );

        // session/status/read
        backend
            .send(AppUiCommand::ReadSessionStatus(SessionStatusReadParams {
                session_id: sid.clone(),
            }))
            .unwrap();
        let status = poll_until(backend, label, "session/status/read", |ev| match ev {
            ClientEvent::SessionStatus(s) => Some(s),
            _ => None,
        });
        assert_eq!(
            status.result.workspace_root.as_deref(),
            Some(ws_dir.to_string_lossy().as_ref())
        );
        assert_eq!(
            status.result.permission_profile.as_deref(),
            Some("workspace-write")
        );

        // turn/state/get
        backend
            .send(AppUiCommand::GetTurnState(TurnStateGetParams {
                session_id: sid.clone(),
                turn_id: TurnId::new(),
            }))
            .unwrap();
        let turn_state = poll_until(backend, label, "turn/state/get", |ev| match ev {
            ClientEvent::Autonomy(a) => match a.result {
                crate::client_event::AutonomyResult::TurnState(ts) => Some(ts),
                _ => None,
            },
            _ => None,
        });
        assert_eq!(turn_state.running, Some(false));

        // diff/workspace/get & diff/preview/get against real git diff
        backend
            .send(AppUiCommand::GetWorkspaceDiff {
                session_id: sid.clone(),
                profile_id: None,
                request_id: "diff-ws-1".into(),
            })
            .unwrap();
        let ws_diff = poll_until(backend, label, "diff/workspace/get", |ev| match ev {
            ClientEvent::WorkspaceDiff { result, .. } => Some(result),
            _ => None,
        });
        assert_eq!(ws_diff.status, "ready");
        assert!(
            ws_diff
                .preview
                .files
                .iter()
                .any(|f| f.path == "README.md" && !f.hunks.is_empty()),
            "expected parsed git diff hunk for README.md: {:?}",
            ws_diff.preview.files
        );

        let pid = PreviewId::new();
        backend
            .send(AppUiCommand::GetDiffPreview(DiffPreviewGetParams {
                session_id: sid.clone(),
                preview_id: pid.clone(),
            }))
            .unwrap();
        let diff_preview = poll_until(backend, label, "diff/preview/get", |ev| match ev {
            ClientEvent::DiffPreview(d) => Some(d),
            _ => None,
        });
        assert_eq!(diff_preview.preview.preview_id, pid);
        assert!(!diff_preview.preview.files.is_empty());

        // permission/profile/list & set
        backend
            .send(AppUiCommand::ListPermissionProfiles(
                PermissionProfileListParams {
                    session_id: sid.clone(),
                },
            ))
            .unwrap();
        let perm_list = poll_until(backend, label, "permission/profile/list", |ev| match ev {
            ClientEvent::PermissionProfile(p) => Some(p),
            _ => None,
        });
        assert_eq!(
            perm_list.current.mode,
            PermissionProfileMode::WorkspaceWrite
        );

        backend
            .send(AppUiCommand::SetPermissionProfile(
                PermissionProfileSetParams {
                    session_id: sid.clone(),
                    update: PermissionProfileUpdate {
                        mode: Some(PermissionProfileMode::ReadOnly),
                        network: None,
                        approval_policy: None,
                    },
                    runtime_mode: None,
                },
            ))
            .unwrap();
        let perm_set = poll_until(backend, label, "permission/profile/set", |ev| match ev {
            ClientEvent::PermissionProfile(p) => Some(p),
            _ => None,
        });
        assert_eq!(perm_set.current.mode, PermissionProfileMode::ReadOnly);

        // profile/llm/catalog, list, upsert, select, delete
        backend
            .send(AppUiCommand::ProfileLlmCatalog(ProfileLlmCatalogParams {}))
            .unwrap();
        let catalog = poll_until(backend, label, "profile/llm/catalog", |ev| match ev {
            ClientEvent::ProfileLlmCatalog(c) => Some(c),
            _ => None,
        });
        assert!(catalog.result.family_is_keyless("openai_compatible"));
        assert!(!catalog.result.family_is_keyless("openai"));

        backend
            .send(AppUiCommand::ProfileLlmUpsert(ProfileLlmUpsertParams {
                profile_id: None,
                selection: LlmSelectionConfig {
                    family_id: "openai_compatible".into(),
                    model_id: "local-test-model".into(),
                    route: LlmRouteConfig {
                        route_id: "openai_compatible".into(),
                        label: Some("Local Test".into()),
                        base_url: Some("http://127.0.0.1:18080/v1".into()),
                        api_key_env: None,
                        api_type: Some("openai_compatible".into()),
                    },
                    ..LlmSelectionConfig::default()
                },
                api_key: None,
                set_primary: true,
            }))
            .unwrap();
        let upserted = poll_until(backend, label, "profile/llm/upsert", |ev| match ev {
            ClientEvent::ProfileLlmMutation(m) => Some(m),
            _ => None,
        });
        assert!(upserted.result.applied);
        let saved_route_id = upserted
            .result
            .primary
            .as_ref()
            .and_then(|p| p.route_id.clone())
            .expect("saved route id");

        backend
            .send(AppUiCommand::ProfileLlmList(ProfileLlmListParams {
                profile_id: None,
            }))
            .unwrap();
        let llm_list = poll_until(backend, label, "profile/llm/list", |ev| match ev {
            ClientEvent::ProfileLlmList(l) => Some(l),
            _ => None,
        });
        assert_eq!(
            llm_list.result.primary.as_ref().map(|p| p.model.as_str()),
            Some("local-test-model")
        );

        backend
            .send(AppUiCommand::ProfileLlmSelect(ProfileLlmSelectParams {
                profile_id: None,
                session_id: Some(sid.clone()),
                family_id: "openai_compatible".into(),
                model_id: "local-test-model".into(),
                route_id: saved_route_id.clone(),
            }))
            .unwrap();
        let selected = poll_until(backend, label, "profile/llm/select", |ev| match ev {
            ClientEvent::ModelSelect(s) => Some(s),
            _ => None,
        });
        assert!(selected.result.applied);
        assert_eq!(selected.result.selected.model, "local-test-model");

        backend
            .send(AppUiCommand::ProfileLlmDelete(ProfileLlmDeleteParams {
                profile_id: None,
                family_id: "openai_compatible".into(),
                model_id: "local-test-model".into(),
                route_id: saved_route_id,
            }))
            .unwrap();
        let deleted = poll_until(backend, label, "profile/llm/delete", |ev| match ev {
            ClientEvent::ProfileLlmMutation(m) => Some(m),
            _ => None,
        });
        assert!(deleted.result.applied);

        // tool/status/list
        backend
            .send(AppUiCommand::ListToolStatus(ToolStatusListParams {
                session_id: sid.clone(),
                include_denied: true,
            }))
            .unwrap();
        let tools = poll_until(backend, label, "tool/status/list", |ev| match ev {
            ClientEvent::ToolStatus(t) => Some(t),
            _ => None,
        });
        assert!(!tools.result.tools.is_empty());

        // mcp/status/list + mcp/config/{list,upsert,set_enabled,delete}
        backend
            .send(AppUiCommand::ListMcpStatus(McpStatusListParams {
                session_id: sid.clone(),
                include_disabled: true,
            }))
            .unwrap();
        let _ = poll_until(backend, label, "mcp/status/list", |ev| match ev {
            ClientEvent::McpStatus(m) => Some(m),
            _ => None,
        });

        backend
            .send(AppUiCommand::UpsertMcpConfig(McpConfigUpsertParams {
                profile_id: None,
                server: "local-mcp-test".into(),
                config: json!({ "url": "http://127.0.0.1:19999/mcp" }),
                enabled: Some(false),
            }))
            .unwrap();
        let mcp_up = poll_until(backend, label, "mcp/config/upsert", |ev| match ev {
            ClientEvent::McpConfigMutation(m) => Some(m),
            _ => None,
        });
        assert!(mcp_up.result.ok);

        backend
            .send(AppUiCommand::ListMcpConfig(McpConfigListParams {
                session_id: Some(sid.clone()),
                profile_id: None,
                include_disabled: true,
            }))
            .unwrap();
        let mcp_list = poll_until(backend, label, "mcp/config/list", |ev| match ev {
            ClientEvent::McpConfigList(m) => Some(m),
            _ => None,
        });
        assert!(
            mcp_list
                .result
                .servers
                .iter()
                .any(|s| s.name == "local-mcp-test")
        );

        backend
            .send(AppUiCommand::SetMcpConfigEnabled(
                McpConfigSetEnabledParams {
                    profile_id: None,
                    server: "local-mcp-test".into(),
                    enabled: false,
                },
            ))
            .unwrap();
        let mcp_en = poll_until(backend, label, "mcp/config/set_enabled", |ev| match ev {
            ClientEvent::McpConfigMutation(m) => Some(m),
            _ => None,
        });
        assert!(mcp_en.result.ok);

        backend
            .send(AppUiCommand::DeleteMcpConfig(McpConfigDeleteParams {
                profile_id: None,
                server: "local-mcp-test".into(),
            }))
            .unwrap();
        let mcp_del = poll_until(backend, label, "mcp/config/delete", |ev| match ev {
            ClientEvent::McpConfigMutation(m) => Some(m),
            _ => None,
        });
        assert!(mcp_del.result.ok);

        // profile/skills/list
        backend
            .send(AppUiCommand::ProfileSkillsList(ProfileSkillsListParams {
                profile_id: None,
            }))
            .unwrap();
        let _ = poll_until(backend, label, "profile/skills/list", |ev| match ev {
            ClientEvent::ProfileSkillsList(s) => Some(s),
            _ => None,
        });

        // session/fork
        backend
            .send(AppUiCommand::SessionFork(SessionForkParams {
                session_id: sid.clone(),
                new_chat_id: "forked-live".into(),
                copy_messages: None,
            }))
            .unwrap();
        let forked = poll_until(backend, label, "session/fork", |ev| match ev {
            ClientEvent::SessionFork(f) => Some(f),
            _ => None,
        });
        assert_eq!(forked.parent_session_id, sid);
        assert_ne!(forked.new_session_id, sid);

        // session/rollback (verifies internal rollback -> hydrate chaining!)
        backend
            .send(AppUiCommand::SessionRollback(SessionRollbackParams {
                session_id: sid.clone(),
                num_turns: 1,
            }))
            .unwrap();
        let rolled = poll_until(backend, label, "session/rollback", |ev| match ev {
            ClientEvent::SessionRollback(r) => Some(r),
            _ => None,
        });
        assert_eq!(rolled.thread.session_id, sid);
    }

    fn init_temp_git_workspace() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("temp git ws");
        let run = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .env("GIT_AUTHOR_NAME", "Octos Test")
                .env("GIT_AUTHOR_EMAIL", "test@octos.local")
                .env("GIT_COMMITTER_NAME", "Octos Test")
                .env("GIT_COMMITTER_EMAIL", "test@octos.local")
                .status()
                .expect("run git");
            assert!(status.success(), "git {args:?} failed");
        };
        run(&["init", "-q"]);
        std::fs::write(dir.path().join("README.md"), "line one\nline two\n").unwrap();
        run(&["add", "README.md"]);
        run(&["commit", "-q", "-m", "initial"]);
        std::fs::write(
            dir.path().join("README.md"),
            "line one\nline two updated\nline three\n",
        )
        .unwrap();
        dir
    }

    #[test]
    #[ignore = "requires local Octos 3.0 binary (OCTOS_V3_BIN or /tmp/octos-next-live/target/debug/octos)"]
    fn live_e2e_octos_v3_stdio_and_websocket() {
        let bin = std::env::var("OCTOS_V3_BIN")
            .unwrap_or_else(|_| "/tmp/octos-next-live/target/debug/octos".into());
        assert!(
            std::path::Path::new(&bin).is_file(),
            "Octos 3.0 binary not found at {bin}"
        );

        let git_ws = init_temp_git_workspace();
        let ws_path = git_ws
            .path()
            .canonicalize()
            .unwrap_or_else(|_| git_ws.path().to_path_buf());

        // 1. Live stdio (`octos serve --stdio --solo`)
        let stdio_data = tempfile::tempdir().expect("stdio data dir");
        let stdio_cmd = format!(
            "{bin} serve --stdio --solo --data-dir {} --workspace {}",
            stdio_data.path().display(),
            ws_path.display()
        );
        let mut stdio_backend =
            super::super::ProtocolAppUiBackend::new(super::super::AppUiLaunch {
                endpoint: Some(super::super::AppUiEndpoint::stdio(stdio_cmd)),
                session_id: Some(SessionKey("live-v3-stdio".into())),
                cwd: Some(ws_path.to_string_lossy().into_owned()),
                ..Default::default()
            });
        exercise_live_octos_v3_backend(&mut stdio_backend, &ws_path, "stdio");
        drop(stdio_backend);

        // 2. Live WebSocket (`octos serve --solo --host 127.0.0.1 --port <port>`)
        let ws_data = tempfile::tempdir().expect("ws data dir");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let mut server = std::process::Command::new(&bin)
            .args([
                "serve",
                "--solo",
                "--host",
                "127.0.0.1",
                "--port",
                &port.to_string(),
                "--data-dir",
                &ws_data.path().to_string_lossy(),
                "--workspace",
                &ws_path.to_string_lossy(),
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn octos serve --solo");

        // Wait for TCP listen readiness.
        let ready_deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < ready_deadline {
            if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }

        let ws_url = format!("ws://127.0.0.1:{port}/api/ui-protocol/ws");
        let mut ws_backend = super::super::ProtocolAppUiBackend::new(super::super::AppUiLaunch {
            endpoint: Some(super::super::AppUiEndpoint::websocket(ws_url.clone(), None)),
            session_id: Some(SessionKey("live-v3-ws".into())),
            cwd: Some(ws_path.to_string_lossy().into_owned()),
            ..Default::default()
        });
        let run_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            exercise_live_octos_v3_backend(&mut ws_backend, &ws_path, "websocket");
        }));
        drop(ws_backend);

        let _ = server.kill();
        let _ = server.wait();
        if let Err(payload) = run_result {
            std::panic::resume_unwind(payload);
        }
    }
}

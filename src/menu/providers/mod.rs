//! Local and capability-backed menu providers for the M9.34 framework.
//!
//! Providers use only the canonical `menu::types` contract. This prevents the
//! menu registry, renderer, and store from drifting into parallel type systems.

use crossterm::event::{KeyCode, KeyModifiers};
use octos_ui_protocol::ui_protocol::{
    ApprovalScopesListParams, PermissionNetworkPolicy, PermissionProfileListParams,
    PermissionProfileMode, PermissionProfileSelection, PermissionProfileSetParams,
    PermissionProfileUpdate, methods,
};
use serde_json::Value;

use crate::menu::{
    AppUiActionKind, AvailabilityStatus, ClientEffect, CommandRegistry, KeyBinding, LocalAction,
    MenuAction, MenuAppSnapshot, MenuBuildResult, MenuContext, MenuId, MenuItem, MenuItemState,
    MenuMode, MenuPreview, MenuPreviewRow, MenuProvider, MenuRegistry, MenuSpec, MenuStatusSpec,
    MenuTab,
    registry::{
        APPUI_MCP_MENU_METHODS_ANY, APPUI_METHOD_APPROVAL_SCOPES_CLEAR, APPUI_METHOD_AUTH_LOGOUT,
        APPUI_METHOD_AUTH_ME, APPUI_METHOD_AUTH_SEND_CODE, APPUI_METHOD_AUTH_STATUS,
        APPUI_METHOD_AUTH_VERIFY, APPUI_METHOD_MCP_CONFIG_DELETE, APPUI_METHOD_MCP_CONFIG_LIST,
        APPUI_METHOD_MCP_CONFIG_SET_ENABLED, APPUI_METHOD_MCP_CONFIG_TEST,
        APPUI_METHOD_MCP_CONFIG_UPSERT, APPUI_METHOD_MCP_STATUS_LIST, APPUI_METHOD_MODEL_LIST,
        APPUI_METHOD_MODEL_SELECT, APPUI_METHOD_PERMISSION_PROFILE_LIST,
        APPUI_METHOD_PERMISSION_PROFILE_SET, APPUI_METHOD_PROFILE_LLM_CATALOG,
        APPUI_METHOD_PROFILE_LLM_DELETE, APPUI_METHOD_PROFILE_LLM_FETCH_MODELS,
        APPUI_METHOD_PROFILE_LLM_TEST, APPUI_METHOD_PROFILE_LLM_UPSERT,
        APPUI_METHOD_PROFILE_LOCAL_CREATE, APPUI_METHOD_PROFILE_SKILLS_INSTALL,
        APPUI_METHOD_PROFILE_SKILLS_LIST, APPUI_METHOD_PROFILE_SKILLS_REGISTRY_SEARCH,
        APPUI_METHOD_PROFILE_SKILLS_REMOVE, APPUI_METHOD_SESSION_COMPACT,
        APPUI_METHOD_SESSION_COMPACT_MODE_SET, APPUI_METHOD_TOOL_CONFIG_DELETE,
        APPUI_METHOD_TOOL_CONFIG_LIST, APPUI_METHOD_TOOL_CONFIG_SET_ENABLED,
        APPUI_METHOD_TOOL_CONFIG_TEST, APPUI_METHOD_TOOL_CONFIG_UPSERT,
        APPUI_METHOD_TOOL_STATUS_LIST, APPUI_ONBOARDING_METHODS_ANY,
        APPUI_PERMISSION_MENU_METHODS_ANY, APPUI_PROVIDER_MENU_METHODS_ANY,
        APPUI_TOOL_SETTINGS_MENU_METHODS_ANY, MENU_COMPACT_CONFIRM, MENU_CONTEXT, MENU_COST,
        MENU_HELP, MENU_KEYMAP, MENU_LOGIN, MENU_MCP, MENU_MODEL, MENU_MODEL_CONFIG, MENU_ONBOARD,
        MENU_ONBOARD_LANGUAGE, MENU_PERMISSIONS, MENU_RESUME, MENU_REWIND, MENU_SKILLS,
        MENU_STATUS, MENU_STATUS_LINE, MENU_THEME, MENU_TITLE, MENU_TOOL_SETTINGS,
    },
};
use crate::model::{
    AppUiCommand, AuthLogoutParams, AuthMeParams, AuthStatusParams, LlmConfiguredProvider,
    LlmRouteConfig, LlmSelectionConfig, McpConfigDeleteParams, McpConfigEntry, McpConfigListParams,
    McpConfigSetEnabledParams, McpConfigTestParams, McpStatus, McpStatusListParams, ModelStatus,
    OnboardingAction, OnboardingProviderPending, OnboardingProviderSaveTarget,
    OnboardingProviderStatus, OnboardingWizardState, ProfileLlmListParams, ProfileLlmSelectParams,
    ProfileSkillsInstallParams, ProfileSkillsListParams, ProfileSkillsRemoveParams,
    RuntimePolicyMcpServer, SessionCompactModeParams, SessionCompactParams,
    SessionStatusReadParams, ToolConfigDeleteParams, ToolConfigEntry, ToolConfigListParams,
    ToolConfigSetEnabledParams, ToolConfigTestParams, ToolStatus, ToolStatusListParams,
};

pub fn core_menu_registry() -> MenuRegistry {
    let mut registry = MenuRegistry::new();
    for provider in [
        Provider::Help,
        Provider::Onboard,
        Provider::OnboardLanguage,
        Provider::OnboardFamily,
        Provider::OnboardModel,
        Provider::OnboardRoute,
        Provider::OnboardWorkspace,
        Provider::OnboardDone,
        Provider::ProfilePicker,
        Provider::ProfileActions,
        Provider::ProfileDeleteConfirm,
        Provider::LaunchPrompt,
        Provider::Login,
        Provider::Theme,
        Provider::Thinking,
        Provider::Lang,
        Provider::StatusLine,
        Provider::Title,
        Provider::Keymap,
        Provider::Status,
        Provider::Cost,
        Provider::CompactConfirm,
        Provider::Context,
        Provider::Resume,
        Provider::Agents,
        Provider::Loops,
        Provider::LoopActions,
        Provider::LoopDeleteConfirm,
        Provider::Rewind,
        Provider::Model,
        Provider::ModelConfig,
        Provider::ModelRemove,
        Provider::ModelRemoveConfirm,
        Provider::Permissions,
        Provider::Mcp,
        Provider::ToolSettings,
        Provider::Skills,
        Provider::Research,
        Provider::ResearchRemoveConfirm,
        Provider::ResearchLaneKey,
        Provider::Undo,
        Provider::UndoConfirm,
        Provider::Sessions,
        Provider::FilePicker,
        Provider::CommandPalette,
    ] {
        registry
            .register_provider(provider)
            .expect("core menu provider ids are unique");
    }
    registry
}

#[derive(Debug, Clone, Copy)]
enum Provider {
    Help,
    Onboard,
    ProfilePicker,
    ProfileActions,
    ProfileDeleteConfirm,
    LaunchPrompt,
    OnboardLanguage,
    OnboardFamily,
    OnboardModel,
    OnboardRoute,
    OnboardWorkspace,
    OnboardDone,
    Login,
    Theme,
    Thinking,
    Lang,
    StatusLine,
    Title,
    Keymap,
    Status,
    Cost,
    CompactConfirm,
    Context,
    Resume,
    Agents,
    Loops,
    LoopActions,
    LoopDeleteConfirm,
    Rewind,
    Model,
    ModelConfig,
    ModelRemove,
    ModelRemoveConfirm,
    Permissions,
    Mcp,
    ToolSettings,
    Skills,
    Research,
    ResearchRemoveConfirm,
    ResearchLaneKey,
    FilePicker,
    Undo,
    UndoConfirm,
    Sessions,
    CommandPalette,
}

impl MenuProvider for Provider {
    fn id(&self) -> MenuId {
        MenuId::from(match self {
            Self::Help => MENU_HELP,
            Self::Onboard => MENU_ONBOARD,
            Self::ProfilePicker => crate::menu::registry::MENU_PROFILE_PICKER,
            Self::ProfileActions => crate::menu::registry::MENU_PROFILE_ACTIONS,
            Self::ProfileDeleteConfirm => crate::menu::registry::MENU_PROFILE_DELETE_CONFIRM,
            Self::LaunchPrompt => crate::menu::registry::MENU_LAUNCH_PROMPT,
            Self::OnboardLanguage => MENU_ONBOARD_LANGUAGE,
            Self::OnboardFamily => crate::menu::registry::MENU_ONBOARD_FAMILY,
            Self::OnboardModel => crate::menu::registry::MENU_ONBOARD_MODEL,
            Self::OnboardRoute => crate::menu::registry::MENU_ONBOARD_ROUTE,
            Self::OnboardWorkspace => crate::menu::registry::MENU_ONBOARD_WORKSPACE,
            Self::OnboardDone => crate::menu::registry::MENU_ONBOARD_DONE,
            Self::Login => MENU_LOGIN,
            Self::Theme => MENU_THEME,
            Self::Thinking => crate::menu::registry::MENU_THINKING,
            Self::Lang => crate::menu::registry::MENU_LANG,
            Self::StatusLine => MENU_STATUS_LINE,
            Self::Title => MENU_TITLE,
            Self::Keymap => MENU_KEYMAP,
            Self::Status => MENU_STATUS,
            Self::Cost => MENU_COST,
            Self::CompactConfirm => MENU_COMPACT_CONFIRM,
            Self::Context => MENU_CONTEXT,
            Self::Resume => MENU_RESUME,
            Self::Agents => crate::menu::registry::MENU_AGENTS,
            Self::Loops => crate::menu::registry::MENU_LOOPS,
            Self::LoopActions => crate::menu::registry::MENU_LOOP_ACTIONS,
            Self::LoopDeleteConfirm => crate::menu::registry::MENU_LOOP_DELETE_CONFIRM,
            Self::Rewind => MENU_REWIND,
            Self::Model => MENU_MODEL,
            Self::ModelConfig => MENU_MODEL_CONFIG,
            Self::ModelRemove => crate::menu::registry::MENU_MODEL_REMOVE,
            Self::ModelRemoveConfirm => crate::menu::registry::MENU_MODEL_REMOVE_CONFIRM,
            Self::Permissions => MENU_PERMISSIONS,
            Self::Mcp => MENU_MCP,
            Self::ToolSettings => MENU_TOOL_SETTINGS,
            Self::Skills => MENU_SKILLS,
            Self::Research => crate::menu::registry::MENU_RESEARCH,
            Self::ResearchRemoveConfirm => crate::menu::registry::MENU_RESEARCH_REMOVE_CONFIRM,
            Self::ResearchLaneKey => crate::menu::registry::MENU_RESEARCH_LANE_KEY,
            Self::FilePicker => crate::menu::registry::MENU_FILE_PICKER,
            Self::Undo => crate::menu::registry::MENU_UNDO,
            Self::UndoConfirm => crate::menu::registry::MENU_UNDO_CONFIRM,
            Self::Sessions => crate::menu::registry::MENU_SESSIONS,
            Self::CommandPalette => crate::menu::registry::MENU_COMMAND_PALETTE,
        })
    }

    fn build(&self, ctx: &MenuContext<'_>) -> MenuBuildResult {
        match self {
            Self::Help => MenuBuildResult::Ready(help_menu(ctx)),
            Self::Onboard => onboarding_menu(ctx),
            Self::ProfilePicker => profile_picker_menu(ctx),
            Self::ProfileActions => profile_actions_menu(ctx),
            Self::ProfileDeleteConfirm => profile_delete_confirm_menu(ctx),
            Self::LaunchPrompt => launch_prompt_menu(ctx),
            Self::OnboardLanguage => MenuBuildResult::Ready(onboarding_language_menu()),
            Self::OnboardFamily => onboarding_family_menu(ctx),
            Self::OnboardModel => onboarding_model_menu(ctx),
            Self::OnboardRoute => onboarding_route_menu(ctx),
            Self::OnboardWorkspace => onboarding_workspace_menu(ctx),
            Self::OnboardDone => onboarding_done_menu(ctx),
            Self::Login => login_menu(ctx),
            Self::Theme => MenuBuildResult::Ready(theme_menu(ctx)),
            Self::Thinking => MenuBuildResult::Ready(thinking_menu(ctx)),
            Self::Lang => MenuBuildResult::Ready(lang_menu(ctx)),
            Self::StatusLine => MenuBuildResult::Ready(status_line_menu(ctx)),
            Self::Title => MenuBuildResult::Ready(title_menu(ctx)),
            Self::Keymap => MenuBuildResult::Ready(keymap_menu()),
            Self::Status => MenuBuildResult::Ready(status_menu(ctx)),
            Self::Cost => cost_menu(ctx),
            Self::CompactConfirm => compact_confirm_menu(ctx),
            Self::Context => context_menu(ctx),
            Self::Resume => resume_menu(ctx),
            Self::Agents => agents_menu(ctx),
            Self::Loops => loops_menu(ctx),
            Self::LoopActions => loop_actions_menu(ctx),
            Self::LoopDeleteConfirm => loop_delete_confirm_menu(ctx),
            Self::Rewind => rewind_menu(ctx),
            Self::Model => model_menu(ctx),
            Self::ModelConfig => model_config_menu(ctx),
            Self::ModelRemove => model_remove_menu(ctx),
            Self::ModelRemoveConfirm => model_remove_confirm_menu(ctx),
            Self::Permissions => permissions_menu(ctx),
            Self::Mcp => mcp_menu(ctx),
            Self::ToolSettings => tool_settings_menu(ctx),
            Self::Skills => skills_menu(ctx),
            Self::Research => research_menu(ctx),
            Self::ResearchRemoveConfirm => research_remove_confirm_menu(ctx),
            Self::ResearchLaneKey => research_lane_key_menu(ctx),
            Self::FilePicker => file_picker_menu(ctx),
            Self::Undo => undo_menu(ctx),
            Self::UndoConfirm => undo_confirm_menu(ctx),
            Self::Sessions => sessions_menu(ctx),
            Self::CommandPalette => command_palette_menu(ctx),
        }
    }

    fn on_cancel(&self, _ctx: &mut MenuContext<'_>) -> Vec<ClientEffect> {
        Vec::new()
    }
}

mod autonomy;
mod extensibility;
mod model;
mod onboarding;
mod session;
mod settings;

use self::{autonomy::*, extensibility::*, model::*, onboarding::*, session::*, settings::*};

#[cfg(test)]
mod tests;

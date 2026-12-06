use super::*;
use crate::menu::{AvailabilityContext, CapabilitySet, TerminalSize};
use crate::model::{
    CodingToolContract, CodingToolContractPolicy, CodingToolContractTool, McpConfigEntry,
    McpConfigListResult, McpStatus, McpStatusSummary, ModelStatus, RuntimeHealthStatus,
    RuntimePolicyStamp, SessionCursorStatus, SessionMcpCatalog, SessionModelCatalog,
    SessionRuntimeStatus, SessionToolCatalog, SessionUsageStatus, ToolConfigEntry,
    ToolConfigListResult, ToolStatus,
};
use octos_core::SessionKey;
use octos_ui_protocol::ui_protocol::{TurnId, UiCursor};

fn appui_command(action: &MenuAction) -> &AppUiCommand {
    let MenuAction::SendAppUi(command) = action else {
        panic!("expected AppUI action");
    };
    command.as_ref()
}

fn ready_spec(result: MenuBuildResult) -> MenuSpec {
    match result {
        MenuBuildResult::Ready(spec) => spec,
        other => panic!("expected a ready menu, got {other:?}"),
    }
}

fn has_row(spec: &MenuSpec, id: &str) -> bool {
    spec.items.iter().any(|item| item.id == id)
}

#[test]
fn profile_step_shows_single_name_prompt_when_requested_id_supported() {
    let state = OnboardingWizardState::default();
    let spec = ready_spec(onboarding_local_profile_menu(&state, true, false));

    assert!(
        has_row(&spec, "onboard.local.requested_id"),
        "nameable flow shows the single Name-this-profile row"
    );
    // Profile identity is decoupled from the model — no family picker here.
    assert!(
        !has_row(&spec, "onboard.local.family"),
        "the profile step never offers a model-family choice"
    );
    // And the non-actionable "stays local" blurb is not a dead menu row.
    assert!(
        !has_row(&spec, "onboard.local.status"),
        "the info blurb lives in the right panel, not the action list"
    );
    assert!(
        !has_row(&spec, "onboard.local.name")
            && !has_row(&spec, "onboard.local.username")
            && !has_row(&spec, "onboard.local.email"),
        "nameable flow drops the name/username/email rows"
    );
    // Continue is never blocked — a suggestion is always available.
    let create = spec
        .items
        .iter()
        .find(|item| item.id == "onboard.local.create")
        .expect("create row present");
    assert!(
        create.disabled_reason.is_none(),
        "Continue is enabled (accepts the suggested id)"
    );
}

#[test]
fn profile_step_shows_make_default_toggle_only_when_supported() {
    // Off by default: the row flips the toggle ON when activated.
    let state = OnboardingWizardState::default();
    let spec = ready_spec(onboarding_local_profile_menu(&state, true, true));
    let row = spec
        .items
        .iter()
        .find(|item| item.id == "onboard.local.make_default")
        .expect("make-default toggle present when supported");
    assert!(
        matches!(
            &row.action,
            MenuAction::Local(LocalAction::Onboarding(OnboardingAction::SetMakeDefault(
                true
            )))
        ),
        "an off toggle flips ON when activated"
    );

    // Already on: the row flips it OFF.
    let on = OnboardingWizardState {
        make_default: true,
        ..OnboardingWizardState::default()
    };
    let spec_on = ready_spec(onboarding_local_profile_menu(&on, true, true));
    let row_on = spec_on
        .items
        .iter()
        .find(|item| item.id == "onboard.local.make_default")
        .unwrap();
    assert!(matches!(
        &row_on.action,
        MenuAction::Local(LocalAction::Onboarding(OnboardingAction::SetMakeDefault(
            false
        )))
    ));

    // Unsupported server → the row is hidden entirely.
    let unsupported = ready_spec(onboarding_local_profile_menu(&state, true, false));
    assert!(!has_row(&unsupported, "onboard.local.make_default"));
}

#[test]
fn provider_step_ends_at_done_screen_on_launch_flow_server() {
    let onboarding = OnboardingWizardState {
        profile_id: Some("glm".into()),
        local_profile_created: true,
        ..OnboardingWizardState::default()
    };

    // Launch-flow server (feature + method): the terminal row is the done
    // screen, and the redundant workspace step is skipped.
    let launch_caps = CapabilitySet::from_methods_and_features(
        [
            crate::model::APPUI_METHOD_PROFILE_LLM_UPSERT,
            crate::model::APPUI_METHOD_LAUNCH_RESOLVE,
        ],
        [crate::model::APPUI_FEATURE_SESSION_WORKSPACE_CWD_V1],
    );
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&launch_caps),
        app: MenuAppSnapshot {
            current_profile: Some("glm"),
            onboarding: Some(&onboarding),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };
    let spec = ready_spec(onboarding_provider_setup_menu(
        &ctx,
        &onboarding,
        Some("glm"),
    ));
    assert!(
        has_row(&spec, "onboard.done.open"),
        "launch-flow onboarding ends at the done screen"
    );
    assert!(
        !has_row(&spec, "onboard.workspace.open"),
        "the redundant workspace step is skipped"
    );

    // Older server (no launch flow): keep the workspace/Activate step so the
    // user is never stranded without a way to start a session.
    let legacy_caps = CapabilitySet::from_methods([crate::model::APPUI_METHOD_PROFILE_LLM_UPSERT]);
    let legacy_ctx = MenuContext {
        availability: AvailabilityContext::protocol(&legacy_caps),
        app: MenuAppSnapshot {
            current_profile: Some("glm"),
            onboarding: Some(&onboarding),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };
    let legacy = ready_spec(onboarding_provider_setup_menu(
        &legacy_ctx,
        &onboarding,
        Some("glm"),
    ));
    assert!(has_row(&legacy, "onboard.workspace.open"));
    assert!(!has_row(&legacy, "onboard.done.open"));
}

#[test]
fn onboard_done_menu_shows_launch_instructions_and_exit() {
    let onboarding = OnboardingWizardState {
        profile_id: Some("glm".into()),
        ..OnboardingWizardState::default()
    };
    let ctx = MenuContext {
        availability: AvailabilityContext::local(),
        app: MenuAppSnapshot {
            onboarding: Some(&onboarding),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };
    let spec = ready_spec(onboarding_done_menu(&ctx));
    assert!(
        has_row(&spec, "onboard.done.status"),
        "shows the ready line"
    );
    assert!(has_row(&spec, "onboard.done.exit"), "offers a way out");
    assert!(
        spec.subtitle.as_deref().unwrap_or_default().contains("glm"),
        "names the created brain in the subtitle"
    );
}

#[test]
fn profile_step_falls_back_to_full_fields_without_feature() {
    let state = OnboardingWizardState::default();
    let spec = ready_spec(onboarding_local_profile_menu(&state, false, false));

    assert!(
        has_row(&spec, "onboard.local.name")
            && has_row(&spec, "onboard.local.username")
            && has_row(&spec, "onboard.local.email"),
        "legacy flow keeps name/username/email for older servers"
    );
    assert!(
        !has_row(&spec, "onboard.local.requested_id"),
        "legacy flow has no requested_id prompt"
    );
    // The family choice is nameable-flow only.
    assert!(!has_row(&spec, "onboard.local.family"));
}

#[test]
fn onboarding_menu_routes_to_single_prompt_when_feature_negotiated() {
    let capabilities = CapabilitySet::from_methods_and_features(
        [APPUI_METHOD_PROFILE_LOCAL_CREATE],
        [crate::model::APPUI_FEATURE_PROFILE_LOCAL_CREATE_REQUESTED_ID_V1],
    );
    let onboarding = OnboardingWizardState::default();
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            onboarding: Some(&onboarding),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };
    let spec = ready_spec(onboarding_menu(&ctx));
    assert!(has_row(&spec, "onboard.local.requested_id"));
    assert!(!has_row(&spec, "onboard.local.email"));
}

#[test]
fn profile_picker_lists_profiles_marks_default_and_offers_create() {
    let onboarding = OnboardingWizardState {
        available_profiles: vec!["glm".into(), "deepseek".into()],
        default_profile: Some("glm".into()),
        ..OnboardingWizardState::default()
    };
    let ctx = MenuContext {
        availability: AvailabilityContext::local(),
        app: MenuAppSnapshot {
            onboarding: Some(&onboarding),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };
    let spec = ready_spec(profile_picker_menu(&ctx));

    // Each profile row now drills into its action menu (info + set-default /
    // delete), rather than attaching directly.
    let glm = spec
        .items
        .iter()
        .find(|item| item.id == "profile.pick.0")
        .expect("glm row present");
    assert!(
        glm.label.contains("glm") && glm.label.contains("default"),
        "the default profile is marked: {:?}",
        glm.label
    );
    assert!(matches!(
        &glm.action,
        MenuAction::Local(LocalAction::SelectProfileForActions(id)) if id == "glm"
    ));
    // The non-default profile is listed without the marker.
    let deepseek = spec
        .items
        .iter()
        .find(|item| item.id == "profile.pick.1")
        .expect("deepseek row present");
    assert_eq!(deepseek.label, "deepseek");
    assert!(has_row(&spec, "profile.pick.new"), "offers a create row");
}

#[test]
fn launch_prompt_cross_profile_offers_start_here_and_switch_rows() {
    let onboarding = OnboardingWizardState {
        launch_prompt: Some(crate::model::LaunchPromptState {
            decision: crate::model::LaunchDecisionKind::CrossProfile,
            resolved_profile: "glm".into(),
            existing_profiles: vec!["deepseek".into()],
            cwd: "/tmp/proj".into(),
        }),
        ..OnboardingWizardState::default()
    };
    let ctx = MenuContext {
        availability: AvailabilityContext::local(),
        app: MenuAppSnapshot {
            onboarding: Some(&onboarding),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };
    let spec = ready_spec(launch_prompt_menu(&ctx));

    // "Start <launching> here" opens the launching brain in this folder.
    let start = spec
        .items
        .iter()
        .find(|item| item.id == "launch.start")
        .expect("start-here row present");
    let AppUiCommand::OpenSession(params) = appui_command(&start.action) else {
        panic!("start row must open a session");
    };
    assert_eq!(params.profile_id.as_deref(), Some("glm"));
    assert_eq!(params.cwd.as_deref(), Some("/tmp/proj"));

    // The switch-row loop reserves digit '1' for start-here by starting
    // its own numbering at `index + 1`. That reservation was a comment
    // only: `launch.start` was built inline inside `vec![…]` with no
    // shortcut, so pressing '1' did nothing while '2' worked.
    assert_eq!(
        start.shortcut,
        Some(KeyBinding::new(KeyCode::Char('1'), KeyModifiers::empty())),
        "start-here row must claim the digit '1' its neighbours reserve"
    );

    // One switch row per profile already used in this folder.
    let switch = spec
        .items
        .iter()
        .find(|item| item.id == "launch.switch.0")
        .expect("switch row present");
    let AppUiCommand::OpenSession(switch_params) = appui_command(&switch.action) else {
        panic!("switch row must open a session");
    };
    assert_eq!(switch_params.profile_id.as_deref(), Some("deepseek"));
    assert_eq!(
        switch.shortcut,
        Some(KeyBinding::new(KeyCode::Char('2'), KeyModifiers::empty())),
        "switch rows follow start-here, so the first is '2' not '1'"
    );
    assert!(has_row(&spec, "launch.cancel"), "offers a cancel escape");
}

#[test]
fn launch_prompt_activate_confirms_single_profile() {
    let onboarding = OnboardingWizardState {
        launch_prompt: Some(crate::model::LaunchPromptState {
            decision: crate::model::LaunchDecisionKind::Activate,
            resolved_profile: "glm".into(),
            existing_profiles: Vec::new(),
            cwd: "/tmp/proj".into(),
        }),
        ..OnboardingWizardState::default()
    };
    let ctx = MenuContext {
        availability: AvailabilityContext::local(),
        app: MenuAppSnapshot {
            onboarding: Some(&onboarding),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };
    let spec = ready_spec(launch_prompt_menu(&ctx));

    let activate = spec
        .items
        .iter()
        .find(|item| item.id == "launch.activate")
        .expect("activate row present");
    let AppUiCommand::OpenSession(params) = appui_command(&activate.action) else {
        panic!("activate row must open a session");
    };
    assert_eq!(params.profile_id.as_deref(), Some("glm"));
    // Activate is a single-profile confirm — no switch rows.
    assert!(!has_row(&spec, "launch.switch.0"));
    // Both the label AND description must interpolate the profile, not leave
    // a literal "%{profile}" placeholder (regression: the desc dropped the arg).
    assert!(
        activate.label.contains("glm") && !activate.label.contains("%{profile}"),
        "activate label: {:?}",
        activate.label
    );
    assert!(
        activate
            .description
            .as_deref()
            .is_some_and(|d| d.contains("glm") && !d.contains("%{profile}")),
        "activate desc must name the profile: {:?}",
        activate.description
    );
}

fn runtime_status(session_id: &SessionKey) -> SessionRuntimeStatus {
    SessionRuntimeStatus {
        session_id: session_id.clone(),
        runtime_mode: Some("solo".into()),
        profile_id: Some("coding".into()),
        cwd: Some("/workspace/octos".into()),
        workspace_root: Some("/workspace/octos".into()),
        active_turn_id: Some(TurnId::new()),
        runtime_policy_stamp: Some(RuntimePolicyStamp {
            runtime_mode: Some("solo".into()),
            profile_id: Some("coding".into()),
            model: Some("deepseek-v4-pro".into()),
            provider: Some("deepseek".into()),
            approval_policy: Some("never".into()),
            sandbox_mode: Some("workspace-write".into()),
            sandbox: Some("workspace-write".into()),
            permission_profile: Some("workspace-write-no-network".into()),
            filesystem_scope: Some("workspace".into()),
            network: Some("blocked".into()),
            tool_policy_id: Some("coding-v3".into()),
            mcp_servers: vec![
                RuntimePolicyMcpServer::name("github"),
                RuntimePolicyMcpServer::name("filesystem"),
            ],
            memory_scope: Some("profile-session".into()),
            qoe_policy: Some("balanced".into()),
            queue_mode: Some("collect".into()),
            tool_contract_id: Some("codex-compatible-coding-v1".into()),
            tool_contract_version: Some("1".into()),
            model_toolset: Some("coding".into()),
            dynamic_tool_discovery: Some("enabled".into()),
        }),
        model: Some(ModelStatus {
            model: "deepseek-v4-pro".into(),
            provider: "deepseek".into(),
            title: None,
            family: None,
            route: None,
            selected: true,
            available: Some(true),
            queue_mode: Some("collect".into()),
            qoe_policy: Some("balanced".into()),
        }),
        permission_profile: Some("workspace-write-no-network".into()),
        approval_policy: Some("never".into()),
        sandbox_mode: Some("workspace-write".into()),
        sandbox: Some("workspace-write".into()),
        filesystem_scope: Some("workspace".into()),
        network: Some("blocked".into()),
        tool_policy_id: Some("coding-v3".into()),
        mcp_servers: vec!["github".into(), "filesystem".into()],
        memory_scope: Some("profile-session".into()),
        health: Some(RuntimeHealthStatus {
            status: "healthy".into(),
            message: Some("ws ok".into()),
        }),
        mcp_summary: Some(McpStatusSummary {
            connected: 2,
            connecting: 0,
            failed: 0,
            disabled: 1,
        }),
        tool_summary: None,
        usage: Some(SessionUsageStatus {
            input_tokens: Some(1200),
            output_tokens: Some(340),
            cached_input_tokens: None,
            cached_output_tokens: None,
            estimated_cost_micros_usd: Some(2500),
        }),
        cursor: Some(SessionCursorStatus {
            cursor: Some(UiCursor {
                stream: "session".into(),
                seq: 42,
            }),
            replay_supported: true,
            healthy: true,
            detail: Some("caught up".into()),
        }),
    }
}

fn rendered_menu_text(spec: &MenuSpec) -> String {
    let mut text = format!("{} {}", spec.title, spec.subtitle.as_deref().unwrap_or(""));
    for item in &spec.items {
        text.push(' ');
        text.push_str(&item.label);
        if let Some(description) = &item.description {
            text.push(' ');
            text.push_str(description);
        }
        if let Some(reason) = &item.disabled_reason {
            text.push(' ');
            text.push_str(reason);
        }
    }
    if let Some(preview) = &spec.preview {
        match preview {
            MenuPreview::Text { title, body } => {
                text.push_str(title.as_deref().unwrap_or(""));
                text.push_str(body);
            }
            MenuPreview::KeyValues { title, rows } => {
                text.push_str(title.as_deref().unwrap_or(""));
                for row in rows {
                    text.push_str(&row.label);
                    text.push_str(&row.value);
                }
            }
        }
    }
    text
}

#[test]
fn core_provider_registry_builds_local_menus() {
    let registry = core_menu_registry();
    let ctx = MenuContext {
        availability: AvailabilityContext::local(),
        app: MenuAppSnapshot::default(),
        terminal: TerminalSize::default(),
        theme_name: Some("terminal"),
        selected_path: &[],
    };

    for id in [
        MENU_HELP,
        MENU_THEME,
        MENU_STATUS_LINE,
        MENU_TITLE,
        MENU_KEYMAP,
    ] {
        let result = registry.build(&MenuId::from(id), &ctx);
        let MenuBuildResult::Ready(spec) = result else {
            panic!("expected ready menu {id}");
        };
        assert_eq!(spec.id, MenuId::from(id));
        assert!(!spec.title.is_empty());
    }
}

#[test]
fn slash_command_menu_has_no_routing_preview_pane() {
    // Regression: the slash-command menu must NOT carry the static "Routing"
    // preview — it was non-actionable internal info, and the two-pane split
    // collided its text with the command column. Full-width list instead.
    let ctx = MenuContext {
        availability: AvailabilityContext::local(),
        app: MenuAppSnapshot::default(),
        terminal: TerminalSize::default(),
        theme_name: Some("terminal"),
        selected_path: &[],
    };
    let spec = help_menu(&ctx);
    assert!(
        spec.preview.is_none(),
        "slash-command menu should render full-width (no Routing preview pane)"
    );
}

#[test]
fn onboarding_menu_uses_dashboard_catalog_for_provider_choices() {
    let registry = core_menu_registry();
    let capabilities = CapabilitySet::from_methods([
        APPUI_METHOD_AUTH_STATUS,
        APPUI_METHOD_PROFILE_LLM_CATALOG,
        APPUI_METHOD_PROFILE_LLM_UPSERT,
    ]);
    // Stage a model family so the provider step renders its expanded config
    // rows (family/model/route/key). Without a staged model the step is
    // collapsed to a single "Add a model" entry, which hides those rows.
    let onboarding = OnboardingWizardState {
        provider: LlmSelectionConfig {
            family_id: "moonshot".into(),
            ..LlmSelectionConfig::default()
        },
        ..OnboardingWizardState::default()
    };
    let mut families = serde_json::Map::new();
    families.insert(
        "moonshot".into(),
        serde_json::json!({
            "env": "MOONSHOT_API_KEY",
            "models": [{
                "id": "kimi-k2.5",
                "endpoints": [
                    { "id": "moonshot", "label": "Official API" },
                    {
                        "id": "autodl",
                        "label": "AutoDL",
                        "base_url": "https://www.autodl.art/api/v1",
                        "api_key_env": "AUTODL_API_KEY"
                    }
                ]
            }]
        }),
    );
    let catalog = crate::model::ProfileLlmCatalogResult { families };
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            current_profile: Some("coding"),
            onboarding: Some(&onboarding),
            profile_llm_catalog: Some(&catalog),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };

    let MenuBuildResult::Ready(spec) = registry.build(&MenuId::from(MENU_ONBOARD), &ctx) else {
        panic!("expected onboarding menu");
    };
    // Assert via the i18n key (NOT a hardcoded English literal) so the test
    // tracks the source string and stays correct across locales.
    assert_eq!(spec.title, t!("onboarding.wizard.setup_title"));
    // UX2 A.3: the provider/setup phase now carries the per-step TEACHING
    // panel (explanatory prose + progress) as its right-side preview pane.
    assert!(
        matches!(
            spec.preview,
            Some(crate::menu::types::MenuPreview::Text { .. })
        ),
        "provider setup menu should show the per-step explanation panel"
    );
    assert!(
        spec.items
            .iter()
            .any(|item| item.id == "onboard.provider.key")
    );
    // UX2 B.2: workspace staging lives on its OWN step screen now, reached
    // via the "continue to workspace" row — it is NOT in the provider menu.
    assert!(
        spec.items
            .iter()
            .any(|item| item.id == "onboard.workspace.open"),
        "provider menu routes to the workspace step"
    );
    assert!(
        !spec
            .items
            .iter()
            .any(|item| item.id == "onboard.workspace.validate"),
        "workspace validation row moved off the provider menu"
    );

    let MenuBuildResult::Ready(family_spec) = registry.build(
        &MenuId::from(crate::menu::registry::MENU_ONBOARD_FAMILY),
        &ctx,
    ) else {
        panic!("expected family menu");
    };
    assert!(
        family_spec
            .items
            .iter()
            .any(|item| item.label == "moonshot")
    );

    let onboarding = OnboardingWizardState {
        provider: LlmSelectionConfig {
            family_id: "moonshot".into(),
            ..LlmSelectionConfig::default()
        },
        ..OnboardingWizardState::default()
    };
    let model_ctx = MenuContext {
        app: MenuAppSnapshot {
            current_profile: Some("coding"),
            onboarding: Some(&onboarding),
            profile_llm_catalog: Some(&catalog),
            ..MenuAppSnapshot::default()
        },
        ..ctx
    };
    let MenuBuildResult::Ready(model_spec) = registry.build(
        &MenuId::from(crate::menu::registry::MENU_ONBOARD_MODEL),
        &model_ctx,
    ) else {
        panic!("expected model menu");
    };
    assert!(
        model_spec
            .items
            .iter()
            .any(|item| item.label == "kimi-k2.5")
    );

    let onboarding = OnboardingWizardState {
        provider: LlmSelectionConfig {
            family_id: "moonshot".into(),
            model_id: "kimi-k2.5".into(),
            ..LlmSelectionConfig::default()
        },
        ..OnboardingWizardState::default()
    };
    let route_ctx = MenuContext {
        app: MenuAppSnapshot {
            current_profile: Some("coding"),
            onboarding: Some(&onboarding),
            profile_llm_catalog: Some(&catalog),
            ..MenuAppSnapshot::default()
        },
        ..model_ctx
    };
    let MenuBuildResult::Ready(route_spec) = registry.build(
        &MenuId::from(crate::menu::registry::MENU_ONBOARD_ROUTE),
        &route_ctx,
    ) else {
        panic!("expected route menu");
    };
    let autodl = route_spec
        .items
        .iter()
        .find(|item| item.label.contains("AutoDL"))
        .expect("AutoDL endpoint from catalog is rendered");
    let MenuAction::Local(LocalAction::Onboarding(OnboardingAction::SetProviderSelection(
        selection,
    ))) = &autodl.action
    else {
        panic!("expected catalog selection action");
    };
    assert_eq!(selection.family_id, "moonshot");
    assert_eq!(selection.model_id, "kimi-k2.5");
    assert_eq!(selection.route.route_id, "autodl");
    assert_eq!(
        selection.route.base_url.as_deref(),
        Some("https://www.autodl.art/api/v1")
    );
    assert_eq!(
        selection.route.api_key_env.as_deref(),
        Some("AUTODL_API_KEY")
    );
}

/// Profile↔model decoupling: after naming a profile, the provider step is
/// collapsed to a single "Add a model" entry — the family/model/route/key
/// config rows are hidden until a model is actually being set up. Once a
/// family is staged the step expands to those rows. Either way the terminal
/// (finish/workspace) row stays, so onboarding can always progress.
#[test]
fn provider_step_collapses_model_config_behind_add_a_model() {
    let registry = core_menu_registry();
    let capabilities = CapabilitySet::from_methods([
        APPUI_METHOD_AUTH_STATUS,
        APPUI_METHOD_PROFILE_LLM_CATALOG,
        APPUI_METHOD_PROFILE_LLM_UPSERT,
    ]);
    let build = |onboarding: &OnboardingWizardState| {
        let ctx = MenuContext {
            availability: AvailabilityContext::protocol(&capabilities),
            app: MenuAppSnapshot {
                current_profile: Some("coding"),
                onboarding: Some(onboarding),
                ..MenuAppSnapshot::default()
            },
            terminal: TerminalSize::default(),
            theme_name: None,
            selected_path: &[],
        };
        let MenuBuildResult::Ready(spec) = registry.build(&MenuId::from(MENU_ONBOARD), &ctx) else {
            panic!("expected provider setup menu");
        };
        spec
    };

    // Nothing configured yet → collapsed.
    let collapsed = build(&OnboardingWizardState::default());
    assert!(
        has_row(&collapsed, "onboard.provider.add_model"),
        "collapsed step offers a single Add-a-model entry"
    );
    assert!(
        !has_row(&collapsed, "onboard.provider.family")
            && !has_row(&collapsed, "onboard.provider.key"),
        "the inline model config rows are hidden until setup begins"
    );
    assert!(
        has_row(&collapsed, "onboard.workspace.open") || has_row(&collapsed, "onboard.done.open"),
        "the terminal (finish/workspace) row still lets onboarding progress"
    );

    // A staged, UNSAVED selection means the user is actively setting up a
    // model → expanded config rows.
    let configuring = OnboardingWizardState {
        provider: LlmSelectionConfig {
            family_id: "glm-4.6".into(),
            model_id: "glm-5.2".into(),
            route: LlmRouteConfig {
                route_id: "zai".into(),
                ..LlmRouteConfig::default()
            },
            ..LlmSelectionConfig::default()
        },
        ..OnboardingWizardState::default()
    };
    let expanded = build(&configuring);
    assert!(
        has_row(&expanded, "onboard.provider.family") && has_row(&expanded, "onboard.provider.key"),
        "an unsaved staged selection expands to the detailed model rows"
    );
    assert!(
        !has_row(&expanded, "onboard.provider.add_model"),
        "the collapsed entry is replaced while actively configuring"
    );
    // Onboarding never surfaces "Add as fallback" — first-run is about one
    // model; fallbacks live behind `/add-model` (MENU_PROVIDER).
    assert!(
        !has_row(&expanded, "onboard.provider.fallback"),
        "onboarding does not offer the fallback save"
    );

    // Once the staged selection has been SAVED as the primary (session
    // label matches), the step collapses back to "Add another model" — it
    // must NOT dump the raw form (the user's "still no add_model option"
    // report). The saved model shows via the right-pane summary.
    let mut saved = configuring.clone();
    saved.provider_saved = true;
    saved.saved_primary_provider_label = Some(saved.provider_label());
    let after_save = build(&saved);
    assert!(
        has_row(&after_save, "onboard.provider.add_model"),
        "a saved primary collapses back to the Add-another-model entry"
    );
    assert!(
        !has_row(&after_save, "onboard.provider.family")
            && !has_row(&after_save, "onboard.provider.key"),
        "the raw config rows are hidden once the primary is saved"
    );

    // Staging a DIFFERENT model than the saved primary re-expands (to
    // replace it) — but still without a fallback row (that's `/add-model`).
    let mut adding_second = saved.clone();
    adding_second.provider.model_id = "glm-4.7".into();
    let second = build(&adding_second);
    assert!(
        has_row(&second, "onboard.provider.family")
            && !has_row(&second, "onboard.provider.fallback"),
        "staging a different model re-expands, still with no fallback row"
    );
}

/// UX2 B.2: the workspace step is its OWN menu (`MENU_ONBOARD_WORKSPACE`),
/// not part of the provider-setup screen. It owns the workspace candidate,
/// validation status, the re-validate action, the staged permission row,
/// and the final ACTIVATE action — and carries the per-step teaching panel.
#[test]
fn onboarding_workspace_menu_owns_workspace_validation_and_activate() {
    let registry = core_menu_registry();
    let capabilities =
        CapabilitySet::from_methods([APPUI_METHOD_AUTH_STATUS, APPUI_METHOD_PROFILE_LLM_UPSERT]);
    // Profile resolved, provider saved, workspace validated → Activate is
    // unblocked on the workspace screen.
    let onboarding = OnboardingWizardState {
        profile_id: Some("ada".into()),
        provider: LlmSelectionConfig {
            family_id: "moonshot".into(),
            model_id: "kimi-k2.5".into(),
            route: LlmRouteConfig {
                route_id: "moonshot".into(),
                ..LlmRouteConfig::default()
            },
            ..LlmSelectionConfig::default()
        },
        api_key: Some(crate::model::SecretString::new("sk-test")),
        provider_tested: true,
        provider_saved: true,
        workspace_validation: crate::model::OnboardingWorkspaceValidation::Valid {
            canonical: "/tmp/ws".into(),
            writable: true,
            has_workspace_toml: false,
        },
        ..OnboardingWizardState::default()
    };
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            current_profile: Some("ada"),
            onboarding: Some(&onboarding),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };

    let MenuBuildResult::Ready(spec) = registry.build(
        &MenuId::from(crate::menu::registry::MENU_ONBOARD_WORKSPACE),
        &ctx,
    ) else {
        panic!("expected workspace step menu");
    };
    assert_eq!(spec.title, t!("onboarding.wizard.workspace_title"));
    // UX2 feedback: the left list holds ONLY actionable rows — Validate +
    // Activate. The read-only staged rows moved to the info pane.
    for id in ["onboard.workspace.validate", "onboard.finish"] {
        assert!(
            spec.items.iter().any(|item| item.id == id),
            "workspace menu must contain actionable `{id}`"
        );
    }
    // The non-actionable (`Noop`) staged rows are NO LONGER in the left list
    // — they're read-only info, surfaced in the right pane instead.
    for id in [
        "onboard.workspace.current",
        "onboard.workspace.status",
        "onboard.permissions.staged",
    ] {
        assert!(
            !spec.items.iter().any(|item| item.id == id),
            "read-only `{id}` must move to the info pane, not the left list"
        );
    }
    // Provider config rows do NOT bleed into the workspace screen.
    assert!(
        !spec
            .items
            .iter()
            .any(|item| item.id == "onboard.provider.key"),
        "provider rows stay on the provider screen"
    );
    // Activate is unblocked given saved provider + valid workspace.
    let activate = spec
        .items
        .iter()
        .find(|item| item.id == "onboard.finish")
        .expect("activate row");
    assert!(
        activate.is_enabled(),
        "activate is unblocked with provider saved + workspace valid"
    );
    // The staged workspace path, validation status, and permission profile
    // now ride in the right-side info pane (read-only text), not the list.
    let Some(crate::menu::types::MenuPreview::Text { body, .. }) = &spec.preview else {
        panic!("workspace step must keep a Text teaching pane");
    };
    assert!(
        body.contains("/tmp/ws"),
        "info pane should show the staged workspace path: {body:?}"
    );
    assert!(
        body.contains(&onboarding_workspace_status_label(&onboarding)),
        "info pane should show the validation status: {body:?}"
    );
    assert!(
        body.contains(&onboarding_permission_profile_label(&onboarding)),
        "info pane should show the staged permission profile: {body:?}"
    );
    assert!(
        body.contains("/onboard workspace"),
        "info pane should show how to change the workspace: {body:?}"
    );
}

/// Keyless selections keep the Test/Save rows enabled with no key and
/// render the key row as "not needed"; without a fetched catalog the
/// same rows stay disabled (fail closed) — octoscode#562 review round.
#[test]
fn onboarding_provider_menu_keyless_rows_enabled_without_key() {
    let registry = core_menu_registry();
    let capabilities = CapabilitySet::from_methods([
        APPUI_METHOD_PROFILE_LLM_TEST,
        APPUI_METHOD_PROFILE_LLM_UPSERT,
    ]);
    let catalog: crate::model::ProfileLlmCatalogResult =
        serde_json::from_value(serde_json::json!({
            "families": { "local": { "env": "", "models": [{ "id": "local-default" }] } }
        }))
        .expect("catalog fixture deserializes");
    let onboarding = OnboardingWizardState {
        provider: LlmSelectionConfig {
            family_id: "local".into(),
            model_id: "local-default".into(),
            route: LlmRouteConfig {
                route_id: "official".into(),
                api_type: Some("openai".into()),
                ..LlmRouteConfig::default()
            },
            ..LlmSelectionConfig::default()
        },
        ..OnboardingWizardState::default()
    };

    let build = |catalog: Option<&crate::model::ProfileLlmCatalogResult>| {
        let ctx = MenuContext {
            availability: AvailabilityContext::protocol(&capabilities),
            app: MenuAppSnapshot {
                current_profile: Some("coding"),
                onboarding: Some(&onboarding),
                profile_llm_catalog: catalog,
                ..MenuAppSnapshot::default()
            },
            terminal: TerminalSize::default(),
            theme_name: None,
            selected_path: &[],
        };
        let MenuBuildResult::Ready(spec) = registry.build(&MenuId::from(MENU_ONBOARD), &ctx) else {
            panic!("expected onboarding provider menu");
        };
        spec
    };

    let spec = build(Some(&catalog));
    for id in ["onboard.provider.test", "onboard.provider.save"] {
        let item = spec
            .items
            .iter()
            .find(|item| item.id == id)
            .unwrap_or_else(|| panic!("{id} row present"));
        assert_eq!(item.disabled_reason, None, "{id} must be enabled keylessly");
    }
    let key_row = spec
        .items
        .iter()
        .find(|item| item.id == "onboard.provider.key")
        .expect("key row present");
    assert!(
        key_row
            .label
            .contains(t!("onboarding.api_key_not_needed").as_ref()),
        "key row reads as not-needed: {:?}",
        key_row.label
    );

    // No catalog: fail closed — the rows stay disabled.
    let spec = build(None);
    let test_row = spec
        .items
        .iter()
        .find(|item| item.id == "onboard.provider.test")
        .expect("test row present");
    assert_eq!(
        test_row.disabled_reason,
        Some(t!("onboarding.disabled.api_key_empty").into_owned())
    );
}

#[test]
fn onboarding_provider_menu_shows_api_test_progress() {
    let registry = core_menu_registry();
    let capabilities = CapabilitySet::from_methods([
        APPUI_METHOD_PROFILE_LLM_TEST,
        APPUI_METHOD_PROFILE_LLM_UPSERT,
    ]);
    let onboarding = OnboardingWizardState {
        provider: LlmSelectionConfig {
            family_id: "deepseek".into(),
            model_id: "deepseek-reasoner".into(),
            route: LlmRouteConfig {
                route_id: "deepseek".into(),
                label: Some("Official API".into()),
                api_type: Some("openai".into()),
                ..LlmRouteConfig::default()
            },
            ..LlmSelectionConfig::default()
        },
        api_key: Some(crate::model::SecretString::new("sk-test-secret")),
        provider_pending: Some(OnboardingProviderPending::Test),
        ..OnboardingWizardState::default()
    };
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            current_profile: Some("coding"),
            onboarding: Some(&onboarding),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };

    let MenuBuildResult::Ready(spec) = registry.build(&MenuId::from(MENU_ONBOARD), &ctx) else {
        panic!("expected onboarding provider menu");
    };
    let test_item = spec
        .items
        .iter()
        .find(|item| item.id == "onboard.provider.test")
        .expect("test provider row");
    assert_eq!(
        test_item.label,
        t!("onboarding.provider.test_testing").into_owned()
    );
    assert!(test_item.state.loading);
    assert_eq!(test_item.disabled_reason, None);
    let save_item = spec
        .items
        .iter()
        .find(|item| item.id == "onboard.provider.save")
        .expect("save provider row");
    assert_eq!(
        save_item.label,
        t!("onboarding.provider.save_unavailable_testing").into_owned()
    );
    assert_eq!(save_item.disabled_reason, None);
    let family_item = spec
        .items
        .iter()
        .find(|item| item.id == "onboard.provider.family")
        .expect("family row");
    assert_eq!(family_item.disabled_reason, None);
    assert_eq!(family_item.state.required_valid, Some(true));
    let key_item = spec
        .items
        .iter()
        .find(|item| item.id == "onboard.provider.key")
        .expect("api key row");
    assert_eq!(key_item.disabled_reason, None);
    assert_eq!(key_item.state.required_valid, Some(true));

    // UX2 feedback: the read-only `Noop` status rows are NOT in the left
    // list — they moved to the right info pane.
    for id in [
        "onboard.provider.profile",
        "onboard.provider.current",
        "onboard.provider.saved",
    ] {
        assert!(
            !spec.items.iter().any(|item| item.id == id),
            "read-only `{id}` must move to the info pane, not the left list"
        );
    }
    // ...and that status now rides in the right-side teaching pane.
    let Some(crate::menu::types::MenuPreview::Text { body, .. }) = &spec.preview else {
        panic!("provider step must keep a Text teaching pane");
    };
    assert!(
        body.contains(t!("onboarding.preview.provider.selected").as_ref())
            && body.contains(t!("onboarding.preview.provider.profile").as_ref()),
        "info pane should surface the read-only provider/profile status: {body:?}"
    );
}

#[test]
fn model_config_menu_shows_api_test_progress() {
    let registry = core_menu_registry();
    let capabilities = CapabilitySet::from_methods([
        APPUI_METHOD_PROFILE_LLM_TEST,
        APPUI_METHOD_PROFILE_LLM_UPSERT,
    ]);
    let onboarding = OnboardingWizardState {
        provider: LlmSelectionConfig {
            family_id: "deepseek".into(),
            model_id: "deepseek-reasoner".into(),
            route: LlmRouteConfig {
                route_id: "deepseek".into(),
                label: Some("Official API".into()),
                api_type: Some("openai".into()),
                ..LlmRouteConfig::default()
            },
            ..LlmSelectionConfig::default()
        },
        api_key: Some(crate::model::SecretString::new("sk-test-secret")),
        provider_pending: Some(OnboardingProviderPending::Test),
        ..OnboardingWizardState::default()
    };
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            current_profile: Some("coding"),
            onboarding: Some(&onboarding),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };

    let MenuBuildResult::Ready(spec) = registry.build(&MenuId::from(MENU_MODEL_CONFIG), &ctx)
    else {
        panic!("expected model-config menu");
    };
    let test_item = spec
        .items
        .iter()
        .find(|item| item.id == "onboard.provider.test")
        .expect("staged test row");
    assert_eq!(
        test_item.label,
        t!("onboarding.provider.test_testing").into_owned()
    );
    assert!(test_item.state.loading);
    assert_eq!(test_item.disabled_reason, None);
    // No saved primary anywhere -> the fallback save is not a meaningful
    // choice yet, so the row is absent (F3b rule carried to this surface).
    assert!(
        !spec
            .items
            .iter()
            .any(|item| item.id == "onboard.provider.fallback"),
        "fallback row must be hidden until a primary exists"
    );
}

#[test]
fn model_config_menu_offers_fallback_save_once_primary_exists() {
    let registry = core_menu_registry();
    let capabilities = CapabilitySet::from_methods([
        APPUI_METHOD_PROFILE_LLM_TEST,
        APPUI_METHOD_PROFILE_LLM_UPSERT,
    ]);
    // Staged selection differs from the saved primary -> expanded form.
    let onboarding = OnboardingWizardState {
        provider: LlmSelectionConfig {
            family_id: "deepseek".into(),
            model_id: "deepseek-reasoner".into(),
            route: LlmRouteConfig {
                route_id: "deepseek".into(),
                api_type: Some("openai".into()),
                ..LlmRouteConfig::default()
            },
            ..LlmSelectionConfig::default()
        },
        api_key: Some(crate::model::SecretString::new("sk-test-secret")),
        ..OnboardingWizardState::default()
    };
    let llm_state = crate::model::ProfileLlmListResult {
        profile_id: Some("coding".into()),
        primary: Some(LlmConfiguredProvider {
            family_id: Some("moonshot".into()),
            model_id: Some("kimi-k2.5".into()),
            route_id: Some("autodl".into()),
            has_api_key: true,
            selected: true,
            ..configured_provider_for_test()
        }),
        fallbacks: Vec::new(),
        llm: None,
        runtime_policy_stamp: None,
    };
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            current_profile: Some("coding"),
            onboarding: Some(&onboarding),
            profile_llm_state: Some(&llm_state),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };

    let MenuBuildResult::Ready(spec) = registry.build(&MenuId::from(MENU_MODEL_CONFIG), &ctx)
    else {
        panic!("expected model-config menu");
    };
    let fallback_item = spec
        .items
        .iter()
        .find(|item| item.id == "onboard.provider.fallback")
        .expect("fallback row once a primary exists");
    assert_eq!(
        fallback_item.label,
        onboarding_provider_fallback_label(&onboarding)
    );
    assert_eq!(fallback_item.disabled_reason, None);
}

/// The mid-session surface mirrors the wizard's collapse rule: with a
/// saved primary and nothing (new) staged it collapses to a single
/// "Add another model" entry — never the raw expanded form.
#[test]
fn model_config_matches_wizard_collapse_when_primary_saved() {
    let registry = core_menu_registry();
    let capabilities = CapabilitySet::from_methods([
        APPUI_METHOD_PROFILE_LLM_CATALOG,
        APPUI_METHOD_PROFILE_LLM_UPSERT,
    ]);
    let llm_state = crate::model::ProfileLlmListResult {
        profile_id: Some("coding".into()),
        primary: Some(LlmConfiguredProvider {
            family_id: Some("moonshot".into()),
            model_id: Some("kimi-k2.5".into()),
            route_id: Some("autodl".into()),
            has_api_key: true,
            selected: true,
            ..configured_provider_for_test()
        }),
        fallbacks: Vec::new(),
        llm: None,
        runtime_policy_stamp: None,
    };
    let onboarding = OnboardingWizardState::default();
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            current_profile: Some("coding"),
            onboarding: Some(&onboarding),
            profile_llm_state: Some(&llm_state),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };

    let MenuBuildResult::Ready(spec) = registry.build(&MenuId::from(MENU_MODEL_CONFIG), &ctx)
    else {
        panic!("expected model-config menu");
    };
    let add_row = spec
        .items
        .iter()
        .find(|item| item.id == "onboard.provider.add_model")
        .expect("collapsed add-model entry");
    assert_eq!(
        add_row.label,
        t!("onboarding.provider.add_another_model_label").into_owned(),
        "a saved primary relabels the entry to add-another"
    );
    assert!(
        !spec
            .items
            .iter()
            .any(|item| item.id == "onboard.provider.family"),
        "collapsed surface must not dump the raw expanded form"
    );
}

#[test]
fn model_config_menu_shows_configured_provider_list_from_appui() {
    let registry = core_menu_registry();
    let capabilities = CapabilitySet::from_methods([APPUI_METHOD_MODEL_LIST]);
    let llm_state = crate::model::ProfileLlmListResult {
        profile_id: Some("coding".into()),
        primary: Some(LlmConfiguredProvider {
            family_id: Some("moonshot".into()),
            model_id: Some("kimi-k2.5".into()),
            route_id: Some("autodl".into()),
            base_url: Some("https://www.autodl.art/api/v1".into()),
            api_key_env: Some("AUTODL_API_KEY".into()),
            has_api_key: true,
            selected: true,
            ..configured_provider_for_test()
        }),
        fallbacks: vec![LlmConfiguredProvider {
            family_id: Some("minimax".into()),
            model_id: Some("MiniMax-M2.5-highspeed".into()),
            route: Some(LlmRouteConfig {
                route_id: "wisemodel".into(),
                base_url: Some("https://open.ospreyai.cn/v1".into()),
                api_key_env: Some("WISEMODEL_API_KEY".into()),
                ..LlmRouteConfig::default()
            }),
            has_api_key: true,
            ..configured_provider_for_test()
        }],
        llm: None,
        runtime_policy_stamp: None,
    };
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            current_profile: Some("coding"),
            profile_llm_state: Some(&llm_state),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };

    let MenuBuildResult::Ready(spec) = registry.build(&MenuId::from(MENU_MODEL_CONFIG), &ctx)
    else {
        panic!("expected model-config menu");
    };

    // UX2/F1 rule: the saved primary/fallback summary is read-only status,
    // so it lives in the right-pane preview — NEVER as Noop rows in the
    // action list ("Saved fallbacks: none" as a selectable row was the
    // last remnant of the retired dashboard).
    assert!(
        !spec
            .items
            .iter()
            .any(|item| item.id.starts_with("provider.saved")),
        "no Noop saved-status rows in the action list"
    );
    let Some(MenuPreview::KeyValues { rows, .. }) = &spec.preview else {
        panic!("expected the saved-models preview pane");
    };
    let flat: Vec<String> = rows
        .iter()
        .map(|row| format!("{}: {}", row.label, row.value))
        .collect();
    let joined = flat.join("\n");
    assert!(
        joined.contains("moonshot / kimi-k2.5 via autodl"),
        "primary summary in the pane: {joined}"
    );
    assert!(
        joined.contains("minimax / MiniMax-M2.5-highspeed via wisemodel"),
        "fallback summary in the pane: {joined}"
    );
    assert!(joined.contains("env: AUTODL_API_KEY"));
    assert!(joined.contains("env: WISEMODEL_API_KEY"));
}

fn configured_provider_for_test() -> LlmConfiguredProvider {
    LlmConfiguredProvider {
        provider: String::new(),
        model: String::new(),
        family_id: None,
        model_id: None,
        route: None,
        route_id: None,
        base_url: None,
        api_key_env: None,
        has_api_key: false,
        selected: false,
        available: None,
        model_hints: None,
        cost_per_m: None,
        strong: None,
    }
}

#[test]
fn context_menu_subtitle_shows_live_window_usage() {
    let capabilities = CapabilitySet::from_methods([APPUI_METHOD_SESSION_COMPACT]);
    let session_id = SessionKey("local:test".into());

    // With a known estimate + window, the subtitle renders `used / max`
    // plus the percent (128k of a 1M window → `128K / 1M — 13% …`).
    let usage_ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            selected_session_id: Some(&session_id),
            context_window_usage: Some((128_000, 1_000_000)),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };
    let spec = ready_spec(context_menu(&usage_ctx));
    assert!(
        spec.preview.is_none(),
        "old servers must not get an invented cache diagnostic pane"
    );
    let subtitle = spec.subtitle.expect("context menu carries a subtitle");
    assert!(
        subtitle.contains("128K / 1M"),
        "subtitle shows used/max in human units: {subtitle:?}"
    );
    assert!(
        subtitle.contains("13%"),
        "subtitle shows the rounded fill percent: {subtitle:?}"
    );

    // Before any estimate is known, fall back to the static hint rather
    // than inventing a `0 / 0` gauge.
    let empty_ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            selected_session_id: Some(&session_id),
            context_window_usage: None,
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };
    let fallback = ready_spec(context_menu(&empty_ctx));
    let expected = t!("menu.context.subtitle").into_owned();
    assert_eq!(fallback.subtitle.as_deref(), Some(expected.as_str()));
}

#[test]
fn context_menu_renders_compact_cache_diagnostics_in_preview_only() {
    let capabilities = CapabilitySet::from_methods([APPUI_METHOD_SESSION_COMPACT]);
    let session_id = SessionKey("local:test".into());
    let diagnostics = crate::model::ContextCacheDiagnostics {
        cache_epoch_id: Some(
            "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
        ),
        last_cache_invalidation_reason: Some("tool_schema_changed".into()),
        semantic_head_id: Some("semblk_000042".into()),
        semantic_head_kind: Some("tool_interaction".into()),
    };
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            selected_session_id: Some(&session_id),
            context_cache_diagnostics: Some(&diagnostics),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };

    let spec = ready_spec(context_menu(&ctx));
    let MenuPreview::KeyValues { title, rows } = spec.preview.expect("diagnostic preview") else {
        panic!("expected key/value diagnostic preview");
    };
    assert_eq!(
        title.as_deref(),
        Some(t!("menu.context.diagnostics.title").as_ref())
    );
    assert_eq!(rows.len(), 3);
    assert!(rows[0].value.starts_with("sha256:0123456789a"));
    assert!(rows[0].value.contains('…'));
    assert!(!rows[0].value.contains("0123456789abcdef0123456789abcdef"));
    assert_eq!(rows[1].value, "tool interaction · semblk_000042");
    assert_eq!(rows[2].value, "tool schema changed");
    assert!(
        spec.items.iter().all(|item| {
            !item.label.contains("sha256")
                && item
                    .description
                    .as_deref()
                    .is_none_or(|description| !description.contains("sha256"))
        }),
        "diagnostics belong in the inspector preview, not action rows"
    );
}

#[test]
fn onboarding_menu_uses_local_profile_create_when_advertised() {
    let registry = core_menu_registry();
    let capabilities = CapabilitySet::from_methods([
        APPUI_METHOD_PROFILE_LOCAL_CREATE,
        APPUI_METHOD_AUTH_SEND_CODE,
        APPUI_METHOD_AUTH_VERIFY,
        APPUI_METHOD_PROFILE_LLM_CATALOG,
    ]);
    let session_id = SessionKey("local:test".into());
    let onboarding = OnboardingWizardState {
        name: "Ada Lovelace".into(),
        username: "ada".into(),
        email: "ada@example.com".into(),
        ..OnboardingWizardState::default()
    };
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            selected_session_id: Some(&session_id),
            onboarding: Some(&onboarding),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };

    let MenuBuildResult::Ready(spec) = registry.build(&MenuId::from(MENU_ONBOARD), &ctx) else {
        panic!("expected onboarding menu");
    };

    assert!(
        spec.items
            .iter()
            .any(|item| item.id == "onboard.local.create")
    );
    assert!(!spec.items.iter().any(|item| item.id == "onboard.auth.send"));
    assert!(
        !spec
            .items
            .iter()
            .any(|item| item.id == "onboard.auth.verify")
    );
    assert_eq!(spec.title, "Welcome to Octos");
    // The first-run splash renders in the MAIN window (app.rs
    // render_onboarding_first_launch_layout); the welcome menu now also
    // carries the per-step TEACHING panel (explanatory prose + progress) as
    // its preview so the user sees the full Step-N-of-M path plus what to do
    // from the first screen.
    assert!(
        matches!(
            spec.preview,
            Some(crate::menu::types::MenuPreview::Text { .. })
        ),
        "welcome menu should show the per-step explanation panel"
    );
    assert!(
        !spec
            .items
            .iter()
            .any(|item| item.id == "onboard.catalog.refresh")
    );
    let name = spec
        .items
        .iter()
        .find(|item| item.id == "onboard.local.name")
        .expect("name row");
    let MenuAction::Local(LocalAction::EditComposer(draft)) = &name.action else {
        panic!("name row should start inline editing");
    };
    assert_eq!(draft, "/onboard name ");
    assert_eq!(name.state.required_valid, Some(true));
}

#[test]
fn onboarding_required_local_profile_rows_mark_missing_values() {
    let registry = core_menu_registry();
    let capabilities = CapabilitySet::from_methods([APPUI_METHOD_PROFILE_LOCAL_CREATE]);
    let onboarding = OnboardingWizardState::default();
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            onboarding: Some(&onboarding),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };

    let MenuBuildResult::Ready(spec) = registry.build(&MenuId::from(MENU_ONBOARD), &ctx) else {
        panic!("expected onboarding menu");
    };

    for id in [
        "onboard.local.name",
        "onboard.local.username",
        "onboard.local.email",
    ] {
        let item = spec
            .items
            .iter()
            .find(|item| item.id == id)
            .unwrap_or_else(|| panic!("{id} row"));
        assert_eq!(item.state.required_valid, Some(false));
    }
}

#[test]
fn status_menu_renders_snapshot_without_server_status_method() {
    let registry = core_menu_registry();
    let ctx = MenuContext {
        availability: AvailabilityContext::local(),
        app: MenuAppSnapshot {
            status: Some("ready"),
            target: Some("local mock"),
            selected_session_title: Some("test session"),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };

    let result = registry.build(&MenuId::from(MENU_STATUS), &ctx);

    let MenuBuildResult::Ready(spec) = result else {
        panic!("expected snapshot-backed status menu");
    };
    assert_eq!(spec.id, MenuId::from(MENU_STATUS));
    assert!(
        spec.items
            .iter()
            .any(|item| item.label == "Refresh server status" && !item.is_enabled())
    );
}

#[test]
fn status_menu_renders_cached_runtime_policy_when_present() {
    let registry = core_menu_registry();
    let capabilities = CapabilitySet::from_methods([AppUiActionKind::SessionStatusRead.method()]);
    let session_id = SessionKey("local:test".into());
    let status = runtime_status(&session_id);
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            status: Some("ready"),
            target: Some("ws://example.test/ui"),
            cwd: Some("/workspace/octos"),
            current_model: Some("deepseek-v4-pro"),
            current_profile: Some("coding"),
            runtime_status: Some(&status),
            selected_session_id: Some(&session_id),
            selected_session_title: Some("test session"),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };

    let MenuBuildResult::Ready(spec) = registry.build(&MenuId::from(MENU_STATUS), &ctx) else {
        panic!("expected status menu");
    };

    let model = spec
        .items
        .iter()
        .find(|item| item.label == "Model")
        .expect("model row");
    assert_eq!(model.description.as_deref(), Some("deepseek-v4-pro"));

    let tool_policy = spec
        .items
        .iter()
        .find(|item| item.label == "Tool Policy")
        .expect("tool policy row");
    assert_eq!(tool_policy.description.as_deref(), Some("coding-v3"));

    let tool_contract = spec
        .items
        .iter()
        .find(|item| item.label == "Tool Contract")
        .expect("tool contract row");
    assert_eq!(
        tool_contract.description.as_deref(),
        Some("codex-compatible-coding-v1 v1")
    );

    let preview = spec.preview.expect("status preview");
    let MenuPreview::KeyValues { rows, .. } = preview else {
        panic!("expected key/value preview");
    };
    assert!(
        rows.iter()
            .any(|row| row.label == "memory" && row.value == "profile-session")
    );
    assert!(
        rows.iter()
            .any(|row| row.label == "queue" && row.value == "collect")
    );
    assert!(
        rows.iter()
            .any(|row| row.label == "mcp" && row.value == "github, filesystem")
    );
    assert!(
        rows.iter()
            .any(|row| row.label == "model_toolset" && row.value == "coding")
    );
    assert!(
        rows.iter()
            .any(|row| row.label == "tool_discovery" && row.value == "enabled")
    );
}

/// The server reports two independent things: `health` — the runtime's
/// self-report — and `cursor.healthy` — whether events still reach THIS
/// client. They disagree, and the field report is what that looks like: the
/// menu list read `Health — ok` while the snapshot pane beside it read
/// `cursor: degraded | replay`. The cursor was preview-only
/// (`status_preview_rows`), so anyone reading the rows rather than the
/// debug pane took "ok" off a stream that was dropping events.
#[test]
fn status_menu_lists_the_stream_cursor_beside_health() {
    let registry = core_menu_registry();
    let capabilities = CapabilitySet::from_methods([AppUiActionKind::SessionStatusRead.method()]);
    let session_id = SessionKey("local:test".into());
    let mut status = runtime_status(&session_id);
    status.cursor = Some(SessionCursorStatus {
        cursor: None,
        replay_supported: true,
        healthy: false,
        detail: Some("durable cursor diverged".into()),
    });
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            runtime_status: Some(&status),
            selected_session_id: Some(&session_id),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };

    let MenuBuildResult::Ready(spec) = registry.build(&MenuId::from(MENU_STATUS), &ctx) else {
        panic!("expected status menu");
    };

    let health = spec
        .items
        .iter()
        .find(|item| item.label == "Health")
        .expect("health row");
    assert_eq!(health.description.as_deref(), Some("healthy (ws ok)"));
    let stream = spec
        .items
        .iter()
        .find(|item| item.label == "Stream")
        .expect("a degraded cursor must be a row, not preview-only");
    let description = stream.description.as_deref().expect("stream description");
    assert!(
        description.contains("degraded"),
        "the row must name the state: {description}"
    );
    assert!(
        description.contains("durable cursor diverged"),
        "the row must carry the server's reason: {description}"
    );
}

#[test]
fn permissions_preview_uses_server_policy_fields_without_inferring_dangerous() {
    let registry = core_menu_registry();
    let capabilities = CapabilitySet::from_methods([
        AppUiActionKind::SessionStatusRead.method(),
        AppUiActionKind::PermissionProfileList.method(),
    ]);
    let session_id = SessionKey("local:test".into());
    let status = runtime_status(&session_id);
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            runtime_status: Some(&status),
            selected_session_id: Some(&session_id),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };

    let MenuBuildResult::Ready(spec) = registry.build(&MenuId::from(MENU_PERMISSIONS), &ctx) else {
        panic!("expected permissions menu");
    };
    let MenuPreview::KeyValues { rows, .. } = spec.preview.expect("permissions preview") else {
        panic!("expected key/value preview");
    };

    assert!(
        rows.iter()
            .any(|row| row.label == "approval_policy" && row.value == "never")
    );
    assert!(
        rows.iter()
            .any(|row| row.label == "sandbox_mode" && row.value == "workspace-write")
    );
    assert!(
        rows.iter()
            .any(|row| row.label == "filesystem_scope" && row.value == "workspace")
    );
    assert!(
        rows.iter()
            .any(|row| row.label == "network" && row.value == "blocked")
    );
    assert!(!rows.iter().any(|row| row.label == "dangerous"));
}

#[test]
fn dangerous_access_renders_only_after_server_confirmation() {
    let registry = core_menu_registry();
    let capabilities = CapabilitySet::from_methods([AppUiActionKind::SessionStatusRead.method()]);
    let session_id = SessionKey("local:test".into());
    let mut status = runtime_status(&session_id);
    status.sandbox_mode = Some("danger-full-access".into());
    status.filesystem_scope = Some("host".into());
    status.network = Some("allowed".into());
    status.runtime_policy_stamp = None;
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            runtime_status: Some(&status),
            selected_session_id: Some(&session_id),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };

    let MenuBuildResult::Ready(spec) = registry.build(&MenuId::from(MENU_STATUS), &ctx) else {
        panic!("expected status menu");
    };
    let MenuPreview::KeyValues { rows, .. } = spec.preview.expect("status preview") else {
        panic!("expected key/value preview");
    };

    assert!(rows.iter().any(|row| {
        row.label == "dangerous" && row.value == "server-confirmed danger-full-access host scope"
    }));
}

#[test]
fn status_menu_shows_cached_status_placeholder_when_capability_exists_without_data() {
    let registry = core_menu_registry();
    let capabilities = CapabilitySet::from_methods([AppUiActionKind::SessionStatusRead.method()]);
    let session_id = SessionKey("local:test".into());
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            selected_session_id: Some(&session_id),
            selected_session_title: Some("test"),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };

    let MenuBuildResult::Ready(spec) = registry.build(&MenuId::from(MENU_STATUS), &ctx) else {
        panic!("expected status menu");
    };

    let placeholder = spec
        .items
        .iter()
        .find(|item| item.label == "Server runtime status")
        .expect("placeholder row");
    assert!(!placeholder.is_enabled());
    assert_eq!(
        placeholder.disabled_reason.as_deref(),
        Some("session/status/read is advertised but no result is cached yet")
    );
}

#[test]
fn status_menu_refresh_uses_session_status_read_when_capability_exists() {
    let registry = core_menu_registry();
    let capabilities = CapabilitySet::from_methods([AppUiActionKind::SessionStatusRead.method()]);
    let session_id = SessionKey("local:test".into());
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            selected_session_id: Some(&session_id),
            selected_session_title: Some("test"),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };

    let MenuBuildResult::Ready(spec) = registry.build(&MenuId::from(MENU_STATUS), &ctx) else {
        panic!("expected status menu");
    };

    let refresh = spec
        .items
        .iter()
        .find(|item| item.id == "status.refresh")
        .expect("refresh item");
    let AppUiCommand::ReadSessionStatus(params) = appui_command(&refresh.action) else {
        panic!("expected session/status/read action");
    };
    assert_eq!(params.session_id, session_id);
    assert!(refresh.is_enabled());
}

#[test]
fn cost_menu_renders_usage_totals_from_cached_session_status() {
    let registry = core_menu_registry();
    let capabilities = CapabilitySet::from_methods([AppUiActionKind::SessionStatusRead.method()]);
    let session_id = SessionKey("local:test".into());
    let status = runtime_status(&session_id);
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            selected_session_id: Some(&session_id),
            runtime_status: Some(&status),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };

    let MenuBuildResult::Ready(spec) = registry.build(&MenuId::from(MENU_COST), &ctx) else {
        panic!("expected cost menu");
    };
    assert!(matches!(
        &spec
            .items
            .iter()
            .find(|item| item.id == "cost.refresh")
            .expect("refresh item")
            .action,
        MenuAction::SendAppUi(command) if matches!(command.as_ref(), AppUiCommand::ReadSessionStatus(_))
    ));
    let cost = spec
        .items
        .iter()
        .find(|item| item.id == "cost.estimated")
        .expect("cost item");
    assert_eq!(cost.description.as_deref(), Some("$0.0025"));
}

fn loop_record(loop_id: &str, status: &str) -> octos_ui_protocol::ui_protocol::UiLoopRecord {
    octos_ui_protocol::ui_protocol::UiLoopRecord {
        loop_id: loop_id.into(),
        session_id: octos_core::SessionKey("local:test".into()),
        profile_id: Some("coding".into()),
        prompt: "check the build every hour".into(),
        mode: "interval".into(),
        interval_seconds: Some(3600),
        status: status.into(),
        next_run_at_ms: None,
        last_run_at_ms: None,
        expires_at_ms: 1,
        created_at_ms: 1,
        updated_at_ms: 2,
    }
}

/// `/loop` list menu: a row per loop with pause/resume/delete/fire actions
/// dispatched as the matching `/loop <verb> <id>` slash command; Unavailable
/// when the session has no loops.
#[test]
fn loops_menu_one_row_per_loop_opens_action_submenu() {
    // Revised 2026-08-09 (user feedback): the old row-per-verb layout
    // repeated each loop id three times and read as duplicate loops.
    // Now: ONE row per loop; Enter opens the per-loop action submenu.
    let loops = vec![
        loop_record("build-check", "active"),
        loop_record("nightly", "paused"),
    ];
    let ctx = MenuContext {
        availability: AvailabilityContext::local(),
        app: MenuAppSnapshot {
            loops: &loops,
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };
    let spec = ready_spec(loops_menu(&ctx));

    let loop_rows: Vec<_> = spec
        .items
        .iter()
        .filter(|item| item.id.starts_with("loops.select."))
        .collect();
    assert_eq!(loop_rows.len(), 2, "exactly one row per loop");
    assert!(
        matches!(
            &loop_rows[0].action,
            MenuAction::Local(LocalAction::OpenLoopActions(id)) if id == "build-check"
        ),
        "the row opens the action submenu for its loop"
    );
    assert!(
        loop_rows[0].label.contains("build-check") && loop_rows[0].label.contains("active"),
        "the row carries id and status: {}",
        loop_rows[0].label
    );
}

#[test]
fn loop_actions_menu_offers_verbs_for_the_target() {
    let loops = vec![
        loop_record("build-check", "active"),
        loop_record("nightly", "paused"),
    ];
    let ctx = MenuContext {
        availability: AvailabilityContext::local(),
        app: MenuAppSnapshot {
            loops: &loops,
            loop_actions_target: Some("build-check"),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };
    let spec = ready_spec(loop_actions_menu(&ctx));

    assert!(spec.title.contains("build-check"), "title names the loop");
    let pause_row = spec
        .items
        .iter()
        .find(|item| item.id == "loop_actions.pause")
        .expect("active loop offers pause");
    assert!(
        matches!(
            &pause_row.action,
            MenuAction::Local(LocalAction::RunSlashCommand(cmd)) if cmd == "/loop pause build-check"
        ),
        "verb dispatches the slash command for the TARGET loop"
    );
    assert!(
        spec.items
            .iter()
            .filter(|item| item.state.non_selectable)
            .count()
            >= 2,
        "detail header rows are read-only"
    );
}

#[test]
fn loop_actions_menu_for_paused_loop_offers_resume() {
    let loops = vec![loop_record("nightly", "paused")];
    let ctx = MenuContext {
        availability: AvailabilityContext::local(),
        app: MenuAppSnapshot {
            loops: &loops,
            loop_actions_target: Some("nightly"),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };
    let spec = ready_spec(loop_actions_menu(&ctx));
    assert!(
        spec.items
            .iter()
            .any(|item| item.id == "loop_actions.resume"),
        "paused loop offers resume"
    );
    assert!(
        !spec
            .items
            .iter()
            .any(|item| item.id == "loop_actions.pause"),
        "a paused loop offers resume, not pause"
    );
}

#[test]
fn loops_menu_row_shows_next_run_countdown() {
    // Spec task-loops-menu-rows: the approved design carries the next-run
    // countdown on the list row. The clock is INJECTED (now_ms) so menu
    // builds stay deterministic.
    let mut record = loop_record("build-check", "active");
    record.next_run_at_ms = Some(1_000_000 + 14 * 60 * 1_000 + 55_000);
    let loops = vec![record];
    let ctx = MenuContext {
        availability: AvailabilityContext::local(),
        app: MenuAppSnapshot {
            loops: &loops,
            now_ms: Some(1_000_000),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };
    let spec = ready_spec(loops_menu(&ctx));
    let row = &spec.items[0];
    assert!(
        row.label.contains("next") && row.label.contains("14m"),
        "row carries the countdown: {}",
        row.label
    );
}

#[test]
fn loops_menu_row_omits_next_without_clock() {
    // No injected clock -> no fabricated countdown.
    let mut record = loop_record("build-check", "active");
    record.next_run_at_ms = Some(2_000_000);
    let loops = vec![record];
    let ctx = MenuContext {
        availability: AvailabilityContext::local(),
        app: MenuAppSnapshot {
            loops: &loops,
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };
    let spec = ready_spec(loops_menu(&ctx));
    assert!(
        !spec.items[0].label.contains("next"),
        "no clock, no countdown: {}",
        spec.items[0].label
    );
}

#[test]
fn loop_actions_detail_shows_next_and_expiry() {
    let mut record = loop_record("build-check", "active");
    record.next_run_at_ms = Some(1_000_000 + 14 * 60 * 1_000);
    record.expires_at_ms = 1_000_000 + 6 * 86_400_000 + 23 * 3_600_000;
    let loops = vec![record];
    let ctx = MenuContext {
        availability: AvailabilityContext::local(),
        app: MenuAppSnapshot {
            loops: &loops,
            loop_actions_target: Some("build-check"),
            now_ms: Some(1_000_000),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };
    let spec = ready_spec(loop_actions_menu(&ctx));
    let detail = spec
        .items
        .iter()
        .find(|item| item.id == "loop_actions.detail")
        .expect("detail row");
    assert!(
        detail.label.contains("next") && detail.label.contains("left"),
        "detail carries countdown and lifetime: {}",
        detail.label
    );
}

#[test]
fn loop_actions_menu_says_gone_when_target_vanished() {
    let loops = vec![loop_record("survivor", "active")];
    let ctx = MenuContext {
        availability: AvailabilityContext::local(),
        app: MenuAppSnapshot {
            loops: &loops,
            loop_actions_target: Some("deleted-elsewhere"),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };
    assert!(
        matches!(loop_actions_menu(&ctx), MenuBuildResult::Unavailable(_)),
        "a vanished target explains itself instead of offering dead verbs"
    );
}

#[test]
fn loops_menu_empty_is_still_usable() {
    // Revised 2026-08-08 (user request): an empty list answers with a
    // REAL menu carrying a read-only creation hint, not an Unavailable
    // card — the user asked for the loops surface, so it should open.
    let loops: Vec<octos_ui_protocol::ui_protocol::UiLoopRecord> = vec![];
    let ctx = MenuContext {
        availability: AvailabilityContext::local(),
        app: MenuAppSnapshot {
            loops: &loops,
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };
    match loops_menu(&ctx) {
        MenuBuildResult::Ready(spec) => {
            assert_eq!(spec.items.len(), 1);
            assert!(
                spec.items[0].label.contains("/loop"),
                "hint row explains creation: {}",
                spec.items[0].label
            );
            assert!(spec.items[0].state.non_selectable, "hint row is read-only");
        }
        other => panic!("expected Ready, got {other:?}"),
    }
}

fn dock_agent(id: &str, status: &str) -> octos_ui_protocol::ui_protocol::UiAgentRecord {
    octos_ui_protocol::ui_protocol::UiAgentRecord {
        agent_id: id.into(),
        parent_agent_id: None,
        session_id: octos_core::SessionKey("local:test".into()),
        task_id: None,
        path: "/root".into(),
        role: "worker".into(),
        nickname: id.into(),
        title: None,
        backend_kind: "native".into(),
        status: status.into(),
        last_task: Some("review the repo".into()),
        summary: None,
        output_tail: None,
        cwd: None,
        profile_id: "coding".into(),
        runtime_policy_stamp: None,
        artifact_count: 0,
        artifacts: vec![],
        created_at_ms: 1,
        updated_at_ms: 2,
    }
}

/// `/dock` picker (#323): a row per roster agent with a SwitchChatView
/// action, a back-to-main row, the dock toggle, and unread/viewing
/// markers; Unavailable when the roster is empty.
#[test]
fn agents_menu_lists_roster_with_switch_and_toggle() {
    let agents = vec![
        dock_agent("edison", "running"),
        dock_agent("thomas", "completed"),
    ];
    let unseen = vec!["thomas".to_string()];
    let ctx = MenuContext {
        availability: AvailabilityContext::local(),
        app: MenuAppSnapshot {
            agents: &agents,
            unseen_agent_ids: &unseen,
            chat_view_agent_id: Some("edison"),
            agent_dock_collapsed: false,
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };
    let spec = ready_spec(agents_menu(&ctx));

    assert!(spec.items.iter().any(|item| item.id == "agents.main"));
    let edison = spec
        .items
        .iter()
        .find(|item| item.id == "agents.switch.edison")
        .expect("edison row");
    assert!(
        matches!(
            &edison.action,
            MenuAction::Local(LocalAction::SwitchChatView(Some(id))) if id == "edison"
        ),
        "row action switches the chat view"
    );
    assert!(
        edison.label.contains("（正在查看）") || edison.label.contains("(viewing)"),
        "current view row is marked: {}",
        edison.label
    );
    let thomas = spec
        .items
        .iter()
        .find(|item| item.id == "agents.switch.thomas")
        .expect("thomas row");
    assert!(
        thomas.label.contains('●'),
        "unread row dotted: {}",
        thomas.label
    );
    assert!(
        spec.items.iter().any(|item| item.id == "agents.dock.toggle"
            && matches!(item.action, MenuAction::Local(LocalAction::ToggleAgentDock))),
        "dock toggle row present"
    );
    let subtitle = spec.subtitle.expect("subtitle");
    assert!(
        subtitle.contains('2') && subtitle.contains('1'),
        "subtitle carries counts: {subtitle}"
    );
}

#[test]
fn agents_menu_unavailable_when_roster_empty() {
    let ctx = MenuContext {
        availability: AvailabilityContext::local(),
        app: MenuAppSnapshot::default(),
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };
    assert!(
        matches!(agents_menu(&ctx), MenuBuildResult::Unavailable(_)),
        "empty roster renders the placeholder"
    );
}

#[test]
fn resume_menu_is_loading_until_session_list_lands() {
    let capabilities = CapabilitySet::from_methods([methods::SESSION_LIST]);
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot::default(),
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };
    let result = core_menu_registry().build(&MenuId::from(MENU_RESUME), &ctx);
    assert!(
        matches!(
            result,
            MenuBuildResult::Loading(status) if status.message.contains("Loading")
        ),
        "empty resume_sessions must render a Loading placeholder"
    );
}

#[test]
fn resume_menu_shows_no_sessions_when_loaded_but_empty() {
    // A `session/list` result landed but returned zero prior sessions
    // (`resume_list_loaded == true`, `resume_sessions` empty). The picker
    // must render a terminal "No sessions" placeholder, NOT `Loading`
    // forever (which is indistinguishable from a fetch still in flight).
    let capabilities = CapabilitySet::from_methods([methods::SESSION_LIST]);
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            resume_list_loaded: true,
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };
    let result = core_menu_registry().build(&MenuId::from(MENU_RESUME), &ctx);
    assert!(
        matches!(
            &result,
            MenuBuildResult::Unavailable(status) if status.message.contains("No prior sessions")
        ),
        "a loaded-but-empty session list must render a No-sessions placeholder, got: {result:?}"
    );
}

#[test]
fn resume_menu_renders_a_row_per_prior_session() {
    let rows = vec![
        crate::model::ResumeSessionRow {
            id: "local:alpha".into(),
            title: Some("Alpha".into()),
            message_count: 5,
            // Ancient timestamp → the relative-time helper's deterministic
            // date fallback, so this row assertion never drifts with wall
            // clock. Recent-bucket rendering is covered separately below.
            updated_at: Some("2020-05-01T00:00:00Z".into()),
            last_prompt: Some("Draft the Q3 deck".into()),
        },
        crate::model::ResumeSessionRow {
            id: "local:bravo".into(),
            title: None,
            message_count: 2,
            updated_at: None,
            last_prompt: None,
        },
    ];
    let capabilities = CapabilitySet::from_methods([methods::SESSION_LIST]);
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            resume_sessions: &rows,
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };
    let MenuBuildResult::Ready(spec) = core_menu_registry().build(&MenuId::from(MENU_RESUME), &ctx)
    else {
        panic!("expected a ready resume menu");
    };
    assert!(spec.searchable, "the picker is searchable");
    assert_eq!(spec.items.len(), 2);
    assert_eq!(
        spec.footer_hint.as_deref(),
        Some("Enter resume · /resume <id> · Esc")
    );

    // Row 0: `{short_id}  {prompt}` label (last_prompt wins over title),
    // "<relative> · N msgs" description, ResumeSession action with the id.
    let alpha = &spec.items[0];
    assert_eq!(alpha.id, "local:alpha");
    // Handle = the id's last segment (no `#topic` here → after the last
    // `:`), so "alpha" — unique, unlike the old shared 6-char prefix.
    assert_eq!(alpha.label, "alpha  Draft the Q3 deck");
    assert_eq!(alpha.description.as_deref(), Some("2020-05-01 · 5 msgs"));
    assert!(matches!(
        &alpha.action,
        MenuAction::Local(LocalAction::ResumeSession(id)) if id == "local:alpha"
    ));

    // Row 1: no prompt/title → "(no preview)"; no updated_at → bare count.
    let bravo = &spec.items[1];
    assert_eq!(bravo.label, "bravo  (no preview)");
    assert_eq!(bravo.description.as_deref(), Some("2 msgs"));
}

/// The resume row's description renders a recent `updated_at` through the
/// relative-time helper (not the raw timestamp), and the label leads with
/// the short id. Uses an offset from `now` well inside the "hours" bucket so
/// it stays deterministic across the test's runtime.
#[test]
fn resume_menu_row_shows_short_id_and_relative_time() {
    let two_hours_ago = (chrono::Utc::now() - chrono::Duration::hours(2)).to_rfc3339();
    let rows = vec![crate::model::ResumeSessionRow {
        id: "dev:local:tui#alpha".into(),
        title: None,
        message_count: 3,
        updated_at: Some(two_hours_ago),
        last_prompt: Some("Investigate the flaky test".into()),
    }];
    let capabilities = CapabilitySet::from_methods([methods::SESSION_LIST]);
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            resume_sessions: &rows,
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };
    let MenuBuildResult::Ready(spec) = core_menu_registry().build(&MenuId::from(MENU_RESUME), &ctx)
    else {
        panic!("expected a ready resume menu");
    };
    let row = &spec.items[0];
    // Handle is the TOPIC (`#alpha`), not a 6-char id prefix — unique and
    // human-meaningful for canonical `channel:profile:base#topic` ids.
    assert_eq!(row.label, "alpha  Investigate the flaky test");
    assert_eq!(row.description.as_deref(), Some("2h ago · 3 msgs"));
}

#[test]
fn rewind_menu_is_unavailable_without_user_messages() {
    let capabilities = CapabilitySet::from_methods([methods::SESSION_ROLLBACK]);
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot::default(),
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };
    let result = core_menu_registry().build(&MenuId::from(MENU_REWIND), &ctx);
    assert!(
        matches!(
            result,
            MenuBuildResult::Unavailable(status) if status.message.contains("Nothing to rewind")
        ),
        "an empty rewind_turns must render an Unavailable placeholder"
    );
}

#[test]
fn rewind_menu_renders_a_row_per_user_turn_newest_first() {
    // Rows are already newest-first (row 0 = newest user message → the
    // store builds them that way); num_turns is index + 1.
    let rows = vec![
        crate::model::RewindTurnRow {
            preview: "third question".into(),
            num_turns: 1,
            prefill: "third question in full".into(),
            checkpoint: 1,
            // Ancient timestamp → deterministic date fallback for the row
            // assertion below (recent buckets are covered by the pure
            // relative_time unit tests in store.rs).
            timestamp: Some("2020-05-01T00:00:00Z".into()),
        },
        crate::model::RewindTurnRow {
            preview: "second question".into(),
            num_turns: 2,
            prefill: "second question in full".into(),
            checkpoint: 2,
            // No timestamp → the description omits the datetime.
            timestamp: None,
        },
        crate::model::RewindTurnRow {
            preview: "first question".into(),
            num_turns: 3,
            prefill: "first question in full".into(),
            checkpoint: 3,
            timestamp: Some("2020-05-01T00:00:00Z".into()),
        },
    ];
    let capabilities = CapabilitySet::from_methods([methods::SESSION_ROLLBACK]);
    let session_id = SessionKey("local:test".into());
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            rewind_turns: &rows,
            selected_session_id: Some(&session_id),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };
    let MenuBuildResult::Ready(spec) = core_menu_registry().build(&MenuId::from(MENU_REWIND), &ctx)
    else {
        panic!("expected a ready rewind menu");
    };
    assert!(spec.searchable, "the picker is searchable");
    assert_eq!(spec.mode, MenuMode::SingleSelect);
    assert_eq!(spec.items.len(), 3);
    assert_eq!(
        spec.footer_hint.as_deref(),
        Some("Enter rewind · /rewind <n> · Esc")
    );

    // Row 0 is the newest user message → checkpoint #1 / num_turns 1 (drop
    // the last exchange): `#N  preview` label, "<relative> · drops N turn(s)"
    // description, and the action carries the source session + num_turns +
    // the full prefill (dispatch refuses a pick whose session no longer
    // matches).
    let newest = &spec.items[0];
    assert_eq!(newest.label, "#1  third question");
    assert_eq!(
        newest.description.as_deref(),
        Some("2020-05-01 · drops 1 turn(s)")
    );
    assert!(matches!(
        &newest.action,
        MenuAction::Local(LocalAction::RewindToTurn { session_id, num_turns, prefill })
            if *num_turns == 1
                && prefill == "third question in full"
                && session_id == "local:test"
    ));

    // Row 1 has no timestamp → the description omits the datetime.
    let middle = &spec.items[1];
    assert_eq!(middle.label, "#2  second question");
    assert_eq!(middle.description.as_deref(), Some("drops 2 turn(s)"));

    // The oldest user message is last → checkpoint #3 / num_turns 3.
    let oldest = &spec.items[2];
    assert_eq!(oldest.label, "#3  first question");
    assert!(matches!(
        &oldest.action,
        MenuAction::Local(LocalAction::RewindToTurn { num_turns, .. }) if *num_turns == 3
    ));
}

#[test]
fn model_menu_requires_list_and_select_and_renders_cached_models() {
    let registry = core_menu_registry();
    let only_list = CapabilitySet::from_methods([APPUI_METHOD_MODEL_LIST]);
    let session_id = SessionKey("local:test".into());
    let profile_llm_state = crate::model::ProfileLlmListResult {
        profile_id: Some("coding".into()),
        primary: Some(LlmConfiguredProvider {
            family_id: Some("deepseek".into()),
            model_id: Some("deepseek-reasoner".into()),
            route_id: Some("official".into()),
            has_api_key: true,
            ..configured_provider_for_test()
        }),
        fallbacks: Vec::new(),
        llm: None,
        runtime_policy_stamp: None,
    };
    let missing_select_ctx = MenuContext {
        availability: AvailabilityContext::protocol(&only_list),
        app: MenuAppSnapshot {
            selected_session_id: Some(&session_id),
            profile_llm_state: Some(&profile_llm_state),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };
    let MenuBuildResult::Ready(spec) =
        registry.build(&MenuId::from(MENU_MODEL), &missing_select_ctx)
    else {
        panic!("expected model menu to stay visible without model/select");
    };
    let configured = spec
        .items
        .iter()
        .find(|item| item.label.contains("deepseek-reasoner"))
        .expect("configured model row stays visible");
    assert!(
        configured
            .disabled_reason
            .as_deref()
            .is_some_and(|reason| reason.contains(APPUI_METHOD_MODEL_SELECT))
    );

    let capabilities =
        CapabilitySet::from_methods([APPUI_METHOD_MODEL_LIST, APPUI_METHOD_MODEL_SELECT]);
    let catalog = SessionModelCatalog {
        session_id: session_id.clone(),
        models: vec![ModelStatus {
            model: "deepseek-v4-pro".into(),
            provider: "deepseek".into(),
            title: Some("DeepSeek V4 Pro".into()),
            family: Some("deepseek".into()),
            route: Some("coding".into()),
            selected: true,
            available: Some(true),
            queue_mode: Some("interactive".into()),
            qoe_policy: Some("adaptive".into()),
        }],
    };
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            selected_session_id: Some(&session_id),
            model_catalog: Some(&catalog),
            current_model: Some("deepseek-v4-pro"),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };

    let MenuBuildResult::Ready(spec) = registry.build(&MenuId::from(MENU_MODEL), &ctx) else {
        panic!("expected model menu");
    };
    let refresh = spec
        .items
        .iter()
        .find(|item| item.id == "model.refresh")
        .expect("refresh item");
    assert!(matches!(
        &refresh.action,
        MenuAction::SendAppUi(command) if matches!(command.as_ref(), AppUiCommand::ProfileLlmList(_))
    ));
    let select = spec
        .items
        .iter()
        .find(|item| item.label == "DeepSeek V4 Pro")
        .expect("model selection");
    let AppUiCommand::ProfileLlmSelect(params) = appui_command(&select.action) else {
        panic!("expected profile/llm/select action");
    };
    assert_eq!(params.model_id, "deepseek-v4-pro");
    assert_eq!(params.family_id, "deepseek");
    assert_eq!(params.route_id, "coding");
    assert!(select.state.current);
}

#[test]
fn model_menu_marks_exactly_one_active_row() {
    // Bug 3 hardening: the `*` marker must land on exactly one row. Two
    // failure inputs the old id-only `current_model == model.model` OR
    // painted wrong: (1) two entries sharing a model id, and (2) a
    // misbehaving/mock backend that marks every row `selected` (the
    // reported "everything shows *"). A real SSOT backend marks exactly one
    // (verified live), so this is defensive robustness against bad inputs.
    let registry = core_menu_registry();
    let capabilities =
        CapabilitySet::from_methods([APPUI_METHOD_MODEL_LIST, APPUI_METHOD_MODEL_SELECT]);
    let session_id = SessionKey("local:test".into());
    let model = |name: &str, provider: &str, selected: bool| ModelStatus {
        model: name.into(),
        provider: provider.into(),
        title: Some(format!("{provider} / {name}")),
        family: Some(provider.into()),
        route: Some("official".into()),
        selected,
        available: Some(true),
        queue_mode: None,
        qoe_policy: None,
    };
    let marked_ids = |catalog: &SessionModelCatalog, current: Option<&'static str>| {
        let ctx = MenuContext {
            availability: AvailabilityContext::protocol(&capabilities),
            app: MenuAppSnapshot {
                selected_session_id: Some(&session_id),
                model_catalog: Some(catalog),
                current_model: current,
                ..MenuAppSnapshot::default()
            },
            terminal: TerminalSize::default(),
            theme_name: None,
            selected_path: &[],
        };
        let MenuBuildResult::Ready(spec) = registry.build(&MenuId::from(MENU_MODEL), &ctx) else {
            panic!("expected model menu");
        };
        spec.items
            .iter()
            .filter(|item| item.id.starts_with("model.select.") && item.state.current)
            .map(|item| item.id.clone())
            .collect::<Vec<_>>()
    };

    // Same model id via two providers (a real failover config). Only the
    // primary is `selected`; the live model id matches BOTH rows.
    let dup = SessionModelCatalog {
        session_id: session_id.clone(),
        models: vec![
            model("shared-model", "openai", true),
            model("shared-model", "openrouter", false),
        ],
    };
    assert_eq!(
        marked_ids(&dup, Some("shared-model")),
        vec!["model.select.0".to_string()],
        "duplicate model ids must mark only the selected (primary) row",
    );

    // A backend that marks EVERY row selected → client still shows one.
    let all_selected = SessionModelCatalog {
        session_id: session_id.clone(),
        models: vec![
            model("m-a", "openai", true),
            model("m-b", "zai", true),
            model("m-c", "deepseek", true),
        ],
    };
    assert_eq!(
        marked_ids(&all_selected, None).len(),
        1,
        "a multi-selected backend must not paint every row active",
    );

    // No row selected → fall back to the live runtime model (first match).
    let none_selected = SessionModelCatalog {
        session_id: session_id.clone(),
        models: vec![model("m-a", "openai", false), model("m-b", "zai", false)],
    };
    assert_eq!(
        marked_ids(&none_selected, Some("m-b")),
        vec!["model.select.1".to_string()],
        "with nothing selected, the live runtime model marks its row",
    );
}

#[test]
fn model_menu_can_refresh_profile_models_before_session_open() {
    let registry = core_menu_registry();
    let capabilities =
        CapabilitySet::from_methods([APPUI_METHOD_MODEL_LIST, APPUI_METHOD_MODEL_SELECT]);
    let ctx = MenuContext {
        availability: AvailabilityContext {
            session_open: false,
            ..AvailabilityContext::protocol(&capabilities)
        },
        app: MenuAppSnapshot {
            current_profile: Some("coding"),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };

    let MenuBuildResult::Ready(spec) = registry.build(&MenuId::from(MENU_MODEL), &ctx) else {
        panic!("expected model menu before session/open");
    };
    let refresh = spec
        .items
        .iter()
        .find(|item| item.id == "model.refresh")
        .expect("refresh item");
    let AppUiCommand::ProfileLlmList(params) = appui_command(&refresh.action) else {
        panic!("expected profile/llm/list action");
    };
    assert_eq!(params.profile_id.as_deref(), Some("coding"));
}

#[test]
fn model_menu_renders_profile_llm_state_without_open_session() {
    let registry = core_menu_registry();
    let capabilities =
        CapabilitySet::from_methods([APPUI_METHOD_MODEL_LIST, APPUI_METHOD_MODEL_SELECT]);
    let profile_llm_state = crate::model::ProfileLlmListResult {
        profile_id: Some("dspfac".into()),
        primary: Some(LlmConfiguredProvider {
            family_id: Some("moonshot".into()),
            model_id: Some("kimi-k2.6".into()),
            route_id: Some("moonshot".into()),
            has_api_key: true,
            selected: true,
            ..configured_provider_for_test()
        }),
        fallbacks: vec![LlmConfiguredProvider {
            family_id: Some("deepseek".into()),
            model_id: Some("deepseek-reasoner".into()),
            route_id: Some("deepseek".into()),
            has_api_key: true,
            ..configured_provider_for_test()
        }],
        llm: None,
        runtime_policy_stamp: None,
    };
    let ctx = MenuContext {
        availability: AvailabilityContext {
            session_open: false,
            ..AvailabilityContext::protocol(&capabilities)
        },
        app: MenuAppSnapshot {
            profile_llm_state: Some(&profile_llm_state),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };

    let MenuBuildResult::Ready(spec) = registry.build(&MenuId::from(MENU_MODEL), &ctx) else {
        panic!("expected model menu before session/open");
    };
    let rendered = rendered_menu_text(&spec);
    assert!(rendered.contains("moonshot / kimi-k2.6"));
    assert!(rendered.contains("deepseek / deepseek-reasoner"));
    let select = spec
        .items
        .iter()
        .find(|item| item.label.contains("kimi-k2.6"))
        .expect("primary model row");
    let AppUiCommand::ProfileLlmSelect(params) = appui_command(&select.action) else {
        panic!("expected profile/llm/select");
    };
    assert_eq!(params.profile_id.as_deref(), Some("dspfac"));
    assert_eq!(params.family_id, "moonshot");
    assert_eq!(params.model_id, "kimi-k2.6");
    assert_eq!(params.route_id, "moonshot");
}

#[test]
fn login_menu_shows_otp_only_when_advertised() {
    let registry = core_menu_registry();
    let session_id = SessionKey("local:test".into());
    let status_only = CapabilitySet::from_methods([APPUI_METHOD_AUTH_STATUS]);
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&status_only),
        app: MenuAppSnapshot {
            selected_session_id: Some(&session_id),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };

    let MenuBuildResult::Ready(spec) = registry.build(&MenuId::from(MENU_LOGIN), &ctx) else {
        panic!("expected login menu");
    };
    assert!(
        !spec
            .items
            .iter()
            .any(|item| item.id.starts_with("login.otp"))
    );

    let otp = CapabilitySet::from_methods([
        APPUI_METHOD_AUTH_STATUS,
        APPUI_METHOD_AUTH_SEND_CODE,
        APPUI_METHOD_AUTH_VERIFY,
    ]);
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&otp),
        ..ctx
    };
    let MenuBuildResult::Ready(spec) = registry.build(&MenuId::from(MENU_LOGIN), &ctx) else {
        panic!("expected login menu");
    };
    assert!(spec.items.iter().any(|item| item.id == "login.otp.send"));
    assert!(spec.items.iter().any(|item| item.id == "login.otp.verify"));

    let solo = CapabilitySet::from_methods([
        APPUI_METHOD_PROFILE_LOCAL_CREATE,
        APPUI_METHOD_AUTH_STATUS,
        APPUI_METHOD_AUTH_SEND_CODE,
        APPUI_METHOD_AUTH_VERIFY,
    ]);
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&solo),
        ..ctx
    };
    let MenuBuildResult::Ready(spec) = registry.build(&MenuId::from(MENU_LOGIN), &ctx) else {
        panic!("expected login menu");
    };
    assert!(
        !spec
            .items
            .iter()
            .any(|item| item.id.starts_with("login.otp"))
    );
}

#[test]
fn model_config_has_no_catalog_enumeration_and_never_leaks_secrets() {
    let registry = core_menu_registry();
    let capabilities = CapabilitySet::from_methods([
        APPUI_METHOD_PROFILE_LLM_CATALOG,
        APPUI_METHOD_PROFILE_LLM_TEST,
        APPUI_METHOD_PROFILE_LLM_UPSERT,
    ]);
    let session_id = SessionKey("local:test".into());
    let onboarding = OnboardingWizardState {
        api_key: Some(crate::model::SecretString::new("top-secret")),
        ..OnboardingWizardState::default()
    };
    let mut families = serde_json::Map::new();
    families.insert(
        "minimax".into(),
        serde_json::json!({
            "env": "MINIMAX_API_KEY",
            "models": [{
                "id": "MiniMax-M2.5-highspeed",
                "endpoints": [{
                    "id": "wisemodel",
                    "label": "WiseModel",
                    "base_url": "https://open.ospreyai.cn/v1",
                    "api_key_env": "WISEMODEL_API_KEY"
                }]
            }]
        }),
    );
    let catalog = crate::model::ProfileLlmCatalogResult { families };
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            selected_session_id: Some(&session_id),
            current_profile: Some("coding"),
            onboarding: Some(&onboarding),
            profile_llm_catalog: Some(&catalog),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };

    let MenuBuildResult::Ready(spec) = registry.build(&MenuId::from(MENU_MODEL_CONFIG), &ctx)
    else {
        panic!("expected model-config menu");
    };
    let rendered = rendered_menu_text(&spec);
    assert!(!rendered.contains("top-secret"));
    // The retired MENU_PROVIDER dashboard flat-enumerated the catalog
    // (family×model×route choice rows) plus a test row per catalog model.
    // The staged surface must never enumerate — choices live behind the
    // family→model→route chain.
    assert!(
        !spec
            .items
            .iter()
            .any(|item| item.id.starts_with("provider.catalog.choice")
                || item.id.starts_with("provider.test.")
                || item.id.starts_with("provider.add.")),
        "model-config must not enumerate catalog/test rows: {:?}",
        spec.items.iter().map(|item| &item.id).collect::<Vec<_>>()
    );
    // Nothing staged and no saved primary -> collapsed to the single
    // add-model entry, exactly like the wizard's provider step.
    let add_row = spec
        .items
        .iter()
        .find(|item| item.id == "onboard.provider.add_model")
        .expect("collapsed add-model entry");
    assert!(matches!(
        &add_row.action,
        MenuAction::OpenMenu(id)
            if id.as_str() == crate::menu::registry::MENU_ONBOARD_FAMILY
    ));

    // The catalog data itself still drives the CHAIN: the route step keeps
    // carrying the full endpoint config (covered by the onboarding chain
    // tests); the WiseModel endpoint must therefore NOT be a row here.
    assert!(
        !rendered.contains("WiseModel"),
        "endpoint choices belong to the route step, not the config surface"
    );
}

/// The remove picker lists ONLY configured models (never the catalog) and
/// each row stages a `RequestRemoveModel` with the model's coordinates.
#[test]
fn model_remove_picker_stages_configured_models() {
    let registry = core_menu_registry();
    let capabilities =
        CapabilitySet::from_methods([APPUI_METHOD_MODEL_LIST, APPUI_METHOD_PROFILE_LLM_DELETE]);
    let llm_state = crate::model::ProfileLlmListResult {
        profile_id: Some("coding".into()),
        primary: Some(LlmConfiguredProvider {
            family_id: Some("deepseek".into()),
            model_id: Some("deepseek-v4-flash".into()),
            route_id: Some("autodl".into()),
            has_api_key: true,
            selected: true,
            ..configured_provider_for_test()
        }),
        fallbacks: vec![LlmConfiguredProvider {
            family_id: Some("minimax".into()),
            model_id: Some("MiniMax-M3".into()),
            route_id: Some("minimax".into()),
            has_api_key: true,
            ..configured_provider_for_test()
        }],
        llm: None,
        runtime_policy_stamp: None,
    };
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            current_profile: Some("coding"),
            profile_llm_state: Some(&llm_state),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };

    let MenuBuildResult::Ready(spec) = registry.build(
        &MenuId::from(crate::menu::registry::MENU_MODEL_REMOVE),
        &ctx,
    ) else {
        panic!("expected model-remove menu");
    };
    let rows: Vec<_> = spec
        .items
        .iter()
        .filter(|item| item.id.starts_with("model.remove."))
        .collect();
    assert_eq!(rows.len(), 2, "one row per configured model");
    let MenuAction::Local(LocalAction::RequestRemoveModel(request)) = &rows[0].action else {
        panic!("expected RequestRemoveModel");
    };
    assert_eq!(request.family_id, "deepseek");
    assert_eq!(request.model_id, "deepseek-v4-flash");
    assert_eq!(request.route_id, "autodl");

    // `/model` itself carries the entry row, gated on profile/llm/delete.
    let MenuBuildResult::Ready(model_spec) = registry.build(&MenuId::from(MENU_MODEL), &ctx) else {
        panic!("expected model menu");
    };
    let remove_row = model_spec
        .items
        .iter()
        .find(|item| item.id == "model.remove")
        .expect("remove entry present");
    assert_eq!(remove_row.disabled_reason, None);
}

fn research_lane(key: &str) -> crate::model::SubProviderView {
    crate::model::SubProviderView {
        key: key.into(),
        provider: Some("moonshot".into()),
        model: Some("k3".into()),
        ..Default::default()
    }
}

/// PR384 fix P1-b/P3-e: the lane-key picker offers exactly cheap/strong
/// (the literal keys deep_research routes by), shows current occupancy for
/// the ACTIVE profile so a replace is visible before saving, and each row
/// fires the save with its key.
#[test]
fn research_lane_key_picker_offers_cheap_strong_with_occupancy() {
    let registry = core_menu_registry();
    let capabilities =
        CapabilitySet::from_methods([crate::model::APPUI_METHOD_PROFILE_SUB_PROVIDERS_UPSERT]);
    let lanes = crate::model::SubProvidersListResult {
        profile_id: Some("coding".into()),
        sub_providers: vec![research_lane("cheap")],
        runtime_policy_stamp: None,
    };
    let onboarding = crate::model::OnboardingWizardState::default();
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            current_profile: Some("coding"),
            sub_providers_state: Some(&lanes),
            onboarding: Some(&onboarding),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };
    let MenuBuildResult::Ready(spec) = registry.build(
        &MenuId::from(crate::menu::registry::MENU_RESEARCH_LANE_KEY),
        &ctx,
    ) else {
        panic!("expected the lane-key picker");
    };
    let cheap = spec
        .items
        .iter()
        .find(|item| item.id == "research.lane_key.cheap")
        .expect("cheap row");
    let strong = spec
        .items
        .iter()
        .find(|item| item.id == "research.lane_key.strong")
        .expect("strong row");
    // Occupancy: cheap exists on this profile (replace is visible), strong
    // is vacant.
    assert!(
        cheap.label.contains("moonshot/k3"),
        "occupied lane shows its current provider: {}",
        cheap.label
    );
    assert_ne!(
        strong.label, "strong",
        "vacant lane still gets an explicit occupancy hint: {}",
        strong.label
    );
    let MenuAction::Local(LocalAction::SaveResearchLaneAs(key)) = &cheap.action else {
        panic!("cheap row fires SaveResearchLaneAs");
    };
    assert_eq!(key, "cheap");
    let MenuAction::Local(LocalAction::SaveResearchLaneAs(key)) = &strong.action else {
        panic!("strong row fires SaveResearchLaneAs");
    };
    assert_eq!(key, "strong");
}

/// A cold or foreign lane cache must NOT paint another profile's occupancy
/// onto the picker rows (same display-match rule as the /research menu).
#[test]
fn research_lane_key_picker_withholds_foreign_cache_occupancy() {
    let registry = core_menu_registry();
    let capabilities =
        CapabilitySet::from_methods([crate::model::APPUI_METHOD_PROFILE_SUB_PROVIDERS_UPSERT]);
    let lanes = crate::model::SubProvidersListResult {
        profile_id: Some("other-profile".into()),
        sub_providers: vec![research_lane("cheap")],
        runtime_policy_stamp: None,
    };
    let onboarding = crate::model::OnboardingWizardState::default();
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            current_profile: Some("coding"),
            sub_providers_state: Some(&lanes),
            onboarding: Some(&onboarding),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };
    let MenuBuildResult::Ready(spec) = registry.build(
        &MenuId::from(crate::menu::registry::MENU_RESEARCH_LANE_KEY),
        &ctx,
    ) else {
        panic!("expected the lane-key picker");
    };
    let cheap = spec
        .items
        .iter()
        .find(|item| item.id == "research.lane_key.cheap")
        .expect("cheap row");
    assert_eq!(
        cheap.label, "cheap",
        "a foreign profile's cache paints no occupancy"
    );
}

/// K3 review of the fix set (coverage): the picker must build with NO
/// onboarding snapshot (menus rebuild from the frame stack on theme/locale
/// refresh), and its rows go disabled — never silently Noop-enabled — when
/// the upsert capability drops mid-flow.
#[test]
fn research_lane_key_picker_survives_missing_snapshot_and_lost_capability() {
    let registry = core_menu_registry();
    let capabilities = CapabilitySet::from_methods(["session/hydrate"]);
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot::default(),
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };
    let MenuBuildResult::Ready(spec) = registry.build(
        &MenuId::from(crate::menu::registry::MENU_RESEARCH_LANE_KEY),
        &ctx,
    ) else {
        panic!("the picker must still build with no onboarding snapshot");
    };
    for key in ["cheap", "strong"] {
        let row = spec
            .items
            .iter()
            .find(|item| item.id == format!("research.lane_key.{key}"))
            .expect("row present");
        assert!(
            row.disabled_reason.is_some(),
            "{key} row must be disabled (with a reason) without the upsert capability"
        );
    }
}

/// PR384 fix P3-g: in lane mode the wizard's Save row gates on the RPC it
/// will actually use (`profile/sub_providers/upsert`), and the fallback
/// save row is withheld — `SaveProviderFallback` writes a PROFILE
/// fallback, which is never what the lane flow means.
#[test]
fn lane_intent_gates_save_row_on_sub_providers_and_hides_fallback() {
    let mut state = crate::model::OnboardingWizardState::default();
    assert_eq!(
        onboarding_save_capability_method(&state),
        APPUI_METHOD_PROFILE_LLM_UPSERT
    );
    state.research_lane_intent = true;
    assert_eq!(
        onboarding_save_capability_method(&state),
        crate::model::APPUI_METHOD_PROFILE_SUB_PROVIDERS_UPSERT
    );

    // Staged selection so provider_config_rows renders the expanded form.
    state.provider.family_id = "moonshot".into();
    state.provider.model_id = "k3".into();
    state.provider.route.route_id = "official".into();
    let capabilities = CapabilitySet::from_methods([
        crate::model::APPUI_METHOD_PROFILE_SUB_PROVIDERS_UPSERT,
        APPUI_METHOD_PROFILE_LLM_UPSERT,
        APPUI_METHOD_PROFILE_LLM_TEST,
    ]);
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            current_profile: Some("coding"),
            onboarding: Some(&state),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };
    let rows = provider_config_rows(
        &ctx,
        &state,
        Some("coding"),
        ProviderConfigRowOpts {
            include_fallback: true,
            api_key_edit_prefix: "/add-model key ",
        },
    );
    assert!(
        rows.iter().any(|item| item.id == "onboard.provider.save"),
        "the save row renders in lane mode"
    );
    assert!(
        !rows
            .iter()
            .any(|item| item.id == "onboard.provider.fallback"),
        "the fallback save row is withheld in lane mode"
    );
}

#[test]
fn research_menu_shows_active_profile_lanes_and_stages_removal() {
    let registry = core_menu_registry();
    let capabilities = CapabilitySet::from_methods([
        crate::model::APPUI_METHOD_PROFILE_SUB_PROVIDERS_LIST,
        crate::model::APPUI_METHOD_PROFILE_SUB_PROVIDERS_UPSERT,
        crate::model::APPUI_METHOD_PROFILE_SUB_PROVIDERS_REMOVE,
    ]);
    let lanes = crate::model::SubProvidersListResult {
        profile_id: Some("coding".into()),
        sub_providers: vec![research_lane("cheap")],
        runtime_policy_stamp: None,
    };
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            current_profile: Some("coding"),
            sub_providers_state: Some(&lanes),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };
    let MenuBuildResult::Ready(spec) =
        registry.build(&MenuId::from(crate::menu::registry::MENU_RESEARCH), &ctx)
    else {
        panic!("expected research menu");
    };
    // The active-profile lane is shown, and selecting it opens a confirm that
    // CAPTURES the displayed profile ("coding") + key — not a bare composer
    // string that would re-resolve the profile at Enter time.
    let lane = spec
        .items
        .iter()
        .find(|item| item.id == "research.lane.0")
        .expect("active-profile lane is listed");
    let MenuAction::Local(crate::menu::types::LocalAction::RequestRemoveResearchLane(request)) =
        &lane.action
    else {
        panic!("expected a RequestRemoveResearchLane action");
    };
    assert_eq!(request.profile_id.as_deref(), Some("coding"));
    assert_eq!(request.key, "cheap");
    // Refresh targets the active profile, and there is no stale hint.
    let refresh = spec
        .items
        .iter()
        .find(|item| item.id == "research.refresh")
        .expect("refresh row present");
    let AppUiCommand::ProfileSubProvidersList(params) = appui_command(&refresh.action) else {
        panic!("expected list command");
    };
    assert_eq!(params.profile_id.as_deref(), Some("coding"));
    assert!(spec.items.iter().all(|item| item.id != "research.stale"));
}

#[test]
fn research_menu_hides_lanes_from_a_different_profile() {
    let registry = core_menu_registry();
    let capabilities = CapabilitySet::from_methods([
        crate::model::APPUI_METHOD_PROFILE_SUB_PROVIDERS_LIST,
        crate::model::APPUI_METHOD_PROFILE_SUB_PROVIDERS_REMOVE,
    ]);
    // A cache left over from profile "other" while "coding" is active.
    let lanes = crate::model::SubProvidersListResult {
        profile_id: Some("other".into()),
        sub_providers: vec![research_lane("cheap")],
        runtime_policy_stamp: None,
    };
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            current_profile: Some("coding"),
            sub_providers_state: Some(&lanes),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };
    let MenuBuildResult::Ready(spec) =
        registry.build(&MenuId::from(crate::menu::registry::MENU_RESEARCH), &ctx)
    else {
        panic!("expected research menu");
    };
    // The stale profile's lanes must NOT be shown as the active profile's —
    // otherwise selecting one would stage `rm` against a lane not in `coding`.
    assert!(
        spec.items
            .iter()
            .all(|item| !item.id.starts_with("research.lane.")),
        "stale-profile lanes must not be listed"
    );
    assert!(
        spec.items.iter().any(|item| item.id == "research.stale"),
        "a refresh-to-load hint is shown instead"
    );
    // Refresh still targets the ACTIVE profile, so it loads coding's lanes.
    let refresh = spec
        .items
        .iter()
        .find(|item| item.id == "research.refresh")
        .expect("refresh row present");
    let AppUiCommand::ProfileSubProvidersList(params) = appui_command(&refresh.action) else {
        panic!("expected list command");
    };
    assert_eq!(params.profile_id.as_deref(), Some("coding"));
}

#[test]
fn research_menu_hides_lanes_when_active_profile_unresolved() {
    // No active profile resolvable (pre-bootstrap). Even though a cache is
    // present, lanes must be withheld — showing them would let a removal
    // target the server's default profile, not the intended one.
    let registry = core_menu_registry();
    let capabilities = CapabilitySet::from_methods([
        crate::model::APPUI_METHOD_PROFILE_SUB_PROVIDERS_LIST,
        crate::model::APPUI_METHOD_PROFILE_SUB_PROVIDERS_REMOVE,
    ]);
    let lanes = crate::model::SubProvidersListResult {
        profile_id: Some("coding".into()),
        sub_providers: vec![research_lane("cheap")],
        runtime_policy_stamp: None,
    };
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            current_profile: None,
            sub_providers_state: Some(&lanes),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };
    let MenuBuildResult::Ready(spec) =
        registry.build(&MenuId::from(crate::menu::registry::MENU_RESEARCH), &ctx)
    else {
        panic!("expected research menu");
    };
    assert!(
        spec.items
            .iter()
            .all(|item| !item.id.starts_with("research.lane.")),
        "no removable lane rows when the active profile is unresolved"
    );
    assert!(spec.items.iter().any(|item| item.id == "research.stale"));
}

#[test]
fn research_remove_confirm_targets_the_captured_profile_not_the_active_one() {
    let registry = core_menu_registry();
    let capabilities =
        CapabilitySet::from_methods([crate::model::APPUI_METHOD_PROFILE_SUB_PROVIDERS_REMOVE]);
    let onboarding = crate::model::OnboardingWizardState {
        pending_research_lane_removal: Some(crate::model::ResearchLaneRemoval {
            profile_id: Some("coding".into()),
            key: "cheap".into(),
        }),
        ..crate::model::OnboardingWizardState::default()
    };
    // The active profile has since flipped to "writing"; the confirm must
    // still delete from the CAPTURED "coding" (the profile whose lane the
    // user selected), never the now-active profile.
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            current_profile: Some("writing"),
            onboarding: Some(&onboarding),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };
    let MenuBuildResult::Ready(spec) = registry.build(
        &MenuId::from(crate::menu::registry::MENU_RESEARCH_REMOVE_CONFIRM),
        &ctx,
    ) else {
        panic!("expected research remove confirm menu");
    };
    let yes = spec
        .items
        .iter()
        .find(|item| item.id == "research.remove.yes")
        .expect("confirm Yes row present");
    let AppUiCommand::ProfileSubProvidersRemove(params) = appui_command(&yes.action) else {
        panic!("expected a remove command");
    };
    assert_eq!(params.profile_id.as_deref(), Some("coding"));
    assert_eq!(params.key, "cheap");

    // With nothing staged, the confirm menu is Unavailable (no accidental
    // empty confirm).
    let empty = crate::model::OnboardingWizardState::default();
    let empty_ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            onboarding: Some(&empty),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };
    assert!(matches!(
        registry.build(
            &MenuId::from(crate::menu::registry::MENU_RESEARCH_REMOVE_CONFIRM),
            &empty_ctx,
        ),
        MenuBuildResult::Unavailable(_)
    ));
}

/// #324: the Ctrl+S/Alt+S popup lists open sessions — the focused row is
/// informational, background rows switch via the resume path and carry
/// the live `✻` / unread `(n)` annotations.
#[test]
fn sessions_popup_lists_chips_and_switches_background_rows() {
    let registry = core_menu_registry();
    let capabilities = CapabilitySet::from_methods(["session/hydrate"]);
    let chips = vec![
        crate::model::SessionChipView {
            session_id: octos_core::SessionKey("local:a".into()),
            title: "api-work".into(),
            focused: true,
            live: false,
            unread: 0,
            blocked: false,
            is_peer: false,
            activity: None,
        },
        crate::model::SessionChipView {
            session_id: octos_core::SessionKey("local:b".into()),
            title: "octos-web".into(),
            focused: false,
            live: true,
            unread: 3,
            blocked: false,
            is_peer: true,
            activity: Some("now analyzing the bus module".into()),
        },
    ];
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            session_chips: chips,
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };
    let MenuBuildResult::Ready(spec) =
        registry.build(&MenuId::from(crate::menu::registry::MENU_SESSIONS), &ctx)
    else {
        panic!("expected sessions menu");
    };
    let focused = spec
        .items
        .iter()
        .find(|item| item.id == "sessions.row.0")
        .expect("focused row");
    assert!(
        focused.disabled_reason.is_some(),
        "focused row is informational"
    );
    let bg = spec
        .items
        .iter()
        .find(|item| item.id == "sessions.row.1")
        .expect("background row");
    assert!(bg.label.contains("✻"), "live badge shown: {}", bg.label);
    assert!(bg.label.contains("(3)"), "unread badge shown: {}", bg.label);
    // The focused main window is marked ⌂, the peer row ↳, so a user inside
    // a peer can tell which row is the parent to return to.
    assert!(
        focused.label.contains("⌂"),
        "main marked: {}",
        focused.label
    );
    assert!(bg.label.contains("↳"), "peer marked: {}", bg.label);
    assert!(matches!(
        &bg.action,
        MenuAction::Local(crate::menu::types::LocalAction::ResumeSession(id))
            if id == "local:b"
    ));
}

fn snapshot_row(id: &str, label: &str) -> crate::model::SnapshotInfoView {
    crate::model::SnapshotInfoView {
        id: id.into(),
        label: label.into(),
        timestamp_unix: chrono::Utc::now().timestamp() - 120,
    }
}

#[test]
fn undo_menu_lists_active_session_snapshots_and_captures_restore() {
    let registry = core_menu_registry();
    let capabilities = CapabilitySet::from_methods([
        crate::model::APPUI_METHOD_SNAPSHOT_LIST,
        crate::model::APPUI_METHOD_SNAPSHOT_RESTORE,
    ]);
    let session = octos_core::SessionKey("local:test".into());
    let snapshots = crate::model::SnapshotListResult {
        session_id: Some(session.clone()),
        enabled: true,
        available: true,
        snapshots: vec![snapshot_row("deadbeefcafe", "edit_file batch")],
        restored: None,
    };
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            selected_session_id: Some(&session),
            snapshots_state: Some(&snapshots),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };
    let MenuBuildResult::Ready(spec) =
        registry.build(&MenuId::from(crate::menu::registry::MENU_UNDO), &ctx)
    else {
        panic!("expected undo menu");
    };
    let row = spec
        .items
        .iter()
        .find(|item| item.id == "undo.snap.0")
        .expect("snapshot row listed");
    let MenuAction::Local(crate::menu::types::LocalAction::RequestRestoreSnapshot(request)) =
        &row.action
    else {
        panic!("expected RequestRestoreSnapshot, got {:?}", row.action);
    };
    // Captured at BUILD time: the displayed session + the exact snapshot.
    assert_eq!(request.session_id, session);
    assert_eq!(request.snapshot_id, "deadbeefcafe");
}

#[test]
fn undo_menu_hides_snapshots_from_a_different_session() {
    let registry = core_menu_registry();
    let capabilities = CapabilitySet::from_methods([
        crate::model::APPUI_METHOD_SNAPSHOT_LIST,
        crate::model::APPUI_METHOD_SNAPSHOT_RESTORE,
    ]);
    let active = octos_core::SessionKey("local:active".into());
    let stale = crate::model::SnapshotListResult {
        session_id: Some(octos_core::SessionKey("local:other".into())),
        enabled: true,
        available: true,
        snapshots: vec![snapshot_row("deadbeefcafe", "other session's edit")],
        restored: None,
    };
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            selected_session_id: Some(&active),
            snapshots_state: Some(&stale),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };
    let MenuBuildResult::Ready(spec) =
        registry.build(&MenuId::from(crate::menu::registry::MENU_UNDO), &ctx)
    else {
        panic!("expected undo menu");
    };
    assert!(
        spec.items
            .iter()
            .all(|item| !item.id.starts_with("undo.snap.")),
        "another session's snapshots must not be restorable here"
    );
    assert!(spec.items.iter().any(|item| item.id == "undo.stale"));
}

#[test]
fn undo_confirm_targets_the_captured_session_and_snapshot() {
    let registry = core_menu_registry();
    let capabilities = CapabilitySet::from_methods([crate::model::APPUI_METHOD_SNAPSHOT_RESTORE]);
    let onboarding = crate::model::OnboardingWizardState {
        pending_snapshot_restore: Some(crate::model::SnapshotRestoreRequest {
            session_id: octos_core::SessionKey("local:captured".into()),
            snapshot_id: "deadbeefcafe".into(),
            label: "deadbeef · edit · 2m".into(),
        }),
        ..crate::model::OnboardingWizardState::default()
    };
    // The active session has since changed — the confirm must still
    // target the CAPTURED session, never the current one.
    let active = octos_core::SessionKey("local:now-active".into());
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            selected_session_id: Some(&active),
            onboarding: Some(&onboarding),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };
    let MenuBuildResult::Ready(spec) = registry.build(
        &MenuId::from(crate::menu::registry::MENU_UNDO_CONFIRM),
        &ctx,
    ) else {
        panic!("expected undo confirm menu");
    };
    let yes = spec
        .items
        .iter()
        .find(|item| item.id == "undo.confirm.yes")
        .expect("Yes row");
    let AppUiCommand::SnapshotRestore(params) = appui_command(&yes.action) else {
        panic!("expected SnapshotRestore");
    };
    assert_eq!(params.session_id.0, "local:captured");
    assert_eq!(params.snapshot_id, "deadbeefcafe");
}

/// `/model` absorbed the add-model flow: a trailing "Add a model…" row
/// opens the staged family→model→route chain (same entry the wizard's
/// collapsed row uses).
#[test]
fn model_menu_offers_add_model_entry() {
    let registry = core_menu_registry();
    let capabilities =
        CapabilitySet::from_methods([APPUI_METHOD_MODEL_LIST, APPUI_METHOD_PROFILE_LLM_CATALOG]);
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            current_profile: Some("coding"),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };
    let MenuBuildResult::Ready(spec) = registry.build(&MenuId::from(MENU_MODEL), &ctx) else {
        panic!("expected model menu");
    };
    let add_row = spec
        .items
        .iter()
        .find(|item| item.id == "model.add")
        .expect("model menu carries the add-model entry");
    assert!(matches!(
        &add_row.action,
        MenuAction::OpenMenu(id)
            if id.as_str() == crate::menu::registry::MENU_ONBOARD_FAMILY
    ));
    assert_eq!(add_row.disabled_reason, None);

    // Without the catalog capability the row stays visible but disabled
    // with a reason (capability-stripped servers).
    let capabilities = CapabilitySet::from_methods([APPUI_METHOD_MODEL_LIST]);
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            current_profile: Some("coding"),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };
    let MenuBuildResult::Ready(spec) = registry.build(&MenuId::from(MENU_MODEL), &ctx) else {
        panic!("expected model menu");
    };
    let add_row = spec
        .items
        .iter()
        .find(|item| item.id == "model.add")
        .expect("add-model entry present");
    assert!(add_row.disabled_reason.is_some());
}

#[test]
fn model_menu_displays_only_mocked_server_returned_models() {
    let registry = core_menu_registry();
    let capabilities =
        CapabilitySet::from_methods([APPUI_METHOD_MODEL_LIST, APPUI_METHOD_MODEL_SELECT]);
    let session_id = SessionKey("local:test".into());
    let catalog = SessionModelCatalog {
        session_id: session_id.clone(),
        models: vec![ModelStatus {
            model: "server-only-model".into(),
            provider: "server-provider".into(),
            title: Some("Server Only".into()),
            family: Some("server-family".into()),
            route: Some("server-route".into()),
            selected: false,
            available: Some(true),
            queue_mode: None,
            qoe_policy: None,
        }],
    };
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            selected_session_id: Some(&session_id),
            model_catalog: Some(&catalog),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };

    let MenuBuildResult::Ready(spec) = registry.build(&MenuId::from(MENU_MODEL), &ctx) else {
        panic!("expected model menu");
    };
    let labels = spec
        .items
        .iter()
        .map(|item| item.label.as_str())
        .collect::<Vec<_>>();
    assert!(labels.contains(&"Server Only"));
    assert!(!labels.contains(&"DeepSeek V4 Pro"));
    assert!(!labels.contains(&"Mock Coding"));
}

#[test]
fn mcp_menu_renders_cached_server_statuses_from_appui() {
    let registry = core_menu_registry();
    let capabilities = CapabilitySet::from_methods([AppUiActionKind::McpStatusList.method()]);
    let session_id = SessionKey("local:test".into());
    let catalog = SessionMcpCatalog {
        session_id: session_id.clone(),
        servers: vec![
            McpStatus {
                server: "github".into(),
                status: "connected".into(),
                transport: Some("stdio".into()),
                endpoint: None,
                tool_count: Some(8),
                detail: Some("ready".into()),
                last_error: None,
            },
            McpStatus {
                server: "playwright".into(),
                status: "failed".into(),
                transport: Some("stdio".into()),
                endpoint: None,
                tool_count: Some(0),
                detail: None,
                last_error: Some("not installed".into()),
            },
        ],
    };
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            selected_session_id: Some(&session_id),
            mcp_catalog: Some(&catalog),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };

    let MenuBuildResult::Ready(spec) = registry.build(&MenuId::from(MENU_MCP), &ctx) else {
        panic!("expected MCP menu");
    };
    assert!(matches!(
        &spec
            .items
            .iter()
            .find(|item| item.id == "mcp.refresh")
            .expect("refresh item")
            .action,
        MenuAction::SendAppUi(command) if matches!(command.as_ref(), AppUiCommand::ListMcpStatus(_))
    ));
    let failed = spec
        .items
        .iter()
        .find(|item| item.label == "playwright")
        .expect("failed server");
    assert!(failed.state.destructive);
    assert!(
        failed
            .description
            .as_deref()
            .is_some_and(|description| description.contains("not installed"))
    );
}

#[test]
fn mcp_menu_prefers_config_truth_and_gates_mutations() {
    let registry = core_menu_registry();
    let capabilities = CapabilitySet::from_methods([
        APPUI_METHOD_MCP_CONFIG_LIST,
        APPUI_METHOD_MCP_CONFIG_SET_ENABLED,
    ]);
    let session_id = SessionKey("local:test".into());
    let config = McpConfigListResult {
        session_id: Some(session_id.clone()),
        profile_id: Some("coding".into()),
        servers: vec![McpConfigEntry {
            name: "github".into(),
            enabled: true,
            transport: Some("stdio".into()),
            command: Some("mcp-github".into()),
            tool_count: Some(8),
            ..McpConfigEntry::default()
        }],
    };
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            selected_session_id: Some(&session_id),
            current_profile: Some("coding"),
            mcp_config_catalog: Some(&config),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };

    let MenuBuildResult::Ready(spec) = registry.build(&MenuId::from(MENU_MCP), &ctx) else {
        panic!("expected MCP menu");
    };
    let toggle = spec
        .items
        .iter()
        .find(|item| item.id == "mcp.server.github.toggle")
        .expect("toggle item");
    let AppUiCommand::SetMcpConfigEnabled(params) = appui_command(&toggle.action) else {
        panic!("toggle should call Octos UI set_enabled");
    };
    assert_eq!(params.server, "github");
    assert!(!params.enabled);
    assert!(toggle.disabled_reason.is_none());

    let test = spec
        .items
        .iter()
        .find(|item| item.id == "mcp.server.github.test")
        .expect("test item");
    assert!(
        test.disabled_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("mcp/config/test"))
    );
}

#[test]
fn tool_settings_menu_renders_configured_tools_and_gates_actions() {
    let registry = core_menu_registry();
    let capabilities = CapabilitySet::from_methods([
        APPUI_METHOD_TOOL_CONFIG_LIST,
        APPUI_METHOD_TOOL_CONFIG_SET_ENABLED,
        APPUI_METHOD_TOOL_CONFIG_TEST,
    ]);
    let session_id = SessionKey("local:test".into());
    let config = ToolConfigListResult {
        session_id: Some(session_id.clone()),
        profile_id: Some("coding".into()),
        policy_id: Some("coding-tools".into()),
        tools: vec![ToolConfigEntry {
            tool: "web_fetch".into(),
            title: Some("Web Fetch".into()),
            enabled: false,
            visible: true,
            source: Some("platform".into()),
            risk: Some("medium".into()),
            ..ToolConfigEntry::default()
        }],
    };
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            selected_session_id: Some(&session_id),
            current_profile: Some("coding"),
            tool_config_catalog: Some(&config),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };

    let MenuBuildResult::Ready(spec) = registry.build(&MenuId::from(MENU_TOOL_SETTINGS), &ctx)
    else {
        panic!("expected tool settings menu");
    };
    let toggle = spec
        .items
        .iter()
        .find(|item| item.id == "tools.tool.web_fetch.toggle")
        .expect("tool toggle");
    let AppUiCommand::SetToolConfigEnabled(params) = appui_command(&toggle.action) else {
        panic!("toggle should call Octos UI set_enabled");
    };
    assert_eq!(params.tool, "web_fetch");
    assert!(params.enabled);
    assert!(toggle.disabled_reason.is_none());

    let delete = spec
        .items
        .iter()
        .find(|item| item.id == "tools.tool.web_fetch.delete")
        .expect("delete item");
    assert!(
        delete
            .disabled_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("tool/config/delete"))
    );
}

#[test]
fn tool_settings_menu_surfaces_coding_tool_contract_gaps() {
    let registry = core_menu_registry();
    let capabilities = CapabilitySet::from_methods([APPUI_METHOD_TOOL_STATUS_LIST]);
    let session_id = SessionKey("local:test".into());
    let catalog = SessionToolCatalog {
        session_id: session_id.clone(),
        policy_id: Some("coding-v3".into()),
        coding_tool_contract: Some(CodingToolContract {
            id: "codex-compatible-coding-v1".into(),
            version: "1".into(),
            feature: "coding.tool_contract.v1".into(),
            status: "incomplete".into(),
            required_tool_names: vec!["apply_patch".into(), "exec_command".into()],
            required_tools: vec![CodingToolContractTool {
                name: "exec_command".into(),
                category: "runtime".into(),
                aliases: vec!["shell".into()],
                capability: "coding.exec_session.v1".into(),
                policy: "approval_gated".into(),
                status: "missing".into(),
                backend_tool: None,
                detail: Some("exec sessions are backend blocked".into()),
            }],
            missing_required_tools: vec!["exec_command".into()],
            policy: Some(CodingToolContractPolicy {
                tool_policy_id: Some("coding-v3".into()),
                sandbox_mode: Some("workspace-write".into()),
                approval_policy: Some("on-request".into()),
            }),
        }),
        tools: vec![ToolStatus {
            tool: "apply_patch".into(),
            title: Some("Apply Patch".into()),
            source: Some("platform".into()),
            enabled: true,
            visible: true,
            tags: vec!["edit".into()],
            risk: Some("medium".into()),
            policy_id: Some("coding-v3".into()),
            denial: None,
        }],
    };
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            selected_session_id: Some(&session_id),
            tool_catalog: Some(&catalog),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };

    let MenuBuildResult::Ready(spec) = registry.build(&MenuId::from(MENU_TOOL_SETTINGS), &ctx)
    else {
        panic!("expected tool settings menu");
    };

    let contract = spec
        .items
        .iter()
        .find(|item| item.id == "tools.contract")
        .expect("contract item");
    assert_eq!(contract.state.required_valid, Some(false));
    assert!(
        contract
            .description
            .as_deref()
            .is_some_and(|description| description.contains("coding.tool_contract.v1"))
    );

    let missing = spec
        .items
        .iter()
        .find(|item| item.id == "tools.contract.missing.exec_command")
        .expect("missing P0 item");
    assert!(missing.state.destructive);
    assert!(
        missing
            .description
            .as_deref()
            .is_some_and(|description| description.contains("exec sessions are backend blocked"))
    );

    let MenuPreview::KeyValues { rows, .. } = spec.preview.expect("tool preview") else {
        panic!("expected key/value preview");
    };
    assert!(
        rows.iter()
            .any(|row| row.label == "missing P0" && row.value == "exec_command")
    );
    assert!(rows.iter().any(|row| {
        row.label == "contract policy" && row.value.contains("sandbox workspace-write")
    }));
}

#[test]
fn skills_menu_renders_cached_installed_and_registry_actions() {
    let registry = core_menu_registry();
    let capabilities = CapabilitySet::from_methods([
        APPUI_METHOD_PROFILE_SKILLS_LIST,
        APPUI_METHOD_PROFILE_SKILLS_REGISTRY_SEARCH,
        APPUI_METHOD_PROFILE_SKILLS_INSTALL,
        APPUI_METHOD_PROFILE_SKILLS_REMOVE,
    ]);
    let installed = crate::model::ProfileSkillsListResult {
        profile_id: Some("coding".into()),
        count: 1,
        skills: vec![crate::model::ProfileSkillEntry {
            name: "deep-search".into(),
            version: Some("0.1.0".into()),
            tool_count: 1,
            source_repo: Some("octos-org/octos-hub/skills/deep-search".into()),
            installed: true,
            status: Some("installed".into()),
        }],
    };
    let registry_result = crate::model::ProfileSkillsRegistrySearchResult {
        profile_id: Some("coding".into()),
        packages: vec![crate::model::ProfileSkillRegistryPackage {
            name: "news".into(),
            description: "News skill".into(),
            repo: "octos-org/octos-hub/skills/news".into(),
            version: Some("0.2.0".into()),
            author: None,
            license: None,
            skills: vec!["news".into()],
            requires: Vec::new(),
            provides_tools: false,
            tags: vec!["news".into()],
            installed: false,
            installed_skills: Vec::new(),
        }],
    };
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            current_profile: Some("coding"),
            profile_skills: Some(&installed),
            profile_skill_registry: Some(&registry_result),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };

    let MenuBuildResult::Ready(spec) = registry.build(&MenuId::from(MENU_SKILLS), &ctx) else {
        panic!("expected skills menu");
    };

    let remove = spec
        .items
        .iter()
        .find(|item| item.id == "skills.remove.deep-search")
        .expect("remove item");
    assert!(matches!(
        &remove.action,
        MenuAction::SendAppUi(command) if matches!(command.as_ref(), AppUiCommand::ProfileSkillsRemove(_))
    ));
    assert!(remove.state.destructive);

    let install = spec
        .items
        .iter()
        .find(|item| item.id == "skills.registry.news")
        .expect("registry install item");
    let AppUiCommand::ProfileSkillsInstall(params) = appui_command(&install.action) else {
        panic!("expected profile skills install action");
    };
    assert_eq!(params.profile_id.as_deref(), Some("coding"));
    assert_eq!(params.repo, "octos-org/octos-hub/skills/news");
}

#[test]
fn permissions_menu_uses_existing_approval_scopes_command() {
    let registry = core_menu_registry();
    let capabilities = CapabilitySet::from_methods([methods::APPROVAL_SCOPES_LIST]);
    let session_id = SessionKey("local:test".into());
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            selected_session_id: Some(&session_id),
            selected_session_title: Some("test"),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };

    let result = registry.build(&MenuId::from(MENU_PERMISSIONS), &ctx);

    let MenuBuildResult::Ready(spec) = result else {
        panic!("expected permissions menu");
    };
    let Some(item) = spec
        .items
        .iter()
        .find(|item| item.id == "permissions.scopes.refresh")
    else {
        panic!("expected refresh item");
    };
    assert!(item.is_enabled());
    assert!(matches!(
        &item.action,
        MenuAction::SendAppUi(command) if matches!(command.as_ref(), AppUiCommand::ListApprovalScopes(_))
    ));
}

#[test]
fn permissions_menu_is_unavailable_without_related_capabilities() {
    let registry = core_menu_registry();
    let capabilities = CapabilitySet::from_methods([methods::TURN_INTERRUPT]);
    let session_id = SessionKey("local:test".into());
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            selected_session_id: Some(&session_id),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };

    let MenuBuildResult::Unavailable(spec) = registry.build(&MenuId::from(MENU_PERMISSIONS), &ctx)
    else {
        panic!("expected permissions unavailable");
    };
    assert!(
        spec.message
            .contains("Octos UI permission methods are not advertised")
    );
}

#[test]
fn permissions_menu_shows_codex_style_permission_modes_when_mutation_is_missing() {
    let registry = core_menu_registry();
    let capabilities = CapabilitySet::from_methods([methods::APPROVAL_SCOPES_LIST]);
    let session_id = SessionKey("local:test".into());
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            selected_session_id: Some(&session_id),
            selected_session_title: Some("test"),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };

    let result = registry.build(&MenuId::from(MENU_PERMISSIONS), &ctx);

    let MenuBuildResult::Ready(spec) = result else {
        panic!("expected permissions menu");
    };
    let labels = spec
        .items
        .iter()
        .map(|item| item.label.as_str())
        .collect::<Vec<_>>();
    assert_eq!(spec.title, "Update Model Permissions");
    assert!(labels.contains(&"Default"));
    assert!(labels.contains(&"Read Only"));
    assert!(labels.contains(&"Workspace Write"));
    assert!(labels.contains(&"Full Access"));
    assert!(labels.contains(&"Allow Network"));
    assert!(labels.contains(&"Block Network"));

    let full_access = spec
        .items
        .iter()
        .find(|item| item.id == "permissions.full_access")
        .expect("full access row");
    assert!(!full_access.is_enabled());
    assert!(
        full_access
            .disabled_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("profile/set"))
    );
}

#[test]
fn permissions_menu_sends_profile_commands_when_capability_exists() {
    let registry = core_menu_registry();
    let capabilities = CapabilitySet::from_methods([
        methods::APPROVAL_SCOPES_LIST,
        methods::PERMISSION_PROFILE_LIST,
        methods::PERMISSION_PROFILE_SET,
    ]);
    let session_id = SessionKey("local:test".into());
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            selected_session_id: Some(&session_id),
            selected_session_title: Some("test"),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };

    let MenuBuildResult::Ready(spec) = registry.build(&MenuId::from(MENU_PERMISSIONS), &ctx) else {
        panic!("expected permissions menu");
    };

    let full_access = spec
        .items
        .iter()
        .find(|item| item.id == "permissions.full_access")
        .expect("full access row");
    assert!(full_access.is_enabled());
    assert!(matches!(
        &full_access.action,
        MenuAction::SendAppUi(command) if matches!(command.as_ref(), AppUiCommand::SetPermissionProfile(_))
    ));

    let refresh = spec
        .items
        .iter()
        .find(|item| item.id == "permissions.profile.refresh")
        .expect("profile refresh row");
    assert!(refresh.is_enabled());
    assert!(matches!(
        &refresh.action,
        MenuAction::SendAppUi(command) if matches!(command.as_ref(), AppUiCommand::ListPermissionProfiles(_))
    ));
}

#[test]
fn permissions_menu_marks_known_permission_profile_state() {
    let registry = core_menu_registry();
    let capabilities = CapabilitySet::from_methods([
        methods::PERMISSION_PROFILE_LIST,
        methods::PERMISSION_PROFILE_SET,
    ]);
    let session_id = SessionKey("local:test".into());
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            selected_session_id: Some(&session_id),
            permission_profile: Some(PermissionProfileSelection {
                mode: PermissionProfileMode::DangerFullAccess,
                network: PermissionNetworkPolicy::Allow,
            }),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };

    let MenuBuildResult::Ready(spec) = registry.build(&MenuId::from(MENU_PERMISSIONS), &ctx) else {
        panic!("expected permissions menu");
    };

    let full_access = spec
        .items
        .iter()
        .find(|item| item.id == "permissions.full_access")
        .expect("full access row");
    assert!(full_access.state.current);

    let allow_network = spec
        .items
        .iter()
        .find(|item| item.id == "permissions.network.allow")
        .expect("allow network row");
    assert_eq!(allow_network.state.checked, Some(true));

    let block_network = spec
        .items
        .iter()
        .find(|item| item.id == "permissions.network.block")
        .expect("block network row");
    assert_eq!(block_network.state.checked, Some(false));
}

#[test]
fn permissions_menu_uses_server_approval_stamp_for_never_state() {
    let registry = core_menu_registry();
    let capabilities = CapabilitySet::from_methods([
        methods::PERMISSION_PROFILE_LIST,
        methods::PERMISSION_PROFILE_SET,
    ]);
    let session_id = SessionKey("local:test".into());
    let status = runtime_status(&session_id);
    let ctx = MenuContext {
        availability: AvailabilityContext::protocol(&capabilities),
        app: MenuAppSnapshot {
            selected_session_id: Some(&session_id),
            permission_profile: Some(PermissionProfileSelection {
                mode: PermissionProfileMode::WorkspaceWrite,
                network: PermissionNetworkPolicy::Deny,
            }),
            runtime_status: Some(&status),
            ..MenuAppSnapshot::default()
        },
        terminal: TerminalSize::default(),
        theme_name: None,
        selected_path: &[],
    };

    let MenuBuildResult::Ready(spec) = registry.build(&MenuId::from(MENU_PERMISSIONS), &ctx) else {
        panic!("expected permissions menu");
    };

    let default = spec
        .items
        .iter()
        .find(|item| item.id == "permissions.default")
        .expect("default row");
    assert!(!default.state.current);
    let AppUiCommand::SetPermissionProfile(params) = appui_command(&default.action) else {
        panic!("expected permission profile update");
    };
    assert_eq!(params.update.approval_policy.as_deref(), Some("on-request"));

    let workspace_never = spec
        .items
        .iter()
        .find(|item| item.id == "permissions.workspace_write_never")
        .expect("workspace never row");
    assert!(workspace_never.state.current);
}

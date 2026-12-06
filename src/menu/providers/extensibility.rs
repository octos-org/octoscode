use super::*;

pub(super) fn mcp_menu(ctx: &MenuContext<'_>) -> MenuBuildResult {
    if !supports_any_method(ctx, APPUI_MCP_MENU_METHODS_ANY) {
        return MenuBuildResult::Unavailable(MenuStatusSpec {
            id: MenuId::from(MENU_MCP),
            title: t!("menu.mcp.unavailable_title").into_owned(),
            message: method_missing_reason(ctx, APPUI_METHOD_MCP_CONFIG_LIST),
            footer_hint: Some(t!("menu.footer.esc_close").into_owned()),
        });
    }

    let profile_id = ctx.app.current_profile.map(ToOwned::to_owned);
    let session_id = ctx.app.selected_session_id.cloned();
    let mut items = Vec::new();

    items.push(
        MenuItem::new(
            "mcp.config.refresh",
            t!("menu.mcp.item.config_refresh.label"),
            MenuAction::send_appui(AppUiCommand::ListMcpConfig(McpConfigListParams {
                session_id: session_id.clone(),
                profile_id: profile_id.clone(),
                include_disabled: true,
            })),
        )
        .with_description(t!("menu.protocol.uses_method", method = "mcp/config/list"))
        .maybe_disabled(action_missing_reason(ctx, APPUI_METHOD_MCP_CONFIG_LIST)),
    );

    if let Some(session_id) = session_id.clone() {
        items.push(
            MenuItem::new(
                "mcp.refresh",
                t!("menu.mcp.item.status_refresh.label"),
                MenuAction::send_appui(AppUiCommand::ListMcpStatus(McpStatusListParams {
                    session_id,
                    include_disabled: true,
                })),
            )
            .with_description(t!("menu.protocol.uses_method", method = "mcp/status/list"))
            .maybe_disabled(action_missing_reason(ctx, APPUI_METHOD_MCP_STATUS_LIST)),
        );
    }

    items.push(
        MenuItem::new(
            "mcp.config.upsert",
            t!("menu.mcp.item.upsert.label"),
            MenuAction::Local(LocalAction::EditComposer("/mcp upsert ".into())),
        )
        .with_description(t!(
            "menu.common.edit_as",
            command = "/mcp upsert <server> {json}"
        ))
        .maybe_disabled(mutating_action_missing_reason(
            ctx,
            APPUI_METHOD_MCP_CONFIG_UPSERT,
        )),
    );

    if let Some(config) = ctx.app.mcp_config_catalog {
        if config.servers.is_empty() {
            items.push(
                MenuItem::new(
                    "mcp.empty",
                    t!("menu.mcp.item.empty.label"),
                    MenuAction::Noop,
                )
                .disabled(t!(
                    "menu.protocol.returned_no_items",
                    method = "mcp/config/list",
                    items = t!("menu.mcp.configured_servers")
                )),
            );
        } else {
            for server in &config.servers {
                let server_name = mcp_config_server_name(server);
                let state = MenuItemState {
                    checked: Some(server.enabled),
                    destructive: server.last_error.is_some(),
                    ..MenuItemState::default()
                };
                items.push(
                    MenuItem::new(
                        format!("mcp.server.{server_name}.toggle"),
                        mcp_config_label(server),
                        MenuAction::send_appui(AppUiCommand::SetMcpConfigEnabled(
                            McpConfigSetEnabledParams {
                                profile_id: profile_id.clone(),
                                server: server_name.clone(),
                                enabled: !server.enabled,
                            },
                        )),
                    )
                    .with_description(mcp_config_description(server))
                    .with_state(state)
                    .maybe_disabled(mutating_action_missing_reason(
                        ctx,
                        APPUI_METHOD_MCP_CONFIG_SET_ENABLED,
                    )),
                );
                items.push(
                    MenuItem::new(
                        format!("mcp.server.{server_name}.test"),
                        t!("menu.common.test_named", name = server_name).into_owned(),
                        MenuAction::send_appui(AppUiCommand::TestMcpConfig(McpConfigTestParams {
                            session_id: session_id.clone(),
                            profile_id: profile_id.clone(),
                            server: server_name.clone(),
                        })),
                    )
                    .with_description(t!("menu.protocol.uses_method", method = "mcp/config/test"))
                    .maybe_disabled(mutating_action_missing_reason(
                        ctx,
                        APPUI_METHOD_MCP_CONFIG_TEST,
                    )),
                );
                let delete_state = MenuItemState {
                    destructive: true,
                    ..MenuItemState::default()
                };
                items.push(
                    MenuItem::new(
                        format!("mcp.server.{server_name}.delete"),
                        t!("menu.common.delete_named", name = server_name).into_owned(),
                        MenuAction::send_appui(AppUiCommand::DeleteMcpConfig(
                            McpConfigDeleteParams {
                                profile_id: profile_id.clone(),
                                server: server_name,
                            },
                        )),
                    )
                    .with_description(t!(
                        "menu.protocol.uses_method",
                        method = "mcp/config/delete"
                    ))
                    .with_state(delete_state)
                    .maybe_disabled(mutating_action_missing_reason(
                        ctx,
                        APPUI_METHOD_MCP_CONFIG_DELETE,
                    )),
                );
            }
        }
    } else if let Some(catalog) = ctx.app.mcp_catalog {
        if catalog.servers.is_empty() {
            items.push(
                MenuItem::new(
                    "mcp.status.empty",
                    t!("menu.mcp.item.empty.label"),
                    MenuAction::Noop,
                )
                .disabled(t!(
                    "menu.protocol.returned_no_items",
                    method = "mcp/status/list",
                    items = t!("menu.mcp.session_servers")
                )),
            );
        } else {
            for server in &catalog.servers {
                let state = MenuItemState {
                    destructive: server.status == "failed",
                    ..MenuItemState::default()
                };
                items.push(
                    MenuItem::new(
                        format!("mcp.status.server.{}", server.server),
                        server.server.clone(),
                        MenuAction::Noop,
                    )
                    .with_description(mcp_server_description(server))
                    .with_state(state),
                );
            }
        }
    } else {
        items.push(
            MenuItem::new(
                "mcp.cached",
                t!("menu.mcp.item.cached.label"),
                MenuAction::Noop,
            )
            .disabled(t!("menu.mcp.refresh_first")),
        );
    }

    MenuBuildResult::Ready(MenuSpec {
        id: MenuId::from(MENU_MCP),
        title: t!("menu.mcp.title").into_owned(),
        subtitle: Some(t!("menu.mcp.subtitle").into_owned()),
        items,
        tabs: Vec::new(),
        searchable: true,
        search_placeholder: Some(t!("menu.mcp.search").into_owned()),
        footer_hint: Some(t!("menu.footer.enter_run_esc_close").into_owned()),
        preview: Some(MenuPreview::KeyValues {
            title: Some(t!("menu.runtime_preview_title").into_owned()),
            rows: mcp_preview_rows(ctx),
        }),
        mode: MenuMode::SingleSelect,
    })
}

pub(super) fn tool_settings_menu(ctx: &MenuContext<'_>) -> MenuBuildResult {
    if !supports_any_method(ctx, APPUI_TOOL_SETTINGS_MENU_METHODS_ANY) {
        return MenuBuildResult::Unavailable(MenuStatusSpec {
            id: MenuId::from(MENU_TOOL_SETTINGS),
            title: t!("menu.tools.unavailable_title").into_owned(),
            message: method_missing_reason(ctx, APPUI_METHOD_TOOL_CONFIG_LIST),
            footer_hint: Some(t!("menu.footer.esc_close").into_owned()),
        });
    }

    let profile_id = ctx.app.current_profile.map(ToOwned::to_owned);
    let session_id = ctx.app.selected_session_id.cloned();
    let mut items = Vec::new();

    items.push(
        MenuItem::new(
            "tools.config.refresh",
            t!("menu.tools.item.config_refresh.label"),
            MenuAction::send_appui(AppUiCommand::ListToolConfig(ToolConfigListParams {
                session_id: session_id.clone(),
                profile_id: profile_id.clone(),
                include_disabled: true,
            })),
        )
        .with_description(t!("menu.protocol.uses_method", method = "tool/config/list"))
        .maybe_disabled(action_missing_reason(ctx, APPUI_METHOD_TOOL_CONFIG_LIST)),
    );

    if let Some(session_id) = session_id.clone() {
        items.push(
            MenuItem::new(
                "tools.status.refresh",
                t!("menu.tools.item.status_refresh.label"),
                MenuAction::send_appui(AppUiCommand::ListToolStatus(ToolStatusListParams {
                    session_id,
                    include_denied: true,
                })),
            )
            .with_description(t!("menu.protocol.uses_method", method = "tool/status/list"))
            .maybe_disabled(action_missing_reason(ctx, APPUI_METHOD_TOOL_STATUS_LIST)),
        );
    }

    items.push(
        MenuItem::new(
            "tools.config.upsert",
            t!("menu.tools.item.upsert.label"),
            MenuAction::Local(LocalAction::EditComposer("/tools upsert ".into())),
        )
        .with_description(t!(
            "menu.common.edit_as",
            command = "/tools upsert <tool> {json}"
        ))
        .maybe_disabled(mutating_action_missing_reason(
            ctx,
            APPUI_METHOD_TOOL_CONFIG_UPSERT,
        )),
    );

    if let Some(contract) = ctx
        .app
        .tool_catalog
        .and_then(|catalog| catalog.coding_tool_contract.as_ref())
    {
        let ready = coding_contract_is_ready(contract);
        items.push(
            MenuItem::new(
                "tools.contract",
                t!("menu.tools.item.contract.label"),
                MenuAction::Noop,
            )
            .with_description(coding_contract_description(contract))
            .with_state(MenuItemState {
                required_valid: Some(ready),
                ..MenuItemState::default()
            }),
        );
        for tool_name in &contract.missing_required_tools {
            let state = MenuItemState {
                required_valid: Some(false),
                destructive: true,
                ..MenuItemState::default()
            };
            items.push(
                MenuItem::new(
                    format!("tools.contract.missing.{tool_name}"),
                    format!(
                        "{}: {tool_name}",
                        t!("menu.tools.item.contract_missing.prefix")
                    ),
                    MenuAction::Noop,
                )
                .with_description(coding_contract_missing_tool_description(
                    contract, tool_name,
                ))
                .with_state(state),
            );
        }
    }

    if let Some(config) = ctx.app.tool_config_catalog {
        if config.tools.is_empty() {
            items.push(
                MenuItem::new(
                    "tools.empty",
                    t!("menu.tools.item.empty.label"),
                    MenuAction::Noop,
                )
                .disabled(t!(
                    "menu.protocol.returned_no_items",
                    method = "tool/config/list",
                    items = t!("menu.tools.configured_tools")
                )),
            );
        } else {
            for tool in &config.tools {
                let tool_name = tool_config_name(tool);
                let state = MenuItemState {
                    checked: Some(tool.enabled),
                    destructive: tool.risk.as_deref() == Some("high"),
                    ..MenuItemState::default()
                };
                items.push(
                    MenuItem::new(
                        format!("tools.tool.{tool_name}.toggle"),
                        tool_config_label(tool),
                        MenuAction::send_appui(AppUiCommand::SetToolConfigEnabled(
                            ToolConfigSetEnabledParams {
                                profile_id: profile_id.clone(),
                                tool: tool_name.clone(),
                                enabled: !tool.enabled,
                            },
                        )),
                    )
                    .with_description(tool_config_description(tool))
                    .with_state(state)
                    .maybe_disabled(mutating_action_missing_reason(
                        ctx,
                        APPUI_METHOD_TOOL_CONFIG_SET_ENABLED,
                    )),
                );
                items.push(
                    MenuItem::new(
                        format!("tools.tool.{tool_name}.test"),
                        t!("menu.common.test_named", name = tool_name).into_owned(),
                        MenuAction::send_appui(AppUiCommand::TestToolConfig(
                            ToolConfigTestParams {
                                session_id: session_id.clone(),
                                profile_id: profile_id.clone(),
                                tool: tool_name.clone(),
                            },
                        )),
                    )
                    .with_description(t!("menu.protocol.uses_method", method = "tool/config/test"))
                    .maybe_disabled(mutating_action_missing_reason(
                        ctx,
                        APPUI_METHOD_TOOL_CONFIG_TEST,
                    )),
                );
                let delete_state = MenuItemState {
                    destructive: true,
                    ..MenuItemState::default()
                };
                items.push(
                    MenuItem::new(
                        format!("tools.tool.{tool_name}.delete"),
                        t!("menu.common.delete_named", name = tool_name).into_owned(),
                        MenuAction::send_appui(AppUiCommand::DeleteToolConfig(
                            ToolConfigDeleteParams {
                                profile_id: profile_id.clone(),
                                tool: tool_name,
                            },
                        )),
                    )
                    .with_description(t!(
                        "menu.protocol.uses_method",
                        method = "tool/config/delete"
                    ))
                    .with_state(delete_state)
                    .maybe_disabled(mutating_action_missing_reason(
                        ctx,
                        APPUI_METHOD_TOOL_CONFIG_DELETE,
                    )),
                );
            }
        }
    } else if let Some(catalog) = ctx.app.tool_catalog {
        if catalog.tools.is_empty() {
            items.push(
                MenuItem::new(
                    "tools.status.empty",
                    t!("menu.tools.item.status_empty.label"),
                    MenuAction::Noop,
                )
                .disabled(t!(
                    "menu.protocol.returned_no_items",
                    method = "tool/status/list",
                    items = t!("menu.tools.session_tools")
                )),
            );
        } else {
            for tool in &catalog.tools {
                let state = MenuItemState {
                    checked: Some(tool.enabled),
                    destructive: tool.denial.is_some(),
                    ..MenuItemState::default()
                };
                items.push(
                    MenuItem::new(
                        format!("tools.status.{}", tool.tool),
                        tool.title.clone().unwrap_or_else(|| tool.tool.clone()),
                        MenuAction::Noop,
                    )
                    .with_description(tool_status_description(tool))
                    .with_state(state),
                );
            }
        }
    } else {
        items.push(
            MenuItem::new(
                "tools.cached",
                t!("menu.tools.item.cached.label"),
                MenuAction::Noop,
            )
            .disabled(t!("menu.tools.refresh_first")),
        );
    }

    MenuBuildResult::Ready(MenuSpec {
        id: MenuId::from(MENU_TOOL_SETTINGS),
        title: t!("menu.tools.title").into_owned(),
        subtitle: Some(t!("menu.tools.subtitle").into_owned()),
        items,
        tabs: Vec::new(),
        searchable: true,
        search_placeholder: Some(t!("menu.tools.search").into_owned()),
        footer_hint: Some(t!("menu.footer.enter_run_esc_close").into_owned()),
        preview: Some(MenuPreview::KeyValues {
            title: Some(t!("menu.runtime_preview_title").into_owned()),
            rows: tool_settings_preview_rows(ctx),
        }),
        mode: MenuMode::SingleSelect,
    })
}

pub(super) fn skills_menu(ctx: &MenuContext<'_>) -> MenuBuildResult {
    if !supports_any_method(
        ctx,
        &[
            APPUI_METHOD_PROFILE_SKILLS_LIST,
            APPUI_METHOD_PROFILE_SKILLS_REGISTRY_SEARCH,
            APPUI_METHOD_PROFILE_SKILLS_INSTALL,
            APPUI_METHOD_PROFILE_SKILLS_REMOVE,
        ],
    ) {
        return MenuBuildResult::Unavailable(MenuStatusSpec {
            id: MenuId::from(MENU_SKILLS),
            title: t!("menu.skills.unavailable_title").into_owned(),
            message: method_missing_reason(ctx, APPUI_METHOD_PROFILE_SKILLS_LIST),
            footer_hint: Some(t!("menu.footer.esc_close").into_owned()),
        });
    }

    let profile_id = ctx.app.current_profile.map(ToOwned::to_owned);
    let mut items = vec![
        MenuItem::new(
            "skills.refresh",
            t!("menu.skills.item.refresh.label"),
            MenuAction::send_appui(AppUiCommand::ProfileSkillsList(ProfileSkillsListParams {
                profile_id: profile_id.clone(),
            })),
        )
        .with_description(t!(
            "menu.protocol.uses_method",
            method = "profile/skills/list"
        ))
        .maybe_disabled(action_missing_reason(ctx, APPUI_METHOD_PROFILE_SKILLS_LIST)),
        MenuItem::new(
            "skills.search",
            t!("menu.skills.item.search.label"),
            MenuAction::Local(LocalAction::EditComposer("/skills search ".into())),
        )
        .with_description(t!("menu.skills.item.search.desc"))
        .maybe_disabled(action_missing_reason(
            ctx,
            APPUI_METHOD_PROFILE_SKILLS_REGISTRY_SEARCH,
        )),
        MenuItem::new(
            "skills.install",
            t!("menu.skills.item.install.label"),
            MenuAction::Local(LocalAction::EditComposer("/skills install ".into())),
        )
        .with_description(t!("menu.skills.item.install.desc"))
        .maybe_disabled(mutating_action_missing_reason(
            ctx,
            APPUI_METHOD_PROFILE_SKILLS_INSTALL,
        )),
    ];

    if let Some(skills) = ctx.app.profile_skills {
        if skills.skills.is_empty() {
            items.push(
                MenuItem::new(
                    "skills.none",
                    t!("menu.skills.item.none.label"),
                    MenuAction::Noop,
                )
                .disabled(t!(
                    "menu.protocol.returned_no_items",
                    method = "profile/skills/list",
                    items = t!("menu.skills.installed_skills")
                )),
            );
        } else {
            for skill in &skills.skills {
                let state = MenuItemState {
                    destructive: true,
                    ..MenuItemState::default()
                };
                items.push(
                    MenuItem::new(
                        format!("skills.remove.{}", skill.name),
                        format!("{} {}", t!("menu.skills.item.remove.prefix"), skill.name),
                        MenuAction::send_appui(AppUiCommand::ProfileSkillsRemove(
                            ProfileSkillsRemoveParams {
                                profile_id: profile_id.clone(),
                                name: skill.name.clone(),
                            },
                        )),
                    )
                    .with_description(installed_skill_description(skill))
                    .with_state(state)
                    .maybe_disabled(mutating_action_missing_reason(
                        ctx,
                        APPUI_METHOD_PROFILE_SKILLS_REMOVE,
                    )),
                );
            }
        }
    } else {
        items.push(
            MenuItem::new(
                "skills.cache.empty",
                t!("menu.skills.item.cache_empty.label"),
                MenuAction::Noop,
            )
            .disabled(t!("menu.skills.refresh_first")),
        );
    }

    if let Some(registry) = ctx.app.profile_skill_registry {
        for package in &registry.packages {
            let state = MenuItemState {
                checked: package.installed.then_some(true),
                ..MenuItemState::default()
            };
            items.push(
                MenuItem::new(
                    format!("skills.registry.{}", package.name),
                    format!("{} {}", t!("menu.skills.item.install.prefix"), package.name),
                    MenuAction::send_appui(AppUiCommand::ProfileSkillsInstall(
                        ProfileSkillsInstallParams {
                            profile_id: profile_id.clone(),
                            repo: package.repo.clone(),
                            branch: None,
                            force: false,
                        },
                    )),
                )
                .with_description(registry_package_description(package))
                .with_state(state)
                .maybe_disabled(mutating_action_missing_reason(
                    ctx,
                    APPUI_METHOD_PROFILE_SKILLS_INSTALL,
                )),
            );
        }
    }

    MenuBuildResult::Ready(MenuSpec {
        id: MenuId::from(MENU_SKILLS),
        title: t!("menu.skills.title").into_owned(),
        subtitle: Some(t!("menu.skills.subtitle").into_owned()),
        items,
        tabs: Vec::new(),
        searchable: true,
        search_placeholder: Some(t!("menu.skills.search").into_owned()),
        footer_hint: Some(t!("menu.footer.enter_run_esc_close").into_owned()),
        preview: Some(MenuPreview::KeyValues {
            title: Some(t!("menu.skills.preview_title").into_owned()),
            rows: vec![
                MenuPreviewRow {
                    label: "profile".into(),
                    value: profile_id.unwrap_or_else(|| "backend default".into()),
                },
                MenuPreviewRow {
                    label: "installed".into(),
                    value: ctx
                        .app
                        .profile_skills
                        .map(|skills| skills.skills.len().to_string())
                        .unwrap_or_else(|| "not loaded".into()),
                },
                MenuPreviewRow {
                    label: "registry".into(),
                    value: ctx
                        .app
                        .profile_skill_registry
                        .map(|registry| registry.packages.len().to_string())
                        .unwrap_or_else(|| "not searched".into()),
                },
            ],
        }),
        mode: MenuMode::SingleSelect,
    })
}

pub(super) fn permissions_menu(ctx: &MenuContext<'_>) -> MenuBuildResult {
    let Some(session_id) = ctx.app.selected_session_id.cloned() else {
        return MenuBuildResult::Unavailable(MenuStatusSpec {
            id: MenuId::from(MENU_PERMISSIONS),
            title: t!("menu.permissions.unavailable_title").into_owned(),
            message: t!("menu.permissions.unavailable_no_session").into_owned(),
            footer_hint: Some(t!("menu.footer.esc_close").into_owned()),
        });
    };

    if !supports_any_permission_method(ctx) {
        return MenuBuildResult::Unavailable(MenuStatusSpec {
            id: MenuId::from(MENU_PERMISSIONS),
            title: t!("menu.permissions.unavailable_title").into_owned(),
            message: permission_menu_missing_reason(ctx),
            footer_hint: Some(t!("menu.footer.esc_close").into_owned()),
        });
    }

    let mut items = permission_profile_items(ctx, session_id.clone());
    items.extend(permission_network_items(ctx, session_id.clone()));
    items.push(approval_scopes_refresh_item(ctx, session_id.clone()));
    items.push(approval_scopes_clear_item(ctx));

    MenuBuildResult::Ready(MenuSpec {
        id: MenuId::from(MENU_PERMISSIONS),
        title: t!("menu.permissions.title").into_owned(),
        subtitle: Some(t!("menu.permissions.subtitle").into_owned()),
        items,
        tabs: Vec::new(),
        searchable: true,
        search_placeholder: Some(t!("menu.permissions.search").into_owned()),
        footer_hint: Some(t!("menu.permissions.footer").into_owned()),
        preview: Some(MenuPreview::KeyValues {
            title: Some(t!("menu.permissions.preview_title").into_owned()),
            rows: permission_preview_rows(ctx),
        }),
        mode: MenuMode::SingleSelect,
    })
}

pub(super) fn supports_any_permission_method(ctx: &MenuContext<'_>) -> bool {
    APPUI_PERMISSION_MENU_METHODS_ANY
        .iter()
        .any(|method| ctx.availability.supports_method(method))
}

pub(super) fn supports_any_method(ctx: &MenuContext<'_>, methods: &[&str]) -> bool {
    methods
        .iter()
        .any(|method| ctx.availability.supports_method(method))
}

pub(super) fn local_profile_create_supported(ctx: &MenuContext<'_>) -> bool {
    ctx.availability
        .supports_method(APPUI_METHOD_PROFILE_LOCAL_CREATE)
}

/// Phase 2: `true` when the server advertises nameable solo profiles. Selects
/// the slimmed single-prompt Profile step over the legacy name/username/email
/// screen. Backward compatible: `false` against older servers.
pub(super) fn local_profile_requested_id_supported(ctx: &MenuContext<'_>) -> bool {
    ctx.availability
        .supports_feature(crate::model::APPUI_FEATURE_PROFILE_LOCAL_CREATE_REQUESTED_ID_V1)
}

/// True when the backend advertises the optional `make_default` create field, so
/// onboarding may offer the "Make this your default brain?" toggle. Backward
/// compatible: `false` against older servers, which hides the row.
pub(super) fn local_profile_make_default_supported(ctx: &MenuContext<'_>) -> bool {
    ctx.availability
        .supports_feature(crate::model::APPUI_FEATURE_PROFILE_LOCAL_CREATE_DEFAULT_V1)
}

/// True when the backend advertises the per-project launch flow
/// (`session.workspace_cwd.v1` + `launch/resolve`), so onboarding can end at the
/// launch-instructions screen and defer session activation to launch time.
/// Backward compatible: `false` against older servers, which keep the in-wizard
/// workspace/Activate step.
pub(super) fn launch_flow_supported(ctx: &MenuContext<'_>) -> bool {
    ctx.availability
        .supports_feature(crate::model::APPUI_FEATURE_SESSION_WORKSPACE_CWD_V1)
        && ctx
            .availability
            .supports_method(crate::model::APPUI_METHOD_LAUNCH_RESOLVE)
}

pub(super) fn action_missing_reason(ctx: &MenuContext<'_>, method: &'static str) -> Option<String> {
    (!ctx.availability.supports_method(method)).then(|| method_missing_reason(ctx, method))
}

pub(super) fn mutating_action_missing_reason(
    ctx: &MenuContext<'_>,
    method: &'static str,
) -> Option<String> {
    if ctx.availability.readonly {
        Some("Read-only launch: mutating Octos UI commands are disabled".into())
    } else {
        action_missing_reason(ctx, method)
    }
}

pub(super) fn permission_menu_missing_reason(ctx: &MenuContext<'_>) -> String {
    if ctx.availability.capabilities.is_none() {
        t!("menu.availability.ui_unavailable").into_owned()
    } else if let Some((method, reason)) =
        APPUI_PERMISSION_MENU_METHODS_ANY.iter().find_map(|method| {
            ctx.availability
                .unsupported_method_reason(method)
                .map(|reason| (*method, reason))
        })
    {
        t!(
            "menu.availability.method_unsupported",
            method = method,
            reason = reason
        )
        .into_owned()
    } else {
        format!(
            "Octos UI permission methods are not advertised: {}",
            APPUI_PERMISSION_MENU_METHODS_ANY.join(", ")
        )
    }
}

pub(super) fn permission_profile_items(
    ctx: &MenuContext<'_>,
    session_id: octos_core::SessionKey,
) -> Vec<MenuItem> {
    let approval_never = permission_approval_policy_is_never(ctx);
    let mutation_reason = permission_action_disabled_reason(
        ctx,
        AppUiActionKind::PermissionProfileSet,
        "typed command missing for profile/set",
    );
    let profile_list_reason = permission_action_disabled_reason(
        ctx,
        AppUiActionKind::PermissionProfileList,
        "typed command missing for profile/list",
    );

    let mut items = vec![
        permission_mode_item(
            "permissions.default",
            t!("menu.permissions.item.default.label"),
            t!("menu.permissions.item.default.desc"),
            permission_set_action(
                session_id.clone(),
                PermissionProfileUpdate {
                    mode: Some(PermissionProfileMode::WorkspaceWrite),
                    network: Some(PermissionNetworkPolicy::Deny),
                    approval_policy: Some("on-request".into()),
                },
            ),
            permission_default_state(ctx.app.permission_profile, approval_never),
            mutation_reason.clone(),
        ),
        permission_mode_item(
            "permissions.read_only",
            t!("menu.permissions.item.read_only.label"),
            t!("menu.permissions.item.read_only.desc"),
            permission_set_action(
                session_id.clone(),
                PermissionProfileUpdate {
                    mode: Some(PermissionProfileMode::ReadOnly),
                    network: None,
                    approval_policy: Some("on-request".into()),
                },
            ),
            permission_mode_state(
                ctx.app.permission_profile,
                PermissionProfileMode::ReadOnly,
                approval_never,
            ),
            mutation_reason.clone(),
        ),
        permission_mode_item(
            "permissions.workspace_write",
            t!("menu.permissions.item.workspace_write.label"),
            t!("menu.permissions.item.workspace_write.desc"),
            permission_set_action(
                session_id.clone(),
                PermissionProfileUpdate {
                    mode: Some(PermissionProfileMode::WorkspaceWrite),
                    network: None,
                    approval_policy: Some("on-request".into()),
                },
            ),
            permission_workspace_write_state(ctx.app.permission_profile, approval_never),
            mutation_reason.clone(),
        ),
        permission_mode_item(
            "permissions.workspace_write_never",
            t!("menu.permissions.item.workspace_write_never.label"),
            t!("menu.permissions.item.workspace_write_never.desc"),
            permission_set_action(
                session_id.clone(),
                PermissionProfileUpdate {
                    mode: Some(PermissionProfileMode::WorkspaceWrite),
                    network: Some(PermissionNetworkPolicy::Deny),
                    approval_policy: Some("never".into()),
                },
            ),
            permission_workspace_write_never_state(ctx.app.permission_profile, approval_never),
            mutation_reason.clone(),
        ),
        permission_mode_item(
            "permissions.full_access",
            t!("menu.permissions.item.full_access.label"),
            t!("menu.permissions.item.full_access.desc"),
            permission_set_action(
                session_id.clone(),
                PermissionProfileUpdate {
                    mode: Some(PermissionProfileMode::DangerFullAccess),
                    network: Some(PermissionNetworkPolicy::Allow),
                    approval_policy: Some("never".into()),
                },
            ),
            permission_mode_state(
                ctx.app.permission_profile,
                PermissionProfileMode::DangerFullAccess,
                approval_never,
            )
            .destructive(),
            mutation_reason,
        ),
        MenuItem::new(
            "permissions.profile.refresh",
            t!("menu.permissions.item.profile_refresh.label"),
            MenuAction::send_appui(AppUiCommand::ListPermissionProfiles(
                PermissionProfileListParams { session_id },
            )),
        )
        .with_description(t!("menu.protocol.requires_method", method = "profile/list"))
        .maybe_disabled(profile_list_reason),
    ];

    for (idx, item) in items.iter_mut().enumerate() {
        if let Some(shortcut) = numeric_shortcut(idx) {
            item.shortcut = Some(shortcut);
        }
    }
    items
}

pub(super) fn permission_mode_item(
    id: &'static str,
    label: impl Into<String>,
    description: impl Into<String>,
    action: MenuAction,
    state: MenuItemState,
    disabled_reason: Option<String>,
) -> MenuItem {
    MenuItem::new(id, label, action)
        .with_description(description)
        .with_state(state)
        .maybe_disabled(disabled_reason)
}

pub(super) fn permission_default_state(
    current: Option<PermissionProfileSelection>,
    approval_never: bool,
) -> MenuItemState {
    let default = PermissionProfileSelection {
        mode: PermissionProfileMode::WorkspaceWrite,
        network: PermissionNetworkPolicy::Deny,
    };
    MenuItemState {
        current: !approval_never && current.is_some_and(|current| current.normalized() == default),
        ..MenuItemState::default()
    }
}

pub(super) fn permission_workspace_write_state(
    current: Option<PermissionProfileSelection>,
    approval_never: bool,
) -> MenuItemState {
    MenuItemState {
        current: !approval_never
            && current.is_some_and(|current| {
                let current = current.normalized();
                current.mode == PermissionProfileMode::WorkspaceWrite
                    && current.network != PermissionNetworkPolicy::Deny
            }),
        ..MenuItemState::default()
    }
}

pub(super) fn permission_workspace_write_never_state(
    current: Option<PermissionProfileSelection>,
    approval_never: bool,
) -> MenuItemState {
    MenuItemState {
        current: approval_never
            && current.is_some_and(|current| {
                let current = current.normalized();
                current.mode == PermissionProfileMode::WorkspaceWrite
                    && current.network == PermissionNetworkPolicy::Deny
            }),
        ..MenuItemState::default()
    }
}

pub(super) fn permission_mode_state(
    current: Option<PermissionProfileSelection>,
    mode: PermissionProfileMode,
    approval_never: bool,
) -> MenuItemState {
    MenuItemState {
        current: current.is_some_and(|current| {
            current.normalized().mode == mode
                && (!approval_never || mode == PermissionProfileMode::DangerFullAccess)
        }),
        ..MenuItemState::default()
    }
}

pub(super) fn permission_approval_policy_is_never(ctx: &MenuContext<'_>) -> bool {
    ctx.app
        .runtime_status
        .and_then(status_approval_policy_value)
        .is_some_and(|approval_policy| approval_policy == "never")
}

pub(super) fn permission_network_items(
    ctx: &MenuContext<'_>,
    session_id: octos_core::SessionKey,
) -> Vec<MenuItem> {
    let mutation_reason = permission_action_disabled_reason(
        ctx,
        AppUiActionKind::PermissionProfileSet,
        "typed command missing for network permissions",
    );

    vec![
        MenuItem::new(
            "permissions.network.allow",
            t!("menu.permissions.item.network_allow.label"),
            permission_set_action(
                session_id.clone(),
                PermissionProfileUpdate {
                    mode: None,
                    network: Some(PermissionNetworkPolicy::Allow),
                    approval_policy: None,
                },
            ),
        )
        .with_description(t!("menu.permissions.item.network_allow.desc"))
        .with_state(MenuItemState::checked(
            ctx.app.permission_profile.is_some_and(|current| {
                current.normalized().network == PermissionNetworkPolicy::Allow
            }),
        ))
        .maybe_disabled(mutation_reason.clone()),
        MenuItem::new(
            "permissions.network.block",
            t!("menu.permissions.item.network_block.label"),
            permission_set_action(
                session_id,
                PermissionProfileUpdate {
                    mode: None,
                    network: Some(PermissionNetworkPolicy::Deny),
                    approval_policy: None,
                },
            ),
        )
        .with_description(t!("menu.permissions.item.network_block.desc"))
        .with_state(MenuItemState::checked(
            ctx.app.permission_profile.is_some_and(|current| {
                current.normalized().network == PermissionNetworkPolicy::Deny
            }),
        ))
        .maybe_disabled(mutation_reason),
    ]
}

pub(super) fn permission_set_action(
    session_id: octos_core::SessionKey,
    update: PermissionProfileUpdate,
) -> MenuAction {
    MenuAction::send_appui(AppUiCommand::SetPermissionProfile(
        PermissionProfileSetParams {
            session_id,
            update,
            runtime_mode: None,
        },
    ))
}

pub(super) fn approval_scopes_refresh_item(
    ctx: &MenuContext<'_>,
    session_id: octos_core::SessionKey,
) -> MenuItem {
    let item = MenuItem::new(
        "permissions.scopes.refresh",
        t!("menu.permissions.item.scopes_refresh.label"),
        MenuAction::send_appui(AppUiCommand::ListApprovalScopes(ApprovalScopesListParams {
            session_id,
        })),
    )
    .with_description(t!(
        "menu.protocol.uses_method",
        method = "approval/scopes/list"
    ));

    if ctx
        .availability
        .supports_method(methods::APPROVAL_SCOPES_LIST)
    {
        item
    } else {
        item.disabled(permission_method_missing_reason(
            ctx,
            methods::APPROVAL_SCOPES_LIST,
        ))
    }
}

pub(super) fn approval_scopes_clear_item(ctx: &MenuContext<'_>) -> MenuItem {
    MenuItem::new(
        "permissions.scopes.clear",
        t!("menu.permissions.item.scopes_clear.label"),
        MenuAction::Noop,
    )
    .with_description(t!("menu.protocol.requires_method", method = "scopes/clear"))
    .maybe_disabled(permission_action_disabled_reason(
        ctx,
        AppUiActionKind::ApprovalScopesClear,
        "typed command missing for scopes/clear",
    ))
}

pub(super) fn permission_action_disabled_reason(
    ctx: &MenuContext<'_>,
    action: AppUiActionKind,
    typed_gap: &'static str,
) -> Option<String> {
    let method = action.method();
    if let Some(reason) = ctx.availability.unsupported_method_reason(method) {
        Some(format!("unsupported `{method}`: {reason}"))
    } else if !ctx.availability.supports_method(method) {
        Some(permission_method_missing_reason(ctx, method))
    } else if matches!(
        action,
        AppUiActionKind::PermissionProfileList | AppUiActionKind::PermissionProfileSet
    ) {
        None
    } else {
        Some(typed_gap.into())
    }
}

pub(super) fn permission_method_missing_reason(ctx: &MenuContext<'_>, method: &str) -> String {
    if ctx.availability.capabilities.is_none() {
        "capabilities unavailable".into()
    } else if method == AppUiActionKind::PermissionProfileSet.method() {
        "missing profile/set".into()
    } else if method == AppUiActionKind::PermissionProfileList.method() {
        "missing profile/list".into()
    } else if method == AppUiActionKind::ApprovalScopesClear.method() {
        "missing scopes/clear".into()
    } else {
        format!("missing `{method}`")
    }
}

pub(super) fn permission_preview_rows(ctx: &MenuContext<'_>) -> Vec<MenuPreviewRow> {
    let mut rows = app_snapshot_rows(ctx.app.clone());
    if let Some(status) = ctx.app.runtime_status {
        rows.extend(permission_server_policy_rows(status));
    }
    if let Some(current) = ctx.app.permission_profile {
        rows.push(MenuPreviewRow {
            label: "permissions".into(),
            value: current.summary(),
        });
    }
    rows.extend([
        permission_method_row(ctx, APPUI_METHOD_PERMISSION_PROFILE_LIST),
        permission_method_row(ctx, APPUI_METHOD_PERMISSION_PROFILE_SET),
        permission_method_row(ctx, methods::APPROVAL_SCOPES_LIST),
        permission_method_row(ctx, APPUI_METHOD_APPROVAL_SCOPES_CLEAR),
    ]);
    rows
}

pub(super) fn permission_server_policy_rows(
    status: &crate::model::SessionRuntimeStatus,
) -> Vec<MenuPreviewRow> {
    [
        ("runtime_mode", status_runtime_mode_value(status)),
        ("approval_policy", status_approval_policy_value(status)),
        ("sandbox_mode", status_sandbox_value(status)),
        ("filesystem_scope", status_filesystem_scope_value(status)),
        ("network", status_network_value(status)),
        ("dangerous", status_dangerous_access_value(status)),
    ]
    .into_iter()
    .filter_map(|(label, value)| {
        value.map(|value| MenuPreviewRow {
            label: label.into(),
            value,
        })
    })
    .collect()
}

pub(super) fn permission_method_row(ctx: &MenuContext<'_>, method: &'static str) -> MenuPreviewRow {
    let value = if let Some(reason) = ctx.availability.unsupported_method_reason(method) {
        format!("unsupported: {reason}")
    } else if ctx.availability.supports_method(method) {
        "advertised".into()
    } else if ctx.availability.capabilities.is_none() {
        "capabilities unavailable".into()
    } else {
        "missing".into()
    };

    MenuPreviewRow {
        label: method.into(),
        value,
    }
}

pub(super) fn method_missing_reason(ctx: &MenuContext<'_>, method: &str) -> String {
    if let Some(reason) = ctx.availability.unsupported_method_reason(method) {
        t!(
            "menu.availability.method_unsupported",
            method = method,
            reason = reason
        )
        .into_owned()
    } else if ctx.availability.capabilities.is_none() {
        t!("menu.availability.ui_unavailable").into_owned()
    } else {
        format!("Octos UI method `{method}` is not advertised by this backend.")
    }
}

pub(super) fn installed_skill_description(skill: &crate::model::ProfileSkillEntry) -> String {
    let version = skill.version.as_deref().unwrap_or("unversioned");
    let source = skill.source_repo.as_deref().unwrap_or("local");
    format!(
        "{version}; {tool_count} tool(s); source {source}",
        tool_count = skill.tool_count
    )
}

pub(super) fn registry_package_description(
    package: &crate::model::ProfileSkillRegistryPackage,
) -> String {
    let version = package.version.as_deref().unwrap_or("unversioned");
    let installed = if package.installed {
        "installed"
    } else {
        "available"
    };
    let skills = if package.skills.is_empty() {
        package.name.clone()
    } else {
        package.skills.join(", ")
    };
    format!(
        "{installed}; {version}; skills: {skills}; repo {}",
        package.repo
    )
}

pub(super) fn model_label(model: &ModelStatus) -> String {
    model.title.clone().unwrap_or_else(|| model.model.clone())
}

pub(super) fn model_description(model: &ModelStatus) -> String {
    let mut parts = vec![format!("{} / {}", model.provider, model.model)];
    if let Some(family) = &model.family {
        parts.push(format!("family {family}"));
    }
    if let Some(route) = &model.route {
        parts.push(format!("route {route}"));
    }
    if let Some(qoe) = &model.qoe_policy {
        parts.push(format!("QoE {qoe}"));
    }
    if let Some(queue) = &model.queue_mode {
        parts.push(format!("queue {queue}"));
    }
    parts.join(" | ")
}

pub(super) fn model_preview_rows(ctx: &MenuContext<'_>) -> Vec<MenuPreviewRow> {
    let mut rows = app_snapshot_rows(ctx.app.clone());
    rows.push(permission_method_row(ctx, APPUI_METHOD_MODEL_LIST));
    rows.push(permission_method_row(ctx, APPUI_METHOD_MODEL_SELECT));
    if let Some(catalog) = ctx.app.model_catalog {
        rows.push(MenuPreviewRow {
            label: "models".into(),
            value: catalog.models.len().to_string(),
        });
        if let Some(selected) = catalog.models.iter().find(|model| model.selected) {
            rows.push(MenuPreviewRow {
                label: "selected".into(),
                value: format!("{} / {}", selected.provider, selected.model),
            });
        }
    }
    rows
}

pub(super) fn mcp_server_description(server: &McpStatus) -> String {
    let mut parts = vec![server.status.clone()];
    if let Some(transport) = &server.transport {
        parts.push(format!("transport {transport}"));
    }
    if let Some(endpoint) = &server.endpoint {
        parts.push(endpoint.clone());
    }
    if let Some(tool_count) = server.tool_count {
        parts.push(format!("{tool_count} tools"));
    }
    if let Some(detail) = &server.detail {
        parts.push(detail.clone());
    }
    if let Some(last_error) = &server.last_error {
        parts.push(format!("error: {last_error}"));
    }
    parts.join(" | ")
}

pub(super) fn mcp_config_server_name(server: &McpConfigEntry) -> String {
    server.name.trim().to_owned()
}

pub(super) fn mcp_config_label(server: &McpConfigEntry) -> String {
    let name = mcp_config_server_name(server);
    let state = if server.enabled {
        "enabled"
    } else {
        "disabled"
    };
    format!("{name} ({state})")
}

pub(super) fn mcp_config_description(server: &McpConfigEntry) -> String {
    let mut parts = Vec::new();
    if let Some(status) = &server.status {
        parts.push(status.clone());
    }
    if let Some(transport) = &server.transport {
        parts.push(format!("transport {transport}"));
    }
    if let Some(endpoint) = &server.endpoint {
        parts.push(endpoint.clone());
    }
    if let Some(command) = &server.command {
        let args = if server.args.is_empty() {
            String::new()
        } else {
            format!(" {}", server.args.join(" "))
        };
        parts.push(format!("{command}{args}"));
    }
    if !server.env_keys.is_empty() {
        parts.push(format!("env {}", server.env_keys.join(", ")));
    }
    if let Some(tool_count) = server.tool_count {
        parts.push(format!("{tool_count} tools"));
    }
    if let Some(detail) = &server.detail {
        parts.push(detail.clone());
    }
    if let Some(last_error) = &server.last_error {
        parts.push(format!("error: {last_error}"));
    }
    if parts.is_empty() {
        "Configured by Octos UI.".into()
    } else {
        parts.join(" | ")
    }
}

pub(super) fn tool_config_name(tool: &ToolConfigEntry) -> String {
    tool.tool.trim().to_owned()
}

pub(super) fn tool_config_label(tool: &ToolConfigEntry) -> String {
    let name = tool
        .title
        .as_ref()
        .filter(|title| !title.trim().is_empty())
        .cloned()
        .unwrap_or_else(|| tool_config_name(tool));
    let state = if tool.enabled { "enabled" } else { "disabled" };
    format!("{name} ({state})")
}

pub(super) fn tool_config_description(tool: &ToolConfigEntry) -> String {
    let mut parts = Vec::new();
    if let Some(source) = &tool.source {
        parts.push(format!("source {source}"));
    }
    if tool.visible {
        parts.push("visible".into());
    }
    if let Some(risk) = &tool.risk {
        parts.push(format!("risk {risk}"));
    }
    if let Some(status) = &tool.status {
        parts.push(status.clone());
    }
    if let Some(detail) = &tool.detail {
        parts.push(detail.clone());
    }
    if !tool.tags.is_empty() {
        parts.push(format!("tags {}", tool.tags.join(", ")));
    }
    if parts.is_empty() {
        "Configured by Octos UI.".into()
    } else {
        parts.join(" | ")
    }
}

pub(super) fn tool_status_description(tool: &ToolStatus) -> String {
    let mut parts = Vec::new();
    if let Some(source) = &tool.source {
        parts.push(format!("source {source}"));
    }
    if tool.visible {
        parts.push("visible".into());
    }
    if let Some(risk) = &tool.risk {
        parts.push(format!("risk {risk}"));
    }
    if let Some(policy_id) = &tool.policy_id {
        parts.push(format!("policy {policy_id}"));
    }
    if let Some(denial) = &tool.denial {
        parts.push(format!("denied: {}", denial.reason));
    }
    if !tool.tags.is_empty() {
        parts.push(format!("tags {}", tool.tags.join(", ")));
    }
    if parts.is_empty() {
        "Server-returned tool status.".into()
    } else {
        parts.join(" | ")
    }
}

pub(super) fn coding_contract_is_ready(contract: &crate::model::CodingToolContract) -> bool {
    contract.status == "ready" && contract.missing_required_tools.is_empty()
}

pub(super) fn coding_contract_description(contract: &crate::model::CodingToolContract) -> String {
    let mut parts = Vec::new();
    if !contract.id.is_empty() {
        parts.push(match contract.version.as_str() {
            "" => contract.id.clone(),
            version => format!("{} v{version}", contract.id),
        });
    }
    if !contract.feature.is_empty() {
        parts.push(contract.feature.clone());
    }
    if !contract.status.is_empty() {
        parts.push(format!("status {}", contract.status));
    }
    if let Some(policy) = &contract.policy {
        if let Some(policy_id) = &policy.tool_policy_id {
            parts.push(format!("policy {policy_id}"));
        }
        if let Some(sandbox) = &policy.sandbox_mode {
            parts.push(format!("sandbox {sandbox}"));
        }
        if let Some(approval) = &policy.approval_policy {
            parts.push(format!("approval {approval}"));
        }
    }
    if !contract.missing_required_tools.is_empty() {
        parts.push(format!(
            "missing {}",
            contract.missing_required_tools.join(", ")
        ));
    }
    if parts.is_empty() {
        "Server-returned coding tool contract.".into()
    } else {
        parts.join(" | ")
    }
}

pub(super) fn coding_contract_missing_tool_description(
    contract: &crate::model::CodingToolContract,
    tool_name: &str,
) -> String {
    let Some(tool) = contract
        .required_tools
        .iter()
        .find(|tool| tool.name == tool_name)
    else {
        return "Backend marked this required P0 tool missing.".into();
    };

    let mut parts = Vec::new();
    if !tool.status.is_empty() {
        parts.push(format!("status {}", tool.status));
    }
    if !tool.capability.is_empty() {
        parts.push(format!("capability {}", tool.capability));
    }
    if !tool.policy.is_empty() {
        parts.push(format!("policy {}", tool.policy));
    }
    if let Some(backend_tool) = &tool.backend_tool {
        parts.push(format!("backend {backend_tool}"));
    }
    if let Some(detail) = &tool.detail {
        parts.push(detail.clone());
    }
    if parts.is_empty() {
        "Backend marked this required P0 tool missing.".into()
    } else {
        parts.join(" | ")
    }
}

pub(super) fn mcp_preview_rows(ctx: &MenuContext<'_>) -> Vec<MenuPreviewRow> {
    let mut rows = app_snapshot_rows(ctx.app.clone());
    rows.push(permission_method_row(ctx, APPUI_METHOD_MCP_CONFIG_LIST));
    rows.push(permission_method_row(
        ctx,
        AppUiActionKind::McpStatusList.method(),
    ));
    if let Some(config) = ctx.app.mcp_config_catalog {
        let enabled = config
            .servers
            .iter()
            .filter(|server| server.enabled)
            .count();
        rows.push(MenuPreviewRow {
            label: "configured".into(),
            value: config.servers.len().to_string(),
        });
        rows.push(MenuPreviewRow {
            label: "enabled".into(),
            value: enabled.to_string(),
        });
    }
    if let Some(catalog) = ctx.app.mcp_catalog {
        let connected = catalog
            .servers
            .iter()
            .filter(|server| server.status == "connected")
            .count();
        let failed = catalog
            .servers
            .iter()
            .filter(|server| server.status == "failed")
            .count();
        rows.push(MenuPreviewRow {
            label: "servers".into(),
            value: catalog.servers.len().to_string(),
        });
        rows.push(MenuPreviewRow {
            label: "connected".into(),
            value: connected.to_string(),
        });
        rows.push(MenuPreviewRow {
            label: "failed".into(),
            value: failed.to_string(),
        });
    }
    rows
}

pub(super) fn tool_settings_preview_rows(ctx: &MenuContext<'_>) -> Vec<MenuPreviewRow> {
    let mut rows = app_snapshot_rows(ctx.app.clone());
    rows.push(permission_method_row(ctx, APPUI_METHOD_TOOL_CONFIG_LIST));
    rows.push(permission_method_row(ctx, APPUI_METHOD_TOOL_STATUS_LIST));
    if let Some(config) = ctx.app.tool_config_catalog {
        let enabled = config.tools.iter().filter(|tool| tool.enabled).count();
        rows.push(MenuPreviewRow {
            label: "configured".into(),
            value: config.tools.len().to_string(),
        });
        rows.push(MenuPreviewRow {
            label: "enabled".into(),
            value: enabled.to_string(),
        });
    }
    if let Some(catalog) = ctx.app.tool_catalog {
        rows.push(MenuPreviewRow {
            label: "policy".into(),
            value: catalog
                .policy_id
                .clone()
                .unwrap_or_else(|| "server policy".into()),
        });
        if let Some(contract) = &catalog.coding_tool_contract {
            rows.push(MenuPreviewRow {
                label: "coding contract".into(),
                value: if contract.status.is_empty() {
                    contract.id.clone()
                } else if contract.id.is_empty() {
                    contract.status.clone()
                } else {
                    format!("{} ({})", contract.id, contract.status)
                },
            });
            if let Some(policy) = &contract.policy {
                let mut policy_parts = Vec::new();
                if let Some(policy_id) = &policy.tool_policy_id {
                    policy_parts.push(policy_id.clone());
                }
                if let Some(sandbox) = &policy.sandbox_mode {
                    policy_parts.push(format!("sandbox {sandbox}"));
                }
                if let Some(approval) = &policy.approval_policy {
                    policy_parts.push(format!("approval {approval}"));
                }
                if !policy_parts.is_empty() {
                    rows.push(MenuPreviewRow {
                        label: "contract policy".into(),
                        value: policy_parts.join(", "),
                    });
                }
            }
            rows.push(MenuPreviewRow {
                label: "missing P0".into(),
                value: if contract.missing_required_tools.is_empty() {
                    "none".into()
                } else {
                    contract.missing_required_tools.join(", ")
                },
            });
        }
        rows.push(MenuPreviewRow {
            label: "status tools".into(),
            value: catalog.tools.len().to_string(),
        });
    }
    rows
}

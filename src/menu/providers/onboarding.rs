use super::*;

pub(super) fn onboarding_menu(ctx: &MenuContext<'_>) -> MenuBuildResult {
    if !supports_any_method(ctx, APPUI_ONBOARDING_METHODS_ANY) {
        return MenuBuildResult::Unavailable(MenuStatusSpec {
            id: MenuId::from(MENU_ONBOARD),
            title: t!("menu.onboard.unavailable_title").into_owned(),
            message: method_missing_reason(ctx, APPUI_METHOD_AUTH_STATUS),
            footer_hint: Some(t!("menu.footer.esc_close").into_owned()),
        });
    }

    let default_state;
    let state = if let Some(state) = ctx.app.onboarding {
        state
    } else {
        default_state = OnboardingWizardState::default();
        &default_state
    };
    let current_profile = ctx.app.current_profile;
    let local_profile_create = local_profile_create_supported(ctx);
    // "Create a new profile" forces the create step even mid-session, where the
    // active session's profile would otherwise route the wizard to provider
    // setup. (Cleared once the profile is created, so the wizard then advances
    // to setting up the new profile's model.)
    let force_create = state.creating_new_profile && local_profile_create;
    if force_create
        || (local_profile_create && state.effective_profile_id(current_profile).is_none())
    {
        return onboarding_local_profile_menu(
            state,
            local_profile_requested_id_supported(ctx),
            local_profile_make_default_supported(ctx),
        );
    }
    if state.effective_profile_id(current_profile).is_some() {
        return onboarding_provider_setup_menu(ctx, state, current_profile);
    }

    // Both `local_profile_create && effective_profile_id.is_none()` and
    // `effective_profile_id.is_some()` already returned above; here we are in
    // legacy pre-local-create onboarding.
    let mut items = vec![
        onboarding_language_row(),
        MenuItem::new(
            "onboard.status.auth",
            onboarding_auth_label(state),
            MenuAction::Noop,
        )
        .with_description(t!("menu.onboard.item.auth_status.desc")),
        MenuItem::new(
            "onboard.auth.status",
            t!("menu.onboard.item.auth_refresh.label"),
            MenuAction::send_appui(AppUiCommand::AuthStatus(AuthStatusParams::default())),
        )
        .with_description(t!("menu.protocol.uses_method", method = "auth/status"))
        .maybe_disabled(action_missing_reason(ctx, APPUI_METHOD_AUTH_STATUS)),
        MenuItem::new(
            "onboard.auth.send",
            t!("menu.onboard.item.auth_send.label"),
            MenuAction::Local(LocalAction::Onboarding(OnboardingAction::SendCode)),
        )
        .with_description(t!("menu.onboard.item.auth_send.desc"))
        .maybe_disabled(onboarding_disabled_reason(
            ctx,
            state,
            APPUI_METHOD_AUTH_SEND_CODE,
        )),
        MenuItem::new(
            "onboard.auth.verify",
            t!("menu.onboard.item.auth_verify.label"),
            MenuAction::Local(LocalAction::Onboarding(OnboardingAction::VerifyCode)),
        )
        .with_description(t!("menu.onboard.item.auth_verify.desc"))
        .maybe_disabled(onboarding_verify_disabled_reason(ctx, state)),
        MenuItem::new(
            "onboard.auth.me",
            t!("menu.onboard.item.auth_me.label"),
            MenuAction::send_appui(AppUiCommand::AuthMe(AuthMeParams {
                token: state.auth_token.clone(),
            })),
        )
        .with_description(t!("menu.protocol.uses_method", method = "auth/me"))
        .maybe_disabled(action_missing_reason(ctx, APPUI_METHOD_AUTH_ME)),
    ];

    items.push(
        MenuItem::new(
            "onboard.catalog.refresh",
            t!("menu.onboard.item.catalog_refresh.label"),
            MenuAction::Local(LocalAction::Onboarding(OnboardingAction::RefreshCatalog)),
        )
        .with_description(t!("menu.onboard.item.catalog_refresh.desc"))
        .maybe_disabled(action_missing_reason(ctx, APPUI_METHOD_PROFILE_LLM_CATALOG)),
    );

    items.extend(onboarding_catalog_items(ctx, state));

    items.extend([
        MenuItem::new(
            "onboard.provider.current",
            format!(
                "{}: {}",
                t!("menu.onboard.item.provider_current.label"),
                state.provider_label()
            ),
            MenuAction::Noop,
        )
        .with_description(t!("menu.onboard.item.provider_current.desc"))
        .with_state(MenuItemState::required(state.selection_ready())),
        MenuItem::new(
            "onboard.provider.key",
            if state.has_api_key() {
                format!(
                    "{}: {}",
                    t!("menu.onboard.item.api_key.label"),
                    state.api_key_label()
                )
            } else if state.selection_is_keyless(ctx.app.profile_llm_catalog) {
                // Keyless selections must not render the key as an unmet
                // requirement (octoscode#562 review round).
                format!(
                    "{}: {}",
                    t!("menu.onboard.item.api_key.label"),
                    t!("onboarding.api_key_not_needed")
                )
            } else {
                format!(
                    "{}: {}",
                    t!("menu.onboard.item.api_key.label"),
                    t!("onboarding.value_not_set")
                )
            },
            MenuAction::Noop,
        )
        .with_description(t!("menu.onboard.item.api_key.desc"))
        .with_state(MenuItemState::required(
            state.has_api_key() || state.selection_is_keyless(ctx.app.profile_llm_catalog),
        )),
        MenuItem::new(
            "onboard.provider.fetch",
            t!("menu.onboard.item.fetch_models.label"),
            MenuAction::Local(LocalAction::Onboarding(OnboardingAction::FetchModels)),
        )
        .with_description(t!("menu.onboard.item.fetch_models.desc"))
        .maybe_disabled(onboarding_fetch_models_disabled_reason(ctx, state)),
        MenuItem::new(
            "onboard.provider.test",
            t!("menu.onboard.item.test_provider.label"),
            MenuAction::Local(LocalAction::Onboarding(OnboardingAction::TestProvider)),
        )
        .with_description(t!("menu.onboard.item.test_provider.desc"))
        .maybe_disabled(onboarding_provider_disabled_reason(
            ctx,
            state,
            APPUI_METHOD_PROFILE_LLM_TEST,
        )),
        MenuItem::new(
            "onboard.provider.save",
            if state.research_lane_intent {
                t!("onboarding.provider.save_research_lane").into_owned()
            } else {
                t!("menu.onboard.item.save_provider.label").into_owned()
            },
            MenuAction::Local(LocalAction::Onboarding(OnboardingAction::SaveProvider)),
        )
        .with_description(if state.research_lane_intent {
            t!("menu.onboard.item.save_research_lane.desc").into_owned()
        } else {
            t!("menu.onboard.item.save_provider.desc").into_owned()
        })
        .maybe_disabled(onboarding_provider_disabled_reason(
            ctx,
            state,
            onboarding_save_capability_method(state),
        )),
        MenuItem::new(
            "onboard.providers.refresh",
            t!("menu.onboard.item.providers_refresh.label"),
            MenuAction::Local(LocalAction::Onboarding(OnboardingAction::RefreshProviders)),
        )
        .with_description(t!("menu.protocol.uses_method", method = "profile/llm/list"))
        .maybe_disabled(action_missing_reason(ctx, APPUI_METHOD_MODEL_LIST)),
        MenuItem::new(
            "onboard.finish",
            t!("menu.onboard.item.finish.label"),
            MenuAction::Local(LocalAction::Onboarding(OnboardingAction::Finish)),
        )
        .with_description(t!("menu.onboard.item.finish.desc"))
        .maybe_disabled(onboarding_finish_disabled_reason(
            ctx,
            state,
            current_profile,
        )),
        MenuItem::new(
            "onboard.reset",
            t!("menu.onboard.item.reset.label"),
            MenuAction::Local(LocalAction::Onboarding(OnboardingAction::Reset)),
        ),
    ]);

    for (idx, item) in items.iter_mut().enumerate() {
        if let Some(shortcut) = numeric_shortcut(idx) {
            item.shortcut = Some(shortcut);
        }
    }

    MenuBuildResult::Ready(MenuSpec {
        id: MenuId::from(MENU_ONBOARD),
        title: t!("menu.onboard.title").into_owned(),
        subtitle: Some(t!("menu.onboard.subtitle").into_owned()),
        items,
        tabs: Vec::new(),
        searchable: true,
        search_placeholder: Some(t!("menu.onboard.search").into_owned()),
        footer_hint: Some(t!("menu.onboard.footer").into_owned()),
        preview: Some(MenuPreview::KeyValues {
            title: Some(t!("menu.onboard.preview_title").into_owned()),
            rows: onboarding_preview_rows(state, current_profile),
        }),
        mode: MenuMode::SingleSelect,
    })
}

/// Phase 3 startup picker: "attach which profile?". Lists the local profiles
/// discovered at launch; selecting one attaches it (via `SetProfileId`, the
/// same path `/onboard profile <id>` uses) and the wizard advances straight to
/// provider setup for that profile. A trailing row starts a fresh profile
/// through the normal onboarding create step. Only reached when more than one
/// profile exists and no `--profile-id` was pinned (see
/// `maybe_open_onboarding_on_first_launch`).
pub(super) fn profile_picker_menu(ctx: &MenuContext<'_>) -> MenuBuildResult {
    let onboarding = ctx.app.onboarding;
    let profiles = onboarding
        .map(|onboarding| onboarding.available_profiles.as_slice())
        .unwrap_or(&[]);
    let default = onboarding.and_then(|onboarding| onboarding.default_profile.as_deref());

    let mut items: Vec<MenuItem> = profiles
        .iter()
        .enumerate()
        .map(|(index, profile)| {
            // Mark the machine default with a trailing `*default`.
            let label = if default == Some(profile.as_str()) {
                format!("{profile}  {}", t!("menu.profiles.default_marker"))
            } else {
                profile.clone()
            };
            // Selecting a profile drills into its per-profile action menu (info
            // in the right pane + set-default / delete); "use it" is a row there.
            let mut item = MenuItem::new(
                format!("profile.pick.{index}"),
                label,
                MenuAction::Local(LocalAction::SelectProfileForActions(profile.clone())),
            )
            .with_description(t!("menu.profiles.item.manage.desc"));
            if let Some(shortcut) = numeric_shortcut(index) {
                item = item.with_shortcut(shortcut);
            }
            item
        })
        .collect();

    items.push(
        MenuItem::new(
            "profile.pick.new",
            t!("menu.profile_picker.item.create.label"),
            // Reset the wizard to a clean slate, then open the create step
            // (Name-this-profile) — so it starts FRESH rather than resuming the
            // active profile's already-configured setup.
            MenuAction::Local(LocalAction::CreateNewProfile),
        )
        .with_description(t!("menu.profile_picker.item.create.desc")),
    );
    items.push(
        MenuItem::new(
            "profile.pick.exit",
            t!("menu.onboard.item.exit.label"),
            MenuAction::Local(LocalAction::Exit),
        )
        .with_description(t!("menu.onboard.item.exit.desc")),
    );

    MenuBuildResult::Ready(MenuSpec {
        id: MenuId::from(crate::menu::registry::MENU_PROFILE_PICKER),
        title: t!("menu.profiles.title").into_owned(),
        subtitle: Some(t!("menu.profiles.subtitle").into_owned()),
        items,
        tabs: Vec::new(),
        searchable: profiles.len() > 8,
        search_placeholder: Some(t!("menu.profile_picker.search").into_owned()),
        footer_hint: Some(t!("menu.profiles.footer").into_owned()),
        preview: Some(MenuPreview::Text {
            title: Some(t!("menu.profiles.preview_title").into_owned()),
            body: t!("menu.profiles.preview_hint").into_owned(),
        }),
        mode: MenuMode::SingleSelect,
    })
}

/// Per-profile action drill-in: shows the selected profile's info in the right
/// pane and offers Use / Set-default / Delete. Reached from the profiles list.
pub(super) fn profile_actions_menu(ctx: &MenuContext<'_>) -> MenuBuildResult {
    let onboarding = ctx.app.onboarding;
    let Some(profile) = onboarding.and_then(|onboarding| onboarding.selected_profile.clone())
    else {
        return MenuBuildResult::Unavailable(MenuStatusSpec {
            id: MenuId::from(crate::menu::registry::MENU_PROFILE_ACTIONS),
            title: t!("menu.profiles.actions.title").into_owned(),
            message: t!("menu.profiles.actions.none").into_owned(),
            footer_hint: Some(t!("menu.footer.esc_back").into_owned()),
        });
    };
    let is_default =
        onboarding.and_then(|o| o.default_profile.as_deref()) == Some(profile.as_str());

    let mut items = vec![
        MenuItem::new(
            "profile.action.use",
            t!("menu.profiles.actions.use"),
            MenuAction::Local(LocalAction::SwitchToProfile(profile.clone())),
        )
        .with_description(t!("menu.profiles.actions.use_desc")),
    ];
    let set_default = MenuItem::new(
        "profile.action.default",
        t!("menu.profiles.actions.set_default"),
        MenuAction::Local(LocalAction::SetProfileDefault(profile.clone())),
    )
    .with_description(t!("menu.profiles.actions.set_default_desc"));
    items.push(if is_default {
        set_default.maybe_disabled(Some(
            t!("menu.profiles.actions.already_default").into_owned(),
        ))
    } else {
        set_default
    });
    items.push(
        MenuItem::new(
            "profile.action.delete",
            t!("menu.profiles.actions.delete"),
            MenuAction::Local(LocalAction::RequestDeleteProfile(profile.clone())),
        )
        .with_description(t!("menu.profiles.actions.delete_desc")),
    );
    items.push(MenuItem::new(
        "profile.action.back",
        t!("menu.profiles.actions.back"),
        MenuAction::Close,
    ));

    MenuBuildResult::Ready(MenuSpec {
        id: MenuId::from(crate::menu::registry::MENU_PROFILE_ACTIONS),
        title: t!(
            "menu.profiles.actions.title_named",
            profile = profile.clone()
        )
        .into_owned(),
        subtitle: Some(t!("menu.profiles.actions.subtitle").into_owned()),
        items,
        tabs: Vec::new(),
        searchable: false,
        search_placeholder: None,
        footer_hint: Some(t!("menu.footer.esc_back").into_owned()),
        preview: Some(profile_info_preview(onboarding, &profile, is_default)),
        mode: MenuMode::SingleSelect,
    })
}

/// Right-pane info for a profile: its model summary + default status.
pub(super) fn profile_info_preview(
    onboarding: Option<&OnboardingWizardState>,
    profile: &str,
    is_default: bool,
) -> MenuPreview {
    let mut body = t!("menu.profiles.info.name", profile = profile.to_string()).into_owned();
    let model = onboarding
        .and_then(|o| o.profiles_data_dir.as_deref())
        .and_then(|dir| {
            crate::profiles::profile_llm_summary(
                &std::path::Path::new(dir).join("profiles"),
                profile,
            )
        });
    body.push('\n');
    match model {
        Some(model) => body.push_str(&t!("menu.profiles.info.model", model = model)),
        None => body.push_str(&t!("menu.profiles.info.no_model")),
    }
    body.push('\n');
    body.push_str(&if is_default {
        t!("menu.profiles.info.is_default")
    } else {
        t!("menu.profiles.info.not_default")
    });
    MenuPreview::Text {
        title: Some(t!("menu.profiles.info.title").into_owned()),
        body,
    }
}

/// Yes/No confirm for deleting the selected profile (destructive).
pub(super) fn profile_delete_confirm_menu(ctx: &MenuContext<'_>) -> MenuBuildResult {
    let Some(profile) = ctx
        .app
        .onboarding
        .and_then(|onboarding| onboarding.selected_profile.clone())
    else {
        return MenuBuildResult::Unavailable(MenuStatusSpec {
            id: MenuId::from(crate::menu::registry::MENU_PROFILE_DELETE_CONFIRM),
            title: t!("menu.profiles.delete.title").into_owned(),
            message: t!("menu.profiles.actions.none").into_owned(),
            footer_hint: Some(t!("menu.footer.esc_back").into_owned()),
        });
    };
    let items = vec![
        MenuItem::new(
            "profile.delete.yes",
            t!("menu.profiles.delete.yes", profile = profile.clone()),
            MenuAction::Local(LocalAction::ConfirmDeleteProfile(profile.clone())),
        )
        .with_description(t!("menu.profiles.delete.yes_desc")),
        MenuItem::new(
            "profile.delete.no",
            t!("menu.profiles.delete.no"),
            MenuAction::Close,
        ),
    ];
    MenuBuildResult::Ready(MenuSpec {
        id: MenuId::from(crate::menu::registry::MENU_PROFILE_DELETE_CONFIRM),
        title: t!(
            "menu.profiles.delete.title_named",
            profile = profile.clone()
        )
        .into_owned(),
        subtitle: Some(t!("menu.profiles.delete.subtitle").into_owned()),
        items,
        tabs: Vec::new(),
        searchable: false,
        search_placeholder: None,
        footer_hint: Some(t!("menu.footer.esc_back").into_owned()),
        preview: None,
        mode: MenuMode::SingleSelect,
    })
}

/// Per-project launch prompt (Model A). Renders the Activate / CrossProfile
/// choice raised from a `launch/resolve` decision: Activate confirms opening the
/// resolved brain in an as-yet-unused folder; CrossProfile offers to start the
/// launching brain here or switch to one already used in this folder. Every
/// choice sends `session/open` carrying this folder's cwd so the session lands
/// in the folder's per-project store. Renders Unavailable if no prompt is
/// staged (defensive — the store only opens this menu with one set).
pub(super) fn launch_prompt_menu(ctx: &MenuContext<'_>) -> MenuBuildResult {
    let Some(prompt) = ctx
        .app
        .onboarding
        .and_then(|onboarding| onboarding.launch_prompt.as_ref())
    else {
        return MenuBuildResult::Unavailable(MenuStatusSpec::new(
            MenuId::from(crate::menu::registry::MENU_LAUNCH_PROMPT),
            t!("menu.launch_prompt.activate.title").into_owned(),
            t!("menu.launch_prompt.unavailable").into_owned(),
        ));
    };

    let open_session = |profile: &str| -> MenuAction {
        let session_id = octos_core::SessionKey::with_profile_topic(
            profile,
            "local",
            "tui",
            ctx.app.workspace_launch_topic.unwrap_or("coding"),
        );
        MenuAction::send_appui(AppUiCommand::OpenSession(
            octos_ui_protocol::ui_protocol::SessionOpenParams {
                client_commands: None,
                session_id,
                topic: None,
                profile_id: Some(profile.to_owned()),
                cwd: Some(prompt.cwd.clone()),
                sandbox: None,
                after: None,
                session_ref: None,
                work_mode: None,
            },
        ))
    };

    let (title, subtitle, mut items) = match prompt.decision {
        crate::model::LaunchDecisionKind::Activate => {
            let mut activate = MenuItem::new(
                "launch.activate",
                t!(
                    "menu.launch_prompt.activate.item.activate.label",
                    profile = prompt.resolved_profile.clone()
                ),
                open_session(&prompt.resolved_profile),
            )
            .with_description(t!(
                "menu.launch_prompt.activate.item.activate.desc",
                profile = prompt.resolved_profile.clone()
            ));
            if let Some(shortcut) = numeric_shortcut(0) {
                activate = activate.with_shortcut(shortcut);
            }
            (
                t!("menu.launch_prompt.activate.title").into_owned(),
                t!(
                    "menu.launch_prompt.activate.subtitle",
                    cwd = prompt.cwd.clone()
                )
                .into_owned(),
                vec![activate],
            )
        }
        // CrossProfile (and any non-Activate decision that reached the prompt):
        // "start the launching brain here" first, then one switch row per
        // profile already used in this folder.
        _ => {
            let mut start_item = MenuItem::new(
                "launch.start",
                t!(
                    "menu.launch_prompt.cross.item.start.label",
                    profile = prompt.resolved_profile.clone()
                ),
                open_session(&prompt.resolved_profile),
            )
            .with_description(t!(
                "menu.launch_prompt.cross.item.start.desc",
                profile = prompt.resolved_profile.clone()
            ));
            if let Some(shortcut) = numeric_shortcut(0) {
                start_item = start_item.with_shortcut(shortcut);
            }
            let mut items = vec![start_item];
            for (index, existing) in prompt.existing_profiles.iter().enumerate() {
                let mut item = MenuItem::new(
                    format!("launch.switch.{index}"),
                    t!(
                        "menu.launch_prompt.cross.item.switch.label",
                        profile = existing.clone()
                    ),
                    open_session(existing),
                )
                .with_description(t!(
                    "menu.launch_prompt.cross.item.switch.desc",
                    profile = existing.clone()
                ));
                // Reserve shortcut 1 for "start here"; switch rows follow.
                if let Some(shortcut) = numeric_shortcut(index + 1) {
                    item = item.with_shortcut(shortcut);
                }
                items.push(item);
            }
            (
                t!("menu.launch_prompt.cross.title").into_owned(),
                t!(
                    "menu.launch_prompt.cross.subtitle",
                    cwd = prompt.cwd.clone()
                )
                .into_owned(),
                items,
            )
        }
    };

    items.push(
        MenuItem::new(
            "launch.cancel",
            t!("menu.launch_prompt.item.cancel.label"),
            MenuAction::Local(LocalAction::Exit),
        )
        .with_description(t!("menu.launch_prompt.item.cancel.desc")),
    );

    MenuBuildResult::Ready(MenuSpec {
        id: MenuId::from(crate::menu::registry::MENU_LAUNCH_PROMPT),
        title,
        subtitle: Some(subtitle),
        items,
        tabs: Vec::new(),
        searchable: false,
        search_placeholder: None,
        footer_hint: Some(t!("menu.launch_prompt.footer").into_owned()),
        preview: None,
        mode: MenuMode::SingleSelect,
    })
}

/// Terminal onboarding screen on a launch-flow server (Model A). The profile and
/// its LLM provider are already set up, so onboarding ends here with launch
/// instructions instead of staging a workspace or opening a session —
/// launch-time activation (`launch/resolve`) opens the session on the next
/// start. Renders an Exit row to leave the wizard. Reached only when
/// [`launch_flow_supported`] (older servers keep the workspace/Activate step).
pub(super) fn onboarding_done_menu(ctx: &MenuContext<'_>) -> MenuBuildResult {
    let profile = ctx
        .app
        .onboarding
        .and_then(|onboarding| onboarding.effective_profile_id(ctx.app.current_profile))
        .unwrap_or_default();
    let subtitle = if profile.is_empty() {
        t!("menu.onboard_done.subtitle_generic").into_owned()
    } else {
        t!("menu.onboard_done.subtitle", profile = profile).into_owned()
    };
    // Name the concrete command to start a session with this profile, rather
    // than a vague "relaunch Octos here" (user feedback).
    let (ready_label, ready_desc) = if profile.is_empty() {
        (
            t!("menu.onboard_done.item.ready.label_generic").into_owned(),
            t!("menu.onboard_done.item.ready.desc_generic").into_owned(),
        )
    } else {
        (
            t!("menu.onboard_done.item.ready.label", profile = &profile).into_owned(),
            t!("menu.onboard_done.item.ready.desc", profile = &profile).into_owned(),
        )
    };
    let mut items = vec![
        MenuItem::new("onboard.done.status", ready_label, MenuAction::Noop)
            .with_description(ready_desc)
            // A read-only "what's next" instruction, not an action: mark it
            // non-selectable so the cursor skips it (the action rows below act).
            .with_state(MenuItemState {
                non_selectable: true,
                ..MenuItemState::default()
            }),
    ];
    // Skip the relaunch: open a session on the just-created profile in this
    // folder right now (the cursor lands here — the primary next step). Same
    // `session/open` the launch-time "Activate this folder?" prompt does.
    if !profile.is_empty() {
        items.push(
            MenuItem::new(
                "onboard.done.open_session",
                t!("menu.onboard_done.item.open.label"),
                MenuAction::Local(LocalAction::SwitchToProfile(profile.clone())),
            )
            .with_description(t!("menu.onboard_done.item.open.desc", profile = &profile)),
        );
    }
    items.push(
        MenuItem::new(
            "onboard.done.exit",
            t!("menu.onboard_done.item.exit.label"),
            MenuAction::Local(LocalAction::Exit),
        )
        .with_description(t!("menu.onboard_done.item.exit.desc")),
    );
    MenuBuildResult::Ready(MenuSpec {
        id: MenuId::from(crate::menu::registry::MENU_ONBOARD_DONE),
        title: t!("menu.onboard_done.title").into_owned(),
        subtitle: Some(subtitle),
        items,
        tabs: Vec::new(),
        searchable: false,
        search_placeholder: None,
        footer_hint: Some(t!("menu.onboard_done.footer").into_owned()),
        preview: None,
        mode: MenuMode::SingleSelect,
    })
}

pub(super) fn onboarding_provider_setup_menu(
    ctx: &MenuContext<'_>,
    state: &OnboardingWizardState,
    current_profile: Option<&str>,
) -> MenuBuildResult {
    // UX2 feedback: read-only status rows (Profile / Selected provider / Saved
    // provider) are `Noop` — the user can't act on them by selecting — so they
    // move to the right info pane (`onboarding_provider_preview`) and the left
    // list holds only the actionable provider-config rows.
    //
    // The staged rows themselves are shared with the mid-session
    // `MENU_MODEL_CONFIG` surface (`/model` → "Add a model"). Onboarding hides
    // the fallback save: first-run is about getting ONE model working, and the
    // fallback concept confused users here — fallbacks live on the mid-session
    // surface.
    let mut items = provider_config_rows(
        ctx,
        state,
        current_profile,
        ProviderConfigRowOpts {
            include_fallback: false,
            api_key_edit_prefix: "/onboard key ",
        },
    );

    // Terminal workspace/Activate + Exit rows — SKIPPED in the `/research add`
    // lane flow: a lane save has no workspace/Activate phase (it saves a lane,
    // not a profile) and always runs with an active session, so Esc backs out
    // normally and no Exit escape hatch is needed. Gated on `research_lane_intent`
    // so first-launch onboarding (intent = false) is unchanged.
    if !state.research_lane_intent {
        // Terminal step (always shown — collapsed or expanded). On a launch-flow
        // server (Model A) the provider step ends at the launch-instructions screen
        // (`MENU_ONBOARD_DONE`) — the redundant workspace/Activate screen is skipped
        // and launch-time activation opens the session on the next start. Older
        // servers keep the workspace step (`MENU_ONBOARD_WORKSPACE`), which owns the
        // final Activate. Either way it is disabled until a provider is saved so the
        // steps stay ordered.
        items.push({
            let blocked = (!onboarding_has_saved_primary_provider(ctx, state, current_profile))
                .then(|| t!("onboarding.wizard.workspace_locked_reason").into_owned());
            if launch_flow_supported(ctx) {
                MenuItem::new(
                    "onboard.done.open",
                    t!("onboarding.wizard.finish_label"),
                    MenuAction::OpenMenu(MenuId::from(crate::menu::registry::MENU_ONBOARD_DONE)),
                )
                .with_description(t!("onboarding.wizard.finish_description"))
                .maybe_disabled(blocked)
            } else {
                MenuItem::new(
                    "onboard.workspace.open",
                    t!("onboarding.wizard.workspace_open_label"),
                    MenuAction::OpenMenu(MenuId::from(
                        crate::menu::registry::MENU_ONBOARD_WORKSPACE,
                    )),
                )
                .with_description(t!("onboarding.wizard.workspace_open_description"))
                .with_state(MenuItemState::required(
                    state.workspace_validation.is_valid(),
                ))
                .maybe_disabled(blocked)
            }
        });

        // Same escape hatch as the create-profile step: this menu also lives under
        // the root MENU_ONBOARD id, where Esc is swallowed while no session is
        // open — without a visible Exit row the user would be trapped here.
        items.push(
            MenuItem::new(
                "onboard.local.exit",
                t!("menu.onboard.item.exit.label"),
                MenuAction::Local(LocalAction::Exit),
            )
            .with_description(t!("menu.onboard.item.exit.desc")),
        );
    }

    for (idx, item) in items.iter_mut().enumerate() {
        if let Some(shortcut) = numeric_shortcut(idx) {
            item.shortcut = Some(shortcut);
        }
    }

    // Wizard framing: compute the coarse step (Provider → Connect → Save →
    // Workspace → Activate) so the subtitle, footer, and right-side teaching
    // panel all stay in lock-step with the granular rows above.
    let progress = crate::menu::wizard::WizardProgress::from_state(
        state,
        current_profile,
        local_profile_create_supported(ctx),
        onboarding_saved_guidance_ready(ctx, state, current_profile),
    );
    let next_action = onboarding_next_action_hint(ctx, state, current_profile);

    MenuBuildResult::Ready(MenuSpec {
        id: MenuId::from(MENU_ONBOARD),
        title: t!("onboarding.wizard.setup_title").into_owned(),
        subtitle: Some(progress.subtitle()),
        items,
        tabs: Vec::new(),
        searchable: true,
        search_placeholder: Some(t!("menu.onboard.search").into_owned()),
        footer_hint: Some(progress.footer_hint(&next_action)),
        preview: Some(onboarding_provider_preview(
            &progress,
            state,
            current_profile,
        )),
        mode: MenuMode::SingleSelect,
    })
}

/// Options for the shared staged model-config rows ([`provider_config_rows`]).
pub(super) struct ProviderConfigRowOpts {
    /// Show the "Save as fallback" row. Only the mid-session surface sets this
    /// — onboarding deliberately hides fallbacks (first-run is about ONE
    /// working model).
    pub(super) include_fallback: bool,
    /// Composer draft prefix for the API-key edit row (`"/onboard key "` in
    /// the wizard, `"/add-model key "` mid-session — both inline forms route
    /// to `OnboardingAction::SetApiKey`).
    pub(super) api_key_edit_prefix: &'static str,
}

/// The staged model-config rows shared by the onboarding wizard's provider
/// step and the mid-session `MENU_MODEL_CONFIG` surface: a collapsed
/// "Add a model"/"Add another model" entry that expands — while a not-yet-saved
/// selection is staged — into family/model/route pickers plus API key / Test /
/// Save (and optionally Save-as-fallback).
///
/// Row ids stay `onboard.provider.*` VERBATIM under BOTH menus:
/// `focus_provider_api_key_row` / `focus_provider_start_row` and the post-save
/// collapse/refocus in `apply_profile_llm_mutation_event` key on these ids
/// regardless of which surface is active, so the whole save flow works
/// unchanged wherever the rows are rendered.
pub(super) fn provider_config_rows(
    ctx: &MenuContext<'_>,
    state: &OnboardingWizardState,
    current_profile: Option<&str>,
    opts: ProviderConfigRowOpts,
) -> Vec<MenuItem> {
    let saved_state = onboarding_saved_llm_state(ctx, state, current_profile);
    let saved_primary = saved_state.and_then(|llm| llm.primary_provider());

    // Profile↔model decoupling (user feedback: "collapse to one Add model").
    // The detailed model config stays behind a single "Add a model" entry. It
    // expands to the family/model/route/key/save rows ONLY while the user is
    // actively setting up a model — i.e. a staged selection that is NOT yet the
    // saved primary. A profile whose provider is already saved (or freshly
    // saved, or resumed) collapses back to "Add another model", rather than
    // dumping the raw form (which reads as "no Add-a-model option").
    let has_staged = !state.provider.family_id.trim().is_empty();
    // The staged selection has already been saved as this profile's primary
    // when EITHER: the session just saved this exact selection (its label
    // matches `saved_primary_provider_label`, set only on a primary save and
    // never reset by re-staging), OR the server reports a matching saved
    // primary (a resumed/hydrated profile). Comparing labels/ids — not just a
    // "was anything ever saved" flag — is what lets staging a DIFFERENT model
    // still expand (add another / fallback).
    let staged_label = state.provider_label();
    let staged_is_saved_primary = has_staged
        && match saved_state {
            // Once a matching profile/llm snapshot exists, it is authoritative:
            // a local label from an earlier save must not resurrect a provider
            // that the server says was deleted.
            Some(_) => saved_primary.is_some_and(|saved| {
                saved_family_id(saved) == Some(state.provider.family_id.trim())
                    && saved_model_id(saved) == Some(state.provider.model_id.trim())
                    // The server normalizes an absent route id to its
                    // synthetic default address, `official`, when comparing
                    // configured selections. Mirror that rule here so older
                    // saved profiles without an explicit route still collapse
                    // as the selected official primary.
                    && saved_route_id(saved).unwrap_or("official")
                        == non_empty(&state.provider.route.route_id).unwrap_or("official")
            }),
            // Immediately after an applied save, older servers may omit the
            // list echo. Retain the local label fallback only until authoritative
            // server state is available.
            None => state.saved_primary_provider_label.as_deref() == Some(staged_label.as_str()),
        };
    let configuring = has_staged && !staged_is_saved_primary;

    let mut items: Vec<MenuItem> = Vec::new();
    if !configuring {
        // "Add another model" once a primary exists (you can add a fallback or
        // replace it); plain "Add a model" on a fresh profile.
        let (label, desc) = if saved_primary.is_some() {
            (
                t!("onboarding.provider.add_another_model_label"),
                t!("onboarding.provider.add_another_model_desc"),
            )
        } else {
            (
                t!("onboarding.provider.add_model_label"),
                t!("onboarding.provider.add_model_desc"),
            )
        };
        items.push(
            MenuItem::new(
                "onboard.provider.add_model",
                label,
                MenuAction::OpenMenu(MenuId::from(crate::menu::registry::MENU_ONBOARD_FAMILY)),
            )
            .with_description(desc)
            .maybe_disabled(action_missing_reason(ctx, APPUI_METHOD_PROFILE_LLM_CATALOG)),
        );
    }

    if configuring {
        items.push(
            MenuItem::new(
                "onboard.catalog.refresh",
                if ctx.app.profile_llm_catalog.is_some() {
                    t!("menu.onboard.item.catalog_reload.label")
                } else {
                    t!("menu.onboard.item.catalog_load.label")
                },
                MenuAction::Local(LocalAction::Onboarding(OnboardingAction::RefreshCatalog)),
            )
            .with_description(t!("menu.onboard.item.catalog_load.desc"))
            .maybe_disabled(action_missing_reason(ctx, APPUI_METHOD_PROFILE_LLM_CATALOG)),
        );

        items.extend([
            MenuItem::new(
                "onboard.provider.family",
                format!(
                    "{}: {}",
                    t!("menu.onboard.item.family.label"),
                    onboarding_family_label(state, saved_primary)
                ),
                MenuAction::OpenMenu(MenuId::from(crate::menu::registry::MENU_ONBOARD_FAMILY)),
            )
            .with_description(t!("menu.onboard.item.family.desc"))
            .with_state(MenuItemState::required(
                !state.provider.family_id.trim().is_empty(),
            )),
            MenuItem::new(
                "onboard.provider.model",
                format!(
                    "{}: {}",
                    t!("menu.onboard.item.model.label"),
                    onboarding_model_label(state, saved_primary)
                ),
                MenuAction::OpenMenu(MenuId::from(crate::menu::registry::MENU_ONBOARD_MODEL)),
            )
            .with_description(t!("menu.onboard.item.model.desc"))
            .with_state(MenuItemState::required(
                !state.provider.model_id.trim().is_empty(),
            ))
            .maybe_disabled({
                state
                    .provider
                    .family_id
                    .trim()
                    .is_empty()
                    .then(|| t!("onboarding.disabled.choose_family_first").into_owned())
            }),
            MenuItem::new(
                "onboard.provider.route",
                format!(
                    "{}: {}",
                    t!("menu.onboard.item.route.label"),
                    onboarding_route_label(state, saved_primary)
                ),
                MenuAction::OpenMenu(MenuId::from(crate::menu::registry::MENU_ONBOARD_ROUTE)),
            )
            .with_description(t!("menu.onboard.item.route.desc"))
            .with_state(MenuItemState::required(
                !state.provider.route.route_id.trim().is_empty(),
            ))
            .maybe_disabled(
                (!onboarding_model_selected(state))
                    .then(|| t!("onboarding.disabled.choose_family_model_first").into_owned()),
            ),
        ]);

        // Draft-first, saved-fallback for the API key row: a key already saved in
        // the profile (server-confirmed `has_api_key`) must not read as "not set".
        // Keyless selections show "not needed" and never render as an unmet
        // required field (octoscode#562 review round).
        let selection_keyless = state.selection_is_keyless(ctx.app.profile_llm_catalog);
        let api_key_display = if state.has_api_key() {
            Some(state.api_key_label().to_string())
        } else if saved_primary.is_some_and(|provider| provider.has_api_key) {
            Some(t!("onboarding.api_key_saved").into_owned())
        } else if selection_keyless {
            Some(t!("onboarding.api_key_not_needed").into_owned())
        } else {
            None
        };
        let api_key_present = api_key_display.is_some();

        items.extend([
            onboarding_edit_item(
                "onboard.provider.key",
                t!("menu.onboard.item.api_key.label").as_ref(),
                api_key_display.as_deref(),
                opts.api_key_edit_prefix,
            )
            .with_state(MenuItemState::required(api_key_present))
            .maybe_disabled(
                (!state.selection_ready())
                    .then(|| t!("onboarding.disabled.choose_provider_first").into_owned()),
            ),
            MenuItem::new(
                "onboard.provider.test",
                onboarding_provider_test_label(state),
                MenuAction::Local(LocalAction::Onboarding(OnboardingAction::TestProvider)),
            )
            .with_description(t!("menu.onboard.item.verify_provider.desc"))
            .with_state(onboarding_provider_test_state(state))
            .maybe_disabled(onboarding_provider_disabled_reason(
                ctx,
                state,
                APPUI_METHOD_PROFILE_LLM_TEST,
            )),
            MenuItem::new(
                "onboard.provider.save",
                onboarding_provider_save_label(state),
                MenuAction::Local(LocalAction::Onboarding(OnboardingAction::SaveProvider)),
            )
            .with_description(if state.research_lane_intent {
                t!("menu.onboard.item.save_research_lane.desc").into_owned()
            } else {
                t!("menu.onboard.item.persist_provider.desc").into_owned()
            })
            .with_state(onboarding_provider_save_state(state))
            .maybe_disabled(onboarding_provider_disabled_reason(
                ctx,
                state,
                onboarding_save_capability_method(state),
            )),
        ]);

        // No fallback save inside the research-lane flow: `SaveProviderFallback`
        // writes a PROFILE fallback regardless of the lane intent, which is
        // never what the lane flow means (PR384 review P3-g). Entry-point
        // clears make a live intent unreachable here today; the gate keeps the
        // invariant local if surfaces are ever reshuffled.
        if opts.include_fallback && !state.research_lane_intent {
            items.push(
                MenuItem::new(
                    "onboard.provider.fallback",
                    onboarding_provider_fallback_label(state),
                    MenuAction::Local(LocalAction::Onboarding(
                        OnboardingAction::SaveProviderFallback,
                    )),
                )
                .with_description(t!("menu.model_config.item.fallback.desc"))
                .with_state(onboarding_provider_save_state(state))
                .maybe_disabled(onboarding_provider_disabled_reason(
                    ctx,
                    state,
                    APPUI_METHOD_PROFILE_LLM_UPSERT,
                )),
            );
        }
    }

    items
}

/// Mid-session staged model config (`MENU_MODEL_CONFIG`): the `/model` →
/// "Add a model" flow and the (menu-hidden) `/add-model` command. Renders the
/// same staged rows as the wizard's provider step (shared
/// [`provider_config_rows`]) plus the fallback save and a read-only summary of
/// what the profile already has — deliberately NO catalog enumeration (the
/// retired `MENU_PROVIDER` dashboard listed every family×model×route choice
/// plus a test row per catalog model).
pub(super) fn model_config_menu(ctx: &MenuContext<'_>) -> MenuBuildResult {
    if !supports_any_method(ctx, APPUI_PROVIDER_MENU_METHODS_ANY) {
        return MenuBuildResult::Unavailable(MenuStatusSpec {
            id: MenuId::from(MENU_MODEL_CONFIG),
            title: t!("menu.model_config.unavailable_title").into_owned(),
            message: method_missing_reason(ctx, APPUI_METHOD_PROFILE_LLM_CATALOG),
            footer_hint: Some(t!("menu.footer.esc_close").into_owned()),
        });
    }

    let current_profile = ctx.app.current_profile;
    let default_state;
    let state = if let Some(state) = ctx.app.onboarding {
        state
    } else {
        default_state = OnboardingWizardState::default();
        &default_state
    };

    let saved_primary_exists = ctx
        .app
        .profile_llm_state
        .is_some_and(|profile_llm| profile_llm.primary_provider().is_some())
        || onboarding_saved_primary(ctx, state, current_profile).is_some();

    let mut items = provider_config_rows(
        ctx,
        state,
        current_profile,
        ProviderConfigRowOpts {
            // F3b rule carried over: fallback is only a meaningful choice once
            // a primary exists.
            include_fallback: saved_primary_exists,
            api_key_edit_prefix: "/add-model key ",
        },
    );

    for (idx, item) in items.iter_mut().enumerate() {
        if let Some(shortcut) = numeric_shortcut(idx) {
            item.shortcut = Some(shortcut);
        }
    }

    MenuBuildResult::Ready(MenuSpec {
        id: MenuId::from(MENU_MODEL_CONFIG),
        title: t!("menu.model_config.title").into_owned(),
        subtitle: Some(t!("menu.model_config.subtitle").into_owned()),
        items,
        tabs: Vec::new(),
        searchable: true,
        search_placeholder: Some(t!("menu.model_config.search").into_owned()),
        footer_hint: Some(t!("menu.footer.esc_close").into_owned()),
        // What the profile already has (primary + fallbacks) is read-only
        // status — UX2/F1 rule: non-actionable info lives in the right pane,
        // never as Noop rows in the action list ("Saved fallbacks: none" as a
        // selectable row was the last remnant of the old dashboard).
        preview: Some(model_config_saved_preview(ctx)),
        mode: MenuMode::SingleSelect,
    })
}

/// Right-pane summary for the model-config surface: the profile's saved
/// primary and fallback models from `profile/llm/list` (server truth), plus
/// the profile id. Replaces the old dashboard's Noop status rows.
pub(super) fn model_config_saved_preview(ctx: &MenuContext<'_>) -> MenuPreview {
    let mut rows = vec![MenuPreviewRow {
        label: t!("menu.model_config.preview.profile").into_owned(),
        value: ctx
            .app
            .current_profile
            .unwrap_or_default()
            .trim()
            .to_owned(),
    }];
    let summary = |provider: &LlmConfiguredProvider| {
        format!(
            "{} — {}",
            configured_provider_label(provider),
            configured_provider_description(provider)
        )
    };
    match ctx.app.profile_llm_state {
        Some(profile_llm) => {
            rows.push(MenuPreviewRow {
                label: t!("menu.model_config.preview.primary").into_owned(),
                value: profile_llm
                    .primary_provider()
                    .map(summary)
                    .unwrap_or_else(|| t!("menu.model_config.preview.none").into_owned()),
            });
            let fallbacks = profile_llm.fallback_providers();
            if fallbacks.is_empty() {
                rows.push(MenuPreviewRow {
                    label: t!("menu.model_config.preview.fallbacks").into_owned(),
                    value: t!("menu.model_config.preview.none").into_owned(),
                });
            } else {
                rows.extend(
                    fallbacks
                        .iter()
                        .enumerate()
                        .map(|(idx, provider)| MenuPreviewRow {
                            label: t!("menu.model_config.preview.fallback_n", n = idx + 1)
                                .into_owned(),
                            value: summary(provider),
                        }),
                );
            }
        }
        None => rows.push(MenuPreviewRow {
            label: t!("menu.model_config.preview.primary").into_owned(),
            value: t!("menu.model_config.preview.not_loaded").into_owned(),
        }),
    }
    MenuPreview::KeyValues {
        title: Some(t!("menu.model_config.preview.title").into_owned()),
        rows,
    }
}

/// `/model` → "Remove a model…": pick one of the profile's CONFIGURED models
/// (primary + fallbacks from `profile/llm/list` — never the catalog) to stage
/// for removal. Selecting a row opens the Yes/No confirm.
pub(super) fn model_remove_menu(ctx: &MenuContext<'_>) -> MenuBuildResult {
    let profile_models;
    let models = if let Some(profile_llm_state) = ctx.app.profile_llm_state {
        profile_models = profile_llm_state.models();
        profile_models.as_slice()
    } else {
        &[]
    };

    let mut items: Vec<MenuItem> = Vec::new();
    if models.is_empty() {
        items.push(
            MenuItem::new(
                "model.remove.empty",
                t!("menu.model_remove.item.empty.label"),
                MenuAction::Noop,
            )
            .disabled(t!("menu.model_remove.item.empty.desc").into_owned()),
        );
    }
    for (idx, model) in models.iter().enumerate() {
        let request = crate::model::ModelRemovalRequest {
            family_id: model
                .family
                .clone()
                .unwrap_or_else(|| model.provider.clone()),
            model_id: model.model.clone(),
            route_id: model.route.clone().unwrap_or_else(|| "official".into()),
            label: model_label(model),
        };
        let mut item = MenuItem::new(
            format!("model.remove.{idx}"),
            model_label(model),
            MenuAction::Local(LocalAction::RequestRemoveModel(Box::new(request))),
        )
        .with_description(model_description(model))
        .with_state(MenuItemState {
            current: model.selected,
            ..MenuItemState::default()
        })
        .maybe_disabled(action_missing_reason(ctx, APPUI_METHOD_PROFILE_LLM_DELETE));
        if let Some(shortcut) = numeric_shortcut(idx) {
            item = item.with_shortcut(shortcut);
        }
        items.push(item);
    }

    MenuBuildResult::Ready(MenuSpec {
        id: MenuId::from(crate::menu::registry::MENU_MODEL_REMOVE),
        title: t!("menu.model_remove.title").into_owned(),
        subtitle: Some(t!("menu.model_remove.subtitle").into_owned()),
        items,
        tabs: Vec::new(),
        searchable: true,
        search_placeholder: Some(t!("menu.model.search").into_owned()),
        footer_hint: Some(t!("menu.footer.esc_back").into_owned()),
        preview: None,
        mode: MenuMode::SingleSelect,
    })
}

/// Yes/No confirm for removing the staged model. Yes sends
/// `profile/llm/delete`; the mutation result refreshes the profile LLM state
/// (and every open model surface) through the standard apply path.
pub(super) fn model_remove_confirm_menu(ctx: &MenuContext<'_>) -> MenuBuildResult {
    let Some(request) = ctx
        .app
        .onboarding
        .and_then(|onboarding| onboarding.pending_model_removal.clone())
    else {
        return MenuBuildResult::Unavailable(MenuStatusSpec {
            id: MenuId::from(crate::menu::registry::MENU_MODEL_REMOVE_CONFIRM),
            title: t!("menu.model_remove.title").into_owned(),
            message: t!("menu.model_remove.item.empty.label").into_owned(),
            footer_hint: Some(t!("menu.footer.esc_back").into_owned()),
        });
    };
    let items = vec![
        MenuItem::new(
            "model.remove.yes",
            t!(
                "menu.model_remove.confirm.yes",
                model = request.label.clone()
            ),
            MenuAction::send_appui(AppUiCommand::ProfileLlmDelete(
                crate::model::ProfileLlmDeleteParams {
                    profile_id: ctx.app.current_profile.map(str::to_owned),
                    family_id: request.family_id.clone(),
                    model_id: request.model_id.clone(),
                    route_id: request.route_id.clone(),
                },
            )),
        )
        .with_description(t!("menu.model_remove.confirm.yes_desc")),
        MenuItem::new(
            "model.remove.no",
            t!("menu.model_remove.confirm.no"),
            MenuAction::Close,
        ),
    ];
    MenuBuildResult::Ready(MenuSpec {
        id: MenuId::from(crate::menu::registry::MENU_MODEL_REMOVE_CONFIRM),
        title: t!("menu.model_remove.confirm.title", model = request.label).into_owned(),
        subtitle: Some(t!("menu.model_remove.confirm.subtitle").into_owned()),
        items,
        tabs: Vec::new(),
        searchable: false,
        search_placeholder: None,
        footer_hint: Some(t!("menu.footer.esc_back").into_owned()),
        preview: None,
        mode: MenuMode::SingleSelect,
    })
}

/// Right-pane preview for the Provider (LLM config) step. Like the Workspace
/// step, it surfaces the read-only status the user can't act on by selecting —
/// the local profile, the currently-selected provider route, and the last
/// saved provider — so the left list holds only the actionable config rows.
pub(super) fn onboarding_provider_preview(
    progress: &crate::menu::wizard::WizardProgress,
    state: &OnboardingWizardState,
    current_profile: Option<&str>,
) -> MenuPreview {
    let mut preview = progress.explanation_preview();
    if let MenuPreview::Text { body, .. } = &mut preview {
        body.push_str("\n\n");
        body.push_str(&t!("onboarding.preview.provider.configured_title"));
        body.push_str(&format!(
            "\n• {}: {}",
            t!("onboarding.preview.provider.profile"),
            state.profile_label(current_profile)
        ));
        body.push_str(&format!(
            "\n• {}: {}",
            t!("onboarding.preview.provider.selected"),
            state.provider_label()
        ));
        // `onboarding_provider_saved_status_label` already carries its own prefix.
        body.push_str(&format!(
            "\n• {}",
            onboarding_provider_saved_status_label(state)
        ));
    }
    preview
}

/// UX2 B.2: the WORKSPACE step screen, split out of the provider-setup menu so
/// LLM provider/model config and workspace staging+validation live on separate
/// screens. This screen owns the workspace candidate display, validation
/// status, the explicit re-validate action, the staged permission profile, and
/// the final ACTIVATE action (open the coding session). Activate gating is
/// unchanged — it still requires a saved provider AND a `Valid` workspace via
/// `onboarding_open_session_disabled_reason`.
pub(super) fn onboarding_workspace_menu(ctx: &MenuContext<'_>) -> MenuBuildResult {
    let default_state;
    let state = if let Some(state) = ctx.app.onboarding {
        state
    } else {
        default_state = OnboardingWizardState::default();
        &default_state
    };
    let current_profile = ctx.app.current_profile;

    // UX2 feedback: the left list holds ONLY rows the user can act on by
    // selecting them — Validate and Activate. The read-only staged items
    // (workspace path, validation status, permission profile) are `Noop` (set
    // via slash commands, not selectable), so they moved to the right info
    // pane (see `onboarding_workspace_preview`) instead of cluttering the list
    // with un-selectable rows.
    let mut items = vec![
        MenuItem::new(
            "onboard.workspace.validate",
            t!("menu.onboard.item.workspace_validate.label"),
            MenuAction::Local(LocalAction::Onboarding(OnboardingAction::ValidateWorkspace)),
        )
        .with_description(t!("menu.onboard.item.workspace_validate.desc")),
        // The final ACTIVATE step: after model config + test + save succeed and
        // the workspace validates, this is the one explicit action that opens
        // the coding session and drops the user into the working surface.
        {
            let activate_blocked =
                onboarding_open_session_disabled_reason(ctx, state, current_profile);
            let label = if activate_blocked.is_none() {
                t!("onboarding.wizard.activate_ready_label")
            } else {
                t!("onboarding.wizard.activate_blocked_label")
            };
            let description = match &activate_blocked {
                None => t!("onboarding.wizard.activate_ready_description").into_owned(),
                Some(reason) => t!(
                    "onboarding.wizard.activate_blocked_description",
                    reason = reason
                )
                .into_owned(),
            };
            MenuItem::new(
                "onboard.finish",
                label,
                MenuAction::Local(LocalAction::Onboarding(OnboardingAction::Finish)),
            )
            .with_description(description)
            .with_state(MenuItemState::required(activate_blocked.is_none()))
            .maybe_disabled(activate_blocked)
        },
    ];

    for (idx, item) in items.iter_mut().enumerate() {
        if let Some(shortcut) = numeric_shortcut(idx) {
            item.shortcut = Some(shortcut);
        }
    }

    let progress = crate::menu::wizard::WizardProgress::from_state(
        state,
        current_profile,
        local_profile_create_supported(ctx),
        onboarding_saved_guidance_ready(ctx, state, current_profile),
    );
    let next_action = onboarding_next_action_hint(ctx, state, current_profile);

    MenuBuildResult::Ready(MenuSpec {
        id: MenuId::from(crate::menu::registry::MENU_ONBOARD_WORKSPACE),
        title: t!("onboarding.wizard.workspace_title").into_owned(),
        subtitle: Some(progress.subtitle()),
        items,
        tabs: Vec::new(),
        searchable: false,
        search_placeholder: None,
        footer_hint: Some(progress.footer_hint(&next_action)),
        preview: Some(onboarding_workspace_preview(
            &progress,
            state,
            ctx.app.cwd.unwrap_or(""),
        )),
        mode: MenuMode::SingleSelect,
    })
}

/// Right-pane preview for the Workspace step. Beyond the standard step
/// explanation it lists the read-only "staged" items the user can't select on
/// this screen — the workspace path, its validation status, and the staged
/// permission profile (all set via slash commands, not by selecting a row) —
/// plus how to change each. This keeps the LEFT list to only the actions the
/// user can actually take here (Validate, Activate).
pub(super) fn onboarding_workspace_preview(
    progress: &crate::menu::wizard::WizardProgress,
    state: &OnboardingWizardState,
    active_workspace: &str,
) -> MenuPreview {
    let mut preview = progress.explanation_preview();
    if let MenuPreview::Text { body, .. } = &mut preview {
        body.push_str("\n\n");
        body.push_str(&t!("onboarding.preview.workspace.staged_title"));
        body.push_str(&format!(
            "\n• {}: {}",
            t!("onboarding.preview.workspace.workspace"),
            onboarding_workspace_display(state, active_workspace)
        ));
        body.push_str(&format!(
            "\n    {}",
            t!("onboarding.preview.workspace.workspace_hint")
        ));
        // `onboarding_workspace_status_label` already carries the `Status:` prefix.
        body.push_str(&format!("\n• {}", onboarding_workspace_status_label(state)));
        // `onboarding_permission_profile_label` already carries the `Permissions:` prefix.
        body.push_str(&format!(
            "\n• {}",
            onboarding_permission_profile_label(state)
        ));
        body.push_str(&format!(
            "\n    {}",
            t!("onboarding.preview.workspace.permissions_hint")
        ));
    }
    preview
}

/// Compute the single next concrete action for the provider/setup phase of the
/// wizard, in dependency order. This drives the `Next: ...` footer so the user
/// always knows the immediate thing to do.
/// #203 guidance short-circuit: the hint and progress must agree with the row
/// labels. While the provider draft is untouched, the rows display the
/// server-hydrated saved primary (the "(saved)" fallback) — if that provider
/// also has a key, the provider/connect/save steps are satisfied by server
/// truth and guidance must move past them. Any staged draft input restores
/// draft-first guidance (the user is re-configuring).
///
/// This MUST key on the same predicate that unlocks the Workspace/Activate
/// rows (`onboarding_has_saved_primary_provider`, which filters on
/// `current_profile`), NOT on `onboarding_saved_primary` (which keys on the
/// staged `effective_profile_id`). Otherwise, with an active session on
/// profile A and a staged `/onboard profile B`, guidance could advance to the
/// Workspace step from B's hydrated state while the Workspace row stays
/// disabled with "save a provider first" against A — contradictory progress
/// (codex P2 on #204). Sharing one predicate keeps them in lock-step.
pub(super) fn onboarding_saved_guidance_ready(
    ctx: &MenuContext<'_>,
    state: &OnboardingWizardState,
    current_profile: Option<&str>,
) -> bool {
    state.provider_draft_empty()
        && onboarding_has_saved_primary_provider(ctx, state, current_profile)
}

pub(super) fn onboarding_next_action_hint(
    ctx: &MenuContext<'_>,
    state: &OnboardingWizardState,
    current_profile: Option<&str>,
) -> String {
    // The provider-section checks (catalog through save) judge the draft;
    // skip them entirely when the saved provider already covers the section.
    if !onboarding_saved_guidance_ready(ctx, state, current_profile) {
        if ctx.app.profile_llm_catalog.is_none() {
            return t!("onboarding.wizard.next.load_catalog").into_owned();
        }
        if state.provider.family_id.trim().is_empty() {
            return t!("onboarding.wizard.next.choose_family").into_owned();
        }
        if state.provider.model_id.trim().is_empty() {
            return t!("onboarding.wizard.next.choose_model").into_owned();
        }
        if !state.selection_ready() {
            return t!("onboarding.wizard.next.choose_route").into_owned();
        }
        // Keyless selections advance straight to the test step — telling the
        // user to paste a key here contradicted the enabled Test/Save rows.
        if !state.has_api_key() && !state.selection_is_keyless(ctx.app.profile_llm_catalog) {
            return t!("onboarding.wizard.next.paste_key").into_owned();
        }
        if !state.provider_tested
            && !matches!(
                state.provider_status(),
                OnboardingProviderStatus::SavedPrimary
            )
        {
            return t!("onboarding.wizard.next.test_provider").into_owned();
        }
        if !matches!(
            state.provider_status(),
            OnboardingProviderStatus::SavedPrimary | OnboardingProviderStatus::SavedFallback
        ) {
            return t!("onboarding.wizard.next.save_provider").into_owned();
        }
    }
    if onboarding_workspace_disabled_reason(state).is_some() {
        return t!("onboarding.wizard.next.validate_workspace").into_owned();
    }
    if onboarding_open_session_disabled_reason(ctx, state, current_profile).is_none() {
        return t!("onboarding.wizard.next.activate").into_owned();
    }
    t!("onboarding.wizard.next.finish_remaining").into_owned()
}

pub(super) fn onboarding_local_profile_menu(
    state: &OnboardingWizardState,
    requested_id_supported: bool,
    make_default_supported: bool,
) -> MenuBuildResult {
    // The "Create your local Octos profile / stays on this machine, no OTP"
    // framing is NOT a menu row — it is non-actionable info, so it lives in the
    // right-hand teaching panel (`WizardProgress::explanation_preview`) instead
    // of taking a dead `Noop` slot in the action list.
    let mut items = vec![onboarding_language_row()];

    if requested_id_supported {
        // Phase 2: a solo local tool does not need a full identity. Collapse the
        // step to ONE prompt — "Name this profile".
        //
        // Profile identity is DECOUPLED from the model: naming a profile has
        // nothing to do with which model family it will run, so the profile step
        // no longer offers a family picker (which also derived the name). The
        // model is chosen separately in provider setup after the profile exists
        // (and added/changed anytime via `/add-model`).
        items.push(onboarding_requested_id_row(state));
        // Decision #3: let the user mark this new brain as the machine default —
        // the one a bare launch opens in a folder it hasn't seen before. Only
        // offered when the server can honor it.
        if make_default_supported {
            items.push(onboarding_make_default_row(state));
        }
    } else {
        // Legacy fallback for older servers that do not advertise the nameable
        // feature: keep the full name/username/email create so the TUI still
        // works end-to-end against an older octos.
        items.extend([
            onboarding_edit_item(
                "onboard.local.name",
                t!("onboarding.field.full_name"),
                state.has_name().then_some(state.name.as_str()),
                "/onboard name ",
            )
            .with_state(MenuItemState::required(state.has_name())),
            onboarding_edit_item(
                "onboard.local.username",
                t!("onboarding.field.username"),
                state.has_username().then_some(state.username.as_str()),
                "/onboard username ",
            )
            .with_state(MenuItemState::required(state.has_username())),
            onboarding_edit_item(
                "onboard.local.email",
                t!("onboarding.field.email"),
                state.has_email().then_some(state.email.as_str()),
                "/onboard email ",
            )
            .with_state(MenuItemState::required(state.has_email())),
        ]);
    }

    items.push(
        MenuItem::new(
            "onboard.local.create",
            t!("onboarding.local.continue"),
            MenuAction::Local(LocalAction::Onboarding(
                OnboardingAction::CreateLocalProfile,
            )),
        )
        .with_description(t!("onboarding.local.create_action"))
        .maybe_disabled(if requested_id_supported {
            // The effective id is always non-empty (typed or suggested), so
            // Continue is never blocked in the nameable flow.
            None
        } else {
            onboarding_local_profile_disabled_reason(state)
        }),
    );

    items.push(
        // Escape hatch: the wizard auto-opens and swallows Esc, so it MUST offer
        // a visible way out. (Choosing an existing profile is the startup
        // picker's job — this create step is only ever reached to make a NEW
        // one — so the confusing "use existing profile (ID)" row is gone.)
        MenuItem::new(
            "onboard.local.exit",
            t!("menu.onboard.item.exit.label"),
            MenuAction::Local(LocalAction::Exit),
        )
        .with_description(t!("menu.onboard.item.exit.desc")),
    );

    // Wizard framing: the language step is already satisfied by the default
    // English locale, so this screen is the first required profile input step.
    // The local-create branch is only reached when `profile/local/create` is
    // supported AND no profile is resolved yet, so progress is computed with
    // `local_create_supported = true`, `current_profile = None`, and no saved
    // provider (no profile means nothing can be hydrated).
    let progress = crate::menu::wizard::WizardProgress::from_state(state, None, true, false);
    let next_action = if requested_id_supported || state.local_profile_ready() {
        t!("onboarding.wizard.next.local_continue")
    } else {
        t!("onboarding.wizard.next.local_fill_fields")
    };

    MenuBuildResult::Ready(MenuSpec {
        id: MenuId::from(MENU_ONBOARD),
        title: t!("onboarding.welcome_title").into(),
        subtitle: Some(progress.subtitle()),
        items,
        tabs: Vec::new(),
        searchable: false,
        search_placeholder: None,
        footer_hint: Some(progress.footer_hint(next_action.as_ref())),
        // The first-run OCTOS splash renders in the MAIN window (see
        // `render_onboarding_first_launch_layout` in app.rs); the right pane now
        // carries the per-step TEACHING panel (explanatory prose + progress) so
        // the user always sees where they are, what's left, and what to do.
        preview: Some(progress.explanation_preview()),
        mode: MenuMode::SingleSelect,
    })
}

pub(super) fn onboarding_family_menu(ctx: &MenuContext<'_>) -> MenuBuildResult {
    let Some(catalog) = ctx.app.profile_llm_catalog else {
        // Opening this menu auto-sends `profile/llm/catalog` (see
        // `auto_fetch_for_menu`); render Loading until the result refreshes
        // the menu rather than dead-ending on "load the catalog first". When
        // the server never advertised the catalog method, no fetch is in
        // flight — stay Unavailable instead of loading forever.
        let spec = MenuStatusSpec {
            id: MenuId::from(crate::menu::registry::MENU_ONBOARD_FAMILY),
            title: t!("menu.onboard.family.title").into_owned(),
            message: t!("menu.onboard.unavailable_catalog_msg").into_owned(),
            footer_hint: Some(t!("menu.footer.esc_back").into_owned()),
        };
        return if ctx
            .availability
            .supports_method(APPUI_METHOD_PROFILE_LLM_CATALOG)
        {
            MenuBuildResult::Loading(spec)
        } else {
            MenuBuildResult::Unavailable(spec)
        };
    };
    let default_state;
    let state = if let Some(state) = ctx.app.onboarding {
        state
    } else {
        default_state = OnboardingWizardState::default();
        &default_state
    };
    let mut items = catalog
        .families
        .iter()
        .map(|(family_id, family)| {
            let label = family
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or(family_id);
            let model_count = family
                .get("models")
                .and_then(Value::as_array)
                .map(|models| models.len())
                .unwrap_or(0);
            let mut item = MenuItem::new(
                format!("onboard.family.{family_id}"),
                label.to_owned(),
                MenuAction::Local(LocalAction::Onboarding(OnboardingAction::SetFamilyId(
                    family_id.clone(),
                ))),
            )
            .with_description(format!("{model_count} model(s)"));
            if state.provider.family_id == *family_id {
                item = item.with_state(MenuItemState::current());
            }
            item
        })
        .collect::<Vec<_>>();
    items.sort_by_key(|item| item.label.clone());

    MenuBuildResult::Ready(MenuSpec {
        id: MenuId::from(crate::menu::registry::MENU_ONBOARD_FAMILY),
        title: t!("menu.onboard.family.title").into_owned(),
        subtitle: Some(t!("menu.onboard.family.subtitle").into_owned()),
        items,
        tabs: Vec::new(),
        searchable: true,
        search_placeholder: Some(t!("menu.onboard.family.search").into_owned()),
        footer_hint: Some(t!("menu.onboard.family.footer").into_owned()),
        preview: None,
        mode: MenuMode::SingleSelect,
    })
}

pub(super) fn onboarding_model_menu(ctx: &MenuContext<'_>) -> MenuBuildResult {
    let default_state;
    let state = if let Some(state) = ctx.app.onboarding {
        state
    } else {
        default_state = OnboardingWizardState::default();
        &default_state
    };
    let family_id = state.provider.family_id.trim();
    if family_id.is_empty() {
        return MenuBuildResult::Unavailable(MenuStatusSpec {
            id: MenuId::from(crate::menu::registry::MENU_ONBOARD_MODEL),
            title: t!("menu.onboard.model.title").into_owned(),
            message: t!("menu.onboard.unavailable_family_msg").into_owned(),
            footer_hint: Some(t!("menu.footer.esc_back").into_owned()),
        });
    }
    let Some(catalog) = ctx.app.profile_llm_catalog else {
        // Same auto-fetch contract as the family step: Loading only while a
        // fetch can actually be in flight; Unavailable on servers that never
        // advertised the catalog method.
        let spec = MenuStatusSpec {
            id: MenuId::from(crate::menu::registry::MENU_ONBOARD_MODEL),
            title: t!("menu.onboard.model.title").into_owned(),
            message: t!("menu.onboard.unavailable_catalog_msg").into_owned(),
            footer_hint: Some(t!("menu.footer.esc_back").into_owned()),
        };
        return if ctx
            .availability
            .supports_method(APPUI_METHOD_PROFILE_LLM_CATALOG)
        {
            MenuBuildResult::Loading(spec)
        } else {
            MenuBuildResult::Unavailable(spec)
        };
    };
    let Some(models) = catalog
        .families
        .get(family_id)
        .and_then(|family| family.get("models"))
        .and_then(Value::as_array)
    else {
        return MenuBuildResult::Unavailable(MenuStatusSpec {
            id: MenuId::from(crate::menu::registry::MENU_ONBOARD_MODEL),
            title: t!("menu.onboard.model.title").into_owned(),
            message: format!("No models found for family `{family_id}`."),
            footer_hint: Some(t!("menu.footer.esc_back").into_owned()),
        });
    };
    let mut items = models
        .iter()
        .filter_map(|model| {
            let model_id = model.get("id").and_then(Value::as_str)?;
            let route_count = model
                .get("endpoints")
                .and_then(Value::as_array)
                .map(|routes| routes.len())
                .unwrap_or(1);
            let mut item = MenuItem::new(
                format!("onboard.model.{family_id}.{model_id}"),
                model_id.to_owned(),
                MenuAction::Local(LocalAction::Onboarding(OnboardingAction::SetModelId(
                    model_id.to_owned(),
                ))),
            )
            .with_description(format!("{route_count} provider route(s)"));
            if state.provider.model_id == model_id {
                item = item.with_state(MenuItemState::current());
            }
            Some(item)
        })
        .collect::<Vec<_>>();
    items.sort_by_key(|item| item.label.clone());

    MenuBuildResult::Ready(MenuSpec {
        id: MenuId::from(crate::menu::registry::MENU_ONBOARD_MODEL),
        title: t!("menu.onboard.model.title").into_owned(),
        subtitle: Some(format!("Family: {family_id}")),
        items,
        tabs: Vec::new(),
        searchable: true,
        search_placeholder: Some(t!("menu.onboard.model.search").into_owned()),
        footer_hint: Some(t!("menu.onboard.model.footer").into_owned()),
        preview: None,
        mode: MenuMode::SingleSelect,
    })
}

pub(super) fn onboarding_route_menu(ctx: &MenuContext<'_>) -> MenuBuildResult {
    let default_state;
    let state = if let Some(state) = ctx.app.onboarding {
        state
    } else {
        default_state = OnboardingWizardState::default();
        &default_state
    };
    if !onboarding_model_selected(state) {
        return MenuBuildResult::Unavailable(MenuStatusSpec {
            id: MenuId::from(crate::menu::registry::MENU_ONBOARD_ROUTE),
            title: t!("menu.onboard.route.title").into_owned(),
            message: t!("menu.onboard.unavailable_model_msg").into_owned(),
            footer_hint: Some(t!("menu.footer.esc_back").into_owned()),
        });
    }
    let Some(catalog) = ctx.app.profile_llm_catalog else {
        return MenuBuildResult::Unavailable(MenuStatusSpec {
            id: MenuId::from(crate::menu::registry::MENU_ONBOARD_ROUTE),
            title: t!("menu.onboard.route.title").into_owned(),
            message: t!("menu.onboard.unavailable_catalog_msg").into_owned(),
            footer_hint: Some(t!("menu.footer.esc_back").into_owned()),
        });
    };
    let mut choices = catalog_choices(&catalog.families)
        .into_iter()
        .filter(|choice| {
            choice.selection.family_id == state.provider.family_id
                && choice.selection.model_id == state.provider.model_id
        })
        .collect::<Vec<_>>();
    choices.sort_by_key(catalog_choice_rank);
    let items = choices
        .into_iter()
        .map(|choice| {
            let route = &choice.selection.route;
            let route_label = route.label.as_deref().unwrap_or(route.route_id.as_str());
            let mut item = MenuItem::new(
                choice.id,
                format!("{route_label} ({})", route.route_id),
                MenuAction::Local(LocalAction::Onboarding(
                    OnboardingAction::SetProviderSelection(Box::new(choice.selection.clone())),
                )),
            )
            .with_description(choice.description);
            if state.provider == choice.selection {
                item = item.with_state(MenuItemState::current());
            }
            item
        })
        .collect::<Vec<_>>();

    MenuBuildResult::Ready(MenuSpec {
        id: MenuId::from(crate::menu::registry::MENU_ONBOARD_ROUTE),
        title: t!("menu.onboard.route.title").into_owned(),
        subtitle: Some(format!(
            "{} / {}",
            state.provider.family_id, state.provider.model_id
        )),
        items,
        tabs: Vec::new(),
        searchable: true,
        search_placeholder: Some(t!("menu.onboard.route.search").into_owned()),
        footer_hint: Some(t!("menu.onboard.route.footer").into_owned()),
        preview: None,
        mode: MenuMode::SingleSelect,
    })
}

pub(super) fn onboarding_edit_item(
    id: &'static str,
    label: impl AsRef<str>,
    value: Option<&str>,
    draft: &'static str,
) -> MenuItem {
    let not_set = t!("onboarding.value_not_set");
    let rendered_value = value
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(not_set.as_ref());
    MenuItem::new(
        id,
        format!("{}: {rendered_value}", label.as_ref()),
        MenuAction::Local(LocalAction::EditComposer(draft.into())),
    )
    .with_description(t!("onboarding.action_edit"))
}

/// Phase 2: the single "Name this profile" row. Shows the user's typed id or,
/// while untouched, the provider-derived suggestion tagged `(suggested)`. Enter
/// pre-fills the composer with `/onboard profile-name <id>` seeded with the
/// current value/suggestion so the user can accept it verbatim or edit it. The
/// draft is dynamic (the suggestion varies), so this row is built inline rather
/// than through `onboarding_edit_item`'s `&'static str` draft.
pub(super) fn onboarding_requested_id_row(state: &OnboardingWizardState) -> MenuItem {
    let label = t!("onboarding.field.profile_name");
    let (rendered_value, seed) = if state.has_requested_id() {
        let typed = state.requested_id.trim().to_owned();
        (typed.clone(), typed)
    } else {
        let suggestion = state.suggested_profile_id();
        (
            t!("onboarding.value_suggested", value = &suggestion).into_owned(),
            suggestion,
        )
    };
    MenuItem::new(
        "onboard.local.requested_id",
        format!("{label}: {rendered_value}"),
        MenuAction::Local(LocalAction::EditComposer(format!(
            "/onboard profile-name {seed}"
        ))),
    )
    .with_description(t!("onboarding.field.profile_name_desc"))
    .with_state(MenuItemState::required(state.has_requested_id()))
}

/// Toggle row (nameable flow) for decision #3: mark this new brain as the
/// machine's global default. Flips [`OnboardingWizardState::make_default`]; the
/// value rides on `profile/local/create` as `make_default`.
pub(super) fn onboarding_make_default_row(state: &OnboardingWizardState) -> MenuItem {
    let value = if state.make_default {
        t!("onboarding.make_default.enabled")
    } else {
        t!("onboarding.make_default.disabled")
    };
    MenuItem::new(
        "onboard.local.make_default",
        format!("{}: {}", t!("onboarding.make_default.label"), value),
        MenuAction::Local(LocalAction::Onboarding(OnboardingAction::SetMakeDefault(
            !state.make_default,
        ))),
    )
    .with_description(t!("onboarding.make_default.desc"))
}

/// The server-saved LLM state for the wizard's effective profile, read from
/// `profile_llm_state` (server truth via `profile/llm/list`). `None` when no
/// state was hydrated yet or it belongs to a different profile.
pub(super) fn onboarding_saved_llm_state<'a>(
    ctx: &MenuContext<'a>,
    state: &OnboardingWizardState,
    current_profile: Option<&str>,
) -> Option<&'a crate::model::ProfileLlmListResult> {
    let effective = state.effective_profile_id(current_profile);
    ctx.app.profile_llm_state.filter(|llm| {
        match (llm.profile_id.as_deref(), effective.as_deref()) {
            (Some(saved), Some(wanted)) => saved == wanted,
            _ => true,
        }
    })
}

pub(super) fn onboarding_saved_primary<'a>(
    ctx: &MenuContext<'a>,
    state: &OnboardingWizardState,
    current_profile: Option<&str>,
) -> Option<&'a LlmConfiguredProvider> {
    onboarding_saved_llm_state(ctx, state, current_profile).and_then(|llm| llm.primary_provider())
}

pub(super) fn non_empty(value: &str) -> Option<&str> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

pub(super) fn saved_family_id(provider: &LlmConfiguredProvider) -> Option<&str> {
    provider
        .family_id
        .as_deref()
        .and_then(non_empty)
        .or_else(|| non_empty(&provider.provider))
}

pub(super) fn saved_model_id(provider: &LlmConfiguredProvider) -> Option<&str> {
    provider
        .model_id
        .as_deref()
        .and_then(non_empty)
        .or_else(|| non_empty(&provider.model))
}

pub(super) fn saved_route_id(provider: &LlmConfiguredProvider) -> Option<&str> {
    provider
        .route_id
        .as_deref()
        .and_then(non_empty)
        .or_else(|| provider.route.as_ref().and_then(|r| non_empty(&r.route_id)))
}

/// Draft-first, saved-fallback display: the wizard's local draft always wins;
/// when it is empty the server-saved value shows with a "(saved)" marker so a
/// configured profile never reads as "not set".
pub(super) fn onboarding_family_label(
    state: &OnboardingWizardState,
    saved: Option<&LlmConfiguredProvider>,
) -> String {
    if let Some(family) = non_empty(&state.provider.family_id) {
        return family.to_owned();
    }
    if let Some(family) = saved.and_then(saved_family_id) {
        return t!("onboarding.value_saved", value = family).into_owned();
    }
    t!("onboarding.value_not_set").into_owned()
}

pub(super) fn onboarding_model_label(
    state: &OnboardingWizardState,
    saved: Option<&LlmConfiguredProvider>,
) -> String {
    if let Some(model) = non_empty(&state.provider.model_id) {
        return model.to_owned();
    }
    if let Some(model) = saved.and_then(saved_model_id) {
        return t!("onboarding.value_saved", value = model).into_owned();
    }
    t!("onboarding.value_not_set").into_owned()
}

pub(super) fn onboarding_route_label(
    state: &OnboardingWizardState,
    saved: Option<&LlmConfiguredProvider>,
) -> String {
    if non_empty(&state.provider.route.route_id).is_some() {
        return state
            .provider
            .route
            .label
            .as_deref()
            .map(|label| format!("{label} ({})", state.provider.route.route_id))
            .unwrap_or_else(|| state.provider.route.route_id.clone());
    }
    if let Some(route) = saved.and_then(saved_route_id) {
        return t!("onboarding.value_saved", value = route).into_owned();
    }
    t!("onboarding.value_not_set").into_owned()
}

pub(super) fn onboarding_model_selected(state: &OnboardingWizardState) -> bool {
    !state.provider.family_id.trim().is_empty() && !state.provider.model_id.trim().is_empty()
}

pub(super) fn onboarding_auth_label(state: &OnboardingWizardState) -> String {
    if state.auth_verified {
        t!("onboarding.auth.verified").into_owned()
    } else if state.auth_code_sent {
        t!("onboarding.auth.code_sent", email = state.email.clone()).into_owned()
    } else if state.has_email() {
        t!("onboarding.auth.email", email = state.email.clone()).into_owned()
    } else {
        t!("onboarding.auth.email_not_set").into_owned()
    }
}

/// M22-D: human label for the staged permission profile in the
/// onboarding menu. Mirrors `permission_profile_items` mode labels
/// so the onboarding step and the `/permissions` menu use the same
/// vocabulary; when a mismatch has been observed the label calls
/// it out so the user knows the server clamped the choice.
pub(super) fn onboarding_permission_profile_label(state: &OnboardingWizardState) -> String {
    use octos_ui_protocol::ui_protocol::PermissionProfileMode;
    let staged = match state.staged_permission_profile.as_ref() {
        Some(update) => update,
        None => return t!("onboarding.permissions.default_hint").into_owned(),
    };
    let mode = staged
        .mode
        .map(|m| match m {
            PermissionProfileMode::ReadOnly => {
                t!("menu.permissions.item.read_only.label").into_owned()
            }
            PermissionProfileMode::WorkspaceWrite => {
                t!("menu.permissions.item.workspace_write.label").into_owned()
            }
            PermissionProfileMode::DangerFullAccess => {
                t!("menu.permissions.item.full_access.label").into_owned()
            }
        })
        .unwrap_or_else(|| t!("onboarding.permissions.mode_unchanged").into_owned());
    let approval = staged
        .approval_policy
        .clone()
        .unwrap_or_else(|| t!("onboarding.permissions.unchanged").into_owned());
    let network = staged
        .network
        .map(|n| match n {
            octos_ui_protocol::ui_protocol::PermissionNetworkPolicy::Allow => {
                t!("onboarding.permissions.network_allowed").into_owned()
            }
            octos_ui_protocol::ui_protocol::PermissionNetworkPolicy::Deny => {
                t!("onboarding.permissions.network_blocked").into_owned()
            }
        })
        .unwrap_or_else(|| t!("onboarding.permissions.network_unchanged").into_owned());
    if let Some(mismatch) = state.permission_profile_mismatch.as_deref() {
        t!(
            "onboarding.permissions.staged_clamped",
            mode = mode,
            approval = approval,
            network = network,
            mismatch = mismatch,
        )
        .into_owned()
    } else {
        t!(
            "onboarding.permissions.staged",
            mode = mode,
            approval = approval,
            network = network,
        )
        .into_owned()
    }
}

pub(super) fn onboarding_local_profile_disabled_reason(
    state: &OnboardingWizardState,
) -> Option<String> {
    // M22-B: email stays required to match the current backend
    // contract for `profile/local/create` (it rejects `""` with
    // `profile_local_invalid_email`). The contract's "optional
    // email metadata" wording is aspirational until the backend
    // accepts empty email; flipping the TUI now would invite the
    // user into a guaranteed-failure submission.
    if !state.has_name() {
        Some(t!("onboarding.disabled.name_empty").into_owned())
    } else if !state.has_username() {
        Some(t!("onboarding.disabled.username_empty").into_owned())
    } else if !state.has_email() {
        Some(t!("onboarding.disabled.email_empty").into_owned())
    } else {
        None
    }
}

pub(super) fn onboarding_finish_disabled_reason(
    ctx: &MenuContext<'_>,
    state: &OnboardingWizardState,
    current_profile: Option<&str>,
) -> Option<String> {
    if state.effective_profile_id(current_profile).is_some() {
        return None;
    }
    if local_profile_create_supported(ctx) {
        return onboarding_local_profile_disabled_reason(state);
    }
    Some(t!("onboarding.disabled.profile_unresolved").into_owned())
}

pub(super) fn onboarding_disabled_reason(
    ctx: &MenuContext<'_>,
    state: &OnboardingWizardState,
    method: &'static str,
) -> Option<String> {
    action_missing_reason(ctx, method).or_else(|| {
        (!state.has_email()).then(|| t!("onboarding.disabled.email_empty").into_owned())
    })
}

pub(super) fn onboarding_verify_disabled_reason(
    ctx: &MenuContext<'_>,
    state: &OnboardingWizardState,
) -> Option<String> {
    action_missing_reason(ctx, APPUI_METHOD_AUTH_VERIFY).or_else(|| {
        if !state.has_email() {
            Some(t!("onboarding.disabled.email_empty").into_owned())
        } else if !state.has_otp_code() {
            Some(t!("onboarding.disabled.otp_empty").into_owned())
        } else {
            None
        }
    })
}

pub(super) fn onboarding_provider_disabled_reason(
    ctx: &MenuContext<'_>,
    state: &OnboardingWizardState,
    method: &'static str,
) -> Option<String> {
    action_missing_reason(ctx, method).or_else(|| {
        // Keyless selections (catalog-keyless family, no keyed route
        // override: local/ollama/vllm) test and save without an API key —
        // don't disable their actions.
        let keyless = state.selection_is_keyless(ctx.app.profile_llm_catalog);
        if !state.selection_ready() {
            Some(t!("onboarding.disabled.provider_incomplete").into_owned())
        } else if !state.has_api_key() && !keyless {
            Some(t!("onboarding.disabled.api_key_empty").into_owned())
        } else {
            None
        }
    })
}

pub(super) fn onboarding_open_session_disabled_reason(
    ctx: &MenuContext<'_>,
    state: &OnboardingWizardState,
    current_profile: Option<&str>,
) -> Option<String> {
    onboarding_finish_disabled_reason(ctx, state, current_profile)
        .or_else(|| {
            (!onboarding_has_saved_primary_provider(ctx, state, current_profile))
                .then(|| t!("onboarding.disabled.save_provider_first").into_owned())
        })
        // M22-C: finish is disabled until workspace validation
        // reports `Valid` so `session/open` never fires against an
        // unverified cwd.
        .or_else(|| onboarding_workspace_disabled_reason(state))
}

pub(super) fn onboarding_workspace_disabled_reason(
    state: &OnboardingWizardState,
) -> Option<String> {
    match &state.workspace_validation {
        crate::model::OnboardingWorkspaceValidation::Valid { .. } => None,
        crate::model::OnboardingWorkspaceValidation::Unvalidated => {
            Some(t!("onboarding.disabled.validate_workspace_first").into_owned())
        }
        crate::model::OnboardingWorkspaceValidation::Validating => {
            Some(t!("onboarding.disabled.workspace_validating").into_owned())
        }
        crate::model::OnboardingWorkspaceValidation::Invalid { reason } => {
            Some(t!("onboarding.disabled.workspace_invalid", reason = reason).into_owned())
        }
    }
}

pub(super) fn onboarding_workspace_display(
    state: &OnboardingWizardState,
    active_workspace: &str,
) -> String {
    match &state.workspace_validation {
        crate::model::OnboardingWorkspaceValidation::Valid { canonical, .. } => canonical.clone(),
        _ => state
            .workspace_candidate
            .clone()
            .or_else(|| {
                let trimmed = active_workspace.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(t!("onboarding.workspace.active", path = trimmed).into_owned())
                }
            })
            .unwrap_or_else(|| t!("onboarding.workspace.unset").into_owned()),
    }
}

pub(super) fn onboarding_workspace_status_label(state: &OnboardingWizardState) -> String {
    match &state.workspace_validation {
        crate::model::OnboardingWorkspaceValidation::Unvalidated => {
            t!("onboarding.workspace.status_unvalidated").into_owned()
        }
        crate::model::OnboardingWorkspaceValidation::Validating => {
            t!("onboarding.workspace.status_validating").into_owned()
        }
        crate::model::OnboardingWorkspaceValidation::Valid {
            writable,
            has_workspace_toml,
            ..
        } => {
            let writable_label = if *writable {
                t!("onboarding.workspace.writable").into_owned()
            } else {
                t!("onboarding.workspace.read_only").into_owned()
            };
            let toml_label = if *has_workspace_toml {
                t!("onboarding.workspace.toml_present").into_owned()
            } else {
                String::new()
            };
            t!(
                "onboarding.workspace.status_ok",
                writable = writable_label,
                toml = toml_label,
            )
            .into_owned()
        }
        crate::model::OnboardingWorkspaceValidation::Invalid { reason } => {
            t!("onboarding.workspace.status_invalid", reason = reason).into_owned()
        }
    }
}

pub(super) fn onboarding_has_saved_primary_provider(
    ctx: &MenuContext<'_>,
    state: &OnboardingWizardState,
    current_profile: Option<&str>,
) -> bool {
    state.provider_saved
        || ctx
            .app
            .profile_llm_state
            .filter(|llm| {
                current_profile.is_none()
                    || llm
                        .profile_id
                        .as_deref()
                        .is_none_or(|profile_id| Some(profile_id) == current_profile)
            })
            .and_then(|llm| llm.primary_provider())
            // key_satisfied, not has_api_key: a rehydrated keyless primary
            // publishes has_api_key=false and must not disable the finish /
            // open-session rows after a TUI restart (red-team, octoscode#562).
            .is_some_and(|provider| provider.key_satisfied())
}

pub(super) fn onboarding_provider_test_label(state: &OnboardingWizardState) -> String {
    match state.provider_pending {
        Some(OnboardingProviderPending::Test) => {
            t!("onboarding.provider.test_testing").into_owned()
        }
        Some(OnboardingProviderPending::Save) => {
            t!("onboarding.provider.test_unavailable_saving").into_owned()
        }
        None if state.provider_tested => t!("onboarding.provider.tested").into_owned(),
        None if state.provider_test_failure_reason.is_some() => {
            // M22-E: surface the typed test failure so the user
            // sees what went wrong and knows to edit the key or
            // pick a different route.
            let reason = state
                .provider_test_failure_reason
                .as_deref()
                .unwrap_or_default();
            t!("onboarding.provider.test_failed", reason = reason).into_owned()
        }
        None => t!("onboarding.provider.test").into_owned(),
    }
}

pub(super) fn onboarding_provider_save_label(state: &OnboardingWizardState) -> String {
    match state.provider_pending {
        Some(OnboardingProviderPending::Save) => t!("onboarding.provider.saving").into_owned(),
        Some(OnboardingProviderPending::Test) => {
            t!("onboarding.provider.save_unavailable_testing").into_owned()
        }
        // Lane mode (bare `/research add`): the Save routes to a sub-provider
        // lane, and any earlier primary-save checkmark state is not about THIS
        // flow — say what the button will actually do.
        None if state.research_lane_intent => {
            t!("onboarding.provider.save_research_lane").into_owned()
        }
        None if state.provider_saved && state.provider_tested => {
            t!("onboarding.provider.saved").into_owned()
        }
        None => t!("onboarding.provider.save").into_owned(),
    }
}

/// The RPC gating the wizard's Save row: a research-lane save dispatches
/// `profile/sub_providers/upsert`, not `profile/llm/upsert` (PR384) — gate
/// (and word the missing-capability reason around) the method it will use.
pub(super) fn onboarding_save_capability_method(state: &OnboardingWizardState) -> &'static str {
    if state.research_lane_intent {
        crate::model::APPUI_METHOD_PROFILE_SUB_PROVIDERS_UPSERT
    } else {
        APPUI_METHOD_PROFILE_LLM_UPSERT
    }
}

pub(super) fn onboarding_provider_fallback_label(state: &OnboardingWizardState) -> String {
    match state.provider_pending {
        Some(OnboardingProviderPending::Save) => t!("onboarding.provider.saving").into_owned(),
        Some(OnboardingProviderPending::Test) => {
            t!("onboarding.provider.fallback_unavailable_testing").into_owned()
        }
        None => t!("onboarding.provider.add_fallback").into_owned(),
    }
}

pub(super) fn onboarding_provider_saved_status_label(state: &OnboardingWizardState) -> String {
    if let (Some(target), Some(label)) = (
        state.last_saved_provider_target,
        state.last_saved_provider_label.as_deref(),
    ) {
        t!(
            "onboarding.provider.saved_status_target",
            target = save_target_label(target),
            label = label,
        )
        .into_owned()
    } else if let Some(label) = state.saved_primary_provider_label.as_deref() {
        t!("onboarding.provider.saved_status_primary", label = label,).into_owned()
    } else {
        t!("onboarding.provider.saved_status_none").into_owned()
    }
}

pub(super) fn save_target_label(target: OnboardingProviderSaveTarget) -> String {
    match target {
        OnboardingProviderSaveTarget::Primary => t!("onboarding.provider.primary").into_owned(),
        OnboardingProviderSaveTarget::Fallback => t!("onboarding.provider.fallback").into_owned(),
        OnboardingProviderSaveTarget::ResearchLane => {
            t!("onboarding.provider.research_lane").into_owned()
        }
    }
}

pub(super) fn onboarding_provider_test_state(state: &OnboardingWizardState) -> MenuItemState {
    MenuItemState {
        checked: state.provider_tested.then_some(true),
        loading: state.provider_pending == Some(OnboardingProviderPending::Test),
        ..MenuItemState::default()
    }
}

pub(super) fn onboarding_provider_save_state(state: &OnboardingWizardState) -> MenuItemState {
    MenuItemState {
        checked: (state.provider_saved && state.provider_tested).then_some(true),
        loading: state.provider_pending == Some(OnboardingProviderPending::Save),
        ..MenuItemState::default()
    }
}

pub(super) fn onboarding_fetch_models_disabled_reason(
    ctx: &MenuContext<'_>,
    state: &OnboardingWizardState,
) -> Option<String> {
    action_missing_reason(ctx, APPUI_METHOD_PROFILE_LLM_FETCH_MODELS).or_else(|| {
        let route = &state.provider.route;
        (route.route_id.trim().is_empty()
            && route
                .base_url
                .as_deref()
                .is_none_or(|url| url.trim().is_empty()))
        .then(|| "route id or base url is required".into())
    })
}

pub(super) fn onboarding_preview_rows(
    state: &OnboardingWizardState,
    current_profile: Option<&str>,
) -> Vec<MenuPreviewRow> {
    vec![
        MenuPreviewRow {
            label: "name".into(),
            value: if state.has_name() {
                state.name.clone()
            } else {
                "<unset>".into()
            },
        },
        MenuPreviewRow {
            label: "username".into(),
            value: if state.has_username() {
                state.username.clone()
            } else {
                "<unset>".into()
            },
        },
        MenuPreviewRow {
            label: "profile".into(),
            value: state.profile_label(current_profile),
        },
        MenuPreviewRow {
            label: "email".into(),
            value: if state.has_email() {
                state.email.clone()
            } else {
                "<unset>".into()
            },
        },
        MenuPreviewRow {
            label: "auth".into(),
            value: if state.auth_verified {
                "verified".into()
            } else if state.auth_code_sent {
                "code sent".into()
            } else {
                "not verified".into()
            },
        },
        MenuPreviewRow {
            label: "provider".into(),
            value: state.provider_label(),
        },
        MenuPreviewRow {
            label: "api_key".into(),
            value: if state.has_api_key() {
                state.api_key_label().into()
            } else {
                "<unset>".into()
            },
        },
        MenuPreviewRow {
            label: "saved".into(),
            value: state.provider_saved.to_string(),
        },
        MenuPreviewRow {
            label: "last".into(),
            value: state
                .last_message
                .clone()
                .unwrap_or_else(|| "open /onboard to begin".into()),
        },
    ]
}

#[derive(Debug, Clone)]
pub(super) struct CatalogChoice {
    id: String,
    label: String,
    description: String,
    selection: LlmSelectionConfig,
}

pub(super) fn onboarding_catalog_items(
    ctx: &MenuContext<'_>,
    state: &OnboardingWizardState,
) -> Vec<MenuItem> {
    catalog_menu_items(
        ctx,
        state,
        "onboard.catalog",
        "run Refresh dashboard provider catalog first",
    )
}

pub(super) fn catalog_menu_items(
    ctx: &MenuContext<'_>,
    state: &OnboardingWizardState,
    id_prefix: &str,
    missing_reason: &'static str,
) -> Vec<MenuItem> {
    let Some(catalog) = ctx.app.profile_llm_catalog else {
        return vec![
            MenuItem::new(
                format!("{id_prefix}.empty"),
                "Provider catalog: not loaded",
                MenuAction::Noop,
            )
            .disabled(missing_reason),
        ];
    };

    let mut choices = catalog_choices(&catalog.families);
    choices.sort_by_key(catalog_choice_rank);
    choices
        .into_iter()
        .take(12)
        .map(|choice| {
            let item_id = format!("{id_prefix}.{}", choice.id);
            let mut item = MenuItem::new(
                item_id,
                choice.label,
                MenuAction::Local(LocalAction::Onboarding(
                    OnboardingAction::SetProviderSelection(Box::new(choice.selection.clone())),
                )),
            )
            .with_description(choice.description);
            if state.provider == choice.selection {
                item = item.with_state(MenuItemState::current());
            }
            item
        })
        .collect()
}

pub(super) fn catalog_choice_rank(choice: &CatalogChoice) -> (u8, String) {
    let route_id = choice.selection.route.route_id.as_str();
    let family = choice.selection.family_id.as_str();
    let score = match (family, route_id) {
        // Kimi Code subscription route (k3 / kimi-for-coding) ties with the
        // AutoDL kimi proxy at the top of the picker.
        ("moonshot", "kimi-code") => 0,
        ("moonshot", "autodl") => 0,
        ("minimax", "wisemodel") => 1,
        ("deepseek", "autodl") => 2,
        ("deepseek", _) => 3,
        ("openai", _) => 4,
        ("anthropic", _) => 5,
        _ => 9,
    };
    (score, choice.label.clone())
}

pub(super) fn catalog_choices(families: &serde_json::Map<String, Value>) -> Vec<CatalogChoice> {
    let mut choices = Vec::new();
    for (family_id, family) in families {
        let family_env = family
            .get("env")
            .and_then(Value::as_str)
            .filter(|env| !env.is_empty())
            .map(str::to_owned);
        let family_api_type = family
            .get("api_type")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .map(str::to_owned);
        let Some(models) = family.get("models").and_then(Value::as_array) else {
            continue;
        };
        for model in models {
            let Some(model_id) = model.get("id").and_then(Value::as_str) else {
                continue;
            };
            if let Some(endpoints) = model.get("endpoints").and_then(Value::as_array) {
                for endpoint in endpoints {
                    choices.push(catalog_endpoint_choice(
                        family_id,
                        model_id,
                        model,
                        family_env.clone(),
                        family_api_type.clone(),
                        endpoint,
                    ));
                }
            } else {
                let route_id = family_id.clone();
                let api_type = model
                    .get("api_type")
                    .and_then(Value::as_str)
                    .filter(|t| !t.is_empty())
                    .map(str::to_owned)
                    .or_else(|| family_api_type.clone())
                    .or_else(|| Some("openai".into()));
                let selection = LlmSelectionConfig {
                    family_id: family_id.clone(),
                    model_id: model_id.to_owned(),
                    route: LlmRouteConfig {
                        route_id: route_id.clone(),
                        label: Some("Official API".into()),
                        base_url: None,
                        api_key_env: family_env.clone(),
                        api_type,
                    },
                    model_hints: model.get("model_hints").cloned(),
                    cost_per_m: model.get("cost_per_m").cloned(),
                    strong: model.get("strong").and_then(Value::as_bool),
                };
                choices.push(CatalogChoice {
                    id: format!("onboard.catalog.{family_id}.{model_id}.{route_id}"),
                    label: format!("{family_id} / {model_id}"),
                    description: format!(
                        "Official route{}",
                        family_env
                            .as_deref()
                            .map(|env| format!("; key env {env}"))
                            .unwrap_or_default()
                    ),
                    selection,
                });
            }
        }
    }
    choices
}

pub(super) fn catalog_endpoint_choice(
    family_id: &str,
    model_id: &str,
    model: &Value,
    family_env: Option<String>,
    family_api_type: Option<String>,
    endpoint: &Value,
) -> CatalogChoice {
    let route_id = endpoint
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or(family_id)
        .to_owned();
    let label = endpoint
        .get("label")
        .and_then(Value::as_str)
        .unwrap_or("Official API")
        .to_owned();
    let base_url = endpoint
        .get("base_url")
        .and_then(Value::as_str)
        .filter(|url| !url.is_empty())
        .map(str::to_owned);
    let api_key_env = endpoint
        .get("api_key_env")
        .and_then(Value::as_str)
        .filter(|env| !env.is_empty())
        .map(str::to_owned)
        .or(family_env);
    let api_type = endpoint
        .get("api_type")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            model
                .get("api_type")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
                .map(str::to_owned)
        })
        .or(family_api_type)
        .or_else(|| Some("openai".into()));
    let selection = LlmSelectionConfig {
        family_id: family_id.to_owned(),
        model_id: model_id.to_owned(),
        route: LlmRouteConfig {
            route_id: route_id.clone(),
            label: Some(label.clone()),
            base_url: base_url.clone(),
            api_key_env: api_key_env.clone(),
            api_type,
        },
        model_hints: model.get("model_hints").cloned(),
        cost_per_m: model.get("cost_per_m").cloned(),
        strong: model.get("strong").and_then(Value::as_bool),
    };
    CatalogChoice {
        id: format!("onboard.catalog.{family_id}.{model_id}.{route_id}"),
        label: format!("{family_id} / {model_id} via {label}"),
        description: [
            base_url.map(|url| format!("base {url}")),
            api_key_env.map(|env| format!("key env {env}")),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("; "),
        selection,
    }
}

pub(super) fn login_menu(ctx: &MenuContext<'_>) -> MenuBuildResult {
    if !supports_any_method(ctx, crate::menu::registry::APPUI_LOGIN_MENU_METHODS_ANY) {
        return MenuBuildResult::Unavailable(MenuStatusSpec {
            id: MenuId::from(MENU_LOGIN),
            title: t!("menu.login.unavailable_title").into_owned(),
            message: method_missing_reason(ctx, APPUI_METHOD_AUTH_STATUS),
            footer_hint: Some(t!("menu.footer.esc_close").into_owned()),
        });
    }

    let default_state;
    let state = if let Some(state) = ctx.app.onboarding {
        state
    } else {
        default_state = OnboardingWizardState::default();
        &default_state
    };

    let mut items = vec![
        MenuItem::new(
            "login.status",
            t!("menu.login.item.auth_status.label"),
            MenuAction::send_appui(AppUiCommand::AuthStatus(AuthStatusParams::default())),
        )
        .with_description(t!("menu.protocol.uses_method", method = "auth/status"))
        .maybe_disabled(action_missing_reason(ctx, APPUI_METHOD_AUTH_STATUS)),
        MenuItem::new(
            "login.me",
            t!("menu.login.item.current_account.label"),
            MenuAction::send_appui(AppUiCommand::AuthMe(AuthMeParams {
                token: state.auth_token.clone(),
            })),
        )
        .with_description(t!("menu.protocol.uses_method", method = "auth/me"))
        .maybe_disabled(action_missing_reason(ctx, APPUI_METHOD_AUTH_ME)),
        MenuItem::new(
            "login.logout",
            t!("menu.login.item.logout.label"),
            MenuAction::send_appui(AppUiCommand::AuthLogout(AuthLogoutParams {
                token: state.auth_token.clone(),
            })),
        )
        .with_description(t!("menu.protocol.uses_method", method = "auth/logout"))
        .maybe_disabled(action_missing_reason(ctx, APPUI_METHOD_AUTH_LOGOUT)),
    ];

    if !local_profile_create_supported(ctx)
        && ctx
            .availability
            .supports_method(APPUI_METHOD_AUTH_SEND_CODE)
        && ctx.availability.supports_method(APPUI_METHOD_AUTH_VERIFY)
    {
        items.push(
            MenuItem::new(
                "login.email",
                if state.has_email() {
                    format!("Email: {}", state.email)
                } else {
                    "Email: not set".into()
                },
                MenuAction::Noop,
            )
            .with_description(t!("menu.login.item.email.desc")),
        );
        items.push(
            MenuItem::new(
                "login.otp.send",
                t!("menu.login.item.otp_send.label"),
                MenuAction::Local(LocalAction::Onboarding(OnboardingAction::SendCode)),
            )
            .with_description(t!("menu.protocol.uses_method", method = "auth/send_code"))
            .maybe_disabled(onboarding_disabled_reason(
                ctx,
                state,
                APPUI_METHOD_AUTH_SEND_CODE,
            )),
        );
        items.push(
            MenuItem::new(
                "login.code",
                if state.has_otp_code() {
                    t!("menu.login.item.otp_code_set.label").into_owned()
                } else {
                    t!("menu.login.item.otp_code_unset.label").into_owned()
                },
                MenuAction::Noop,
            )
            .with_description(t!("menu.login.item.otp_code.desc")),
        );
        items.push(
            MenuItem::new(
                "login.otp.verify",
                t!("menu.login.item.otp_verify.label"),
                MenuAction::Local(LocalAction::Onboarding(OnboardingAction::VerifyCode)),
            )
            .with_description(t!("menu.protocol.uses_method", method = "auth/verify"))
            .maybe_disabled(onboarding_verify_disabled_reason(ctx, state)),
        );
    }

    MenuBuildResult::Ready(MenuSpec {
        id: MenuId::from(MENU_LOGIN),
        title: t!("menu.login.title").into_owned(),
        subtitle: Some(t!("menu.login.subtitle").into_owned()),
        items,
        tabs: Vec::new(),
        searchable: false,
        search_placeholder: None,
        footer_hint: Some(t!("menu.footer.enter_run_esc_close").into_owned()),
        preview: Some(MenuPreview::KeyValues {
            title: Some(t!("menu.login.preview_title").into_owned()),
            rows: [
                MenuPreviewRow {
                    label: "email".into(),
                    value: if state.has_email() {
                        state.email.clone()
                    } else {
                        "<unset>".into()
                    },
                },
                MenuPreviewRow {
                    label: "otp".into(),
                    value: if state.has_otp_code() {
                        "set".into()
                    } else {
                        "<unset>".into()
                    },
                },
                MenuPreviewRow {
                    label: "auth".into(),
                    value: if state.auth_verified {
                        "verified".into()
                    } else if state.auth_code_sent {
                        "code sent".into()
                    } else {
                        "not verified".into()
                    },
                },
            ]
            .into_iter()
            .chain(
                [
                    APPUI_METHOD_AUTH_STATUS,
                    APPUI_METHOD_AUTH_SEND_CODE,
                    APPUI_METHOD_AUTH_VERIFY,
                    APPUI_METHOD_AUTH_ME,
                    APPUI_METHOD_AUTH_LOGOUT,
                ]
                .into_iter()
                .map(|method| permission_method_row(ctx, method)),
            )
            .collect(),
        }),
        mode: MenuMode::SingleSelect,
    })
}

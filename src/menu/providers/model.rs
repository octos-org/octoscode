use super::*;

/// `/research` — the named provider lanes (`sub_providers`) backing the isolated
/// deep_research pipeline router. Lists configured lanes (select a lane to
/// remove it), plus an "Add a lane" row that pre-fills the `/research add`
/// inline command. Changes are restart-to-apply on a pinned solo profile.
pub(super) fn research_menu(ctx: &MenuContext<'_>) -> MenuBuildResult {
    let can_list = ctx
        .availability
        .supports_method(crate::model::APPUI_METHOD_PROFILE_SUB_PROVIDERS_LIST);
    let can_remove = ctx
        .availability
        .supports_method(crate::model::APPUI_METHOD_PROFILE_SUB_PROVIDERS_REMOVE);
    let can_upsert = ctx
        .availability
        .supports_method(crate::model::APPUI_METHOD_PROFILE_SUB_PROVIDERS_UPSERT);
    // Target the ACTIVE profile (the same resolver the inline /research dispatcher
    // uses via `active_profile_id`). Do NOT prefer the cached list's profile —
    // after a profile switch the cache lags, and targeting it would list/mutate
    // the wrong profile.
    let profile_id = ctx.app.current_profile.map(str::to_owned);

    let refresh_action = if can_list {
        MenuAction::send_appui(AppUiCommand::ProfileSubProvidersList(
            crate::model::SubProvidersListParams {
                profile_id: profile_id.clone(),
            },
        ))
    } else {
        MenuAction::Noop
    };
    let mut refresh = MenuItem::new(
        "research.refresh",
        t!("menu.research.item.refresh.label"),
        refresh_action,
    )
    .with_description(t!("menu.research.item.refresh.desc"));
    if !can_list {
        refresh = refresh.disabled(method_missing_reason(
            ctx,
            crate::model::APPUI_METHOD_PROFILE_SUB_PROVIDERS_LIST,
        ));
    }
    let mut items = vec![refresh];

    // Only show lanes we KNOW belong to the active profile: the server always
    // echoes the resolved profile in the list result, so a cache left over from a
    // different (e.g. pre-switch) profile is withheld rather than shown as if it
    // were this profile's. When the active profile is unresolvable locally
    // (`profile_id` None, e.g. before runtime status arrives) we DON'T trust the
    // cache — showing it would let a removal target the server's default profile,
    // not the one the user thinks they're viewing. Hidden-until-resolved is the
    // safe choice; the stale hint tells the user to Refresh once resolved.
    let cached_matches_active = profile_id.is_some()
        && ctx
            .app
            .sub_providers_state
            .map(|state| state.profile_id.as_deref() == profile_id.as_deref())
            .unwrap_or(false);
    let lanes: &[crate::model::SubProviderView] = if cached_matches_active {
        ctx.app
            .sub_providers_state
            .map(|state| state.sub_providers.as_slice())
            .unwrap_or_default()
    } else {
        &[]
    };
    if lanes.is_empty() {
        // Distinguish "this profile has no lanes" from "we're showing a stale/
        // unloaded cache" — the latter tells the user to Refresh rather than
        // implying the profile is empty.
        let item = if cached_matches_active {
            MenuItem::new(
                "research.empty",
                t!("menu.research.item.empty.label"),
                MenuAction::Noop,
            )
            .disabled(t!("menu.research.item.empty.desc").into_owned())
        } else {
            MenuItem::new(
                "research.stale",
                t!("menu.research.item.stale.label"),
                MenuAction::Noop,
            )
            .disabled(t!("menu.research.item.stale.desc").into_owned())
        };
        items.push(item);
    } else {
        for (idx, lane) in lanes.iter().enumerate() {
            let label = format!(
                "{} — {}{}",
                lane.key,
                lane.provider.as_deref().unwrap_or("?"),
                lane.model
                    .as_deref()
                    .map(|m| format!("/{m}"))
                    .unwrap_or_default()
            );
            // Open a Yes/No confirm that CAPTURES this row's profile (the profile
            // whose lanes are on screen). A bare composer draft carries no
            // profile, so a profile switch between select and Enter would retarget
            // the delete; binding `profile_id` here makes that impossible, and the
            // confirm keeps a lane deletion from being a single accidental
            // keystroke. Lanes only render when `profile_id` is Some (the
            // display-match above), so the captured profile is always resolved.
            let action = if can_remove {
                MenuAction::Local(crate::menu::types::LocalAction::RequestRemoveResearchLane(
                    Box::new(crate::model::ResearchLaneRemoval {
                        profile_id: profile_id.clone(),
                        key: lane.key.clone(),
                    }),
                ))
            } else {
                MenuAction::Noop
            };
            let mut item = MenuItem::new(format!("research.lane.{idx}"), label, action)
                .with_description(t!("menu.research.item.lane.desc"));
            if !can_remove {
                item = item.disabled(method_missing_reason(
                    ctx,
                    crate::model::APPUI_METHOD_PROFILE_SUB_PROVIDERS_REMOVE,
                ));
            }
            items.push(item);
        }
    }

    let mut add = MenuItem::new(
        "research.add",
        t!("menu.research.item.add.label"),
        if can_upsert {
            // Open the add-lane wizard directly (the bare `/research add` path:
            // set research_lane_intent + open the model picker) instead of
            // dumping "/research add " into the composer for the user to
            // complete by hand.
            MenuAction::Local(crate::menu::types::LocalAction::RunSlashCommand(
                "/research add".to_string(),
            ))
        } else {
            MenuAction::Noop
        },
    )
    .with_description(t!("menu.research.item.add.desc"));
    if !can_upsert {
        add = add.disabled(method_missing_reason(
            ctx,
            crate::model::APPUI_METHOD_PROFILE_SUB_PROVIDERS_UPSERT,
        ));
    }
    items.push(add);

    MenuBuildResult::Ready(MenuSpec {
        id: MenuId::from(crate::menu::registry::MENU_RESEARCH),
        title: t!("menu.research.title").into_owned(),
        subtitle: Some(t!("menu.research.subtitle").into_owned()),
        items,
        tabs: Vec::new(),
        searchable: false,
        search_placeholder: None,
        footer_hint: Some(t!("menu.research.footer").into_owned()),
        preview: None,
        mode: MenuMode::SingleSelect,
    })
}

/// Yes/No confirm for removing the staged research lane. Yes sends
/// `profile/sub_providers/remove` with the profile + key CAPTURED when the row
/// was selected (not re-resolved now), so a profile switch while the confirm is
/// open cannot retarget the delete. The mutation result refreshes the lane list
/// through the standard apply path.
pub(super) fn research_remove_confirm_menu(ctx: &MenuContext<'_>) -> MenuBuildResult {
    let staged = ctx
        .app
        .onboarding
        .and_then(|onboarding| onboarding.pending_research_lane_removal.clone());
    // A staged removal must carry a resolved profile — lanes only render when the
    // active profile is Some, so this is always true today. Treat a None-profile
    // stage as "nothing staged" rather than firing a `profile_id: None` remove
    // (which the server would resolve to its DEFAULT profile): a defensive
    // tripwire pinning the capture-site invariant this change relies on.
    let Some(request) = staged.filter(|request| request.profile_id.is_some()) else {
        return MenuBuildResult::Unavailable(MenuStatusSpec {
            id: MenuId::from(crate::menu::registry::MENU_RESEARCH_REMOVE_CONFIRM),
            title: t!("menu.research_remove.title").into_owned(),
            message: t!("menu.research_remove.item.empty.label").into_owned(),
            footer_hint: Some(t!("menu.footer.esc_back").into_owned()),
        });
    };
    let can_remove = ctx
        .availability
        .supports_method(crate::model::APPUI_METHOD_PROFILE_SUB_PROVIDERS_REMOVE);
    let mut yes = MenuItem::new(
        "research.remove.yes",
        t!(
            "menu.research_remove.confirm.yes",
            lane = request.key.clone()
        ),
        if can_remove {
            MenuAction::send_appui(AppUiCommand::ProfileSubProvidersRemove(
                crate::model::SubProvidersRemoveParams {
                    profile_id: request.profile_id.clone(),
                    key: request.key.clone(),
                },
            ))
        } else {
            MenuAction::Noop
        },
    )
    .with_description(t!("menu.research_remove.confirm.yes_desc"));
    // Gate the row that FIRES the delete, not just the lane row that staged it —
    // the server can drop the remove capability while this confirm is open.
    if !can_remove {
        yes = yes.disabled(method_missing_reason(
            ctx,
            crate::model::APPUI_METHOD_PROFILE_SUB_PROVIDERS_REMOVE,
        ));
    }
    let items = vec![
        yes,
        MenuItem::new(
            "research.remove.no",
            t!("menu.research_remove.confirm.no"),
            MenuAction::Close,
        ),
    ];
    MenuBuildResult::Ready(MenuSpec {
        id: MenuId::from(crate::menu::registry::MENU_RESEARCH_REMOVE_CONFIRM),
        title: t!("menu.research_remove.confirm.title", lane = request.key).into_owned(),
        subtitle: Some(t!("menu.research_remove.confirm.subtitle").into_owned()),
        items,
        tabs: Vec::new(),
        searchable: false,
        search_placeholder: None,
        footer_hint: Some(t!("menu.footer.esc_back").into_owned()),
        preview: None,
        mode: MenuMode::SingleSelect,
    })
}

/// `key — provider/model` summary for a configured lane (occupancy line in the
/// lane-key picker; same shape as the `/research` menu's lane rows).
pub(super) fn research_lane_summary(lane: &crate::model::SubProviderView) -> String {
    format!(
        "{}{}",
        lane.provider.as_deref().unwrap_or("?"),
        lane.model
            .as_deref()
            .map(|m| format!("/{m}"))
            .unwrap_or_default()
    )
}

/// Lane-key picker for the wizard's research-lane Save (PR384 review P1-b):
/// deep_research's palette requests lanes by the LITERAL keys `cheap`/`strong`
/// (octos `contract_for`), so the guided flow must land the save on one of
/// those — a family-id key would create a lane the router never selects. Rows
/// show current occupancy (display-matched to the active profile, same rule as
/// `research_menu`) so replacing an existing lane is visible BEFORE the save
/// fires (P3-e). Custom keys remain available via the inline
/// `/research add <key> <provider> <model>` form.
pub(super) fn research_lane_key_menu(ctx: &MenuContext<'_>) -> MenuBuildResult {
    let staged_label = ctx
        .app
        .onboarding
        .map(|onboarding| onboarding.provider_label())
        .unwrap_or_default();
    let can_upsert = ctx
        .availability
        .supports_method(crate::model::APPUI_METHOD_PROFILE_SUB_PROVIDERS_UPSERT);
    // Occupancy: only trust the lane cache when it provably belongs to the
    // active profile (the `research_menu` display-match). A cold or foreign
    // cache renders the bare key rather than another profile's occupancy.
    let profile_id = ctx.app.current_profile;
    let cached_matches_active = profile_id.is_some()
        && ctx
            .app
            .sub_providers_state
            .map(|state| state.profile_id.as_deref() == profile_id)
            .unwrap_or(false);
    let occupancy = |key: &str| -> Option<String> {
        if !cached_matches_active {
            return None;
        }
        let lanes = ctx
            .app
            .sub_providers_state
            .map(|state| state.sub_providers.as_slice())
            .unwrap_or_default();
        Some(match lanes.iter().find(|lane| lane.key == key) {
            Some(lane) => t!(
                "menu.research_lane_key.occupied",
                current = research_lane_summary(lane)
            )
            .into_owned(),
            None => t!("menu.research_lane_key.vacant").into_owned(),
        })
    };
    let mut items = Vec::new();
    for (key, desc) in [
        (
            "cheap",
            t!("menu.research_lane_key.item.cheap.desc").into_owned(),
        ),
        (
            "strong",
            t!("menu.research_lane_key.item.strong.desc").into_owned(),
        ),
    ] {
        let label = match occupancy(key) {
            Some(occupancy) => format!("{key} — {occupancy}"),
            None => key.to_string(),
        };
        let mut item = MenuItem::new(
            format!("research.lane_key.{key}"),
            label,
            if can_upsert {
                MenuAction::Local(crate::menu::types::LocalAction::SaveResearchLaneAs(
                    key.to_string(),
                ))
            } else {
                MenuAction::Noop
            },
        )
        .with_description(desc);
        if !can_upsert {
            item = item.disabled(method_missing_reason(
                ctx,
                crate::model::APPUI_METHOD_PROFILE_SUB_PROVIDERS_UPSERT,
            ));
        }
        items.push(item);
    }
    MenuBuildResult::Ready(MenuSpec {
        id: MenuId::from(crate::menu::registry::MENU_RESEARCH_LANE_KEY),
        title: t!("menu.research_lane_key.title").into_owned(),
        subtitle: Some(t!("menu.research_lane_key.subtitle", provider = staged_label).into_owned()),
        items,
        tabs: Vec::new(),
        searchable: false,
        search_placeholder: None,
        footer_hint: Some(t!("menu.footer.esc_back").into_owned()),
        preview: None,
        mode: MenuMode::SingleSelect,
    })
}

/// `/undo` picker (#1768): the ACTIVE session's workspace snapshot undo
/// points, newest first. Selecting a row stages a restore and opens the
/// Yes/No confirm with the session + snapshot CAPTURED at build time.
pub(super) fn undo_menu(ctx: &MenuContext<'_>) -> MenuBuildResult {
    let can_list = ctx
        .availability
        .supports_method(crate::model::APPUI_METHOD_SNAPSHOT_LIST);
    let can_restore = ctx
        .availability
        .supports_method(crate::model::APPUI_METHOD_SNAPSHOT_RESTORE);
    let session_id = ctx.app.selected_session_id.cloned();

    let refresh_action = match (can_list, session_id.as_ref()) {
        (true, Some(session_id)) => MenuAction::send_appui(AppUiCommand::SnapshotList(
            crate::model::SnapshotListParams {
                session_id: session_id.clone(),
            },
        )),
        _ => MenuAction::Noop,
    };
    let mut refresh = MenuItem::new(
        "undo.refresh",
        t!("menu.undo.item.refresh.label"),
        refresh_action,
    )
    .with_description(t!("menu.undo.item.refresh.desc"));
    if !can_list {
        refresh = refresh.disabled(method_missing_reason(
            ctx,
            crate::model::APPUI_METHOD_SNAPSHOT_LIST,
        ));
    }
    let mut items = vec![refresh];

    // Display-match: only show a cache that belongs to the ACTIVE session —
    // a stale list from another session must never stage a restore here.
    let cached = ctx.app.snapshots_state.filter(|state| {
        state.session_id.is_some() && state.session_id.as_ref() == session_id.as_ref()
    });
    match cached {
        None => {
            items.push(
                MenuItem::new(
                    "undo.stale",
                    t!("menu.undo.item.stale.label"),
                    MenuAction::Noop,
                )
                .disabled(t!("menu.undo.item.stale.desc").into_owned()),
            );
        }
        Some(state) if !state.available => {
            items.push(
                MenuItem::new(
                    "undo.unavailable",
                    t!("menu.undo.item.unavailable.label"),
                    MenuAction::Noop,
                )
                .disabled(t!("menu.undo.item.unavailable.desc").into_owned()),
            );
        }
        Some(state) => {
            if !state.enabled {
                items.push(
                    MenuItem::new(
                        "undo.disabled_hint",
                        t!("menu.undo.item.disabled.label"),
                        MenuAction::Noop,
                    )
                    .disabled(t!("menu.undo.item.disabled.desc").into_owned()),
                );
            }
            if state.snapshots.is_empty() {
                items.push(
                    MenuItem::new(
                        "undo.empty",
                        t!("menu.undo.item.empty.label"),
                        MenuAction::Noop,
                    )
                    .disabled(t!("menu.undo.item.empty.desc").into_owned()),
                );
            }
            for (idx, snap) in state.snapshots.iter().enumerate() {
                let short = &snap.id[..snap.id.len().min(8)];
                let label = format!(
                    "{} · {} · {}",
                    short,
                    if snap.label.is_empty() {
                        "snapshot"
                    } else {
                        &snap.label
                    },
                    snapshot_age(snap.timestamp_unix)
                );
                let action = match (can_restore, session_id.as_ref()) {
                    (true, Some(session_id)) => {
                        MenuAction::Local(crate::menu::types::LocalAction::RequestRestoreSnapshot(
                            Box::new(crate::model::SnapshotRestoreRequest {
                                session_id: session_id.clone(),
                                snapshot_id: snap.id.clone(),
                                label: label.clone(),
                            }),
                        ))
                    }
                    _ => MenuAction::Noop,
                };
                let mut item = MenuItem::new(format!("undo.snap.{idx}"), label, action)
                    .with_description(t!("menu.undo.item.snap.desc"));
                if !can_restore {
                    item = item.disabled(method_missing_reason(
                        ctx,
                        crate::model::APPUI_METHOD_SNAPSHOT_RESTORE,
                    ));
                }
                items.push(item);
            }
        }
    }

    MenuBuildResult::Ready(MenuSpec {
        id: MenuId::from(crate::menu::registry::MENU_UNDO),
        title: t!("menu.undo.title").into_owned(),
        subtitle: Some(t!("menu.undo.subtitle").into_owned()),
        items,
        tabs: Vec::new(),
        searchable: false,
        search_placeholder: None,
        footer_hint: Some(t!("menu.undo.footer").into_owned()),
        preview: None,
        mode: MenuMode::SingleSelect,
    })
}

/// Rough relative age for a snapshot row ("just now" / "3m" / "2h" / "5d").
pub(super) fn snapshot_age(timestamp_unix: i64) -> String {
    let now = chrono::Utc::now().timestamp();
    let delta = (now - timestamp_unix).max(0);
    if delta < 60 {
        t!("menu.undo.age.just_now").into_owned()
    } else if delta < 3600 {
        format!("{}m", delta / 60)
    } else if delta < 86_400 {
        format!("{}h", delta / 3600)
    } else {
        format!("{}d", delta / 86_400)
    }
}

/// Yes/No confirm for the staged snapshot restore (#1768). Yes sends
/// `snapshot/restore` with the session + snapshot CAPTURED when the row was
/// selected — a session switch while the confirm is open cannot retarget it.
pub(super) fn undo_confirm_menu(ctx: &MenuContext<'_>) -> MenuBuildResult {
    let Some(request) = ctx
        .app
        .onboarding
        .and_then(|onboarding| onboarding.pending_snapshot_restore.clone())
    else {
        return MenuBuildResult::Unavailable(MenuStatusSpec {
            id: MenuId::from(crate::menu::registry::MENU_UNDO_CONFIRM),
            title: t!("menu.undo_confirm.title").into_owned(),
            message: t!("menu.undo_confirm.item.empty.label").into_owned(),
            footer_hint: Some(t!("menu.footer.esc_back").into_owned()),
        });
    };
    let can_restore = ctx
        .availability
        .supports_method(crate::model::APPUI_METHOD_SNAPSHOT_RESTORE);
    let mut yes = MenuItem::new(
        "undo.confirm.yes",
        t!("menu.undo_confirm.yes", snapshot = request.label.clone()),
        if can_restore {
            MenuAction::send_appui(AppUiCommand::SnapshotRestore(
                crate::model::SnapshotRestoreParams {
                    session_id: request.session_id.clone(),
                    snapshot_id: request.snapshot_id.clone(),
                },
            ))
        } else {
            MenuAction::Noop
        },
    )
    .with_description(t!("menu.undo_confirm.yes_desc"));
    if !can_restore {
        yes = yes.disabled(method_missing_reason(
            ctx,
            crate::model::APPUI_METHOD_SNAPSHOT_RESTORE,
        ));
    }
    let items = vec![
        yes,
        MenuItem::new(
            "undo.confirm.no",
            t!("menu.undo_confirm.no"),
            MenuAction::Close,
        ),
    ];
    MenuBuildResult::Ready(MenuSpec {
        id: MenuId::from(crate::menu::registry::MENU_UNDO_CONFIRM),
        title: t!("menu.undo_confirm.confirm_title", snapshot = request.label).into_owned(),
        subtitle: Some(t!("menu.undo_confirm.subtitle").into_owned()),
        items,
        tabs: Vec::new(),
        searchable: false,
        search_placeholder: None,
        footer_hint: Some(t!("menu.footer.esc_back").into_owned()),
        preview: None,
        mode: MenuMode::SingleSelect,
    })
}

/// #324: Ctrl+S/Alt+S / `/sessions` — the open-session switcher popup. Rows carry
/// the same live-turn `✻` and unread `(n)` annotations as the top strip;
/// selecting a row switches through the resume path (full switch bundle).
pub(super) fn sessions_menu(ctx: &MenuContext<'_>) -> MenuBuildResult {
    let mut items = Vec::new();
    for (idx, chip) in ctx.app.session_chips.iter().enumerate() {
        // ⌂ marks a main/parent window, ↳ a peer — so a user inside a peer can
        // tell at a glance which row is the parent to return to (the switcher
        // also pre-highlights that parent row when opened from a peer).
        let marker = if chip.is_peer { "↳" } else { "⌂" };
        let mut label = format!(
            "{marker} {} {}",
            if chip.focused { "●" } else { "○" },
            chip.title
        );
        if chip.blocked {
            label.push_str(" ⚠");
        } else if chip.live {
            label.push_str(" ✻");
        }
        if chip.unread > 0 {
            label.push_str(&format!(" ({})", chip.unread));
        }
        // tui#398: the row's description is the session's one-line activity —
        // blocked reason first (it needs the user), else the live tail / last
        // transcript line — so "what is this one doing" is answerable without
        // switching.
        let activity = chip.activity.clone();
        if chip.focused {
            items.push(
                MenuItem::new(format!("sessions.row.{idx}"), label, MenuAction::Noop)
                    .disabled(t!("menu.sessions.item.current").into_owned()),
            );
        } else {
            items.push(
                MenuItem::new(
                    format!("sessions.row.{idx}"),
                    label,
                    MenuAction::Local(crate::menu::types::LocalAction::ResumeSession(
                        chip.session_id.0.clone(),
                    )),
                )
                .with_description(
                    activity.unwrap_or_else(|| t!("menu.sessions.item.switch_desc").into_owned()),
                ),
            );
        }
    }
    if items.is_empty() {
        items.push(
            MenuItem::new(
                "sessions.empty",
                t!("menu.sessions.item.empty"),
                MenuAction::Noop,
            )
            .disabled(t!("menu.sessions.item.empty_desc").into_owned()),
        );
    }
    MenuBuildResult::Ready(MenuSpec {
        id: MenuId::from(crate::menu::registry::MENU_SESSIONS),
        title: t!("menu.sessions.title").into_owned(),
        subtitle: Some(t!("menu.sessions.subtitle").into_owned()),
        items,
        tabs: Vec::new(),
        searchable: false,
        search_placeholder: None,
        footer_hint: Some(t!("menu.sessions.footer").into_owned()),
        preview: None,
        mode: MenuMode::SingleSelect,
    })
}

pub(super) fn model_menu(ctx: &MenuContext<'_>) -> MenuBuildResult {
    let can_list = ctx.availability.supports_method(APPUI_METHOD_MODEL_LIST);
    let can_select = ctx.availability.supports_method(APPUI_METHOD_MODEL_SELECT);

    let profile_id = ctx.app.current_profile.map(str::to_owned).or_else(|| {
        ctx.app
            .profile_llm_state
            .and_then(|state| state.profile_id.clone())
    });
    let profile_models;
    let models = if let Some(catalog) = ctx.app.model_catalog {
        Some(catalog.models.as_slice())
    } else if let Some(profile_llm_state) = ctx.app.profile_llm_state {
        profile_models = profile_llm_state.models();
        Some(profile_models.as_slice())
    } else {
        None
    };

    let refresh_action = if can_list {
        MenuAction::send_appui(AppUiCommand::ProfileLlmList(ProfileLlmListParams {
            profile_id: profile_id.clone(),
        }))
    } else {
        MenuAction::Noop
    };
    let mut refresh = MenuItem::new(
        "model.refresh",
        t!("menu.model.item.refresh.label"),
        refresh_action,
    )
    .with_description(t!("menu.protocol.uses_method", method = "profile/llm/list"));
    if !can_list {
        refresh = refresh.disabled(method_missing_reason(ctx, APPUI_METHOD_MODEL_LIST));
    }
    let mut items = vec![refresh];

    if let Some(models) = models {
        if models.is_empty() {
            items.push(
                MenuItem::new(
                    "model.empty",
                    t!("menu.model.item.empty.label"),
                    MenuAction::Noop,
                )
                .disabled(t!(
                    "menu.protocol.returned_no_items",
                    method = "profile/llm/list",
                    items = t!("menu.model.profile_models")
                )),
            );
        } else {
            // Exactly ONE row is the active model. The catalog's `selected`
            // primary wins (the server marks precisely one, by
            // family+model+route); only if none is selected do we fall back to
            // the row matching the live runtime model id. Resolving a single
            // index — rather than an OR per row — guarantees at most one `*`
            // even when a backend erroneously marks several rows `selected` (a
            // mock/misbehaving server — the "everything shows *" symptom) or two
            // configured entries share a model id (same model via two providers
            // or routes), where the old id-only OR lit up every match.
            let current_idx = models.iter().position(|model| model.selected).or_else(|| {
                ctx.app
                    .current_model
                    .and_then(|current| models.iter().position(|model| model.model == current))
            });
            for (idx, model) in models.iter().enumerate() {
                let id = format!("model.select.{idx}");
                let state = MenuItemState {
                    current: current_idx == Some(idx),
                    ..MenuItemState::default()
                };
                let action = if can_select {
                    MenuAction::send_appui(AppUiCommand::ProfileLlmSelect(ProfileLlmSelectParams {
                        profile_id: profile_id.clone(),
                        session_id: ctx.app.selected_session_id.cloned(),
                        family_id: model
                            .family
                            .clone()
                            .unwrap_or_else(|| model.provider.clone()),
                        model_id: model.model.clone(),
                        route_id: model.route.clone().unwrap_or_else(|| "official".into()),
                    }))
                } else {
                    MenuAction::Noop
                };
                let mut item = MenuItem::new(id, model_label(model), action)
                    .with_description(model_description(model))
                    .with_state(state);
                if let Some(shortcut) = numeric_shortcut(idx + 1) {
                    item = item.with_shortcut(shortcut);
                }
                if !can_select {
                    item = item.disabled(method_missing_reason(ctx, APPUI_METHOD_MODEL_SELECT));
                }
                if model.available == Some(false) {
                    item = item.disabled(t!("menu.model.server_unavailable"));
                }
                items.push(item);
            }
        }
    } else {
        items.push(
            MenuItem::new(
                "model.cached",
                t!("menu.model.item.cached.label"),
                MenuAction::Noop,
            )
            .disabled(if can_list {
                "No cached profile/llm/list result yet; refresh models first".into()
            } else {
                method_missing_reason(ctx, APPUI_METHOD_MODEL_LIST)
            }),
        );
    }

    // The staged add-model entry (absorbed from the retired `/add-model`
    // dashboard): opens the same family→model→route chain the onboarding
    // wizard uses; the route pick lands on `MENU_MODEL_CONFIG` (API key /
    // Test / Save) because this stack does not contain `MENU_ONBOARD` — see
    // `OnboardingAction::SetProviderSelection` in store.rs. Plain OpenMenu so
    // the catalog auto-fetch hook (`auto_fetch_for_menu`) keeps firing.
    items.push(
        MenuItem::new(
            "model.add",
            t!("menu.model.item.add.label"),
            MenuAction::OpenMenu(MenuId::from(crate::menu::registry::MENU_ONBOARD_FAMILY)),
        )
        .with_description(t!("menu.model.item.add.desc"))
        .maybe_disabled(action_missing_reason(ctx, APPUI_METHOD_PROFILE_LLM_CATALOG)),
    );
    // Models can go bad (revoked key, retired model id) — the profile keeps
    // working by adding a replacement and REMOVING the broken entry here.
    items.push(
        MenuItem::new(
            "model.remove",
            t!("menu.model.item.remove.label"),
            MenuAction::OpenMenu(MenuId::from(crate::menu::registry::MENU_MODEL_REMOVE)),
        )
        .with_description(t!("menu.model.item.remove.desc"))
        .maybe_disabled(action_missing_reason(ctx, APPUI_METHOD_PROFILE_LLM_DELETE)),
    );

    MenuBuildResult::Ready(MenuSpec {
        id: MenuId::from(MENU_MODEL),
        title: t!("menu.model.title").into_owned(),
        subtitle: Some(t!("menu.model.subtitle").into_owned()),
        items,
        tabs: Vec::new(),
        searchable: true,
        search_placeholder: Some(t!("menu.model.search").into_owned()),
        footer_hint: Some(t!("menu.model.footer").into_owned()),
        preview: Some(MenuPreview::KeyValues {
            title: Some(t!("menu.runtime_preview_title").into_owned()),
            rows: model_preview_rows(ctx),
        }),
        mode: MenuMode::SingleSelect,
    })
}

pub(super) fn configured_provider_label(provider: &LlmConfiguredProvider) -> String {
    format!(
        "{} / {} via {}",
        configured_provider_family(provider),
        configured_provider_model(provider),
        configured_provider_route_id(provider)
    )
}

pub(super) fn configured_provider_description(provider: &LlmConfiguredProvider) -> String {
    let mut parts = vec![if provider.has_api_key {
        "api key saved".to_string()
    } else {
        "api key missing".to_string()
    }];
    if let Some(api_key_env) = configured_provider_api_key_env(provider) {
        parts.push(format!("env: {api_key_env}"));
    }
    if let Some(base_url) = configured_provider_base_url(provider) {
        parts.push(format!("base: {base_url}"));
    }
    parts.join(" | ")
}

pub(super) fn configured_provider_family(provider: &LlmConfiguredProvider) -> String {
    non_empty_str(provider.family_id.as_deref())
        .or_else(|| non_empty_str(Some(provider.provider.as_str())))
        .unwrap_or("unknown")
        .to_owned()
}

pub(super) fn configured_provider_model(provider: &LlmConfiguredProvider) -> String {
    non_empty_str(provider.model_id.as_deref())
        .or_else(|| non_empty_str(Some(provider.model.as_str())))
        .unwrap_or("unknown")
        .to_owned()
}

pub(super) fn configured_provider_route_id(provider: &LlmConfiguredProvider) -> String {
    non_empty_str(provider.route_id.as_deref())
        .or_else(|| {
            provider
                .route
                .as_ref()
                .and_then(|route| non_empty_str(Some(route.route_id.as_str())))
        })
        .unwrap_or("official")
        .to_owned()
}

pub(super) fn configured_provider_base_url(provider: &LlmConfiguredProvider) -> Option<&str> {
    non_empty_str(provider.base_url.as_deref()).or_else(|| {
        provider
            .route
            .as_ref()
            .and_then(|route| non_empty_str(route.base_url.as_deref()))
    })
}

pub(super) fn configured_provider_api_key_env(provider: &LlmConfiguredProvider) -> Option<&str> {
    non_empty_str(provider.api_key_env.as_deref()).or_else(|| {
        provider
            .route
            .as_ref()
            .and_then(|route| non_empty_str(route.api_key_env.as_deref()))
    })
}

pub(super) fn non_empty_str(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

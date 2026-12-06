use super::*;

/// `/resume` session picker. Renders `Loading` until the `session/list` result
/// lands (see `Store::apply_session_list_result` refreshing the open menu),
/// then one selectable row per prior session — picking a row switches to it and
/// hydrates its transcript. Modeled on `cost_menu`'s fetch-then-refresh async
/// pattern; strings are plain English (no new i18n keys), mirroring `/copy`.
/// `/agents` picker (#323): one row per sub-agent in the active session's
/// roster — status glyph, name, status, unread dot — Enter switches the main
/// pane to that agent's live view. Plus a "back to session" row and the Agent
/// Dock collapse/expand toggle. Purely local: reads the client-side roster
/// mirror, no AppUI round-trip.
pub(super) fn agents_menu(ctx: &MenuContext<'_>) -> MenuBuildResult {
    if ctx.app.agents.is_empty() {
        return MenuBuildResult::Unavailable(MenuStatusSpec {
            id: MenuId::from(crate::menu::registry::MENU_AGENTS),
            title: t!("menu.agents.unavailable_title").into_owned(),
            message: t!("menu.agents.unavailable_empty").into_owned(),
            footer_hint: Some(t!("menu.footer.esc_close").into_owned()),
        });
    }

    let mut items = vec![
        MenuItem::new(
            "agents.main",
            format!("⌂ {}", t!("menu.agents.item.main.label")),
            MenuAction::Local(LocalAction::SwitchChatView(None)),
        )
        .with_description(t!("menu.agents.item.main.desc").into_owned()),
    ];
    for agent in ctx.app.agents {
        let name = if agent.nickname.trim().is_empty() {
            agent.role.clone()
        } else {
            agent.nickname.clone()
        };
        let unseen = ctx
            .app
            .unseen_agent_ids
            .iter()
            .any(|id| id == &agent.agent_id);
        let viewing = ctx.app.chat_view_agent_id == Some(agent.agent_id.as_str());
        let mut label = format!(
            "{} {name} — {}",
            crate::app::agent_status_glyph(&agent.status),
            agent.status
        );
        if unseen {
            label.push_str(" ●");
        }
        if viewing {
            label.push_str(&format!(" {}", t!("menu.agents.item.viewing_marker")));
        }
        let description = [
            agent.last_task.as_deref(),
            agent.summary.as_deref(),
            Some(agent.role.as_str()),
        ]
        .into_iter()
        .flatten()
        .flat_map(|text| text.lines())
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
        .to_string();
        items.push(
            MenuItem::new(
                format!("agents.switch.{}", agent.agent_id),
                label,
                MenuAction::Local(LocalAction::SwitchChatView(Some(agent.agent_id.clone()))),
            )
            .with_description(description),
        );
    }
    items.push(
        MenuItem::new(
            "agents.dock.toggle",
            if ctx.app.agent_dock_collapsed {
                t!("menu.agents.item.dock_expand.label").into_owned()
            } else {
                t!("menu.agents.item.dock_collapse.label").into_owned()
            },
            MenuAction::Local(LocalAction::ToggleAgentDock),
        )
        .with_description(t!("menu.agents.item.dock_toggle.desc").into_owned()),
    );

    let running = ctx
        .app
        .agents
        .iter()
        .filter(|agent| !crate::model::agent_status_is_terminal(&agent.status))
        .count();
    let subtitle = t!(
        "menu.agents.subtitle",
        count = ctx.app.agents.len().to_string(),
        running = running.to_string(),
        unread = ctx.app.unseen_agent_ids.len().to_string(),
    )
    .into_owned();

    MenuBuildResult::Ready(MenuSpec {
        id: MenuId::from(crate::menu::registry::MENU_AGENTS),
        title: t!("menu.agents.title").into_owned(),
        subtitle: Some(subtitle),
        items,
        tabs: Vec::new(),
        searchable: false,
        search_placeholder: None,
        footer_hint: Some(t!("menu.footer.esc_close").into_owned()),
        preview: None,
        mode: MenuMode::SingleSelect,
    })
}

/// `/loop` list menu: one row per loop in the active session — status glyph,
/// loop id, cadence, prompt — each row offers pause/resume/delete/fire-now
/// via the matching `/loop <verb> <id>` slash command. Purely local: reads the
/// client-side loop mirror (`set_session_loops`), no AppUI round-trip. The menu
/// is opened after a `/loop list` response lands so the user actually sees the
/// list (previously only a status-bar count chip surfaced).
pub(super) fn loops_menu(ctx: &MenuContext<'_>) -> MenuBuildResult {
    fn loop_status_glyph(status: &str) -> &'static str {
        match status {
            "active" => "▶",
            "paused" => "⏸",
            _ => "•",
        }
    }

    fn cadence_label(record: &octos_ui_protocol::ui_protocol::UiLoopRecord) -> String {
        match record.interval_seconds {
            Some(secs) if secs >= 3600 => format!("every {}h", secs / 3600),
            Some(secs) if secs >= 60 => format!("every {}m", secs / 60),
            Some(secs) => format!("every {}s", secs),
            None => record.mode.clone(),
        }
    }

    if ctx.app.loops.is_empty() {
        // A real (empty) menu, not an Unavailable card: the user asked for
        // the list, so give them the surface they expect with a creation
        // hint as a read-only row (user feedback 2026-08-08).
        return MenuBuildResult::Ready(MenuSpec {
            id: MenuId::from(crate::menu::registry::MENU_LOOPS),
            title: t!("menu.loops.title").into_owned(),
            subtitle: None,
            items: vec![
                MenuItem::new(
                    "loops.empty.hint",
                    t!("menu.loops.unavailable_empty"),
                    MenuAction::Noop,
                )
                .with_state(MenuItemState {
                    non_selectable: true,
                    ..MenuItemState::default()
                }),
            ],
            tabs: Vec::new(),
            searchable: false,
            search_placeholder: None,
            footer_hint: Some(t!("menu.footer.esc_close").into_owned()),
            preview: None,
            mode: MenuMode::SingleSelect,
        });
    }

    let mut items = Vec::new();
    for record in ctx.app.loops {
        let cadence = cadence_label(record);
        let prompt_summary = record
            .prompt
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or("")
            .chars()
            .take(60)
            .collect::<String>();
        let base_label = format!(
            "{} {} — {} ({})",
            loop_status_glyph(&record.status),
            record.loop_id,
            record.status,
            cadence
        );

        // ONE row per loop (2026-08-09, user feedback: the old
        // row-per-verb layout repeated the id three times and read as
        // duplicate loops). Enter opens the per-loop action submenu.
        let next = (record.status == "active")
            .then(|| loop_countdown(ctx.app.now_ms, record.next_run_at_ms))
            .flatten()
            .map(|d| format!(" · next {d}"))
            .unwrap_or_default();
        items.push(
            MenuItem::new(
                format!("loops.select.{}", record.loop_id),
                format!("{base_label}{next}  {prompt_summary}"),
                MenuAction::Local(LocalAction::OpenLoopActions(record.loop_id.clone())),
            )
            .with_description(t!("menu.loops.row_hint").into_owned())
            .with_right_action(MenuAction::Local(LocalAction::QuickLoopToggle(
                record.loop_id.clone(),
            ))),
        );
    }

    let active = ctx
        .app
        .loops
        .iter()
        .filter(|l| l.status == "active")
        .count();
    let paused = ctx
        .app
        .loops
        .iter()
        .filter(|l| l.status == "paused")
        .count();
    let subtitle = t!(
        "menu.loops.subtitle",
        count = ctx.app.loops.len().to_string(),
        active = active.to_string(),
        paused = paused.to_string(),
    )
    .into_owned();

    MenuBuildResult::Ready(MenuSpec {
        id: MenuId::from(crate::menu::registry::MENU_LOOPS),
        title: t!("menu.loops.title").into_owned(),
        subtitle: Some(subtitle),
        items,
        tabs: Vec::new(),
        searchable: false,
        search_placeholder: None,
        footer_hint: Some(t!("menu.footer.esc_close").into_owned()),
        preview: None,
        mode: MenuMode::SingleSelect,
    })
}

/// Per-loop action submenu: a read-only detail header (full status +
/// prompt), then one row per applicable verb. Verbs dispatch the matching
/// slash command through the existing capability-gated loop command path;
/// `RunSlashCommand` closes the stack first, so the mutation lands on a
/// clean composer.
/// `Some("14m 55s")` when `at_ms` is a real future moment relative to the
/// injected clock; `None` (omit, never fabricate) otherwise.
pub(super) fn loop_countdown(now_ms: Option<i64>, at_ms: Option<i64>) -> Option<String> {
    let now = now_ms?;
    let at = at_ms?;
    let secs = u64::try_from((at - now) / 1000).ok().filter(|s| *s > 0)?;
    Some(crate::app::format_loop_duration(secs))
}

pub(super) fn loop_actions_menu(ctx: &MenuContext<'_>) -> MenuBuildResult {
    let unavailable = |message: String| {
        MenuBuildResult::Unavailable(MenuStatusSpec {
            id: MenuId::from(crate::menu::registry::MENU_LOOP_ACTIONS),
            title: t!("menu.loop_actions.title").into_owned(),
            message,
            footer_hint: Some(t!("menu.footer.esc_back").into_owned()),
        })
    };
    let Some(target) = ctx.app.loop_actions_target else {
        return unavailable(t!("menu.loop_actions.no_target").into_owned());
    };
    let Some(record) = ctx.app.loops.iter().find(|l| l.loop_id == target) else {
        // The loop vanished under us (deleted elsewhere / expired between
        // refreshes) — say so instead of offering verbs that would fail.
        return unavailable(t!("menu.loop_actions.gone", id = target).into_owned());
    };

    let cadence = match record.interval_seconds {
        Some(secs) if secs >= 3600 => format!("every {}h", secs / 3600),
        Some(secs) if secs >= 60 => format!("every {}m", secs / 60),
        Some(secs) => format!("every {}s", secs),
        None => record.mode.clone(),
    };
    let prompt_summary = record
        .prompt
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .chars()
        .take(72)
        .collect::<String>();

    let mut items = vec![
        // Read-only detail header rows — the cursor skips them.
        MenuItem::new(
            "loop_actions.detail",
            {
                let mut detail = format!("{} · {}", record.status, cadence);
                if let Some(next) = loop_countdown(ctx.app.now_ms, record.next_run_at_ms) {
                    detail.push_str(&format!(" · next {next}"));
                }
                if let Some(left) = loop_countdown(ctx.app.now_ms, Some(record.expires_at_ms)) {
                    detail.push_str(&format!(" · {left} left"));
                }
                detail
            },
            MenuAction::Noop,
        )
        .with_state(MenuItemState {
            non_selectable: true,
            ..MenuItemState::default()
        }),
        MenuItem::new("loop_actions.prompt", prompt_summary, MenuAction::Noop).with_state(
            MenuItemState {
                non_selectable: true,
                ..MenuItemState::default()
            },
        ),
    ];
    let verbs: &[&str] = match record.status.as_str() {
        "active" => &["pause", "fire-now", "delete"],
        "paused" => &["resume", "fire-now", "delete"],
        _ => &["delete"],
    };
    for verb in verbs {
        let action = if *verb == "delete" {
            MenuAction::Local(LocalAction::RequestDeleteLoop(crate::model::LoopIdParams {
                session_id: record.session_id.clone(),
                loop_id: record.loop_id.clone(),
            }))
        } else {
            MenuAction::Local(LocalAction::RunSlashCommand(format!(
                "/loop {verb} {}",
                record.loop_id
            )))
        };
        let mut item = MenuItem::new(
            format!("loop_actions.{verb}"),
            t!(format!("menu.loop_actions.verb.{verb}")).into_owned(),
            action,
        );
        if *verb == "delete" {
            item.state = MenuItemState::default().destructive();
        }
        items.push(item);
    }

    MenuBuildResult::Ready(MenuSpec {
        id: MenuId::from(crate::menu::registry::MENU_LOOP_ACTIONS),
        title: t!("menu.loop_actions.title_for", id = record.loop_id.clone()).into_owned(),
        subtitle: None,
        items,
        tabs: Vec::new(),
        searchable: false,
        search_placeholder: None,
        footer_hint: Some(t!("menu.footer.esc_back").into_owned()),
        preview: None,
        mode: MenuMode::SingleSelect,
    })
}

/// Yes/No confirmation for the exact session and loop captured by the delete
/// row. Selecting the row only stages this request; Yes alone emits the mutation.
pub(super) fn loop_delete_confirm_menu(ctx: &MenuContext<'_>) -> MenuBuildResult {
    let Some(request) = ctx.app.pending_loop_delete else {
        return MenuBuildResult::Unavailable(MenuStatusSpec {
            id: MenuId::from(crate::menu::registry::MENU_LOOP_DELETE_CONFIRM),
            title: t!("menu.loop_delete.title", id = "").into_owned(),
            message: t!("menu.loop_delete.no_target").into_owned(),
            footer_hint: Some(t!("menu.footer.esc_back").into_owned()),
        });
    };
    let items = vec![
        MenuItem::new(
            "loop_delete.yes",
            t!("menu.loop_delete.yes"),
            MenuAction::Local(LocalAction::ConfirmDeleteLoop(request.clone())),
        )
        .with_description(t!("menu.loop_delete.yes_desc"))
        .with_state(MenuItemState::default().destructive()),
        MenuItem::new(
            "loop_delete.no",
            t!("menu.loop_delete.no"),
            MenuAction::Close,
        ),
    ];
    MenuBuildResult::Ready(MenuSpec {
        id: MenuId::from(crate::menu::registry::MENU_LOOP_DELETE_CONFIRM),
        title: t!("menu.loop_delete.title", id = request.loop_id.clone()).into_owned(),
        subtitle: Some(t!("menu.loop_delete.subtitle").into_owned()),
        items,
        tabs: Vec::new(),
        searchable: false,
        search_placeholder: None,
        footer_hint: Some(t!("menu.footer.esc_back").into_owned()),
        preview: None,
        mode: MenuMode::SingleSelect,
    })
}

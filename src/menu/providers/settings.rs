use super::*;

pub(super) fn help_menu(ctx: &MenuContext<'_>) -> MenuSpec {
    let commands = CommandRegistry::with_core_commands();
    let items = commands
        .visible_commands(&ctx.availability)
        .into_iter()
        .enumerate()
        .map(|(idx, visible)| {
            let command = visible.command;
            // Codex Enter semantics (checked against codex-rs
            // bottom_pane/chat_composer/slash_input.rs): Enter on a highlighted
            // command DISPATCHES it immediately — an argument-less command goes
            // straight to its page/menu/action in one Enter, never the old
            // complete-then-Enter-again round trip. Argful commands complete
            // into the composer WITH a trailing space instead (the user has to
            // type arguments anyway, and the next Enter executes the draft
            // directly via `slash_help_enter_executes`) — codex spends Tab on
            // that affordance; Tab is the inspector toggle here.
            let action = if command.inline_args == crate::menu::types::InlineArgMode::Required {
                // Bare dispatch would only be a usage error — complete with a
                // trailing space so the user types the required argument;
                // the next Enter executes the draft directly.
                MenuAction::Local(LocalAction::EditComposer(format!("/{} ", command.name)))
            } else {
                // None AND Optional: bare dispatch is valid and useful
                // (optional-arg commands open their interactive page, e.g.
                // /lang → language picker) — one Enter, straight there.
                MenuAction::Local(LocalAction::RunSlashCommand(format!("/{}", command.name)))
            };
            let mut description = command_description(command.description, command.aliases);
            if command.name == "scrollmode" {
                // Surface the CURRENT mode so the user knows what a toggle
                // would do before running it.
                let mode = ctx.app.scroll_mode.as_str();
                description = format!("{description} {}", t!("scrollmode.current", mode = mode));
            }
            let mut item = MenuItem::new(command.name, command.slash_name(), action)
                .with_description(description);
            if let Some(shortcut) = numeric_shortcut(idx) {
                item = item.with_shortcut(shortcut);
            }
            match visible.availability {
                AvailabilityStatus {
                    reason: Some(reason),
                    ..
                } if !visible.availability.is_available() => item.disabled(reason),
                _ => item,
            }
        })
        .collect();

    MenuSpec {
        id: MenuId::from(MENU_HELP),
        title: t!("menu.help.title").into_owned(),
        subtitle: Some(t!("menu.help.subtitle").into_owned()),
        items,
        tabs: Vec::new(),
        searchable: true,
        search_placeholder: Some(t!("menu.help.search").into_owned()),
        footer_hint: Some(t!("menu.help.footer").into_owned()),
        // No right-hand preview: the static "Routing" blurb was internal plumbing
        // info (not actionable) and, with the two-pane split, its text collided
        // with the command column. Each command already carries its own inline
        // description, so the list renders full-width instead.
        preview: None,
        mode: MenuMode::SingleSelect,
    }
}

pub(super) fn available_language_choices() -> Vec<crate::cli::Lang> {
    let mut langs = Vec::new();
    for locale in rust_i18n::available_locales!() {
        if let Some(lang) = crate::cli::Lang::from_env_value(locale) {
            if !langs.contains(&lang) {
                langs.push(lang);
            }
        }
    }
    if langs.is_empty() {
        langs.extend([crate::cli::Lang::En, crate::cli::Lang::Zh]);
    }
    langs.sort_by_key(|lang| match lang {
        crate::cli::Lang::En => 0,
        crate::cli::Lang::Zh => 1,
    });
    langs
}

pub(super) fn current_language() -> crate::cli::Lang {
    let current = rust_i18n::locale().to_string();
    crate::cli::Lang::from_env_value(&current).unwrap_or(crate::cli::Lang::En)
}

pub(super) fn language_label(lang: crate::cli::Lang) -> String {
    match lang {
        crate::cli::Lang::En => t!("menu.lang.item.en.label").into_owned(),
        crate::cli::Lang::Zh => t!("menu.lang.item.zh.label").into_owned(),
    }
}

pub(super) fn language_description(lang: crate::cli::Lang) -> String {
    match lang {
        crate::cli::Lang::En => t!("menu.lang.item.en.desc").into_owned(),
        crate::cli::Lang::Zh => t!("menu.lang.item.zh.desc").into_owned(),
    }
}

pub(super) fn language_menu_items(id_prefix: &str) -> Vec<MenuItem> {
    let current = current_language();
    available_language_choices()
        .into_iter()
        .enumerate()
        .map(|(idx, lang)| {
            let state = MenuItemState {
                current: lang == current,
                ..MenuItemState::default()
            };
            let mut item = MenuItem::new(
                format!("{id_prefix}.{}", lang.code()),
                language_label(lang),
                MenuAction::Local(LocalAction::SetLanguageCode(lang)),
            )
            .with_description(language_description(lang))
            .with_state(state);
            if let Some(shortcut) = numeric_shortcut(idx) {
                item = item.with_shortcut(shortcut);
            }
            item
        })
        .collect()
}

pub(super) fn lang_menu(_ctx: &MenuContext<'_>) -> MenuSpec {
    let items = language_menu_items("lang");

    MenuSpec {
        id: MenuId::from(crate::menu::registry::MENU_LANG),
        title: t!("menu.lang.title").into_owned(),
        subtitle: Some(t!("menu.lang.subtitle").into_owned()),
        items,
        tabs: Vec::new(),
        searchable: false,
        search_placeholder: None,
        footer_hint: Some(t!("menu.footer.enter_apply_esc_close").into_owned()),
        preview: None,
        mode: MenuMode::SingleSelect,
    }
}

pub(super) fn onboarding_language_menu() -> MenuSpec {
    let progress = crate::menu::wizard::WizardProgress {
        current: crate::menu::wizard::WizardStep::Language,
        done: [false; crate::menu::wizard::WizardStep::ALL.len()],
    };
    MenuSpec {
        id: MenuId::from(MENU_ONBOARD_LANGUAGE),
        title: t!("onboarding.language.title").into_owned(),
        subtitle: Some(progress.subtitle()),
        items: language_menu_items("onboard.language"),
        tabs: Vec::new(),
        searchable: false,
        search_placeholder: None,
        footer_hint: Some(t!("onboarding.language.footer").into_owned()),
        preview: Some(progress.explanation_preview()),
        mode: MenuMode::SingleSelect,
    }
}

pub(super) fn onboarding_language_row() -> MenuItem {
    MenuItem::new(
        "onboard.language",
        format!(
            "{}: {}",
            t!("onboarding.language.label"),
            language_label(current_language())
        ),
        MenuAction::OpenMenu(MenuId::from(MENU_ONBOARD_LANGUAGE)),
    )
    .with_description(t!("onboarding.language.description"))
    .with_state(MenuItemState::required(true))
}

pub(super) fn thinking_menu(ctx: &MenuContext<'_>) -> MenuSpec {
    use octos_ui_protocol::ui_protocol::ReasoningEffortLevel as L;
    let current = ctx.app.reasoning_effort;
    let mut items = [
        (
            "default",
            t!("menu.thinking.item.default.label"),
            t!("menu.thinking.item.default.desc"),
            None,
        ),
        (
            "low",
            t!("menu.thinking.item.low.label"),
            t!("menu.thinking.item.low.desc"),
            Some(L::Low),
        ),
        (
            "medium",
            t!("menu.thinking.item.medium.label"),
            t!("menu.thinking.item.medium.desc"),
            Some(L::Medium),
        ),
        (
            "high",
            t!("menu.thinking.item.high.label"),
            t!("menu.thinking.item.high.desc"),
            Some(L::High),
        ),
        (
            "max",
            t!("menu.thinking.item.max.label"),
            t!("menu.thinking.item.max.desc"),
            Some(L::Max),
        ),
    ]
    .into_iter()
    .enumerate()
    .map(|(idx, (id, label, description, level))| {
        let state = MenuItemState {
            current: level == current,
            ..MenuItemState::default()
        };
        let mut item = MenuItem::new(
            id,
            label,
            MenuAction::Local(LocalAction::SetThinkingLevel(level)),
        )
        .with_description(description)
        .with_state(state);
        if let Some(shortcut) = numeric_shortcut(idx) {
            item = item.with_shortcut(shortcut);
        }
        item
    })
    .collect::<Vec<_>>();

    // A non-interactive divider separates the radio effort levels above from
    // the display toggle below — different axes (how hard vs whether shown).
    items.push(
        MenuItem::new("", t!("menu.thinking.divider.display"), MenuAction::Noop).with_state(
            MenuItemState {
                non_selectable: true,
                ..MenuItemState::default()
            },
        ),
    );
    // Display toggle — orthogonal to the effort levels: whether the committed
    // reasoning renders as a transcript block for this session. Rendered as a
    // checkbox (`[x]`/`[ ]`), NOT the radio `*`, so it reads as a toggle rather
    // than a 6th level.
    let display_on = ctx.app.reasoning_display;
    items.push(
        MenuItem::new(
            "reasoning_display",
            t!("menu.thinking.item.display.label"),
            MenuAction::Local(LocalAction::ToggleReasoningDisplay),
        )
        .with_description(t!("menu.thinking.item.display.desc"))
        .with_state(MenuItemState {
            checked: Some(display_on),
            ..MenuItemState::default()
        }),
    );

    MenuSpec {
        id: MenuId::from(crate::menu::registry::MENU_THINKING),
        title: t!("menu.thinking.title").into_owned(),
        subtitle: Some(t!("menu.thinking.subtitle").into_owned()),
        items,
        tabs: Vec::new(),
        searchable: false,
        search_placeholder: None,
        footer_hint: Some(t!("menu.footer.enter_apply_esc_close").into_owned()),
        preview: None,
        mode: MenuMode::SingleSelect,
    }
}

pub(super) fn theme_menu(ctx: &MenuContext<'_>) -> MenuSpec {
    let current = ctx.theme_name.unwrap_or("codex");
    let items = [
        ("terminal", "Terminal", t!("menu.theme.item.terminal.desc")),
        ("codex", "Codex", t!("menu.theme.item.codex.desc")),
        ("claude", "Claude", t!("menu.theme.item.claude.desc")),
        ("slate", "Slate", t!("menu.theme.item.slate.desc")),
        (
            "solarized",
            "Solarized",
            t!("menu.theme.item.solarized.desc"),
        ),
    ]
    .into_iter()
    .enumerate()
    .map(|(idx, (id, label, description))| {
        let state = MenuItemState {
            current: id == current,
            ..MenuItemState::default()
        };
        let mut item = MenuItem::new(
            id,
            label,
            MenuAction::Local(LocalAction::SetTheme(id.to_owned())),
        )
        .with_description(description)
        .with_state(state);
        if let Some(shortcut) = numeric_shortcut(idx) {
            item = item.with_shortcut(shortcut);
        }
        item
    })
    .collect();

    MenuSpec {
        id: MenuId::from(MENU_THEME),
        title: t!("menu.theme.title").into_owned(),
        subtitle: Some(t!("menu.theme.subtitle").into_owned()),
        items,
        tabs: Vec::new(),
        searchable: true,
        search_placeholder: Some(t!("menu.theme.search").into_owned()),
        footer_hint: Some(t!("menu.footer.enter_apply_esc_close").into_owned()),
        preview: Some(MenuPreview::KeyValues {
            title: Some(t!("menu.theme.preview_title").into_owned()),
            rows: vec![MenuPreviewRow {
                label: "theme".into(),
                value: current.into(),
            }],
        }),
        mode: MenuMode::SingleSelect,
    }
}

pub(super) fn status_line_menu(ctx: &MenuContext<'_>) -> MenuSpec {
    component_menu(
        MENU_STATUS_LINE,
        t!("menu.statusline.title").into_owned(),
        t!("menu.statusline.subtitle").into_owned(),
        &status_line_items(ctx.app.clone()),
        LocalAction::SaveStatusLine,
    )
}

pub(super) fn title_menu(ctx: &MenuContext<'_>) -> MenuSpec {
    component_menu(
        MENU_TITLE,
        t!("menu.title.title").into_owned(),
        t!("menu.title.subtitle").into_owned(),
        &title_items(ctx.app.clone()),
        LocalAction::SaveTerminalTitle,
    )
}

pub(super) fn component_menu(
    id: &'static str,
    title: String,
    subtitle: String,
    rows: &[(&'static str, String, bool)],
    save: fn(Vec<String>) -> LocalAction,
) -> MenuSpec {
    let selected = rows
        .iter()
        .filter(|(_, _, checked)| *checked)
        .map(|(id, _, _)| (*id).to_owned())
        .collect::<Vec<_>>();
    let items = rows
        .iter()
        .map(|(id, label, checked)| {
            MenuItem::new(
                *id,
                label.clone(),
                MenuAction::Local(save(selected.clone())),
            )
            .with_state(MenuItemState::checked(*checked))
        })
        .collect();

    MenuSpec {
        id: MenuId::from(id),
        title,
        subtitle: Some(subtitle),
        items,
        tabs: Vec::new(),
        searchable: true,
        search_placeholder: Some(t!("menu.component.search").into_owned()),
        // Honest footer: the checkboxes are a read-only preview of the
        // build-time layout — no Space toggle / reorder handling is wired and
        // Enter reports "not wired" — so promise only navigation (plain
        // English, no i18n key; the localized `menu.component.footer` still
        // advertises the unwired Space toggle).
        footer_hint: Some(
            "Up/Down move | Esc close — read-only preview, save not wired yet".into(),
        ),
        preview: Some(MenuPreview::Text {
            title: Some(t!("menu.component.preview_title").into_owned()),
            body: selected.join(" | "),
        }),
        mode: MenuMode::MultiSelect {
            allow_reorder: true,
            min_selected: 1,
            max_selected: None,
        },
    }
}

pub(super) fn keymap_menu() -> MenuSpec {
    let rows = [
        (
            "global.quit",
            "Ctrl+Q",
            t!("menu.keymap.item.global_quit.desc"),
        ),
        (
            "global.interrupt",
            "Ctrl+C",
            t!("menu.keymap.item.global_interrupt.desc"),
        ),
        (
            "composer.submit",
            "Enter",
            t!("menu.keymap.item.composer_submit.desc"),
        ),
        (
            "composer.move-line",
            "Ctrl+A/E",
            t!("menu.keymap.item.composer_move_line.desc"),
        ),
        (
            "composer.move-char",
            "Ctrl+B/F",
            t!("menu.keymap.item.composer_move_char.desc"),
        ),
        (
            "composer.move-word",
            "Alt+B/F",
            t!("menu.keymap.item.composer_move_word.desc"),
        ),
        (
            "composer.delete-word",
            "Ctrl+W",
            t!("menu.keymap.item.composer_delete_word.desc"),
        ),
        (
            "composer.kill-line",
            "Ctrl+K",
            t!("menu.keymap.item.composer_kill_line.desc"),
        ),
        (
            "menu.accept",
            "Enter",
            t!("menu.keymap.item.menu_accept.desc"),
        ),
        (
            "menu.cancel",
            "Esc",
            t!("menu.keymap.item.menu_cancel.desc"),
        ),
        ("menu.next", "Down/J", t!("menu.keymap.item.menu_next.desc")),
        (
            "menu.previous",
            "Up/K",
            t!("menu.keymap.item.menu_previous.desc"),
        ),
        (
            "diff.open-toggle",
            "Alt+V/Ctrl+V",
            t!("menu.keymap.item.diff_open_toggle.desc"),
        ),
        (
            "diff.stage-hunk",
            "Alt+C/Ctrl+X",
            t!("menu.keymap.item.diff_stage_hunk.desc"),
        ),
        (
            "diff.next-hunk",
            "Alt+H/Ctrl+N",
            t!("menu.keymap.item.diff_next_hunk.desc"),
        ),
    ];
    let items = rows
        .into_iter()
        .map(|(id, key, description)| {
            MenuItem::new(id, key, MenuAction::Noop).with_description(description)
        })
        .collect();

    MenuSpec {
        id: MenuId::from(MENU_KEYMAP),
        title: t!("menu.keymap.title").into_owned(),
        subtitle: Some(t!("menu.keymap.subtitle").into_owned()),
        items,
        tabs: keymap_tabs(),
        searchable: true,
        search_placeholder: Some(t!("menu.keymap.search").into_owned()),
        footer_hint: Some(t!("menu.footer.esc_close").into_owned()),
        preview: Some(MenuPreview::Text {
            title: Some(t!("menu.keymap.preview_title").into_owned()),
            body: t!("menu.keymap.preview_body").into_owned(),
        }),
        mode: MenuMode::SingleSelect,
    }
}

pub(super) fn status_menu(ctx: &MenuContext<'_>) -> MenuSpec {
    let mut items = vec![
        MenuItem::new(
            "status.snapshot",
            t!("menu.status.item.snapshot.label"),
            MenuAction::Noop,
        )
        .with_description(
            ctx.app
                .status
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| t!("menu.common.no_status_supplied").into_owned()),
        ),
        MenuItem::new(
            "status.connection",
            t!("menu.status.item.connection.label"),
            MenuAction::Noop,
        )
        .with_description(
            ctx.app
                .target
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| t!("menu.common.local_offline").into_owned()),
        ),
    ];

    items.extend(status_runtime_items(ctx));

    if let Some(session_id) = ctx.app.selected_session_id.cloned() {
        if ctx
            .availability
            .supports_method(AppUiActionKind::SessionStatusRead.method())
        {
            items.push(
                MenuItem::new(
                    "status.refresh",
                    t!("menu.status.item.refresh.label"),
                    MenuAction::send_appui(AppUiCommand::ReadSessionStatus(
                        SessionStatusReadParams { session_id },
                    )),
                )
                .with_description(t!(
                    "menu.protocol.uses_method",
                    method = AppUiActionKind::SessionStatusRead.method()
                )),
            );
        } else {
            items.push(
                MenuItem::new(
                    "status.refresh",
                    t!("menu.status.item.refresh.label"),
                    MenuAction::Noop,
                )
                .disabled(t!(
                    "menu.protocol.method_not_advertised",
                    method = AppUiActionKind::SessionStatusRead.method()
                )),
            );
        }
    } else {
        items.push(
            MenuItem::new(
                "status.refresh",
                t!("menu.status.item.refresh.label"),
                MenuAction::Noop,
            )
            .disabled(t!("menu.status.requires_open_session")),
        );
    }

    items.push(capability_summary_item(ctx));

    MenuSpec {
        id: MenuId::from(MENU_STATUS),
        title: t!("menu.status.title").into_owned(),
        subtitle: Some(t!("menu.status.subtitle").into_owned()),
        items,
        tabs: Vec::new(),
        searchable: false,
        search_placeholder: None,
        // The Snapshot pane routinely holds more rows than fit, so the footer
        // advertises the scroll keys rather than Esc alone.
        footer_hint: Some(t!("menu.footer.preview_scroll_esc_close").into_owned()),
        preview: Some(MenuPreview::KeyValues {
            title: Some(t!("menu.status.preview_title").into_owned()),
            rows: status_preview_rows(ctx),
        }),
        mode: MenuMode::SingleSelect,
    }
}

pub(super) fn cost_menu(ctx: &MenuContext<'_>) -> MenuBuildResult {
    let Some(session_id) = ctx.app.selected_session_id.cloned() else {
        return MenuBuildResult::Unavailable(MenuStatusSpec {
            id: MenuId::from(MENU_COST),
            title: t!("menu.cost.unavailable_title").into_owned(),
            message: t!("menu.cost.unavailable_no_session").into_owned(),
            footer_hint: Some(t!("menu.footer.esc_close").into_owned()),
        });
    };

    if !ctx
        .availability
        .supports_method(AppUiActionKind::SessionStatusRead.method())
    {
        return MenuBuildResult::Unavailable(MenuStatusSpec {
            id: MenuId::from(MENU_COST),
            title: t!("menu.cost.unavailable_title").into_owned(),
            message: method_missing_reason(ctx, AppUiActionKind::SessionStatusRead.method()),
            footer_hint: Some(t!("menu.footer.esc_close").into_owned()),
        });
    }

    let mut items = vec![
        MenuItem::new(
            "cost.refresh",
            t!("menu.cost.item.refresh.label"),
            MenuAction::send_appui(AppUiCommand::ReadSessionStatus(SessionStatusReadParams {
                session_id,
            })),
        )
        .with_description(t!(
            "menu.protocol.uses_method",
            method = AppUiActionKind::SessionStatusRead.method()
        )),
    ];

    if let Some(status) = ctx.app.runtime_status {
        if let Some(usage) = &status.usage {
            items.extend([
                usage_item(
                    "cost.input",
                    t!("menu.cost.item.input_tokens.label").into_owned(),
                    usage.input_tokens,
                ),
                usage_item(
                    "cost.output",
                    t!("menu.cost.item.output_tokens.label").into_owned(),
                    usage.output_tokens,
                ),
                usage_item(
                    "cost.cached_input",
                    t!("menu.cost.item.cached_input.label").into_owned(),
                    usage.cached_input_tokens,
                ),
                usage_item(
                    "cost.cached_output",
                    t!("menu.cost.item.cached_output.label").into_owned(),
                    usage.cached_output_tokens,
                ),
                cost_item(usage.estimated_cost_micros_usd),
            ]);
            if let Some(oasp) = ctx.app.oasp_telemetry
                && oasp.has_telemetry()
            {
                if let Some(pct) = oasp.kv_cache_hit_rate() {
                    items.push(
                        MenuItem::new(
                            "cost.oasp.kv_hit_rate",
                            format!("KV Cache Hit Rate: {pct:.1}%"),
                            MenuAction::Noop,
                        )
                        .disabled("OASP / prompt prefix cache efficiency"),
                    );
                }
                if oasp.cache_write_tokens() > 0 {
                    items.push(usage_item(
                        "cost.oasp.cache_write",
                        "Cache Write Tokens".to_string(),
                        Some(oasp.cache_write_tokens()),
                    ));
                }
                if oasp.reasoning_tokens() > 0 {
                    items.push(usage_item(
                        "cost.oasp.reasoning",
                        "Reasoning Tokens".to_string(),
                        Some(oasp.reasoning_tokens()),
                    ));
                }
            }
        } else {
            items.push(
                MenuItem::new(
                    "cost.empty",
                    t!("menu.cost.item.empty.label"),
                    MenuAction::Noop,
                )
                .disabled(t!(
                    "menu.protocol.returned_no_items",
                    method = AppUiActionKind::SessionStatusRead.method(),
                    items = t!("menu.cost.usage_totals")
                )),
            );
        }
    } else {
        items.push(
            MenuItem::new(
                "cost.cached",
                t!("menu.cost.item.cached.label"),
                MenuAction::Noop,
            )
            .disabled(t!(
                "menu.protocol.no_cached_result",
                method = AppUiActionKind::SessionStatusRead.method()
            )),
        );
    }

    MenuBuildResult::Ready(MenuSpec {
        id: MenuId::from(MENU_COST),
        title: t!("menu.cost.title").into_owned(),
        subtitle: Some(t!("menu.cost.subtitle").into_owned()),
        items,
        tabs: Vec::new(),
        searchable: false,
        search_placeholder: None,
        footer_hint: Some(t!("menu.cost.footer").into_owned()),
        preview: Some(MenuPreview::KeyValues {
            title: Some(t!("menu.runtime_preview_title").into_owned()),
            rows: status_preview_rows(ctx),
        }),
        mode: MenuMode::SingleSelect,
    })
}

/// A 2-item Yes/No confirm for `/compact`. "Yes" sends `session/compact`
/// (force-compact the current session); "No" closes the menu. Modeled on
/// [`cost_menu`]; gated on the server advertising `session/compact` and on a
/// session being selected.
pub(super) fn compact_confirm_menu(ctx: &MenuContext<'_>) -> MenuBuildResult {
    let Some(session_id) = ctx.app.selected_session_id.cloned() else {
        return MenuBuildResult::Unavailable(MenuStatusSpec {
            id: MenuId::from(MENU_COMPACT_CONFIRM),
            title: t!("menu.compact.unavailable_title").into_owned(),
            message: t!("menu.compact.unavailable_no_session").into_owned(),
            footer_hint: Some(t!("menu.footer.esc_close").into_owned()),
        });
    };

    if !ctx
        .availability
        .supports_method(APPUI_METHOD_SESSION_COMPACT)
    {
        return MenuBuildResult::Unavailable(MenuStatusSpec {
            id: MenuId::from(MENU_COMPACT_CONFIRM),
            title: t!("menu.compact.unavailable_title").into_owned(),
            message: method_missing_reason(ctx, APPUI_METHOD_SESSION_COMPACT),
            footer_hint: Some(t!("menu.footer.esc_close").into_owned()),
        });
    }

    let items = vec![
        MenuItem::new(
            "compact.confirm",
            t!("menu.compact.item.confirm.label"),
            MenuAction::send_appui(AppUiCommand::CompactContext(SessionCompactParams {
                session_id,
            })),
        )
        .with_description(t!("menu.compact.item.confirm.desc").into_owned()),
        MenuItem::new(
            "compact.cancel",
            t!("menu.compact.item.cancel.label"),
            MenuAction::Close,
        ),
    ];

    MenuBuildResult::Ready(MenuSpec {
        id: MenuId::from(MENU_COMPACT_CONFIRM),
        title: t!("menu.compact.title").into_owned(),
        subtitle: Some(t!("menu.compact.subtitle").into_owned()),
        items,
        tabs: Vec::new(),
        searchable: false,
        search_placeholder: None,
        footer_hint: Some(t!("menu.footer.esc_close").into_owned()),
        preview: None,
        mode: MenuMode::SingleSelect,
    })
}

/// `/context` — context-window controls. Folds in the former `/compact`
/// command (now the "Compact now" row, which opens the [`compact_confirm_menu`]
/// confirm) and adds a session-wide toggle for how compaction summarizes: an
/// LLM summary vs the heuristic first-lines strip. The chosen mode persists for
/// the session — auto *and* manual compaction — via `session/compact/mode/set`,
/// taking precedence over the serve `--llm-compaction` flag.
pub(super) fn context_menu(ctx: &MenuContext<'_>) -> MenuBuildResult {
    let Some(session_id) = ctx.app.selected_session_id.cloned() else {
        return MenuBuildResult::Unavailable(MenuStatusSpec {
            id: MenuId::from(MENU_CONTEXT),
            title: t!("menu.context.unavailable_title").into_owned(),
            message: t!("menu.context.unavailable_no_session").into_owned(),
            footer_hint: Some(t!("menu.footer.esc_close").into_owned()),
        });
    };

    if !ctx
        .availability
        .supports_method(APPUI_METHOD_SESSION_COMPACT)
    {
        return MenuBuildResult::Unavailable(MenuStatusSpec {
            id: MenuId::from(MENU_CONTEXT),
            title: t!("menu.context.unavailable_title").into_owned(),
            message: method_missing_reason(ctx, APPUI_METHOD_SESSION_COMPACT),
            footer_hint: Some(t!("menu.footer.esc_close").into_owned()),
        });
    }

    // "Compact now" is always offered (folds in the former `/compact`). The
    // mode toggle needs `session/compact/mode/set`; older backends that only
    // advertise `session/compact` still get a usable menu without dead rows.
    let mut items = vec![
        MenuItem::new(
            "context.compact",
            t!("menu.context.item.compact.label"),
            MenuAction::OpenMenu(MenuId::from(MENU_COMPACT_CONFIRM)),
        )
        .with_description(t!("menu.context.item.compact.desc").into_owned()),
    ];

    if ctx
        .availability
        .supports_method(APPUI_METHOD_SESSION_COMPACT_MODE_SET)
    {
        items.push(
            MenuItem::new(
                "context.mode.llm",
                t!("menu.context.item.llm.label"),
                MenuAction::send_appui(AppUiCommand::SetCompactionMode(SessionCompactModeParams {
                    session_id: session_id.clone(),
                    mode: "llm".to_string(),
                })),
            )
            .with_description(t!("menu.context.item.llm.desc").into_owned()),
        );
        items.push(
            MenuItem::new(
                "context.mode.heuristic",
                t!("menu.context.item.heuristic.label"),
                MenuAction::send_appui(AppUiCommand::SetCompactionMode(SessionCompactModeParams {
                    session_id,
                    mode: "heuristic".to_string(),
                })),
            )
            .with_description(t!("menu.context.item.heuristic.desc").into_owned()),
        );
    }

    // Live context-window usage in the subtitle: `used / max — pct% …` (e.g.
    // `128K / 1M — 13% of context window used`), so the operator sees how full
    // the window is before deciding to compact. Falls back to the static hint
    // until a token estimate is known for the session.
    let subtitle = match ctx.app.context_window_usage {
        Some((used, window)) if window > 0 => {
            let percent = ((used as f64 / window as f64) * 100.0).round().min(100.0) as u16;
            t!(
                "menu.context.subtitle_usage",
                used = crate::app::format_tokens_human(used),
                max = crate::app::format_tokens_human(window),
                pct = percent,
            )
            .into_owned()
        }
        _ => t!("menu.context.subtitle").into_owned(),
    };

    MenuBuildResult::Ready(MenuSpec {
        id: MenuId::from(MENU_CONTEXT),
        title: t!("menu.context.title").into_owned(),
        subtitle: Some(subtitle),
        items,
        tabs: Vec::new(),
        searchable: false,
        search_placeholder: None,
        footer_hint: Some(t!("menu.footer.esc_close").into_owned()),
        preview: context_cache_diagnostics_preview(ctx),
        mode: MenuMode::SingleSelect,
    })
}

pub(super) fn context_cache_diagnostics_preview(ctx: &MenuContext<'_>) -> Option<MenuPreview> {
    let mut rows = Vec::new();
    if let Some(diagnostics) = ctx.app.context_cache_diagnostics {
        if let Some(epoch) = diagnostics.cache_epoch_id.as_deref() {
            rows.push(MenuPreviewRow {
                label: t!("menu.context.diagnostics.cache_epoch").into_owned(),
                value: abbreviate_context_diagnostic_id(epoch),
            });
        }

        let semantic_head = match (
            diagnostics.semantic_head_kind.as_deref(),
            diagnostics.semantic_head_id.as_deref(),
        ) {
            (Some(kind), Some(id)) => Some(format!(
                "{} · {}",
                humanize_context_diagnostic_label(kind),
                abbreviate_context_diagnostic_id(id)
            )),
            (Some(kind), None) => Some(humanize_context_diagnostic_label(kind)),
            (None, Some(id)) => Some(abbreviate_context_diagnostic_id(id)),
            (None, None) => None,
        };
        if let Some(value) = semantic_head {
            rows.push(MenuPreviewRow {
                label: t!("menu.context.diagnostics.semantic_head").into_owned(),
                value,
            });
        }

        if let Some(reason) = diagnostics.last_cache_invalidation_reason.as_deref() {
            rows.push(MenuPreviewRow {
                label: t!("menu.context.diagnostics.last_invalidation").into_owned(),
                value: humanize_context_diagnostic_label(reason),
            });
        }
    }
    if let Some(oasp) = ctx.app.oasp_telemetry
        && oasp.has_telemetry()
    {
        for (label, value) in oasp.telemetry_rows() {
            rows.push(MenuPreviewRow { label, value });
        }
    }

    (!rows.is_empty()).then(|| MenuPreview::KeyValues {
        title: Some(t!("menu.context.diagnostics.title").into_owned()),
        rows,
    })
}

pub(super) fn humanize_context_diagnostic_label(value: &str) -> String {
    const MAX_LABEL_CHARS: usize = 56;

    let humanized = value.replace(['_', '-'], " ");
    if humanized.chars().count() <= MAX_LABEL_CHARS {
        return humanized;
    }
    let prefix: String = humanized.chars().take(MAX_LABEL_CHARS).collect();
    format!("{prefix}…")
}

pub(super) fn abbreviate_context_diagnostic_id(value: &str) -> String {
    const PREFIX_CHARS: usize = 18;
    const SUFFIX_CHARS: usize = 6;
    const MAX_CHARS: usize = PREFIX_CHARS + SUFFIX_CHARS + 1;

    if value.chars().count() <= MAX_CHARS {
        return value.to_owned();
    }
    let prefix: String = value.chars().take(PREFIX_CHARS).collect();
    let mut suffix: Vec<char> = value.chars().rev().take(SUFFIX_CHARS).collect();
    suffix.reverse();
    format!("{prefix}…{}", suffix.into_iter().collect::<String>())
}

pub(super) fn capability_summary_item(ctx: &MenuContext<'_>) -> MenuItem {
    let description = match ctx.availability.capabilities {
        Some(capabilities) => format!(
            "{} method(s), {} feature(s), {} unsupported report(s)",
            capabilities.methods().len(),
            capabilities.features().len(),
            capabilities.unsupported_methods().len()
        ),
        None => "No Octos UI capabilities have been advertised yet".into(),
    };
    MenuItem::new(
        "status.capabilities",
        t!("menu.status.item.capabilities.label"),
        MenuAction::Noop,
    )
    .with_description(description)
}

pub(super) fn status_runtime_items(ctx: &MenuContext<'_>) -> Vec<MenuItem> {
    let Some(status) = ctx.app.runtime_status else {
        if ctx
            .availability
            .supports_method(AppUiActionKind::SessionStatusRead.method())
        {
            return vec![
                MenuItem::new(
                    "status.server",
                    t!("menu.status.item.server.label"),
                    MenuAction::Noop,
                )
                .disabled(t!(
                    "menu.protocol.no_cached_result",
                    method = AppUiActionKind::SessionStatusRead.method()
                )),
            ];
        }
        return Vec::new();
    };

    let mut items = Vec::new();
    if let Some(health) = status_health_value(status) {
        items.push(
            MenuItem::new(
                "status.health",
                t!("menu.statusline.item.health"),
                MenuAction::Noop,
            )
            .with_description(health),
        );
    }
    // Next to Health deliberately: `health` is the runtime's self-report and
    // `cursor` is whether events still reach THIS client, and they disagree —
    // the field report was `Health — ok` beside a snapshot pane reading
    // `cursor: degraded | replay`. The cursor used to be preview-only, so the
    // rows said "ok" about a stream that was dropping events.
    if let Some(cursor) = status_cursor_value(status) {
        items.push(
            MenuItem::new(
                "status.cursor",
                t!("menu.status.item.cursor.label"),
                MenuAction::Noop,
            )
            .with_description(cursor),
        );
    }
    if let Some(usage) = status_usage_value(status) {
        items.push(
            MenuItem::new(
                "status.usage",
                t!("menu.statusline.item.usage"),
                MenuAction::Noop,
            )
            .with_description(usage),
        );
    }
    items.extend(runtime_policy_items(status));
    items
}

pub(super) fn runtime_policy_items(status: &crate::model::SessionRuntimeStatus) -> Vec<MenuItem> {
    let rows: &[(&'static str, &str, Option<String>)] = &[
        (
            "status.runtime_mode",
            "menu.statusline.item.runtime_mode",
            status_runtime_mode_value(status),
        ),
        (
            "status.profile",
            "menu.statusline.item.profile",
            status_profile_value(status),
        ),
        (
            "status.model",
            "menu.statusline.item.model",
            status_model_value(status),
        ),
        (
            "status.provider",
            "menu.statusline.item.provider",
            status_provider_value(status),
        ),
        (
            "status.approval_policy",
            "menu.statusline.item.approval_policy",
            status_approval_policy_value(status),
        ),
        (
            "status.sandbox",
            "menu.statusline.item.sandbox_mode",
            status_sandbox_value(status),
        ),
        (
            "status.filesystem_scope",
            "menu.statusline.item.filesystem_scope",
            status_filesystem_scope_value(status),
        ),
        (
            "status.network",
            "menu.statusline.item.network",
            status_network_value(status),
        ),
        (
            "status.permission_profile",
            "menu.statusline.item.permissions",
            status_permission_value(status),
        ),
        (
            "status.dangerous",
            "menu.statusline.item.dangerous_access",
            status_dangerous_access_value(status),
        ),
        (
            "status.tool_policy",
            "menu.statusline.item.tool_policy",
            status_tool_policy_value(status),
        ),
        (
            "status.tool_contract",
            "menu.statusline.item.tool_contract",
            status_tool_contract_value(status),
        ),
        (
            "status.model_toolset",
            "menu.statusline.item.model_toolset",
            status_model_toolset_value(status),
        ),
        (
            "status.tool_discovery",
            "menu.statusline.item.tool_discovery",
            status_tool_discovery_value(status),
        ),
        (
            "status.mcp",
            "menu.statusline.item.mcp",
            status_mcp_value(status),
        ),
        (
            "status.memory",
            "menu.statusline.item.memory",
            status_memory_value(status),
        ),
        (
            "status.qoe",
            "menu.statusline.item.qoe",
            status_qoe_value(status),
        ),
        (
            "status.queue",
            "menu.statusline.item.queue",
            status_queue_value(status),
        ),
    ];
    rows.iter()
        .filter_map(|(id, key, value)| {
            value
                .as_ref()
                .map(|v| MenuItem::new(*id, t!(*key), MenuAction::Noop).with_description(v))
        })
        .collect()
}

pub(super) fn status_preview_rows(ctx: &MenuContext<'_>) -> Vec<MenuPreviewRow> {
    let mut rows = app_snapshot_rows(ctx.app.clone());
    if let Some(status) = ctx.app.runtime_status {
        if let Some(health) = status_health_value(status) {
            rows.push(MenuPreviewRow {
                label: "health".into(),
                value: health,
            });
        }
        if let Some(usage) = status_usage_value(status) {
            rows.push(MenuPreviewRow {
                label: "usage".into(),
                value: usage,
            });
        }
        if let Some(cursor) = status_cursor_value(status) {
            rows.push(MenuPreviewRow {
                label: "cursor".into(),
                value: cursor,
            });
        }
        rows.extend(runtime_policy_rows(status));
    }
    rows
}

pub(super) fn runtime_policy_rows(
    status: &crate::model::SessionRuntimeStatus,
) -> Vec<MenuPreviewRow> {
    [
        ("runtime_mode", status_runtime_mode_value(status)),
        ("profile", status_profile_value(status)),
        ("model", status_model_value(status)),
        ("provider", status_provider_value(status)),
        ("approval_policy", status_approval_policy_value(status)),
        ("sandbox_mode", status_sandbox_value(status)),
        ("filesystem_scope", status_filesystem_scope_value(status)),
        ("network", status_network_value(status)),
        ("permissions", status_permission_value(status)),
        ("dangerous", status_dangerous_access_value(status)),
        ("tool_policy", status_tool_policy_value(status)),
        ("tool_contract", status_tool_contract_value(status)),
        ("model_toolset", status_model_toolset_value(status)),
        ("tool_discovery", status_tool_discovery_value(status)),
        ("mcp", status_mcp_value(status)),
        ("memory", status_memory_value(status)),
        ("qoe", status_qoe_value(status)),
        ("queue", status_queue_value(status)),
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

pub(super) fn status_runtime_mode_value(
    status: &crate::model::SessionRuntimeStatus,
) -> Option<String> {
    status.runtime_mode.clone().or_else(|| {
        status
            .runtime_policy_stamp
            .as_ref()
            .and_then(|stamp| stamp.runtime_mode.clone())
    })
}

pub(super) fn status_profile_value(status: &crate::model::SessionRuntimeStatus) -> Option<String> {
    status.profile_id.clone().or_else(|| {
        status
            .runtime_policy_stamp
            .as_ref()
            .and_then(|stamp| stamp.profile_id.clone())
    })
}

pub(super) fn status_model_value(status: &crate::model::SessionRuntimeStatus) -> Option<String> {
    status
        .model
        .as_ref()
        .map(|model| model.model.clone())
        .or_else(|| {
            status
                .runtime_policy_stamp
                .as_ref()
                .and_then(|stamp| stamp.model.clone())
        })
}

pub(super) fn status_provider_value(status: &crate::model::SessionRuntimeStatus) -> Option<String> {
    status
        .model
        .as_ref()
        .map(|model| model.provider.clone())
        .or_else(|| {
            status
                .runtime_policy_stamp
                .as_ref()
                .and_then(|stamp| stamp.provider.clone())
        })
}

pub(super) fn status_approval_policy_value(
    status: &crate::model::SessionRuntimeStatus,
) -> Option<String> {
    status.approval_policy.clone().or_else(|| {
        status
            .runtime_policy_stamp
            .as_ref()
            .and_then(|stamp| stamp.approval_policy.clone())
    })
}

pub(super) fn status_sandbox_value(status: &crate::model::SessionRuntimeStatus) -> Option<String> {
    status
        .sandbox_mode
        .clone()
        .or_else(|| {
            status
                .runtime_policy_stamp
                .as_ref()
                .and_then(|stamp| stamp.sandbox_mode.clone())
        })
        .or_else(|| status.sandbox.clone())
        .or_else(|| {
            status
                .runtime_policy_stamp
                .as_ref()
                .and_then(|stamp| stamp.sandbox.clone())
        })
}

pub(super) fn status_filesystem_scope_value(
    status: &crate::model::SessionRuntimeStatus,
) -> Option<String> {
    status.filesystem_scope.clone().or_else(|| {
        status
            .runtime_policy_stamp
            .as_ref()
            .and_then(|stamp| stamp.filesystem_scope.clone())
    })
}

pub(super) fn status_network_value(status: &crate::model::SessionRuntimeStatus) -> Option<String> {
    status.network.clone().or_else(|| {
        status
            .runtime_policy_stamp
            .as_ref()
            .and_then(|stamp| stamp.network.clone())
    })
}

pub(super) fn status_permission_value(
    status: &crate::model::SessionRuntimeStatus,
) -> Option<String> {
    status.permission_profile.clone().or_else(|| {
        status
            .runtime_policy_stamp
            .as_ref()
            .and_then(|stamp| stamp.permission_profile.clone())
    })
}

pub(super) fn status_dangerous_access_value(
    status: &crate::model::SessionRuntimeStatus,
) -> Option<String> {
    let sandbox = status_sandbox_value(status)?;
    let filesystem_scope = status_filesystem_scope_value(status)?;
    (sandbox == "danger-full-access" && filesystem_scope == "host")
        .then(|| "server-confirmed danger-full-access host scope".into())
}

pub(super) fn status_tool_policy_value(
    status: &crate::model::SessionRuntimeStatus,
) -> Option<String> {
    status
        .tool_policy_id
        .clone()
        .or_else(|| {
            status
                .runtime_policy_stamp
                .as_ref()
                .and_then(|stamp| stamp.tool_policy_id.clone())
        })
        .or_else(|| {
            status
                .tool_summary
                .as_ref()
                .and_then(|summary| summary.policy_id.clone())
        })
}

pub(super) fn status_tool_contract_value(
    status: &crate::model::SessionRuntimeStatus,
) -> Option<String> {
    let stamp = status.runtime_policy_stamp.as_ref()?;
    let id = stamp.tool_contract_id.as_ref()?;
    Some(match stamp.tool_contract_version.as_deref() {
        Some(version) if !version.is_empty() => format!("{id} v{version}"),
        _ => id.clone(),
    })
}

pub(super) fn status_model_toolset_value(
    status: &crate::model::SessionRuntimeStatus,
) -> Option<String> {
    status
        .runtime_policy_stamp
        .as_ref()
        .and_then(|stamp| stamp.model_toolset.clone())
}

pub(super) fn status_tool_discovery_value(
    status: &crate::model::SessionRuntimeStatus,
) -> Option<String> {
    status
        .runtime_policy_stamp
        .as_ref()
        .and_then(|stamp| stamp.dynamic_tool_discovery.clone())
}

pub(super) fn status_mcp_value(status: &crate::model::SessionRuntimeStatus) -> Option<String> {
    if !status.mcp_servers.is_empty() {
        return Some(status.mcp_servers.join(", "));
    }

    if let Some(stamp) = status.runtime_policy_stamp.as_ref() {
        if !stamp.mcp_servers.is_empty() {
            return Some(
                stamp
                    .mcp_servers
                    .iter()
                    .map(RuntimePolicyMcpServer::label)
                    .collect::<Vec<_>>()
                    .join(", "),
            );
        }
    }

    status.mcp_summary.as_ref().map(|summary| {
        format!(
            "{} connected, {} connecting, {} failed, {} disabled",
            summary.connected, summary.connecting, summary.failed, summary.disabled
        )
    })
}

pub(super) fn status_memory_value(status: &crate::model::SessionRuntimeStatus) -> Option<String> {
    status.memory_scope.clone().or_else(|| {
        status
            .runtime_policy_stamp
            .as_ref()
            .and_then(|stamp| stamp.memory_scope.clone())
    })
}

pub(super) fn status_qoe_value(status: &crate::model::SessionRuntimeStatus) -> Option<String> {
    status
        .model
        .as_ref()
        .and_then(|model| model.qoe_policy.clone())
        .or_else(|| {
            status
                .runtime_policy_stamp
                .as_ref()
                .and_then(|stamp| stamp.qoe_policy.clone())
        })
}

pub(super) fn status_queue_value(status: &crate::model::SessionRuntimeStatus) -> Option<String> {
    status
        .model
        .as_ref()
        .and_then(|model| model.queue_mode.clone())
        .or_else(|| {
            status
                .runtime_policy_stamp
                .as_ref()
                .and_then(|stamp| stamp.queue_mode.clone())
        })
}

pub(super) fn status_health_value(status: &crate::model::SessionRuntimeStatus) -> Option<String> {
    status
        .health
        .as_ref()
        .map(|health| match health.message.as_deref() {
            Some(message) if !message.is_empty() => format!("{} ({message})", health.status),
            _ => health.status.clone(),
        })
}

pub(super) fn status_usage_value(status: &crate::model::SessionRuntimeStatus) -> Option<String> {
    let usage = status.usage.as_ref()?;
    let mut parts = Vec::new();
    if let Some(tokens) = usage.input_tokens {
        parts.push(format!("in {tokens}"));
    }
    if let Some(tokens) = usage.output_tokens {
        parts.push(format!("out {tokens}"));
    }
    if let Some(tokens) = usage.cached_input_tokens {
        parts.push(format!("cached-in {tokens}"));
    }
    if let Some(tokens) = usage.cached_output_tokens {
        parts.push(format!("cached-out {tokens}"));
    }
    if let Some(cost) = usage.estimated_cost_micros_usd {
        parts.push(format!("cost ${:.4}", cost as f64 / 1_000_000.0));
    }
    (!parts.is_empty()).then(|| parts.join(" | "))
}

pub(super) fn usage_item(id: &'static str, label: String, value: Option<u64>) -> MenuItem {
    MenuItem::new(id, label, MenuAction::Noop)
        .with_description(value.map_or_else(|| "not reported".into(), |value| value.to_string()))
        .maybe_disabled(value.is_none().then_some("not reported".into()))
}

pub(super) fn cost_item(value: Option<u64>) -> MenuItem {
    let description = value
        .map(format_micros_usd)
        .unwrap_or_else(|| "not reported".into());
    MenuItem::new(
        "cost.estimated",
        t!("menu.cost.item.estimated.label"),
        MenuAction::Noop,
    )
    .with_description(description)
    .maybe_disabled(value.is_none().then_some("not reported".into()))
}

pub(super) fn format_micros_usd(value: u64) -> String {
    format!("${:.4}", value as f64 / 1_000_000.0)
}

pub(super) fn status_cursor_value(status: &crate::model::SessionRuntimeStatus) -> Option<String> {
    let cursor = status.cursor.as_ref()?;
    let mut parts = Vec::new();
    if let Some(cursor) = cursor.cursor.as_ref() {
        parts.push(format!("{}#{}", cursor.stream, cursor.seq));
    }
    parts.push(if cursor.healthy {
        "healthy".into()
    } else {
        "degraded".into()
    });
    if cursor.replay_supported {
        parts.push("replay".into());
    }
    if let Some(detail) = cursor.detail.as_deref().filter(|detail| !detail.is_empty()) {
        parts.push(detail.into());
    }
    Some(parts.join(" | "))
}

pub(super) fn command_description(description: &str, aliases: &[&str]) -> String {
    let desc = t!(description).into_owned();
    if aliases.is_empty() {
        desc
    } else {
        format!(
            "{desc} {} {}",
            t!("command.aliases_label"),
            aliases.join(", ")
        )
    }
}

pub(super) fn status_line_items(app: MenuAppSnapshot<'_>) -> [(&'static str, String, bool); 9] {
    [
        (
            "state",
            t!(
                "menu.statusline.item.state_label",
                value = app.status.unwrap_or("idle")
            )
            .into_owned(),
            true,
        ),
        (
            "target",
            t!(
                "menu.statusline.item.target_label",
                value = app.target.unwrap_or("local")
            )
            .into_owned(),
            true,
        ),
        (
            "cwd",
            t!(
                "menu.statusline.item.cwd_label",
                value = app.cwd.unwrap_or("unknown")
            )
            .into_owned(),
            true,
        ),
        (
            "model",
            t!(
                "menu.statusline.item.model_label",
                value = app.current_model.unwrap_or("not supplied")
            )
            .into_owned(),
            true,
        ),
        (
            "profile",
            t!(
                "menu.statusline.item.profile_label",
                value = app.current_profile.unwrap_or("default")
            )
            .into_owned(),
            true,
        ),
        (
            "session",
            t!(
                "menu.statusline.item.session_label",
                value = app.selected_session_title.unwrap_or("none")
            )
            .into_owned(),
            true,
        ),
        (
            "task",
            t!(
                "menu.statusline.item.task_label",
                value = app.selected_task_title.unwrap_or("none")
            )
            .into_owned(),
            false,
        ),
        (
            "background_tasks",
            t!(
                "menu.statusline.item.background_label",
                value = app.background_task_count
            )
            .into_owned(),
            true,
        ),
        (
            "approval",
            t!("menu.statusline.item.approval_label").into_owned(),
            true,
        ),
    ]
}

pub(super) fn title_items(app: MenuAppSnapshot<'_>) -> [(&'static str, String, bool); 7] {
    [
        ("app", "octoscode".into(), true),
        (
            "session",
            app.selected_session_title.unwrap_or("no session").into(),
            true,
        ),
        ("state", app.status.unwrap_or("idle").into(), true),
        ("cwd", app.cwd.unwrap_or("unknown").into(), false),
        ("model", app.current_model.unwrap_or("model").into(), false),
        (
            "background_tasks",
            format!("{} tasks", app.background_task_count),
            true,
        ),
        (
            "profile",
            app.current_profile.unwrap_or("default").into(),
            false,
        ),
    ]
}

pub(super) fn app_snapshot_rows(app: MenuAppSnapshot<'_>) -> Vec<MenuPreviewRow> {
    [
        ("status", app.status),
        ("target", app.target),
        ("cwd", app.cwd),
        ("profile", app.current_profile),
        (
            "session_id",
            app.selected_session_id
                .map(|session_id| session_id.0.as_str()),
        ),
        ("session", app.selected_session_title),
        ("task", app.selected_task_title),
    ]
    .into_iter()
    .filter_map(|(label, value)| {
        value.map(|value| MenuPreviewRow {
            label: label.into(),
            value: value.into(),
        })
    })
    .collect()
}

pub(super) fn keymap_tabs() -> Vec<MenuTab> {
    [
        ("global", t!("menu.keymap.tab.global")),
        ("composer", t!("menu.keymap.tab.composer")),
        ("menu", t!("menu.keymap.tab.menu")),
        ("task", t!("menu.keymap.tab.task")),
        ("approval", t!("menu.keymap.tab.approval")),
    ]
    .into_iter()
    .enumerate()
    .map(|(idx, (id, label))| MenuTab {
        id: id.to_owned(),
        label: label.into_owned(),
        active: idx == 0,
        count: None,
    })
    .collect()
}

pub(super) fn numeric_shortcut(index: usize) -> Option<KeyBinding> {
    let digit = char::from_digit((index + 1) as u32, 10)?;
    Some(KeyBinding::new(KeyCode::Char(digit), KeyModifiers::empty()))
}

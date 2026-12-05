use super::*;

pub(super) fn resume_menu(ctx: &MenuContext<'_>) -> MenuBuildResult {
    if ctx.app.resume_sessions.is_empty() {
        // Distinguish "the fetch already returned zero sessions" from "the fetch
        // is still in flight". Only the latter renders `Loading`; a completed
        // fetch with no sessions renders a terminal placeholder instead of
        // spinning forever (`resume_list_loaded` flips true when a `session/list`
        // result is applied — see `Store::apply_session_list_result`).
        if ctx.app.resume_list_loaded {
            return MenuBuildResult::Unavailable(MenuStatusSpec {
                id: MenuId::from(MENU_RESUME),
                title: t!("menu.resume.title").into_owned(),
                message: t!("menu.resume.empty").into_owned(),
                footer_hint: Some(t!("menu.footer.esc_close").into_owned()),
            });
        }
        return MenuBuildResult::Loading(MenuStatusSpec {
            id: MenuId::from(MENU_RESUME),
            title: t!("menu.resume.title").into_owned(),
            message: t!("menu.resume.loading").into_owned(),
            footer_hint: Some(t!("menu.footer.esc_close").into_owned()),
        });
    }

    let items = ctx
        .app
        .resume_sessions
        .iter()
        .map(|row| {
            // Label: `{short_id}  {prompt}` — the short id doubles as the
            // `/resume <id>` prefix handle; the prompt prefers the last user
            // message, then the title, then a placeholder.
            let short_id = short_session_id(&row.id);
            let prompt = row
                .last_prompt
                .as_deref()
                .filter(|prompt| !prompt.trim().is_empty())
                .or_else(|| {
                    row.title
                        .as_deref()
                        .filter(|title| !title.trim().is_empty())
                })
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| t!("menu.resume.no_preview").into_owned());
            let label = format!("{short_id}  {}", truncate_display_width(&prompt, 60));
            // Description: relative datetime (when the server sent one) + count.
            let description = match row.updated_at.as_deref() {
                Some(updated) if !updated.is_empty() => {
                    format!(
                        "{} · {}",
                        crate::store::relative_time(updated),
                        t!("menu.resume.message_count", count = row.message_count)
                    )
                }
                _ => t!("menu.resume.message_count", count = row.message_count).into_owned(),
            };
            MenuItem::new(
                row.id.clone(),
                label,
                MenuAction::Local(LocalAction::ResumeSession(row.id.clone())),
            )
            .with_description(description)
        })
        .collect();

    MenuBuildResult::Ready(MenuSpec {
        id: MenuId::from(MENU_RESUME),
        title: t!("menu.resume.title").into_owned(),
        subtitle: Some(t!("menu.resume.subtitle").into_owned()),
        items,
        tabs: Vec::new(),
        searchable: true,
        search_placeholder: Some(t!("menu.resume.search").into_owned()),
        footer_hint: Some(t!("menu.resume.footer").into_owned()),
        preview: None,
        mode: MenuMode::SingleSelect,
    })
}

/// A short, human-meaningful, usually-unique handle for a session id of the
/// canonical `channel:profile:base#topic` shape. The topic (after `#`) is what
/// users recognize and is unique per base — a far better `/resume <id>` handle
/// than a fixed 6-char prefix, which collides for every id sharing a namespace
/// prefix (`dev:local:tui#a` / `#b` both → `dev:lo`, codex P2). Falls back to
/// the base segment (after the last `:`), then the whole id. `resolve_resume_
/// session` matches this handle via an exact-topic step.
pub(super) fn short_session_id(id: &str) -> String {
    if let Some((_, topic)) = id.rsplit_once('#')
        && !topic.is_empty()
    {
        return topic.to_string();
    }
    if let Some((_, base)) = id.rsplit_once(':')
        && !base.is_empty()
    {
        return base.to_string();
    }
    id.to_string()
}

/// Truncate `text` to at most `max_cols` display columns (unicode-width aware,
/// so CJK/emoji don't overrun the row), collapsing to the first non-blank line
/// and appending `…` when it overflows.
pub(super) fn truncate_display_width(text: &str, max_cols: usize) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    let mut out = String::new();
    let mut width = 0usize;
    for ch in line.chars() {
        let ch_width = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if width + ch_width > max_cols {
            out.push('…');
            break;
        }
        out.push(ch);
        width += ch_width;
    }
    out
}

/// `/rewind` turn picker. Unlike `/resume` this needs no async fetch — the
/// active session's user turns are already in the local transcript, snapshotted
/// into `rewind_turns` when the picker opens. Empty → `Unavailable` (nothing to
/// rewind to); otherwise one selectable row per user turn (newest-first), and
/// picking a row drops the later turns via `session/rollback` and puts that
/// message back in the composer to edit and resend. All visible strings use
/// the same locale catalogue as the rest of the menu system.
pub(super) fn rewind_menu(ctx: &MenuContext<'_>) -> MenuBuildResult {
    if ctx.app.rewind_turns.is_empty() {
        return MenuBuildResult::Unavailable(MenuStatusSpec {
            id: MenuId::from(MENU_REWIND),
            title: t!("menu.rewind.title").into_owned(),
            message: t!("menu.rewind.empty").into_owned(),
            footer_hint: Some(t!("menu.footer.esc_close").into_owned()),
        });
    }

    // Bind every row to the session the rows were built from: the dispatch
    // side refuses a pick whose session no longer matches the active one (the
    // user switched sessions while the picker was open).
    let session_id = ctx
        .app
        .selected_session_id
        .map(|key| key.0.clone())
        .unwrap_or_default();
    let items = ctx
        .app
        .rewind_turns
        .iter()
        .map(|row| {
            // Label: `#{checkpoint}  {preview}`; description: relative datetime
            // (when the source message carried one) + the explicit drop count.
            let label = format!("#{}  {}", row.checkpoint, row.preview);
            let description = match row.timestamp.as_deref() {
                Some(timestamp) if !timestamp.is_empty() => {
                    format!(
                        "{} · {}",
                        crate::store::relative_time(timestamp),
                        t!("menu.rewind.drop_count", count = row.num_turns)
                    )
                }
                _ => t!("menu.rewind.drop_count", count = row.num_turns).into_owned(),
            };
            MenuItem::new(
                format!("rewind:{}", row.num_turns),
                label,
                MenuAction::Local(LocalAction::RewindToTurn {
                    session_id: session_id.clone(),
                    num_turns: row.num_turns,
                    prefill: row.prefill.clone(),
                }),
            )
            .with_description(description)
        })
        .collect();

    MenuBuildResult::Ready(MenuSpec {
        id: MenuId::from(MENU_REWIND),
        title: t!("menu.rewind.title").into_owned(),
        subtitle: Some(t!("menu.rewind.subtitle").into_owned()),
        items,
        tabs: Vec::new(),
        searchable: true,
        search_placeholder: Some(t!("menu.rewind.search").into_owned()),
        footer_hint: Some(t!("menu.rewind.footer").into_owned()),
        preview: None,
        mode: MenuMode::SingleSelect,
    })
}

/// `@` composer file picker (#363): one searchable row per workspace file,
/// labeled with the relative path; Enter inserts that path at the composer
/// cursor (`LocalAction::InsertComposerText`, which also closes the picker).
///
/// The rows come from the scan `Store::open_composer_file_picker` stored on
/// `AppState::file_picker` at open time — the menu build itself never touches
/// the filesystem, so search-refresh keystrokes stay cheap. No numeric
/// shortcuts: digits must FILTER here (file names contain digits).
pub(super) fn file_picker_menu(ctx: &MenuContext<'_>) -> MenuBuildResult {
    let Some(picker) = ctx.app.file_picker else {
        // Opened without a scan snapshot (should not happen via `@`): render
        // an explanatory status instead of an empty shell.
        return MenuBuildResult::Unavailable(MenuStatusSpec::new(
            crate::menu::registry::MENU_FILE_PICKER,
            t!("menu.file_picker.title").into_owned(),
            t!("menu.file_picker.item.empty.label").into_owned(),
        ));
    };

    let mut items: Vec<MenuItem> = picker
        .files
        .iter()
        .map(|path| {
            MenuItem::new(
                path.clone(),
                path.clone(),
                // Trailing space so the prompt keeps reading naturally after
                // the inserted `@path` token.
                MenuAction::Local(LocalAction::InsertComposerText(format!("{path} "))),
            )
        })
        .collect();
    if items.is_empty() {
        items.push(
            MenuItem::new(
                "file_picker.empty",
                t!("menu.file_picker.item.empty.label"),
                MenuAction::Noop,
            )
            .disabled(t!("menu.file_picker.item.empty.desc").into_owned()),
        );
    } else if picker.truncated {
        items.push(
            MenuItem::new(
                "file_picker.truncated",
                t!(
                    "menu.file_picker.item.truncated.label",
                    count = picker.files.len()
                ),
                MenuAction::Noop,
            )
            .with_state(MenuItemState {
                non_selectable: true,
                ..MenuItemState::default()
            }),
        );
    }

    MenuBuildResult::Ready(MenuSpec {
        id: MenuId::from(crate::menu::registry::MENU_FILE_PICKER),
        title: t!("menu.file_picker.title").into_owned(),
        subtitle: Some(picker.root.clone()),
        items,
        tabs: Vec::new(),
        searchable: true,
        search_placeholder: Some(t!("menu.file_picker.search").into_owned()),
        footer_hint: Some(t!("menu.file_picker.footer").into_owned()),
        preview: None,
        mode: MenuMode::SingleSelect,
    })
}

/// Fuzzy Command Palette (`Ctrl+P` / `Ctrl+X p`): quick TUI actions + every
/// visible slash command in one searchable fuzzy picker.
pub(super) fn command_palette_menu(ctx: &MenuContext<'_>) -> MenuBuildResult {
    let mut items = vec![
        MenuItem::new(
            "palette.editor",
            "Edit prompt in $EDITOR (Ctrl+X e)",
            MenuAction::Local(LocalAction::OpenExternalEditor),
        )
        .with_description("Suspend TUI and edit the current composer draft in $VISUAL/$EDITOR"),
        MenuItem::new(
            "palette.copy_code",
            "Copy last code block (Ctrl+X y)",
            MenuAction::Local(LocalAction::CopyLastCodeBlock),
        )
        .with_description("Copy the most recent assistant fenced code block to the clipboard"),
        MenuItem::new(
            "palette.transcript_search",
            "Search transcript (Ctrl+X f)",
            MenuAction::Local(LocalAction::OpenTranscriptSearch),
        )
        .with_description("Find matching messages in the active conversation"),
        MenuItem::new(
            "palette.history_search",
            "Reverse history search (Ctrl+R / Ctrl+X r)",
            MenuAction::Local(LocalAction::OpenHistorySearch),
        )
        .with_description("Fuzzy-search previously submitted prompts"),
        MenuItem::new(
            "palette.sessions",
            "Switch session (Ctrl+S)",
            MenuAction::OpenMenu(MenuId::from(crate::menu::registry::MENU_SESSIONS)),
        )
        .with_description("Open the session and peer switcher"),
        MenuItem::new(
            "palette.theme",
            "Switch color theme (/theme)",
            MenuAction::OpenMenu(MenuId::from(MENU_THEME)),
        )
        .with_description("Choose a built-in or custom TOML palette"),
        MenuItem::new(
            "palette.model",
            "Switch model (/model)",
            MenuAction::OpenMenu(MenuId::from(MENU_MODEL)),
        )
        .with_description("Inspect or switch the active LLM model"),
    ];

    for spec in crate::menu::core_command_specs() {
        let slash = spec.slash_name();
        let mut item = MenuItem::new(
            format!("cmd.{}", spec.name),
            slash.clone(),
            MenuAction::Local(LocalAction::RunSlashCommand(slash)),
        );
        if !spec.description.is_empty() {
            item = item.with_description(spec.description.to_string());
        }
        items.push(item);
    }

    let workspace_dir = ctx
        .app
        .cwd
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_dir())
        .or_else(|| std::env::current_dir().ok());
    if let Some(cwd) = workspace_dir {
        for cmd in crate::custom_commands::discover_custom_commands(&cwd) {
            let slash = format!("/{}", cmd.name);
            items.push(
                MenuItem::new(
                    format!("custom.{}", cmd.name),
                    slash.clone(),
                    MenuAction::Local(LocalAction::RunSlashCommand(slash)),
                )
                .with_description(cmd.description),
            );
        }
    }
    MenuBuildResult::Ready(MenuSpec {
        id: MenuId::from(crate::menu::registry::MENU_COMMAND_PALETTE),
        title: "Command Palette".to_string(),
        subtitle: Some("Type to fuzzy-filter actions and slash commands".to_string()),
        items,
        tabs: Vec::new(),
        searchable: true,
        search_placeholder: Some("Type a command or action...".to_string()),
        footer_hint: Some("Enter run · Esc close".to_string()),
        preview: None,
        mode: MenuMode::SingleSelect,
    })
}

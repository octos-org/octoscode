//! Interactive `/artifact` Picker Overlay (with GFM + ASCII Mermaid preview and
//! `$EDITOR` handoff) and collapsible live `plan/updated` checklist HUD.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use octos_ui_protocol::ui_protocol::PlanItemStatus;
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};

use crate::model::AppState;
use crate::theme::Palette;

/// One artifact entry displayed inside the `/artifact` picker overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactPickerEntry {
    pub key: String,
    pub title: String,
    pub kind: String,
    pub source: String,
    pub body: String,
    pub file_path: Option<PathBuf>,
}

/// Interactive state for the `/artifact` picker overlay stored on [`AppState`].
#[derive(Debug, Clone, Default)]
pub struct ArtifactPickerState {
    pub active: bool,
    pub selected: usize,
    pub preview_scroll: u16,
    pub entries: Vec<ArtifactPickerEntry>,
    pub reviewed_keys: HashSet<String>,
    /// File path queued by pressing `e` inside `/artifact` so the event loop
    /// cleanly suspends the TUI and opens it in `$EDITOR`.
    pub pending_open_in_editor: Option<PathBuf>,
}

impl ArtifactPickerState {
    pub fn open(&mut self, entries: Vec<ArtifactPickerEntry>) {
        self.active = true;
        self.entries = entries;
        self.preview_scroll = 0;
        if self.selected >= self.entries.len() {
            self.selected = 0;
        }
        if let Some(entry) = self.entries.get(self.selected) {
            self.reviewed_keys.insert(entry.key.clone());
        }
    }

    pub fn close(&mut self) {
        self.active = false;
        self.preview_scroll = 0;
    }

    pub fn select_next(&mut self) {
        if self.entries.is_empty() {
            return;
        }
        self.selected = (self.selected + 1) % self.entries.len();
        self.preview_scroll = 0;
        if let Some(entry) = self.entries.get(self.selected) {
            self.reviewed_keys.insert(entry.key.clone());
        }
    }

    pub fn select_prev(&mut self) {
        if self.entries.is_empty() {
            return;
        }
        self.selected = if self.selected == 0 {
            self.entries.len() - 1
        } else {
            self.selected - 1
        };
        self.preview_scroll = 0;
        if let Some(entry) = self.entries.get(self.selected) {
            self.reviewed_keys.insert(entry.key.clone());
        }
    }

    pub fn selected_entry(&self) -> Option<&ArtifactPickerEntry> {
        self.entries.get(self.selected)
    }

    pub fn is_reviewed(&self, key: &str) -> bool {
        self.reviewed_keys.contains(key)
    }

    /// Reload cached body text for a file-backed artifact after `$EDITOR` exits,
    /// resetting preview scroll and reconciling review status if contents changed.
    pub fn reload_edited_path(&mut self, path: &Path) -> bool {
        let Ok(updated) = std::fs::read_to_string(path) else {
            return false;
        };
        let mut reloaded = false;
        for entry in &mut self.entries {
            if entry.file_path.as_deref() == Some(path) {
                if entry.body != updated {
                    entry.body = updated.clone();
                    self.preview_scroll = 0;
                    self.reviewed_keys.insert(entry.key.clone());
                }
                reloaded = true;
            }
        }
        reloaded
    }
}

/// Gather artifacts from session state, active artifact detail, and local
/// `.octos/artifacts/*.md` deliverables in the workspace root.
pub fn collect_artifacts(
    app: &AppState,
    workspace_root: Option<&Path>,
) -> Vec<ArtifactPickerEntry> {
    let mut entries = Vec::new();
    let mut seen = HashSet::new();

    if app.artifact_detail.active || !app.artifact_detail.content.trim().is_empty() {
        let title = if app.artifact_detail.title.trim().is_empty() {
            "Active artifact".to_string()
        } else {
            app.artifact_detail.title.clone()
        };
        let key = format!("detail:{title}");
        seen.insert(key.clone());
        entries.push(ArtifactPickerEntry {
            key,
            title,
            kind: "deliverable".into(),
            source: "session".into(),
            body: app.artifact_detail.content.clone(),
            file_path: None,
        });
    }

    for item in &app.artifacts.items {
        let key = format!("pane:{}:{}", item.title, item.source);
        if !seen.insert(key.clone()) {
            continue;
        }
        let path_candidate = PathBuf::from(&item.source);
        let (body, file_path) = if path_candidate.is_file() {
            let content = std::fs::read_to_string(&path_candidate)
                .unwrap_or_else(|_| format!("({} · {})", item.kind, item.status));
            (content, Some(path_candidate))
        } else {
            (
                format!(
                    "# {}\n\n- Kind: {}\n- Source: {}\n- Status: {}\n",
                    item.title, item.kind, item.source, item.status
                ),
                None,
            )
        };
        entries.push(ArtifactPickerEntry {
            key,
            title: item.title.clone(),
            kind: item.kind.clone(),
            source: item.source.clone(),
            body,
            file_path,
        });
    }

    if let Some(root) = workspace_root {
        let dir = root.join(".octos").join("artifacts");
        if let Ok(read_dir) = std::fs::read_dir(&dir) {
            let mut files: Vec<PathBuf> = read_dir
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.is_file()
                        && p.extension()
                            .and_then(|e| e.to_str())
                            .is_some_and(|ext| matches!(ext, "md" | "txt" | "json"))
                })
                .collect();
            files.sort();
            for path in files.into_iter().take(64) {
                let title = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "artifact".into());
                let key = format!("file:{}", path.display());
                if !seen.insert(key.clone()) {
                    continue;
                }
                let body = std::fs::read_to_string(&path).unwrap_or_default();
                entries.push(ArtifactPickerEntry {
                    key,
                    title,
                    kind: "markdown".into(),
                    source: path.display().to_string(),
                    body,
                    file_path: Some(path),
                });
            }
        }
    }

    entries
}

/// Convert simple Mermaid fenced blocks (`flowchart` / `graph` / `sequenceDiagram`)
/// into readable Unicode ASCII diagrams so `/artifact` previews render diagrams
/// cleanly in any terminal.
pub fn expand_mermaid_blocks_to_ascii(markdown: &str) -> String {
    let mut out = String::with_capacity(markdown.len());
    let mut in_mermaid = false;
    let mut mermaid_buf = Vec::new();

    for line in markdown.lines() {
        let trimmed = line.trim();
        if !in_mermaid && (trimmed == "```mermaid" || trimmed == "~~~mermaid") {
            in_mermaid = true;
            mermaid_buf.clear();
            continue;
        }
        if in_mermaid && (trimmed == "```" || trimmed == "~~~") {
            in_mermaid = false;
            out.push_str("```text\n");
            out.push_str(&render_mermaid_ascii(&mermaid_buf.join("\n")));
            out.push_str("\n```\n");
            continue;
        }
        if in_mermaid {
            mermaid_buf.push(line.to_string());
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    if in_mermaid {
        out.push_str("```text\n");
        out.push_str(&render_mermaid_ascii(&mermaid_buf.join("\n")));
        out.push_str("\n```\n");
    }
    out
}

/// Render Mermaid arrow edges (`A --> B`, `A -->|label| B`, `A->>B: msg`) as
/// crisp Unicode box/arrow lines.
pub fn render_mermaid_ascii(source: &str) -> String {
    let mut rendered = Vec::new();
    for raw in source.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("%%") {
            continue;
        }
        if line.starts_with("flowchart") || line.starts_with("graph") {
            rendered.push(format!("┌─ Diagram ({line}) ─┐"));
            continue;
        }
        if line.starts_with("sequenceDiagram") {
            rendered.push("┌─ Sequence Diagram ─┐".to_string());
            continue;
        }
        if let Some((lhs, rhs)) = line.split_once("-->") {
            let from = clean_mermaid_node(lhs);
            let (edge_label, to_raw) = if let Some(rest) = rhs.trim().strip_prefix('|') {
                if let Some((lbl, after)) = rest.split_once('|') {
                    (Some(lbl.trim()), after)
                } else {
                    (None, rhs)
                }
            } else {
                (None, rhs)
            };
            let to = clean_mermaid_node(to_raw);
            if let Some(lbl) = edge_label {
                rendered.push(format!("  [{from}] ──({lbl})──▶ [{to}]"));
            } else {
                rendered.push(format!("  [{from}] ───▶ [{to}]"));
            }
        } else if let Some((lhs, rhs)) = line.split_once("->>") {
            let from = lhs.trim();
            let (to, msg) = rhs
                .split_once(':')
                .map(|(t, m)| (t.trim(), m.trim()))
                .unwrap_or((rhs.trim(), ""));
            if msg.is_empty() {
                rendered.push(format!("  {from} ━━━▶ {to}"));
            } else {
                rendered.push(format!("  {from} ━━━▶ {to}: {msg}"));
            }
        } else {
            rendered.push(format!("  {line}"));
        }
    }
    if rendered.is_empty() {
        "  (empty mermaid diagram)".into()
    } else {
        rendered.join("\n")
    }
}

fn clean_mermaid_node(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some((_, inner)) = trimmed.split_once('[')
        && let Some(label) = inner.strip_suffix(']')
    {
        return label.trim().trim_matches('"').to_string();
    }
    trimmed.trim_matches('"').to_string()
}

/// Render the full-screen interactive `/artifact` picker & GFM preview overlay.
pub fn render_artifact_picker_overlay<F: crate::tui_terminal::FrameLike>(
    frame: &mut F,
    app: &AppState,
    palette: Palette,
) {
    let area = frame.area();
    frame.render_widget(Clear, area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(5), Constraint::Length(3)])
        .split(area);

    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(34), Constraint::Percentage(66)])
        .split(chunks[0]);

    let picker = &app.artifact_picker;
    let mut list_lines = Vec::new();
    if picker.entries.is_empty() {
        list_lines.push(Line::from(Span::styled(
            "  No session or .octos/artifacts/*.md deliverables yet.",
            palette.muted(),
        )));
    } else {
        for (idx, entry) in picker.entries.iter().enumerate() {
            let selected = idx == picker.selected.min(picker.entries.len().saturating_sub(1));
            let badge = if picker.is_reviewed(&entry.key) {
                "[REVIEWED]"
            } else {
                "[NEW]"
            };
            let line = format!(
                "{} {} {}",
                if selected { "▸" } else { " " },
                badge,
                entry.title
            );
            list_lines.push(Line::from(Span::styled(
                line,
                if selected {
                    palette.selected().add_modifier(Modifier::BOLD)
                } else {
                    palette.text()
                },
            )));
        }
    }
    let left = Paragraph::new(Text::from(list_lines)).block(
        Block::default()
            .title(format!(" Artifacts ({}) ", picker.entries.len()))
            .borders(Borders::ALL)
            .border_style(palette.border())
            .style(Style::default().bg(palette.surface)),
    );
    frame.render_widget(left, cols[0]);

    let preview_width = cols[1].width.saturating_sub(4).max(16) as usize;
    let (preview_title, preview_lines) = if let Some(entry) = picker.selected_entry() {
        let preprocessed = expand_mermaid_blocks_to_ascii(&entry.body);
        let rendered = crate::markdown::render_gfm_markdown(&preprocessed, preview_width, palette);
        (format!(" {} ({}) ", entry.title, entry.kind), rendered)
    } else {
        (
            " Preview ".to_string(),
            vec![Line::from(Span::styled(
                "Select an artifact to inspect.",
                palette.muted(),
            ))],
        )
    };
    let right = Paragraph::new(Text::from(preview_lines))
        .scroll((picker.preview_scroll, 0))
        .block(
            Block::default()
                .title(preview_title)
                .borders(Borders::ALL)
                .border_style(palette.border())
                .style(Style::default().bg(palette.surface)),
        )
        .wrap(Wrap { trim: false });
    frame.render_widget(right, cols[1]);

    let editor_hint = picker
        .selected_entry()
        .and_then(|e| e.file_path.as_ref())
        .map(|_| " · e open in $EDITOR")
        .unwrap_or("");
    let footer = Paragraph::new(Line::from(Span::styled(
        format!("↑/↓ select · PgUp/PgDn scroll preview{editor_hint} · Esc close"),
        palette.muted(),
    )))
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(palette.border())
            .style(Style::default().bg(palette.surface_alt)),
    );
    frame.render_widget(footer, chunks[1]);
}

/// Compact summary badge for the active session's `plan/updated` checklist HUD.
pub fn plan_checklist_badge(app: &AppState) -> Option<String> {
    let session = app.active_session()?;
    let plan = app.session_autonomy_for(&session.id)?.plan.as_ref()?;
    if plan.items.is_empty() {
        return None;
    }
    let total = plan.items.len();
    let done = plan
        .items
        .iter()
        .filter(|i| i.status == PlanItemStatus::Completed)
        .count();
    let active_step = plan
        .items
        .iter()
        .find(|i| i.status == PlanItemStatus::InProgress)
        .map(|i| i.title.as_str());
    let running_workers = crate::swarm_cockpit::collect_swarm_workers(app)
        .into_iter()
        .filter(|w| w.is_live)
        .count();

    if app.plan_hud_collapsed {
        Some(format!("plan {done}/{total}"))
    } else if let Some(step) = active_step {
        let worker_note = if running_workers > 1 {
            format!(" · {running_workers} workers")
        } else {
            String::new()
        };
        let short: String = step.chars().take(28).collect();
        Some(format!("plan {done}/{total} ▶ {short}{worker_note}"))
    } else {
        Some(format!("plan {done}/{total}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mermaid_ascii_expands_flowchart_and_sequence_diagrams() {
        let md = "# Spec\n\n```mermaid\nflowchart LR\nA[Client] -->|RPC| B[Server]\n```\n";
        let expanded = expand_mermaid_blocks_to_ascii(md);
        assert!(expanded.contains("[Client] ──(RPC)──▶ [Server]"));

        let seq = render_mermaid_ascii("sequenceDiagram\nTUI->>Server: session/open");
        assert!(seq.contains("TUI ━━━▶ Server: session/open"));
    }

    #[test]
    fn artifact_picker_tracks_reviewed_status_and_discovers_workspace_files() {
        let dir = tempfile::tempdir().unwrap();
        let art_dir = dir.path().join(".octos/artifacts");
        std::fs::create_dir_all(&art_dir).unwrap();
        std::fs::write(art_dir.join("plan.md"), "# Plan\n\n- step 1\n").unwrap();

        let mut backend = crate::transport::MockAppUiBackend::default();
        let state = crate::model::AppState::from_snapshot(
            crate::transport::AppUiBackend::bootstrap(&mut backend).unwrap(),
        );
        let entries = collect_artifacts(&state, Some(dir.path()));
        assert!(entries.iter().any(|e| e.title == "plan.md"));

        let mut picker = ArtifactPickerState::default();
        picker.open(entries);
        assert!(picker.active);
        let first_key = picker.selected_entry().unwrap().key.clone();
        assert!(picker.is_reviewed(&first_key));
    }
}

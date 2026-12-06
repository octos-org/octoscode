//! Unified Multi-Agent & Swarm Cockpit overlay (`/swarm`, `Ctrl+X a`).
//!
//! Consolidates workspace peers, sub-agents, shared message board feeds,
//! per-peer token budgets, macOS-safe inline approvals/steering, and git
//! worktree landing workflows (Diff / Merge / Cherry-pick / Discard) into a
//! single full-screen tabbed overlay.

use std::collections::HashMap;
use std::path::Path;
use std::process::Command;

use octos_core::SessionKey;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};

use crate::model::{AppState, PeerMeta};
use crate::theme::Palette;

const MAX_BOARD_MESSAGES: usize = 200;

/// Active tab inside the Unified Swarm Cockpit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SwarmCockpitTab {
    #[default]
    Workers,
    Board,
    Worktrees,
}

impl SwarmCockpitTab {
    pub fn next(self) -> Self {
        match self {
            Self::Workers => Self::Board,
            Self::Board => Self::Worktrees,
            Self::Worktrees => Self::Workers,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            Self::Workers => Self::Worktrees,
            Self::Board => Self::Workers,
            Self::Worktrees => Self::Board,
        }
    }
}

/// One message recorded on the Swarm Team Board (populated from
/// `PeerTeamMessageReceived`, `PeerUpdated`, and operator broadcasts).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwarmBoardMessage {
    pub sender: String,
    pub recipient: String,
    pub body: String,
    pub kind: String,
}

/// Safe confirmation state before executing a mutating git worktree action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeLandingAction {
    Merge {
        branch: String,
    },
    CherryPick {
        branch: String,
    },
    Discard {
        branch: String,
        path: Option<String>,
    },
}

/// Discovered peer git worktree branch entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeEntry {
    pub branch: String,
    pub path: Option<String>,
    pub peer_slug: Option<String>,
}

/// Flattened live worker row synthesized from `workspace_teams`, `peer_meta`,
/// `sessions`, and `session_usage`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwarmWorkerRow {
    pub label: String,
    pub session_id: SessionKey,
    pub role: String,
    pub status: String,
    pub is_live: bool,
    pub has_pending_decision: bool,
    pub tokens_used: u64,
    pub token_budget: Option<u64>,
    pub worktree_branch: Option<String>,
}

/// Mutable UI state for the Swarm Cockpit overlay stored on [`AppState`].
#[derive(Debug, Clone, Default)]
pub struct SwarmCockpitState {
    pub active: bool,
    pub tab: SwarmCockpitTab,
    pub selected_worker: usize,
    pub selected_worktree: usize,
    pub board_scroll: usize,
    pub steering: bool,
    pub steer_input: String,
    pub board_messages: Vec<SwarmBoardMessage>,
    pub worktrees: Vec<WorktreeEntry>,
    pub worktree_diff_preview: Option<String>,
    pub pending_worktree_action: Option<WorktreeLandingAction>,
}

impl SwarmCockpitState {
    pub fn open(&mut self, worktrees: Vec<WorktreeEntry>) {
        self.active = true;
        self.steering = false;
        self.steer_input.clear();
        self.pending_worktree_action = None;
        self.worktrees = worktrees;
        if self.selected_worktree >= self.worktrees.len() {
            self.selected_worktree = 0;
        }
    }

    pub fn close(&mut self) {
        self.active = false;
        self.steering = false;
        self.steer_input.clear();
        self.pending_worktree_action = None;
    }

    pub fn push_board_message(&mut self, msg: SwarmBoardMessage) {
        self.board_messages.push(msg);
        if self.board_messages.len() > MAX_BOARD_MESSAGES {
            let drop_n = self.board_messages.len() - MAX_BOARD_MESSAGES;
            self.board_messages.drain(0..drop_n);
        }
    }
}

/// Build the unified list of swarm workers & peers for the active workspace.
pub fn collect_swarm_workers(app: &AppState) -> Vec<SwarmWorkerRow> {
    let mut rows: Vec<SwarmWorkerRow> = Vec::new();
    let mut seen: HashMap<SessionKey, usize> = HashMap::new();

    // 1. Workspace team members from active session's workspace team snapshot.
    if let Some(active) = app.active_session()
        && let Some(team) = app.workspace_teams.get(&active.id)
    {
        for member in &team.members {
            let usage = app.session_usage.get(&member.session_id);
            let tokens_used = usage
                .map(|(in_t, out_t, _)| in_t.unwrap_or(0).saturating_add(out_t.unwrap_or(0)))
                .unwrap_or(0);
            let is_live = member.status == "running"
                || app
                    .sessions
                    .iter()
                    .find(|s| s.id == member.session_id)
                    .is_some_and(|s| s.live_reply.is_some());
            let has_pending_decision = app
                .approval
                .as_ref()
                .is_some_and(|a| a.session_id == member.session_id)
                || app
                    .user_question
                    .as_ref()
                    .is_some_and(|q| q.session_id == member.session_id)
                || app
                    .pending_session_approvals
                    .contains_key(&member.session_id)
                || app
                    .pending_session_questions
                    .contains_key(&member.session_id);
            let _meta = app.peer_session_meta.get(&member.session_id);
            seen.insert(member.session_id.clone(), rows.len());
            rows.push(SwarmWorkerRow {
                label: member.agent_id.clone(),
                session_id: member.session_id.clone(),
                role: member.role.clone(),
                status: member.status.clone(),
                is_live,
                has_pending_decision,
                tokens_used,
                token_budget: None,
                worktree_branch: None,
            });
        }
    }

    // 2. Any additional peers recorded in `peer_meta`.
    for (sid, meta) in &app.peer_session_meta {
        if seen.contains_key(sid) {
            continue;
        }
        let usage = app.session_usage.get(sid);
        let tokens_used = usage
            .map(|(in_t, out_t, _)| in_t.unwrap_or(0).saturating_add(out_t.unwrap_or(0)))
            .unwrap_or(0);
        let is_live = app
            .sessions
            .iter()
            .find(|s| &s.id == sid)
            .is_some_and(|s| s.live_reply.is_some());
        let has_pending_decision = app.approval.as_ref().is_some_and(|a| &a.session_id == sid)
            || app
                .user_question
                .as_ref()
                .is_some_and(|q| &q.session_id == sid)
            || app.pending_session_approvals.contains_key(sid)
            || app.pending_session_questions.contains_key(sid);
        let status = if is_live {
            "running"
        } else if meta.finished_at.is_some() {
            "done"
        } else {
            "idle"
        };
        seen.insert(sid.clone(), rows.len());
        rows.push(SwarmWorkerRow {
            label: meta.slug.clone(),
            session_id: sid.clone(),
            role: "peer".into(),
            status: status.into(),
            is_live,
            has_pending_decision,
            tokens_used,
            token_budget: None,
            worktree_branch: None,
        });
    }

    // 3. Fallback: open sessions so the cockpit is always inspectable even solo.
    if rows.is_empty() {
        for session in &app.sessions {
            let usage = app.session_usage.get(&session.id);
            let tokens_used = usage
                .map(|(in_t, out_t, _)| in_t.unwrap_or(0).saturating_add(out_t.unwrap_or(0)))
                .unwrap_or(0);
            let is_live = session.live_reply.is_some();
            let has_pending_decision = app
                .approval
                .as_ref()
                .is_some_and(|a| a.session_id == session.id)
                || app
                    .user_question
                    .as_ref()
                    .is_some_and(|q| q.session_id == session.id)
                || app.pending_session_approvals.contains_key(&session.id)
                || app.pending_session_questions.contains_key(&session.id);
            rows.push(SwarmWorkerRow {
                label: session.title.clone(),
                session_id: session.id.clone(),
                role: "session".into(),
                status: if is_live { "running" } else { "idle" }.into(),
                is_live,
                has_pending_decision,
                tokens_used,
                token_budget: None,
                worktree_branch: None,
            });
        }
    }

    rows
}

/// Format an ASCII budget gauge for a worker row.
pub fn format_budget_bar(used: u64, limit: Option<u64>) -> String {
    let Some(cap) = limit.filter(|c| *c > 0) else {
        if used == 0 {
            return "0 tok".into();
        }
        return format!(
            "{} tok",
            crate::oasp_telemetry::OaspSessionTelemetry::format_tokens(used)
        );
    };
    let ratio = (used as f64 / cap as f64).clamp(0.0, 1.0);
    let filled = (ratio * 8.0).round() as usize;
    let empty = 8usize.saturating_sub(filled);
    let state = if ratio >= 1.0 {
        "capped"
    } else if ratio >= 0.8 {
        "warn"
    } else {
        "healthy"
    };
    format!(
        "[{}{}] {}/{} ({state})",
        "█".repeat(filled),
        "░".repeat(empty),
        crate::oasp_telemetry::OaspSessionTelemetry::format_tokens(used),
        crate::oasp_telemetry::OaspSessionTelemetry::format_tokens(cap),
    )
}

/// Validate a git branch name before passing to a git subprocess (blocks flag injection).
pub fn is_safe_git_branch(branch: &str) -> bool {
    let trimmed = branch.trim();
    !trimmed.is_empty()
        && !trimmed.starts_with('-')
        && !trimmed.contains("..")
        && trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_' | '.'))
}

/// Discover peer git worktrees from both `PeerMeta` and `git worktree list --porcelain`.
pub fn discover_peer_worktrees(
    workspace_root: Option<&Path>,
    peer_meta: &HashMap<SessionKey, PeerMeta>,
) -> Vec<WorktreeEntry> {
    let mut entries: Vec<WorktreeEntry> = Vec::new();
    let mut by_branch: HashMap<String, usize> = HashMap::new();

    let slug_by_branch: HashMap<String, String> = peer_meta
        .values()
        .map(|m| (format!("peer/{}", m.slug), m.slug.clone()))
        .collect();

    if let Some(root) = workspace_root
        && let Ok(out) = Command::new("git")
            .args(["worktree", "list", "--porcelain"])
            .current_dir(root)
            .output()
        && out.status.success()
    {
        let stdout = String::from_utf8_lossy(&out.stdout);
        for entry in parse_git_worktree_porcelain(&stdout) {
            if let Some(&idx) = by_branch.get(&entry.branch) {
                entries[idx].path = entry.path;
            } else if entry.branch.starts_with("peer/") || entry.branch.starts_with("swarm/") {
                let mut entry = entry;
                if let Some(slug) = slug_by_branch.get(&entry.branch) {
                    entry.peer_slug = Some(slug.clone());
                }
                by_branch.insert(entry.branch.clone(), entries.len());
                entries.push(entry);
            }
        }
    }

    entries
}

/// Parse `git worktree list --porcelain` output into [`WorktreeEntry`] records.
pub fn parse_git_worktree_porcelain(output: &str) -> Vec<WorktreeEntry> {
    let mut entries = Vec::new();
    let mut current_path: Option<String> = None;
    let mut current_branch: Option<String> = None;

    for line in output.lines().chain(std::iter::once("")) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if let Some(branch) = current_branch.take() {
                entries.push(WorktreeEntry {
                    branch,
                    path: current_path.take(),
                    peer_slug: None,
                });
            }
            current_path = None;
            continue;
        }
        if let Some(path) = trimmed.strip_prefix("worktree ") {
            current_path = Some(path.trim().to_string());
        } else if let Some(branch_ref) = trimmed.strip_prefix("branch ") {
            let short = branch_ref
                .trim()
                .strip_prefix("refs/heads/")
                .unwrap_or(branch_ref.trim());
            current_branch = Some(short.to_string());
        }
    }
    entries
}

/// Safe read-only `git diff --stat HEAD...<branch>` preview for Worktree Landing.
pub fn inspect_worktree_diff_stat(workspace_root: &Path, branch: &str) -> String {
    if !is_safe_git_branch(branch) {
        return format!("Refused unsafe branch name `{branch}`");
    }
    match Command::new("git")
        .args(["diff", "--stat", &format!("HEAD...{branch}")])
        .current_dir(workspace_root)
        .output()
    {
        Ok(out) if out.status.success() => {
            let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if text.is_empty() {
                format!("No diff between HEAD and `{branch}`.")
            } else {
                text
            }
        }
        Ok(out) => {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            format!("git diff failed for `{branch}`: {err}")
        }
        Err(err) => format!("failed to launch git: {err}"),
    }
}

/// Execute a confirmed worktree landing action (`Merge`, `CherryPick`, or `Discard`).
pub fn execute_worktree_action(
    workspace_root: &Path,
    action: &WorktreeLandingAction,
) -> Result<String, String> {
    match action {
        WorktreeLandingAction::Merge { branch } => {
            if !is_safe_git_branch(branch) {
                return Err(format!("unsafe branch name `{branch}`"));
            }
            let out = Command::new("git")
                .args(["merge", "--no-ff", branch])
                .current_dir(workspace_root)
                .output()
                .map_err(|e| format!("failed to launch git merge: {e}"))?;
            if out.status.success() {
                Ok(format!("Merged branch `{branch}` into current workspace."))
            } else {
                Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
            }
        }
        WorktreeLandingAction::CherryPick { branch } => {
            if !is_safe_git_branch(branch) {
                return Err(format!("unsafe branch name `{branch}`"));
            }
            let out = Command::new("git")
                .args(["cherry-pick", branch])
                .current_dir(workspace_root)
                .output()
                .map_err(|e| format!("failed to launch git cherry-pick: {e}"))?;
            if out.status.success() {
                Ok(format!("Cherry-picked `{branch}` into current workspace."))
            } else {
                Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
            }
        }
        WorktreeLandingAction::Discard { branch, path } => {
            if !is_safe_git_branch(branch) {
                return Err(format!("unsafe branch name `{branch}`"));
            }
            if let Some(wt_path) = path {
                let _ = Command::new("git")
                    .args(["worktree", "remove", "--force", wt_path])
                    .current_dir(workspace_root)
                    .output();
            }
            let out = Command::new("git")
                .args(["branch", "-D", branch])
                .current_dir(workspace_root)
                .output()
                .map_err(|e| format!("failed to delete branch: {e}"))?;
            if out.status.success() {
                Ok(format!("Discarded peer worktree branch `{branch}`."))
            } else {
                Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
            }
        }
    }
}

/// Render the full-screen Unified Swarm Cockpit overlay.
pub fn render_swarm_cockpit_overlay<F: crate::tui_terminal::FrameLike>(
    frame: &mut F,
    app: &AppState,
    palette: Palette,
) {
    let area = frame.area();
    frame.render_widget(Clear, area);

    let workers = collect_swarm_workers(app);
    let cockpit = &app.swarm_cockpit;

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(5),
            Constraint::Length(3),
        ])
        .split(area);

    // Tab bar header
    let tab_span = |label: String, active: bool| -> Span<'static> {
        if active {
            Span::styled(
                format!(" [{label}] "),
                palette.selected().add_modifier(Modifier::BOLD),
            )
        } else {
            Span::styled(format!("  {label}  "), palette.muted())
        }
    };
    let header_line = Line::from(vec![
        Span::styled(
            " SWARM COCKPIT ",
            palette.title().add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        tab_span(
            format!("1 Workers ({})", workers.len()),
            cockpit.tab == SwarmCockpitTab::Workers,
        ),
        tab_span(
            format!("2 Board ({})", cockpit.board_messages.len()),
            cockpit.tab == SwarmCockpitTab::Board,
        ),
        tab_span(
            format!("3 Worktrees ({})", cockpit.worktrees.len()),
            cockpit.tab == SwarmCockpitTab::Worktrees,
        ),
    ]);
    let header = Paragraph::new(header_line).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(palette.border())
            .style(Style::default().bg(palette.surface)),
    );
    frame.render_widget(header, chunks[0]);

    // Body per active tab
    match cockpit.tab {
        SwarmCockpitTab::Workers => {
            render_workers_tab(frame, &workers, cockpit, palette, chunks[1])
        }
        SwarmCockpitTab::Board => render_board_tab(frame, cockpit, palette, chunks[1]),
        SwarmCockpitTab::Worktrees => render_worktrees_tab(frame, cockpit, palette, chunks[1]),
    }

    // Footer bar (steer input / pending confirm / macOS-safe shortcut hints)
    let footer_text = if cockpit.steering {
        format!("Steer> {}▏  (Enter send · Esc cancel)", cockpit.steer_input)
    } else if let Some(ref pending) = cockpit.pending_worktree_action {
        let desc = match pending {
            WorktreeLandingAction::Merge { branch } => format!("Merge `{branch}` into HEAD?"),
            WorktreeLandingAction::CherryPick { branch } => {
                format!("Cherry-pick `{branch}` onto HEAD?")
            }
            WorktreeLandingAction::Discard { branch, .. } => {
                format!("Permanently discard worktree branch `{branch}`?")
            }
        };
        format!("CONFIRM: {desc}  [y] Yes · [n/Esc] Cancel")
    } else {
        match cockpit.tab {
            SwarmCockpitTab::Workers => {
                "↑/↓ select · Enter focus · s steer · y approve · n deny · Tab switch tab · Esc close"
                    .into()
            }
            SwarmCockpitTab::Board => {
                "↑/↓ scroll · s broadcast/steer · 1/2/3 or Tab switch tab · Esc close".into()
            }
            SwarmCockpitTab::Worktrees => {
                "↑/↓ select · d diff stat · m merge · c cherry-pick · x discard · Tab switch · Esc close"
                    .into()
            }
        }
    };
    let footer = Paragraph::new(Line::from(Span::styled(footer_text, palette.muted()))).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(palette.border())
            .style(Style::default().bg(palette.surface_alt)),
    );
    frame.render_widget(footer, chunks[2]);
}

fn render_workers_tab<F: crate::tui_terminal::FrameLike>(
    frame: &mut F,
    workers: &[SwarmWorkerRow],
    cockpit: &SwarmCockpitState,
    palette: Palette,
    area: Rect,
) {
    let mut lines = Vec::new();
    if workers.is_empty() {
        lines.push(Line::from(Span::styled(
            "  No peers or sessions active yet. Use `/peer` or `/swarm <task1> | <task2>`.",
            palette.muted(),
        )));
    } else {
        for (idx, w) in workers.iter().enumerate() {
            let selected = idx == cockpit.selected_worker.min(workers.len().saturating_sub(1));
            let glyph = if w.is_live {
                "✻"
            } else if w.status == "done" {
                "✓"
            } else {
                "●"
            };
            let decision_tag = if w.has_pending_decision {
                " [APPROVAL]"
            } else {
                ""
            };
            let wt_tag = w
                .worktree_branch
                .as_deref()
                .map(|b| format!("  wt:{b}"))
                .unwrap_or_default();
            let budget = format_budget_bar(w.tokens_used, w.token_budget);
            let row_text = format!(
                "{} {glyph} {:<18} {:<11} {:<8} {}{wt_tag}{decision_tag}",
                if selected { "▸" } else { " " },
                w.label,
                w.role,
                w.status,
                budget,
            );
            let style = if selected {
                palette.selected().add_modifier(Modifier::BOLD)
            } else {
                palette.text()
            };
            lines.push(Line::from(Span::styled(row_text, style)));
        }
    }
    let body = Paragraph::new(Text::from(lines))
        .block(
            Block::default()
                .title(" Workers & Peer Budget ")
                .borders(Borders::ALL)
                .border_style(palette.border())
                .style(Style::default().bg(palette.surface)),
        )
        .wrap(Wrap { trim: false });
    frame.render_widget(body, area);
}

fn render_board_tab<F: crate::tui_terminal::FrameLike>(
    frame: &mut F,
    cockpit: &SwarmCockpitState,
    palette: Palette,
    area: Rect,
) {
    let mut lines = Vec::new();
    if cockpit.board_messages.is_empty() {
        lines.push(Line::from(Span::styled(
            "  Team board is quiet. Press `s` to post a message to workspace peers.",
            palette.muted(),
        )));
    } else {
        for msg in cockpit.board_messages.iter().skip(cockpit.board_scroll) {
            lines.push(Line::from(vec![
                Span::styled(format!("  [{}] ", msg.kind), palette.muted()),
                Span::styled(
                    format!("{} → {}: ", msg.sender, msg.recipient),
                    palette.title().add_modifier(Modifier::BOLD),
                ),
                Span::styled(msg.body.clone(), palette.text()),
            ]));
        }
    }
    let body = Paragraph::new(Text::from(lines))
        .block(
            Block::default()
                .title(" Shared Team Message Board ")
                .borders(Borders::ALL)
                .border_style(palette.border())
                .style(Style::default().bg(palette.surface)),
        )
        .wrap(Wrap { trim: false });
    frame.render_widget(body, area);
}

fn render_worktrees_tab<F: crate::tui_terminal::FrameLike>(
    frame: &mut F,
    cockpit: &SwarmCockpitState,
    palette: Palette,
    area: Rect,
) {
    let split = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(45), Constraint::Percentage(55)])
        .split(area);

    let mut list_lines = Vec::new();
    if cockpit.worktrees.is_empty() {
        list_lines.push(Line::from(Span::styled(
            "  No peer git worktrees detected (`--worktree`).",
            palette.muted(),
        )));
    } else {
        for (idx, wt) in cockpit.worktrees.iter().enumerate() {
            let selected = idx
                == cockpit
                    .selected_worktree
                    .min(cockpit.worktrees.len().saturating_sub(1));
            let label = format!(
                "{} {}{}",
                if selected { "▸" } else { " " },
                wt.branch,
                wt.peer_slug
                    .as_deref()
                    .map(|s| format!(" ({s})"))
                    .unwrap_or_default()
            );
            list_lines.push(Line::from(Span::styled(
                label,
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
            .title(" Peer Worktrees ")
            .borders(Borders::ALL)
            .border_style(palette.border())
            .style(Style::default().bg(palette.surface)),
    );
    frame.render_widget(left, split[0]);

    let preview_text = cockpit
        .worktree_diff_preview
        .as_deref()
        .unwrap_or("Press `d` to inspect git diff --stat against HEAD.");
    let right = Paragraph::new(preview_text.to_string())
        .block(
            Block::default()
                .title(" Diff Stat Preview ")
                .borders(Borders::ALL)
                .border_style(palette.border())
                .style(Style::default().bg(palette.surface)),
        )
        .wrap(Wrap { trim: false });
    frame.render_widget(right, split[1]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_bar_and_branch_safety_and_porcelain_parser() {
        assert!(format_budget_bar(40_000, Some(100_000)).contains("healthy"));
        assert!(format_budget_bar(85_000, Some(100_000)).contains("warn"));
        assert!(format_budget_bar(120_000, Some(100_000)).contains("capped"));

        assert!(is_safe_git_branch("peer/refactor-m5"));
        assert!(!is_safe_git_branch("--exec=bad"));
        assert!(!is_safe_git_branch("a..b"));

        let porcelain = "\
worktree /repo\n\
HEAD abcdef\n\
branch refs/heads/main\n\
\n\
worktree /repo/.worktrees/peer-1\n\
HEAD 123456\n\
branch refs/heads/peer/auth-fix\n\
";
        let entries = parse_git_worktree_porcelain(porcelain);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].branch, "peer/auth-fix");
        assert_eq!(entries[1].path.as_deref(), Some("/repo/.worktrees/peer-1"));
    }

    #[test]
    fn board_ring_buffer_caps_at_max_messages() {
        let mut st = SwarmCockpitState::default();
        for i in 0..(MAX_BOARD_MESSAGES + 25) {
            st.push_board_message(SwarmBoardMessage {
                sender: "worker-1".into(),
                recipient: "all".into(),
                body: format!("msg {i}"),
                kind: "team".into(),
            });
        }
        assert_eq!(st.board_messages.len(), MAX_BOARD_MESSAGES);
        assert_eq!(st.board_messages.first().unwrap().body, "msg 25");
    }
}

# Task Spec: M5 — Unified Swarm Cockpit, Interactive Artifacts, Workflows, Schedules & OASP Telemetry

## Requirements
1. **Unified Swarm Cockpit (`src/swarm_cockpit.rs`):**
   - Full-screen tabbed overlay (`/swarm`, `Ctrl+X a`) consolidating workers/peers, per-peer token/budget bars, shared message board (`peer/updated`, `peer/team/message_received`), macOS-safe inline `y`/`n` approval and direct human steering, and safe git worktree landing (`Diff`, `Merge`, `Cherry-pick`, `Discard` with explicit `y`/`n` confirmation).
2. **Interactive `/artifact` Picker Overlay & Collapsible Checklist HUD (`src/artifacts_view.rs`):**
   - Lists session deliverables and workspace `.octos/artifacts/*.md` files with `[NEW]` / `[REVIEWED]` badges, renders rich GFM markdown plus ASCII/Unicode Mermaid diagrams, supports `$EDITOR` handoff (`e`), and renders a collapsible `plan/updated` checklist HUD (`/plan hud`, `Ctrl+X c`).
3. **Antigravity-Grade Workflows, Goal Operator Transitions & Zero-Token Automation (`src/workflows.rs`):**
   - Built-in `/plan`, `/grill-me`, `/boost`, `/goal operator <action> [reason]` (`session/goal/operator_transition`), and `/schedule` wiring upstream OUP `cron/*` (5-field validation) and `monitor/*` zero-token watchers plus `MonitorUpdated`/`MonitorFired`/`MonitorExpired` live notifications.
4. **First-Class OASP Local-Cluster Observability (`src/oasp_telemetry.rs`, `src/local_probe.rs`):**
   - Tracks `cache_read_tokens`, `cache_write_tokens`, `reasoning_tokens`, live KV Cache Hit Rate %, authoritative server/OASP context window (1M+), `ctx_id` continuations, `ToolWait -> L1` residency, and `-32010` eviction alerts across status bar, `/cost`, and `/context`, plus WS/HTTP/UDS OASP endpoint discovery.

## Verification Tests
- `oasp_telemetry::tests::kv_hit_rate_l1_residency_and_eviction_telemetry`
- `workflows::tests::cron_expression_validation_and_schedule_parser`
- `workflows::tests::workflow_templates_and_swarm_shard_parsing`
- `swarm_cockpit::tests::budget_bar_and_branch_safety_and_porcelain_parser`
- `swarm_cockpit::tests::board_ring_buffer_caps_at_max_messages`
- `artifacts_view::tests::mermaid_ascii_expands_flowchart_and_sequence_diagrams`
- `artifacts_view::tests::artifact_picker_tracks_reviewed_status_and_discovers_workspace_files`
- `local_probe::tests::discover_oasp_presets_includes_ws_and_http_candidates`
- `event_loop::tests::m5_swarm_cockpit_artifacts_workflows_schedule_and_oasp_telemetry_end_to_end`
- `event_loop::tests::m5_codex_remediation_swarm_prepare_steer_bg_approval_precedence_schedule_and_reload`

# Contract: `octoscode olp dashboard` (Read-Only Panoramic HTTP/1.1 + SSE Server)

## Scope

`octoscode olp dashboard --log <dir>` serves a strictly read-only operational
panorama over an OctoLoop event log and unit registry, using pure `tokio`
HTTP/1.1 + Server-Sent Events with zero additional crate dependencies.

## Invariants

1. **Strictly read-only**:
   - Never writes to `--log`, `--units-dir`, locks (`events.lock`, `registry.tsv.lock`), or invokes `herdr`.
   - Reads the event log via lockless `Log::history_readonly` and unit status via `unit::report_at`.
2. **Routes & Methods**:
   - `GET /` -> `200 OK`, `Content-Type: text/html; charset=utf-8`, `Cache-Control: no-store`.
   - `GET /api/snapshot` -> `200 OK`, `Content-Type: application/json; charset=utf-8`, `Cache-Control: no-store`.
   - `GET /api/stream` -> `200 OK`, `Content-Type: text/event-stream; charset=utf-8`, `Cache-Control: no-cache`, immediately sends `event: snapshot\ndata: <json>\n\n`, then streams updates on snapshot fingerprint change and `: ping\n\n` every 15s.
   - Unknown paths -> `404 Not Found`; non-`GET` methods -> `405 Method Not Allowed`.
3. **HTTP Basic Auth**:
   - Enabled via `--auth <user:pass>` or fallback `OLP_DASHBOARD_AUTH`.
   - Applies to every route (`/`, `/api/snapshot`, `/api/stream`) with pure-Rust RFC 4648 Base64 decode and constant-time credential digest comparison.
   - Missing or invalid credentials -> `401 Unauthorized` with `WWW-Authenticate: Basic realm="OctoLoop"` and `Cache-Control: no-store`.
   - Invalid `--auth` format (missing `:`, empty user or pass, or CR/LF) exits `2`.
4. **Snapshot JSON contract**:
   - Root: `generated_at`, `log_dir`, `head_seq`, `duty` (`project`, `state`, `holder`, `pid`), `outer` (`agent`, `source`: `"duty"|"configured"|"log"|"unknown"`, `pid`), `counts`, `units`, `cards`, `events`, `metrics`.
   - Outer controller resolution priority: HELD `duty.holder` (`"duty"`) -> `--outer-agent` / `OLP_OUTER_AGENT` (`"configured"`) -> latest outer event `actor` (`"log"`) -> `"未识别"` (`"unknown"`).
   - `counts`: `total_cards`, `inbox`, `working`, `snoozed`, `settled`, `blocked`, `units_total`, `units_healthy`, `units_degraded`, `units_stale`.
   - `units`: enriched with `open_cards` and `open_card_numbers`.
   - `cards`: all open cards plus latest 50 settled cards, each with `number`, `title`, `unit`, `impl_by`, `review`, `parent`, `partition`, `reason`, `claimed`, `blocked`, `returns`, `review_rounds`, `pushed`, `last_seq`, `last_ts`, `last_kind`, `metrics`, `timeline`.
   - `events`: latest 100 events newest-first.
   - `metrics`: `summary`, `by_unit`, `by_cluster`.
5. **Startup & Operational Limits**:
   - Supports `:0` / `127.0.0.1:0` ephemeral ports and prints the actual `http://<addr>/` URL to stdout immediately on bind.
   - Bounded header read (16 KiB, 5s timeout), bounded concurrent connections (64), graceful Ctrl+C / SIGTERM shutdown.

## Scenarios & Bound Tests

| Scenario | Test |
|---|---|
| `GET /` HTML and `GET /api/snapshot` JSON contract (units, cards, timeline, metrics, counts) with strictly read-only invariant | `tests/olp_dashboard.rs::serves_html_and_snapshot_read_only` |
| `GET /api/stream` emits initial snapshot and pushes live update when a new event is appended | `tests/olp_dashboard.rs::sse_stream_pushes_initial_and_live_updates` |
| HTTP Basic Auth via `--auth` enforces `401` + `WWW-Authenticate: Basic` across all routes and allows valid credentials | `tests/olp_dashboard.rs::basic_auth_flag_protects_all_routes` |
| HTTP Basic Auth via `OLP_DASHBOARD_AUTH` env fallback protects all routes | `tests/olp_dashboard.rs::basic_auth_env_fallback_protects_routes` |
| Unknown path returns `404` and non-`GET` returns `405` | `tests/olp_dashboard.rs::unknown_path_404_and_non_get_405` |
| Invalid `--auth`, invalid `--interval`, and missing `--log` exit `2`; `--help` exits `0` | `tests/olp_dashboard.rs::cli_validation_and_help_exit_codes` |
| Base64 RFC 4648 roundtrip, strict rejection, and constant-time equality | `src/olp/dashboard.rs::tests::base64_roundtrip_and_strict_rejection` |
| Outer controller resolution priority (`duty` -> `--outer-agent`/`OLP_OUTER_AGENT` -> log -> `unknown`) | `src/olp/dashboard.rs::tests::parse_duty_diagnostics_and_outer_resolution_priority`, `tests/olp_dashboard.rs::outer_agent_cli_flag_and_env_override_log_inference` |

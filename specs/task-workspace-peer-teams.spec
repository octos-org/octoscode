spec: task
name: "Automatic shared workspace peer teams"
inherits: project
tags: [tui, oup, peers, workspace]
---

## Intent

A local Octos 3 launch uses private stdio. Clients can connect to a common
WebSocket endpoint for separate conversations. When the server advertises
workspace peers, `/agents` discovers members, changes coordinator and sends
messages using server-owned peer state.

## Acceptance Criteria

Scenario: transport selection preserves explicit choices
  Test: workspace_default_launch_is_stdio_and_explicit_transports_are_preserved
  When a client selects a local command or a WebSocket endpoint
  Then it uses the selected transport
  And a bare launch uses private stdio

Scenario: fresh launch versus reconnect identity
  Test: workspace_launches_are_distinct_but_bootstrap_retry_keeps_identity
  When new clients connect to a server with workspace peers
  Then their session IDs are distinct
  And a bootstrap retry reuses its ID

Scenario: coordinator and messages are capability gated
  Test: workspace_agent_controls_require_capability_revision_and_mutable_client
  When a client has no workspace snapshot
  Then it cannot elect a coordinator
  And a read-only client can list peers but cannot elect or broadcast

Scenario: picker uses authoritative state
  Test: workspace_picker_leader_action_uses_displayed_revision_and_readonly_has_no_mutations
  When a user selects a workspace leader
  Then the client sends the displayed revision
  And a read-only picker offers no mutations

Scenario: slash command parsing
  Test: workspace_agents_parse_leader_message_broadcast_and_reject_empty
  When the user requests a leader, direct message or broadcast
  Then the client parses the request
  And it rejects an empty message locally

Scenario: discovery refuses mismatched endpoints before authentication
  Test: discovery_rejects_remote_or_wrong_runtime_before_sending_credentials
  When discovery returns an invalid endpoint or a different runtime
  Then the client rejects the connection before sending its local credential

Scenario: concurrent attachment verifies process identity
  Test: shared_discovery_checks_server_identity_and_concurrent_clients_reuse_owner
  When two clients attach to a locked shared runtime
  Then they reuse the owner and reject a mismatched server identity

Scenario: simultaneous cold starts share a real backend
  Test: shared_discovery_two_cold_launches_start_one_real_server
  When two shared launches start concurrently with OCTOS_WORKSPACE_TEST_BINARY
  Then they use one authenticated server and one database owner

Scenario: simultaneous first-use activation stays in separate conversations
  Test: workspace_activation_menus_and_profile_switch_keep_clients_distinct
  When two clients activate profiles or switch profiles
  Then each keeps its own launch identity across menus and conversations

Scenario: bare launch uses the Octos 3 command directly
  Test: should_default_bare_launch_to_octos_3_stdio
  When a client starts without an endpoint or command
  Then it uses `octos serve --stdio --solo`

Scenario: configuration and explicit commands control local transport
  Test: configured_transport_takes_precedence_over_the_octos_3_default
  When configuration specifies a local command
  Then it overrides the default
  And an explicit CLI command takes precedence over both

Scenario: inherited data root selects the server's profile registry
  Test: inherited_octos_home_matches_server_profile_and_runtime_roots
  When an explicit shared launch inherits OCTOS_HOME
  Then that root selects its profile registry and runtime directory
  And an explicit data directory wins and remote launches skip local profiles

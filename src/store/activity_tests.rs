use super::*;

/// `session_activity_line` capped at 60 CHARS. The peer dock row
/// (`app::peer_activity_line`) and the Alt+S switcher rows both budget in
/// COLUMNS, so a CJK summary was twice its allowance and overflowed.
#[test]
fn session_activity_line_caps_columns_not_chars() {
    use unicode_width::UnicodeWidthStr;
    let session_id = SessionKey("local:b".into());
    let long = "正在重构速率限制器并为并发请求增加背压控制以避免上游服务被打满".repeat(3);
    let session = SessionView {
        id: session_id.clone(),
        title: "b".into(),
        profile_id: Some("coding".into()),
        messages: vec![Message::assistant(long)],
        tasks: vec![],
        live_reply: None,
    };
    let state = AppState::new(vec![session], 0, "ready".into(), None, false);

    let line = state
        .session_activity_line(&session_id)
        .expect("activity line present");
    assert!(
        line.width() <= 60,
        "the activity line budget is 60 columns, got {} columns: {line:?}",
        line.width()
    );
}

/// #489: a column-only cap does not bound BYTES. `x` plus a million
/// combining marks is ONE grapheme of display width 1, so it sailed
/// through `line.width() <= cap` and was returned whole — ~2 MB cloned on
/// every view build. A single oversized grapheme is replaced by the
/// ellipsis.
#[test]
fn session_activity_line_replaces_oversized_grapheme() {
    let session_id = SessionKey("local:b".into());
    let paste = format!("x{}", "\u{0301}".repeat(1_000_000));
    let session = SessionView {
        id: session_id.clone(),
        title: "b".into(),
        profile_id: Some("coding".into()),
        messages: vec![Message::assistant(paste)],
        tasks: vec![],
        live_reply: None,
    };
    let state = AppState::new(vec![session], 0, "ready".into(), None, false);

    let line = state
        .session_activity_line(&session_id)
        .expect("activity line present");
    assert_eq!(line, "\u{2026}");
}

/// #489: a line of many small-but-combining graphemes fits the COLUMN
/// budget (width 60) yet exceeds the byte ceiling; the tail walk must
/// cut it at a grapheme boundary inside the byte budget.
#[test]
fn session_activity_line_byte_cap_cuts_at_grapheme_boundary() {
    use unicode_width::UnicodeWidthStr;
    let session_id = SessionKey("local:b".into());
    // One grapheme: 'e' + 20 combining marks = 1 column, 41 bytes. Sixty
    // of them: 60 columns (fits the column budget), 2460 bytes.
    let heavy = "e\u{0301}\u{0301}\u{0301}\u{0301}\u{0301}\u{0301}\u{0301}\u{0301}\u{0301}\u{0301}\u{0301}\u{0301}\u{0301}\u{0301}\u{0301}\u{0301}\u{0301}\u{0301}\u{0301}\u{0301}".repeat(60);
    let session = SessionView {
        id: session_id.clone(),
        title: "b".into(),
        profile_id: Some("coding".into()),
        messages: vec![Message::assistant(heavy)],
        tasks: vec![],
        live_reply: None,
    };
    let state = AppState::new(vec![session], 0, "ready".into(), None, false);

    let line = state
        .session_activity_line(&session_id)
        .expect("activity line present");
    assert!(
        line.starts_with('\u{2026}'),
        "cut line keeps the ellipsis: {line:?}"
    );
    assert!(
        line.len() <= 2048,
        "the byte ceiling bounds the returned line, got {} bytes",
        line.len()
    );
    assert!(
        line.len() > 41,
        "whole graphemes still fit under the ceiling: {line:?}"
    );
    assert!(line.width() <= 60);
}

/// #489: a tail window sliced mid-cluster must not leak a grapheme
/// fragment after the ellipsis — a fragment can measure NARROWER than the
/// terminal renders it. Sixty 41-byte skin-tone family emoji: 2460 bytes
/// AND 120 columns, so the window starts inside a cluster.
#[test]
fn session_activity_line_window_never_emits_partial_grapheme() {
    use unicode_segmentation::UnicodeSegmentation;
    let session_id = SessionKey("local:b".into());
    let cluster = "\u{1F468}\u{1F3FF}\u{200D}\u{1F469}\u{1F3FB}\u{200D}\u{1F467}\u{1F3FD}\u{200D}\u{1F466}\u{1F3FF}";
    let session = SessionView {
        id: session_id.clone(),
        title: "b".into(),
        profile_id: Some("coding".into()),
        messages: vec![Message::assistant(cluster.repeat(60))],
        tasks: vec![],
        live_reply: None,
    };
    let state = AppState::new(vec![session], 0, "ready".into(), None, false);

    let line = state
        .session_activity_line(&session_id)
        .expect("activity line present");
    let tail = line.strip_prefix('\u{2026}').expect("ellipsis prefix");
    assert!(
        !tail.is_empty(),
        "whole clusters fit under the ceilings: {line:?}"
    );
    for grapheme in tail.graphemes(true) {
        assert_eq!(
            grapheme, cluster,
            "every kept grapheme is a complete cluster, got {grapheme:?}"
        );
    }
}

/// #489: a plain over-cap line truncates to the same tail the column-only
/// walk produced before the byte ceiling existed.
#[test]
fn session_activity_line_long_ascii_tail_unchanged() {
    let session_id = SessionKey("local:b".into());
    let text: String = ('a'..='z').collect::<String>().repeat(4);
    let session = SessionView {
        id: session_id.clone(),
        title: "b".into(),
        profile_id: Some("coding".into()),
        messages: vec![Message::assistant(text.clone())],
        tasks: vec![],
        live_reply: None,
    };
    let state = AppState::new(vec![session], 0, "ready".into(), None, false);

    let expected = format!("\u{2026}{}", &text[text.len() - 59..]);
    assert_eq!(
        state.session_activity_line(&session_id).as_deref(),
        Some(expected.as_str())
    );
}

/// #489: ordinary combining sequences (an accented word) stay under the
/// byte ceiling and pass through untouched.
#[test]
fn session_activity_line_keeps_modest_combining_text() {
    let session_id = SessionKey("local:b".into());
    let text = "cafe\u{0301} au lait";
    let session = SessionView {
        id: session_id.clone(),
        title: "b".into(),
        profile_id: Some("coding".into()),
        messages: vec![Message::assistant(text.to_owned())],
        tasks: vec![],
        live_reply: None,
    };
    let state = AppState::new(vec![session], 0, "ready".into(), None, false);

    assert_eq!(
        state.session_activity_line(&session_id).as_deref(),
        Some(text)
    );
}
#[test]
fn replay_lossy_auto_rehydrates_and_clears_stale_live_reply() {
    let session_id = SessionKey("local:lossy".into());
    let mut store = Store::from_snapshot(AppUiSnapshot {
        sessions: vec![SessionView {
            id: session_id.clone(),
            title: "lossy".into(),
            profile_id: Some("coding".into()),
            messages: Vec::new(),
            tasks: Vec::new(),
            live_reply: Some(LiveReply {
                turn_id: TurnId::new(),
                text: "partial pre-gap text".into(),
            }),
        }],
        selected_session: 0,
        target: Some("local".into()),
        readonly: false,
        status: String::new(),
    });
    store.state.capabilities = Some(crate::menu::CapabilitySet::from_methods_and_features(
        [crate::model::APPUI_METHOD_SESSION_HYDRATE],
        [crate::model::APPUI_FEATURE_SESSION_HYDRATE_V1],
    ));
    let event = ReplayLossyEvent {
        session_id: session_id.clone(),
        dropped_count: 7,
        last_durable_cursor: Some(octos_ui_protocol::ui_protocol::UiCursor {
            stream: session_id.0.clone(),
            seq: 42,
        }),
    };
    let cmd = store.apply_notification(UiNotification::ReplayLossy(event.clone()));
    assert!(
        matches!(
            cmd,
            Some(AppUiCommand::HydrateSession(ref params)) if params.session_id == session_id
        ),
        "replay_lossy must emit HydrateSession automatically"
    );
    assert!(
        store.state.sessions[0].live_reply.is_none(),
        "stale pre-gap live_reply must be cleared before rehydrate"
    );
    assert!(store.state.hydrate_in_flight.contains(&session_id));

    // Second replay_lossy while hydrate is already in flight must be deduped.
    assert!(
        store
            .apply_notification(UiNotification::ReplayLossy(event))
            .is_none()
    );
}

#[test]
fn replay_lossy_atomically_clears_v2_live_segments_and_boundaries() {
    let session_id = SessionKey("local:lossy-v2".into());
    let turn_id = TurnId::new();
    let mut store = Store::from_snapshot(AppUiSnapshot {
        sessions: vec![SessionView {
            id: session_id.clone(),
            title: "lossy-v2".into(),
            profile_id: Some("coding".into()),
            messages: Vec::new(),
            tasks: Vec::new(),
            live_reply: Some(LiveReply {
                turn_id: turn_id.clone(),
                text: "segment one
segment two"
                    .into(),
            }),
        }],
        selected_session: 0,
        target: Some("local".into()),
        readonly: false,
        status: String::new(),
    });
    store.state.capabilities = Some(crate::menu::CapabilitySet::from_methods_and_features(
        [crate::model::APPUI_METHOD_SESSION_HYDRATE],
        [crate::model::APPUI_FEATURE_SESSION_HYDRATE_V1],
    ));
    store
        .state
        .live_reply_epochs
        .insert(session_id.clone(), store.state.connection_epoch);
    store
        .state
        .live_reply_segment_boundaries
        .insert((session_id.clone(), turn_id.clone()), vec![12]);
    store.state.v2_live_assistant_segments.insert(
        (session_id.clone(), turn_id.clone()),
        vec![crate::model::V2AssistantSegment {
            id: "item-1".into(),
            start_offset: 12,
            finalized: false,
        }],
    );
    store
        .state
        .live_reasoning
        .insert((session_id.clone(), turn_id.clone()), "thinking".into());

    let event = ReplayLossyEvent {
        session_id: session_id.clone(),
        dropped_count: 3,
        last_durable_cursor: None,
    };
    let cmd = store.apply_notification(UiNotification::ReplayLossy(event));
    assert!(matches!(cmd, Some(AppUiCommand::HydrateSession(_))));
    assert!(store.state.sessions[0].live_reply.is_none());
    assert!(!store.state.live_reply_epochs.contains_key(&session_id));
    assert!(
        !store
            .state
            .live_reply_segment_boundaries
            .contains_key(&(session_id.clone(), turn_id.clone()))
    );
    assert!(
        !store
            .state
            .v2_live_assistant_segments
            .contains_key(&(session_id.clone(), turn_id.clone()))
    );
    assert!(
        !store
            .state
            .live_reasoning
            .contains_key(&(session_id, turn_id))
    );
}

#[test]
fn typed_rpc_error_routes_workspace_diff_without_message_substring() {
    let session_id = SessionKey("local:typed-err".into());
    let mut store = Store::from_snapshot(AppUiSnapshot {
        sessions: vec![SessionView {
            id: session_id.clone(),
            title: "typed".into(),
            profile_id: Some("coding".into()),
            messages: Vec::new(),
            tasks: Vec::new(),
            live_reply: None,
        }],
        selected_session: 0,
        target: Some("local".into()),
        readonly: false,
        status: String::new(),
    });
    store.state.diff_preview.workspace = true;
    store.state.diff_preview.loading = true;
    store.state.diff_preview.workspace_request_id = Some("req-99".into());

    // Mismatched request id must NOT clear current loading diff.
    store.apply_client_event(ClientEvent::RpcError(
        crate::client_event::RpcErrorClientEvent {
            code: "internal".into(),
            message: "opaque failure with no method name".into(),
            method: "diff/workspace/get".into(),
            request_id: Some("req-old".into()),
            session_id: Some(session_id.clone()),
        },
    ));
    assert!(store.state.diff_preview.loading);

    // Matching request id clears loading and sets error without substring matching.
    store.apply_client_event(ClientEvent::RpcError(
        crate::client_event::RpcErrorClientEvent {
            code: "internal".into(),
            message: "opaque failure with no method name".into(),
            method: "diff/workspace/get".into(),
            request_id: Some("req-99".into()),
            session_id: Some(session_id),
        },
    ));
    assert!(!store.state.diff_preview.loading);
    assert_eq!(
        store.state.diff_preview.error.as_deref(),
        Some("opaque failure with no method name")
    );
}

#[test]
fn oup_profile_list_set_default_and_delete_dispatch_and_apply() {
    let session_id = SessionKey("local:prof".into());
    let mut store = Store::from_snapshot(AppUiSnapshot {
        sessions: vec![SessionView {
            id: session_id,
            title: "prof".into(),
            profile_id: Some("coding".into()),
            messages: Vec::new(),
            tasks: Vec::new(),
            live_reply: None,
        }],
        selected_session: 0,
        target: Some("local".into()),
        readonly: false,
        status: String::new(),
    });
    store.state.capabilities = Some(crate::menu::CapabilitySet::from_methods([
        octos_ui_protocol::ui_protocol::methods::PROFILE_LIST,
        octos_ui_protocol::ui_protocol::methods::PROFILE_SET_DEFAULT,
        octos_ui_protocol::ui_protocol::methods::PROFILE_DELETE,
    ]));

    let list_cmd = store.refresh_profiles();
    assert!(matches!(list_cmd, Some(AppUiCommand::ProfileList(_))));

    store.apply_client_event(ClientEvent::ProfileList(
        octos_ui_protocol::ui_protocol::ProfileListResult {
            profiles: vec![
                octos_ui_protocol::ui_protocol::ProfileListEntry {
                    profile_id: "coding".into(),
                    name: "Coding".into(),
                    enabled: true,
                    is_default: true,
                    has_llm: true,
                    provider: None,
                    model: None,
                    parent_id: None,
                },
                octos_ui_protocol::ui_protocol::ProfileListEntry {
                    profile_id: "research".into(),
                    name: "Research".into(),
                    enabled: true,
                    is_default: false,
                    has_llm: true,
                    provider: None,
                    model: None,
                    parent_id: None,
                },
            ],
            default_profile_id: Some("coding".into()),
        },
    ));
    assert_eq!(
        store.state.onboarding.available_profiles,
        vec!["coding".to_string(), "research".to_string()]
    );
    assert_eq!(
        store.state.onboarding.default_profile.as_deref(),
        Some("coding")
    );

    let set_cmd = store.dispatch_set_profile_default("research");
    assert!(matches!(
        set_cmd,
        Some(AppUiCommand::ProfileSetDefault(ref p)) if p.profile_id == "research"
    ));
    let follow_up = store.apply_client_event(ClientEvent::ProfileSetDefault(
        octos_ui_protocol::ui_protocol::ProfileSetDefaultResult {
            profile_id: "research".into(),
            default_profile_id: "research".into(),
        },
    ));
    assert!(matches!(follow_up, Some(AppUiCommand::ProfileList(_))));
    assert_eq!(
        store.state.onboarding.default_profile.as_deref(),
        Some("research")
    );

    let del_cmd = store.dispatch_delete_profile("research");
    assert!(matches!(
        del_cmd,
        Some(AppUiCommand::ProfileDelete(ref p)) if p.profile_id == "research"
    ));
    store.apply_client_event(ClientEvent::ProfileDelete(
        octos_ui_protocol::ui_protocol::ProfileDeleteResult {
            profile_id: "research".into(),
            deleted: true,
            default_profile_id: Some("coding".into()),
        },
    ));
    assert_eq!(
        store.state.onboarding.available_profiles,
        vec!["coding".to_string()]
    );
    assert_eq!(
        store.state.onboarding.default_profile.as_deref(),
        Some("coding")
    );
}
#[test]
fn snapshot_in_place_preserves_local_state_and_snapshots_state() {
    let session_id = SessionKey("local:snap-preserve".into());
    let mut store = Store::from_snapshot(AppUiSnapshot {
        sessions: vec![SessionView {
            id: session_id.clone(),
            title: "snap".into(),
            profile_id: Some("coding".into()),
            messages: Vec::new(),
            tasks: Vec::new(),
            live_reply: None,
        }],
        selected_session: 0,
        target: Some("local".into()),
        readonly: false,
        status: String::new(),
    });
    // Populate both sub_providers_state AND snapshots_state (old nested-if bug dropped
    // snapshots_state whenever sub_providers_state was already present), plus peer &
    // unread & autonomy & provider_catalog state.
    store.state.sub_providers_state = Some(crate::model::SubProvidersListResult {
        profile_id: Some("coding".into()),
        sub_providers: Vec::new(),
        runtime_policy_stamp: None,
    });
    store.state.snapshots_state = Some(crate::model::SnapshotListResult {
        session_id: Some(session_id.clone()),
        enabled: true,
        available: true,
        snapshots: Vec::new(),
        restored: None,
    });
    store.state.unread_turns.insert(session_id.clone(), 3);
    store
        .state
        .opened_peer_sessions
        .insert(SessionKey("local:peer-a".into()));
    store.state.profile_llm_catalog = Some(crate::model::ProfileLlmCatalogResult {
        families: serde_json::Map::new(),
    });

    let prev_rev = store.state.messages_revision;
    store.apply_event(AppUiEvent::Snapshot(AppUiSnapshot {
        sessions: vec![SessionView {
            id: session_id.clone(),
            title: "snap-updated".into(),
            profile_id: Some("coding".into()),
            messages: vec![Message::user("hi".to_string())],
            tasks: Vec::new(),
            live_reply: None,
        }],
        selected_session: 0,
        target: Some("local".into()),
        readonly: false,
        status: "synced".into(),
    }));

    assert!(
        store.state.snapshots_state.is_some(),
        "snapshots_state must survive snapshot replay"
    );
    assert_eq!(store.state.unread_turns.get(&session_id), Some(&3));
    assert!(
        store
            .state
            .opened_peer_sessions
            .contains(&SessionKey("local:peer-a".into()))
    );
    assert!(
        store.state.profile_llm_catalog.is_none(),
        "provider catalog must still reset on reconnect"
    );
    assert!(store.state.messages_revision > prev_rev);
}

#[test]
fn peer_closed_purges_all_per_session_state() {
    let master = SessionKey("coding:local:tui#main".into());
    let peer = SessionKey::with_profile_topic("coding", "local", "tui", "peer-alpha");
    let mut store = Store::from_snapshot(AppUiSnapshot {
        sessions: vec![
            SessionView {
                id: master.clone(),
                title: "main".into(),
                profile_id: Some("coding".into()),
                messages: Vec::new(),
                tasks: Vec::new(),
                live_reply: None,
            },
            SessionView {
                id: peer.clone(),
                title: "alpha".into(),
                profile_id: Some("coding".into()),
                messages: Vec::new(),
                tasks: Vec::new(),
                live_reply: None,
            },
        ],
        selected_session: 1,
        target: Some("local".into()),
        readonly: false,
        status: String::new(),
    });
    store.state.opened_peer_sessions.insert(peer.clone());
    store.state.unread_turns.insert(peer.clone(), 5);
    store
        .state
        .session_context_window
        .insert(peer.clone(), 200_000);
    store.state.session_reasoning_display.insert(peer.clone());
    store.state.hydrate_in_flight.insert(peer.clone());
    store
        .state
        .v2_turn_ids
        .insert((peer.clone(), "t1".into()), TurnId::new());
    store
        .state
        .applied_hydrate_tool_envelopes
        .insert((peer.0.clone(), "th".into(), 1));

    store.apply_peer_closed_event(crate::model::PeerClosedParams {
        session_id: master.clone(),
        topic: "peer-alpha".into(),
        slug: "alpha".into(),
        profile_id: "coding".into(),
    });

    assert_eq!(store.state.sessions.len(), 1);
    assert_eq!(store.state.sessions[0].id, master);
    assert!(!store.state.unread_turns.contains_key(&peer));
    assert!(!store.state.session_context_window.contains_key(&peer));
    assert!(!store.state.session_reasoning_display.contains(&peer));
    assert!(!store.state.hydrate_in_flight.contains(&peer));
    assert!(store.state.v2_turn_ids.is_empty());
    assert!(store.state.applied_hydrate_tool_envelopes.is_empty());
}

#[test]
fn task_and_agent_outputs_are_bounded_at_256kib() {
    let session_id = SessionKey("local:bound".into());
    let mut store = Store::from_snapshot(AppUiSnapshot {
        sessions: vec![SessionView {
            id: session_id.clone(),
            title: "bound".into(),
            profile_id: Some("coding".into()),
            messages: Vec::new(),
            tasks: Vec::new(),
            live_reply: None,
        }],
        selected_session: 0,
        target: Some("local".into()),
        readonly: false,
        status: String::new(),
    });
    let chunk = "x".repeat(40 * 1024);
    let task_id = TaskId::new();
    store.state.task_output.open(
        session_id.clone(),
        task_id,
        "build".into(),
        String::new(),
        None,
    );
    for i in 0..10u64 {
        store.state.task_output.append_output(
            &chunk,
            octos_ui_protocol::ui_protocol::OutputCursor {
                offset: (i + 1) * (chunk.len() as u64),
            },
        );
        store.state.append_agent_output(
            &session_id,
            "agent-1",
            octos_ui_protocol::ui_protocol::OutputCursor {
                offset: (i + 1) * (chunk.len() as u64),
            },
            &chunk,
        );
    }
    assert!(store.state.task_output.output.len() <= octos_client_protocol::MAX_TASK_OUTPUT_BYTES);
    let agent_out = store
        .state
        .active_agent_output("agent-1")
        .expect("agent output cached");
    assert!(agent_out.len() <= octos_client_protocol::MAX_TASK_OUTPUT_BYTES);
}

#[test]
fn relaunch_preserves_current_epoch_v2_segments_while_pruning_dead_epoch() {
    let session_alive = SessionKey("local:alive".into());
    let session_dead = SessionKey("local:dead".into());
    let alive_turn = TurnId::new();
    let dead_turn = TurnId::new();
    let mut store = Store::from_snapshot(AppUiSnapshot {
        sessions: vec![
            SessionView {
                id: session_alive.clone(),
                title: "alive".into(),
                profile_id: Some("coding".into()),
                messages: Vec::new(),
                tasks: Vec::new(),
                live_reply: Some(LiveReply {
                    turn_id: alive_turn.clone(),
                    text: "Hel".into(),
                }),
            },
            SessionView {
                id: session_dead.clone(),
                title: "dead".into(),
                profile_id: Some("coding".into()),
                messages: Vec::new(),
                tasks: Vec::new(),
                live_reply: Some(LiveReply {
                    turn_id: dead_turn.clone(),
                    text: "old".into(),
                }),
            },
        ],
        selected_session: 0,
        target: Some("local".into()),
        readonly: false,
        status: String::new(),
    });
    store
        .state
        .live_reply_epochs
        .insert(session_dead.clone(), 0);
    store.state.bump_connection_epoch();
    store
        .state
        .live_reply_epochs
        .insert(session_alive.clone(), store.state.connection_epoch);
    store.state.v2_live_assistant_segments.insert(
        (session_alive.clone(), alive_turn.clone()),
        vec![crate::model::V2AssistantSegment {
            id: "seg-alive".into(),
            start_offset: 0,
            finalized: false,
        }],
    );
    store.state.v2_live_assistant_segments.insert(
        (session_dead.clone(), dead_turn.clone()),
        vec![crate::model::V2AssistantSegment {
            id: "seg-dead".into(),
            start_offset: 0,
            finalized: false,
        }],
    );

    store.reconcile_after_backend_relaunch();

    assert!(
        store
            .state
            .v2_live_assistant_segments
            .contains_key(&(session_alive, alive_turn)),
        "current-epoch live turn segment metadata must survive BackendRelaunched"
    );
    assert!(
        !store
            .state
            .v2_live_assistant_segments
            .contains_key(&(session_dead, dead_turn)),
        "dead-epoch segment metadata must be pruned on relaunch"
    );
}

#[test]
fn peer_closed_preceding_master_focuses_master_not_self() {
    let peer = SessionKey::with_profile_topic("coding", "local", "tui", "peer-first");
    let master = SessionKey("coding:local:tui#main".into());
    let mut store = Store::from_snapshot(AppUiSnapshot {
        sessions: vec![
            SessionView {
                id: peer.clone(),
                title: "first".into(),
                profile_id: Some("coding".into()),
                messages: Vec::new(),
                tasks: Vec::new(),
                live_reply: None,
            },
            SessionView {
                id: master.clone(),
                title: "main".into(),
                profile_id: Some("coding".into()),
                messages: Vec::new(),
                tasks: Vec::new(),
                live_reply: None,
            },
        ],
        selected_session: 0,
        target: Some("local".into()),
        readonly: false,
        status: String::new(),
    });
    store.state.opened_peer_sessions.insert(peer.clone());
    store.state.composer = "peer draft".into();
    store
        .state
        .composer_drafts
        .push(crate::model::ComposerDraft {
            session_id: master.clone(),
            text: "master draft".into(),
        });

    store.apply_peer_closed_event(crate::model::PeerClosedParams {
        session_id: master.clone(),
        topic: "peer-first".into(),
        slug: "first".into(),
        profile_id: "coding".into(),
    });

    assert_eq!(store.state.sessions.len(), 1);
    assert_eq!(store.state.sessions[0].id, master);
    assert_eq!(store.state.selected_session, 0);
    assert_eq!(
        store.state.composer, "master draft",
        "closing a peer at index 0 must switch through the master and restore master's draft"
    );
}

#[test]
fn prune_bounded_turn_caches_preserves_active_streaming_turn_aliases() {
    let session_id = SessionKey("local:active-alias".into());
    let active_turn = TurnId::new();
    let mut store = Store::from_snapshot(AppUiSnapshot {
        sessions: vec![SessionView {
            id: session_id.clone(),
            title: "alias".into(),
            profile_id: Some("coding".into()),
            messages: Vec::new(),
            tasks: Vec::new(),
            live_reply: Some(LiveReply {
                turn_id: active_turn.clone(),
                text: "streaming...".into(),
            }),
        }],
        selected_session: 0,
        target: Some("local".into()),
        readonly: false,
        status: String::new(),
    });
    store.state.v2_turn_ids.insert(
        (session_id.clone(), "raw-active".into()),
        active_turn.clone(),
    );
    for i in 0..(octos_client_protocol::MAX_TRACKED_TURNS + 200) {
        store
            .state
            .v2_turn_ids
            .insert((session_id.clone(), format!("old-raw-{i}")), TurnId::new());
    }

    store.state.prune_bounded_turn_caches();

    assert!(store.state.v2_turn_ids.len() <= octos_client_protocol::MAX_TRACKED_TURNS);
    assert_eq!(
        store
            .state
            .v2_turn_ids
            .get(&(session_id, "raw-active".into())),
        Some(&active_turn),
        "active streaming turn alias must never be evicted by cache pruning"
    );
}

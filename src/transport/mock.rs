//! Built-in `--mode mock` fixture backend for demos, offline development,
//! and contract/unit tests. Compiled when `feature = "mock-backend"` (default)
//! or `cfg(test)` is active.

use super::*;

#[derive(Default)]
pub struct MockAppUiBackend {
    queue: VecDeque<ClientEvent>,
    launch: AppUiLaunch,
    permission_profiles: HashMap<SessionKey, PermissionProfileSelection>,
}

impl MockAppUiBackend {
    pub fn new(launch: AppUiLaunch) -> Self {
        Self {
            queue: VecDeque::new(),
            launch,
            permission_profiles: HashMap::new(),
        }
    }

    fn profile_id(&self) -> String {
        self.launch
            .profile_id
            .clone()
            .unwrap_or_else(|| "coding".into())
    }

    fn target_label(&self) -> Option<String> {
        self.launch
            .endpoint
            .as_ref()
            .map(|endpoint| endpoint.label().to_string())
            .or_else(|| Some("local mock snapshot".into()))
    }

    pub(super) fn mock_session_key(profile_id: &str, topic: &str) -> SessionKey {
        SessionKey::with_profile_topic(profile_id, "local", "prototype", topic)
    }

    fn enqueue_protocol(&mut self, notification: UiNotification) {
        self.queue
            .push_back(AppUiEvent::Protocol(notification).into());
    }

    fn enqueue_turn_script(&mut self, session_id: &SessionKey, turn_id: TurnId) {
        let build_task_id = TaskId::new();

        self.enqueue_protocol(UiNotification::TurnStarted(TurnStartedEvent {
            session_id: session_id.clone(),
            turn_id: turn_id.clone(),
            timestamp: Utc::now(),
            topic: None,
        }));
        self.enqueue_protocol(UiNotification::ToolStarted(ToolStartedEvent {
            session_id: session_id.clone(),
            topic: None,
            turn_id: turn_id.clone(),
            tool_call_id: "mock.read_file.1".into(),
            tool_name: "read_file".into(),
            arguments: Some(serde_json::json!({"path": "src/lib.rs"})),
        }));
        self.enqueue_protocol(UiNotification::ToolProgress(ToolProgressEvent {
            session_id: session_id.clone(),
            topic: None,
            turn_id: turn_id.clone(),
            tool_call_id: "mock.read_file.1".into(),
            message: Some("Hydrating prototype context".into()),
            progress_pct: Some(0.25),
        }));
        self.enqueue_protocol(UiNotification::MessageDelta(MessageDeltaEvent {
            session_id: session_id.clone(),
            topic: None,
            turn_id: turn_id.clone(),
            text: "Planning ".into(),
        }));
        self.enqueue_protocol(UiNotification::MessageDelta(MessageDeltaEvent {
            session_id: session_id.clone(),
            topic: None,
            turn_id: turn_id.clone(),
            text: "a safe ".into(),
        }));
        self.enqueue_protocol(UiNotification::MessageDelta(MessageDeltaEvent {
            session_id: session_id.clone(),
            topic: None,
            turn_id: turn_id.clone(),
            text: "M9 scaffold over mock transport.".into(),
        }));
        self.enqueue_protocol(UiNotification::TaskUpdated(TaskUpdatedEvent {
            started_at: None,
            relaunched_from: None,
            session_id: session_id.clone(),
            topic: None,
            task_id: build_task_id.clone(),
            tool_call_id: None,
            title: "mock background synthesis".into(),
            state: TaskRuntimeState::Running,
            runtime_detail: Some("Synthesizing task output stream".into()),
            source: None,
            role: None,
            summary: None,
            artifact_count: None,
            runtime_policy_stamp: None,
            turn_id: Some(turn_id.clone()),
        }));
        self.enqueue_protocol(UiNotification::TaskOutputDelta(TaskOutputDeltaEvent {
            session_id: session_id.clone(),
            topic: None,
            task_id: build_task_id.clone(),
            cursor: OutputCursor { offset: 42 },
            text: "mock worker: draft protocol notifications\n".into(),
        }));
        self.enqueue_protocol(UiNotification::ApprovalRequested(mock_approval_event(
            session_id.clone(),
            turn_id.clone(),
            mock_approval_kind(),
        )));
        self.enqueue_protocol(UiNotification::ToolCompleted(ToolCompletedEvent {
            session_id: session_id.clone(),
            topic: None,
            turn_id: turn_id.clone(),
            tool_call_id: "mock.read_file.1".into(),
            tool_name: "read_file".into(),
            success: Some(true),
            output_preview: Some("1 | pub fn demo() {}\n".into()),
            duration_ms: Some(420),
        }));
        self.enqueue_protocol(UiNotification::TaskUpdated(TaskUpdatedEvent {
            started_at: None,
            relaunched_from: None,
            session_id: session_id.clone(),
            topic: None,
            task_id: build_task_id,
            tool_call_id: None,
            title: "mock background synthesis".into(),
            state: TaskRuntimeState::Completed,
            runtime_detail: Some("Summary ready in runtime_detail".into()),
            source: None,
            role: None,
            summary: None,
            artifact_count: None,
            runtime_policy_stamp: None,
            turn_id: Some(turn_id.clone()),
        }));
        self.enqueue_protocol(UiNotification::Warning(WarningEvent {
            session_id: session_id.clone(),
            turn_id: Some(turn_id.clone()),
            code: "mock_protocol_boundary".into(),
            message:
                "Interactive approval, diff preview, and task output are still draft M9 surfaces."
                    .into(),
        }));
        self.enqueue_protocol(UiNotification::TurnCompleted(TurnCompletedEvent {
            token_usage: None,
            session_id: session_id.clone(),
            topic: None,
            turn_id,
            cursor: Some(UiCursor {
                stream: "session_events".into(),
                seq: 1,
            }),
            tokens_in: None,
            tokens_out: None,
            session_result: None,
        }));
    }
}

impl AppUiBackend for MockAppUiBackend {
    fn bootstrap(&mut self) -> Result<AppUiSnapshot> {
        let profile_id = self.profile_id();
        let requested_session = self.launch.session_id.clone();
        let coding_session = AppUiSession {
            id: requested_session
                .clone()
                .unwrap_or_else(|| Self::mock_session_key(&profile_id, "m9")),
            title: if requested_session.is_some() {
                "Requested session".into()
            } else {
                "M9 protocol draft".into()
            },
            profile_id: Some(profile_id.clone()),
            messages: vec![
                Message::system("Mock bootstrap over octos-app-ui/v1alpha1"),
                Message::assistant(
                    "This prototype is intentionally decoupled from unresolved M8 runtime behavior.",
                ),
            ],
            tasks: vec![AppUiTask {
                id: TaskId::new(),
                title: "protocol spike".into(),
                state: TaskRuntimeState::Running,
                runtime_detail: Some("Spec + types drafted in octos-core".into()),
                output_tail: "bootstrap: seeded mock session\n".into(),
                turn_id: None,
            }],
            live_reply: None,
        };

        let review_session = AppUiSession {
            id: Self::mock_session_key(&profile_id, "review"),
            title: "M8 gate review".into(),
            profile_id: Some(profile_id.clone()),
            messages: vec![
                Message::system("Known M8 runtime defects stay out of the protocol contract."),
                Message::assistant(
                    "Use this session to pressure-test session/task UI without touching server behavior.",
                ),
            ],
            tasks: vec![AppUiTask {
                id: TaskId::new(),
                title: "fix-first checklist".into(),
                state: TaskRuntimeState::Completed,
                runtime_detail: Some("Checklist written in docs/".into()),
                output_tail: "review: m8 gate recorded\n".into(),
                turn_id: None,
            }],
            live_reply: None,
        };

        self.enqueue_protocol(UiNotification::SessionOpened(session_opened_compat(
            coding_session.id.clone(),
            coding_session.profile_id.clone(),
            self.launch.cwd.clone(),
            Some(UiCursor {
                stream: "session_events".into(),
                seq: 0,
            }),
            None,
        )));

        Ok(AppUiSnapshot {
            sessions: vec![coding_session, review_session],
            selected_session: 0,
            status: if self.launch.readonly {
                "Mock snapshot ready in read-only mode. Turn sends are disabled.".into()
            } else {
                "Mock backend ready. Start typing to exercise M9.1 app-ui events.".into()
            },
            target: self.target_label(),
            readonly: self.launch.readonly,
        })
    }

    #[allow(unreachable_patterns)]
    fn send(&mut self, command: AppUiCommand) -> Result<()> {
        let method = command.method().to_string();
        match command {
            AppUiCommand::ListConfigCapabilities(_) => {
                self.queue
                    .push_back(capabilities_event(ConfigCapabilitiesListResult {
                        capabilities: tui_capabilities(),
                    }));
                Ok(())
            }
            AppUiCommand::SubmitPrompt(params) => {
                if self.launch.readonly {
                    self.enqueue_protocol(UiNotification::Warning(WarningEvent {
                        session_id: params.session_id,
                        turn_id: Some(params.turn_id),
                        code: "readonly".into(),
                        message: "Read-only mode blocks turn/start.".into(),
                    }));
                    return Ok(());
                }
                self.enqueue_turn_script(&params.session_id, params.turn_id);
                Ok(())
            }
            AppUiCommand::GoalOperatorTransition(params) => {
                self.queue
                    .push_back(ClientEvent::GoalOperatorTransition(serde_json::json!({
                        "session_id": params.session_id,
                        "goal_id": params.goal_id,
                        "action": params.action,
                        "ok": true,
                    })));
                Ok(())
            }
            AppUiCommand::CronList(_) => {
                self.queue.push_back(ClientEvent::CronList(CronListResult {
                    folder_trigger_supported: false,
                    jobs: serde_json::json!([]),
                    count: 0,
                    gateway_running: true,
                    truncated: false,
                }));
                Ok(())
            }
            AppUiCommand::CronCreate(params) => {
                self.queue.push_back(ClientEvent::CronMutation {
                    method: methods::CRON_CREATE.into(),
                    summary: format!("created scheduled job: {}", params.message),
                });
                Ok(())
            }
            AppUiCommand::CronToggle(params) => {
                self.queue.push_back(ClientEvent::CronMutation {
                    method: methods::CRON_TOGGLE.into(),
                    summary: format!("toggled {} -> {}", params.job_id, params.enabled),
                });
                Ok(())
            }
            AppUiCommand::CronDelete(params) => {
                self.queue.push_back(ClientEvent::CronMutation {
                    method: methods::CRON_DELETE.into(),
                    summary: format!("deleted {}", params.job_id),
                });
                Ok(())
            }
            AppUiCommand::CronRunNow(params) => {
                self.queue.push_back(ClientEvent::CronMutation {
                    method: methods::CRON_RUN_NOW.into(),
                    summary: format!("triggered {}", params.job_id),
                });
                Ok(())
            }
            AppUiCommand::MonitorList(_) => {
                self.queue.push_back(ClientEvent::MonitorList(Vec::new()));
                Ok(())
            }
            AppUiCommand::MonitorCreate(params) => {
                let now = Utc::now().timestamp_millis();
                self.queue.push_back(ClientEvent::MonitorMutation {
                    method: methods::MONITOR_CREATE.into(),
                    monitor: Some(UiMonitorRecord {
                        monitor_id: format!("mon-{}", TurnId::new().0),
                        session_id: params.session_id,
                        profile_id: params.profile_id,
                        name: params.name,
                        argv: params.argv,
                        filter_regex: params.filter_regex,
                        mode: params.mode.unwrap_or_else(|| "poll".into()),
                        interval_seconds: params.interval_seconds,
                        batch_ms: params.batch_ms.unwrap_or(500),
                        max_events_per_hour: params.max_events_per_hour.unwrap_or(60),
                        persistent: params.persistent.unwrap_or(true),
                        status: "active".into(),
                        pause_reason: None,
                        goal_id: params.goal_id,
                        last_fired_at_ms: None,
                        fires_used: 0,
                        expires_at_ms: None,
                        created_at_ms: now,
                        updated_at_ms: now,
                    }),
                });
                Ok(())
            }
            AppUiCommand::MonitorPause(_)
            | AppUiCommand::MonitorResume(_)
            | AppUiCommand::MonitorDelete(_) => {
                self.queue.push_back(ClientEvent::MonitorMutation {
                    method,
                    monitor: None,
                });
                Ok(())
            }
            AppUiCommand::SessionFork(params) => {
                let new_id = SessionKey::new("local", &params.new_chat_id);
                self.queue
                    .push_back(ClientEvent::SessionFork(SessionForkResult {
                        new_session_id: new_id,
                        parent_session_id: params.session_id,
                        copied_messages: params.copy_messages.unwrap_or(1),
                    }));
                Ok(())
            }
            AppUiCommand::SnapshotRestore(params) => {
                let pre_restore_id = format!("pre-restore-{}", TurnId::new().0);
                self.queue
                    .push_back(snapshot_list_event(crate::model::SnapshotListResult {
                        session_id: Some(params.session_id),
                        enabled: true,
                        available: true,
                        snapshots: vec![
                            crate::model::SnapshotInfoView {
                                id: pre_restore_id,
                                label: "pre-restore".into(),
                                timestamp_unix: Utc::now().timestamp(),
                            },
                            crate::model::SnapshotInfoView {
                                id: params.snapshot_id.clone(),
                                label: "restored-target".into(),
                                timestamp_unix: Utc::now().timestamp() - 10,
                            },
                        ],
                        restored: Some(params.snapshot_id),
                    }));
                Ok(())
            }
            AppUiCommand::OpenSession(params) => {
                self.enqueue_protocol(UiNotification::SessionOpened(session_opened_compat(
                    params.session_id,
                    params.profile_id,
                    params.cwd,
                    params.after,
                    None,
                )));
                Ok(())
            }
            AppUiCommand::ReadSessionStatus(params) => {
                self.queue
                    .push_back(session_status_event(mock_session_status(
                        params.session_id,
                        self.launch.cwd.clone(),
                        self.launch.readonly,
                    )));
                Ok(())
            }
            AppUiCommand::SessionBtw(params) => {
                self.queue
                    .push_back(ClientEvent::SessionBtw(SessionBtwClientEvent {
                        result: octos_ui_protocol::ui_protocol::SessionBtwResult {
                            session_id: params.session_id,
                            answer: "Mock aside answer — the prototype backend has no LLM, \
                                     but the /btw card, busy gate, and dismissal all work."
                                .into(),
                            model: Some("mock".into()),
                        },
                    }));
                Ok(())
            }
            AppUiCommand::InterruptTurn(_) => {
                self.enqueue_protocol(UiNotification::Warning(WarningEvent {
                    session_id: SessionKey("local:prototype#interrupt".into()),
                    turn_id: None,
                    code: "mock_interrupt".into(),
                    message: "Interrupt is not yet wired in the mock backend.".into(),
                }));
                Ok(())
            }
            AppUiCommand::ListModels(params) => {
                self.queue.push_back(model_list_event(ModelListResult {
                    session_id: params.session_id,
                    models: vec![mock_model_status(true), mock_alt_model_status()],
                }));
                Ok(())
            }
            AppUiCommand::ProfileLlmList(_) => {
                self.queue
                    .push_back(profile_llm_list_event(mock_profile_llm_list()));
                Ok(())
            }
            AppUiCommand::SelectModel(params) => {
                let selected = ModelStatus {
                    model: params.model,
                    provider: params.provider.unwrap_or_else(|| "mock".into()),
                    title: None,
                    family: None,
                    route: params.route,
                    selected: true,
                    available: Some(true),
                    queue_mode: Some("interactive".into()),
                    qoe_policy: Some("mock".into()),
                };
                self.queue.push_back(model_select_event(
                    ModelSelectResult {
                        session_id: params.session_id.clone(),
                        selected,
                        applied: true,
                        restart_required: false,
                        runtime_disposition: Some("reloaded".into()),
                        runtime_error: None,
                        runtime_policy_stamp: None,
                    },
                    Some(params.session_id),
                ));
                Ok(())
            }
            AppUiCommand::ProfileLlmCatalog(_) => {
                self.queue
                    .push_back(profile_llm_catalog_event(mock_profile_llm_catalog()));
                Ok(())
            }
            AppUiCommand::ProfileLlmSelect(params) => {
                let selected = ModelStatus {
                    model: params.model_id,
                    provider: params.family_id,
                    title: None,
                    family: None,
                    route: Some(params.route_id),
                    selected: true,
                    available: Some(true),
                    queue_mode: None,
                    qoe_policy: None,
                };
                let initiating = params
                    .session_id
                    .clone()
                    .unwrap_or_else(|| Self::mock_session_key(&self.profile_id(), "m9"));
                self.queue.push_back(model_select_event(
                    ModelSelectResult {
                        session_id: initiating.clone(),
                        selected,
                        applied: true,
                        restart_required: false,
                        runtime_disposition: Some("reloaded".into()),
                        runtime_error: None,
                        runtime_policy_stamp: None,
                    },
                    Some(initiating),
                ));
                Ok(())
            }
            command @ (AppUiCommand::ProfileLlmUpsert(_)
            | AppUiCommand::ProfileLlmDelete(_)
            | AppUiCommand::ProfileLlmTest(_)) => {
                let method = match command {
                    AppUiCommand::ProfileLlmUpsert(_) => {
                        crate::model::APPUI_METHOD_PROFILE_LLM_UPSERT
                    }
                    AppUiCommand::ProfileLlmDelete(_) => {
                        crate::model::APPUI_METHOD_PROFILE_LLM_DELETE
                    }
                    AppUiCommand::ProfileLlmTest(_) => crate::model::APPUI_METHOD_PROFILE_LLM_TEST,
                    _ => unreachable!(),
                };
                self.queue.push_back(profile_llm_mutation_event(
                    method,
                    ProfileLlmMutationResult {
                        profile_id: Some(self.profile_id()),
                        primary: mock_profile_llm_list().primary,
                        fallbacks: mock_profile_llm_list().fallbacks,
                        applied: true,
                        llm: None,
                        runtime_policy_stamp: None,
                        message: None,
                        error: None,
                    },
                ));
                Ok(())
            }
            AppUiCommand::ProfileList(_) => {
                let id = self.profile_id();
                self.queue
                    .push_back(ClientEvent::ProfileList(ProfileListResult {
                        profiles: vec![octos_ui_protocol::ui_protocol::ProfileListEntry {
                            profile_id: id.clone(),
                            name: id.clone(),
                            enabled: true,
                            is_default: true,
                            has_llm: true,
                            provider: Some("mock".into()),
                            model: Some("mock-model".into()),
                            parent_id: None,
                        }],
                        default_profile_id: Some(id),
                    }));
                Ok(())
            }
            AppUiCommand::ProfileSetDefault(params) => {
                self.queue
                    .push_back(ClientEvent::ProfileSetDefault(ProfileSetDefaultResult {
                        profile_id: params.profile_id.clone(),
                        default_profile_id: params.profile_id,
                    }));
                Ok(())
            }
            AppUiCommand::ProfileDelete(params) => {
                self.queue
                    .push_back(ClientEvent::ProfileDelete(ProfileDeleteResult {
                        profile_id: params.profile_id,
                        deleted: true,
                        default_profile_id: Some(self.profile_id()),
                    }));
                Ok(())
            }
            AppUiCommand::AuthStatus(_) => {
                self.queue.push_back(auth_status_event(AuthStatusResult {
                    bootstrap_mode: false,
                    email_login_enabled: true,
                    admin_token_login_enabled: false,
                    allow_self_registration: true,
                    scoped_profile: None,
                    authenticated: false,
                    email_otp: true,
                    token_login: false,
                    profile_id: None,
                }));
                Ok(())
            }
            AppUiCommand::AuthMe(_) => {
                self.queue.push_back(auth_me_event(AuthMeResult::Legacy {
                    email: Some("mock@example.com".into()),
                    profile_id: Some(self.profile_id()),
                }));
                Ok(())
            }
            AppUiCommand::AuthSendCode(_) => {
                self.queue
                    .push_back(auth_send_code_event(AuthSendCodeResult {
                        ok: true,
                        message: Some("OTP send acknowledged".into()),
                    }));
                Ok(())
            }
            AppUiCommand::AuthVerify(_) => {
                self.queue.push_back(auth_verify_event(AuthVerifyResult {
                    ok: true,
                    token: Some(AppUiAuthToken::new("mock-token")),
                    user: Some(serde_json::json!({
                        "id": self.profile_id(),
                        "email": "mock@example.com"
                    })),
                    message: Some("OTP verify acknowledged".into()),
                }));
                Ok(())
            }
            AppUiCommand::AuthLogout(_) => {
                self.queue.push_back(auth_logout_event(AuthLogoutResult {
                    ok: true,
                    message: Some("Logout acknowledged".into()),
                }));
                Ok(())
            }
            AppUiCommand::ProfileLocalCreate(params) => {
                self.queue
                    .push_back(profile_local_create_event(ProfileLocalCreateResult {
                        profile_id: format!("local-{}", params.username),
                        user_id: format!("local-{}", params.username),
                        name: params.name,
                        username: params.username,
                        email: params.email,
                        created: true,
                        runtime_mode: "solo".into(),
                    }));
                Ok(())
            }
            AppUiCommand::ProfileLlmFetchModels(_) => {
                // Same event shape as the real decode arm
                // (profile_llm_fetch_models_event) so the mock cannot mask a
                // missing real-backend mapping.
                self.queue
                    .push_back(profile_llm_fetch_models_event(&serde_json::json!({
                        "models": [],
                        "reason": "mock backend",
                    })));
                Ok(())
            }
            AppUiCommand::ProfileSkillsList(_) => {
                self.queue
                    .push_back(profile_skills_list_event(mock_profile_skills()));
                Ok(())
            }
            AppUiCommand::ProfileSkillsRegistrySearch(_) => {
                self.queue
                    .push_back(profile_skills_registry_search_event(mock_skill_registry()));
                Ok(())
            }
            AppUiCommand::ProfileSkillsInstall(params) => {
                self.queue
                    .push_back(profile_skills_mutation_event(ProfileSkillsMutationResult {
                        profile_id: params.profile_id,
                        ok: true,
                        installed: vec![
                            params
                                .repo
                                .rsplit('/')
                                .next()
                                .unwrap_or(params.repo.as_str())
                                .to_owned(),
                        ],
                        skipped: Vec::new(),
                        deps_installed: Vec::new(),
                        removed: None,
                        message: None,
                    }));
                Ok(())
            }
            AppUiCommand::ProfileSkillsRemove(params) => {
                self.queue
                    .push_back(profile_skills_mutation_event(ProfileSkillsMutationResult {
                        profile_id: params.profile_id,
                        ok: true,
                        installed: Vec::new(),
                        skipped: Vec::new(),
                        deps_installed: Vec::new(),
                        removed: Some(params.name),
                        message: None,
                    }));
                Ok(())
            }
            AppUiCommand::RespondApproval(params) => {
                self.enqueue_protocol(UiNotification::Warning(WarningEvent {
                    session_id: params.session_id,
                    turn_id: None,
                    code: "mock_approval_response".into(),
                    message: format!("Mock approval response recorded: {:?}", params.decision),
                }));
                Ok(())
            }
            AppUiCommand::ListApprovalScopes(_) => {
                self.queue.push_back(
                    AppUiEvent::Status(AppUiStatus {
                        message: "Mock backend has no persisted approval scopes.".into(),
                    })
                    .into(),
                );
                Ok(())
            }
            AppUiCommand::ListPermissionProfiles(params) => {
                let current = self
                    .permission_profiles
                    .get(&params.session_id)
                    .copied()
                    .unwrap_or_default();
                self.queue
                    .push_back(permission_profile_list_event(PermissionProfileListResult {
                        session_id: params.session_id,
                        current,
                        profiles: Vec::new(),
                    }));
                Ok(())
            }
            AppUiCommand::SetPermissionProfile(params) => {
                let previous = self
                    .permission_profiles
                    .get(&params.session_id)
                    .copied()
                    .unwrap_or_default();
                let current = params.update.apply_to(previous);
                let applied = current != previous;
                self.permission_profiles
                    .insert(params.session_id.clone(), current);
                self.queue
                    .push_back(permission_profile_set_event(PermissionProfileSetResult {
                        session_id: params.session_id,
                        current,
                        applied,
                    }));
                Ok(())
            }
            AppUiCommand::ListMcpStatus(params) => {
                self.queue.push_back(mcp_status_event(McpStatusListResult {
                    session_id: params.session_id,
                    servers: mock_mcp_servers(),
                }));
                Ok(())
            }
            AppUiCommand::ListMcpConfig(params) => {
                self.queue
                    .push_back(mcp_config_list_event(McpConfigListResult {
                        session_id: params.session_id,
                        profile_id: params.profile_id,
                        servers: mock_mcp_config_entries(),
                    }));
                Ok(())
            }
            AppUiCommand::UpsertMcpConfig(params) => {
                self.queue
                    .push_back(mcp_config_mutation_event(McpConfigMutationResult {
                        profile_id: params.profile_id,
                        ok: true,
                        applied: true,
                        server: Some(params.server),
                        message: Some("Mock MCP config upserted".into()),
                        ..McpConfigMutationResult::default()
                    }));
                Ok(())
            }
            AppUiCommand::DeleteMcpConfig(params) => {
                self.queue
                    .push_back(mcp_config_mutation_event(McpConfigMutationResult {
                        profile_id: params.profile_id,
                        ok: true,
                        applied: true,
                        server: Some(params.server),
                        message: Some("Mock MCP config deleted".into()),
                        ..McpConfigMutationResult::default()
                    }));
                Ok(())
            }
            AppUiCommand::SetMcpConfigEnabled(params) => {
                self.queue
                    .push_back(mcp_config_mutation_event(McpConfigMutationResult {
                        profile_id: params.profile_id,
                        ok: true,
                        applied: true,
                        server: Some(params.server),
                        message: Some(if params.enabled {
                            "Mock MCP config enabled".into()
                        } else {
                            "Mock MCP config disabled".into()
                        }),
                        ..McpConfigMutationResult::default()
                    }));
                Ok(())
            }
            AppUiCommand::TestMcpConfig(params) => {
                self.queue
                    .push_back(mcp_config_mutation_event(McpConfigMutationResult {
                        session_id: params.session_id,
                        profile_id: params.profile_id,
                        ok: true,
                        applied: false,
                        server: Some(params.server),
                        message: Some("Mock MCP config test passed".into()),
                        ..McpConfigMutationResult::default()
                    }));
                Ok(())
            }
            AppUiCommand::ListToolStatus(params) => {
                self.queue
                    .push_back(tool_status_event(ToolStatusListResult {
                        session_id: params.session_id,
                        policy_id: Some("mock-coding".into()),
                        coding_tool_contract: None,
                        tools: mock_tool_statuses(),
                    }));
                Ok(())
            }
            AppUiCommand::ListToolConfig(params) => {
                self.queue
                    .push_back(tool_config_list_event(ToolConfigListResult {
                        session_id: params.session_id,
                        profile_id: params.profile_id,
                        policy_id: Some("mock-coding".into()),
                        tools: mock_tool_config_entries(),
                    }));
                Ok(())
            }
            AppUiCommand::SetToolConfigEnabled(params) => {
                self.queue
                    .push_back(tool_config_mutation_event(ToolConfigMutationResult {
                        profile_id: params.profile_id,
                        ok: true,
                        applied: true,
                        tool: Some(params.tool),
                        message: Some(if params.enabled {
                            "Mock tool config enabled".into()
                        } else {
                            "Mock tool config disabled".into()
                        }),
                        ..ToolConfigMutationResult::default()
                    }));
                Ok(())
            }
            AppUiCommand::UpsertToolConfig(params) => {
                self.queue
                    .push_back(tool_config_mutation_event(ToolConfigMutationResult {
                        profile_id: params.profile_id,
                        ok: true,
                        applied: true,
                        tool: Some(params.tool),
                        message: Some("Mock tool config upserted".into()),
                        ..ToolConfigMutationResult::default()
                    }));
                Ok(())
            }
            AppUiCommand::DeleteToolConfig(params) => {
                self.queue
                    .push_back(tool_config_mutation_event(ToolConfigMutationResult {
                        profile_id: params.profile_id,
                        ok: true,
                        applied: true,
                        tool: Some(params.tool),
                        message: Some("Mock tool config deleted".into()),
                        ..ToolConfigMutationResult::default()
                    }));
                Ok(())
            }
            AppUiCommand::TestToolConfig(params) => {
                self.queue
                    .push_back(tool_config_mutation_event(ToolConfigMutationResult {
                        session_id: params.session_id,
                        profile_id: params.profile_id,
                        ok: true,
                        applied: false,
                        tool: Some(params.tool),
                        message: Some("Mock tool config test passed".into()),
                        ..ToolConfigMutationResult::default()
                    }));
                Ok(())
            }
            AppUiCommand::GetWorkspaceDiff {
                session_id,
                request_id,
                ..
            } => {
                self.queue.push_back(ClientEvent::WorkspaceDiff {
                    request_id,
                    result: DiffPreviewGetResult {
                        status: "ready".into(),
                        source: "pending_store".into(),
                        preview: mock_diff_preview(
                            session_id,
                            octos_ui_protocol::ui_protocol::PreviewId::new(),
                        ),
                    },
                });
                Ok(())
            }
            AppUiCommand::GetDiffPreview(params) => {
                self.queue
                    .push_back(ClientEvent::DiffPreview(DiffPreviewGetResult {
                        status: "ready".into(),
                        source: "mock approval fixture".into(),
                        preview: mock_diff_preview(params.session_id, params.preview_id),
                    }));
                Ok(())
            }
            AppUiCommand::ReadTaskOutput(_) => Err(eyre!(
                "mock app-ui backend does not implement task output reads yet"
            )),
            AppUiCommand::ReadTaskArtifact(_) => Err(eyre!(
                "mock app-ui backend does not implement task artifact reads yet"
            )),
            AppUiCommand::HydrateSession(_) => Err(eyre!(
                "mock app-ui backend does not implement session hydrate yet"
            )),
            // Stub a small `session/list` so `--mock` and tests can exercise the
            // `/resume` picker end-to-end. Mirrors the server's `SessionInfo`
            // shape (`{id, message_count, title?}`); `updated_at` is included on
            // one row to exercise the ordering path.
            AppUiCommand::ListSessions(_) => {
                self.queue
                    .push_back(ClientEvent::SessionList(SessionListResult {
                        profile_id: None,
                        workspace_root: None,
                        sessions: serde_json::json!([
                            {
                                "id": "local:mock#alpha",
                                "message_count": 12,
                                "title": "Mock session alpha",
                                "updated_at": "2026-06-30T10:00:00Z"
                            },
                            {
                                "id": "local:mock#bravo",
                                "message_count": 3,
                                "title": "Mock session bravo",
                                "updated_at": "2026-07-01T09:30:00Z"
                            },
                            {
                                "id": "local:mock#charlie",
                                "message_count": 47
                            }
                        ]),
                        next_cursor: None,
                        scope: None,
                        fork_origins_complete: false,
                        work_mode: None,
                    }));
                Ok(())
            }
            // Stub a `session/rollback` so `--mock` and tests can exercise the
            // `/rewind` picker end-to-end: drop one user turn and return a
            // trimmed `thread` (same shape as `session/hydrate`) with a single
            // surviving user message, echoing the request's session id.
            AppUiCommand::SessionRollback(params) => {
                let session_id = params.session_id.clone();
                self.queue
                    .push_back(ClientEvent::SessionRollback(SessionRollbackResult {
                        dropped_turns: 1,
                        thread: SessionHydrateResult {
                            replayed_projection_envelopes: None,
                            projection_thread_sequences: None,
                            session_id: session_id.clone(),
                            cursor: UiCursor {
                                stream: session_id.0.clone(),
                                seq: 1,
                            },
                            context: None,
                            context_state: None,
                            replayed_tool_envelopes: None,
                            messages: Some(vec![HydratedMessage {
                                tool_call_id: None,
                                tool_calls: Vec::new(),
                                tool_name: None,
                                seq: 1,
                                role: "user".into(),
                                content: "first mock prompt".into(),
                                turn_id: None,
                                thread_id: None,
                                client_message_id: None,
                                persisted_at: Utc::now(),
                                reasoning_content: None,
                                message_id: None,
                                source: None,
                                media: Vec::new(),
                                is_error: None,
                                peer_message: None,
                            }]),
                            threads: None,
                            turns: None,
                            pending_approvals: None,
                            pending_questions: None,
                            replayed_envelopes: None,
                            file_mutations: None,
                            message_chunk: None,
                            work_mode: None,
                        },
                    }));
                Ok(())
            }
            AppUiCommand::GetThreadGraph(_) => Err(eyre!(
                "mock app-ui backend does not implement thread graph reads yet"
            )),
            AppUiCommand::GetTurnState(_) => Err(eyre!(
                "mock app-ui backend does not implement turn state reads yet"
            )),
            AppUiCommand::StartReview(_) => Err(eyre!(
                "mock app-ui backend does not implement review start yet"
            )),
            // `!`-bang local exec is a client-local action; the mock backend
            // does not run real processes, so it is a no-op here. Tests drive
            // the completion path by feeding a synthetic LocalShellResult into
            // the store directly.
            AppUiCommand::LocalShellExec { .. } => Ok(()),
            _ => Err(eyre!(
                "mock app-ui backend does not implement unsupported command {method} yet"
            )),
        }
    }

    fn next_event(&mut self) -> Result<Option<ClientEvent>> {
        Ok(self.queue.pop_front())
    }
}

pub(super) fn mock_approval_kind() -> String {
    std::env::var("OCTOSCODE_MOCK_APPROVAL_KIND").unwrap_or_else(|_| approval_kinds::COMMAND.into())
}

pub(super) fn mock_model_status(selected: bool) -> ModelStatus {
    ModelStatus {
        model: "mock-coding".into(),
        provider: "mock".into(),
        title: Some("Mock Coding".into()),
        family: Some("mock".into()),
        route: None,
        selected,
        available: Some(true),
        queue_mode: Some("interactive".into()),
        qoe_policy: Some("mock".into()),
    }
}

pub(super) fn mock_alt_model_status() -> ModelStatus {
    ModelStatus {
        model: "mock-review".into(),
        provider: "mock".into(),
        title: Some("Mock Review".into()),
        family: Some("mock".into()),
        route: Some("review".into()),
        selected: false,
        available: Some(true),
        queue_mode: Some("collect".into()),
        qoe_policy: Some("mock".into()),
    }
}

pub(super) fn mock_profile_llm_catalog() -> ProfileLlmCatalogResult {
    let mut families = serde_json::Map::new();
    families.insert(
        "moonshot".into(),
        serde_json::json!({
            "env": "MOONSHOT_API_KEY",
            "models": [{
                "id": "kimi-k2.5",
                "endpoints": [
                    {"id": "moonshot", "label": "Official API"},
                    {
                        "id": "autodl",
                        "label": "AutoDL",
                        "base_url": "https://www.autodl.art/api/v1",
                        "api_key_env": "AUTODL_API_KEY"
                    }
                ]
            }]
        }),
    );
    // Keyless local-server family (empty env) so --mock runs can exercise the
    // keyless onboarding path at all (red-team pass, octoscode#562).
    families.insert(
        "local".into(),
        serde_json::json!({
            "env": "",
            "models": [{
                "id": "local-default",
                "endpoints": [{"id": "official", "label": "Official API (local)"}]
            }]
        }),
    );
    families.insert(
        "minimax".into(),
        serde_json::json!({
            "env": "MINIMAX_API_KEY",
            "models": [{
                "id": "MiniMax-M2.5-highspeed",
                "endpoints": [{
                    "id": "wisemodel",
                    "label": "WiseModel",
                    "base_url": "https://open.ospreyai.cn/v1",
                    "api_key_env": "WISEMODEL_API_KEY"
                }]
            }]
        }),
    );
    ProfileLlmCatalogResult { families }
}

pub(super) fn mock_profile_llm_list() -> ProfileLlmListResult {
    ProfileLlmListResult {
        profile_id: Some("coding".into()),
        primary: Some(crate::model::LlmConfiguredProvider {
            provider: "moonshot".into(),
            model: "kimi-k2.5".into(),
            family_id: Some("moonshot".into()),
            model_id: Some("kimi-k2.5".into()),
            route: None,
            route_id: Some("autodl".into()),
            base_url: Some("https://www.autodl.art/api/v1".into()),
            api_key_env: Some("AUTODL_API_KEY".into()),
            has_api_key: true,
            selected: true,
            available: Some(true),
            model_hints: None,
            cost_per_m: None,
            strong: None,
        }),
        fallbacks: Vec::new(),
        llm: None,
        runtime_policy_stamp: None,
    }
}

pub(super) fn mock_profile_skills() -> ProfileSkillsListResult {
    ProfileSkillsListResult {
        profile_id: Some("coding".into()),
        count: 1,
        skills: vec![ProfileSkillEntry {
            name: "deep-search".into(),
            version: Some("0.1.0".into()),
            tool_count: 1,
            source_repo: Some("octos-org/octos-hub/skills/deep-search".into()),
            installed: true,
            status: Some("installed".into()),
        }],
    }
}

pub(super) fn mock_skill_registry() -> ProfileSkillsRegistrySearchResult {
    ProfileSkillsRegistrySearchResult {
        profile_id: Some("coding".into()),
        packages: vec![ProfileSkillRegistryPackage {
            name: "deep-search".into(),
            description: "Mock registry package for deep research.".into(),
            repo: "octos-org/octos-hub/skills/deep-search".into(),
            version: Some("0.1.0".into()),
            author: Some("Octos".into()),
            license: Some("MIT".into()),
            skills: vec!["deep-search".into()],
            requires: Vec::new(),
            provides_tools: true,
            tags: vec!["research".into()],
            installed: true,
            installed_skills: vec!["deep-search".into()],
        }],
    }
}

pub(super) fn mock_session_status(
    session_id: SessionKey,
    cwd: Option<String>,
    readonly: bool,
) -> SessionStatusReadResult {
    let sandbox = if readonly {
        "read-only"
    } else {
        "workspace-write"
    };
    SessionStatusReadResult {
        session_id,
        runtime_mode: Some("solo".into()),
        profile_id: Some("coding".into()),
        cwd: cwd.clone(),
        workspace_root: cwd,
        active_turn_id: None,
        runtime_policy_stamp: Some(RuntimePolicyStamp {
            runtime_mode: Some("solo".into()),
            profile_id: Some("coding".into()),
            model: Some("mock-coding".into()),
            provider: Some("mock".into()),
            approval_policy: Some(if readonly { "on-request" } else { "on-failure" }.into()),
            sandbox_mode: Some(sandbox.into()),
            sandbox: Some(sandbox.into()),
            permission_profile: Some(sandbox.into()),
            filesystem_scope: Some(if readonly { "read-only" } else { "workspace" }.into()),
            network: Some("blocked".into()),
            tool_policy_id: Some("mock-coding".into()),
            mcp_servers: vec![RuntimePolicyMcpServer::name("mock-filesystem")],
            memory_scope: Some("mock-session".into()),
            qoe_policy: Some("mock".into()),
            queue_mode: Some("interactive".into()),
            tool_contract_id: Some("codex-compatible-coding-v1".into()),
            tool_contract_version: Some("1".into()),
            model_toolset: Some("coding".into()),
            dynamic_tool_discovery: Some("enabled".into()),
        }),
        model: Some(mock_model_status(true)),
        permission_profile: Some(sandbox.into()),
        approval_policy: Some(if readonly { "on-request" } else { "on-failure" }.into()),
        sandbox_mode: Some(sandbox.into()),
        sandbox: Some(sandbox.into()),
        filesystem_scope: Some(if readonly { "read-only" } else { "workspace" }.into()),
        network: Some("blocked".into()),
        tool_policy_id: Some("mock-coding".into()),
        mcp_servers: vec!["mock-filesystem".into()],
        memory_scope: Some("mock-session".into()),
        health: Some(RuntimeHealthStatus {
            status: "healthy".into(),
            message: Some("mock backend".into()),
        }),
        mcp_summary: Some(McpStatusSummary {
            connected: 1,
            connecting: 0,
            failed: 1,
            disabled: 0,
        }),
        tool_summary: Some(ToolStatusSummary {
            visible: 2,
            enabled: 1,
            denied: 1,
            policy_id: Some("mock-coding".into()),
        }),
        usage: None,
        cursor: None,
        capabilities: Some(tui_capabilities()),
    }
}

pub(super) fn mock_mcp_servers() -> Vec<McpStatus> {
    vec![
        McpStatus {
            server: "mock-filesystem".into(),
            status: "connected".into(),
            transport: Some("stdio".into()),
            endpoint: None,
            tool_count: Some(2),
            detail: Some("mock server".into()),
            last_error: None,
        },
        McpStatus {
            server: "mock-playwright".into(),
            status: "failed".into(),
            transport: Some("stdio".into()),
            endpoint: None,
            tool_count: Some(0),
            detail: None,
            last_error: Some("mock failure".into()),
        },
    ]
}

pub(super) fn mock_mcp_config_entries() -> Vec<McpConfigEntry> {
    vec![
        McpConfigEntry {
            name: "mock-filesystem".into(),
            enabled: true,
            transport: Some("stdio".into()),
            command: Some("octos-mcp-filesystem".into()),
            args: vec!["/tmp".into()],
            env_keys: Vec::new(),
            status: Some("connected".into()),
            tool_count: Some(4),
            detail: Some("mock server truth".into()),
            ..McpConfigEntry::default()
        },
        McpConfigEntry {
            name: "mock-playwright".into(),
            enabled: false,
            transport: Some("stdio".into()),
            command: Some("octos-mcp-playwright".into()),
            status: Some("disabled".into()),
            last_error: Some("disabled by mock config".into()),
            ..McpConfigEntry::default()
        },
    ]
}

pub(super) fn mock_tool_statuses() -> Vec<ToolStatus> {
    vec![
        ToolStatus {
            tool: "read_file".into(),
            title: Some("Read File".into()),
            source: Some("platform".into()),
            enabled: true,
            visible: true,
            tags: vec!["filesystem".into(), "read".into()],
            risk: Some("low".into()),
            policy_id: Some("mock-coding".into()),
            denial: None,
        },
        ToolStatus {
            tool: "shell".into(),
            title: Some("Shell".into()),
            source: Some("platform".into()),
            enabled: false,
            visible: true,
            tags: vec!["shell".into(), "write".into()],
            risk: Some("high".into()),
            policy_id: Some("mock-coding".into()),
            denial: Some(ToolPolicyDenial {
                code: "tool_denied".into(),
                tool: "shell".into(),
                policy: Some("mock-coding".into()),
                reason: "shell disabled in mock read-only policy".into(),
                recoverable: true,
            }),
        },
    ]
}

pub(super) fn mock_tool_config_entries() -> Vec<ToolConfigEntry> {
    vec![
        ToolConfigEntry {
            tool: "search".into(),
            title: Some("Search".into()),
            source: Some("platform".into()),
            enabled: true,
            visible: true,
            tags: vec!["search".into()],
            risk: Some("low".into()),
            status: Some("ready".into()),
            detail: Some("mock server truth".into()),
        },
        ToolConfigEntry {
            tool: "web_fetch".into(),
            title: Some("Web Fetch".into()),
            source: Some("platform".into()),
            enabled: false,
            visible: true,
            tags: vec!["web".into()],
            risk: Some("medium".into()),
            status: Some("disabled".into()),
            detail: Some("disabled by mock config".into()),
        },
    ]
}

pub(super) fn mock_approval_event(
    session_id: SessionKey,
    turn_id: TurnId,
    requested_kind: impl AsRef<str>,
) -> ApprovalRequestedEvent {
    let requested_kind = requested_kind.as_ref();
    let kind = match requested_kind {
        approval_kinds::DIFF => approval_kinds::DIFF,
        approval_kinds::FILESYSTEM => approval_kinds::FILESYSTEM,
        approval_kinds::NETWORK => approval_kinds::NETWORK,
        approval_kinds::SANDBOX_ESCALATION | "sandbox-escalation" => {
            approval_kinds::SANDBOX_ESCALATION
        }
        _ => approval_kinds::COMMAND,
    };

    let mut approval = ApprovalRequestedEvent::generic(
        session_id,
        octos_ui_protocol::ui_protocol::ApprovalId::new(),
        turn_id,
        mock_approval_tool_name(kind),
        mock_approval_title(kind),
        mock_approval_body(kind),
    );
    approval.approval_kind = Some(kind.into());
    approval.risk = Some(mock_approval_risk(kind).into());
    approval.typed_details = Some(mock_approval_details(kind));
    approval
}

pub(super) fn mock_approval_tool_name(kind: &str) -> &'static str {
    match kind {
        approval_kinds::DIFF => "diff_edit",
        approval_kinds::FILESYSTEM => "write_file",
        approval_kinds::NETWORK => "web_fetch",
        approval_kinds::SANDBOX_ESCALATION => "shell",
        _ => "shell",
    }
}

/// Workspace root shown in mock approval details: the current directory,
/// so no fixed machine path is compiled into the binary.
pub(super) fn mock_workspace_root() -> String {
    std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| ".".into())
}

pub(super) fn mock_approval_title(kind: &str) -> &'static str {
    match kind {
        approval_kinds::DIFF => "Mock diff approval boundary",
        approval_kinds::FILESYSTEM => "Mock filesystem approval boundary",
        approval_kinds::NETWORK => "Mock network approval boundary",
        approval_kinds::SANDBOX_ESCALATION => "Mock sandbox escalation boundary",
        _ => "Mock approval boundary",
    }
}

pub(super) fn mock_approval_body(kind: &str) -> &'static str {
    match kind {
        approval_kinds::DIFF => "Review the structured diff preview before approving.",
        approval_kinds::FILESYSTEM => "The tool wants to write outside the workspace root.",
        approval_kinds::NETWORK => "The tool wants outbound network access.",
        approval_kinds::SANDBOX_ESCALATION => {
            "The tool wants to expand sandbox permissions for this command."
        }
        _ => "M9.14 pauses here with a typed approval surface.",
    }
}

pub(super) fn mock_approval_risk(kind: &str) -> &'static str {
    match kind {
        approval_kinds::SANDBOX_ESCALATION => "high",
        approval_kinds::FILESYSTEM | approval_kinds::NETWORK => "medium",
        _ => "low",
    }
}

pub(super) fn mock_approval_details(kind: &str) -> ApprovalTypedDetails {
    match kind {
        approval_kinds::DIFF => ApprovalTypedDetails {
            host_tool: None,
            kind: approval_kinds::DIFF.into(),
            command: None,
            sandbox: None,
            diff: Some(ApprovalDiffDetails {
                preview_id: PreviewId::new(),
                operation: Some("apply".into()),
                file_count: Some(1),
                additions: Some(6),
                deletions: Some(2),
                summary: Some("Update the coding loop parser and tests".into()),
            }),
            filesystem: None,
            network: None,
            sandbox_escalation: None,
            spend: None,
            mcp_tool: None,
        },
        approval_kinds::FILESYSTEM => ApprovalTypedDetails {
            host_tool: None,
            kind: approval_kinds::FILESYSTEM.into(),
            command: None,
            sandbox: None,
            diff: None,
            filesystem: Some(ApprovalFilesystemDetails {
                operation: "write".into(),
                paths: vec!["/tmp/octos-mock-approval.txt".into()],
                outside_workspace: true,
                writable_roots: vec![mock_workspace_root()],
            }),
            network: None,
            sandbox_escalation: None,
            spend: None,
            mcp_tool: None,
        },
        approval_kinds::NETWORK => ApprovalTypedDetails {
            host_tool: None,
            kind: approval_kinds::NETWORK.into(),
            command: None,
            sandbox: None,
            diff: None,
            filesystem: None,
            network: Some(ApprovalNetworkDetails {
                operation: "fetch".into(),
                hosts: vec!["example.com".into()],
                ports: vec![443],
                urls: vec!["https://example.com".into()],
            }),
            sandbox_escalation: None,
            spend: None,
            mcp_tool: None,
        },
        approval_kinds::SANDBOX_ESCALATION => ApprovalTypedDetails {
            host_tool: None,
            kind: approval_kinds::SANDBOX_ESCALATION.into(),
            command: None,
            sandbox: None,
            diff: None,
            filesystem: None,
            network: None,
            sandbox_escalation: Some(ApprovalSandboxEscalationDetails {
                from: Some(ApprovalSandboxEscalationEndpoint {
                    mode: Some("workspace-write".into()),
                    network_access: Some(false),
                }),
                to: Some(ApprovalSandboxEscalationEndpoint {
                    mode: Some("danger-full-access".into()),
                    network_access: Some(true),
                }),
                requested_permissions: vec!["network".into(), "write:/tmp".into()],
                justification: Some("probe a privileged command in the mock fixture".into()),
                suggested_prefix_rule: vec!["sudo".into(), "true".into()],
            }),
            spend: None,
            mcp_tool: None,
        },
        _ => ApprovalTypedDetails::command(
            ApprovalCommandDetails {
                argv: vec![
                    "cargo".into(),
                    "test".into(),
                    "-p".into(),
                    "octos-core".into(),
                ],
                command_line: Some("cargo test -p octos-core ui_protocol".into()),
                cwd: std::env::current_dir()
                    .ok()
                    .map(|path| path.display().to_string()),
                env_keys: vec!["RUST_BACKTRACE".into()],
                tool_call_id: Some("mock.shell.approval".into()),
            },
            Some(ApprovalSandboxDetails {
                mode: Some("workspace-write".into()),
                filesystem_access: Some("workspace-write".into()),
                network_access: Some(false),
                writable_roots: vec![mock_workspace_root()],
            }),
        ),
    }
}

pub(super) fn mock_diff_preview(session_id: SessionKey, preview_id: PreviewId) -> DiffPreview {
    DiffPreview {
        session_id,
        preview_id,
        title: Some("Mock approval diff".into()),
        files: vec![DiffPreviewFile {
            path: "src/coding_loop.rs".into(),
            old_path: None,
            status: "modified".into(),
            hunks: vec![DiffPreviewHunk {
                header: "@@ -1,3 +1,5 @@".into(),
                lines: vec![
                    DiffPreviewLine {
                        kind: "context".into(),
                        content: "pub fn parse(input: &str) -> Plan {".into(),
                        old_line: Some(1),
                        new_line: Some(1),
                    },
                    DiffPreviewLine {
                        kind: "removed".into(),
                        content: "    Plan::default()".into(),
                        old_line: Some(2),
                        new_line: None,
                    },
                    DiffPreviewLine {
                        kind: "added".into(),
                        content: "    Plan::from_markdown(input)".into(),
                        old_line: None,
                        new_line: Some(2),
                    },
                ],
            }],
        }],
    }
}

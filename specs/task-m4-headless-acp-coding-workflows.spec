spec: task
name: "M4 无头模式、ACP 协议服务、Plan/Build 模式、/redo、/fork、诊断与自定义命令"
inherits: project
tags: [cli, headless, acp, coding-mode, diagnostics, custom-commands, config]
depends: []
estimate: 2d
---

## 意图

补齐相对 OpenCode 的核心开发者工作流：无头 CLI (`-p`/`--print`, `--output-format text|json|ndjson`, 管道输入)、
ACP JSON-RPC 2.0 stdio 编辑器集成 (`octoscode acp`)、`Shift+Tab` / `/mode` 编码模式切换 (`Build`/`Plan`/`Review`)、
`/redo` 双向快照恢复、`/fork` 会话分叉 (`session/fork`)、`/diagnostics` 工具链诊断徽章、`/init` `AGENTS.md` 生成、
`.octos/commands/*.md` 动态斜杠命令、`octoscode config get/set/unset/validate/edit` 以及本机端口与环境变量探测。

## 完成条件

场景: 无头模式支持 text / json / ndjson 三种输出并返回退出码 0
  测试: headless_runs_text_json_and_ndjson_against_mock_backend
  假设 传入 `-p` 提示词并指定 `text` / `json` / `ndjson`
  当 驱动 backend 完成一轮对话
  那么 对应格式正确输出且退出码为 0

场景: 非交互打印遇到授权或用户问题时中断当前轮次
  测试: headless_interrupts_only_its_own_pending_interaction
  假设 用 `--print` 启动对话，当前轮次等待工具批准或用户回答
  当 收到与当前会话、主题和轮次匹配的请求
  那么 仅中断这一轮，不批准工具也不代答，向调用者提示切换到交互模式并返回退出码 1
  并且 忽略其他会话、主题和过期轮次的请求

场景: ACP stdio 服务器响应 initialize / session/new / session/prompt 及错误码
  测试: acp_stdio_handles_initialize_session_prompt_and_errors
  假设 通过 stdin 发送 ACP JSON-RPC 2.0 请求流
  当 服务端处理并写入 stdout
  那么 正常输出流式 `session/update` 通知、`end_turn` 结果以及 `-32601`/`-32700` 错误码

场景: Shift+Tab 与 /mode 切换 Build/Plan/Review 并在状态栏显示模式徽章与诊断徽章
  测试: m4_coding_mode_redo_fork_and_custom_commands
  假设 单会话处于默认 Build 模式
  当 按 Shift+Tab 或执行 `/mode plan`，以及执行 `/fork`、`/redo`、`/diagnostics`
  那么 模式正确轮转、非 Build 提示词附带只读约束前缀、`/fork` 发出 `SessionFork` 且状态栏渲染徽章

场景: 动态 `.octos/commands/*.md` 命令展开 `$ARGUMENTS` 与 `$1` 并触发提交流程
  测试: discovers_markdown_command_with_frontmatter_and_expands_args
  假设 工作区存在 `.octos/commands/review-pr.md`
  当 解析模板并展开参数
  那么 frontmatter description 与参数占位符正确展开

场景: `octoscode config` 支持 get/set/unset/validate 且拒绝未知字段并隐藏密钥
  测试: set_get_validate_and_unset_round_trip
  假设 对临时配置文件执行 `set`/`get`/`validate`/`unset`
  当 写入合法键通过校验，写入未知键被拒绝，敏感键脱敏显示


## Codex Remediation Coverage
- `cmd::headless::tests::headless_interrupts_only_its_own_pending_interaction`
- `cmd::headless::tests::headless_opens_session_handles_envelope_v2_and_filters_foreign_and_stale_turns`
- `cmd::headless::tests::headless_supports_continue_fork_and_fails_on_rejected_model_select`
- `cmd::acp::tests::build_acp_cli_endpoint_clears_implicit_stdio_transport`
- `cmd::acp::tests::extract_acp_prompt_text_includes_embedded_resource_context`
- `cmd::acp::tests::acp_stdio_opens_distinct_sessions_routes_by_session_id_and_handles_errors`
- `cmd::acp::tests::acp_handles_envelope_v2_and_concurrent_session_cancel`
- `cmd::config::tests::build_editor_command_splits_multiword_editor_args`
- `lsp_diag::tests::failed_tool_invocation_surfaces_scan_error_instead_of_clean_zero`
- `cli::tests::m4_cli_flags_validate_resume_provider_continue_and_readonly_conflicts`
- `event_loop::tests::m4_codex_remediation_redo_pre_restore_per_session_failure_preservation_and_fork_decode`

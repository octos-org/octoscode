spec: task
name: "OctoLoop 事件日志:一步派卡(健康、复验方、占用、不碰)"
id: task-olp-dispatch-log
status: implemented
tags: [olp, store, jsonl, dispatch, rust]
estimate: 1d
---

## Intent

`olp card dispatch` 在 Markdown 板上是脚本 `olp-dispatch.py`:查健康、查占用、写板、往窗格
打一段话。事件日志上只有 `card open`,没有任何检查。本任务把派卡在事件日志上用 Rust 做全,
并加入两条新规则:卡上的复验方必须是这台单元跑得了的(2026-11-23 定:operator 给范围,外环
在范围内挑);卡上可以写明不许碰什么(借鉴 Antigravity Swarm 的 brief)。

## Decisions

- 入口:`octoscode olp card dispatch <单元> --log <目录> --title <标题> […]`,正文从 stdin。
  给的是 `--board`(Markdown 板)时走同一个文件里的 Markdown 路径(2026-11-23 起也是 Rust,
  见 `specs/task-olp-dispatch.spec.md`):规则与原 `olp-dispatch.py` 相同,不核对复验方。
- 顺序:键是否已存在 → 健康 → 复验方 → 回测不派给原作者 → 占用 → 写入。读日志的检查和写入
  在日志锁内完成,两次并发派卡不会都看到"空闲"。
- 幂等键 `--key`;不给时为 `dispatch:<单元>:<摘要>`,摘要取自单元号、标题、正文、分工与
  不碰清单。键已存在且是派给同一台单元的卡:不再检查、不再写,返回原卡号(`created: false`)。
  同一个键的卡已作废时拒绝(退出码 1):作废的卡不会重新生效,答"已在日志里"会让外环等一张
  没人做的卡(2026-11-24 实测)。改标题或正文,或给新的 `--key`,才是一张新卡。
- 健康:读 `olp unit` 的登记与心跳(`unit::health`),只有"正常"才派;未登记也拒绝。
  `--skip-health` 跳过健康与复验方两项。
- 复验方:`--review` 里的每个名字,在单元最近一次心跳里——
  - 禁止将 `agy` / `antigravity` / `antigravity-cli` 传给 `--impl` 或 `--review`(违反 Antigravity 消费级服务条款),参数校验直接退出码 2 拒绝。
  - 是它上报的复验 CLI(`reviewers`):必须已安装,且不是"未登录"(登录状态未知的放行);
  - 不是上报的 CLI,但 herdr 里有这种内环在跑(`agents`):放行;
  - 都不是:拒绝,说明"不在心跳里"。
  `--allow-reviewers` 放行(operator 直接点名时用)。工具不内置任何复验方名单。
- 回测卡 `--verify-of M`:#M 必须存在,且不是派给目标单元的;写进 `data.verify_of`,渲染为
  `verify-of: #M`。
- 占用:目标单元还有未了结的卡时拒绝并列出卡号;`--allow-busy` 放行。
- 不碰清单 `--avoid <文本>`(可重复,每条单行、最长 400 字节):写进 `data.avoid`;渲染为
  `avoid: …` 行;单元的收件箱(`remote inbox`)每张卡带 `avoid`,`how` 里加一句"avoid 列出的
  东西不要碰,非碰不可就回执 blocked 说明"。没有清单的卡不带这个字段。
- 主持提示(2026-11-24):卡上写了 `--impl` 或 `--review` 时,单元收件箱里该卡的 `next` 多一项
  `host`——说明实现方与复验方是谁、被唤醒的 agent 是单元主持不要自己实现、按规程「模式 unit」
  组织、全部复验通过后的推送命令;`how` 里加一句指向它。没写分工的卡不带。原因:值守只说
  "去看收件箱",收件箱原先只说"领取、办理、回执",被唤醒的 agent 会把带分工的卡自己做掉。
- 送达:`--wake <窗格>` 把窗格记进卡里(同 `card open --pane`),卡进单元的收件箱,由单元值守
  唤醒;hub 不往窗格打字。
- 自动选单元与外部策略(`auto`,仅限 `--log` 模式;`--board` 及 `--pane`/`--wake` 均拒绝 `auto`,退出码 2):
  - 未给 `--key` 时默认幂等键为 `dispatch:auto:<摘要>`(不含选中单元号);先按有效键查日志与归档,命中则直接复用原卡与原单元、跳过选单元,保证重跑不重复派卡。
  - 收集所有已登记单元的候选事实(`title`、`impl_by`、`review`、`candidates[]`),其中
    `eligible = dispatchable && missing_reviewers.is_empty() && open_cards == 0`(加
    `--allow-busy` 时不限 `open_cards`)。
  - 内置规则选按单元名排序最前的 `eligible` 单元;无合格单元时以退出码 1 拒绝并说明各单元原因。
  - `--policy <命令>`(或 `OLP_DISPATCH_POLICY`)/ `--policy-crate <目录>`(需 `--features relax`)
    把事实 JSON 喂给外部策略,校验返回的 `{"unit": "...", "reason": "..."}` 中 `unit` 必须存在且
    `eligible == true`(或显式 `null` 表示拒绝),失败/超时/越界时在 stderr 说明并退回内置规则。
  - `--samples <文件>`(或 `OLP_DISPATCH_SAMPLES`,最多 2000 行)记录每次自动选单元的事实与判定;
    `--replay <样本文件> [--policy … | --policy-crate …]` 离线重算比对(全同退出码 0,有不同退出码 1)。
- 退出码:0 成功;1 被规则拒绝(或 `--replay` 有差异),未写入;2 用法;4 日志或样本读写失败;6 主审权已失效。

## Boundaries

### Allowed Changes
- src/olp/dispatch.rs、src/olp/cards.rs、src/olp/render.rs、src/olp/client.rs、src/olp/mod.rs、src/cmd/olp.rs
- tests/olp_dispatch_log.rs
- docs/OLP_CLI.md、docs/ARCHITECTURE.md
- specs/task-olp-dispatch-log.spec.md

### Forbidden
- 不改 `scripts/olp-dispatch.py`(保留一个版本作退路,`OCTOSCODE_OLP_LEGACY=1`)。

## Out of Scope

- operator 的"原则"(什么样的卡用几个复验方)存放在哪里:待定,见设计文档。
- 单元上执行"不碰":这里只把清单送到;是否越界由复验方与外环判断。

## Completion Criteria

Scenario: 健康且空闲的单元接到卡,同一个键重跑不重复派卡(critical)
  Tags: critical
  Test: a_healthy_free_unit_gets_the_card_once
  Given 一台登记过、心跳正常的单元
  When 带实现方、复验方、窗格派一张卡;原样再跑一遍;再用各种不合法的参数派卡
  Then 第一次写入一条 dispatched 事件(带单元、窗格、复验方),输出卡号与键;第二次返回同一卡号、created 为 false、不因"正忙"被拒、日志仍只有一条;不合法的参数退出码 2 且不写入

Scenario: 不健康、未登记、正忙的单元不接卡(critical)
  Tags: critical
  Test: an_unhealthy_or_busy_unit_is_refused
  Given 一台巡检未过的单元
  When 向它和一台未登记的单元派卡;加 --skip-health 连派两张;再加 --allow-busy
  Then 前两次退出码 1、说明原因、不写入;跳过健康后第一张写入,第二张因正忙被拒并列出占着的卡号;放行后写入

Scenario: 卡上的复验方必须是单元心跳里可用的(critical)
  Tags: critical
  Test: reviewers_the_unit_cannot_run_are_refused
  Given 一台单元,心跳报 claude 未登录、codex 已登录、gemini 未安装,herdr 里有 octoscode 与 kimi
  When 分别以 claude、gemini、qwen、codex+claude 作复验方派卡;再以 codex+kimi 派;再以 claude 加 --allow-reviewers 派
  Then 前四次退出码 1,各自说明未登录、未安装、不在心跳里,并提示 --allow-reviewers,不写入;已登录的 CLI 与在跑的内环通过;放行后照派

Scenario: 回测卡不派给原作者
  Test: a_verification_card_does_not_go_back_to_the_author
  Given 两台正常的单元,#1 派给了 m07
  When 把 #1 的回测卡派给 m07;把不存在的 #9 的回测卡派给 m08;把 #1 的回测卡派给 m08
  Then 前两次退出码 1 并说明;第三次写入,渲染出的板上有 verify-of: #1

Scenario: 卡上写明不许碰什么,单元在收件箱里看得到
  Test: what_a_card_must_not_touch_reaches_the_unit
  Given 一台正常的单元
  When 带两条 --avoid 派一张卡,单元查收件箱;再派一张不带清单的卡
  Then 事件里有 avoid 清单,渲染出的板上逐条有 avoid: 行,收件箱里该卡带 avoid、how 里提到它;不带清单的卡没有这个字段,how 也不提

Scenario: 作废的卡不会被同一个键重新派出
  Test: a_voided_card_is_not_dispatched_again_under_its_key
  Given 一张已派出又被作废的卡
  When 原样再派一次;再用新的 --key 派一次
  Then 第一次以退出码 1 拒绝,说明 #1 已作废并提示改内容或换 --key,日志不变;第二次写入一张新卡 #2

Scenario: 带分工的卡告诉被唤醒的 agent 它是单元主持
  Test: a_card_with_roles_tells_the_woken_agent_it_hosts
  Given 一台有 codex 复验方的正常单元
  When 派一张不带分工的卡,再派一张带 --impl octoscode --review codex 的卡,单元查收件箱
  Then 不带分工的卡的 next 没有 host,how 不提它;带分工的卡的 next.host 写明实现方与复验方、不要自己实现、「模式 unit」与 `octoscode olp repo push 2 --verified-by`,how 指向 next.host

Scenario: 汇总也读事件日志
  Test: the_summary_reads_the_event_log
  Given 一张派出的卡,单元上报了送达失败
  When 对日志目录执行 olp summary(JSON 与文本)
  Then 卡、分工、各区计数、单元状态都在;告警里有这张卡的送达失败;文本里该卡在收件箱

Scenario: auto 自动选最前合格单元并在 Markdown 板上被拒
  Test: auto_dispatch_picks_first_eligible_unit_and_rejects_board_mode
  Given 三台登记单元:m07 降级,m08 与 m09 正常且有 codex 复验方
  When 连续三次用 auto 往事件日志派卡;再用 auto 往 Markdown 板派卡
  Then 前两次依次派给 m08 与 m09;第三次全部不可派以退出码 1 拒绝并列出原因;Markdown 板以退出码 2 拒绝并提示 --log

Scenario: 外部派卡策略覆盖选卡、越界回退、样本记录与离线重放
  Test: auto_dispatch_policy_override_fallback_samples_and_replay
  Given 三台单元:m07 正常(sandboxed)、m08 正常(full)、m09 降级
  When 带 --policy(偏爱 full 权限)与 --samples 自动派卡;再用返回不合格单元的策略派卡;再对样本执行 --replay(带与不带 --policy);最后在无 relax 构建上试 --policy-crate
  Then 第一次选中 m08 并记下样本;第二次在 stderr 说明越界并退回内置规则派给 m07;不带策略重放因样本含策略覆盖返回退出码 1,带与内置一致的策略重放返回退出码 0;无 relax 时 --policy-crate 退出码 2

Scenario: 原样重跑同一条 auto 派卡命令幂等复用原卡,不向第二台单元重复派卡;auto 与 --pane/--wake 互斥
  Test: auto_dispatch_retry_is_idempotent_and_rejects_pane_or_wake
  Given 两台正常的空闲单元 m08、m09
  When 先带 --pane 与 --wake 执行 auto 派卡;再原样连续执行两次相同的 auto 派卡命令
  Then 带 --pane/--wake 退出码 2 且不写入;第一次写入 #1 给 m08(`dispatch:auto:...` 键),第二次在 m08 正忙、m09 空闲的情况下仍返回 #1、unit 为 m08、created 为 false,日志仅有一条 dispatched 事件

Scenario: 派卡 CLI 拒绝将 agy 作为实现方(--impl)或复验方(--review)
  Test: dispatch_rejects_disallowed_agy_impl_and_review
  Given 一台正常单元 m07
  When 分别以 `--impl agy`、`--impl antigravity`、`--review agy`、`--review codex,antigravity-cli` 及 `auto --impl agy` 派卡
  Then 均以退出码 2 拒绝并提示禁止将 agy 作为内环或复验方使用,日志不写入

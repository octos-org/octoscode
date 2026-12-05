spec: task
name: "OctoLoop 事件记下是谁做的:人、agent 还是工具,外环裁决按此分开统计"
id: task-olp-log-who
status: implemented
tags: [olp, store, jsonl, metrics]
estimate: 1d
---

## Intent

事件的 `actor` 是署名(`外环(hub)`、`单元(m07)`),说的是哪个位置,不是坐在那里的是谁。
2026-11-28 operator 定:外环 agent 的裁决也算介入,但要把人做的决定和 agent 角色做的决定分开。
所以事件要记下写它的是人、agent 还是工具,指标才能说清还有多少事要人动手。

## Decisions

- 事件多一个可选字段 `who`(`src/olp/who.rs`):`{"kind": "human"|"agent"|"tool", "agent"?, "model"?}`。
  说不清就不写这个字段;旧事件没有它,读法不变。
- 怎么知道是谁,按顺序:
  1. 明说:`OLP_ACTOR_KIND`(`human`、`agent`、`tool`,或 `none` 表示不记)、`OLP_ACTOR_AGENT`、
     `OLP_ACTOR_MODEL`。取值不在这几个里的不记。
  2. 看本命令上面的进程:最近的一个是 claude、codex、kimi 或 octoscode 的界面,就是 agent。
     本工具自己的命令(`octoscode olp …`、`outer-duty`)不算 agent。
  3. 没有 agent、命令连着终端:是人。
  4. 其余(没有终端的脚本、定时任务):不记。
- 模型从不猜:只有明说了 `OLP_ACTOR_MODEL` 才记;人和工具不带 agent 与模型。
- 本工具自己写的事件记 `tool`:外环守望(症状、自动调参)、单元值守(送达失败)、守护告警转发、
  外环监督的备注。`board import` 导入的旧板事件不记。
- 单元的事件由单元说:请求的第一个词 `who=<kind>[,<agent>[,<model>]]`;hub 不拿自己这边的进程
  替单元猜,词不合法就当没说。旧版本的 hub 不认识这个词会拒收,单元随即不带这个词重发一次。
- `olp log metrics`:外环的裁决(采认、打回、作废、搁置)按 `who` 数成人 / agent / 工具 / 未标明,
  agent 的再按 agent 名分;每张卡的行里也有(`verdicts`)。全部都是介入,`human` 是其中还要人做的。

## Boundaries

### Allowed Changes
- src/olp/who.rs、src/olp/mod.rs、src/olp/log.rs、src/olp/serve.rs、src/olp/client.rs
- src/olp/metrics.rs、src/olp/symptom.rs、src/olp/tune.rs
- src/olp/outerwatch.rs、src/olp/forward.rs、src/olp/import.rs、src/olp/outer.rs
- tests/olp_log_who.rs、tests/olp_unit_client.rs、tests/support/olp_env.rs
- docs/OLP_CLI.md、docs/ARCHITECTURE.md
- specs/task-olp-log-who.spec.md、specs/task-olp-log-metrics.spec.md、specs/task-olp-unit-client.spec.md

### Forbidden
- 不拿 `who` 做权限判断:它是自报的记录,不是凭证;谁能写什么仍由密钥、强制命令与主审权决定。
- 不猜模型,不把说不清的写成人。

## Out of Scope

- 更细的角色(实现方、复验方各是谁):署名与卡上的分工已经记了,不重复。
- agent 界面里由人代敲的命令(例如 `!命令`)算作 agent:从进程上分不出来。
- 没有 `ps` 的平台(Windows)只认明说的变量。
- 按 `who` 出症状或调阈值。

## Completion Criteria

Scenario: 事件记下是人、agent 还是说不清,指标把外环裁决按此分开(critical)
  Tags: critical
  Test: a_decision_records_who_made_it_and_metrics_split_them
  Given 三张卡;人采认一张,codex(带模型)打回一张,一次作废不说是谁,人再作废一张并误带了模型
  When 读日志并取 `olp log metrics --json`
  Then 四条裁决事件的 who 依次是 human、agent/codex/模型、没有、human(不带模型);汇总的 verdicts 是人 2、agent 1(codex 1)、工具 0、未标明 1,文字输出里有同一行

Scenario: 说不清的取值不记
  Test: a_kind_that_is_not_one_of_the_three_is_not_recorded
  Given `OLP_ACTOR_KIND=root`;另一次 kind 是 agent 而 agent 名里有空格和引号
  When 各写一条事件
  Then 前一条没有 who;后一条只有 kind,没有 agent 名

Scenario: 单元的事件带上是谁写的;hub 不替单元猜,伪造的不记
  Test: a_units_event_says_who_wrote_it
  Given 单元上分别由 kimi、说不清的写入者、人执行进度与回执;另有一条直接发给 hub 的请求以 `who=root` 开头,hub 进程自己的环境说是人
  When 这些请求到达 hub
  Then 日志里依次是 agent/kimi、没有 who、没有 who(请求照常记录)、human

Scenario: 旧版本的 hub 不认识这个词时,单元照旧写入
  Test: an_older_hub_still_takes_a_units_write
  Given 一个拒收以 `who=` 开头的请求的 hub
  When 单元由 codex 执行 `remote progress 1 claimed`
  Then 第一次请求被拒,单元不带这个词重发,进度记入日志(没有 who),命令退出码 0

Scenario: 一条命令行是不是 agent
  Test: a_command_line_is_an_agent_or_not
  Given claude、经 node 启动的 codex、改了名的 kimi-code、octoscode 的界面,以及 `octoscode olp …`、`outer-duty`、shell
  When 逐条判断
  Then 前四条是各自的 agent,后三条不是

Scenario: 请求里的词能还原,不合法的当没说
  Test: a_request_word_round_trips_and_a_bad_one_claims_nothing
  Given `who=agent,codex,gpt-5.2`、给人带了 agent 名的词、不认识的 kind、多出一段的词
  When 解析
  Then 第一条原样还原,第二条只剩 human,后两条不算声明

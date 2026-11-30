spec: task
name: "OctoLoop 把单元的用量自报与单元状态变化记成事件,指标给出成本与可派时间"
id: task-olp-log-usage
status: implemented
tags: [olp, store, jsonl, metrics]
estimate: 1d
---

## Intent

指标能说每张卡多久、打回几次、谁裁决,但说不出花了多少、单元有多少时间能接卡:用量只有办卡的
一方知道,单元的健康只在心跳文件里,都不在日志里。把这两样记成事件,指标才能从日志里算出来。

## Decisions

- **用量自报**:单元一侧 `olp remote usage <N> [--in <输入 token>] [--out <输出 token>] [--cost <美元>]
  [--seconds <秒>] [--model <模型>]`,至少一个数。hub 的强制命令多一个请求 `usage <N>`,stdin 是一行
  `in=… out=… cost=… seconds=… model=…`;只收本单元自己的、没有归档的卡,写成事件 `usage`
  (`data`:`input_tokens`、`output_tokens`、`cost_usd`、`seconds`、`model`,没给的不写)。
  - 是自报,hub 不核对;同一张卡可以报多次,指标把它们加起来。
  - 一模一样的报告再发一次算重试,只记一次(键由单元、卡号与内容算出)。
  - 数值不合法、只给了模型、不是本单元的卡:拒收(退出码 3),不写入;没给任何数是用法错误(2)。
  - 单元的收件箱在每张卡的 `next` 里多一条 `usage`,写明是可选的、知道才报、不要估。
  - 旧版本的 hub 不认识 `usage`,会拒收;卡的领取与回执不受影响。
- **单元状态变化**:外环值守(`olp outer watch`)每轮读单元登记与心跳(与派卡用同一个判定,心跳超过
  180 秒算失联),某台单元的状态和日志里它最近一条 `unit_state` 不同时,写一条 `unit_state`
  (`unit`、`data.state`:healthy / degraded / stale / offline,`data.previous`,`data.reasons`),
  标为工具写的。没有登记任何单元时不写。日志压缩时 `unit_state` 和阈值一样留在在用部分。
- **指标**(`olp log metrics`):
  - 每张卡与汇总多一项 `usage`(报告数、输入与输出 token、费用、耗时)和 `usage_cards`(报过的卡数);
    有卡报过时多一行"用量(单元自报,几张卡报了)"。
  - 多一项 `units`:每台单元从第一条状态事件(或 `--since`)到 `--until`(或现在)之间,观察了多久、
    其中 healthy 多久、状态变了几次、现在的状态;每台一行"可派 N%"。

## Boundaries

### Allowed Changes
- src/olp/serve.rs、src/olp/client.rs、src/cmd/olp.rs
- src/olp/outerwatch.rs、src/olp/compact.rs、src/olp/metrics.rs、src/olp/symptom.rs
- tests/olp_unit_client.rs、tests/olp_outer_watch.rs、tests/olp_delivery.rs
- docs/OLP_CLI.md
- specs/task-olp-log-usage.spec.md、specs/task-olp-log-metrics.spec.md、specs/task-olp-log-evolve.spec.md

### Forbidden
- 不估算用量,不从别处推断费用:没报就是没有。
- 不拿用量或可派时间当派卡的闸门。

## Out of Scope

- 自动采集用量(读 agent 的会话记录或账单):各家 agent 的格式不同,另做。
- 按用量或可派时间出症状、调阈值。
- 可派时间只从值守开始记录起算;值守没在跑的时间段里状态变化记不下来,那段时间按之前的状态算。

## Completion Criteria

Scenario: 单元自报一张卡的用量,hub 的指标把它们加起来(critical)
  Tags: critical
  Test: a_unit_reports_what_a_card_cost
  Given 一张派给本单元的卡
  When 报一次带 token、费用、模型的用量;原样再报一次;再报一次耗时;报不合法的数、只报模型、不给数、报别的卡
  Then 第一次写成 usage 事件;原样重报不重复写;不合法的都不写入并给出退出码 3 或 2;指标里有一行自报用量,数字是各次之和

Scenario: 同一张卡的多次用量相加,没报的卡不算
  Test: usage_reports_on_a_card_add_up
  Given 两张卡,一张有两条 usage 事件,一张没有
  When 算每张卡的行与汇总
  Then 有报告的那张是两次之和,另一张为零,汇总里报过的卡数为 1

Scenario: 单元的可派时间是它处在 healthy 的时间占比
  Test: a_units_available_time_is_its_healthy_share
  Given 一台单元先 healthy、30 分钟后 stale、再过 10 分钟 healthy,算到第 60 分钟
  When 算全程,以及从第 35 分钟起的一段
  Then 全程观察 3600 秒、healthy 3000 秒、变化 3 次;后一段从所处状态的中途起算,只数落在这段里的变化

Scenario: 单元的健康状态变了,值守在日志里记一条,不重复记
  Test: a_units_state_change_is_written_once
  Given 一份日志;先没有登记单元,再登记一台没有心跳的单元
  When 值守各跑一轮;同一状态下再跑一轮;把单元标为离线后再跑一轮
  Then 没登记时不写;登记后写一条 stale 且标为工具写的;状态不变不再写;离线后写第二条并带上之前的状态;指标里有这台单元的一行

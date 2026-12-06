spec: task
name: "OctoLoop 下级集群:上级的卡拆成本地卡,合成一条分支交回"
id: task-olp-relay
status: implemented
tags: [olp, hub, federation, git, jsonl]
estimate: 2d
---

## Intent

另一个部门要部署一套同样的集群,代码与 PR 的控制权留在我们这边(`docs/OLP_FEDERATION.md`):把对方
整个集群登记成我们 hub 的一台单元,对方的大外环是这台单元的主持。2026-12-04 用三台机器手动走通了
一轮,主持手动做了 7 步,其中只有"派本地卡"和"采认"需要判断;两边的卡号各自从 1 开始、却都用
`task/N`,分支撞了号。这里把不需要判断的步骤交给命令:记下上下级卡的对应、把本地卡的分支合成上级
的分支、转报用量、回执;并让上级看得到下级集群整体能不能接卡。

## Decisions

- 对应关系只写在下级的日志里:本地卡的 `dispatched` 事件带 `parent: {card: <上级卡号>}`;一次交付
  是一条不属于任何卡的 `relayed` 事件(`parent`、交付的本地卡号、分支的提交、是否已回执)。上级不知道。
- `octoscode olp relay open <上级卡号> <单元> …`:等于 `olp card dispatch <单元> … --parent <上级卡号>`,
  检查、幂等、主审权关口都照旧。幂等键把上级卡号算进去:同样的正文挂在另一张上级卡下是另一张卡。
  `--parent` 只用于事件日志。
- `octoscode olp relay status [<上级卡号>] --log <目录> [--json]`:每张上级卡一条,列出它的本地卡与
  状态(`sent` 已派出、`claimed` 在办、`answered` 已回执、`returned` 被打回、`accepted` 已采认、
  `voided` 已作废),以及:
  - `ready`:没作废的本地卡至少一张、全部已采认,且上次交付之后这些卡有过新事件(没交付过也算);
  - `held`:回执了 `blocked` 或 `wontdo`、还没有裁决的本地卡——由主持判断,不自动交付;
  - `delivered`:上次交付;`reason`:以上的一句话。
- `octoscode olp relay deliver <上级卡号> --log <目录> [--repo <工作克隆>] [--from low] [--to hub]
  [--base main] [--verified-by 署名] [--ack] [--dry-run]`:
  - 不是 `ready` 时拒绝(退出码 1),说明原因;已交付且没有新动静也是拒绝。
  - 在工作克隆里做:有未提交的改动时拒绝。取远程 `--from`(下级 hub 的仓库)与 `--to` 的 `--base`;
    上级已有 `task/<上级卡号>` 时从它接着做,否则从 `--base` 起。按本地卡号依次
    `merge --no-ff` 各自的 `task/<本地卡号>`,不压缩(operator 2026-12-04:保留下级的提交过程)。
    冲突时撤销这次合并,退出码 1。推过分支的本地卡在 `--from` 上找不到分支是错误;没推过分支的
    本地卡跳过。
  - 有合入或上级已有该分支时,经 `olp repo push <上级卡号> --verified-by <署名,默认 relay>
    --remote <--to>` 推上去;否则不推,回执里写明没有代码交付。
  - 带 `--ack`:上次交付之后本地卡的 `usage` 事件通过单次 `usage-batch` 请求(超过单批上限时
    自动分批;旧版 hub 不支持时自动降级为逐条 `usage` 并在 stderr 提醒)转报到上级的卡上,每条带
    确定性幂等键 `{unit}:usage:<上级卡号>:relay:<本地卡号>:<本地事件序号>`(两张本地卡用量数值
    相同时仍分别计入,重试不重复),然后回执 `done`。证据一行:几张本地卡、每张的卡号、单元、
    回执者(事件的 `who`)与回执说明(截短),以及分支与提交。不带 `--ack` 只推分支,把回执命令
    打印出来。
  - 分支已推而回执或用量没送出时退出码 5,不记 `relayed`;原样重跑补完(推送与回执都幂等)。
  - 成功后在下级日志记 `relayed`(键 `relay:<上级卡号>:<本地卡的最后事件序号>`)。写日志前过主审权关口。
- `octoscode olp relay watch --log <目录> [--notify <命令>] [--auto-ack] [--once] [--interval 秒]
  [--state 文件]`,`--notify` 与 `--auto-ack` 至少给一个。每轮:
  - 有 `held` 的本地卡:通知一次(`OLP_NOTIFY_KIND=held`,`OLP_NOTIFY_CARDS=<上级卡号>`);
  - 上级卡 `ready`:带 `--auto-ack` 时执行 `relay deliver <上级卡号> --ack`(交付选项原样传下去);
    退出码 5 或 75 下一轮再试,其他失败通知一次(`failed`)。不带时通知一次(`ready`)。
  - 说过的记在 `--state`(默认 `<日志目录>.relay-watch.json`);情况不再成立就忘掉,再出现时再说。
  - 通知命令同 `remote watch --notify`:`sh -c`,短句从 stdin,30 秒,失败下一轮再试。
- `octoscode olp relay init <裸仓库> --board <日志目录> --from <上级仓库地址> [--base main]
  [--ssh-command <命令>]`:先做 `olp repo init`,再加远程 `up`,只取 `refs/heads/<base>`,不取标签,
  HEAD 指向 `<base>`。下级的仓库因此不带上级的 `task/*`,本地卡号从 1 开始不会撞名。
- 压缩日志(`olp log compact`):属于某张上级卡、且该上级卡在它最后一条事件之后没有交付过的本地卡
  不归档;超过保留窗口的旧 `relayed` 事件每张上级卡只留最新一条在基线里(更早的交付记录归档
  保留在 `Log::history` 中)。
- 集群级心跳:`olp unit heartbeat … --cluster <本集群的日志目录> [--duty-project <项目>]` 在心跳里加
  `cluster: {units, dispatchable, upper_cards, local_cards[, host]}`——本机登记表里的单元数与可派数、
  在手的上级卡数(有本地卡没采认、或可以交付而没交付的)、未了结的本地卡数;给了 `--duty-project`
  时 `host` 是那个项目的主审权锁是否有人持有。`--duty-project` 不能单独给。
  hub 收心跳时只留这四个数(上限 100000)和 `host`(布尔)。判定:`dispatchable` 为 0 或 `host` 为
  `false` 时这台单元是"降级",原因写明,`card dispatch` 因此拒绝;没有 `host` 不判。`unit status`
  的文字与 JSON 都带这一段。
- 派给下级集群的卡不指定内部分工(operator 2026-12-04):单元的心跳带 `cluster` 时,`card dispatch`
  拒绝 `--impl` 与 `--review`(`--skip-health` 时不查心跳,也就不查这一条)。
- 署名带集群:`who` 增加可选的 `cluster`。来源是环境变量 `OLP_ACTOR_CLUSTER`,或单元配置里的
  `cluster = <名字>`(写的人自己没说时用它)。请求里的词是 `who=<kind>[,<agent>[,<model>[,<cluster>]]]`,
  中间的空项保留位置;多于四项不认。`olp log metrics --by cluster` 按一张卡的事件里第一个
  `who.cluster` 分组,没有的归到 `-`。它是自报的记录,不是权限。

## Boundaries

### Allowed Changes
- src/olp/relay.rs、src/olp/dispatch.rs、src/olp/compact.rs、src/olp/unit.rs、src/olp/outer.rs、
  src/olp/who.rs、src/olp/client.rs、src/olp/metrics.rs、src/olp/symptom.rs、src/olp/mod.rs、src/cmd/olp.rs
- tests/olp_relay.rs、tests/olp_unit.rs、tests/olp_log_compact.rs
- docs/OLP_CLI.md、docs/OLP_FEDERATION.md、skills/octoloop/AGENTS.md
- specs/task-olp-relay.spec.md

### Forbidden
- 上级不读下级的日志;下级不能给上级派卡。
- 交付不强推、不压缩提交、不碰裸仓库和别人未提交的改动。

## Out of Scope

- 上级对提问的答复通知下级的主持(答复不经过收件箱)。
- 本地卡的复验方署名进回执。
- 上级打回时自动重开本地卡:打回哪几张由主持判断。
- 两层以上的嵌套。
- 在真实的跨城网络上验证;`olp repo promote` 推 GitHub。

## Completion Criteria

Scenario: 上级的一张卡拆成两张本地卡,采认后合成上级的一条分支并回执(critical)
  Tags: critical
  Test: an_upper_card_is_split_delivered_as_one_branch_and_answered
  Given 上级的日志与仓库(有 main 和它自己的旧 task/1),给 city-b 的卡是 #2;relay init 建的下级仓库;下级主持与单元 b1 各一个工作克隆
  When 主持在 #2 下开两张本地卡(重复开一次),另派一张不属于上级卡的;b1 各推一条分支、报用量、回执;主持逐张采认;交付并回执;上级打回后主持打回本地卡 #1,b1 返工,值守带 --auto-ack 跑
  Then 下级仓库只有 main;重复开卡不新增;没全部采认时交付被拒并说明还在办哪几张;交付后上级的 task/2 含两张卡的文件与各自的提交(未压缩)和合并提交,上级没有多出别的分支;上级日志里 #2 有一次推送登记、两条用量、一条回执(写明两张本地卡、单元、回执者、分支),回执的 who 带 cluster,指标能按集群分组;下级日志记了 relayed,同一批卡再交付被拒;返工采认前值守不动,之后自动交付,上级分支在原处前进,只转报新的用量,再跑一轮没有动作

Scenario: 值守在上级卡可以交付时通知一次,本地卡办不了时请主持判断
  Test: the_relay_watcher_tells_the_host_once
  Given 上级卡 #2 下的两张本地卡,一条把种类、卡号与短句记到文件的通知命令
  When 不给 --notify 也不给 --auto-ack;本地卡 #1 回执 blocked 后跑两轮;主持作废 #1,#2 回执后、采认后各跑;没有任何本地卡推过分支时交付并回执
  Then 两个都不给是用法错误;blocked 只通知一次(held),状态里 held 是 #1;作废的不算,采认后通知一次可以交付(ready)且带交付命令;没有分支时不推送,回执写明没有代码交付;卡号不合法、缺卡号、没有的动作退出码 2

Scenario: 属于上级卡的本地卡在交付之前不归档
  Test: local_cards_of_an_upper_card_stay_until_it_is_delivered
  Given 上级卡 #5 下两张已了结的本地卡
  When 以 --keep-days 0 --keep 0 压缩;不带 --ack 交付后再压缩
  Then 交付前一张都不归档;交付后两张都归档,relayed 事件留在日志里

Scenario: 下级集群的 hub 以集群的身份上报,没有可派的本地单元或主持不在时上级不派卡(critical)
  Tags: critical
  Test: a_lower_cluster_reports_itself_and_is_judged_as_a_whole
  Given 上级登记了 city-b;下级的日志里一张自己的卡、一张上级卡 #7 下的本地卡,下级还没有登记单元
  When 下级带 --cluster 发心跳;下级登记一台正常的单元后再发;带 --duty-project 指向没人持锁的项目;上级派一张带 --impl 与 --review 的卡、再派一张不带的;心跳里的 cluster 带超大的数与多余的字段
  Then 心跳里是 0 台单元、0 台可派、1 张上级卡、2 张本地卡,上级判为降级并说明没有可派的本地单元,check 不通过;有一台可派后是正常,status 显示集群的情况;没人持锁时 host 为 false,上级判为降级并说明主持不在,host 为 true 时正常;带分工的卡被拒并说明是下级集群,不带的派出;存下的只有四个数(封顶)和布尔的 host;--duty-project 单独给退出码 2

Scenario: 请求里的词能还原,不合法的当没说
  Test: a_request_word_round_trips_and_a_bad_one_claims_nothing
  Given 单元请求的第一个词
  When 解析带集群的词(中间两项为空)、多于四项的词
  Then 人加集群能还原出 kind 与 cluster;多于四项不认

Scenario: 两张本地卡用量数值相同时经单次 usage-batch 全部转报,重试不重复
  Test: relay_deliver_batches_identical_usage_and_retries_without_duplicating
  Given 上级卡 #2 下的两张已采认本地卡,各自上报完全相同的用量(100 token)
  When 首次 relay deliver --ack 在 ack 阶段临时失败(退出码 5),随后重试一次
  Then 仅发起一次 usage-batch 请求,上级日志记下两条独立用量(合计 200 token,键不同);重试成功且不产生重复用量

Scenario: 上级 hub 版本较旧不支持 usage-batch 时,relay deliver 自动降级逐条上报且只探测一次 --key
  Test: relay_deliver_usage_batch_falls_back_cleanly_on_older_hub
  Given 一个拒收 usage-batch 与带键 usage 的旧版上级 hub
  When 下级对两张已采认本地卡执行 relay deliver --ack
  Then 尝试一次 usage-batch、只探测一次带键 usage 后退回无键逐条上报,stderr 给出降级提醒,两条用量均送达

# OctoLoop 统一命令面

> 2026-11-14 定稿。第一步(本版):`octoscode olp …` 调用打包进二进制的现有脚本,
> 参数、输出、退出码不变;之后逐批把实现换成 Rust,命令面不再变。参考了 #634
> (`octoscode olp init/watch/board-append/evo …`)。

## 1. 规则

1. **一个入口**:`octoscode olp <组> <动作> [参数…]`。不再要求用户或 agent 知道
   `scripts/` 在哪。
2. **按对象分组**,不按机器分组。同一个对象在 hub 和单元两侧的动作放在同一组里,帮助
   信息写明在哪一侧运行。
3. **参数、输出、退出码与现有脚本一致**。迁移只换入口,不换语义;现有契约测试改为调用新
   命令后断言不变。
4. **组名和动作名是英文小写单词**,与黑板、协议里已有的词对应(board、unit、card…)。
5. **不暴露库文件**:`olp-preflight.sh`、`olp-hub-guard.sh`、`olp-evo-lib.py`、
   `olp-cli-lib.py` 是被别的工具加载的,没有命令。`olp-cross-check-diagnostic.sh` 是 Windows 构建诊断,与 OLP
   无关,不纳入。`olp-mcp-server.py` 是已归档的原型(实现已在 `octoscode olp-mcp-serve`)。
6. **旧入口保留一段时间**:`scripts/olp-*` 照常可用;`octoscode outer-duty`、
   `octoscode olp-mcp-serve`、`octoscode olp-runtime-watch` 作为新命令的别名保留。

## 1b. 给 agent 的四条约定

命令清单由 CLI 自己提供,文档只维护这四条:

- 不确定用哪条命令时,执行 `octoscode olp commands --json` 查当前版本的命令目录。按
  `summary` 选命令,用 `route` 给出的正式写法。
- 已经知道命令时,执行 `octoscode olp <组> <动作> --help` 看用法和示例;要用程序取字段
  时执行 `octoscode olp <组> <动作> --help --json`。
- 参数取值取决于当前环境时,先用对应的查询命令拿到可选值,例如
  `octoscode olp unit status --json`。
- 查帮助不会执行命令。要执行就写 `octoscode olp <组> <动作> [参数]`;单独传 `--json`
  时该选项由命令自己处理,命令仍会执行。

目录里每条命令的字段:

| 字段 | 含义 |
|---|---|
| `route` | 正式写法,如 `octoscode olp card dispatch` |
| `summary` | 一句话说明 |
| `subcommands` | `true`:下一个词是工具自己的子命令,用它的 `--help` 查 |
| `runs_on` | 在哪一侧运行:`hub`、`unit`、`any`;`internal` 是 git 或 ssh 强制命令调用的,不手工执行 |
| `writes` | 是否改动数据;`false` 的命令可以放心试 |
| `needs_lease` | 是否需要主审权租约(没有时退出码 6) |
| `implementation` | `script`(打包的脚本)或 `rust` |
| `help` | 查这条命令帮助的写法 |

`writes`、`needs_lease` 为 `null` 表示这里没有记录(取决于子命令,或尚未核实),以该命令
自己的 `--help` 为准,不要当成 `false`。参数的用法提示(`args`)和可选值的查询命令
(`values_from`)随命令迁到 Rust 逐条补上,现在还没有。

事件日志(JSON Lines,`specs/task-olp-event-log.spec.md`):`octoscode olp board import <板.md>
--to <目录>` 把 Markdown 黑板一次性导入成事件日志;`board inbox <路径>` 的路径是目录时读
事件日志,结论与原板相同。日志不手工编辑,写入走命令(`specs/task-olp-card-writes.spec.md`):
`card open`(立卡,分配卡号)、`card ack`(内环回执)、`card accept` / `return` / `void` /
`snooze`(外环判词),都带 `--log <目录>`;`board render <目录>` 把日志输出成只读的 Markdown。
单元经 ssh 强制命令 `remote serve-log --unit <单元号> --log <目录>` 访问日志
(`specs/task-olp-unit-serve.spec.md`):只能对派给自己的卡回执(`ack`)、报进度节点
(`progress`)、单条或批量报用量(`usage` / `usage-batch`),只能读到自己的卡的事件(`events`)。单元上的命令(`specs/task-olp-unit-client.spec.md`):
`unit.conf` 里写了 `store = log` 时,`remote ack`、`remote mirror` 走这条通道,另有
`remote progress <N> claimed | review <轮次> | rework <轮次>`;没写时一切照旧。
`card ack` 与(事件日志通道下的)`remote ack` 支持可选的 `--fail-on-blocked`(或环境变量
`OLP_FAIL_ON_BLOCKED=1`):默认行为不变(成功写完退出 0);启用后仅当回执结果为 `blocked` 且已成功
写入时,在 stderr 提示 `已记录 blocked 回执(退出码 10)` 并返回退出码 10(`done`/`wontdo` 仍为 0,
其余失败退出码 1/2/3/4/75 不变)。
办卡的一方还可以用 `remote usage <N> [--in <输入 token>] [--out <输出 token>] [--cost <美元>] [--seconds <秒>] [--model <模型>] [--key <键>]`
自报这张卡的用量(`specs/task-olp-log-usage.spec.md`):知道才报,不要估;同一张卡可报多次,指标相加;带 `--key` 时相同数值在不同键下分别记录、同键重发幂等。
回执的键在一轮之内去重:外环打回之后,同样的结果、同样的说明是新的一次回执,不当成重发。
一个键只代表一件事:已用于别的卡或别的种类的键被拒收,不会悄悄当成"已记录"。
到 hub 的每个 ssh 请求有总时限(`OLP_SSH_TIMEOUT` 秒,默认 60):连上以后卡住的,到时限算没有连上,
命令退出码 75,原样重跑即可。
派卡与唤醒(`specs/task-olp-delivery-wake.spec.md`):`card open --unit U --pane <窗格>` 写进日志
就是送达;单元用 `remote inbox [<窗格>]` 看还没领取的卡(`body` 是卡的全文,`next` 是接下来的
领取与回执命令),用 `remote progress <N> claimed` 领取。`remote watch <窗格>` 是单元上的值守(不是 agent):有新卡且 agent 空闲时往窗格发一句
固定短句"有新派卡,请执行:octoscode olp remote inbox <窗格>,再按输出里的 next 领取、办理、回执",
不带卡的内容。窗格里是 herdr 跟不上的 agent(如 Kimi Code:一开始工作就改掉进程标题)时加 `--typed`:herdr 不肯发话而窗格没被挡住时,值守自己把短句敲进去,看到屏幕回显才按回车,那一行离开输入框才算送达。发话后 agent 开始工作才算提醒过;没接住的隔 `--retry` 秒再发一次,连续两次没接住就
不再追发。窗格被对话框或审批挡住(herdr 报 `blocked`)时不往里打字;持续接不了卡就向 hub
上报 `progress <N> undelivered`,外环的 `olp inbox` 会把这张卡列出来并写明"送达失败"。
已领取的卡 `--follow-up` 秒(默认 900)没有新事件、窗格又空闲时,说明主持停在了半路:值守发一句
"已领取的卡 #N 还没有回执,而这个窗格已经空闲:请接着办理…",同一张卡在没有新事件期间最多发两次,
之后由 hub 的停滞判定(`board stall`)接手。`remote inbox` 的输出里 `held` 列出这些已领取未回执的卡。
`remote inbox` 带窗格时只给派到这个窗格的卡;不带窗格时给本单元全部的卡,包括派卡时没有指定窗格的
(主持是人时用这个)。被外环打回的卡在 `held` 里带 `returned`(打回的说明);值守看到它,不等
`--follow-up`,窗格一空闲就发一句只带编号的短句请它返工。
`remote watch … --notify <命令>`:有新派卡、卡被打回、已领取的卡静默过久时各执行一次这条命令,短句从
stdin 给它(`OLP_NOTIFY_KIND` 是 `new`/`returned`/`quiet`,`OLP_NOTIFY_CARDS` 是卡号),用什么通知由
命令决定。带 `--notify` 时可以不给窗格:`remote watch --notify <命令>` 只通知、不往任何窗格发话。
内环用 `ask_outer` 提问时,提问服务(`olp ask mcp`)在 `store = log` 的单元上自动运行
`remote question ask|answer|timeout <提问id>`,把提问和它的结局记进 hub 的日志:外环值守看到
`asked` 事件就叫醒外环,外环用 `olp ask list|show|answer <单元>` 作答。

迁到 Rust 的命令(`src/olp/`):`board inbox`。迁过去的命令不再经过打包的脚本;
`OCTOSCODE_OLP_LEGACY=1` 让它改跑原脚本,保留一个版本作退路。

## 2. 命令一览

### 2.1 起步

| 新命令 | 现在的入口 | 在哪运行 |
|---|---|---|
| `olp init [目录]` | Rust(`src/olp/init.rs`),原 `scripts/olp-init.sh` | 任意 |
| `olp skill install [--to F \| --print \| --home-only] [--force]` | Rust(`src/olp/init.rs`),原 `scripts/olp-install-skill.sh` | 任意 |
| `olp doctor [--repo R]… [--work W]… [--remote hub] [--json]` | Rust(`src/olp/doctor.rs`),原 `scripts/olp-doctor.py` | 任意 |

### 2.2 黑板(board)——一块黑板文件上的操作

| 新命令 | 现在的入口 | 在哪运行 |
|---|---|---|
| `olp board append [--key K] <板>` | Rust(`src/olp/append.rs`),原 `olp-board-append.sh` | 黑板所在机器 |
| `olp board inbox <板> [--units] [--json] …` | `olp-inbox.py` | hub |
| `olp board archive <板> [--keep N] [--dry-run]` | Rust(`src/olp/archive.rs`),原 `olp-board-archive.py` | hub |
| `olp board watch <板> <token> [--harvest <repo>] …` | Rust(`src/olp/sentinel.rs`),原 `olp-watch-board.sh` | hub |
| `olp board summary --board <板或日志目录> [--repo R] [--json]` | Rust(`src/olp/summary.rs`),原 `olp-summary.py` | hub |
| `olp id alloc …` | Rust(`src/olp/append.rs`),原 `olp-id-alloc.sh` | 任意 |
| `olp board stall <日志目录> [--quiet 秒] [--policy 命令 \| --policy-crate 目录] [--json]` | Rust(`src/olp/stall.rs`) | hub |
| `olp log compact <日志目录> [--keep-days 14] [--keep 10] [--if-over MiB] [--dry-run] [--json]` | Rust(`src/olp/compact.rs`) | hub |
| `olp log history <日志目录> [--card N] [--json]` | Rust(`src/olp/compact.rs`) | hub |
| `olp remote usage <N> [--in N] [--out N] [--cost 美元] [--seconds 秒] [--model M] [--key K]` | Rust(`src/olp/client.rs`) | 单元 |
| `olp log metrics <日志目录> [--since 日期] [--until 日期] [--by unit\|impl\|week\|cluster] [--cards] [--json]` | Rust(`src/olp/metrics.rs`) | hub |
| `olp log symptoms <日志目录> [--window 7] [--min-cards 5] [--now 时刻] [--record] [--json]` | Rust(`src/olp/symptom.rs`) | hub |
| `olp tune list\|set\|revert\|replay\|auto <日志目录> … [--unit 单元]` | Rust(`src/olp/tune.rs`) | hub |

`log compact`(`specs/task-olp-log-compact.spec.md`)让日常命令不必重读已了结的卡:已了结、
最后一条事件早于 `--keep-days` 天、不在最近了结的 `--keep` 张之内、单元已领取、也不是某张
留下的卡的回测对象的卡,全部事件移入归档;旧分段原样搬到 `<日志目录>/archive/`,序号不重排。
归档的卡保留卡号与立卡的键,之后再写它会被拒收;全过程用 `log history --card N` 看。替换前
先核对留下的事件与完整日志读起来一致,不一致不写(退出码 5)。外环值守(`outer watch`)在
在用的日志超过 `OLP_LOG_COMPACT_MIB`(默认 32,0 为关)时自己压缩。

单元自报的用量(`usage` 事件)和外环值守记下的单元状态变化(`unit_state` 事件)也进指标:汇总里有
自报用量一行(几张卡报了、token、费用、耗时),每台单元有一行可派时间(处在正常状态的时间占比)。
命令的输出被读的一方提前关掉(如 `… | head`)时安静结束,退出码 141。
`log metrics`(`specs/task-olp-log-metrics.spec.md`)从完整历史算交付指标:每张卡一行(`--cards`),
时间按事件切成等认领、单元在做、等外环裁决三段,另数打回、阻塞、告警与单元提问;时长给中位数
与 90 分位。只读,是诊断不是考核。外环的裁决(采认、打回、作废、搁置)按写事件的是人、agent
还是工具分开数:事件的 `who` 字段(`specs/task-olp-log-who.spec.md`)由命令上面的进程判断(claude、
codex、kimi、octoscode 的界面是 agent;连着终端又没有 agent 的是人),也可以用 `OLP_ACTOR_KIND`
(`human` / `agent` / `tool` / `none`)、`OLP_ACTOR_AGENT`、`OLP_ACTOR_MODEL` 明说;模型只在明说时记,
说不清的不记。它是自报的记录,不是权限。

`log symptoms` 与 `tune`(`specs/task-olp-log-evolve.spec.md`)把指标接成闭环:一个指标连续两个
窗口都比基线差、且有足够的卡,才是症状,带着说明它的卡;`--record` 记进日志(外环值守每天自己
记一次,并唤醒外环)。`tune` 管随使用调整的阈值——`review_backlog_max`(等外环裁决的卡到这么多
张就不再派新卡,默认不限,`card dispatch --allow-backlog` 放行)与 `follow_up_after`(单元认领后
静默多久提醒主持,默认 900 秒,随收件箱下发给单元值守)——值是日志里最后一条 `tuned` 事件:
`set` 要写原因,`revert` 撤回,`replay` 回放换一个值历史会怎样,`auto --apply` 按症状一次试改
一处,之后派出的卡够数时对冲指标变差就自动撤回、否则保留。外环值守只在 `OLP_TUNE_AUTO=1` 时
自动调;默认关。

`board stall`(`specs/task-olp-stall.spec.md`)回答"是不是所有人都在等":有卡未了结、占着卡的
单元上没有内环在工作、日志 `--quiet` 秒没有新事件,三条都成立才算。有人在工作就不算,做得久
不是问题。静默时逐张卡给出原因、起始事件和谁能推动;同一段沉默最多报三次。`--peek` 只看不记:
输出这次会报的卡,但不算一次运行、不占报告次数(外环值守这样问,次数留给外环自己看的那几次)。
心跳是否算数看它的年龄:标记离线的单元留下的旧心跳不算"有人在工作"。判定可以交给外部策略
(`--policy`,或带 `relax` feature 时的 `--policy-crate`);`--samples` 留下每次的事实与判定,
`--replay <样本文件>` 在这些样本上比较两个判定。见 `docs/OLP_POLICY.md`。
`--quiet` 没给时取 `olp tune` 的 `stall_quiet`(默认 600)。`follow_up_after` 与 `stall_quiet` 可以只给
一台单元设(`olp tune set <日志> stall_quiet 14400 --unit city-b --reason …`;值写 `none` 取消):
单独设了 `stall_quiet` 的单元,它手里的卡按自己的静默时间单独判定,不看别的单元。

### 2.3 卡(card)——派发

| 新命令 | 现在的入口 | 在哪运行 |
|---|---|---|
| `olp card dispatch <单元> --board <板> --title … [--impl A] [--review B,C] [--wake 窗格] …` | Rust(`src/olp/dispatch.rs`),原 `olp-dispatch.py` | hub |
| `olp card dispatch <单元\|auto> --log <目录> --title … [--impl A] [--review B,C] [--avoid 文本]… [--verify-of M] [--policy 命令 \| --policy-crate 目录] [--samples 文件] [--wake 窗格] …` | Rust(`src/olp/dispatch.rs`) | hub |
| `olp card dispatch --replay <样本文件> [--policy 命令 \| --policy-crate 目录]` | Rust(`src/olp/dispatch.rs`):在历史样本上离线对比选单元策略 | hub |

事件日志上的派卡(`specs/task-olp-dispatch-log.spec.md`)在日志锁内依次查:单元健康、卡上的复验方
这台单元跑不跑得了(按心跳里的复验 CLI 与在跑的内环;`--allow-reviewers` 放行)、回测卡不派给
原作者、单元是否还占着卡,然后写入。`--avoid` 写明这张卡不许碰什么,单元在收件箱里看得到。
在 `--log` 模式下,目标单元可写 `auto` 由系统自动挑选可派单元(按内置规则取首个符合条件的单元,
也可用 `--policy` / `OLP_DISPATCH_POLICY` 或带 `relax` feature 时的 `--policy-crate` 交给外部策略,
失败或选中不合条件单元时自动回退到内置规则并在日志锁内复核全部约束;未给 `--key` 时以不含单元号的
`dispatch:auto:<摘要>` 保证重跑幂等;`--board` 模式以及 `--pane`/`--wake` 均拒绝 `auto`)。
`--samples` / `OLP_DISPATCH_SAMPLES` 记录每次 `auto` 选单元的事实与判定(上限 2000 行 JSONL),
`--replay <样本文件>` 在离线样本上对比策略或内置规则的变动(见 `docs/OLP_POLICY.md`)。

### 2.4 单元(unit)——登记、心跳、健康

| 新命令 | 现在的入口 | 在哪运行 |
|---|---|---|
| `olp unit register\|set-state\|status\|check [--expect-nonce N]\|where …` | Rust(`src/olp/unit.rs`),原 `olp-unit.py` 同名子命令 | hub |
| `olp unit receive [--unit U] [--expect-nonce N]` | Rust,原 `olp-unit.py receive`(校验 `sent_at` ≤ 120s 偏差与防重放) | hub(ssh 强制命令) |
| `olp unit heartbeat --unit U [--require …] [--nonce N] [--strict-codex] [--cluster <日志目录> [--duty-project <项目>]]` | Rust,原 `olp-unit.py heartbeat` | 单元 |
| `olp unit panes [--json] [--strict-codex]` | Rust(`src/olp/unit.rs`):只读列出本机 herdr 内环窗格(状态、权限、是否需关注) | 单元 |
| `olp unit host --pane <窗格> \| --label <标签> … -- <主持的启动命令>` | Rust(`src/olp/unithost.rs`,新增):主持的窗格里没有程序时重新启动它并送接班提示 | 单元 |

登记文件与心跳文件的格式不变,hub 换二进制不用重新登记。`OCTOSCODE_OLP_LEGACY=1` 改跑原脚本。
`olp unit panes [--json]` 严格只读(绝不杀死或改动窗格):按 `herdr agent list` 与启动权限检查
汇总本机内环窗格数量(`total`/`working`/`idle`/`done`/`blocked`/`other`)与逐窗格的
`pane`/`kind`/`status`/`permission`/`attention`(`idle`/`done`/`blocked` 或禁用的 `agy` 窗格标为需关注,其中 `agy` 的 `permission` 标为 `disallowed`);0 个窗格也退出 0,参数错误退出 2,`herdr agent list` 失败退出 1。
心跳的 `full` 权限检查同时支持 Pi 执行器(从 `${OLP_PI_LAUNCH_DIR:-~/.octos/outer/pi-launch}/<pid>.json`
读取启动记录,校验 `pi_dir`/`PI_CODING_AGENT_DIR`、生产白名单参数、`--session` 首行 `cwd` 与
`${OLP_PI_AGENT_DIR:-~/.pi/agent}` / 项目 `.pi/` 工具门控,配合 `PI_OK_EXT` / `PI_OK_PKG` 放行)与 Codex 严格模式
(`--strict-codex` 或 `OLP_STRICT_CODEX=1`,按生产严格启动文法支持 `--no-daemon`/`--cd`/任意位置 `resume <uuid>`/`exec`
与白名单 `-c` 键,显式沙箱/审批限制判 `sandboxed`,其余判 `unknown`)。心跳插件巡检名一律带 `plugin:` 前缀,hub 要求必选内置项 `disk`、`full` 与 `agent`/`serve` 齐备,`receive` 在每单元锁内按 `sent_at`(±120s)与 `nonce` 防乱序与重放。
**禁止将 `agy` / `antigravity` / `antigravity-cli` 作为 OctoLoop 内环或复验方**(违反 Google Antigravity
消费级服务条款):心跳排除 `agy`(仅有 `agy` 时巡检失败)、hub 拒收旧节点仅含 `agy` 的心跳、`card dispatch`
拒绝 `--impl`/`--review` 传 `agy`(退出 2)、`remote watch` 在启动和投递前均拒绝向 `agy` 窗格打字。
还没迁移的脚本(派卡、汇总、提问、体检、保活)仍直接调用 `olp-unit.py`,所以脚本暂时保留。

### 2.4b 下级集群(relay)——把上级的一张卡拆成本地卡再交回

| 新命令 | 现在的入口 | 在哪运行 |
|---|---|---|
| `olp relay open <上级卡号> <单元> --log <日志目录> --title <标题> [派卡选项]` | Rust(`src/olp/relay.rs`) | 下级 hub |
| `olp relay status [<上级卡号>] --log <日志目录> [--json]` | Rust(`src/olp/relay.rs`) | 下级 hub |
| `olp relay deliver <上级卡号> --log <日志目录> [--repo <工作克隆>] [--from low] [--to hub] [--base main] [--verified-by 署名] [--ack] [--dry-run]` | Rust(`src/olp/relay.rs`) | 下级 hub |
| `olp relay watch --log <日志目录> [--notify <命令>] [--auto-ack] [--once] [--interval 秒]` | Rust(`src/olp/relay.rs`) | 下级 hub |
| `olp relay init <裸仓库> --board <日志目录> --from <上级仓库地址> [--base main] [--ssh-command <命令>]` | Rust(`src/olp/relay.rs`) | 下级 hub |

一个集群可以整体登记成另一个集群的一台单元(`docs/OLP_FEDERATION.md`,`specs/task-olp-relay.spec.md`)。
下级 hub 的主持用 `relay open` 把上级的卡拆成本地卡:就是一次 `card dispatch`,事件里多记一项
`parent`(上级卡号)。对应关系只在下级的日志里,上级不需要知道。`relay status` 按上级卡列出本地卡
各自到哪一步:本地卡(作废的不算)全部采认即可交付;有回执 `blocked` / `wontdo` 的等主持判断。

`relay deliver` 在一个工作克隆里(远程 `--from` 是下级 hub 的仓库,`--to` 是上级的)把本地卡的
`task/<本地卡号>` 依次合进上级的 `task/<上级卡号>`,不压缩提交,经 `repo push` 推上去——两边的卡号
各管各的,不靠人改分支名。上级已有这条分支(被打回后再交付)时接着它合,所以推送总是快进。带 `--ack`
时再把本地卡的用量逐条转报到上级的卡上,并回执 `done`,证据由本地卡的回执拼成,写明每张是哪台单元、
谁回执的。交付在下级日志里记一条 `relayed` 事件;同一批本地卡不交付两次,上级打回后本地卡有了新动静
(打回、重做、新卡)才能再交付。没有本地卡推过分支时只回执,不推分支。合并冲突时撤销合并、退出码 1。
压缩日志(`log compact`)不归档还没交付的本地卡。

`relay watch` 是值守:上级卡可以交付时通知主持一次(`--notify`,短句从 stdin,`OLP_NOTIFY_KIND=ready`,
`OLP_NOTIFY_CARDS` 是上级卡号),本地卡回执了 `blocked` / `wontdo` 时通知一次(`held`);带 `--auto-ack`
时可以交付就直接交付并回执,失败时通知(`failed`)。`relay init` 建下级 hub 的仓库:同 `repo init`,
另加远程 `up`,只跟上级的 `--base` 分支,不带上级的 `task/*`。

下级 hub 的心跳带 `--cluster <本集群的日志目录>` 时另报集群的情况:几台本地单元、几台可派、在手几张
上级卡和本地卡;给了 `--duty-project` 时再报主审权锁有没有人持有。上级的 `unit status` 显示这些,
派卡检查据此拒绝:没有可派的本地单元、或主持不在时不派。派给这样的单元的卡不能带 `--impl` / `--review`
(内部分工由下级的主持定)。下级的单元配置里写 `cluster = <名字>`(或环境变量 `OLP_ACTOR_CLUSTER`)后,
它写到上级日志的事件在 `who` 里带 `cluster`,`log metrics --by cluster` 按它分组。

### 2.5 远程写板(remote)——单元写 hub 的黑板

| 新命令 | 现在的入口 | 在哪运行 |
|---|---|---|
| `olp remote append\|ack\|flush\|queue\|mirror …` | Rust(`src/olp/mdremote.rs`),原 `olp-board-remote.py` 同名子命令 | 单元 |
| `olp remote serve --unit U --board <板>` | Rust(`src/olp/mdremote.rs`),原 `olp-board-remote.py serve` | hub(ssh 强制命令) |

### 2.6 本地仓库与本地 PR(repo)

| 新命令 | 现在的入口 | 在哪运行 |
|---|---|---|
| `olp repo init <裸仓库> --board <板>` | Rust(`src/olp/repo.rs`),原 `olp-git-hub.py init` | hub |
| `olp repo serve --unit U --repo R` | Rust(`src/olp/repo.rs`),原 `olp-git-hub.py serve` | hub(ssh 强制命令) |
| `olp repo connect-local --unit U --repo R` | Rust(`src/olp/repo.rs`),原 `olp-git-hub.py connect-local` | 单元(单机部署) |
| `olp repo push <N> --verified-by S [--force]` | Rust(`src/olp/localpr.rs`),原 `olp-task-push.sh` | 单元 |
| `olp repo status --repo R --board <板>` | Rust(`src/olp/localpr.rs`),原 `olp-local-pr.py status` | hub |
| `olp repo promote <N> --repo R --board <板>` | Rust(`src/olp/localpr.rs`),原 `olp-local-pr.py promote` | hub |
| (内部)`olp repo hook …`、`olp repo local-pack …` | `olp-git-hub.py hook / local-pack` | 由 git 调用 |

### 2.7 提问(ask)

| 新命令 | 现在的入口 | 在哪运行 |
|---|---|---|
| `olp ask list\|show\|answer <单元> [id]` | Rust(`src/olp/answer.rs`),原 `olp-answer.py` 同名子命令 | hub |
| `olp ask serve` | Rust,原 `olp-answer.py serve` | 单元(ssh 强制命令) |
| `olp ask mcp` | `octoscode olp-mcp-serve` | 单元(MCP 服务) |

### 2.8 守护(guard)——单元上的负哨

| 新命令 | 现在的入口 | 在哪运行 |
|---|---|---|
| `olp guard watch …` | `octoscode olp-runtime-watch` | 单元 |
| `olp guard forward [--include K] [--only K]` | Rust(`src/olp/forward.rs`),原 `olp-alert-forward.py` | 单元 |

`guard forward` 按单元的配置选通道:`store = log` 时告警经 `remote serve-log` 的 `alert` 请求记成
日志里的 `alert` 事件(指向本单元的卡时挂在卡上:外环值守会为它叫醒外环,`olp inbox <日志>` 与进展汇总在卡未了结期间列出它);hub 连不上的留在进程里,
守护的下一条记录到来时(以及输入结束时)按顺序补发,不必等新的告警。没写 `store = log` 时照旧往 Markdown 黑板追加一行。

### 2.9 保活(keepalive)——按平台自动选 launchd 或 systemd

| 新命令 | 现在的入口 | 在哪运行 |
|---|---|---|
| `olp keepalive doctor\|heartbeat\|install\|uninstall\|list\|render …` | Rust(`src/olp/keepalive.rs`);原 macOS:`olp-launchd.py`,Linux:`olp-systemd.py` | 单元(hub 也可) |

### 2.10 主审权锁(duty)

| 新命令 | 现在的入口 | 在哪运行 |
|---|---|---|
| `olp duty hold\|check\|lease …` | `octoscode outer-duty` | hub |
| `olp outer supervise\|resume\|install …` | Rust(`src/olp/outer.rs`),原 `olp-outer.py` | hub(外环所在机器) |
| `olp outer watch <日志目录> --pane <窗格> \| --label <工作区标签> [--once]` | Rust(`src/olp/outerwatch.rs`) | hub(外环所在机器) |

`olp outer supervise` 的留言(已自动重启、重启已暂停、接班提示未送达):`--board` 是 Markdown 黑板
时追加一行;是事件日志目录时写成一条 `note` 事件,`olp board render` 与 `olp outer resume` 都会
显示。接班提示打进窗格后要看到 agent 开始办才算送到;没看到且 agent 空闲时补按回车,最多四次。
重启成功后它还把带 `hold` 的整条命令登记成窗格的 herdr 恢复命令,herdr 重启后回来的仍是持锁的
外环;外环以 `env -u HERDR_ENV …` 启动,agent 自带的 herdr 集成在这个窗格里不生效(`docs/OLP_KEEPALIVE.md` §4a)。

外环值守(`specs/task-olp-outer-watch.spec.md`)是"收件箱 + 唤醒"往上的那一半:日志里出现等外环处理
的事件(单元的回执、推送登记、提问、送达失败)或集群整体静默时,在外环的 agent 空闲时往它的窗格
发一句固定短句,指向 `olp inbox` 与 `olp board stall`。短句不带内容;外环不轮询。
静默由值守用 `board stall --peek` 询问,不占报告次数;外环窗格忙多久都不会把次数耗掉。同一段沉默
值守说一次;外环一直没去看的话,隔一个 `--quiet`(至少 60 秒)再说,最多三次。
值守不由外环自己启动:`olp outer install` 在 `--board` 是事件日志时另注册一个常驻任务
`<name>-watch`,每分钟按工作区标签找到外环的窗格跑一轮。外环死了它照常跑,接班的外环不用再启动。

### 2.11 进化环(evo)

| 新命令 | 现在的入口 | 在哪运行 |
|---|---|---|
| `olp evo harvest <repo> [--dry-run]` | Rust(`src/olp/evoharvest.rs`),原 `olp-evo-harvest.sh` | hub |
| `olp evo retro <repo> [--dry-run]` | Rust(`src/olp/evoretro.rs`),原 `olp-evo-retro.sh` | hub |
| `olp evo metrics <repo> …` | Rust(`src/olp/evometrics.rs`),原 `olp-evo-metrics.sh` | hub |
| `olp evo index <repo>` | Rust(`src/olp/evo.rs`),原 `olp-evo-index.sh` | hub |
| `olp evo skeleton <FLAW-NNN.md> [--out F]` | Rust(`src/olp/evo.rs`),原 `olp-evo-spec-skeleton.sh` | hub |

### 2.12 行为证据互审(review)

| 新命令 | 现在的入口 | 在哪运行 |
|---|---|---|
| `olp review init\|freeze\|challenge\|cross\|status\|classify …` | Rust(`src/olp/reviewevidence.rs`、`reviewclassify.rs`),原 `olp-review-evidence.py` | 任意 |
| `olp review cargo …` | Rust(`src/olp/reviewcargo.rs`),原 `olp-review-evidence-cargo.py` | 任意 |
| `olp review monitor …` | Rust(`src/olp/reviewmonitor.rs`),原 `olp-review-monitor.py` | 任意 |

### 2.13 只读全景监控台(dashboard)

| 新命令 | 现在的入口 | 在哪运行 |
|---|---|---|
| `olp dashboard --log <目录> [--units-dir <目录>] [--bind <host:port>] [--interval <秒>] [--stale-after <秒>] [--duty-project <目录>] [--outer-agent <名称>] [--auth <user:pass>]` | Rust(`src/olp/dashboard.rs`),零额外依赖纯 tokio HTTP/1.1 + SSE | hub |

- **严格只读**:直接无锁读事件日志与单元登记/心跳文件,绝不写入 `--log`、`--units-dir`、任何锁文件,也不调用 `herdr`。
- **大外环主控识别**:按优先级解析主控 Agent(`outer-duty` HELD 持锁者 → `--outer-agent` / `OLP_OUTER_AGENT` → 最近外环事件 `actor` → `未识别`),并在快照 `outer` 与拓扑 Tier-1 / 顶栏突出展示。
- **路由**:`GET /`(内置面板 HTML)、`GET /api/snapshot`(完整 JSON 快照)、`GET /api/stream`(SSE 实时推送 `event: snapshot` + 每 15 秒 `: ping`)。
- **鉴权**:`--auth <user:pass>` 或环境变量 `OLP_DASHBOARD_AUTH` 启用 HTTP Basic Auth(覆盖所有路由,未通过返回 `401` + `WWW-Authenticate: Basic realm="OctoLoop"`);绑定非回环地址且未配鉴权时在 stderr 给出告警。
- **端口**:默认 `127.0.0.1:7788`,支持 `:0` / `127.0.0.1:0` 随机端口,启动后向 stdout 输出实际 `http://<addr>/`。

## 3. 写进系统里的命令

git 钩子、单元工作仓库的 receivepack/uploadpack、保活任务、ssh 强制命令里写着一条
以后才执行的命令。它们一律写 `<octoscode 绝对路径> olp …`:升级 octoscode 后自动
用新版本,不必重装。写绝对路径是因为这些地方的 PATH 很短(sshd、git 钩子、launchd)。

- `olp repo init` 写钩子 `exec <octoscode> olp repo hook <名字>`;`olp repo
  connect-local` 写 `<octoscode> olp repo local-pack …`;`olp keepalive heartbeat`
  写 `<octoscode> olp unit heartbeat … | …`。PATH 上的 `octoscode` 与正在运行的是同一个
  文件时写 PATH 上的名字(包管理器的链接比它背后带版本号的文件稳定)。
- 直接运行 `scripts/olp-*` 时照旧写仓库里脚本的路径,它随 `git pull` 更新。
  `olp keepalive heartbeat --scripts <目录>` 明确要求用该目录的脚本。
- **ssh 强制命令**由人写进 `authorized_keys`,写成
  `command="/path/bin/octoscode olp unit receive --unit m07",no-pty,no-port-forwarding …`
  (`command -v octoscode` 查路径)。
- **派卡唤醒**里写 `octoscode olp remote mirror`,备用仓库里的脚本。
- **`olp doctor`** 还检查:单元工作仓库的 hub 远程是否照抄了 hub 上的本地路径(fail);
  本机还在跑已被替换的 octoscode / octos / herdr 的进程(warn,升级后要重启);hub 上
  旧格式的单元心跳(warn,到单元上重装心跳任务)。
- **`olp doctor`** 检查以上各处:调用 octoscode 绝对路径或仓库脚本为 ok;固定在某一版本
  的工具目录(旧版本这样写)或按 PATH 找 octoscode 为 warn;路径已不存在、钩子缺失为
  fail(退出码 1)。warn 与 fail 都附修复命令。

## 4. 已定的选择

- 按对象分组;最常用的三个另有顶层别名:`olp dispatch` = `olp card dispatch`,
  `olp inbox` = `olp board inbox`,`olp summary` = `olp board summary`。
- 单元写 hub 黑板的命令独立成 `remote` 组,不和 hub 本机的 `board append` 混在一起。
- 保活只有一个 `keepalive` 组:macOS 走 launchd,Linux 走 systemd,其他平台报错。
- `review` 纳入命令面;它的实现最后一批才换成 Rust。

## 5. 怎么运行(第一步)

二进制里打包了全部 `scripts/olp-*`、skill 正文,以及 skill 与上岗卡引用到的全部文档
(上岗卡、BOOT、协议、集群与单机文档等,`docs/` 下 18 份;某份文档提到的 `docs/*.md`
没打包时单元测试失败)。第一次运行时把它们解到
`~/.octos/outer/olp-bundle/<内容哈希>/`(环境变量 `OCTOSCODE_OLP_BUNDLE` 可改根目录),
之后复用;同一版本的二进制总是同一个目录,不同版本互不覆盖。脚本之间的相对关系(同目录
的写板助手、hub 守卫、`../docs/` 上岗卡、`../skills/` 正文)和在仓库里一样。

- 脚本拿到环境变量 `OCTOSCODE_BIN`(正在运行的 octoscode),据此写 §3 的命令。
- `olp-bundle/current` 链接指向最近一次运行的版本的目录;`olp skill install` 把它记进
  `~/.octos/outer/octoscode-home`,skill 读规程正文时总是读到最新版。
- `.py` 用 `python3` 运行(`OCTOSCODE_PYTHON` 可改),`.sh` 用 `bash`(`OCTOSCODE_BASH`
  可改)。Unix 上直接替换为脚本进程,标准输入输出、信号、退出码原样传递。
- `olp guard watch`、`olp ask mcp`、`olp duty …` 本来就是 Rust 实现,直接调用,不经
  脚本。
- `octoscode olp`、`octoscode olp help`、`octoscode olp <组>` 列出命令;
  `octoscode olp <组> <动作> --help` 显示该工具自己的帮助。

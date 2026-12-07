spec: task
name: "多机部署:单元登记、心跳与健康状态(派卡前检查)"
id: task-olp-unit-registry
status: implemented
tags: [olp, cluster, unit, health]
estimate: 1d
---

## Intent

集群方案里大外环在 hub 上给十台 Mac mini(单元)派卡。现有脚本没有"机器"的概念:hub 不
知道有哪些单元、哪台机器是哪个单元、它现在是否活着、能不能接卡。本任务提供单元登记(编
组)、单元侧心跳与巡检、hub 侧的状态判定,以及派卡前的检查命令。

设备(D600)的租约与恢复是项目专用的,不在本任务内;它们通过扩展检查目录接进心跳。

## Decisions

- 工具:`octoscode olp unit`(Rust,`src/olp/unit.rs`,2026-11-23 起;此前是 `scripts/olp-unit.py`,
  文件格式、输出、退出码不变,`OCTOSCODE_OLP_LEGACY=1` 改跑原脚本),子命令
  `register`、`set-state`、`receive`、`status`、`check`(hub)与 `heartbeat`、`panes`(单元)。
- 登记文件 `${OLP_UNITS_DIR:-~/.octos/outer/units}/registry.tsv`,每行七列:单元号、主机
  名、网卡地址、主机密钥指纹、序列号、enabled、备注。写入在 `registry.tsv.lock` 的 flock
  下、经临时文件原子替换。
- 编组规则:单元号 `^[a-z][a-z0-9-]{0,31}$`(约定 `m01`…);主机名取第一个标签并转小写;
  网卡地址规范成小写冒号分隔。主机名、网卡地址、主机密钥指纹(非空时)在登记文件里各自
  唯一,冲突的登记被拒绝且不改文件。重新登记同一个单元是更新,保留人工标记的离线状态。
- 心跳:`heartbeat --unit <U>` 只做本机巡检并把一条 JSON 打印到 stdout(字段 `v`、
  `unit`、`hostname`、`macs`、`sent_at`、`checks`),不负责传输。传输由调用方的管道完成
  (`… | ssh hub olp-unit.py receive`),所以工具本身不依赖 ssh,可以脱机测试。心跳是状态
  不是日志,hub 不可达时不排队。
- 巡检项:内置 `agent`(herdr 里至少有一个内环,任何一种:octoscode、Claude Code、
  Codex;以 `herdr agent list` 为准,`OLP_HERDR` 可指定 herdr)、`serve`(有 `octos serve`
  进程,只适用于 octos 内环)与 `disk`(HOME 所在磁盘空闲比例 ≥ `--disk-min-free`,默认
  10%)、`full`(免沙箱启动),由 `--require` 选择,默认 `agent,disk,full`。hub 的状态判定对非集群单元要求心跳里
  必须同时带内置的 `disk`、`full` 以及 `agent` 或 `serve`,缺任一项判 `degraded`(`巡检缺项:…`);对下级集群心跳(`--cluster`,本身不跑本地内环)仅要求 `disk`,其内环容量由 `cluster.dispatchable > 0` 与 `cluster.host` 门控。按进程名找 Claude Code、Codex 不可靠——
  开发机上常有别的 claude/codex 进程(外环自己、Codex 的后台服务)——所以以 herdr 报告的
  窗格为准。心跳带 `agents`(每项只有 kind、status、pane);`receive` 只保留三个字段都是
  短的纯 token 的项。扩展检查为
  `${OLP_UNIT_CHECKS_DIR:-~/.octos/outer/unit-checks.d}` 下的可执行文件,退出 0 为通过,
  stdout 第一行为说明,10 秒超时,落盘名一律加 `plugin:` 前缀防止冒充内置项。集群方案里"循环是否暂停、双哨是否在位、fallbacks 是否已
  快照"这几项要读会话内的权威状态面,脚本读不到,留给扩展检查,本任务不实现。
- 启动权限:心跳带 `permission` 与 `backends`。读进程表(`ps -axo pid=,command=`),只算
  argv[0] 的文件名是 `octos` 或 `octos-<后缀>` 且 argv[1] 是 `serve` 的进程——TUI 把同样的
  字样放在一个参数里,不算后端。每个后端只取 `--danger-full-access` 与 `--solo` 两个开关,
  命令行的其余部分不进心跳。只有带 `--solo` 的后端参与权限判定:不带 `--solo` 的 serve
  拿不到权限档,是机器上别的常驻服务,照样列进 `backends`,但不算内环。若 `herdr` 读取失败,
  `permission` 一律为 `unknown`(即使存在满权限 octos 后端);若 `claude`/`codex`/`kimi`/`pi` 内环
  上报空 `pane`,同样 fail-closed 判 `unknown`。Claude Code 与 Codex 内环的启动参数取自 `herdr pane
  process-info`(窗格前台进程的 argv):Claude Code 的 `--dangerously-skip-permissions`、
  `--permission-mode bypassPermissions`,Codex 默认的
  `--dangerously-bypass-approvals-and-sandbox`、`--yolo`(若同时带冲突的 `-s`/`--sandbox`/`-a`/`--ask-for-approval`/`-p`/`--profile`/`--full-auto` 一律判为 `unknown`)、`--sandbox danger-full-access`;带 `--strict-codex` 或 `OLP_STRICT_CODEX=1` 时按生产严格启动文法判定:显式沙箱/审批限制(`--full-auto`、`--approve-for-me`、非 `danger-full-access` 的 `-s`/`--sandbox`/`-c sandbox_mode=`、非 `never` 的 `-a`/`--ask-for-approval`/`-c approval_policy=`)判 `sandboxed`,仅 `argv[0]` 为 `codex`、带 `--dangerously-bypass-approvals-and-sandbox` 且全部参数均属白名单文法(`--no-daemon`、`--no-alt-screen`、`--model`/`-m`、`--cd`/`-C`、白名单 `-c`/`--config` 键 `model_reasoning_effort`/`check_for_update_on_startup`/`mcp_servers.olp.*`/`projects."…".trust_level`、任意位置的 `resume <uuid>` 及 `exec` 输出子参数)时判 `full`,其余一律 `unknown`,
  Kimi Code 的 `-y`、`--yolo`、`--auto`(它没有沙箱,只有审批档;进程常被它自己改名为
  `kimi-code` 且不带参数,那时读不到,按看不出来算),以及 Pi 执行器(`kind: "pi"`,因 Pi 会改写进程标题,改为读取 `${OLP_PI_LAUNCH_DIR:-~/.octos/outer/pi-launch}/<pid>.json` 启动记录并 fail-closed 校验:拒绝符号链接/非常规文件、校验 `record.pid` 与前台进程 `pid` 一致、校验记录 `mtime` 落在 `[proc_start - 2s, proc_start + 60s]` 窗口内防 PID 复用、顶层 `pi_dir` 与 `env.PI_CODING_AGENT_DIR` 均不得非空、显式工具限制参数 `--no-tools`/`-nt`/`--no-builtin-tools`/`--tools*` 判 `sandboxed`、`record.argv` 须以 `pi` 开头且只含白名单选项/标志以及经 `PI_OK_EXT`(默认 `herdr-agent-state.ts`) / `PI_OK_PKG`(默认 `npm:pi-cc-extensions`,按 `@version` 前的包名比对)放行的扩展/包,并递归检查 `--session` 首行 `cwd` 与全局(`${OLP_PI_AGENT_DIR:-~/.pi/agent}`)/项目 `.pi/extensions` 与 `settings.json` 不含未放行扩展/包或 `defaultTools`/`tools`,全部通过才判 `full`,否则 `unknown`)
  算完全访问;明确给了别的模式算沙箱;什么都没给算看不出来(权限可能在它们的配置文件里,
  本工具不读),整机记为 `unknown`。**禁止将 `agy` / `antigravity` / `antigravity-cli` 作为内环**(违反 Google Antigravity 消费级服务条款第 6 条):心跳排除 `agy`(绝不判为 `full` 也不写入 `agents`);若单元仅有 `agy` 无其他可用内环,`agent` 巡检失败并提示 `禁止将 agy 作为内环使用(违反 Antigravity 消费级服务条款);请改用其他内环或 API Key`;若与合法内环(如 `codex`/`pi`)共存则仅上报合法内环;hub 侧 `health()` 对仅含 `agy` 的旧版心跳同样判为 `degraded`(不可派卡)。`permission` 为 `full`(全带完全访问)、`sandboxed`
  (都不带)、`mixed`、`none`(没有内环)、`unknown`(读不到进程表或 herdr,或有看不出来
  的内环)。`receive` 只接受这五个值,其余或
  缺失记为 `unknown`;`backends` 逐项清洗,未知字段丢弃。`status` 的文本与 JSON 都带这一
  项。它是单元自报的告知信息:不参与健康判定,不是安全边界。
- 接收与防重放:`receive [--unit U] [--expect-nonce N]` 从 stdin 读一条心跳(上限 256 KiB),单元必须已登记;带 `--unit` 时心跳自报的单元号必须与它一致;带 `--expect-nonce` 时心跳 `nonce` 必须一致。校验 `sent_at`(UTC `%Y-%m-%dT%H:%M:%SZ`)与 hub 时钟之差不超过 120 秒;在按单元独占锁(`heartbeat/<单元号>.json.lock`)下拒绝乱序或重放(`sent < prev` 或同秒且 `nonce` 为空或重复),清洗字段与 `nonce`(上限 64 字符)后落盘并写入 hub 时钟的 `received_at`。`heartbeat --nonce N` 生成带 nonce 的心跳,`check <U> --expect-nonce N` 核对已落盘心跳的 `nonce`。`ok` 只有 JSON `true` 才算通过。
- 信任模型:信任锚是 ssh——hub 的 `authorized_keys` 给每个单元的密钥配强制命令
  `olp-unit.py receive --unit <U>`,一个单元无法冒充另一个。网卡地址与主机名的核对用来发现
  接错线、换了机器之类的问题,不是安全凭据。主机密钥指纹只登记并保证唯一,供 hub → 单元
  方向固定 known_hosts,本工具不做连接时校验。
- 状态判定(hub):`offline` 人工标记;`stale` 没有心跳或 `received_at` 距今超过
  `--stale-after`(默认 180 秒,即三次心跳);`degraded` 心跳按时但巡检有项不过,或上报的
  主机名不等于登记值,或登记的网卡地址不在上报的地址里;其余为 `healthy`。失联只按 hub 的
  时钟算。
- 派卡前检查:`check <U>` 仅在 `healthy` 时退出 0;否则退出 1 并在 stderr 给出原因。它是
  一个独立命令,不嵌进写板脚本——是否派卡仍由大外环决定。
- 窗格巡检:`panes [--json] [--strict-codex]`(单元侧)严格只读,绝不杀死或修改任何窗格。通过
  `herdr agent list`、`agent_permissions` 与(针对 `octoscode` 窗格的)`serve_permission` 列出每个内环窗格的 `pane`、`kind`、`status`、
  `permission`(`full` / `sandboxed` / `mixed` / `none` / `unknown` / `disallowed`,其中 `agy` 窗格仍列出并标为 `disallowed` 且 `attention: true`)与 `attention`(`status` 为 `idle`、`done`、`blocked` 或内环被禁用时为 `true`),并汇总 `total`、`working`、`idle`、`done`、`blocked`、`other` 计数
  (文本模式输出汇总与制表符分列表,`--json` 输出 `{"summary": {...}, "panes": [...]}`)。0 个窗格也退出 0,参数错误退出 2,`herdr agent list` 失败退出 1。
- 退出码:0 成功;1 `check` 未通过或 `panes` 读不到 herdr;2 用法或输入错误;3 心跳被拒收。
- 不自动改派卡、不自动接管主审权锁、不恢复会话(写入文档)。

## Boundaries

### Allowed Changes
- scripts/olp-unit.py
- src/olp/unit.rs
- tests/olp_unit.rs
- docs/OLP_CLUSTER.md
- specs/task-olp-unit-registry.spec.md

### Forbidden
- 不改任何现有脚本、协议文档与 AGENTS.md。
- 不引入第三方 Python 依赖。
- 不在工具里发起网络连接。

## Out of Scope

- launchd 定时与保活(下一个工作包)。
- 设备租约、设备健康与三级恢复(项目仓库)。
- 全景页面上的集群视图。
- 单元内复验 agent 的打回权限(协议文档,待两个单元试点后)。

## Completion Criteria

### Rule: registry — 编组
Scenario: 登记时单元号、主机名、网卡地址、主机密钥各自唯一(critical)
  Tags: critical
  Test: unit_register_enforces_unique_identity
  Given 已登记单元 m07(主机名、网卡地址以不规范的大小写与分隔符给出)
  When 以相同的主机名、网卡地址或主机密钥登记 m08;以非法的单元号或网卡地址登记;把 m07 标记离线后重新登记
  Then m07 的登记值被规范化;三次冲突与两次非法输入都以退出码 2 拒绝且登记文件不变;重新登记更新网卡地址并保留离线标记

### Rule: health — 状态判定
Scenario: 四种状态的判定与派卡前检查(critical)
  Tags: critical
  Test: unit_status_classifies_healthy_degraded_stale_offline
  Given 四个已登记单元:m01 心跳正常,m02 巡检有项不过,m03 从未上报,m04 心跳正常但被人工标记离线
  When 在 hub 上查看状态并逐个执行 `check`
  Then 状态依次为 healthy、degraded、stale、offline,只有 m01 可派卡;`check` 对 m01 退出 0,对其余退出 1,对未登记单元退出 2;m04 恢复 online 后为 healthy

Scenario: 主机名或网卡地址与登记不符时降级
  Test: unit_status_flags_identity_mismatch
  Given m01 的心跳主机名与登记不同,m02 的心跳里没有登记的网卡地址
  When 查看状态
  Then 两者都是 degraded,原因分别指出主机名不符与网卡地址不符

Scenario: 是否失联按 hub 收到心跳的时间算
  Test: unit_stale_is_judged_by_hub_receive_time
  Given 一条 `sent_at` 在遥远未来的心跳被 hub 接收,随后把落盘的 `received_at` 改早 1000 秒
  When 以默认上限和 `--stale-after 2000` 分别查看
  Then 刚接收时为 healthy;改早后默认为 stale 且 `check` 退出 1;上限放宽到 2000 秒时为 healthy 且 `check` 退出 0

### Rule: receive — 接收与拒收
Scenario: 未登记或与强制命令不符的心跳被拒收(critical)
  Tags: critical
  Test: unit_receive_rejects_unregistered_and_mismatched_unit
  Given 只登记了 m01
  When 接收 m02 的心跳;以 `--unit m02` 接收自报 m01 的心跳;以 `--unit m01` 接收同一条心跳
  Then 前两次以退出码 3 拒收且不落盘,第三次成功落盘

Scenario: 畸形心跳不落盘
  Test: unit_receive_rejects_malformed_input
  Given 非 JSON、非对象、缺 unit、unit 含路径字符、超过 256 KiB 的输入;以及字段类型不对的心跳
  When 分别交给 `receive`
  Then 前五种以退出码 2 拒绝且心跳目录未创建;字段类型不对的心跳被清洗后接收,非布尔的 `ok` 记为未通过

### Rule: heartbeat — 单元侧巡检
Scenario: 心跳带上内置巡检与扩展检查的结果
  Test: unit_heartbeat_reports_builtin_and_plugin_checks
  Given 扩展检查目录里有一个通过的检查、一个失败的检查和一个不可执行的文件
  When 运行 `heartbeat --require disk`,并把输出交给 hub 侧的 `receive`
  Then 心跳里依次是 disk、通过的检查、失败的检查(不可执行的文件被忽略);hub 判为 degraded,原因含失败检查的名字与说明,且没有身份不符;未知的内置巡检项以退出码 2 拒绝

Scenario: 心跳报告内环后端的启动权限
  Test: unit_heartbeat_reports_launch_permission
  Given 进程表里有 TUI 包裹进程、两个带完全访问的后端(其中一个的命令行含密钥)、一个无关进程;以及只有不带完全访问的后端、两种混合、只有 TUI 的进程表;一个完全访问的后端加一个不带 `--solo` 的 serve,和只有后者的进程表
  When 分别生成心跳;把带额外字段与畸形条目的 `backends` 交给 hub;再交给 hub 一个未知的权限值和一条不带该字段的旧心跳
  Then 权限依次为 full、sandboxed、mixed、none;不带 `--solo` 的 serve 列在 `backends` 里但不改变权限(仍为 full,只有它时为 none);后端只含 pid 与两个开关,密钥不出现在心跳里;hub 的状态显示 full 且健康状态不受影响,额外字段与畸形条目被丢弃;未知值与缺失都显示为 unknown

Scenario: 心跳报告复验方装没装、登没登录,只是告知(复盘第 16 条)
  Test: unit_heartbeat_reports_reviewer_logins_without_judging_health
  Given 本机的 claude 已安装未登录(它的输出里还有账号)、codex 已登录
  When 生成心跳并交给 hub;再让两个命令都找不到时生成心跳
  Then 心跳的 reviewers 依次为 claude 已安装未登录、codex 已安装已登录,账号不出现在心跳里;hub 的 status 原样显示且文本有"复验方 claude 未登录,codex 已登录",健康状态不受影响;找不到时为未安装

Scenario: 心跳经 herdr 认出任何一种内环(critical)
  Tags: critical
  Test: unit_heartbeat_recognises_any_kind_of_inner_loop
  Given 一个替身 herdr,依次报告:没有内环;一个 Claude Code 和一个 Codex 内环;带各种启动参数的单个内环;读不到
  When 运行心跳,并把一条 Claude Code 单元的心跳交给 hub
  Then 没有内环时 agent 检查不过、权限为无内环;两种内环都让 agent 检查通过并列出 kind 与状态,没带完全访问参数时权限为未知;九组启动参数分别判为完全访问或沙箱(含 Kimi Code 的两组),被改名成 `kimi-code`、不带参数的 Kimi Code 权限为未知,与 octos 后端混合时为混合;读不到 herdr 时检查不过并说明原因、权限为未知;hub 按默认检查把 Claude Code 单元判为正常,status 显示内环一列;伪造的 agents 项被丢弃,多余字段不落盘

Scenario: Pi 执行器按启动记录 fail-closed 判定完全访问权限
  Test: unit_heartbeat_validates_pi_launch_record_fail_closed
  Given 替身 herdr 报告 `pi` 内环(含改写进程名场景)与 `OLP_PI_LAUNCH_DIR` 下的 `<pid>.json` 启动记录
  When 分别以合法记录、ps 启动时间回退、PID 不符、mtime 超出 [-2s, +60s]、符号链接记录、非空 `PI_CODING_AGENT_DIR`、未知参数,以及 `PI_OK_EXT`/`PI_OK_PKG` 放行与拒绝运行心跳
  Then 仅合法且通过全部白名单与时间窗校验时判为 `full`,其余任意一项不满足均 fail-closed 为 `unknown`

Scenario: Codex 冲突参数一律 fail-closed,--strict-codex/OLP_STRICT_CODEX 仅认纯净 bypass 开关
  Test: unit_heartbeat_enforces_codex_conflicts_and_strict_mode
  Given 替身 herdr 报告携带不同参数组合的 Codex 内环
  When 分别以默认模式、`--strict-codex` 与 `OLP_STRICT_CODEX=1` 运行心跳
  Then `--dangerously-bypass-approvals-and-sandbox` 或 `--yolo` 与任意冲突参数混用一律为 `unknown`;默认模式仍兼容 `--yolo` 与 `--sandbox danger-full-access`;严格模式只认纯净 `--dangerously-bypass-approvals-and-sandbox`(拒绝 `-c`/`--config` 与 `--yolo`),其余均为 `unknown`

Scenario: 禁止将 agy 作为内环(心跳拒收 agy-only、混跑排除 agy、hub 拒收旧节点 agy 心跳、panes 标 disallowed)
  Test: unit_prohibits_agy_in_heartbeat_health_and_panes
  Given 替身 herdr 分别报告仅 `agy`/`antigravity`/`antigravity-cli`、与 `codex` 共存,以及 hub 收到旧版仅含 `agy` 的心跳
  When 分别运行 `heartbeat`、在 hub 上 `receive`/`status`/`check`,并运行 `panes --json`
  Then 仅 `agy` 时 `agent` 与 `full` 巡检失败、`agents` 为空、`permission` 为 `none`;与 `codex` 共存时排除 `agy` 且 `codex` 正常通过;旧版仅 `agy` 心跳在 hub 上判为 `degraded` 且 `check` 退出 1;`panes` 仍列出 `agy` 窗格并标 `permission: "disallowed"`、`attention: true`

### Rule: panes — 只读窗格巡检
Scenario: `olp unit panes` 只读巡检本机 herdr 内环窗格(汇总、权限、attention 标记与错误退出码)
  Test: unit_panes_inspects_hygiene_read_only
  Given 替身 herdr 先报告 0 个窗格,再报告含 working/idle/done/blocked/other 与不同启动参数的 5 个窗格,最后模拟 `herdr agent list` 失败
  When 分别以文本与 `--json` 模式执行 `olp unit panes`,并传入非法参数
  Then 0 窗格与 5 窗格均退出 0,汇总计数与逐窗格 `pane`/`kind`/`status`/`permission`/`attention` 准确,且只调用只读查询(`agent list` 与 `pane process-info`);非法参数退出 2,`herdr agent list` 失败退出 1

### Rule: integrity — 防重放与完整性
Scenario: 心跳防重放(nonce、sent_at 偏差)、插件前缀防冒充、必选内置项与 fail-closed 完整性
  Test: unit_heartbeat_anti_replay_nonce_and_integrity
  Given 已登记单元 m01
  When 提交畸形或偏差超 120 秒的 `sent_at`、不匹配/匹配的 `--expect-nonce`、同秒重放与旧时间戳心跳、仅含 `plugin:` 冒充项的心跳,以及 herdr 不可达或空窗格时的 `heartbeat`
  Then 非法/超偏差/错 nonce/重放心跳均以退出码 3 拒收,`check --expect-nonce` 错配退出 1,缺必选内置项判 `degraded`,herdr 失败或空窗格均 fail-closed 为 `unknown`

Scenario: 下级集群心跳(`--cluster` + `--require disk`)仅要求 disk 巡检,非集群单元仍要求 agent/serve 与 full
  Test: cluster_heartbeat_only_requires_disk_while_non_cluster_requires_agent_and_full
  Given 已登记下级集群单元 `city-b` 与普通单元 `m01`
  When 分别提交只含 `disk` 检查的 `--cluster` 心跳(`dispatchable: 1`)与普通心跳
  Then `city-b` 判为 `healthy`(`dispatchable: true`, `check` 退出 0);`m01` 仍判 `degraded` 且原因为 `巡检缺项:agent/serve、full`(`check` 退出 1)

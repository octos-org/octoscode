spec: task
name: "OctoLoop 事件日志:派卡收件箱与单元值守的固定短句唤醒"
id: task-olp-delivery-wake
status: implemented
tags: [olp, store, jsonl, unit, wake]
estimate: 1d
---

## Intent

Markdown 通道的派卡把整段指令直接打进单元的窗格(`herdr agent prompt`):消息丢了就丢了,
内容进了输入框。2026-11-21 定稿的做法是"收件箱 + 唤醒":卡写进日志就是送达,收件箱是准确
来源;唤醒只是一句不带内容的固定短句,由单元上一个不是 agent 的值守进程在 agent 空闲时发。
agent 不轮询。

## Decisions

- 送达即日志:`card open --unit U --pane <窗格>` 把窗格记在派卡事件里(`data.pane`)。`--pane`
  必须与 `--unit` 同给;窗格标识为字母或数字开头,字母、数字、`_ . : -`,最长 128。
- 单元的收件箱(`cards::pending_for`):派给该单元、未作废、还没有 `claimed` 进度节点
  的卡,按卡号排列。查询带窗格时只给派到这个窗格的卡;不带窗格时给本单元全部的卡,包括派卡时
  没有指定窗格的(2026-12-04 两级试跑:主持是人、没有窗格时收件箱里看不到卡)。没有窗格的卡
  `pane` 为空串,没有值守为它往窗格发话;没人等它的领取,所以单元不领取直接回执后它也离开收件箱
  (有窗格的卡仍只由领取或作废关闭)。**领取就是上报 `claimed`**(`remote progress <N> claimed`,幂等),不另设
  领取动作。
- hub 一侧 `remote serve-log` 增加请求 `inbox [<窗格>]`,输出
  `{"unit": …, "items": [{number, title, pane, impl, review, body}]}`。只有本单元的卡;
  `body` 是卡的全文。
- 单元一侧 `remote inbox [<窗格>]`:把上面的 JSON 打出来,并给每张卡加上 `next`——接下来的
  命令 `claim`(`remote progress <N> claimed`)和 `ack`(`remote ack <N> done|wontdo|blocked <说明>`);
  有卡时另有一句 `how` 说明顺序(领取、按 `body` 办理、回执)。被唤醒的 agent 只凭这一次输出
  就能办完,不用猜命令(2026-11-22 真实环境验证:没有这些时,agent 读完收件箱就停下来问人)。
  hub 较旧、不返回 `body` 时,`next.read` 指向 `remote mirror`。
- `olp remote --help` 先列出本程序自己的动作(ack、mirror、progress、inbox、watch、serve-log),
  再给出仍由脚本处理的动作的帮助。
- 单元值守 `remote watch <窗格> [--once] [--interval 15] [--renudge 900] [--retry 120] [--follow-up 900] [--idle-wait 5] [--typed]`:每轮
  向 hub 问该窗格的收件箱;有还没提醒过(或距上次提醒已过 `--renudge` 秒)的卡时,先
  `herdr agent wait <窗格> --until idle --until done --timeout <毫秒>`,agent 空闲才
  `herdr agent prompt <窗格> "有新派卡,请执行:octoscode olp remote inbox <窗格>,再按输出里的 next 领取、办理、回执" --wait --until working --until blocked --timeout 10000`。
  - 短句固定,不含卡号、标题、正文;值守不读卡的内容。
  - 一轮只发一句,不论有几张卡在等。
  - agent 在忙就不发,下一轮再看。
  - 发话用 herdr 自带的"提交并等待":提交后看到 agent 进入 working 或 blocked(它自己要审批)
    才算提醒过。herdr 报 `agent_prompt_stalled`/`timeout`(话打进去了,agent 没有开始——herdr
    在对话框挡着输入时也可能报空闲,2026-11-22 在 octoscode 与 kimi 两种 agent 上都遇到)记为
    未送达,`--retry` 秒后再发一次。连续两次都没接住,说明窗格不在收输入,再发只会让短句在
    输入框里越堆越多(同一次验证里看到),于是不再按 `--retry` 追发,改按 `--renudge` 的间隔。
    被接住一次后计数清零。herdr 报 `agent_blocked` 时它没有打字,按"接不了卡"处理。
  - 已提醒、还没领取的卡在等的时候,每轮也用 `herdr agent get` 看一眼:窗格此后卡在审批、
    对话框,或 agent 没了,同样算接不了卡。
  - 等空闲没等到时,用 `herdr agent get <窗格>` 问 agent 的状态:`working` 是在忙,下一轮再看;
    其余(`blocked`——被对话框或审批挡住,`unknown`——窗格里没有 agent 或 herdr 没在跑)是
    接不了卡,**不往里打字**。
  - **herdr 跟不上的 agent(`--typed`)**:Kimi Code 一开始工作就把进程标题改成 `kimi-co`,herdr 0.9.5
    随即报 `agent_not_ready`(不再是前台进程),之后报 `agent_not_found`(2026-11-30 在 Linux 单元上
    复现)。带 `--typed` 时,herdr 不肯发话(等空闲失败或发话被拒)而 `agent get` 的状态是
    `unknown`/`idle`/`done`(不是 `blocked`)的,值守自己敲:先隔 `OLP_WATCH_TYPE_MS`(默认 1500)读两次
    屏幕,不一样就是在忙,这一轮不敲;`herdr pane send-text` 敲入短句后,屏幕上要出现一行此前
    没有、含短句开头的内容才按回车(对话框不回显,所以不会替人确认对话框),否则按"没接住"
    处理;回车后那一行从屏幕上消失才算提醒过。带 `--typed` 时 `unknown` 不算接不了卡,
    跟进短句(领了没办完)也走同一条路。不带 `--typed` 时行为不变。只对确实放着 agent 的窗格用:
    值守分不清改了名的 agent 和一个空 shell。
  - **送达失败要让 hub 知道**:窗格持续 `--retry` 秒接不了卡(上面两种情况,或发话没人接),
    值守对每张在等的卡上报一次 `progress <N> undelivered`(说明里带窗格与原因)。hub 的收件箱
    把这样的卡从"进行中"提到"收件箱",理由是"送达失败:单元报告窗格没有接住提醒,请看一下
    该窗格";卡被领取(`claimed`)后恢复为"已派出,等内环 ACK"。一张卡要么被领取,要么 hub
    知道它卡住了,不会无声地等着。
  - **领了没办完的卡要有人追**:hub 的 `inbox` 回答里多一项 `held`——本单元已领取、还没有回执
    也没作废的卡(`number`、`title`、`pane`、`body` 卡的全文、`last_seq`、`quiet_seconds`:这张卡最后一条事件及其距今秒数,
    由 hub 的时钟算)。某张卡 `quiet_seconds` 达到 `--follow-up`、窗格的 agent 又是 `idle`/`done`,
    而且没有待领取的卡时,值守发一句固定短句(只带编号)请主持接着办并回执。`working`、`blocked`
    时不发:主持用 `herdr agent wait` 等内环时是 `working`。同一张卡在最后一条事件不变期间最多
    发两次,间隔不小于 `--follow-up`;有了新事件重新计数。两次之后不再发,由 hub 的停滞判定接手。
    起因是真实运行里主持的一轮被 agent 自己的防空转中止,卡已领取,没有任何东西再唤醒它
    (2026-11-25,mini,#13)。
  - **打回的卡立刻说**:`held` 里也包括回执过、被外环打回的卡(不要求先领取过)。打回是这张卡
    最后一条事件时,该卡带 `returned`(`seq`、`text` 打回的说明);单元再写任何事件后不再带。
    `remote inbox` 给 `held` 的每张卡加 `next.ack`,被打回的另有 `next.rework`。值守看到带
    `returned` 的卡,不等 `--follow-up`,窗格一空闲(且没有待领取的卡)就发一句固定短句(只带
    编号,说明在收件箱里读)请它返工;计数与"领了没办完"共用:同一条打回最多说两次,第二次
    隔 `--follow-up`。一轮只发一句,打回的优先。起因是 2026-12-04 三机测试与两级试跑里,打回
    之后都要人去窗格里发话。
  - **通知(`--notify <命令>`)**:有新派卡、卡被打回、已领取的卡静默达到 `--follow-up` 时,各执行
    一次这条命令(`sh -c`,限 30 秒):固定短句从 stdin 给它,`OLP_NOTIFY_KIND` 为
    `new`/`returned`/`quiet`,`OLP_NOTIFY_CARDS` 为逗号分隔的卡号,`OLP_NOTIFY_UNIT` 为单元号。
    通知用什么由命令决定;短句只带卡号。同一件事(新卡;某条打回;某段静默)只通知一次,记在
    状态文件的 `notified` 里;命令退出码非 0 或超时不算通知过,下一轮再试。带 `--notify` 时可以
    不给窗格:只通知,不调用 herdr(主持是人),状态文件默认 `~/.octos/outer/watch/<单元>-notify.json`。
    既没有窗格也没有 `--notify` 是用法错误。上级对提问的答复不在通知范围内(答复不经过收件箱)。
  - 状态文件现在是 `{nudged, misses, stuck, reported, picked, followed, notified}`;旧格式读不出时从空开始。
  - agent 每次都开始工作、卡却一直没领取的情况见 `specs/task-olp-stall.spec.md`:两次之后上报。
  - 已提醒的卡记在状态文件(`OLP_WATCH_STATE`,默认
    `~/.octos/outer/watch/<单元>-<窗格>.json`),重启不重复提醒;卡被领取或作废后从中去掉。
  - hub 连不上时报一句、下一轮再试。`OLP_HERDR` 指定 herdr。
- 需要 `store = log`;没有时这两条命令退出码 2 并说明。

## Boundaries

### Allowed Changes
- src/olp/card.rs、src/olp/cards.rs、src/olp/serve.rs、src/olp/client.rs、src/cmd/olp.rs
- tests/olp_delivery.rs
- docs/OLP_CLI.md、docs/ARCHITECTURE.md
- specs/task-olp-delivery-wake.spec.md

### Forbidden
- 不改 `scripts/olp-dispatch.py`:Markdown 通道的派卡与唤醒照旧。

## Out of Scope

- 派卡前的单元健康与占用检查(`card dispatch` 迁移时接上)。
- 把值守注册成常驻任务(`olp keepalive`)、往上的方向(外环事件收件箱与外环值守)。
- 自动化测试用的是记录调用的假 herdr;真实 herdr 与真实 agent 窗格上的验证是手工做的
  (2026-11-22,hagency herdr 0.9.5,octoscode agent),不在测试套件里。

## Completion Criteria

Scenario: 派出的卡在单元的收件箱里等到被领取(critical)
  Tags: critical
  Test: a_dispatched_card_waits_in_the_units_inbox_until_claimed
  Given 四张卡:两张给 m07 的不同窗格,一张给 m08,一张给 m07 但没有窗格
  When 各单元查收件箱(带与不带窗格),m07 领取一张两次,外环作废另一张
  Then m07 不带窗格看到自己的三张(含没有窗格的那张),带窗格只看到那个窗格的;m08 只看到自己的,没有卡的单元为空;每张卡带全文 body 与 next(领取、回执命令;带分工的卡另有 host,见 task-olp-dispatch-log),有卡时带 how,空收件箱不带;领取后该卡离开收件箱,作废的也离开;没有窗格的卡领取后出现在不带窗格的 held 里,不出现在按窗格查的 held 里;没有窗格的卡不领取直接回执后也离开收件箱;没有单元的 --pane 与非法窗格被拒

Scenario: 值守在 agent 空闲时发一句固定短句,不带卡的内容,不重复提醒(critical)
  Tags: critical
  Test: the_watcher_wakes_an_idle_pane_with_one_fixed_sentence
  Given 一个记录调用的 herdr,agent 空闲
  When 无卡时跑一轮;派两张卡后连跑三轮;再派一张;--renudge 0 再跑;全部领取后再跑
  Then 无卡时不调用 herdr;两张卡只发一句固定短句(先等空闲再发),其中没有卡的任何内容;已提醒的不再提醒;新卡再发一句;到了重提醒时间再发;领取后不再发

Scenario: agent 正忙时不打扰,空闲后再提醒
  Test: a_busy_agent_is_left_alone_until_it_is_idle
  Given 有一张卡在等,agent 正忙
  When 值守跑两轮,agent 转为空闲后再跑一轮;另一个窗格的值守也跑一轮
  Then 忙时不发短句,空闲后发一句;别的窗格的值守不发;缺窗格或参数不对退出码 2

Scenario: 窗格接不了卡时不打字,并让 hub 知道(critical)
  Tags: critical
  Test: a_pane_that_cannot_take_a_card_is_reported_to_the_hub
  Given 一张派给窗格的卡,herdr 报该窗格的 agent 为 blocked
  When 跑一轮;--retry 0 再跑两轮;解除阻塞后再跑一轮,单元领取
  Then 始终没有往被挡住的窗格打字;第一轮只说明接不了;过了重试时间向 hub 上报一次 undelivered,hub 收件箱把该卡列入"收件箱"并写明送达失败,日志渲染出的 Markdown 读出来一样;解除后被唤醒,领取后提示消失

Scenario: 被外环打回的卡,值守立刻请窗格返工,不等静默期(critical)
  Tags: critical
  Test: a_returned_card_is_said_to_its_pane_at_once
  Given 一张派给窗格的卡,单元领取后回执了 done
  When 外环打回并写了说明;agent 忙时跑一轮,空闲后连跑两轮;--follow-up 0 跑三轮;单元上报进度后再跑;再次回执、再次打回后跑一轮
  Then 回执后该卡不在 held 里;打回后它在 held 里,带 returned.text 与 next.rework、next.ack;忙时不发,空闲后立刻发一句只带编号的固定短句(不含打回说明);同一条打回最多说两次;单元有了新事件后不再带 returned、不再发;新的打回再说一次

Scenario: 带 --notify 的值守把新卡、打回、静默各通知一次;不给窗格时只通知不发话(critical)
  Tags: critical
  Test: the_watcher_runs_a_command_to_notify_a_host_without_a_pane
  Given 一条把 stdin 与 OLP_NOTIFY_* 记到文件的通知命令,两张没有窗格的卡
  When 无卡时跑一轮;命令失败时跑一轮,恢复后跑两轮;领取一张后带 --follow-up 0 跑两轮;回执后被打回再跑两轮;另派一张带窗格的卡,带窗格和 --notify 跑一轮;不给窗格也不给命令、或命令为空
  Then 无卡不通知;失败的那次不算,恢复后两张卡合成一次 new 通知且不重复;静默通知一次 quiet;打回通知一次 returned;短句只带卡号、不含卡和打回说明的内容;不给窗格时没有调用 herdr;带窗格时既发话也通知,短句里的命令带窗格;最后两种退出码 2

Scenario: `olp remote --help` 列出本程序自己的动作
  Test: remote_help_lists_the_actions_this_binary_has
  Given 打包了 remote 的脚本的 octoscode
  When 执行 olp remote --help
  Then 输出先列出 ack、mirror、progress、inbox、watch、serve-log,后面仍有脚本处理的动作(如 flush)的帮助,退出码 0

Scenario: 发了话而 agent 没有开始工作的,不算提醒过
  Test: a_nudge_the_agent_did_not_pick_up_is_tried_again
  Given 一张待领取的卡,herdr 报 agent 空闲、收下了话,但 agent 没有开始工作
  When 跑一轮;紧接着再跑一轮;--retry 0 再跑两轮;对话框消失后 --renudge 0 跑一轮,再 --retry 0 跑一轮
  Then 第一轮发话并说明没有开始工作;未到重试时间不再发;到了再发一次并提示找人看窗格;连续两次未接住后不再按重试时间追发;到 --renudge 时被接住的那次算数,此后不再发

Scenario: herdr 跟不上的 agent,值守带 --typed 时把短句敲进窗格并确认(critical)
  Tags: critical
  Test: an_agent_herdr_cannot_follow_is_typed_to_and_checked
  Given 一张待领取的卡;假 herdr 对这个窗格的 agent 一律报找不到,窗格有一块可读的屏幕
  When 不带 --typed 跑一轮;带 --typed 而屏幕不回显(对话框)跑一轮;回显正常后 --retry 0 跑一轮;再跑一轮
  Then 不带时不打字并说明接不了提醒;不回显时敲了字但不按回车,记为没接住;回显正常时按回车、那一行离开输入框后记为已提醒,屏幕上只有固定短句;此后不再敲,也不向 hub 报送达失败

Scenario: 已领取而停在半路的卡,值守请主持接着办,最多两次(critical)
  Tags: critical
  Test: a_claimed_card_left_idle_is_followed_up_twice_at_most
  Given 一张派给窗格并已领取的卡,记录调用的 herdr
  When 刚领取时跑一轮;agent 正忙时 --follow-up 0 跑一轮;空闲后 --follow-up 0 跑一轮;默认间隔再跑一轮;--follow-up 0 连跑三轮;单元报一个进度节点后再跑;回执后再跑
  Then inbox 的 held 列出这张卡(带全文)且只对它的窗格;未到时间和正忙时不发;空闲且到时间发一句只带编号、不带卡内容的短句;未到间隔不重发;同一事件期间总共只发两次;有新事件后再发一次;回执后 held 为空、不再发

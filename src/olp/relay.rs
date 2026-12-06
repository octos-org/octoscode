//! `octoscode olp relay open|status|deliver|watch|init` — a cluster that is
//! one unit of another cluster (docs/OLP_FEDERATION.md).
//!
//! The lower cluster's hub holds cards of the upper cluster and splits each
//! into cards of its own. Which local card belongs to which upper card is
//! written in the lower log only: the `dispatched` event of a local card
//! carries `parent: {card: P}`, and a delivery upward is a `relayed` event.
//! The upper cluster never sees either.
//!
//! - `open P <单元> …` dispatches a local card under upper card P;
//! - `status [P]` says where each upper card's local cards stand;
//! - `deliver P` merges the accepted local cards' `task/<n>` branches into
//!   the upper `task/P`, pushes it, and with `--ack` reports usage and
//!   answers the upper card;
//! - `watch` tells the host when an upper card can be delivered, or with
//!   `--auto-ack` delivers it;
//! - `init` makes the lower hub's repository follow the upper `main` only.
//!
//! Exit codes: 0; 1 refused (not ready, a merge conflict, a rule); 2 usage;
//! 4 the log could not be read or written; 5 pushed but the answer upward
//! did not go out (run it again); 6 the outer-duty lease is no longer valid.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde::Serialize;
use serde_json::json;

use super::log::{AppendError, Draft, Event, Log};

const USAGE: &str = "用法: octoscode olp relay open <上级卡号> <单元号> --log <日志目录> --title <标题> [派卡选项]  (正文从 stdin)
      octoscode olp relay status [<上级卡号>] --log <日志目录> [--json]
      octoscode olp relay deliver <上级卡号> --log <日志目录> [--repo <工作克隆>] [--from low] [--to hub] [--base main]
                                  [--verified-by <署名>] [--ack] [--dry-run] [--by 署名]
      octoscode olp relay watch --log <日志目录> [--notify <命令>] [--auto-ack] [--once] [--interval 秒] [--state <文件>] [交付选项]
      octoscode olp relay init <裸仓库路径> --board <日志目录> --from <上级仓库地址> [--base main] [--ssh-command <命令>]

下级集群的 hub 上用:上级派来的一张卡拆成本地的若干张卡,办完后合成一条分支交回上级。对应关系只记在
下级自己的日志里(本地卡的 parent、交付时的 relayed 事件),上级不需要知道。
open:派一张属于上级卡 #P 的本地卡;其余参数与 olp card dispatch 相同。
status:每张上级卡下面有哪些本地卡、各自到哪一步;全部采认即可交付,有 blocked / wontdo 的等主持判断。
deliver:本地卡全部采认后,在工作克隆里把它们的 task/<本地卡号>(远程 --from)依次合入上级的 task/<上级卡号>
  (从上级已有的同名分支接着合,没有就从 --base 起),不压缩提交,经 olp repo push 推到远程 --to。
  带 --ack 时再把本地卡的用量逐条转报、并向上级回执 done,证据由本地卡的回执拼成(含谁实现的)。
  不带 --ack 只推分支,回执由主持自己发。上级打回后,本地卡有了新动静(打回、重派、新卡)才能再次交付。
watch:值守。上级卡可以交付时执行一次 --notify 命令(短句从 stdin,OLP_NOTIFY_KIND=ready,
  OLP_NOTIFY_CARDS=上级卡号);本地卡回执了 blocked / wontdo 时通知一次(kind=held)。带 --auto-ack 时
  可以交付就直接交付并回执,失败时通知(kind=failed)。--notify 与 --auto-ack 至少给一个。
init:建下级 hub 的裸仓库(同 olp repo init),只跟上级的 --base 分支,不带上级的 task/*:下级的卡号
  自己从 1 开始,不会与上级的分支撞名。之后用 git -C <裸仓库> fetch up 跟进上级。
退出码:0;1 被拒绝(还不能交付、合并冲突等);2 用法;4 日志读写失败;5 分支已推但回执没有送出(原样重跑);6 主审权已失效";

/// The upper card a local card was opened under.
pub fn parent_of(event: &Event) -> Option<u64> {
    event.data.get("parent")?.get("card")?.as_u64()
}

/// One local card of an upper card.
#[derive(Clone, Debug, Serialize)]
pub struct Local {
    pub number: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    pub title: String,
    /// `sent`, `claimed`, `answered`, `returned`, `accepted` or `voided`.
    pub state: &'static str,
    /// The unit's last answer: `done`, `wontdo` or `blocked`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    /// What that answer said.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub text: String,
    /// Who gave it, as the log's `who` has it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    /// The unit pushed a branch for it.
    pub pushed: bool,
    pub last_seq: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct Delivered {
    pub seq: u64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub sha: String,
    pub acked: bool,
}

/// An upper card as the lower log knows it.
#[derive(Clone, Debug, Serialize)]
pub struct Parent {
    pub card: u64,
    pub locals: Vec<Local>,
    /// The last delivery upward, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivered: Option<Delivered>,
    /// Every local card that counts is accepted, and something happened
    /// since the last delivery.
    pub ready: bool,
    /// Local cards answered `blocked` or `wontdo`: the host decides.
    pub held: Vec<u64>,
    /// The same in one sentence.
    pub reason: String,
}

impl Parent {
    /// The local cards that count: a voided one is as if never opened.
    fn live(&self) -> impl Iterator<Item = &Local> {
        self.locals.iter().filter(|l| l.state != "voided")
    }

    /// Still in this cluster's hands: something to do or to deliver.
    pub fn in_hand(&self) -> bool {
        self.ready || self.live().any(|l| l.state != "accepted")
    }

    /// The last event about any of its cards.
    fn last_seq(&self) -> u64 {
        self.locals.iter().map(|l| l.last_seq).max().unwrap_or(0)
    }
}

fn by_of(event: &Event) -> Option<String> {
    let who = event.who.as_ref()?;
    Some(match who.kind.as_str() {
        "human" => "人".to_string(),
        "tool" => "工具".to_string(),
        _ => who.agent.clone().unwrap_or_else(|| "agent".to_string()),
    })
}

/// The upper cards with local cards in this log, in number order.
pub fn parents(events: &[Event]) -> Vec<Parent> {
    let text = |e: &Event, field: &str| {
        e.data
            .get(field)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    };
    let mut of: BTreeMap<u64, u64> = BTreeMap::new();
    let mut locals: BTreeMap<u64, Local> = BTreeMap::new();
    let mut delivered: BTreeMap<u64, Delivered> = BTreeMap::new();
    for event in events {
        if event.kind == "relayed" {
            if let Some(parent) = parent_of(event) {
                delivered.insert(
                    parent,
                    Delivered {
                        seq: event.seq,
                        sha: text(event, "sha"),
                        acked: event.data.get("acked").and_then(|v| v.as_bool()) == Some(true),
                    },
                );
            }
            continue;
        }
        let Some(card) = event.card else { continue };
        if event.kind == "dispatched" && !locals.contains_key(&card) {
            let Some(parent) = parent_of(event) else {
                continue;
            };
            of.insert(card, parent);
            locals.insert(
                card,
                Local {
                    number: card,
                    unit: event.unit.clone(),
                    title: text(event, "title"),
                    state: "sent",
                    result: None,
                    text: String::new(),
                    by: None,
                    pushed: false,
                    last_seq: event.seq,
                },
            );
            continue;
        }
        let Some(local) = locals.get_mut(&card) else {
            continue;
        };
        local.last_seq = event.seq;
        match event.kind.as_str() {
            "progress" if text(event, "node") == "claimed" => {
                if matches!(local.state, "sent" | "returned") {
                    local.state = "claimed";
                }
            }
            "ack" => {
                local.state = "answered";
                local.result = Some(text(event, "result"));
                local.text = text(event, "text");
                local.by = by_of(event);
            }
            "returned" => local.state = "returned",
            "accepted" => local.state = "accepted",
            "voided" => local.state = "voided",
            "pushed" => local.pushed = true,
            _ => {}
        }
    }
    let mut out: BTreeMap<u64, Parent> = BTreeMap::new();
    for (number, local) in locals {
        let card = of[&number];
        out.entry(card)
            .or_insert_with(|| Parent {
                card,
                locals: Vec::new(),
                delivered: delivered.get(&card).cloned(),
                ready: false,
                held: Vec::new(),
                reason: String::new(),
            })
            .locals
            .push(local);
    }
    let mut out: Vec<Parent> = out.into_values().collect();
    for parent in &mut out {
        let list = |cards: Vec<u64>| {
            cards
                .iter()
                .map(|n| format!("#{n}"))
                .collect::<Vec<_>>()
                .join("、")
        };
        parent.held = parent
            .live()
            .filter(|l| {
                l.state == "answered" && matches!(l.result.as_deref(), Some("blocked" | "wontdo"))
            })
            .map(|l| l.number)
            .collect();
        let open: Vec<u64> = parent
            .live()
            .filter(|l| l.state != "accepted")
            .map(|l| l.number)
            .collect();
        let fresh = parent
            .delivered
            .as_ref()
            .is_none_or(|d| parent.last_seq() > d.seq);
        parent.ready = parent.live().next().is_some() && open.is_empty() && fresh;
        parent.reason = if parent.live().next().is_none() {
            "本地卡都已作废".to_string()
        } else if !parent.held.is_empty() {
            format!(
                "等主持判断:{} 回执了 blocked 或 wontdo",
                list(parent.held.clone())
            )
        } else if !open.is_empty() {
            format!("还在办:{}", list(open))
        } else if parent.ready {
            "本地卡都已采认,可以交付".to_string()
        } else {
            let d = parent.delivered.as_ref();
            format!(
                "已交付(第 {} 条事件{})",
                d.map_or(0, |d| d.seq),
                if d.is_some_and(|d| d.acked) {
                    ",已回执"
                } else {
                    ",回执由主持发"
                }
            )
        };
    }
    out
}

/// Local cards that must stay in the log: their upper card was not
/// delivered since their last event, so a delivery still has to read them.
pub fn undelivered(events: &[Event]) -> BTreeSet<u64> {
    parents(events)
        .iter()
        .flat_map(|parent| {
            let seq = parent.delivered.as_ref().map_or(0, |d| d.seq);
            parent
                .live()
                .filter(move |l| l.last_seq > seq)
                .map(|l| l.number)
                .collect::<Vec<_>>()
        })
        .collect()
}

fn state_zh(local: &Local) -> String {
    match local.state {
        "sent" => "已派出,未领取".to_string(),
        "claimed" => "在办".to_string(),
        "answered" => format!(
            "已回执 {},等裁决",
            local.result.as_deref().unwrap_or("done")
        ),
        "returned" => "被打回".to_string(),
        "accepted" => "已采认".to_string(),
        _ => "已作废".to_string(),
    }
}

#[derive(Default)]
struct Args {
    log: String,
    repo: Option<String>,
    from: String,
    to: String,
    base: String,
    signer: Option<String>,
    by: Option<String>,
    notify: Option<String>,
    state: Option<String>,
    board: Option<String>,
    ssh_command: Option<String>,
    interval: u64,
    ack: bool,
    auto_ack: bool,
    dry_run: bool,
    once: bool,
    json: bool,
    rest: Vec<String>,
}

fn parse(argv: &[String]) -> Result<Option<Args>, String> {
    let mut args = Args {
        from: "low".to_string(),
        to: "hub".to_string(),
        base: "main".to_string(),
        interval: 30,
        ..Args::default()
    };
    let mut words = argv.iter();
    while let Some(word) = words.next() {
        let mut value = || {
            words
                .next()
                .cloned()
                .ok_or_else(|| format!("{word} 需要一个值"))
        };
        match word.as_str() {
            "-h" | "--help" => return Ok(None),
            "--json" => args.json = true,
            "--ack" => args.ack = true,
            "--auto-ack" => args.auto_ack = true,
            "--dry-run" => args.dry_run = true,
            "--once" => args.once = true,
            "--log" => args.log = value()?,
            "--repo" => args.repo = Some(value()?),
            "--from" => args.from = value()?,
            "--to" => args.to = value()?,
            "--base" => args.base = value()?,
            "--verified-by" => args.signer = Some(value()?),
            "--by" => args.by = Some(value()?),
            "--notify" => args.notify = Some(value()?),
            "--state" => args.state = Some(value()?),
            "--board" => args.board = Some(value()?),
            "--ssh-command" => args.ssh_command = Some(value()?),
            "--interval" => {
                args.interval = value()?
                    .parse::<u64>()
                    .ok()
                    .filter(|n| (1..=86_400).contains(n))
                    .ok_or("--interval 必须是 1 到 86400 的整数")?;
            }
            other if other.starts_with("--") => return Err(format!("不认识的参数: {other}")),
            other => args.rest.push(other.to_string()),
        }
    }
    let name = |s: &str| {
        !s.is_empty()
            && !s.starts_with('-')
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || "._/-".contains(c))
    };
    for (flag, value) in [
        ("--from", &args.from),
        ("--to", &args.to),
        ("--base", &args.base),
    ] {
        if !name(value) {
            return Err(format!("{flag} 不是合法的名字: {value}"));
        }
    }
    if let Some(by) = &args.by {
        if by.trim().is_empty() || by.contains(['\n', '\r']) || super::card::has_parens(by) {
            return Err("--by 必须是非空的单行,不含括号".to_string());
        }
    }
    Ok(Some(args))
}

fn card_number(word: Option<&String>) -> Option<u64> {
    word?
        .trim_start_matches('#')
        .parse::<u64>()
        .ok()
        .filter(|n| *n > 0)
}

fn read(prog: &str, log: &str) -> Result<Vec<Event>, i32> {
    if log.is_empty() {
        eprintln!("{prog}: 缺少 --log <日志目录>\n{USAGE}");
        return Err(2);
    }
    Log::at(log).read().map_err(|e| {
        eprintln!("{prog}: {e}");
        4
    })
}

fn status(args: &Args) -> i32 {
    let prog = "olp relay status";
    let events = match read(prog, &args.log) {
        Ok(events) => events,
        Err(code) => return code,
    };
    let wanted = match args.rest.as_slice() {
        [] => None,
        [one] => match card_number(Some(one)) {
            Some(n) => Some(n),
            None => {
                eprintln!("{prog}: 上级卡号不合法: {one}");
                return 2;
            }
        },
        more => {
            eprintln!("{prog}: 多余的参数: {}", more[1..].join(" "));
            return 2;
        }
    };
    let list: Vec<Parent> = parents(&events)
        .into_iter()
        .filter(|p| wanted.is_none_or(|n| p.card == n))
        .collect();
    if args.json {
        println!("{}", json!({ "parents": list }));
        return 0;
    }
    if list.is_empty() {
        match wanted {
            Some(n) => println!("上级卡 #{n} 下面没有本地卡"),
            None => println!("没有属于上级卡的本地卡"),
        }
        return 0;
    }
    for parent in &list {
        println!("上级 #{}:{}", parent.card, parent.reason);
        for local in &parent.locals {
            println!(
                "  本地 #{} {} {}:{}",
                local.number,
                local.unit.as_deref().unwrap_or("(未指定单元)"),
                local.title,
                state_zh(local)
            );
        }
    }
    0
}

fn git(repo: &Path, args: &[&str]) -> Result<String, String> {
    match Command::new("git").arg("-C").arg(repo).args(args).output() {
        Ok(out) if out.status.success() => {
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
        }
        Ok(out) => Err(format!(
            "git {} 失败: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )),
        Err(e) => Err(format!("git {} 失败: {e}", args.join(" "))),
    }
}

/// This program, run again for a step that talks to the upper hub.
fn again(repo: &Path, words: &[String]) -> Result<String, (i32, String)> {
    let mut cmd = Command::new(super::repo::self_exe());
    cmd.arg("olp").args(words).current_dir(repo);
    // Keep foreground process group so Ctrl+C and interactive git/ssh prompts
    // still reach child commands like `olp repo push`.
    let opts = super::proc::Options {
        max_output: Some(64 * 1024 * 1024),
        isolate_group: false,
    };
    match super::proc::run_with(cmd, Some(b""), Duration::from_secs(180), opts) {
        Ok(ran) if ran.truncated => Err((1, "子命令输出超过上限".to_string())),
        Ok(ran) if ran.code == Some(0) => Ok(ran.stdout_text().trim().to_string()),
        Ok(ran) => Err((
            ran.code.unwrap_or(1),
            format!(
                "{}{}",
                ran.stderr_text().trim(),
                ran.stdout_text().trim_end()
            ),
        )),
        Err(_) => Err((1, "没有跑起来或超过 180 秒".to_string())),
    }
}

/// One line for the upper card: what was done below, and by whom.
fn evidence(parent: &Parent, branch: Option<(&str, &str)>) -> String {
    let cut = |s: &str, max: usize| {
        let one: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
        if one.chars().count() > max {
            format!("{}…", one.chars().take(max).collect::<String>())
        } else {
            one
        }
    };
    let live: Vec<&Local> = parent.live().collect();
    // Room for every card, whatever their number.
    let each = (1200 / live.len().max(1)).clamp(60, 300);
    let cards: Vec<String> = live
        .iter()
        .map(|l| {
            let who = match (&l.unit, &l.by) {
                (Some(unit), Some(by)) => format!("({unit},{by} 回执)"),
                (Some(unit), None) => format!("({unit})"),
                (None, Some(by)) => format!("({by} 回执)"),
                (None, None) => String::new(),
            };
            format!("#{}{who} {}", l.number, cut(&l.text, each))
        })
        .collect();
    let mut line = format!(
        "下级的 {} 张本地卡均已在下级采认:{}",
        live.len(),
        cards.join(";")
    );
    match branch {
        Some((name, sha)) => line.push_str(&format!(
            "。{name} @ {} 已推到上级",
            &sha[..sha.len().min(12)]
        )),
        None => line.push_str("。本地卡没有推送分支,没有代码交付"),
    }
    line
}

fn deliver(args: &Args) -> i32 {
    let prog = "olp relay deliver";
    let fail = |code: i32, why: &str| {
        eprintln!("{prog}: {why}");
        code
    };
    let [number] = args.rest.as_slice() else {
        return fail(2, &format!("要且只要一个上级卡号\n{USAGE}"));
    };
    let Some(card) = card_number(Some(number)) else {
        return fail(2, "上级卡号不合法");
    };
    let events = match read(prog, &args.log) {
        Ok(events) => events,
        Err(code) => return code,
    };
    let Some(parent) = parents(&events).into_iter().find(|p| p.card == card) else {
        return fail(1, &format!("上级卡 #{card} 下面没有本地卡,没有可交付的"));
    };
    if !parent.ready {
        return fail(1, &format!("上级卡 #{card} 现在不能交付:{}", parent.reason));
    }
    let signer = args.signer.clone().unwrap_or_else(|| "relay".to_string());
    let repo = PathBuf::from(args.repo.as_deref().unwrap_or("."));
    let branch = format!("task/{card}");
    let live: Vec<&Local> = parent.live().collect();
    if args.dry_run {
        println!(
            "会交付上级 #{card}:合入本地卡 {} 的分支到 {branch},推到远程 {}{}",
            live.iter()
                .map(|l| format!("#{}", l.number))
                .collect::<Vec<_>>()
                .join("、"),
            args.to,
            if args.ack { ",并回执" } else { "" }
        );
        return 0;
    }
    if let Err(code) = super::duty::gate(prog) {
        return code;
    }
    // The branch is built in a work clone: nothing here touches a bare
    // repository or anyone's uncommitted work.
    match git(&repo, &["status", "--porcelain"]) {
        Ok(dirty) if !dirty.is_empty() => {
            return fail(
                1,
                &format!(
                    "{} 里有未提交的改动,先处理再交付(交付要切换分支)",
                    repo.display()
                ),
            );
        }
        Ok(_) => {}
        Err(why) => {
            return fail(
                2,
                &format!(
                    "{} 不是可用的 git 工作克隆(用 --repo 指定):{why}",
                    repo.display()
                ),
            );
        }
    }
    let (from, to, base) = (&args.from, &args.to, &args.base);
    if let Err(why) = git(&repo, &["fetch", "--quiet", "--prune", from]) {
        return fail(1, &why);
    }
    let base_ref = format!("refs/remotes/{to}/{base}");
    if let Err(why) = git(
        &repo,
        &[
            "fetch",
            "--quiet",
            to,
            &format!("+refs/heads/{base}:{base_ref}"),
        ],
    ) {
        return fail(1, &why);
    }
    // After a return the upper hub already has this branch: go on from it,
    // so the push is a fast-forward.
    let upper_ref = format!("refs/remotes/{to}/{branch}");
    let has_upper = git(
        &repo,
        &[
            "fetch",
            "--quiet",
            to,
            &format!("+refs/heads/{branch}:{upper_ref}"),
        ],
    )
    .is_ok();
    let start = if has_upper { &upper_ref } else { &base_ref };
    if let Err(why) = git(&repo, &["checkout", "--quiet", "-B", &branch, start]) {
        return fail(1, &why);
    }
    let mut merged = Vec::new();
    for local in &live {
        let theirs = format!("refs/remotes/{from}/task/{}", local.number);
        if git(&repo, &["rev-parse", "--verify", "--quiet", &theirs]).is_err() {
            if local.pushed {
                return fail(
                    1,
                    &format!(
                        "本地卡 #{} 推过分支,但远程 {from} 上没有 task/{}",
                        local.number, local.number
                    ),
                );
            }
            continue; // a card that delivered no code
        }
        let message = format!("{branch}: 合入下级本地卡 #{} {}", local.number, local.title);
        if let Err(why) = git(
            &repo,
            &["merge", "--no-ff", "--no-edit", "-m", &message, &theirs],
        ) {
            let _ = git(&repo, &["merge", "--abort"]);
            return fail(
                1,
                &format!(
                    "本地卡 #{} 的分支合不进 {branch}(已撤销这次合并):{why}。在下级解决冲突后重新交付",
                    local.number
                ),
            );
        }
        merged.push(local.number);
    }
    let head = match git(&repo, &["rev-parse", "HEAD"]) {
        Ok(head) => head,
        Err(why) => return fail(1, &why),
    };
    let pushed = !merged.is_empty() || has_upper;
    if pushed {
        let words = [
            "repo",
            "push",
            &card.to_string(),
            "--verified-by",
            &signer,
            "--remote",
            to,
        ]
        .map(str::to_string);
        if let Err((_, why)) = again(&repo, &words) {
            return fail(1, &format!("{branch} 没有推上去:{why}"));
        }
        println!("{branch} @ {} 已推到 {to}", &head[..head.len().min(12)]);
    } else {
        println!("本地卡没有推送分支,不推 {branch}");
    }
    let line = evidence(&parent, pushed.then_some((branch.as_str(), head.as_str())));
    if args.ack {
        // Each local report goes up as it is in one batch; deterministic keys
        // keep identical reports from different local cards distinct and make
        // retries idempotent.
        let since = parent.delivered.as_ref().map_or(0, |d| d.seq);
        let numbers: BTreeSet<u64> = live.iter().map(|l| l.number).collect();
        let mut batch: Vec<(String, String)> = Vec::new();
        for event in events.iter().filter(|e| {
            e.kind == "usage" && e.seq > since && e.card.is_some_and(|c| numbers.contains(&c))
        }) {
            let Some(local_card) = event.card else {
                continue;
            };
            let mut pairs = Vec::new();
            for (field, name) in [
                ("input_tokens", "in"),
                ("output_tokens", "out"),
                ("cost_usd", "cost"),
                ("seconds", "seconds"),
                ("model", "model"),
            ] {
                match event.data.get(field) {
                    Some(serde_json::Value::String(s)) => pairs.push(format!("{name}={s}")),
                    Some(v) if v.is_number() => pairs.push(format!("{name}={v}")),
                    _ => {}
                }
            }
            if !pairs.is_empty() {
                batch.push((format!("relay:{local_card}:{}", event.seq), pairs.join(" ")));
            }
        }
        if !batch.is_empty() {
            if let Err((_, why)) = super::client::send_usage_batch(card, &batch) {
                return fail(
                    5,
                    &format!("本地卡的用量没有转报上去:{why}。原样重跑本命令即可"),
                );
            }
        }
        let words = ["remote", "ack", &card.to_string(), "done", &line].map(str::to_string);
        if let Err((_, why)) = again(&repo, &words) {
            return fail(
                5,
                &format!("分支已推,但向上级的回执没有送出:{why}。原样重跑本命令即可"),
            );
        }
        println!("已向上级回执 #{card} done");
    } else {
        println!(
            "回执由主持发:octoscode olp remote ack {card} done \"{}\"",
            line.replace('"', "'")
        );
    }
    let draft = Draft {
        kind: "relayed".to_string(),
        card: None,
        actor: format!("外环({})", args.by.as_deref().unwrap_or("hub")),
        unit: None,
        key: Some(format!("relay:{card}:{}", parent.last_seq())),
        data: json!({
            "parent": { "card": card },
            "cards": live.iter().map(|l| l.number).collect::<Vec<_>>(),
            "sha": if pushed { head.as_str() } else { "" },
            "acked": args.ack,
        }),
    };
    let key = draft.key.clone();
    let written = Log::at(&args.log).append_with(|events| {
        if events.iter().any(|e| e.key == key) {
            return Ok::<_, String>(Vec::new());
        }
        Ok(vec![draft])
    });
    match written {
        Ok(_) => 0,
        Err(AppendError::Refused(why)) => fail(4, &why),
        Err(AppendError::Log(e)) => fail(4, &format!("交付已完成,但没有记进日志:{e}")),
    }
}

/// Hands one notice to the host's command: the sentence on stdin, what it
/// is about in `OLP_NOTIFY_KIND` and `OLP_NOTIFY_CARDS` (upper card numbers).
fn notify(command: &str, kind: &str, card: u64, sentence: &str) -> bool {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", command])
        .env("OLP_NOTIFY_KIND", kind)
        .env("OLP_NOTIFY_CARDS", card.to_string());
    let line = format!("{sentence}\n");
    match super::proc::run(cmd, Some(line.as_bytes()), Duration::from_secs(30)) {
        Ok(ran) if ran.code == Some(0) => true,
        _ => {
            eprintln!("olp relay watch: 通知命令没有成功,下一轮再试");
            false
        }
    }
}

fn watch(args: &Args, argv: &[String]) -> i32 {
    let prog = "olp relay watch";
    if args.notify.is_none() && !args.auto_ack {
        eprintln!("{prog}: --notify 与 --auto-ack 至少给一个\n{USAGE}");
        return 2;
    }
    if !args.rest.is_empty() {
        eprintln!("{prog}: 多余的参数: {}", args.rest.join(" "));
        return 2;
    }
    if args.log.is_empty() {
        eprintln!("{prog}: 缺少 --log <日志目录>\n{USAGE}");
        return 2;
    }
    let state_path = PathBuf::from(args.state.clone().unwrap_or_else(|| {
        format!(
            "{}.relay-watch.json",
            args.log.trim_end_matches(['/', '\\'])
        )
    }));
    let mut said: BTreeSet<String> = std::fs::read_to_string(&state_path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    // What `deliver` takes, as it was given here.
    let mut passed = Vec::new();
    let mut words = argv.iter();
    while let Some(word) = words.next() {
        if matches!(
            word.as_str(),
            "--repo" | "--from" | "--to" | "--base" | "--verified-by" | "--by" | "--log"
        ) {
            passed.push(word.clone());
            passed.extend(words.next().cloned());
        }
    }
    super::who::speak_as_tool();
    loop {
        let events = match Log::at(&args.log).read() {
            Ok(events) => events,
            Err(e) => {
                eprintln!("{prog}: {e}");
                return 4;
            }
        };
        let list = parents(&events);
        let mut due = BTreeSet::new();
        for parent in &list {
            for held in &parent.held {
                let seq = parent
                    .locals
                    .iter()
                    .find(|l| l.number == *held)
                    .map_or(0, |l| l.last_seq);
                let key = format!("held:{}:{held}:{seq}", parent.card);
                due.insert(key.clone());
                if said.contains(&key) {
                    continue;
                }
                let sentence = format!(
                    "上级卡 #{} 的本地卡 #{held} 回执了 blocked 或 wontdo:执行 octoscode olp relay status {} --log {} 查看,由你判断是打回、改派,还是向上级回执办不了",
                    parent.card, parent.card, args.log
                );
                match &args.notify {
                    Some(command) if !notify(command, "held", parent.card, &sentence) => {}
                    Some(_) => {
                        println!("已通知:{sentence}");
                        said.insert(key);
                    }
                    None => {
                        println!("{sentence}");
                        said.insert(key);
                    }
                }
            }
            if !parent.ready {
                continue;
            }
            let key = format!("ready:{}:{}", parent.card, parent.last_seq());
            due.insert(key.clone());
            if said.contains(&key) {
                continue;
            }
            if args.auto_ack {
                let mut words = vec![
                    "relay".to_string(),
                    "deliver".to_string(),
                    parent.card.to_string(),
                    "--ack".to_string(),
                ];
                words.extend(passed.iter().cloned());
                let here = PathBuf::from(".");
                match again(&here, &words) {
                    Ok(out) => {
                        println!("已自动交付上级 #{}:{}", parent.card, out.replace('\n', ";"));
                        said.insert(key);
                    }
                    // The answer did not go out, or the hub was away: the
                    // same run again finishes it.
                    Err((5 | 75, why)) => eprintln!(
                        "{prog}: 上级 #{} 的交付没有完成,下一轮再试:{why}",
                        parent.card
                    ),
                    Err((_, why)) => {
                        let sentence = format!(
                            "上级卡 #{} 自动交付没有成功,需要你处理:执行 octoscode olp relay deliver {} --ack --log {} 看原因",
                            parent.card, parent.card, args.log
                        );
                        eprintln!("{prog}: 上级 #{} 自动交付失败:{why}", parent.card);
                        let told = match &args.notify {
                            Some(command) => notify(command, "failed", parent.card, &sentence),
                            None => true,
                        };
                        if told {
                            said.insert(key);
                        }
                    }
                }
                continue;
            }
            let sentence = format!(
                "上级卡 #{} 的本地卡都已采认,可以交付:执行 octoscode olp relay deliver {} --ack --log {}",
                parent.card, parent.card, args.log
            );
            if let Some(command) = &args.notify {
                if notify(command, "ready", parent.card, &sentence) {
                    println!("已通知:{sentence}");
                    said.insert(key);
                }
            }
        }
        // What is no longer due is forgotten, so it can be said again
        // when it comes back.
        said.retain(|key| due.contains(key));
        if let Ok(text) = serde_json::to_string(&said) {
            if let Err(e) = super::proc::write_atomic(&state_path, text.as_bytes()) {
                eprintln!("{prog}: 记不下已通知的卡 {}: {e}", state_path.display());
            }
        }
        if args.once {
            return 0;
        }
        std::thread::sleep(Duration::from_secs(args.interval));
    }
}

fn init(args: &Args) -> i32 {
    let prog = "olp relay init";
    let fail = |code: i32, why: &str| {
        eprintln!("{prog}: {why}");
        code
    };
    let ([repo], Some(board), [from]) = (
        args.rest.as_slice(),
        args.board.as_deref(),
        // `--from` is a name everywhere else; here it is where the upper
        // repository is, so it is read from the raw value.
        std::slice::from_ref(&args.from),
    ) else {
        return fail(
            2,
            &format!("要一个裸仓库路径和 --board <日志目录>\n{USAGE}"),
        );
    };
    if from == "low" {
        return fail(2, "缺少 --from <上级仓库地址>");
    }
    let code = super::repo::run(
        "init",
        &[repo.clone(), "--board".to_string(), board.to_string()],
    );
    if code != 0 {
        return code;
    }
    let repo = PathBuf::from(repo);
    let base = &args.base;
    let refspec = format!("+refs/heads/{base}:refs/heads/{base}");
    if git(&repo, &["remote", "get-url", "up"]).is_ok() {
        if let Err(why) = git(&repo, &["remote", "set-url", "up", from]) {
            return fail(1, &why);
        }
    } else if let Err(why) = git(&repo, &["remote", "add", "up", from]) {
        return fail(1, &why);
    }
    let mut steps = vec![
        // Only the upper `main`: the upper `task/*` are the upper
        // cluster's card numbers, not ours.
        vec!["config", "remote.up.fetch", refspec.as_str()],
        vec!["config", "remote.up.tagOpt", "--no-tags"],
    ];
    if let Some(command) = &args.ssh_command {
        steps.push(vec!["config", "core.sshCommand", command.as_str()]);
    }
    steps.push(vec!["fetch", "--quiet", "up"]);
    let head = format!("refs/heads/{base}");
    steps.push(vec!["symbolic-ref", "HEAD", head.as_str()]);
    for step in steps {
        if let Err(why) = git(&repo, &step) {
            return fail(1, &why);
        }
    }
    println!(
        "下级仓库已就绪:{}(只跟上级的 {base};跟进用 git -C {} fetch up)",
        repo.display(),
        repo.display()
    );
    0
}

/// `argv` is what follows `olp relay`.
pub fn run(argv: &[String]) -> i32 {
    let Some((action, rest)) = argv.split_first() else {
        eprintln!("{USAGE}");
        return 2;
    };
    if matches!(action.as_str(), "-h" | "--help") {
        println!("{USAGE}");
        return 0;
    }
    if action == "open" {
        // A dispatch with the upper card written on it.
        let Some(parent) = card_number(rest.first()) else {
            if rest.iter().any(|w| w == "-h" || w == "--help") {
                println!("{USAGE}");
                return 0;
            }
            eprintln!("olp relay open: 第一个参数是上级卡号\n{USAGE}");
            return 2;
        };
        let mut words = rest[1..].to_vec();
        words.extend(["--parent".to_string(), parent.to_string()]);
        return super::dispatch::run(&words);
    }
    // `init --from` takes an address, which the name check would refuse.
    let parsed = if action == "init" {
        let mut from = None;
        let mut others = Vec::new();
        let mut words = rest.iter();
        while let Some(word) = words.next() {
            if word == "--from" {
                from = words.next().cloned();
            } else {
                others.push(word.clone());
            }
        }
        parse(&others).map(|args| {
            args.map(|mut args| {
                if let Some(from) = from {
                    args.from = from;
                }
                args
            })
        })
    } else {
        parse(rest)
    };
    let args = match parsed {
        Ok(Some(args)) => args,
        Ok(None) => {
            println!("{USAGE}");
            return 0;
        }
        Err(why) => {
            eprintln!("olp relay {action}: {why}\n{USAGE}");
            return 2;
        }
    };
    match action.as_str() {
        "status" => status(&args),
        "deliver" => deliver(&args),
        "watch" => watch(&args, rest),
        "init" => init(&args),
        other => {
            eprintln!("olp relay: 没有这个动作: {other}\n{USAGE}");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relay_rejects_fullwidth_parentheses_in_by() {
        for bad in ["hub（测试）", "a（b", "a）b", "a(b)"] {
            let argv = ["--log", "/tmp/log", "--by", bad].map(str::to_string);
            let err = parse(&argv).err().expect("should reject parens in --by");
            assert!(err.contains("不含括号"), "{bad:?}: {err}");
        }
    }
}

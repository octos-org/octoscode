//! `octoscode olp card dispatch <单元> --log <目录> …` — dispatch a card in
//! one step: is the unit healthy, can it run the reviewers the card names,
//! is it free, then write the card. The checks that read the log and the
//! write happen under the log's lock, so two dispatches cannot both find
//! the unit free.
//!
//! Delivery is the log itself: with `--wake <窗格>` the card names a pane
//! and sits in the unit's inbox, where the unit's watcher finds it
//! (`olp remote watch`). Nothing is typed into a pane from the hub.
//!
//! Exit codes: 0 dispatched (or already there, same key); 1 refused by a
//! rule, nothing written; 2 usage; 4 the log could not be read or written;
//! 6 the outer-duty lease is no longer valid.

use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use super::card::is_pane;
use super::inbox::{Partition, items};
use super::log::{AppendError, Draft, Event, Floor, Log};
use super::policy;
use super::unit;

const USAGE: &str = "用法: octoscode olp card dispatch <单元号|auto> --log <日志目录> --title <标题> [选项]  (正文从 stdin)
      octoscode olp card dispatch --replay <样本文件> [--policy 命令 | --policy-crate 目录] [--json]

  --impl AGENT        单元里由哪种内环实现
  --review A[,B…]     单元里由哪些内环对抗复验
  --avoid 文本        这张卡不许碰的东西(文件、目录、接口);可重复
  --verify-of M       这是 #M 的回测卡:不能派给做 #M 的那台单元
  --parent P          这张卡是上级卡 #P 拆出来的本地卡(下级 hub 上用,通常经 olp relay open)
  --wake 窗格         卡送到这台单元的这个窗格(进它的收件箱,由单元值守唤醒)
  --key K             幂等键;不给时由单元号、标题、正文与分工算出
  --by 署名           默认 hub
  --skip-health       不查单元健康,也不核对复验方(登记没部署时)
  --allow-busy        单元还占着别的卡也派
  --allow-backlog     等外环裁决的卡已到上限(olp tune 的 review_backlog_max)也派
  --allow-reviewers   复验方不在单元心跳里、或没登录也派(operator 点名时)
  --stale-after 秒    心跳多久算失联,默认 180
  --policy 命令       auto 选单元时改问外部策略(也可设 OLP_DISPATCH_POLICY);失败时退回内置规则
  --policy-crate 目录 用 Relax 从源码跑一个 Rust 策略包(需要 --features relax)
  --samples 文件      auto 选单元时把事实与判定记进样本(最多 2000 行;也可设 OLP_DISPATCH_SAMPLES)
  --replay 文件       不派卡,用样本里的事实重算并比较判定(全同退出码 0,有不同退出码 1)
  --json              以 JSON 输出结果

auto:只用于事件日志(--log),按候选单元的健康、复验方与占用自动挑一台(默认取字母序最前的合格单元,
或交由外部策略挑选并校验)。
Markdown 板:把 --log 换成 --board <板>(不支持 auto)。卡写进板里,--wake 经 herdr 往窗格发一句话;署名用
--signature(默认 外环(hub)),--date 指定标题里的日期;不核对复验方。退出码另有 5:已写板但
唤醒失败,原样重跑即可。
退出码:0 成功;1 被规则拒绝(或 --replay 有差异),未写入;2 用法;4 日志或样本读写失败;6 主审权已失效";

/// A samples file keeps this many lines; the older half goes when it is full.
const MAX_SAMPLES: usize = 2000;

/// Facts handed to a dispatch policy when choosing a unit for `auto`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Facts {
    title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    impl_by: Option<String>,
    #[serde(default)]
    review: Vec<String>,
    candidates: Vec<Candidate>,
}

/// One registered unit's state at dispatch time.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Candidate {
    unit: String,
    state: String,
    dispatchable: bool,
    #[serde(default)]
    kinds: Vec<String>,
    #[serde(default)]
    permission: String,
    #[serde(default)]
    reviewers: Vec<String>,
    open_cards: usize,
    #[serde(default)]
    missing_reviewers: Vec<String>,
    eligible: bool,
}

/// What a dispatch rule or policy decides.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Decision {
    unit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

/// One line of a dispatch samples file: what was known and what was decided.
#[derive(Serialize, Deserialize)]
struct Sample {
    ts: String,
    facts: Facts,
    builtin: Decision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    policy: Option<Decision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    policy_error: Option<String>,
}

/// Built-in selection rule: pick the first eligible candidate sorted by unit name.
fn builtin(facts: &Facts) -> Decision {
    let chosen = facts
        .candidates
        .iter()
        .filter(|c| c.eligible)
        .map(|c| c.unit.as_str())
        .min()
        .map(str::to_string);
    Decision {
        unit: chosen,
        reason: None,
    }
}

/// Ask an external policy to choose a unit. It may only pick an eligible
/// candidate from `facts.candidates` (or explicitly return `{"unit": null}`
/// with an optional short single-line reason); anything else is refused and
/// the caller falls back to [`builtin`].
fn ask_policy(source: &policy::Source, facts: &Facts) -> Result<Decision, String> {
    let input = serde_json::to_vec(facts).map_err(|e| e.to_string())?;
    let line = policy::ask(source, input)?;
    let raw: serde_json::Value =
        serde_json::from_str(&line).map_err(|e| format!("输出不是约定的 JSON: {e}"))?;
    if !raw.as_object().is_some_and(|obj| obj.contains_key("unit")) {
        return Err("输出缺少 unit 字段".to_string());
    }
    let decision: Decision =
        serde_json::from_value(raw).map_err(|e| format!("输出不是约定的 JSON: {e}"))?;
    if let Some(reason) = &decision.reason {
        if reason.chars().count() > 200 || reason.contains(['\n', '\r']) {
            return Err("reason 必须是不超过 200 字的单行".to_string());
        }
    }
    if let Some(unit) = &decision.unit {
        match facts.candidates.iter().find(|c| &c.unit == unit) {
            None => return Err(format!("单元 {unit} 不在候选列表里")),
            Some(c) if !c.eligible => return Err(format!("单元 {unit} 不符合派卡条件")),
            Some(_) => {}
        }
    }
    Ok(decision)
}

/// Append one sample to `path`, keeping at most `MAX_SAMPLES` lines.
fn record_sample(path: &Path, sample: &Sample) -> Result<(), String> {
    let old = std::fs::read_to_string(path).unwrap_or_default();
    let mut lines: Vec<&str> = old.lines().filter(|l| !l.trim().is_empty()).collect();
    let line = serde_json::to_string(sample).map_err(|e| e.to_string())?;
    if lines.len() >= MAX_SAMPLES {
        lines.drain(..lines.len() - MAX_SAMPLES / 2);
    }
    lines.push(&line);
    let body = lines.join("\n") + "\n";
    super::proc::write_atomic(path, body.as_bytes()).map_err(|e| e.to_string())
}

/// How two dispatch decisions on the same facts differ.
fn differences(ours: &Decision, theirs: &Decision, names: (&str, &str)) -> Vec<String> {
    if ours.unit == theirs.unit {
        return Vec::new();
    }
    let show = |d: &Decision| match (&d.unit, d.reason.as_deref().filter(|r| !r.is_empty())) {
        (Some(unit), Some(reason)) => format!("{unit}({reason})"),
        (Some(unit), None) => unit.clone(),
        (None, Some(reason)) => format!("不派({reason})"),
        (None, None) => "不派".to_string(),
    };
    vec![format!(
        "{}选 {},{}选 {}",
        names.0,
        show(ours),
        names.1,
        show(theirs)
    )]
}

/// `--replay`: decide again on recorded dispatch samples and compare.
fn replay(prog: &str, file: &str, source: Option<&policy::Source>, as_json: bool) -> i32 {
    let text = match std::fs::read_to_string(file) {
        Ok(text) => text,
        Err(e) => {
            eprintln!("{prog}: 读不了样本文件 {file}: {e}");
            return 4;
        }
    };
    let names = match source {
        Some(_) => ("内置规则", "策略"),
        None => ("这个版本的内置规则", "当时的判定"),
    };
    let (mut total, mut same) = (0usize, 0usize);
    let mut differing = Vec::new();
    for (index, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let sample: Sample = match serde_json::from_str(line) {
            Ok(sample) => sample,
            Err(e) => {
                eprintln!("{prog}: 样本文件第 {} 行不是样本: {e}", index + 1);
                return 4;
            }
        };
        total += 1;
        let ours = builtin(&sample.facts);
        let found = match source {
            Some(source) => match ask_policy(source, &sample.facts) {
                Ok(theirs) => differences(&ours, &theirs, names),
                Err(why) => vec![format!("策略没有给出可用的判定({why})")],
            },
            None => {
                let then = sample.policy.as_ref().unwrap_or(&sample.builtin);
                differences(&ours, then, names)
            }
        };
        if found.is_empty() {
            same += 1;
        } else {
            differing.push((index + 1, sample.ts, found));
        }
    }
    if as_json {
        let list: Vec<_> = differing
            .iter()
            .map(|(line, ts, found)| json!({"line": line, "ts": ts, "differences": found}))
            .collect();
        println!(
            "{}",
            json!({"samples": total, "same": same, "differing": list})
        );
    } else {
        println!(
            "{total} 份样本:{same} 份一致,{} 份不同({} 对 {})",
            differing.len(),
            names.0,
            names.1
        );
        for (line, ts, found) in &differing {
            for difference in found {
                println!("  第 {line} 行({ts}):{difference}");
            }
        }
    }
    if differing.is_empty() { 0 } else { 1 }
}

/// Build the candidate facts from registered units' health and current open cards.
fn gather_facts(
    args: &Args,
    events: &[Event],
    floor: &Floor,
    today: chrono::NaiveDate,
) -> Result<Facts, String> {
    let mut scan = super::cards::scan(events);
    let verify_author: Option<String> = if let Some(original) = args.verify_of {
        match scan.entries.get(&original) {
            Some(entry) => entry.unit.clone(),
            None => match floor.gone.get(&original) {
                Some(gone) => gone.unit.clone(),
                None => return Err(format!("没有 #{original},无法派它的回测卡")),
            },
        }
    } else {
        None
    };
    let open_items = items(&mut scan, today, |_| true);
    let mut candidates = Vec::new();
    for record in unit::report(args.stale_after) {
        let Some(name) = record.get("unit").and_then(|v| v.as_str()) else {
            continue;
        };
        let state = record
            .get("state")
            .and_then(|v| v.as_str())
            .unwrap_or("stale")
            .to_string();
        let is_cluster = record.get("cluster").is_some_and(|c| c.is_object());
        let cluster_role_conflict =
            is_cluster && (args.implementer.is_some() || !args.review.is_empty());
        let same_author = verify_author.as_deref() == Some(name);
        let dispatchable = (args.skip_health
            || record
                .get("dispatchable")
                .and_then(|v| v.as_bool())
                .unwrap_or(false))
            && !same_author
            && !cluster_role_conflict;
        let kinds: Vec<String> = record
            .get("agents")
            .and_then(|v| v.as_array())
            .map(|list| {
                list.iter()
                    .filter_map(|a| a.get("kind").and_then(|k| k.as_str()).map(str::to_string))
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect()
            })
            .unwrap_or_default();
        let permission = record
            .get("permission")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string();
        let reviewers: Vec<String> = unit::reviewers_of(&record)
            .into_iter()
            .filter(|(_, installed, logged_in)| *installed && *logged_in != Some(false))
            .map(|(kind, _, _)| kind)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let open_cards = open_items
            .iter()
            .filter(|i| i.partition != Partition::Settled && i.unit.as_deref() == Some(name))
            .count();
        let missing = if args.skip_health || args.allow_reviewers {
            Vec::new()
        } else {
            missing_reviewers(&record, &args.review)
        };
        let eligible = dispatchable && missing.is_empty() && (args.allow_busy || open_cards == 0);
        candidates.push(Candidate {
            unit: name.to_string(),
            state,
            dispatchable,
            kinds,
            permission,
            reviewers,
            open_cards,
            missing_reviewers: missing,
            eligible,
        });
    }
    candidates.sort_by(|a, b| a.unit.cmp(&b.unit));
    Ok(Facts {
        title: args.title.clone(),
        impl_by: args.implementer.clone(),
        review: args.review.clone(),
        candidates,
    })
}

/// Explain why no unit could be picked automatically.
fn no_eligible_summary(facts: &Facts, reason: Option<&str>) -> String {
    if let Some(reason) = reason.filter(|r| !r.is_empty()) {
        return format!("没有可派的单元(策略拒绝:{reason})");
    }
    if facts.candidates.is_empty() {
        return "没有已登记的单元,无法自动派卡".to_string();
    }
    let details: Vec<String> = facts
        .candidates
        .iter()
        .map(|c| {
            let mut why = Vec::new();
            if !c.dispatchable {
                why.push(unit::state_zh(&c.state).to_string());
            }
            if !c.missing_reviewers.is_empty() {
                why.push(format!("缺复验方({})", c.missing_reviewers.join("、")));
            }
            if c.open_cards > 0 {
                why.push(format!("正忙({} 张未了结)", c.open_cards));
            }
            if why.is_empty() {
                format!("{}: 不可派", c.unit)
            } else {
                format!("{}: {}", c.unit, why.join(","))
            }
        })
        .collect();
    format!("没有符合条件的单元可派:{}", details.join("; "))
}

#[derive(Default)]
struct Args {
    unit: String,
    log: String,
    title: String,
    by: Option<String>,
    key: Option<String>,
    implementer: Option<String>,
    review: Vec<String>,
    avoid: Vec<String>,
    verify_of: Option<u64>,
    /// The upper cluster's card this local card is a part of (`olp relay`).
    parent: Option<u64>,
    pane: Option<String>,
    stale_after: u64,
    skip_health: bool,
    allow_busy: bool,
    allow_backlog: bool,
    allow_reviewers: bool,
    json: bool,
    /// A Markdown board instead of an event log.
    board: Option<String>,
    /// The date in a Markdown card's heading (default: today).
    date: Option<String>,
    /// External policy for `auto` unit selection or `--replay`.
    policy: Option<policy::Source>,
    /// Path to record dispatch samples for `auto`.
    samples: Option<PathBuf>,
    /// Offline replay mode over a recorded samples file.
    replay: Option<String>,
}

fn parse(argv: &[String]) -> Result<Option<Args>, String> {
    let mut args = Args {
        stale_after: unit::DEFAULT_STALE,
        policy: std::env::var("OLP_DISPATCH_POLICY")
            .ok()
            .filter(|p| !p.is_empty())
            .map(policy::Source::Command),
        samples: std::env::var("OLP_DISPATCH_SAMPLES")
            .ok()
            .filter(|p| !p.is_empty())
            .map(PathBuf::from),
        ..Args::default()
    };
    let mut rest = Vec::new();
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
            "--skip-health" => args.skip_health = true,
            "--allow-busy" => args.allow_busy = true,
            "--allow-backlog" => args.allow_backlog = true,
            "--allow-reviewers" => args.allow_reviewers = true,
            "--log" => args.log = value()?,
            "--board" => args.board = Some(value()?),
            "--date" => args.date = Some(value()?),
            "--title" => args.title = value()?.trim().to_string(),
            "--by" | "--signature" => args.by = Some(value()?),
            "--key" => args.key = Some(value()?),
            "--impl" => args.implementer = Some(value()?.trim().to_string()),
            "--wake" | "--pane" => args.pane = Some(value()?),
            "--avoid" => args.avoid.push(value()?.trim().to_string()),
            "--review" => {
                args.review = value()?
                    .split(',')
                    .map(|r| r.trim().to_string())
                    .filter(|r| !r.is_empty())
                    .collect();
            }
            "--verify-of" => {
                args.verify_of = Some(
                    value()?
                        .trim_start_matches('#')
                        .parse::<u64>()
                        .ok()
                        .filter(|n| *n > 0)
                        .ok_or("--verify-of 要一个卡号")?,
                );
            }
            "--parent" => {
                args.parent = Some(
                    value()?
                        .trim_start_matches('#')
                        .parse::<u64>()
                        .ok()
                        .filter(|n| *n > 0)
                        .ok_or("--parent 要一个上级卡号")?,
                );
            }
            "--stale-after" => {
                args.stale_after = value()?
                    .parse::<u64>()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or("--stale-after 必须是正整数")?;
            }
            "--policy" => {
                args.policy = Some(policy::Source::Command(value()?));
            }
            "--policy-crate" => {
                let dir = value()?;
                args.policy =
                    Some(policy::package(&dir).map_err(|why| format!("--policy-crate: {why}"))?);
            }
            "--samples" => {
                args.samples = Some(PathBuf::from(value()?));
            }
            "--replay" => {
                args.replay = Some(value()?);
            }
            other if other.starts_with("--") => return Err(format!("不认识的参数: {other}")),
            other => rest.push(other.to_string()),
        }
    }
    if args.replay.is_some() {
        if !rest.is_empty() || !args.log.is_empty() || args.board.is_some() {
            return Err("--replay 不读日志也不派卡,不要再给单元号、--log 或 --board".to_string());
        }
        return Ok(Some(args));
    }
    match rest.as_slice() {
        [unit] => args.unit = unit.clone(),
        [] => return Err("缺少单元号".to_string()),
        more => return Err(format!("多余的参数: {}", more[1..].join(" "))),
    }
    match (args.log.is_empty(), &args.board) {
        (true, None) => return Err("缺少 --log <日志目录> 或 --board <黑板文件>".to_string()),
        (false, Some(_)) => return Err("--log 与 --board 只能给一个".to_string()),
        _ => {}
    }
    if args.board.is_some() && args.unit == "auto" {
        return Err("auto 只用于事件日志(--log),Markdown 板请直接指定单元号".to_string());
    }
    if args.unit == "auto" && args.pane.is_some() {
        return Err("auto 不能与 --pane / --wake 同用:窗格属于某台指定单元的 herdr".to_string());
    }
    let single = |s: &str| !s.trim().is_empty() && !s.contains(['\n', '\r']);
    if !single(&args.title) {
        return Err("--title 必须是非空的单行".to_string());
    }
    if args
        .implementer
        .as_deref()
        .is_some_and(unit::is_disallowed_inner_agent)
        || args
            .review
            .iter()
            .any(|r| unit::is_disallowed_inner_agent(r))
    {
        return Err("禁止将 agy 作为内环或复验方使用(违反 Antigravity 消费级服务条款)".to_string());
    }
    for name in std::iter::once(&args.unit)
        .chain(&args.implementer)
        .chain(&args.review)
    {
        if !unit::is_unit(name) {
            return Err(format!(
                "名字不合法: {name}(小写字母开头,小写字母、数字、连字符,最长 32)"
            ));
        }
    }
    let mut unique = args.review.clone();
    unique.sort();
    unique.dedup();
    if unique.len() != args.review.len() {
        return Err("--review 里有重复的内环".to_string());
    }
    if args.implementer.is_some() && args.review.is_empty() {
        return Err(
            "指定了 --impl 就要用 --review 指定至少一个复验方:单元复验通过才交回".to_string(),
        );
    }
    if let Some(bad) = args.avoid.iter().find(|a| !single(a) || a.len() > 400) {
        return Err(format!("--avoid 必须是非空的单行,最长 400 字节: {bad}"));
    }
    if let Some(pane) = args.pane.as_deref().filter(|p| !is_pane(p)) {
        return Err(format!(
            "--wake 不是合法的窗格标识: {pane}(字母或数字开头,字母、数字、_ . : -,最长 128)"
        ));
    }
    if let Some(key) = &args.key {
        let ok = !key.is_empty()
            && key.len() <= 200
            && key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._:/@+=-".contains(c));
        if !ok {
            return Err("--key 只允许 [A-Za-z0-9._:/@+=-],最长 200".to_string());
        }
    }
    if args.board.is_some() && args.parent.is_some() {
        return Err("--parent 只用于事件日志(--log)".to_string());
    }
    if args.board.is_some() {
        // On a Markdown board the signature is the whole `外环(…)` text.
        let signature = args.by.as_deref().unwrap_or("外环(hub)").trim();
        if !single(signature) {
            return Err("--signature 必须是非空的单行".to_string());
        }
        args.by = Some(signature.to_string());
        return Ok(Some(args));
    }
    let by = args.by.as_deref().unwrap_or("hub").trim();
    if !single(by) || super::card::has_parens(by) {
        return Err("--by 必须是非空的单行,不含括号".to_string());
    }
    args.by = Some(by.to_string());
    Ok(Some(args))
}

/// Why this unit cannot run a reviewer the card names, from its last
/// heartbeat: the reviewer CLIs it reported, and the inner loops herdr had.
fn missing_reviewers(beat: &serde_json::Value, review: &[String]) -> Vec<String> {
    let reported = unit::reviewers_of(beat);
    let running: Vec<&str> = beat
        .get("agents")
        .and_then(|v| v.as_array())
        .map(|list| {
            list.iter()
                .filter_map(|a| a.get("kind").and_then(|k| k.as_str()))
                .collect()
        })
        .unwrap_or_default();
    review
        .iter()
        .filter_map(|name| {
            match reported.iter().find(|(kind, _, _)| kind == name) {
                Some((_, false, _)) => Some(format!("{name} 未安装")),
                Some((_, true, Some(false))) => Some(format!("{name} 未登录")),
                Some(_) => None,
                // Not a CLI the heartbeat probes: fine when one is running.
                None if running.contains(&name.as_str()) => None,
                None => Some(format!("{name} 不在心跳里")),
            }
        })
        .collect()
}

/// Wake the unit's pane for card `number`: one sentence that says where the
/// card is. `Err` is why herdr did not take it.
fn wake(args: &Args, pane: &str, number: u64) -> Result<(), String> {
    // The unit reads a mirror that was last synced before this card was
    // written, so the wake names the sync as the first step, as a command
    // that runs from any directory.
    let sync = "octoscode olp remote mirror(不可用时:python3 \"$(cat ~/.octos/outer/octoscode-home)/scripts/olp-board-remote.py\" mirror)";
    let message = if args.implementer.is_some() || !args.review.is_empty() {
        // The pane woken for a card with roles is the unit host, who
        // organises the work rather than doing it.
        format!(
            "黑板新条目 #{number} 派给本单元,指定实现方 {}、复验方 {}。你是单元主持,不要自己实现:按 $(cat ~/.octos/outer/octoscode-home)/skills/octoloop/AGENTS.md 的「模式 unit」组织实现与对抗复验,全部复验通过才推送并向 hub 回执。第一步同步镜像:{sync}",
            args.implementer.as_deref().unwrap_or("(由你定)"),
            if args.review.is_empty() {
                "(由你定)".to_string()
            } else {
                args.review.join("、")
            }
        )
    } else {
        format!("黑板新条目 #{number} 派给本单元。先同步本机的黑板镜像:{sync},再读 #{number} 执行")
    };
    let herdr = std::env::var("OLP_HERDR")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "herdr".to_string());
    let mut cmd = std::process::Command::new(herdr);
    // A unit registered with this machine's hostname has its panes in the
    // local herdr, not on a saved herdr machine.
    if unit::is_local(&args.unit) != Some(true) {
        cmd.args(["--machine", &args.unit]);
    }
    cmd.args(["agent", "prompt", pane, &message]);
    let limit = super::proc::cmd_limit(std::time::Duration::from_secs(15));
    match super::proc::run(cmd, None, limit) {
        Ok(ran) if ran.code == Some(0) => Ok(()),
        Ok(ran) => {
            let said = ran.stderr_text().trim().to_string();
            Err(if said.is_empty() {
                ran.stdout_text().trim().to_string()
            } else {
                said
            })
        }
        Err(super::proc::RunError::Timeout) => Err("herdr 超时".to_string()),
        Err(super::proc::RunError::Spawn(e)) => Err(e.to_string()),
    }
}

/// Dispatch on a Markdown board: the same checks, the card appended under
/// the board's lock, and the unit's pane woken through herdr.
///
/// Exit codes here: 0; 1 refused, nothing written; 2 usage; 4 the board
/// could not be written; 5 written but the wake failed (run it again: the
/// key is on the board, so only the wake is repeated); 6 lease invalid.
fn on_board(args: &Args, raw_body: &str) -> i32 {
    let prog = "olp-dispatch";
    let fail = |code: i32, why: String| {
        eprintln!("{prog}: {why}");
        code
    };
    let target = &args.unit;
    let board = std::path::Path::new(args.board.as_deref().unwrap_or_default());
    if !board.is_file() {
        return fail(2, format!("黑板不存在: {}", board.display()));
    }
    let date = match &args.date {
        Some(text) => match chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d") {
            Ok(date) => date,
            Err(_) => return fail(2, format!("--date 不是合法日期: {text}")),
        },
        None => chrono::Local::now().date_naive(),
    };
    let key = args.key.clone().unwrap_or_else(|| {
        let roles = if args.implementer.is_some() || !args.review.is_empty() {
            format!(
                "\nimpl={}\nreview={}",
                args.implementer.as_deref().unwrap_or(""),
                args.review.join(",")
            )
        } else {
            String::new()
        };
        let said = format!("{target}\n{}\n{raw_body}{roles}", args.title);
        let digest = Sha256::digest(said.as_bytes());
        let hex: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
        format!("dispatch:{target}:{hex}")
    });
    let existing = super::append::number_for_key(board, &key);
    let number = match existing {
        Some(number) => number,
        None => {
            if !args.skip_health {
                let why = match unit::health(target, args.stale_after) {
                    None => Some(format!("olp-unit: 单元未登记: {target}")),
                    Some(h) if h.state != "healthy" => Some(format!(
                        "{target} {},不要派卡:{}",
                        unit::state_zh(h.state),
                        h.reasons.join(";")
                    )),
                    Some(_) => None,
                };
                if let Some(why) = why {
                    return fail(1, format!("单元 {target} 现在不能接卡:{why}"));
                }
            }
            let text = match std::fs::read(board) {
                Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                Err(e) => return fail(2, format!("读不了黑板: {e}")),
            };
            let mut scan = super::board::scan(&text);
            if let Some(original) = args.verify_of {
                match scan.entries.get(&original) {
                    None => {
                        return fail(1, format!("板上没有 #{original},无法派它的回测卡"));
                    }
                    Some(entry) if entry.unit.as_deref() == Some(target) => {
                        return fail(
                            1,
                            format!("#{original} 就是 {target} 做的,回测卡要派给另一台单元"),
                        );
                    }
                    Some(_) => {}
                }
            }
            if !args.allow_busy {
                let held: Vec<String> =
                    items(&mut scan, date, |e| e.unit.as_deref() == Some(target))
                        .into_iter()
                        .filter(|i| i.partition != Partition::Settled)
                        .map(|i| format!("#{}", i.number))
                        .collect();
                if !held.is_empty() {
                    return fail(
                        1,
                        format!(
                            "单元 {target} 正忙:还占着 {}。等它了结,或加 --allow-busy",
                            held.join("、")
                        ),
                    );
                }
            }
            let mut entry = format!(
                "### {{N}}. {}({date},{})\nunit: {target}\n",
                args.title,
                args.by.as_deref().unwrap_or("外环(hub)")
            );
            if let Some(original) = args.verify_of {
                entry.push_str(&format!("verify-of: #{original}\n"));
            }
            if let Some(implementer) = &args.implementer {
                entry.push_str(&format!("impl: {implementer}\n"));
            }
            if !args.review.is_empty() {
                entry.push_str(&format!("review: {}\n", args.review.join(", ")));
            }
            for avoid in &args.avoid {
                entry.push_str(&format!("avoid: {avoid}\n"));
            }
            entry.push_str(&format!("\n{}\n", raw_body.trim_end_matches('\n')));
            match super::append::append_entry(board, Some(&key), entry.into_bytes()) {
                Ok(super::append::Written::Numbered(n))
                | Ok(super::append::Written::Already(Some(n))) => n,
                Ok(_) => return fail(4, "写板失败: 没有得到编号".to_string()),
                Err((6, _)) => return 6,
                Err((_, why)) => return fail(4, format!("写板失败: {why}")),
            }
        }
    };
    let created = existing.is_none();
    let woken = args.pane.as_deref().map(|pane| wake(args, pane, number));
    if args.json {
        println!(
            "{}",
            json!({
                "number": number,
                "unit": target,
                "created": created,
                "key": key,
                "woken": woken.as_ref().map(Result::is_ok),
                "watch_token": format!("本地复验通过(#{number})"),
            })
        );
    } else {
        if created {
            println!("已派出 #{number} → {target}");
        } else {
            println!("#{number} 已在板上(同一个键),没有重复派卡");
        }
        if let (Some(Ok(())), Some(pane)) = (&woken, &args.pane) {
            println!("已唤醒 {target} 的窗格 {pane}");
        }
        println!("挂哨标记:本地复验通过(#{number})");
        println!("{number}");
    }
    if let Some(Err(why)) = woken {
        eprintln!(
            "{prog}: #{number} 已写板,但唤醒 {target} 失败:{why}。原样重跑本命令即可补做唤醒"
        );
        return 5;
    }
    0
}

fn default_dispatch_key(scope: &str, args: &Args, body: &str) -> String {
    // What is dispatched: the unit (or "auto"), the card, and who does what.
    // The same card with other reviewers is a different dispatch.
    let mut said = format!("{scope}\n{}\n{body}", args.title);
    if args.implementer.is_some() || !args.review.is_empty() {
        said.push_str(&format!(
            "\nimpl={}\nreview={}",
            args.implementer.as_deref().unwrap_or(""),
            args.review.join(",")
        ));
    }
    for avoid in &args.avoid {
        said.push_str(&format!("\navoid={avoid}"));
    }
    // The same text under another upper card is another card.
    if let Some(parent) = args.parent {
        said.push_str(&format!("\nparent={parent}"));
    }
    let digest = Sha256::digest(said.as_bytes());
    let hex: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    format!("dispatch:{scope}:{hex}")
}

/// `argv` is what follows `olp card dispatch`.
pub fn run(argv: &[String]) -> i32 {
    let prog = "olp card dispatch";
    let args = match parse(argv) {
        Ok(Some(args)) => args,
        Ok(None) => {
            println!("{USAGE}");
            return 0;
        }
        Err(why) => {
            eprintln!("{prog}: {why}\n{USAGE}");
            return 2;
        }
    };
    if let Some(file) = &args.replay {
        return replay(prog, file, args.policy.as_ref(), args.json);
    }
    let mut body = String::new();
    if std::io::stdin().read_to_string(&mut body).is_err() || body.trim().is_empty() {
        eprintln!("{prog}: 正文为空(从 stdin 喂)");
        return 2;
    }
    if args.board.is_some() {
        return on_board(&args, &body);
    }
    let body = format!("{}\n", body.trim_end_matches(['\n', '\r']));
    if let Err(code) = super::duty::gate(prog) {
        return code;
    }
    let log = Log::at(&args.log);
    let today = chrono::Local::now().date_naive();
    let mut policy_reason: Option<String> = None;
    let (target, key) = if args.unit == "auto" {
        // Compute the effective key WITHOUT the chosen unit so retrying the
        // same `auto` command reuses the original card instead of picking
        // another unit and creating a duplicate.
        let key = args
            .key
            .clone()
            .unwrap_or_else(|| default_dispatch_key("auto", &args, &body));
        let events = match log.read() {
            Ok(events) => events,
            Err(e) => {
                eprintln!("{prog}: {e}");
                return 4;
            }
        };
        let floor = match log.floor() {
            Ok(floor) => floor,
            Err(e) => {
                eprintln!("{prog}: {e}");
                return 4;
            }
        };
        let existing_unit = events
            .iter()
            .find(|e| e.key.as_deref() == Some(key.as_str()) && e.kind == "dispatched")
            .and_then(|e| e.unit.clone())
            .or_else(|| {
                floor
                    .card_of_key(&key)
                    .and_then(|n| floor.gone.get(&n))
                    .and_then(|g| g.unit.clone())
            });
        let unit = if let Some(unit) = existing_unit {
            unit
        } else {
            let facts = match gather_facts(&args, &events, &floor, today) {
                Ok(facts) => facts,
                Err(why) => {
                    eprintln!("{prog}: {why},未写入");
                    return 1;
                }
            };
            let ours = builtin(&facts);
            let asked = args
                .policy
                .as_ref()
                .map(|source| ask_policy(source, &facts));
            if let Some(Err(why)) = &asked {
                eprintln!("{prog}: 策略没有给出可用的判定({why}),改用内置规则");
            }
            if let Some(path) = &args.samples {
                let (theirs, failed) = match &asked {
                    Some(Ok(decision)) => (Some(decision.clone()), None),
                    Some(Err(why)) => (None, Some(why.clone())),
                    None => (None, None),
                };
                let sample = Sample {
                    ts: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                    facts: facts.clone(),
                    builtin: ours.clone(),
                    policy: theirs,
                    policy_error: failed,
                };
                if let Err(e) = record_sample(path, &sample) {
                    eprintln!("{prog}: 记不下样本 {}: {e}", path.display());
                }
            }
            let decision = match asked {
                Some(Ok(decision)) => decision,
                _ => ours,
            };
            let Some(chosen) = decision.unit else {
                eprintln!(
                    "{prog}: {},未写入",
                    no_eligible_summary(&facts, decision.reason.as_deref())
                );
                return 1;
            };
            policy_reason = decision.reason.filter(|r| !r.is_empty());
            chosen
        };
        (unit, key)
    } else {
        let target = args.unit.clone();
        let key = args
            .key
            .clone()
            .unwrap_or_else(|| default_dispatch_key(&target, &args, &body));
        (target, key)
    };
    let target = &target;
    let mut data = json!({
        "title": args.title,
        "body": body,
        "impl": args.implementer,
        "review": args.review,
        "pane": args.pane,
    });
    if !args.avoid.is_empty() {
        data["avoid"] = json!(args.avoid);
    }
    if let Some(original) = args.verify_of {
        data["verify_of"] = json!(original);
    }
    if let Some(parent) = args.parent {
        data["parent"] = json!({ "card": parent });
    }
    let mut reused: Option<u64> = None;
    let result = log.append_with_floor(|events, floor| {
        if let Some(first) = events.iter().find(|e| e.key.as_ref() == Some(&key)) {
            // The same key is the same card, or it is a mistake.
            if first.kind != "dispatched" || first.unit.as_ref() != Some(target) {
                return Err(format!(
                    "键 {key} 已绑定 #{},与本次派卡不符",
                    first.card.unwrap_or(0)
                ));
            }
            // A voided card does not come back: saying "already there"
            // would leave the outer loop waiting on a card nobody will do.
            let voided = events
                .iter()
                .any(|e| e.kind == "voided" && e.card == first.card);
            if voided {
                return Err(format!(
                    "键 {key} 的 #{} 已作废,不会重新生效;要重派请改标题或正文,或给一个新的 --key",
                    first.card.unwrap_or(0)
                ));
            }
            reused = first.card;
            return Ok(Vec::new());
        }
        // A card that is only in the archive keeps its number and its key.
        if let Some(archived) = floor.card_of_key(&key) {
            reused = Some(archived);
            return Ok(Vec::new());
        }
        if !args.skip_health {
            let Some(health) = unit::health(target, args.stale_after) else {
                return Err(format!("单元 {target} 现在不能接卡:单元未登记"));
            };
            if health.state != "healthy" {
                return Err(format!(
                    "单元 {target} 现在不能接卡:{},{}",
                    unit::state_zh(health.state),
                    health.reasons.join(";")
                ));
            }
            // A unit that is a whole cluster decides its own division of
            // work: the upper card constrains the result only.
            let is_cluster = health
                .beat
                .as_ref()
                .is_some_and(|beat| beat.get("cluster").is_some_and(|c| c.is_object()));
            if is_cluster && (args.implementer.is_some() || !args.review.is_empty()) {
                return Err(format!(
                    "单元 {target} 是一个下级集群:实现方和复验方由它的主持在拆卡时定,去掉 --impl 和 --review"
                ));
            }
            if !args.allow_reviewers {
                let missing = health
                    .beat
                    .as_ref()
                    .map(|beat| missing_reviewers(beat, &args.review))
                    .unwrap_or_default();
                if !missing.is_empty() {
                    return Err(format!(
                        "单元 {target} 跑不了这张卡的复验方:{}。换复验方,或加 --allow-reviewers",
                        missing.join("、")
                    ));
                }
            }
        }
        let mut scan = super::cards::scan(events);
        if let Some(original) = args.verify_of {
            let done_by = match scan.entries.get(&original) {
                Some(entry) => entry.unit.as_deref(),
                None => match floor.gone.get(&original) {
                    Some(gone) => gone.unit.as_deref(),
                    None => return Err(format!("没有 #{original},无法派它的回测卡")),
                },
            };
            if done_by == Some(target) {
                return Err(format!(
                    "#{original} 就是 {target} 做的,回测卡要派给另一台单元"
                ));
            }
        }
        if !args.allow_busy {
            let held: Vec<String> = items(&mut scan, today, |e| e.unit.as_deref() == Some(target))
                .into_iter()
                .filter(|i| i.partition != Partition::Settled)
                .map(|i| format!("#{}", i.number))
                .collect();
            if !held.is_empty() {
                return Err(format!(
                    "单元 {target} 正忙:还占着 {}。等它了结,或加 --allow-busy",
                    held.join("、")
                ));
            }
        }
        // The outer loop is the narrow place: past its backlog limit a
        // new card would only wait behind the ones already answered.
        let cap = super::tune::value(events, "review_backlog_max");
        if cap > 0 && !args.allow_backlog {
            let waiting = items(&mut scan, today, |_| true)
                .into_iter()
                .filter(|i| i.partition == Partition::Inbox)
                .count() as u64;
            if waiting >= cap {
                return Err(format!(
                    "等外环裁决的卡已有 {waiting} 张(上限 review_backlog_max = {cap}):先处理收件箱,或加 --allow-backlog"
                ));
            }
        }
        let next = events
            .iter()
            .filter(|e| e.kind == "dispatched")
            .filter_map(|e| e.card)
            .max()
            .unwrap_or(0)
            .max(floor.max_card)
            + 1;
        Ok(vec![Draft {
            kind: "dispatched".to_string(),
            card: Some(next),
            actor: format!("外环({})", args.by.as_deref().unwrap_or("hub")),
            unit: Some(target.clone()),
            key: Some(key.clone()),
            data: data.clone(),
        }])
    });
    let written = match result {
        Ok(written) => written,
        Err(AppendError::Refused(why)) => {
            eprintln!("{prog}: {why},未写入");
            return 1;
        }
        Err(AppendError::Log(e)) => {
            eprintln!("{prog}: {e}");
            return 4;
        }
    };
    let created = !written.is_empty();
    let Some(number) = written.first().and_then(|e| e.card).or(reused) else {
        eprintln!("{prog}: 没有得到卡号");
        return 4;
    };
    if args.json {
        let mut out = json!({
            "number": number,
            "unit": target,
            "created": created,
            "key": key,
            "pane": args.pane,
        });
        if let Some(reason) = &policy_reason {
            out["reason"] = json!(reason);
        }
        println!("{out}");
        return 0;
    }
    if created {
        println!("已派出 #{number} → {target}");
        if let Some(reason) = &policy_reason {
            println!("策略理由:{reason}");
        }
        if let Some(pane) = &args.pane {
            println!("已进 {target} 的收件箱(窗格 {pane}),由单元值守唤醒");
        }
    } else {
        println!("#{number} 已在日志里(同一个键),没有重复派卡");
    }
    println!("{number}");
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(unit: &str, eligible: bool) -> Candidate {
        Candidate {
            unit: unit.to_string(),
            state: if eligible { "healthy" } else { "degraded" }.to_string(),
            dispatchable: eligible,
            kinds: vec!["octoscode".to_string()],
            permission: "full".to_string(),
            reviewers: vec!["codex".to_string()],
            open_cards: 0,
            missing_reviewers: Vec::new(),
            eligible,
        }
    }

    #[test]
    fn dispatch_rejects_fullwidth_parentheses_in_by() {
        for bad in ["hub（测试）", "a（b", "a）b", "a(b)"] {
            let argv =
                ["m07", "--log", "/tmp/log", "--title", "t", "--by", bad].map(str::to_string);
            let err = parse(&argv).err().expect("should reject parens in --by");
            assert!(err.contains("不含括号"), "{bad:?}: {err}");
        }
    }

    #[test]
    fn auto_is_rejected_for_markdown_board_and_accepted_for_log() {
        let board_argv = ["auto", "--board", "/tmp/board.md", "--title", "t"].map(str::to_string);
        let err = parse(&board_argv).err().expect("auto must fail on --board");
        assert!(err.contains("--log"), "{err}");

        let log_argv = ["auto", "--log", "/tmp/log", "--title", "t"].map(str::to_string);
        let parsed = parse(&log_argv).unwrap().expect("auto accepted on --log");
        assert_eq!(parsed.unit, "auto");

        for flag in ["--pane", "--wake"] {
            let pane_argv =
                ["auto", "--log", "/tmp/log", "--title", "t", flag, "w1:p1"].map(str::to_string);
            let err = parse(&pane_argv)
                .err()
                .expect("auto with --pane/--wake must fail");
            assert!(err.contains("--pane") || err.contains("--wake"), "{err}");
        }

        for bad in ["agy", "AGY", "antigravity", "antigravity-cli"] {
            let impl_argv = [
                "m07", "--log", "/tmp/log", "--title", "t", "--impl", bad, "--review", "codex",
            ]
            .map(str::to_string);
            let err = parse(&impl_argv)
                .err()
                .expect("disallowed --impl must fail");
            assert!(
                err.contains("禁止将 agy 作为内环或复验方使用"),
                "{bad}: {err}"
            );

            let rev_argv =
                ["m07", "--log", "/tmp/log", "--title", "t", "--review", bad].map(str::to_string);
            let err = parse(&rev_argv)
                .err()
                .expect("disallowed --review must fail");
            assert!(
                err.contains("禁止将 agy 作为内环或复验方使用"),
                "{bad}: {err}"
            );
        }
    }

    #[test]
    fn builtin_picks_first_eligible_candidate_by_unit_name() {
        let facts = Facts {
            title: "t".to_string(),
            impl_by: Some("octoscode".to_string()),
            review: vec!["codex".to_string()],
            candidates: vec![
                candidate("m09", true),
                candidate("m07", false),
                candidate("m08", true),
            ],
        };
        assert_eq!(builtin(&facts).unit.as_deref(), Some("m08"));

        let none_facts = Facts {
            candidates: vec![candidate("m07", false), candidate("m08", false)],
            ..facts
        };
        assert_eq!(builtin(&none_facts).unit, None);
    }

    #[cfg(unix)]
    #[test]
    fn ask_policy_accepts_eligible_and_rejects_invalid_or_ineligible_choices() {
        let dir = tempfile::tempdir().unwrap();
        let facts = Facts {
            title: "t".to_string(),
            impl_by: None,
            review: Vec::new(),
            candidates: vec![
                candidate("m07", true),
                candidate("m08", true),
                candidate("m09", false),
            ],
        };
        let make_policy = |name: &str, body: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, format!("#!/bin/sh\ncat >/dev/null\n{body}\n")).unwrap();
            policy::Source::Command(format!("sh {}", path.display()))
        };

        // Valid eligible override with reason.
        let ok = make_policy("ok.sh", r#"echo '{"unit":"m08","reason":"prefer m08"}'"#);
        let d = ask_policy(&ok, &facts).unwrap();
        assert_eq!(d.unit.as_deref(), Some("m08"));
        assert_eq!(d.reason.as_deref(), Some("prefer m08"));

        // Explicit null decline is accepted.
        let decline = make_policy("decline.sh", r#"echo '{"unit":null,"reason":"hold"}'"#);
        let d = ask_policy(&decline, &facts).unwrap();
        assert_eq!(d.unit, None);
        assert_eq!(d.reason.as_deref(), Some("hold"));

        // Missing `unit` key, unknown unit, ineligible unit, and bad reason are refused.
        for (name, out, expected) in [
            ("missing.sh", r#"echo '{}'"#, "缺少 unit"),
            ("unknown.sh", r#"echo '{"unit":"m99"}'"#, "不在候选列表"),
            (
                "ineligible.sh",
                r#"echo '{"unit":"m09"}'"#,
                "不符合派卡条件",
            ),
            (
                "long_reason.sh",
                &format!(r#"echo '{{"unit":"m08","reason":"{}"}}'"#, "x".repeat(201)),
                "200 字",
            ),
        ] {
            let src = make_policy(name, out);
            let err = ask_policy(&src, &facts).unwrap_err();
            assert!(err.contains(expected), "{name}: {err}");
        }
    }

    #[cfg(not(feature = "relax"))]
    #[test]
    fn policy_crate_is_refused_without_relax_feature() {
        let argv = [
            "auto",
            "--log",
            "/tmp/log",
            "--title",
            "t",
            "--policy-crate",
            "/tmp/pkg",
        ]
        .map(str::to_string);
        let err = parse(&argv).err().expect("should refuse --policy-crate");
        assert!(err.contains("Relax"), "{err}");
    }

    #[test]
    fn record_sample_bounds_file_at_max_samples_and_differences_compares_units() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("samples.jsonl");
        let facts = Facts {
            title: "t".to_string(),
            impl_by: None,
            review: Vec::new(),
            candidates: vec![candidate("m07", true), candidate("m08", true)],
        };
        let d1 = Decision {
            unit: Some("m07".to_string()),
            reason: None,
        };
        let d2 = Decision {
            unit: Some("m07".to_string()),
            reason: Some("same unit".to_string()),
        };
        let d3 = Decision {
            unit: Some("m08".to_string()),
            reason: Some("prefer m08".to_string()),
        };
        assert!(differences(&d1, &d2, ("内置规则", "策略")).is_empty());
        let diff = differences(&d1, &d3, ("内置规则", "策略"));
        assert_eq!(diff.len(), 1);
        assert!(
            diff[0].contains("m07") && diff[0].contains("m08"),
            "{diff:?}"
        );

        let sample = Sample {
            ts: "2026-12-07T00:00:00Z".to_string(),
            facts,
            builtin: d1,
            policy: Some(d3),
            policy_error: None,
        };
        record_sample(&path, &sample).unwrap();
        let lines: Vec<_> = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(lines.len(), 1);
    }
}

//! `octoscode olp remote serve-log --unit <单元号> --log <日志目录>` — the hub
//! side of a unit's access to the event log, run as an ssh forced command:
//!
//! ```text
//! command="/path/octoscode olp remote serve-log --unit m07 --log /srv/olp/proj/log",no-pty,no-port-forwarding ssh-ed25519 AAAA…
//! ```
//!
//! The unit is whatever that line says, never what the caller claims. What
//! the unit asks for arrives in `SSH_ORIGINAL_COMMAND`:
//!
//! - `ack <N> done|wontdo|blocked [<键>]` (text on stdin) — only about a
//!   card dispatched to this unit; with a key (`<unit>:…`) a retry is
//!   recorded once;
//! - `progress <N> claimed` / `progress <N> review|rework <轮次>` (optional
//!   text on stdin) — a progress node, written once per node and round;
//!   `progress <N> undelivered` is the unit's watcher saying the pane did
//!   not take the card;
//! - `question ask|answer|timeout <id>` (the question on stdin for `ask`) —
//!   a question an inner loop asked with `ask_outer`, and how it ended;
//! - `alert <键> <任务标签>` (one line on stdin) — what the unit's runtime
//!   guard saw (`olp guard forward`), recorded once per key;
//! - `inbox [<窗格>]` — this unit's cards that were dispatched to a pane and
//!   not claimed yet (`progress <N> claimed` claims one);
//! - `events [<之后的序号>]` — the events about this unit's cards, as JSON
//!   Lines. Other units' cards are not shown.
//!
//! Exit codes: 0 done; 3 refused (not this unit's card, unknown request,
//! bad arguments); 4 the log could not be read or written.

use std::io::Read;

use serde_json::json;
use sha2::{Digest, Sha256};

use super::cards;
use super::log::{AppendError, Draft, Event, Log};
use super::unit::is_unit;

/// A unit's text travels over ssh on stdin; this is plenty for one line.
const TEXT_LIMIT: u64 = 64 * 1024;
const REFUSED: i32 = 3;
const LOG_FAILED: i32 = 4;

/// Read stdin up to `TEXT_LIMIT` bytes.
fn read_stdin_bounded() -> Result<String, String> {
    let mut text = String::new();
    std::io::stdin()
        .take(TEXT_LIMIT + 1)
        .read_to_string(&mut text)
        .map_err(|e| format!("读不了说明: {e}"))?;
    if text.len() as u64 > TEXT_LIMIT {
        return Err("说明太长(上限 64 KiB)".to_string());
    }
    Ok(text)
}

/// Stdin as one trimmed line. `Err` when it is longer than a line may be
/// or holds a line break.
fn one_line() -> Result<String, String> {
    let text = read_stdin_bounded()?;
    let text = text.trim();
    if text.contains(['\n', '\r']) {
        return Err("说明必须是单行".to_string());
    }
    Ok(text.to_string())
}

/// True if `key` is a valid idempotency key owned by `unit`: `{unit}:<1..=180>`.
fn valid_unit_key(unit: &str, key: &str) -> bool {
    key.strip_prefix(&format!("{unit}:")).is_some_and(|rest| {
        (1..=180).contains(&rest.len())
            && rest
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._:/@+=-".contains(c))
    })
}

/// A usage report: `in=<tokens> out=<tokens> cost=<USD> seconds=<n>
/// model=<name>`, any order, at least one number.
fn usage_of(text: &str) -> Result<serde_json::Value, String> {
    const FORM: &str = "用量写成 in=<输入 token> out=<输出 token> cost=<美元> seconds=<秒> model=<模型>,至少给一个数";
    let mut data = serde_json::Map::new();
    for pair in text.split_whitespace() {
        let (name, value) = pair.split_once('=').ok_or(FORM)?;
        let field = match name {
            "in" => "input_tokens",
            "out" => "output_tokens",
            "seconds" => "seconds",
            "cost" => "cost_usd",
            "model" => "model",
            _ => return Err(FORM.to_string()),
        };
        if data.contains_key(field) {
            return Err(format!("{name} 重复了"));
        }
        let parsed = match field {
            "model" => {
                let plain = (1..=64).contains(&value.len())
                    && value
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "._:/@+-".contains(c));
                plain.then(|| json!(value))
            }
            "cost_usd" => value
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite() && (0.0..=1_000_000.0).contains(v))
                .map(|v| json!(v)),
            _ => value
                .parse::<u64>()
                .ok()
                .filter(|v| *v <= 1_000_000_000_000)
                .map(|v| json!(v)),
        };
        data.insert(
            field.to_string(),
            parsed.ok_or(format!("{name} 的值不合法"))?,
        );
    }
    if !data.keys().any(|k| k != "model") {
        return Err(FORM.to_string());
    }
    Ok(serde_json::Value::Object(data))
}

/// `Err` unless card `n` exists, is not voided and is this unit's.
fn own_card(events: &[Event], n: u64, unit: &str) -> Result<(), String> {
    match cards::unit_of(events, n) {
        None => Err(format!("没有 #{n} 这张卡")),
        Some(owner) if owner.as_deref() != Some(unit) => Err(format!(
            "#{n} 派给的是 {},不是 {unit}",
            owner.as_deref().unwrap_or("未指定单元")
        )),
        Some(_)
            if events
                .iter()
                .any(|e| e.kind == "voided" && e.card == Some(n)) =>
        {
            Err(format!("#{n} 已被改判作废,不再接受写入"))
        }
        Some(_) => Ok(()),
    }
}

/// `Ok(true)`: `key` already stands for this very thing (a retry).
/// `Err`: it stands for something else, which a retry never is.
fn said_before(events: &[Event], key: &str, kind: &str, card: Option<u64>) -> Result<bool, String> {
    match events.iter().find(|e| e.key.as_deref() == Some(key)) {
        None => Ok(false),
        Some(first) if first.kind == kind && first.card == card => Ok(true),
        Some(first) => Err(format!(
            "键 {key} 已用于第 {} 条事件,与这次要写的不是同一件事",
            first.seq
        )),
    }
}

/// Append `draft` about the unit's card `n`. `per_round`: the key counts
/// within one round of the card — after the outer loop returned the card,
/// the same words are a new answer, not a retry of the old one.
fn write(log: &Log, unit: &str, n: u64, mut draft: Draft, per_round: bool) -> i32 {
    let result = log.append_with(|events| {
        // Nothing more is written about a card that is only in the archive.
        let floor = log.floor().map_err(|e| e.to_string())?;
        if floor.gone.contains_key(&n) {
            return Err(format!("#{n} 已了结并归档,不再接受写入"));
        }
        own_card(events, n, unit)?;
        if per_round {
            let returns = events
                .iter()
                .filter(|e| e.card == Some(n) && e.kind == "returned")
                .count();
            if returns > 0 {
                draft.key = draft.key.take().map(|key| format!("{key}:r{returns}"));
            }
        }
        if let Some(key) = &draft.key {
            if said_before(events, key, &draft.kind, draft.card)? {
                return Ok(Vec::new());
            }
        }
        Ok::<_, String>(vec![draft])
    });
    match result {
        Ok(written) if written.is_empty() => {
            println!("#{n}:已经记录过,没有重复写入");
            0
        }
        Ok(_) => {
            println!("#{n}:已记录");
            0
        }
        Err(AppendError::Refused(why)) => {
            eprintln!("olp-hub: 拒收:{why}");
            REFUSED
        }
        Err(AppendError::Log(e)) => {
            eprintln!("olp-hub: {e}");
            LOG_FAILED
        }
    }
}

/// `argv` is everything after `olp remote serve-log`.
pub fn run(argv: &[String]) -> i32 {
    let (mut unit, mut dir) = (None, None);
    let mut words = argv.iter();
    while let Some(word) = words.next() {
        match word.as_str() {
            "--unit" => unit = words.next().cloned(),
            "--log" => dir = words.next().cloned(),
            "-h" | "--help" => {
                println!(
                    "用法(ssh 强制命令): octoscode olp remote serve-log --unit <单元号> --log <日志目录>\n\n单元的请求来自 SSH_ORIGINAL_COMMAND:ack <N> <结果>、progress <N> <节点> [轮次]、question <ask|answer|timeout> <提问id>、alert <键> <任务标签>、inbox [窗格]、events [序号]。\n写入的请求前面可以有一个词 who=<human|agent|tool>[,<agent>[,<模型>]],说明事件是谁写的。"
                );
                return 0;
            }
            other => {
                eprintln!("olp remote serve-log: 不认识的参数: {other}");
                return 2;
            }
        }
    }
    let (Some(unit), Some(dir)) = (unit, dir) else {
        eprintln!("用法: octoscode olp remote serve-log --unit <单元号> --log <日志目录>");
        return 2;
    };
    if !is_unit(&unit) {
        eprintln!("olp remote serve-log: 单元号不合法: {unit}");
        return 2;
    }
    let refuse = |why: &str| {
        eprintln!("olp-hub: 拒收:{why}");
        REFUSED
    };
    let original = std::env::var("SSH_ORIGINAL_COMMAND").unwrap_or_default();
    let Some(request) = shlex::split(&original) else {
        return refuse("请求无法解析");
    };
    let mut request: Vec<&str> = request.iter().map(String::as_str).collect();
    // The unit says who wrote; this side's own processes say nothing about it.
    let claimed = request
        .first()
        .copied()
        .filter(|word| super::who::is_word(word));
    super::who::speak_for(claimed.and_then(super::who::from_word));
    if claimed.is_some() {
        request.remove(0);
    }
    let log = Log::at(&dir);
    let card = |word: &str| word.parse::<u64>().ok().filter(|n| *n > 0);
    match request.as_slice() {
        ["ack", n, result, key @ ..] if key.len() <= 1 => {
            // A key lets a retried ACK be recorded once. It is the unit's
            // own: `<unit>:…`.
            let key = match key {
                [] => None,
                [key] if valid_unit_key(&unit, key) => Some((*key).to_string()),
                _ => return refuse(&format!("键必须以 {unit}: 开头且只含 [A-Za-z0-9._:/@+=-]")),
            };
            let Some(n) = card(n) else {
                return refuse("卡号不合法");
            };
            if !matches!(*result, "done" | "wontdo" | "blocked") {
                return refuse("结果只能是 done、wontdo 或 blocked");
            }
            let text = match one_line() {
                Ok(text) if !text.is_empty() => text,
                Ok(_) => return refuse("ACK 需要说明(done 附证据,wontdo 附理由,blocked 附原因)"),
                Err(why) => return refuse(&why),
            };
            let draft = Draft {
                kind: "ack".to_string(),
                card: Some(n),
                actor: format!("内环({unit})"),
                unit: Some(unit.clone()),
                key,
                data: json!({ "result": result, "text": text }),
            };
            write(&log, &unit, n, draft, true)
        }
        ["progress", n, rest @ ..] => {
            let Some(n) = card(n) else {
                return refuse("卡号不合法");
            };
            let (node, round) = match rest {
                ["claimed"] => ("claimed", 0),
                // The unit's watcher: the pane did not take the card.
                ["undelivered"] => ("undelivered", 0),
                [node @ ("review" | "rework"), round] => {
                    match round.parse::<u32>().ok().filter(|r| (1..=999).contains(r)) {
                        Some(round) => (*node, round),
                        None => return refuse("轮次应为 1–999 的整数"),
                    }
                }
                _ => {
                    return refuse("节点只能是 claimed、undelivered、review <轮次>、rework <轮次>");
                }
            };
            let text = match one_line() {
                Ok(text) => text,
                Err(why) => return refuse(&why),
            };
            let draft = Draft {
                kind: "progress".to_string(),
                card: Some(n),
                actor: format!("单元({unit})"),
                unit: Some(unit.clone()),
                // A node is reported once per card and round.
                key: Some(format!("{unit}:progress:{n}:{node}:{round}")),
                data: json!({ "node": node, "round": round, "text": text }),
            };
            write(&log, &unit, n, draft, false)
        }
        ["usage", n, key @ ..] if key.len() <= 1 => {
            // What the work on a card cost, as the unit says it: tokens,
            // money, time. Told, never checked; reports on a card add up.
            let key = match key {
                [] => None,
                [key] if valid_unit_key(&unit, key) => Some((*key).to_string()),
                _ => return refuse(&format!("键必须以 {unit}: 开头且只含 [A-Za-z0-9._:/@+=-]")),
            };
            let Some(n) = card(n) else {
                return refuse("卡号不合法");
            };
            let text = match one_line() {
                Ok(text) => text,
                Err(why) => return refuse(&why),
            };
            let data = match usage_of(&text) {
                Ok(data) => data,
                Err(why) => return refuse(&why),
            };
            let key = key.unwrap_or_else(|| {
                let digest = Sha256::digest(text.as_bytes());
                let mark: String = digest.iter().take(6).map(|b| format!("{b:02x}")).collect();
                format!("{unit}:usage:{n}:{mark}")
            });
            let draft = Draft {
                kind: "usage".to_string(),
                card: Some(n),
                actor: format!("单元({unit})"),
                unit: Some(unit.clone()),
                // The same report sent twice (a retry) counts once.
                key: Some(key),
                data,
            };
            write(&log, &unit, n, draft, false)
        }
        ["usage-batch", n] => {
            // Multiple usage reports for one card in one request, each with
            // its own key (`<key>\t<usage-fields>` or `<key> <usage-fields>`).
            let Some(n) = card(n) else {
                return refuse("卡号不合法");
            };
            let body = match read_stdin_bounded() {
                Ok(text) => text,
                Err(why) => return refuse(&why),
            };
            let mut entries: Vec<(String, serde_json::Value)> = Vec::new();
            for line in body.lines() {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let Some((key, fields)) = line.split_once(char::is_whitespace) else {
                    return refuse("批量用量每行格式为 <键> <用量字段>");
                };
                if !valid_unit_key(&unit, key) {
                    return refuse(&format!("键必须以 {unit}: 开头且只含 [A-Za-z0-9._:/@+=-]"));
                }
                let data = match usage_of(fields.trim()) {
                    Ok(data) => data,
                    Err(why) => return refuse(&why),
                };
                entries.push((key.to_string(), data));
            }
            if entries.is_empty() {
                return refuse("批量用量为空");
            }
            let result = log.append_with(|events| {
                let floor = log.floor().map_err(|e| e.to_string())?;
                if floor.gone.contains_key(&n) {
                    return Err(format!("#{n} 已了结并归档,不再接受写入"));
                }
                own_card(events, n, &unit)?;
                let mut drafts = Vec::new();
                let mut seen_in_batch = std::collections::HashSet::new();
                for (key, data) in &entries {
                    if !seen_in_batch.insert(key.as_str()) {
                        continue;
                    }
                    if said_before(events, key, "usage", Some(n))? {
                        continue;
                    }
                    drafts.push(Draft {
                        kind: "usage".to_string(),
                        card: Some(n),
                        actor: format!("单元({unit})"),
                        unit: Some(unit.clone()),
                        key: Some(key.clone()),
                        data: data.clone(),
                    });
                }
                Ok::<_, String>(drafts)
            });
            match result {
                Ok(written) if written.is_empty() => {
                    println!("#{n}:已经记录过,没有重复写入");
                    0
                }
                Ok(written) => {
                    println!("#{n}:已记录 {} 条用量", written.len());
                    0
                }
                Err(AppendError::Refused(why)) => refuse(&why),
                Err(AppendError::Log(e)) => {
                    eprintln!("olp-hub: {e}");
                    LOG_FAILED
                }
            }
        }
        ["alert", key, label] => {
            // What the unit's runtime guard saw (`olp guard forward`). It
            // is the unit's own word about itself; a card it names is
            // linked only when that card is this unit's.
            if !valid_unit_key(&unit, key) {
                return refuse(&format!("键必须以 {unit}: 开头且只含 [A-Za-z0-9._:/@+=-]"));
            }
            let plain = (1..=41).contains(&label.len())
                && label
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "#._:/@+=-".contains(c));
            if !plain {
                return refuse("告警的任务标签不合法");
            }
            let text = match one_line() {
                Ok(text) if !text.is_empty() => text,
                Ok(_) => return refuse("告警的内容为空"),
                Err(why) => return refuse(&why),
            };
            let named = label.strip_prefix('#').and_then(card);
            let result = log.append_with(|events| {
                let card = named.filter(|n| own_card(events, *n, &unit).is_ok());
                if said_before(events, key, "alert", card)? {
                    return Ok(Vec::new());
                }
                Ok::<_, String>(vec![Draft {
                    kind: "alert".to_string(),
                    card,
                    actor: format!("单元({unit})·负哨({label})"),
                    unit: Some(unit.clone()),
                    key: Some(key.to_string()),
                    data: json!({ "text": text }),
                }])
            });
            match result {
                Ok(written) if written.is_empty() => {
                    println!("告警:已经记录过,没有重复写入");
                    0
                }
                Ok(_) => {
                    println!("告警:已记录");
                    0
                }
                Err(AppendError::Refused(why)) => refuse(&why),
                Err(AppendError::Log(e)) => {
                    eprintln!("olp-hub: {e}");
                    LOG_FAILED
                }
            }
        }
        ["question", kind @ ("ask" | "answer" | "timeout"), id] => {
            // A question an inner loop asked with `ask_outer`, and how it
            // ended. It is the unit's own and belongs to no card.
            let valid = (4..=64).contains(&id.len())
                && id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
            if !valid {
                return refuse("提问 id 不合法");
            }
            let question = match one_line() {
                Ok(text) => text,
                Err(why) => return refuse(&why),
            };
            let (event_kind, data) = match *kind {
                "ask" if question.is_empty() => return refuse("提问的内容为空"),
                "ask" => ("asked", json!({ "id": id, "question": question })),
                "answer" => ("answered", json!({ "id": id })),
                _ => ("timed_out", json!({ "id": id })),
            };
            let draft = Draft {
                kind: event_kind.to_string(),
                card: None,
                actor: format!("单元({unit})"),
                unit: Some(unit.clone()),
                key: Some(format!("{unit}:question:{id}:{kind}")),
                data,
            };
            let result = log.append_with(|events| {
                let about = |e: &&Event| {
                    e.unit.as_deref() == Some(unit.as_str())
                        && e.data.get("id").and_then(|v| v.as_str()) == Some(*id)
                };
                if let Some(key) = &draft.key {
                    if said_before(events, key, &draft.kind, None)? {
                        return Ok(Vec::new());
                    }
                }
                if *kind != "ask" {
                    if !events.iter().filter(about).any(|e| e.kind == "asked") {
                        return Err(format!("没有 {id} 这个提问"));
                    }
                    if events
                        .iter()
                        .filter(about)
                        .any(|e| e.kind == "answered" || e.kind == "timed_out")
                    {
                        return Ok(Vec::new());
                    }
                }
                Ok::<_, String>(vec![draft.clone()])
            });
            match result {
                Ok(written) if written.is_empty() => {
                    println!("提问 {id}:已经记录过,没有重复写入");
                    0
                }
                Ok(_) => {
                    println!("提问 {id}:已记录");
                    0
                }
                Err(AppendError::Refused(why)) => refuse(&why),
                Err(AppendError::Log(e)) => {
                    eprintln!("olp-hub: {e}");
                    LOG_FAILED
                }
            }
        }
        ["events"] | ["events", _] => {
            let since = match request.get(1) {
                None => 0,
                Some(word) => match word.parse::<u64>() {
                    Ok(since) => since,
                    Err(_) => return refuse("序号不合法"),
                },
            };
            let events = match log.read() {
                Ok(events) => events,
                Err(e) => {
                    eprintln!("olp-hub: {e}");
                    return LOG_FAILED;
                }
            };
            for event in cards::visible_to(&events, &unit) {
                if event.seq > since {
                    match serde_json::to_string(event) {
                        Ok(line) => println!("{line}"),
                        Err(e) => {
                            eprintln!("olp-hub: {e}");
                            return LOG_FAILED;
                        }
                    }
                }
            }
            0
        }
        ["inbox"] | ["inbox", _] => {
            let pane = request.get(1).copied();
            if pane.is_some_and(|p| !super::card::is_pane(p)) {
                return refuse("窗格标识不合法");
            }
            let events = match log.read() {
                Ok(events) => events,
                Err(e) => {
                    eprintln!("olp-hub: {e}");
                    return LOG_FAILED;
                }
            };
            let items: Vec<cards::Pending> = cards::pending_for(&events, &unit)
                .into_iter()
                .filter(|item| pane.is_none_or(|p| p == item.pane))
                .collect();
            let held: Vec<cards::Held> = cards::held_by(&events, &unit, chrono::Utc::now())
                .into_iter()
                .filter(|card| pane.is_none_or(|p| p == card.pane))
                .collect();
            // The thresholds the unit's watcher works by are the hub's to set.
            let tuning = json!({
                "follow_up_after": super::tune::value_for(&events, "follow_up_after", &unit),
            });
            println!(
                "{}",
                json!({ "unit": unit, "items": items, "held": held, "tuning": tuning })
            );
            0
        }
        _ => refuse(
            "这个密钥只能用于 ack、progress、usage、usage-batch、question、alert、events 与 inbox",
        ),
    }
}

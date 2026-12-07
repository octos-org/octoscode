//! The unit's side of the event log: `octoscode olp remote ack | progress |
//! mirror` when the unit's configuration says its hub keeps an event log
//! (`store = log` in `unit.conf`, or `OLP_STORE=log`). Each sends one
//! request to the hub's forced command (`remote serve-log`), which decides
//! what this unit may do; `hub = local` runs that same command here.
//!
//! Configuration, as for the Markdown channel: `--hub` / `OLP_HUB` /
//! `hub=`, `--unit` / `OLP_UNIT_ID` / `unit=`, in
//! `${OLP_UNIT_CONF:-~/.octos/outer/unit.conf}`; with `hub = local` also
//! `OLP_LOG` / `log=` (the log directory); for `mirror`, `--to` /
//! `OLP_MIRROR` / `mirror=` (the Markdown file agents read).
//!
//! Exit codes: 0 done; 2 usage or configuration; 3 refused by the hub;
//! 4 the hub could not read or write its log; 10 `ack` recorded `blocked`
//! with `--fail-on-blocked` / `OLP_FAIL_ON_BLOCKED=1`; 75 the hub was not
//! reached (the same command again is safe: ACKs and progress carry a key).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use sha2::{Digest, Sha256};

use super::log::Event;
use super::unit::{is_target, is_unit};

const EX_TEMPFAIL: i32 = 75;
const LOCAL: &str = "local";

pub(super) fn conf() -> BTreeMap<String, String> {
    let path = std::env::var_os("OLP_UNIT_CONF")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| Path::new(&home).join(".octos/outer/unit.conf"))
        });
    let mut out = BTreeMap::new();
    let Some(text) = path.and_then(|p| std::fs::read_to_string(p).ok()) else {
        return out;
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            out.insert(key.trim().to_string(), value.trim().to_string());
        }
    }
    out
}

pub(super) fn setting(
    flag: Option<&String>,
    env: &str,
    conf: &BTreeMap<String, String>,
    key: &str,
) -> String {
    flag.cloned()
        .or_else(|| std::env::var(env).ok().filter(|v| !v.is_empty()))
        .or_else(|| conf.get(key).cloned())
        .unwrap_or_default()
}

/// Does this unit's hub keep an event log? Otherwise the Markdown channel
/// (`scripts/olp-board-remote.py`) handles the command.
pub fn log_mode() -> bool {
    setting(None, "OLP_STORE", &conf(), "store") == "log"
}

struct Link {
    hub: String,
    unit: String,
    /// The log directory, when the hub is this machine.
    log: String,
}

fn link(hub: Option<&String>, unit: Option<&String>) -> Result<Link, String> {
    let conf = conf();
    let hub = setting(hub, "OLP_HUB", &conf, "hub");
    let unit = setting(unit, "OLP_UNIT_ID", &conf, "unit");
    if !is_target(&hub) {
        return Err("没有配置 hub 的 ssh 目标(--hub、OLP_HUB 或 unit.conf 里的 hub=)".to_string());
    }
    if !is_unit(&unit) {
        return Err("没有配置本单元号(--unit、OLP_UNIT_ID 或 unit.conf 里的 unit=)".to_string());
    }
    let log = setting(None, "OLP_LOG", &conf, "log");
    if hub == LOCAL && !Path::new(&log).is_absolute() {
        return Err(
            "hub = local 时要给日志目录的绝对路径(OLP_LOG 或 unit.conf 里的 log=)".to_string(),
        );
    }
    Ok(Link { hub, unit, log })
}

struct Reply {
    code: i32,
    stdout: Vec<u8>,
    stderr: String,
}

/// One request to the hub side. `None`: the hub was not reached.
fn send(link: &Link, request: &[String], stdin: &str) -> Option<Reply> {
    let writes = matches!(
        request.first().map(String::as_str),
        Some("ack" | "progress" | "usage" | "usage-batch" | "question" | "alert")
    );
    // A unit that is a whole cluster says so in its conf (`cluster = …`).
    let cluster = conf().get("cluster").cloned();
    if let Some(who) = super::who::word(cluster.as_deref()).filter(|_| writes) {
        let mut said = vec![who];
        said.extend(request.iter().cloned());
        let reply = send_words(link, &said, stdin)?;
        // A hub of an older version refuses the word: say it without.
        if !(reply.code == 3 && reply.stderr.contains("这个密钥只能用于")) {
            return Some(reply);
        }
    }
    send_words(link, request, stdin)
}

/// Maximum bytes retained for a protocol reply from `serve-log` (`events`,
/// `inbox`, etc.). Overridable via `OLP_PROTOCOL_MAX_BYTES` for tests.
fn protocol_max_bytes() -> usize {
    std::env::var("OLP_PROTOCOL_MAX_BYTES")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(128 * 1024 * 1024)
}

fn send_words(link: &Link, request: &[String], stdin: &str) -> Option<Reply> {
    let words: Vec<&str> = request.iter().map(String::as_str).collect();
    let line = shlex::try_join(words).ok()?;
    let cmd = if link.hub == LOCAL {
        // The forced command, run here: the same handler, the same rules.
        let mut cmd = Command::new(std::env::current_exe().ok()?);
        cmd.args([
            "olp",
            "remote",
            "serve-log",
            "--unit",
            &link.unit,
            "--log",
            &link.log,
        ])
        .env("SSH_ORIGINAL_COMMAND", &line);
        cmd
    } else {
        let ssh = std::env::var("OLP_SSH").ok().filter(|v| !v.is_empty());
        let mut cmd = Command::new(ssh.as_deref().unwrap_or("ssh"));
        cmd.args([
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=10",
            &link.hub,
            &line,
        ]);
        cmd
    };
    // The whole request has a deadline: an ssh that connected and then
    // stalls counts as a hub that was not reached.
    let opts = super::proc::Options {
        max_output: Some(protocol_max_bytes()),
        isolate_group: true,
    };
    let out =
        super::proc::run_with(cmd, Some(stdin.as_bytes()), super::proc::ssh_limit(), opts).ok()?;
    let code = out.code?;
    // ssh's own failures (no route, refused, bad key) are 255.
    if link.hub != LOCAL && code == 255 {
        return None;
    }
    if out.truncated {
        return Some(Reply {
            code: 4,
            stdout: Vec::new(),
            stderr: "olp: hub 返回的数据超过上限,已中止读取(请先在 hub 上执行 olp log compact)"
                .to_string(),
        });
    }
    Some(Reply {
        code,
        stdout: out.stdout,
        stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
    })
}

/// Flags every command here takes, and the words left over.
struct Words {
    hub: Option<String>,
    unit: Option<String>,
    to: Option<String>,
    fail_on_blocked: bool,
    rest: Vec<String>,
    help: bool,
}

fn words(argv: &[String]) -> Result<Words, String> {
    words_with(argv, false)
}

fn words_with(argv: &[String], allow_fail_on_blocked: bool) -> Result<Words, String> {
    let mut out = Words {
        hub: None,
        unit: None,
        to: None,
        fail_on_blocked: false,
        rest: Vec::new(),
        help: false,
    };
    let mut it = argv.iter();
    while let Some(word) = it.next() {
        let mut value = || {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{word} 需要一个值"))
        };
        match word.as_str() {
            "-h" | "--help" => out.help = true,
            "--hub" => out.hub = Some(value()?),
            "--unit" => out.unit = Some(value()?),
            "--to" => out.to = Some(value()?),
            "--fail-on-blocked" if allow_fail_on_blocked => out.fail_on_blocked = true,
            other if other.starts_with("--") => return Err(format!("不认识的参数: {other}")),
            other => out.rest.push(other.to_string()),
        }
    }
    Ok(out)
}

fn deliver(prog: &str, link: &Link, request: &[String], text: &str) -> i32 {
    match send(link, request, text) {
        None => {
            eprintln!("{prog}: 没有连上 hub,未送达;原样重跑本命令即可(不会重复记录)");
            EX_TEMPFAIL
        }
        Some(reply) => {
            print!("{}", String::from_utf8_lossy(&reply.stdout));
            if !reply.stderr.is_empty() {
                eprintln!("{}", reply.stderr);
            }
            reply.code
        }
    }
}

/// One alert of the unit's runtime guard, to a hub that keeps an event
/// log. `None`: the hub was not reached; else the hub's exit code and what
/// it said on stderr.
pub fn alert(
    hub: Option<&String>,
    unit: Option<&String>,
    key: &str,
    label: &str,
    text: &str,
) -> Result<Option<(i32, String)>, String> {
    let link = link(hub, unit)?;
    let request = ["alert", key, label].map(str::to_string);
    Ok(send(&link, &request, text).map(|reply| (reply.code, reply.stderr)))
}

/// The unit this machine is configured as, on the event-log channel.
pub fn unit_name(hub: Option<&String>, unit: Option<&String>) -> Result<String, String> {
    link(hub, unit).map(|link| link.unit)
}

const ACK_USAGE: &str =
    "用法: octoscode olp remote ack <N> <done|wontdo|blocked> <说明…> [--fail-on-blocked]";
const PROGRESS_USAGE: &str = "用法: octoscode olp remote progress <N> claimed | review <轮次> | rework <轮次> [说明…]\n      (另有 undelivered:值守进程报告窗格没有接住卡,一般不用手工发)";
const MIRROR_USAGE: &str = "用法: octoscode olp remote mirror [--to <Markdown 文件>]";

/// `olp remote ack` on the event-log channel.
pub fn ack(argv: &[String]) -> i32 {
    let prog = "olp remote ack";
    let w = match words_with(argv, true) {
        Ok(w) if w.help => {
            println!("{ACK_USAGE}");
            return 0;
        }
        Ok(w) => w,
        Err(why) => {
            eprintln!("{prog}: {why}\n{ACK_USAGE}");
            return 2;
        }
    };
    let [n, result, text @ ..] = w.rest.as_slice() else {
        eprintln!("{ACK_USAGE}");
        return 2;
    };
    let text = text.join(" ");
    if text.trim().is_empty() {
        eprintln!("{prog}: ACK 需要说明(done 附 commit/测试证据,wontdo 附理由,blocked 附原因)");
        return 2;
    }
    let link = match link(w.hub.as_ref(), w.unit.as_ref()) {
        Ok(link) => link,
        Err(why) => {
            eprintln!("{prog}: {why}");
            return 2;
        }
    };
    // The same ACK sent twice (a retry after a lost reply) is recorded once.
    let digest = Sha256::digest(format!("{n}\n{result}\n{}", text.trim()).as_bytes());
    let tag: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    let key = format!("{}:ack:{n}:{tag}", link.unit);
    let code = deliver(
        prog,
        &link,
        &["ack".into(), n.clone(), result.clone(), key],
        &text,
    );
    let fail_on_blocked = w.fail_on_blocked || super::card::fail_on_blocked_env();
    if code == 0 && result == "blocked" && fail_on_blocked {
        eprintln!("{prog}: 已记录 blocked 回执(退出码 10)");
        return 10;
    }
    code
}

/// `olp remote progress`: a progress node of one of this unit's cards.
pub fn progress(argv: &[String]) -> i32 {
    let prog = "olp remote progress";
    let w = match words(argv) {
        Ok(w) if w.help => {
            println!("{PROGRESS_USAGE}");
            return 0;
        }
        Ok(w) => w,
        Err(why) => {
            eprintln!("{prog}: {why}\n{PROGRESS_USAGE}");
            return 2;
        }
    };
    if !log_mode() {
        eprintln!(
            "{prog}: 进度上报需要事件日志(unit.conf 里 store = log);本单元的 hub 还在用 Markdown 黑板"
        );
        return 2;
    }
    let (request, text) = match w.rest.as_slice() {
        [n, node, text @ ..] if node == "claimed" || node == "undelivered" => {
            (vec![n.clone(), node.clone()], text.join(" "))
        }
        [n, node, round, text @ ..] if node == "review" || node == "rework" => {
            (vec![n.clone(), node.clone(), round.clone()], text.join(" "))
        }
        _ => {
            eprintln!("{PROGRESS_USAGE}");
            return 2;
        }
    };
    let link = match link(w.hub.as_ref(), w.unit.as_ref()) {
        Ok(link) => link,
        Err(why) => {
            eprintln!("{prog}: {why}");
            return 2;
        }
    };
    let mut full = vec!["progress".to_string()];
    full.extend(request);
    deliver(prog, &link, &full, &text)
}

const USAGE_USAGE: &str = "用法: octoscode olp remote usage <N> [--in <输入 token>] [--out <输出 token>] [--cost <美元>] [--seconds <秒>] [--model <模型>] [--key <键>]\n      办一张卡用了多少,由办卡的一方自报;至少给一个数。同一张卡可以报多次,hub 的指标把它们加起来。知道才报,不要估。";

fn format_usage_key(unit: &str, card: &str, raw: &str) -> Result<String, String> {
    if raw.is_empty() {
        return Err("--key 不能为空".to_string());
    }
    let key = if raw.starts_with(&format!("{unit}:")) {
        raw.to_string()
    } else {
        format!("{unit}:usage:{card}:{raw}")
    };
    let ok = key.strip_prefix(&format!("{unit}:")).is_some_and(|rest| {
        (1..=180).contains(&rest.len())
            && rest
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._:/@+=-".contains(c))
    });
    if !ok {
        return Err("--key 只允许 [A-Za-z0-9._:/@+=-],总长上限 180".to_string());
    }
    Ok(key)
}

fn send_single_usage(link: &Link, card: &str, key: Option<&str>, body: &str) -> Option<Reply> {
    if let Some(key) = key {
        let req = ["usage", card, key].map(str::to_string);
        let reply = send(link, &req, body)?;
        if !(reply.code == 3 && reply.stderr.contains("这个密钥只能用于")) {
            return Some(reply);
        }
        eprintln!(
            "olp remote usage: 提醒:hub 版本较旧,不支持 --key,已退回按内容去重(相同数值会被合并)"
        );
    }
    let req = ["usage", card].map(str::to_string);
    send(link, &req, body)
}

/// Partition `(key, usage_line)` entries into `(payload, range)` chunks each
/// fitting within `chunk_limit` bytes (at least one entry per chunk).
fn chunk_usage_entries(
    entries: &[(String, &str)],
    chunk_limit: usize,
) -> Vec<(String, std::ops::Range<usize>)> {
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < entries.len() {
        let mut payload = String::new();
        let mut end = start;
        while end < entries.len() {
            let (ref key, usage_line) = entries[end];
            let line_len = key.len() + 1 + usage_line.len() + 1;
            if !payload.is_empty() && payload.len() + line_len > chunk_limit {
                break;
            }
            payload.push_str(key);
            payload.push('\t');
            payload.push_str(usage_line);
            payload.push('\n');
            end += 1;
        }
        chunks.push((payload, start..end));
        start = end;
    }
    chunks
}

/// Send multiple `(key, usage_fields)` reports for `card` in one `usage-batch`
/// request (chunked under the server's stdin limit), falling back to individual
/// `usage` requests against an older hub that does not know `usage-batch`.
pub(super) fn send_usage_batch(
    card: u64,
    entries: &[(String, String)],
) -> Result<(), (i32, String)> {
    if entries.is_empty() {
        return Ok(());
    }
    if !log_mode() {
        return Err((
            2,
            "需要事件日志(unit.conf 里 store = log);本单元的 hub 还在用 Markdown 黑板".to_string(),
        ));
    }
    let link = link(None, None).map_err(|why| (2, why))?;
    let card_str = card.to_string();
    let mut normalized: Vec<(String, &str)> = Vec::with_capacity(entries.len());
    for (raw_key, usage_line) in entries {
        let key = format_usage_key(&link.unit, &card_str, raw_key).map_err(|why| (2, why))?;
        normalized.push((key, usage_line.as_str()));
    }

    // Keep each batch stdin comfortably below serve-log's 64 KiB TEXT_LIMIT.
    const CHUNK_LIMIT: usize = 60 * 1024;
    let mut batch_supported = true;
    let mut keyed_supported = true;
    for (payload, range) in chunk_usage_entries(&normalized, CHUNK_LIMIT) {
        if batch_supported {
            let req = ["usage-batch".to_string(), card_str.clone()];
            let reply =
                send(&link, &req, &payload).ok_or((EX_TEMPFAIL, "没有连上 hub".to_string()))?;
            if reply.code == 0 {
                continue;
            }
            if reply.code == 3 && reply.stderr.contains("这个密钥只能用于") {
                batch_supported = false;
            } else {
                let why = if reply.stderr.is_empty() {
                    String::from_utf8_lossy(&reply.stdout).trim().to_string()
                } else {
                    reply.stderr
                };
                return Err((reply.code, why));
            }
        }
        // Older hub without `usage-batch`: fall back to individual `usage`,
        // probing keyed `usage` at most once to avoid 2x round trips per entry.
        for (key, usage_line) in &normalized[range] {
            let one = if keyed_supported {
                let req = ["usage", &card_str, key].map(str::to_string);
                let reply = send(&link, &req, usage_line)
                    .ok_or((EX_TEMPFAIL, "没有连上 hub".to_string()))?;
                if reply.code == 3 && reply.stderr.contains("这个密钥只能用于") {
                    keyed_supported = false;
                    eprintln!(
                        "olp remote usage: 提醒:hub 版本较旧,不支持批量或 --key,已退回按内容逐条上报(相同数值会被合并)"
                    );
                    let plain = ["usage", &card_str].map(str::to_string);
                    send(&link, &plain, usage_line)
                        .ok_or((EX_TEMPFAIL, "没有连上 hub".to_string()))?
                } else {
                    reply
                }
            } else {
                let plain = ["usage", &card_str].map(str::to_string);
                send(&link, &plain, usage_line).ok_or((EX_TEMPFAIL, "没有连上 hub".to_string()))?
            };
            if one.code != 0 {
                let why = if one.stderr.is_empty() {
                    String::from_utf8_lossy(&one.stdout).trim().to_string()
                } else {
                    one.stderr
                };
                return Err((one.code, why));
            }
        }
    }
    Ok(())
}

/// `olp remote usage`: what the work on one of this unit's cards cost.
pub fn usage(argv: &[String]) -> i32 {
    let prog = "olp remote usage";
    if !needs_log(prog) {
        return 2;
    }
    let (mut hub, mut unit, mut number, mut raw_key) = (None, None, None, None);
    let mut pairs = Vec::new();
    let mut it = argv.iter();
    while let Some(word) = it.next() {
        let name = match word.as_str() {
            "-h" | "--help" => {
                println!("{USAGE_USAGE}");
                return 0;
            }
            "--hub" | "--unit" | "--key" | "--in" | "--out" | "--cost" | "--seconds"
            | "--model" => &word[2..],
            other if !other.starts_with("--") && number.is_none() => {
                number = Some(other.to_string());
                continue;
            }
            _ => {
                eprintln!("{prog}: 参数不对: {word}\n{USAGE_USAGE}");
                return 2;
            }
        };
        let Some(value) = it.next().filter(|v| !v.contains(char::is_whitespace)) else {
            eprintln!("{prog}: {word} 要一个值\n{USAGE_USAGE}");
            return 2;
        };
        match name {
            "hub" => hub = Some(value.clone()),
            "unit" => unit = Some(value.clone()),
            "key" => raw_key = Some(value.clone()),
            _ => pairs.push(format!("{name}={value}")),
        }
    }
    let (Some(n), false) = (number, pairs.is_empty()) else {
        eprintln!("{USAGE_USAGE}");
        return 2;
    };
    let link = match link(hub.as_ref(), unit.as_ref()) {
        Ok(link) => link,
        Err(why) => {
            eprintln!("{prog}: {why}");
            return 2;
        }
    };
    let key = match raw_key.as_deref() {
        Some(raw) => match format_usage_key(&link.unit, &n, raw) {
            Ok(key) => Some(key),
            Err(why) => {
                eprintln!("{prog}: {why}");
                return 2;
            }
        },
        None => None,
    };
    let body = pairs.join(" ");
    match send_single_usage(&link, &n, key.as_deref(), &body) {
        None => {
            eprintln!("{prog}: 没有连上 hub,未送达;原样重跑本命令即可(不会重复记录)");
            EX_TEMPFAIL
        }
        Some(reply) => {
            print!("{}", String::from_utf8_lossy(&reply.stdout));
            if !reply.stderr.is_empty() {
                eprintln!("{}", reply.stderr);
            }
            reply.code
        }
    }
}

const QUESTION_USAGE: &str = "用法: octoscode olp remote question ask <提问id> <问题…> | answer <提问id> | timeout <提问id>\n      (内环用 ask_outer 提问时由提问服务自动上报,一般不用手工发)";

/// `olp remote question`: tell the hub's log that an inner loop asked the
/// outer loop something, or how that question ended.
pub fn question(argv: &[String]) -> i32 {
    let prog = "olp remote question";
    let w = match words(argv) {
        Ok(w) if w.help => {
            println!("{QUESTION_USAGE}");
            return 0;
        }
        Ok(w) => w,
        Err(why) => {
            eprintln!("{prog}: {why}\n{QUESTION_USAGE}");
            return 2;
        }
    };
    if !needs_log(prog) {
        return 2;
    }
    let (request, text) = match w.rest.as_slice() {
        [kind, id, text @ ..] if kind == "ask" && !text.is_empty() => {
            (vec![kind.clone(), id.clone()], text.join(" "))
        }
        [kind, id] if kind == "answer" || kind == "timeout" => {
            (vec![kind.clone(), id.clone()], String::new())
        }
        _ => {
            eprintln!("{QUESTION_USAGE}");
            return 2;
        }
    };
    let link = match link(w.hub.as_ref(), w.unit.as_ref()) {
        Ok(link) => link,
        Err(why) => {
            eprintln!("{prog}: {why}");
            return 2;
        }
    };
    let mut full = vec!["question".to_string()];
    full.extend(request);
    // One line travels: a question's line breaks become spaces.
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    deliver(prog, &link, &full, &text)
}

/// `olp remote mirror` on the event-log channel: fetch what is new about
/// this unit's cards and rewrite the Markdown file agents read. The events
/// are kept beside it (`<file>.events.jsonl`), so each run asks only for
/// what came after the last one.
pub fn mirror(argv: &[String]) -> i32 {
    let prog = "olp remote mirror";
    let w = match words(argv) {
        Ok(w) if w.help => {
            println!("{MIRROR_USAGE}");
            return 0;
        }
        Ok(w) => w,
        Err(why) => {
            eprintln!("{prog}: {why}\n{MIRROR_USAGE}");
            return 2;
        }
    };
    let target = setting(w.to.as_ref(), "OLP_MIRROR", &conf(), "mirror");
    if target.is_empty() {
        eprintln!("{prog}: 没有镜像路径(--to、OLP_MIRROR 或 unit.conf 里的 mirror=)");
        return 2;
    }
    let link = match link(w.hub.as_ref(), w.unit.as_ref()) {
        Ok(link) => link,
        Err(why) => {
            eprintln!("{prog}: {why}");
            return 2;
        }
    };
    let target = PathBuf::from(target);
    let cache = PathBuf::from(format!("{}.events.jsonl", target.display()));
    let parse = |text: &str| -> Result<Vec<Event>, String> {
        text.lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).map_err(|e| e.to_string()))
            .collect()
    };
    let mut events = match std::fs::read_to_string(&cache) {
        Ok(text) => match parse(&text) {
            Ok(events) => events,
            Err(why) => {
                eprintln!(
                    "{prog}: 本机的事件缓存 {} 读不了({why});删掉它再同步",
                    cache.display()
                );
                return 2;
            }
        },
        Err(_) => Vec::new(),
    };
    // Ask from the last cached event itself, not from after it: the hub
    // sending that same event back is what shows the cache is about the
    // log the hub has now.
    let fetch = |after: u64| -> Result<Vec<Event>, i32> {
        let Some(reply) = send(&link, &["events".to_string(), after.to_string()], "") else {
            eprintln!("{prog}: 没有连上 hub,镜像没有更新(还是上次同步的内容)");
            return Err(EX_TEMPFAIL);
        };
        if reply.code != 0 {
            eprintln!("{}", reply.stderr);
            return Err(reply.code);
        }
        parse(&String::from_utf8_lossy(&reply.stdout)).map_err(|why| {
            eprintln!("{prog}: hub 返回的事件无法解析: {why}");
            4
        })
    };
    let last = events.last().map(|e| (e.seq, e.ts.clone()));
    let mut fresh = match fetch(last.as_ref().map_or(0, |(seq, _)| seq - 1)) {
        Ok(fresh) => fresh,
        Err(code) => return code,
    };
    if let Some((seq, ts)) = last {
        if fresh.first().is_some_and(|e| e.seq == seq && e.ts == ts) {
            fresh.remove(0);
        } else {
            // Another log, or the hub archived what was cached: the hub's
            // log as it is now is the whole truth.
            fresh = match fetch(0) {
                Ok(all) => all,
                Err(code) => return code,
            };
            println!(
                "hub 的日志换过或压缩过:本机缓存的 {} 条事件已按 hub 现有的内容重建",
                events.len()
            );
            events.clear();
        }
    }
    let added = fresh.len();
    events.extend(fresh);
    let lines: String = events
        .iter()
        .filter_map(|e| serde_json::to_string(e).ok())
        .map(|line| line + "\n")
        .collect();
    let view = super::render::render(&events);
    // Each file is replaced whole: a reader never sees half of one.
    for (path, content) in [(&cache, lines), (&target, view)] {
        if let Err(e) = replace(path, &content) {
            eprintln!("{prog}: 写不了 {}: {e}", path.display());
            return 4;
        }
    }
    println!(
        "已同步:新增 {added} 条事件,共 {} 条 → {}",
        events.len(),
        target.display()
    );
    0
}

fn replace(path: &Path, content: &str) -> std::io::Result<()> {
    super::proc::write_atomic(path, content.as_bytes())
}

/// What the watcher remembers between rounds and across restarts.
#[derive(serde::Serialize, serde::Deserialize, Default)]
#[serde(default)]
struct WatchState {
    /// When each waiting card was last nudged; negative when the agent did
    /// not pick that nudge up.
    nudged: BTreeMap<String, i64>,
    /// Nudges in a row that were not picked up.
    misses: u64,
    /// Since when the pane has not been able to take a card, and why.
    stuck: Option<(u64, String)>,
    /// Cards already reported to the hub as undelivered.
    reported: std::collections::BTreeSet<String>,
    /// How many nudges the agent started working on, per card still unclaimed.
    picked: BTreeMap<String, u32>,
    /// Follow-ups on claimed cards without a receipt: the card's last event
    /// when it was followed up, how many times since, and when.
    followed: BTreeMap<String, (u64, u32, u64)>,
    /// What `--notify` already said: `new:<N>`, `returned:<N>:<seq>`,
    /// `quiet:<N>:<seq>`. Each is said once.
    notified: std::collections::BTreeSet<String>,
}

/// What became of the wake sentence.
enum Prompted {
    /// herdr typed it and saw the agent start (working, or blocked on an
    /// approval of its own).
    Started,
    /// herdr typed it and the agent did not start.
    Stalled,
    /// herdr did not type it (the agent is blocked or gone, no server).
    Refused,
    /// The pane's screen was still changing: whatever runs there is busy.
    Busy,
}

/// Types the wake sentence and waits, as herdr does it, for the agent to
/// start: `agent prompt --wait` fails with `agent_prompt_stalled` when no
/// working or blocked state follows the submission, and with
/// `agent_blocked` — before typing anything — when the agent is blocked.
fn prompt(pane: &str, sentence: &str) -> Prompted {
    let exe = std::env::var("OLP_HERDR").ok().filter(|v| !v.is_empty());
    let mut cmd = Command::new(exe.as_deref().unwrap_or("herdr"));
    cmd.args(["agent", "prompt", pane, sentence])
        .args(["--wait", "--until", "working", "--until", "blocked"])
        .args(["--timeout", "10000"]);
    let limit = super::proc::cmd_limit(Duration::from_secs(25));
    let ran = match super::proc::run(cmd, None, limit) {
        Ok(ran) => ran,
        Err(super::proc::RunError::Spawn(_)) => return Prompted::Refused,
        Err(super::proc::RunError::Timeout) => return Prompted::Stalled,
    };
    if ran.code == Some(0) {
        return Prompted::Started;
    }
    // herdr writes its error object to stderr.
    let code = [&ran.stderr, &ran.stdout]
        .into_iter()
        .filter_map(|bytes| serde_json::from_slice::<serde_json::Value>(bytes).ok())
        .find_map(|v| v["error"]["code"].as_str().map(str::to_string))
        .unwrap_or_default();
    match code.as_str() {
        // Refused before a key was sent.
        "agent_blocked" | "agent_not_ready" | "agent_not_found" | "server_not_running" => {
            Prompted::Refused
        }
        // Anything else may have typed: never assume the prompt is clean.
        _ => Prompted::Stalled,
    }
}

/// What the pane shows now, as plain text.
fn screen(pane: &str) -> Option<String> {
    let exe = std::env::var("OLP_HERDR").ok().filter(|v| !v.is_empty());
    let mut cmd = Command::new(exe.as_deref().unwrap_or("herdr"));
    cmd.args(["pane", "read", pane]);
    let limit = super::proc::cmd_limit(Duration::from_secs(15));
    let ran = super::proc::run(cmd, None, limit).ok()?;
    (ran.code == Some(0)).then(|| ran.stdout_text())
}

/// Types a sentence into a pane whose agent herdr cannot follow (Kimi Code
/// renames its process once it works, and herdr then knows no agent there).
/// Nothing is submitted blind: the pane must be at rest, the sentence must
/// show up where it was typed — a dialog does not echo — and only then is
/// Enter pressed; it counts once that line has left the input.
fn type_in(pane: &str, sentence: &str) -> Prompted {
    let pause = std::env::var("OLP_WATCH_TYPE_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(Duration::from_millis(1500), Duration::from_millis);
    let Some(before) = screen(pane) else {
        return Prompted::Refused;
    };
    std::thread::sleep(pause);
    if screen(pane).as_ref() != Some(&before) {
        return Prompted::Busy;
    }
    if !herdr(&["pane", "send-text", pane, sentence]) {
        return Prompted::Refused;
    }
    std::thread::sleep(pause);
    let end = sentence
        .char_indices()
        .nth(12)
        .map_or(sentence.len(), |(at, _)| at);
    let head = &sentence[..end];
    let echo = screen(pane).and_then(|now| {
        now.lines()
            .rev()
            .find(|line| line.contains(head))
            .map(|line| line.trim().to_string())
    });
    let Some(echo) = echo.filter(|echo| !before.lines().any(|line| line.trim() == echo)) else {
        return Prompted::Stalled;
    };
    if !herdr(&["pane", "send-keys", pane, "Enter"]) {
        return Prompted::Stalled;
    }
    for _ in 0..10 {
        std::thread::sleep(pause.min(Duration::from_secs(1)));
        if screen(pane).is_some_and(|now| !now.lines().any(|line| line.trim() == echo)) {
            return Prompted::Started;
        }
    }
    Prompted::Stalled
}

fn disallowed_pane_kind(pane: &str) -> Option<String> {
    super::unit::pane_agent_kind(pane).filter(|kind| super::unit::is_disallowed_inner_agent(kind))
}

/// Says a sentence to the pane: by herdr when it follows the agent there;
/// with `--typed`, typed in when herdr refuses and the pane is not blocked.
fn say(pane: &str, sentence: &str, typed: bool, ready: bool) -> Option<Prompted> {
    if let Some(kind) = disallowed_pane_kind(pane) {
        eprintln!(
            "olp remote watch: 拒绝向窗格 {pane} ({kind}) 投递 — {}",
            super::unit::DISALLOWED_AGY_MSG
        );
        return Some(Prompted::Refused);
    }
    let first = ready.then(|| prompt(pane, sentence));
    match first {
        Some(Prompted::Refused) | None
            if typed && matches!(agent_status(pane).as_str(), "unknown" | "idle" | "done") =>
        {
            Some(type_in(pane, sentence))
        }
        other => other,
    }
}

/// herdr's word for the agent in a pane: `idle`, `working`, `blocked`, …;
/// `unknown` when herdr cannot say (no agent there, no server).
fn agent_status(pane: &str) -> String {
    let exe = std::env::var("OLP_HERDR").ok().filter(|v| !v.is_empty());
    let mut cmd = Command::new(exe.as_deref().unwrap_or("herdr"));
    cmd.args(["agent", "get", pane]);
    let limit = super::proc::cmd_limit(Duration::from_secs(15));
    super::proc::run(cmd, None, limit)
        .ok()
        .and_then(|ran| serde_json::from_slice::<serde_json::Value>(&ran.stdout).ok())
        .and_then(|v| {
            v["result"]["agent"]["agent_status"]
                .as_str()
                .map(str::to_string)
        })
        .unwrap_or_else(|| "unknown".to_string())
}
const INBOX_USAGE: &str = "用法: octoscode olp remote inbox [<窗格>]";
const WATCH_USAGE: &str = "用法: octoscode olp remote watch <窗格> [--once] [--interval 秒] [--renudge 秒] [--retry 秒] [--follow-up 秒] [--idle-wait 秒] [--typed] [--notify 命令]\n      octoscode olp remote watch --notify <命令> [--once] [--interval 秒] [--follow-up 秒]";

fn needs_log(prog: &str) -> bool {
    if log_mode() {
        return true;
    }
    eprintln!("{prog}: 需要事件日志(unit.conf 里 store = log);本单元的 hub 还在用 Markdown 黑板");
    false
}

/// The cards waiting for this unit, as the hub lists them.
fn pending(link: &Link, pane: Option<&str>) -> Result<serde_json::Value, (i32, String)> {
    let mut request = vec!["inbox".to_string()];
    request.extend(pane.map(str::to_string));
    let reply = send(link, &request, "").ok_or((EX_TEMPFAIL, "没有连上 hub".to_string()))?;
    if reply.code != 0 {
        return Err((reply.code, reply.stderr));
    }
    serde_json::from_slice(&reply.stdout).map_err(|e| (4, format!("hub 的回答无法解析: {e}")))
}

/// `olp remote inbox [<窗格>]`: the cards dispatched to this unit that it
/// has not claimed, as JSON. Claim one with `remote progress <N> claimed`.
pub fn inbox(argv: &[String]) -> i32 {
    let prog = "olp remote inbox";
    let w = match words(argv) {
        Ok(w) if w.help => {
            println!(
                "{INBOX_USAGE}\n\n列出派给本单元、还没领取的卡(JSON,items):body 是卡的全文,next 是接下来的命令(领取、回执)。\nheld 是已在手、还欠回执的卡;被外环打回的带 returned(打回的说明)。\n带窗格:只看派给这个窗格的卡。不带:本单元全部的卡,包括派卡时没有指定窗格的(主持是人时用这个)"
            );
            return 0;
        }
        Ok(w) if w.rest.len() <= 1 => w,
        Ok(_) => {
            eprintln!("{INBOX_USAGE}");
            return 2;
        }
        Err(why) => {
            eprintln!("{prog}: {why}\n{INBOX_USAGE}");
            return 2;
        }
    };
    if !needs_log(prog) {
        return 2;
    }
    let link = match link(w.hub.as_ref(), w.unit.as_ref()) {
        Ok(link) => link,
        Err(why) => {
            eprintln!("{prog}: {why}");
            return 2;
        }
    };
    match pending(&link, w.rest.first().map(String::as_str)) {
        Ok(mut report) => {
            with_next_steps(&mut report);
            println!(
                "{}",
                serde_json::to_string_pretty(&report).unwrap_or_else(|_| report.to_string())
            );
            0
        }
        Err((code, why)) => {
            eprintln!("{prog}: {why}");
            code
        }
    }
}

/// Says, on each waiting card, the commands that come next, so an agent
/// that was only told to look here can go on without guessing: claim, do
/// what `body` says, then ACK. A hub too old to send the body is read
/// through the mirror instead.
fn with_next_steps(report: &mut serde_json::Value) {
    // A card in hand still owes a receipt; one that came back says so.
    for card in report
        .get_mut("held")
        .and_then(|v| v.as_array_mut())
        .into_iter()
        .flatten()
    {
        let Some(n) = card.get("number").and_then(|v| v.as_u64()) else {
            continue;
        };
        let mut next = serde_json::json!({
            "ack": format!("octoscode olp remote ack {n} done|wontdo|blocked <说明>"),
        });
        if card.get("returned").is_some() {
            next["rework"] = serde_json::json!(
                "这张卡被外环打回:按 returned.text 返工,在同一分支上继续,做完重新推送并回执"
            );
        }
        card["next"] = next;
    }
    let Some(items) = report.get_mut("items").and_then(|v| v.as_array_mut()) else {
        return;
    };
    if items.is_empty() {
        return;
    }
    let mut hosted = false;
    for item in items.iter_mut() {
        let Some(n) = item.get("number").and_then(|v| v.as_u64()) else {
            continue;
        };
        let mut next = serde_json::json!({
            "claim": format!("octoscode olp remote progress {n} claimed"),
            "ack": format!("octoscode olp remote ack {n} done|wontdo|blocked <说明>"),
            // Optional, and only what the agent knows: never an estimate.
            "usage": format!("octoscode olp remote usage {n} --in <输入 token> --out <输出 token> [--cost <美元>] [--model <模型>](可选:知道这张卡的用量才报,不要估)"),
        });
        if item.get("body").is_none() {
            next["read"] = serde_json::json!("octoscode olp remote mirror");
        }
        // A card that names who implements and who reviews is not for the
        // woken agent to do itself: it hosts the unit's inner loops.
        let implementer = item.get("impl").and_then(|v| v.as_str()).unwrap_or("");
        let review: Vec<&str> = item
            .get("review")
            .and_then(|v| v.as_array())
            .map(|names| names.iter().filter_map(|n| n.as_str()).collect())
            .unwrap_or_default();
        if !implementer.is_empty() || !review.is_empty() {
            let named = |who: &str| {
                if who.is_empty() {
                    "由你定".to_string()
                } else {
                    who.to_string()
                }
            };
            next["host"] = serde_json::json!(format!(
                "这张卡指定了实现方 {}、复验方 {}:你是单元主持,不要自己实现。按 $(cat ~/.octos/outer/octoscode-home)/skills/octoloop/AGENTS.md 的「模式 unit」组织实现与对抗复验;全部复验方通过后执行 octoscode olp repo push {n} --verified-by <单元号>-<复验方>+<复验方>,再回执",
                named(implementer),
                named(&review.join("、")),
            ));
            hosted = true;
        }
        item["next"] = next;
    }
    let host = if hosted {
        ";带 next.host 的卡由你主持而不是由你实现,照 next.host 办"
    } else {
        ""
    };
    let avoid = if items.iter().any(|item| item.get("avoid").is_some()) {
        ";avoid 列出的东西不要碰,非碰不可就回执 blocked 说明"
    } else {
        ""
    };
    report["how"] = serde_json::json!(format!(
        "每张卡:先执行 next.claim 领取,按 body(卡的全文)办理,做完执行 next.ack 回执——done 附 commit/测试证据,wontdo 附理由,blocked 附原因{avoid}{host}"
    ));
}

/// The one sentence a pane is woken with. It carries no card content: the
/// inbox is where the card is, this only says to look.
pub fn wake_sentence(pane: &str) -> String {
    format!("有新派卡,请执行:octoscode olp remote inbox {pane},再按输出里的 next 领取、办理、回执")
}

/// What the watcher types into a pane that sits idle on claimed cards.
/// Fixed but for the numbers: nothing of the cards' text.
pub fn follow_up_sentence(pane: &str, cards: &[String]) -> String {
    format!(
        "已领取的卡 #{} 还没有回执,而这个窗格已经空闲:请接着办理(卡的全文在 octoscode olp remote inbox {pane} 输出的 held 里);办完或办不了都要回执(octoscode olp remote ack <N> done|blocked <说明>)",
        cards.join("、#")
    )
}

/// What the watcher types when the outer loop sent cards back. Fixed but
/// for the numbers: the reason is in the inbox, not here.
pub fn returned_sentence(pane: &str, cards: &[String]) -> String {
    format!(
        "卡 #{} 被外环打回:请执行 octoscode olp remote inbox {pane},打回的说明在输出的 held 里该卡的 returned.text;按说明返工后重新回执(octoscode olp remote ack <N> done|blocked <说明>)",
        cards.join("、#")
    )
}

/// What `--notify` says, by kind. Fixed but for the numbers.
fn notice(kind: &str, cards: &[String], pane: Option<&str>) -> String {
    let numbers = cards.join("、#");
    let inbox = match pane {
        Some(pane) => format!("octoscode olp remote inbox {pane}"),
        None => "octoscode olp remote inbox".to_string(),
    };
    match kind {
        "new" => format!("有新派卡 #{numbers}:执行 {inbox} 查看(items),按 next 领取、办理、回执"),
        "returned" => format!(
            "卡 #{numbers} 被外环打回:执行 {inbox},打回的说明在 held 里该卡的 returned.text"
        ),
        _ => {
            format!("已领取的卡 #{numbers} 还没有回执:执行 {inbox} 查看(held),办完或办不了都要回执")
        }
    }
}

/// Hands one notice to the command the operator chose: the sentence on
/// stdin, what it is about in `OLP_NOTIFY_*`. What it does with it — a
/// desktop alert, a mail, a chat message — is its own business. It gets 30
/// seconds; a failure is said and the notice is tried again next round.
fn notify(command: &str, unit: &str, kind: &str, cards: &[String], sentence: &str) -> bool {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", command])
        .env("OLP_NOTIFY_KIND", kind)
        .env("OLP_NOTIFY_CARDS", cards.join(","))
        .env("OLP_NOTIFY_UNIT", unit);
    let line = format!("{sentence}\n");
    match super::proc::run(cmd, Some(line.as_bytes()), Duration::from_secs(30)) {
        Ok(ran) if ran.code == Some(0) => true,
        Ok(ran) => {
            eprintln!(
                "olp remote watch: 通知命令没有成功(退出码 {:?}):{}",
                ran.code,
                ran.stderr_text().trim()
            );
            false
        }
        Err(_) => {
            eprintln!("olp remote watch: 通知命令没有跑起来或超过 30 秒");
            false
        }
    }
}

fn herdr(args: &[&str]) -> bool {
    let exe = std::env::var("OLP_HERDR").ok().filter(|v| !v.is_empty());
    let mut cmd = Command::new(exe.as_deref().unwrap_or("herdr"));
    cmd.args(args);
    super::proc::run(cmd, None, super::outer::herdr_deadline(args))
        .is_ok_and(|ran| ran.code == Some(0))
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// `olp remote watch <窗格>`: the unit's watcher. Not an agent: it asks the
/// hub what waits for this pane and, when something new does and the agent
/// in the pane is idle, types the one fixed sentence. It never reads a
/// card. A card is nudged once, and again after `--renudge` seconds if it
/// is still unclaimed; a busy agent is left alone until the next round.
/// A nudge counts only if the agent then starts working: herdr also calls
/// an agent idle while a dialog covers its prompt, and a sentence typed
/// there is lost. Such a nudge is tried once more after `--retry` seconds;
/// after two in a row the pane is not taking input, and typing into it
/// again only piles sentences up in its prompt, so the watcher falls back
/// to the `--renudge` pace. A pane that cannot take its cards for `--retry`
/// seconds — blocked on a dialog or an approval, no agent in it, or not
/// picking nudges up — is reported to the hub (`progress <N> undelivered`),
/// where the outer loop's inbox shows it: a card is claimed or known to be
/// stuck, never silently waiting.
pub fn watch(argv: &[String]) -> i32 {
    let prog = "olp remote watch";
    super::who::speak_as_tool();
    let (mut once, mut interval, mut renudge, mut idle_wait) = (false, 15u64, 900u64, 5u64);
    let (mut retry, mut follow_up) = (120u64, 900u64);
    let mut follow_up_given = false;
    let mut typed = false;
    let mut notify_with: Option<String> = None;
    let mut rest = Vec::new();
    let mut it = argv.iter();
    while let Some(word) = it.next() {
        let mut seconds = |slot: &mut u64| match it.next().and_then(|v| v.parse::<u64>().ok()) {
            Some(value) => {
                *slot = value;
                true
            }
            None => false,
        };
        let ok = match word.as_str() {
            "-h" | "--help" => {
                println!(
                    "{WATCH_USAGE}\n\n单元值守:有新派卡且窗格里的 agent 空闲时,往窗格发一句固定短句。不读卡的内容。\n发话后 agent 没有开始工作(例如有对话框挡着)的,--retry 秒后再发一次;连续两次都没接住就不再追着发,\n改按 --renudge 的间隔。\n窗格持续 --retry 秒接不了卡(被对话框或审批挡住、里面没有 agent、发话没人接)时向 hub 报告送达失败,外环的收件箱里会看到。已开始工作而卡仍未领取的,--renudge 秒后再发。\n已领取的卡 --follow-up 秒没有新事件、窗格又空闲(主持停在半路)时,发一句请它接着办并回执;同一张卡在没有新事件期间最多发两次,\n之后由 hub 的停滞判定接手。卡被外环打回时不等这段时间,窗格一空闲就请它返工。\n--notify <命令>:有新派卡、卡被打回、已领取的卡静默过久时,各执行一次这条命令(sh -c),短句从 stdin 给它,\n环境变量 OLP_NOTIFY_KIND(new/returned/quiet)、OLP_NOTIFY_CARDS(卡号,逗号分隔)、OLP_NOTIFY_UNIT。用什么通知由命令决定;\n短句只带卡号。命令失败的下一轮再试。带 --notify 时可以不给窗格:主持是人,只通知、不往任何窗格发话。\n--typed:窗格里是 herdr 跟不上的 agent(如 Kimi Code,一开始工作 herdr 就认不出它)时用。herdr 不肯发话而窗格没被挡住时,\n值守直接把短句敲进去:先等屏幕静止,敲入后要在屏幕上看到这句话才按回车,那一行离开输入框才算送达。只对确实放着 agent 的窗格用。"
                );
                return 0;
            }
            "--once" => {
                once = true;
                true
            }
            "--interval" => seconds(&mut interval),
            "--renudge" => seconds(&mut renudge),
            "--retry" => seconds(&mut retry),
            "--follow-up" => {
                follow_up_given = true;
                seconds(&mut follow_up)
            }
            "--idle-wait" => seconds(&mut idle_wait),
            "--typed" => {
                typed = true;
                true
            }
            "--notify" => {
                notify_with = it.next().filter(|c| !c.trim().is_empty()).cloned();
                notify_with.is_some()
            }
            other if other.starts_with("--") => false,
            other => {
                rest.push(other.to_string());
                true
            }
        };
        if !ok {
            eprintln!("{prog}: 参数不对: {word}\n{WATCH_USAGE}");
            return 2;
        }
    }
    // With `--notify` the watcher can serve a host without a pane: a person.
    let pane: Option<&String> = match rest.as_slice() {
        [pane] => Some(pane),
        [] if notify_with.is_some() => None,
        _ => {
            eprintln!("{WATCH_USAGE}");
            return 2;
        }
    };
    if pane.is_some_and(|p| !super::card::is_pane(p)) || !needs_log(prog) {
        eprintln!("{WATCH_USAGE}");
        return 2;
    }
    let link = match link(None, None) {
        Ok(link) => link,
        Err(why) => {
            eprintln!("{prog}: {why}");
            return 2;
        }
    };
    let state_path = std::env::var_os("OLP_WATCH_STATE")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| {
                Path::new(&home).join(format!(
                    ".octos/outer/watch/{}-{}.json",
                    link.unit,
                    pane.map_or("notify".to_string(), |p| p.replace(':', "_"))
                ))
            })
        });
    let Some(state_path) = state_path else {
        eprintln!("{prog}: 找不到 HOME,无处记录已提醒过的卡");
        return 2;
    };
    if let Some(p) = pane {
        if let Some(kind) = disallowed_pane_kind(p) {
            eprintln!(
                "{prog}: 窗格 {p} 运行着 {kind} — {}",
                super::unit::DISALLOWED_AGY_MSG
            );
            return 2;
        }
    }
    loop {
        let mut st: WatchState = std::fs::read_to_string(&state_path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        match pending(&link, pane.map(String::as_str)) {
            Err((_, why)) => eprintln!("{prog}: {why}(下一轮再试)"),
            Ok(report) => 'round: {
                // The hub's setting, unless this watcher was told its own.
                let follow_up = if follow_up_given {
                    follow_up
                } else {
                    report["tuning"]["follow_up_after"]
                        .as_u64()
                        .unwrap_or(follow_up)
                };
                if let Some(command) = &notify_with {
                    // What there is to say now, by kind; each said once.
                    let mut now_due: BTreeMap<&str, Vec<(String, String)>> = BTreeMap::new();
                    for item in report["items"].as_array().into_iter().flatten() {
                        if let Some(n) = item["number"].as_u64() {
                            now_due
                                .entry("new")
                                .or_default()
                                .push((format!("new:{n}"), n.to_string()));
                        }
                    }
                    for card in report["held"].as_array().into_iter().flatten() {
                        let (Some(n), Some(seq)) =
                            (card["number"].as_u64(), card["last_seq"].as_u64())
                        else {
                            continue;
                        };
                        if card["returned"]["seq"].as_u64().is_some() {
                            now_due
                                .entry("returned")
                                .or_default()
                                .push((format!("returned:{n}:{seq}"), n.to_string()));
                        } else if card["quiet_seconds"].as_i64().unwrap_or(0)
                            >= i64::try_from(follow_up).unwrap_or(i64::MAX)
                        {
                            now_due
                                .entry("quiet")
                                .or_default()
                                .push((format!("quiet:{n}:{seq}"), n.to_string()));
                        }
                    }
                    st.notified
                        .retain(|key| now_due.values().flatten().any(|(k, _)| k == key));
                    for kind in ["new", "returned", "quiet"] {
                        let fresh: Vec<&(String, String)> = now_due
                            .get(kind)
                            .into_iter()
                            .flatten()
                            .filter(|(key, _)| !st.notified.contains(key))
                            .collect();
                        if fresh.is_empty() {
                            continue;
                        }
                        let cards: Vec<String> = fresh.iter().map(|(_, n)| n.clone()).collect();
                        let sentence = notice(kind, &cards, pane.map(String::as_str));
                        if notify(command, &link.unit, kind, &cards, &sentence) {
                            println!("已通知:{sentence}");
                            st.notified
                                .extend(fresh.into_iter().map(|(key, _)| key.clone()));
                        }
                    }
                }
                let Some(pane) = pane else {
                    let text = serde_json::to_string(&st).unwrap_or_else(|_| "{}".to_string());
                    if let Err(e) = replace(&state_path, &text) {
                        eprintln!("{prog}: 记不下已通知的卡 {}: {e}", state_path.display());
                    }
                    break 'round;
                };
                let waiting: Vec<String> = report["items"]
                    .as_array()
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|i| i["number"].as_u64())
                            .map(|n| n.to_string())
                            .collect()
                    })
                    .unwrap_or_default();
                // Forget cards that are no longer waiting.
                st.nudged.retain(|card, _| waiting.contains(card));
                st.reported.retain(|card| waiting.contains(card));
                st.picked.retain(|card, _| waiting.contains(card));
                // The agent started on two nudges and the card is still not
                // claimed when the next one is due: it works and gets
                // nowhere (an error, a quota). The hub is told once.
                let abandoned: Vec<(String, u32)> = waiting
                    .iter()
                    .filter(|card| !st.reported.contains(*card))
                    .filter_map(|card| {
                        let times = *st.picked.get(card).filter(|n| **n >= 2)?;
                        let at = st.nudged.get(card).filter(|at| **at > 0)?;
                        (now() >= at.unsigned_abs() + renudge).then(|| (card.clone(), times))
                    })
                    .collect();
                for (card, times) in abandoned {
                    let request = ["progress", card.as_str(), "undelivered"].map(str::to_string);
                    let text = format!(
                        "窗格 {pane}:agent 已 {times} 次开始工作,卡仍未领取(可能出错或额度用完)"
                    );
                    match send(&link, &request, &text) {
                        Some(reply) => {
                            if reply.code == 0 {
                                println!("已向 hub 报告:#{card} 提醒了 {times} 次仍未领取");
                            } else {
                                eprintln!(
                                    "{prog}: hub 没有收下 #{card} 的送达失败报告: {}",
                                    reply.stderr
                                );
                            }
                            st.reported.insert(card);
                        }
                        None => eprintln!("{prog}: 没有连上 hub,送达失败的报告下一轮再发"),
                    }
                }
                if waiting.is_empty() {
                    st.misses = 0;
                    st.stuck = None;
                }
                let due = waiting.iter().any(|card| {
                    st.nudged.get(card).is_none_or(|at| {
                        let after = if *at < 0 && st.misses < 2 {
                            retry
                        } else {
                            renudge
                        };
                        now() >= at.unsigned_abs() + after
                    })
                });
                let timeout = (idle_wait * 1000).to_string();
                // Not idle, or herdr would not type: a working agent is
                // simply busy; anything else cannot take a card.
                let not_ready = |st: &mut WatchState| {
                    let status = agent_status(pane);
                    if status == "working" {
                        if st.misses == 0 {
                            st.stuck = None;
                        }
                    } else if st.stuck.is_none() {
                        println!("窗格 {pane} 现在接不了提醒(agent 状态:{status}),没有往里打字");
                        st.stuck = Some((now(), format!("agent 状态 {status}")));
                    }
                };
                if due {
                    let idle = herdr(&[
                        "agent",
                        "wait",
                        pane,
                        "--until",
                        "idle",
                        "--until",
                        "done",
                        "--timeout",
                        &timeout,
                    ]);
                    match say(pane, &wake_sentence(pane), typed, idle) {
                        Some(Prompted::Started) => {
                            let at = i64::try_from(now()).unwrap_or(i64::MAX);
                            // One sentence covers everything that waits.
                            for card in &waiting {
                                st.nudged.insert(card.clone(), at);
                                *st.picked.entry(card.clone()).or_default() += 1;
                            }
                            st.misses = 0;
                            st.stuck = None;
                            println!("已提醒窗格 {pane}:{} 张卡待领取", waiting.len());
                        }
                        Some(Prompted::Stalled) => {
                            let at = i64::try_from(now()).unwrap_or(i64::MAX);
                            for card in &waiting {
                                st.nudged.insert(card.clone(), -at);
                            }
                            st.misses += 1;
                            st.stuck
                                .get_or_insert((now(), "发话后 agent 没有开始工作".to_string()));
                            if st.misses < 2 {
                                println!(
                                    "已往窗格 {pane} 发话,但 agent 没有开始工作(可能有对话框挡着输入);{retry} 秒后再发一次"
                                );
                            } else {
                                println!(
                                    "窗格 {pane} 连续 {} 次没有接住提醒,不再追着发(改为每 {renudge} 秒一次)",
                                    st.misses
                                );
                            }
                        }
                        // Busy: left alone until the next round.
                        Some(Prompted::Busy) => {}
                        Some(Prompted::Refused) | None => not_ready(&mut st),
                    }
                } else if !waiting.is_empty() {
                    // Nudged and not claimed yet: a pane that got stuck since
                    // (an approval, a dialog, the agent gone) is still the
                    // hub's to know about.
                    let status = agent_status(pane);
                    // With `--typed`, herdr not knowing the agent is expected.
                    if matches!(status.as_str(), "idle" | "done" | "working")
                        || (typed && status == "unknown")
                    {
                        if st.misses == 0 {
                            st.stuck = None;
                        }
                    } else {
                        not_ready(&mut st);
                    }
                }
                // A pane that has not taken its cards for `--retry` seconds
                // is the hub's to know about: said once per card.
                if let Some((since, why)) = st.stuck.clone() {
                    if now() >= since + retry {
                        for card in &waiting {
                            if st.reported.contains(card) {
                                continue;
                            }
                            let request =
                                ["progress", card.as_str(), "undelivered"].map(str::to_string);
                            let text = format!("窗格 {pane}:{why}");
                            match send(&link, &request, &text) {
                                Some(reply) if reply.code == 0 => {
                                    println!("已向 hub 报告:#{card} 没有送达窗格 {pane}({why})");
                                    st.reported.insert(card.clone());
                                }
                                Some(reply) => {
                                    eprintln!(
                                        "{prog}: hub 没有收下 #{card} 的送达失败报告: {}",
                                        reply.stderr
                                    );
                                    st.reported.insert(card.clone());
                                }
                                None => eprintln!("{prog}: 没有连上 hub,送达失败的报告下一轮再发"),
                            }
                        }
                    }
                }
                // Claimed, no receipt, nothing new for `--follow-up` seconds
                // and the pane idle: the host stopped half-way. Asked to go
                // on, at most twice while the card stays silent.
                // A card the outer loop sent back is said at once: nothing
                // else wakes the host for it, and waiting out the silence
                // first only delays the rework.
                let held: Vec<(String, u64, bool)> = report["held"]
                    .as_array()
                    .map(|cards| {
                        cards
                            .iter()
                            .filter_map(|c| {
                                let back = c["returned"]["seq"].as_u64().is_some();
                                let quiet = c["quiet_seconds"].as_i64().unwrap_or(0)
                                    >= i64::try_from(follow_up).unwrap_or(i64::MAX);
                                (back || quiet).then_some(())?;
                                Some((
                                    c["number"].as_u64()?.to_string(),
                                    c["last_seq"].as_u64()?,
                                    back,
                                ))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                st.followed.retain(|card, (seq, _, _)| {
                    report["held"].as_array().is_some_and(|cards| {
                        cards.iter().any(|c| {
                            c["number"].as_u64().map(|n| n.to_string()).as_ref() == Some(card)
                                && c["last_seq"].as_u64() == Some(*seq)
                        })
                    })
                });
                let mut behind: Vec<(String, u64, bool)> = held
                    .into_iter()
                    .filter(|(card, _, _)| {
                        st.followed
                            .get(card)
                            .is_none_or(|(_, times, at)| *times < 2 && now() >= at + follow_up)
                    })
                    .collect();
                // One sentence a round: the returned cards first.
                let back = behind.iter().any(|(_, _, back)| *back);
                behind.retain(|(_, _, is_back)| *is_back == back);
                if waiting.is_empty()
                    && !behind.is_empty()
                    && (matches!(agent_status(pane).as_str(), "idle" | "done")
                        || (typed && agent_status(pane) == "unknown"))
                {
                    let numbers: Vec<String> =
                        behind.iter().map(|(card, _, _)| card.clone()).collect();
                    let sentence = if back {
                        returned_sentence(pane, &numbers)
                    } else {
                        follow_up_sentence(pane, &numbers)
                    };
                    if matches!(
                        say(pane, &sentence, typed, true),
                        Some(Prompted::Started | Prompted::Stalled)
                    ) {
                        for (card, seq, _) in behind {
                            let times = st.followed.get(&card).map_or(0, |(_, times, _)| *times);
                            st.followed.insert(card, (seq, times + 1, now()));
                        }
                        if back {
                            println!(
                                "卡 #{} 被外环打回:已请窗格 {pane} 返工",
                                numbers.join("、#")
                            );
                        } else {
                            println!(
                                "窗格 {pane} 空闲,已领取的卡 #{} 还没有回执:已请它接着办",
                                numbers.join("、#")
                            );
                        }
                    }
                }
                let text = serde_json::to_string(&st).unwrap_or_else(|_| "{}".to_string());
                if let Err(e) = replace(&state_path, &text) {
                    eprintln!("{prog}: 记不下已提醒的卡 {}: {e}", state_path.display());
                }
            }
        }
        if once {
            return 0;
        }
        std::thread::sleep(std::time::Duration::from_secs(interval.max(1)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_usage_entries_splits_under_limit_and_preserves_every_line() {
        // Build > 60 KiB of entries (2000 entries x ~40 bytes = ~80 KiB).
        let owned: Vec<(String, String)> = (0..2000)
            .map(|i| {
                (
                    format!("m07:usage:2:relay:1:{i}"),
                    "in=100 model=k3".to_string(),
                )
            })
            .collect();
        let refs: Vec<(String, &str)> =
            owned.iter().map(|(k, v)| (k.clone(), v.as_str())).collect();
        let chunks = chunk_usage_entries(&refs, 60 * 1024);
        assert!(
            chunks.len() >= 2,
            "expected multiple chunks, got {}",
            chunks.len()
        );
        let mut total_lines = 0usize;
        let mut expected_start = 0usize;
        for (payload, range) in &chunks {
            assert!(
                payload.len() <= 60 * 1024,
                "chunk exceeded 60 KiB: {}",
                payload.len()
            );
            assert_eq!(range.start, expected_start);
            expected_start = range.end;
            let count = payload.lines().count();
            assert_eq!(count, range.len());
            total_lines += count;
        }
        assert_eq!(total_lines, 2000);
        assert_eq!(expected_start, 2000);
    }
}

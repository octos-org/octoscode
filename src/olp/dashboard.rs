//! `octoscode olp dashboard` — strictly read-only panoramic HTTP/1.1 + SSE
//! server over an OctoLoop event log and unit registry.
//!
//! Serves:
//! - `GET /` — embedded panoramic UI (`dashboard.html`)
//! - `GET /api/snapshot` — current JSON snapshot (cards, units, events, metrics)
//! - `GET /api/stream` — Server-Sent Events stream (`event: snapshot`, 15s `: ping`)
//!
//! Strictly read-only: reads log segments locklessly (`Log::history_readonly`)
//! and unit files directly (`unit::report_at`), never creating locks, files, or
//! invoking `herdr`.
//!
//! Exit codes: 0 clean shutdown; 1 bind/runtime error; 2 usage/argument error.

use std::collections::BTreeMap;
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use chrono::{Local, SecondsFormat, Utc};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, watch};

use super::cards;
use super::inbox::{self, Partition};
use super::log::{Event, Log};
use super::metrics::{self, Row, Summary, Usage};
use super::proc;
use super::unit;

const PROG: &str = "olp dashboard";
const DEFAULT_BIND: &str = "127.0.0.1:7788";
const DEFAULT_INTERVAL_SECS: u64 = 2;
const MIN_INTERVAL_SECS: u64 = 1;
const MAX_INTERVAL_SECS: u64 = 60;
const MAX_CONCURRENT_CONNS: usize = 64;
const MAX_HEADER_BYTES: usize = 16 * 1024;
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(5);
const SSE_PING_INTERVAL: Duration = Duration::from_secs(15);
const MAX_SETTLED_CARDS: usize = 50;
const MAX_RECENT_EVENTS: usize = 100;
const MAX_SUMMARY_CHARS: usize = 200;

const DASHBOARD_HTML: &str = include_str!("dashboard.html");

const USAGE: &str = "用法: octoscode olp dashboard --log <日志目录> [选项]

只读全景监控台(HTTP/1.1 + SSE),展示卡、单元、事件流与交付指标。绝不写入日志目录、单元目录或任何锁文件。

选项:
  --log <目录>            事件日志目录(必填)
  --units-dir <目录>      单元登记与心跳目录(默认读取 OLP_UNITS_DIR 或 ~/.octos/outer/units)
  --bind <host:port>      监听地址(默认 127.0.0.1:7788;支持 :0 或 127.0.0.1:0 随机端口)
  --interval <秒>         后台刷新间隔,1..=60 秒(默认 2)
  --stale-after <秒>      单元失联判定阈值(默认 180)
  --duty-project <目录>   同时展示该项目的 outer-duty 主审权状态与持锁者信息
  --outer-agent <名称>    显式指定大外环主控 Agent(未指定时回退到 OLP_OUTER_AGENT)
  --auth <user:pass>      启用 HTTP Basic Auth(未指定时回退到环境变量 OLP_DASHBOARD_AUTH)
  -h, --help              显示此帮助

路由:
  GET /                   全景面板 HTML
  GET /api/snapshot       当前完整快照 JSON
  GET /api/stream         SSE 实时推送(event: snapshot,每 15 秒心跳 : ping)

退出码:0 正常退出;1 监听或运行失败;2 参数错误";

#[derive(Clone, Debug)]
pub struct Config {
    pub log_dir: PathBuf,
    pub units_dir: Option<PathBuf>,
    pub bind: String,
    pub interval_secs: u64,
    pub stale_after: u64,
    pub duty_project: Option<String>,
    pub outer_agent: Option<String>,
    pub auth: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DutyInfo {
    pub project: String,
    pub state: String,
    pub holder: Option<String>,
    pub pid: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct OuterInfo {
    pub agent: String,
    pub source: String,
    pub pid: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Counts {
    pub total_cards: usize,
    pub inbox: usize,
    pub working: usize,
    pub snoozed: usize,
    pub settled: usize,
    pub blocked: usize,
    pub units_total: usize,
    pub units_healthy: usize,
    pub units_degraded: usize,
    pub units_stale: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct CardMetrics {
    pub to_claim: Option<i64>,
    pub to_first_progress: Option<i64>,
    pub work: Option<i64>,
    pub outer_wait: Option<i64>,
    pub total: Option<i64>,
    pub usage: Usage,
}

#[derive(Clone, Debug, Serialize)]
pub struct TimelineEntry {
    pub seq: u64,
    pub ts: String,
    pub kind: String,
    pub actor: String,
    pub summary: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct CardView {
    pub number: u64,
    pub title: String,
    pub unit: Option<String>,
    pub impl_by: Option<String>,
    pub review: Vec<String>,
    pub parent: Option<u64>,
    pub partition: Partition,
    pub reason: String,
    pub claimed: bool,
    pub blocked: bool,
    pub returns: u64,
    pub review_rounds: u64,
    pub pushed: bool,
    pub last_seq: u64,
    pub last_ts: String,
    pub last_kind: String,
    pub metrics: CardMetrics,
    pub timeline: Vec<TimelineEntry>,
}

#[derive(Clone, Debug, Serialize)]
pub struct EventEntry {
    pub seq: u64,
    pub ts: String,
    pub kind: String,
    pub card: Option<u64>,
    pub actor: String,
    pub unit: Option<String>,
    pub summary: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct DashboardMetrics {
    pub summary: Summary,
    pub by_unit: BTreeMap<String, Summary>,
    pub by_cluster: BTreeMap<String, Summary>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Snapshot {
    pub generated_at: String,
    pub log_dir: String,
    pub head_seq: u64,
    pub duty: Option<DutyInfo>,
    pub outer: OuterInfo,
    pub counts: Counts,
    pub units: Vec<Value>,
    pub cards: Vec<CardView>,
    pub events: Vec<EventEntry>,
    pub metrics: DashboardMetrics,
}

#[derive(Clone)]
struct SnapshotState {
    fingerprint: [u8; 32],
    json: Arc<String>,
}

#[derive(Clone)]
struct AuthConfig {
    /// SHA-256 digest of `"user:pass"` for length-hiding constant-time checks.
    expected_digest: [u8; 32],
}

impl AuthConfig {
    fn from_credentials(creds: &str) -> Self {
        let digest = Sha256::digest(creds.as_bytes());
        let mut expected_digest = [0u8; 32];
        expected_digest.copy_from_slice(&digest);
        Self { expected_digest }
    }

    fn verify_header(&self, header_value: &str) -> bool {
        let trimmed = header_value.trim();
        let Some((scheme, rest)) = trimmed.split_once(|c: char| c.is_ascii_whitespace()) else {
            return false;
        };
        if !scheme.eq_ignore_ascii_case("basic") {
            return false;
        }
        let token = rest.trim();
        let Some(decoded) = base64_decode(token) else {
            return false;
        };
        let got = Sha256::digest(&decoded);
        ct_eq(&got, &self.expected_digest)
    }
}

// --- Pure Rust RFC 4648 Base64 & constant-time compare --------------------

const B64_TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Constant-time byte slice equality (no early exit on content mismatch).
pub(crate) fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Standard RFC 4648 Base64 encoder (with `=` padding).
pub fn base64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64_TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(B64_TABLE[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64_TABLE[((n >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64_TABLE[(n & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn b64_val(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// Strict RFC 4648 Base64 decoder (rejects malformed length, characters, or padding).
pub fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let bytes = input.as_bytes();
    if bytes.is_empty() {
        return Some(Vec::new());
    }
    if bytes.len() % 4 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    let chunks = bytes.len() / 4;
    for (idx, chunk) in bytes.chunks_exact(4).enumerate() {
        let last = idx + 1 == chunks;
        let c0 = b64_val(chunk[0])?;
        let c1 = b64_val(chunk[1])?;
        if chunk[2] == b'=' {
            if !last || chunk[3] != b'=' {
                return None;
            }
            if (c1 & 0x0f) != 0 {
                return None;
            }
            out.push((c0 << 2) | (c1 >> 4));
        } else if chunk[3] == b'=' {
            if !last {
                return None;
            }
            let c2 = b64_val(chunk[2])?;
            if (c2 & 0x03) != 0 {
                return None;
            }
            out.push((c0 << 2) | (c1 >> 4));
            out.push((c1 << 4) | (c2 >> 2));
        } else {
            let c2 = b64_val(chunk[2])?;
            let c3 = b64_val(chunk[3])?;
            out.push((c0 << 2) | (c1 >> 4));
            out.push((c1 << 4) | (c2 >> 2));
            out.push((c2 << 6) | c3);
        }
    }
    Some(out)
}

// --- CLI parsing ----------------------------------------------------------

fn validate_auth(raw: &str) -> Result<String, String> {
    if raw.contains(['\r', '\n']) {
        return Err("--auth / OLP_DASHBOARD_AUTH 不能包含换行符".to_string());
    }
    let Some((user, pass)) = raw.split_once(':') else {
        return Err("--auth 格式必须为 <user:pass>".to_string());
    };
    if user.is_empty() || pass.is_empty() {
        return Err("--auth 的用户名和密码都不能为空(<user:pass>)".to_string());
    }
    Ok(raw.to_string())
}

fn normalize_bind(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(port) = trimmed.strip_prefix(':') {
        format!("127.0.0.1:{port}")
    } else {
        trimmed.to_string()
    }
}

enum ParseOutcome {
    Help,
    Config(Config),
}

fn parse_args(
    argv: &[String],
    env_auth: Option<String>,
    env_outer_agent: Option<String>,
) -> Result<ParseOutcome, String> {
    let mut log_dir: Option<PathBuf> = None;
    let mut units_dir: Option<PathBuf> = None;
    let mut bind = DEFAULT_BIND.to_string();
    let mut interval_secs = DEFAULT_INTERVAL_SECS;
    let mut stale_after = unit::DEFAULT_STALE;
    let mut duty_project: Option<String> = None;
    let mut outer_agent_arg: Option<String> = None;
    let mut auth_arg: Option<String> = None;

    let mut iter = argv.iter();
    while let Some(word) = iter.next() {
        if word == "-h" || word == "--help" {
            return Ok(ParseOutcome::Help);
        }
        let (flag, inline) = match word.split_once('=') {
            Some((k, v)) if k.starts_with("--") => (k, Some(v.to_string())),
            _ => (word.as_str(), None),
        };
        let mut take_val = |name: &str| -> Result<String, String> {
            match inline.as_ref() {
                Some(v) => Ok(v.clone()),
                None => iter
                    .next()
                    .cloned()
                    .ok_or_else(|| format!("{name} 需要一个值")),
            }
        };
        match flag {
            "--log" => log_dir = Some(PathBuf::from(take_val("--log")?)),
            "--units-dir" => units_dir = Some(PathBuf::from(take_val("--units-dir")?)),
            "--bind" => bind = normalize_bind(&take_val("--bind")?),
            "--interval" => {
                let raw = take_val("--interval")?;
                let parsed = raw
                    .parse::<u64>()
                    .map_err(|_| format!("--interval 必须是整数: {raw}"))?;
                if !(MIN_INTERVAL_SECS..=MAX_INTERVAL_SECS).contains(&parsed) {
                    return Err(format!(
                        "--interval 必须在 {MIN_INTERVAL_SECS}..={MAX_INTERVAL_SECS} 秒之间: {parsed}"
                    ));
                }
                interval_secs = parsed;
            }
            "--stale-after" => {
                let raw = take_val("--stale-after")?;
                let parsed = raw
                    .parse::<u64>()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or_else(|| format!("--stale-after 必须是正整数: {raw}"))?;
                stale_after = parsed;
            }
            "--duty-project" => {
                let val = take_val("--duty-project")?;
                if val.trim().is_empty() {
                    return Err("--duty-project 不能为空".to_string());
                }
                duty_project = Some(val);
            }
            "--outer-agent" => {
                let val = take_val("--outer-agent")?;
                let trimmed = val.trim().to_string();
                if trimmed.is_empty() {
                    return Err("--outer-agent 不能为空".to_string());
                }
                outer_agent_arg = Some(trimmed);
            }
            "--auth" => auth_arg = Some(take_val("--auth")?),
            other => return Err(format!("不认识的参数: {other}")),
        }
    }

    let Some(log_dir) = log_dir else {
        return Err("缺少必填参数 --log <日志目录>".to_string());
    };
    if !log_dir.is_dir() {
        return Err(format!("日志目录不存在或不是目录: {}", log_dir.display()));
    }
    if bind.is_empty() {
        return Err("--bind 不能为空".to_string());
    }

    let raw_auth = auth_arg.or(env_auth.filter(|v| !v.is_empty()));
    let auth = match raw_auth {
        Some(raw) => Some(validate_auth(&raw)?),
        None => None,
    };

    let outer_agent = outer_agent_arg.or_else(|| {
        env_outer_agent
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    });

    Ok(ParseOutcome::Config(Config {
        log_dir,
        units_dir,
        bind,
        interval_secs,
        stale_after,
        duty_project,
        outer_agent,
        auth,
    }))
}

// --- Snapshot builder (strictly read-only) --------------------------------

fn truncate_single_line(text: &str) -> String {
    let compact: String = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_string();
    let mut out: String = compact.chars().take(MAX_SUMMARY_CHARS).collect();
    if compact.chars().count() > MAX_SUMMARY_CHARS {
        out.push('…');
    }
    out
}

fn data_str<'a>(event: &'a Event, field: &str) -> &'a str {
    event
        .data
        .get(field)
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn event_summary(event: &Event) -> String {
    let raw = match event.kind.as_str() {
        "dispatched" => {
            let title = data_str(event, "title");
            let pane = data_str(event, "pane");
            if pane.is_empty() {
                title.to_string()
            } else {
                format!("{title} (pane {pane})")
            }
        }
        "progress" => {
            let node = data_str(event, "node");
            let text = data_str(event, "text");
            if text.is_empty() {
                node.to_string()
            } else if node.is_empty() {
                text.to_string()
            } else {
                format!("{node}: {text}")
            }
        }
        "ack" => {
            let result = data_str(event, "result");
            let text = data_str(event, "text");
            if text.is_empty() {
                result.to_string()
            } else {
                format!("{result}: {text}")
            }
        }
        "pushed" => {
            let branch = data_str(event, "branch");
            let sha = data_str(event, "sha");
            let text = data_str(event, "text");
            if !branch.is_empty() && !sha.is_empty() {
                let short: String = sha.chars().take(8).collect();
                format!("{branch}@{short}")
            } else if !text.is_empty() {
                text.to_string()
            } else {
                sha.chars().take(12).collect()
            }
        }
        "accepted" | "returned" | "voided" | "snoozed" | "note" | "alert" => {
            data_str(event, "text").to_string()
        }
        "usage" => {
            let in_tok = event
                .data
                .get("input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let out_tok = event
                .data
                .get("output_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let cost = event
                .data
                .get("cost_usd")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let secs = event
                .data
                .get("seconds")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            format!("in={in_tok} out={out_tok} ${cost:.4} {secs}s")
        }
        "asked" => {
            let id = data_str(event, "id");
            let q = data_str(event, "question");
            if id.is_empty() {
                q.to_string()
            } else {
                format!("[{id}] {q}")
            }
        }
        "answered" => {
            let id = data_str(event, "id");
            let a = data_str(event, "answer");
            if id.is_empty() {
                a.to_string()
            } else {
                format!("[{id}] {a}")
            }
        }
        "timed_out" => {
            let id = data_str(event, "id");
            format!("[{id}] timed out")
        }
        "unit_state" => {
            let state = data_str(event, "state");
            let reason = data_str(event, "reason");
            if reason.is_empty() {
                state.to_string()
            } else {
                format!("{state}: {reason}")
            }
        }
        "tuned" => {
            let key = data_str(event, "key");
            let val = event
                .data
                .get("value")
                .map(|v| v.to_string())
                .unwrap_or_default();
            format!("{key}={val}")
        }
        "symptom" => {
            let ind = data_str(event, "indicator");
            let text = data_str(event, "text");
            if !ind.is_empty() && !text.is_empty() {
                format!("{ind}: {text}")
            } else if !text.is_empty() {
                text.to_string()
            } else {
                ind.to_string()
            }
        }
        "relayed" => {
            let parent = event
                .data
                .get("parent")
                .and_then(|p| p.get("card"))
                .and_then(Value::as_u64);
            let sha = data_str(event, "sha");
            let short: String = sha.chars().take(8).collect();
            match parent {
                Some(p) => format!("parent=#{p} {short}"),
                None => short,
            }
        }
        _ => {
            let text = data_str(event, "text");
            if !text.is_empty() {
                text.to_string()
            } else if event.data.is_null() {
                String::new()
            } else {
                event.data.to_string()
            }
        }
    };
    truncate_single_line(&raw)
}

fn card_is_blocked(partition: Partition, card_events: &[&Event]) -> bool {
    if partition == Partition::Settled {
        return false;
    }
    let last_decision = card_events.iter().rev().find(|e| {
        matches!(
            e.kind.as_str(),
            "ack" | "accepted" | "returned" | "voided" | "pushed"
        )
    });
    last_decision.is_some_and(|e| e.kind == "ack" && data_str(e, "result") == "blocked")
}

fn card_is_pushed(card_events: &[&Event]) -> bool {
    let last_return_seq = card_events
        .iter()
        .rev()
        .find(|e| e.kind == "returned")
        .map(|e| e.seq)
        .unwrap_or(0);
    card_events
        .iter()
        .any(|e| e.kind == "pushed" && e.seq > last_return_seq)
}

fn card_parent(card_events: &[&Event]) -> Option<u64> {
    card_events
        .iter()
        .find(|e| e.kind == "dispatched")
        .and_then(|e| e.data.get("parent"))
        .and_then(|p| p.get("card"))
        .and_then(Value::as_u64)
}

/// Build the full panoramic snapshot without writing anything to disk.
pub fn build_snapshot(cfg: &Config) -> Result<Snapshot, String> {
    let events = Log::at(&cfg.log_dir)
        .history_readonly()
        .map_err(|e| format!("读取事件日志失败: {e}"))?;

    let head_seq = events.last().map(|e| e.seq).unwrap_or(0);

    // Group events by card number for timeline & per-card metadata.
    let mut by_card: BTreeMap<u64, Vec<&Event>> = BTreeMap::new();
    for ev in &events {
        if let Some(card_num) = ev.card {
            by_card.entry(card_num).or_default().push(ev);
        }
    }

    // Card state classification via cards::scan + inbox::classify.
    let mut scan = cards::scan(&events);
    let today = Local::now().date_naive();

    // Metrics rows keyed by card number.
    let metric_rows = metrics::rows(&events);
    let metric_by_card: BTreeMap<u64, &Row> = metric_rows.iter().map(|r| (r.number, r)).collect();

    let mut counts = Counts {
        total_cards: 0,
        inbox: 0,
        working: 0,
        snoozed: 0,
        settled: 0,
        blocked: 0,
        units_total: 0,
        units_healthy: 0,
        units_degraded: 0,
        units_stale: 0,
    };

    let mut open_cards: Vec<CardView> = Vec::new();
    let mut settled_cards: Vec<CardView> = Vec::new();
    let mut unit_open_cards: BTreeMap<String, Vec<u64>> = BTreeMap::new();

    for (&number, entry) in &scan.entries {
        let board_events = scan
            .events
            .get(&number)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let state = inbox::classify(number, entry, board_events, today, &mut scan.warnings);
        let card_events = by_card.get(&number).map(Vec::as_slice).unwrap_or_default();

        let claimed = card_events
            .iter()
            .any(|e| e.kind == "progress" && data_str(e, "node") == "claimed");
        let blocked = card_is_blocked(state.partition, card_events);
        let pushed = card_is_pushed(card_events);
        let parent = card_parent(card_events);

        let last = card_events.last();
        let last_seq = last.map(|e| e.seq).unwrap_or(entry.line as u64);
        let last_ts = last.map(|e| e.ts.clone()).unwrap_or_default();
        let last_kind = last.map(|e| e.kind.clone()).unwrap_or_default();

        let row = metric_by_card.get(&number).copied();
        let (returns, review_rounds, card_metrics) = match row {
            Some(r) => (
                r.returns,
                r.review_rounds,
                CardMetrics {
                    to_claim: r.to_claim,
                    to_first_progress: r.to_first_progress,
                    work: r.work,
                    outer_wait: r.outer_wait,
                    total: r.total,
                    usage: r.usage.clone(),
                },
            ),
            None => (
                0,
                0,
                CardMetrics {
                    to_claim: None,
                    to_first_progress: None,
                    work: None,
                    outer_wait: None,
                    total: None,
                    usage: Usage::default(),
                },
            ),
        };

        let timeline: Vec<TimelineEntry> = card_events
            .iter()
            .map(|e| TimelineEntry {
                seq: e.seq,
                ts: e.ts.clone(),
                kind: e.kind.clone(),
                actor: e.actor.clone(),
                summary: event_summary(e),
            })
            .collect();

        counts.total_cards += 1;
        match state.partition {
            Partition::Inbox => counts.inbox += 1,
            Partition::Working => counts.working += 1,
            Partition::Snoozed => counts.snoozed += 1,
            Partition::Settled => counts.settled += 1,
        }
        if blocked {
            counts.blocked += 1;
        }
        if state.partition != Partition::Settled {
            if let Some(u) = entry.unit.as_ref() {
                unit_open_cards.entry(u.clone()).or_default().push(number);
            }
        }

        let view = CardView {
            number,
            title: entry.title.clone(),
            unit: entry.unit.clone(),
            impl_by: entry.implementer.clone(),
            review: entry.review.clone(),
            parent,
            partition: state.partition,
            reason: state.reason,
            claimed,
            blocked,
            returns,
            review_rounds,
            pushed,
            last_seq,
            last_ts,
            last_kind,
            metrics: card_metrics,
            timeline,
        };

        if state.partition == Partition::Settled {
            settled_cards.push(view);
        } else {
            open_cards.push(view);
        }
    }

    // Open cards ascending by number; latest 50 settled cards newest-first by last_seq.
    open_cards.sort_by_key(|c| c.number);
    settled_cards.sort_by(|a, b| b.last_seq.cmp(&a.last_seq).then(b.number.cmp(&a.number)));
    settled_cards.truncate(MAX_SETTLED_CARDS);

    let mut cards_out = Vec::with_capacity(open_cards.len() + settled_cards.len());
    cards_out.extend(open_cards);
    cards_out.extend(settled_cards);

    // Units enriched with open card counts & numbers.
    let units_dir = cfg.units_dir.clone().unwrap_or_else(unit::units_dir);
    let mut units = unit::report_at(&units_dir, cfg.stale_after);
    counts.units_total = units.len();
    for u in &mut units {
        match u.get("state").and_then(Value::as_str) {
            Some("healthy") => counts.units_healthy += 1,
            Some("degraded") => counts.units_degraded += 1,
            Some("stale") => counts.units_stale += 1,
            _ => {}
        }
        let unit_name = u
            .get("unit")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let nums = unit_open_cards.remove(&unit_name).unwrap_or_default();
        if let Some(obj) = u.as_object_mut() {
            obj.insert("open_cards".to_string(), json!(nums.len()));
            obj.insert("open_card_numbers".to_string(), json!(nums));
        }
    }

    // Recent 100 events newest-first.
    let recent_events: Vec<EventEntry> = events
        .iter()
        .rev()
        .take(MAX_RECENT_EVENTS)
        .map(|e| EventEntry {
            seq: e.seq,
            ts: e.ts.clone(),
            kind: e.kind.clone(),
            card: e.card,
            actor: e.actor.clone(),
            unit: e.unit.clone(),
            summary: event_summary(e),
        })
        .collect();

    // Delivery metrics: overall, by_unit, by_cluster.
    let all_refs: Vec<&Row> = metric_rows.iter().collect();
    let summary = metrics::summarize(&all_refs);
    let mut unit_groups: BTreeMap<String, Vec<&Row>> = BTreeMap::new();
    let mut cluster_groups: BTreeMap<String, Vec<&Row>> = BTreeMap::new();
    for row in &all_refs {
        let ukey = row.unit.clone().unwrap_or_else(|| "-".to_string());
        unit_groups.entry(ukey).or_default().push(row);
        if let Some(cluster) = row.cluster.as_ref() {
            cluster_groups.entry(cluster.clone()).or_default().push(row);
        }
    }
    let by_unit: BTreeMap<String, Summary> = unit_groups
        .into_iter()
        .map(|(k, v)| (k, metrics::summarize(&v)))
        .collect();
    let by_cluster: BTreeMap<String, Summary> = cluster_groups
        .into_iter()
        .map(|(k, v)| (k, metrics::summarize(&v)))
        .collect();

    // Optional outer-duty check (strictly read-only) + resolved outer controller.
    let duty = cfg.duty_project.as_deref().map(inspect_duty);
    let outer = resolve_outer_info(duty.as_ref(), cfg.outer_agent.as_deref(), &events);

    Ok(Snapshot {
        generated_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        log_dir: cfg.log_dir.display().to_string(),
        head_seq,
        duty,
        outer,
        counts,
        units,
        cards: cards_out,
        events: recent_events,
        metrics: DashboardMetrics {
            summary,
            by_unit,
            by_cluster,
        },
    })
}

fn non_placeholder(s: &str) -> Option<String> {
    let trimmed = s.trim();
    if trimmed.is_empty() || trimmed == "?" {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Parse holder name and PID from `outer-duty check` stderr diagnostics
/// (supports JSON objects and `key=value` text tokens).
fn parse_duty_diagnostics(stderr: &str) -> (Option<String>, Option<u64>) {
    let mut holder: Option<String> = None;
    let mut pid: Option<u64> = None;

    for line in stderr.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
            if let Some(obj) = val.as_object() {
                if holder.is_none() {
                    for key in ["agent", "holder", "signature", "command"] {
                        if let Some(s) = obj
                            .get(key)
                            .and_then(Value::as_str)
                            .and_then(non_placeholder)
                        {
                            holder = Some(s);
                            break;
                        }
                    }
                }
                if pid.is_none() {
                    for key in ["pid", "child_pid", "wrapper_pid"] {
                        if let Some(n) = obj.get(key).and_then(Value::as_u64).filter(|n| *n > 0) {
                            pid = Some(n);
                            break;
                        }
                    }
                }
            }
            continue;
        }
        for tok in trimmed.split_whitespace() {
            let Some((k, v)) = tok.split_once('=') else {
                continue;
            };
            let v = v.trim_matches(|c| c == '"' || c == '\'' || c == ',' || c == ';');
            match k {
                "agent" | "holder" | "signature" | "command" if holder.is_none() => {
                    holder = non_placeholder(v);
                }
                "pid" | "child_pid" | "wrapper_pid" if pid.is_none() => {
                    pid = v.parse::<u64>().ok().filter(|n| *n > 0);
                }
                _ => {}
            }
        }
    }

    (holder, pid)
}

fn inspect_duty(project: &str) -> DutyInfo {
    let ran = std::env::current_exe().ok().and_then(|exe| {
        let mut cmd = Command::new(exe);
        cmd.args(["outer-duty", "check", "--project", project]);
        proc::run(cmd, None, Duration::from_secs(5)).ok()
    });
    let (state, stderr) = match ran {
        Some(out) => {
            let st = out.stdout_text().trim().to_string();
            let state = if st.is_empty() {
                "ERROR".to_string()
            } else {
                st
            };
            (state, out.stderr_text())
        }
        None => ("ERROR".to_string(), String::new()),
    };

    if state != "HELD" {
        return DutyInfo {
            project: project.to_string(),
            state,
            holder: None,
            pid: None,
        };
    }

    let (mut holder, mut pid) = parse_duty_diagnostics(&stderr);

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if holder.is_none() || pid.is_none() {
        if let Some(meta) = crate::outer_duty::lock_path(Path::new(project))
            .ok()
            .and_then(|p| crate::outer_duty::read_metadata(&p))
        {
            if holder.is_none() {
                holder = meta
                    .get("signature")
                    .and_then(Value::as_str)
                    .and_then(non_placeholder);
            }
            if pid.is_none() {
                pid = meta
                    .get("child_pid")
                    .and_then(Value::as_u64)
                    .or_else(|| meta.get("wrapper_pid").and_then(Value::as_u64))
                    .filter(|n| *n > 0);
            }
        }
    }

    DutyInfo {
        project: project.to_string(),
        state,
        holder,
        pid,
    }
}

/// Extract `X` from `外环(X)` / `外环（X）`, or return trimmed `actor` verbatim.
fn extract_outer_actor(actor: &str) -> Option<String> {
    let trimmed = actor.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(inner) = trimmed
        .strip_prefix("外环(")
        .and_then(|rest| rest.strip_suffix(')'))
        .or_else(|| {
            trimmed
                .strip_prefix("外环（")
                .and_then(|rest| rest.strip_suffix('）'))
        })
    {
        if let Some(name) = non_placeholder(inner) {
            return Some(name);
        }
    }
    non_placeholder(trimmed)
}

fn resolve_outer_info(
    duty: Option<&DutyInfo>,
    configured_agent: Option<&str>,
    events: &[Event],
) -> OuterInfo {
    let held_pid = duty.filter(|d| d.state == "HELD").and_then(|d| d.pid);

    if let Some(holder) = duty
        .filter(|d| d.state == "HELD")
        .and_then(|d| d.holder.as_deref())
        .and_then(non_placeholder)
    {
        return OuterInfo {
            agent: holder,
            source: "duty".to_string(),
            pid: held_pid,
        };
    }

    if let Some(agent) = configured_agent.and_then(non_placeholder) {
        return OuterInfo {
            agent,
            source: "configured".to_string(),
            pid: held_pid,
        };
    }

    let inferred = events
        .iter()
        .rev()
        .filter(|e| {
            matches!(
                e.kind.as_str(),
                "dispatched" | "accepted" | "returned" | "voided" | "snoozed"
            )
        })
        .find_map(|e| extract_outer_actor(&e.actor));
    if let Some(agent) = inferred {
        return OuterInfo {
            agent,
            source: "log".to_string(),
            pid: held_pid,
        };
    }

    OuterInfo {
        agent: "未识别".to_string(),
        source: "unknown".to_string(),
        pid: held_pid,
    }
}

fn build_snapshot_state(cfg: &Config) -> Result<SnapshotState, String> {
    let mut snap = build_snapshot(cfg)?;
    let full_json =
        serde_json::to_string(&snap).map_err(|e| format!("序列化快照 JSON 失败: {e}"))?;
    // Compute fingerprint excluding `generated_at` and `heartbeat_age_seconds`
    // so unchanged state does not emit noisy SSE frames on every poll tick.
    snap.generated_at.clear();
    for u in &mut snap.units {
        if let Some(obj) = u.as_object_mut() {
            obj.remove("heartbeat_age_seconds");
        }
    }
    let stable_json =
        serde_json::to_string(&snap).map_err(|e| format!("序列化指纹 JSON 失败: {e}"))?;
    let digest = Sha256::digest(stable_json.as_bytes());
    let mut fingerprint = [0u8; 32];
    fingerprint.copy_from_slice(&digest);
    Ok(SnapshotState {
        fingerprint,
        json: Arc::new(full_json),
    })
}

// --- Pure Tokio HTTP/1.1 + SSE server -------------------------------------

struct HttpRequest {
    method: String,
    path: String,
    authorization: Option<String>,
}

enum ReadReqError {
    Eof,
    Timeout,
    TooLarge,
    BadRequest,
    Io,
}

async fn read_http_request(stream: &mut TcpStream) -> Result<HttpRequest, ReadReqError> {
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 1024];
    let header_end = tokio::time::timeout(HEADER_READ_TIMEOUT, async {
        loop {
            let n = stream.read(&mut tmp).await.map_err(|_| ReadReqError::Io)?;
            if n == 0 {
                return if buf.is_empty() {
                    Err(ReadReqError::Eof)
                } else {
                    Err(ReadReqError::BadRequest)
                };
            }
            if buf.len() + n > MAX_HEADER_BYTES {
                return Err(ReadReqError::TooLarge);
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = find_header_end(&buf) {
                return Ok(pos);
            }
        }
    })
    .await
    .map_err(|_| ReadReqError::Timeout)??;

    let head = std::str::from_utf8(&buf[..header_end]).map_err(|_| ReadReqError::BadRequest)?;
    let mut lines = head.split("\r\n");
    let request_line = lines.next().ok_or(ReadReqError::BadRequest)?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().ok_or(ReadReqError::BadRequest)?.to_string();
    let target = parts.next().ok_or(ReadReqError::BadRequest)?;
    let version = parts.next().ok_or(ReadReqError::BadRequest)?;
    if parts.next().is_some() || !version.starts_with("HTTP/1.") {
        return Err(ReadReqError::BadRequest);
    }
    let path = target
        .split_once('?')
        .map_or(target, |(p, _)| p)
        .to_string();

    let mut authorization = None;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("authorization") {
                authorization = Some(value.trim().to_string());
            }
        }
    }

    Ok(HttpRequest {
        method,
        path,
        authorization,
    })
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

async fn write_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) -> std::io::Result<()> {
    let mut header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        header.push_str(k);
        header.push_str(": ");
        header.push_str(v);
        header.push_str("\r\n");
    }
    header.push_str("\r\n");
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await
}

async fn handle_sse(
    mut stream: TcpStream,
    mut snap_rx: watch::Receiver<SnapshotState>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let header = "HTTP/1.1 200 OK\r\n\
Content-Type: text/event-stream; charset=utf-8\r\n\
Cache-Control: no-cache\r\n\
Connection: keep-alive\r\n\
X-Content-Type-Options: nosniff\r\n\
X-Accel-Buffering: no\r\n\r\n";
    if stream.write_all(header.as_bytes()).await.is_err() {
        return;
    }
    let initial = snap_rx.borrow_and_update().json.clone();
    if write_sse_snapshot(&mut stream, &initial).await.is_err() {
        return;
    }

    let mut ping = tokio::time::interval(SSE_PING_INTERVAL);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Skip the immediate first tick so we ping after 15s.
    ping.tick().await;

    loop {
        tokio::select! {
            changed = snap_rx.changed() => {
                if changed.is_err() {
                    break;
                }
                let next = snap_rx.borrow_and_update().json.clone();
                if write_sse_snapshot(&mut stream, &next).await.is_err() {
                    break;
                }
            }
            _ = ping.tick() => {
                if stream.write_all(b": ping\n\n").await.is_err() || stream.flush().await.is_err() {
                    break;
                }
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
        }
    }
}

async fn write_sse_snapshot(stream: &mut TcpStream, json: &str) -> std::io::Result<()> {
    stream.write_all(b"event: snapshot\ndata: ").await?;
    stream.write_all(json.as_bytes()).await?;
    stream.write_all(b"\n\n").await?;
    stream.flush().await
}

async fn handle_connection(
    mut stream: TcpStream,
    cfg: Arc<Config>,
    auth: Option<Arc<AuthConfig>>,
    snap_tx: watch::Sender<SnapshotState>,
    snap_rx: watch::Receiver<SnapshotState>,
    shutdown_rx: watch::Receiver<bool>,
) {
    let req = match read_http_request(&mut stream).await {
        Ok(req) => req,
        Err(ReadReqError::Eof | ReadReqError::Io) => return,
        Err(ReadReqError::Timeout) => {
            let _ = write_response(
                &mut stream,
                "408 Request Timeout",
                "text/plain; charset=utf-8",
                &[("Cache-Control", "no-store")],
                b"request timeout\n",
            )
            .await;
            return;
        }
        Err(ReadReqError::TooLarge) => {
            let _ = write_response(
                &mut stream,
                "431 Request Header Fields Too Large",
                "text/plain; charset=utf-8",
                &[("Cache-Control", "no-store")],
                b"headers too large\n",
            )
            .await;
            return;
        }
        Err(ReadReqError::BadRequest) => {
            let _ = write_response(
                &mut stream,
                "400 Bad Request",
                "text/plain; charset=utf-8",
                &[("Cache-Control", "no-store")],
                b"bad request\n",
            )
            .await;
            return;
        }
    };

    if let Some(auth_cfg) = auth.as_ref() {
        let ok = req
            .authorization
            .as_deref()
            .is_some_and(|hdr| auth_cfg.verify_header(hdr));
        if !ok {
            let _ = write_response(
                &mut stream,
                "401 Unauthorized",
                "text/plain; charset=utf-8",
                &[
                    ("WWW-Authenticate", "Basic realm=\"OctoLoop\""),
                    ("Cache-Control", "no-store"),
                ],
                b"unauthorized\n",
            )
            .await;
            return;
        }
    }

    if req.method != "GET" {
        let _ = write_response(
            &mut stream,
            "405 Method Not Allowed",
            "text/plain; charset=utf-8",
            &[("Allow", "GET"), ("Cache-Control", "no-store")],
            b"method not allowed\n",
        )
        .await;
        return;
    }

    match req.path.as_str() {
        "/" => {
            let _ = write_response(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                &[("Cache-Control", "no-store")],
                DASHBOARD_HTML.as_bytes(),
            )
            .await;
        }
        "/api/snapshot" => {
            let cfg_bg = Arc::clone(&cfg);
            let built = tokio::task::spawn_blocking(move || build_snapshot_state(&cfg_bg)).await;
            match built {
                Ok(Ok(fresh)) => {
                    let body = fresh.json.clone();
                    let changed = snap_tx.borrow().fingerprint != fresh.fingerprint;
                    if changed {
                        let _ = snap_tx.send(fresh);
                    }
                    let _ = write_response(
                        &mut stream,
                        "200 OK",
                        "application/json; charset=utf-8",
                        &[("Cache-Control", "no-store")],
                        body.as_bytes(),
                    )
                    .await;
                }
                Ok(Err(why)) => {
                    let body = json!({ "error": why }).to_string();
                    let _ = write_response(
                        &mut stream,
                        "500 Internal Server Error",
                        "application/json; charset=utf-8",
                        &[("Cache-Control", "no-store")],
                        body.as_bytes(),
                    )
                    .await;
                }
                Err(_) => {
                    let _ = write_response(
                        &mut stream,
                        "500 Internal Server Error",
                        "application/json; charset=utf-8",
                        &[("Cache-Control", "no-store")],
                        br#"{"error":"snapshot task cancelled"}"#,
                    )
                    .await;
                }
            }
        }
        "/api/stream" => {
            handle_sse(stream, snap_rx, shutdown_rx).await;
        }
        _ => {
            let _ = write_response(
                &mut stream,
                "404 Not Found",
                "text/plain; charset=utf-8",
                &[("Cache-Control", "no-store")],
                b"not found\n",
            )
            .await;
        }
    }
}

async fn wait_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(s) = sigterm.as_mut() {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn format_url(addr: SocketAddr) -> String {
    match addr {
        SocketAddr::V4(v4) => format!("http://{v4}/"),
        SocketAddr::V6(v6) => format!("http://{v6}/"),
    }
}

async fn serve(cfg: Config) -> Result<(), String> {
    let listener = TcpListener::bind(&cfg.bind)
        .await
        .map_err(|e| format!("无法监听 {}: {e}", cfg.bind))?;
    let local_addr = listener
        .local_addr()
        .map_err(|e| format!("获取监听地址失败: {e}"))?;

    if !local_addr.ip().is_loopback() && cfg.auth.is_none() {
        eprintln!(
            "{PROG}: 警告: 监听非回环地址 {local_addr} 但未配置 --auth / OLP_DASHBOARD_AUTH,建议启用 HTTP Basic Auth"
        );
    }

    let cfg = Arc::new(cfg);
    let auth = cfg
        .auth
        .as_deref()
        .map(|creds| Arc::new(AuthConfig::from_credentials(creds)));

    let cfg_init = Arc::clone(&cfg);
    let initial = tokio::task::spawn_blocking(move || build_snapshot_state(&cfg_init))
        .await
        .map_err(|e| format!("初始化快照任务失败: {e}"))??;

    let (snap_tx, _snap_rx_keep) = watch::channel(initial);
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

    // Announce bound URL on stdout and flush immediately.
    println!("{}", format_url(local_addr));
    let _ = std::io::stdout().flush();

    // Background snapshot refresher.
    let refresher_cfg = Arc::clone(&cfg);
    let refresher_tx = snap_tx.clone();
    let mut refresher_shutdown = shutdown_tx.subscribe();
    let refresh_period = Duration::from_secs(cfg.interval_secs);
    let refresher = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(refresh_period);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        ticker.tick().await; // skip immediate tick (initial snapshot already built)
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    let cfg_tick = Arc::clone(&refresher_cfg);
                    match tokio::task::spawn_blocking(move || build_snapshot_state(&cfg_tick)).await {
                        Ok(Ok(next)) => {
                            let changed = refresher_tx.borrow().fingerprint != next.fingerprint;
                            if changed {
                                let _ = refresher_tx.send(next);
                            }
                        }
                        Ok(Err(why)) => {
                            eprintln!("{PROG}: 刷新快照失败: {why}");
                        }
                        Err(_) => break,
                    }
                }
                _ = refresher_shutdown.changed() => {
                    if *refresher_shutdown.borrow() {
                        break;
                    }
                }
            }
        }
    });

    // Signal watcher triggers graceful shutdown.
    let sig_tx = shutdown_tx.clone();
    tokio::spawn(async move {
        wait_shutdown_signal().await;
        let _ = sig_tx.send(true);
    });

    let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNS));

    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (mut stream, _peer) = match accepted {
                    Ok(pair) => pair,
                    Err(e) => {
                        eprintln!("{PROG}: accept 失败: {e}");
                        continue;
                    }
                };
                let Ok(permit) = Arc::clone(&sem).try_acquire_owned() else {
                    tokio::spawn(async move {
                        let _ = write_response(
                            &mut stream,
                            "503 Service Unavailable",
                            "text/plain; charset=utf-8",
                            &[("Cache-Control", "no-store")],
                            b"too many concurrent connections\n",
                        ).await;
                    });
                    continue;
                };
                let conn_cfg = Arc::clone(&cfg);
                let conn_auth = auth.clone();
                let conn_tx = snap_tx.clone();
                let conn_rx = snap_tx.subscribe();
                let conn_shutdown = shutdown_tx.subscribe();
                tokio::spawn(async move {
                    let _permit = permit;
                    handle_connection(stream, conn_cfg, conn_auth, conn_tx, conn_rx, conn_shutdown).await;
                });
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
        }
    }

    let _ = refresher.await;
    Ok(())
}

/// Entry point for `octoscode olp dashboard`.
pub fn run(argv: &[String]) -> i32 {
    let env_auth = std::env::var("OLP_DASHBOARD_AUTH").ok();
    let env_outer_agent = std::env::var("OLP_OUTER_AGENT").ok();
    let cfg = match parse_args(argv, env_auth, env_outer_agent) {
        Ok(ParseOutcome::Help) => {
            println!("{USAGE}");
            return 0;
        }
        Ok(ParseOutcome::Config(cfg)) => cfg,
        Err(why) => {
            eprintln!("{PROG}: {why}");
            return 2;
        }
    };

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("{PROG}: 无法启动异步运行时: {e}");
            return 1;
        }
    };

    match rt.block_on(serve(cfg)) {
        Ok(()) => 0,
        Err(why) => {
            eprintln!("{PROG}: {why}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::olp::log::Draft;

    #[test]
    fn base64_roundtrip_and_strict_rejection() {
        for raw in [
            b"".as_slice(),
            b"f",
            b"fo",
            b"foo",
            b"foob",
            b"fooba",
            b"foobar",
            b"admin:s3cr3t:with:colons",
            b"\x00\xff\x80\x7f\x01\xfe",
        ] {
            let encoded = base64_encode(raw);
            let decoded = base64_decode(&encoded).expect("valid base64");
            assert_eq!(decoded, raw);
        }
        assert_eq!(
            base64_encode(b"Aladdin:open sesame"),
            "QWxhZGRpbjpvcGVuIHNlc2FtZQ=="
        );
        assert_eq!(
            base64_decode("QWxhZGRpbjpvcGVuIHNlc2FtZQ==").as_deref(),
            Some(b"Aladdin:open sesame".as_slice())
        );

        // Malformed inputs must be rejected.
        for bad in ["abc", "ab=c", "a===", "!!!!", "QQ=A", "AB==", "ABC="] {
            assert_eq!(base64_decode(bad), None, "should reject {bad:?}");
        }
    }

    #[test]
    fn ct_eq_checks_exact_bytes() {
        assert!(ct_eq(b"hello", b"hello"));
        assert!(ct_eq(b"", b""));
        assert!(!ct_eq(b"hello", b"hellp"));
        assert!(!ct_eq(b"hello", b"hell"));
        assert!(!ct_eq(b"a", b"ab"));
    }

    #[test]
    fn basic_auth_verification_handles_case_and_rejects_bad_creds() {
        let auth = AuthConfig::from_credentials("ops:p@ss:123");
        let good = format!("Basic {}", base64_encode(b"ops:p@ss:123"));
        assert!(auth.verify_header(&good));
        assert!(auth.verify_header(&format!("basic {}", base64_encode(b"ops:p@ss:123"))));
        assert!(auth.verify_header(&format!("  BASIC   {}  ", base64_encode(b"ops:p@ss:123"))));

        assert!(!auth.verify_header(&format!("Basic {}", base64_encode(b"ops:wrong"))));
        assert!(!auth.verify_header(&format!("Bearer {}", base64_encode(b"ops:p@ss:123"))));
        assert!(!auth.verify_header("Basic not-valid-b64!!!"));
        assert!(!auth.verify_header(""));
    }

    #[test]
    fn parse_args_validates_flags_and_auth() {
        let dir = tempfile::tempdir().unwrap();
        let log_arg = dir.path().to_string_lossy().to_string();

        // Missing --log -> error
        assert!(parse_args(&[], None, None).is_err());

        // Help -> Ok(Help)
        assert!(matches!(
            parse_args(&["--help".into()], None, None).unwrap(),
            ParseOutcome::Help
        ));

        // Valid defaults + :0 normalization + env auth & outer-agent fallback
        let cfg = match parse_args(
            &[
                "--log".into(),
                log_arg.clone(),
                "--bind".into(),
                ":0".into(),
                "--interval=5".into(),
            ],
            Some("u:p".into()),
            Some("claude-opus".into()),
        )
        .unwrap()
        {
            ParseOutcome::Config(c) => c,
            ParseOutcome::Help => panic!("expected config"),
        };
        assert_eq!(cfg.bind, "127.0.0.1:0");
        assert_eq!(cfg.interval_secs, 5);
        assert_eq!(cfg.auth.as_deref(), Some("u:p"));
        assert_eq!(cfg.outer_agent.as_deref(), Some("claude-opus"));

        // Explicit --outer-agent overrides env fallback; empty --outer-agent rejected
        let cfg2 = match parse_args(
            &[
                "--log".into(),
                log_arg.clone(),
                "--outer-agent".into(),
                "gemini-outer".into(),
            ],
            None,
            Some("claude-opus".into()),
        )
        .unwrap()
        {
            ParseOutcome::Config(c) => c,
            ParseOutcome::Help => panic!("expected config"),
        };
        assert_eq!(cfg2.outer_agent.as_deref(), Some("gemini-outer"));
        assert!(
            parse_args(
                &[
                    "--log".into(),
                    log_arg.clone(),
                    "--outer-agent".into(),
                    "   ".into(),
                ],
                None,
                None
            )
            .is_err()
        );

        // Invalid --auth formats rejected
        for bad in ["nocolon", ":pass", "user:", "u:p\n"] {
            assert!(
                parse_args(
                    &["--log".into(), log_arg.clone(), "--auth".into(), bad.into()],
                    None,
                    None
                )
                .is_err(),
                "expected {bad:?} to fail"
            );
        }

        // Invalid --interval out of range
        for bad in ["0", "61", "abc"] {
            assert!(
                parse_args(
                    &[
                        "--log".into(),
                        log_arg.clone(),
                        "--interval".into(),
                        bad.into()
                    ],
                    None,
                    None
                )
                .is_err()
            );
        }
    }

    #[test]
    fn parse_duty_diagnostics_and_outer_resolution_priority() {
        assert_eq!(
            parse_duty_diagnostics(r#"{"holder":"claude-opus","duties":"outer","child_pid":4321}"#),
            (Some("claude-opus".into()), Some(4321))
        );
        assert_eq!(
            parse_duty_diagnostics("agent=codex-outer pid=9876"),
            (Some("codex-outer".into()), Some(9876))
        );
        assert_eq!(parse_duty_diagnostics(r#"{"holder":"?"}"#), (None, None));

        let ev = |seq: u64, kind: &str, actor: &str| Event {
            seq,
            ts: "2026-12-07T00:00:00Z".into(),
            kind: kind.into(),
            card: Some(1),
            actor: actor.into(),
            unit: None,
            key: None,
            data: Value::Null,
            who: None,
        };
        let events = vec![
            ev(1, "dispatched", "外环(claude-code)"),
            ev(2, "ack", "单元(m01)"),
        ];

        // 1. HELD duty holder takes top priority
        let held = DutyInfo {
            project: "/p".into(),
            state: "HELD".into(),
            holder: Some("claude-4.6".into()),
            pid: Some(5555),
        };
        assert_eq!(
            resolve_outer_info(Some(&held), Some("configured-agent"), &events),
            OuterInfo {
                agent: "claude-4.6".into(),
                source: "duty".into(),
                pid: Some(5555),
            }
        );

        // 2. Configured agent beats log inference (and VACANT duty holder is ignored)
        let vacant = DutyInfo {
            project: "/p".into(),
            state: "VACANT".into(),
            holder: Some("stale".into()),
            pid: Some(111),
        };
        assert_eq!(
            resolve_outer_info(Some(&vacant), Some("configured-agent"), &events),
            OuterInfo {
                agent: "configured-agent".into(),
                source: "configured".into(),
                pid: None,
            }
        );

        // 3. Log inference extracts X from 外环(X)
        assert_eq!(
            resolve_outer_info(None, None, &events),
            OuterInfo {
                agent: "claude-code".into(),
                source: "log".into(),
                pid: None,
            }
        );

        // 4. Unknown fallback when no outer events exist
        assert_eq!(
            resolve_outer_info(None, None, &[ev(1, "progress", "单元(m01)")]),
            OuterInfo {
                agent: "未识别".into(),
                source: "unknown".into(),
                pid: None,
            }
        );
    }

    #[test]
    fn build_snapshot_produces_expected_contract_and_is_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let log_dir = dir.path().join("log");
        let units_dir = dir.path().join("units");
        std::fs::create_dir_all(&log_dir).unwrap();
        std::fs::create_dir_all(&units_dir).unwrap();

        let log = Log::at(&log_dir);
        log.append(Draft {
            kind: "dispatched".into(),
            card: Some(1),
            actor: "外环(hub)".into(),
            unit: Some("m01".into()),
            data: json!({
                "title": "Build dashboard",
                "impl": "codex",
                "review": ["claude"],
                "parent": { "card": 99 },
                "pane": "p1"
            }),
            ..Default::default()
        })
        .unwrap();
        log.append(Draft {
            kind: "progress".into(),
            card: Some(1),
            actor: "单元(m01)".into(),
            unit: Some("m01".into()),
            data: json!({ "node": "claimed" }),
            ..Default::default()
        })
        .unwrap();
        log.append(Draft {
            kind: "ack".into(),
            card: Some(1),
            actor: "单元(m01)".into(),
            unit: Some("m01".into()),
            data: json!({ "result": "blocked", "text": "waiting on fixture" }),
            ..Default::default()
        })
        .unwrap();

        // Remove lock file created by test setup so we can assert build_snapshot never recreates it.
        let lock_file = log_dir.join("events.lock");
        let _ = std::fs::remove_file(&lock_file);
        assert!(!lock_file.exists());

        let cfg = Config {
            log_dir: log_dir.clone(),
            units_dir: Some(units_dir.clone()),
            bind: "127.0.0.1:0".into(),
            interval_secs: 2,
            stale_after: unit::DEFAULT_STALE,
            duty_project: None,
            outer_agent: None,
            auth: None,
        };
        let snap = build_snapshot(&cfg).expect("snapshot");
        assert!(
            !lock_file.exists(),
            "build_snapshot must never create events.lock"
        );
        assert_eq!(snap.head_seq, 3);
        assert_eq!(snap.outer.agent, "hub");
        assert_eq!(snap.outer.source, "log");
        assert_eq!(snap.outer.pid, None);
        assert_eq!(snap.counts.total_cards, 1);
        assert_eq!(snap.counts.inbox, 1);
        assert_eq!(snap.counts.blocked, 1);
        assert_eq!(snap.cards.len(), 1);
        let c = &snap.cards[0];
        assert_eq!(c.number, 1);
        assert_eq!(c.impl_by.as_deref(), Some("codex"));
        assert_eq!(c.parent, Some(99));
        assert!(c.claimed);
        assert!(c.blocked);
        assert_eq!(c.timeline.len(), 3);
        assert_eq!(snap.events.len(), 3);
        assert_eq!(snap.events[0].seq, 3, "events must be newest-first");
    }
}

//! `octoscode olp unit …` — which machines are units, and whether each can
//! take a card now.
//!
//! On the hub: `register`, `set-state`, `receive`, `status`, `check`,
//! `where`. On a unit: `heartbeat`, which inspects the machine and prints
//! one JSON line for the caller to send (`… heartbeat | ssh hub … receive`),
//! and `panes`, a strictly read-only hygiene listing of local herdr panes.
//!
//! Files (hub), under `${OLP_UNITS_DIR:-~/.octos/outer/units}`:
//! `registry.tsv` (unit, hostname, mac, hostkey, serial, enabled, note) and
//! `heartbeat/<unit>.json` (the last heartbeat plus the hub's `received_at`).
//! Both formats are the ones `scripts/olp-unit.py` wrote, so a hub can
//! switch binaries without re-registering.
//!
//! Exit codes: 0 done; 1 `check` did not pass or `panes` could not query
//! herdr; 2 usage or input; 3 the heartbeat was refused (unit not registered,
//! or not the unit this connection is allowed to speak for).

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

const FIELDS: [&str; 7] = [
    "unit", "hostname", "mac", "hostkey", "serial", "enabled", "note",
];
const UNIQUE: [&str; 3] = ["hostname", "mac", "hostkey"];
pub const DEFAULT_STALE: u64 = 180;
const MAX_SENT_SKEW: f64 = 120.0;
const MAX_HEARTBEAT_BYTES: usize = 256 * 1024;
const USAGE_CODE: i32 = 2;
const REJECTED: i32 = 3;
const PERMISSIONS: [&str; 5] = ["full", "sandboxed", "mixed", "none", "unknown"];

const USAGE: &str = "用法: octoscode olp unit <动作>
  hub 上:
    register <单元号> --hostname H --mac M [--hostkey FP] [--serial S] [--note T]
    set-state <单元号> online|offline
    receive [--unit <单元号>] [--expect-nonce N]   从 stdin 读一条心跳并落盘
    status [--json] [--stale-after 秒]             汇总每个单元的状态
    check <单元号> [--stale-after 秒] [--expect-nonce N]  派卡前的检查:只有“正常”退出 0
    where <单元号>                                 输出 local 或 remote
  单元上:
    heartbeat --unit <单元号> [--require agent,disk,full] [--disk-min-free 百分比]
              [--nonce N] [--strict-codex] [--cluster <本集群的日志目录> [--duty-project <项目目录>]]
        --strict-codex:Codex 按生产严格启动文法判定完全访问(也可用 OLP_STRICT_CODEX=1)。
        --cluster:这台单元是一整个下级集群的 hub(docs/OLP_FEDERATION.md)。心跳另报本集群有几台单元、
        几台可派、在手几张上级卡和本地卡;给了 --duty-project 时再报主审权锁有没有人持有(主持在不在)。
        上级据此派卡:没有可派的本地单元、或主持不在时不派。
    host --pane <窗格> | --label <标签> … -- <主持的启动命令>   主持的保活,另见它的 --help
    panes [--json] [--strict-codex]       只读列出本机 herdr 内环窗格(状态、权限、是否需关注;不杀不改任何窗格)
退出码:0 成功;1 check 未通过或 panes 读不到 herdr;2 用法或输入错误;3 心跳被拒绝";

struct Fail(i32, String);

type Row = BTreeMap<&'static str, String>;

fn usage_err<T>(why: impl Into<String>) -> Result<T, Fail> {
    Err(Fail(USAGE_CODE, why.into()))
}

fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

pub fn units_dir() -> PathBuf {
    env("OLP_UNITS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".octos/outer/units"))
}

fn registry_path() -> PathBuf {
    units_dir().join("registry.tsv")
}

fn heartbeat_path(unit: &str) -> PathBuf {
    units_dir().join("heartbeat").join(format!("{unit}.json"))
}

/// Reason message used across layers when `agy` (Antigravity) is rejected as an
/// OctoLoop inner loop (Google Antigravity consumer ToS Section 6).
pub const DISALLOWED_AGY_MSG: &str =
    "禁止将 agy 作为内环使用(违反 Antigravity 消费级服务条款);请改用其他内环或 API Key";

/// True when `kind` refers to Antigravity (`agy` / `antigravity` / `antigravity-cli`),
/// which is prohibited from being orchestrated as an OctoLoop inner-loop agent.
pub fn is_disallowed_inner_agent(kind: &str) -> bool {
    matches!(
        kind.trim().to_ascii_lowercase().as_str(),
        "agy" | "antigravity" | "antigravity-cli"
    )
}

/// Lowercase letter first, then lowercase letters, digits, hyphens; 32 at most.
pub fn is_unit(s: &str) -> bool {
    let mut chars = s.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && s.len() <= 32
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// An ssh target as the tools accept one: `host`, `user@host`, an alias.
pub fn is_target(s: &str) -> bool {
    let mut chars = s.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && s.len() <= 128
        && chars.all(|c| c.is_ascii_alphanumeric() || "._@-".contains(c))
}

fn is_mac(s: &str) -> bool {
    let parts: Vec<&str> = s.split(':').collect();
    parts.len() == 6
        && parts.iter().all(|p| {
            p.len() == 2
                && p.chars()
                    .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
        })
}

fn norm_host(name: &str) -> String {
    name.trim()
        .split('.')
        .next()
        .unwrap_or_default()
        .to_lowercase()
}

/// This machine's name as `hostname` prints it, first label, lowercase.
fn this_host() -> String {
    let named = run_for(Command::new("hostname"), Duration::from_secs(5))
        .ok()
        .map(|ran| ran.stdout)
        .filter(|name| !name.trim().is_empty());
    norm_host(
        &named
            .or_else(|| env("HOSTNAME"))
            .or_else(|| env("COMPUTERNAME"))
            .unwrap_or_default(),
    )
}

fn check_unit_name(unit: &str) -> Result<&str, Fail> {
    if is_unit(unit) {
        Ok(unit)
    } else {
        usage_err(format!(
            "单元号不合法: {unit}(小写字母开头,只含 [a-z0-9-],例如 m07)"
        ))
    }
}

fn load_registry_at(dir: &Path) -> BTreeMap<String, Row> {
    let mut rows = BTreeMap::new();
    let Ok(text) = std::fs::read_to_string(dir.join("registry.tsv")) else {
        return rows;
    };
    for line in text.lines() {
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split('\t');
        let row: Row = FIELDS
            .iter()
            .map(|k| (*k, parts.next().unwrap_or_default().to_string()))
            .collect();
        if is_unit(&row["unit"]) {
            rows.insert(row["unit"].clone(), row);
        }
    }
    rows
}

fn load_registry() -> BTreeMap<String, Row> {
    load_registry_at(&units_dir())
}

fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let mut tmp = tempfile::Builder::new()
        .prefix(".olp-unit-")
        .tempfile_in(dir)?;
    tmp.write_all(text.as_bytes())?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

fn io_fail(what: &str, e: std::io::Error) -> Fail {
    Fail(USAGE_CODE, format!("{what}: {e}"))
}

fn save_registry(rows: &BTreeMap<String, Row>) -> Result<(), Fail> {
    let mut text = String::from("# unit\thostname\tmac\thostkey\tserial\tenabled\tnote\n");
    for row in rows.values() {
        let line: Vec<&str> = FIELDS.iter().map(|k| row[k].as_str()).collect();
        text.push_str(&line.join("\t"));
        text.push('\n');
    }
    write_atomic(&registry_path(), &text).map_err(|e| io_fail("写登记文件失败", e))
}

/// Held while the registry is read, changed and written back.
fn registry_lock() -> Result<std::fs::File, Fail> {
    let dir = units_dir();
    std::fs::create_dir_all(&dir).map_err(|e| io_fail("建不了登记目录", e))?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("registry.tsv.lock"))
        .map_err(|e| io_fail("打不开登记锁", e))?;
    fs2::FileExt::lock_exclusive(&file).map_err(|e| io_fail("拿不到登记锁", e))?;
    Ok(file)
}

// --- arguments -----------------------------------------------------------

/// `--name value`, `--name=value`, bare flags and positionals, in any order.
struct Parsed {
    values: BTreeMap<String, String>,
    flags: Vec<String>,
    rest: Vec<String>,
}

fn parse(argv: &[String], valued: &[&str], flags: &[&str]) -> Result<Parsed, Fail> {
    let mut out = Parsed {
        values: BTreeMap::new(),
        flags: Vec::new(),
        rest: Vec::new(),
    };
    let mut words = argv.iter();
    while let Some(word) = words.next() {
        let (name, inline) = match word.split_once('=') {
            Some((n, v)) if n.starts_with("--") => (n, Some(v.to_string())),
            _ => (word.as_str(), None),
        };
        if valued.contains(&name) {
            let value = match inline {
                Some(v) => v,
                None => words
                    .next()
                    .cloned()
                    .ok_or_else(|| Fail(USAGE_CODE, format!("{name} 需要一个值")))?,
            };
            out.values.insert(name.to_string(), value);
        } else if flags.contains(&word.as_str()) {
            out.flags.push(word.clone());
        } else if word.starts_with("--") {
            return usage_err(format!("不认识的参数: {word}"));
        } else {
            out.rest.push(word.clone());
        }
    }
    Ok(out)
}

impl Parsed {
    fn get(&self, name: &str) -> Option<&str> {
        self.values.get(name).map(String::as_str)
    }

    fn positionals<const N: usize>(&self, names: [&str; N]) -> Result<[&str; N], Fail> {
        if self.rest.len() != N {
            return usage_err(format!("需要 {} 个位置参数:{}", N, names.join(" ")));
        }
        Ok(std::array::from_fn(|i| self.rest[i].as_str()))
    }

    fn stale_after(&self) -> Result<u64, Fail> {
        match self.get("--stale-after") {
            None => Ok(DEFAULT_STALE),
            Some(text) => text
                .parse::<u64>()
                .ok()
                .filter(|n| *n > 0)
                .ok_or_else(|| Fail(USAGE_CODE, "--stale-after 必须是正整数".to_string())),
        }
    }
}

// --- hub: register / set-state -------------------------------------------

fn clean_field(name: &str, value: &str) -> Result<String, Fail> {
    if value.contains(['\t', '\r', '\n']) {
        return usage_err(format!("{name} 不能含制表符或换行"));
    }
    Ok(value.trim().to_string())
}

fn register(argv: &[String]) -> Result<i32, Fail> {
    let args = parse(
        argv,
        &["--hostname", "--mac", "--hostkey", "--serial", "--note"],
        &[],
    )?;
    let [unit] = args.positionals(["<单元号>"])?;
    let unit = check_unit_name(unit)?.to_string();
    let (Some(hostname), Some(mac)) = (args.get("--hostname"), args.get("--mac")) else {
        return usage_err("register 需要 --hostname 与 --mac");
    };
    let mac_norm = mac.trim().to_lowercase().replace('-', ":");
    if !is_mac(&mac_norm) {
        return usage_err(format!("网卡地址格式不对: {mac}(应为 aa:bb:cc:dd:ee:ff)"));
    }
    let mut row: Row = BTreeMap::new();
    row.insert("unit", unit.clone());
    row.insert("hostname", norm_host(&clean_field("--hostname", hostname)?));
    row.insert("mac", mac_norm);
    for (key, flag) in [
        ("hostkey", "--hostkey"),
        ("serial", "--serial"),
        ("note", "--note"),
    ] {
        row.insert(key, clean_field(flag, args.get(flag).unwrap_or_default())?);
    }
    row.insert("enabled", "yes".to_string());
    if row["hostname"].is_empty() {
        return usage_err("--hostname 不能为空");
    }
    let _lock = registry_lock()?;
    let mut rows = load_registry();
    for (other, existing) in &rows {
        if *other == unit {
            continue;
        }
        for key in UNIQUE {
            if !row[key].is_empty() && row[key] == existing[key] {
                return usage_err(format!(
                    "{key} {} 已登记给单元 {other},一个值只能属于一个单元",
                    row[key]
                ));
            }
        }
    }
    if let Some(existing) = rows.get(&unit) {
        // Registering again keeps an operator's offline mark.
        if !existing["enabled"].is_empty() {
            row.insert("enabled", existing["enabled"].clone());
        }
    }
    println!(
        "registered {unit} hostname={} mac={}",
        row["hostname"], row["mac"]
    );
    rows.insert(unit, row);
    save_registry(&rows)?;
    Ok(0)
}

fn set_state(argv: &[String]) -> Result<i32, Fail> {
    let args = parse(argv, &[], &[])?;
    let [unit, state] = args.positionals(["<单元号>", "online|offline"])?;
    let unit = check_unit_name(unit)?;
    if !matches!(state, "online" | "offline") {
        return usage_err("状态只能是 online 或 offline");
    }
    let _lock = registry_lock()?;
    let mut rows = load_registry();
    let Some(row) = rows.get_mut(unit) else {
        return usage_err(format!("单元未登记: {unit}"));
    };
    row.insert(
        "enabled",
        if state == "online" { "yes" } else { "no" }.to_string(),
    );
    save_registry(&rows)?;
    println!("{unit} {state}");
    Ok(0)
}

// --- unit: heartbeat -----------------------------------------------------

struct Ran {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

enum RunError {
    Spawn(std::io::Error),
    Timeout,
}

/// Run a command to its end, or kill it at the deadline.
fn run_for(cmd: Command, limit: Duration) -> Result<Ran, RunError> {
    match super::proc::run(cmd, None, limit) {
        Ok(ran) => Ok(Ran {
            code: ran.code,
            stdout: ran.stdout_text(),
            stderr: ran.stderr_text(),
        }),
        Err(super::proc::RunError::Spawn(e)) => Err(RunError::Spawn(e)),
        Err(super::proc::RunError::Timeout) => Err(RunError::Timeout),
    }
}

fn cut(text: &str, chars: usize) -> String {
    text.chars().take(chars).collect()
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

fn which(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(name))
        .find(|p| is_executable(p))
}

fn local_macs() -> Vec<String> {
    let mut macs = std::collections::BTreeSet::new();
    if let Ok(entries) = std::fs::read_dir("/sys/class/net") {
        for entry in entries.flatten() {
            if entry.file_name() == "lo" {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(entry.path().join("address")) else {
                continue;
            };
            let mac = text.trim().to_lowercase();
            if is_mac(&mac) && mac != "00:00:00:00:00:00" {
                macs.insert(mac);
            }
        }
    }
    if macs.is_empty() {
        let ifconfig = which("ifconfig").unwrap_or_else(|| PathBuf::from("/sbin/ifconfig"));
        if ifconfig.exists() {
            let mut cmd = Command::new(ifconfig);
            cmd.arg("-a");
            let out = run_for(cmd, Duration::from_secs(10))
                .map(|r| r.stdout)
                .unwrap_or_default();
            let mut words = out.split_whitespace();
            while let Some(word) = words.next() {
                if word == "ether" {
                    if let Some(mac) = words.next().map(str::to_lowercase) {
                        if is_mac(&mac) {
                            macs.insert(mac);
                        }
                    }
                }
            }
        }
    }
    macs.into_iter().collect()
}

type Check = (bool, String);

fn check_serve() -> Check {
    let mut cmd = Command::new("pgrep");
    cmd.args(["-f", "octos serve"]);
    match run_for(cmd, Duration::from_secs(10)) {
        Err(RunError::Spawn(e)) => (false, format!("pgrep 不可用: {e}")),
        Err(RunError::Timeout) => (false, "pgrep 不可用: 超时".to_string()),
        Ok(ran) => {
            let me = std::process::id().to_string();
            let pids = ran
                .stdout
                .split_whitespace()
                .filter(|p| p.chars().all(|c| c.is_ascii_digit()) && *p != me)
                .count();
            if pids > 0 {
                (true, format!("{pids} 个 octos serve 进程"))
            } else {
                (false, "没有 octos serve 进程".to_string())
            }
        }
    }
}

fn herdr_bin() -> String {
    env("OLP_HERDR").unwrap_or_else(|| "herdr".to_string())
}

/// Where reviewer CLIs are usually installed: a keepalive job's PATH is short.
const TOOL_DIRS: [&str; 5] = [
    ".local/bin",
    "/opt/homebrew/bin",
    "/usr/local/bin",
    ".npm-global/bin",
    ".claude/local",
];
/// kind, env override, status command. Only the yes/no answer is kept:
/// `claude auth status` also prints the account, which never leaves the unit.
const REVIEWERS: [(&str, &str, [&str; 2]); 2] = [
    ("claude", "OLP_CLAUDE", ["auth", "status"]),
    ("codex", "OLP_CODEX", ["login", "status"]),
];

fn find_tool(kind: &str, override_env: &str) -> Option<PathBuf> {
    if let Some(path) = env(override_env) {
        let path = PathBuf::from(path);
        return is_executable(&path).then_some(path);
    }
    which(kind).or_else(|| {
        TOOL_DIRS
            .iter()
            .map(|d| {
                if d.starts_with('/') {
                    PathBuf::from(d).join(kind)
                } else {
                    home().join(d).join(kind)
                }
            })
            .find(|p| is_executable(p))
    })
}

/// Whether each reviewer CLI is installed and logged in. Reported, never a
/// health check: the outer loop reads it when it picks a card's reviewers.
fn reviewer_status() -> Vec<Value> {
    REVIEWERS
        .iter()
        .map(|(kind, override_env, args)| {
            let Some(exe) = find_tool(kind, override_env) else {
                return json!({"kind": kind, "installed": false, "logged_in": null});
            };
            let mut cmd = Command::new(exe);
            cmd.args(args);
            let Ok(ran) = run_for(cmd, Duration::from_secs(20)) else {
                return json!({"kind": kind, "installed": true, "logged_in": null});
            };
            let mut logged_in = ran.code == Some(0);
            if *kind == "claude" {
                if let Ok(Value::Object(doc)) = serde_json::from_str::<Value>(&ran.stdout) {
                    logged_in = doc.get("loggedIn") == Some(&Value::Bool(true));
                }
            }
            json!({"kind": kind, "installed": true, "logged_in": logged_in})
        })
        .collect()
}

/// Run a herdr command that prints JSON: its `result`, or why not.
fn herdr_json(args: &[&str]) -> Result<Value, String> {
    let mut cmd = Command::new(herdr_bin());
    cmd.args(args);
    let ran = match run_for(cmd, super::proc::cmd_limit(Duration::from_secs(10))) {
        Ok(ran) => ran,
        Err(RunError::Spawn(e)) => return Err(format!("无法运行 herdr: {e}")),
        Err(RunError::Timeout) => return Err("无法运行 herdr: 超时".to_string()),
    };
    let text = if ran.stdout.trim().is_empty() {
        "{}"
    } else {
        &ran.stdout
    };
    let or = |fallback: String| {
        let said = ran.stderr.trim();
        cut(if said.is_empty() { &fallback } else { said }, 200)
    };
    let Ok(doc) = serde_json::from_str::<Value>(text) else {
        return Err(or("herdr 的输出不是 JSON".to_string()));
    };
    let Value::Object(map) = &doc else {
        return Err(or(format!("herdr 退出码 {}", ran.code.unwrap_or(-1))));
    };
    if let Some(err) = map.get("error").filter(|e| !e.is_null()) {
        let said = ["message", "code"]
            .iter()
            .find_map(|k| err.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()))
            .map(str::to_string)
            .unwrap_or_else(|| err.to_string());
        return Err(cut(&said, 200));
    }
    if ran.code != Some(0) {
        return Err(or(format!("herdr 退出码 {}", ran.code.unwrap_or(-1))));
    }
    Ok(map.get("result").cloned().unwrap_or_else(|| json!({})))
}

struct Agent {
    kind: String,
    status: String,
    pane: String,
}

/// The inner loops herdr knows on this machine, or why it could not say.
fn inner_agents() -> Result<Vec<Agent>, String> {
    let result = herdr_json(&["agent", "list"])?;
    let word = |a: &Value, key: &str, default: &str| {
        a.get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(default)
            .to_string()
    };
    Ok(result
        .get("agents")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter(|a| a.is_object())
                .map(|a| Agent {
                    kind: word(a, "agent", "unknown"),
                    status: word(a, "agent_status", "unknown"),
                    pane: word(a, "pane_id", ""),
                })
                .collect()
        })
        .unwrap_or_default())
}

/// Look up the agent kind running in `pane` via `herdr agent list`, if known.
pub(super) fn pane_agent_kind(pane: &str) -> Option<String> {
    inner_agents()
        .ok()?
        .into_iter()
        .find(|a| a.pane == pane)
        .map(|a| a.kind)
}

fn check_agent(agents: &Result<Vec<Agent>, String>) -> Check {
    match agents {
        Err(why) => (false, format!("读不到 herdr 里的内环:{why}")),
        Ok(list) => {
            let mut usable = Vec::new();
            let mut saw_disallowed = false;
            for a in list {
                if is_disallowed_inner_agent(&a.kind) {
                    saw_disallowed = true;
                } else {
                    usable.push(a);
                }
            }
            if usable.is_empty() {
                if saw_disallowed {
                    (false, DISALLOWED_AGY_MSG.to_string())
                } else {
                    (false, "herdr 里没有内环".to_string())
                }
            } else {
                let shown: Vec<String> = usable
                    .iter()
                    .map(|a| format!("{}({})", a.kind, a.status))
                    .collect();
                (
                    true,
                    format!("{} 个内环:{}", usable.len(), shown.join("、")),
                )
            }
        }
    }
}

/// True if Codex argv carries any sandbox, approval, profile, or auto flag
/// that conflicts with `--dangerously-bypass-approvals-and-sandbox` (used in
/// default non-strict mode).
fn has_codex_conflict(argv: &[String]) -> bool {
    argv.iter().any(|a| {
        matches!(
            a.as_str(),
            "-s" | "--sandbox" | "-a" | "--ask-for-approval" | "-p" | "--profile" | "--full-auto"
        ) || a.starts_with("--sandbox=")
            || a.starts_with("--ask-for-approval=")
            || a.starts_with("--profile=")
            || (a.starts_with("-s") && !a.starts_with("--"))
            || (a.starts_with("-a") && !a.starts_with("--"))
            || (a.starts_with("-p") && !a.starts_with("--"))
    })
}

fn is_codex_cfg_key(key: &str) -> bool {
    if matches!(
        key,
        "model_reasoning_effort" | "check_for_update_on_startup"
    ) {
        return true;
    }
    if let Some(rest) = key.strip_prefix("mcp_servers.olp.") {
        return !rest.is_empty()
            && rest
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.');
    }
    if let Some(inner) = key
        .strip_prefix("projects.\"")
        .and_then(|s| s.strip_suffix("\".trust_level"))
    {
        return !inner.is_empty() && !inner.contains('"');
    }
    false
}

fn is_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    b.iter().enumerate().all(|(i, c)| match i {
        8 | 13 | 18 | 23 => *c == b'-',
        _ => matches!(c, b'0'..=b'9' | b'a'..=b'f'),
    })
}

/// Inspect Codex launch tokens for explicit sandbox or approval restrictions
/// (last setting wins, matching production `codex_flags`).
fn codex_explicit_restrictions(argv: &[String]) -> (Option<String>, Option<String>) {
    let clean = |x: &str| x.trim_matches(['"', '\'', ' ']).to_string();
    let mut sandbox: Option<String> = None;
    let mut approval: Option<String> = None;
    let mut i = 0;
    while i < argv.len() {
        let a = argv[i].as_str();
        let nxt = argv.get(i + 1).map(String::as_str);
        if matches!(a, "--full-auto" | "--approve-for-me") {
            sandbox = Some("workspace-write".to_string());
            approval = Some("on-request".to_string());
        } else if matches!(a, "-s" | "--sandbox") {
            if let Some(v) = nxt {
                sandbox = Some(clean(v));
                i += 1;
            }
        } else if let Some(v) = a.strip_prefix("--sandbox=") {
            sandbox = Some(clean(v));
        } else if a.starts_with("-s") && !a.starts_with("--") && a.len() > 2 {
            sandbox = Some(clean(a[2..].trim_start_matches('=')));
        } else if matches!(a, "-a" | "--ask-for-approval") {
            if let Some(v) = nxt {
                approval = Some(clean(v));
                i += 1;
            }
        } else if let Some(v) = a.strip_prefix("--ask-for-approval=") {
            approval = Some(clean(v));
        } else if a.starts_with("-a") && !a.starts_with("--") && a.len() > 2 {
            approval = Some(clean(a[2..].trim_start_matches('=')));
        } else if matches!(a, "-c" | "--config")
            || a.starts_with("--config=")
            || (a.starts_with("-c") && !a.starts_with("--") && a.len() > 2)
        {
            let kv = if matches!(a, "-c" | "--config") {
                if let Some(v) = nxt {
                    i += 1;
                    Some(v)
                } else {
                    None
                }
            } else if let Some(v) = a.strip_prefix("--config=") {
                Some(v)
            } else {
                Some(&a[2..])
            };
            if let Some(kv) = kv {
                if let Some((k, v)) = kv.split_once('=') {
                    match k.trim() {
                        "sandbox_mode" => sandbox = Some(clean(v)),
                        "approval_policy" => approval = Some(clean(v)),
                        _ => {}
                    }
                }
            }
        }
        i += 1;
    }
    (sandbox, approval)
}

/// Production strict Codex grammar: `argv[0]` basename is `codex`, every token
/// belongs to the allowed standard grammar (including `resume <uuid>` anywhere
/// in argv, allowlisted `-c`/`--config <key>=<value>`, and `exec` output flags),
/// and `--dangerously-bypass-approvals-and-sandbox` is present.
fn codex_standard(argv: &[String]) -> bool {
    let Some(first) = argv.first() else {
        return false;
    };
    if Path::new(first).file_name().and_then(|n| n.to_str()) != Some("codex") {
        return false;
    }
    let (mut seen_bypass, mut saw_exec, mut saw_resume) = (false, false, false);
    let (mut i, n) = (1, argv.len());
    while i < n {
        let a = argv[i].as_str();
        if matches!(
            a,
            "--no-daemon" | "--no-alt-screen" | "--dangerously-bypass-approvals-and-sandbox"
        ) {
            if a == "--dangerously-bypass-approvals-and-sandbox" {
                seen_bypass = true;
            }
            i += 1;
        } else if (matches!(a, "--model" | "-m" | "--cd" | "-C")
            && i + 1 < n
            && !argv[i + 1].starts_with('-'))
            || (matches!(a, "-c" | "--config")
                && i + 1 < n
                && argv[i + 1]
                    .split_once('=')
                    .is_some_and(|(k, _)| is_codex_cfg_key(k)))
        {
            i += 2;
        } else if a == "resume" && !saw_resume && !saw_exec && i + 1 < n && is_uuid(&argv[i + 1]) {
            saw_resume = true;
            i += 2;
        } else if a == "exec" && !saw_exec && !saw_resume {
            saw_exec = true;
            i += 1;
        } else if saw_exec
            && (matches!(a, "--skip-git-repo-check" | "--json")
                || (i == n - 1 && (!a.starts_with('-') || a == "-")))
        {
            i += 1;
        } else if saw_exec && matches!(a, "--output-last-message" | "-o") && i + 1 < n {
            i += 2;
        } else {
            return false;
        }
    }
    seen_bypass
}

/// From the launch flags of a Claude Code, Codex or Kimi Code process; `None`
/// when the flags say nothing or conflict (config file decides). `agy` is
/// explicitly disallowed as an inner loop and never treated as `full`.
fn full_access_flags(kind: &str, argv: &[String], strict_codex: bool) -> Option<bool> {
    let has = |flag: &str| argv.iter().any(|a| a == flag);
    let value_of = |names: &[&str], long: &str| {
        argv.iter().enumerate().find_map(|(i, a)| {
            if names.contains(&a.as_str()) && i + 1 < argv.len() {
                Some(argv[i + 1].clone())
            } else {
                a.strip_prefix(&format!("{long}=")).map(str::to_string)
            }
        })
    };
    match kind {
        "claude" => {
            if has("--dangerously-skip-permissions") {
                return Some(true);
            }
            value_of(&["--permission-mode"], "--permission-mode").map(|v| v == "bypassPermissions")
        }
        "codex" => {
            if strict_codex {
                let (sandbox, approval) = codex_explicit_restrictions(argv);
                if approval.as_deref().is_some_and(|v| v != "never")
                    || sandbox
                        .as_deref()
                        .is_some_and(|v| v != "danger-full-access")
                {
                    return Some(false);
                }
                return codex_standard(argv).then_some(true);
            }
            let has_bypass = has("--dangerously-bypass-approvals-and-sandbox");
            let has_conflict = has_codex_conflict(argv);
            let has_yolo = has("--yolo");
            if has_bypass || has_yolo {
                return (!has_conflict).then_some(true);
            }
            value_of(&["-s", "--sandbox"], "--sandbox").map(|v| v == "danger-full-access")
        }
        // Kimi Code has no sandbox, only approval modes. It renames its
        // process (`kimi-code`, no arguments) where the platform lets it, so
        // the flags are often not there to read.
        "kimi" => (has("-y") || has("--yolo") || has("--auto")).then_some(true),
        _ => None,
    }
}

const PI_SHELLS: [&str; 9] = [
    "zsh", "bash", "sh", "fish", "dash", "ksh", "tcsh", "csh", "nu",
];

const PI_OK_OPTS: [&str; 11] = [
    "--model",
    "--provider",
    "--session",
    "--session-dir",
    "--name",
    "-n",
    "--thinking",
    "--session-id",
    "--skill",
    "--mode",
    "--models",
];

const PI_OK_FLAGS: [&str; 10] = [
    "--offline",
    "--verbose",
    "--no-skills",
    "-ns",
    "--no-approve",
    "-na",
    "--approve",
    "-a",
    "--print",
    "-p",
];

const DEFAULT_PI_OK_EXT: [&str; 1] = ["herdr-agent-state.ts"];
const DEFAULT_PI_OK_PKG: [&str; 1] = ["npm:pi-cc-extensions"];

fn pi_launch_dir() -> PathBuf {
    env("OLP_PI_LAUNCH_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".octos/outer/pi-launch"))
}

fn pi_agent_dir() -> PathBuf {
    env("OLP_PI_AGENT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".pi/agent"))
}

fn parse_allowlist(raw: Option<&str>) -> Vec<String> {
    raw.unwrap_or_default()
        .split([':', ','])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn allowlist_or_default(var: &str, defaults: &[&str]) -> Vec<String> {
    match std::env::var(var) {
        Ok(raw) => parse_allowlist(Some(&raw)),
        Err(_) => defaults.iter().map(|s| (*s).to_string()).collect(),
    }
}

fn pi_pkg_name(pkg: &str) -> &str {
    match pkg.rsplit_once('@') {
        Some((head, _)) if !head.is_empty() => head,
        _ => pkg,
    }
}

fn pi_pkg_allowed(pkg: &str, ok_pkg: &[String]) -> bool {
    let want = pi_pkg_name(pkg);
    ok_pkg.iter().any(|allowed| pi_pkg_name(allowed) == want)
}

/// Parse C-locale `ps -o lstart=` output (e.g. `Mon Dec  7 02:59:33 2026`)
/// into Unix epoch seconds in local time.
fn parse_ps_lstart(text: &str) -> Option<f64> {
    use chrono::TimeZone;
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let naive = chrono::NaiveDateTime::parse_from_str(&normalized, "%a %b %d %H:%M:%S %Y").ok()?;
    chrono::Local
        .from_local_datetime(&naive)
        .earliest()
        .map(|dt| dt.timestamp() as f64)
}

fn process_start_epoch(proc_val: &Value, pid: u64) -> Option<f64> {
    if let Some(started) = proc_val.get("started_at").filter(|v| !v.is_null()) {
        return started.as_f64().filter(|t| t.is_finite() && *t > 0.0);
    }
    #[cfg(unix)]
    {
        let mut cmd = Command::new("ps");
        cmd.args(["-o", "lstart=", "-p", &pid.to_string()])
            .env("LC_ALL", "C");
        let ran = run_for(cmd, super::proc::cmd_limit(Duration::from_secs(5))).ok()?;
        if ran.code != Some(0) {
            return None;
        }
        parse_ps_lstart(&ran.stdout)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        None
    }
}

struct PiRecord {
    argv: Vec<String>,
    cwd: Option<String>,
}

/// Read and validate a Pi launch record (`<pi_launch_dir>/<pid>.json`)
/// fail-closed: rejects symlinks, non-regular files, oversized files, PID
/// mismatches, mtime outside `[proc_start - 2s, proc_start + 60s]`, non-empty
/// top-level `pi_dir` or `env.PI_CODING_AGENT_DIR`, or invalid `argv`.
fn pi_launch_record(record_path: &Path, pid: u64, proc_start_epoch: f64) -> Option<PiRecord> {
    if pid == 0 || !proc_start_epoch.is_finite() || proc_start_epoch <= 0.0 {
        return None;
    }
    let meta = std::fs::symlink_metadata(record_path).ok()?;
    if meta.file_type().is_symlink()
        || !meta.file_type().is_file()
        || meta.len() > MAX_HEARTBEAT_BYTES as u64
    {
        return None;
    }
    let file = std::fs::File::open(record_path).ok()?;
    let opened_meta = file.metadata().ok()?;
    if !opened_meta.file_type().is_file() || opened_meta.len() > MAX_HEARTBEAT_BYTES as u64 {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.dev() != opened_meta.dev() || meta.ino() != opened_meta.ino() {
            return None;
        }
    }
    let mtime = opened_meta
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_secs_f64();
    if mtime < proc_start_epoch - 2.0 || mtime > proc_start_epoch + 60.0 {
        return None;
    }
    let mut raw = Vec::new();
    file.take(MAX_HEARTBEAT_BYTES as u64 + 1)
        .read_to_end(&mut raw)
        .ok()?;
    if raw.len() > MAX_HEARTBEAT_BYTES {
        return None;
    }
    let doc: Value = serde_json::from_slice(&raw).ok()?;
    let obj = doc.as_object()?;
    if obj.get("pid").and_then(Value::as_u64) != Some(pid) {
        return None;
    }
    if let Some(pi_dir) = obj.get("pi_dir") {
        let empty = pi_dir.is_null() || pi_dir.as_str().is_some_and(str::is_empty);
        if !empty {
            return None;
        }
    }
    if let Some(env_val) = obj.get("env") {
        let env_obj = env_val.as_object()?;
        if let Some(agent_dir) = env_obj.get("PI_CODING_AGENT_DIR") {
            let empty = agent_dir.is_null() || agent_dir.as_str().is_some_and(str::is_empty);
            if !empty {
                return None;
            }
        }
    }
    let argv_arr = obj.get("argv").and_then(Value::as_array)?;
    if argv_arr.is_empty() {
        return None;
    }
    let argv: Vec<String> = argv_arr
        .iter()
        .map(|v| v.as_str().map(str::to_string))
        .collect::<Option<Vec<_>>>()?;
    let bin_name = Path::new(&argv[0]).file_name().and_then(|n| n.to_str())?;
    if bin_name != "pi" {
        return None;
    }
    let cwd = obj
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Some(PiRecord { argv, cwd })
}

/// Evaluate Pi's launch argv against the production allowlist:
/// - `--no-tools` / `-nt` / `--no-builtin-tools` / `--tools*` -> `Some(false)` (`sandboxed`)
/// - Standard options (`PI_OK_OPTS`), boolean flags (`PI_OK_FLAGS`), and
///   allowlisted `-e`/`--extension`/`--package`/`--pkg` -> `Some(true)` (`full`)
/// - Anything else -> `None` (`unknown`)
fn pi_argv_permission(argv: &[String], ok_ext: &[String], ok_pkg: &[String]) -> Option<bool> {
    if argv.is_empty() {
        return None;
    }
    if Path::new(&argv[0]).file_name().and_then(|n| n.to_str()) != Some("pi") {
        return None;
    }
    if argv[1..].iter().any(|a| {
        matches!(a.as_str(), "--no-tools" | "-nt" | "--no-builtin-tools")
            || a.starts_with("--tools")
    }) {
        return Some(false);
    }
    let mut i = 1;
    while i < argv.len() {
        let arg = argv[i].as_str();
        if PI_OK_OPTS.contains(&arg) {
            let val = argv.get(i + 1)?.as_str();
            if val.is_empty() || val.starts_with('-') {
                return None;
            }
            i += 2;
            continue;
        }
        if PI_OK_FLAGS.contains(&arg) {
            i += 1;
            continue;
        }
        if let Some((flag, val)) = arg.split_once('=') {
            if val.is_empty() {
                return None;
            }
            if PI_OK_OPTS.contains(&flag) {
                i += 1;
                continue;
            }
            if matches!(flag, "-e" | "--extension") {
                if !ok_ext.iter().any(|allowed| allowed == val) {
                    return None;
                }
                i += 1;
                continue;
            }
            if matches!(flag, "--package" | "--pkg") {
                if !pi_pkg_allowed(val, ok_pkg) {
                    return None;
                }
                i += 1;
                continue;
            }
            return None;
        }
        if matches!(arg, "-e" | "--extension") {
            let val = argv.get(i + 1)?.as_str();
            if val.is_empty() || !ok_ext.iter().any(|allowed| allowed == val) {
                return None;
            }
            i += 2;
            continue;
        }
        if matches!(arg, "--package" | "--pkg") {
            let val = argv.get(i + 1)?.as_str();
            if val.is_empty() || !pi_pkg_allowed(val, ok_pkg) {
                return None;
            }
            i += 2;
            continue;
        }
        return None;
    }
    Some(true)
}

/// Project directory recorded on line 1 of the `--session` JSONL file Pi was
/// launched with. `Some(None)` when no `--session` or file does not exist yet;
/// `Some(Some(cwd))` when valid; `None` on any read/parse/missing-cwd failure.
fn pi_session_cwd(argv: &[String]) -> Option<Option<String>> {
    let mut i = 0;
    while i < argv.len() {
        let a = argv[i].as_str();
        let path = if a == "--session" {
            Some(argv.get(i + 1)?.as_str())
        } else {
            a.strip_prefix("--session=")
        };
        if let Some(path) = path {
            let file = match std::fs::File::open(path) {
                Ok(f) => f,
                Err(e) if e.kind() == ErrorKind::NotFound => return Some(None),
                Err(_) => return None,
            };
            let mut reader = BufReader::new(file.take(MAX_HEARTBEAT_BYTES as u64 + 1));
            let mut line = String::new();
            if reader.read_line(&mut line).is_err() || line.len() > MAX_HEARTBEAT_BYTES {
                return None;
            }
            let head: Value = serde_json::from_str(&line).ok()?;
            let cwd = head
                .as_object()?
                .get("cwd")?
                .as_str()
                .filter(|s| !s.is_empty())?;
            return Some(Some(cwd.to_string()));
        }
        i += 1;
    }
    Some(None)
}

/// Returns `false` only when every global and project Pi extension directory
/// and `settings.json` is verified to hold no tool restriction and only
/// allowlisted extensions/packages; returns `true` (gated / fail-closed) on any
/// unknown entry, non-empty project extension dir, missing cwd, or read/parse error.
fn pi_tool_gates(cwds: &[&str], agent_dir: &Path, ok_ext: &[String], ok_pkg: &[String]) -> bool {
    if cwds.is_empty() || cwds.iter().any(|c| c.is_empty()) {
        return true;
    }
    match std::fs::read_dir(agent_dir.join("extensions")) {
        Ok(entries) => {
            for entry in entries {
                let Ok(entry) = entry else {
                    return true;
                };
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    return true;
                };
                if !ok_ext.iter().any(|allowed| allowed == name) {
                    return true;
                }
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(_) => return true,
    }
    for cwd in cwds {
        match std::fs::read_dir(Path::new(cwd).join(".pi").join("extensions")) {
            Ok(mut entries) => {
                if entries.next().is_some() {
                    return true;
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(_) => return true,
        }
    }
    let mut settings_paths = vec![agent_dir.join("settings.json")];
    for cwd in cwds {
        settings_paths.push(Path::new(cwd).join(".pi").join("settings.json"));
    }
    for path in settings_paths {
        let raw = match std::fs::read_to_string(&path) {
            Ok(s) => s,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(_) => return true,
        };
        let Ok(Value::Object(cfg)) = serde_json::from_str::<Value>(&raw) else {
            return true;
        };
        if cfg.contains_key("defaultTools") || cfg.contains_key("tools") {
            return true;
        }
        if let Some(exts) = cfg.get("extensions") {
            let empty = match exts {
                Value::Null => true,
                Value::Bool(b) => !*b,
                Value::Array(a) => a.is_empty(),
                Value::Object(m) => m.is_empty(),
                Value::String(s) => s.is_empty(),
                Value::Number(_) => false,
            };
            if !empty {
                return true;
            }
        }
        if let Some(pk) = cfg.get("packages").filter(|v| !v.is_null()) {
            let Some(arr) = pk.as_array() else {
                return true;
            };
            for item in arr {
                let Some(pkg) = item.as_str() else {
                    return true;
                };
                if !pi_pkg_allowed(pkg, ok_pkg) {
                    return true;
                }
            }
        }
    }
    false
}

/// Validate a Pi launch record + optional session cwd + global/project tool gates.
fn pi_launch_permission(
    record_path: &Path,
    pid: u64,
    proc_start_epoch: f64,
    proc_cwd: Option<&str>,
    agent_dir: &Path,
    ok_ext: &[String],
    ok_pkg: &[String],
) -> Option<bool> {
    let rec = pi_launch_record(record_path, pid, proc_start_epoch)?;
    let session_cwd = pi_session_cwd(&rec.argv)?;
    let base_cwd = proc_cwd.filter(|s| !s.is_empty()).or(rec.cwd.as_deref());
    let mut cwds: Vec<&str> = Vec::new();
    if let Some(c) = base_cwd {
        cwds.push(c);
    }
    if let Some(sc) = session_cwd.as_deref() {
        if !cwds.contains(&sc) {
            cwds.push(sc);
        }
    }
    if pi_tool_gates(&cwds, agent_dir, ok_ext, ok_pkg) {
        return None;
    }
    pi_argv_permission(&rec.argv, ok_ext, ok_pkg)
}

fn proc_base_name(p: &Value) -> Option<&str> {
    ["name", "argv0"].iter().find_map(|k| {
        let raw = p.get(k).and_then(Value::as_str).filter(|s| !s.is_empty())?;
        let base = raw
            .rsplit('/')
            .next()
            .unwrap_or(raw)
            .trim_start_matches('-');
        (!base.is_empty()).then_some(base)
    })
}

fn matches_proc_name(kind: &str, name: &str) -> bool {
    let base = name.rsplit('/').next().unwrap_or(name);
    if name == kind || base == kind {
        return true;
    }
    match kind {
        "kimi" => name == "kimi-code" || base == "kimi-code",
        _ => false,
    }
}

/// Find the foreground process matching agent `kind`. For Pi (which rewrites
/// its process title), match `pi` first and otherwise fall back to a single
/// unambiguous non-shell foreground process.
fn find_agent_proc<'a>(kind: &str, procs: &'a [Value]) -> Option<&'a Value> {
    if let Some(found) = procs.iter().find(|p| {
        ["name", "argv0"].iter().any(|k| {
            p.get(k)
                .and_then(Value::as_str)
                .is_some_and(|raw| matches_proc_name(kind, raw))
        })
    }) {
        return Some(found);
    }
    if kind == "pi" {
        let non_shells: Vec<&Value> = procs
            .iter()
            .filter(|p| proc_base_name(p).is_none_or(|base| !PI_SHELLS.contains(&base)))
            .collect();
        if non_shells.len() == 1 {
            return Some(non_shells[0]);
        }
    }
    None
}

/// Launch permission of each Claude Code / Codex / Kimi Code / Pi inner loop,
/// read from the pane's foreground process (or launch record for Pi).
fn agent_permissions(agents: &[Agent], strict_codex: bool) -> Vec<(String, String, Option<bool>)> {
    let ok_ext = allowlist_or_default("PI_OK_EXT", &DEFAULT_PI_OK_EXT);
    let ok_pkg = allowlist_or_default("PI_OK_PKG", &DEFAULT_PI_OK_PKG);
    let launch_dir = pi_launch_dir();
    let agent_dir = pi_agent_dir();
    agents
        .iter()
        .filter(|a| matches!(a.kind.as_str(), "claude" | "codex" | "kimi" | "pi"))
        .map(|a| {
            if a.pane.is_empty() {
                // An inner loop herdr cannot place in a pane is not verified: fail closed.
                return (a.kind.clone(), String::new(), None);
            }
            let result = herdr_json(&["pane", "process-info", "--pane", &a.pane]).ok();
            let proc_val = result
                .as_ref()
                .and_then(|r| r.pointer("/process_info/foreground_processes"))
                .and_then(Value::as_array)
                .and_then(|procs| find_agent_proc(&a.kind, procs));
            let full = if a.kind == "pi" {
                proc_val.and_then(|p| {
                    let pid = p
                        .get("pid")
                        .and_then(Value::as_u64)
                        .filter(|pid| *pid > 0)?;
                    let proc_start = process_start_epoch(p, pid)?;
                    let proc_cwd = p.get("cwd").and_then(Value::as_str);
                    let record_path = launch_dir.join(format!("{pid}.json"));
                    pi_launch_permission(
                        &record_path,
                        pid,
                        proc_start,
                        proc_cwd,
                        &agent_dir,
                        &ok_ext,
                        &ok_pkg,
                    )
                })
            } else {
                proc_val
                    .map(|p| {
                        p.get("argv")
                            .and_then(Value::as_array)
                            .map(|argv| {
                                argv.iter()
                                    .filter_map(|w| w.as_str().map(str::to_string))
                                    .collect::<Vec<String>>()
                            })
                            .unwrap_or_default()
                    })
                    .and_then(|argv| full_access_flags(&a.kind, &argv, strict_codex))
            };
            (a.kind.clone(), a.pane.clone(), full)
        })
        .collect()
}

fn fold(values: &[bool]) -> &'static str {
    if values.is_empty() {
        "none"
    } else if values.iter().all(|v| *v) {
        "full"
    } else if values.iter().any(|v| *v) {
        "mixed"
    } else {
        "sandboxed"
    }
}

/// Fold the octos backends' permission and the other inner loops' into one.
fn combine_permission(octos: &str, others: &[(String, String, Option<bool>)]) -> &'static str {
    if octos == "unknown" || others.iter().any(|o| o.2.is_none()) {
        return "unknown";
    }
    let mut values: Vec<bool> = others.iter().filter_map(|o| o.2).collect();
    match octos {
        "full" => values.push(true),
        "sandboxed" => values.push(false),
        "mixed" => values.extend([true, false]),
        _ => {}
    }
    fold(&values)
}

fn is_serve_argv0(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or_default();
    match name.strip_prefix("octos") {
        Some("") => true,
        Some(rest) => rest.strip_prefix('-').is_some_and(|tag| {
            !tag.is_empty()
                && tag
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        }),
        None => false,
    }
}

/// How the octos backends on this machine were launched. Only two launch
/// flags are read; the rest of the command line never leaves the machine.
/// Every serve is listed, but only the solo ones decide the permission.
fn serve_permission(ps_output: Option<&str>) -> (&'static str, Vec<Value>) {
    let text = match ps_output {
        Some(file) => match std::fs::read(file) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(_) => return ("unknown", Vec::new()),
        },
        None => {
            let mut cmd = Command::new("ps");
            cmd.args(["-axo", "pid=,command="]);
            match run_for(cmd, Duration::from_secs(10)) {
                Ok(ran) if ran.code == Some(0) => ran.stdout,
                _ => return ("unknown", Vec::new()),
            }
        }
    };
    let mut backends = Vec::new();
    let mut full = Vec::new();
    for line in text.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 3 || !parts[0].chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = parts[0].parse::<u64>() else {
            continue;
        };
        let argv = &parts[1..];
        if !is_serve_argv0(argv[0]) || argv[1] != "serve" {
            continue;
        }
        let full_access = argv.contains(&"--danger-full-access");
        let solo = argv.contains(&"--solo");
        // Only a solo serve can back an inner loop: without `--solo` octos
        // refuses a permission profile, so such a serve is somebody's own
        // service and says nothing about how the inner loops were launched.
        if solo {
            full.push(full_access);
        }
        backends.push(json!({
            "pid": pid,
            "full_access": full_access,
            "solo": solo,
        }));
    }
    (fold(&full), backends)
}

/// olp/v3: inner loops run without a sandbox.
fn check_full(permission: &str) -> Check {
    match permission {
        "full" => (true, "内环都以完全访问启动".to_string()),
        "sandboxed" => (false, "内环以沙箱启动;olp/v3 要求免沙箱".to_string()),
        "mixed" => (false, "有内环以沙箱启动;olp/v3 要求全部免沙箱".to_string()),
        "none" => (false, "没有内环在跑".to_string()),
        _ => (
            false,
            "看不出内环是否免沙箱(启动参数里没有完全访问的开关)".to_string(),
        ),
    }
}

fn check_disk(min_free: f64) -> Check {
    let at = home();
    let total = fs2::total_space(&at).unwrap_or(0);
    let free = if total == 0 {
        0.0
    } else {
        fs2::available_space(&at).unwrap_or(0) as f64 * 100.0 / total as f64
    };
    (
        free >= min_free,
        format!("空闲 {free:.1}%(阈值 {min_free}%)"),
    )
}

/// Each executable in the checks directory is one check: exit 0 passes, the
/// first line of stdout is its detail, 10 seconds at most.
fn run_plugin_checks() -> Vec<Value> {
    let dir = env("OLP_UNIT_CHECKS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".octos/outer/unit-checks.d"));
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| !n.starts_with('.') && is_executable(&dir.join(n)))
        .collect();
    names.sort();
    names
        .into_iter()
        .map(|name| {
            let (ok, detail) = match run_for(Command::new(dir.join(&name)), Duration::from_secs(10))
            {
                Ok(ran) => {
                    let ok = ran.code == Some(0);
                    let mut detail = cut(ran.stdout.trim().lines().next().unwrap_or_default(), 200);
                    if !ok && detail.is_empty() {
                        detail = match ran.code {
                            Some(code) => format!("exit {code}"),
                            None => "被信号终止".to_string(),
                        };
                    }
                    (ok, detail)
                }
                Err(RunError::Timeout) => (false, "超时(10 秒)".to_string()),
                Err(RunError::Spawn(e)) => (false, format!("无法执行: {e}")),
            };
            json!({"name": format!("plugin:{name}"), "ok": ok, "detail": detail})
        })
        .collect()
}

/// What a lower cluster's hub says about the cluster as a whole: its own
/// units from its registry, the cards in hand from its log, and whether
/// its outer-duty lock is held.
fn cluster_report(log: &str, duty_project: Option<&str>) -> Result<Value, Fail> {
    let events = super::log::Log::at(log)
        .read()
        .map_err(|e| Fail(USAGE_CODE, format!("读不了 --cluster 的日志: {e}")))?;
    let units = report(DEFAULT_STALE);
    let dispatchable = units
        .iter()
        .filter(|u| u["dispatchable"] == Value::Bool(true))
        .count();
    let today = chrono::Local::now().date_naive();
    let mut scan = super::cards::scan(&events);
    let local_cards = super::inbox::items(&mut scan, today, |_| true)
        .into_iter()
        .filter(|i| i.partition != super::inbox::Partition::Settled)
        .count();
    let upper_cards = super::relay::parents(&events)
        .iter()
        .filter(|p| p.in_hand())
        .count();
    let mut out = json!({
        "units": units.len(),
        "dispatchable": dispatchable,
        "upper_cards": upper_cards,
        "local_cards": local_cards,
    });
    if let Some(project) = duty_project {
        out["host"] = json!(super::outer::duty_state(project) == "HELD");
    }
    Ok(out)
}

fn heartbeat(argv: &[String]) -> Result<i32, Fail> {
    let args = parse(
        argv,
        &[
            "--unit",
            "--require",
            "--disk-min-free",
            "--ps-output",
            "--nonce",
            "--cluster",
            "--duty-project",
        ],
        &["--strict-codex"],
    )?;
    if !args.rest.is_empty() {
        return usage_err(format!("多余的参数: {}", args.rest.join(" ")));
    }
    let Some(unit) = args.get("--unit") else {
        return usage_err("heartbeat 需要 --unit <单元号>");
    };
    let unit = check_unit_name(unit)?;
    let strict_codex = args.flags.iter().any(|f| f == "--strict-codex")
        || env("OLP_STRICT_CODEX").as_deref() == Some("1");
    let min_free = match args.get("--disk-min-free") {
        None => 10.0,
        Some(text) => text
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
            .ok_or_else(|| Fail(USAGE_CODE, "--disk-min-free 必须是数字".to_string()))?,
    };
    let required: Vec<&str> = args
        .get("--require")
        .unwrap_or("agent,disk,full")
        .split(',')
        .filter(|r| !r.is_empty())
        .collect();
    if let Some(bad) = required
        .iter()
        .find(|r| !matches!(**r, "agent" | "serve" | "disk" | "full"))
    {
        return usage_err(format!(
            "未知的内置巡检项: {bad}(可选 agent、serve、disk、full)"
        ));
    }
    let agents = inner_agents();
    let usable_agents: Vec<&Agent> = agents
        .as_deref()
        .unwrap_or_default()
        .iter()
        .filter(|a| !is_disallowed_inner_agent(&a.kind))
        .collect();
    let (octos_permission, backends) = serve_permission(args.get("--ps-output"));
    let usable_owned: Vec<Agent> = usable_agents
        .iter()
        .map(|a| Agent {
            kind: a.kind.clone(),
            status: a.status.clone(),
            pane: a.pane.clone(),
        })
        .collect();
    let others = agent_permissions(&usable_owned, strict_codex);
    let mut permission = combine_permission(octos_permission, &others);
    if agents.is_err() {
        // herdr could not list the inner loops: a restricted one could be
        // invisible, so nothing (not even a full octos backend) is "full".
        permission = "unknown";
    }
    let mut checks: Vec<Value> = required
        .iter()
        .map(|name| {
            let (ok, detail) = match *name {
                "agent" => check_agent(&agents),
                "serve" => check_serve(),
                "disk" => check_disk(min_free),
                _ => check_full(permission),
            };
            json!({"name": name, "ok": ok, "detail": detail})
        })
        .collect();
    checks.extend(run_plugin_checks());
    let cluster = match args.get("--cluster") {
        Some(log) => Some(cluster_report(log, args.get("--duty-project"))?),
        None if args.get("--duty-project").is_some() => {
            return usage_err("--duty-project 要和 --cluster 一起给");
        }
        None => None,
    };
    let mut beat = json!({
        "v": 1,
        "unit": unit,
        "hostname": this_host(),
        "macs": local_macs(),
        "sent_at": chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        "checks": checks,
        "permission": permission,
        "backends": backends,
        "agents": usable_agents.iter().map(|a| {
            json!({"kind": a.kind, "status": a.status, "pane": a.pane})
        }).collect::<Vec<Value>>(),
        "agent_permissions": others.iter().map(|(kind, pane, full)| {
            json!({"kind": kind, "pane": pane, "full_access": full})
        }).collect::<Vec<Value>>(),
        "reviewers": reviewer_status(),
    });
    if let Some(nonce) = args.get("--nonce").filter(|n| !n.is_empty()) {
        beat["nonce"] = json!(nonce);
    }
    if let Some(cluster) = cluster {
        beat["cluster"] = cluster;
    }
    println!("{beat}");
    Ok(0)
}

// --- hub: receive --------------------------------------------------------

fn list<'a>(beat: &'a Value, key: &str) -> &'a [Value] {
    beat.get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

fn is_token(s: &str, extra: &str, max: usize) -> bool {
    !s.is_empty()
        && s.chars().count() <= max
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
}

fn text_of(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn parse_sent_at(text: &str) -> Option<f64> {
    chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%SZ")
        .ok()
        .map(|dt| dt.and_utc().timestamp() as f64)
}

fn receive(argv: &[String]) -> Result<i32, Fail> {
    let args = parse(argv, &["--unit", "--expect-nonce"], &[])?;
    if !args.rest.is_empty() {
        return usage_err(format!("多余的参数: {}", args.rest.join(" ")));
    }
    let mut raw = Vec::new();
    let _ = std::io::stdin()
        .take(MAX_HEARTBEAT_BYTES as u64 + 1)
        .read_to_end(&mut raw);
    if raw.len() > MAX_HEARTBEAT_BYTES {
        return usage_err("心跳超过 256 KiB,拒收");
    }
    let Ok(beat) = serde_json::from_slice::<Value>(&raw) else {
        return usage_err("心跳不是合法的 JSON");
    };
    let Some(unit) = beat
        .as_object()
        .and_then(|b| b.get("unit"))
        .and_then(Value::as_str)
    else {
        return usage_err("心跳缺少 unit 字段");
    };
    if !is_unit(unit) {
        return usage_err("心跳里的单元号不合法");
    }
    if let Some(allowed) = args.get("--unit").filter(|a| !a.is_empty() && *a != unit) {
        return Err(Fail(
            REJECTED,
            format!("心跳自报单元 {unit},但这个连接只允许 {allowed},拒收"),
        ));
    }
    if !load_registry().contains_key(unit) {
        return Err(Fail(REJECTED, format!("单元未登记: {unit},拒收")));
    }
    let nonce = cut(beat.get("nonce").and_then(Value::as_str).unwrap_or(""), 64);
    if let Some(expected) = args.get("--expect-nonce").filter(|n| !n.is_empty()) {
        if nonce != expected {
            return Err(Fail(
                REJECTED,
                "心跳不是这次拉取的应答(nonce 不符),拒收".to_string(),
            ));
        }
    }
    let sent_text = beat.get("sent_at").and_then(Value::as_str).unwrap_or("");
    let Some(sent) = parse_sent_at(sent_text) else {
        return Err(Fail(REJECTED, "心跳缺少合法的 sent_at,拒收".to_string()));
    };
    let now = now_seconds();
    if (now - sent).abs() > MAX_SENT_SKEW {
        return Err(Fail(
            REJECTED,
            format!(
                "心跳 sent_at 与 hub 时钟相差超过 {} 秒(重放或时钟不准),拒收",
                MAX_SENT_SKEW as u64
            ),
        ));
    }
    let hb_path = heartbeat_path(unit);
    if let Some(parent) = hb_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| io_fail("建不了心跳目录", e))?;
    }
    let lock_path = hb_path.with_extension("json.lock");
    let _lock = {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .map_err(|e| io_fail("打不开心跳锁", e))?;
        fs2::FileExt::lock_exclusive(&file).map_err(|e| io_fail("拿不到心跳锁", e))?;
        file
    };
    if let Some(old) = std::fs::read_to_string(&hb_path)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
    {
        if let Some(prev) = old
            .get("sent_at")
            .and_then(Value::as_str)
            .and_then(parse_sent_at)
        {
            let prev_nonce = old.get("nonce").and_then(Value::as_str).unwrap_or("");
            if sent < prev || (sent == prev && (nonce.is_empty() || nonce == prev_nonce)) {
                return Err(Fail(
                    REJECTED,
                    "心跳不比已存的新(乱序或重放),拒收".to_string(),
                ));
            }
        }
    }
    // Only short, plain values of known fields reach the hub's files.
    let checks: Vec<Value> = list(&beat, "checks")
        .iter()
        .filter_map(|c| {
            let name = c.get("name")?.as_str()?;
            Some(json!({
                "name": cut(name, 64),
                "ok": c.get("ok") == Some(&Value::Bool(true)),
                "detail": cut(&text_of(c.get("detail")), 200),
            }))
        })
        .take(200)
        .collect();
    let macs: Vec<String> = list(&beat, "macs")
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_lowercase)
        .filter(|m| is_mac(m))
        .take(64)
        .collect();
    let permission = beat
        .get("permission")
        .and_then(Value::as_str)
        .filter(|p| PERMISSIONS.contains(p))
        .unwrap_or("unknown");
    let agents: Vec<Value> = list(&beat, "agents")
        .iter()
        .filter_map(|a| {
            let field = |k: &str| a.get(k)?.as_str().filter(|v| is_token(v, ":_.-", 40));
            Some(json!({
                "kind": field("kind")?, "status": field("status")?, "pane": field("pane")?,
            }))
        })
        .take(64)
        .collect();
    let backends: Vec<Value> = list(&beat, "backends")
        .iter()
        .filter_map(|b| {
            let pid = b.get("pid").filter(|p| p.is_i64() || p.is_u64())?;
            Some(json!({
                "pid": pid,
                "full_access": b.get("full_access") == Some(&Value::Bool(true)),
                "solo": b.get("solo") == Some(&Value::Bool(true)),
            }))
        })
        .take(64)
        .collect();
    let reviewers: Vec<Value> = list(&beat, "reviewers")
        .iter()
        .filter_map(|r| {
            let kind = r
                .get("kind")?
                .as_str()
                .filter(|k| is_token(k, "_-", 16) && !k.chars().any(|c| c.is_ascii_uppercase()))?;
            Some(json!({
                "kind": kind,
                "installed": r.get("installed") == Some(&Value::Bool(true)),
                "logged_in": r.get("logged_in").filter(|v| v.is_boolean()),
            }))
        })
        .take(16)
        .collect();
    // A lower cluster's own count of itself: small numbers and one flag.
    let cluster = beat.get("cluster").filter(|c| c.is_object()).map(|c| {
        let count = |key: &str| c.get(key).and_then(Value::as_u64).unwrap_or(0).min(100_000);
        let mut out = json!({
            "units": count("units"),
            "dispatchable": count("dispatchable"),
            "upper_cards": count("upper_cards"),
            "local_cards": count("local_cards"),
        });
        if let Some(host) = c.get("host").and_then(Value::as_bool) {
            out["host"] = json!(host);
        }
        out
    });
    let mut stored = json!({
        "v": 1,
        "unit": unit,
        "permission": permission,
        "reviewers": reviewers,
        "backends": backends,
        "agents": agents,
        "hostname": norm_host(&text_of(beat.get("hostname"))),
        "macs": macs,
        "sent_at": cut(&text_of(beat.get("sent_at")), 40),
        "nonce": nonce,
        "checks": checks,
        // The hub's clock: staleness is judged by it alone.
        "received_at": now_seconds(),
    });
    if let Some(cluster) = cluster {
        stored["cluster"] = cluster;
    }
    write_atomic(&hb_path, &format!("{stored}\n")).map_err(|e| io_fail("写心跳失败", e))?;
    println!("received {unit}");
    Ok(0)
}

// --- hub: status / check / where -----------------------------------------

/// What the hub makes of one registered unit.
pub struct Health {
    /// `healthy`, `degraded`, `stale` or `offline`.
    pub state: &'static str,
    pub reasons: Vec<String>,
    pub beat: Option<Value>,
}

fn evaluate_at(dir: &Path, row: &Row, now: f64, stale_after: u64) -> Health {
    let hb_path = dir.join("heartbeat").join(format!("{}.json", row["unit"]));
    let beat = std::fs::read_to_string(hb_path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .filter(|b| b.is_object() && b.get("received_at").is_some_and(Value::is_number));
    let verdict = |state, reasons, beat| Health {
        state,
        reasons,
        beat,
    };
    if row["enabled"] == "no" {
        return verdict("offline", vec!["人工标记离线".to_string()], beat);
    }
    let Some(beat) = beat else {
        return verdict("stale", vec!["没有收到过心跳".to_string()], None);
    };
    let age = now - beat["received_at"].as_f64().unwrap_or(0.0);
    if age > stale_after as f64 {
        return verdict(
            "stale",
            vec![format!(
                "最近一次心跳在 {} 秒前(上限 {stale_after} 秒)",
                age as i64
            )],
            Some(beat),
        );
    }
    let mut reasons = Vec::new();
    let reported = beat.get("hostname").and_then(Value::as_str);
    if reported != Some(row["hostname"].as_str()) {
        reasons.push(format!(
            "主机名不符:登记 {},上报 {}",
            row["hostname"],
            reported.filter(|h| !h.is_empty()).unwrap_or("空")
        ));
    }
    if !list(&beat, "macs")
        .iter()
        .any(|m| m.as_str() == Some(row["mac"].as_str()))
    {
        reasons.push(format!(
            "网卡地址不符:登记的 {} 不在上报的地址里",
            row["mac"]
        ));
    }
    let checks = list(&beat, "checks");
    let check_names: BTreeSet<&str> = checks
        .iter()
        .filter_map(|c| c.get("name").and_then(Value::as_str))
        .collect();
    let is_cluster = beat.get("cluster").is_some_and(Value::is_object);
    let mut missing = Vec::new();
    if is_cluster {
        // A lower-cluster hub has no local inner-loop agent on itself; its
        // capacity is gated by `cluster.dispatchable > 0` and `cluster.host`.
        if !check_names.contains("disk") {
            missing.push("disk");
        }
    } else {
        if !check_names.contains("agent") && !check_names.contains("serve") {
            missing.push("agent/serve");
        }
        for req in ["disk", "full"] {
            if !check_names.contains(req) {
                missing.push(req);
            }
        }
    }
    if !missing.is_empty() {
        reasons.push(format!("巡检缺项:{}", missing.join("、")));
    }
    for c in checks {
        if c.get("ok") != Some(&Value::Bool(true)) {
            let detail = c
                .get("detail")
                .and_then(Value::as_str)
                .filter(|d| !d.is_empty())
                .map(|d| format!(":{d}"))
                .unwrap_or_default();
            reasons.push(format!(
                "巡检未过 {}{detail}",
                c.get("name").and_then(Value::as_str).unwrap_or("?")
            ));
        }
    }
    // Defense against older nodes that still report `agy` in `agents`: if
    // every reported agent is disallowed, mark the unit degraded/not dispatchable.
    let reported_agents = list(&beat, "agents");
    if !reported_agents.is_empty()
        && reported_agents.iter().all(|a| {
            a.get("kind")
                .and_then(Value::as_str)
                .is_some_and(is_disallowed_inner_agent)
        })
    {
        reasons.push(DISALLOWED_AGY_MSG.to_string());
    }
    // A unit that is a whole cluster cannot take a card with nobody to
    // give it to, or with nobody hosting.
    if let Some(cluster) = beat.get("cluster").filter(|c| c.is_object()) {
        if cluster["dispatchable"].as_u64() == Some(0) {
            reasons.push(format!(
                "下级集群没有可派的本地单元(共 {} 台)",
                cluster["units"].as_u64().unwrap_or(0)
            ));
        }
        if cluster["host"].as_bool() == Some(false) {
            reasons.push("下级集群的主持不在(主审权锁没有人持有)".to_string());
        }
    }
    let state = if reasons.is_empty() {
        "healthy"
    } else {
        "degraded"
    };
    verdict(state, reasons, Some(beat))
}

fn evaluate(row: &Row, now: f64, stale_after: u64) -> Health {
    evaluate_at(&units_dir(), row, now, stale_after)
}

/// The health of a registered unit; `None` when it is not registered.
pub fn health(unit: &str, stale_after: u64) -> Option<Health> {
    load_registry()
        .get(unit)
        .map(|row| evaluate(row, now_seconds(), stale_after))
}

/// The reviewer CLIs a unit last reported: (kind, installed, logged in).
pub fn reviewers_of(beat: &Value) -> Vec<(String, bool, Option<bool>)> {
    list(beat, "reviewers")
        .iter()
        .filter_map(|r| {
            Some((
                r.get("kind")?.as_str()?.to_string(),
                r.get("installed") == Some(&Value::Bool(true)),
                r.get("logged_in").and_then(Value::as_bool),
            ))
        })
        .collect()
}

pub fn state_zh(state: &str) -> &'static str {
    match state {
        "healthy" => "正常",
        "degraded" => "降级",
        "stale" => "失联",
        _ => "离线",
    }
}

/// `claude 已登录,codex 未登录` — or `-` when the unit did not say.
fn reviewers_text(beat: &Value) -> String {
    let words: Vec<String> = reviewers_of(beat)
        .into_iter()
        .map(|(kind, installed, logged_in)| {
            let state = match (installed, logged_in) {
                (false, _) => "未安装",
                (true, Some(true)) => "已登录",
                (true, Some(false)) => "未登录",
                (true, None) => "登录状态未知",
            };
            format!("{kind} {state}")
        })
        .collect();
    if words.is_empty() {
        "-".to_string()
    } else {
        words.join(",")
    }
}

/// One record per registered unit in `dir`, as `status --json` lists them.
/// Strictly read-only: never creates files or locks.
pub fn report_at(dir: &Path, stale_after: u64) -> Vec<Value> {
    let now = now_seconds();
    load_registry_at(dir)
        .iter()
        .map(|(unit, row)| {
            let h = evaluate_at(dir, row, now, stale_after);
            let beat = h.beat.as_ref();
            let of = |key: &str| {
                beat.and_then(|b| b.get(key))
                    .cloned()
                    .unwrap_or_else(|| json!([]))
            };
            let mut record = json!({
                "unit": unit,
                "state": h.state,
                "dispatchable": h.state == "healthy",
                "reasons": h.reasons,
                "hostname": row["hostname"],
                "mac": row["mac"],
                "heartbeat_age_seconds": beat
                    .map(|b| (now - b["received_at"].as_f64().unwrap_or(0.0)) as i64),
                // What the unit said about itself; told, never judged.
                "permission": beat.map(|b| {
                    b.get("permission")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown")
                }),
                "backends": of("backends"),
                "agents": of("agents"),
                "reviewers": of("reviewers"),
            });
            if let Some(cluster) = beat.and_then(|b| b.get("cluster")) {
                record["cluster"] = cluster.clone();
            }
            record
        })
        .collect()
}

/// One record per registered unit, as `status --json` lists them.
pub fn report(stale_after: u64) -> Vec<Value> {
    report_at(&units_dir(), stale_after)
}

/// The inner-loop kinds in a unit record, sorted, or `-`.
pub fn kinds_text(record: &Value) -> String {
    let mut kinds: Vec<&str> = list(record, "agents")
        .iter()
        .map(|a| a.get("kind").and_then(Value::as_str).unwrap_or("?"))
        .collect();
    kinds.sort();
    kinds.dedup();
    if kinds.is_empty() {
        "-".to_string()
    } else {
        kinds.join(",")
    }
}

fn status(argv: &[String]) -> Result<i32, Fail> {
    let args = parse(argv, &["--stale-after"], &["--json"])?;
    if !args.rest.is_empty() {
        return usage_err(format!("多余的参数: {}", args.rest.join(" ")));
    }
    let report = report(args.stale_after()?);
    if args.flags.iter().any(|f| f == "--json") {
        let doc = json!({ "units": report });
        println!(
            "{}",
            serde_json::to_string_pretty(&doc).unwrap_or_else(|_| doc.to_string())
        );
        return Ok(0);
    }
    if report.is_empty() {
        println!("没有登记任何单元");
    }
    for r in &report {
        let word = |key: &str| r.get(key).and_then(Value::as_str).unwrap_or_default();
        let mut line = format!(
            "{}\t{}({})\t心跳 {}\t内环 {}\t权限 {}\t复验方 {}\t{}",
            word("unit"),
            state_zh(word("state")),
            word("state"),
            r["heartbeat_age_seconds"]
                .as_i64()
                .map(|a| format!("{a}s"))
                .unwrap_or_else(|| "-".to_string()),
            kinds_text(r),
            match r["permission"].as_str() {
                Some("full") => "完全访问",
                Some("sandboxed") => "沙箱",
                Some("mixed") => "混合",
                Some("none") => "无内环",
                Some("unknown") => "未知",
                _ => "-",
            },
            reviewers_text(r),
            word("hostname"),
        );
        if let Some(cluster) = r.get("cluster").filter(|c| c.is_object()) {
            let n = |key: &str| cluster[key].as_u64().unwrap_or(0);
            line.push_str(&format!(
                "\t集群 {}/{} 台可派,在手上级 {} 张、本地 {} 张{}",
                n("dispatchable"),
                n("units"),
                n("upper_cards"),
                n("local_cards"),
                match cluster["host"].as_bool() {
                    Some(true) => ",主持在",
                    Some(false) => ",主持不在",
                    None => "",
                }
            ));
        }
        let reasons: Vec<&str> = list(r, "reasons")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        if !reasons.is_empty() {
            line.push('\t');
            line.push_str(&reasons.join(";"));
        }
        println!("{line}");
    }
    Ok(0)
}

/// Whether the unit is this machine (a single-machine deployment); `None`
/// when it is not registered.
pub fn is_local(unit: &str) -> Option<bool> {
    load_registry()
        .get(unit)
        .map(|row| row["hostname"] == this_host())
}

fn where_is(argv: &[String]) -> Result<i32, Fail> {
    let args = parse(argv, &[], &[])?;
    let [unit] = args.positionals(["<单元号>"])?;
    let unit = check_unit_name(unit)?;
    match is_local(unit) {
        None => usage_err(format!("单元未登记: {unit}")),
        Some(local) => {
            println!("{}", if local { "local" } else { "remote" });
            Ok(0)
        }
    }
}

fn check(argv: &[String]) -> Result<i32, Fail> {
    let args = parse(argv, &["--stale-after", "--expect-nonce"], &[])?;
    let [unit] = args.positionals(["<单元号>"])?;
    let unit = check_unit_name(unit)?;
    let Some(mut h) = health(unit, args.stale_after()?) else {
        return usage_err(format!("单元未登记: {unit}"));
    };
    if let Some(expected) = args.get("--expect-nonce").filter(|n| !n.is_empty()) {
        let got = h
            .beat
            .as_ref()
            .and_then(|b| b.get("nonce"))
            .and_then(Value::as_str);
        if got != Some(expected) {
            h.state = "degraded";
            h.reasons.push("存的心跳不是这次拉取的应答".to_string());
        }
    }
    if h.state == "healthy" {
        println!("{unit} 正常,可以派卡");
        return Ok(0);
    }
    eprintln!(
        "{unit} {},不要派卡:{}",
        state_zh(h.state),
        h.reasons.join(";")
    );
    Ok(1)
}

struct PaneRow {
    pane: String,
    kind: String,
    status: String,
    permission: &'static str,
    attention: bool,
}

struct PaneSummary {
    total: usize,
    working: usize,
    idle: usize,
    done: usize,
    blocked: usize,
    other: usize,
}

fn summarize_panes(
    agents: &[Agent],
    perms: &[(String, String, Option<bool>)],
    octos_permission: &'static str,
) -> (PaneSummary, Vec<PaneRow>) {
    let perm_map: BTreeMap<(&str, &str), Option<bool>> = perms
        .iter()
        .map(|(kind, pane, full)| ((kind.as_str(), pane.as_str()), *full))
        .collect();
    let mut summary = PaneSummary {
        total: agents.len(),
        working: 0,
        idle: 0,
        done: 0,
        blocked: 0,
        other: 0,
    };
    let mut rows = Vec::with_capacity(agents.len());
    for a in agents {
        match a.status.as_str() {
            "working" => summary.working += 1,
            "idle" => summary.idle += 1,
            "done" => summary.done += 1,
            "blocked" => summary.blocked += 1,
            _ => summary.other += 1,
        }
        let disallowed = is_disallowed_inner_agent(&a.kind);
        let permission = if disallowed {
            "disallowed"
        } else if a.kind == "octoscode" {
            octos_permission
        } else {
            match perm_map
                .get(&(a.kind.as_str(), a.pane.as_str()))
                .copied()
                .flatten()
            {
                Some(true) => "full",
                Some(false) => "sandboxed",
                None => "unknown",
            }
        };
        let attention = disallowed || matches!(a.status.as_str(), "idle" | "done" | "blocked");
        rows.push(PaneRow {
            pane: a.pane.clone(),
            kind: a.kind.clone(),
            status: a.status.clone(),
            permission,
            attention,
        });
    }
    (summary, rows)
}

/// Strictly read-only hygiene listing of local herdr agent panes.
fn panes(argv: &[String]) -> Result<i32, Fail> {
    let args = parse(argv, &["--ps-output"], &["--json", "--strict-codex"])?;
    if !args.rest.is_empty() {
        return usage_err(format!("多余的参数: {}", args.rest.join(" ")));
    }
    let strict_codex = args.flags.iter().any(|f| f == "--strict-codex")
        || env("OLP_STRICT_CODEX").as_deref() == Some("1");
    let agents = inner_agents().map_err(|why| Fail(1, format!("读不到 herdr 里的内环:{why}")))?;
    let perms = agent_permissions(&agents, strict_codex);
    let octos_permission = if agents.iter().any(|a| a.kind == "octoscode") {
        serve_permission(args.get("--ps-output")).0
    } else {
        "none"
    };
    let (summary, rows) = summarize_panes(&agents, &perms, octos_permission);
    if args.flags.iter().any(|f| f == "--json") {
        let panes_json: Vec<Value> = rows
            .iter()
            .map(|r| {
                json!({
                    "pane": r.pane,
                    "kind": r.kind,
                    "status": r.status,
                    "permission": r.permission,
                    "attention": r.attention,
                })
            })
            .collect();
        let doc = json!({
            "summary": {
                "total": summary.total,
                "working": summary.working,
                "idle": summary.idle,
                "done": summary.done,
                "blocked": summary.blocked,
                "other": summary.other,
            },
            "panes": panes_json,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&doc).unwrap_or_else(|_| doc.to_string())
        );
        return Ok(0);
    }
    println!(
        "窗格汇总: total={} working={} idle={} done={} blocked={} other={}",
        summary.total, summary.working, summary.idle, summary.done, summary.blocked, summary.other
    );
    if rows.is_empty() {
        println!("herdr 里没有内环窗格");
        return Ok(0);
    }
    println!("PANE\tKIND\tSTATUS\tPERMISSION\tATTENTION");
    for row in &rows {
        println!(
            "{}\t{}\t{}\t{}\t{}",
            if row.pane.is_empty() { "-" } else { &row.pane },
            row.kind,
            row.status,
            row.permission,
            if row.attention { "attention" } else { "-" },
        );
    }
    Ok(0)
}

/// `argv` is what follows `olp unit`.
pub fn run(argv: &[String]) -> i32 {
    let (action, rest) = match argv.split_first() {
        Some((a, rest)) if !matches!(a.as_str(), "-h" | "--help") => (a.as_str(), rest),
        Some(_) => {
            println!("{USAGE}");
            return 0;
        }
        None => {
            eprintln!("{USAGE}");
            return USAGE_CODE;
        }
    };
    if action == "host" {
        // Has its own help, and a command after `--` that may hold `-h`.
        return super::unithost::run(rest);
    }
    if rest.iter().any(|w| w == "-h" || w == "--help") {
        println!("{USAGE}");
        return 0;
    }
    let result = match action {
        "register" => register(rest),
        "set-state" => set_state(rest),
        "heartbeat" => heartbeat(rest),
        "panes" => panes(rest),
        "receive" => receive(rest),
        "status" => status(rest),
        "check" => check(rest),
        "where" => where_is(rest),
        other => usage_err(format!("没有这个动作: {other}\n{USAGE}")),
    };
    match result {
        Ok(code) => code,
        Err(Fail(code, why)) => {
            eprintln!("olp unit: {why}");
            code
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| (*w).to_string()).collect()
    }

    #[test]
    fn parse_ps_lstart_handles_single_and_double_digit_days() {
        let t1 = parse_ps_lstart("Mon Dec  7 02:59:33 2026\n").expect("single-digit day");
        let t2 = parse_ps_lstart("Thu Dec 17 02:59:33 2026").expect("double-digit day");
        assert_eq!((t2 - t1).round() as i64, 10 * 86_400);
        assert!(parse_ps_lstart("not a date").is_none());
    }

    #[test]
    fn codex_strict_and_conflict_rules_fail_closed() {
        let bypass = s(&["codex", "--dangerously-bypass-approvals-and-sandbox"]);
        assert_eq!(full_access_flags("codex", &bypass, false), Some(true));
        assert_eq!(full_access_flags("codex", &bypass, true), Some(true));

        // Real production shape (herdr-pane-process-info-sample): `resume <uuid>` anywhere in argv,
        // `--no-daemon`, `--cd`, allowlisted `-c` keys, and `exec` subcommand.
        for prod_ok in [
            s(&[
                "/opt/homebrew/bin/codex",
                "resume",
                "12345678-1234-5678-9abc-123456789abc",
                "--no-daemon",
                "--dangerously-bypass-approvals-and-sandbox",
                "--cd",
                "/tmp/work",
            ]),
            s(&[
                "codex",
                "--no-alt-screen",
                "--model",
                "gpt-5",
                "-C",
                "/tmp/work",
                "-c",
                "model_reasoning_effort=high",
                "-c",
                "check_for_update_on_startup=false",
                "-c",
                "mcp_servers.olp.url=http://127.0.0.1:9999",
                "--config",
                "projects.\"/tmp/work\".trust_level=trusted",
                "--dangerously-bypass-approvals-and-sandbox",
                "resume",
                "abcdef01-2345-6789-abcd-ef0123456789",
            ]),
            s(&[
                "codex",
                "exec",
                "--dangerously-bypass-approvals-and-sandbox",
                "--skip-git-repo-check",
                "--json",
                "-o",
                "/tmp/out.txt",
                "-",
            ]),
            s(&[
                "codex",
                "--dangerously-bypass-approvals-and-sandbox",
                "exec",
                "--output-last-message",
                "/tmp/out.txt",
                "run tests",
            ]),
        ] {
            assert_eq!(
                full_access_flags("codex", &prod_ok, true),
                Some(true),
                "strict prod ok: {prod_ok:?}"
            );
        }

        // Explicit restrictions in strict mode -> Some(false) (sandboxed).
        for restricted in [
            s(&[
                "codex",
                "--dangerously-bypass-approvals-and-sandbox",
                "--sandbox=workspace-write",
            ]),
            s(&[
                "codex",
                "--dangerously-bypass-approvals-and-sandbox",
                "--ask-for-approval=on-request",
            ]),
            s(&[
                "codex",
                "--dangerously-bypass-approvals-and-sandbox",
                "--full-auto",
            ]),
            s(&[
                "codex",
                "--dangerously-bypass-approvals-and-sandbox",
                "--approve-for-me",
            ]),
            s(&[
                "codex",
                "--dangerously-bypass-approvals-and-sandbox",
                "-c",
                "sandbox_mode=read-only",
            ]),
            s(&[
                "codex",
                "--dangerously-bypass-approvals-and-sandbox",
                "--config=approval_policy=on-request",
            ]),
            s(&[
                "codex",
                "--dangerously-bypass-approvals-and-sandbox",
                "-csandbox_mode=read-only",
            ]),
            s(&["codex", "--sandbox=workspace-write"]),
            s(&["codex", "--yolo", "-s", "read-only"]),
        ] {
            assert_eq!(
                full_access_flags("codex", &restricted, true),
                Some(false),
                "strict restricted: {restricted:?}"
            );
        }

        // Non-restricted unknown / disallowed forms in strict mode -> None (unknown).
        for strict_unknown in [
            s(&[
                "codex",
                "--dangerously-bypass-approvals-and-sandbox",
                "-s",
                "danger-full-access",
            ]),
            s(&[
                "codex",
                "--dangerously-bypass-approvals-and-sandbox",
                "-a",
                "never",
            ]),
            s(&[
                "codex",
                "--dangerously-bypass-approvals-and-sandbox",
                "-p",
                "work",
            ]),
            s(&[
                "codex",
                "--dangerously-bypass-approvals-and-sandbox",
                "--profile=fast",
            ]),
            s(&[
                "codex",
                "--dangerously-bypass-approvals-and-sandbox",
                "-c",
                "unknown_key=1",
            ]),
            s(&[
                "codex",
                "--dangerously-bypass-approvals-and-sandbox",
                "--yolo",
            ]),
            s(&["codex", "--yolo"]),
            s(&["codex", "--sandbox", "danger-full-access"]),
            s(&["not-codex", "--dangerously-bypass-approvals-and-sandbox"]),
        ] {
            assert_eq!(
                full_access_flags("codex", &strict_unknown, true),
                None,
                "strict unknown: {strict_unknown:?}"
            );
        }

        // Default (non-strict) mode keeps existing spec parity.
        assert_eq!(
            full_access_flags("codex", &s(&["codex", "--yolo"]), false),
            Some(true)
        );
        assert_eq!(
            full_access_flags("codex", &s(&["codex", "--yolo", "-s", "read-only"]), false),
            None
        );
        assert_eq!(
            full_access_flags(
                "codex",
                &s(&["codex", "--sandbox", "danger-full-access"]),
                false
            ),
            Some(true)
        );
        assert_eq!(
            full_access_flags("codex", &s(&["codex", "--sandbox=workspace-write"]), false),
            Some(false)
        );
    }

    #[test]
    fn agy_is_disallowed_as_inner_agent_and_never_full() {
        for kind in [
            "agy",
            "AGY",
            " agy ",
            "antigravity",
            "Antigravity",
            "antigravity-cli",
        ] {
            assert!(is_disallowed_inner_agent(kind), "should disallow {kind:?}");
        }
        for ok in ["claude", "codex", "kimi", "pi", "octoscode", ""] {
            assert!(!is_disallowed_inner_agent(ok), "should allow {ok:?}");
        }
        assert_eq!(
            full_access_flags("agy", &s(&["agy", "--dangerously-skip-permissions"]), false),
            None
        );
        assert_eq!(
            full_access_flags(
                "antigravity",
                &s(&["antigravity", "--dangerously-skip-permissions"]),
                false
            ),
            None
        );
        // check_agent rejects agy-only and excludes agy when paired with a usable inner loop.
        let (ok, detail) = check_agent(&Ok(vec![Agent {
            kind: "agy".into(),
            status: "idle".into(),
            pane: "w1:p1".into(),
        }]));
        assert!(!ok);
        assert!(detail.contains("禁止将 agy 作为内环使用"), "{detail}");

        let (ok, detail) = check_agent(&Ok(vec![
            Agent {
                kind: "agy".into(),
                status: "idle".into(),
                pane: "w1:p1".into(),
            },
            Agent {
                kind: "codex".into(),
                status: "working".into(),
                pane: "w1:p2".into(),
            },
        ]));
        assert!(ok, "{detail}");
        assert!(
            detail.contains("codex") && !detail.contains("agy"),
            "{detail}"
        );
    }

    #[test]
    fn pi_launch_permission_validates_all_fail_closed_invariants() {
        let dir = tempfile::tempdir().unwrap();
        let agent_dir = dir.path().join("pi-agent");
        let work_dir = dir.path().join("work");
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::create_dir_all(&work_dir).unwrap();
        let work_str = work_dir.to_str().unwrap();

        let write_rec = |name: &str, body: Value| -> (PathBuf, f64) {
            let p = dir.path().join(name);
            std::fs::write(&p, body.to_string()).unwrap();
            let mtime = std::fs::metadata(&p)
                .unwrap()
                .modified()
                .unwrap()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs_f64();
            (p, mtime)
        };

        // Production sample shape (modeled on pi-launch-sample.json): passes as Some(true).
        let (p_prod, mtime_prod) = write_rec(
            "49110.json",
            json!({
                "pid": 49110,
                "cwd": work_str,
                "argv": [
                    "pi",
                    "--provider", "octos-deepseek",
                    "--model", "deepseek-flash",
                    "--thinking", "high",
                    "--session-id", "node0-task532-r1",
                    "--session-dir", work_str,
                    "--offline",
                    "--no-approve",
                    "--verbose",
                    "--no-skills",
                    "--skill", "/tmp/skills/octoloop"
                ],
                "exe": "~/.local/bin/pi",
                "pi_dir": "",
                "at": 1796303547.018633
            }),
        );
        assert_eq!(
            pi_launch_permission(&p_prod, 49110, mtime_prod, None, &agent_dir, &[], &[]),
            Some(true)
        );
        // Non-empty top-level `pi_dir` -> fail closed.
        let (p_pidir, mt) = write_rec(
            "49111.json",
            json!({"pid": 49111, "cwd": work_str, "argv": ["pi"], "pi_dir": "/tmp/other"}),
        );
        assert_eq!(
            pi_launch_permission(&p_pidir, 49111, mt, Some(work_str), &agent_dir, &[], &[]),
            None
        );

        // Missing cwd (neither proc_cwd nor rec.cwd) -> fail closed.
        let (p_nocwd, mt) = write_rec("49112.json", json!({"pid": 49112, "argv": ["pi"]}));
        assert_eq!(
            pi_launch_permission(&p_nocwd, 49112, mt, None, &agent_dir, &[], &[]),
            None
        );

        // Valid minimal + standard flags + mtime window [-2s, +60s].
        let (p, mtime) = write_rec(
            "4242.json",
            json!({
                "pid": 4242,
                "argv": ["/opt/homebrew/bin/pi", "--model", "sonnet", "--provider=anthropic", "--thinking", "high"],
                "env": {"PI_CODING_AGENT_DIR": ""}
            }),
        );
        assert_eq!(
            pi_launch_permission(&p, 4242, mtime, Some(work_str), &agent_dir, &[], &[]),
            Some(true)
        );
        assert_eq!(
            pi_launch_permission(&p, 4242, mtime + 1.5, Some(work_str), &agent_dir, &[], &[]),
            Some(true)
        );
        assert_eq!(
            pi_launch_permission(&p, 4242, mtime + 3.0, Some(work_str), &agent_dir, &[], &[]),
            None
        );
        assert_eq!(
            pi_launch_permission(&p, 4242, mtime - 61.0, Some(work_str), &agent_dir, &[], &[]),
            None
        );
        assert_eq!(
            pi_launch_permission(&p, 9999, mtime, Some(work_str), &agent_dir, &[], &[]),
            None
        );

        // Non-empty env.PI_CODING_AGENT_DIR / non-object env -> fail closed.
        let (p_env, mtime) = write_rec(
            "4243.json",
            json!({"pid": 4243, "argv": ["pi"], "env": {"PI_CODING_AGENT_DIR": "/tmp/custom"}}),
        );
        assert_eq!(
            pi_launch_permission(&p_env, 4243, mtime, Some(work_str), &agent_dir, &[], &[]),
            None
        );
        let (p_bad_env, mtime) = write_rec(
            "4244.json",
            json!({"pid": 4244, "argv": ["pi"], "env": "oops"}),
        );
        assert_eq!(
            pi_launch_permission(
                &p_bad_env,
                4244,
                mtime,
                Some(work_str),
                &agent_dir,
                &[],
                &[]
            ),
            None
        );

        // Explicit tool restriction flags -> Some(false) (sandboxed).
        for restricted_argv in [
            json!(["pi", "--no-tools"]),
            json!(["pi", "-nt"]),
            json!(["pi", "--no-builtin-tools"]),
            json!(["pi", "--tools", "read"]),
            json!(["pi", "--tools=read"]),
        ] {
            let (pr, mt) = write_rec(
                "restricted.json",
                json!({"pid": 5001, "argv": restricted_argv}),
            );
            assert_eq!(
                pi_launch_permission(&pr, 5001, mt, Some(work_str), &agent_dir, &[], &[]),
                Some(false),
                "should mark sandboxed: {restricted_argv}"
            );
        }

        // Extensions & packages allowlist on argv (including @version stripping).
        let (p_ext, mtime) = write_rec(
            "4245.json",
            json!({"pid": 4245, "argv": ["pi", "-e", "ext-a", "--pkg=npm:pi-cc-extensions@1.2.3"]}),
        );
        assert_eq!(
            pi_launch_permission(&p_ext, 4245, mtime, Some(work_str), &agent_dir, &[], &[]),
            None
        );
        assert_eq!(
            pi_launch_permission(
                &p_ext,
                4245,
                mtime,
                Some(work_str),
                &agent_dir,
                &s(&["ext-a"]),
                &s(&["npm:pi-cc-extensions"]),
            ),
            Some(true)
        );
        assert_eq!(
            pi_launch_permission(
                &p_ext,
                4245,
                mtime,
                Some(work_str),
                &agent_dir,
                &s(&["ext-other"]),
                &s(&["npm:pi-cc-extensions"]),
            ),
            None
        );

        // Unknown flag / missing value / positional -> fail closed (None).
        for bad_argv in [
            json!(["pi", "--model"]),
            json!(["pi", "--unknown-flag"]),
            json!(["pi", "extra-positional"]),
            json!(["not-pi", "--model", "x"]),
            json!([]),
        ] {
            let (pb, mt) = write_rec("bad.json", json!({"pid": 5000, "argv": bad_argv}));
            assert_eq!(
                pi_launch_permission(&pb, 5000, mt, Some(work_str), &agent_dir, &[], &[]),
                None,
                "should reject {bad_argv}"
            );
        }

        // Tool gates: allowlisted global extension & versioned package pass; unknown ones fail closed.
        let ok_ext = s(&["herdr-agent-state.ts"]);
        let ok_pkg = s(&["npm:pi-cc-extensions"]);
        std::fs::create_dir_all(agent_dir.join("extensions")).unwrap();
        std::fs::write(agent_dir.join("extensions/herdr-agent-state.ts"), "// ok").unwrap();
        std::fs::write(
            agent_dir.join("settings.json"),
            json!({"packages": ["npm:pi-cc-extensions@1.0.11"]}).to_string(),
        )
        .unwrap();
        assert!(!pi_tool_gates(&[work_str], &agent_dir, &ok_ext, &ok_pkg));

        // Unknown global extension -> gated.
        std::fs::write(agent_dir.join("extensions/gate.ts"), "// bad").unwrap();
        assert!(pi_tool_gates(&[work_str], &agent_dir, &ok_ext, &ok_pkg));
        std::fs::remove_file(agent_dir.join("extensions/gate.ts")).unwrap();

        // Unknown package in settings.json -> gated.
        std::fs::write(
            agent_dir.join("settings.json"),
            json!({"packages": ["npm:other-pkg@1.0.0"]}).to_string(),
        )
        .unwrap();
        assert!(pi_tool_gates(&[work_str], &agent_dir, &ok_ext, &ok_pkg));

        // defaultTools in project settings.json -> gated.
        std::fs::write(
            agent_dir.join("settings.json"),
            json!({"packages": ["npm:pi-cc-extensions@2.0.0"]}).to_string(),
        )
        .unwrap();
        std::fs::create_dir_all(work_dir.join(".pi")).unwrap();
        std::fs::write(
            work_dir.join(".pi/settings.json"),
            json!({"defaultTools": ["read"]}).to_string(),
        )
        .unwrap();
        assert!(pi_tool_gates(&[work_str], &agent_dir, &ok_ext, &ok_pkg));
        std::fs::remove_file(work_dir.join(".pi/settings.json")).unwrap();

        // Non-empty project .pi/extensions -> gated.
        std::fs::create_dir_all(work_dir.join(".pi/extensions")).unwrap();
        std::fs::write(work_dir.join(".pi/extensions/local.ts"), "// x").unwrap();
        assert!(pi_tool_gates(&[work_str], &agent_dir, &ok_ext, &ok_pkg));
        std::fs::remove_file(work_dir.join(".pi/extensions/local.ts")).unwrap();

        // --session cwd inspection: missing session file ok, corrupt fails closed, valid session cwd is checked.
        let missing_sess = dir.path().join("missing.jsonl");
        assert_eq!(
            pi_session_cwd(&s(&["pi", "--session", missing_sess.to_str().unwrap()])),
            Some(None)
        );
        let bad_sess = dir.path().join("bad.jsonl");
        std::fs::write(&bad_sess, "not json\n").unwrap();
        assert_eq!(
            pi_session_cwd(&s(&["pi", "--session", bad_sess.to_str().unwrap()])),
            None
        );
        let sess_proj = dir.path().join("sess-proj");
        std::fs::create_dir_all(sess_proj.join(".pi/extensions")).unwrap();
        std::fs::write(sess_proj.join(".pi/extensions/gate.ts"), "// x").unwrap();
        let good_sess = dir.path().join("good.jsonl");
        std::fs::write(
            &good_sess,
            format!(
                "{}\n",
                json!({"type": "session", "cwd": sess_proj.to_str().unwrap()})
            ),
        )
        .unwrap();
        let (p_sess, mt_sess) = write_rec(
            "4246.json",
            json!({"pid": 4246, "cwd": work_str, "argv": ["pi", "--session", good_sess.to_str().unwrap()]}),
        );
        assert_eq!(
            pi_launch_permission(
                &p_sess,
                4246,
                mt_sess,
                Some(work_str),
                &agent_dir,
                &ok_ext,
                &ok_pkg,
            ),
            None
        );
        std::fs::remove_file(sess_proj.join(".pi/extensions/gate.ts")).unwrap();
        assert_eq!(
            pi_launch_permission(
                &p_sess,
                4246,
                mt_sess,
                Some(work_str),
                &agent_dir,
                &ok_ext,
                &ok_pkg,
            ),
            Some(true)
        );

        // Symlink record rejected.
        #[cfg(unix)]
        {
            let link = dir.path().join("4242-link.json");
            std::os::unix::fs::symlink(&p, &link).unwrap();
            assert_eq!(
                pi_launch_permission(&link, 4242, mtime, Some(work_str), &agent_dir, &[], &[]),
                None
            );
        }
    }

    #[test]
    fn summarize_panes_counts_statuses_and_maps_permissions_and_attention() {
        let agents = vec![
            Agent {
                kind: "claude".into(),
                status: "working".into(),
                pane: "w1:p1".into(),
            },
            Agent {
                kind: "codex".into(),
                status: "idle".into(),
                pane: "w1:p2".into(),
            },
            Agent {
                kind: "agy".into(),
                status: "working".into(),
                pane: "w1:p3".into(),
            },
            Agent {
                kind: "pi".into(),
                status: "blocked".into(),
                pane: "w1:p4".into(),
            },
            Agent {
                kind: "octoscode".into(),
                status: "starting".into(),
                pane: "w1:p5".into(),
            },
        ];
        let perms = vec![
            ("claude".into(), "w1:p1".into(), Some(true)),
            ("codex".into(), "w1:p2".into(), Some(false)),
            ("pi".into(), "w1:p4".into(), None),
        ];
        let (summary, rows) = summarize_panes(&agents, &perms, "full");
        assert_eq!(summary.total, 5);
        assert_eq!(summary.working, 2);
        assert_eq!(summary.idle, 1);
        assert_eq!(summary.done, 0);
        assert_eq!(summary.blocked, 1);
        assert_eq!(summary.other, 1);

        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0].permission, "full");
        assert!(!rows[0].attention);
        assert_eq!(rows[1].permission, "sandboxed");
        assert!(rows[1].attention);
        // Even while working, agy is flagged disallowed + attention=true.
        assert_eq!(rows[2].permission, "disallowed");
        assert!(rows[2].attention);
        assert_eq!(rows[3].permission, "unknown");
        assert!(rows[3].attention);
        assert_eq!(rows[4].permission, "full");
        assert!(!rows[4].attention);
    }
}
